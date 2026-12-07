use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::State;
use axum::http::header::CONTENT_TYPE;
use axum::response::IntoResponse;
use axum::routing::post;
use axum::{Json, Router};
use fathom_protocol::{
    ActorId, AppendMemoryInboxRequest, ArchiveMemoryInboxRequest, CommitConfigGenerationRequest,
    CreateActorRequest, CreateMemoryStoreRequest, CreateRoomRequest, CreateScheduleRequest,
    CreateWorkspaceRequest, ExecutionStatus, MemoryId, MemoryReaders, ModelApi, ModelProfile,
    ModelProvider, PolicyEffect, PolicyRule, RoomEvent, RoomEventKind, RoomId, RoomVisibilityRule,
    SYSTEM_FRICTION_MEMORY_ID, SYSTEM_ROOM_ID, ScheduleId, ScheduleRun, ScheduleRunOutcome,
    ScheduleSpecKind, UpdateMemoryStoreRequest, UpsertManagedAgentInput,
    UpsertMemoryCuratedRequest,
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

type DynamicResolver = Arc<dyn Fn(&Value) -> MockStep + Send + Sync>;

#[derive(Clone)]
struct MockStep {
    calls: Vec<MockToolCall>,
    dynamic: Option<DynamicResolver>,
}

impl MockStep {
    fn pass() -> Self {
        Self::tool("room__pass", json!({}))
    }

    fn tool(name: &str, args: Value) -> Self {
        Self {
            calls: vec![MockToolCall {
                name: name.to_string(),
                args_json: args.to_string(),
            }],
            dynamic: None,
        }
    }

    fn tools(calls: Vec<(&str, Value)>) -> Self {
        Self {
            calls: calls
                .into_iter()
                .map(|(n, a)| MockToolCall {
                    name: n.to_string(),
                    args_json: a.to_string(),
                })
                .collect(),
            dynamic: None,
        }
    }

    fn dynamic<F>(resolver: F) -> Self
    where
        F: Fn(&Value) -> MockStep + Send + Sync + 'static,
    {
        Self {
            calls: Vec::new(),
            dynamic: Some(Arc::new(resolver)),
        }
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

    if let Some(resolver) = step.dynamic.take() {
        step = resolver(&body);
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

    ([(CONTENT_TYPE, "text/event-stream")], sse).into_response()
}

fn register_mock_profiles(control: &ControlPlane, mock_url: &str, models: &[(&str, &str)]) {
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
    control
        .commit_config_generation(
            &admin,
            CommitConfigGenerationRequest {
                parent_gen_id: snap.gen_id,
                reason: "register mock profiles".to_string(),
                payload,
            },
        )
        .expect("commit mock profiles");
}

fn create_actor(
    control: &ControlPlane,
    id: &str,
    managed: Option<(&str, &[&str], &str)>,
) -> ActorId {
    let admin = ActorId::new("admin");
    let snap = control.snapshot();
    let actor_id = ActorId::new(id);
    control
        .create_actor(
            &admin,
            CreateActorRequest {
                parent_gen_id: snap.gen_id,
                reason: format!("create {id}"),
                id: actor_id.clone(),
                display_name: id.to_string(),
                profile: "Participant".to_string(),
                debounce_ms: 0,
                disabled: false,
                managed_agent: managed.map(|(profile_id, domains, soul)| UpsertManagedAgentInput {
                    soul: soul.to_string(),
                    model_profile_id: Some(profile_id.to_string()),
                    capability_domains: domains.iter().map(|s| (*s).to_string()).collect(),
                }),
            },
        )
        .expect("create actor");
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

async fn wait_for_schedule_runs(
    control: &ControlPlane,
    schedule_id: &ScheduleId,
    min_runs: usize,
    timeout: Duration,
) -> Vec<ScheduleRun> {
    let admin = ActorId::new("admin");
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let runs = control
            .list_schedule_runs(&admin, schedule_id)
            .expect("list schedule runs");
        if runs.len() >= min_runs {
            return runs;
        }
        if tokio::time::Instant::now() >= deadline {
            panic!("timed out waiting for {min_runs} runs on schedule `{schedule_id}`");
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

#[tokio::test]
async fn scheduled_curator_in_system_room_consolidates_friction_and_propagates_delta_to_peer_room()
{
    let dir = tempdir().expect("tempdir");
    let ws_dir = dir.path().join("work");
    std::fs::create_dir_all(&ws_dir).expect("create ws_dir");

    let (mock_url, mock) = MockResponsesServer::start().await;
    let started = start_server(ServerOptions::new(
        dir.path().join("fathom.db"),
        "127.0.0.1:0".parse().expect("addr"),
    ))
    .await
    .expect("start server");

    register_mock_profiles(
        &started.control,
        &mock_url,
        &[
            ("worker-profile", "worker-model"),
            ("curator-profile", "curator-model"),
        ],
    );
    let worker = create_actor(
        &started.control,
        "worker",
        Some((
            "worker-profile",
            &["shell", "memory"],
            "Work in assigned repos.",
        )),
    );
    let curator = create_actor(
        &started.control,
        "curator",
        Some((
            "curator-profile",
            &["memory"],
            "Consolidate inbox items quietly into bounded curated rules.",
        )),
    );

    let admin = ActorId::new("admin");
    let ws = started
        .control
        .create_workspace(
            &admin,
            CreateWorkspaceRequest {
                id: Some("ws-work".into()),
                project_id: None,
                name: "Work".to_string(),
                root_path: ws_dir.display().to_string(),
            },
        )
        .expect("create ws");
    let room_work = started
        .control
        .create_room(
            &admin,
            CreateRoomRequest {
                id: Some(RoomId::new("room-work")),
                title: "Work".to_string(),
                max_concurrent_turns: None,
            },
        )
        .expect("create room-work");

    started
        .control
        .append_room_events(
            &admin,
            &room_work.id,
            vec![
                RoomEventKind::WorkspaceAttached {
                    workspace_id: ws.id,
                    alias: "work".to_string(),
                },
                RoomEventKind::ParticipantAdded {
                    target_actor_id: worker.clone(),
                },
            ],
        )
        .await
        .expect("join worker");
    mock.wait_for_captured("worker-model", 1, Duration::from_secs(3))
        .await;
    let worker_prefix = mock.captured_for("worker-model")[0]["input"][0].clone();

    let sys_room = RoomId::new(SYSTEM_ROOM_ID);
    started
        .control
        .append_room_events(
            &admin,
            &sys_room,
            vec![RoomEventKind::ParticipantAdded {
                target_actor_id: curator.clone(),
            }],
        )
        .await
        .expect("join curator");
    mock.wait_for_captured("curator-model", 1, Duration::from_secs(3))
        .await;

    // Worker hits real shell failure (auto-ingested into mem:system:friction) and appends an inbox note.
    mock.enqueue(
        "worker-model",
        vec![
            MockStep::tool(
                "shell__run",
                json!({
                    "path": "workspace://work",
                    "command": "exit 1",
                }),
            ),
            MockStep::tool(
                "memory__append_inbox",
                json!({
                    "memory_id": SYSTEM_FRICTION_MEMORY_ID,
                    "content": "Always pass --workspace flag cleanly",
                    "metadata": { "source": "manual_note" },
                }),
            ),
            MockStep::tool(
                "room__post_message",
                json!({ "content": "Noted build failure in friction inbox." }),
            ),
        ],
    );

    started
        .control
        .append_room_events(
            &admin,
            &room_work.id,
            vec![RoomEventKind::MessagePosted {
                message_id: "msg-w-1".into(),
                content: "Run failing build check and note friction.".to_string(),
                in_reply_to: None,
            }],
        )
        .await
        .expect("post worker task");

    wait_for_event(
        &started.control,
        &room_work.id,
        Duration::from_secs(5),
        |ev| {
            matches!(
                &ev.kind,
                RoomEventKind::MessagePosted { content, .. }
                    if content == "Noted build failure in friction inbox."
            )
        },
    )
    .await;

    let friction_id = MemoryId::new(SYSTEM_FRICTION_MEMORY_ID);
    let active_before = started
        .control
        .list_memory_inbox(&admin, &friction_id, false)
        .expect("list friction before");
    assert_eq!(active_before.len(), 2);

    // Curator scheduled turn: list stores + inbox, dynamically extract inbox IDs, upsert curated,
    // archive inbox items, and quietly room__pass.
    let curate_and_archive = MockStep::dynamic(|body| {
        let dump = body["input"].to_string();
        let mut ids = BTreeSet::new();
        for part in dump.split("minbox_").skip(1) {
            let suffix: String = part
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric())
                .collect();
            if !suffix.is_empty() {
                ids.insert(format!("minbox_{suffix}"));
            }
        }
        assert!(
            ids.len() >= 2,
            "curator prompt must surface both friction inbox IDs: {dump}"
        );
        let item_ids: Vec<String> = ids.into_iter().collect();
        MockStep::tools(vec![
            (
                "memory__upsert_curated",
                json!({
                    "memory_id": SYSTEM_FRICTION_MEMORY_ID,
                    "entry_key": "workspace_check_rule",
                    "content": "Always run workspace checks with valid exit handling and explicit --workspace flag.",
                }),
            ),
            (
                "memory__archive_inbox",
                json!({
                    "memory_id": SYSTEM_FRICTION_MEMORY_ID,
                    "item_ids": item_ids,
                }),
            ),
        ])
    });

    mock.enqueue(
        "curator-model",
        vec![
            MockStep::tool("memory__list_stores", json!({})),
            MockStep::tool(
                "memory__list_inbox",
                json!({ "memory_id": SYSTEM_FRICTION_MEMORY_ID }),
            ),
            curate_and_archive,
            MockStep::pass(),
        ],
    );

    let sched = started
        .control
        .create_schedule(
            &admin,
            CreateScheduleRequest {
                id: None,
                room_id: sys_room.clone(),
                target_actor_id: curator.clone(),
                spec_kind: ScheduleSpecKind::After,
                spec_expr: "100ms".to_string(),
                timezone: "UTC".to_string(),
                instruction: "Consolidate mem:system:friction into concise curated rules."
                    .to_string(),
                enabled: true,
            },
        )
        .await
        .expect("create curator schedule");

    let runs = wait_for_schedule_runs(&started.control, &sched.id, 1, Duration::from_secs(5)).await;
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].outcome, ScheduleRunOutcome::Passed);

    let sys_events = started
        .control
        .list_room_events(&admin, &sys_room, 0, 1000)
        .expect("sys events");
    assert!(
        !sys_events
            .iter()
            .any(|ev| matches!(ev.kind, RoomEventKind::MessagePosted { .. }))
    );

    let active_after = started
        .control
        .list_memory_inbox(&admin, &friction_id, false)
        .expect("active friction after");
    assert!(active_after.is_empty());

    let curated = started
        .control
        .list_memory_curated(&admin, &friction_id)
        .expect("list curated");
    assert_eq!(curated.len(), 1);
    assert_eq!(curated[0].entry_key, "workspace_check_rule");
    assert_eq!(curated[0].updated_by, curator);

    let hits = started
        .control
        .search_memory_archive(
            &admin,
            "Always pass --workspace flag",
            Some(&friction_id),
            10,
        )
        .expect("fts search");
    assert_eq!(hits.len(), 1);

    // Worker's next turn receives `[contract_delta: memory_store_updated]` while keeping system_prefix byte-identical.
    let captures_before_next = mock.captured_for("worker-model").len();
    mock.enqueue(
        "worker-model",
        vec![MockStep::tool(
            "room__post_message",
            json!({ "content": "Ready with curated memory." }),
        )],
    );
    started
        .control
        .append_room_events(
            &admin,
            &room_work.id,
            vec![RoomEventKind::MessagePosted {
                message_id: "msg-w-2".into(),
                content: "Next check please.".to_string(),
                in_reply_to: None,
            }],
        )
        .await
        .expect("post next check");

    wait_for_event(&started.control, &room_work.id, Duration::from_secs(5), |ev| {
        matches!(&ev.kind, RoomEventKind::MessagePosted { content, .. } if content == "Ready with curated memory.")
    })
    .await;

    let worker_next_req = &mock.captured_for("worker-model")[captures_before_next];
    assert_eq!(worker_next_req["input"][0], worker_prefix);
    let next_dump = worker_next_req["input"].to_string();
    assert!(next_dump.contains("[contract_delta: memory_store_updated]"));
    assert!(next_dump.contains("workspace_check_rule"));
    assert!(next_dump.contains("Always run workspace checks with valid exit handling"));
}

#[tokio::test]
async fn memory_domain_enforces_sole_external_actor_privacy_across_dm_team_and_system_rooms() {
    let dir = tempdir().expect("tempdir");
    let (mock_url, mock) = MockResponsesServer::start().await;
    let started = start_server(ServerOptions::new(
        dir.path().join("fathom.db"),
        "127.0.0.1:0".parse().expect("addr"),
    ))
    .await
    .expect("start server");

    register_mock_profiles(
        &started.control,
        &mock_url,
        &[
            ("arch-profile", "arch-model"),
            ("curator-profile", "curator-model"),
        ],
    );
    let alice = create_actor(&started.control, "alice", None);
    let bob = create_actor(&started.control, "bob", None);
    let architect = create_actor(
        &started.control,
        "architect",
        Some(("arch-profile", &["memory"], "Respect memory visibility.")),
    );
    let curator = create_actor(
        &started.control,
        "curator",
        Some(("curator-profile", &["memory"], "Curate system memory.")),
    );
    let admin = ActorId::new("admin");

    let priv_id = MemoryId::new("mem:alice:private");
    let shared_id = MemoryId::new("mem:alice:shared");
    started
        .control
        .create_memory_store(
            &admin,
            CreateMemoryStoreRequest {
                id: priv_id.clone(),
                name: "Alice Private".to_string(),
                purpose: "DM only".to_string(),
                readers: MemoryReaders::AllManagedAgents,
                room_condition: RoomVisibilityRule::OnlyWhenSoleExternalActor {
                    actor_id: alice.clone(),
                },
                max_entries: 8,
                max_bytes: 2048,
            },
        )
        .expect("create priv");
    started
        .control
        .create_memory_store(
            &admin,
            CreateMemoryStoreRequest {
                id: shared_id.clone(),
                name: "Alice Shared".to_string(),
                purpose: "Shared notes".to_string(),
                readers: MemoryReaders::AllManagedAgents,
                room_condition: RoomVisibilityRule::WhenParticipantPresent {
                    actor_id: alice.clone(),
                },
                max_entries: 8,
                max_bytes: 2048,
            },
        )
        .expect("create shared");

    started
        .control
        .upsert_memory_curated(
            &admin,
            UpsertMemoryCuratedRequest {
                memory_id: priv_id.clone(),
                entry_key: "secret_pin".to_string(),
                content: "PRIV_CURATED_8877".to_string(),
            },
        )
        .expect("curate priv");
    started
        .control
        .upsert_memory_curated(
            &admin,
            UpsertMemoryCuratedRequest {
                memory_id: shared_id.clone(),
                entry_key: "style".to_string(),
                content: "SHARED_CURATED_1122".to_string(),
            },
        )
        .expect("curate shared");

    let priv_item = started
        .control
        .append_memory_inbox(
            &admin,
            AppendMemoryInboxRequest {
                memory_id: priv_id.clone(),
                source_room_id: None,
                content: "PRIV_ARCHIVE_TOKEN_9900".to_string(),
                metadata_json: "{}".to_string(),
            },
        )
        .expect("priv inbox");
    started
        .control
        .archive_memory_inbox(
            &admin,
            ArchiveMemoryInboxRequest {
                memory_id: priv_id.clone(),
                item_ids: vec![priv_item.id],
            },
        )
        .expect("archive priv");
    let shared_item = started
        .control
        .append_memory_inbox(
            &admin,
            AppendMemoryInboxRequest {
                memory_id: shared_id.clone(),
                source_room_id: None,
                content: "SHARED_ARCHIVE_TOKEN_3344".to_string(),
                metadata_json: "{}".to_string(),
            },
        )
        .expect("shared inbox");
    started
        .control
        .archive_memory_inbox(
            &admin,
            ArchiveMemoryInboxRequest {
                memory_id: shared_id,
                item_ids: vec![shared_item.id],
            },
        )
        .expect("archive shared");

    // 1) Team room (`alice` + `bob` + `architect`): private store must be blocked.
    let team_room = started
        .control
        .create_room(
            &admin,
            CreateRoomRequest {
                id: Some(RoomId::new("team-priv-check")),
                title: "Team Privacy".to_string(),
                max_concurrent_turns: None,
            },
        )
        .expect("create team");
    started
        .control
        .append_room_events(
            &admin,
            &team_room.id,
            vec![
                RoomEventKind::ParticipantAdded {
                    target_actor_id: alice.clone(),
                },
                RoomEventKind::ParticipantAdded {
                    target_actor_id: bob,
                },
                RoomEventKind::ParticipantAdded {
                    target_actor_id: architect.clone(),
                },
            ],
        )
        .await
        .expect("team join");
    mock.wait_for_captured("arch-model", 1, Duration::from_secs(3))
        .await;

    mock.enqueue(
        "arch-model",
        vec![
            MockStep::tools(vec![
                ("memory__list_stores", json!({})),
                (
                    "memory__list_curated",
                    json!({ "memory_id": "mem:alice:private" }),
                ),
                (
                    "memory__list_curated",
                    json!({ "memory_id": "mem:alice:shared" }),
                ),
                (
                    "memory__search_archive",
                    json!({ "query": "ARCHIVE_TOKEN" }),
                ),
            ]),
            MockStep::tool(
                "room__post_message",
                json!({ "content": "Team check done." }),
            ),
        ],
    );

    started
        .control
        .append_room_events(
            &alice,
            &team_room.id,
            vec![RoomEventKind::MessagePosted {
                message_id: "msg-team-1".into(),
                content: "Check visible memories.".to_string(),
                in_reply_to: None,
            }],
        )
        .await
        .expect("post team msg");

    wait_for_event(&started.control, &team_room.id, Duration::from_secs(5), |ev| {
        matches!(&ev.kind, RoomEventKind::MessagePosted { content, .. } if content == "Team check done.")
    })
    .await;

    let team_execs = started
        .control
        .list_executions(&admin, Some(&team_room.id))
        .expect("team execs");
    let list_stores_exec = team_execs
        .iter()
        .find(|e| e.action_id == "memory__list_stores")
        .expect("list_stores exec");
    let list_payload = list_stores_exec.result_payload.as_deref().unwrap_or("");
    assert!(list_payload.contains("mem:alice:shared"));
    assert!(!list_payload.contains("mem:alice:private"));

    let denied_priv_exec = team_execs
        .iter()
        .find(|e| {
            e.action_id == "memory__list_curated" && e.input_json.contains("mem:alice:private")
        })
        .expect("denied priv exec");
    assert_eq!(denied_priv_exec.status, ExecutionStatus::Failed);
    assert!(denied_priv_exec.result_message.contains("forbidden"));

    let search_exec = team_execs
        .iter()
        .find(|e| e.action_id == "memory__search_archive")
        .expect("search exec");
    let search_payload = search_exec.result_payload.as_deref().unwrap_or("");
    assert!(search_payload.contains("SHARED_ARCHIVE_TOKEN_3344"));
    assert!(!search_payload.contains("PRIV_ARCHIVE_TOKEN_9900"));

    // 2) DM room (`alice` + `architect`): private store allowed.
    let dm_room = started
        .control
        .create_room(
            &admin,
            CreateRoomRequest {
                id: Some(RoomId::new("dm-priv-check")),
                title: "DM Privacy".to_string(),
                max_concurrent_turns: None,
            },
        )
        .expect("create dm");
    let arch_caps_before_dm = mock.captured_for("arch-model").len();
    started
        .control
        .append_room_events(
            &admin,
            &dm_room.id,
            vec![
                RoomEventKind::ParticipantAdded {
                    target_actor_id: alice.clone(),
                },
                RoomEventKind::ParticipantAdded {
                    target_actor_id: architect,
                },
            ],
        )
        .await
        .expect("dm join");
    mock.wait_for_captured(
        "arch-model",
        arch_caps_before_dm + 1,
        Duration::from_secs(3),
    )
    .await;

    mock.enqueue(
        "arch-model",
        vec![
            MockStep::tools(vec![
                (
                    "memory__list_curated",
                    json!({ "memory_id": "mem:alice:private" }),
                ),
                (
                    "memory__search_archive",
                    json!({ "query": "PRIV_ARCHIVE_TOKEN_9900" }),
                ),
            ]),
            MockStep::tool("room__post_message", json!({ "content": "DM check done." })),
        ],
    );
    started
        .control
        .append_room_events(
            &alice,
            &dm_room.id,
            vec![RoomEventKind::MessagePosted {
                message_id: "msg-dm-1".into(),
                content: "Inspect private memory.".to_string(),
                in_reply_to: None,
            }],
        )
        .await
        .expect("post dm msg");

    wait_for_event(&started.control, &dm_room.id, Duration::from_secs(5), |ev| {
        matches!(&ev.kind, RoomEventKind::MessagePosted { content, .. } if content == "DM check done.")
    })
    .await;

    let dm_execs = started
        .control
        .list_executions(&admin, Some(&dm_room.id))
        .expect("dm execs");
    assert!(dm_execs.iter().any(|e| {
        e.action_id == "memory__list_curated"
            && e.status == ExecutionStatus::Succeeded
            && e.result_payload
                .as_deref()
                .is_some_and(|p| p.contains("PRIV_CURATED_8877"))
    }));
    assert!(dm_execs.iter().any(|e| {
        e.action_id == "memory__search_archive"
            && e.status == ExecutionStatus::Succeeded
            && e.result_payload
                .as_deref()
                .is_some_and(|p| p.contains("PRIV_ARCHIVE_TOKEN_9900"))
    }));

    // 3) `system` room curator bypasses room visibility so cross-store curation works.
    let sys_room = RoomId::new(SYSTEM_ROOM_ID);
    started
        .control
        .append_room_events(
            &admin,
            &sys_room,
            vec![RoomEventKind::ParticipantAdded {
                target_actor_id: curator,
            }],
        )
        .await
        .expect("join curator");
    mock.wait_for_captured("curator-model", 1, Duration::from_secs(3))
        .await;

    mock.enqueue(
        "curator-model",
        vec![
            MockStep::tool(
                "memory__upsert_curated",
                json!({
                    "memory_id": "mem:alice:private",
                    "entry_key": "curator_note",
                    "content": "CURATED_IN_SYSTEM_5566",
                }),
            ),
            MockStep::pass(),
        ],
    );

    started
        .control
        .create_schedule(
            &admin,
            CreateScheduleRequest {
                id: None,
                room_id: sys_room,
                target_actor_id: ActorId::new("curator"),
                spec_kind: ScheduleSpecKind::After,
                spec_expr: "50ms".to_string(),
                timezone: "UTC".to_string(),
                instruction: "Add curator_note.".to_string(),
                enabled: true,
            },
        )
        .await
        .expect("schedule curator");

    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let curated = started
            .control
            .list_memory_curated(&admin, &priv_id)
            .expect("list priv curated");
        if curated.iter().any(|e| e.entry_key == "curator_note") {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for curator upsert in mem:alice:private"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

#[tokio::test]
async fn memory_domain_curated_delete_archives_to_fts5_and_enforces_budgets_policy_and_http() {
    let dir = tempdir().expect("tempdir");
    let (mock_url, mock) = MockResponsesServer::start().await;
    let started = start_server(ServerOptions::new(
        dir.path().join("fathom.db"),
        "127.0.0.1:0".parse().expect("addr"),
    ))
    .await
    .expect("start server");

    let base_url = format!("http://{}", started.addr);
    let admin_token = started.bootstrap_admin_token.clone().expect("admin token");
    let control = started.control.clone();
    let server_task = tokio::spawn(async move {
        let _ = started.run().await;
    });

    register_mock_profiles(&control, &mock_url, &[("arch-profile", "arch-model")]);
    let architect = create_actor(
        &control,
        "architect",
        Some(("arch-profile", &["memory"], "Manage curated budgets.")),
    );
    let admin = ActorId::new("admin");
    let store_id = MemoryId::new("mem:budget:test");
    control
        .create_memory_store(
            &admin,
            CreateMemoryStoreRequest {
                id: store_id.clone(),
                name: "Budget Test".to_string(),
                purpose: "Test delete & FTS5".to_string(),
                readers: MemoryReaders::AllManagedAgents,
                room_condition: RoomVisibilityRule::Always,
                max_entries: 1,
                max_bytes: 1024,
            },
        )
        .expect("create store");
    control
        .upsert_memory_curated(
            &admin,
            UpsertMemoryCuratedRequest {
                memory_id: store_id.clone(),
                entry_key: "k1".to_string(),
                content: "FIRST_RULE_ARCHIVE_ME".to_string(),
            },
        )
        .expect("upsert k1");

    let room = control
        .create_room(
            &admin,
            CreateRoomRequest {
                id: Some(RoomId::new("room-budget")),
                title: "Budget".to_string(),
                max_concurrent_turns: None,
            },
        )
        .expect("create room");
    control
        .append_room_events(
            &admin,
            &room.id,
            vec![RoomEventKind::ParticipantAdded {
                target_actor_id: architect.clone(),
            }],
        )
        .await
        .expect("join architect");
    mock.wait_for_captured("arch-model", 1, Duration::from_secs(3))
        .await;

    mock.enqueue(
        "arch-model",
        vec![
            MockStep::tool(
                "memory__upsert_curated",
                json!({
                    "memory_id": "mem:budget:test",
                    "entry_key": "k2",
                    "content": "SECOND_RULE_ACTIVE",
                }),
            ),
            MockStep::tool(
                "memory__delete_curated",
                json!({
                    "memory_id": "mem:budget:test",
                    "entry_key": "k1",
                }),
            ),
            MockStep::tool(
                "memory__upsert_curated",
                json!({
                    "memory_id": "mem:budget:test",
                    "entry_key": "k2",
                    "content": "SECOND_RULE_ACTIVE",
                }),
            ),
            MockStep::tool(
                "memory__search_archive",
                json!({
                    "memory_id": "mem:budget:test",
                    "query": "FIRST_RULE_ARCHIVE_ME",
                }),
            ),
            MockStep::tool(
                "room__post_message",
                json!({ "content": "Budget lifecycle ok." }),
            ),
        ],
    );

    control
        .append_room_events(
            &admin,
            &room.id,
            vec![RoomEventKind::MessagePosted {
                message_id: "msg-b-1".into(),
                content: "Replace k1 with k2 respecting max_entries.".to_string(),
                in_reply_to: None,
            }],
        )
        .await
        .expect("post budget task");

    wait_for_event(&control, &room.id, Duration::from_secs(5), |ev| {
        matches!(&ev.kind, RoomEventKind::MessagePosted { content, .. } if content == "Budget lifecycle ok.")
    })
    .await;

    let execs = control
        .list_executions(&admin, Some(&room.id))
        .expect("list execs");
    assert!(execs.iter().any(|e| {
        e.action_id == "memory__upsert_curated"
            && e.status == ExecutionStatus::Failed
            && e.result_message.contains("max_entries")
    }));
    assert!(execs.iter().any(|e| {
        e.action_id == "memory__search_archive"
            && e.status == ExecutionStatus::Succeeded
            && e.result_payload
                .as_deref()
                .is_some_and(|p| p.contains("FIRST_RULE_ARCHIVE_ME"))
    }));

    let curated_now = control
        .list_memory_curated(&admin, &store_id)
        .expect("curated now");
    assert_eq!(curated_now.len(), 1);
    assert_eq!(curated_now[0].entry_key, "k2");
    assert_eq!(curated_now[0].content, "SECOND_RULE_ACTIVE");

    // Policy deny on memory.curated.put blocks MemoryDomain mutation and records friction.
    let snap = control.snapshot();
    let mut denied_payload = snap.payload.clone();
    denied_payload.global.policy_rules.push(PolicyRule {
        id: "deny-arch-mem-put".to_string(),
        actor_id: Some(architect),
        action: "memory.curated.put".to_string(),
        resource: None,
        effect: PolicyEffect::Deny,
    });
    control
        .commit_config_generation(
            &admin,
            CommitConfigGenerationRequest {
                parent_gen_id: snap.gen_id,
                reason: "deny architect memory curated put".to_string(),
                payload: denied_payload,
            },
        )
        .expect("commit deny rule");

    mock.enqueue(
        "arch-model",
        vec![
            MockStep::tool(
                "memory__upsert_curated",
                json!({
                    "memory_id": "mem:budget:test",
                    "entry_key": "k2",
                    "content": "BLOCKED_BY_POLICY",
                }),
            ),
            MockStep::tool(
                "room__post_message",
                json!({ "content": "Policy denial observed." }),
            ),
        ],
    );
    control
        .append_room_events(
            &admin,
            &room.id,
            vec![RoomEventKind::MessagePosted {
                message_id: "msg-b-2".into(),
                content: "Try blocked curated upsert.".to_string(),
                in_reply_to: None,
            }],
        )
        .await
        .expect("post blocked task");

    wait_for_event(&control, &room.id, Duration::from_secs(5), |ev| {
        matches!(&ev.kind, RoomEventKind::MessagePosted { content, .. } if content == "Policy denial observed.")
    })
    .await;

    let execs_after_policy = control
        .list_executions(&admin, Some(&room.id))
        .expect("execs after policy");
    assert!(execs_after_policy.iter().any(|e| {
        e.action_id == "memory__upsert_curated"
            && e.status == ExecutionStatus::Failed
            && e.result_message.contains("forbidden")
    }));
    let curated_still = control
        .list_memory_curated(&admin, &store_id)
        .expect("curated still");
    assert_eq!(curated_still[0].content, "SECOND_RULE_ACTIVE");

    // HTTP DELETE /v1/memory/curated deletes k2 and archives it into FTS5.
    let client = reqwest::Client::new();
    let del_resp = client
        .delete(format!(
            "{base_url}/v1/memory/curated?memory_id=mem:budget:test&entry_key=k2"
        ))
        .bearer_auth(&admin_token)
        .send()
        .await
        .expect("http delete curated");
    assert_eq!(del_resp.status(), reqwest::StatusCode::NO_CONTENT);

    assert!(
        control
            .list_memory_curated(&admin, &store_id)
            .expect("empty curated")
            .is_empty()
    );
    let hits_k2 = control
        .search_memory_archive(&admin, "SECOND_RULE_ACTIVE", Some(&store_id), 10)
        .expect("search archived k2");
    assert_eq!(hits_k2.len(), 1);
    assert_eq!(hits_k2[0].entry_key, "k2");

    // HTTP PATCH /v1/memory/stores/{id} updates purpose/budgets; DELETE removes store cleanly.
    let patch_resp = client
        .patch(format!("{base_url}/v1/memory/stores/mem:budget:test"))
        .bearer_auth(&admin_token)
        .json(&UpdateMemoryStoreRequest {
            purpose: Some("Updated via HTTP".to_string()),
            max_entries: Some(8),
            ..Default::default()
        })
        .send()
        .await
        .expect("http patch store");
    assert_eq!(patch_resp.status(), reqwest::StatusCode::OK);
    let patched_store: fathom_protocol::MemoryStore =
        patch_resp.json().await.expect("patched store json");
    assert_eq!(patched_store.purpose, "Updated via HTTP");
    assert_eq!(patched_store.max_entries, 8);

    let del_friction = client
        .delete(format!(
            "{base_url}/v1/memory/stores/{SYSTEM_FRICTION_MEMORY_ID}"
        ))
        .bearer_auth(&admin_token)
        .send()
        .await
        .expect("http delete friction");
    assert_eq!(del_friction.status(), reqwest::StatusCode::BAD_REQUEST);

    let del_store = client
        .delete(format!("{base_url}/v1/memory/stores/mem:budget:test"))
        .bearer_auth(&admin_token)
        .send()
        .await
        .expect("http delete store");
    assert_eq!(del_store.status(), reqwest::StatusCode::NO_CONTENT);
    assert!(
        control
            .search_memory_archive(&admin, "SECOND_RULE_ACTIVE", Some(&store_id), 10)
            .expect("search deleted store archive")
            .is_empty()
    );

    server_task.abort();
}
