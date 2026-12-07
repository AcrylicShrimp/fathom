use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::State;
use axum::http::StatusCode;
use axum::http::header::CONTENT_TYPE;
use axum::response::IntoResponse;
use axum::routing::post;
use axum::{Json, Router};
use chrono::{Duration as ChronoDuration, Utc};
use fathom_protocol::{
    ActorId, CommitConfigGenerationRequest, CreateActorRequest, CreateRoomRequest,
    CreateScheduleRequest, MemoryId, ModelApi, ModelProfile, ModelProvider, RoomEvent,
    RoomEventKind, RoomId, SYSTEM_FRICTION_MEMORY_ID, ScheduleId, ScheduleRun, ScheduleRunOutcome,
    ScheduleSpecKind, UpdateScheduleRequest, UpsertManagedAgentInput,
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
struct MockStep {
    calls: Vec<MockToolCall>,
    http_error: Option<(StatusCode, String)>,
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
            http_error: None,
        }
    }

    fn http_error(status: StatusCode, body: impl Into<String>) -> Self {
        Self {
            calls: Vec::new(),
            http_error: Some((status, body.into())),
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
        guard.entry(model.clone()).or_default().push(body);
    }

    let step = {
        let mut guard = server.inner.queues.lock().expect("queues lock");
        let queue = guard.entry(model).or_default();
        if queue.is_empty() {
            MockStep::pass()
        } else {
            queue.remove(0)
        }
    };
    server.notify.notify_waiters();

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

fn register_watch_model(control: &ControlPlane, mock_url: &str) {
    let admin = ActorId::new("admin");
    let snap = control.snapshot();
    let mut payload = snap.payload.clone();
    payload.global.router_model_profile_id = None;
    payload.global.model_providers.insert(
        "watch-provider".to_string(),
        ModelProvider {
            id: "watch-provider".to_string(),
            api: ModelApi::OpenResponses,
            base_url: mock_url.to_string(),
            api_key_env: None,
            catalog_provider: None,
        },
    );
    payload.global.model_profiles.insert(
        "watch-profile".to_string(),
        ModelProfile {
            id: "watch-profile".to_string(),
            provider_id: "watch-provider".to_string(),
            model: "watch-model".to_string(),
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
                reason: "register watch model".to_string(),
                payload,
            },
        )
        .expect("commit watch model");
}

fn create_managed_watcher(control: &ControlPlane, id: &str, disabled: bool) -> ActorId {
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
                profile: "Watcher".to_string(),
                debounce_ms: 0,
                disabled,
                managed_agent: Some(UpsertManagedAgentInput {
                    soul: "Monitor schedules concisely.".to_string(),
                    model_profile_id: Some("watch-profile".to_string()),
                    capability_domains: BTreeSet::new(),
                }),
            },
        )
        .expect("create watcher");
    actor_id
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
            panic!(
                "timed out waiting for {min_runs} runs on schedule `{schedule_id}`; got {:?}",
                runs
            );
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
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

#[tokio::test]
async fn after_schedule_fires_once_auto_disables_and_records_responded() {
    let dir = tempdir().expect("tempdir");
    let (mock_url, mock) = MockResponsesServer::start().await;
    let started = start_server(ServerOptions::new(
        dir.path().join("fathom.db"),
        "127.0.0.1:0".parse().expect("addr"),
    ))
    .await
    .expect("start server");

    register_watch_model(&started.control, &mock_url);
    let watcher = create_managed_watcher(&started.control, "watcher", false);
    let admin = ActorId::new("admin");
    let room = started
        .control
        .create_room(
            &admin,
            CreateRoomRequest {
                id: Some(RoomId::new("room-after")),
                title: "After Test".to_string(),
                max_concurrent_turns: None,
            },
        )
        .expect("create room");

    // Wait for initial join turn to settle before enqueuing the scheduled response.
    mock.enqueue("watch-model", vec![MockStep::pass()]);
    started
        .control
        .append_room_events(
            &admin,
            &room.id,
            vec![RoomEventKind::ParticipantAdded {
                target_actor_id: watcher.clone(),
            }],
        )
        .await
        .expect("add watcher");
    mock.wait_for_captured("watch-model", 1, Duration::from_secs(3))
        .await;

    mock.enqueue(
        "watch-model",
        vec![MockStep::tool(
            "room__post_message",
            json!({ "content": "One-shot check complete." }),
        )],
    );

    let sched = started
        .control
        .create_schedule(
            &admin,
            CreateScheduleRequest {
                id: None,
                room_id: room.id.clone(),
                target_actor_id: watcher.clone(),
                spec_kind: ScheduleSpecKind::After,
                spec_expr: "120ms".to_string(),
                timezone: "UTC".to_string(),
                instruction: "Report one-shot check result.".to_string(),
                enabled: true,
            },
        )
        .await
        .expect("create after schedule");
    assert!(sched.next_run_ms.is_some());

    let msg_event = wait_for_event(&started.control, &room.id, Duration::from_secs(5), |ev| {
        matches!(
            &ev.kind,
            RoomEventKind::MessagePosted { content, .. } if content.contains("One-shot check complete.")
        )
    })
    .await;
    assert_eq!(msg_event.actor_id, watcher);

    let runs = wait_for_schedule_runs(&started.control, &sched.id, 1, Duration::from_secs(5)).await;
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].outcome, ScheduleRunOutcome::Responded);

    let updated = started
        .control
        .list_schedules(&admin, Some(&room.id))
        .expect("list schedules");
    assert_eq!(updated.len(), 1);
    assert!(!updated[0].enabled);
    assert_eq!(updated[0].next_run_ms, None);
    assert!(updated[0].last_run_ms.is_some());

    let captured = mock.captured_for("watch-model");
    assert_eq!(captured.len(), 2);
    let scheduled_prompt_dump = serde_json::to_string(&captured[1]["input"]).expect("serialize");
    assert!(scheduled_prompt_dump.contains("## Scheduled Trigger"));
    assert!(scheduled_prompt_dump.contains("Report one-shot check result."));
}

#[tokio::test]
async fn interval_quiet_pass_preserves_room_timeline_and_prompt_prefix() {
    let dir = tempdir().expect("tempdir");
    let (mock_url, mock) = MockResponsesServer::start().await;
    let started = start_server(ServerOptions::new(
        dir.path().join("fathom.db"),
        "127.0.0.1:0".parse().expect("addr"),
    ))
    .await
    .expect("start server");

    register_watch_model(&started.control, &mock_url);
    let watcher = create_managed_watcher(&started.control, "watcher", false);
    let admin = ActorId::new("admin");
    let room = started
        .control
        .create_room(
            &admin,
            CreateRoomRequest {
                id: Some(RoomId::new("room-interval")),
                title: "Interval Quiet Pass".to_string(),
                max_concurrent_turns: None,
            },
        )
        .expect("create room");

    mock.enqueue("watch-model", vec![MockStep::pass()]);
    started
        .control
        .append_room_events(
            &admin,
            &room.id,
            vec![
                RoomEventKind::ParticipantAdded {
                    target_actor_id: admin.clone(),
                },
                RoomEventKind::ParticipantAdded {
                    target_actor_id: watcher.clone(),
                },
            ],
        )
        .await
        .expect("add participants");
    mock.wait_for_captured("watch-model", 1, Duration::from_secs(3))
        .await;

    // Empty queue defaults to MockStep::pass() for every scheduled tick.
    let sched = started
        .control
        .create_schedule(
            &admin,
            CreateScheduleRequest {
                id: None,
                room_id: room.id.clone(),
                target_actor_id: watcher.clone(),
                spec_kind: ScheduleSpecKind::Interval,
                spec_expr: "120ms".to_string(),
                timezone: "UTC".to_string(),
                instruction: "Quietly monitor room status.".to_string(),
                enabled: true,
            },
        )
        .await
        .expect("create interval schedule");

    let runs = wait_for_schedule_runs(&started.control, &sched.id, 2, Duration::from_secs(5)).await;
    assert!(runs.len() >= 2);
    assert!(
        runs.iter()
            .all(|run| run.outcome == ScheduleRunOutcome::Passed)
    );

    // Pause schedule cleanly before testing subsequent normal message prompt.
    started
        .control
        .update_schedule(
            &admin,
            &sched.id,
            UpdateScheduleRequest {
                spec_kind: None,
                spec_expr: None,
                timezone: None,
                instruction: None,
                enabled: Some(false),
            },
        )
        .await
        .expect("disable schedule");
    tokio::time::sleep(Duration::from_millis(50)).await;

    let events_before_user_msg = started
        .control
        .list_room_events(&admin, &room.id, 0, 1000)
        .expect("events before user msg");
    assert!(
        !events_before_user_msg
            .iter()
            .any(|ev| matches!(ev.kind, RoomEventKind::MessagePosted { .. }))
    );

    let captures_before_msg = mock.captured_for("watch-model").len();
    mock.enqueue(
        "watch-model",
        vec![MockStep::tool(
            "room__post_message",
            json!({ "content": "Hello back!" }),
        )],
    );
    started
        .control
        .append_room_events(
            &admin,
            &room.id,
            vec![RoomEventKind::MessagePosted {
                message_id: "msg-user-1".into(),
                content: "Hello watcher".to_string(),
                in_reply_to: None,
            }],
        )
        .await
        .expect("post user message");

    wait_for_event(&started.control, &room.id, Duration::from_secs(5), |ev| {
        matches!(
            &ev.kind,
            RoomEventKind::MessagePosted { content, .. } if content == "Hello back!"
        )
    })
    .await;

    let captured_all = mock.captured_for("watch-model");
    let user_turn_req = captured_all
        .get(captures_before_msg)
        .expect("captured user message turn");
    let user_prompt_dump =
        serde_json::to_string(&user_turn_req["input"]).expect("serialize prompt");
    assert!(user_prompt_dump.contains("Hello watcher"));
    assert!(!user_prompt_dump.contains("## Scheduled Trigger"));
    assert!(!user_prompt_dump.contains("fired_at_utc"));
}

#[tokio::test]
async fn at_schedule_fires_once_and_auto_disables() {
    let dir = tempdir().expect("tempdir");
    let (mock_url, mock) = MockResponsesServer::start().await;
    let started = start_server(ServerOptions::new(
        dir.path().join("fathom.db"),
        "127.0.0.1:0".parse().expect("addr"),
    ))
    .await
    .expect("start server");

    register_watch_model(&started.control, &mock_url);
    let watcher = create_managed_watcher(&started.control, "watcher", false);
    let admin = ActorId::new("admin");
    let room = started
        .control
        .create_room(
            &admin,
            CreateRoomRequest {
                id: Some(RoomId::new("room-at")),
                title: "At Test".to_string(),
                max_concurrent_turns: None,
            },
        )
        .expect("create room");

    mock.enqueue("watch-model", vec![MockStep::pass()]);
    started
        .control
        .append_room_events(
            &admin,
            &room.id,
            vec![RoomEventKind::ParticipantAdded {
                target_actor_id: watcher.clone(),
            }],
        )
        .await
        .expect("add watcher");
    mock.wait_for_captured("watch-model", 1, Duration::from_secs(3))
        .await;

    mock.enqueue(
        "watch-model",
        vec![MockStep::tool(
            "room__post_message",
            json!({ "content": "at fired" }),
        )],
    );
    let target_at = (Utc::now() + ChronoDuration::milliseconds(150)).to_rfc3339();
    let sched = started
        .control
        .create_schedule(
            &admin,
            CreateScheduleRequest {
                id: None,
                room_id: room.id.clone(),
                target_actor_id: watcher,
                spec_kind: ScheduleSpecKind::At,
                spec_expr: target_at,
                timezone: "UTC".to_string(),
                instruction: "Run exact at check.".to_string(),
                enabled: true,
            },
        )
        .await
        .expect("create at schedule");

    let runs = wait_for_schedule_runs(&started.control, &sched.id, 1, Duration::from_secs(5)).await;
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].outcome, ScheduleRunOutcome::Responded);

    wait_for_event(&started.control, &room.id, Duration::from_secs(3), |ev| {
        matches!(
            &ev.kind,
            RoomEventKind::MessagePosted { content, .. } if content == "at fired"
        )
    })
    .await;

    let schedules = started
        .control
        .list_schedules(&admin, Some(&room.id))
        .expect("list schedules");
    assert!(!schedules[0].enabled);
    assert_eq!(schedules[0].next_run_ms, None);
    assert!(schedules[0].last_run_ms.is_some());
}

#[tokio::test]
async fn ineligible_targets_record_skipped_without_calling_model() {
    let dir = tempdir().expect("tempdir");
    let (mock_url, mock) = MockResponsesServer::start().await;
    let started = start_server(ServerOptions::new(
        dir.path().join("fathom.db"),
        "127.0.0.1:0".parse().expect("addr"),
    ))
    .await
    .expect("start server");

    register_watch_model(&started.control, &mock_url);
    let disabled_agent = create_managed_watcher(&started.control, "disabled_agent", true);
    let non_member_agent = create_managed_watcher(&started.control, "non_member_agent", false);
    let admin = ActorId::new("admin");
    let room = started
        .control
        .create_room(
            &admin,
            CreateRoomRequest {
                id: Some(RoomId::new("room-skip")),
                title: "Skip Test".to_string(),
                max_concurrent_turns: None,
            },
        )
        .expect("create room");

    started
        .control
        .append_room_events(
            &admin,
            &room.id,
            vec![
                RoomEventKind::ParticipantAdded {
                    target_actor_id: admin.clone(),
                },
                RoomEventKind::ParticipantAdded {
                    target_actor_id: disabled_agent.clone(),
                },
            ],
        )
        .await
        .expect("add admin and disabled agent");

    for target in [admin.clone(), disabled_agent, non_member_agent] {
        let sched = started
            .control
            .create_schedule(
                &admin,
                CreateScheduleRequest {
                    id: None,
                    room_id: room.id.clone(),
                    target_actor_id: target,
                    spec_kind: ScheduleSpecKind::After,
                    spec_expr: "50ms".to_string(),
                    timezone: "UTC".to_string(),
                    instruction: "Should be skipped.".to_string(),
                    enabled: true,
                },
            )
            .await
            .expect("create skipped schedule");
        let runs =
            wait_for_schedule_runs(&started.control, &sched.id, 1, Duration::from_secs(5)).await;
        assert_eq!(runs[0].outcome, ScheduleRunOutcome::Skipped);
    }

    assert!(mock.captured_for("watch-model").is_empty());
}

#[tokio::test]
async fn failed_scheduled_turn_records_failed_and_friction() {
    let dir = tempdir().expect("tempdir");
    let (mock_url, mock) = MockResponsesServer::start().await;
    let started = start_server(ServerOptions::new(
        dir.path().join("fathom.db"),
        "127.0.0.1:0".parse().expect("addr"),
    ))
    .await
    .expect("start server");

    register_watch_model(&started.control, &mock_url);
    let watcher = create_managed_watcher(&started.control, "watcher", false);
    let admin = ActorId::new("admin");
    let room = started
        .control
        .create_room(
            &admin,
            CreateRoomRequest {
                id: Some(RoomId::new("room-fail")),
                title: "Fail Test".to_string(),
                max_concurrent_turns: None,
            },
        )
        .expect("create room");

    mock.enqueue("watch-model", vec![MockStep::pass()]);
    started
        .control
        .append_room_events(
            &admin,
            &room.id,
            vec![RoomEventKind::ParticipantAdded {
                target_actor_id: watcher.clone(),
            }],
        )
        .await
        .expect("add watcher");
    mock.wait_for_captured("watch-model", 1, Duration::from_secs(3))
        .await;

    mock.enqueue(
        "watch-model",
        vec![
            MockStep::http_error(StatusCode::INTERNAL_SERVER_ERROR, "synthetic 500"),
            MockStep::http_error(StatusCode::INTERNAL_SERVER_ERROR, "synthetic 500"),
            MockStep::http_error(StatusCode::INTERNAL_SERVER_ERROR, "synthetic 500"),
        ],
    );

    let sched = started
        .control
        .create_schedule(
            &admin,
            CreateScheduleRequest {
                id: None,
                room_id: room.id,
                target_actor_id: watcher,
                spec_kind: ScheduleSpecKind::After,
                spec_expr: "50ms".to_string(),
                timezone: "UTC".to_string(),
                instruction: "Trigger failure.".to_string(),
                enabled: true,
            },
        )
        .await
        .expect("create failing schedule");

    let runs = wait_for_schedule_runs(&started.control, &sched.id, 1, Duration::from_secs(5)).await;
    assert_eq!(runs[0].outcome, ScheduleRunOutcome::Failed);

    let friction = started
        .control
        .list_memory_inbox(&admin, &MemoryId::new(SYSTEM_FRICTION_MEMORY_ID), false)
        .expect("list friction");
    assert!(
        friction
            .iter()
            .any(|item| item.content.contains("turn_failure"))
    );
}

#[tokio::test]
async fn schedule_validation_rejects_malformed_specs_and_timezones() {
    let dir = tempdir().expect("tempdir");
    let started = start_server(ServerOptions::new(
        dir.path().join("fathom.db"),
        "127.0.0.1:0".parse().expect("addr"),
    ))
    .await
    .expect("start server");

    let base_url = format!("http://{}", started.addr);
    let admin_token = started.bootstrap_admin_token.clone().expect("admin token");
    let admin = ActorId::new("admin");
    let room = started
        .control
        .create_room(
            &admin,
            CreateRoomRequest {
                id: Some(RoomId::new("room-validate")),
                title: "Validate".to_string(),
                max_concurrent_turns: None,
            },
        )
        .expect("create room");

    let server_task = tokio::spawn(async move {
        let _ = started.run().await;
    });

    let client = reqwest::Client::new();
    let invalid_cases = [
        (ScheduleSpecKind::Interval, "not-a-duration", "UTC"),
        (ScheduleSpecKind::Interval, "10ms", "UTC"),
        (ScheduleSpecKind::Cron, "* * *", "UTC"),
        (ScheduleSpecKind::Cron, "0 0 31 2 *", "UTC"),
        (ScheduleSpecKind::After, "5s", "Mars/Olympus"),
        (ScheduleSpecKind::At, "not-a-timestamp", "UTC"),
        (
            ScheduleSpecKind::At,
            "2026-03-08T02:30:00",
            "America/New_York",
        ),
    ];

    for (spec_kind, spec_expr, timezone) in invalid_cases {
        let resp = client
            .post(format!("{base_url}/v1/schedules"))
            .bearer_auth(&admin_token)
            .json(&CreateScheduleRequest {
                id: None,
                room_id: room.id.clone(),
                target_actor_id: admin.clone(),
                spec_kind,
                spec_expr: spec_expr.to_string(),
                timezone: timezone.to_string(),
                instruction: "Invalid case".to_string(),
                enabled: true,
            })
            .send()
            .await
            .expect("send invalid schedule request");
        assert_eq!(
            resp.status(),
            reqwest::StatusCode::BAD_REQUEST,
            "expected 400 for {spec_kind:?} `{spec_expr}` tz `{timezone}`"
        );
    }

    server_task.abort();
}

#[tokio::test]
async fn persisted_schedule_fires_after_server_restart() {
    let dir = tempdir().expect("tempdir");
    let db_path = dir.path().join("fathom.db");
    let (mock_url, mock) = MockResponsesServer::start().await;
    let admin = ActorId::new("admin");

    let (room_id, sched_id) = {
        let started1 = start_server(ServerOptions::new(
            db_path.clone(),
            "127.0.0.1:0".parse().expect("addr"),
        ))
        .await
        .expect("start server 1");

        register_watch_model(&started1.control, &mock_url);
        let watcher = create_managed_watcher(&started1.control, "watcher", false);
        let room = started1
            .control
            .create_room(
                &admin,
                CreateRoomRequest {
                    id: Some(RoomId::new("room-persist")),
                    title: "Persist".to_string(),
                    max_concurrent_turns: None,
                },
            )
            .expect("create room");

        mock.enqueue("watch-model", vec![MockStep::pass()]);
        started1
            .control
            .append_room_events(
                &admin,
                &room.id,
                vec![RoomEventKind::ParticipantAdded {
                    target_actor_id: watcher.clone(),
                }],
            )
            .await
            .expect("add watcher");
        mock.wait_for_captured("watch-model", 1, Duration::from_secs(3))
            .await;

        let sched = started1
            .control
            .create_schedule(
                &admin,
                CreateScheduleRequest {
                    id: None,
                    room_id: room.id.clone(),
                    target_actor_id: watcher,
                    spec_kind: ScheduleSpecKind::After,
                    spec_expr: "500ms".to_string(),
                    timezone: "UTC".to_string(),
                    instruction: "Post after restart.".to_string(),
                    enabled: true,
                },
            )
            .await
            .expect("create persisted schedule");

        let runs_before = started1
            .control
            .list_schedule_runs(&admin, &sched.id)
            .expect("runs before shutdown");
        assert!(runs_before.is_empty());

        drop(started1);
        (room.id, sched.id)
    };

    mock.enqueue(
        "watch-model",
        vec![MockStep::tool(
            "room__post_message",
            json!({ "content": "restarted ok" }),
        )],
    );

    let started2 = start_server(ServerOptions::new(
        db_path,
        "127.0.0.1:0".parse().expect("addr"),
    ))
    .await
    .expect("start server 2");

    let runs_after =
        wait_for_schedule_runs(&started2.control, &sched_id, 1, Duration::from_secs(5)).await;
    assert_eq!(runs_after.len(), 1);
    assert_eq!(runs_after[0].outcome, ScheduleRunOutcome::Responded);

    wait_for_event(&started2.control, &room_id, Duration::from_secs(3), |ev| {
        matches!(
            &ev.kind,
            RoomEventKind::MessagePosted { content, .. } if content == "restarted ok"
        )
    })
    .await;
}
