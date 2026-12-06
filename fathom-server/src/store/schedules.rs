use fathom_protocol::{
    ActorId, CreateScheduleRequest, RoomId, Schedule, ScheduleId, ScheduleRun, ScheduleRunOutcome,
    ScheduleSpecKind, UpdateScheduleRequest,
};
use rusqlite::{Connection, OptionalExtension, params};

use crate::error::AppError;
use crate::scheduler::{ClaimedSchedule, compute_next_after_fire, validate_schedule_spec};
use crate::util::{new_id, now_unix_ms};

pub fn create_schedule(
    conn: &Connection,
    created_by: &ActorId,
    req: CreateScheduleRequest,
) -> Result<Schedule, AppError> {
    let spec_expr = req.spec_expr.trim();
    if spec_expr.is_empty() {
        return Err(AppError::BadRequest(
            "schedule spec_expr must not be empty".to_string(),
        ));
    }
    let timezone = req.timezone.trim();
    if timezone.is_empty() {
        return Err(AppError::BadRequest(
            "schedule timezone must not be empty".to_string(),
        ));
    }
    if req.instruction.trim().is_empty() {
        return Err(AppError::BadRequest(
            "schedule instruction must not be empty".to_string(),
        ));
    }

    let now = now_unix_ms();
    let validated_next_ms = validate_schedule_spec(req.spec_kind, spec_expr, timezone, now)?;
    let next_run_ms = if req.enabled {
        Some(validated_next_ms)
    } else {
        None
    };

    let room_exists: Option<String> = conn
        .query_row(
            "SELECT id FROM rooms WHERE id = ?1",
            params![req.room_id.as_str()],
            |row| row.get(0),
        )
        .optional()?;
    if room_exists.is_none() {
        return Err(AppError::NotFound(format!(
            "room `{}` not found",
            req.room_id
        )));
    }

    let id = match req.id {
        Some(id) if !id.as_str().trim().is_empty() => id,
        Some(_) => {
            return Err(AppError::BadRequest(
                "schedule id must not be empty".to_string(),
            ));
        }
        None => ScheduleId::new(new_id("sched")),
    };

    let result = conn.execute(
        "INSERT INTO schedules
            (id, room_id, target_actor_id, created_by, spec_kind, spec_expr, timezone, instruction, enabled, next_run_ms, last_run_ms, created_at_ms, updated_at_ms)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, NULL, ?11, ?12)",
        params![
            id.as_str(),
            req.room_id.as_str(),
            req.target_actor_id.as_str(),
            created_by.as_str(),
            req.spec_kind.as_str(),
            spec_expr,
            timezone,
            req.instruction,
            i32::from(req.enabled),
            next_run_ms,
            now,
            now
        ],
    );

    match result {
        Ok(_) => get_schedule(conn, &id),
        Err(rusqlite::Error::SqliteFailure(inner, _))
            if inner.code == rusqlite::ErrorCode::ConstraintViolation =>
        {
            Err(AppError::conflict(format!(
                "schedule `{id}` already exists"
            )))
        }
        Err(err) => Err(err.into()),
    }
}

pub fn get_schedule(conn: &Connection, id: &ScheduleId) -> Result<Schedule, AppError> {
    conn.query_row(
        "SELECT id, room_id, target_actor_id, created_by, spec_kind, spec_expr, timezone, instruction, enabled, next_run_ms, last_run_ms, created_at_ms, updated_at_ms
         FROM schedules WHERE id = ?1",
        params![id.as_str()],
        row_to_schedule,
    )
    .optional()?
    .ok_or_else(|| AppError::NotFound(format!("schedule `{id}` not found")))?
}

pub fn list_schedules(
    conn: &Connection,
    room_id: Option<&RoomId>,
) -> Result<Vec<Schedule>, AppError> {
    let mut out = Vec::new();
    match room_id {
        Some(room_id) => {
            let mut stmt = conn.prepare(
                "SELECT id, room_id, target_actor_id, created_by, spec_kind, spec_expr, timezone, instruction, enabled, next_run_ms, last_run_ms, created_at_ms, updated_at_ms
                 FROM schedules WHERE room_id = ?1 ORDER BY id ASC",
            )?;
            let rows = stmt.query_map(params![room_id.as_str()], row_to_schedule)?;
            for row in rows {
                out.push(row??);
            }
        }
        None => {
            let mut stmt = conn.prepare(
                "SELECT id, room_id, target_actor_id, created_by, spec_kind, spec_expr, timezone, instruction, enabled, next_run_ms, last_run_ms, created_at_ms, updated_at_ms
                 FROM schedules ORDER BY id ASC",
            )?;
            let rows = stmt.query_map([], row_to_schedule)?;
            for row in rows {
                out.push(row??);
            }
        }
    }
    Ok(out)
}

pub fn update_schedule(
    conn: &Connection,
    id: &ScheduleId,
    req: UpdateScheduleRequest,
) -> Result<Schedule, AppError> {
    let existing = get_schedule(conn, id)?;
    let spec_kind = req.spec_kind.unwrap_or(existing.spec_kind);
    let spec_expr = req
        .spec_expr
        .map(|s| s.trim().to_string())
        .unwrap_or_else(|| existing.spec_expr.clone());
    if spec_expr.is_empty() {
        return Err(AppError::BadRequest(
            "schedule spec_expr must not be empty".to_string(),
        ));
    }
    let timezone = req
        .timezone
        .map(|s| s.trim().to_string())
        .unwrap_or_else(|| existing.timezone.clone());
    if timezone.is_empty() {
        return Err(AppError::BadRequest(
            "schedule timezone must not be empty".to_string(),
        ));
    }
    let instruction = req.instruction.unwrap_or(existing.instruction);
    if instruction.trim().is_empty() {
        return Err(AppError::BadRequest(
            "schedule instruction must not be empty".to_string(),
        ));
    }
    let enabled = req.enabled.unwrap_or(existing.enabled);
    let updated_at_ms = now_unix_ms();

    let validated_next_ms =
        validate_schedule_spec(spec_kind, &spec_expr, &timezone, updated_at_ms)?;
    let next_run_ms = if !enabled {
        None
    } else if !existing.enabled
        || existing.next_run_ms.is_none()
        || spec_kind != existing.spec_kind
        || spec_expr != existing.spec_expr
        || timezone != existing.timezone
    {
        Some(validated_next_ms)
    } else {
        existing.next_run_ms
    };

    conn.execute(
        "UPDATE schedules
         SET spec_kind = ?1, spec_expr = ?2, timezone = ?3, instruction = ?4, enabled = ?5, next_run_ms = ?6, updated_at_ms = ?7
         WHERE id = ?8",
        params![
            spec_kind.as_str(),
            spec_expr,
            timezone,
            instruction,
            i32::from(enabled),
            next_run_ms,
            updated_at_ms,
            id.as_str()
        ],
    )?;

    get_schedule(conn, id)
}

pub fn delete_schedule(conn: &Connection, id: &ScheduleId) -> Result<Schedule, AppError> {
    let existing = get_schedule(conn, id)?;
    conn.execute("DELETE FROM schedules WHERE id = ?1", params![id.as_str()])?;
    Ok(existing)
}

pub fn initialize_missing_next_runs(conn: &mut Connection, now_ms: i64) -> Result<usize, AppError> {
    let tx = conn.transaction()?;
    let pending = {
        let mut stmt = tx.prepare(
            "SELECT id, room_id, target_actor_id, created_by, spec_kind, spec_expr, timezone, instruction, enabled, next_run_ms, last_run_ms, created_at_ms, updated_at_ms
             FROM schedules
             WHERE enabled = 1 AND next_run_ms IS NULL
             ORDER BY id ASC",
        )?;
        let rows = stmt.query_map([], row_to_schedule)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row??);
        }
        out
    };

    let count = pending.len();
    for sched in pending {
        match validate_schedule_spec(sched.spec_kind, &sched.spec_expr, &sched.timezone, now_ms) {
            Ok(next_ms) => {
                tx.execute(
                    "UPDATE schedules SET next_run_ms = ?1, updated_at_ms = ?2 WHERE id = ?3",
                    params![next_ms, now_ms, sched.id.as_str()],
                )?;
            }
            Err(err) => {
                tracing::warn!(
                    schedule_id = %sched.id,
                    error = %err,
                    "disabling legacy schedule with invalid spec"
                );
                tx.execute(
                    "UPDATE schedules SET enabled = 0, next_run_ms = NULL, updated_at_ms = ?1 WHERE id = ?2",
                    params![now_ms, sched.id.as_str()],
                )?;
            }
        }
    }
    tx.commit()?;
    Ok(count)
}

pub fn earliest_next_run_ms(conn: &Connection) -> Result<Option<i64>, AppError> {
    let next_ms: Option<i64> = conn.query_row(
        "SELECT MIN(next_run_ms) FROM schedules WHERE enabled = 1 AND next_run_ms IS NOT NULL",
        [],
        |row| row.get(0),
    )?;
    Ok(next_ms)
}

pub fn claim_due_schedules(
    conn: &mut Connection,
    now_ms: i64,
) -> Result<Vec<ClaimedSchedule>, AppError> {
    let tx = conn.transaction()?;
    let due = {
        let mut stmt = tx.prepare(
            "SELECT id, room_id, target_actor_id, created_by, spec_kind, spec_expr, timezone, instruction, enabled, next_run_ms, last_run_ms, created_at_ms, updated_at_ms
             FROM schedules
             WHERE enabled = 1 AND next_run_ms IS NOT NULL AND next_run_ms <= ?1
             ORDER BY next_run_ms ASC, id ASC",
        )?;
        let rows = stmt.query_map(params![now_ms], row_to_schedule)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row??);
        }
        out
    };

    let mut claimed = Vec::with_capacity(due.len());
    for mut sched in due {
        let (next_enabled, next_run_ms) = match compute_next_after_fire(
            sched.spec_kind,
            &sched.spec_expr,
            &sched.timezone,
            now_ms,
        ) {
            Ok(pair) => pair,
            Err(err) => {
                tracing::warn!(
                    schedule_id = %sched.id,
                    error = %err,
                    "disabling schedule whose next occurrence could not be computed"
                );
                (false, None)
            }
        };

        tx.execute(
            "UPDATE schedules
             SET enabled = ?1, next_run_ms = ?2, last_run_ms = ?3, updated_at_ms = ?3
             WHERE id = ?4",
            params![
                i32::from(next_enabled),
                next_run_ms,
                now_ms,
                sched.id.as_str()
            ],
        )?;

        sched.enabled = next_enabled;
        sched.next_run_ms = next_run_ms;
        sched.last_run_ms = Some(now_ms);
        sched.updated_at_unix_ms = now_ms;

        claimed.push(ClaimedSchedule {
            schedule: sched,
            fired_at_ms: now_ms,
        });
    }
    tx.commit()?;
    Ok(claimed)
}

pub fn record_schedule_run(
    conn: &Connection,
    schedule_id: &ScheduleId,
    fired_at_ms: i64,
    outcome: ScheduleRunOutcome,
    detail: &str,
) -> Result<Option<ScheduleRun>, AppError> {
    let run_id = new_id("srun");
    let result = conn.execute(
        "INSERT INTO schedule_runs (run_id, schedule_id, fired_at_ms, outcome, detail)
         VALUES (?1, ?2, ?3, ?4, ?5)",
        params![
            run_id,
            schedule_id.as_str(),
            fired_at_ms,
            outcome.as_str(),
            detail
        ],
    );
    match result {
        Ok(_) => Ok(Some(ScheduleRun {
            run_id,
            schedule_id: schedule_id.clone(),
            fired_at_ms,
            outcome,
            detail: detail.to_string(),
        })),
        Err(rusqlite::Error::SqliteFailure(inner, _))
            if inner.code == rusqlite::ErrorCode::ConstraintViolation =>
        {
            // Schedule was deleted concurrently while execution was in flight.
            Ok(None)
        }
        Err(err) => Err(err.into()),
    }
}

pub fn list_schedule_runs(
    conn: &Connection,
    schedule_id: &ScheduleId,
) -> Result<Vec<ScheduleRun>, AppError> {
    let _ = get_schedule(conn, schedule_id)?;
    let mut stmt = conn.prepare(
        "SELECT run_id, schedule_id, fired_at_ms, outcome, detail
         FROM schedule_runs WHERE schedule_id = ?1 ORDER BY fired_at_ms DESC, run_id DESC",
    )?;
    let rows = stmt.query_map(params![schedule_id.as_str()], row_to_schedule_run)?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row??);
    }
    Ok(out)
}

fn row_to_schedule(row: &rusqlite::Row<'_>) -> rusqlite::Result<Result<Schedule, AppError>> {
    let id = ScheduleId::new(row.get::<_, String>(0)?);
    let room_id = RoomId::new(row.get::<_, String>(1)?);
    let target_actor_id = ActorId::new(row.get::<_, String>(2)?);
    let created_by = ActorId::new(row.get::<_, String>(3)?);
    let spec_kind_raw: String = row.get(4)?;
    let spec_expr: String = row.get(5)?;
    let timezone: String = row.get(6)?;
    let instruction: String = row.get(7)?;
    let enabled: i32 = row.get(8)?;
    let next_run_ms: Option<i64> = row.get(9)?;
    let last_run_ms: Option<i64> = row.get(10)?;
    let created_at_unix_ms: i64 = row.get(11)?;
    let updated_at_unix_ms: i64 = row.get(12)?;

    Ok((|| {
        let spec_kind = ScheduleSpecKind::parse(&spec_kind_raw).ok_or_else(|| {
            AppError::Internal(format!("invalid schedule spec_kind `{spec_kind_raw}`"))
        })?;
        Ok(Schedule {
            id,
            room_id,
            target_actor_id,
            created_by,
            spec_kind,
            spec_expr,
            timezone,
            instruction,
            enabled: enabled != 0,
            next_run_ms,
            last_run_ms,
            created_at_unix_ms,
            updated_at_unix_ms,
        })
    })())
}

fn row_to_schedule_run(row: &rusqlite::Row<'_>) -> rusqlite::Result<Result<ScheduleRun, AppError>> {
    let run_id: String = row.get(0)?;
    let schedule_id = ScheduleId::new(row.get::<_, String>(1)?);
    let fired_at_ms: i64 = row.get(2)?;
    let outcome_raw: String = row.get(3)?;
    let detail: String = row.get(4)?;

    Ok((|| {
        let outcome = ScheduleRunOutcome::parse(&outcome_raw).ok_or_else(|| {
            AppError::Internal(format!("invalid schedule_run outcome `{outcome_raw}`"))
        })?;
        Ok(ScheduleRun {
            run_id,
            schedule_id,
            fired_at_ms,
            outcome,
            detail,
        })
    })())
}
