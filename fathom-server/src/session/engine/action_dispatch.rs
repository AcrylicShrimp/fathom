use std::collections::HashMap;

use tokio::sync::broadcast;

use crate::agent::ActionInvocation;
use crate::capability_domain::CapabilityDomainActorHandle;
use crate::runtime::Runtime;
use crate::session::diagnostics::execution_to_json;
use crate::session::state::SessionState;
use fathom_protocol::pb;

use super::execution::{QueuedExecutionOutcome, queue_executions};

pub(super) fn dispatch_action_invocations(
    runtime: &Runtime,
    state: &mut SessionState,
    events_tx: &broadcast::Sender<pb::SessionEvent>,
    capability_domain_handles: &HashMap<String, CapabilityDomainActorHandle>,
    action_invocations: Vec<ActionInvocation>,
) -> Vec<serde_json::Value> {
    if action_invocations.is_empty() {
        return Vec::new();
    }

    let queued_executions = queue_executions(
        runtime,
        state,
        events_tx,
        capability_domain_handles,
        action_invocations,
    );
    let mut action_dispatches = Vec::with_capacity(queued_executions.len());
    for queued in queued_executions {
        let action_id = queued.execution.action_id.clone();
        let args_json = queued.execution.args_json.clone();
        action_dispatches.push(serde_json::json!({
            "action_id": action_id,
            "args_json": args_json,
            "call_key": queued.call_key,
            "call_id": queued.call_id,
            "queued_execution": execution_to_json(&queued.execution),
            "dispatch_outcome": match queued.outcome {
                QueuedExecutionOutcome::ForegroundAccepted => "foreground_accepted",
                QueuedExecutionOutcome::BackgroundAccepted => "background_accepted",
                QueuedExecutionOutcome::Rejected => "rejected",
            },
        }));
    }

    action_dispatches
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeSet, HashMap};

    use tokio::sync::{broadcast, mpsc};

    use super::dispatch_action_invocations;
    use crate::agent::ActionInvocation;
    use crate::capability_domain::{
        build_default_capability_domain_registry, spawn_capability_domain_actor,
    };
    use crate::runtime::Runtime;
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

    #[test]
    fn dispatch_action_invocation_records_dispatch_and_emits_rejected_execution_update_without_runtime()
     {
        let runtime = Runtime::new(2, 10);
        let (events_tx, mut events_rx) = broadcast::channel(16);
        let mut state = test_state();
        let capability_domain_handles = HashMap::new();

        let action_dispatches = dispatch_action_invocations(
            &runtime,
            &mut state,
            &events_tx,
            &capability_domain_handles,
            vec![ActionInvocation {
                action_id: "shell__run".to_string(),
                args_json: "{\"command\":\"pwd\",\"background\":true}".to_string(),
                call_key: "call-key-1".to_string(),
                call_id: Some("call-id-1".to_string()),
            }],
        );

        assert_eq!(action_dispatches.len(), 1);

        let mut execution_update = None;
        while let Ok(event) = events_rx.try_recv() {
            if let Some(pb::session_event::Kind::ExecutionUpdate(item)) = event.kind {
                execution_update = Some(item);
                break;
            }
        }

        let execution_update = execution_update.expect("rejected execution update event");
        assert_eq!(
            execution_update.phase,
            pb::ExecutionUpdatePhase::ExecutionRejected as i32
        );
        assert_eq!(execution_update.call_key, "call-key-1");
        assert_eq!(execution_update.call_id, "call-id-1");
        assert_eq!(execution_update.action_id, "shell__run");
        assert!(!execution_update.execution_id.is_empty());
        assert!(execution_update.detail.contains("execution_rejected"));
    }

    #[tokio::test]
    async fn dispatch_action_invocation_emits_execution_backgrounded_for_background_action() {
        let runtime = Runtime::new(2, 10);
        let (events_tx, mut events_rx) = broadcast::channel(16);
        let mut state = test_state();
        let (session_command_tx, _session_command_rx) = mpsc::channel::<SessionCommand>(16);
        let shell_instance = runtime
            .capability_domain_registry()
            .domain_factory("shell")
            .expect("shell factory")
            .create_instance(CapabilityDomainSessionContext {
                session_id: state.session_id.clone(),
            });
        let shell_handle =
            spawn_capability_domain_actor("shell".to_string(), shell_instance, session_command_tx);
        let capability_domain_handles = HashMap::from([("shell".to_string(), shell_handle)]);

        let _ = dispatch_action_invocations(
            &runtime,
            &mut state,
            &events_tx,
            &capability_domain_handles,
            vec![ActionInvocation {
                action_id: "shell__run".to_string(),
                args_json: "{\"command\":\"pwd\",\"background\":true}".to_string(),
                call_key: "call-key-1".to_string(),
                call_id: Some("call-id-1".to_string()),
            }],
        );

        let mut execution_update = None;
        while let Ok(event) = events_rx.try_recv() {
            if let Some(pb::session_event::Kind::ExecutionUpdate(item)) = event.kind {
                execution_update = Some(item);
                break;
            }
        }

        let execution_update = execution_update.expect("backgrounded execution update event");
        assert_eq!(
            execution_update.phase,
            pb::ExecutionUpdatePhase::ExecutionBackgrounded as i32
        );
        assert_eq!(execution_update.call_key, "call-key-1");
        assert_eq!(execution_update.call_id, "call-id-1");
        assert_eq!(execution_update.action_id, "shell__run");
        assert!(!execution_update.execution_id.is_empty());
        assert!(execution_update.detail.contains("background=true"));
    }
}
