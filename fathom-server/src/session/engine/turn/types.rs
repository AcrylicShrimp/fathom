use crate::agent::ActionInvocation;
use fathom_protocol::pb;

#[derive(Debug, Clone, Copy)]
pub(super) struct AgentTurnSummary {
    pub(super) action_call_count: usize,
    pub(super) assistant_output_count: usize,
}

#[derive(Debug)]
pub(super) struct PreparedTurn {
    pub(super) turn_triggers: Vec<pb::Trigger>,
    pub(super) agent_triggers: Vec<pb::Trigger>,
    pub(super) assistant_outputs: Vec<String>,
    pub(super) assistant_stream_ids: Vec<String>,
}

impl PreparedTurn {
    pub(super) fn new(turn_triggers: Vec<pb::Trigger>) -> Self {
        Self {
            turn_triggers,
            agent_triggers: Vec::new(),
            assistant_outputs: Vec::new(),
            assistant_stream_ids: Vec::new(),
        }
    }
}

#[derive(Debug)]
pub(super) struct CommittedAssistantOutput {
    pub(super) stream_id: String,
    pub(super) content: String,
}

#[derive(Debug)]
pub(super) struct TurnArtifact {
    pub(super) action_call_count: usize,
    pub(super) action_invocations: Vec<ActionInvocation>,
    pub(super) assistant_outputs: Vec<CommittedAssistantOutput>,
    pub(super) diagnostics: Vec<String>,
    pub(super) stream_notes: Vec<serde_json::Value>,
    pub(super) failed: bool,
    pub(super) failure_code: String,
    pub(super) failure_message: String,
}
