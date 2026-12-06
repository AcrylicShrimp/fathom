use fathom_protocol::{
    ActorId, ConfigGeneration, ConfigGenerationStatus, ConfigPayload, SYSTEM_FRICTION_MEMORY_ID,
    SYSTEM_ROOM_ID,
};
use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};

use crate::error::AppError;
use crate::util::now_unix_ms;

use super::memory::auto_ingest_friction_tx;
use super::rooms::append_room_events_tx;

pub fn get_generation_tx(tx: &Transaction<'_>, gen_id: u64) -> Result<ConfigGeneration, AppError> {
    tx.query_row(
        "SELECT gen_id, parent_gen_id, author_actor_id, reason, status, boot_attempts, payload_json, created_at_ms
         FROM config_generations WHERE gen_id = ?1",
        params![gen_id as i64],
        row_to_generation,
    )
    .optional()?
    .ok_or_else(|| AppError::NotFound(format!("config generation `{gen_id}` not found")))?
}

pub fn load_latest_generation_tx(tx: &Transaction<'_>) -> Result<ConfigGeneration, AppError> {
    tx.query_row(
        "SELECT gen_id, parent_gen_id, author_actor_id, reason, status, boot_attempts, payload_json, created_at_ms
         FROM config_generations ORDER BY gen_id DESC LIMIT 1",
        [],
        row_to_generation,
    )
    .optional()?
    .ok_or_else(|| AppError::Internal("config_generations table is empty".to_string()))?
}

pub fn load_latest_known_good_tx(tx: &Transaction<'_>) -> Result<ConfigGeneration, AppError> {
    tx.query_row(
        "SELECT gen_id, parent_gen_id, author_actor_id, reason, status, boot_attempts, payload_json, created_at_ms
         FROM config_generations WHERE status = 'known_good' ORDER BY gen_id DESC LIMIT 1",
        [],
        row_to_generation,
    )
    .optional()?
    .ok_or_else(|| AppError::Internal("no known_good config generation exists".to_string()))?
}

pub fn list_generations(conn: &rusqlite::Connection) -> Result<Vec<ConfigGeneration>, AppError> {
    let mut stmt = conn.prepare(
        "SELECT gen_id, parent_gen_id, author_actor_id, reason, status, boot_attempts, payload_json, created_at_ms
         FROM config_generations ORDER BY gen_id DESC",
    )?;
    let rows = stmt.query_map([], row_to_generation)?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row??);
    }
    Ok(out)
}

pub fn get_generation(
    conn: &rusqlite::Connection,
    gen_id: u64,
) -> Result<ConfigGeneration, AppError> {
    conn.query_row(
        "SELECT gen_id, parent_gen_id, author_actor_id, reason, status, boot_attempts, payload_json, created_at_ms
         FROM config_generations WHERE gen_id = ?1",
        params![gen_id as i64],
        row_to_generation,
    )
    .optional()?
    .ok_or_else(|| AppError::NotFound(format!("config generation `{gen_id}` not found")))?
}

pub fn commit_generation(
    conn: &mut rusqlite::Connection,
    parent_gen_id: u64,
    author_actor_id: &ActorId,
    reason: &str,
    status: ConfigGenerationStatus,
    payload: &ConfigPayload,
) -> Result<ConfigGeneration, AppError> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let latest = load_latest_generation_tx(&tx)?;
    if latest.gen_id != parent_gen_id {
        return Err(AppError::generation_conflict(
            format!(
                "parent_gen_id {parent_gen_id} does not match current generation {}",
                latest.gen_id
            ),
            latest.gen_id,
        ));
    }

    let created =
        insert_generation_tx(&tx, parent_gen_id, author_actor_id, reason, status, payload)?;
    tx.commit()?;
    Ok(created)
}

pub fn promote_generation_known_good(
    conn: &mut rusqlite::Connection,
    gen_id: u64,
) -> Result<ConfigGeneration, AppError> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    tx.execute(
        "UPDATE config_generations SET status = 'known_good' WHERE gen_id = ?1 AND status = 'pending_verify'",
        params![gen_id as i64],
    )?;
    let generation = get_generation_tx(&tx, gen_id)?;
    tx.commit()?;
    Ok(generation)
}

pub fn rollback_to_generation(
    conn: &mut rusqlite::Connection,
    parent_gen_id: u64,
    target_gen_id: u64,
    author_actor_id: &ActorId,
    reason: &str,
) -> Result<ConfigGeneration, AppError> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let latest = load_latest_generation_tx(&tx)?;
    if latest.gen_id != parent_gen_id {
        return Err(AppError::generation_conflict(
            format!(
                "parent_gen_id {parent_gen_id} does not match current generation {}",
                latest.gen_id
            ),
            latest.gen_id,
        ));
    }

    let target = get_generation_tx(&tx, target_gen_id)?;
    let effective_reason = if reason.trim().is_empty() {
        format!("manual rollback to generation {target_gen_id}")
    } else {
        reason.trim().to_string()
    };
    let status = if latest.payload.boot != target.payload.boot {
        ConfigGenerationStatus::PendingVerify
    } else {
        ConfigGenerationStatus::KnownGood
    };
    let created = insert_generation_tx(
        &tx,
        parent_gen_id,
        author_actor_id,
        &effective_reason,
        status,
        &target.payload,
    )?;

    let rollback_event = fathom_protocol::RoomEventKind::ConfigRollback {
        rolled_back_gen_id: parent_gen_id,
        restored_gen_id: target_gen_id,
        reason: effective_reason.clone(),
        diff_summary: format!("manual rollback from gen {parent_gen_id} to gen {target_gen_id}"),
    };
    let _ = append_room_events_tx(
        &tx,
        &SYSTEM_ROOM_ID.into(),
        author_actor_id,
        vec![rollback_event],
    )?;
    auto_ingest_friction_tx(
        &tx,
        &SYSTEM_FRICTION_MEMORY_ID.into(),
        author_actor_id,
        Some(&SYSTEM_ROOM_ID.into()),
        &format!("config_rollback: {effective_reason}"),
        serde_json::json!({
            "kind": "manual_rollback",
            "rolled_back_gen_id": parent_gen_id,
            "restored_gen_id": target_gen_id,
        }),
    )?;

    tx.commit()?;
    Ok(created)
}

pub(super) fn insert_generation_tx(
    tx: &Transaction<'_>,
    parent_gen_id: u64,
    author_actor_id: &ActorId,
    reason: &str,
    status: ConfigGenerationStatus,
    payload: &ConfigPayload,
) -> Result<ConfigGeneration, AppError> {
    let payload_json = serde_json::to_string(payload)?;
    let created_at_ms = now_unix_ms();
    tx.execute(
        "INSERT INTO config_generations
            (parent_gen_id, author_actor_id, reason, status, boot_attempts, payload_json, created_at_ms)
         VALUES (?1, ?2, ?3, ?4, 0, ?5, ?6)",
        params![
            parent_gen_id as i64,
            author_actor_id.as_str(),
            reason,
            status.as_str(),
            payload_json,
            created_at_ms
        ],
    )?;
    let gen_id = tx.last_insert_rowid() as u64;
    Ok(ConfigGeneration {
        gen_id,
        parent_gen_id,
        author_actor_id: author_actor_id.clone(),
        reason: reason.to_string(),
        status,
        boot_attempts: 0,
        payload: payload.clone(),
        created_at_unix_ms: created_at_ms,
    })
}

fn row_to_generation(
    row: &rusqlite::Row<'_>,
) -> rusqlite::Result<Result<ConfigGeneration, AppError>> {
    let gen_id: i64 = row.get(0)?;
    let parent_gen_id: i64 = row.get(1)?;
    let author_actor_id: String = row.get(2)?;
    let reason: String = row.get(3)?;
    let status_raw: String = row.get(4)?;
    let boot_attempts: u32 = row.get(5)?;
    let payload_json: String = row.get(6)?;
    let created_at_unix_ms: i64 = row.get(7)?;

    Ok((|| {
        let status = ConfigGenerationStatus::parse(&status_raw).ok_or_else(|| {
            AppError::Internal(format!("invalid config generation status `{status_raw}`"))
        })?;
        let payload: ConfigPayload = serde_json::from_str(&payload_json)?;
        Ok(ConfigGeneration {
            gen_id: gen_id as u64,
            parent_gen_id: parent_gen_id as u64,
            author_actor_id: ActorId::new(author_actor_id),
            reason,
            status,
            boot_attempts,
            payload,
            created_at_unix_ms,
        })
    })())
}
