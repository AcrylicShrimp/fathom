use std::collections::BTreeMap;

use fathom_protocol::{
    ActorId, ConfigGeneration, ConfigGenerationStatus, MemoryId, MemoryReaders, RoomEvent,
    RoomEventKind, RoomVisibilityRule, SYSTEM_FRICTION_MEMORY_ID, SYSTEM_ROOM_ID,
};
use rusqlite::{Connection, Transaction, TransactionBehavior, params};

use crate::config::{DEFAULT_ADMIN_ACTOR_ID, default_genesis_payload};
use crate::error::AppError;
use crate::util::now_unix_ms;

use super::config::{insert_generation_tx, load_latest_generation_tx, load_latest_known_good_tx};
use super::memory::{auto_ingest_friction_tx, ensure_memory_store_tx, list_memory_revs_tx};
use super::rooms::{append_room_events_tx, backfill_room_events_fts_tx};
use super::tokens::issue_token_tx;

pub struct BootstrapOutcome {
    pub active_generation: ConfigGeneration,
    pub bootstrap_admin_token: Option<String>,
    pub memory_revs: BTreeMap<MemoryId, u64>,
    pub rolled_back_event: Option<RoomEvent>,
}

pub fn bootstrap_and_prepare_boot(
    conn: &mut Connection,
    listen_addr: &str,
) -> Result<BootstrapOutcome, AppError> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let now = now_unix_ms();

    ensure_system_room_tx(&tx, now)?;
    ensure_memory_store_tx(
        &tx,
        &fathom_protocol::MemoryStore {
            id: MemoryId::new(SYSTEM_FRICTION_MEMORY_ID),
            name: "System Friction".to_string(),
            purpose:
                "Auto-ingested execution failures, cancellations, turn failures, and config rollbacks."
                    .to_string(),
            readers: MemoryReaders::AllManagedAgents,
            room_condition: RoomVisibilityRule::Always,
            max_entries: 64,
            max_bytes: 32_768,
            created_at_unix_ms: now,
        },
    )?;

    let gen_count: i64 = tx.query_row("SELECT COUNT(*) FROM config_generations", [], |row| {
        row.get(0)
    })?;
    if gen_count == 0 {
        let genesis = default_genesis_payload(listen_addr);
        let _ = insert_generation_tx(
            &tx,
            0,
            &ActorId::new("system"),
            "genesis",
            ConfigGenerationStatus::KnownGood,
            &genesis,
        )?;
    }

    let token_count: i64 =
        tx.query_row("SELECT COUNT(*) FROM actor_tokens", [], |row| row.get(0))?;
    let bootstrap_admin_token = if token_count == 0 {
        let issued = issue_token_tx(
            &tx,
            &ActorId::new(DEFAULT_ADMIN_ACTOR_ID),
            "bootstrap-admin",
        )?;
        Some(issued.token)
    } else {
        None
    };

    let (active_generation, rolled_back_event) = prepare_boot_generation_tx(&tx)?;
    let _ = backfill_room_events_fts_tx(&tx)?;
    let memory_revs = list_memory_revs_tx(&tx)?;
    tx.commit()?;

    Ok(BootstrapOutcome {
        active_generation,
        bootstrap_admin_token,
        memory_revs,
        rolled_back_event,
    })
}

fn ensure_system_room_tx(tx: &Transaction<'_>, now: i64) -> Result<(), AppError> {
    tx.execute(
        "INSERT OR IGNORE INTO rooms (id, title, created_at_ms, last_seq)
         VALUES (?1, ?2, ?3, 0)",
        params![SYSTEM_ROOM_ID, "System", now],
    )?;
    Ok(())
}

fn prepare_boot_generation_tx(
    tx: &Transaction<'_>,
) -> Result<(ConfigGeneration, Option<RoomEvent>), AppError> {
    let mut latest = load_latest_generation_tx(tx)?;
    if latest.status != ConfigGenerationStatus::PendingVerify {
        return Ok((latest, None));
    }

    let next_attempts = latest.boot_attempts.saturating_add(1);
    tx.execute(
        "UPDATE config_generations SET boot_attempts = ?1 WHERE gen_id = ?2",
        params![next_attempts, latest.gen_id as i64],
    )?;
    latest.boot_attempts = next_attempts;

    let known_good = load_latest_known_good_tx(tx)?;
    let max_attempts = known_good.payload.global.max_boot_attempts.max(1);
    if next_attempts <= max_attempts {
        return Ok((latest, None));
    }

    tx.execute(
        "UPDATE config_generations SET status = 'rolled_back' WHERE gen_id = ?1",
        params![latest.gen_id as i64],
    )?;

    let rollback_reason = format!(
        "automatic boot rollback from generation {} to {} after {} failed boot attempts (limit {})",
        latest.gen_id, known_good.gen_id, next_attempts, max_attempts
    );
    let restored = insert_generation_tx(
        tx,
        latest.gen_id,
        &ActorId::new("system"),
        &rollback_reason,
        ConfigGenerationStatus::KnownGood,
        &known_good.payload,
    )?;

    let diff_summary = format!(
        "boot.listen_addr reverted from `{}` to `{}`",
        latest.payload.boot.listen_addr, known_good.payload.boot.listen_addr
    );
    let mut events = append_room_events_tx(
        tx,
        &SYSTEM_ROOM_ID.into(),
        &ActorId::new("system"),
        vec![RoomEventKind::ConfigRollback {
            rolled_back_gen_id: latest.gen_id,
            restored_gen_id: known_good.gen_id,
            reason: rollback_reason.clone(),
            diff_summary: diff_summary.clone(),
        }],
    )?;
    auto_ingest_friction_tx(
        tx,
        &SYSTEM_FRICTION_MEMORY_ID.into(),
        &ActorId::new("system"),
        Some(&SYSTEM_ROOM_ID.into()),
        &format!("boot_config_rollback: {rollback_reason}; {diff_summary}"),
        serde_json::json!({
            "kind": "boot_rollback",
            "rolled_back_gen_id": latest.gen_id,
            "restored_gen_id": known_good.gen_id,
            "active_gen_id": restored.gen_id,
            "boot_attempts": next_attempts,
        }),
    )?;

    Ok((restored, events.pop()))
}
