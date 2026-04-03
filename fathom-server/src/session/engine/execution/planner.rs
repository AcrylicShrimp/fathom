use std::collections::HashMap;
use std::time::Duration;

use tokio::sync::broadcast;
use tokio::time::Instant;

use crate::agent::ActionInvocation;
use crate::capability_domain::{CapabilityDomainActorHandle, ResolvedAction};
use crate::runtime::Runtime;
use crate::session::state::{
    ExecutionRuntimeState, ExecutionSubmissionExecution, ExecutionSubmissionState,
    ExecutionSubmissionStatus, SessionState,
};
use crate::util::now_unix_ms;
use fathom_protocol::pb;

use super::settlement::start_execution_submission;
use crate::session::engine::publisher::{SessionRecord, publish_record};

pub(in crate::session::engine) struct QueuedExecution {
    pub(in crate::session::engine) execution: pb::Execution,
    pub(in crate::session::engine) outcome: QueuedExecutionOutcome,
    pub(in crate::session::engine) call_key: String,
    pub(in crate::session::engine) call_id: Option<String>,
}

pub(in crate::session::engine) enum QueuedExecutionOutcome {
    ForegroundAccepted,
    BackgroundAccepted,
    Rejected,
}

const FOREGROUND_WAIT_BUDGET: Duration = Duration::from_secs(10);

#[derive(Clone)]
struct AcceptedExecution {
    execution_id: String,
    resolved_action: ResolvedAction,
    background_requested: bool,
    call_key: String,
    call_id: Option<String>,
}

struct AcceptedExecutionGroup {
    capability_domain_id: String,
    executions: Vec<AcceptedExecution>,
    all_background_requested: bool,
}

pub(in crate::session::engine) fn queue_executions(
    runtime: &Runtime,
    state: &mut SessionState,
    events_tx: &broadcast::Sender<pb::SessionEvent>,
    capability_domain_handles: &HashMap<String, CapabilityDomainActorHandle>,
    action_invocations: Vec<ActionInvocation>,
) -> Vec<QueuedExecution> {
    let mut queued_executions = Vec::with_capacity(action_invocations.len());
    let mut grouped = Vec::<AcceptedExecutionGroup>::new();
    let mut grouped_positions = HashMap::<String, usize>::new();

    for action_invocation in action_invocations {
        let ActionInvocation {
            action_id,
            args_json,
            call_key,
            call_id,
        } = action_invocation;
        let execution_id = runtime.next_execution_id();
        let now = now_unix_ms();
        let mut execution = pb::Execution {
            execution_id: execution_id.clone(),
            session_id: state.session_id.clone(),
            action_id: action_id.clone(),
            args_json: args_json.clone(),
            status: pb::ExecutionStatus::Pending as i32,
            result_message: String::new(),
            created_at_unix_ms: now,
            updated_at_unix_ms: now,
        };
        let mut outcome = QueuedExecutionOutcome::Rejected;

        match background_requested_from_args_json(&args_json) {
            Ok(background_requested) => {
                let resolved = runtime.capability_domain_registry().resolve(&action_id);
                if let Some(resolved_action) = resolved {
                    if !state
                        .engaged_capability_domain_ids
                        .contains(&resolved_action.capability_domain_id)
                    {
                        execution.status = pb::ExecutionStatus::Failed as i32;
                        execution.result_message = format!(
                            "environment `{}` is not engaged for this session",
                            resolved_action.capability_domain_id
                        );
                    } else if capability_domain_handles
                        .contains_key(&resolved_action.capability_domain_id)
                    {
                        outcome = if background_requested {
                            QueuedExecutionOutcome::BackgroundAccepted
                        } else {
                            QueuedExecutionOutcome::ForegroundAccepted
                        };
                        let group_index = if let Some(index) =
                            grouped_positions.get(&resolved_action.capability_domain_id)
                        {
                            *index
                        } else {
                            let index = grouped.len();
                            grouped_positions
                                .insert(resolved_action.capability_domain_id.clone(), index);
                            grouped.push(AcceptedExecutionGroup {
                                capability_domain_id: resolved_action.capability_domain_id.clone(),
                                executions: Vec::new(),
                                all_background_requested: true,
                            });
                            index
                        };
                        let group = grouped
                            .get_mut(group_index)
                            .expect("group index must be valid");
                        group.all_background_requested &= background_requested;
                        group.executions.push(AcceptedExecution {
                            execution_id: execution_id.clone(),
                            resolved_action,
                            background_requested,
                            call_key: call_key.clone(),
                            call_id: call_id.clone(),
                        });
                    } else {
                        execution.status = pb::ExecutionStatus::Failed as i32;
                        execution.result_message = format!(
                            "environment runtime `{}` is unavailable",
                            resolved_action.capability_domain_id
                        );
                    }
                } else {
                    execution.status = pb::ExecutionStatus::Failed as i32;
                    execution.result_message = format!("unknown action `{action_id}`");
                }
            }
            Err(error) => {
                execution.status = pb::ExecutionStatus::Failed as i32;
                execution.result_message = error;
            }
        }

        state
            .executions
            .insert(execution_id.clone(), execution.clone());
        publish_record(
            runtime,
            state,
            events_tx,
            SessionRecord::ExecutionRequested {
                execution: execution.clone(),
            },
        );

        if matches!(outcome, QueuedExecutionOutcome::Rejected) {
            publish_record(
                runtime,
                state,
                events_tx,
                SessionRecord::ExecutionRejected {
                    execution: execution.clone(),
                    call_key: call_key.clone(),
                    call_id: call_id.clone(),
                },
            );
        } else if matches!(outcome, QueuedExecutionOutcome::BackgroundAccepted) {
            publish_record(
                runtime,
                state,
                events_tx,
                SessionRecord::ExecutionBackgrounded {
                    execution: execution.clone(),
                    call_key: call_key.clone(),
                    call_id: call_id.clone(),
                },
            );
        }

        queued_executions.push(QueuedExecution {
            execution,
            outcome,
            call_key,
            call_id,
        });
    }

    for group in grouped {
        let submission_id = runtime.next_execution_submission_id();
        let submission_background = group.all_background_requested;
        let running_now = !state
            .active_submission_ids_by_domain
            .contains_key(&group.capability_domain_id);
        let submission_status = match (running_now, submission_background) {
            (true, true) => ExecutionSubmissionStatus::RunningBackground,
            (true, false) => ExecutionSubmissionStatus::RunningForeground,
            (false, _) => ExecutionSubmissionStatus::Queued,
        };

        state.execution_submissions.insert(
            submission_id.clone(),
            ExecutionSubmissionState {
                capability_domain_id: group.capability_domain_id.clone(),
                executions: group
                    .executions
                    .iter()
                    .map(|execution| ExecutionSubmissionExecution {
                        execution_id: execution.execution_id.clone(),
                        action_key: execution.resolved_action.action_key,
                    })
                    .collect(),
                status: submission_status,
                foreground_wait_deadline: (!submission_background)
                    .then(|| Instant::now() + FOREGROUND_WAIT_BUDGET),
            },
        );
        if !submission_background {
            state
                .foreground_submission_ids
                .insert(submission_id.clone());
        }
        for accepted in &group.executions {
            state.execution_runtimes.insert(
                accepted.execution_id.clone(),
                ExecutionRuntimeState {
                    submission_id: submission_id.clone(),
                    background_requested: accepted.background_requested,
                    call_key: accepted.call_key.clone(),
                    call_id: accepted.call_id.clone(),
                },
            );
        }

        if running_now {
            state
                .active_submission_ids_by_domain
                .insert(group.capability_domain_id.clone(), submission_id.clone());
            start_execution_submission(
                runtime,
                state,
                events_tx,
                capability_domain_handles,
                &group.capability_domain_id,
                &submission_id,
            );
        } else {
            state
                .queued_submission_ids_by_domain
                .entry(group.capability_domain_id.clone())
                .or_default()
                .push_back(submission_id.clone());
        }
    }

    queued_executions
}

fn background_requested_from_args_json(args_json: &str) -> Result<bool, String> {
    let value: serde_json::Value = serde_json::from_str(args_json)
        .map_err(|error| format!("failed to parse action args: {error}"))?;
    let Some(object) = value.as_object() else {
        return Err("action arguments must be a JSON object".to_string());
    };
    match object.get("background") {
        None => Ok(false),
        Some(serde_json::Value::Bool(background)) => Ok(*background),
        Some(_) => Err("`background` must be a boolean when provided".to_string()),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeSet, HashMap};

    use tokio::sync::{broadcast, mpsc};

    use super::{QueuedExecutionOutcome, queue_executions};
    use crate::agent::ActionInvocation;
    use crate::capability_domain::{
        CapabilityDomainActorHandle, build_default_capability_domain_registry,
        spawn_capability_domain_actor,
    };
    use crate::runtime::Runtime;
    use crate::session::state::ExecutionSubmissionStatus;
    use crate::session::{SessionCommand, SessionState};
    use crate::util::{default_agent_profile, default_user_profile};
    use fathom_capability_domain::CapabilityDomainSessionContext;
    use fathom_protocol::pb;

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

    fn shell_handle(
        runtime: &Runtime,
        state: &SessionState,
    ) -> (
        HashMap<String, CapabilityDomainActorHandle>,
        mpsc::Receiver<SessionCommand>,
    ) {
        let (session_command_tx, session_command_rx) = mpsc::channel::<SessionCommand>(16);
        let shell_instance = runtime
            .capability_domain_registry()
            .domain_factory("shell")
            .expect("shell factory")
            .create_instance(CapabilityDomainSessionContext {
                session_id: state.session_id.clone(),
            });
        let shell_handle =
            spawn_capability_domain_actor("shell".to_string(), shell_instance, session_command_tx);
        (
            HashMap::from([("shell".to_string(), shell_handle)]),
            session_command_rx,
        )
    }

    #[test]
    fn queue_executions_reject_invalid_background_hint_and_enqueue_execution_rejected_trigger() {
        let runtime = Runtime::new(2, 10);
        let (events_tx, _) = broadcast::channel(16);
        let mut state = test_state();
        let capability_domain_handles = HashMap::new();

        let queued = queue_executions(
            &runtime,
            &mut state,
            &events_tx,
            &capability_domain_handles,
            vec![ActionInvocation {
                action_id: "filesystem__list".to_string(),
                args_json: r#"{"path":".","background":"yes"}"#.to_string(),
                call_key: "call-key-1".to_string(),
                call_id: Some("call-id-1".to_string()),
            }],
        )
        .pop()
        .expect("queued execution");

        assert!(matches!(queued.outcome, QueuedExecutionOutcome::Rejected));
        assert!(!state.has_blocking_submissions());

        let trigger = state
            .trigger_queue
            .back()
            .expect("execution_rejected trigger");
        let pb::trigger::Kind::ExecutionUpdate(update) =
            trigger.kind.as_ref().expect("trigger kind")
        else {
            panic!("expected execution update trigger");
        };
        assert_eq!(update.execution_id, queued.execution.execution_id);
        assert_eq!(
            pb::ExecutionUpdateKind::try_from(update.kind).expect("execution update kind"),
            pb::ExecutionUpdateKind::ExecutionRejected
        );
    }

    #[tokio::test]
    async fn queue_executions_background_acceptance_backgrounds_without_blocking() {
        let runtime = Runtime::new(2, 10);
        let (events_tx, _) = broadcast::channel(16);
        let mut state = test_state();
        let (capability_domain_handles, _session_command_rx) = shell_handle(&runtime, &state);

        let queued = queue_executions(
            &runtime,
            &mut state,
            &events_tx,
            &capability_domain_handles,
            vec![ActionInvocation {
                action_id: "shell__run".to_string(),
                args_json: r#"{"command":"pwd","background":true}"#.to_string(),
                call_key: "call-key-1".to_string(),
                call_id: Some("call-id-1".to_string()),
            }],
        )
        .pop()
        .expect("queued execution");

        assert!(matches!(
            queued.outcome,
            QueuedExecutionOutcome::BackgroundAccepted
        ));
        assert!(!state.has_blocking_submissions());
        assert!(
            state
                .execution_runtimes
                .contains_key(&queued.execution.execution_id)
        );
        assert_eq!(
            state
                .execution_submissions
                .values()
                .next()
                .expect("submission")
                .status,
            ExecutionSubmissionStatus::RunningBackground
        );
    }

    #[tokio::test]
    async fn queued_foreground_submission_blocks_until_committed() {
        let runtime = Runtime::new(2, 10);
        let (events_tx, _) = broadcast::channel(16);
        let mut state = test_state();
        let (capability_domain_handles, _session_command_rx) = shell_handle(&runtime, &state);

        state.active_submission_ids_by_domain.insert(
            "shell".to_string(),
            "execution-submission-active".to_string(),
        );

        let queued = queue_executions(
            &runtime,
            &mut state,
            &events_tx,
            &capability_domain_handles,
            vec![ActionInvocation {
                action_id: "shell__run".to_string(),
                args_json: r#"{"command":"pwd"}"#.to_string(),
                call_key: "call-key-1".to_string(),
                call_id: Some("call-id-1".to_string()),
            }],
        )
        .pop()
        .expect("queued execution");

        assert!(matches!(
            queued.outcome,
            QueuedExecutionOutcome::ForegroundAccepted
        ));
        assert!(state.has_blocking_submissions());
        assert_eq!(
            state
                .execution_submissions
                .values()
                .next()
                .expect("submission")
                .status,
            ExecutionSubmissionStatus::Queued
        );
    }
}
