use std::collections::HashMap;

use tokio::sync::broadcast;

use crate::capability_domain::CapabilityDomainActorHandle;
use crate::runtime::Runtime;
use crate::session::state::SessionState;
use fathom_protocol::pb;

use super::super::profiles::apply_profile_refresh;
use super::super::publisher::{SessionRecord, publish_record};
use super::invocation::run_agent_invocation;
use super::types::{AgentTurnSummary, PreparedTurn};

pub(super) struct TurnCoordinator<'a> {
    runtime: &'a Runtime,
    state: &'a mut SessionState,
    events_tx: &'a broadcast::Sender<pb::SessionEvent>,
    capability_domain_handles: &'a HashMap<String, CapabilityDomainActorHandle>,
}

impl<'a> TurnCoordinator<'a> {
    pub(super) fn new(
        runtime: &'a Runtime,
        state: &'a mut SessionState,
        events_tx: &'a broadcast::Sender<pb::SessionEvent>,
        capability_domain_handles: &'a HashMap<String, CapabilityDomainActorHandle>,
    ) -> Self {
        Self {
            runtime,
            state,
            events_tx,
            capability_domain_handles,
        }
    }

    pub(super) async fn process(&mut self) {
        if self.is_blocked() {
            return;
        }

        self.state.turn_in_progress = true;
        while !self.state.trigger_queue.is_empty() && !self.state.has_blocking_submissions() {
            let turn_id = self.allocate_turn_id();
            let turn_triggers = self.drain_turn_triggers();

            publish_record(
                self.runtime,
                self.state,
                self.events_tx,
                SessionRecord::TurnStarted {
                    turn_id,
                    turn_triggers: turn_triggers.clone(),
                },
            );

            let mut prepared = PreparedTurn::new(turn_triggers);
            self.preprocess_triggers(&mut prepared).await;

            let agent_summary = if prepared.agent_triggers.is_empty() {
                None
            } else {
                let invocation_seq = self.state.allocate_agent_invocation_seq();
                Some(
                    run_agent_invocation(
                        self.runtime,
                        self.state,
                        self.events_tx,
                        self.capability_domain_handles,
                        turn_id,
                        invocation_seq,
                        &mut prepared,
                    )
                    .await,
                )
            };

            self.finalize_turn(turn_id, prepared, agent_summary);
        }
        self.state.turn_in_progress = false;
    }

    fn is_blocked(&self) -> bool {
        self.state.turn_in_progress
            || self.state.trigger_queue.is_empty()
            || self.state.has_blocking_submissions()
    }

    fn allocate_turn_id(&mut self) -> u64 {
        self.state.turn_seq += 1;
        self.state.turn_seq
    }

    fn drain_turn_triggers(&mut self) -> Vec<pb::Trigger> {
        let mut turn_triggers = Vec::with_capacity(self.state.trigger_queue.len());
        while let Some(trigger) = self.state.trigger_queue.pop_front() {
            turn_triggers.push(trigger);
        }
        turn_triggers
    }

    async fn preprocess_triggers(&mut self, prepared: &mut PreparedTurn) {
        for trigger in &prepared.turn_triggers {
            match trigger.kind.as_ref() {
                Some(pb::trigger::Kind::RefreshProfile(refresh)) => {
                    let refreshed_user_ids =
                        apply_profile_refresh(self.runtime, self.state, refresh).await;
                    publish_record(
                        self.runtime,
                        self.state,
                        self.events_tx,
                        SessionRecord::ProfileRefreshed {
                            scope: refresh.scope,
                            refreshed_user_ids,
                            agent_spec_version: self.state.agent_profile_copy.spec_version,
                        },
                    );
                    publish_record(
                        self.runtime,
                        self.state,
                        self.events_tx,
                        SessionRecord::SystemNotice {
                            level: pb::SystemNoticeLevel::Info,
                            code: "profile_refresh".to_string(),
                            message: "profile copies refreshed for this session".to_string(),
                        },
                    );
                }
                _ => prepared.agent_triggers.push(trigger.clone()),
            }
        }
    }

    fn finalize_turn(
        &mut self,
        turn_id: u64,
        prepared: PreparedTurn,
        agent_summary: Option<AgentTurnSummary>,
    ) {
        for trigger in &prepared.turn_triggers {
            publish_record(
                self.runtime,
                self.state,
                self.events_tx,
                SessionRecord::TriggerConsumed {
                    trigger: trigger.clone(),
                },
            );
        }

        for (index, output) in prepared.assistant_outputs.iter().enumerate() {
            publish_record(
                self.runtime,
                self.state,
                self.events_tx,
                SessionRecord::AssistantOutput {
                    content: output.clone(),
                    stream_id: prepared
                        .assistant_stream_ids
                        .get(index)
                        .cloned()
                        .unwrap_or_default(),
                },
            );
        }

        let is_quiescent = agent_summary.is_some_and(|summary| {
            summary.assistant_output_count > 0
                && summary.action_call_count == 0
                && !self.state.has_blocking_submissions()
                && self.state.trigger_queue.is_empty()
        });
        if is_quiescent {
            self.state.pending_payload_lookups.clear();
        }
        publish_record(
            self.runtime,
            self.state,
            self.events_tx,
            SessionRecord::TurnEnded {
                turn_id,
                trigger_count: prepared.turn_triggers.len(),
                action_call_count: agent_summary.map(|summary| summary.action_call_count),
                assistant_output_count: agent_summary.map(|summary| summary.assistant_output_count),
                is_quiescent,
            },
        );
    }
}
