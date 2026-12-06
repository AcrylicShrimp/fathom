use fathom_protocol::{ActorId, CompactionTrigger, RoomEvent, RoomEventKind, RoomId};
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};

use crate::error::AppError;

use super::rooms::append_room_events_tx;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromptCheckpoint {
    pub room_id: RoomId,
    pub actor_id: ActorId,
    pub compacted_through_seq: u64,
    pub summary_text: String,
    pub dropped_entries: u64,
    pub trigger: CompactionTrigger,
    pub fallback_drop: bool,
    pub updated_at_unix_ms: i64,
}

pub fn get_checkpoint(
    conn: &Connection,
    room_id: &RoomId,
    actor_id: &ActorId,
) -> Result<Option<PromptCheckpoint>, AppError> {
    conn.query_row(
        "SELECT room_id, actor_id, compacted_through_seq, summary_text, dropped_entries, trigger_kind, fallback_drop, updated_at_ms
         FROM prompt_checkpoints
         WHERE room_id = ?1 AND actor_id = ?2",
        params![room_id.as_str(), actor_id.as_str()],
        |row| {
            let room_id = RoomId::new(row.get::<_, String>(0)?);
            let actor_id = ActorId::new(row.get::<_, String>(1)?);
            let compacted_through_seq = row.get::<_, i64>(2)? as u64;
            let summary_text: String = row.get(3)?;
            let dropped_entries = row.get::<_, i64>(4)? as u64;
            let trigger_raw: String = row.get(5)?;
            let trigger = CompactionTrigger::parse(&trigger_raw).ok_or_else(|| {
                rusqlite::Error::FromSqlConversionFailure(
                    5,
                    rusqlite::types::Type::Text,
                    format!("invalid trigger_kind `{trigger_raw}`").into(),
                )
            })?;
            let fallback_drop = row.get::<_, i64>(6)? != 0;
            let updated_at_unix_ms = row.get::<_, i64>(7)?;
            Ok(PromptCheckpoint {
                room_id,
                actor_id,
                compacted_through_seq,
                summary_text,
                dropped_entries,
                trigger,
                fallback_drop,
                updated_at_unix_ms,
            })
        },
    )
    .optional()
    .map_err(Into::into)
}

pub fn upsert_checkpoint_tx(
    tx: &Transaction<'_>,
    checkpoint: &PromptCheckpoint,
) -> Result<(), AppError> {
    tx.execute(
        "INSERT INTO prompt_checkpoints
            (room_id, actor_id, compacted_through_seq, summary_text, dropped_entries, trigger_kind, fallback_drop, updated_at_ms)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
         ON CONFLICT(room_id, actor_id) DO UPDATE SET
            compacted_through_seq = excluded.compacted_through_seq,
            summary_text = excluded.summary_text,
            dropped_entries = excluded.dropped_entries,
            trigger_kind = excluded.trigger_kind,
            fallback_drop = excluded.fallback_drop,
            updated_at_ms = excluded.updated_at_ms",
        params![
            checkpoint.room_id.as_str(),
            checkpoint.actor_id.as_str(),
            checkpoint.compacted_through_seq as i64,
            checkpoint.summary_text,
            checkpoint.dropped_entries as i64,
            checkpoint.trigger.as_str(),
            i64::from(checkpoint.fallback_drop),
            checkpoint.updated_at_unix_ms,
        ],
    )?;
    Ok(())
}

pub fn record_compaction_and_emit_event(
    conn: &mut Connection,
    checkpoint: &PromptCheckpoint,
) -> Result<RoomEvent, AppError> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    upsert_checkpoint_tx(&tx, checkpoint)?;
    let mut events = append_room_events_tx(
        &tx,
        &checkpoint.room_id,
        &checkpoint.actor_id,
        vec![RoomEventKind::AgentCompacted {
            agent_id: checkpoint.actor_id.clone(),
            compacted_through_seq: checkpoint.compacted_through_seq,
            dropped_entries: checkpoint.dropped_entries,
            summary_chars: checkpoint.summary_text.chars().count() as u64,
            trigger: checkpoint.trigger,
            fallback_drop: checkpoint.fallback_drop,
        }],
    )?;
    let event = events
        .pop()
        .ok_or_else(|| AppError::Internal("AgentCompacted event missing".to_string()))?;
    tx.commit()?;
    Ok(event)
}
