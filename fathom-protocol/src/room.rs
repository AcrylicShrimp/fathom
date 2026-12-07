use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::{
    ActorId, AttachedWorkspace, EventId, ExecutionId, MessageId, RoomId, ScheduleId, WorkspaceId,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecutionMode {
    Await,
    Detach,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecutionStatus {
    Pending,
    Running,
    Succeeded,
    Failed,
    Canceled,
}

impl ExecutionStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Running => "running",
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
            Self::Canceled => "canceled",
        }
    }

    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Succeeded | Self::Failed | Self::Canceled)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompactionTrigger {
    HardBudget,
    SoftIdle,
    Overflow,
    Manual,
    SelfRequested,
}

impl CompactionTrigger {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::HardBudget => "hard_budget",
            Self::SoftIdle => "soft_idle",
            Self::Overflow => "overflow",
            Self::Manual => "manual",
            Self::SelfRequested => "self_requested",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "hard_budget" => Some(Self::HardBudget),
            "soft_idle" => Some(Self::SoftIdle),
            "overflow" => Some(Self::Overflow),
            "manual" => Some(Self::Manual),
            "self_requested" => Some(Self::SelfRequested),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Room {
    pub id: RoomId,
    pub title: String,
    pub created_at_unix_ms: i64,
    pub participants: BTreeSet<ActorId>,
    pub workspaces: BTreeMap<String, AttachedWorkspace>,
    #[serde(default)]
    pub max_concurrent_turns: Option<u32>,
    pub last_seq: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoomEvent {
    pub room_id: RoomId,
    pub seq: u64,
    pub event_id: EventId,
    pub actor_id: ActorId,
    pub created_at_unix_ms: i64,
    pub kind: RoomEventKind,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum RoomEventKind {
    ParticipantAdded {
        target_actor_id: ActorId,
    },
    ParticipantRemoved {
        target_actor_id: ActorId,
    },
    WorkspaceAttached {
        workspace_id: WorkspaceId,
        alias: String,
    },
    WorkspaceDetached {
        workspace_id: WorkspaceId,
        alias: String,
    },
    RoomMetadataUpdated {
        title: String,
        #[serde(default)]
        max_concurrent_turns: Option<u32>,
    },
    MessagePosted {
        message_id: MessageId,
        content: String,
        in_reply_to: Option<MessageId>,
    },
    ExecutionStarted {
        execution_id: ExecutionId,
        agent_id: ActorId,
        action_id: String,
        mode: ExecutionMode,
    },
    ExecutionUpdated {
        execution_id: ExecutionId,
        status: ExecutionStatus,
        summary: String,
    },
    ExecutionFinished {
        execution_id: ExecutionId,
        status: ExecutionStatus,
        summary: String,
    },
    ExecutionCanceled {
        execution_id: ExecutionId,
        canceled_by: ActorId,
    },
    ScheduleCreated {
        schedule_id: ScheduleId,
    },
    ScheduleUpdated {
        schedule_id: ScheduleId,
    },
    ScheduleDeleted {
        schedule_id: ScheduleId,
    },
    ConfigRollback {
        rolled_back_gen_id: u64,
        restored_gen_id: u64,
        reason: String,
        diff_summary: String,
    },
    AgentCompacted {
        agent_id: ActorId,
        compacted_through_seq: u64,
        dropped_entries: u64,
        summary_chars: u64,
        trigger: CompactionTrigger,
        fallback_drop: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct CompactRoomRequest {
    #[serde(default)]
    pub actor_ids: Vec<ActorId>,
    #[serde(default)]
    pub focus: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompactRoomResponse {
    pub room_id: RoomId,
    pub targeted_actors: Vec<ActorId>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateRoomRequest {
    pub id: Option<RoomId>,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub max_concurrent_turns: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppendRoomEventsRequest {
    pub events: Vec<RoomEventKind>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppendRoomEventsResponse {
    pub events: Vec<RoomEvent>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListRoomsResponse {
    pub rooms: Vec<Room>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListRoomEventsResponse {
    pub events: Vec<RoomEvent>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoomMessageSearchHit {
    pub room_id: RoomId,
    pub seq: u64,
    pub actor_id: ActorId,
    pub created_at_unix_ms: i64,
    pub content: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchRoomEventsResponse {
    pub hits: Vec<RoomMessageSearchHit>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentActivityPhase {
    Thinking,
    RunningTools,
    Compacting,
    Idle,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentActivity {
    pub room_id: RoomId,
    pub actor_id: ActorId,
    pub phase: AgentActivityPhase,
    #[serde(default)]
    pub detail: Option<String>,
    pub started_at_unix_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "frame", rename_all = "snake_case")]
pub enum RoomStreamFrame {
    Event { event: RoomEvent },
    Activity { activity: AgentActivity },
    Lagged { skipped: u64 },
}
