use std::collections::{BTreeMap, BTreeSet};

use fathom_protocol::{
    ActorId, CreateMemoryStoreRequest, MemoryArchiveHit, MemoryCuratedEntry, MemoryId,
    MemoryInboxItem, MemoryReaders, MemoryStore, Room, RoomId, RoomVisibilityRule,
    SYSTEM_FRICTION_MEMORY_ID, UpdateMemoryStoreRequest,
};
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use serde_json::Value;

use super::sanitize_fts_query;
use crate::config::ConfigSnapshot;
use crate::error::AppError;
use crate::util::{new_id, now_unix_ms};

pub(super) fn ensure_memory_store_tx(
    tx: &Transaction<'_>,
    store: &MemoryStore,
) -> Result<(), AppError> {
    let readers_json = serde_json::to_string(&store.readers)?;
    let condition_json = serde_json::to_string(&store.room_condition)?;
    tx.execute(
        "INSERT OR IGNORE INTO memory_stores
            (id, name, purpose, readers_json, room_condition_json, max_entries, max_bytes, revision, created_at_ms)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 1, ?8)",
        params![
            store.id.as_str(),
            store.name,
            store.purpose,
            readers_json,
            condition_json,
            store.max_entries as i64,
            store.max_bytes as i64,
            store.created_at_unix_ms
        ],
    )?;
    Ok(())
}

pub fn create_memory_store(
    conn: &mut Connection,
    req: CreateMemoryStoreRequest,
) -> Result<(MemoryStore, BTreeMap<MemoryId, u64>), AppError> {
    if req.id.as_str().trim().is_empty() || req.name.trim().is_empty() {
        return Err(AppError::BadRequest(
            "memory store id and name must not be empty".to_string(),
        ));
    }
    if req.max_entries == 0 || req.max_bytes == 0 {
        return Err(AppError::BadRequest(
            "memory store max_entries and max_bytes must be > 0".to_string(),
        ));
    }
    validate_store_rules(&req.readers, &req.room_condition)?;
    let now = now_unix_ms();
    let readers_json = serde_json::to_string(&req.readers)?;
    let condition_json = serde_json::to_string(&req.room_condition)?;

    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let result = tx.execute(
        "INSERT INTO memory_stores
            (id, name, purpose, readers_json, room_condition_json, max_entries, max_bytes, revision, created_at_ms)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 1, ?8)",
        params![
            req.id.as_str(),
            req.name.trim(),
            req.purpose,
            readers_json,
            condition_json,
            req.max_entries as i64,
            req.max_bytes as i64,
            now
        ],
    );
    match result {
        Ok(_) => {}
        Err(rusqlite::Error::SqliteFailure(inner, _))
            if inner.code == rusqlite::ErrorCode::ConstraintViolation =>
        {
            return Err(AppError::conflict(format!(
                "memory store `{}` already exists",
                req.id
            )));
        }
        Err(err) => return Err(err.into()),
    }

    let revs = list_memory_revs_tx(&tx)?;
    tx.commit()?;
    Ok((
        MemoryStore {
            id: req.id,
            name: req.name.trim().to_string(),
            purpose: req.purpose,
            readers: req.readers,
            room_condition: req.room_condition,
            max_entries: req.max_entries,
            max_bytes: req.max_bytes,
            created_at_unix_ms: now,
        },
        revs,
    ))
}

pub fn list_memory_stores(conn: &Connection) -> Result<Vec<MemoryStore>, AppError> {
    let mut stmt = conn.prepare(
        "SELECT id, name, purpose, readers_json, room_condition_json, max_entries, max_bytes, created_at_ms
         FROM memory_stores ORDER BY id ASC",
    )?;
    let rows = stmt.query_map([], row_to_store)?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row??);
    }
    Ok(out)
}

pub fn get_memory_store(conn: &Connection, memory_id: &MemoryId) -> Result<MemoryStore, AppError> {
    conn.query_row(
        "SELECT id, name, purpose, readers_json, room_condition_json, max_entries, max_bytes, created_at_ms
         FROM memory_stores WHERE id = ?1",
        params![memory_id.as_str()],
        row_to_store,
    )
    .optional()?
    .ok_or_else(|| AppError::NotFound(format!("memory store `{memory_id}` not found")))?
}

pub fn update_memory_store(
    conn: &mut Connection,
    memory_id: &MemoryId,
    req: UpdateMemoryStoreRequest,
) -> Result<(MemoryStore, BTreeMap<MemoryId, u64>), AppError> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let existing = tx
        .query_row(
            "SELECT id, name, purpose, readers_json, room_condition_json, max_entries, max_bytes, created_at_ms
             FROM memory_stores WHERE id = ?1",
            params![memory_id.as_str()],
            row_to_store,
        )
        .optional()?
        .ok_or_else(|| AppError::NotFound(format!("memory store `{memory_id}` not found")))??;

    let name = match req.name {
        Some(raw) => {
            let trimmed = raw.trim().to_string();
            if trimmed.is_empty() {
                return Err(AppError::BadRequest(
                    "memory store name must not be empty".to_string(),
                ));
            }
            trimmed
        }
        None => existing.name,
    };
    let purpose = req.purpose.unwrap_or(existing.purpose);
    let readers = req.readers.unwrap_or(existing.readers);
    let room_condition = req.room_condition.unwrap_or(existing.room_condition);
    let max_entries = req.max_entries.unwrap_or(existing.max_entries);
    let max_bytes = req.max_bytes.unwrap_or(existing.max_bytes);

    if max_entries == 0 || max_bytes == 0 {
        return Err(AppError::BadRequest(
            "memory store max_entries and max_bytes must be > 0".to_string(),
        ));
    }
    validate_store_rules(&readers, &room_condition)?;

    let (cur_entries, cur_bytes) = {
        let mut stmt =
            tx.prepare("SELECT entry_key, content FROM memory_curated WHERE memory_id = ?1")?;
        let rows = stmt.query_map(params![memory_id.as_str()], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        let mut count = 0usize;
        let mut bytes = 0usize;
        for row in rows {
            let (entry_key, content) = row?;
            count += 1;
            bytes += entry_key.len() + content.len();
        }
        (count, bytes)
    };
    if cur_entries > max_entries {
        return Err(AppError::BadRequest(format!(
            "memory store `{memory_id}` currently has {cur_entries} curated entries exceeding new max_entries ({max_entries})"
        )));
    }
    if cur_bytes > max_bytes {
        return Err(AppError::BadRequest(format!(
            "memory store `{memory_id}` currently uses {cur_bytes} curated bytes exceeding new max_bytes ({max_bytes})"
        )));
    }

    let readers_json = serde_json::to_string(&readers)?;
    let condition_json = serde_json::to_string(&room_condition)?;
    tx.execute(
        "UPDATE memory_stores
         SET name = ?1, purpose = ?2, readers_json = ?3, room_condition_json = ?4,
             max_entries = ?5, max_bytes = ?6, revision = revision + 1
         WHERE id = ?7",
        params![
            name,
            purpose,
            readers_json,
            condition_json,
            max_entries as i64,
            max_bytes as i64,
            memory_id.as_str()
        ],
    )?;

    let revs = list_memory_revs_tx(&tx)?;
    tx.commit()?;
    Ok((
        MemoryStore {
            id: existing.id,
            name,
            purpose,
            readers,
            room_condition,
            max_entries,
            max_bytes,
            created_at_unix_ms: existing.created_at_unix_ms,
        },
        revs,
    ))
}

pub fn delete_memory_store(
    conn: &mut Connection,
    memory_id: &MemoryId,
) -> Result<BTreeMap<MemoryId, u64>, AppError> {
    if memory_id.as_str() == SYSTEM_FRICTION_MEMORY_ID {
        return Err(AppError::BadRequest(format!(
            "system friction memory store `{SYSTEM_FRICTION_MEMORY_ID}` cannot be deleted"
        )));
    }
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    tx.execute(
        "DELETE FROM memory_archive_fts WHERE memory_id = ?1",
        params![memory_id.as_str()],
    )?;
    let deleted = tx.execute(
        "DELETE FROM memory_stores WHERE id = ?1",
        params![memory_id.as_str()],
    )?;
    if deleted == 0 {
        return Err(AppError::NotFound(format!(
            "memory store `{memory_id}` not found"
        )));
    }
    let revs = list_memory_revs_tx(&tx)?;
    tx.commit()?;
    Ok(revs)
}

fn validate_store_rules(
    readers: &MemoryReaders,
    condition: &RoomVisibilityRule,
) -> Result<(), AppError> {
    if let MemoryReaders::Actors(actors) = readers
        && actors.iter().any(|actor| actor.as_str().trim().is_empty())
    {
        return Err(AppError::BadRequest(
            "memory store readers.actors entries must not be empty".to_string(),
        ));
    }
    match condition {
        RoomVisibilityRule::Always => {}
        RoomVisibilityRule::WhenParticipantPresent { actor_id }
        | RoomVisibilityRule::OnlyWhenSoleExternalActor { actor_id } => {
            if actor_id.as_str().trim().is_empty() {
                return Err(AppError::BadRequest(
                    "memory store room_condition.actor_id must not be empty".to_string(),
                ));
            }
        }
        RoomVisibilityRule::OnlyInRooms { room_ids } => {
            if room_ids.is_empty()
                || room_ids
                    .iter()
                    .any(|room_id| room_id.as_str().trim().is_empty())
            {
                return Err(AppError::BadRequest(
                    "memory store room_condition.room_ids must contain at least one non-empty room_id".to_string(),
                ));
            }
        }
    }
    Ok(())
}

pub fn list_memory_revs_tx(tx: &Transaction<'_>) -> Result<BTreeMap<MemoryId, u64>, AppError> {
    let mut stmt = tx.prepare("SELECT id, revision FROM memory_stores ORDER BY id ASC")?;
    let rows = stmt.query_map([], |row| {
        Ok((
            MemoryId::new(row.get::<_, String>(0)?),
            row.get::<_, i64>(1)? as u64,
        ))
    })?;
    let mut revs = BTreeMap::new();
    for row in rows {
        let (id, rev) = row?;
        revs.insert(id, rev);
    }
    Ok(revs)
}

pub fn append_inbox(
    conn: &Connection,
    memory_id: &MemoryId,
    author_actor_id: &ActorId,
    source_room_id: Option<&RoomId>,
    content: &str,
    metadata_json: &str,
) -> Result<MemoryInboxItem, AppError> {
    if content.trim().is_empty() {
        return Err(AppError::BadRequest(
            "inbox content must not be empty".to_string(),
        ));
    }
    let _ = get_memory_store(conn, memory_id)?;
    let id = new_id("minbox");
    let created_at_unix_ms = now_unix_ms();

    conn.execute(
        "INSERT INTO memory_inbox
            (id, memory_id, author_actor_id, source_room_id, content, metadata_json, created_at_ms, archived_at_ms)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, NULL)",
        params![
            id,
            memory_id.as_str(),
            author_actor_id.as_str(),
            source_room_id.map(RoomId::as_str),
            content,
            metadata_json,
            created_at_unix_ms
        ],
    )?;

    Ok(MemoryInboxItem {
        id,
        memory_id: memory_id.clone(),
        author_actor_id: author_actor_id.clone(),
        source_room_id: source_room_id.cloned(),
        content: content.to_string(),
        metadata_json: metadata_json.to_string(),
        created_at_unix_ms,
        archived_at_unix_ms: None,
    })
}

pub fn record_friction(
    conn: &mut Connection,
    memory_id: &MemoryId,
    author_actor_id: &ActorId,
    source_room_id: Option<&RoomId>,
    content: &str,
    metadata: Value,
) -> Result<(), AppError> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    auto_ingest_friction_tx(
        &tx,
        memory_id,
        author_actor_id,
        source_room_id,
        content,
        metadata,
    )?;
    tx.commit()?;
    Ok(())
}

pub(super) fn auto_ingest_friction_tx(
    tx: &Transaction<'_>,
    memory_id: &MemoryId,
    author_actor_id: &ActorId,
    source_room_id: Option<&RoomId>,
    content: &str,
    metadata: Value,
) -> Result<(), AppError> {
    let exists: Option<String> = tx
        .query_row(
            "SELECT id FROM memory_stores WHERE id = ?1",
            params![memory_id.as_str()],
            |row| row.get(0),
        )
        .optional()?;
    if exists.is_none() {
        return Ok(());
    }
    let id = new_id("minbox");
    let created_at_unix_ms = now_unix_ms();
    let metadata_json = serde_json::to_string(&metadata)?;
    tx.execute(
        "INSERT INTO memory_inbox
            (id, memory_id, author_actor_id, source_room_id, content, metadata_json, created_at_ms, archived_at_ms)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, NULL)",
        params![
            id,
            memory_id.as_str(),
            author_actor_id.as_str(),
            source_room_id.map(RoomId::as_str),
            content,
            metadata_json,
            created_at_unix_ms
        ],
    )?;
    Ok(())
}

pub fn list_inbox(
    conn: &Connection,
    memory_id: &MemoryId,
    include_archived: bool,
) -> Result<Vec<MemoryInboxItem>, AppError> {
    let _ = get_memory_store(conn, memory_id)?;
    let sql = if include_archived {
        "SELECT id, memory_id, author_actor_id, source_room_id, content, metadata_json, created_at_ms, archived_at_ms
         FROM memory_inbox WHERE memory_id = ?1 ORDER BY created_at_ms ASC, id ASC"
    } else {
        "SELECT id, memory_id, author_actor_id, source_room_id, content, metadata_json, created_at_ms, archived_at_ms
         FROM memory_inbox WHERE memory_id = ?1 AND archived_at_ms IS NULL ORDER BY created_at_ms ASC, id ASC"
    };
    let mut stmt = conn.prepare(sql)?;
    let rows = stmt.query_map(params![memory_id.as_str()], |row| {
        Ok(MemoryInboxItem {
            id: row.get(0)?,
            memory_id: MemoryId::new(row.get::<_, String>(1)?),
            author_actor_id: ActorId::new(row.get::<_, String>(2)?),
            source_room_id: row.get::<_, Option<String>>(3)?.map(RoomId::new),
            content: row.get(4)?,
            metadata_json: row.get(5)?,
            created_at_unix_ms: row.get(6)?,
            archived_at_unix_ms: row.get(7)?,
        })
    })?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

pub fn upsert_curated(
    conn: &mut Connection,
    memory_id: &MemoryId,
    entry_key: &str,
    content: &str,
    updated_by: &ActorId,
) -> Result<(MemoryCuratedEntry, BTreeMap<MemoryId, u64>), AppError> {
    let entry_key = entry_key.trim();
    if entry_key.is_empty() {
        return Err(AppError::BadRequest(
            "entry_key must not be empty".to_string(),
        ));
    }
    if content.trim().is_empty() {
        return Err(AppError::BadRequest(
            "curated entry content must not be empty".to_string(),
        ));
    }

    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let store = tx
        .query_row(
            "SELECT id, name, purpose, readers_json, room_condition_json, max_entries, max_bytes, created_at_ms
             FROM memory_stores WHERE id = ?1",
            params![memory_id.as_str()],
            row_to_store,
        )
        .optional()?
        .ok_or_else(|| AppError::NotFound(format!("memory store `{memory_id}` not found")))??;

    let mut current_entries: Vec<(String, String)> = Vec::new();
    {
        let mut stmt = tx.prepare(
            "SELECT entry_key, content FROM memory_curated WHERE memory_id = ?1 ORDER BY entry_key ASC",
        )?;
        let rows = stmt.query_map(params![memory_id.as_str()], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        for row in rows {
            current_entries.push(row?);
        }
    }

    let mut replaced = false;
    let mut new_count = 0usize;
    let mut new_bytes = 0usize;
    for (existing_key, existing_content) in &current_entries {
        new_count += 1;
        if existing_key == entry_key {
            replaced = true;
            new_bytes += existing_key.len() + content.len();
        } else {
            new_bytes += existing_key.len() + existing_content.len();
        }
    }
    if !replaced {
        new_count += 1;
        new_bytes += entry_key.len() + content.len();
    }

    if new_count > store.max_entries {
        return Err(AppError::BadRequest(format!(
            "memory store `{memory_id}` exceeds max_entries budget ({new_count} > {})",
            store.max_entries
        )));
    }
    if new_bytes > store.max_bytes {
        return Err(AppError::BadRequest(format!(
            "memory store `{memory_id}` exceeds max_bytes budget ({new_bytes} > {})",
            store.max_bytes
        )));
    }

    let updated_at_unix_ms = now_unix_ms();
    tx.execute(
        "INSERT INTO memory_curated (memory_id, entry_key, content, updated_by, updated_at_ms)
         VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT(memory_id, entry_key) DO UPDATE SET
            content = excluded.content,
            updated_by = excluded.updated_by,
            updated_at_ms = excluded.updated_at_ms",
        params![
            memory_id.as_str(),
            entry_key,
            content,
            updated_by.as_str(),
            updated_at_unix_ms
        ],
    )?;
    tx.execute(
        "UPDATE memory_stores SET revision = revision + 1 WHERE id = ?1",
        params![memory_id.as_str()],
    )?;
    let revs = list_memory_revs_tx(&tx)?;
    tx.commit()?;

    Ok((
        MemoryCuratedEntry {
            memory_id: memory_id.clone(),
            entry_key: entry_key.to_string(),
            content: content.to_string(),
            updated_by: updated_by.clone(),
            updated_at_unix_ms,
        },
        revs,
    ))
}

pub fn list_curated(
    conn: &Connection,
    memory_id: &MemoryId,
) -> Result<Vec<MemoryCuratedEntry>, AppError> {
    let _ = get_memory_store(conn, memory_id)?;
    let mut stmt = conn.prepare(
        "SELECT memory_id, entry_key, content, updated_by, updated_at_ms
         FROM memory_curated WHERE memory_id = ?1 ORDER BY entry_key ASC",
    )?;
    let rows = stmt.query_map(params![memory_id.as_str()], |row| {
        Ok(MemoryCuratedEntry {
            memory_id: MemoryId::new(row.get::<_, String>(0)?),
            entry_key: row.get(1)?,
            content: row.get(2)?,
            updated_by: ActorId::new(row.get::<_, String>(3)?),
            updated_at_unix_ms: row.get(4)?,
        })
    })?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

pub fn delete_curated(
    conn: &mut Connection,
    memory_id: &MemoryId,
    entry_key: &str,
) -> Result<BTreeMap<MemoryId, u64>, AppError> {
    let entry_key = entry_key.trim();
    if entry_key.is_empty() {
        return Err(AppError::BadRequest(
            "entry_key must not be empty".to_string(),
        ));
    }

    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let _ = tx
        .query_row(
            "SELECT id FROM memory_stores WHERE id = ?1",
            params![memory_id.as_str()],
            |row| row.get::<_, String>(0),
        )
        .optional()?
        .ok_or_else(|| AppError::NotFound(format!("memory store `{memory_id}` not found")))?;

    let content: String = tx
        .query_row(
            "SELECT content FROM memory_curated WHERE memory_id = ?1 AND entry_key = ?2",
            params![memory_id.as_str(), entry_key],
            |row| row.get(0),
        )
        .optional()?
        .ok_or_else(|| {
            AppError::NotFound(format!(
                "curated entry `{entry_key}` not found in memory store `{memory_id}`"
            ))
        })?;

    let now = now_unix_ms();
    let archive_id = new_id("marc");
    tx.execute(
        "INSERT INTO memory_archive_fts (archive_id, memory_id, entry_key, content, archived_at_ms)
         VALUES (?1, ?2, ?3, ?4, ?5)",
        params![archive_id, memory_id.as_str(), entry_key, content, now],
    )?;
    tx.execute(
        "DELETE FROM memory_curated WHERE memory_id = ?1 AND entry_key = ?2",
        params![memory_id.as_str(), entry_key],
    )?;
    tx.execute(
        "UPDATE memory_stores SET revision = revision + 1 WHERE id = ?1",
        params![memory_id.as_str()],
    )?;
    let revs = list_memory_revs_tx(&tx)?;
    tx.commit()?;
    Ok(revs)
}

pub fn archive_inbox(
    conn: &mut Connection,
    memory_id: &MemoryId,
    item_ids: &[String],
) -> Result<usize, AppError> {
    if item_ids.is_empty() {
        return Ok(0);
    }
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let _ = tx
        .query_row(
            "SELECT id FROM memory_stores WHERE id = ?1",
            params![memory_id.as_str()],
            |row| row.get::<_, String>(0),
        )
        .optional()?
        .ok_or_else(|| AppError::NotFound(format!("memory store `{memory_id}` not found")))?;

    let now = now_unix_ms();
    let mut archived = 0usize;
    for item_id in item_ids {
        let row: Option<String> = tx
            .query_row(
                "SELECT content FROM memory_inbox
                 WHERE id = ?1 AND memory_id = ?2 AND archived_at_ms IS NULL",
                params![item_id, memory_id.as_str()],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(content) = row {
            tx.execute(
                "UPDATE memory_inbox SET archived_at_ms = ?1 WHERE id = ?2",
                params![now, item_id],
            )?;
            let archive_id = new_id("marc");
            tx.execute(
                "INSERT INTO memory_archive_fts (archive_id, memory_id, entry_key, content, archived_at_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![archive_id, memory_id.as_str(), item_id, content, now],
            )?;
            archived += 1;
        }
    }

    tx.commit()?;
    Ok(archived)
}

pub fn search_archive(
    conn: &Connection,
    query: &str,
    memory_id: Option<&MemoryId>,
    limit: usize,
) -> Result<Vec<MemoryArchiveHit>, AppError> {
    let Some(fts_query) = sanitize_fts_query(query) else {
        return Ok(Vec::new());
    };
    let capped_limit = limit.clamp(1, 200) as i64;
    let mut out = Vec::new();
    match memory_id {
        Some(memory_id) => {
            let mut stmt = conn.prepare(
                "SELECT archive_id, memory_id, entry_key, content, archived_at_ms
                 FROM memory_archive_fts
                 WHERE memory_archive_fts MATCH ?1 AND memory_id = ?2
                 ORDER BY rank LIMIT ?3",
            )?;
            let rows = stmt.query_map(
                params![fts_query, memory_id.as_str(), capped_limit],
                row_to_archive_hit,
            )?;
            for row in rows {
                out.push(row?);
            }
        }
        None => {
            let mut stmt = conn.prepare(
                "SELECT archive_id, memory_id, entry_key, content, archived_at_ms
                 FROM memory_archive_fts
                 WHERE memory_archive_fts MATCH ?1
                 ORDER BY rank LIMIT ?2",
            )?;
            let rows = stmt.query_map(params![fts_query, capped_limit], row_to_archive_hit)?;
            for row in rows {
                out.push(row?);
            }
        }
    }
    Ok(out)
}

pub fn eligible_stores_for_room(
    stores: &[MemoryStore],
    room: &Room,
    agent_id: &ActorId,
    snapshot: &ConfigSnapshot,
) -> Vec<MemoryStore> {
    let external_actors: BTreeSet<&ActorId> = room
        .participants
        .iter()
        .filter(|actor_id| !snapshot.payload.managed_agents.contains_key(*actor_id))
        .collect();

    stores
        .iter()
        .filter(|store| {
            let reader_ok = match &store.readers {
                MemoryReaders::AllManagedAgents => {
                    snapshot.payload.managed_agents.contains_key(agent_id)
                }
                MemoryReaders::Actors(actors) => actors.contains(agent_id),
            };
            if !reader_ok {
                return false;
            }
            match &store.room_condition {
                RoomVisibilityRule::Always => true,
                RoomVisibilityRule::WhenParticipantPresent { actor_id } => {
                    room.participants.contains(actor_id)
                }
                RoomVisibilityRule::OnlyWhenSoleExternalActor { actor_id } => {
                    external_actors.len() == 1 && external_actors.contains(actor_id)
                }
                RoomVisibilityRule::OnlyInRooms { room_ids } => room_ids.contains(&room.id),
            }
        })
        .cloned()
        .collect()
}

fn row_to_store(row: &rusqlite::Row<'_>) -> rusqlite::Result<Result<MemoryStore, AppError>> {
    let id = MemoryId::new(row.get::<_, String>(0)?);
    let name: String = row.get(1)?;
    let purpose: String = row.get(2)?;
    let readers_json: String = row.get(3)?;
    let condition_json: String = row.get(4)?;
    let max_entries = row.get::<_, i64>(5)? as usize;
    let max_bytes = row.get::<_, i64>(6)? as usize;
    let created_at_unix_ms: i64 = row.get(7)?;

    Ok((|| {
        let readers: MemoryReaders = serde_json::from_str(&readers_json)?;
        let room_condition: RoomVisibilityRule = serde_json::from_str(&condition_json)?;
        Ok(MemoryStore {
            id,
            name,
            purpose,
            readers,
            room_condition,
            max_entries,
            max_bytes,
            created_at_unix_ms,
        })
    })())
}

fn row_to_archive_hit(row: &rusqlite::Row<'_>) -> rusqlite::Result<MemoryArchiveHit> {
    Ok(MemoryArchiveHit {
        archive_id: row.get(0)?,
        memory_id: MemoryId::new(row.get::<_, String>(1)?),
        entry_key: row.get(2)?,
        content: row.get(3)?,
        archived_at_unix_ms: row.get(4)?,
    })
}
