use std::collections::HashMap;

use tokio::sync::broadcast;
use tokio::time::Instant;
use tonic::Status;

use crate::capability_domain::{CapabilityDomainActorHandle, CapabilityDomainCommittedAction};
use crate::runtime::Runtime;
use crate::session::state::SessionState;
use fathom_protocol::pb;

use super::events::{enqueue_automatic_heartbeat, enqueue_trigger};
use super::execution::{
    background_expired_submissions, cancel_execution, handle_capability_domain_action_committed,
};
use super::turn::process_turns;

pub(super) enum SessionSignal {
    EnqueueTrigger {
        trigger: pb::Trigger,
    },
    CapabilityDomainActionCommitted {
        committed: CapabilityDomainCommittedAction,
    },
    ForegroundWaitExpired,
    HeartbeatTick,
}

pub(super) enum SessionWork {
    ProcessTurns,
}

pub(super) struct SignalOutcome {
    pub(super) enqueue_response: Option<pb::EnqueueTriggerResponse>,
    pub(super) work: Vec<SessionWork>,
}

pub(super) struct SessionKernel {
    state: SessionState,
}

impl SessionKernel {
    pub(super) fn new(state: SessionState) -> Self {
        Self { state }
    }

    pub(super) fn state(&self) -> &SessionState {
        &self.state
    }

    pub(super) fn next_foreground_wait_deadline(&self) -> Option<Instant> {
        self.state.next_foreground_wait_deadline()
    }

    pub(super) fn apply_signal(
        &mut self,
        runtime: &Runtime,
        events_tx: &broadcast::Sender<pb::SessionEvent>,
        capability_domain_handles: &HashMap<String, CapabilityDomainActorHandle>,
        signal: SessionSignal,
    ) -> SignalOutcome {
        match signal {
            SessionSignal::EnqueueTrigger { trigger } => {
                let queue_depth = enqueue_trigger(&mut self.state, events_tx, trigger);
                SignalOutcome {
                    enqueue_response: Some(pb::EnqueueTriggerResponse {
                        trigger_id: self
                            .state
                            .trigger_queue
                            .back()
                            .map(|trigger| trigger.trigger_id.clone())
                            .unwrap_or_default(),
                        queue_depth,
                    }),
                    work: self.follow_up_work(),
                }
            }
            SessionSignal::CapabilityDomainActionCommitted { committed } => {
                handle_capability_domain_action_committed(
                    runtime,
                    &mut self.state,
                    events_tx,
                    capability_domain_handles,
                    committed,
                );
                SignalOutcome {
                    enqueue_response: None,
                    work: self.follow_up_work(),
                }
            }
            SessionSignal::ForegroundWaitExpired => {
                let work = if background_expired_submissions(runtime, &mut self.state, events_tx) {
                    self.follow_up_work()
                } else {
                    Vec::new()
                };
                SignalOutcome {
                    enqueue_response: None,
                    work,
                }
            }
            SessionSignal::HeartbeatTick => {
                enqueue_automatic_heartbeat(runtime, &mut self.state, events_tx);
                SignalOutcome {
                    enqueue_response: None,
                    work: self.follow_up_work(),
                }
            }
        }
    }

    pub(super) fn cancel_execution(
        &mut self,
        runtime: &Runtime,
        events_tx: &broadcast::Sender<pb::SessionEvent>,
        capability_domain_handles: &HashMap<String, CapabilityDomainActorHandle>,
        execution_id: &str,
    ) -> Result<pb::CancelExecutionResponse, Status> {
        cancel_execution(
            runtime,
            &mut self.state,
            events_tx,
            capability_domain_handles,
            execution_id,
        )
    }

    pub(super) async fn run_work(
        &mut self,
        runtime: &Runtime,
        events_tx: &broadcast::Sender<pb::SessionEvent>,
        capability_domain_handles: &HashMap<String, CapabilityDomainActorHandle>,
        work: SessionWork,
    ) {
        match work {
            SessionWork::ProcessTurns => {
                process_turns(
                    runtime,
                    &mut self.state,
                    events_tx,
                    capability_domain_handles,
                )
                .await;
            }
        }
    }

    fn follow_up_work(&self) -> Vec<SessionWork> {
        if self.state.turn_in_progress
            || self.state.trigger_queue.is_empty()
            || self.state.has_blocking_submissions()
        {
            Vec::new()
        } else {
            vec![SessionWork::ProcessTurns]
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeSet, HashMap};

    use tokio::sync::broadcast;

    use super::{SessionKernel, SessionSignal, SessionWork};
    use crate::capability_domain::{
        CapabilityDomainCommittedAction, build_default_capability_domain_registry,
    };
    use crate::runtime::Runtime;
    use crate::session::SessionState;
    use crate::session::state::{ExecutionSubmissionState, ExecutionSubmissionStatus};
    use crate::util::{default_agent_profile, default_user_profile};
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
    fn enqueue_trigger_requests_turn_work_when_barrier_is_open() {
        let runtime = Runtime::new(2, 10);
        let (events_tx, _) = broadcast::channel(16);
        let mut kernel = SessionKernel::new(test_state());
        let capability_domain_handles = HashMap::new();

        let outcome = kernel.apply_signal(
            &runtime,
            &events_tx,
            &capability_domain_handles,
            SessionSignal::EnqueueTrigger {
                trigger: pb::Trigger {
                    trigger_id: "trigger-1".to_string(),
                    created_at_unix_ms: 1,
                    kind: Some(pb::trigger::Kind::Heartbeat(pb::HeartbeatTrigger {})),
                },
            },
        );

        assert_eq!(
            outcome
                .enqueue_response
                .as_ref()
                .map(|response| response.queue_depth),
            Some(1)
        );
        assert!(matches!(
            outcome.work.as_slice(),
            [SessionWork::ProcessTurns]
        ));
    }

    #[test]
    fn enqueue_trigger_does_not_request_turn_work_while_foreground_submission_blocks() {
        let runtime = Runtime::new(2, 10);
        let (events_tx, _) = broadcast::channel(16);
        let mut state = test_state();
        state
            .foreground_submission_ids
            .insert("submission-1".to_string());
        state.execution_submissions.insert(
            "submission-1".to_string(),
            ExecutionSubmissionState {
                capability_domain_id: "shell".to_string(),
                executions: Vec::new(),
                status: ExecutionSubmissionStatus::RunningForeground,
                foreground_wait_deadline: None,
            },
        );
        let mut kernel = SessionKernel::new(state);
        let capability_domain_handles = HashMap::new();

        let outcome = kernel.apply_signal(
            &runtime,
            &events_tx,
            &capability_domain_handles,
            SessionSignal::EnqueueTrigger {
                trigger: pb::Trigger {
                    trigger_id: "trigger-1".to_string(),
                    created_at_unix_ms: 1,
                    kind: Some(pb::trigger::Kind::Heartbeat(pb::HeartbeatTrigger {})),
                },
            },
        );

        assert!(outcome.enqueue_response.is_some());
        assert!(outcome.work.is_empty());
    }

    #[test]
    fn capability_commit_requests_turn_work_only_when_barrier_is_open() {
        let runtime = Runtime::new(2, 10);
        let (events_tx, _) = broadcast::channel(16);
        let mut state = test_state();
        state.trigger_queue.push_back(pb::Trigger {
            trigger_id: "trigger-1".to_string(),
            created_at_unix_ms: 1,
            kind: Some(pb::trigger::Kind::Heartbeat(pb::HeartbeatTrigger {})),
        });
        let mut kernel = SessionKernel::new(state);
        let capability_domain_handles = HashMap::new();

        let outcome = kernel.apply_signal(
            &runtime,
            &events_tx,
            &capability_domain_handles,
            SessionSignal::CapabilityDomainActionCommitted {
                committed: CapabilityDomainCommittedAction {
                    submission_id: "missing".to_string(),
                    capability_domain_id: "shell".to_string(),
                    executions: Vec::new(),
                },
            },
        );

        assert!(outcome.enqueue_response.is_none());
        assert!(matches!(
            outcome.work.as_slice(),
            [SessionWork::ProcessTurns]
        ));
    }
}
