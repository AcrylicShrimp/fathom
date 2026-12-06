use serde::{Deserialize, Serialize};

use crate::{ActorId, RoomId, ScheduleId};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScheduleSpecKind {
    At,
    After,
    Interval,
    Cron,
}

impl ScheduleSpecKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::At => "at",
            Self::After => "after",
            Self::Interval => "interval",
            Self::Cron => "cron",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "at" => Some(Self::At),
            "after" => Some(Self::After),
            "interval" => Some(Self::Interval),
            "cron" => Some(Self::Cron),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScheduleRunOutcome {
    Responded,
    Passed,
    Failed,
    Skipped,
}

impl ScheduleRunOutcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Responded => "responded",
            Self::Passed => "passed",
            Self::Failed => "failed",
            Self::Skipped => "skipped",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "responded" => Some(Self::Responded),
            "passed" => Some(Self::Passed),
            "failed" => Some(Self::Failed),
            "skipped" => Some(Self::Skipped),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Schedule {
    pub id: ScheduleId,
    pub room_id: RoomId,
    pub target_actor_id: ActorId,
    pub created_by: ActorId,
    pub spec_kind: ScheduleSpecKind,
    pub spec_expr: String,
    pub timezone: String,
    pub instruction: String,
    pub enabled: bool,
    pub next_run_ms: Option<i64>,
    pub last_run_ms: Option<i64>,
    pub created_at_unix_ms: i64,
    pub updated_at_unix_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScheduleRun {
    pub run_id: String,
    pub schedule_id: ScheduleId,
    pub fired_at_ms: i64,
    pub outcome: ScheduleRunOutcome,
    pub detail: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateScheduleRequest {
    pub id: Option<ScheduleId>,
    pub room_id: RoomId,
    pub target_actor_id: ActorId,
    pub spec_kind: ScheduleSpecKind,
    pub spec_expr: String,
    #[serde(default = "default_timezone")]
    pub timezone: String,
    pub instruction: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateScheduleRequest {
    pub spec_kind: Option<ScheduleSpecKind>,
    pub spec_expr: Option<String>,
    pub timezone: Option<String>,
    pub instruction: Option<String>,
    pub enabled: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListSchedulesResponse {
    pub schedules: Vec<Schedule>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListScheduleRunsResponse {
    pub runs: Vec<ScheduleRun>,
}

fn default_timezone() -> String {
    "UTC".to_string()
}

fn default_true() -> bool {
    true
}
