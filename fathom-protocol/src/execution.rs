use serde::{Deserialize, Serialize};

use crate::{ActorId, ExecutionId, ExecutionStatus, RoomId};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Execution {
    pub id: ExecutionId,
    pub room_id: RoomId,
    pub agent_id: ActorId,
    pub initiated_by_actor_id: ActorId,
    pub action_id: String,
    pub input_json: String,
    pub status: ExecutionStatus,
    pub result_message: String,
    pub result_payload: Option<String>,
    pub created_at_unix_ms: i64,
    pub updated_at_unix_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecutionPayloadSlice {
    pub execution_id: ExecutionId,
    pub total_bytes: usize,
    pub offset: usize,
    pub limit: usize,
    pub content: String,
    pub next_offset: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CancelExecutionResponse {
    pub canceled: bool,
    pub execution: Execution,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListExecutionsResponse {
    pub executions: Vec<Execution>,
}
