use std::time::{SystemTime, UNIX_EPOCH};

use chrono::{DateTime, Local, TimeZone, Utc};
use fathom_protocol::{MessageId, RoomEvent, RoomEventKind};

pub(crate) fn now_unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(i64::MAX as u128) as i64
}

pub(crate) fn new_message_id() -> MessageId {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    MessageId::new(format!("msg_{nanos}"))
}

pub(crate) fn format_hhmm(unix_ms: i64) -> String {
    match Local.timestamp_millis_opt(unix_ms).single() {
        Some(dt) => dt.format("%H:%M").to_string(),
        None => Utc
            .timestamp_millis_opt(unix_ms)
            .single()
            .map_or_else(|| "--:--".to_string(), |dt| dt.format("%H:%M").to_string()),
    }
}

pub(crate) fn format_hhmmss(unix_ms: i64) -> String {
    match DateTime::from_timestamp_millis(unix_ms) {
        Some(utc) => utc.with_timezone(&Local).format("%H:%M:%S").to_string(),
        None => "--:--:--".to_string(),
    }
}

pub(crate) fn format_event_line(event: &RoomEvent) -> String {
    let ts = format_hhmmss(event.created_at_unix_ms);
    let summary = match &event.kind {
        RoomEventKind::ParticipantAdded { target_actor_id } => {
            format!("participant_added target={target_actor_id}")
        }
        RoomEventKind::ParticipantRemoved { target_actor_id } => {
            format!("participant_removed target={target_actor_id}")
        }
        RoomEventKind::WorkspaceAttached {
            workspace_id,
            alias,
        } => format!("workspace_attached alias={alias} workspace_id={workspace_id}"),
        RoomEventKind::WorkspaceDetached {
            workspace_id,
            alias,
        } => format!("workspace_detached alias={alias} workspace_id={workspace_id}"),
        RoomEventKind::RoomMetadataUpdated {
            title,
            max_concurrent_turns,
        } => {
            let turns_label =
                max_concurrent_turns.map_or_else(|| "unlimited".to_string(), |n| n.to_string());
            format!("room_updated title={title:?} max_concurrent_turns={turns_label}")
        }
        RoomEventKind::MessagePosted {
            message_id,
            content,
            ..
        } => format!("message id={message_id} content={content}"),
        RoomEventKind::ExecutionStarted {
            execution_id,
            agent_id,
            action_id,
            ..
        } => format!("execution_started id={execution_id} agent={agent_id} action={action_id}"),
        RoomEventKind::ExecutionUpdated {
            execution_id,
            status,
            summary,
        } => format!(
            "execution_updated id={execution_id} status={} summary={summary}",
            status.as_str()
        ),
        RoomEventKind::ExecutionFinished {
            execution_id,
            status,
            summary,
        } => format!(
            "execution_finished id={execution_id} status={} summary={summary}",
            status.as_str()
        ),
        RoomEventKind::ExecutionCanceled {
            execution_id,
            canceled_by,
        } => format!("execution_canceled id={execution_id} by={canceled_by}"),
        RoomEventKind::ScheduleCreated { schedule_id } => {
            format!("schedule_created id={schedule_id}")
        }
        RoomEventKind::ScheduleUpdated { schedule_id } => {
            format!("schedule_updated id={schedule_id}")
        }
        RoomEventKind::ScheduleDeleted { schedule_id } => {
            format!("schedule_deleted id={schedule_id}")
        }
        RoomEventKind::ConfigRollback {
            rolled_back_gen_id,
            restored_gen_id,
            reason,
            ..
        } => format!(
            "config_rollback from_gen={rolled_back_gen_id} to_gen={restored_gen_id} reason={reason}"
        ),
        RoomEventKind::AgentCompacted {
            agent_id,
            compacted_through_seq,
            dropped_entries,
            summary_chars,
            trigger,
            fallback_drop,
        } => {
            let mode = if *fallback_drop {
                "fallback_drop"
            } else {
                "summary"
            };
            format!(
                "agent_compacted agent={agent_id} through_seq={compacted_through_seq} dropped={dropped_entries} summary_chars={summary_chars} trigger={} mode={mode}",
                trigger.as_str()
            )
        }
    };

    format!(
        "#{seq} {ts} [{actor}] {summary}",
        seq = event.seq,
        actor = event.actor_id
    )
}
