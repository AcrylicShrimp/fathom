use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::State;
use axum::http::StatusCode;
use axum::http::header::CONTENT_TYPE;
use axum::response::IntoResponse;
use axum::routing::post;
use axum::{Json, Router};
use fathom_protocol::{
    ActorId, AgentActivity, AgentActivityPhase, AppendRoomEventsRequest,
    CommitConfigGenerationRequest, CompactRoomRequest, CompactRoomResponse, CompactionTrigger,
    CreateActorRequest, CreateMemoryStoreRequest, CreateRoomRequest, CreateWorkspaceRequest,
    ExecutionStatus, MemoryId, MemoryReaders, ModelApi, ModelProfile, ModelProvider, RoomEvent,
    RoomEventKind, RoomId, RoomStreamFrame, RoomVisibilityRule, SYSTEM_FRICTION_MEMORY_ID,
    UpsertManagedAgentInput, UpsertMemoryCuratedRequest,
};
use fathom_server::agent::prompt::PromptEpoch;
use fathom_server::agent::types::PromptItem;
use fathom_server::capability_domain::CapabilityDomainRegistry;
use fathom_server::{ServerOptions, start_server};
use futures_util::StreamExt;
use serde_json::{Value, json};
use tempfile::tempdir;
use tokio::net::TcpListener;
use tokio::sync::Notify;

#[derive(Clone)]
struct MockToolCall {
    name: String,
    args_json: String,
}

type DynamicResolver = Arc<dyn Fn(&Value) -> MockStep + Send + Sync>;

#[derive(Clone)]
struct MockStep {
    calls: Vec<MockToolCall>,
    assistant_text: Option<String>,
    delay: Duration,
    usage: (u64, u64, u64), // input, cached, output
    http_error: Option<(StatusCode, String)>,
    dynamic: Option<DynamicResolver>,
}

impl MockStep {
    fn tool(name: &str, args: Value) -> Self {
        Self {
            calls: vec![MockToolCall {
                name: name.to_string(),
                args_json: args.to_string(),
            }],
            assistant_text: None,
            delay: Duration::ZERO,
            usage: (400, 300, 30),
            http_error: None,
            dynamic: None,
        }
    }

    fn tools(calls: Vec<(&str, Value)>) -> Self {
        Self {
            calls: calls
                .into_iter()
                .map(|(n, v)| MockToolCall {
                    name: n.to_string(),
                    args_json: v.to_string(),
                })
                .collect(),
            assistant_text: None,
            delay: Duration::ZERO,
            usage: (400, 300, 40),
            http_error: None,
            dynamic: None,
        }
    }

    fn text(text: impl Into<String>) -> Self {
        Self {
            calls: Vec::new(),
            assistant_text: Some(text.into()),
            delay: Duration::ZERO,
            usage: (200, 100, 50),
            http_error: None,
            dynamic: None,
        }
    }

    fn http_error(status: StatusCode, body: impl Into<String>) -> Self {
        Self {
            calls: Vec::new(),
            assistant_text: None,
            delay: Duration::ZERO,
            usage: (0, 0, 0),
            http_error: Some((status, body.into())),
            dynamic: None,
        }
    }

    fn dynamic<F>(resolver: F) -> Self
    where
        F: Fn(&Value) -> MockStep + Send + Sync + 'static,
    {
        Self {
            calls: Vec::new(),
            assistant_text: None,
            delay: Duration::ZERO,
            usage: (400, 300, 30),
            http_error: None,
            dynamic: Some(Arc::new(resolver)),
        }
    }

    fn with_delay(mut self, delay: Duration) -> Self {
        self.delay = delay;
        self
    }

    fn with_usage(mut self, input: u64, cached: u64, output: u64) -> Self {
        self.usage = (input, cached, output);
        self
    }

    fn pass() -> Self {
        Self::tool("room__pass", json!({}))
    }
}

#[derive(Clone)]
struct MockResponsesServer {
    inner: Arc<MockResponsesInner>,
    notify: Arc<Notify>,
}

struct MockResponsesInner {
    queues: Mutex<BTreeMap<String, Vec<MockStep>>>,
    captured: Mutex<BTreeMap<String, Vec<Value>>>,
    in_flight: Mutex<Vec<String>>,
    concurrency_snapshots: Mutex<Vec<Vec<String>>>,
}

impl MockResponsesServer {
    async fn start() -> (String, Self) {
        let state = Self {
            inner: Arc::new(MockResponsesInner {
                queues: Mutex::new(BTreeMap::new()),
                captured: Mutex::new(BTreeMap::new()),
                in_flight: Mutex::new(Vec::new()),
                concurrency_snapshots: Mutex::new(Vec::new()),
            }),
            notify: Arc::new(Notify::new()),
        };

        let app = Router::new()
            .route("/v1/responses", post(handle_mock_responses))
            .with_state(state.clone());
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock responses");
        let addr = listener.local_addr().expect("local addr");
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        (format!("http://{addr}/v1/responses"), state)
    }

    fn enqueue(&self, model: &str, steps: Vec<MockStep>) {
        let mut guard = self.inner.queues.lock().expect("queues lock");
        guard.entry(model.to_string()).or_default().extend(steps);
    }

    fn captured_for(&self, model: &str) -> Vec<Value> {
        self.inner
            .captured
            .lock()
            .expect("captured lock")
            .get(model)
            .cloned()
            .unwrap_or_default()
    }

    async fn wait_for_captured(&self, model: &str, count: usize, timeout: Duration) {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            if self.captured_for(model).len() >= count {
                return;
            }
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                panic!(
                    "timed out waiting for {count} requests on model `{model}`; got {}",
                    self.captured_for(model).len()
                );
            }
            let _ = tokio::time::timeout(
                remaining.min(Duration::from_millis(50)),
                self.notify.notified(),
            )
            .await;
        }
    }

    fn peak_concurrent_among(&self, models: &[&str]) -> usize {
        self.inner
            .concurrency_snapshots
            .lock()
            .expect("snapshots lock")
            .iter()
            .map(|active| {
                active
                    .iter()
                    .filter(|m| models.contains(&m.as_str()))
                    .count()
            })
            .max()
            .unwrap_or(0)
    }

    fn clear_concurrency_snapshots(&self) {
        self.inner
            .concurrency_snapshots
            .lock()
            .expect("snapshots lock")
            .clear();
    }
}

struct InFlightModelGuard {
    inner: Arc<MockResponsesInner>,
    model: String,
}

impl Drop for InFlightModelGuard {
    fn drop(&mut self) {
        let mut guard = self.inner.in_flight.lock().expect("in_flight lock");
        if let Some(pos) = guard.iter().position(|m| m == &self.model) {
            guard.remove(pos);
        }
    }
}

async fn handle_mock_responses(
    State(server): State<MockResponsesServer>,
    Json(body): Json<Value>,
) -> impl IntoResponse {
    let model = body
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or("unknown")
        .to_string();

    let _in_flight_guard = {
        let mut active = server.inner.in_flight.lock().expect("in_flight lock");
        active.push(model.clone());
        let snapshot = active.clone();
        server
            .inner
            .concurrency_snapshots
            .lock()
            .expect("snapshots lock")
            .push(snapshot);
        InFlightModelGuard {
            inner: server.inner.clone(),
            model: model.clone(),
        }
    };

    {
        let mut guard = server.inner.captured.lock().expect("captured lock");
        guard.entry(model.clone()).or_default().push(body.clone());
    }
    server.notify.notify_waiters();

    let mut step = {
        let mut guard = server.inner.queues.lock().expect("queues lock");
        let queue = guard.entry(model).or_default();
        if queue.is_empty() {
            MockStep::pass()
        } else {
            queue.remove(0)
        }
    };
    if let Some(resolver) = step.dynamic.take() {
        step = resolver(&body);
    }

    if !step.delay.is_zero() {
        tokio::time::sleep(step.delay).await;
    }

    if let Some((status, body)) = step.http_error {
        return (status, body).into_response();
    }

    let mut sse = String::new();
    for (idx, call) in step.calls.iter().enumerate() {
        let item_id = format!("fc_{idx}");
        let call_id = format!("call_{idx}");
        let added = json!({
            "type": "response.output_item.added",
            "item": {
                "type": "function_call",
                "id": item_id,
                "call_id": call_id,
                "name": call.name,
            }
        });
        sse.push_str(&format!("data: {added}\n\n"));

        let delta = json!({
            "type": "response.function_call_arguments.delta",
            "item_id": item_id,
            "call_id": call_id,
            "name": call.name,
            "delta": call.args_json,
        });
        sse.push_str(&format!("data: {delta}\n\n"));

        let done = json!({
            "type": "response.function_call_arguments.done",
            "item_id": item_id,
            "call_id": call_id,
            "name": call.name,
            "arguments": call.args_json,
        });
        sse.push_str(&format!("data: {done}\n\n"));
    }

    if let Some(text) = step.assistant_text {
        let delta = json!({
            "type": "response.output_text.delta",
            "delta": text,
        });
        sse.push_str(&format!("data: {delta}\n\n"));
        let done = json!({
            "type": "response.output_text.done",
            "text": text,
        });
        sse.push_str(&format!("data: {done}\n\n"));
    }

    let (input_t, cached_t, output_t) = step.usage;
    let completed = json!({
        "type": "response.completed",
        "response": {
            "usage": {
                "input_tokens": input_t,
                "output_tokens": output_t,
                "total_tokens": input_t + output_t,
                "input_tokens_details": {
                    "cached_tokens": cached_t,
                }
            }
        }
    });
    sse.push_str(&format!("data: {completed}\n\n"));
    sse.push_str("data: [DONE]\n\n");

    ([(CONTENT_TYPE, "text/event-stream")], sse).into_response()
}

async fn wait_for_event<F>(
    control: &fathom_server::ControlPlane,
    room_id: &RoomId,
    timeout: Duration,
    mut predicate: F,
) -> RoomEvent
where
    F: FnMut(&RoomEvent) -> bool,
{
    let admin = ActorId::new("admin");
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let events = control
            .list_room_events(&admin, room_id, 0, 1000)
            .expect("list room events");
        if let Some(found) = events.into_iter().find(|ev| predicate(ev)) {
            return found;
        }
        if tokio::time::Instant::now() >= deadline {
            let dump = control
                .list_room_events(&admin, room_id, 0, 1000)
                .unwrap_or_default();
            panic!("timed out waiting for room event in `{room_id}`; events={dump:#?}");
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

async fn configure_mock_models(
    control: &fathom_server::ControlPlane,
    mock_url: &str,
    models: &[(&str, &str)],
) {
    configure_mock_models_optional_router(control, mock_url, models, None).await;
}

async fn configure_mock_models_with_router(
    control: &fathom_server::ControlPlane,
    mock_url: &str,
    models: &[(&str, &str)],
    router_model_name: &str,
) {
    configure_mock_models_optional_router(control, mock_url, models, Some(router_model_name)).await;
}

async fn configure_mock_models_optional_router(
    control: &fathom_server::ControlPlane,
    mock_url: &str,
    models: &[(&str, &str)],
    router_model_name: Option<&str>,
) {
    let admin = ActorId::new("admin");
    let snap = control.snapshot();
    let mut payload = snap.payload.clone();
    payload.global.router_model_profile_id = None;
    payload.global.model_providers.insert(
        "mock".to_string(),
        ModelProvider {
            id: "mock".to_string(),
            api: ModelApi::OpenResponses,
            base_url: mock_url.to_string(),
            api_key_env: None,
            catalog_provider: None,
        },
    );
    for (profile_id, model_name) in models {
        payload.global.model_profiles.insert(
            (*profile_id).to_string(),
            ModelProfile {
                id: (*profile_id).to_string(),
                provider_id: "mock".to_string(),
                model: (*model_name).to_string(),
                temperature: None,
                max_tokens: Some(1024),
                context_window: Some(32_768),
                reasoning_effort: None,
            },
        );
    }
    if let Some(router_model) = router_model_name {
        payload.global.model_profiles.insert(
            "router-mock".to_string(),
            ModelProfile {
                id: "router-mock".to_string(),
                provider_id: "mock".to_string(),
                model: router_model.to_string(),
                temperature: Some(0.0),
                max_tokens: Some(256),
                context_window: Some(32_768),
                reasoning_effort: None,
            },
        );
        payload.global.router_model_profile_id = Some("router-mock".to_string());
    }
    control
        .commit_config_generation(
            &admin,
            CommitConfigGenerationRequest {
                parent_gen_id: snap.gen_id,
                reason: "register mock models".to_string(),
                payload,
            },
        )
        .expect("commit mock models");
}

#[tokio::test]
async fn scenario_a_atomic_batch_workspace_agents_md_and_nested_discovery() {
    let dir = tempdir().expect("tempdir");
    let ws_root = dir.path().join("backend");
    std::fs::create_dir_all(ws_root.join("crates/auth")).expect("create nested dir");
    std::fs::write(ws_root.join("AGENTS.md"), "ROOT_BACKEND_AGENTS_RULE")
        .expect("write root AGENTS");
    std::fs::write(
        ws_root.join("crates/auth/AGENTS.md"),
        "NESTED_AUTH_MODULE_RULE",
    )
    .expect("write nested AGENTS");
    std::fs::write(
        ws_root.join("crates/auth/lib.rs"),
        "pub fn verify_jwt() -> bool { true }\n",
    )
    .expect("write lib.rs");

    let (mock_url, mock) = MockResponsesServer::start().await;
    mock.enqueue(
        "mock-architect",
        vec![
            MockStep::tool(
                "filesystem__read",
                json!({ "path": "workspace://backend/crates/auth/lib.rs" }),
            ),
            MockStep::tool(
                "filesystem__read",
                json!({ "path": "workspace://backend/crates/auth/lib.rs" }),
            ),
            MockStep::tool("room__post_message", json!({ "content": "Auth verified" })),
        ],
    );

    let started = start_server(ServerOptions::new(
        dir.path().join("fathom.db"),
        "127.0.0.1:0".parse().expect("addr"),
    ))
    .await
    .expect("start server");
    let control = started.control.clone();
    let base_url = format!("http://{}", started.addr);
    let admin_token = started.bootstrap_admin_token.clone().expect("admin token");
    let server_task = tokio::spawn(async move {
        let _ = started.run().await;
    });

    configure_mock_models(&control, &mock_url, &[("arch", "mock-architect")]).await;
    let admin = ActorId::new("admin");
    control
        .create_actor(
            &admin,
            CreateActorRequest {
                parent_gen_id: control.snapshot().gen_id,
                reason: "add alice".to_string(),
                id: ActorId::new("alice"),
                display_name: "Alice".to_string(),
                profile: "Owner".to_string(),
                debounce_ms: 0,
                disabled: false,
                managed_agent: None,
            },
        )
        .expect("alice");
    control
        .create_actor(
            &admin,
            CreateActorRequest {
                parent_gen_id: control.snapshot().gen_id,
                reason: "add architect".to_string(),
                id: ActorId::new("architect"),
                display_name: "Architect".to_string(),
                profile: "Systems".to_string(),
                debounce_ms: 0,
                disabled: false,
                managed_agent: Some(UpsertManagedAgentInput {
                    soul: "Inspect code thoroughly.".to_string(),
                    model_profile_id: Some("arch".to_string()),
                    capability_domains: std::collections::BTreeSet::from([
                        "filesystem".to_string(),
                        "shell".to_string(),
                        "history".to_string(),
                    ]),
                }),
            },
        )
        .expect("architect");

    let ws = control
        .create_workspace(
            &admin,
            CreateWorkspaceRequest {
                id: None,
                project_id: None,
                name: "backend".to_string(),
                root_path: ws_root.display().to_string(),
            },
        )
        .expect("ws");
    let room = control
        .create_room(
            &admin,
            CreateRoomRequest {
                id: Some(RoomId::new("room-a")),
                title: "Scenario A".to_string(),
                max_concurrent_turns: None,
            },
        )
        .expect("room");

    let http = reqwest::Client::new();
    let sse_resp = http
        .get(format!("{base_url}/v1/rooms/{}/events/stream", room.id))
        .bearer_auth(&admin_token)
        .send()
        .await
        .expect("connect sse");
    let mut sse_stream = sse_resp.bytes_stream();

    // Atomic ordered batch setup.
    let batch_resp = http
        .post(format!("{base_url}/v1/rooms/{}/events", room.id))
        .bearer_auth(&admin_token)
        .json(&AppendRoomEventsRequest {
            events: vec![
                RoomEventKind::WorkspaceAttached {
                    workspace_id: ws.id,
                    alias: "backend".to_string(),
                },
                RoomEventKind::ParticipantAdded {
                    target_actor_id: ActorId::new("alice"),
                },
                RoomEventKind::ParticipantAdded {
                    target_actor_id: ActorId::new("architect"),
                },
            ],
        })
        .send()
        .await
        .expect("atomic batch");
    assert_eq!(batch_resp.status(), reqwest::StatusCode::CREATED);

    wait_for_event(&control, &room.id, Duration::from_secs(5), |ev| {
        matches!(
            &ev.kind,
            RoomEventKind::MessagePosted { content, .. } if content == "Auth verified"
        )
    })
    .await;

    let captured = mock.captured_for("mock-architect");
    assert_eq!(captured.len(), 3);

    // Step 1 request already had root AGENTS.md in room_baseline, and did NOT preload nested AGENTS.md.
    let req0_str = captured[0].to_string();
    assert!(req0_str.contains("ROOT_BACKEND_AGENTS_RULE"));
    assert!(!req0_str.contains("NESTED_AUTH_MODULE_RULE"));

    // Step 2 request contains nested AGENTS.md once plus native function_call/function_call_output.
    let req1_str = captured[1].to_string();
    assert!(req1_str.contains("verify_jwt"));
    assert!(req1_str.contains("NESTED_AUTH_MODULE_RULE"));
    let req1_inputs = captured[1]["input"].as_array().expect("req1 input array");
    assert!(req1_inputs.iter().any(|item| {
        item.get("type").and_then(Value::as_str) == Some("function_call")
            && item.get("name").and_then(Value::as_str) == Some("filesystem__read")
    }));
    assert!(
        req1_inputs.iter().any(|item| {
            item.get("type").and_then(Value::as_str) == Some("function_call_output")
        })
    );

    // Step 3 request does NOT re-emit NESTED_AUTH_MODULE_RULE on the 2nd read.
    let count_in_req1 = req1_str.matches("NESTED_AUTH_MODULE_RULE").count();
    let count_in_req2 = captured[2]
        .to_string()
        .matches("NESTED_AUTH_MODULE_RULE")
        .count();
    assert_eq!(count_in_req1, 1);
    assert_eq!(count_in_req2, 1);

    // Verify SSE delivered live room events including MessagePosted.
    let mut sse_text = String::new();
    let sse_deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    let mut saw_message_sse = false;
    while tokio::time::Instant::now() < sse_deadline && !saw_message_sse {
        if let Ok(Some(Ok(chunk))) =
            tokio::time::timeout(Duration::from_millis(200), sse_stream.next()).await
        {
            sse_text.push_str(&String::from_utf8_lossy(&chunk));
            for line in sse_text.lines() {
                if let Some(data) = line.strip_prefix("data:")
                    && let Ok(RoomStreamFrame::Event { event }) =
                        serde_json::from_str::<RoomStreamFrame>(data.trim())
                    && matches!(
                        &event.kind,
                        RoomEventKind::MessagePosted { content, .. } if content == "Auth verified"
                    )
                {
                    saw_message_sse = true;
                }
            }
        }
    }
    assert!(saw_message_sse, "expected MessagePosted on SSE stream");

    server_task.abort();
}

#[tokio::test]
async fn scenario_b_debounce_room_attention_gate_pass_and_mid_turn_arrival() {
    let dir = tempdir().expect("tempdir");
    let (mock_url, mock) = MockResponsesServer::start().await;

    // Initial join passes for both agents.
    mock.enqueue(
        "mock-architect",
        vec![
            MockStep::pass(), // join wake
            MockStep::tool("room__post_message", json!({ "content": "Got all three" })), // burst coalesced wake
            MockStep::tool(
                "room__post_message",
                json!({ "content": "Understood, updating scope" }),
            ), // selective router wake on short context-dependent "no"
            MockStep::tool("room__post_message", json!({ "content": "Turn 1 done" }))
                .with_delay(Duration::from_millis(180)), // mid-turn slow step
            MockStep::tool(
                "room__post_message",
                json!({ "content": "Saw mid-turn follow-up" }),
            ), // turn 2 after mid-turn arrival
            MockStep::pass(), // subsequent clean turn without transient mid-turn notice
        ],
    );
    mock.enqueue(
        "mock-reviewer",
        vec![
            MockStep::pass(), // join wake
            MockStep::pass(), // burst wake (explicit pass)
        ],
    );
    let router_step = MockStep::dynamic(|body| {
        let user_prompt = body["input"][1]["content"][0]["text"]
            .as_str()
            .unwrap_or_default();
        let last_line = user_prompt.lines().last().unwrap_or_default();
        if last_line.contains("frag3") {
            MockStep::text(r#"{"wake":["architect","reviewer"]}"#)
        } else if last_line.contains(": no") {
            assert!(
                user_prompt.contains("Got all three"),
                "router sliding window must retain prior context for short reply: {user_prompt}"
            );
            MockStep::text(r#"{"wake":["architect"]}"#)
        } else if last_line.contains("Start slow turn")
            || last_line.contains("Mid-turn follow-up")
            || last_line.contains("Post follow-up check")
        {
            MockStep::text(r#"{"wake":["architect"]}"#)
        } else {
            MockStep::text(r#"{"wake":[]}"#)
        }
    });
    mock.enqueue("mock-router", vec![router_step; 9]);

    let started = start_server(ServerOptions::new(
        dir.path().join("fathom.db"),
        "127.0.0.1:0".parse().expect("addr"),
    ))
    .await
    .expect("start server");
    let control = started.control.clone();
    let server_task = tokio::spawn(async move {
        let _ = started.run().await;
    });

    configure_mock_models_with_router(
        &control,
        &mock_url,
        &[("arch", "mock-architect"), ("rev", "mock-reviewer")],
        "mock-router",
    )
    .await;
    let admin = ActorId::new("admin");
    control
        .create_actor(
            &admin,
            CreateActorRequest {
                parent_gen_id: control.snapshot().gen_id,
                reason: "add alice".to_string(),
                id: ActorId::new("alice"),
                display_name: "Alice".to_string(),
                profile: "Human".to_string(),
                debounce_ms: 180,
                disabled: false,
                managed_agent: None,
            },
        )
        .expect("alice");
    control
        .create_actor(
            &admin,
            CreateActorRequest {
                parent_gen_id: control.snapshot().gen_id,
                reason: "add architect".to_string(),
                id: ActorId::new("architect"),
                display_name: "Architect".to_string(),
                profile: "Lead".to_string(),
                debounce_ms: 0,
                disabled: false,
                managed_agent: Some(UpsertManagedAgentInput {
                    soul: "Coordinate cleanly.".to_string(),
                    model_profile_id: Some("arch".to_string()),
                    capability_domains: Default::default(),
                }),
            },
        )
        .expect("architect");
    control
        .create_actor(
            &admin,
            CreateActorRequest {
                parent_gen_id: control.snapshot().gen_id,
                reason: "add reviewer".to_string(),
                id: ActorId::new("reviewer"),
                display_name: "Reviewer".to_string(),
                profile: "Auditor".to_string(),
                debounce_ms: 0,
                disabled: false,
                managed_agent: Some(UpsertManagedAgentInput {
                    soul: "Audit quietly.".to_string(),
                    model_profile_id: Some("rev".to_string()),
                    capability_domains: Default::default(),
                }),
            },
        )
        .expect("reviewer");

    let room = control
        .create_room(
            &admin,
            CreateRoomRequest {
                id: Some(RoomId::new("room-b")),
                title: "Scenario B".to_string(),
                max_concurrent_turns: None,
            },
        )
        .expect("room");
    let alice = ActorId::new("alice");
    control
        .append_room_events(
            &admin,
            &room.id,
            vec![
                RoomEventKind::ParticipantAdded {
                    target_actor_id: alice.clone(),
                },
                RoomEventKind::ParticipantAdded {
                    target_actor_id: ActorId::new("architect"),
                },
                RoomEventKind::ParticipantAdded {
                    target_actor_id: ActorId::new("reviewer"),
                },
            ],
        )
        .await
        .expect("join batch");

    mock.wait_for_captured("mock-architect", 1, Duration::from_secs(3))
        .await;
    mock.wait_for_captured("mock-reviewer", 1, Duration::from_secs(3))
        .await;

    // Part 1: 3 rapid fragments from alice coalesce into 1 router call -> 1 wake.
    for frag in ["frag1", "frag2", "frag3"] {
        control
            .append_room_events(
                &alice,
                &room.id,
                vec![RoomEventKind::MessagePosted {
                    message_id: format!("msg_{frag}").into(),
                    content: frag.to_string(),
                    in_reply_to: None,
                }],
            )
            .await
            .expect("send frag");
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    wait_for_event(&control, &room.id, Duration::from_secs(3), |ev| {
        matches!(
            &ev.kind,
            RoomEventKind::MessagePosted { content, .. } if content == "Got all three"
        )
    })
    .await;
    mock.wait_for_captured("mock-reviewer", 2, Duration::from_secs(3))
        .await;
    let arch_burst_req = mock.captured_for("mock-architect")[1].to_string();
    assert!(arch_burst_req.contains("frag1"));
    assert!(arch_burst_req.contains("frag2"));
    assert!(arch_burst_req.contains("frag3"));

    // Part 2: Context-dependent short human message -> Tier-1 gate wakes ONLY architect; reviewer stays asleep.
    control
        .append_room_events(
            &alice,
            &room.id,
            vec![RoomEventKind::MessagePosted {
                message_id: "msg_short_no".into(),
                content: "no".to_string(),
                in_reply_to: None,
            }],
        )
        .await
        .expect("send short no");

    wait_for_event(&control, &room.id, Duration::from_secs(3), |ev| {
        matches!(
            &ev.kind,
            RoomEventKind::MessagePosted { content, .. }
                if content == "Understood, updating scope"
        )
    })
    .await;
    tokio::time::sleep(Duration::from_millis(250)).await;
    assert_eq!(mock.captured_for("mock-architect").len(), 3);
    assert_eq!(mock.captured_for("mock-reviewer").len(), 2);

    // Part 3: Mid-turn arrival during architect's 180ms model invocation.
    control
        .append_room_events(
            &alice,
            &room.id,
            vec![RoomEventKind::MessagePosted {
                message_id: "msg_turn1".into(),
                content: "Start slow turn".to_string(),
                in_reply_to: None,
            }],
        )
        .await
        .expect("start slow turn");

    mock.wait_for_captured("mock-architect", 4, Duration::from_secs(3))
        .await;
    control
        .append_room_events(
            &alice,
            &room.id,
            vec![RoomEventKind::MessagePosted {
                message_id: "msg_midturn".into(),
                content: "Mid-turn follow-up".to_string(),
                in_reply_to: None,
            }],
        )
        .await
        .expect("midturn msg");

    wait_for_event(&control, &room.id, Duration::from_secs(5), |ev| {
        matches!(
            &ev.kind,
            RoomEventKind::MessagePosted { content, .. } if content == "Saw mid-turn follow-up"
        )
    })
    .await;

    let captured_arch = mock.captured_for("mock-architect");
    let mid_turn_input = captured_arch[4]["input"]
        .as_array()
        .expect("follow-up input items array");
    let last_item = mid_turn_input.last().expect("trailing turn notes item");
    assert_eq!(last_item["role"], "user");
    let last_text = last_item["content"][0]["text"].as_str().unwrap_or_default();
    assert!(
        last_text.contains("## Turn Notes")
            && last_text.contains("Mid-turn arrival notice")
            && last_text.contains("Mid-turn follow-up"),
        "follow-up turn must warn about unseen mid-turn message in ## Turn Notes, got: {last_text}"
    );
    let fco_idx = mid_turn_input
        .iter()
        .rposition(|item| item["type"] == "function_call_output")
        .expect("own post function_call_output must precede ## Turn Notes");
    assert_eq!(fco_idx + 1, mid_turn_input.len() - 1);

    // Subsequent turns must NOT retain the one-shot mid-turn notice in the append-only prefix.
    control
        .append_room_events(
            &alice,
            &room.id,
            vec![RoomEventKind::MessagePosted {
                message_id: "msg_post_followup".into(),
                content: "Post follow-up check".to_string(),
                in_reply_to: None,
            }],
        )
        .await
        .expect("post follow-up check");
    mock.wait_for_captured("mock-architect", 6, Duration::from_secs(5))
        .await;
    let next_turn_req = mock.captured_for("mock-architect")[5].to_string();
    assert!(
        !next_turn_req.contains("Mid-turn arrival notice"),
        "mid-turn notice must be transient and omitted from subsequent turns: {next_turn_req}"
    );

    let all_events = control
        .list_room_events(&admin, &room.id, 0, 1000)
        .expect("all events");
    let reviewer_posts: Vec<_> = all_events
        .iter()
        .filter(|e| {
            e.actor_id == ActorId::new("reviewer")
                && matches!(e.kind, RoomEventKind::MessagePosted { .. })
        })
        .collect();
    assert!(
        reviewer_posts.is_empty(),
        "reviewer called room__pass and must emit zero MessagePosted events"
    );

    server_task.abort();
}

#[tokio::test]
async fn scenario_c_foreground_budget_background_unblocked_room_system_inspection_and_cancel() {
    let dir = tempdir().expect("tempdir");
    let ws_root = dir.path().join("backend");
    std::fs::create_dir_all(&ws_root).expect("create ws");

    let (mock_url, mock) = MockResponsesServer::start().await;
    mock.enqueue(
        "mock-architect",
        vec![
            MockStep::pass(), // join
            MockStep::tool(
                "shell__run",
                json!({ "command": "sleep 0.45 && printf 'bg-suite-ok'", "path": "workspace://backend" }),
            ),
            MockStep::tool(
                "room__post_message",
                json!({ "content": "Suite running in background" }),
            ), // step after foreground budget expires -> unblocks architect's turn
            MockStep::tool(
                "room__post_message",
                json!({ "content": "Suite finished: bg-suite-ok" }),
            ), // background completion wake
            MockStep::tools(vec![
                (
                    "shell__run",
                    json!({ "command": "sleep 30", "path": "workspace://backend", "background": true }),
                ),
                (
                    "room__post_message",
                    json!({ "content": "Started sleep 30" }),
                ),
            ]),
        ],
    );
    mock.enqueue(
        "mock-reviewer",
        vec![
            MockStep::pass(), // join
            MockStep::tool("history__list_executions", json!({})),
            MockStep::tool(
                "room__post_message",
                json!({ "content": "Reviewer answered concurrently" }),
            ),
        ],
    );
    let c_router = MockStep::dynamic(|body| {
        let prompt = body["input"][1]["content"][0]["text"]
            .as_str()
            .unwrap_or_default();
        let last_line = prompt.lines().last().unwrap_or_default();
        if last_line.contains("Check status while shell runs") {
            MockStep::text(r#"{"wake":["reviewer"]}"#)
        } else if last_line.contains("Run slow suite") || last_line.contains("Start sleep 30") {
            MockStep::text(r#"{"wake":["architect"]}"#)
        } else {
            MockStep::text(r#"{"wake":[]}"#)
        }
    });
    mock.enqueue("mock-router", vec![c_router; 8]);

    let mut opts = ServerOptions::new(
        dir.path().join("fathom.db"),
        "127.0.0.1:0".parse().expect("addr"),
    );
    opts.foreground_wait_budget = Duration::from_millis(120);
    let started = start_server(opts).await.expect("start server");
    let control = started.control.clone();
    let base_url = format!("http://{}", started.addr);
    let admin_token = started.bootstrap_admin_token.clone().expect("admin token");
    let server_task = tokio::spawn(async move {
        let _ = started.run().await;
    });

    configure_mock_models_with_router(
        &control,
        &mock_url,
        &[("arch", "mock-architect"), ("rev", "mock-reviewer")],
        "mock-router",
    )
    .await;
    let admin = ActorId::new("admin");
    let alice = ActorId::new("alice");
    control
        .create_actor(
            &admin,
            CreateActorRequest {
                parent_gen_id: control.snapshot().gen_id,
                reason: "add alice".to_string(),
                id: alice.clone(),
                display_name: "Alice".to_string(),
                profile: "Owner".to_string(),
                debounce_ms: 0,
                disabled: false,
                managed_agent: None,
            },
        )
        .expect("alice");
    control
        .create_actor(
            &admin,
            CreateActorRequest {
                parent_gen_id: control.snapshot().gen_id,
                reason: "add architect".to_string(),
                id: ActorId::new("architect"),
                display_name: "Architect".to_string(),
                profile: "Builder".to_string(),
                debounce_ms: 0,
                disabled: false,
                managed_agent: Some(UpsertManagedAgentInput {
                    soul: "Run commands cleanly.".to_string(),
                    model_profile_id: Some("arch".to_string()),
                    capability_domains: std::collections::BTreeSet::from([
                        "shell".to_string(),
                        "history".to_string(),
                    ]),
                }),
            },
        )
        .expect("architect");
    control
        .create_actor(
            &admin,
            CreateActorRequest {
                parent_gen_id: control.snapshot().gen_id,
                reason: "add reviewer".to_string(),
                id: ActorId::new("reviewer"),
                display_name: "Reviewer".to_string(),
                profile: "Reviewer".to_string(),
                debounce_ms: 0,
                disabled: false,
                managed_agent: Some(UpsertManagedAgentInput {
                    soul: "Inspect execution statuses.".to_string(),
                    model_profile_id: Some("rev".to_string()),
                    capability_domains: std::collections::BTreeSet::from(["history".to_string()]),
                }),
            },
        )
        .expect("reviewer");

    let ws = control
        .create_workspace(
            &admin,
            CreateWorkspaceRequest {
                id: None,
                project_id: None,
                name: "backend".to_string(),
                root_path: ws_root.display().to_string(),
            },
        )
        .expect("ws");
    let room = control
        .create_room(
            &admin,
            CreateRoomRequest {
                id: Some(RoomId::new("room-c")),
                title: "Scenario C".to_string(),
                max_concurrent_turns: None,
            },
        )
        .expect("room");
    control
        .append_room_events(
            &admin,
            &room.id,
            vec![
                RoomEventKind::WorkspaceAttached {
                    workspace_id: ws.id,
                    alias: "backend".to_string(),
                },
                RoomEventKind::ParticipantAdded {
                    target_actor_id: alice.clone(),
                },
                RoomEventKind::ParticipantAdded {
                    target_actor_id: ActorId::new("architect"),
                },
                RoomEventKind::ParticipantAdded {
                    target_actor_id: ActorId::new("reviewer"),
                },
            ],
        )
        .await
        .expect("setup");

    mock.wait_for_captured("mock-architect", 1, Duration::from_secs(3))
        .await;
    mock.wait_for_captured("mock-reviewer", 1, Duration::from_secs(3))
        .await;

    control
        .append_room_events(
            &alice,
            &room.id,
            vec![RoomEventKind::MessagePosted {
                message_id: "msg_slow".into(),
                content: "Run slow suite".to_string(),
                in_reply_to: None,
            }],
        )
        .await
        .expect("ask slow suite");

    // Foreground budget expires at ~120ms and architect posts interim notice while sleep 0.45 is still running.
    wait_for_event(&control, &room.id, Duration::from_secs(3), |ev| {
        matches!(
            &ev.kind,
            RoomEventKind::MessagePosted { content, .. } if content == "Suite running in background"
        )
    })
    .await;

    // Concurrent reviewer turn runs while architect's background shell is still in progress.
    control
        .append_room_events(
            &alice,
            &room.id,
            vec![RoomEventKind::MessagePosted {
                message_id: "msg_rev_ping".into(),
                content: "Check status while shell runs".to_string(),
                in_reply_to: None,
            }],
        )
        .await
        .expect("ping reviewer");

    wait_for_event(&control, &room.id, Duration::from_secs(3), |ev| {
        matches!(
            &ev.kind,
            RoomEventKind::MessagePosted { content, .. }
                if content == "Reviewer answered concurrently"
        )
    })
    .await;
    wait_for_event(&control, &room.id, Duration::from_secs(5), |ev| {
        matches!(
            &ev.kind,
            RoomEventKind::MessagePosted { content, .. } if content == "Suite finished: bg-suite-ok"
        )
    })
    .await;

    // Now start long sleep 30 and cancel it via HTTP POST /v1/executions/{id}/cancel.
    control
        .append_room_events(
            &alice,
            &room.id,
            vec![RoomEventKind::MessagePosted {
                message_id: "msg_sleep30".into(),
                content: "Start sleep 30".to_string(),
                in_reply_to: None,
            }],
        )
        .await
        .expect("ask sleep 30");

    let start_sleep_ev = wait_for_event(&control, &room.id, Duration::from_secs(3), |ev| {
        matches!(
            &ev.kind,
            RoomEventKind::ExecutionStarted { action_id, mode, .. }
                if action_id == "shell__run" && *mode == fathom_protocol::ExecutionMode::Detach
        )
    })
    .await;
    let sleep_exec_id = match start_sleep_ev.kind {
        RoomEventKind::ExecutionStarted { execution_id, .. } => execution_id,
        _ => unreachable!(),
    };

    let cancel_start = std::time::Instant::now();
    let cancel_resp: fathom_protocol::CancelExecutionResponse = reqwest::Client::new()
        .post(format!("{base_url}/v1/executions/{sleep_exec_id}/cancel"))
        .bearer_auth(&admin_token)
        .send()
        .await
        .expect("cancel request")
        .json()
        .await
        .expect("cancel json");
    assert!(cancel_resp.canceled);
    assert_eq!(cancel_resp.execution.status, ExecutionStatus::Canceled);
    assert!(
        cancel_start.elapsed() < Duration::from_secs(2),
        "cancellation must be prompt"
    );

    wait_for_event(&control, &room.id, Duration::from_secs(3), |ev| {
        matches!(
            &ev.kind,
            RoomEventKind::ExecutionCanceled { execution_id, .. } if execution_id == &sleep_exec_id
        )
    })
    .await;

    let friction = control
        .list_memory_inbox(&admin, &MemoryId::new(SYSTEM_FRICTION_MEMORY_ID), false)
        .expect("friction inbox");
    assert!(friction.iter().any(|item| {
        item.content.contains("execution_canceled")
            && item.metadata_json.contains(sleep_exec_id.as_str())
    }));

    server_task.abort();
}

#[tokio::test]
async fn kv_cache_prefix_byte_equality_contract_delta_reattach_and_privacy_rebuild() {
    let dir = tempdir().expect("tempdir");
    let ws1_root = dir.path().join("backend_v1");
    let ws2_root = dir.path().join("backend_v2");
    std::fs::create_dir_all(&ws1_root).expect("create ws1");
    std::fs::create_dir_all(&ws2_root).expect("create ws2");
    std::fs::write(ws1_root.join("AGENTS.md"), "BACKEND_V1_ROOT").expect("ws1 AGENTS");
    std::fs::write(ws1_root.join("marker.txt"), "MARKER_V1").expect("ws1 marker");
    std::fs::write(ws2_root.join("AGENTS.md"), "BACKEND_V2_ROOT").expect("ws2 AGENTS");
    std::fs::write(ws2_root.join("marker.txt"), "MARKER_V2").expect("ws2 marker");

    let (mock_url, mock) = MockResponsesServer::start().await;
    mock.enqueue(
        "mock-architect",
        vec![
            MockStep::pass(), // Turn 1 (join)
            MockStep::pass(), // Turn 2 (after ConfigGeneration delta)
            MockStep::tool(
                "filesystem__read",
                json!({ "path": "workspace://backend/marker.txt" }),
            ), // Turn 3 Step 1
            MockStep::tool(
                "room__post_message",
                json!({ "content": "marker read done" }),
            ), // Turn 3 Step 2
            MockStep::pass(), // Turn 4 (after bob joins -> privacy rebuild)
        ],
    );

    let started = start_server(ServerOptions::new(
        dir.path().join("fathom.db"),
        "127.0.0.1:0".parse().expect("addr"),
    ))
    .await
    .expect("start server");
    let control = started.control.clone();
    let server_task = tokio::spawn(async move {
        let _ = started.run().await;
    });

    configure_mock_models(&control, &mock_url, &[("arch", "mock-architect")]).await;
    let admin = ActorId::new("admin");
    let alice = ActorId::new("alice");
    let bob = ActorId::new("bob");
    control
        .create_actor(
            &admin,
            CreateActorRequest {
                parent_gen_id: control.snapshot().gen_id,
                reason: "alice".to_string(),
                id: alice.clone(),
                display_name: "Alice".to_string(),
                profile: "Owner".to_string(),
                debounce_ms: 0,
                disabled: false,
                managed_agent: None,
            },
        )
        .expect("alice");
    control
        .create_actor(
            &admin,
            CreateActorRequest {
                parent_gen_id: control.snapshot().gen_id,
                reason: "bob".to_string(),
                id: bob.clone(),
                display_name: "Bob".to_string(),
                profile: "Teammate".to_string(),
                debounce_ms: 0,
                disabled: false,
                managed_agent: None,
            },
        )
        .expect("bob");
    control
        .create_actor(
            &admin,
            CreateActorRequest {
                parent_gen_id: control.snapshot().gen_id,
                reason: "architect".to_string(),
                id: ActorId::new("architect"),
                display_name: "Architect".to_string(),
                profile: "Systems".to_string(),
                debounce_ms: 0,
                disabled: false,
                managed_agent: Some(UpsertManagedAgentInput {
                    soul: "INITIAL_SOUL_V1".to_string(),
                    model_profile_id: Some("arch".to_string()),
                    capability_domains: std::collections::BTreeSet::from(
                        ["filesystem".to_string()],
                    ),
                }),
            },
        )
        .expect("architect");

    let priv_mem = MemoryId::new("mem:alice:private");
    control
        .create_memory_store(
            &admin,
            CreateMemoryStoreRequest {
                id: priv_mem.clone(),
                name: "Alice Private".to_string(),
                purpose: "Sole external actor memory".to_string(),
                readers: MemoryReaders::AllManagedAgents,
                room_condition: RoomVisibilityRule::OnlyWhenSoleExternalActor {
                    actor_id: alice.clone(),
                },
                max_entries: 10,
                max_bytes: 4096,
            },
        )
        .expect("priv store");
    control
        .upsert_memory_curated(
            &admin,
            UpsertMemoryCuratedRequest {
                memory_id: priv_mem,
                entry_key: "pin".to_string(),
                content: "ALICE_PRIVATE_SECRET_7744".to_string(),
            },
        )
        .expect("priv entry");

    let ws1 = control
        .create_workspace(
            &admin,
            CreateWorkspaceRequest {
                id: None,
                project_id: None,
                name: "backend-v1".to_string(),
                root_path: ws1_root.display().to_string(),
            },
        )
        .expect("ws1");
    let ws2 = control
        .create_workspace(
            &admin,
            CreateWorkspaceRequest {
                id: None,
                project_id: None,
                name: "backend-v2".to_string(),
                root_path: ws2_root.display().to_string(),
            },
        )
        .expect("ws2");

    let room = control
        .create_room(
            &admin,
            CreateRoomRequest {
                id: Some(RoomId::new("room-kv")),
                title: "KV Cache Test".to_string(),
                max_concurrent_turns: None,
            },
        )
        .expect("room");
    control
        .append_room_events(
            &admin,
            &room.id,
            vec![
                RoomEventKind::WorkspaceAttached {
                    workspace_id: ws1.id.clone(),
                    alias: "backend".to_string(),
                },
                RoomEventKind::ParticipantAdded {
                    target_actor_id: alice.clone(),
                },
                RoomEventKind::ParticipantAdded {
                    target_actor_id: ActorId::new("architect"),
                },
            ],
        )
        .await
        .expect("setup batch");

    mock.wait_for_captured("mock-architect", 1, Duration::from_secs(3))
        .await;
    let req1 = mock.captured_for("mock-architect")[0].clone();
    assert!(req1.to_string().contains("BACKEND_V1_ROOT"));
    assert!(req1.to_string().contains("ALICE_PRIVATE_SECRET_7744"));

    // Turn 2: commit ConfigGeneration updating global instructions + architect soul.
    let snap = control.snapshot();
    let mut payload2 = snap.payload.clone();
    payload2.global.instructions = "UPDATED_GLOBAL_RULE_V2".to_string();
    payload2
        .managed_agents
        .get_mut(&ActorId::new("architect"))
        .expect("arch agent")
        .soul = "UPDATED_SOUL_V2".to_string();
    control
        .commit_config_generation(
            &admin,
            CommitConfigGenerationRequest {
                parent_gen_id: snap.gen_id,
                reason: "test ContractDelta".to_string(),
                payload: payload2,
            },
        )
        .expect("commit config v2");

    control
        .append_room_events(
            &alice,
            &room.id,
            vec![RoomEventKind::MessagePosted {
                message_id: "msg_t2".into(),
                content: "turn 2 check".to_string(),
                in_reply_to: None,
            }],
        )
        .await
        .expect("turn 2");

    mock.wait_for_captured("mock-architect", 2, Duration::from_secs(3))
        .await;
    let req2 = mock.captured_for("mock-architect")[1].clone();
    assert_eq!(req2["tools"], req1["tools"]);
    let req1_input = req1["input"].as_array().expect("req1 input");
    let req2_input = req2["input"].as_array().expect("req2 input");
    assert_eq!(req1_input[0]["role"], "system");
    assert_ne!(req1_input[1]["role"], "system");
    assert_eq!(
        req2_input[0], req1_input[0],
        "single stable system prefix MUST remain byte-identical across ContractDeltas"
    );
    let req2_tail = req2["input"]
        .as_array()
        .and_then(|arr| arr.last())
        .map(Value::to_string)
        .unwrap_or_default();
    assert!(req2_tail.contains("UPDATED_GLOBAL_RULE_V2"));
    assert!(req2_tail.contains("UPDATED_SOUL_V2"));

    // Turn 3: Detach ws1 and attach ws2 under same alias `backend`.
    control
        .append_room_events(
            &alice,
            &room.id,
            vec![
                RoomEventKind::WorkspaceDetached {
                    workspace_id: ws1.id,
                    alias: "backend".to_string(),
                },
                RoomEventKind::WorkspaceAttached {
                    workspace_id: ws2.id,
                    alias: "backend".to_string(),
                },
                RoomEventKind::MessagePosted {
                    message_id: "msg_t3".into(),
                    content: "read marker".to_string(),
                    in_reply_to: None,
                },
            ],
        )
        .await
        .expect("reattach batch");

    wait_for_event(&control, &room.id, Duration::from_secs(3), |ev| {
        matches!(
            &ev.kind,
            RoomEventKind::MessagePosted { content, .. } if content == "marker read done"
        )
    })
    .await;
    mock.wait_for_captured("mock-architect", 4, Duration::from_secs(3))
        .await;
    let req3_after_read = mock.captured_for("mock-architect")[3].to_string();
    assert!(req3_after_read.contains("BACKEND_V2_ROOT"));
    assert!(req3_after_read.contains("MARKER_V2"));
    assert!(!req3_after_read.contains("MARKER_V1"));

    // Turn 4: Add second external actor `bob` -> PromptEpoch MUST rebuild and purge Alice's private secret.
    control
        .append_room_events(
            &alice,
            &room.id,
            vec![
                RoomEventKind::ParticipantAdded {
                    target_actor_id: bob,
                },
                RoomEventKind::MessagePosted {
                    message_id: "msg_t4".into(),
                    content: "bob joined".to_string(),
                    in_reply_to: None,
                },
            ],
        )
        .await
        .expect("add bob");

    mock.wait_for_captured("mock-architect", 5, Duration::from_secs(3))
        .await;
    let req4 = mock.captured_for("mock-architect")[4].to_string();
    assert!(
        !req4.contains("ALICE_PRIVATE_SECRET_7744"),
        "private memory must be completely purged from prompt once second external actor joins"
    );

    server_task.abort();
}

#[ignore = "requires live local oMLX server on http://127.0.0.1:8000 and OMLX_API_KEY"]
#[tokio::test]
async fn live_omlx_multi_actor_room_scenario() {
    ensure_omlx_api_key_loaded();

    let dir = tempdir().expect("tempdir");
    let ws_root = dir.path().join("demo");
    std::fs::create_dir_all(&ws_root).expect("create demo ws");
    std::fs::write(
        ws_root.join("AGENTS.md"),
        "Demo workspace: always verify answers from actual files using filesystem__read.",
    )
    .expect("write AGENTS.md");
    std::fs::write(ws_root.join("secret_code.txt"), "HARLEQUIN-4242\n").expect("write marker");

    let mut opts = ServerOptions::new(
        dir.path().join("fathom.db"),
        "127.0.0.1:0".parse().expect("addr"),
    );
    opts.foreground_wait_budget = Duration::from_secs(30);
    let started = start_server(opts).await.expect("start server");
    let control = started.control.clone();
    let server_task = tokio::spawn(async move {
        let _ = started.run().await;
    });

    let admin = ActorId::new("admin");
    let alice = ActorId::new("alice");
    let architect = ActorId::new("architect");
    let reviewer = ActorId::new("reviewer");

    control
        .create_actor(
            &admin,
            CreateActorRequest {
                parent_gen_id: control.snapshot().gen_id,
                reason: "add alice".to_string(),
                id: alice.clone(),
                display_name: "Alice".to_string(),
                profile: "Requester".to_string(),
                debounce_ms: 0,
                disabled: false,
                managed_agent: None,
            },
        )
        .expect("alice");
    control
        .create_actor(
            &admin,
            CreateActorRequest {
                parent_gen_id: control.snapshot().gen_id,
                reason: "add architect".to_string(),
                id: architect.clone(),
                display_name: "Architect".to_string(),
                profile: "Workspace engineer".to_string(),
                debounce_ms: 0,
                disabled: false,
                managed_agent: Some(UpsertManagedAgentInput {
                    soul: "Be concise. Always use tools directly (`filesystem__read`, `room__post_message`, `room__pass`). Never guess file contents.".to_string(),
                    model_profile_id: None,
                    capability_domains: std::collections::BTreeSet::from([
                        "filesystem".to_string(),
                        "history".to_string(),
                    ]),
                }),
            },
        )
        .expect("architect");
    control
        .create_actor(
            &admin,
            CreateActorRequest {
                parent_gen_id: control.snapshot().gen_id,
                reason: "add reviewer".to_string(),
                id: reviewer.clone(),
                display_name: "Reviewer".to_string(),
                profile: "Verifier".to_string(),
                debounce_ms: 0,
                disabled: false,
                managed_agent: Some(UpsertManagedAgentInput {
                    soul: "Be concise. On initial join call `room__pass`. When `@architect` sends you a verification code, confirm receipt using `room__post_message` mentioning `@alice`.".to_string(),
                    model_profile_id: None,
                    capability_domains: std::collections::BTreeSet::from(["history".to_string()]),
                }),
            },
        )
        .expect("reviewer");

    let ws = control
        .create_workspace(
            &admin,
            CreateWorkspaceRequest {
                id: None,
                project_id: None,
                name: "demo".to_string(),
                root_path: ws_root.display().to_string(),
            },
        )
        .expect("ws");
    let room = control
        .create_room(
            &admin,
            CreateRoomRequest {
                id: Some(RoomId::new("live-room")),
                title: "Live oMLX Room".to_string(),
                max_concurrent_turns: None,
            },
        )
        .expect("room");

    control
        .append_room_events(
            &alice,
            &room.id,
            vec![
                RoomEventKind::WorkspaceAttached {
                    workspace_id: ws.id,
                    alias: "demo".to_string(),
                },
                RoomEventKind::ParticipantAdded {
                    target_actor_id: alice.clone(),
                },
                RoomEventKind::ParticipantAdded {
                    target_actor_id: architect.clone(),
                },
                RoomEventKind::ParticipantAdded {
                    target_actor_id: reviewer.clone(),
                },
                RoomEventKind::MessagePosted {
                    message_id: "msg_live_1".into(),
                    content: "Read `workspace://demo/secret_code.txt` via `filesystem__read`, then post the exact code string addressing `@reviewer` using `room__post_message`.".to_string(),
                    in_reply_to: None,
                },
            ],
        )
        .await
        .expect("live batch");

    wait_for_event(&control, &room.id, Duration::from_secs(60), |ev| {
        matches!(
            &ev.kind,
            RoomEventKind::MessagePosted { content, .. }
                if ev.actor_id == architect && content.contains("HARLEQUIN-4242")
        )
    })
    .await;

    // Wait briefly so reviewer also settles cleanly on the handed-off message.
    let _ = tokio::time::timeout(
        Duration::from_secs(30),
        wait_for_event(&control, &room.id, Duration::from_secs(30), |ev| {
            matches!(
                &ev.kind,
                RoomEventKind::MessagePosted { content, .. }
                    if ev.actor_id == reviewer && !content.is_empty()
            )
        }),
    )
    .await;

    let events = control
        .list_room_events(&admin, &room.id, 0, 200)
        .expect("events");
    assert!(events.iter().any(|e| matches!(
        &e.kind,
        RoomEventKind::ExecutionFinished {
            status: ExecutionStatus::Succeeded,
            ..
        }
    )));

    let friction = control
        .list_memory_inbox(&admin, &MemoryId::new(SYSTEM_FRICTION_MEMORY_ID), false)
        .expect("friction");
    assert!(
        friction.is_empty(),
        "live oMLX run recorded unexpected friction: {friction:#?}"
    );

    server_task.abort();
}

#[tokio::test]
async fn compaction_manual_rolling_summary_persists_across_restart_and_skips_peer_timelines() {
    let dir = tempdir().expect("tempdir");
    let ws_root = dir.path().join("backend");
    std::fs::create_dir_all(&ws_root).expect("create ws dir");
    std::fs::write(ws_root.join("note.txt"), "PONG_SPEC_V1\n").expect("write note");

    let (mock_url, mock) = MockResponsesServer::start().await;
    mock.enqueue(
        "mock-architect",
        vec![
            MockStep::pass(),
            MockStep::tool(
                "filesystem__read",
                json!({ "path": "workspace://backend/note.txt" }),
            ),
            MockStep::tool(
                "room__post_message",
                json!({ "content": "Read note.txt" }),
            ),
            MockStep::text(
                "### Goals & Decisions\nKeep workspace://backend/note.txt PONG_SPEC_V1.\n\n### Work Completed & Artifacts\nRead workspace://backend/note.txt.\n\n### Active Tasks & Handoffs\nAwaiting follow-up.\n\n### Open Questions & Key References\nworkspace://backend/note.txt",
            ),
            MockStep::tool(
                "room__post_message",
                json!({ "content": "Post-compact reply" }),
            ),
        ],
    );
    mock.enqueue(
        "mock-reviewer",
        vec![
            MockStep::pass(),
            MockStep::tool(
                "room__post_message",
                json!({ "content": "Reviewer saw msg2" }),
            ),
        ],
    );
    let compact_router = MockStep::dynamic(|body| {
        let prompt = body["input"][1]["content"][0]["text"]
            .as_str()
            .unwrap_or_default();
        let last_line = prompt.lines().last().unwrap_or_default();
        if last_line.contains("Please read backend/note.txt first") {
            MockStep::text(r#"{"wake":["architect"]}"#)
        } else if last_line.contains("Follow-up after compaction") {
            MockStep::text(r#"{"wake":["architect","reviewer"]}"#)
        } else {
            MockStep::text(r#"{"wake":[]}"#)
        }
    });
    mock.enqueue("mock-router", vec![compact_router; 6]);

    let started = start_server(ServerOptions::new(
        dir.path().join("fathom.db"),
        "127.0.0.1:0".parse().expect("addr"),
    ))
    .await
    .expect("start server");
    let addr = started.addr;
    let admin_token = started
        .bootstrap_admin_token
        .clone()
        .expect("bootstrap admin token");
    let control = started.control.clone();
    let server_task = tokio::spawn(async move {
        let _ = started.run().await;
    });

    configure_mock_models_with_router(
        &control,
        &mock_url,
        &[
            ("architect-profile", "mock-architect"),
            ("reviewer-profile", "mock-reviewer"),
        ],
        "mock-router",
    )
    .await;

    let admin = ActorId::new("admin");
    let alice = ActorId::new("alice");
    let architect = ActorId::new("architect");
    let reviewer = ActorId::new("reviewer");

    control
        .create_actor(
            &admin,
            CreateActorRequest {
                parent_gen_id: control.snapshot().gen_id,
                reason: "add alice".to_string(),
                id: alice.clone(),
                display_name: "Alice".to_string(),
                profile: "Owner".to_string(),
                debounce_ms: 0,
                disabled: false,
                managed_agent: None,
            },
        )
        .expect("alice");
    control
        .create_actor(
            &admin,
            CreateActorRequest {
                parent_gen_id: control.snapshot().gen_id,
                reason: "add architect".to_string(),
                id: architect.clone(),
                display_name: "Architect".to_string(),
                profile: "Systems".to_string(),
                debounce_ms: 0,
                disabled: false,
                managed_agent: Some(UpsertManagedAgentInput {
                    soul: "Compact cleanly.".to_string(),
                    model_profile_id: Some("architect-profile".to_string()),
                    capability_domains: std::collections::BTreeSet::from(
                        ["filesystem".to_string()],
                    ),
                }),
            },
        )
        .expect("architect");
    control
        .create_actor(
            &admin,
            CreateActorRequest {
                parent_gen_id: control.snapshot().gen_id,
                reason: "add reviewer".to_string(),
                id: reviewer.clone(),
                display_name: "Reviewer".to_string(),
                profile: "Reviewer".to_string(),
                debounce_ms: 0,
                disabled: false,
                managed_agent: Some(UpsertManagedAgentInput {
                    soul: "Pass until addressed.".to_string(),
                    model_profile_id: Some("reviewer-profile".to_string()),
                    capability_domains: std::collections::BTreeSet::new(),
                }),
            },
        )
        .expect("reviewer");

    let priv_mem = MemoryId::new("mem:alice:private_compact");
    control
        .create_memory_store(
            &admin,
            CreateMemoryStoreRequest {
                id: priv_mem.clone(),
                name: "Alice Secret".to_string(),
                purpose: "Must never enter compaction summary".to_string(),
                readers: MemoryReaders::AllManagedAgents,
                room_condition: RoomVisibilityRule::OnlyWhenSoleExternalActor {
                    actor_id: alice.clone(),
                },
                max_entries: 16,
                max_bytes: 4096,
            },
        )
        .expect("priv store");
    control
        .upsert_memory_curated(
            &admin,
            UpsertMemoryCuratedRequest {
                memory_id: priv_mem,
                entry_key: "pin".to_string(),
                content: "ALICE_PRIVATE_SECRET_9999".to_string(),
            },
        )
        .expect("curated");

    let ws = control
        .create_workspace(
            &admin,
            CreateWorkspaceRequest {
                id: None,
                project_id: None,
                name: "backend".to_string(),
                root_path: ws_root.display().to_string(),
            },
        )
        .expect("ws");
    let room = control
        .create_room(
            &admin,
            CreateRoomRequest {
                id: Some(RoomId::new("room-compact-manual")),
                title: "Compact Manual".to_string(),
                max_concurrent_turns: None,
            },
        )
        .expect("room");

    control
        .append_room_events(
            &alice,
            &room.id,
            vec![
                RoomEventKind::WorkspaceAttached {
                    workspace_id: ws.id,
                    alias: "backend".to_string(),
                },
                RoomEventKind::ParticipantAdded {
                    target_actor_id: alice.clone(),
                },
                RoomEventKind::ParticipantAdded {
                    target_actor_id: architect.clone(),
                },
                RoomEventKind::ParticipantAdded {
                    target_actor_id: reviewer.clone(),
                },
            ],
        )
        .await
        .expect("setup batch");

    mock.wait_for_captured("mock-architect", 1, Duration::from_secs(3))
        .await;
    mock.wait_for_captured("mock-reviewer", 1, Duration::from_secs(3))
        .await;

    control
        .append_room_events(
            &alice,
            &room.id,
            vec![RoomEventKind::MessagePosted {
                message_id: "msg_pre_compact".into(),
                content: "Please read backend/note.txt first".to_string(),
                in_reply_to: None,
            }],
        )
        .await
        .expect("post msg1");

    wait_for_event(&control, &room.id, Duration::from_secs(3), |ev| {
        matches!(
            &ev.kind,
            RoomEventKind::MessagePosted { content, .. } if content == "Read note.txt"
        )
    })
    .await;

    // Update global instructions so a StructuralDelta enters architect's timeline before compaction.
    let mut next_payload = control.snapshot().payload.clone();
    next_payload.global.instructions = "GLOBAL_DELTA_SHOULD_NOT_COMPACT".to_string();
    control
        .commit_config_generation(
            &admin,
            CommitConfigGenerationRequest {
                parent_gen_id: control.snapshot().gen_id,
                reason: "global update before compact".to_string(),
                payload: next_payload,
            },
        )
        .expect("commit global update");

    // Trigger manual compaction over public HTTP POST /v1/rooms/{id}/compact.
    let http = reqwest::Client::new();
    let resp = http
        .post(format!("http://{addr}/v1/rooms/{}/compact", room.id))
        .bearer_auth(&admin_token)
        .json(&CompactRoomRequest {
            actor_ids: vec![architect.clone()],
            focus: Some("preserve note.txt".to_string()),
        })
        .send()
        .await
        .expect("compact http call");
    assert_eq!(resp.status(), StatusCode::ACCEPTED);
    let compact_body: CompactRoomResponse = resp.json().await.expect("compact response json");
    assert_eq!(compact_body.targeted_actors, vec![architect.clone()]);

    let compacted_ev = wait_for_event(&control, &room.id, Duration::from_secs(3), |ev| {
        matches!(
            &ev.kind,
            RoomEventKind::AgentCompacted {
                agent_id,
                trigger: CompactionTrigger::Manual,
                fallback_drop: false,
                ..
            } if agent_id == &architect
        )
    })
    .await;
    let compacted_through_seq = match &compacted_ev.kind {
        RoomEventKind::AgentCompacted {
            compacted_through_seq,
            ..
        } => *compacted_through_seq,
        _ => unreachable!(),
    };

    mock.wait_for_captured("mock-architect", 4, Duration::from_secs(3))
        .await;
    let summarizer_req = &mock.captured_for("mock-architect")[3];
    assert!(
        summarizer_req.get("tools").is_none(),
        "summarizer request must omit tools"
    );
    assert!(
        summarizer_req.get("tool_choice").is_none(),
        "summarizer request must omit tool_choice"
    );
    let summarizer_text = summarizer_req.to_string();
    assert!(summarizer_text.contains("preserve note.txt"));
    assert!(summarizer_text.contains("Please read backend/note.txt first"));
    assert!(
        !summarizer_text.contains("ALICE_PRIVATE_SECRET_9999"),
        "private memory must never leak into summarizer input"
    );
    assert!(
        !summarizer_text.contains("GLOBAL_DELTA_SHOULD_NOT_COMPACT"),
        "structural contract deltas must be filtered from summarizer input"
    );

    // Send follow-up message targeting both architect and reviewer.
    control
        .append_room_events(
            &alice,
            &room.id,
            vec![RoomEventKind::MessagePosted {
                message_id: "msg_post_compact".into(),
                content: "Follow-up after compaction".to_string(),
                in_reply_to: None,
            }],
        )
        .await
        .expect("post msg2");

    wait_for_event(&control, &room.id, Duration::from_secs(3), |ev| {
        matches!(
            &ev.kind,
            RoomEventKind::MessagePosted { content, .. } if content == "Post-compact reply"
        )
    })
    .await;
    wait_for_event(&control, &room.id, Duration::from_secs(3), |ev| {
        matches!(
            &ev.kind,
            RoomEventKind::MessagePosted { content, .. } if content == "Reviewer saw msg2"
        )
    })
    .await;

    let arch_req_after = mock.captured_for("mock-architect")[4].to_string();
    assert!(arch_req_after.contains("Compacted History Summary"));
    assert!(arch_req_after.contains("PONG_SPEC_V1"));
    assert!(arch_req_after.contains("GLOBAL_DELTA_SHOULD_NOT_COMPACT"));
    assert!(arch_req_after.contains("ALICE_PRIVATE_SECRET_9999"));
    assert!(arch_req_after.contains("Follow-up after compaction"));
    assert!(!arch_req_after.contains("Please read backend/note.txt first"));

    // Peer reviewer must NOT have received AgentCompacted in its prompt or woken on it.
    let rev_reqs = mock.captured_for("mock-reviewer");
    assert_eq!(rev_reqs.len(), 2);
    assert!(!rev_reqs[1].to_string().contains("agent_compacted"));
    assert!(
        !rev_reqs[1]
            .to_string()
            .contains("Compacted History Summary")
    );

    // Verify SQLite checkpoint persistence and clean restart hydration via PromptEpoch::initialize.
    let checkpoint = control
        .get_prompt_checkpoint(&room.id, &architect)
        .expect("get checkpoint")
        .expect("checkpoint persisted");
    assert_eq!(checkpoint.compacted_through_seq, compacted_through_seq);
    assert_eq!(checkpoint.trigger, CompactionTrigger::Manual);

    let registry = CapabilityDomainRegistry::build_default_registry(control.clone());
    let restarted_epoch =
        PromptEpoch::initialize(&control, &registry, &room.id, &architect).expect("rehydrate");
    let rehydrated_str = restarted_epoch
        .render_items(None, &[])
        .into_iter()
        .map(|item| match item {
            PromptItem::Message { content, .. } => content,
            PromptItem::FunctionCall {
                name, arguments, ..
            } => format!("{name}({arguments})"),
            PromptItem::FunctionCallOutput { output, .. } => output,
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(rehydrated_str.contains("Compacted History Summary"));
    assert!(rehydrated_str.contains("Follow-up after compaction"));
    assert!(!rehydrated_str.contains("Please read backend/note.txt first"));

    server_task.abort();
}

#[tokio::test]
async fn compaction_soft_idle_hard_budget_overflow_and_graceful_degradation() {
    let dir = tempdir().expect("tempdir");
    let (mock_url, mock) = MockResponsesServer::start().await;

    let started = start_server(ServerOptions::new(
        dir.path().join("fathom.db"),
        "127.0.0.1:0".parse().expect("addr"),
    ))
    .await
    .expect("start server");
    let addr = started.addr;
    let admin_token = started
        .bootstrap_admin_token
        .clone()
        .expect("bootstrap token");
    let control = started.control.clone();
    let server_task = tokio::spawn(async move {
        let _ = started.run().await;
    });

    // Small context window: 2_500, max_tokens: 500 -> usable=2_000, soft=1_440, hard=1_700, tail=360 (~1_080 bytes).
    let admin = ActorId::new("admin");
    let snap = control.snapshot();
    let mut payload = snap.payload.clone();
    payload.global.router_model_profile_id = None;
    payload.global.model_providers.insert(
        "mock-compact".to_string(),
        ModelProvider {
            id: "mock-compact".to_string(),
            api: ModelApi::OpenResponses,
            base_url: mock_url.clone(),
            api_key_env: None,
            catalog_provider: None,
        },
    );
    payload.global.model_profiles.insert(
        "small-compact".to_string(),
        ModelProfile {
            id: "small-compact".to_string(),
            provider_id: "mock-compact".to_string(),
            model: "mock-small".to_string(),
            temperature: None,
            max_tokens: Some(500),
            context_window: Some(2_500),
            reasoning_effort: None,
        },
    );
    control
        .commit_config_generation(
            &admin,
            CommitConfigGenerationRequest {
                parent_gen_id: snap.gen_id,
                reason: "register small-compact profile".to_string(),
                payload,
            },
        )
        .expect("commit small profile");

    let alice = ActorId::new("alice");
    let worker = ActorId::new("worker");
    control
        .create_actor(
            &admin,
            CreateActorRequest {
                parent_gen_id: control.snapshot().gen_id,
                reason: "add alice".to_string(),
                id: alice.clone(),
                display_name: "Alice".to_string(),
                profile: "User".to_string(),
                debounce_ms: 0,
                disabled: false,
                managed_agent: None,
            },
        )
        .expect("alice");
    control
        .create_actor(
            &admin,
            CreateActorRequest {
                parent_gen_id: control.snapshot().gen_id,
                reason: "add worker".to_string(),
                id: worker.clone(),
                display_name: "Worker".to_string(),
                profile: "Worker".to_string(),
                debounce_ms: 0,
                disabled: false,
                managed_agent: Some(UpsertManagedAgentInput {
                    soul: "Reply briefly.".to_string(),
                    model_profile_id: Some("small-compact".to_string()),
                    capability_domains: std::collections::BTreeSet::new(),
                }),
            },
        )
        .expect("worker");

    let room = control
        .create_room(
            &admin,
            CreateRoomRequest {
                id: Some(RoomId::new("room-triggers")),
                title: "Triggers".to_string(),
                max_concurrent_turns: None,
            },
        )
        .expect("room");

    mock.enqueue(
        "mock-small",
        vec![
            // Step 1: initial join wake
            MockStep::pass(),
            // Step 2: reply to alpha with real input_tokens=1500 >= soft_trigger(1440) -> triggers SoftIdle!
            MockStep::tool("room__post_message", json!({ "content": "Ack alpha" }))
                .with_usage(1_500, 0, 20),
            // Step 3: SoftIdle summarizer response
            MockStep::text("### Goals & Decisions\nAlpha compacted softly."),
        ],
    );

    control
        .append_room_events(
            &alice,
            &room.id,
            vec![
                RoomEventKind::ParticipantAdded {
                    target_actor_id: alice.clone(),
                },
                RoomEventKind::ParticipantAdded {
                    target_actor_id: worker.clone(),
                },
            ],
        )
        .await
        .expect("join room");
    mock.wait_for_captured("mock-small", 1, Duration::from_secs(3))
        .await;

    // 1) SoftIdle trigger via real usage.input_tokens >= 72%.
    let long_alpha = format!("alpha {}", "word ".repeat(180));
    control
        .append_room_events(
            &alice,
            &room.id,
            vec![RoomEventKind::MessagePosted {
                message_id: "msg_alpha".into(),
                content: long_alpha,
                in_reply_to: None,
            }],
        )
        .await
        .expect("post alpha");

    wait_for_event(&control, &room.id, Duration::from_secs(3), |ev| {
        matches!(
            &ev.kind,
            RoomEventKind::AgentCompacted {
                agent_id,
                trigger: CompactionTrigger::SoftIdle,
                fallback_drop: false,
                ..
            } if agent_id == &worker
        )
    })
    .await;

    // 2) Reactive Overflow recovery on 400 context_length_exceeded.
    mock.enqueue(
        "mock-small",
        vec![
            MockStep::http_error(
                StatusCode::BAD_REQUEST,
                r#"{"error":{"code":"context_length_exceeded","message":"maximum context length exceeded"}}"#,
            ),
            MockStep::text("### Goals & Decisions\nOverflow summary ok."),
            MockStep::tool(
                "room__post_message",
                json!({ "content": "Recovered from overflow" }),
            )
            .with_usage(400, 200, 20),
        ],
    );
    control
        .append_room_events(
            &alice,
            &room.id,
            vec![RoomEventKind::MessagePosted {
                message_id: "msg_beta".into(),
                content: "beta trigger overflow".to_string(),
                in_reply_to: None,
            }],
        )
        .await
        .expect("post beta");

    wait_for_event(&control, &room.id, Duration::from_secs(3), |ev| {
        matches!(
            &ev.kind,
            RoomEventKind::AgentCompacted {
                agent_id,
                trigger: CompactionTrigger::Overflow,
                fallback_drop: false,
                ..
            } if agent_id == &worker
        )
    })
    .await;
    wait_for_event(&control, &room.id, Duration::from_secs(3), |ev| {
        matches!(
            &ev.kind,
            RoomEventKind::MessagePosted { content, .. } if content == "Recovered from overflow"
        )
    })
    .await;

    // 3) HardBudget pre-turn compaction (>= 85% budget) when a large message pushes estimated tokens over 1700.
    let huge_hard_msg = format!("hard {}", "payload ".repeat(650)); // ~5200 bytes -> +1733 tokens
    mock.enqueue(
        "mock-small",
        vec![
            MockStep::text("### Goals & Decisions\nHard budget compacted preemptively."),
            MockStep::tool(
                "room__post_message",
                json!({ "content": "Handled after hard compaction" }),
            )
            .with_usage(350, 100, 20),
        ],
    );
    control
        .append_room_events(
            &alice,
            &room.id,
            vec![RoomEventKind::MessagePosted {
                message_id: "msg_hard".into(),
                content: huge_hard_msg,
                in_reply_to: None,
            }],
        )
        .await
        .expect("post huge_hard_msg");

    wait_for_event(&control, &room.id, Duration::from_secs(3), |ev| {
        matches!(
            &ev.kind,
            RoomEventKind::AgentCompacted {
                agent_id,
                trigger: CompactionTrigger::HardBudget,
                fallback_drop: false,
                ..
            } if agent_id == &worker
        )
    })
    .await;
    wait_for_event(&control, &room.id, Duration::from_secs(3), |ev| {
        matches!(
            &ev.kind,
            RoomEventKind::MessagePosted { content, .. } if content == "Handled after hard compaction"
        )
    })
    .await;

    // 4) Graceful degradation:
    // (a) Manual compaction summary error -> skips without data loss + records friction.
    let manual_before_count = control
        .list_room_events(&admin, &room.id, 0, 1000)
        .expect("events")
        .iter()
        .filter(|e| matches!(e.kind, RoomEventKind::AgentCompacted { .. }))
        .count();
    mock.enqueue(
        "mock-small",
        vec![MockStep::http_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "summarizer rejected manual prompt",
        )],
    );
    let http = reqwest::Client::new();
    let resp = http
        .post(format!("http://{addr}/v1/rooms/{}/compact", room.id))
        .bearer_auth(&admin_token)
        .json(&CompactRoomRequest {
            actor_ids: vec![worker.clone()],
            focus: None,
        })
        .send()
        .await
        .expect("manual compact");
    assert_eq!(resp.status(), StatusCode::ACCEPTED);

    // Wait for friction entry from manual failure.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        let friction = control
            .list_memory_inbox(&admin, &MemoryId::new(SYSTEM_FRICTION_MEMORY_ID), false)
            .expect("friction");
        if friction
            .iter()
            .any(|item| item.content.contains("trigger=manual"))
        {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for manual compaction friction: {friction:#?}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let manual_after_count = control
        .list_room_events(&admin, &room.id, 0, 1000)
        .expect("events")
        .iter()
        .filter(|e| matches!(e.kind, RoomEventKind::AgentCompacted { .. }))
        .count();
    assert_eq!(
        manual_before_count, manual_after_count,
        "failed manual compaction must NOT drop or emit AgentCompacted"
    );

    // (b) Overflow recovery when summarizer ALSO fails -> deterministic fallback_drop == true + friction.
    mock.enqueue(
        "mock-small",
        vec![
            MockStep::http_error(
                StatusCode::BAD_REQUEST,
                r#"{"error":{"code":"context_length_exceeded","message":"context window full"}}"#,
            ),
            MockStep::http_error(
                StatusCode::UNPROCESSABLE_ENTITY,
                "summarizer unavailable on overflow",
            ),
            MockStep::tool(
                "room__post_message",
                json!({ "content": "Survived via fallback drop" }),
            ),
        ],
    );
    control
        .append_room_events(
            &alice,
            &room.id,
            vec![RoomEventKind::MessagePosted {
                message_id: "msg_delta".into(),
                content: "trigger fallback drop".to_string(),
                in_reply_to: None,
            }],
        )
        .await
        .expect("post delta");

    wait_for_event(&control, &room.id, Duration::from_secs(3), |ev| {
        matches!(
            &ev.kind,
            RoomEventKind::AgentCompacted {
                agent_id,
                trigger: CompactionTrigger::Overflow,
                fallback_drop: true,
                ..
            } if agent_id == &worker
        )
    })
    .await;
    wait_for_event(&control, &room.id, Duration::from_secs(3), |ev| {
        matches!(
            &ev.kind,
            RoomEventKind::MessagePosted { content, .. } if content == "Survived via fallback drop"
        )
    })
    .await;

    let friction = control
        .list_memory_inbox(&admin, &MemoryId::new(SYSTEM_FRICTION_MEMORY_ID), false)
        .expect("friction");
    assert!(
        friction
            .iter()
            .any(|item| item.content.contains("trigger=overflow")),
        "expected overflow summary failure in friction inbox"
    );

    server_task.abort();
}

#[tokio::test]
async fn compaction_agent_self_triggered_room_compact() {
    let dir = tempdir().expect("tempdir");
    let (mock_url, mock) = MockResponsesServer::start().await;
    mock.enqueue(
        "mock-self",
        vec![
            MockStep::pass(),
            MockStep::tool("room__compact", json!({ "focus": "keep Pong rules" })),
            MockStep::text("### Goals & Decisions\nKeep Pong rules intact."),
            MockStep::tool(
                "room__post_message",
                json!({ "content": "Compacted and ready" }),
            ),
        ],
    );

    let started = start_server(ServerOptions::new(
        dir.path().join("fathom.db"),
        "127.0.0.1:0".parse().expect("addr"),
    ))
    .await
    .expect("start server");
    let control = started.control.clone();
    let server_task = tokio::spawn(async move {
        let _ = started.run().await;
    });

    configure_mock_models(&control, &mock_url, &[("self-profile", "mock-self")]).await;

    let admin = ActorId::new("admin");
    let alice = ActorId::new("alice");
    let agent = ActorId::new("organizer");

    control
        .create_actor(
            &admin,
            CreateActorRequest {
                parent_gen_id: control.snapshot().gen_id,
                reason: "add alice".to_string(),
                id: alice.clone(),
                display_name: "Alice".to_string(),
                profile: "User".to_string(),
                debounce_ms: 0,
                disabled: false,
                managed_agent: None,
            },
        )
        .expect("alice");
    control
        .create_actor(
            &admin,
            CreateActorRequest {
                parent_gen_id: control.snapshot().gen_id,
                reason: "add organizer".to_string(),
                id: agent.clone(),
                display_name: "Organizer".to_string(),
                profile: "Organizer".to_string(),
                debounce_ms: 0,
                disabled: false,
                managed_agent: Some(UpsertManagedAgentInput {
                    soul: "Compact cleanly.".to_string(),
                    model_profile_id: Some("self-profile".to_string()),
                    capability_domains: std::collections::BTreeSet::new(),
                }),
            },
        )
        .expect("organizer");

    let room = control
        .create_room(
            &admin,
            CreateRoomRequest {
                id: Some(RoomId::new("room-self-compact")),
                title: "Self Compact".to_string(),
                max_concurrent_turns: None,
            },
        )
        .expect("room");
    control
        .append_room_events(
            &alice,
            &room.id,
            vec![
                RoomEventKind::ParticipantAdded {
                    target_actor_id: alice.clone(),
                },
                RoomEventKind::ParticipantAdded {
                    target_actor_id: agent.clone(),
                },
            ],
        )
        .await
        .expect("join");
    mock.wait_for_captured("mock-self", 1, Duration::from_secs(3))
        .await;

    control
        .append_room_events(
            &alice,
            &room.id,
            vec![RoomEventKind::MessagePosted {
                message_id: "msg_self_1".into(),
                content: "Switch to next task after compacting Pong rules.".to_string(),
                in_reply_to: None,
            }],
        )
        .await
        .expect("post msg");

    wait_for_event(&control, &room.id, Duration::from_secs(3), |ev| {
        matches!(
            &ev.kind,
            RoomEventKind::AgentCompacted {
                agent_id,
                trigger: CompactionTrigger::SelfRequested,
                fallback_drop: false,
                ..
            } if agent_id == &agent
        )
    })
    .await;
    wait_for_event(&control, &room.id, Duration::from_secs(3), |ev| {
        matches!(
            &ev.kind,
            RoomEventKind::MessagePosted { content, .. } if content == "Compacted and ready"
        )
    })
    .await;

    let reqs = mock.captured_for("mock-self");
    assert_eq!(reqs.len(), 4);
    assert!(reqs[2].to_string().contains("keep Pong rules"));
    assert!(reqs[3].to_string().contains("Keep Pong rules intact."));

    server_task.abort();
}

fn ensure_omlx_api_key_loaded() {
    if std::env::var_os("OMLX_API_KEY").is_some() {
        return;
    }
    for candidate in [
        PathBuf::from(".env"),
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../.env"),
    ] {
        if let Some(val) = read_env_key(&candidate, "OMLX_API_KEY") {
            // SAFETY: test helper loads key before starting server tasks.
            unsafe {
                std::env::set_var("OMLX_API_KEY", val);
            }
            return;
        }
    }
}

fn read_env_key(path: &Path, target_key: &str) -> Option<String> {
    let raw = std::fs::read_to_string(path).ok()?;
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let clean = trimmed.strip_prefix("export ").unwrap_or(trimmed).trim();
        let (k, v) = clean.split_once('=')?;
        if k.trim() == target_key {
            let v = v.trim();
            let unquoted = if v.len() >= 2
                && ((v.starts_with('"') && v.ends_with('"'))
                    || (v.starts_with('\'') && v.ends_with('\'')))
            {
                &v[1..v.len() - 1]
            } else {
                v
            };
            if !unquoted.is_empty() {
                return Some(unquoted.to_string());
            }
        }
    }
    None
}

#[tokio::test]
async fn inline_12kb_cap_and_paging_never_retruncates_and_shell_keeps_tail() {
    let dir = tempdir().expect("tempdir");
    let ws_root = dir.path().join("backend");
    std::fs::create_dir_all(&ws_root).expect("create ws");

    let mut big_file = String::new();
    for _ in 0..45 {
        big_file.push_str(&"H".repeat(199));
        big_file.push('\n');
    }
    big_file.push_str("MIDDLE_CHUNK_MARKER\n");
    for _ in 0..45 {
        big_file.push_str(&"M".repeat(199));
        big_file.push('\n');
    }
    for _ in 0..30 {
        big_file.push_str(&"T".repeat(199));
        big_file.push('\n');
    }
    big_file.push_str("TAIL_FILE_MARKER\n");
    std::fs::write(ws_root.join("big.txt"), &big_file).expect("write big file");

    let (mock_url, mock) = MockResponsesServer::start().await;
    let shell_cmd = "awk 'BEGIN { for(i=0;i<600;i++) printf \"0123456789\"; printf \"\\nSHELL_HEAD_DONE\\n\"; for(i=0;i<1000;i++) printf \"ABCDEFGHIJ\"; printf \"\\n\"; for(i=0;i<800;i++) printf \"XYZ0123456\"; print \"\\nSHELL_TAIL_END_MARKER\" }'";
    mock.enqueue(
        "mock-arch-12kb",
        vec![
            MockStep::pass(),
            MockStep::tool(
                "filesystem__read",
                json!({ "path": "workspace://backend/big.txt" }),
            ),
            MockStep::dynamic(|body| {
                let last_out = body["input"]
                    .as_array()
                    .and_then(|arr| {
                        arr.iter().rev().find(|item| {
                            item.get("type").and_then(Value::as_str) == Some("function_call_output")
                        })
                    })
                    .expect("expected filesystem__read function_call_output");
                let exec_id = last_out["call_id"].as_str().expect("call_id");
                let output = last_out["output"].as_str().expect("output");
                assert!(
                    output.contains("offset=8192, limit=8192"),
                    "expected exact paging hint in truncated output: {output}"
                );
                assert!(
                    !output.contains("MIDDLE_CHUNK_MARKER"),
                    "omitted middle should not appear in truncated inline output"
                );
                MockStep::tool(
                    "history__read_execution",
                    json!({ "execution_id": exec_id, "stream": "result", "offset": 8192, "limit": 8192 }),
                )
            }),
            MockStep::tool(
                "shell__run",
                json!({ "path": "workspace://backend", "command": shell_cmd }),
            ),
            MockStep::tool(
                "room__post_message",
                json!({ "content": "paging_and_shell_tail_verified" }),
            ),
        ],
    );

    let started = start_server(ServerOptions::new(
        dir.path().join("fathom.db"),
        "127.0.0.1:0".parse().expect("addr"),
    ))
    .await
    .expect("start server");
    let control = started.control.clone();
    let server_task = tokio::spawn(async move {
        let _ = started.run().await;
    });

    configure_mock_models(&control, &mock_url, &[("arch-12kb", "mock-arch-12kb")]).await;
    let admin = ActorId::new("admin");
    let alice = ActorId::new("alice");
    let architect = ActorId::new("architect");
    control
        .create_actor(
            &admin,
            CreateActorRequest {
                parent_gen_id: control.snapshot().gen_id,
                reason: "add alice".to_string(),
                id: alice.clone(),
                display_name: "Alice".to_string(),
                profile: "Owner".to_string(),
                debounce_ms: 0,
                disabled: false,
                managed_agent: None,
            },
        )
        .expect("alice");
    control
        .create_actor(
            &admin,
            CreateActorRequest {
                parent_gen_id: control.snapshot().gen_id,
                reason: "add architect".to_string(),
                id: architect.clone(),
                display_name: "Architect".to_string(),
                profile: "Engineer".to_string(),
                debounce_ms: 0,
                disabled: false,
                managed_agent: Some(UpsertManagedAgentInput {
                    soul: "Inspect files and run commands.".to_string(),
                    model_profile_id: Some("arch-12kb".to_string()),
                    capability_domains: std::collections::BTreeSet::from([
                        "filesystem".to_string(),
                        "shell".to_string(),
                        "history".to_string(),
                    ]),
                }),
            },
        )
        .expect("architect");
    let ws = control
        .create_workspace(
            &admin,
            CreateWorkspaceRequest {
                id: None,
                project_id: None,
                name: "backend".to_string(),
                root_path: ws_root.display().to_string(),
            },
        )
        .expect("ws");
    let room = control
        .create_room(
            &admin,
            CreateRoomRequest {
                id: Some(RoomId::new("room-12kb")),
                title: "12KB Paging".to_string(),
                max_concurrent_turns: None,
            },
        )
        .expect("room");
    control
        .append_room_events(
            &alice,
            &room.id,
            vec![
                RoomEventKind::WorkspaceAttached {
                    workspace_id: ws.id,
                    alias: "backend".to_string(),
                },
                RoomEventKind::ParticipantAdded {
                    target_actor_id: alice.clone(),
                },
                RoomEventKind::ParticipantAdded {
                    target_actor_id: architect.clone(),
                },
            ],
        )
        .await
        .expect("setup");
    mock.wait_for_captured("mock-arch-12kb", 1, Duration::from_secs(3))
        .await;

    control
        .append_room_events(
            &alice,
            &room.id,
            vec![RoomEventKind::MessagePosted {
                message_id: "msg_12kb".into(),
                content: "Read big.txt and run shell output test".to_string(),
                in_reply_to: None,
            }],
        )
        .await
        .expect("post 12kb request");

    wait_for_event(&control, &room.id, Duration::from_secs(5), |ev| {
        matches!(
            &ev.kind,
            RoomEventKind::MessagePosted { content, .. }
                if content == "paging_and_shell_tail_verified"
        )
    })
    .await;

    let captured = mock.captured_for("mock-arch-12kb");
    assert_eq!(captured.len(), 5);

    let paging_out = captured[3]["input"]
        .as_array()
        .and_then(|arr| {
            arr.iter().rev().find(|item| {
                item.get("type").and_then(Value::as_str) == Some("function_call_output")
            })
        })
        .and_then(|item| item.get("output").and_then(Value::as_str))
        .expect("paging output");
    assert!(paging_out.contains("MIDDLE_CHUNK_MARKER"));
    assert!(!paging_out.contains("output truncated inline"));

    let shell_out = captured[4]["input"]
        .as_array()
        .and_then(|arr| {
            arr.iter().rev().find(|item| {
                item.get("type").and_then(Value::as_str) == Some("function_call_output")
            })
        })
        .and_then(|item| item.get("output").and_then(Value::as_str))
        .expect("shell output");
    assert!(shell_out.contains("offset=4096, limit=8192"));
    assert!(shell_out.contains("SHELL_TAIL_END_MARKER"));

    server_task.abort();
}

#[tokio::test]
async fn strict_tool_only_turn_contract_blocks_plain_text_leak_and_retries() {
    let dir = tempdir().expect("tempdir");
    let (mock_url, mock) = MockResponsesServer::start().await;
    mock.enqueue(
        "mock-strict",
        vec![
            MockStep::pass(),
            MockStep::text("LEAKED_DRAFT_MUST_NOT_POST"),
            MockStep::tool(
                "room__post_message",
                json!({ "content": "Proper tool reply" }),
            ),
            MockStep::text("LEAK_1"),
            MockStep::text("LEAK_2"),
            MockStep::text("LEAK_3"),
        ],
    );

    let started = start_server(ServerOptions::new(
        dir.path().join("fathom.db"),
        "127.0.0.1:0".parse().expect("addr"),
    ))
    .await
    .expect("start server");
    let control = started.control.clone();
    let server_task = tokio::spawn(async move {
        let _ = started.run().await;
    });

    configure_mock_models(&control, &mock_url, &[("strict-p", "mock-strict")]).await;
    let admin = ActorId::new("admin");
    let alice = ActorId::new("alice");
    let architect = ActorId::new("architect");
    control
        .create_actor(
            &admin,
            CreateActorRequest {
                parent_gen_id: control.snapshot().gen_id,
                reason: "add alice".to_string(),
                id: alice.clone(),
                display_name: "Alice".to_string(),
                profile: "Owner".to_string(),
                debounce_ms: 0,
                disabled: false,
                managed_agent: None,
            },
        )
        .expect("alice");
    control
        .create_actor(
            &admin,
            CreateActorRequest {
                parent_gen_id: control.snapshot().gen_id,
                reason: "add architect".to_string(),
                id: architect.clone(),
                display_name: "Architect".to_string(),
                profile: "Engineer".to_string(),
                debounce_ms: 0,
                disabled: false,
                managed_agent: Some(UpsertManagedAgentInput {
                    soul: "Only speak via tools.".to_string(),
                    model_profile_id: Some("strict-p".to_string()),
                    capability_domains: std::collections::BTreeSet::new(),
                }),
            },
        )
        .expect("architect");
    let room = control
        .create_room(
            &admin,
            CreateRoomRequest {
                id: Some(RoomId::new("room-strict")),
                title: "Strict Tool-Only".to_string(),
                max_concurrent_turns: None,
            },
        )
        .expect("room");
    control
        .append_room_events(
            &alice,
            &room.id,
            vec![
                RoomEventKind::ParticipantAdded {
                    target_actor_id: alice.clone(),
                },
                RoomEventKind::ParticipantAdded {
                    target_actor_id: architect.clone(),
                },
            ],
        )
        .await
        .expect("join");
    mock.wait_for_captured("mock-strict", 1, Duration::from_secs(3))
        .await;

    control
        .append_room_events(
            &alice,
            &room.id,
            vec![RoomEventKind::MessagePosted {
                message_id: "msg_strict_1".into(),
                content: "First ask".to_string(),
                in_reply_to: None,
            }],
        )
        .await
        .expect("post 1");

    wait_for_event(&control, &room.id, Duration::from_secs(3), |ev| {
        matches!(
            &ev.kind,
            RoomEventKind::MessagePosted { content, .. } if content == "Proper tool reply"
        )
    })
    .await;

    let cap_after_first = mock.captured_for("mock-strict");
    assert_eq!(cap_after_first.len(), 3);
    assert!(
        cap_after_first[2]
            .to_string()
            .contains("Plain-text response without tool calls is rejected")
    );

    control
        .append_room_events(
            &alice,
            &room.id,
            vec![RoomEventKind::MessagePosted {
                message_id: "msg_strict_2".into(),
                content: "Second ask".to_string(),
                in_reply_to: None,
            }],
        )
        .await
        .expect("post 2");

    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        let friction = control
            .list_memory_inbox(&admin, &MemoryId::new(SYSTEM_FRICTION_MEMORY_ID), false)
            .expect("friction");
        if friction.iter().any(|item| {
            item.content
                .contains("Plain-text response without tool calls is rejected")
        }) {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "expected turn failure friction after semantic retries exhausted: {friction:#?}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let events = control
        .list_room_events(&admin, &room.id, 0, 200)
        .expect("events");
    for forbidden in ["LEAKED_DRAFT_MUST_NOT_POST", "LEAK_1", "LEAK_2", "LEAK_3"] {
        assert!(!events.iter().any(|ev| matches!(
            &ev.kind,
            RoomEventKind::MessagePosted { content, .. } if content.contains(forbidden)
        )));
    }

    server_task.abort();
}

#[tokio::test]
async fn stateless_domain_allows_concurrent_shell_alongside_background_shell() {
    let dir = tempdir().expect("tempdir");
    let ws_root = dir.path().join("backend");
    std::fs::create_dir_all(&ws_root).expect("create ws");

    let (mock_url, mock) = MockResponsesServer::start().await;
    mock.enqueue(
        "mock-conc",
        vec![
            MockStep::pass(),
            MockStep::tool(
                "shell__run",
                json!({
                    "path": "workspace://backend",
                    "command": "sleep 1.2 && echo SLOW_DONE",
                    "background": true,
                    "timeout_ms": 0
                }),
            ),
            MockStep::tool(
                "shell__run",
                json!({ "path": "workspace://backend", "command": "echo FAST_OK" }),
            ),
            MockStep::tool(
                "room__post_message",
                json!({ "content": "fast finished concurrently" }),
            ),
            MockStep::pass(),
            MockStep::tools(vec![
                (
                    "shell__run",
                    json!({
                        "path": "workspace://backend",
                        "command": "sleep 30",
                        "background": true,
                        "timeout_ms": 0
                    }),
                ),
                (
                    "room__post_message",
                    json!({ "content": "started cancelable sleep" }),
                ),
            ]),
        ],
    );

    let mut opts = ServerOptions::new(
        dir.path().join("fathom.db"),
        "127.0.0.1:0".parse().expect("addr"),
    );
    opts.foreground_wait_budget = Duration::from_secs(2);
    let started = start_server(opts).await.expect("start server");
    let control = started.control.clone();
    let base_url = format!("http://{}", started.addr);
    let admin_token = started.bootstrap_admin_token.clone().expect("admin token");
    let server_task = tokio::spawn(async move {
        let _ = started.run().await;
    });

    configure_mock_models(&control, &mock_url, &[("conc-p", "mock-conc")]).await;
    let admin = ActorId::new("admin");
    let alice = ActorId::new("alice");
    let architect = ActorId::new("architect");
    control
        .create_actor(
            &admin,
            CreateActorRequest {
                parent_gen_id: control.snapshot().gen_id,
                reason: "add alice".to_string(),
                id: alice.clone(),
                display_name: "Alice".to_string(),
                profile: "Owner".to_string(),
                debounce_ms: 0,
                disabled: false,
                managed_agent: None,
            },
        )
        .expect("alice");
    control
        .create_actor(
            &admin,
            CreateActorRequest {
                parent_gen_id: control.snapshot().gen_id,
                reason: "add architect".to_string(),
                id: architect.clone(),
                display_name: "Architect".to_string(),
                profile: "Builder".to_string(),
                debounce_ms: 0,
                disabled: false,
                managed_agent: Some(UpsertManagedAgentInput {
                    soul: "Run shells concurrently.".to_string(),
                    model_profile_id: Some("conc-p".to_string()),
                    capability_domains: std::collections::BTreeSet::from(["shell".to_string()]),
                }),
            },
        )
        .expect("architect");
    let ws = control
        .create_workspace(
            &admin,
            CreateWorkspaceRequest {
                id: None,
                project_id: None,
                name: "backend".to_string(),
                root_path: ws_root.display().to_string(),
            },
        )
        .expect("ws");
    let room = control
        .create_room(
            &admin,
            CreateRoomRequest {
                id: Some(RoomId::new("room-conc")),
                title: "Concurrent Shell".to_string(),
                max_concurrent_turns: None,
            },
        )
        .expect("room");
    control
        .append_room_events(
            &alice,
            &room.id,
            vec![
                RoomEventKind::WorkspaceAttached {
                    workspace_id: ws.id,
                    alias: "backend".to_string(),
                },
                RoomEventKind::ParticipantAdded {
                    target_actor_id: alice.clone(),
                },
                RoomEventKind::ParticipantAdded {
                    target_actor_id: architect.clone(),
                },
            ],
        )
        .await
        .expect("setup");
    mock.wait_for_captured("mock-conc", 1, Duration::from_secs(3))
        .await;

    control
        .append_room_events(
            &alice,
            &room.id,
            vec![RoomEventKind::MessagePosted {
                message_id: "msg_conc_1".into(),
                content: "Start slow background then fast foreground".to_string(),
                in_reply_to: None,
            }],
        )
        .await
        .expect("post 1");

    wait_for_event(&control, &room.id, Duration::from_secs(2), |ev| {
        matches!(
            &ev.kind,
            RoomEventKind::MessagePosted { content, .. }
                if content == "fast finished concurrently"
        )
    })
    .await;

    let execs = control
        .list_executions(&admin, Some(&room.id))
        .expect("list executions");
    let slow_exec = execs
        .iter()
        .find(|e| e.input_json.contains("SLOW_DONE"))
        .expect("slow exec");
    let fast_exec = execs
        .iter()
        .find(|e| e.input_json.contains("FAST_OK"))
        .expect("fast exec");
    assert_eq!(fast_exec.status, ExecutionStatus::Succeeded);
    assert!(
        fast_exec
            .result_payload
            .as_deref()
            .unwrap_or_default()
            .contains("FAST_OK")
    );
    assert_eq!(
        slow_exec.status,
        ExecutionStatus::Running,
        "foreground shell must finish while background shell is still Running (no FIFO head-of-line blocking)"
    );

    wait_for_event(&control, &room.id, Duration::from_secs(4), |ev| {
        matches!(
            &ev.kind,
            RoomEventKind::ExecutionFinished { execution_id, status: ExecutionStatus::Succeeded, .. }
                if execution_id == &slow_exec.id
        )
    })
    .await;

    // Also verify AbortHandle cancels an active timeout_ms=0 shell promptly via HTTP.
    control
        .append_room_events(
            &alice,
            &room.id,
            vec![RoomEventKind::MessagePosted {
                message_id: "msg_conc_2".into(),
                content: "Start unlimited sleep 30".to_string(),
                in_reply_to: None,
            }],
        )
        .await
        .expect("post 2");

    let sleep_ev = wait_for_event(&control, &room.id, Duration::from_secs(3), |ev| {
        matches!(
            &ev.kind,
            RoomEventKind::ExecutionStarted { action_id, .. }
                if action_id == "shell__run"
        ) && control
            .get_execution_internal(match &ev.kind {
                RoomEventKind::ExecutionStarted { execution_id, .. } => execution_id,
                _ => unreachable!(),
            })
            .is_ok_and(|ex| ex.input_json.contains("sleep 30"))
    })
    .await;
    let sleep_id = match sleep_ev.kind {
        RoomEventKind::ExecutionStarted { execution_id, .. } => execution_id,
        _ => unreachable!(),
    };

    let cancel_started = std::time::Instant::now();
    let cancel_resp: fathom_protocol::CancelExecutionResponse = reqwest::Client::new()
        .post(format!("{base_url}/v1/executions/{sleep_id}/cancel"))
        .bearer_auth(&admin_token)
        .send()
        .await
        .expect("cancel")
        .json()
        .await
        .expect("cancel json");
    assert!(cancel_resp.canceled);
    wait_for_event(&control, &room.id, Duration::from_secs(2), |ev| {
        matches!(
            &ev.kind,
            RoomEventKind::ExecutionCanceled { execution_id, .. } if execution_id == &sleep_id
        )
    })
    .await;
    assert!(cancel_started.elapsed() < Duration::from_secs(2));

    server_task.abort();
}

#[tokio::test]
async fn nested_agents_md_survives_large_file_truncation_and_reloads_after_compaction() {
    let dir = tempdir().expect("tempdir");
    let ws_root = dir.path().join("backend");
    std::fs::create_dir_all(ws_root.join("crates/auth")).expect("create auth dir");
    std::fs::write(
        ws_root.join("crates/auth/AGENTS.md"),
        "NESTED_AUTH_SURVIVED_RULE: ALWAYS_CHECK_JWT",
    )
    .expect("write nested AGENTS");
    let mut big_rs = String::new();
    for i in 0..140 {
        big_rs.push_str(&format!("// line {i:03} {}\n", "X".repeat(180)));
    }
    std::fs::write(ws_root.join("crates/auth/big.rs"), &big_rs).expect("write big.rs");

    let (mock_url, mock) = MockResponsesServer::start().await;
    mock.enqueue(
        "mock-nested",
        vec![
            MockStep::pass(),
            MockStep::tool(
                "filesystem__read",
                json!({ "path": "workspace://backend/crates/auth/big.rs" }),
            ),
            MockStep::tool(
                "room__post_message",
                json!({ "content": "read large auth file" }),
            ),
            MockStep::text("### Goals & Decisions\nCompacted nested test."),
            MockStep::tool(
                "filesystem__read",
                json!({ "path": "workspace://backend/crates/auth/big.rs" }),
            ),
            MockStep::tool(
                "room__post_message",
                json!({ "content": "reloaded nested rules after compaction" }),
            ),
        ],
    );

    let started = start_server(ServerOptions::new(
        dir.path().join("fathom.db"),
        "127.0.0.1:0".parse().expect("addr"),
    ))
    .await
    .expect("start server");
    let control = started.control.clone();
    let addr = started.addr;
    let admin_token = started.bootstrap_admin_token.clone().expect("admin token");
    let server_task = tokio::spawn(async move {
        let _ = started.run().await;
    });

    configure_mock_models(&control, &mock_url, &[("nested-p", "mock-nested")]).await;
    let admin = ActorId::new("admin");
    let alice = ActorId::new("alice");
    let architect = ActorId::new("architect");
    control
        .create_actor(
            &admin,
            CreateActorRequest {
                parent_gen_id: control.snapshot().gen_id,
                reason: "add alice".to_string(),
                id: alice.clone(),
                display_name: "Alice".to_string(),
                profile: "Owner".to_string(),
                debounce_ms: 0,
                disabled: false,
                managed_agent: None,
            },
        )
        .expect("alice");
    control
        .create_actor(
            &admin,
            CreateActorRequest {
                parent_gen_id: control.snapshot().gen_id,
                reason: "add architect".to_string(),
                id: architect.clone(),
                display_name: "Architect".to_string(),
                profile: "Engineer".to_string(),
                debounce_ms: 0,
                disabled: false,
                managed_agent: Some(UpsertManagedAgentInput {
                    soul: "Follow nested rules.".to_string(),
                    model_profile_id: Some("nested-p".to_string()),
                    capability_domains: std::collections::BTreeSet::from(
                        ["filesystem".to_string()],
                    ),
                }),
            },
        )
        .expect("architect");
    let ws = control
        .create_workspace(
            &admin,
            CreateWorkspaceRequest {
                id: None,
                project_id: None,
                name: "backend".to_string(),
                root_path: ws_root.display().to_string(),
            },
        )
        .expect("ws");
    let room = control
        .create_room(
            &admin,
            CreateRoomRequest {
                id: Some(RoomId::new("room-nested-trunc")),
                title: "Nested Survival".to_string(),
                max_concurrent_turns: None,
            },
        )
        .expect("room");
    control
        .append_room_events(
            &alice,
            &room.id,
            vec![
                RoomEventKind::WorkspaceAttached {
                    workspace_id: ws.id,
                    alias: "backend".to_string(),
                },
                RoomEventKind::ParticipantAdded {
                    target_actor_id: alice.clone(),
                },
                RoomEventKind::ParticipantAdded {
                    target_actor_id: architect.clone(),
                },
            ],
        )
        .await
        .expect("setup");
    mock.wait_for_captured("mock-nested", 1, Duration::from_secs(3))
        .await;

    control
        .append_room_events(
            &alice,
            &room.id,
            vec![RoomEventKind::MessagePosted {
                message_id: "msg_nest_1".into(),
                content: "Read crates/auth/big.rs".to_string(),
                in_reply_to: None,
            }],
        )
        .await
        .expect("post 1");

    wait_for_event(&control, &room.id, Duration::from_secs(5), |ev| {
        matches!(
            &ev.kind,
            RoomEventKind::MessagePosted { content, .. } if content == "read large auth file"
        )
    })
    .await;

    let reqs_before_compact = mock.captured_for("mock-nested");
    let step2_str = reqs_before_compact[2].to_string();
    assert!(step2_str.contains("output truncated inline"));
    assert!(step2_str.contains("NESTED_AUTH_SURVIVED_RULE: ALWAYS_CHECK_JWT"));

    let resp = reqwest::Client::new()
        .post(format!("http://{addr}/v1/rooms/{}/compact", room.id))
        .bearer_auth(&admin_token)
        .json(&CompactRoomRequest {
            actor_ids: vec![architect.clone()],
            focus: None,
        })
        .send()
        .await
        .expect("compact");
    assert_eq!(resp.status(), StatusCode::ACCEPTED);
    wait_for_event(&control, &room.id, Duration::from_secs(3), |ev| {
        matches!(&ev.kind, RoomEventKind::AgentCompacted { .. })
    })
    .await;

    control
        .append_room_events(
            &alice,
            &room.id,
            vec![RoomEventKind::MessagePosted {
                message_id: "msg_nest_2".into(),
                content: "Read crates/auth/big.rs again".to_string(),
                in_reply_to: None,
            }],
        )
        .await
        .expect("post 2");

    wait_for_event(&control, &room.id, Duration::from_secs(5), |ev| {
        matches!(
            &ev.kind,
            RoomEventKind::MessagePosted { content, .. }
                if content == "reloaded nested rules after compaction"
        )
    })
    .await;

    let reqs_after_compact = mock.captured_for("mock-nested");
    let post_read_prompt = reqs_after_compact.last().expect("last req").to_string();
    assert!(post_read_prompt.contains("NESTED_AUTH_SURVIVED_RULE: ALWAYS_CHECK_JWT"));

    server_task.abort();
}

#[tokio::test]
async fn room_attention_gate_skips_single_agent_handles_empty_wake_and_falls_back_on_error() {
    let dir = tempdir().expect("tempdir");
    let (mock_url, mock) = MockResponsesServer::start().await;

    mock.enqueue(
        "mock-gate-arch",
        vec![
            MockStep::pass(),
            MockStep::tool(
                "room__post_message",
                json!({ "content": "Single agent handled directly" }),
            ),
            MockStep::pass(),
        ],
    );
    mock.enqueue("mock-gate-rev", vec![MockStep::pass(), MockStep::pass()]);
    mock.enqueue(
        "mock-gate-router",
        vec![
            MockStep::text(r#"{"wake":[]}"#),
            MockStep::http_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "router engine overloaded",
            ),
        ],
    );

    let started = start_server(ServerOptions::new(
        dir.path().join("fathom.db"),
        "127.0.0.1:0".parse().expect("addr"),
    ))
    .await
    .expect("start server");
    let control = started.control.clone();
    let server_task = tokio::spawn(async move {
        let _ = started.run().await;
    });

    configure_mock_models_with_router(
        &control,
        &mock_url,
        &[
            ("gate-arch", "mock-gate-arch"),
            ("gate-rev", "mock-gate-rev"),
        ],
        "mock-gate-router",
    )
    .await;

    let admin = ActorId::new("admin");
    let alice = ActorId::new("alice");
    let architect = ActorId::new("architect");
    let reviewer = ActorId::new("reviewer");
    control
        .create_actor(
            &admin,
            CreateActorRequest {
                parent_gen_id: control.snapshot().gen_id,
                reason: "add alice".to_string(),
                id: alice.clone(),
                display_name: "Alice".to_string(),
                profile: "Owner".to_string(),
                debounce_ms: 0,
                disabled: false,
                managed_agent: None,
            },
        )
        .expect("alice");
    control
        .create_actor(
            &admin,
            CreateActorRequest {
                parent_gen_id: control.snapshot().gen_id,
                reason: "add arch".to_string(),
                id: architect.clone(),
                display_name: "Architect".to_string(),
                profile: "Systems".to_string(),
                debounce_ms: 0,
                disabled: false,
                managed_agent: Some(UpsertManagedAgentInput {
                    soul: "Coordinate.".to_string(),
                    model_profile_id: Some("gate-arch".to_string()),
                    capability_domains: Default::default(),
                }),
            },
        )
        .expect("arch");
    control
        .create_actor(
            &admin,
            CreateActorRequest {
                parent_gen_id: control.snapshot().gen_id,
                reason: "add rev".to_string(),
                id: reviewer.clone(),
                display_name: "Reviewer".to_string(),
                profile: "Verifier".to_string(),
                debounce_ms: 0,
                disabled: false,
                managed_agent: Some(UpsertManagedAgentInput {
                    soul: "Audit.".to_string(),
                    model_profile_id: Some("gate-rev".to_string()),
                    capability_domains: Default::default(),
                }),
            },
        )
        .expect("rev");

    let room = control
        .create_room(
            &admin,
            CreateRoomRequest {
                id: Some(RoomId::new("room-gate")),
                title: "Attention Gate".to_string(),
                max_concurrent_turns: None,
            },
        )
        .expect("room");

    // 1) Single managed agent in room -> bypasses Tier-1 router completely.
    control
        .append_room_events(
            &alice,
            &room.id,
            vec![
                RoomEventKind::ParticipantAdded {
                    target_actor_id: alice.clone(),
                },
                RoomEventKind::ParticipantAdded {
                    target_actor_id: architect.clone(),
                },
            ],
        )
        .await
        .expect("join 1:1");
    mock.wait_for_captured("mock-gate-arch", 1, Duration::from_secs(3))
        .await;

    control
        .append_room_events(
            &alice,
            &room.id,
            vec![RoomEventKind::MessagePosted {
                message_id: "msg_gate_single".into(),
                content: "Check status alone".to_string(),
                in_reply_to: None,
            }],
        )
        .await
        .expect("single ask");
    wait_for_event(&control, &room.id, Duration::from_secs(3), |ev| {
        matches!(
            &ev.kind,
            RoomEventKind::MessagePosted { content, .. }
                if content == "Single agent handled directly"
        )
    })
    .await;
    assert!(
        mock.captured_for("mock-gate-router").is_empty(),
        "1:1 room with single candidate agent must bypass Tier-1 router"
    );

    // 2) Add reviewer -> candidates.len() == 2; empty wake `{"wake":[]}` skips both.
    control
        .append_room_events(
            &alice,
            &room.id,
            vec![RoomEventKind::ParticipantAdded {
                target_actor_id: reviewer,
            }],
        )
        .await
        .expect("add rev");
    mock.wait_for_captured("mock-gate-rev", 1, Duration::from_secs(3))
        .await;

    control
        .append_room_events(
            &alice,
            &room.id,
            vec![RoomEventKind::MessagePosted {
                message_id: "msg_gate_thanks".into(),
                content: "thanks, looks great!".to_string(),
                in_reply_to: None,
            }],
        )
        .await
        .expect("thanks");
    mock.wait_for_captured("mock-gate-router", 1, Duration::from_secs(3))
        .await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(mock.captured_for("mock-gate-arch").len(), 2);
    assert_eq!(mock.captured_for("mock-gate-rev").len(), 1);

    // 3) Router HTTP error fails open (wakes both candidates) and logs `router_failure` friction.
    control
        .append_room_events(
            &alice,
            &room.id,
            vec![RoomEventKind::MessagePosted {
                message_id: "msg_gate_failopen".into(),
                content: "Please check src/main.rs now".to_string(),
                in_reply_to: None,
            }],
        )
        .await
        .expect("failopen trigger");
    mock.wait_for_captured("mock-gate-arch", 3, Duration::from_secs(3))
        .await;
    mock.wait_for_captured("mock-gate-rev", 2, Duration::from_secs(3))
        .await;

    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        let friction = control
            .list_memory_inbox(&admin, &MemoryId::new(SYSTEM_FRICTION_MEMORY_ID), false)
            .expect("friction");
        if friction
            .iter()
            .any(|item| item.content.contains("router_failure"))
        {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "expected router_failure friction entry: {friction:#?}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    server_task.abort();
}

#[tokio::test]
async fn cross_room_post_message_routes_to_joined_room_without_leaking_and_rejects_unjoined() {
    let dir = tempdir().expect("tempdir");
    let (mock_url, mock) = MockResponsesServer::start().await;

    let started = start_server(ServerOptions::new(
        dir.path().join("fathom.db"),
        "127.0.0.1:0".parse().expect("addr"),
    ))
    .await
    .expect("start server");
    let control = started.control.clone();
    let server_task = tokio::spawn(async move {
        let _ = started.run().await;
    });

    configure_mock_models(
        &control,
        &mock_url,
        &[
            ("coord-profile", "coord-model"),
            ("peer-b-profile", "peer-b-model"),
        ],
    )
    .await;

    let admin = ActorId::new("admin");
    let alice = ActorId::new("alice");
    let coordinator = ActorId::new("coordinator");
    let peer_b = ActorId::new("peer_b");

    control
        .create_actor(
            &admin,
            CreateActorRequest {
                parent_gen_id: control.snapshot().gen_id,
                reason: "add alice".to_string(),
                id: alice.clone(),
                display_name: "Alice".to_string(),
                profile: "Requester".to_string(),
                debounce_ms: 0,
                disabled: false,
                managed_agent: None,
            },
        )
        .expect("alice");
    control
        .create_actor(
            &admin,
            CreateActorRequest {
                parent_gen_id: control.snapshot().gen_id,
                reason: "add coordinator".to_string(),
                id: coordinator.clone(),
                display_name: "Coordinator".to_string(),
                profile: "Multi-room coordinator".to_string(),
                debounce_ms: 0,
                disabled: false,
                managed_agent: Some(UpsertManagedAgentInput {
                    soul: "Coordinate rooms cleanly.".to_string(),
                    model_profile_id: Some("coord-profile".to_string()),
                    capability_domains: std::collections::BTreeSet::new(),
                }),
            },
        )
        .expect("coordinator");
    control
        .create_actor(
            &admin,
            CreateActorRequest {
                parent_gen_id: control.snapshot().gen_id,
                reason: "add peer_b".to_string(),
                id: peer_b.clone(),
                display_name: "Peer B".to_string(),
                profile: "DM peer".to_string(),
                debounce_ms: 0,
                disabled: false,
                managed_agent: Some(UpsertManagedAgentInput {
                    soul: "Respond in room-b.".to_string(),
                    model_profile_id: Some("peer-b-profile".to_string()),
                    capability_domains: std::collections::BTreeSet::new(),
                }),
            },
        )
        .expect("peer_b");

    let room_a = control
        .create_room(
            &admin,
            CreateRoomRequest {
                id: Some(RoomId::new("room-a")),
                title: "Origin Room".to_string(),
                max_concurrent_turns: None,
            },
        )
        .expect("room-a");
    let room_b = control
        .create_room(
            &admin,
            CreateRoomRequest {
                id: Some(RoomId::new("room-b")),
                title: "Target DM".to_string(),
                max_concurrent_turns: None,
            },
        )
        .expect("room-b");
    let room_c = control
        .create_room(
            &admin,
            CreateRoomRequest {
                id: Some(RoomId::new("room-c")),
                title: "Restricted Room".to_string(),
                max_concurrent_turns: None,
            },
        )
        .expect("room-c");

    control
        .append_room_events(
            &admin,
            &room_a.id,
            vec![
                RoomEventKind::ParticipantAdded {
                    target_actor_id: alice.clone(),
                },
                RoomEventKind::ParticipantAdded {
                    target_actor_id: coordinator.clone(),
                },
            ],
        )
        .await
        .expect("setup room-a");
    control
        .append_room_events(
            &admin,
            &room_b.id,
            vec![
                RoomEventKind::ParticipantAdded {
                    target_actor_id: coordinator.clone(),
                },
                RoomEventKind::ParticipantAdded {
                    target_actor_id: peer_b.clone(),
                },
            ],
        )
        .await
        .expect("setup room-b");
    control
        .append_room_events(
            &admin,
            &room_c.id,
            vec![
                RoomEventKind::ParticipantAdded {
                    target_actor_id: alice.clone(),
                },
                RoomEventKind::ParticipantAdded {
                    target_actor_id: peer_b.clone(),
                },
            ],
        )
        .await
        .expect("setup room-c");

    // Settle initial join turns (coordinator in room-a & room-b, peer_b in room-b & room-c).
    mock.wait_for_captured("coord-model", 2, Duration::from_secs(3))
        .await;
    mock.wait_for_captured("peer-b-model", 2, Duration::from_secs(3))
        .await;

    // 1) First attempt tries unjoined `room-c` -> rejected with semantic retry.
    // 2) Retry posts directly to joined `room-b` -> delivers to room-b without leaking into room-a.
    mock.enqueue(
        "coord-model",
        vec![
            MockStep::tool(
                "room__post_message",
                json!({
                    "room_id": "room-c",
                    "content": "FORBIDDEN_CROSS_POST",
                }),
            ),
            MockStep::tool(
                "room__post_message",
                json!({
                    "room_id": "room-b",
                    "content": "SECRET_CROSS_ROOM_HELLO @peer_b",
                }),
            ),
        ],
    );
    mock.enqueue(
        "peer-b-model",
        vec![MockStep::tool(
            "room__post_message",
            json!({ "content": "Peer B received secret in room-b" }),
        )],
    );

    control
        .append_room_events(
            &alice,
            &room_a.id,
            vec![RoomEventKind::MessagePosted {
                message_id: "msg-cross-1".into(),
                content: "Send private note to @peer_b in room-b".to_string(),
                in_reply_to: None,
            }],
        )
        .await
        .expect("trigger room-a");

    wait_for_event(&control, &room_b.id, Duration::from_secs(5), |ev| {
        matches!(
            &ev.kind,
            RoomEventKind::MessagePosted { content, .. }
                if ev.actor_id == peer_b && content == "Peer B received secret in room-b"
        )
    })
    .await;

    let room_a_events = control
        .list_room_events(&admin, &room_a.id, 0, 100)
        .expect("room_a events");
    assert!(!room_a_events.iter().any(|ev| {
        matches!(&ev.kind, RoomEventKind::MessagePosted { content, .. } if content.contains("SECRET_CROSS_ROOM_HELLO"))
    }));
    assert!(
        !room_a_events
            .iter()
            .any(|ev| { matches!(&ev.kind, RoomEventKind::ExecutionStarted { .. }) })
    );
    assert!(
        control
            .list_executions(&admin, Some(&room_a.id))
            .expect("room_a executions")
            .is_empty(),
        "built-in room__post_message cross-room send must not leave execution logs in origin room"
    );

    let room_b_events = control
        .list_room_events(&admin, &room_b.id, 0, 100)
        .expect("room_b events");
    assert!(room_b_events.iter().any(|ev| {
        matches!(
            &ev.kind,
            RoomEventKind::MessagePosted { content, .. }
                if ev.actor_id == coordinator && content == "SECRET_CROSS_ROOM_HELLO @peer_b"
        )
    }));

    let room_c_events = control
        .list_room_events(&admin, &room_c.id, 0, 100)
        .expect("room_c events");
    assert!(
        !room_c_events
            .iter()
            .any(|ev| { matches!(&ev.kind, RoomEventKind::MessagePosted { .. }) })
    );

    server_task.abort();
}

fn drain_sse_frames(buf: &mut String, chunk: &[u8]) -> Vec<RoomStreamFrame> {
    buf.push_str(&String::from_utf8_lossy(chunk).replace("\r\n", "\n"));
    let mut frames = Vec::new();
    while let Some(pos) = buf.find("\n\n") {
        let block = buf[..pos].to_string();
        buf.drain(..pos + 2);
        let data_lines: Vec<&str> = block
            .lines()
            .filter_map(|line| line.strip_prefix("data:"))
            .map(str::trim_start)
            .collect();
        if data_lines.is_empty() {
            continue;
        }
        let payload = data_lines.join("\n");
        if let Ok(frame) = serde_json::from_str::<RoomStreamFrame>(payload.trim()) {
            frames.push(frame);
        }
    }
    frames
}

#[tokio::test]
async fn room_sse_streams_live_agent_activity_and_initial_snapshot_without_persisting() {
    let dir = tempdir().expect("tempdir");
    let ws_root = dir.path().join("repo");
    std::fs::create_dir_all(&ws_root).expect("create repo dir");
    std::fs::write(ws_root.join("hello.txt"), "hello world\n").expect("write hello.txt");

    let (mock_url, mock) = MockResponsesServer::start().await;
    mock.enqueue(
        "act-model",
        vec![MockStep::tool(
            "room__post_message",
            json!({ "content": "ready" }),
        )],
    );

    let started = start_server(ServerOptions::new(
        dir.path().join("fathom.db"),
        "127.0.0.1:0".parse().expect("addr"),
    ))
    .await
    .expect("start server");
    let control = started.control.clone();
    let base_url = format!("http://{}", started.addr);
    let admin_token = started.bootstrap_admin_token.clone().expect("admin token");
    let server_task = tokio::spawn(async move {
        let _ = started.run().await;
    });

    configure_mock_models(&control, &mock_url, &[("act-profile", "act-model")]).await;
    let admin = ActorId::new("admin");
    let alice = ActorId::new("alice");
    let builder = ActorId::new("builder");

    control
        .create_actor(
            &admin,
            CreateActorRequest {
                parent_gen_id: control.snapshot().gen_id,
                reason: "add alice".to_string(),
                id: alice.clone(),
                display_name: "Alice".to_string(),
                profile: "Human".to_string(),
                debounce_ms: 0,
                disabled: false,
                managed_agent: None,
            },
        )
        .expect("alice");
    control
        .create_actor(
            &admin,
            CreateActorRequest {
                parent_gen_id: control.snapshot().gen_id,
                reason: "add builder".to_string(),
                id: builder.clone(),
                display_name: "Builder".to_string(),
                profile: "Builder".to_string(),
                debounce_ms: 0,
                disabled: false,
                managed_agent: Some(UpsertManagedAgentInput {
                    soul: "Read files carefully.".to_string(),
                    model_profile_id: Some("act-profile".to_string()),
                    capability_domains: std::collections::BTreeSet::from(
                        ["filesystem".to_string()],
                    ),
                }),
            },
        )
        .expect("builder");

    let ws = control
        .create_workspace(
            &admin,
            CreateWorkspaceRequest {
                id: None,
                project_id: None,
                name: "repo".to_string(),
                root_path: ws_root.display().to_string(),
            },
        )
        .expect("workspace");
    let room = control
        .create_room(
            &admin,
            CreateRoomRequest {
                id: Some(RoomId::new("room-activity")),
                title: "Live Activity".to_string(),
                max_concurrent_turns: None,
            },
        )
        .expect("room");

    control
        .append_room_events(
            &admin,
            &room.id,
            vec![
                RoomEventKind::WorkspaceAttached {
                    workspace_id: ws.id,
                    alias: "repo".to_string(),
                },
                RoomEventKind::ParticipantAdded {
                    target_actor_id: alice.clone(),
                },
                RoomEventKind::ParticipantAdded {
                    target_actor_id: builder.clone(),
                },
            ],
        )
        .await
        .expect("join room");

    wait_for_event(&control, &room.id, Duration::from_secs(3), |ev| {
        matches!(
            &ev.kind,
            RoomEventKind::MessagePosted { content, .. } if content == "ready"
        )
    })
    .await;
    tokio::time::sleep(Duration::from_millis(50)).await;

    let http = reqwest::Client::new();
    let sse1_resp = http
        .get(format!("{base_url}/v1/rooms/{}/events/stream", room.id))
        .bearer_auth(&admin_token)
        .send()
        .await
        .expect("connect sse1");
    assert_eq!(sse1_resp.status(), StatusCode::OK);
    let mut sse1_stream = sse1_resp.bytes_stream();
    let mut sse1_buf = String::new();

    mock.enqueue(
        "act-model",
        vec![
            MockStep::tool(
                "filesystem__read",
                json!({ "path": "workspace://repo/hello.txt" }),
            )
            .with_delay(Duration::from_millis(250)),
            MockStep::tool("room__post_message", json!({ "content": "read complete" })),
        ],
    );

    control
        .append_room_events(
            &alice,
            &room.id,
            vec![RoomEventKind::MessagePosted {
                message_id: "msg-read".into(),
                content: "Read hello.txt".to_string(),
                in_reply_to: None,
            }],
        )
        .await
        .expect("post user prompt");

    let mut thinking_started_at: Option<i64> = None;
    let mut saw_running_tools = false;
    tokio::time::timeout(Duration::from_secs(5), async {
        while thinking_started_at.is_none() {
            let chunk = sse1_stream
                .next()
                .await
                .expect("sse1 stream ended before Thinking")
                .expect("sse1 chunk");
            for frame in drain_sse_frames(&mut sse1_buf, &chunk) {
                if let RoomStreamFrame::Activity { activity } = frame
                    && activity.actor_id == builder
                {
                    if activity.phase == AgentActivityPhase::Thinking
                        && thinking_started_at.is_none()
                    {
                        thinking_started_at = Some(activity.started_at_unix_ms);
                    } else if activity.phase == AgentActivityPhase::RunningTools
                        && activity.detail.as_deref() == Some("filesystem__read")
                    {
                        saw_running_tools = true;
                    }
                }
            }
        }
    })
    .await
    .expect("timed out waiting for Thinking on sse1");
    let started_at = thinking_started_at.expect("thinking started_at");

    let sse2_resp = http
        .get(format!("{base_url}/v1/rooms/{}/events/stream", room.id))
        .bearer_auth(&admin_token)
        .send()
        .await
        .expect("connect sse2");
    assert_eq!(sse2_resp.status(), StatusCode::OK);
    let mut sse2_stream = sse2_resp.bytes_stream();
    let mut sse2_buf = String::new();

    let snapshot_activity: AgentActivity = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let chunk = sse2_stream
                .next()
                .await
                .expect("sse2 stream ended before snapshot")
                .expect("sse2 chunk");
            for frame in drain_sse_frames(&mut sse2_buf, &chunk) {
                if let RoomStreamFrame::Activity { activity } = frame
                    && activity.actor_id == builder
                {
                    return activity;
                }
            }
        }
    })
    .await
    .expect("timed out waiting for initial activity snapshot on sse2");
    assert_eq!(snapshot_activity.phase, AgentActivityPhase::Thinking);
    assert_eq!(snapshot_activity.started_at_unix_ms, started_at);

    let mut saw_idle = false;
    tokio::time::timeout(Duration::from_secs(5), async {
        while !saw_idle {
            let chunk = sse1_stream
                .next()
                .await
                .expect("sse1 stream ended before Idle")
                .expect("sse1 chunk");
            for frame in drain_sse_frames(&mut sse1_buf, &chunk) {
                if let RoomStreamFrame::Activity { activity } = frame
                    && activity.actor_id == builder
                {
                    match activity.phase {
                        AgentActivityPhase::RunningTools
                            if activity.detail.as_deref() == Some("filesystem__read") =>
                        {
                            assert_eq!(activity.started_at_unix_ms, started_at);
                            saw_running_tools = true;
                        }
                        AgentActivityPhase::Idle => {
                            assert!(activity.detail.is_none());
                            saw_idle = true;
                        }
                        _ => {}
                    }
                }
            }
        }
    })
    .await
    .expect("timed out waiting for Idle on sse1");

    assert!(
        saw_running_tools,
        "expected RunningTools activity for filesystem__read"
    );

    let persisted = control
        .list_room_events(&admin, &room.id, 0, 50)
        .expect("persisted events");
    assert_eq!(persisted.len(), 8);
    assert!(persisted.iter().any(|ev| {
        matches!(
            &ev.kind,
            RoomEventKind::MessagePosted { content, .. } if content == "read complete"
        )
    }));

    server_task.abort();
}

#[derive(Clone)]
struct MockGeminiServer {
    inner: Arc<MockResponsesInner>,
    notify: Arc<Notify>,
}

impl MockGeminiServer {
    async fn start() -> (String, Self) {
        let state = Self {
            inner: Arc::new(MockResponsesInner {
                queues: Mutex::new(BTreeMap::new()),
                captured: Mutex::new(BTreeMap::new()),
                in_flight: Mutex::new(Vec::new()),
                concurrency_snapshots: Mutex::new(Vec::new()),
            }),
            notify: Arc::new(Notify::new()),
        };

        let app = Router::new()
            .route(
                "/v1/publishers/google/models/{model_action}",
                post(handle_mock_gemini),
            )
            .with_state(state.clone());
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock gemini");
        let addr = listener.local_addr().expect("local addr");
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        (format!("http://{addr}/v1/publishers/google"), state)
    }

    fn enqueue(&self, model: &str, steps: Vec<MockStep>) {
        let mut guard = self.inner.queues.lock().expect("queues lock");
        guard.entry(model.to_string()).or_default().extend(steps);
    }

    fn captured_for(&self, model: &str) -> Vec<Value> {
        self.inner
            .captured
            .lock()
            .expect("captured lock")
            .get(model)
            .cloned()
            .unwrap_or_default()
    }

    async fn wait_for_captured(&self, model: &str, count: usize, timeout: Duration) {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            if self.captured_for(model).len() >= count {
                return;
            }
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                panic!(
                    "timed out waiting for {count} requests on gemini model `{model}`; got {}",
                    self.captured_for(model).len()
                );
            }
            let _ = tokio::time::timeout(
                remaining.min(Duration::from_millis(50)),
                self.notify.notified(),
            )
            .await;
        }
    }
}

async fn handle_mock_gemini(
    axum::extract::Path(model_action): axum::extract::Path<String>,
    State(server): State<MockGeminiServer>,
    Json(body): Json<Value>,
) -> impl IntoResponse {
    let model = model_action
        .split(':')
        .next()
        .unwrap_or("unknown")
        .to_string();

    {
        let mut guard = server.inner.captured.lock().expect("captured lock");
        guard.entry(model.clone()).or_default().push(body.clone());
    }
    server.notify.notify_waiters();

    let mut step = {
        let mut guard = server.inner.queues.lock().expect("queues lock");
        let queue = guard.entry(model).or_default();
        if queue.is_empty() {
            MockStep::pass()
        } else {
            queue.remove(0)
        }
    };
    if let Some(resolver) = step.dynamic.take() {
        step = resolver(&body);
    }

    if !step.delay.is_zero() {
        tokio::time::sleep(step.delay).await;
    }

    if let Some((status, err_body)) = step.http_error {
        return (status, err_body).into_response();
    }

    let mut parts = Vec::new();
    for (idx, call) in step.calls.iter().enumerate() {
        let args: Value = serde_json::from_str(&call.args_json).unwrap_or_else(|_| json!({}));
        let mut part = serde_json::Map::new();
        part.insert(
            "functionCall".to_string(),
            json!({
                "id": format!("gem_call_{idx}"),
                "name": call.name,
                "args": args,
            }),
        );
        if idx == 0 {
            part.insert("thoughtSignature".to_string(), json!("gem_sig_0"));
        }
        parts.push(Value::Object(part));
    }
    if let Some(text) = step.assistant_text {
        parts.push(json!({ "text": text }));
    }

    let chunk1 = json!({
        "usageMetadata": { "trafficType": "ON_DEMAND" }
    });
    let chunk2 = json!({
        "candidates": [{
            "content": {
                "role": "model",
                "parts": parts,
            },
            "finishReason": "STOP",
        }],
        "usageMetadata": {
            "promptTokenCount": step.usage.0,
            "cachedContentTokenCount": step.usage.1,
            "candidatesTokenCount": step.usage.2,
            "thoughtsTokenCount": 5,
            "totalTokenCount": step.usage.0 + step.usage.2 + 5,
        }
    });
    let sse = format!("data: {chunk1}\n\ndata: {chunk2}\n\ndata: [DONE]\n\n");

    ([(CONTENT_TYPE, "text/event-stream")], sse).into_response()
}

#[tokio::test]
async fn gemini_api_multi_turn_tool_calls_router_and_compaction() {
    let dir = tempdir().expect("tempdir");
    let ws_root = dir.path().join("repo");
    std::fs::create_dir_all(&ws_root).expect("create repo dir");
    std::fs::write(ws_root.join("hello.txt"), "hello from gemini\n").expect("write hello.txt");

    let (gem_url, mock) = MockGeminiServer::start().await;
    mock.enqueue(
        "gem-builder",
        vec![
            MockStep::pass(),
            MockStep::tool(
                "filesystem__read",
                json!({ "path": "workspace://repo/hello.txt" }),
            ),
            MockStep::tool(
                "room__post_message",
                json!({ "content": "Read hello from gemini" }),
            ),
        ],
    );
    mock.enqueue("gem-reviewer", vec![MockStep::pass()]);
    let router_step = MockStep::dynamic(|body| {
        let user_text = body["contents"]
            .as_array()
            .and_then(|arr| arr.first())
            .and_then(|c| c["parts"][0]["text"].as_str())
            .unwrap_or_default();
        let last_line = user_text.lines().last().unwrap_or_default();
        if last_line.contains("@builder") {
            MockStep::text(r#"{"wake":["builder"]}"#)
        } else {
            MockStep::text(r#"{"wake":[]}"#)
        }
    });
    mock.enqueue("gem-router", vec![router_step; 8]);

    let started = start_server(ServerOptions::new(
        dir.path().join("fathom.db"),
        "127.0.0.1:0".parse().expect("addr"),
    ))
    .await
    .expect("start server");
    let control = started.control.clone();
    let server_task = tokio::spawn(async move {
        let _ = started.run().await;
    });

    let admin = ActorId::new("admin");
    let snap = control.snapshot();
    let mut payload = snap.payload.clone();
    payload.global.model_providers.insert(
        "gem-mock".to_string(),
        ModelProvider {
            id: "gem-mock".to_string(),
            api: ModelApi::Gemini,
            base_url: gem_url.clone(),
            api_key_env: None,
            catalog_provider: None,
        },
    );
    for (id, model, effort) in [
        ("gem-builder", "gem-builder", "high"),
        ("gem-reviewer", "gem-reviewer", "high"),
        ("gem-router", "gem-router", "minimal"),
    ] {
        payload.global.model_profiles.insert(
            id.to_string(),
            ModelProfile {
                id: id.to_string(),
                provider_id: "gem-mock".to_string(),
                model: model.to_string(),
                temperature: Some(0.1),
                max_tokens: Some(1024),
                context_window: Some(1_048_576),
                reasoning_effort: Some(effort.to_string()),
            },
        );
    }
    payload.global.router_model_profile_id = Some("gem-router".to_string());
    control
        .commit_config_generation(
            &admin,
            CommitConfigGenerationRequest {
                parent_gen_id: snap.gen_id,
                reason: "register gemini profiles".to_string(),
                payload,
            },
        )
        .expect("commit gemini profiles");

    let alice = ActorId::new("alice");
    let builder = ActorId::new("builder");
    let reviewer = ActorId::new("reviewer");
    control
        .create_actor(
            &admin,
            CreateActorRequest {
                parent_gen_id: control.snapshot().gen_id,
                reason: "add alice".to_string(),
                id: alice.clone(),
                display_name: "Alice".to_string(),
                profile: "Human".to_string(),
                debounce_ms: 0,
                disabled: false,
                managed_agent: None,
            },
        )
        .expect("alice");
    control
        .create_actor(
            &admin,
            CreateActorRequest {
                parent_gen_id: control.snapshot().gen_id,
                reason: "add builder".to_string(),
                id: builder.clone(),
                display_name: "Builder".to_string(),
                profile: "Builder".to_string(),
                debounce_ms: 0,
                disabled: false,
                managed_agent: Some(UpsertManagedAgentInput {
                    soul: "Inspect workspace files carefully.".to_string(),
                    model_profile_id: Some("gem-builder".to_string()),
                    capability_domains: std::collections::BTreeSet::from(
                        ["filesystem".to_string()],
                    ),
                }),
            },
        )
        .expect("builder");
    control
        .create_actor(
            &admin,
            CreateActorRequest {
                parent_gen_id: control.snapshot().gen_id,
                reason: "add reviewer".to_string(),
                id: reviewer.clone(),
                display_name: "Reviewer".to_string(),
                profile: "Reviewer".to_string(),
                debounce_ms: 0,
                disabled: false,
                managed_agent: Some(UpsertManagedAgentInput {
                    soul: "Review changes.".to_string(),
                    model_profile_id: Some("gem-reviewer".to_string()),
                    capability_domains: std::collections::BTreeSet::new(),
                }),
            },
        )
        .expect("reviewer");

    let ws = control
        .create_workspace(
            &admin,
            CreateWorkspaceRequest {
                id: None,
                project_id: None,
                name: "repo".to_string(),
                root_path: ws_root.display().to_string(),
            },
        )
        .expect("workspace");
    let room = control
        .create_room(
            &admin,
            CreateRoomRequest {
                id: Some(RoomId::new("room-gemini")),
                title: "Gemini Offline Test".to_string(),
                max_concurrent_turns: None,
            },
        )
        .expect("room");

    control
        .append_room_events(
            &admin,
            &room.id,
            vec![
                RoomEventKind::WorkspaceAttached {
                    workspace_id: ws.id,
                    alias: "repo".to_string(),
                },
                RoomEventKind::ParticipantAdded {
                    target_actor_id: alice.clone(),
                },
                RoomEventKind::ParticipantAdded {
                    target_actor_id: builder.clone(),
                },
                RoomEventKind::ParticipantAdded {
                    target_actor_id: reviewer.clone(),
                },
            ],
        )
        .await
        .expect("join room");

    mock.wait_for_captured("gem-builder", 1, Duration::from_secs(3))
        .await;
    mock.wait_for_captured("gem-reviewer", 1, Duration::from_secs(3))
        .await;

    control
        .append_room_events(
            &alice,
            &room.id,
            vec![RoomEventKind::MessagePosted {
                message_id: "msg-gem-1".into(),
                content: "@builder please read workspace://repo/hello.txt".to_string(),
                in_reply_to: None,
            }],
        )
        .await
        .expect("post user prompt");

    wait_for_event(&control, &room.id, Duration::from_secs(5), |ev| {
        matches!(
            &ev.kind,
            RoomEventKind::MessagePosted { content, .. } if content == "Read hello from gemini"
        )
    })
    .await;

    let router_reqs = mock.captured_for("gem-router");
    assert!(!router_reqs.is_empty());
    assert_eq!(
        router_reqs[0]["generationConfig"]["thinkingConfig"]["thinkingLevel"],
        "MINIMAL"
    );
    assert!(router_reqs[0].get("tools").is_none());

    let builder_reqs = mock.captured_for("gem-builder");
    assert_eq!(builder_reqs.len(), 3);
    let follow_up_req = &builder_reqs[2];
    assert!(follow_up_req.get("systemInstruction").is_some());
    assert_eq!(
        follow_up_req["generationConfig"]["thinkingConfig"]["thinkingLevel"],
        "HIGH"
    );
    assert!(follow_up_req["tools"][0]["functionDeclarations"].is_array());
    assert!(
        follow_up_req["tools"][0]["functionDeclarations"][0]
            .get("parametersJsonSchema")
            .is_some()
    );

    let contents = follow_up_req["contents"]
        .as_array()
        .expect("contents array");
    let model_fc_turn = contents
        .iter()
        .find(|c| {
            c["role"] == "model"
                && c["parts"]
                    .as_array()
                    .is_some_and(|p| p.iter().any(|x| x.get("functionCall").is_some()))
        })
        .expect("model functionCall turn");
    assert_eq!(
        model_fc_turn["parts"][0]["thoughtSignature"],
        "skip_thought_signature_validator"
    );

    let fr_turn = contents
        .iter()
        .find(|c| {
            c["role"] == "user"
                && c["parts"]
                    .as_array()
                    .is_some_and(|p| p.iter().any(|x| x.get("functionResponse").is_some()))
        })
        .expect("user functionResponse turn");
    let fr_parts = fr_turn["parts"].as_array().expect("fr parts");
    assert!(fr_parts.iter().all(|p| p.get("text").is_none()));
    assert_eq!(fr_parts[0]["functionResponse"]["name"], "filesystem__read");

    mock.enqueue(
        "gem-builder",
        vec![MockStep::text(
            "### Goals & Decisions\n- Read hello.txt\n\n### Work Completed & Artifacts\n- Posted summary\n\n### Active Tasks & Handoffs\n- None\n\n### Open Questions & Key References\n- workspace://repo/hello.txt",
        )],
    );
    control
        .compact_room(
            &admin,
            &room.id,
            CompactRoomRequest {
                actor_ids: vec![builder.clone()],
                focus: Some("preserve file check".to_string()),
            },
        )
        .expect("trigger compact");

    wait_for_event(&control, &room.id, Duration::from_secs(5), |ev| {
        matches!(
            &ev.kind,
            RoomEventKind::AgentCompacted { agent_id, .. } if agent_id == &builder
        )
    })
    .await;

    server_task.abort();
}

#[tokio::test]
#[ignore = "requires X_GOOG_API_KEY in env and network access to Vertex AI Express"]
async fn live_vertex_gemini_tool_turn_and_router() {
    let key = std::env::var("X_GOOG_API_KEY")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .expect("X_GOOG_API_KEY must be set in environment");
    assert!(!key.is_empty());

    let dir = tempdir().expect("tempdir");
    let ws_root = dir.path().join("repo");
    std::fs::create_dir_all(&ws_root).expect("create repo dir");
    std::fs::write(
        ws_root.join("hello.txt"),
        "VERTEX_GEMINI_VERIFIED_TOKEN_42\n",
    )
    .expect("write hello.txt");

    let started = start_server(ServerOptions::new(
        dir.path().join("fathom.db"),
        "127.0.0.1:0".parse().expect("addr"),
    ))
    .await
    .expect("start server");
    let control = started.control.clone();
    let server_task = tokio::spawn(async move {
        let _ = started.run().await;
    });

    let admin = ActorId::new("admin");
    let snap = control.snapshot();
    let mut payload = snap.payload.clone();
    payload.global.model_providers.insert(
        "vertex".to_string(),
        ModelProvider {
            id: "vertex".to_string(),
            api: ModelApi::Gemini,
            base_url: "https://aiplatform.googleapis.com/v1/publishers/google".to_string(),
            api_key_env: Some("X_GOOG_API_KEY".to_string()),
            catalog_provider: Some("google-vertex".to_string()),
        },
    );
    payload.global.model_profiles.insert(
        "gemini-default".to_string(),
        ModelProfile {
            id: "gemini-default".to_string(),
            provider_id: "vertex".to_string(),
            model: "gemini-4-hydrogen".to_string(),
            temperature: Some(0.1),
            max_tokens: Some(1024),
            context_window: Some(1_048_576),
            reasoning_effort: Some("low".to_string()),
        },
    );
    payload.global.model_profiles.insert(
        "gemini-router".to_string(),
        ModelProfile {
            id: "gemini-router".to_string(),
            provider_id: "vertex".to_string(),
            model: "gemini-4-hydrogen".to_string(),
            temperature: Some(0.0),
            max_tokens: Some(256),
            context_window: Some(1_048_576),
            reasoning_effort: Some("low".to_string()),
        },
    );
    payload.global.default_model_profile_id = "gemini-default".to_string();
    payload.global.router_model_profile_id = Some("gemini-router".to_string());
    control
        .commit_config_generation(
            &admin,
            CommitConfigGenerationRequest {
                parent_gen_id: snap.gen_id,
                reason: "configure vertex gemini profiles".to_string(),
                payload,
            },
        )
        .expect("commit vertex gemini config");

    let alice = ActorId::new("alice");
    let builder = ActorId::new("builder");
    control
        .create_actor(
            &admin,
            CreateActorRequest {
                parent_gen_id: control.snapshot().gen_id,
                reason: "add alice".to_string(),
                id: alice.clone(),
                display_name: "Alice".to_string(),
                profile: "Human".to_string(),
                debounce_ms: 0,
                disabled: false,
                managed_agent: None,
            },
        )
        .expect("alice");
    control
        .create_actor(
            &admin,
            CreateActorRequest {
                parent_gen_id: control.snapshot().gen_id,
                reason: "add builder".to_string(),
                id: builder.clone(),
                display_name: "Builder".to_string(),
                profile: "Builder".to_string(),
                debounce_ms: 0,
                disabled: false,
                managed_agent: Some(UpsertManagedAgentInput {
                    soul: "You are Builder. Every turn must invoke tools (`room__post_message`, `room__pass`, or domain tools). On initial room join, call `room__pass`."
                        .to_string(),
                    model_profile_id: None,
                    capability_domains: std::collections::BTreeSet::from(["filesystem".to_string()]),
                }),
            },
        )
        .expect("builder");

    let ws = control
        .create_workspace(
            &admin,
            CreateWorkspaceRequest {
                id: None,
                project_id: None,
                name: "repo".to_string(),
                root_path: ws_root.display().to_string(),
            },
        )
        .expect("workspace");
    let room = control
        .create_room(
            &admin,
            CreateRoomRequest {
                id: Some(RoomId::new("live-vertex-gemini")),
                title: "Live Vertex Gemini Test".to_string(),
                max_concurrent_turns: None,
            },
        )
        .expect("room");

    control
        .append_room_events(
            &admin,
            &room.id,
            vec![
                RoomEventKind::WorkspaceAttached {
                    workspace_id: ws.id,
                    alias: "repo".to_string(),
                },
                RoomEventKind::ParticipantAdded {
                    target_actor_id: alice.clone(),
                },
                RoomEventKind::ParticipantAdded {
                    target_actor_id: builder.clone(),
                },
            ],
        )
        .await
        .expect("join room");

    control
        .append_room_events(
            &alice,
            &room.id,
            vec![RoomEventKind::MessagePosted {
                message_id: "msg-live-1".into(),
                content: "@builder read workspace://repo/hello.txt via filesystem__read and post the exact token found inside via room__post_message."
                    .to_string(),
                in_reply_to: None,
            }],
        )
        .await
        .expect("post live prompt");

    let reply = wait_for_event(&control, &room.id, Duration::from_secs(90), |ev| {
        ev.actor_id == builder
            && matches!(
                &ev.kind,
                RoomEventKind::MessagePosted { content, .. }
                    if content.contains("VERTEX_GEMINI_VERIFIED_TOKEN_42")
            )
    })
    .await;
    assert!(reply.seq >= 5);

    let events = control
        .list_room_events(&admin, &room.id, 0, 100)
        .expect("list events");
    assert!(events.iter().any(|ev| {
        matches!(
            &ev.kind,
            RoomEventKind::ExecutionFinished {
                status: ExecutionStatus::Succeeded,
                ..
            }
        )
    }));
    assert!(!events.iter().any(|ev| {
        matches!(
            &ev.kind,
            RoomEventKind::ExecutionFinished {
                status: ExecutionStatus::Failed,
                ..
            }
        )
    }));
    let friction = control
        .list_memory_inbox(&admin, &MemoryId::new(SYSTEM_FRICTION_MEMORY_ID), false)
        .expect("friction");
    assert!(
        friction.is_empty(),
        "expected no system friction, got {friction:?}"
    );

    server_task.abort();
}

#[tokio::test]
async fn scenario_room_max_concurrent_turns_sequential_priority_and_anti_starvation() {
    let dir = tempdir().expect("tempdir");
    let (mock_url, mock) = MockResponsesServer::start().await;
    let call_order: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));

    let record_step = |agent: &'static str, step: MockStep| {
        let call_order = call_order.clone();
        MockStep::dynamic(move |_| {
            call_order
                .lock()
                .expect("call_order lock")
                .push(agent.to_string());
            step.clone()
        })
    };

    mock.enqueue(
        "mock-seq-aria",
        vec![
            MockStep::pass().with_delay(Duration::from_millis(40)), // initial join
            record_step(
                "aria",
                MockStep::tool(
                    "room__post_message",
                    json!({ "content": "Chloe passed, I am stepping in" }),
                )
                .with_delay(Duration::from_millis(50)),
            ), // Part 1: runs after chloe passes
            record_step(
                "aria",
                MockStep::tool(
                    "room__post_message",
                    json!({ "content": "@chloe your alibi is shaky!" }),
                )
                .with_delay(Duration::from_millis(50)),
            ), // Part 2: speaks first
            MockStep::pass().with_delay(Duration::from_millis(90)), // Part 3: parallel check
        ],
    );
    mock.enqueue(
        "mock-seq-chloe",
        vec![
            MockStep::pass().with_delay(Duration::from_millis(40)), // initial join
            record_step(
                "chloe",
                MockStep::pass().with_delay(Duration::from_millis(50)),
            ), // Part 1: passes
            record_step(
                "chloe",
                MockStep::tool(
                    "room__post_message",
                    json!({ "content": "@aria no way, you are framing me!" }),
                )
                .with_delay(Duration::from_millis(50)),
            ), // Part 2: counters aria
            MockStep::pass().with_delay(Duration::from_millis(90)), // Part 3: parallel check
        ],
    );
    mock.enqueue(
        "mock-seq-rin",
        vec![
            MockStep::pass().with_delay(Duration::from_millis(40)), // initial join
            record_step(
                "rin",
                MockStep::tool(
                    "room__post_message",
                    json!({ "content": "Wait, stop arguing and check the evidence." }),
                )
                .with_delay(Duration::from_millis(50)),
            ), // Part 2: unspoken Tier 1 agent jumps ahead of Tier 2 aria
            MockStep::pass().with_delay(Duration::from_millis(90)), // Part 3: parallel check
        ],
    );

    let router_step = MockStep::dynamic(|body| {
        let user_prompt = body["input"][1]["content"][0]["text"]
            .as_str()
            .unwrap_or_default();
        let last_line = user_prompt.lines().last().unwrap_or_default();
        if last_line.contains("Check pass fallback") {
            MockStep::text(r#"{"wake":["chloe","aria"]}"#)
        } else if last_line.contains("Open round") {
            MockStep::text(r#"{"wake":["aria","chloe","rin"]}"#)
        } else if last_line.contains("@chloe your alibi is shaky!") {
            MockStep::text(r#"{"wake":["chloe"]}"#)
        } else if last_line.contains("@aria no way, you are framing me!") {
            MockStep::text(r#"{"wake":["aria"]}"#)
        } else if last_line.contains("Parallel check") {
            MockStep::text(r#"{"wake":["aria","chloe","rin"]}"#)
        } else {
            MockStep::text(r#"{"wake":[]}"#)
        }
    });
    mock.enqueue("mock-seq-router", vec![router_step; 8]);

    let started = start_server(ServerOptions::new(
        dir.path().join("fathom.db"),
        "127.0.0.1:0".parse().expect("addr"),
    ))
    .await
    .expect("start server");
    let control = started.control.clone();
    let server_task = tokio::spawn(async move {
        let _ = started.run().await;
    });

    configure_mock_models_with_router(
        &control,
        &mock_url,
        &[
            ("seq-aria", "mock-seq-aria"),
            ("seq-chloe", "mock-seq-chloe"),
            ("seq-rin", "mock-seq-rin"),
        ],
        "mock-seq-router",
    )
    .await;

    let admin = ActorId::new("admin");
    let alice = ActorId::new("alice");
    let aria = ActorId::new("aria");
    let chloe = ActorId::new("chloe");
    let rin = ActorId::new("rin");
    control
        .create_actor(
            &admin,
            CreateActorRequest {
                parent_gen_id: control.snapshot().gen_id,
                reason: "add alice".to_string(),
                id: alice.clone(),
                display_name: "Alice".to_string(),
                profile: "GM".to_string(),
                debounce_ms: 0,
                disabled: false,
                managed_agent: None,
            },
        )
        .expect("alice");
    for (id, name, profile_id) in [
        (&aria, "Aria", "seq-aria"),
        (&chloe, "Chloe", "seq-chloe"),
        (&rin, "Rin", "seq-rin"),
    ] {
        control
            .create_actor(
                &admin,
                CreateActorRequest {
                    parent_gen_id: control.snapshot().gen_id,
                    reason: format!("add {id}"),
                    id: id.clone(),
                    display_name: name.to_string(),
                    profile: "Player".to_string(),
                    debounce_ms: 0,
                    disabled: false,
                    managed_agent: Some(UpsertManagedAgentInput {
                        soul: "Play Mafia cleanly.".to_string(),
                        model_profile_id: Some(profile_id.to_string()),
                        capability_domains: Default::default(),
                    }),
                },
            )
            .expect("player");
    }

    let room = control
        .create_room(
            &admin,
            CreateRoomRequest {
                id: Some(RoomId::new("room-seq")),
                title: "Mafia Plaza".to_string(),
                max_concurrent_turns: Some(1),
            },
        )
        .expect("room");
    assert_eq!(room.max_concurrent_turns, Some(1));

    // Joined order is aria, chloe, rin. Even initial joins respect max_concurrent_turns=1.
    control
        .append_room_events(
            &admin,
            &room.id,
            vec![
                RoomEventKind::ParticipantAdded {
                    target_actor_id: alice.clone(),
                },
                RoomEventKind::ParticipantAdded {
                    target_actor_id: aria.clone(),
                },
                RoomEventKind::ParticipantAdded {
                    target_actor_id: chloe.clone(),
                },
                RoomEventKind::ParticipantAdded {
                    target_actor_id: rin.clone(),
                },
            ],
        )
        .await
        .expect("join participants");

    mock.wait_for_captured("mock-seq-aria", 1, Duration::from_secs(3))
        .await;
    mock.wait_for_captured("mock-seq-chloe", 1, Duration::from_secs(3))
        .await;
    mock.wait_for_captured("mock-seq-rin", 1, Duration::from_secs(3))
        .await;
    tokio::time::sleep(Duration::from_millis(80)).await;

    // Part 1: Priority order ("chloe" before "aria") + pass fallback (no extra router call on pass).
    control
        .append_room_events(
            &alice,
            &room.id,
            vec![RoomEventKind::MessagePosted {
                message_id: "msg-seq-1".into(),
                content: "Check pass fallback".to_string(),
                in_reply_to: None,
            }],
        )
        .await
        .expect("post part 1");

    wait_for_event(&control, &room.id, Duration::from_secs(3), |ev| {
        matches!(
            &ev.kind,
            RoomEventKind::MessagePosted { content, .. }
                if content == "Chloe passed, I am stepping in"
        )
    })
    .await;
    mock.wait_for_captured("mock-seq-router", 2, Duration::from_secs(3))
        .await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(mock.captured_for("mock-seq-router").len(), 2);
    assert_eq!(
        *call_order.lock().expect("order"),
        vec!["chloe".to_string(), "aria".to_string()]
    );

    // Part 2: Anti-starvation — aria <-> chloe ping-pong defers aria to Tier 2 while rin waits;
    // rin posts and router returns [] which clears Tier 2 aria cleanly.
    call_order.lock().expect("order").clear();
    control
        .append_room_events(
            &alice,
            &room.id,
            vec![RoomEventKind::MessagePosted {
                message_id: "msg-seq-2".into(),
                content: "Open round".to_string(),
                in_reply_to: None,
            }],
        )
        .await
        .expect("post part 2");

    wait_for_event(&control, &room.id, Duration::from_secs(5), |ev| {
        matches!(
            &ev.kind,
            RoomEventKind::MessagePosted { content, .. }
                if content == "Wait, stop arguing and check the evidence."
        )
    })
    .await;
    mock.wait_for_captured("mock-seq-router", 6, Duration::from_secs(3))
        .await;
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert_eq!(
        *call_order.lock().expect("order"),
        vec!["aria".to_string(), "chloe".to_string(), "rin".to_string()]
    );
    assert_eq!(mock.captured_for("mock-seq-aria").len(), 3);
    assert_eq!(mock.captured_for("mock-seq-chloe").len(), 3);
    assert_eq!(mock.captured_for("mock-seq-rin").len(), 2);

    assert_eq!(
        mock.peak_concurrent_among(&["mock-seq-aria", "mock-seq-chloe", "mock-seq-rin"]),
        1,
        "peak concurrency under max_concurrent_turns=1 must be strictly 1"
    );

    // Part 3: Clearing max_concurrent_turns to None restores parallel execution immediately.
    mock.clear_concurrency_snapshots();
    control
        .append_room_events(
            &admin,
            &room.id,
            vec![RoomEventKind::RoomMetadataUpdated {
                title: "Mafia Plaza Unlimited".to_string(),
                max_concurrent_turns: None,
            }],
        )
        .await
        .expect("clear max_concurrent_turns");
    let updated_room = control.get_room(&admin, &room.id).expect("get room");
    assert_eq!(updated_room.title, "Mafia Plaza Unlimited");
    assert_eq!(updated_room.max_concurrent_turns, None);

    control
        .append_room_events(
            &alice,
            &room.id,
            vec![RoomEventKind::MessagePosted {
                message_id: "msg-seq-3".into(),
                content: "Parallel check".to_string(),
                in_reply_to: None,
            }],
        )
        .await
        .expect("post parallel check");

    mock.wait_for_captured("mock-seq-aria", 4, Duration::from_secs(3))
        .await;
    mock.wait_for_captured("mock-seq-chloe", 4, Duration::from_secs(3))
        .await;
    mock.wait_for_captured("mock-seq-rin", 3, Duration::from_secs(3))
        .await;
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(
        mock.peak_concurrent_among(&["mock-seq-aria", "mock-seq-chloe", "mock-seq-rin"]) >= 2,
        "expected parallel overlap once max_concurrent_turns is cleared to None"
    );

    server_task.abort();
}

#[tokio::test]
async fn scenario_per_actor_cross_room_serialization_aggregation_and_self_join_suppression() {
    let dir = tempdir().expect("tempdir");
    let (mock_url, mock) = MockResponsesServer::start().await;

    let started = start_server(ServerOptions::new(
        dir.path().join("fathom.db"),
        "127.0.0.1:0".parse().expect("addr"),
    ))
    .await
    .expect("start server");
    let control = started.control.clone();
    let server_task = tokio::spawn(async move {
        let _ = started.run().await;
    });

    configure_mock_models(
        &control,
        &mock_url,
        &[("fathom", "mock-fathom"), ("peer", "mock-peer")],
    )
    .await;

    let admin = ActorId::new("admin");
    let alice = ActorId::new("alice");
    control
        .create_actor(
            &admin,
            CreateActorRequest {
                parent_gen_id: control.snapshot().gen_id,
                reason: "add alice".to_string(),
                id: alice.clone(),
                display_name: "Alice".to_string(),
                profile: "Human".to_string(),
                debounce_ms: 0,
                disabled: false,
                managed_agent: None,
            },
        )
        .expect("create alice");

    let fathom = ActorId::new("fathom");
    let peer = ActorId::new("peer");
    for (id, name, profile, domains) in [
        (
            &fathom,
            "Fathom",
            "fathom",
            std::collections::BTreeSet::from(["harness".to_string()]),
        ),
        (&peer, "Peer", "peer", std::collections::BTreeSet::new()),
    ] {
        control
            .create_actor(
                &admin,
                CreateActorRequest {
                    parent_gen_id: control.snapshot().gen_id,
                    reason: format!("add {id}"),
                    id: id.clone(),
                    display_name: name.to_string(),
                    profile: "Assistant".to_string(),
                    debounce_ms: 0,
                    disabled: false,
                    managed_agent: Some(UpsertManagedAgentInput {
                        soul: "Follow instructions cleanly.".to_string(),
                        model_profile_id: Some(profile.to_string()),
                        capability_domains: domains,
                    }),
                },
            )
            .expect("create actor");
    }

    // Enqueue Part A steps: lobby join pass, harness__create_room(self + peer), lobby confirm post.
    mock.enqueue(
        "mock-fathom",
        vec![
            MockStep::pass(), // #1: lobby join wake
            MockStep::tool(
                "harness__create_room",
                json!({
                    "id": "room-sub",
                    "title": "Sub Room",
                    "participant_ids": ["admin", "fathom", "peer"]
                }),
            ), // #2: lobby creates room-sub with fathom self-joining
            MockStep::tool(
                "room__post_message",
                json!({ "content": "Created room-sub." }),
            ), // #3: lobby finishes create_room turn
            MockStep::pass(), // #4: room-1 join wake
            MockStep::pass(), // #5: room-2 join wake
            MockStep::pass(), // #6: room-3 join wake
        ],
    );
    mock.enqueue("mock-peer", vec![MockStep::pass()]);

    let lobby = control
        .create_room(
            &admin,
            CreateRoomRequest {
                id: Some(RoomId::new("lobby")),
                title: "Lobby".to_string(),
                max_concurrent_turns: None,
            },
        )
        .expect("create lobby");
    control
        .append_room_events(
            &admin,
            &lobby.id,
            vec![
                RoomEventKind::ParticipantAdded {
                    target_actor_id: admin.clone(),
                },
                RoomEventKind::ParticipantAdded {
                    target_actor_id: alice.clone(),
                },
                RoomEventKind::ParticipantAdded {
                    target_actor_id: fathom.clone(),
                },
            ],
        )
        .await
        .expect("join lobby");
    mock.wait_for_captured("mock-fathom", 1, Duration::from_secs(3))
        .await;
    tokio::time::sleep(Duration::from_millis(60)).await;

    // Trigger Part A: fathom adds itself + peer to room-sub.
    control
        .append_room_events(
            &alice,
            &lobby.id,
            vec![RoomEventKind::MessagePosted {
                message_id: "msg-self-join-1".into(),
                content: "Create room-sub with admin, fathom, and peer.".to_string(),
                in_reply_to: None,
            }],
        )
        .await
        .expect("ask create room-sub");

    wait_for_event(&control, &lobby.id, Duration::from_secs(3), |ev| {
        matches!(
            &ev.kind,
            RoomEventKind::MessagePosted { content, .. } if content == "Created room-sub."
        )
    })
    .await;
    // Peer was added by fathom -> peer wakes in room-sub, whereas fathom added ITSELF -> no self-wake!
    mock.wait_for_captured("mock-peer", 1, Duration::from_secs(3))
        .await;
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert_eq!(mock.captured_for("mock-peer").len(), 1);
    assert_eq!(
        mock.captured_for("mock-fathom").len(),
        3,
        "fathom must NOT wake on its own ParticipantAdded in room-sub"
    );

    // Part B: Cross-room per-actor FIFO serialization + wake aggregation.
    let turn_order: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let room2_prompts: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let room1_started = Arc::new(Notify::new());
    let dynamic_step = {
        let turn_order = turn_order.clone();
        let room2_prompts = room2_prompts.clone();
        let room1_started = room1_started.clone();
        MockStep::dynamic(move |body| {
            let system_text = body["input"][0]["content"][0]["text"]
                .as_str()
                .unwrap_or_default();
            let room_id = system_text
                .lines()
                .find_map(|line| line.strip_prefix("room_id: "))
                .unwrap_or("unknown")
                .to_string();
            let serialized_body = body.to_string();

            turn_order
                .lock()
                .expect("turn_order lock")
                .push(room_id.clone());
            if room_id == "room-2" {
                room2_prompts
                    .lock()
                    .expect("room2_prompts lock")
                    .push(serialized_body.clone());
            }

            if room_id == "room-1" && !serialized_body.contains("r1-msg-2") {
                room1_started.notify_one();
                MockStep::pass().with_delay(Duration::from_millis(160))
            } else {
                MockStep::pass().with_delay(Duration::from_millis(20))
            }
        })
    };
    mock.enqueue("mock-fathom", vec![dynamic_step; 4]);

    let r1 = RoomId::new("room-1");
    let r2 = RoomId::new("room-2");
    let r3 = RoomId::new("room-3");
    for (id, title) in [(&r1, "Room 1"), (&r2, "Room 2"), (&r3, "Room 3")] {
        control
            .create_room(
                &admin,
                CreateRoomRequest {
                    id: Some(id.clone()),
                    title: title.to_string(),
                    max_concurrent_turns: None,
                },
            )
            .expect("create room");
        control
            .append_room_events(
                &admin,
                id,
                vec![
                    RoomEventKind::ParticipantAdded {
                        target_actor_id: admin.clone(),
                    },
                    RoomEventKind::ParticipantAdded {
                        target_actor_id: alice.clone(),
                    },
                    RoomEventKind::ParticipantAdded {
                        target_actor_id: fathom.clone(),
                    },
                ],
            )
            .await
            .expect("join room");
    }

    mock.wait_for_captured("mock-fathom", 6, Duration::from_secs(3))
        .await;
    tokio::time::sleep(Duration::from_millis(80)).await;
    mock.clear_concurrency_snapshots();

    // Start slow turn in room-1 and wait until room-1's runner actually holds fathom's turn lock.
    control
        .append_room_events(
            &alice,
            &r1,
            vec![RoomEventKind::MessagePosted {
                message_id: "msg-r1-1".into(),
                content: "r1-msg-1".to_string(),
                in_reply_to: None,
            }],
        )
        .await
        .expect("post r1-msg-1");
    tokio::time::timeout(Duration::from_secs(3), room1_started.notified())
        .await
        .expect("room-1 should enter mock turn");

    // While fathom holds lock in room-1:
    // 1) Queue 2 distinct wakes in room-2 (aggregated into 1 turn while waiting on actor_turn_lock, FIFO #1).
    control
        .append_room_events(
            &alice,
            &r2,
            vec![RoomEventKind::MessagePosted {
                message_id: "msg-r2-1".into(),
                content: "r2-msg-1".to_string(),
                in_reply_to: None,
            }],
        )
        .await
        .expect("post r2-msg-1");
    tokio::time::sleep(Duration::from_millis(15)).await;
    control
        .append_room_events(
            &alice,
            &r2,
            vec![RoomEventKind::MessagePosted {
                message_id: "msg-r2-2".into(),
                content: "r2-msg-2".to_string(),
                in_reply_to: None,
            }],
        )
        .await
        .expect("post r2-msg-2");
    tokio::time::sleep(Duration::from_millis(15)).await;

    // 2) Queue 1 message in room-3 (FIFO #2).
    control
        .append_room_events(
            &alice,
            &r3,
            vec![RoomEventKind::MessagePosted {
                message_id: "msg-r3-1".into(),
                content: "r3-msg-1".to_string(),
                in_reply_to: None,
            }],
        )
        .await
        .expect("post r3-msg-1");
    tokio::time::sleep(Duration::from_millis(15)).await;

    // 3) Queue follow-up in room-1 while room-1 is still busy (joins back of FIFO queue, FIFO #3).
    control
        .append_room_events(
            &alice,
            &r1,
            vec![RoomEventKind::MessagePosted {
                message_id: "msg-r1-2".into(),
                content: "r1-msg-2".to_string(),
                in_reply_to: None,
            }],
        )
        .await
        .expect("post r1-msg-2");

    mock.wait_for_captured("mock-fathom", 10, Duration::from_secs(5))
        .await;
    tokio::time::sleep(Duration::from_millis(100)).await;

    assert_eq!(
        mock.peak_concurrent_among(&["mock-fathom"]),
        1,
        "fathom must never execute turns across rooms concurrently"
    );
    assert_eq!(
        *turn_order.lock().expect("turn_order lock"),
        vec![
            "room-1".to_string(),
            "room-2".to_string(),
            "room-3".to_string(),
            "room-1".to_string(),
        ]
    );
    let r2_captured = room2_prompts.lock().expect("room2_prompts lock");
    assert_eq!(
        r2_captured.len(),
        1,
        "room-2 wakes must aggregate into 1 turn"
    );
    assert!(r2_captured[0].contains("r2-msg-1"));
    assert!(r2_captured[0].contains("r2-msg-2"));
    assert_eq!(mock.captured_for("mock-fathom").len(), 10);

    server_task.abort();
}
