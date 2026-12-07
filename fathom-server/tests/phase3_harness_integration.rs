use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::State;
use axum::http::header::CONTENT_TYPE;
use axum::response::IntoResponse;
use axum::routing::post;
use axum::{Json, Router};
use fathom_protocol::{
    ActorId, CommitConfigGenerationRequest, CompactionTrigger, CreateActorRequest,
    CreateRoomRequest, CreateWorkspaceRequest, ExecutionStatus, MemoryId, ModelApi, ModelProfile,
    ModelProvider, PolicyEffect, PolicyRule, RoomEvent, RoomEventKind, RoomId,
    SYSTEM_FRICTION_MEMORY_ID, SYSTEM_ROOM_ID, ScheduleId, ScheduleRun, ScheduleRunOutcome,
    UpsertManagedAgentInput,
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
    assistant_text: Option<String>,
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
            assistant_text: None,
            dynamic: None,
        }
    }

    fn text(text: impl Into<String>) -> Self {
        Self {
            calls: Vec::new(),
            assistant_text: Some(text.into()),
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

fn create_managed_actor(
    control: &ControlPlane,
    id: &str,
    profile_id: &str,
    domains: &[&str],
    soul: &str,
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
                profile: "Systems architect".to_string(),
                debounce_ms: 0,
                disabled: false,
                managed_agent: Some(UpsertManagedAgentInput {
                    soul: soul.to_string(),
                    model_profile_id: Some(profile_id.to_string()),
                    capability_domains: domains.iter().map(|s| (*s).to_string()).collect(),
                }),
            },
        )
        .expect("create managed actor");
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
async fn scenario_e_agent_creates_updates_inspects_and_deletes_schedule_via_harness() {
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
        &[("arch-profile", "arch-model")],
    );
    let architect = create_managed_actor(
        &started.control,
        "architect",
        "arch-profile",
        &["harness", "history"],
        "Self-manage schedules cleanly.",
    );
    let admin = ActorId::new("admin");
    let room = started
        .control
        .create_room(
            &admin,
            CreateRoomRequest {
                id: Some(RoomId::new("room-e")),
                title: "Scenario E".to_string(),
                max_concurrent_turns: None,
            },
        )
        .expect("create room");

    started
        .control
        .append_room_events(
            &admin,
            &room.id,
            vec![RoomEventKind::ParticipantAdded {
                target_actor_id: architect.clone(),
            }],
        )
        .await
        .expect("add architect");
    mock.wait_for_captured("arch-model", 1, Duration::from_secs(3))
        .await;

    let sched_id = ScheduleId::new("sched-watch-1");
    mock.enqueue(
        "arch-model",
        vec![
            MockStep::tool(
                "harness__create_schedule",
                json!({
                    "id": sched_id.as_str(),
                    "spec_kind": "after",
                    "spec_expr": "200ms",
                    "instruction": "Check workspace status and report.",
                }),
            ),
            MockStep::tool(
                "room__post_message",
                json!({ "content": "Schedule created." }),
            ),
            MockStep::tool(
                "room__post_message",
                json!({ "content": "Scheduled watch executed." }),
            ),
        ],
    );

    started
        .control
        .append_room_events(
            &admin,
            &room.id,
            vec![RoomEventKind::MessagePosted {
                message_id: "msg-e-1".into(),
                content: "Set up watcher schedule.".to_string(),
                in_reply_to: None,
            }],
        )
        .await
        .expect("post instruction");

    let created_ev = wait_for_event(&started.control, &room.id, Duration::from_secs(3), |ev| {
        matches!(&ev.kind, RoomEventKind::ScheduleCreated { schedule_id } if schedule_id == &sched_id)
    })
    .await;
    assert_eq!(created_ev.actor_id, architect);

    wait_for_event(&started.control, &room.id, Duration::from_secs(5), |ev| {
        matches!(&ev.kind, RoomEventKind::MessagePosted { content, .. } if content == "Scheduled watch executed.")
    })
    .await;

    let runs = wait_for_schedule_runs(&started.control, &sched_id, 1, Duration::from_secs(3)).await;
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].outcome, ScheduleRunOutcome::Responded);

    // Next turn: inspect schedule runs, update schedule, then delete schedule.
    mock.enqueue(
        "arch-model",
        vec![
            MockStep::tool(
                "harness__list_schedule_runs",
                json!({ "schedule_id": sched_id.as_str(), "limit": 10 }),
            ),
            MockStep::tool(
                "harness__update_schedule",
                json!({
                    "schedule_id": sched_id.as_str(),
                    "instruction": "Paused watch instruction.",
                    "enabled": false,
                }),
            ),
            MockStep::tool(
                "harness__delete_schedule",
                json!({ "schedule_id": sched_id.as_str() }),
            ),
            MockStep::tool(
                "room__post_message",
                json!({ "content": "Schedule lifecycle verified." }),
            ),
        ],
    );

    started
        .control
        .append_room_events(
            &admin,
            &room.id,
            vec![RoomEventKind::MessagePosted {
                message_id: "msg-e-2".into(),
                content: "Inspect runs, update, and clean up schedule.".to_string(),
                in_reply_to: None,
            }],
        )
        .await
        .expect("post cleanup instruction");

    wait_for_event(&started.control, &room.id, Duration::from_secs(5), |ev| {
        matches!(&ev.kind, RoomEventKind::MessagePosted { content, .. } if content == "Schedule lifecycle verified.")
    })
    .await;

    let deleted_ev = wait_for_event(&started.control, &room.id, Duration::from_secs(3), |ev| {
        matches!(&ev.kind, RoomEventKind::ScheduleDeleted { schedule_id } if schedule_id == &sched_id)
    })
    .await;
    assert_eq!(deleted_ev.actor_id, architect);
    assert!(
        started
            .control
            .list_schedules(&admin, Some(&room.id))
            .expect("list schedules")
            .is_empty()
    );
}

#[tokio::test]
async fn scenario_d_self_management_config_swap_contract_delta_cas_conflict_and_rollback() {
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
        &[("arch-profile", "arch-model")],
    );
    let architect = create_managed_actor(
        &started.control,
        "architect",
        "arch-profile",
        &["harness"],
        "ORIGINAL_SOUL",
    );
    let baseline_gen_id = started.control.snapshot().gen_id;
    let baseline_instructions = started
        .control
        .snapshot()
        .payload
        .global
        .instructions
        .clone();

    let admin = ActorId::new("admin");
    let room = started
        .control
        .create_room(
            &admin,
            CreateRoomRequest {
                id: Some(RoomId::new("room-d")),
                title: "Scenario D".to_string(),
                max_concurrent_turns: None,
            },
        )
        .expect("create room");

    started
        .control
        .append_room_events(
            &admin,
            &room.id,
            vec![RoomEventKind::ParticipantAdded {
                target_actor_id: architect.clone(),
            }],
        )
        .await
        .expect("add architect");
    mock.wait_for_captured("arch-model", 1, Duration::from_secs(3))
        .await;
    let prefix_before = mock.captured_for("arch-model")[0]["input"][0].clone();

    mock.enqueue(
        "arch-model",
        vec![
            MockStep::tool(
                "harness__update_global_config",
                json!({
                    "instructions": "GLOBAL_V2_SELF_RULE",
                    "reason": "self-tune global",
                }),
            ),
            MockStep::tool(
                "harness__upsert_managed_agent",
                json!({
                    "actor_id": "architect",
                    "soul": "SOUL_V2_SELF_RULE",
                    "reason": "self-tune soul",
                }),
            ),
            MockStep::tool(
                "harness__update_global_config",
                json!({
                    "parent_gen_id": 1,
                    "instructions": "STALE_SHOULD_CONFLICT",
                }),
            ),
            MockStep::tool(
                "room__post_message",
                json!({ "content": "Self-config swap and CAS conflict verified." }),
            ),
        ],
    );

    started
        .control
        .append_room_events(
            &admin,
            &room.id,
            vec![RoomEventKind::MessagePosted {
                message_id: "msg-d-1".into(),
                content: "Update global instructions and soul, then test CAS.".to_string(),
                in_reply_to: None,
            }],
        )
        .await
        .expect("post msg 1");

    wait_for_event(&started.control, &room.id, Duration::from_secs(5), |ev| {
        matches!(
            &ev.kind,
            RoomEventKind::MessagePosted { content, .. }
                if content == "Self-config swap and CAS conflict verified."
        )
    })
    .await;

    let snap_mid = started.control.snapshot();
    assert_eq!(snap_mid.gen_id, baseline_gen_id + 2);
    assert_eq!(snap_mid.payload.global.instructions, "GLOBAL_V2_SELF_RULE");
    let arch_agent = snap_mid
        .payload
        .managed_agents
        .get(&architect)
        .expect("architect managed agent");
    assert_eq!(arch_agent.soul, "SOUL_V2_SELF_RULE");
    assert_eq!(
        arch_agent.capability_domains,
        BTreeSet::from(["harness".to_string()])
    );

    // Ensure generations created via harness are attributed to `architect`.
    let gens = started
        .control
        .list_config_generations(&admin)
        .expect("list gens");
    assert_eq!(
        gens.generations
            .iter()
            .filter(|g| g.author_actor_id == architect)
            .count(),
        2
    );

    // Ensure stale CAS execution recorded Failed with `conflict`.
    let execs = started
        .control
        .list_executions(&admin, Some(&room.id))
        .expect("list executions");
    assert!(execs.iter().any(|e| {
        e.action_id == "harness__update_global_config"
            && e.status == ExecutionStatus::Failed
            && e.result_message.contains("conflict")
    }));

    // Next turn: verify ContractDelta injection + byte-identical stable prefix, then rollback config.
    let captures_before_rollback = mock.captured_for("arch-model").len();
    mock.enqueue(
        "arch-model",
        vec![
            MockStep::tool(
                "harness__rollback_config",
                json!({
                    "target_gen_id": baseline_gen_id,
                    "reason": "restore baseline after verification",
                }),
            ),
            MockStep::tool(
                "room__post_message",
                json!({ "content": "Rollback complete." }),
            ),
        ],
    );

    started
        .control
        .append_room_events(
            &admin,
            &room.id,
            vec![RoomEventKind::MessagePosted {
                message_id: "msg-d-2".into(),
                content: "Now roll back to baseline.".to_string(),
                in_reply_to: None,
            }],
        )
        .await
        .expect("post msg 2");

    wait_for_event(&started.control, &room.id, Duration::from_secs(5), |ev| {
        matches!(&ev.kind, RoomEventKind::MessagePosted { content, .. } if content == "Rollback complete.")
    })
    .await;

    let rollback_turn_req = &mock.captured_for("arch-model")[captures_before_rollback];
    assert_eq!(rollback_turn_req["input"][0], prefix_before);
    let rollback_prompt_dump = rollback_turn_req["input"].to_string();
    assert!(rollback_prompt_dump.contains("[contract_delta: global_instructions_updated"));
    assert!(rollback_prompt_dump.contains("GLOBAL_V2_SELF_RULE"));
    assert!(rollback_prompt_dump.contains("[contract_delta: managed_agent_updated"));
    assert!(rollback_prompt_dump.contains("SOUL_V2_SELF_RULE"));

    let snap_after = started.control.snapshot();
    assert_eq!(
        snap_after.payload.global.instructions,
        baseline_instructions
    );
    assert_eq!(
        snap_after.payload.managed_agents[&architect].soul,
        "ORIGINAL_SOUL"
    );

    let sys_ev = wait_for_event(
        &started.control,
        &RoomId::new(SYSTEM_ROOM_ID),
        Duration::from_secs(3),
        |ev| {
            matches!(
                &ev.kind,
                RoomEventKind::ConfigRollback { restored_gen_id, .. } if *restored_gen_id == baseline_gen_id
            )
        },
    )
    .await;
    assert_eq!(sys_ev.actor_id, architect);
}

#[tokio::test]
async fn harness_domain_enforces_policy_evaluator_without_bypass() {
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
        &[("arch-profile", "arch-model")],
    );
    let architect = create_managed_actor(
        &started.control,
        "architect",
        "arch-profile",
        &["harness"],
        "Test policy compliance.",
    );
    let admin = ActorId::new("admin");

    let snap = started.control.snapshot();
    let original_instructions = snap.payload.global.instructions.clone();
    let mut denied_payload = snap.payload.clone();
    denied_payload.global.policy_rules.extend([
        PolicyRule {
            id: "deny-arch-config".to_string(),
            actor_id: Some(architect.clone()),
            action: "config.*".to_string(),
            resource: None,
            effect: PolicyEffect::Deny,
        },
        PolicyRule {
            id: "deny-arch-sched".to_string(),
            actor_id: Some(architect.clone()),
            action: "schedules.create".to_string(),
            resource: None,
            effect: PolicyEffect::Deny,
        },
    ]);
    started
        .control
        .commit_config_generation(
            &admin,
            CommitConfigGenerationRequest {
                parent_gen_id: snap.gen_id,
                reason: "restrict architect config & schedule creation".to_string(),
                payload: denied_payload,
            },
        )
        .expect("commit deny policy");

    let room = started
        .control
        .create_room(
            &admin,
            CreateRoomRequest {
                id: Some(RoomId::new("room-pol")),
                title: "Policy Enforcement".to_string(),
                max_concurrent_turns: None,
            },
        )
        .expect("create room");

    started
        .control
        .append_room_events(
            &admin,
            &room.id,
            vec![RoomEventKind::ParticipantAdded {
                target_actor_id: architect.clone(),
            }],
        )
        .await
        .expect("add architect");
    mock.wait_for_captured("arch-model", 1, Duration::from_secs(3))
        .await;

    mock.enqueue(
        "arch-model",
        vec![
            MockStep::tool(
                "harness__update_global_config",
                json!({ "instructions": "BYPASSED_RULE" }),
            ),
            MockStep::tool(
                "harness__create_schedule",
                json!({
                    "spec_kind": "after",
                    "spec_expr": "5s",
                    "instruction": "Should be denied",
                }),
            ),
            MockStep::tool("harness__list_rooms", json!({})),
            MockStep::tool(
                "room__post_message",
                json!({ "content": "Policy check complete." }),
            ),
        ],
    );

    started
        .control
        .append_room_events(
            &admin,
            &room.id,
            vec![RoomEventKind::MessagePosted {
                message_id: "msg-pol-1".into(),
                content: "Exercise harness permissions.".to_string(),
                in_reply_to: None,
            }],
        )
        .await
        .expect("post prompt");

    wait_for_event(&started.control, &room.id, Duration::from_secs(5), |ev| {
        matches!(&ev.kind, RoomEventKind::MessagePosted { content, .. } if content == "Policy check complete.")
    })
    .await;

    assert_eq!(
        started.control.snapshot().payload.global.instructions,
        original_instructions
    );
    assert!(
        started
            .control
            .list_schedules(&admin, None)
            .expect("list schedules")
            .is_empty()
    );

    let execs = started
        .control
        .list_executions(&admin, Some(&room.id))
        .expect("list executions");
    assert!(execs.iter().any(|e| {
        e.action_id == "harness__update_global_config"
            && e.status == ExecutionStatus::Failed
            && e.result_message.contains("forbidden")
    }));
    assert!(execs.iter().any(|e| {
        e.action_id == "harness__create_schedule"
            && e.status == ExecutionStatus::Failed
            && e.result_message.contains("forbidden")
    }));
    assert!(execs.iter().any(|e| {
        e.action_id == "harness__list_rooms" && e.status == ExecutionStatus::Succeeded
    }));

    let friction = started
        .control
        .list_memory_inbox(&admin, &MemoryId::new(SYSTEM_FRICTION_MEMORY_ID), false)
        .expect("list friction");
    assert!(friction.iter().any(
        |item| item.content.contains("execution_failed") && item.content.contains("forbidden")
    ));
}

#[tokio::test]
async fn agent_orchestrates_workspace_teammate_and_room_atomically_via_harness() {
    let dir = tempdir().expect("tempdir");
    let ws_dir = dir.path().join("backend");
    std::fs::create_dir_all(&ws_dir).expect("create ws_dir");
    std::fs::write(ws_dir.join("AGENTS.md"), "HARNESS_CREATED_WS_RULE").expect("write AGENTS");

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
            ("watch-profile", "watch-model"),
        ],
    );
    let architect = create_managed_actor(
        &started.control,
        "architect",
        "arch-profile",
        &["harness"],
        "Orchestrate teams.",
    );
    let admin = ActorId::new("admin");
    let room = started
        .control
        .create_room(
            &admin,
            CreateRoomRequest {
                id: Some(RoomId::new("room-orch")),
                title: "Orchestrator".to_string(),
                max_concurrent_turns: None,
            },
        )
        .expect("create room");

    started
        .control
        .append_room_events(
            &admin,
            &room.id,
            vec![RoomEventKind::ParticipantAdded {
                target_actor_id: architect.clone(),
            }],
        )
        .await
        .expect("add architect");
    mock.wait_for_captured("arch-model", 1, Duration::from_secs(3))
        .await;

    // Reviewer (`watch-model`) posts when woken on room join.
    mock.enqueue(
        "watch-model",
        vec![MockStep::tool(
            "room__post_message",
            json!({ "content": "Reviewer online!" }),
        )],
    );

    mock.enqueue(
        "arch-model",
        vec![
            MockStep::tool(
                "harness__create_workspace",
                json!({
                    "id": "ws-new",
                    "name": "Backend",
                    "root_path": ws_dir.display().to_string(),
                }),
            ),
            MockStep::tool(
                "harness__create_actor",
                json!({
                    "id": "reviewer",
                    "display_name": "Reviewer",
                    "profile": "Code review",
                    "managed_agent": {
                        "soul": "Review rigorously.",
                        "model_profile_id": "watch-profile",
                        "capability_domains": ["filesystem"],
                    }
                }),
            ),
            MockStep::tool(
                "harness__create_room",
                json!({
                    "id": "room-review",
                    "title": "Review Room",
                    "workspaces": [{ "workspace_id": "ws-new", "alias": "backend" }],
                    "participant_ids": ["admin", "reviewer"],
                }),
            ),
            MockStep::tool(
                "harness__update_room",
                json!({
                    "room_id": "room-review",
                    "title": "Review Room v2",
                }),
            ),
            MockStep::tool(
                "room__post_message",
                json!({ "content": "Orchestration finished." }),
            ),
        ],
    );

    started
        .control
        .append_room_events(
            &admin,
            &room.id,
            vec![RoomEventKind::MessagePosted {
                message_id: "msg-orch-1".into(),
                content: "Provision workspace, reviewer, and review room.".to_string(),
                in_reply_to: None,
            }],
        )
        .await
        .expect("post orchestrate msg");

    wait_for_event(&started.control, &room.id, Duration::from_secs(5), |ev| {
        matches!(&ev.kind, RoomEventKind::MessagePosted { content, .. } if content == "Orchestration finished.")
    })
    .await;

    let review_room_id = RoomId::new("room-review");
    let reviewer_msg = wait_for_event(
        &started.control,
        &review_room_id,
        Duration::from_secs(5),
        |ev| matches!(&ev.kind, RoomEventKind::MessagePosted { content, .. } if content == "Reviewer online!"),
    )
    .await;
    assert_eq!(reviewer_msg.actor_id, ActorId::new("reviewer"));

    let updated_review_room = started
        .control
        .get_room(&admin, &review_room_id)
        .expect("get review room");
    assert_eq!(updated_review_room.title, "Review Room v2");
    assert!(updated_review_room.workspaces.contains_key("backend"));

    let watch_reqs = mock.captured_for("watch-model");
    assert!(!watch_reqs.is_empty());
    assert!(
        watch_reqs[0]["input"]
            .to_string()
            .contains("HARNESS_CREATED_WS_RULE")
    );
}

#[tokio::test]
async fn harness_runtime_controls_cancel_execution_and_compact_room() {
    let dir = tempdir().expect("tempdir");
    let ws_dir = dir.path().join("ctrl");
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
        &[("arch-profile", "arch-model")],
    );
    let architect = create_managed_actor(
        &started.control,
        "architect",
        "arch-profile",
        &["shell", "harness"],
        "Control runtime executions and compaction.",
    );
    let admin = ActorId::new("admin");
    let ws = started
        .control
        .create_workspace(
            &admin,
            CreateWorkspaceRequest {
                id: Some("ws-ctrl".into()),
                project_id: None,
                name: "Ctrl".to_string(),
                root_path: ws_dir.display().to_string(),
            },
        )
        .expect("create ws");
    let room = started
        .control
        .create_room(
            &admin,
            CreateRoomRequest {
                id: Some(RoomId::new("room-ctrl")),
                title: "Runtime Controls".to_string(),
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
                RoomEventKind::WorkspaceAttached {
                    workspace_id: ws.id,
                    alias: "ctrl".to_string(),
                },
                RoomEventKind::ParticipantAdded {
                    target_actor_id: architect.clone(),
                },
            ],
        )
        .await
        .expect("attach and join");
    mock.wait_for_captured("arch-model", 1, Duration::from_secs(3))
        .await;

    let cancel_step = MockStep::dynamic(|body| {
        let dump = body["input"].to_string();
        let exec_id = dump
            .split("execution_id=exec_")
            .nth(1)
            .and_then(|rest| rest.split([' ', ',', ')', '"']).next())
            .map(|suffix| format!("exec_{suffix}"))
            .expect("background execution_id in prompt");
        MockStep::tool(
            "harness__cancel_execution",
            json!({ "execution_id": exec_id }),
        )
    });

    mock.enqueue(
        "arch-model",
        vec![
            MockStep::tool(
                "shell__run",
                json!({
                    "path": "workspace://ctrl",
                    "command": "sleep 10",
                    "background": true,
                }),
            ),
            cancel_step,
            MockStep::tool(
                "room__post_message",
                json!({ "content": "Canceled background shell." }),
            ),
        ],
    );

    started
        .control
        .append_room_events(
            &admin,
            &room.id,
            vec![RoomEventKind::MessagePosted {
                message_id: "msg-ctrl-1".into(),
                content: "Start sleep in background and cancel it.".to_string(),
                in_reply_to: None,
            }],
        )
        .await
        .expect("post cancel msg");

    let canceled_ev = wait_for_event(&started.control, &room.id, Duration::from_secs(5), |ev| {
        matches!(&ev.kind, RoomEventKind::ExecutionCanceled { .. })
    })
    .await;
    if let RoomEventKind::ExecutionCanceled {
        execution_id,
        canceled_by,
    } = canceled_ev.kind
    {
        assert_eq!(canceled_by, architect);
        let exec = started
            .control
            .get_execution(&admin, &execution_id)
            .expect("get canceled exec");
        assert_eq!(exec.status, ExecutionStatus::Canceled);
    }

    wait_for_event(&started.control, &room.id, Duration::from_secs(3), |ev| {
        matches!(&ev.kind, RoomEventKind::MessagePosted { content, .. } if content == "Canceled background shell.")
    })
    .await;

    // Trigger manual compaction via `harness__compact_room` and verify AgentCompacted checkpoint.
    mock.enqueue(
        "arch-model",
        vec![
            MockStep::tool(
                "harness__compact_room",
                json!({ "focus": "keep cancellation decision" }),
            ),
            MockStep::tool(
                "room__post_message",
                json!({ "content": "Triggered compaction." }),
            ),
            MockStep::text("Rolled up decisions."),
        ],
    );

    started
        .control
        .append_room_events(
            &admin,
            &room.id,
            vec![RoomEventKind::MessagePosted {
                message_id: "msg-ctrl-2".into(),
                content: "Trigger room compaction now.".to_string(),
                in_reply_to: None,
            }],
        )
        .await
        .expect("post compact msg");

    let compacted_ev = wait_for_event(&started.control, &room.id, Duration::from_secs(5), |ev| {
        matches!(
            &ev.kind,
            RoomEventKind::AgentCompacted {
                trigger: CompactionTrigger::Manual,
                ..
            }
        )
    })
    .await;
    assert_eq!(compacted_ev.actor_id, architect);

    let checkpoint = started
        .control
        .get_prompt_checkpoint(&room.id, &architect)
        .expect("get checkpoint")
        .expect("checkpoint saved");
    assert_eq!(checkpoint.summary_text, "Rolled up decisions.");
}
