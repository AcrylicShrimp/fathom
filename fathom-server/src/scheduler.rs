use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::{
    DateTime, Datelike, FixedOffset, LocalResult, NaiveDate, NaiveDateTime, TimeZone, Timelike,
};
use chrono_tz::Tz;
use fathom_protocol::{Schedule, ScheduleId, ScheduleRunOutcome, ScheduleSpecKind};
use tokio::sync::watch;
use tokio::task::JoinHandle;

use crate::control::ControlPlane;
use crate::error::AppError;
use crate::util::now_unix_ms;

const MIN_INTERVAL_MS: i64 = 50;
const MAX_DURATION_MS: i64 = 365 * 10 * 86_400_000;
const MAX_CRON_SEARCH_YEARS: i32 = 5;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScheduledTurnOutcome {
    pub outcome: ScheduleRunOutcome,
    pub detail: String,
}

#[derive(Debug, Clone)]
pub struct ClaimedSchedule {
    pub schedule: Schedule,
    pub fired_at_ms: i64,
}

pub struct SchedulerHandle {
    shutdown_tx: watch::Sender<bool>,
    task: JoinHandle<()>,
}

impl Drop for SchedulerHandle {
    fn drop(&mut self) {
        let _ = self.shutdown_tx.send(true);
        self.task.abort();
    }
}

pub struct Scheduler;

impl Scheduler {
    pub fn start(control: ControlPlane) -> Result<SchedulerHandle, AppError> {
        let healed = control.initialize_pending_schedule_next_runs()?;
        if healed > 0 {
            tracing::info!(
                count = healed,
                "initialized missing next_run_ms for persisted schedules"
            );
        }

        let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
        let notify = control.scheduler_notify();
        let in_flight = Arc::new(Mutex::new(BTreeSet::<ScheduleId>::new()));

        let task = tokio::spawn(async move {
            loop {
                if *shutdown_rx.borrow() {
                    break;
                }

                let now_ms = now_unix_ms();
                match control.claim_due_schedules(now_ms) {
                    Ok(claimed_list) => {
                        for claimed in claimed_list {
                            let inserted = in_flight
                                .lock()
                                .map(|mut guard| guard.insert(claimed.schedule.id.clone()))
                                .unwrap_or(false);
                            if !inserted {
                                let _ = control.record_schedule_run_internal(
                                    &claimed.schedule.id,
                                    claimed.fired_at_ms,
                                    ScheduleRunOutcome::Skipped,
                                    "previous run for this schedule is still in progress",
                                );
                                continue;
                            }
                            tokio::spawn(execute_claimed_schedule(
                                control.clone(),
                                claimed,
                                in_flight.clone(),
                            ));
                        }
                    }
                    Err(err) => {
                        tracing::warn!(error = %err, "scheduler failed to claim due schedules");
                    }
                }

                match control.earliest_schedule_next_run_ms() {
                    Ok(Some(next_ms)) => {
                        let delay_ms = next_ms.saturating_sub(now_unix_ms()).max(0) as u64;
                        tokio::select! {
                            changed = shutdown_rx.changed() => {
                                if changed.is_err() || *shutdown_rx.borrow() {
                                    break;
                                }
                            }
                            _ = notify.notified() => {}
                            _ = tokio::time::sleep(Duration::from_millis(delay_ms)) => {}
                        }
                    }
                    Ok(None) => {
                        tokio::select! {
                            changed = shutdown_rx.changed() => {
                                if changed.is_err() || *shutdown_rx.borrow() {
                                    break;
                                }
                            }
                            _ = notify.notified() => {}
                        }
                    }
                    Err(err) => {
                        tracing::warn!(error = %err, "scheduler failed to query earliest next_run_ms");
                        tokio::select! {
                            changed = shutdown_rx.changed() => {
                                if changed.is_err() || *shutdown_rx.borrow() {
                                    break;
                                }
                            }
                            _ = notify.notified() => {}
                            _ = tokio::time::sleep(Duration::from_secs(1)) => {}
                        }
                    }
                }
            }
        });

        Ok(SchedulerHandle { shutdown_tx, task })
    }
}

struct InFlightGuard {
    schedule_id: ScheduleId,
    in_flight: Arc<Mutex<BTreeSet<ScheduleId>>>,
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.in_flight.lock() {
            guard.remove(&self.schedule_id);
        }
    }
}

async fn execute_claimed_schedule(
    control: ControlPlane,
    claimed: ClaimedSchedule,
    in_flight: Arc<Mutex<BTreeSet<ScheduleId>>>,
) {
    let _guard = InFlightGuard {
        schedule_id: claimed.schedule.id.clone(),
        in_flight,
    };

    let result = if let Some(reason) = check_target_eligibility(&control, &claimed.schedule) {
        ScheduledTurnOutcome {
            outcome: ScheduleRunOutcome::Skipped,
            detail: reason,
        }
    } else {
        control
            .dispatch_scheduled_turn(claimed.schedule.clone(), claimed.fired_at_ms)
            .await
    };

    match control.record_schedule_run_internal(
        &claimed.schedule.id,
        claimed.fired_at_ms,
        result.outcome,
        &result.detail,
    ) {
        Ok(Some(run)) => {
            tracing::info!(
                schedule_id = %run.schedule_id,
                run_id = %run.run_id,
                outcome = run.outcome.as_str(),
                detail = %run.detail,
                "scheduled turn completed"
            );
        }
        Ok(None) => {
            tracing::debug!(
                schedule_id = %claimed.schedule.id,
                "schedule was deleted before run audit row could be recorded"
            );
        }
        Err(err) => {
            tracing::warn!(
                schedule_id = %claimed.schedule.id,
                error = %err,
                "failed to persist schedule_runs row"
            );
        }
    }
}

fn check_target_eligibility(control: &ControlPlane, schedule: &Schedule) -> Option<String> {
    let snapshot = control.snapshot();
    let Some(actor) = snapshot.payload.actors.get(&schedule.target_actor_id) else {
        return Some(format!(
            "target actor `{}` not found",
            schedule.target_actor_id
        ));
    };
    if actor.disabled {
        return Some(format!(
            "target actor `{}` is disabled",
            schedule.target_actor_id
        ));
    }
    if !snapshot
        .payload
        .managed_agents
        .contains_key(&schedule.target_actor_id)
    {
        return Some(format!(
            "target actor `{}` is not a managed agent",
            schedule.target_actor_id
        ));
    }

    let room = match control.get_room_internal(&schedule.room_id) {
        Ok(room) => room,
        Err(_) => {
            return Some(format!("target room `{}` not found", schedule.room_id));
        }
    };
    if !room.participants.contains(&schedule.target_actor_id) {
        return Some(format!(
            "target actor `{}` is not a participant in room `{}`",
            schedule.target_actor_id, schedule.room_id
        ));
    }

    None
}

pub fn validate_schedule_spec(
    spec_kind: ScheduleSpecKind,
    spec_expr: &str,
    timezone: &str,
    reference_ms: i64,
) -> Result<i64, AppError> {
    compute_next_run_ms(spec_kind, spec_expr, timezone, reference_ms)
}

pub fn compute_next_run_ms(
    spec_kind: ScheduleSpecKind,
    spec_expr: &str,
    timezone: &str,
    reference_ms: i64,
) -> Result<i64, AppError> {
    let tz = ScheduleTimezone::parse(timezone)?;
    let expr = spec_expr.trim();
    if expr.is_empty() {
        return Err(AppError::BadRequest(
            "schedule spec_expr must not be empty".to_string(),
        ));
    }

    match spec_kind {
        ScheduleSpecKind::At => parse_at_ms(expr, &tz),
        ScheduleSpecKind::After => {
            let duration_ms = parse_duration_ms(expr, 1)?;
            reference_ms.checked_add(duration_ms).ok_or_else(|| {
                AppError::BadRequest("after schedule duration overflows timestamp".to_string())
            })
        }
        ScheduleSpecKind::Interval => {
            let interval_ms = parse_duration_ms(expr, MIN_INTERVAL_MS)?;
            reference_ms.checked_add(interval_ms).ok_or_else(|| {
                AppError::BadRequest("interval schedule duration overflows timestamp".to_string())
            })
        }
        ScheduleSpecKind::Cron => {
            let cron = CronSpec::parse(expr)?;
            cron.next_after(&tz, reference_ms)
        }
    }
}

pub fn compute_next_after_fire(
    spec_kind: ScheduleSpecKind,
    spec_expr: &str,
    timezone: &str,
    fired_at_ms: i64,
) -> Result<(bool, Option<i64>), AppError> {
    match spec_kind {
        ScheduleSpecKind::At | ScheduleSpecKind::After => Ok((false, None)),
        ScheduleSpecKind::Interval | ScheduleSpecKind::Cron => {
            let next_ms = compute_next_run_ms(spec_kind, spec_expr, timezone, fired_at_ms)?;
            Ok((true, Some(next_ms)))
        }
    }
}

#[derive(Debug, Clone, Copy)]
enum ScheduleTimezone {
    Tz(Tz),
    Fixed(FixedOffset),
}

impl ScheduleTimezone {
    fn parse(raw: &str) -> Result<Self, AppError> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(AppError::BadRequest(
                "schedule timezone must not be empty".to_string(),
            ));
        }
        if trimmed.eq_ignore_ascii_case("UTC") || trimmed.eq_ignore_ascii_case("Z") {
            return Ok(Self::Tz(chrono_tz::UTC));
        }
        if let Some(fixed) = parse_fixed_offset(trimmed)? {
            return Ok(Self::Fixed(fixed));
        }
        let tz: Tz = trimmed
            .parse()
            .map_err(|_| AppError::BadRequest(format!("invalid schedule timezone `{trimmed}`")))?;
        Ok(Self::Tz(tz))
    }

    fn local_datetime_to_ms(self, naive: NaiveDateTime) -> LocalResult<i64> {
        match self {
            Self::Tz(tz) => tz
                .from_local_datetime(&naive)
                .map(|dt| dt.timestamp_millis()),
            Self::Fixed(fixed) => fixed
                .from_local_datetime(&naive)
                .map(|dt| dt.timestamp_millis()),
        }
    }

    fn timestamp_ms_to_naive_date_hms(self, ms: i64) -> Result<(NaiveDate, u32, u32), AppError> {
        let utc_dt = DateTime::from_timestamp_millis(ms).ok_or_else(|| {
            AppError::BadRequest(format!("timestamp `{ms}` is out of valid range"))
        })?;
        Ok(match self {
            Self::Tz(tz) => {
                let local = utc_dt.with_timezone(&tz);
                (local.date_naive(), local.hour(), local.minute())
            }
            Self::Fixed(fixed) => {
                let local = utc_dt.with_timezone(&fixed);
                (local.date_naive(), local.hour(), local.minute())
            }
        })
    }
}

fn parse_fixed_offset(s: &str) -> Result<Option<FixedOffset>, AppError> {
    let bytes = s.as_bytes();
    if bytes.is_empty() || (bytes[0] != b'+' && bytes[0] != b'-') {
        return Ok(None);
    }
    let sign = if bytes[0] == b'-' { -1 } else { 1 };
    let rest = &s[1..];
    let (hh_str, mm_str) = if let Some((h, m)) = rest.split_once(':') {
        (h, m)
    } else if rest.len() == 4 {
        (&rest[..2], &rest[2..])
    } else {
        return Err(AppError::BadRequest(format!(
            "invalid fixed offset timezone `{s}` (expected ±HH:MM or ±HHMM)"
        )));
    };

    if hh_str.len() != 2
        || mm_str.len() != 2
        || !hh_str.bytes().all(|b| b.is_ascii_digit())
        || !mm_str.bytes().all(|b| b.is_ascii_digit())
    {
        return Err(AppError::BadRequest(format!(
            "invalid fixed offset timezone `{s}` (expected ±HH:MM or ±HHMM)"
        )));
    }
    let hh: i32 = hh_str.parse().map_err(|_| {
        AppError::BadRequest(format!("invalid hour in fixed offset timezone `{s}`"))
    })?;
    let mm: i32 = mm_str.parse().map_err(|_| {
        AppError::BadRequest(format!("invalid minute in fixed offset timezone `{s}`"))
    })?;
    if hh > 23 || mm > 59 {
        return Err(AppError::BadRequest(format!(
            "fixed offset timezone `{s}` out of range (00:00..=23:59)"
        )));
    }

    let total_secs = (hh * 3600 + mm * 60) * sign;
    let offset = FixedOffset::east_opt(total_secs)
        .ok_or_else(|| AppError::BadRequest(format!("invalid fixed offset timezone `{s}`")))?;
    Ok(Some(offset))
}

fn parse_at_ms(expr: &str, tz: &ScheduleTimezone) -> Result<i64, AppError> {
    if let Ok(dt) = DateTime::parse_from_rfc3339(expr) {
        return Ok(dt.timestamp_millis());
    }

    const LOCAL_FORMATS: &[&str] = &[
        "%Y-%m-%dT%H:%M:%S",
        "%Y-%m-%d %H:%M:%S",
        "%Y-%m-%dT%H:%M",
        "%Y-%m-%d %H:%M",
    ];
    for fmt in LOCAL_FORMATS {
        if let Ok(naive) = NaiveDateTime::parse_from_str(expr, fmt) {
            return match tz.local_datetime_to_ms(naive) {
                LocalResult::Single(ms) | LocalResult::Ambiguous(ms, _) => Ok(ms),
                LocalResult::None => Err(AppError::BadRequest(format!(
                    "local timestamp `{expr}` does not exist in configured timezone (DST spring-forward gap)"
                ))),
            };
        }
    }

    Err(AppError::BadRequest(format!(
        "invalid `at` schedule timestamp `{expr}` (expected RFC3339 or YYYY-MM-DD[T| ]HH:MM[:SS])"
    )))
}

fn parse_duration_ms(expr: &str, min_ms: i64) -> Result<i64, AppError> {
    let mut rest = expr.trim();
    if rest.is_empty() {
        return Err(AppError::BadRequest(
            "duration expression must not be empty".to_string(),
        ));
    }

    let mut total_ms: i64 = 0;
    let mut matched_segment = false;

    while !rest.is_empty() {
        let digit_end = rest.find(|c: char| !c.is_ascii_digit()).ok_or_else(|| {
            AppError::BadRequest(format!(
                "invalid duration `{expr}`: expected unit suffix (`ms`, `s`, `m`, `h`, `d`)"
            ))
        })?;
        if digit_end == 0 {
            return Err(AppError::BadRequest(format!(
                "invalid duration `{expr}`: expected positive integer before unit"
            )));
        }

        let amount: i64 = rest[..digit_end]
            .parse()
            .map_err(|_| AppError::BadRequest(format!("duration `{expr}` overflows integer")))?;
        let after_digits = &rest[digit_end..];

        let (unit_ms, unit_len) = if after_digits.starts_with("ms") {
            (1i64, 2usize)
        } else if after_digits.starts_with('s') {
            (1_000i64, 1usize)
        } else if after_digits.starts_with('m') {
            (60_000i64, 1usize)
        } else if after_digits.starts_with('h') {
            (3_600_000i64, 1usize)
        } else if after_digits.starts_with('d') {
            (86_400_000i64, 1usize)
        } else {
            return Err(AppError::BadRequest(format!(
                "invalid duration unit in `{expr}` (supported: `ms`, `s`, `m`, `h`, `d`)"
            )));
        };

        let segment_ms = amount
            .checked_mul(unit_ms)
            .ok_or_else(|| AppError::BadRequest(format!("duration `{expr}` overflows range")))?;
        total_ms = total_ms
            .checked_add(segment_ms)
            .ok_or_else(|| AppError::BadRequest(format!("duration `{expr}` overflows range")))?;
        if total_ms > MAX_DURATION_MS {
            return Err(AppError::BadRequest(format!(
                "duration `{expr}` exceeds maximum allowed duration of 10 years"
            )));
        }

        matched_segment = true;
        rest = &after_digits[unit_len..];
    }

    if !matched_segment || total_ms < min_ms {
        return Err(AppError::BadRequest(format!(
            "duration `{expr}` must be at least {min_ms}ms"
        )));
    }

    Ok(total_ms)
}

#[derive(Debug, Clone, Copy)]
struct CronField {
    mask: u64,
    is_wildcard: bool,
}

impl CronField {
    fn parse(
        token: &str,
        min: u8,
        max: u8,
        map_seven_to_zero: bool,
        field_name: &str,
    ) -> Result<Self, AppError> {
        let is_wildcard = token == "*";
        let mut mask = 0u64;

        for item in token.split(',') {
            if item.is_empty() {
                return Err(AppError::BadRequest(format!(
                    "invalid cron {field_name} field `{token}`: empty list item"
                )));
            }
            let (range_part, step) = if let Some((left, step_str)) = item.split_once('/') {
                if step_str.is_empty() || !step_str.bytes().all(|b| b.is_ascii_digit()) {
                    return Err(AppError::BadRequest(format!(
                        "invalid cron {field_name} step `{item}`"
                    )));
                }
                let step: usize = step_str.parse().map_err(|_| {
                    AppError::BadRequest(format!("invalid cron {field_name} step `{item}`"))
                })?;
                if step == 0 {
                    return Err(AppError::BadRequest(format!(
                        "cron {field_name} step must be >= 1 in `{item}`"
                    )));
                }
                (left, Some(step))
            } else {
                (item, None)
            };

            let (start, end) = if range_part == "*" {
                (min, max)
            } else if let Some((start_str, end_str)) = range_part.split_once('-') {
                let start = parse_cron_number(start_str, min, max, field_name, item)?;
                let end = parse_cron_number(end_str, min, max, field_name, item)?;
                if start > end {
                    return Err(AppError::BadRequest(format!(
                        "cron {field_name} range start > end in `{item}`"
                    )));
                }
                (start, end)
            } else {
                let n = parse_cron_number(range_part, min, max, field_name, item)?;
                if step.is_some() { (n, max) } else { (n, n) }
            };

            let step_val = step.unwrap_or(1);
            for v in (start..=end).step_by(step_val) {
                let bit = if map_seven_to_zero && v == 7 { 0 } else { v };
                mask |= 1u64 << bit;
            }
        }

        if mask == 0 {
            return Err(AppError::BadRequest(format!(
                "cron {field_name} field `{token}` matched no values"
            )));
        }

        Ok(Self { mask, is_wildcard })
    }

    fn matches(self, val: u8) -> bool {
        (self.mask & (1u64 << val)) != 0
    }
}

fn parse_cron_number(
    s: &str,
    min: u8,
    max: u8,
    field_name: &str,
    context: &str,
) -> Result<u8, AppError> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return Err(AppError::BadRequest(format!(
            "invalid cron {field_name} value `{s}` in `{context}`"
        )));
    }
    let val: u8 = s.parse().map_err(|_| {
        AppError::BadRequest(format!(
            "invalid cron {field_name} value `{s}` in `{context}`"
        ))
    })?;
    if val < min || val > max {
        return Err(AppError::BadRequest(format!(
            "cron {field_name} value `{val}` out of range {min}..={max} in `{context}`"
        )));
    }
    Ok(val)
}

#[derive(Debug, Clone, Copy)]
struct CronSpec {
    minute: CronField,
    hour: CronField,
    dom: CronField,
    month: CronField,
    dow: CronField,
}

impl CronSpec {
    fn parse(expr: &str) -> Result<Self, AppError> {
        let fields: Vec<&str> = expr.split_whitespace().collect();
        if fields.len() != 5 {
            return Err(AppError::BadRequest(format!(
                "invalid 5-field cron expression `{expr}` (found {} fields, expected 5)",
                fields.len()
            )));
        }

        Ok(Self {
            minute: CronField::parse(fields[0], 0, 59, false, "minute")?,
            hour: CronField::parse(fields[1], 0, 23, false, "hour")?,
            dom: CronField::parse(fields[2], 1, 31, false, "day-of-month")?,
            month: CronField::parse(fields[3], 1, 12, false, "month")?,
            dow: CronField::parse(fields[4], 0, 7, true, "day-of-week")?,
        })
    }

    fn next_after(self, tz: &ScheduleTimezone, reference_ms: i64) -> Result<i64, AppError> {
        let next_min_ms = (reference_ms.div_euclid(60_000) + 1)
            .checked_mul(60_000)
            .ok_or_else(|| AppError::BadRequest("cron reference timestamp overflow".to_string()))?;
        let (start_date, start_hour, start_minute) =
            tz.timestamp_ms_to_naive_date_hms(next_min_ms)?;
        let max_year = start_date.year().saturating_add(MAX_CRON_SEARCH_YEARS);

        for year in start_date.year()..=max_year {
            let first_month = if year == start_date.year() {
                start_date.month()
            } else {
                1
            };
            for month in first_month..=12 {
                if !self.month.matches(month as u8) {
                    continue;
                }
                let days = days_in_month(year, month);
                let first_day = if year == start_date.year() && month == start_date.month() {
                    start_date.day()
                } else {
                    1
                };
                for day in first_day..=days {
                    let Some(date) = NaiveDate::from_ymd_opt(year, month, day) else {
                        continue;
                    };
                    let dom_hit = self.dom.matches(day as u8);
                    let dow_hit = self
                        .dow
                        .matches(date.weekday().num_days_from_sunday() as u8);
                    let day_matches = if !self.dom.is_wildcard && !self.dow.is_wildcard {
                        dom_hit || dow_hit
                    } else {
                        dom_hit && dow_hit
                    };
                    if !day_matches {
                        continue;
                    }

                    let first_hour = if date == start_date { start_hour } else { 0 };
                    for hour in first_hour..=23 {
                        if !self.hour.matches(hour as u8) {
                            continue;
                        }
                        let first_minute = if date == start_date && hour == start_hour {
                            start_minute
                        } else {
                            0
                        };
                        for minute in first_minute..=59 {
                            if !self.minute.matches(minute as u8) {
                                continue;
                            }
                            let Some(naive) = date.and_hms_opt(hour, minute, 0) else {
                                continue;
                            };
                            match tz.local_datetime_to_ms(naive) {
                                LocalResult::Single(ms) if ms > reference_ms => return Ok(ms),
                                LocalResult::Ambiguous(first_ms, _second_ms)
                                    if first_ms > reference_ms =>
                                {
                                    return Ok(first_ms);
                                }
                                LocalResult::Single(_)
                                | LocalResult::Ambiguous(_, _)
                                | LocalResult::None => {}
                            }
                        }
                    }
                }
            }
        }

        Err(AppError::BadRequest(
            "cron expression has no valid occurrence within the next 5 years".to_string(),
        ))
    }
}

fn days_in_month(year: i32, month: u32) -> u32 {
    let (next_year, next_month) = if month == 12 {
        (year + 1, 1)
    } else {
        (year, month + 1)
    };
    NaiveDate::from_ymd_opt(next_year, next_month, 1)
        .and_then(|d| d.pred_opt())
        .map_or(28, |d| d.day())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rfc3339_ms(s: &str) -> i64 {
        DateTime::parse_from_rfc3339(s)
            .expect("valid test rfc3339")
            .timestamp_millis()
    }

    #[test]
    fn duration_parsing_validates_compounds_and_minimums() {
        assert_eq!(parse_duration_ms("500ms", 1).expect("500ms"), 500);
        assert_eq!(parse_duration_ms("15m", 50).expect("15m"), 900_000);
        assert_eq!(
            parse_duration_ms("1h30m5s", 50).expect("1h30m5s"),
            5_405_000
        );
        assert_eq!(parse_duration_ms("2d", 50).expect("2d"), 172_800_000);

        assert!(parse_duration_ms("0s", 1).is_err());
        assert!(parse_duration_ms("10ms", MIN_INTERVAL_MS).is_err());
        assert!(parse_duration_ms("abc", 1).is_err());
        assert!(parse_duration_ms("10w", 1).is_err());
        assert!(parse_duration_ms("99999d", 1).is_err());
    }

    #[test]
    fn at_spec_parses_rfc3339_and_local_with_dst_validation() {
        let utc_ms = validate_schedule_spec(ScheduleSpecKind::At, "2026-06-01T12:30:00Z", "UTC", 0)
            .expect("rfc3339");
        assert_eq!(utc_ms, rfc3339_ms("2026-06-01T12:30:00Z"));

        let seoul_ms =
            validate_schedule_spec(ScheduleSpecKind::At, "2026-06-01 09:00", "Asia/Seoul", 0)
                .expect("seoul local");
        assert_eq!(seoul_ms, rfc3339_ms("2026-06-01T00:00:00Z"));

        let gap_err = validate_schedule_spec(
            ScheduleSpecKind::At,
            "2026-03-08T02:30:00",
            "America/New_York",
            0,
        );
        assert!(matches!(gap_err, Err(AppError::BadRequest(_))));

        let bad_tz = validate_schedule_spec(ScheduleSpecKind::After, "5s", "Mars/Olympus", 0);
        assert!(matches!(bad_tz, Err(AppError::BadRequest(_))));
    }

    #[test]
    fn cron_expressions_and_posix_dom_dow_rules() {
        let ref_ms = rfc3339_ms("2026-01-01T10:07:30Z");
        let quarter_hour =
            compute_next_run_ms(ScheduleSpecKind::Cron, "*/15 * * * *", "UTC", ref_ms)
                .expect("*/15");
        assert_eq!(quarter_hour, rfc3339_ms("2026-01-01T10:15:00Z"));

        // 2026-01-01 is Thursday. `0 9 * * 0` and `0 9 * * 7` both target Sunday 2026-01-04.
        let sun_zero =
            compute_next_run_ms(ScheduleSpecKind::Cron, "0 9 * * 0", "UTC", ref_ms).expect("sun 0");
        let sun_seven =
            compute_next_run_ms(ScheduleSpecKind::Cron, "0 9 * * 7", "UTC", ref_ms).expect("sun 7");
        assert_eq!(sun_zero, rfc3339_ms("2026-01-04T09:00:00Z"));
        assert_eq!(sun_zero, sun_seven);

        // Both DOM and DOW restricted -> POSIX OR semantics (matches Jan 2 DOW=5 OR Jan 15 DOM=15).
        let both_restricted =
            compute_next_run_ms(ScheduleSpecKind::Cron, "0 9 15 * 5", "UTC", ref_ms)
                .expect("dom or dow");
        assert_eq!(both_restricted, rfc3339_ms("2026-01-02T09:00:00Z"));

        // Fixed offset +09:00: 2026-01-01T10:07:30Z is 19:07:30+09:00 -> next 20:00+09:00 = 11:00Z.
        let fixed_offset =
            compute_next_run_ms(ScheduleSpecKind::Cron, "0 20 * * *", "+09:00", ref_ms)
                .expect("+09:00");
        assert_eq!(fixed_offset, rfc3339_ms("2026-01-01T11:00:00Z"));

        // Leap year 2028-02-29 from 2026-01-01.
        let leap = compute_next_run_ms(ScheduleSpecKind::Cron, "0 0 29 2 *", "UTC", ref_ms)
            .expect("leap year");
        assert_eq!(leap, rfc3339_ms("2028-02-29T00:00:00Z"));

        // Impossible date and invalid fields rejected cleanly.
        assert!(compute_next_run_ms(ScheduleSpecKind::Cron, "0 0 31 2 *", "UTC", ref_ms).is_err());
        assert!(compute_next_run_ms(ScheduleSpecKind::Cron, "60 * * * *", "UTC", ref_ms).is_err());
        assert!(compute_next_run_ms(ScheduleSpecKind::Cron, "*/0 * * * *", "UTC", ref_ms).is_err());
        assert!(compute_next_run_ms(ScheduleSpecKind::Cron, "* * *", "UTC", ref_ms).is_err());
    }

    #[test]
    fn cron_handles_dst_spring_forward_and_fall_back_without_double_fire() {
        // America/New_York springs forward at 2026-03-08 02:00 EST -> 03:00 EDT.
        let before_spring = rfc3339_ms("2026-03-08T06:30:00Z"); // 01:30 EST
        let next_after_gap = compute_next_run_ms(
            ScheduleSpecKind::Cron,
            "30 2 * * *",
            "America/New_York",
            before_spring,
        )
        .expect("skips non-existent 02:30 on 2026-03-08");
        assert_eq!(next_after_gap, rfc3339_ms("2026-03-09T06:30:00Z")); // 2026-03-09 02:30 EDT

        // America/New_York falls back at 2026-11-01 02:00 EDT -> 01:00 EST.
        let before_fallback = rfc3339_ms("2026-11-01T04:00:00Z"); // 00:00 EDT
        let first_ambiguous = compute_next_run_ms(
            ScheduleSpecKind::Cron,
            "30 1 * * *",
            "America/New_York",
            before_fallback,
        )
        .expect("first 01:30 EDT");
        assert_eq!(first_ambiguous, rfc3339_ms("2026-11-01T05:30:00Z")); // 01:30 EDT

        // Must NOT fire again at 01:30 EST (06:30 UTC); advances to 2026-11-02 01:30 EST.
        let (_, next_after_first) = compute_next_after_fire(
            ScheduleSpecKind::Cron,
            "30 1 * * *",
            "America/New_York",
            first_ambiguous,
        )
        .expect("next after ambiguous fire");
        assert_eq!(next_after_first, Some(rfc3339_ms("2026-11-02T06:30:00Z")));
    }
}
