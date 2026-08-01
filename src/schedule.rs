use std::cmp::max;

use anyhow::{Context, Result, bail};
use chrono::{DateTime, Duration, LocalResult, NaiveDateTime, TimeZone, Timelike, Utc};
use rrule::{Frequency, RRule, RRuleSet, Tz, Unvalidated};

use crate::model::{MissedRunPolicy, Task};

const CATCH_UP_LIMIT: u16 = 16;
const SKIP_GRACE_SECONDS: i64 = 90;

pub fn normalize_rrule(input: &str) -> Result<String> {
    let trimmed = input.trim();
    if trimmed.contains(['\r', '\n']) {
        bail!("schedule must contain one RRULE only; pass DTSTART with --start");
    }
    let rule = trimmed.strip_prefix("RRULE:").unwrap_or(trimmed);
    if rule.is_empty() {
        bail!("RRULE cannot be empty");
    }
    let parsed: RRule<Unvalidated> = rule
        .parse()
        .with_context(|| format!("invalid RFC 5545 RRULE `{rule}`"))?;
    if parsed.get_freq() == Frequency::Secondly {
        bail!("FREQ=SECONDLY is unsupported; the systemd scheduler ticks once per minute");
    }
    if parsed.get_by_second().iter().any(|second| *second != 0) {
        bail!("BYSECOND values other than 0 are unsupported by the minute scheduler");
    }
    Ok(rule.to_owned())
}

pub fn parse_timezone(input: &str) -> Result<Tz> {
    let timezone = input
        .parse::<chrono_tz::Tz>()
        .with_context(|| format!("unknown IANA timezone `{input}`"))?;
    Ok(timezone.into())
}

pub fn resolve_start(input: Option<&str>, timezone: Tz, now: DateTime<Utc>) -> Result<String> {
    let local = match input {
        None => now
            .with_timezone(&timezone)
            .with_second(0)
            .and_then(|value| value.with_nanosecond(0))
            .context("current time is outside the supported calendar range")?,
        Some(value) => {
            if let Ok(fixed) = DateTime::parse_from_rfc3339(value) {
                fixed.with_timezone(&timezone)
            } else {
                let naive = parse_local_datetime(value)?;
                match timezone.from_local_datetime(&naive) {
                    LocalResult::Single(value) => value,
                    LocalResult::Ambiguous(_, _) => bail!(
                        "start `{value}` is ambiguous in {timezone}; use RFC 3339 with an explicit offset"
                    ),
                    LocalResult::None => bail!(
                        "start `{value}` does not exist in {timezone} because of a timezone transition"
                    ),
                }
            }
        }
    };
    if local.second() != 0 || local.nanosecond() != 0 {
        bail!("start seconds must be 00 because schedules run at minute precision");
    }
    Ok(local.format("%Y%m%dT%H%M%S").to_string())
}

fn parse_local_datetime(value: &str) -> Result<NaiveDateTime> {
    for format in ["%Y-%m-%dT%H:%M:%S", "%Y-%m-%dT%H:%M"] {
        if let Ok(result) = NaiveDateTime::parse_from_str(value, format) {
            return Ok(result);
        }
    }
    bail!("start must be RFC 3339 or local YYYY-MM-DDTHH:MM[:SS]")
}

pub fn validate_schedule(rrule: &str, timezone: &str, dtstart: &str) -> Result<()> {
    let _: RRuleSet = schedule_text(rrule, timezone, dtstart)
        .parse()
        .context("RRULE is invalid for the selected DTSTART and timezone")?;
    Ok(())
}

fn schedule_text(rrule: &str, timezone: &str, dtstart: &str) -> String {
    format!("DTSTART;TZID={timezone}:{dtstart}\nRRULE:{rrule}")
}

fn set(task: &Task) -> Result<RRuleSet> {
    schedule_text(&task.rrule, &task.timezone, &task.dtstart)
        .parse()
        .with_context(|| format!("stored schedule for task {} is invalid", task.id))
}

pub fn next_after(task: &Task, after: DateTime<Utc>) -> Result<Option<DateTime<Utc>>> {
    let timezone = parse_timezone(&task.timezone)?;
    let result = set(task)?
        .after(after.with_timezone(&timezone))
        .all(2)
        .dates
        .into_iter()
        .map(|value| value.with_timezone(&Utc))
        .find(|value| *value > after);
    Ok(result)
}

fn between(
    task: &Task,
    after: DateTime<Utc>,
    through: DateTime<Utc>,
    limit: u16,
) -> Result<Vec<DateTime<Utc>>> {
    let timezone = parse_timezone(&task.timezone)?;
    let before = through
        .checked_add_signed(Duration::seconds(1))
        .context("schedule boundary overflow")?;
    let query_limit = limit.saturating_add(1);
    Ok(set(task)?
        .after(after.with_timezone(&timezone))
        .before(before.with_timezone(&timezone))
        .all(query_limit)
        .dates
        .into_iter()
        .map(|value| value.with_timezone(&Utc))
        .filter(|value| *value > after && *value <= through)
        .take(usize::from(limit))
        .collect())
}

fn latest_due(
    task: &Task,
    cursor: DateTime<Utc>,
    now: DateTime<Utc>,
) -> Result<Option<DateTime<Utc>>> {
    let maximum_days = now
        .signed_duration_since(cursor)
        .num_days()
        .saturating_add(1)
        .max(1);
    let mut days = 32_i64.min(maximum_days);
    loop {
        let boundary = now
            .checked_sub_signed(Duration::days(days))
            .context("missed-run lookback is outside the supported calendar range")?;
        let window_start = max(cursor, boundary);
        if let Some(latest) = between(task, window_start, now, u16::MAX)?.pop() {
            return Ok(Some(latest));
        }
        if window_start == cursor {
            return Ok(None);
        }
        days = days.saturating_mul(2).min(maximum_days);
    }
}

pub fn due_occurrences(task: &Task, now: DateTime<Utc>) -> Result<Vec<DateTime<Utc>>> {
    let cursor = task.last_evaluated_at;
    if now <= cursor {
        return Ok(Vec::new());
    }
    match task.missed {
        MissedRunPolicy::Skip => {
            let start = max(cursor, now - Duration::seconds(SKIP_GRACE_SECONDS));
            Ok(between(task, start, now, 2)?
                .into_iter()
                .rev()
                .take(1)
                .collect())
        }
        MissedRunPolicy::RunOnce => Ok(latest_due(task, cursor, now)?.into_iter().collect()),
        MissedRunPolicy::CatchUp => between(task, cursor, now, CATCH_UP_LIMIT),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{ExecutionMode, MissedRunPolicy, OverlapPolicy, TASK_SCHEMA_VERSION, Task};
    use chrono::TimeZone;
    use std::path::PathBuf;
    use uuid::Uuid;

    fn task(rrule: &str, dtstart: &str) -> Task {
        let cursor = Utc.with_ymd_and_hms(2026, 3, 27, 0, 0, 0).unwrap();
        Task {
            schema_version: TASK_SCHEMA_VERSION,
            id: Uuid::nil(),
            name: "test".into(),
            prompt: "test".into(),
            rrule: rrule.into(),
            timezone: "Europe/Warsaw".into(),
            dtstart: dtstart.into(),
            project: PathBuf::from("/tmp"),
            execution: ExecutionMode::Project,
            codex_path: PathBuf::from("/bin/true"),
            model: None,
            reasoning: None,
            sandbox: None,
            network: false,
            overlap: OverlapPolicy::Skip,
            missed: MissedRunPolicy::RunOnce,
            timeout_seconds: 60,
            paused: false,
            created_at: cursor,
            updated_at: cursor,
            last_evaluated_at: cursor,
        }
    }

    #[test]
    fn daily_local_time_survives_dst_change() {
        let task = task("FREQ=DAILY;BYHOUR=9;BYMINUTE=0", "20260327T090000");
        let before = Utc.with_ymd_and_hms(2026, 3, 27, 9, 0, 0).unwrap();
        let first = next_after(&task, before).unwrap().unwrap();
        let second = next_after(&task, first).unwrap().unwrap();
        assert_eq!(first, Utc.with_ymd_and_hms(2026, 3, 28, 8, 0, 0).unwrap());
        assert_eq!(second, Utc.with_ymd_and_hms(2026, 3, 29, 7, 0, 0).unwrap());
    }

    #[test]
    fn rejects_sub_minute_rules() {
        assert!(normalize_rrule("FREQ=SECONDLY;INTERVAL=30").is_err());
        assert!(normalize_rrule("FREQ=MINUTELY;BYSECOND=30").is_err());
        assert_eq!(
            normalize_rrule("RRULE:FREQ=MINUTELY;BYSECOND=0").unwrap(),
            "FREQ=MINUTELY;BYSECOND=0"
        );
    }

    #[test]
    fn missed_run_policies_coalesce_or_bound_backlog() {
        let cursor = Utc.with_ymd_and_hms(2026, 3, 27, 8, 0, 0).unwrap();
        let now = Utc.with_ymd_and_hms(2026, 3, 27, 8, 30, 0).unwrap();
        let mut task = task("FREQ=MINUTELY", "20260327T080000");
        task.timezone = "UTC".into();
        task.last_evaluated_at = cursor;

        task.missed = MissedRunPolicy::RunOnce;
        assert_eq!(due_occurrences(&task, now).unwrap(), vec![now]);

        task.missed = MissedRunPolicy::CatchUp;
        let catch_up = due_occurrences(&task, now).unwrap();
        assert_eq!(catch_up.len(), usize::from(CATCH_UP_LIMIT));
        assert_eq!(catch_up[0], cursor + Duration::minutes(1));
        assert_eq!(catch_up[15], cursor + Duration::minutes(16));
    }
}
