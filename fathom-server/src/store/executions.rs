use fathom_protocol::{
    ActorId, CancelExecutionResponse, Execution, ExecutionId, ExecutionMode, ExecutionPayloadSlice,
    ExecutionStatus, RoomEvent, RoomEventKind, RoomId, SYSTEM_FRICTION_MEMORY_ID,
};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde_json::json;

use crate::error::AppError;
use crate::util::{floor_char_boundary, new_id, now_unix_ms, truncate_utf8_preview};

use super::memory::auto_ingest_friction_tx;
use super::rooms::append_room_events_tx;

const EVENT_SUMMARY_MAX_BYTES: usize = 512;

pub fn list_executions(
    conn: &Connection,
    room_id: Option<&RoomId>,
) -> Result<Vec<Execution>, AppError> {
    let mut out = Vec::new();
    match room_id {
        Some(room_id) => {
            let mut stmt = conn.prepare(
                "SELECT id, room_id, agent_id, initiated_by_actor_id, action_id, input_json, status, result_message, result_payload, created_at_ms, updated_at_ms
                 FROM executions WHERE room_id = ?1 ORDER BY created_at_ms ASC, id ASC",
            )?;
            let rows = stmt.query_map(params![room_id.as_str()], row_to_execution)?;
            for row in rows {
                out.push(row??);
            }
        }
        None => {
            let mut stmt = conn.prepare(
                "SELECT id, room_id, agent_id, initiated_by_actor_id, action_id, input_json, status, result_message, result_payload, created_at_ms, updated_at_ms
                 FROM executions ORDER BY created_at_ms ASC, id ASC",
            )?;
            let rows = stmt.query_map([], row_to_execution)?;
            for row in rows {
                out.push(row??);
            }
        }
    }
    Ok(out)
}

pub fn get_execution(conn: &Connection, execution_id: &ExecutionId) -> Result<Execution, AppError> {
    conn.query_row(
        "SELECT id, room_id, agent_id, initiated_by_actor_id, action_id, input_json, status, result_message, result_payload, created_at_ms, updated_at_ms
         FROM executions WHERE id = ?1",
        params![execution_id.as_str()],
        row_to_execution,
    )
    .optional()?
    .ok_or_else(|| AppError::NotFound(format!("execution `{execution_id}` not found")))?
}

pub fn create_execution_and_emit_start(
    conn: &mut Connection,
    room_id: &RoomId,
    agent_id: &ActorId,
    initiated_by_actor_id: &ActorId,
    action_id: &str,
    input_json: &str,
    mode: ExecutionMode,
) -> Result<(Execution, RoomEvent), AppError> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let execution_id = ExecutionId::new(new_id("exec"));
    let now = now_unix_ms();

    tx.execute(
        "INSERT INTO executions
            (id, room_id, agent_id, initiated_by_actor_id, action_id, input_json, status, result_message, result_payload, created_at_ms, updated_at_ms)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'running', '', NULL, ?7, ?8)",
        params![
            execution_id.as_str(),
            room_id.as_str(),
            agent_id.as_str(),
            initiated_by_actor_id.as_str(),
            action_id,
            input_json,
            now,
            now
        ],
    )?;

    let mut events = append_room_events_tx(
        &tx,
        room_id,
        initiated_by_actor_id,
        vec![RoomEventKind::ExecutionStarted {
            execution_id: execution_id.clone(),
            agent_id: agent_id.clone(),
            action_id: action_id.to_string(),
            mode,
        }],
    )?;
    let event = events
        .pop()
        .ok_or_else(|| AppError::Internal("ExecutionStarted event missing".to_string()))?;

    tx.commit()?;
    Ok((
        Execution {
            id: execution_id,
            room_id: room_id.clone(),
            agent_id: agent_id.clone(),
            initiated_by_actor_id: initiated_by_actor_id.clone(),
            action_id: action_id.to_string(),
            input_json: input_json.to_string(),
            status: ExecutionStatus::Running,
            result_message: String::new(),
            result_payload: None,
            created_at_unix_ms: now,
            updated_at_unix_ms: now,
        },
        event,
    ))
}

#[allow(clippy::too_many_arguments)]
pub fn create_rejected_execution(
    conn: &mut Connection,
    room_id: &RoomId,
    agent_id: &ActorId,
    initiated_by_actor_id: &ActorId,
    action_id: &str,
    input_json: &str,
    mode: ExecutionMode,
    reason: &str,
) -> Result<(Execution, Vec<RoomEvent>), AppError> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let execution_id = ExecutionId::new(new_id("exec"));
    let now = now_unix_ms();

    tx.execute(
        "INSERT INTO executions
            (id, room_id, agent_id, initiated_by_actor_id, action_id, input_json, status, result_message, result_payload, created_at_ms, updated_at_ms)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'failed', ?7, NULL, ?8, ?9)",
        params![
            execution_id.as_str(),
            room_id.as_str(),
            agent_id.as_str(),
            initiated_by_actor_id.as_str(),
            action_id,
            input_json,
            reason,
            now,
            now
        ],
    )?;

    let summary = truncate_utf8_preview(reason, EVENT_SUMMARY_MAX_BYTES);
    let events = append_room_events_tx(
        &tx,
        room_id,
        initiated_by_actor_id,
        vec![
            RoomEventKind::ExecutionStarted {
                execution_id: execution_id.clone(),
                agent_id: agent_id.clone(),
                action_id: action_id.to_string(),
                mode,
            },
            RoomEventKind::ExecutionFinished {
                execution_id: execution_id.clone(),
                status: ExecutionStatus::Failed,
                summary: summary.clone(),
            },
        ],
    )?;

    auto_ingest_friction_tx(
        &tx,
        &SYSTEM_FRICTION_MEMORY_ID.into(),
        agent_id,
        Some(room_id),
        &format!("execution_rejected: agent `{agent_id}` action `{action_id}`: {summary}"),
        json!({
            "kind": "execution_rejected",
            "execution_id": execution_id,
            "agent_id": agent_id,
            "action_id": action_id,
            "reason": reason,
        }),
    )?;

    tx.commit()?;
    Ok((
        Execution {
            id: execution_id,
            room_id: room_id.clone(),
            agent_id: agent_id.clone(),
            initiated_by_actor_id: initiated_by_actor_id.clone(),
            action_id: action_id.to_string(),
            input_json: input_json.to_string(),
            status: ExecutionStatus::Failed,
            result_message: reason.to_string(),
            result_payload: None,
            created_at_unix_ms: now,
            updated_at_unix_ms: now,
        },
        events,
    ))
}

pub fn record_execution_update(
    conn: &mut Connection,
    execution_id: &ExecutionId,
    status: ExecutionStatus,
    summary: &str,
) -> Result<Option<(RoomId, RoomEvent)>, AppError> {
    if status.is_terminal() {
        return Err(AppError::BadRequest(
            "record_execution_update requires a non-terminal status".to_string(),
        ));
    }
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let current = tx
        .query_row(
            "SELECT id, room_id, agent_id, initiated_by_actor_id, action_id, input_json, status, result_message, result_payload, created_at_ms, updated_at_ms
             FROM executions WHERE id = ?1",
            params![execution_id.as_str()],
            row_to_execution,
        )
        .optional()?
        .ok_or_else(|| AppError::NotFound(format!("execution `{execution_id}` not found")))??;

    if current.status.is_terminal() {
        tx.commit()?;
        return Ok(None);
    }

    let updated_at_ms = now_unix_ms();
    tx.execute(
        "UPDATE executions SET status = ?1, updated_at_ms = ?2
         WHERE id = ?3 AND status IN ('pending', 'running')",
        params![status.as_str(), updated_at_ms, execution_id.as_str()],
    )?;

    let mut events = append_room_events_tx(
        &tx,
        &current.room_id,
        &current.agent_id,
        vec![RoomEventKind::ExecutionUpdated {
            execution_id: execution_id.clone(),
            status,
            summary: truncate_utf8_preview(summary, EVENT_SUMMARY_MAX_BYTES),
        }],
    )?;
    tx.commit()?;
    Ok(events.pop().map(|ev| (current.room_id, ev)))
}

pub fn finish_execution(
    conn: &mut Connection,
    execution_id: &ExecutionId,
    status: ExecutionStatus,
    result_message: &str,
    result_payload: Option<&str>,
) -> Result<Option<(Execution, RoomEvent)>, AppError> {
    if !matches!(status, ExecutionStatus::Succeeded | ExecutionStatus::Failed) {
        return Err(AppError::BadRequest(
            "finish_execution status must be `succeeded` or `failed`".to_string(),
        ));
    }

    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let current = tx
        .query_row(
            "SELECT id, room_id, agent_id, initiated_by_actor_id, action_id, input_json, status, result_message, result_payload, created_at_ms, updated_at_ms
             FROM executions WHERE id = ?1",
            params![execution_id.as_str()],
            row_to_execution,
        )
        .optional()?
        .ok_or_else(|| AppError::NotFound(format!("execution `{execution_id}` not found")))??;

    if current.status.is_terminal() {
        tx.commit()?;
        return Ok(None);
    }

    let updated_at_ms = now_unix_ms();
    let changed = tx.execute(
        "UPDATE executions
         SET status = ?1, result_message = ?2, result_payload = ?3, updated_at_ms = ?4
         WHERE id = ?5 AND status IN ('pending', 'running')",
        params![
            status.as_str(),
            result_message,
            result_payload,
            updated_at_ms,
            execution_id.as_str()
        ],
    )?;
    if changed == 0 {
        tx.commit()?;
        return Ok(None);
    }

    let summary = truncate_utf8_preview(result_message, EVENT_SUMMARY_MAX_BYTES);
    let mut events = append_room_events_tx(
        &tx,
        &current.room_id,
        &current.agent_id,
        vec![RoomEventKind::ExecutionFinished {
            execution_id: execution_id.clone(),
            status,
            summary: summary.clone(),
        }],
    )?;

    if status == ExecutionStatus::Failed {
        auto_ingest_friction_tx(
            &tx,
            &SYSTEM_FRICTION_MEMORY_ID.into(),
            &current.agent_id,
            Some(&current.room_id),
            &format!(
                "execution_failed: agent `{}` action `{}` failed: {summary}",
                current.agent_id, current.action_id
            ),
            json!({
                "kind": "execution_failed",
                "execution_id": current.id,
                "agent_id": current.agent_id,
                "action_id": current.action_id,
                "result_message": result_message,
            }),
        )?;
    }

    let mut updated = current;
    updated.status = status;
    updated.result_message = result_message.to_string();
    updated.result_payload = result_payload.map(str::to_string);
    updated.updated_at_unix_ms = updated_at_ms;
    tx.commit()?;

    Ok(events.pop().map(|ev| (updated, ev)))
}

pub fn read_execution_input_slice(
    conn: &Connection,
    execution_id: &ExecutionId,
    offset: usize,
    limit: usize,
) -> Result<ExecutionPayloadSlice, AppError> {
    let exec = get_execution(conn, execution_id)?;
    Ok(slice_utf8_payload(
        execution_id,
        &exec.input_json,
        offset,
        limit,
    ))
}

pub fn read_execution_result_slice(
    conn: &Connection,
    execution_id: &ExecutionId,
    offset: usize,
    limit: usize,
) -> Result<ExecutionPayloadSlice, AppError> {
    let exec = get_execution(conn, execution_id)?;
    let payload = exec.result_payload.as_deref().ok_or_else(|| {
        AppError::BadRequest(format!(
            "execution `{execution_id}` has not produced a result payload yet"
        ))
    })?;
    Ok(slice_utf8_payload(execution_id, payload, offset, limit))
}

pub fn cancel_execution(
    conn: &mut Connection,
    execution_id: &ExecutionId,
    canceled_by: &ActorId,
) -> Result<(CancelExecutionResponse, Option<RoomEvent>), AppError> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let current = tx
        .query_row(
            "SELECT id, room_id, agent_id, initiated_by_actor_id, action_id, input_json, status, result_message, result_payload, created_at_ms, updated_at_ms
             FROM executions WHERE id = ?1",
            params![execution_id.as_str()],
            row_to_execution,
        )
        .optional()?
        .ok_or_else(|| AppError::NotFound(format!("execution `{execution_id}` not found")))??;

    if current.status.is_terminal() {
        tx.commit()?;
        return Ok((
            CancelExecutionResponse {
                canceled: false,
                execution: current,
            },
            None,
        ));
    }

    let updated_at_ms = now_unix_ms();
    tx.execute(
        "UPDATE executions SET status = 'canceled', result_message = 'canceled by request', updated_at_ms = ?1
         WHERE id = ?2",
        params![updated_at_ms, execution_id.as_str()],
    )?;

    let mut events = append_room_events_tx(
        &tx,
        &current.room_id,
        canceled_by,
        vec![RoomEventKind::ExecutionCanceled {
            execution_id: execution_id.clone(),
            canceled_by: canceled_by.clone(),
        }],
    )?;

    auto_ingest_friction_tx(
        &tx,
        &SYSTEM_FRICTION_MEMORY_ID.into(),
        canceled_by,
        Some(&current.room_id),
        &format!(
            "execution_canceled: agent `{}` action `{}` canceled by `{}`",
            current.agent_id, current.action_id, canceled_by
        ),
        json!({
            "kind": "execution_canceled",
            "execution_id": current.id,
            "agent_id": current.agent_id,
            "action_id": current.action_id,
            "canceled_by": canceled_by,
        }),
    )?;

    let mut updated = current;
    updated.status = ExecutionStatus::Canceled;
    updated.result_message = "canceled by request".to_string();
    updated.updated_at_unix_ms = updated_at_ms;
    tx.commit()?;

    Ok((
        CancelExecutionResponse {
            canceled: true,
            execution: updated,
        },
        events.pop(),
    ))
}

#[cfg(test)]
pub(crate) fn insert_execution_for_test(
    conn: &Connection,
    execution: &Execution,
) -> Result<(), AppError> {
    conn.execute(
        "INSERT INTO executions
            (id, room_id, agent_id, initiated_by_actor_id, action_id, input_json, status, result_message, result_payload, created_at_ms, updated_at_ms)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
        params![
            execution.id.as_str(),
            execution.room_id.as_str(),
            execution.agent_id.as_str(),
            execution.initiated_by_actor_id.as_str(),
            execution.action_id,
            execution.input_json,
            execution.status.as_str(),
            execution.result_message,
            execution.result_payload,
            execution.created_at_unix_ms,
            execution.updated_at_unix_ms
        ],
    )?;
    Ok(())
}

fn slice_utf8_payload(
    execution_id: &ExecutionId,
    source: &str,
    offset: usize,
    limit: usize,
) -> ExecutionPayloadSlice {
    let total_bytes = source.len();
    let effective_limit = limit.clamp(1, 65_536);
    if offset >= total_bytes {
        return ExecutionPayloadSlice {
            execution_id: execution_id.clone(),
            total_bytes,
            offset: total_bytes,
            limit: effective_limit,
            content: String::new(),
            next_offset: None,
        };
    }

    let start = floor_char_boundary(source, offset);
    let raw_end = start.saturating_add(effective_limit).min(total_bytes);
    let end = floor_char_boundary(source, raw_end).max(start);
    let content = source[start..end].to_string();
    let next_offset = if end < total_bytes { Some(end) } else { None };
    ExecutionPayloadSlice {
        execution_id: execution_id.clone(),
        total_bytes,
        offset: start,
        limit: effective_limit,
        content,
        next_offset,
    }
}

fn parse_execution_status(raw: &str) -> Result<ExecutionStatus, AppError> {
    match raw {
        "pending" => Ok(ExecutionStatus::Pending),
        "running" => Ok(ExecutionStatus::Running),
        "succeeded" => Ok(ExecutionStatus::Succeeded),
        "failed" => Ok(ExecutionStatus::Failed),
        "canceled" => Ok(ExecutionStatus::Canceled),
        _ => Err(AppError::Internal(format!(
            "invalid execution status `{raw}`"
        ))),
    }
}

fn row_to_execution(row: &rusqlite::Row<'_>) -> rusqlite::Result<Result<Execution, AppError>> {
    let id = ExecutionId::new(row.get::<_, String>(0)?);
    let room_id = RoomId::new(row.get::<_, String>(1)?);
    let agent_id = ActorId::new(row.get::<_, String>(2)?);
    let initiated_by_actor_id = ActorId::new(row.get::<_, String>(3)?);
    let action_id: String = row.get(4)?;
    let input_json: String = row.get(5)?;
    let status_raw: String = row.get(6)?;
    let result_message: String = row.get(7)?;
    let result_payload: Option<String> = row.get(8)?;
    let created_at_unix_ms: i64 = row.get(9)?;
    let updated_at_unix_ms: i64 = row.get(10)?;

    Ok((|| {
        let status = parse_execution_status(&status_raw)?;
        Ok(Execution {
            id,
            room_id,
            agent_id,
            initiated_by_actor_id,
            action_id,
            input_json,
            status,
            result_message,
            result_payload,
            created_at_unix_ms,
            updated_at_unix_ms,
        })
    })())
}
