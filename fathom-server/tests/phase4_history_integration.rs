use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::State;
use axum::http::header::CONTENT_TYPE;
use axum::response::IntoResponse;
use axum::routing::post;
use axum::{Json, Router};
use fathom_protocol::{
    ActorId, CommitConfigGenerationRequest, CreateActorRequest, CreateRoomRequest,
    CreateWorkspaceRequest, ExecutionStatus, ModelApi, ModelProfile, ModelProvider, RoomEvent,
    RoomEventKind, RoomId, SearchRoomEventsResponse, UpsertManagedAgentInput, WorkspaceId,
};
use fathom_server::{ControlPlane, ServerOptions, start_server};
use serde_json::{Value, json};
use tempfile::tempdir;
use tokio::net::TcpListener;
use tokio::sync::Notify;

#[derive(Clone)]
struct MockToolCall {
    name: String,
    args_json: String,
}

#[derive(Clone)]
enum MockStep {
    Fixed {
        calls: Vec<MockToolCall>,
        assistant_text: Option<String>,
    },
    Dynamic(Arc<dyn Fn(&Value) -> MockStep + Send + Sync>),
}

impl MockStep {
    fn pass() -> Self {
        Self::tool("room__pass", json!({}))
    }

    fn text(text: impl Into<String>) -> Self {
        Self::Fixed {
            calls: Vec::new(),
            assistant_text: Some(text.into()),
        }
    }

    fn tool(name: &str, args: Value) -> Self {
        Self::Fixed {
            calls: vec![MockToolCall {
                name: name.to_string(),
                args_json: args.to_string(),
            }],
            assistant_text: None,
        }
    }

    fn dynamic<F>(f: F) -> Self
    where
        F: Fn(&Value) -> MockStep + Send + Sync + 'static,
    {
        Self::Dynamic(Arc::new(f))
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
}

impl MockResponsesServer {
    async fn start() -> (String, Self) {
        let state = Self {
            inner: Arc::new(MockResponsesInner {
                queues: Mutex::new(BTreeMap::new()),
                captured: Mutex::new(BTreeMap::new()),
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

    {
        let mut guard = server.inner.captured.lock().expect("captured lock");
        guard.entry(model.clone()).or_default().push(body.clone());
    }

    let mut step = {
        let mut guard = server.inner.queues.lock().expect("queues lock");
        let queue = guard.entry(model).or_default();
        if queue.is_empty() {
            MockStep::pass()
        } else {
            queue.remove(0)
        }
    };
    server.notify.notify_waiters();

    loop {
        match step {
            MockStep::Dynamic(func) => {
                step = func(&body);
            }
            MockStep::Fixed {
                calls,
                assistant_text,
            } => {
                let mut sse = String::new();
                for (idx, call) in calls.iter().enumerate() {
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

                if let Some(text) = assistant_text {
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

                let completed = json!({
                    "type": "response.completed",
                    "response": {
                        "usage": {
                            "input_tokens": 400,
                            "output_tokens": 30,
                            "total_tokens": 430,
                            "input_tokens_details": {
                                "cached_tokens": 300,
                            }
                        }
                    }
                });
                sse.push_str(&format!("data: {completed}\n\n"));
                sse.push_str("data: [DONE]\n\n");

                return ([(CONTENT_TYPE, "text/event-stream")], sse).into_response();
            }
        }
    }
}

fn register_profile(control: &ControlPlane, mock_url: &str, profile_id: &str, model_name: &str) {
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
    payload.global.model_profiles.insert(
        profile_id.to_string(),
        ModelProfile {
            id: profile_id.to_string(),
            provider_id: "mock".to_string(),
            model: model_name.to_string(),
            temperature: None,
            max_tokens: Some(1024),
            context_window: Some(32_768),
            reasoning_effort: None,
        },
    );
    control
        .commit_config_generation(
            &admin,
            CommitConfigGenerationRequest {
                parent_gen_id: snap.gen_id,
                reason: format!("register {profile_id}"),
                payload,
            },
        )
        .expect("commit profile");
}

fn create_human(control: &ControlPlane, id: &str) -> ActorId {
    let admin = ActorId::new("admin");
    let snap = control.snapshot();
    let actor_id = ActorId::new(id);
    control
        .create_actor(
            &admin,
            CreateActorRequest {
                parent_gen_id: snap.gen_id,
                reason: format!("create human {id}"),
                id: actor_id.clone(),
                display_name: id.to_string(),
                profile: "Human".to_string(),
                debounce_ms: 0,
                disabled: false,
                managed_agent: None,
            },
        )
        .expect("create human");
    actor_id
}

fn create_managed_agent(
    control: &ControlPlane,
    id: &str,
    model_profile_id: &str,
    domains: &[&str],
) -> ActorId {
    let admin = ActorId::new("admin");
    let snap = control.snapshot();
    let actor_id = ActorId::new(id);
    control
        .create_actor(
            &admin,
            CreateActorRequest {
                parent_gen_id: snap.gen_id,
                reason: format!("create agent {id}"),
                id: actor_id.clone(),
                display_name: id.to_string(),
                profile: "Assistant".to_string(),
                debounce_ms: 0,
                disabled: false,
                managed_agent: Some(UpsertManagedAgentInput {
                    soul: "Be concise and rely on verified tool outputs.".to_string(),
                    model_profile_id: Some(model_profile_id.to_string()),
                    capability_domains: domains.iter().map(|s| (*s).to_string()).collect(),
                }),
            },
        )
        .expect("create agent");
    actor_id
}

async fn wait_for_event<F>(
    control: &ControlPlane,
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
            panic!("timed out waiting for event in `{room_id}`; events={dump:#?}");
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

fn collect_input_text(body: &Value) -> String {
    let mut parts = Vec::new();
    if let Some(items) = body.get("input").and_then(Value::as_array) {
        for item in items {
            if let Some(blocks) = item.get("content").and_then(Value::as_array) {
                for block in blocks {
                    if let Some(text) = block.get("text").and_then(Value::as_str) {
                        parts.push(text.to_string());
                    }
                }
            }
        }
    }
    parts.join("\n")
}

fn collect_function_outputs(body: &Value) -> Vec<String> {
    body.get("input")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter(|item| {
                    item.get("type").and_then(Value::as_str) == Some("function_call_output")
                })
                .filter_map(|item| {
                    item.get("output")
                        .and_then(Value::as_str)
                        .map(str::to_string)
                })
                .collect()
        })
        .unwrap_or_default()
}

fn contains_rfc3339_ts(text: &str) -> bool {
    let bytes = text.as_bytes();
    let mut i = 0usize;
    while i + 23 <= bytes.len() {
        if &bytes[i..i + 3] == b"ts=" {
            let ts = &bytes[i + 3..i + 23];
            let valid = ts[0..4].iter().all(u8::is_ascii_digit)
                && ts[4] == b'-'
                && ts[5..7].iter().all(u8::is_ascii_digit)
                && ts[7] == b'-'
                && ts[8..10].iter().all(u8::is_ascii_digit)
                && ts[10] == b'T'
                && ts[11..13].iter().all(u8::is_ascii_digit)
                && ts[13] == b':'
                && ts[14..16].iter().all(u8::is_ascii_digit)
                && ts[16] == b':'
                && ts[17..19].iter().all(u8::is_ascii_digit)
                && ts[19] == b'Z';
            if valid {
                return true;
            }
        }
        i += 1;
    }
    false
}

#[tokio::test]
async fn compacted_history_recall_recovers_evicted_verbatim_detail_via_history_domain() {
    let dir = tempdir().expect("tempdir");
    let db_path = dir.path().join("fathom.db");
    let (mock_url, mock) = MockResponsesServer::start().await;

    let started = start_server(ServerOptions::new(
        db_path,
        "127.0.0.1:0".parse().expect("addr"),
    ))
    .await
    .expect("start server");
    let control = started.control.clone();
    let admin = ActorId::new("admin");

    register_profile(&control, &mock_url, "hist-profile", "hist-model");
    let alice = create_human(&control, "alice");
    let agent = create_managed_agent(&control, "agent", "hist-profile", &["history"]);
    let room = control
        .create_room(
            &admin,
            CreateRoomRequest {
                id: Some(RoomId::new("room-compact-recall")),
                title: "Compact Recall".to_string(),
                max_concurrent_turns: None,
            },
        )
        .expect("create room");

    let pre_search_prompt: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let pre_search_prompt_hook = Arc::clone(&pre_search_prompt);

    let router_handler = MockStep::dynamic(move |body| {
        if body.get("tools").is_none() {
            return MockStep::text("Summary: working on CI caching setup.");
        }

        let input_text = collect_input_text(body);
        let outputs = collect_function_outputs(body);

        if let Some(read_out) = outputs
            .iter()
            .find(|out| out.contains("message id=") && out.contains("LEGACY_HEADER="))
        {
            let value = read_out
                .split("LEGACY_HEADER=")
                .nth(1)
                .expect("LEGACY_HEADER prefix")
                .chars()
                .take_while(|c| !c.is_whitespace() && *c != '.')
                .collect::<String>();
            return MockStep::tool(
                "room__post_message",
                json!({ "content": format!("Recovered verbatim header: {value}") }),
            );
        }

        if let Some(search_out) = outputs
            .iter()
            .find(|out| out.contains("from=alice:") && !out.contains("message id="))
        {
            let seq_str = search_out
                .split("- [seq=")
                .nth(1)
                .expect("seq hit prefix")
                .chars()
                .take_while(char::is_ascii_digit)
                .collect::<String>();
            let around_seq: u64 = seq_str.parse().expect("parse hit seq");
            return MockStep::tool(
                "history__read_events",
                json!({ "around_seq": around_seq, "before": 0, "after": 0 }),
            );
        }

        if input_text.contains("What was the exact value of LEGACY_HEADER") {
            let through_seq: u64 = input_text
                .split("## Compacted History Summary (through seq=")
                .nth(1)
                .expect("compacted through_seq header")
                .chars()
                .take_while(char::is_ascii_digit)
                .collect::<String>()
                .parse()
                .expect("parse compacted through_seq");
            let mut slot = pre_search_prompt_hook.lock().expect("prompt capture lock");
            if slot.is_none() {
                *slot = Some(input_text);
            }
            return MockStep::tool(
                "history__search_messages",
                json!({ "query": "LEGACY_HEADER", "before_seq": through_seq + 1 }),
            );
        }

        if input_text.contains("Initial requirement: set LEGACY_HEADER=X-Fathom-V2-Alpha") {
            return MockStep::tool("room__compact", json!({ "focus": "CI caching" }));
        }

        if input_text.contains("## Compacted History Summary") {
            return MockStep::tool(
                "room__post_message",
                json!({ "content": "Compacted history." }),
            );
        }

        MockStep::pass()
    });
    mock.enqueue("hist-model", vec![router_handler; 16]);

    control
        .append_room_events(
            &admin,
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
        .expect("add participants");
    mock.wait_for_captured("hist-model", 1, Duration::from_secs(3))
        .await;

    control
        .append_room_events(
            &alice,
            &room.id,
            vec![RoomEventKind::MessagePosted {
                message_id: "msg-legacy".into(),
                content: "Initial requirement: set LEGACY_HEADER=X-Fathom-V2-Alpha. Next topic: CI caching setup.".to_string(),
                in_reply_to: None,
            }],
        )
        .await
        .expect("post initial message");

    wait_for_event(&control, &room.id, Duration::from_secs(5), |ev| {
        matches!(ev.kind, RoomEventKind::AgentCompacted { .. })
    })
    .await;
    wait_for_event(&control, &room.id, Duration::from_secs(5), |ev| {
        matches!(
            &ev.kind,
            RoomEventKind::MessagePosted { content, .. } if content == "Compacted history."
        )
    })
    .await;

    control
        .append_room_events(
            &alice,
            &room.id,
            vec![RoomEventKind::MessagePosted {
                message_id: "msg-question".into(),
                content:
                    "What was the exact value of LEGACY_HEADER we discussed before compaction?"
                        .to_string(),
                in_reply_to: None,
            }],
        )
        .await
        .expect("post question");

    wait_for_event(&control, &room.id, Duration::from_secs(5), |ev| {
        matches!(
            &ev.kind,
            RoomEventKind::MessagePosted { content, .. }
                if content == "Recovered verbatim header: X-Fathom-V2-Alpha"
        )
    })
    .await;

    let captured_prompt = pre_search_prompt
        .lock()
        .expect("prompt lock")
        .clone()
        .expect("captured post-compaction prompt");
    assert!(
        captured_prompt.contains("## Compacted History Summary (through seq="),
        "expected compacted history header in prompt:\n{captured_prompt}"
    );
    assert!(
        captured_prompt.contains("history__search_messages")
            && captured_prompt.contains("history__read_events")
            && captured_prompt.contains("history__get_execution"),
        "expected history recall guidance in prompt:\n{captured_prompt}"
    );
    assert!(
        !captured_prompt.contains("X-Fathom-V2-Alpha"),
        "evicted verbatim header must not appear in compacted prompt:\n{captured_prompt}"
    );
    assert!(
        contains_rfc3339_ts(&captured_prompt),
        "expected RFC 3339 UTC timestamp in prompt:\n{captured_prompt}"
    );

    let executions = control
        .list_executions(&admin, Some(&room.id))
        .expect("list executions");
    assert!(
        executions.iter().any(|exec| {
            exec.action_id == "history__search_messages"
                && exec.status == ExecutionStatus::Succeeded
        }),
        "expected succeeded history__search_messages execution: {executions:#?}"
    );
    assert!(
        executions.iter().any(|exec| {
            exec.action_id == "history__read_events" && exec.status == ExecutionStatus::Succeeded
        }),
        "expected succeeded history__read_events execution: {executions:#?}"
    );
}

#[tokio::test]
async fn history_fts_backfill_on_existing_db_and_http_search_endpoint() {
    let dir = tempdir().expect("tempdir");
    let db_path = dir.path().join("fathom.db");
    let admin = ActorId::new("admin");
    let room_backfill = RoomId::new("room-backfill");
    let room_other = RoomId::new("room-other");

    let admin_token = {
        let started1 = start_server(ServerOptions::new(
            db_path.clone(),
            "127.0.0.1:0".parse().expect("addr"),
        ))
        .await
        .expect("start server 1");
        let token = started1
            .bootstrap_admin_token
            .clone()
            .expect("bootstrap admin token");
        let alice = create_human(&started1.control, "alice");

        started1
            .control
            .create_room(
                &admin,
                CreateRoomRequest {
                    id: Some(room_backfill.clone()),
                    title: "Backfill Target".to_string(),
                    max_concurrent_turns: None,
                },
            )
            .expect("create room-backfill");
        started1
            .control
            .create_room(
                &admin,
                CreateRoomRequest {
                    id: Some(room_other.clone()),
                    title: "Other Room".to_string(),
                    max_concurrent_turns: None,
                },
            )
            .expect("create room-other");

        started1
            .control
            .append_room_events(
                &alice,
                &room_backfill,
                vec![
                    RoomEventKind::MessagePosted {
                        message_id: "m1".into(),
                        content: "legacy_keyword alpha deployment".to_string(),
                        in_reply_to: None,
                    },
                    RoomEventKind::MessagePosted {
                        message_id: "m2".into(),
                        content: "unrelated heartbeat check".to_string(),
                        in_reply_to: None,
                    },
                    RoomEventKind::MessagePosted {
                        message_id: "m3".into(),
                        content: "legacy_keyword beta rollback".to_string(),
                        in_reply_to: None,
                    },
                ],
            )
            .await
            .expect("append room-backfill messages");

        started1
            .control
            .append_room_events(
                &alice,
                &room_other,
                vec![RoomEventKind::MessagePosted {
                    message_id: "m4".into(),
                    content: "legacy_keyword secret other room".to_string(),
                    in_reply_to: None,
                }],
            )
            .await
            .expect("append room-other messages");

        // Simulate upgrading an existing SQLite database whose room_events rows predated room_events_fts.
        started1
            .control
            .store()
            .with_conn(|conn| {
                conn.execute("DELETE FROM room_events_fts", [])?;
                Ok(())
            })
            .expect("clear room_events_fts");

        drop(started1);
        token
    };

    let started2 = start_server(ServerOptions::new(
        db_path,
        "127.0.0.1:0".parse().expect("addr"),
    ))
    .await
    .expect("start server 2");
    let addr = started2.addr;
    let server_task = tokio::spawn(async move {
        let _ = started2.run().await;
    });

    let client = reqwest::Client::new();
    let resp = client
        .get(format!(
            "http://{addr}/v1/rooms/room-backfill/events/search?q=legacy_keyword"
        ))
        .bearer_auth(&admin_token)
        .send()
        .await
        .expect("GET search endpoint");
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    let body: SearchRoomEventsResponse = resp.json().await.expect("parse search response");
    assert_eq!(
        body.hits.len(),
        2,
        "unexpected search hits: {:#?}",
        body.hits
    );
    assert!(
        body.hits.iter().all(|hit| hit.room_id == room_backfill),
        "hits leaked across rooms: {:#?}",
        body.hits
    );
    let contents: BTreeSet<&str> = body.hits.iter().map(|h| h.content.as_str()).collect();
    assert!(contents.contains("legacy_keyword alpha deployment"));
    assert!(contents.contains("legacy_keyword beta rollback"));
    assert!(!contents.contains("legacy_keyword secret other room"));

    let limited_resp = client
        .get(format!(
            "http://{addr}/v1/rooms/room-backfill/events/search?q=legacy_keyword&limit=1"
        ))
        .bearer_auth(&admin_token)
        .send()
        .await
        .expect("GET limited search endpoint");
    assert_eq!(limited_resp.status(), reqwest::StatusCode::OK);
    let limited: SearchRoomEventsResponse = limited_resp.json().await.expect("parse limited body");
    assert_eq!(limited.hits.len(), 1);

    server_task.abort();
}

#[tokio::test]
async fn shell_domain_injects_detected_os_and_shell_into_prompt_and_tool_schema() {
    let dir = tempdir().expect("tempdir");
    let db_path = dir.path().join("fathom.db");
    let (mock_url, mock) = MockResponsesServer::start().await;

    let started = start_server(ServerOptions::new(
        db_path,
        "127.0.0.1:0".parse().expect("addr"),
    ))
    .await
    .expect("start server");
    let control = started.control.clone();
    let admin = ActorId::new("admin");

    register_profile(&control, &mock_url, "shell-profile", "shell-model");
    let alice = create_human(&control, "alice");
    let builder = create_managed_agent(&control, "builder", "shell-profile", &["shell", "history"]);
    let room = control
        .create_room(
            &admin,
            CreateRoomRequest {
                id: Some(RoomId::new("room-shell")),
                title: "Shell Runtime".to_string(),
                max_concurrent_turns: None,
            },
        )
        .expect("create room");
    let ws_dir = dir.path().join("ws");
    std::fs::create_dir_all(&ws_dir).expect("create ws dir");
    let ws = control
        .create_workspace(
            &admin,
            CreateWorkspaceRequest {
                id: Some(WorkspaceId::new("ws-shell")),
                project_id: None,
                name: "ws".to_string(),
                root_path: ws_dir.display().to_string(),
            },
        )
        .expect("create workspace");

    let captured_first_shell_req: Arc<Mutex<Option<Value>>> = Arc::new(Mutex::new(None));
    let captured_first_shell_hook = Arc::clone(&captured_first_shell_req);

    let handler = MockStep::dynamic(move |body| {
        let input_text = collect_input_text(body);
        let outputs = collect_function_outputs(body);

        if outputs.iter().any(|out| out.contains("SHELL_RUNTIME_OK")) {
            return MockStep::tool(
                "room__post_message",
                json!({ "content": "Shell check passed." }),
            );
        }

        if input_text.contains("Check your shell environment") {
            let mut slot = captured_first_shell_hook
                .lock()
                .expect("capture shell request lock");
            if slot.is_none() {
                *slot = Some(body.clone());
            }
            return MockStep::tool(
                "shell__run",
                json!({ "command": "echo SHELL_RUNTIME_OK", "path": "workspace://ws" }),
            );
        }

        MockStep::pass()
    });
    mock.enqueue("shell-model", vec![handler; 8]);

    control
        .append_room_events(
            &admin,
            &room.id,
            vec![
                RoomEventKind::WorkspaceAttached {
                    workspace_id: ws.id,
                    alias: "ws".to_string(),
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
        .expect("add participants");
    mock.wait_for_captured("shell-model", 1, Duration::from_secs(3))
        .await;

    control
        .append_room_events(
            &alice,
            &room.id,
            vec![RoomEventKind::MessagePosted {
                message_id: "msg-shell".into(),
                content: "Check your shell environment and echo SHELL_RUNTIME_OK.".to_string(),
                in_reply_to: None,
            }],
        )
        .await
        .expect("post shell check message");

    wait_for_event(&control, &room.id, Duration::from_secs(5), |ev| {
        matches!(
            &ev.kind,
            RoomEventKind::MessagePosted { content, .. } if content == "Shell check passed."
        )
    })
    .await;

    let req = captured_first_shell_req
        .lock()
        .expect("captured shell req lock")
        .clone()
        .expect("captured shell request");

    assert_eq!(req["input"][0]["role"], "system");
    let stable_prefix = req["input"][0]["content"][0]["text"]
        .as_str()
        .expect("stable prefix text");
    assert!(
        stable_prefix.contains("shell__run")
            && stable_prefix.contains("os=")
            && stable_prefix.contains("shell="),
        "expected host runtime details in stable_prefix:\n{stable_prefix}"
    );
    assert!(
        !stable_prefix.contains("system__get_time"),
        "legacy system__get_time must not exist in stable_prefix"
    );

    let tools = req["tools"].as_array().expect("tools array");
    let tool_names: BTreeSet<&str> = tools
        .iter()
        .filter_map(|tool| tool.get("name").and_then(Value::as_str))
        .collect();
    assert!(tool_names.contains("shell__run"));
    assert!(tool_names.contains("history__search_messages"));
    assert!(!tool_names.contains("system__get_time"));

    let shell_tool = tools
        .iter()
        .find(|tool| tool.get("name").and_then(Value::as_str) == Some("shell__run"))
        .expect("shell__run schema");
    let shell_desc = shell_tool
        .get("description")
        .and_then(Value::as_str)
        .expect("shell__run description");
    assert!(
        shell_desc.contains("Host runtime:")
            && shell_desc.contains("os=")
            && shell_desc.contains("shell="),
        "expected detected OS/shell in shell__run description: {shell_desc}"
    );

    let executions = control
        .list_executions(&admin, Some(&room.id))
        .expect("list executions");
    let shell_exec = executions
        .iter()
        .find(|exec| exec.action_id == "shell__run" && exec.status == ExecutionStatus::Succeeded)
        .expect("succeeded shell__run execution");
    let result_text = shell_exec
        .result_payload
        .as_deref()
        .unwrap_or(&shell_exec.result_message);
    assert!(
        result_text.contains("SHELL_RUNTIME_OK"),
        "expected SHELL_RUNTIME_OK in shell__run result: {result_text}"
    );
}
