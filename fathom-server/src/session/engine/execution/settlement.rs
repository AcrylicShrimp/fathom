use std::collections::HashMap;

use tokio::sync::broadcast;
use tokio::time::Instant;
use tonic::Status;

use crate::capability_domain::{
    CapabilityDomainActionExecution, CapabilityDomainActionSubmission, CapabilityDomainActorHandle,
    CapabilityDomainCommittedAction, CapabilityDomainCommittedExecution,
};
use crate::runtime::Runtime;
use crate::session::engine::publisher::{SessionRecord, publish_record};
use crate::session::payload_lookup::resolve_from_execution;
use crate::session::state::{ExecutionSubmissionStatus, SessionState};
use crate::util::now_unix_ms;
use fathom_capability_domain::{ActionError, CapabilityActionResult};
use fathom_protocol::pb;
use serde_json::json;

pub(in crate::session::engine) fn cancel_execution(
    runtime: &Runtime,
    state: &mut SessionState,
    events_tx: &broadcast::Sender<pb::SessionEvent>,
    capability_domain_handles: &HashMap<String, CapabilityDomainActorHandle>,
    execution_id: &str,
) -> Result<pb::CancelExecutionResponse, Status> {
    let Some(execution) = state.executions.get(execution_id) else {
        return Err(Status::not_found("execution not found"));
    };

    let status =
        pb::ExecutionStatus::try_from(execution.status).unwrap_or(pb::ExecutionStatus::Unspecified);
    let is_terminal = matches!(
        status,
        pb::ExecutionStatus::Succeeded
            | pb::ExecutionStatus::Failed
            | pb::ExecutionStatus::Canceled
    );
    if is_terminal {
        return Ok(pb::CancelExecutionResponse {
            canceled: false,
            execution: Some(execution.clone()),
        });
    }

    let submission_id = state
        .execution_runtimes
        .get(execution_id)
        .map(|runtime| runtime.submission_id.clone());
    let Some(submission_id) = submission_id else {
        return Ok(pb::CancelExecutionResponse {
            canceled: false,
            execution: Some(execution.clone()),
        });
    };
    let Some(submission) = state.execution_submissions.remove(&submission_id) else {
        return Ok(pb::CancelExecutionResponse {
            canceled: false,
            execution: Some(execution.clone()),
        });
    };

    state.foreground_submission_ids.remove(&submission_id);
    let mut start_next_in_domain = None;
    if state
        .active_submission_ids_by_domain
        .get(&submission.capability_domain_id)
        .is_some_and(|active_submission_id| active_submission_id == &submission_id)
    {
        state
            .active_submission_ids_by_domain
            .remove(&submission.capability_domain_id);
        start_next_in_domain = Some(submission.capability_domain_id.clone());
    } else if let Some(queue) = state
        .queued_submission_ids_by_domain
        .get_mut(&submission.capability_domain_id)
    {
        queue.retain(|queued_submission_id| queued_submission_id != &submission_id);
        if queue.is_empty() {
            state
                .queued_submission_ids_by_domain
                .remove(&submission.capability_domain_id);
        }
    }

    let mut canceled_execution = None;
    for submission_execution in submission.executions {
        let submission_execution_id = submission_execution.execution_id;
        let execution_runtime = state.execution_runtimes.remove(&submission_execution_id);
        if let Some(execution) = state.executions.get_mut(&submission_execution_id) {
            execution.status = pb::ExecutionStatus::Canceled as i32;
            execution.result_message = "canceled by request".to_string();
            execution.updated_at_unix_ms = now_unix_ms();
            let execution_snapshot = execution.clone();
            publish_record(
                runtime,
                state,
                events_tx,
                SessionRecord::ExecutionCanceled {
                    execution: execution_snapshot.clone(),
                    call_key: execution_runtime
                        .as_ref()
                        .map(|runtime| runtime.call_key.clone())
                        .unwrap_or_default(),
                    call_id: execution_runtime.and_then(|runtime| runtime.call_id),
                },
            );
            if submission_execution_id == execution_id {
                canceled_execution = Some(execution_snapshot);
            }
        }
    }

    if let Some(capability_domain_id) = start_next_in_domain {
        start_next_queued_submission(
            runtime,
            state,
            events_tx,
            capability_domain_handles,
            &capability_domain_id,
        );
    }

    Ok(pb::CancelExecutionResponse {
        canceled: canceled_execution.is_some(),
        execution: canceled_execution,
    })
}

pub(in crate::session::engine) fn handle_capability_domain_action_committed(
    runtime: &Runtime,
    state: &mut SessionState,
    events_tx: &broadcast::Sender<pb::SessionEvent>,
    capability_domain_handles: &HashMap<String, CapabilityDomainActorHandle>,
    committed: CapabilityDomainCommittedAction,
) {
    if !state
        .engaged_capability_domain_ids
        .contains(&committed.capability_domain_id)
    {
        return;
    }

    let Some(submission) = state.execution_submissions.remove(&committed.submission_id) else {
        return;
    };

    state
        .foreground_submission_ids
        .remove(&committed.submission_id);
    if state
        .active_submission_ids_by_domain
        .get(&submission.capability_domain_id)
        .is_some_and(|active_submission_id| active_submission_id == &committed.submission_id)
    {
        state
            .active_submission_ids_by_domain
            .remove(&submission.capability_domain_id);
    }

    for committed_execution in committed.executions {
        settle_committed_execution(runtime, state, events_tx, committed_execution);
    }

    start_next_queued_submission(
        runtime,
        state,
        events_tx,
        capability_domain_handles,
        &submission.capability_domain_id,
    );
}

pub(in crate::session::engine) fn background_expired_submissions(
    runtime: &Runtime,
    state: &mut SessionState,
    events_tx: &broadcast::Sender<pb::SessionEvent>,
) -> bool {
    let now = Instant::now();
    let expired_submission_ids = state
        .foreground_submission_ids
        .iter()
        .filter(|submission_id| {
            state
                .execution_submissions
                .get(*submission_id)
                .and_then(|submission| submission.foreground_wait_deadline)
                .is_some_and(|deadline| deadline <= now)
        })
        .cloned()
        .collect::<Vec<_>>();

    if expired_submission_ids.is_empty() {
        return false;
    }

    for submission_id in expired_submission_ids {
        background_submission(runtime, state, events_tx, &submission_id);
    }
    true
}

pub(super) fn start_execution_submission(
    runtime: &Runtime,
    state: &mut SessionState,
    events_tx: &broadcast::Sender<pb::SessionEvent>,
    capability_domain_handles: &HashMap<String, CapabilityDomainActorHandle>,
    capability_domain_id: &str,
    submission_id: &str,
) {
    let submission_background = !state.foreground_submission_ids.contains(submission_id);
    let Some(submission) = state.execution_submissions.get_mut(submission_id) else {
        return;
    };
    submission.status = if submission_background {
        ExecutionSubmissionStatus::RunningBackground
    } else {
        ExecutionSubmissionStatus::RunningForeground
    };
    if submission_background {
        submission.foreground_wait_deadline = None;
    }
    let submission_executions = submission.executions.clone();

    let mut execution_snapshots = Vec::new();
    let now = now_unix_ms();
    for submission_execution in &submission_executions {
        let Some(execution) = state.executions.get_mut(&submission_execution.execution_id) else {
            continue;
        };
        if execution.status != pb::ExecutionStatus::Running as i32 {
            execution.status = pb::ExecutionStatus::Running as i32;
            execution.updated_at_unix_ms = now;
            execution_snapshots.push(execution.clone());
        }
    }
    for execution in &execution_snapshots {
        publish_record(
            runtime,
            state,
            events_tx,
            SessionRecord::ExecutionStateChanged {
                execution: execution.clone(),
            },
        );
    }

    let Some(handle) = capability_domain_handles.get(capability_domain_id) else {
        return;
    };
    let submission = CapabilityDomainActionSubmission {
        submission_id: submission_id.to_string(),
        executions: submission_executions
            .into_iter()
            .filter_map(|submission_execution| {
                state
                    .executions
                    .get(&submission_execution.execution_id)
                    .map(|execution| CapabilityDomainActionExecution {
                        execution_id: submission_execution.execution_id,
                        action_key: submission_execution.action_key,
                        args_json: execution.args_json.clone(),
                    })
            })
            .collect(),
    };
    let handle = handle.clone();
    tokio::spawn(async move {
        handle.submit(submission).await;
    });
}

fn background_submission(
    runtime: &Runtime,
    state: &mut SessionState,
    events_tx: &broadcast::Sender<pb::SessionEvent>,
    submission_id: &str,
) {
    let Some(submission) = state.execution_submissions.get_mut(submission_id) else {
        return;
    };
    if !state.foreground_submission_ids.remove(submission_id) {
        return;
    }
    submission.foreground_wait_deadline = None;
    if matches!(
        submission.status,
        ExecutionSubmissionStatus::RunningForeground
    ) {
        submission.status = ExecutionSubmissionStatus::RunningBackground;
    }
    let submission_executions = submission.executions.clone();

    for submission_execution in submission_executions {
        let update = {
            let Some(execution_runtime) = state
                .execution_runtimes
                .get_mut(&submission_execution.execution_id)
            else {
                continue;
            };
            execution_runtime.background_requested = true;
            let Some(execution) = state.executions.get(&submission_execution.execution_id) else {
                continue;
            };
            (
                execution.clone(),
                execution_runtime.call_key.clone(),
                execution_runtime.call_id.clone(),
            )
        };
        publish_record(
            runtime,
            state,
            events_tx,
            SessionRecord::ExecutionBackgrounded {
                execution: update.0,
                call_key: update.1,
                call_id: update.2,
            },
        );
    }
}

fn start_next_queued_submission(
    runtime: &Runtime,
    state: &mut SessionState,
    events_tx: &broadcast::Sender<pb::SessionEvent>,
    capability_domain_handles: &HashMap<String, CapabilityDomainActorHandle>,
    capability_domain_id: &str,
) {
    let (next_submission_id, queue_is_empty) = if let Some(queue) = state
        .queued_submission_ids_by_domain
        .get_mut(capability_domain_id)
    {
        (queue.pop_front(), queue.is_empty())
    } else {
        (None, false)
    };
    if queue_is_empty {
        state
            .queued_submission_ids_by_domain
            .remove(capability_domain_id);
    }
    let Some(next_submission_id) = next_submission_id else {
        return;
    };
    state
        .active_submission_ids_by_domain
        .insert(capability_domain_id.to_string(), next_submission_id.clone());
    start_execution_submission(
        runtime,
        state,
        events_tx,
        capability_domain_handles,
        capability_domain_id,
        &next_submission_id,
    );
}

fn settle_committed_execution(
    runtime: &Runtime,
    state: &mut SessionState,
    events_tx: &broadcast::Sender<pb::SessionEvent>,
    committed_execution: CapabilityDomainCommittedExecution,
) {
    let Some(execution_runtime) = state
        .execution_runtimes
        .remove(&committed_execution.execution_id)
    else {
        return;
    };
    let Some(execution) = state.executions.get_mut(&committed_execution.execution_id) else {
        return;
    };
    let status =
        pb::ExecutionStatus::try_from(execution.status).unwrap_or(pb::ExecutionStatus::Unspecified);
    if status == pb::ExecutionStatus::Canceled {
        return;
    }
    if !matches!(
        status,
        pb::ExecutionStatus::Running | pb::ExecutionStatus::Pending
    ) {
        return;
    }

    let succeeded = action_result_succeeded(&committed_execution.result);
    execution.status = if succeeded {
        pb::ExecutionStatus::Succeeded as i32
    } else {
        pb::ExecutionStatus::Failed as i32
    };
    execution.result_message = serialize_action_result_message(&committed_execution.result);
    execution.updated_at_unix_ms = now_unix_ms();
    let execution_snapshot = execution.clone();
    let call_key = execution_runtime.call_key;
    let call_id = execution_runtime.call_id;
    let _ = execution;
    if let Some(lookup) = resolve_from_execution(&execution_snapshot) {
        state.push_pending_payload_lookup(lookup);
    }
    publish_record(
        runtime,
        state,
        events_tx,
        SessionRecord::ExecutionFinished {
            execution: execution_snapshot,
            call_key,
            call_id,
            succeeded,
        },
    );
}

fn action_result_succeeded(result: &CapabilityActionResult) -> bool {
    result.outcome.is_ok()
}

fn serialize_action_result_message(result: &CapabilityActionResult) -> String {
    let payload = match &result.outcome {
        Ok(success) => json!({
            "ok": true,
            "data": success.payload,
            "execution_time_ms": result.execution_time_ms,
        }),
        Err(ActionError::InputError(error)) => json!({
            "ok": false,
            "error": {
                "kind": "input_error",
                "code": error.code,
                "message": error.message,
                "details": error.details,
            },
            "execution_time_ms": result.execution_time_ms,
        }),
        Err(ActionError::RuntimeError(error)) => json!({
            "ok": false,
            "error": {
                "kind": "runtime_error",
                "code": error.code,
                "message": error.message,
                "details": error.details,
            },
            "execution_time_ms": result.execution_time_ms,
        }),
    };
    payload.to_string()
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeSet, HashMap};

    use tokio::sync::broadcast;
    use tokio::time::Instant;

    use super::{background_expired_submissions, handle_capability_domain_action_committed};
    use crate::capability_domain::{
        CapabilityDomainCommittedAction, CapabilityDomainCommittedExecution,
        build_default_capability_domain_registry,
    };
    use crate::runtime::Runtime;
    use crate::session::state::{
        ExecutionRuntimeState, ExecutionSubmissionExecution, ExecutionSubmissionState,
        ExecutionSubmissionStatus, SessionState,
    };
    use crate::util::{default_agent_profile, default_user_profile};
    use fathom_capability_domain::{CapabilityActionKey, CapabilityActionResult};
    use fathom_protocol::pb;
    use serde_json::json;

    fn test_state() -> SessionState {
        let user_id = "user-a".to_string();
        let registry = build_default_capability_domain_registry(
            &std::env::current_dir().expect("current directory for registry"),
        );
        SessionState::new(
            "session-1".to_string(),
            "agent-a".to_string(),
            vec![user_id.clone()],
            default_agent_profile("agent-a"),
            HashMap::from([(user_id.clone(), default_user_profile(&user_id))]),
            registry
                .installed_capability_domain_ids()
                .into_iter()
                .collect::<BTreeSet<_>>(),
        )
    }

    #[test]
    fn background_expired_submissions_moves_running_foreground_submission_to_background() {
        let runtime = Runtime::new(2, 10);
        let (events_tx, mut events_rx) = broadcast::channel(16);
        let mut state = test_state();
        let execution_id = "execution-1".to_string();
        let submission_id = "execution-submission-1".to_string();

        state.executions.insert(
            execution_id.clone(),
            pb::Execution {
                execution_id: execution_id.clone(),
                session_id: state.session_id.clone(),
                action_id: "shell__run".to_string(),
                args_json: r#"{"command":"pwd"}"#.to_string(),
                status: pb::ExecutionStatus::Running as i32,
                result_message: String::new(),
                created_at_unix_ms: 100,
                updated_at_unix_ms: 110,
            },
        );
        state
            .foreground_submission_ids
            .insert(submission_id.clone());
        state.execution_runtimes.insert(
            execution_id.clone(),
            ExecutionRuntimeState {
                submission_id: submission_id.clone(),
                background_requested: false,
                call_key: "call-key-1".to_string(),
                call_id: Some("call-id-1".to_string()),
            },
        );
        state.execution_submissions.insert(
            submission_id.clone(),
            ExecutionSubmissionState {
                capability_domain_id: "shell".to_string(),
                executions: vec![ExecutionSubmissionExecution {
                    execution_id: execution_id.clone(),
                    action_key: CapabilityActionKey(0),
                }],
                status: ExecutionSubmissionStatus::RunningForeground,
                foreground_wait_deadline: Some(Instant::now()),
            },
        );

        assert!(background_expired_submissions(
            &runtime, &mut state, &events_tx
        ));
        assert!(!state.has_blocking_submissions());
        assert_eq!(
            state
                .execution_submissions
                .get(&submission_id)
                .expect("submission")
                .status,
            ExecutionSubmissionStatus::RunningBackground
        );
        assert!(
            state
                .execution_runtimes
                .get(&execution_id)
                .expect("execution runtime")
                .background_requested
        );
        let trigger = state
            .trigger_queue
            .back()
            .expect("execution_backgrounded trigger");
        let pb::trigger::Kind::ExecutionUpdate(update) =
            trigger.kind.as_ref().expect("trigger kind")
        else {
            panic!("expected execution update trigger");
        };
        assert_eq!(
            pb::ExecutionUpdateKind::try_from(update.kind).expect("execution update kind"),
            pb::ExecutionUpdateKind::ExecutionBackgrounded
        );
        let execution_update =
            collect_execution_update_event(&mut events_rx).expect("execution update event");
        assert_eq!(
            execution_update.phase,
            pb::ExecutionUpdatePhase::ExecutionBackgrounded as i32
        );
    }

    #[test]
    fn background_expired_submissions_keeps_queued_submission_state_queued() {
        let runtime = Runtime::new(2, 10);
        let (events_tx, _) = broadcast::channel(16);
        let mut state = test_state();
        let execution_id = "execution-1".to_string();
        let submission_id = "execution-submission-1".to_string();

        state.executions.insert(
            execution_id.clone(),
            pb::Execution {
                execution_id: execution_id.clone(),
                session_id: state.session_id.clone(),
                action_id: "shell__run".to_string(),
                args_json: r#"{"command":"pwd"}"#.to_string(),
                status: pb::ExecutionStatus::Pending as i32,
                result_message: String::new(),
                created_at_unix_ms: 100,
                updated_at_unix_ms: 110,
            },
        );
        state
            .foreground_submission_ids
            .insert(submission_id.clone());
        state.execution_runtimes.insert(
            execution_id.clone(),
            ExecutionRuntimeState {
                submission_id: submission_id.clone(),
                background_requested: false,
                call_key: "call-key-1".to_string(),
                call_id: Some("call-id-1".to_string()),
            },
        );
        state.execution_submissions.insert(
            submission_id.clone(),
            ExecutionSubmissionState {
                capability_domain_id: "shell".to_string(),
                executions: vec![ExecutionSubmissionExecution {
                    execution_id: execution_id.clone(),
                    action_key: CapabilityActionKey(0),
                }],
                status: ExecutionSubmissionStatus::Queued,
                foreground_wait_deadline: Some(Instant::now()),
            },
        );

        assert!(background_expired_submissions(
            &runtime, &mut state, &events_tx
        ));
        assert!(!state.has_blocking_submissions());
        assert_eq!(
            state
                .execution_submissions
                .get(&submission_id)
                .expect("submission")
                .status,
            ExecutionSubmissionStatus::Queued
        );
        assert!(
            state
                .execution_runtimes
                .get(&execution_id)
                .expect("execution runtime")
                .background_requested
        );
    }

    #[test]
    fn foreground_submission_commit_emits_execution_succeeded_trigger() {
        let runtime = Runtime::new(2, 10);
        let (events_tx, mut events_rx) = broadcast::channel(16);
        let mut state = test_state();
        let capability_domain_handles = HashMap::new();
        let execution_id = "execution-1".to_string();
        let submission_id = "execution-submission-1".to_string();

        state.executions.insert(
            execution_id.clone(),
            pb::Execution {
                execution_id: execution_id.clone(),
                session_id: state.session_id.clone(),
                action_id: "filesystem__list".to_string(),
                args_json: r#"{"path":"."}"#.to_string(),
                status: pb::ExecutionStatus::Running as i32,
                result_message: String::new(),
                created_at_unix_ms: 100,
                updated_at_unix_ms: 110,
            },
        );
        state
            .foreground_submission_ids
            .insert(submission_id.clone());
        state.execution_runtimes.insert(
            execution_id.clone(),
            ExecutionRuntimeState {
                submission_id: submission_id.clone(),
                background_requested: false,
                call_key: "call-key-1".to_string(),
                call_id: Some("call-id-1".to_string()),
            },
        );
        state.execution_submissions.insert(
            submission_id.clone(),
            ExecutionSubmissionState {
                capability_domain_id: "filesystem".to_string(),
                executions: vec![ExecutionSubmissionExecution {
                    execution_id: execution_id.clone(),
                    action_key: CapabilityActionKey(0),
                }],
                status: ExecutionSubmissionStatus::RunningForeground,
                foreground_wait_deadline: None,
            },
        );
        state
            .active_submission_ids_by_domain
            .insert("filesystem".to_string(), submission_id.clone());

        handle_capability_domain_action_committed(
            &runtime,
            &mut state,
            &events_tx,
            &capability_domain_handles,
            CapabilityDomainCommittedAction {
                submission_id,
                capability_domain_id: "filesystem".to_string(),
                executions: vec![CapabilityDomainCommittedExecution {
                    execution_id: execution_id.clone(),
                    result: CapabilityActionResult::success(json!({"entries":["Cargo.toml"]}), 0),
                }],
            },
        );

        let trigger = state
            .trigger_queue
            .back()
            .expect("execution_succeeded trigger");
        let pb::trigger::Kind::ExecutionUpdate(update) =
            trigger.kind.as_ref().expect("trigger kind")
        else {
            panic!("expected execution update trigger");
        };
        assert_eq!(
            pb::ExecutionUpdateKind::try_from(update.kind).expect("execution update kind"),
            pb::ExecutionUpdateKind::ExecutionSucceeded
        );
        let execution_update =
            collect_execution_update_event(&mut events_rx).expect("execution update event");
        assert_eq!(
            execution_update.phase,
            pb::ExecutionUpdatePhase::ExecutionSucceeded as i32
        );
    }

    #[test]
    fn background_submission_commit_emits_execution_succeeded_trigger() {
        let runtime = Runtime::new(2, 10);
        let (events_tx, mut events_rx) = broadcast::channel(16);
        let mut state = test_state();
        let capability_domain_handles = HashMap::new();
        let execution_id = "execution-2".to_string();
        let submission_id = "execution-submission-2".to_string();

        state.executions.insert(
            execution_id.clone(),
            pb::Execution {
                execution_id: execution_id.clone(),
                session_id: state.session_id.clone(),
                action_id: "shell__run".to_string(),
                args_json: r#"{"command":"pwd","background":true}"#.to_string(),
                status: pb::ExecutionStatus::Running as i32,
                result_message: String::new(),
                created_at_unix_ms: 100,
                updated_at_unix_ms: 110,
            },
        );
        state.execution_runtimes.insert(
            execution_id.clone(),
            ExecutionRuntimeState {
                submission_id: submission_id.clone(),
                background_requested: true,
                call_key: "call-key-2".to_string(),
                call_id: Some("call-id-2".to_string()),
            },
        );
        state.execution_submissions.insert(
            submission_id.clone(),
            ExecutionSubmissionState {
                capability_domain_id: "shell".to_string(),
                executions: vec![ExecutionSubmissionExecution {
                    execution_id: execution_id.clone(),
                    action_key: CapabilityActionKey(0),
                }],
                status: ExecutionSubmissionStatus::RunningBackground,
                foreground_wait_deadline: None,
            },
        );
        state
            .active_submission_ids_by_domain
            .insert("shell".to_string(), submission_id.clone());

        handle_capability_domain_action_committed(
            &runtime,
            &mut state,
            &events_tx,
            &capability_domain_handles,
            CapabilityDomainCommittedAction {
                submission_id,
                capability_domain_id: "shell".to_string(),
                executions: vec![CapabilityDomainCommittedExecution {
                    execution_id: execution_id.clone(),
                    result: CapabilityActionResult::success(json!({"stdout":"/tmp"}), 0),
                }],
            },
        );

        let trigger = state
            .trigger_queue
            .back()
            .expect("execution_succeeded trigger");
        let pb::trigger::Kind::ExecutionUpdate(update) =
            trigger.kind.as_ref().expect("trigger kind")
        else {
            panic!("expected execution update trigger");
        };
        assert_eq!(
            pb::ExecutionUpdateKind::try_from(update.kind).expect("execution update kind"),
            pb::ExecutionUpdateKind::ExecutionSucceeded
        );
        let execution_update =
            collect_execution_update_event(&mut events_rx).expect("execution update event");
        assert_eq!(
            execution_update.phase,
            pb::ExecutionUpdatePhase::ExecutionSucceeded as i32
        );
    }

    fn collect_execution_update_event(
        events_rx: &mut broadcast::Receiver<pb::SessionEvent>,
    ) -> Option<pb::ExecutionUpdateEvent> {
        while let Ok(event) = events_rx.try_recv() {
            if let Some(pb::session_event::Kind::ExecutionUpdate(item)) = event.kind {
                return Some(item);
            }
        }
        None
    }
}
