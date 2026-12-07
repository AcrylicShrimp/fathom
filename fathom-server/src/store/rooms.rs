use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use fathom_protocol::{
    ActorId, AttachedWorkspace, EventId, Room, RoomEvent, RoomEventKind, RoomId,
    RoomMessageSearchHit, WorkspaceId, normalize_workspace_alias,
};
use rusqlite::{
    Connection, OptionalExtension, Transaction, TransactionBehavior, params, params_from_iter,
    types::Value as SqlValue,
};

use super::sanitize_fts_query;
use crate::error::AppError;
use crate::util::{new_id, now_unix_ms};

fn validate_max_concurrent_turns(value: Option<u32>) -> Result<Option<i64>, AppError> {
    match value {
        Some(0) => Err(AppError::BadRequest(
            "max_concurrent_turns must be >= 1 when set".to_string(),
        )),
        Some(n) => Ok(Some(i64::from(n))),
        None => Ok(None),
    }
}

pub fn create_room(
    conn: &Connection,
    id: Option<RoomId>,
    title: &str,
    max_concurrent_turns: Option<u32>,
) -> Result<Room, AppError> {
    let id = match id {
        Some(id) if !id.as_str().trim().is_empty() => id,
        Some(_) => {
            return Err(AppError::BadRequest(
                "room id must not be empty".to_string(),
            ));
        }
        None => RoomId::new(new_id("room")),
    };
    let db_max_concurrent_turns = validate_max_concurrent_turns(max_concurrent_turns)?;
    let created_at_unix_ms = now_unix_ms();

    let result = conn.execute(
        "INSERT INTO rooms (id, title, created_at_ms, max_concurrent_turns, last_seq) VALUES (?1, ?2, ?3, ?4, 0)",
        params![id.as_str(), title, created_at_unix_ms, db_max_concurrent_turns],
    );
    match result {
        Ok(_) => Ok(Room {
            id,
            title: title.to_string(),
            created_at_unix_ms,
            participants: BTreeSet::new(),
            workspaces: BTreeMap::new(),
            max_concurrent_turns,
            last_seq: 0,
        }),
        Err(rusqlite::Error::SqliteFailure(inner, _))
            if inner.code == rusqlite::ErrorCode::ConstraintViolation =>
        {
            Err(AppError::conflict(format!("room `{id}` already exists")))
        }
        Err(err) => Err(err.into()),
    }
}

pub fn list_rooms(conn: &Connection) -> Result<Vec<Room>, AppError> {
    let mut stmt = conn.prepare(
        "SELECT id, title, created_at_ms, max_concurrent_turns, last_seq FROM rooms ORDER BY id ASC",
    )?;
    let rows = stmt.query_map([], |row| {
        Ok((
            RoomId::new(row.get::<_, String>(0)?),
            row.get::<_, String>(1)?,
            row.get::<_, i64>(2)?,
            row.get::<_, Option<i64>>(3)?.map(|v| v as u32),
            row.get::<_, i64>(4)? as u64,
        ))
    })?;

    let mut rooms = Vec::new();
    for row in rows {
        let (id, title, created_at_unix_ms, max_concurrent_turns, last_seq) = row?;
        let participants = load_participants(conn, &id)?;
        let workspaces = load_room_workspaces(conn, &id)?;
        rooms.push(Room {
            id,
            title,
            created_at_unix_ms,
            participants,
            workspaces,
            max_concurrent_turns,
            last_seq,
        });
    }
    Ok(rooms)
}

pub fn list_actor_rooms(
    conn: &Connection,
    actor_id: &ActorId,
) -> Result<BTreeMap<RoomId, String>, AppError> {
    let mut stmt = conn.prepare(
        "SELECT r.id, r.title
         FROM rooms r
         INNER JOIN room_participants rp ON rp.room_id = r.id
         WHERE rp.actor_id = ?1
         ORDER BY r.id ASC",
    )?;
    let rows = stmt.query_map(params![actor_id.as_str()], |row| {
        Ok((
            RoomId::new(row.get::<_, String>(0)?),
            row.get::<_, String>(1)?,
        ))
    })?;
    let mut rooms = BTreeMap::new();
    for row in rows {
        let (room_id, title) = row?;
        rooms.insert(room_id, title);
    }
    Ok(rooms)
}

pub fn get_room(conn: &Connection, room_id: &RoomId) -> Result<Room, AppError> {
    let row = conn
        .query_row(
            "SELECT id, title, created_at_ms, max_concurrent_turns, last_seq FROM rooms WHERE id = ?1",
            params![room_id.as_str()],
            |row| {
                Ok((
                    RoomId::new(row.get::<_, String>(0)?),
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, Option<i64>>(3)?.map(|v| v as u32),
                    row.get::<_, i64>(4)? as u64,
                ))
            },
        )
        .optional()?
        .ok_or_else(|| AppError::NotFound(format!("room `{room_id}` not found")))?;

    let participants = load_participants(conn, &row.0)?;
    let workspaces = load_room_workspaces(conn, &row.0)?;
    Ok(Room {
        id: row.0,
        title: row.1,
        created_at_unix_ms: row.2,
        participants,
        workspaces,
        max_concurrent_turns: row.3,
        last_seq: row.4,
    })
}

pub fn list_room_events(
    conn: &Connection,
    room_id: &RoomId,
    after_seq: u64,
    limit: usize,
) -> Result<Vec<RoomEvent>, AppError> {
    let _ = get_room(conn, room_id)?;
    let capped_limit = limit.clamp(1, 1000) as i64;
    let mut stmt = conn.prepare(
        "SELECT room_id, seq, event_id, actor_id, created_at_ms, kind_json
         FROM room_events
         WHERE room_id = ?1 AND seq > ?2
         ORDER BY seq ASC
         LIMIT ?3",
    )?;
    let rows = stmt.query_map(
        params![room_id.as_str(), after_seq as i64, capped_limit],
        raw_room_event_row,
    )?;
    collect_room_events(rows)
}

pub fn list_room_events_range(
    conn: &Connection,
    room_id: &RoomId,
    from_seq: u64,
    to_seq: Option<u64>,
    limit: usize,
) -> Result<Vec<RoomEvent>, AppError> {
    let _ = get_room(conn, room_id)?;
    let capped_limit = limit.clamp(1, 500) as i64;
    let mut sql = String::from(
        "SELECT room_id, seq, event_id, actor_id, created_at_ms, kind_json
         FROM room_events
         WHERE room_id = ?1 AND seq >= ?2",
    );
    let mut bind_params = vec![
        SqlValue::Text(room_id.as_str().to_string()),
        SqlValue::Integer(from_seq as i64),
    ];
    if let Some(max_seq) = to_seq {
        sql.push_str(&format!(" AND seq <= ?{}", bind_params.len() + 1));
        bind_params.push(SqlValue::Integer(max_seq as i64));
    }
    sql.push_str(&format!(
        " ORDER BY seq ASC LIMIT ?{}",
        bind_params.len() + 1
    ));
    bind_params.push(SqlValue::Integer(capped_limit));

    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(params_from_iter(bind_params), raw_room_event_row)?;
    collect_room_events(rows)
}

pub fn search_room_messages(
    conn: &Connection,
    room_id: &RoomId,
    query: &str,
    actor_id: Option<&ActorId>,
    after_seq: Option<u64>,
    before_seq: Option<u64>,
    limit: usize,
) -> Result<Vec<RoomMessageSearchHit>, AppError> {
    let _ = get_room(conn, room_id)?;
    let Some(fts_query) = sanitize_fts_query(query) else {
        return Ok(Vec::new());
    };
    let capped_limit = limit.clamp(1, 100) as i64;

    let mut sql = String::from(
        "SELECT room_id, CAST(seq AS INTEGER), actor_id, CAST(created_at_ms AS INTEGER), content
         FROM room_events_fts
         WHERE room_events_fts MATCH ?1 AND room_id = ?2",
    );
    let mut bind_params = vec![
        SqlValue::Text(fts_query),
        SqlValue::Text(room_id.as_str().to_string()),
    ];
    if let Some(actor) = actor_id {
        sql.push_str(&format!(" AND actor_id = ?{}", bind_params.len() + 1));
        bind_params.push(SqlValue::Text(actor.as_str().to_string()));
    }
    if let Some(min_seq) = after_seq {
        sql.push_str(&format!(
            " AND CAST(seq AS INTEGER) > ?{}",
            bind_params.len() + 1
        ));
        bind_params.push(SqlValue::Integer(min_seq as i64));
    }
    if let Some(max_seq) = before_seq {
        sql.push_str(&format!(
            " AND CAST(seq AS INTEGER) < ?{}",
            bind_params.len() + 1
        ));
        bind_params.push(SqlValue::Integer(max_seq as i64));
    }
    sql.push_str(&format!(
        " ORDER BY rank, CAST(seq AS INTEGER) DESC LIMIT ?{}",
        bind_params.len() + 1
    ));
    bind_params.push(SqlValue::Integer(capped_limit));

    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(params_from_iter(bind_params), |row| {
        Ok(RoomMessageSearchHit {
            room_id: RoomId::new(row.get::<_, String>(0)?),
            seq: row.get::<_, i64>(1)? as u64,
            actor_id: ActorId::new(row.get::<_, String>(2)?),
            created_at_unix_ms: row.get::<_, i64>(3)?,
            content: row.get(4)?,
        })
    })?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

type RawRoomEventRow = (RoomId, u64, EventId, ActorId, i64, String);

fn raw_room_event_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<RawRoomEventRow> {
    Ok((
        RoomId::new(row.get::<_, String>(0)?),
        row.get::<_, i64>(1)? as u64,
        EventId::new(row.get::<_, String>(2)?),
        ActorId::new(row.get::<_, String>(3)?),
        row.get::<_, i64>(4)?,
        row.get::<_, String>(5)?,
    ))
}

fn collect_room_events<I>(rows: I) -> Result<Vec<RoomEvent>, AppError>
where
    I: Iterator<Item = rusqlite::Result<RawRoomEventRow>>,
{
    let mut out = Vec::new();
    for row in rows {
        let (room_id, seq, event_id, actor_id, created_at_unix_ms, kind_json) = row?;
        let kind: RoomEventKind = serde_json::from_str(&kind_json)?;
        out.push(RoomEvent {
            room_id,
            seq,
            event_id,
            actor_id,
            created_at_unix_ms,
            kind,
        });
    }
    Ok(out)
}

pub fn list_room_participants_with_seq(
    conn: &Connection,
    room_id: &RoomId,
) -> Result<Vec<(ActorId, u64)>, AppError> {
    let mut stmt = conn.prepare(
        "SELECT actor_id, joined_seq FROM room_participants
         WHERE room_id = ?1 ORDER BY joined_seq ASC, actor_id ASC",
    )?;
    let rows = stmt.query_map(params![room_id.as_str()], |row| {
        Ok((
            ActorId::new(row.get::<_, String>(0)?),
            row.get::<_, i64>(1)? as u64,
        ))
    })?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

pub fn list_room_workspace_roots(
    conn: &Connection,
    room_id: &RoomId,
) -> Result<BTreeMap<String, (WorkspaceId, PathBuf)>, AppError> {
    let mut stmt = conn.prepare(
        "SELECT rw.alias_lower, rw.workspace_id, w.root_path
         FROM room_workspaces rw
         JOIN workspaces w ON w.id = rw.workspace_id
         WHERE rw.room_id = ?1
         ORDER BY rw.alias_lower ASC",
    )?;
    let rows = stmt.query_map(params![room_id.as_str()], |row| {
        let alias: String = row.get(0)?;
        let workspace_id = WorkspaceId::new(row.get::<_, String>(1)?);
        let root_path = PathBuf::from(row.get::<_, String>(2)?);
        Ok((alias, (workspace_id, root_path)))
    })?;
    let mut map = BTreeMap::new();
    for row in rows {
        let (alias, entry) = row?;
        map.insert(alias, entry);
    }
    Ok(map)
}

pub fn list_room_participants_ordered(
    conn: &Connection,
    room_id: &RoomId,
) -> Result<Vec<ActorId>, AppError> {
    let mut stmt = conn.prepare(
        "SELECT actor_id FROM room_participants
         WHERE room_id = ?1 ORDER BY joined_seq ASC, actor_id ASC",
    )?;
    let rows = stmt.query_map(params![room_id.as_str()], |row| {
        Ok(ActorId::new(row.get::<_, String>(0)?))
    })?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

pub fn append_room_events(
    conn: &mut Connection,
    room_id: &RoomId,
    actor_id: &ActorId,
    kinds: Vec<RoomEventKind>,
) -> Result<Vec<RoomEvent>, AppError> {
    if kinds.is_empty() {
        return Err(AppError::BadRequest(
            "events batch must contain at least one event".to_string(),
        ));
    }
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let emitted = append_room_events_tx(&tx, room_id, actor_id, kinds)?;
    tx.commit()?;
    Ok(emitted)
}

pub(super) fn append_room_events_tx(
    tx: &Transaction<'_>,
    room_id: &RoomId,
    actor_id: &ActorId,
    kinds: Vec<RoomEventKind>,
) -> Result<Vec<RoomEvent>, AppError> {
    let mut last_seq: u64 =
        tx.query_row(
            "SELECT last_seq FROM rooms WHERE id = ?1",
            params![room_id.as_str()],
            |row| row.get::<_, i64>(0),
        )
        .optional()?
        .ok_or_else(|| AppError::NotFound(format!("room `{room_id}` not found")))? as u64;

    let mut emitted = Vec::with_capacity(kinds.len());
    for raw_kind in kinds {
        last_seq += 1;
        let seq = last_seq;
        let kind = apply_event_projection_tx(tx, room_id, seq, raw_kind)?;
        let event_id = EventId::new(new_id("evt"));
        let created_at_unix_ms = now_unix_ms();
        let kind_json = serde_json::to_string(&kind)?;

        tx.execute(
            "INSERT INTO room_events (room_id, seq, event_id, actor_id, created_at_ms, kind_json)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                room_id.as_str(),
                seq as i64,
                event_id.as_str(),
                actor_id.as_str(),
                created_at_unix_ms,
                kind_json
            ],
        )?;
        if let RoomEventKind::MessagePosted { content, .. } = &kind {
            tx.execute(
                "INSERT INTO room_events_fts (room_id, seq, actor_id, created_at_ms, content)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![
                    room_id.as_str(),
                    seq as i64,
                    actor_id.as_str(),
                    created_at_unix_ms,
                    content
                ],
            )?;
        }
        emitted.push(RoomEvent {
            room_id: room_id.clone(),
            seq,
            event_id,
            actor_id: actor_id.clone(),
            created_at_unix_ms,
            kind,
        });
    }

    tx.execute(
        "UPDATE rooms SET last_seq = ?1 WHERE id = ?2",
        params![last_seq as i64, room_id.as_str()],
    )?;
    Ok(emitted)
}

pub(super) fn backfill_room_events_fts_tx(tx: &Transaction<'_>) -> Result<usize, AppError> {
    let existing: i64 =
        tx.query_row("SELECT COUNT(*) FROM room_events_fts", [], |row| row.get(0))?;
    if existing > 0 {
        return Ok(0);
    }

    let rows = {
        let mut stmt = tx.prepare(
            "SELECT room_id, seq, actor_id, created_at_ms, kind_json
             FROM room_events ORDER BY room_id ASC, seq ASC",
        )?;
        let mapped = stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, i64>(3)?,
                row.get::<_, String>(4)?,
            ))
        })?;
        let mut out = Vec::new();
        for item in mapped {
            out.push(item?);
        }
        out
    };

    let mut backfilled = 0usize;
    for (room_id, seq, actor_id, created_at_ms, kind_json) in rows {
        if let Ok(RoomEventKind::MessagePosted { content, .. }) =
            serde_json::from_str::<RoomEventKind>(&kind_json)
        {
            tx.execute(
                "INSERT INTO room_events_fts (room_id, seq, actor_id, created_at_ms, content)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![room_id, seq, actor_id, created_at_ms, content],
            )?;
            backfilled += 1;
        }
    }
    Ok(backfilled)
}

fn apply_event_projection_tx(
    tx: &Transaction<'_>,
    room_id: &RoomId,
    seq: u64,
    kind: RoomEventKind,
) -> Result<RoomEventKind, AppError> {
    match kind {
        RoomEventKind::ParticipantAdded { target_actor_id } => {
            if target_actor_id.as_str().trim().is_empty() {
                return Err(AppError::BadRequest(
                    "target_actor_id must not be empty".to_string(),
                ));
            }
            tx.execute(
                "INSERT OR IGNORE INTO room_participants (room_id, actor_id, joined_seq)
                 VALUES (?1, ?2, ?3)",
                params![room_id.as_str(), target_actor_id.as_str(), seq as i64],
            )?;
            Ok(RoomEventKind::ParticipantAdded { target_actor_id })
        }
        RoomEventKind::ParticipantRemoved { target_actor_id } => {
            tx.execute(
                "DELETE FROM room_participants WHERE room_id = ?1 AND actor_id = ?2",
                params![room_id.as_str(), target_actor_id.as_str()],
            )?;
            Ok(RoomEventKind::ParticipantRemoved { target_actor_id })
        }
        RoomEventKind::WorkspaceAttached {
            workspace_id,
            alias,
        } => {
            let normalized_alias =
                normalize_workspace_alias(&alias).map_err(AppError::BadRequest)?;
            let ws_exists: Option<String> = tx
                .query_row(
                    "SELECT id FROM workspaces WHERE id = ?1",
                    params![workspace_id.as_str()],
                    |row| row.get(0),
                )
                .optional()?;
            if ws_exists.is_none() {
                return Err(AppError::NotFound(format!(
                    "workspace `{workspace_id}` not found"
                )));
            }
            let collision: Option<String> = tx
                .query_row(
                    "SELECT workspace_id FROM room_workspaces WHERE room_id = ?1 AND alias_lower = ?2",
                    params![room_id.as_str(), normalized_alias],
                    |row| row.get(0),
                )
                .optional()?;
            if collision.is_some() {
                return Err(AppError::conflict(format!(
                    "workspace alias `{normalized_alias}` is already attached in room `{room_id}`"
                )));
            }
            tx.execute(
                "INSERT INTO room_workspaces (room_id, alias_lower, workspace_id, attached_seq)
                 VALUES (?1, ?2, ?3, ?4)",
                params![
                    room_id.as_str(),
                    normalized_alias,
                    workspace_id.as_str(),
                    seq as i64
                ],
            )?;
            Ok(RoomEventKind::WorkspaceAttached {
                workspace_id,
                alias: normalized_alias,
            })
        }
        RoomEventKind::WorkspaceDetached {
            workspace_id,
            alias,
        } => {
            let normalized_alias =
                normalize_workspace_alias(&alias).map_err(AppError::BadRequest)?;
            let deleted = tx.execute(
                "DELETE FROM room_workspaces
                 WHERE room_id = ?1 AND alias_lower = ?2 AND workspace_id = ?3",
                params![room_id.as_str(), normalized_alias, workspace_id.as_str()],
            )?;
            if deleted == 0 {
                return Err(AppError::NotFound(format!(
                    "workspace `{workspace_id}` with alias `{normalized_alias}` is not attached to room `{room_id}`"
                )));
            }
            Ok(RoomEventKind::WorkspaceDetached {
                workspace_id,
                alias: normalized_alias,
            })
        }
        RoomEventKind::RoomMetadataUpdated {
            title,
            max_concurrent_turns,
        } => {
            let db_max_concurrent_turns = validate_max_concurrent_turns(max_concurrent_turns)?;
            tx.execute(
                "UPDATE rooms SET title = ?1, max_concurrent_turns = ?2 WHERE id = ?3",
                params![title, db_max_concurrent_turns, room_id.as_str()],
            )?;
            Ok(RoomEventKind::RoomMetadataUpdated {
                title,
                max_concurrent_turns,
            })
        }
        other => Ok(other),
    }
}

fn load_participants(conn: &Connection, room_id: &RoomId) -> Result<BTreeSet<ActorId>, AppError> {
    let mut stmt = conn.prepare(
        "SELECT actor_id FROM room_participants WHERE room_id = ?1 ORDER BY actor_id ASC",
    )?;
    let rows = stmt.query_map(params![room_id.as_str()], |row| {
        Ok(ActorId::new(row.get::<_, String>(0)?))
    })?;
    let mut set = BTreeSet::new();
    for row in rows {
        set.insert(row?);
    }
    Ok(set)
}

fn load_room_workspaces(
    conn: &Connection,
    room_id: &RoomId,
) -> Result<BTreeMap<String, AttachedWorkspace>, AppError> {
    let mut stmt = conn.prepare(
        "SELECT alias_lower, workspace_id, attached_seq
         FROM room_workspaces WHERE room_id = ?1 ORDER BY alias_lower ASC",
    )?;
    let rows = stmt.query_map(params![room_id.as_str()], |row| {
        let alias: String = row.get(0)?;
        let workspace_id = WorkspaceId::new(row.get::<_, String>(1)?);
        let attached_seq = row.get::<_, i64>(2)? as u64;
        Ok((
            alias.clone(),
            AttachedWorkspace {
                workspace_id,
                alias,
                attached_seq,
            },
        ))
    })?;
    let mut map = BTreeMap::new();
    for row in rows {
        let (alias, attached) = row?;
        map.insert(alias, attached);
    }
    Ok(map)
}
