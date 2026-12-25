//! Travel/sickness blocks: persistent owner overrides.
use std::collections::BTreeSet;

use jiff::civil::Date;
use serde_json::{Value, json};

use crate::db::models::{AvailabilityBlock, BlockKind, BlockStatus, PlannedSession, SessionStatus, WorkoutSession};
use crate::db::{Connection, new_id};
use crate::domain::calendar::week_of;
use crate::domain::core::mutate;
use crate::domain::notifications::cancel_session_jobs;
use crate::domain::planning::Interval;
use crate::domain::profile::get_profile;
use crate::domain::replanning::{commit_upcoming, expanded, inspect_weeks, retire_session};
use crate::error::Result;
use crate::time::Ts;

/// Active blocks overlapping [start, end).
pub fn blocks(db: &Connection, start: Ts, end: Ts) -> Result<Vec<Interval>> {
    let rows =
        AvailabilityBlock::select(db, "WHERE status = 'ACTIVE' AND start_at < ?1 AND end_at > ?2", (end, start))?;
    Ok(rows.into_iter().map(|row| Interval { start: row.start_at, end: row.end_at }).collect())
}

/// A block covers the session including prep and travel.
pub fn session_blocked(db: &Connection, session: &PlannedSession) -> Result<bool> {
    let (prep, home) = expanded(session, &get_profile(db)?);
    Ok(!blocks(db, prep, home)?.is_empty())
}

pub fn list_blocks(db: &Connection, now: Ts) -> Result<Vec<Value>> {
    Ok(AvailabilityBlock::select(db, "ORDER BY start_at, id", [])?
        .into_iter()
        .map(|row| {
            json!({"id": row.id, "kind": row.kind, "status": row.status, "start": row.start_at, "end": row.end_at,
            "in_effect": row.status == BlockStatus::Active && row.start_at <= now && now < row.end_at})
        })
        .collect())
}

/// This week, next week and every week with an upcoming open session.
pub fn affected_weeks(db: &Connection, now: Ts) -> Result<BTreeSet<Date>> {
    let tz = get_profile(db)?.tz();
    let mut weeks = BTreeSet::from([week_of(now, &tz), week_of(now + jiff::SignedDuration::from_hours(24 * 7), &tz)]);
    for row in
        PlannedSession::select(db, "WHERE status IN ('TENTATIVE', 'COMMITTED') AND planned_start_at > ?1", [now])?
    {
        weeks.insert(week_of(row.planned_start_at, &tz));
    }
    Ok(weeks)
}

/// Owner is away/sick/busy over [start, end): reminders in that window stop, and when
/// `cancel_sessions` is true any open unstarted sessions in that window are cancelled cleanly.
/// Starting a workout during the block still works and automatically ends the pause.
pub fn add(
    db: &Connection,
    start: Ts,
    end: Ts,
    kind: BlockKind,
    cancel_sessions: bool,
    now: Ts,
    request_id: &str,
) -> Result<Value> {
    if start >= end {
        crate::bail!("INVALID_INTERVAL", "Interval end must follow start");
    }
    let intent = json!({"start": start, "end": end, "kind": kind, "cancel_sessions": cancel_sessions});
    mutate(db, "availability.added", request_id, intent, now, || {
        let profile = get_profile(db)?;
        let row = AvailabilityBlock {
            id: new_id(),
            start_at: start,
            end_at: end,
            kind,
            status: BlockStatus::Active,
            created_at: now,
            retracted_at: None,
        };
        row.insert(db)?;
        let mut cancelled = Vec::new();
        for mut plan in PlannedSession::select(
            db,
            "WHERE status IN ('TENTATIVE', 'COMMITTED') AND planned_end_at >= ?1 ORDER BY rowid",
            [now],
        )? {
            let (prep, home) = expanded(&plan, &profile);
            if prep < end && home > start {
                let trained =
                    WorkoutSession::first(db, "WHERE planned_session_id = ?1 AND started_at IS NOT NULL", [&plan.id])?
                        .is_some();
                if cancel_sessions && !trained {
                    retire_session(db, &mut plan, SessionStatus::Cancelled, now)?;
                    cancelled.push(plan.id);
                } else {
                    cancel_session_jobs(db, &plan.id, now)?;
                }
            }
        }
        let warnings = if cancel_sessions { vec![] } else { inspect_weeks(db, &affected_weeks(db, now)?, now)? };
        Ok(json!({
            "block_id": row.id,
            "kind": kind,
            "start": start,
            "end": end,
            "cancelled_sessions": cancelled,
            "warnings": warnings,
        }))
    })
}

/// Auto-lift any active time-off block covering `now` when the owner chooses to start a workout.
/// Rules are defaults, never lockouts.
pub fn resume_if_blocked(db: &Connection, now: Ts) -> Result<usize> {
    let active = AvailabilityBlock::select(
        db,
        "WHERE status = 'ACTIVE' AND start_at <= ?1 AND end_at > ?1 ORDER BY start_at",
        [now],
    )?;
    let count = active.len();
    for mut block in active {
        block.status = BlockStatus::Retracted;
        block.retracted_at = Some(now);
        block.update(db)?;
    }
    if count > 0 {
        commit_upcoming(db, now)?;
    }
    Ok(count)
}

/// After an active time-off block ends, if the owner hasn't trained since it began and has no
/// upcoming sessions in the next 7 days, emit one gentle check-in wake.
pub fn check_ended_pauses(db: &Connection, now: Ts) -> Result<Vec<String>> {
    let window = now - jiff::SignedDuration::from_hours(48);
    let next_week = now + jiff::SignedDuration::from_hours(24 * 7);
    let ended = AvailabilityBlock::select(
        db,
        "WHERE status = 'ACTIVE' AND end_at <= ?1 AND end_at >= ?2 ORDER BY end_at",
        (now, window),
    )?;
    let mut nudged = Vec::new();
    for block in ended {
        let trained = WorkoutSession::first(db, "WHERE started_at >= ?1", [block.start_at])?.is_some();
        let has_upcoming = PlannedSession::first(
            db,
            "WHERE status IN ('TENTATIVE', 'COMMITTED') AND planned_start_at >= ?1 AND planned_start_at < ?2",
            (now, next_week),
        )?
        .is_some();
        if trained || has_upcoming {
            continue;
        }
        crate::domain::events::request(
            db,
            "planning.attention",
            json!({
                "reason": "pause_ended",
                "block_id": block.id,
                "kind": block.kind,
                "instruction": "The owner's time-off pause just ended and nothing is planned for the next 7 days. Send one short, low-pressure line asking if they're ready to ease back in or want a few more days.",
            }),
            now,
        )?;
        nudged.push(block.id);
    }
    Ok(nudged)
}

/// Remove a block; planning around it resumes.
pub fn retract(db: &Connection, block_id: &str, now: Ts, request_id: &str) -> Result<Value> {
    mutate(db, "availability.retracted", request_id, json!({"block_id": block_id}), now, || {
        let Some(mut row) = AvailabilityBlock::get(db, block_id)? else {
            crate::bail!("AVAILABILITY_NOT_FOUND", "Unknown availability block");
        };
        if now < row.created_at {
            crate::bail!("TIME_REVERSED", "Retraction precedes availability creation");
        }
        row.status = BlockStatus::Retracted;
        row.retracted_at = Some(now);
        row.update(db)?;
        let warnings = inspect_weeks(db, &affected_weeks(db, now)?, now)?;
        commit_upcoming(db, now)?;
        Ok(json!({"block_id": row.id, "status": row.status, "warnings": warnings,
            "instruction": "Availability override removed. Valid future planning resumed."}))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::models::NotificationJob;
    use crate::domain::notifications::schedule_session_jobs;
    use crate::domain::weekly::weekly_plan;
    use crate::domain::workout::start;

    /// Sunday 2026-10-11 19:00 Berlin, plus `minutes`.
    fn sunday(minutes: i64) -> Ts {
        Ts::parse("2026-10-11T17:00:00+00:00", None).unwrap().mins(minutes)
    }

    fn db() -> Connection {
        crate::db::test::with_short_template()
    }

    fn pending_jobs(db: &Connection, session_id: Option<&str>) -> usize {
        NotificationJob::select(db, "WHERE status = 'PENDING'", [])
            .unwrap()
            .into_iter()
            .filter(|j| session_id.is_none() || j.planned_session_id.as_deref() == session_id)
            .count()
    }

    fn first_session_locked(db: &Connection) -> PlannedSession {
        let id =
            weekly_plan(db, "short", sunday(0)).unwrap()["plan"]["sessions"][0]["id"].as_str().unwrap().to_string();
        let mut row = PlannedSession::get(db, &id).unwrap().unwrap();
        row.user_locked = true;
        row.update(db).unwrap();
        row
    }

    #[test]
    fn pause_cancels_sessions_auto_lifts_on_start_and_nudges_when_ended() {
        let db = db();
        weekly_plan(&db, "short", sunday(0)).unwrap();
        let end = sunday(6 * 24 * 60);
        let result = add(&db, sunday(0), end, BlockKind::Sick, true, sunday(0), "pause").unwrap();
        assert!(!result["data"]["cancelled_sessions"].as_array().unwrap().is_empty());
        assert!(PlannedSession::select(&db, "WHERE status IN ('TENTATIVE', 'COMMITTED')", []).unwrap().is_empty());
        assert_eq!(pending_jobs(&db, None), 0);

        // When the pause ends with no workouts and nothing planned, check_ended_pauses emits one nudge.
        let nudged = check_ended_pauses(&db, end.mins(60)).unwrap();
        assert_eq!(nudged.len(), 1);
        let pause_wakes = || {
            crate::domain::events::wake_pending(&db)
                .unwrap()
                .into_iter()
                .filter(|e| e["payload"]["reason"] == "pause_ended")
                .count()
        };
        assert_eq!(pause_wakes(), 1);
        // Deduplicated: calling again emits nothing new.
        check_ended_pauses(&db, end.mins(120)).unwrap();
        assert_eq!(pause_wakes(), 1);

        // Starting a workout mid-pause succeeds immediately and auto-lifts the covering block.
        let b2 = add(&db, end.mins(180), end.mins(48 * 60), BlockKind::Travel, true, end.mins(180), "pause-2").unwrap();
        let b2_id = b2["data"]["block_id"].as_str().unwrap();
        start(&db, Some("short"), None, false, end.mins(240), "early-return").unwrap();
        assert_eq!(AvailabilityBlock::get(&db, b2_id).unwrap().unwrap().status, BlockStatus::Retracted);
    }

    #[test]
    fn pause_without_cancel_preserves_locked_slot_until_retracted() {
        let db = db();
        let row = first_session_locked(&db);
        let block = add(&db, sunday(0), sunday(2 * 24 * 60), BlockKind::Travel, false, sunday(0), "travel").unwrap();
        let warnings = block["data"]["warnings"].as_array().unwrap();
        assert!(
            warnings.iter().any(|w| w.as_str().unwrap().starts_with(&format!("Session {}:", row.id))),
            "{warnings:?}"
        );
        assert_eq!(PlannedSession::get(&db, &row.id).unwrap().unwrap().planned_start_at, row.planned_start_at);
        schedule_session_jobs(&db, &PlannedSession::get(&db, &row.id).unwrap().unwrap(), sunday(0)).unwrap();
        assert_eq!(pending_jobs(&db, Some(&row.id)), 0);
        retract(&db, block["data"]["block_id"].as_str().unwrap(), sunday(1), "back-early").unwrap();
        assert!(pending_jobs(&db, Some(&row.id)) > 0);
        let after = PlannedSession::get(&db, &row.id).unwrap().unwrap();
        assert!(after.user_locked && after.planned_start_at == row.planned_start_at);
    }
}
