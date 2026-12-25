//! Rolling maintenance, weekly audit and the Sunday briefing.
use std::collections::{BTreeSet, HashMap};

use jiff::SignedDuration;
use jiff::civil::Date;
use jiff::tz::TimeZone;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::db::Connection;
use crate::db::models::{
    AgentEvent, CrowdFeedback, OnboardingState, PlannedSession, SessionReminder, SessionStatus, SetLog, SetType,
    WorkoutExercise, WorkoutSession, WorkoutTemplate,
};
use crate::domain::availability::session_blocked;
use crate::domain::calendar::{allocation, get_week, week_of};
use crate::domain::core::emit;
use crate::domain::crowd::CrowdModel;
use crate::domain::profile::get_profile;
use crate::domain::replanning::{commit_upcoming, inspect_weeks, retire_session};
use crate::domain::scheduling::draft_week;
use crate::domain::templates::get_template;
use crate::domain::workout::{format_time, g};
use crate::domain::{highlights, trends};
use crate::error::Result;
use crate::time::Ts;

const NO_SHOW_AFTER: SignedDuration = SignedDuration::from_mins(30);
const CROWD_RECHECK: SignedDuration = SignedDuration::from_mins(30);
pub(crate) const STALE_WORKOUT: SignedDuration = SignedDuration::from_hours(3);
const DAY: SignedDuration = SignedDuration::from_hours(24);

fn days(n: i64) -> jiff::Span {
    jiff::Span::new().days(n)
}

fn median(values: &[i64]) -> Option<Value> {
    if values.is_empty() {
        return None;
    }
    let mut sorted = values.to_vec();
    sorted.sort_unstable();
    let n = sorted.len();
    Some(if n % 2 == 1 { json!(sorted[n / 2]) } else { json!((sorted[n / 2 - 1] + sorted[n / 2]) as f64 / 2.0) })
}

/// What happened in a week: completed workouts vs target, each workout's outcome, sets, durations.
pub fn audit_week(db: &Connection, week_start: Date, now: Ts) -> Result<Value> {
    crate::domain::planning::require_monday(week_start)?;
    let profile = get_profile(db)?;
    let tz = profile.tz();
    let workouts =
        WorkoutSession::select(db, "WHERE status = 'PLAN_UPDATED' AND completed_at <= ?1 ORDER BY rowid", [now])?;
    let completed: Vec<&WorkoutSession> =
        workouts.iter().filter(|w| w.started_at.is_some_and(|s| week_of(s, &tz) == week_start)).collect();
    let mut sets: Vec<SetLog> = Vec::new();
    let mut labels: Vec<CrowdFeedback> = Vec::new();
    for w in &completed {
        sets.extend(SetLog::select(
            db,
            "WHERE workout_exercise_id IN (SELECT id FROM workout_exercise WHERE workout_session_id = ?1)",
            [&w.id],
        )?);
        labels.extend(CrowdFeedback::select(db, "WHERE workout_session_id = ?1", [&w.id])?);
    }
    let plans: Vec<PlannedSession> = PlannedSession::select(db, "ORDER BY planned_start_at, rowid", [])?
        .into_iter()
        .filter(|p| week_of(p.planned_start_at, &tz) == week_start)
        .collect();
    let rotates = OnboardingState::get(db, 1)?.is_some_and(|o| o.split_json.0.len() >= 2);
    let durations: Vec<i64> = completed.iter().filter_map(|w| w.actual_duration_seconds).collect();
    Ok(
        json!({"week_start": week_start.to_string(), "completed_workouts": completed.len(), "target_sessions": profile.weekly_target_sessions,
        "workouts": workout_outcomes(&plans, &completed, rotates),
        "working_sets": sets.iter().filter(|s| s.set_type == SetType::Working).count(), "warmup_sets": sets.iter().filter(|s| s.set_type == SetType::Warmup).count(),
        "median_duration_seconds": median(&durations), "crowd_labels": labels.len()}),
    )
}

/// Unstarted slot is missed once its local day is over (and its planned window has ended); never
/// fabricated completion. Calendar history stays.
pub fn mark_missed(db: &Connection, now: Ts) -> Result<Vec<String>> {
    let tz = get_profile(db)?.tz();
    let today_midnight = Ts(now.local(&tz).date().to_zoned(tz)?.timestamp());
    let mut ids = Vec::new();
    for mut plan in PlannedSession::select(
        db,
        "WHERE status IN ('TENTATIVE', 'COMMITTED') AND planned_start_at < ?1 AND planned_end_at < ?2 ORDER BY rowid",
        (today_midnight, now),
    )? {
        retire_session(db, &mut plan, SessionStatus::Missed, now)?;
        emit(
            db,
            "workout.missed",
            now,
            json!({"session_id": plan.id, "reason": "planned_window_elapsed_without_start"}),
        )?;
        ids.push(plan.id);
    }
    Ok(ids)
}

/// 30 min into an unstarted committed slot: one event, sent as the session's last reminder with Start,
/// Skip and Move buttons (skip and move go to the agent). An elapsed slot still ends as MISSED.
pub fn no_show_nudges(db: &Connection, now: Ts) -> Result<Vec<(String, String, String)>> {
    let profile = get_profile(db)?;
    if !profile.session_reminders.contains(&SessionReminder::NoShow) {
        return Ok(vec![]);
    }
    let tz = profile.tz();
    let mut nudges = Vec::new();
    for session in PlannedSession::select(
        db,
        "WHERE status = 'COMMITTED' AND planned_start_at <= ?1 AND planned_end_at > ?2 ORDER BY rowid",
        (now - NO_SHOW_AFTER, now),
    )? {
        let key = format!("no-show:{}:{}", session.id, session.planned_start_at);
        if AgentEvent::first(db, "WHERE correlation_id = ?1", [&key])?.is_some() || session_blocked(db, &session)? {
            continue;
        }
        // A workout started from chat without the session still means the owner showed up.
        if WorkoutSession::first(db, "WHERE started_at >= ?1", [session.prep_start_at])?.is_some() {
            db.execute(
                "UPDATE agent_event SET handled_at = ?1 WHERE type = 'planning.no_show' AND handled_at IS NULL AND payload_json ->> 'session_id' = ?2",
                (now, &session.id),
            )?;
            continue;
        }
        let name = session.plan("template").and_then(|t| t.get("name")).and_then(Value::as_str).unwrap_or("Workout");
        let message = format!(
            "⏰ {name} was planned for {} and hasn't started.",
            session.planned_start_at.local(&tz).strftime("%H:%M")
        );
        let mut event = emit(
            db,
            "planning.no_show",
            now,
            json!({"session_id": session.id, "start": session.planned_start_at, "message": message}),
        )?;
        event.correlation_id = Some(key);
        event.update(db)?;
        nudges.push((event.id, session.id, message));
    }
    Ok(nudges)
}

/// Idempotency key for a week's first plan: stable through quiet watcher ticks; profile changes (or a
/// new day) retry an impossible week.
fn first_plan_key(db: &Connection, week: Date, now: Ts, template_id: &str) -> Result<String> {
    let profile = get_profile(db)?;
    let material =
        json!({"profile": profile, "template": template_id, "day": now.local(&profile.tz()).date().to_string()});
    let digest = hex::encode(Sha256::digest(material.to_string()));
    Ok(format!("rolling:{week}:{}", &digest[..32]))
}

/// What became of each workout slot in the week, in order, e.g. pull completed, legs missed, push skipped.
/// With a split rotation a missed or skipped workout moves on to the next slot, so a later slot of the same
/// workout supersedes it: Legs missed Thursday, carried to Friday and missed again is one missed workout,
/// not two. Cancelled slots were moved or dropped, so they don't count.
fn workout_outcomes(plans: &[PlannedSession], completed: &[&WorkoutSession], rotates: bool) -> Vec<Value> {
    let mut outcomes: Vec<(String, &str)> = Vec::new();
    for plan in plans {
        let outcome = match plan.status {
            SessionStatus::Cancelled => continue,
            SessionStatus::Missed => "missed",
            SessionStatus::Skipped => "skipped",
            SessionStatus::Started | SessionStatus::Completed => "completed",
            SessionStatus::Tentative | SessionStatus::Committed => "planned",
        };
        let workout = plan.workout_template_id.clone().unwrap_or_default();
        let carried =
            outcomes.iter().rposition(|(w, o)| *w == workout && matches!(*o, "missed" | "skipped")).filter(|_| rotates);
        match carried {
            Some(i) => outcomes[i].1 = outcome,
            None => outcomes.push((workout, outcome)),
        }
    }
    // Workouts started without a planned slot.
    for workout in completed.iter().filter(|w| w.planned_session_id.is_none()) {
        outcomes.push((workout.template_id.clone().unwrap_or_default(), "completed"));
    }
    outcomes.into_iter().map(|(workout, outcome)| json!({"workout": workout, "outcome": outcome})).collect()
}

/// Flag an idle workout once; the agent decides whether the owner paused or finished. Logged
/// sets and unfinished movements stay intact until that decision.
pub fn detect_stale_workouts(db: &Connection, now: Ts) -> Result<Vec<String>> {
    let mut ids = Vec::new();
    for workout in WorkoutSession::select(
        db,
        "WHERE status != 'PLAN_UPDATED' AND last_action_at < ?1 ORDER BY rowid",
        [now - STALE_WORKOUT],
    )? {
        crate::domain::events::request(
            db,
            "workout.stale",
            json!({"workout_id": workout.id, "last_action_at": workout.last_action_at}),
            now,
        )?;
        ids.push(workout.id);
    }
    Ok(ids)
}

/// Close STARTED slots whose window is over and that no unfinished workout keeps open. A workout
/// that ran without the slot (started from chat while the slot was set STARTED by hand) is linked and
/// the slot completed, so it counts once; with no workout of its template that day, the slot was missed.
pub fn close_started_slots(db: &Connection, now: Ts) -> Result<Vec<String>> {
    let tz = get_profile(db)?.tz();
    let mut closed = Vec::new();
    for mut plan in
        PlannedSession::select(db, "WHERE status = 'STARTED' AND planned_end_at < ?1 ORDER BY rowid", [now])?
    {
        let day = plan.planned_start_at.local(&tz).date();
        // Its own workouts first, then same-template ones that day that no slot claims.
        let workouts: Vec<WorkoutSession> = WorkoutSession::select(
            db,
            "WHERE planned_session_id = ?1 OR (planned_session_id IS NULL AND template_id = ?2)
             ORDER BY planned_session_id IS NULL, started_at",
            (&plan.id, &plan.workout_template_id),
        )?
        .into_iter()
        .filter(|w| w.planned_session_id.is_some() || w.started_at.is_some_and(|s| s.local(&tz).date() == day))
        .collect();
        // Still running (stale ones are flagged to the agent): finishing it settles the slot.
        if workouts.iter().any(|w| w.completed_at.is_none()) {
            continue;
        }
        match workouts.into_iter().next() {
            Some(mut workout) => {
                workout.planned_session_id = Some(plan.id.clone());
                workout.update(db)?;
                plan.status = SessionStatus::Completed;
                plan.update(db)?;
                emit(db, "workout.linked", now, json!({"session_id": plan.id, "workout_id": workout.id}))?;
            }
            None => {
                retire_session(db, &mut plan, SessionStatus::Missed, now)?;
                emit(db, "workout.missed", now, json!({"session_id": plan.id, "reason": "started_without_workout"}))?;
            }
        }
        closed.push(plan.id);
    }
    Ok(closed)
}

/// Worth updating the stored forecast: first data, a different feel, or ≥3 people and ≥25% change.
fn significant(old: Option<&Value>, new: Option<&Value>) -> bool {
    let Some(new) = new.filter(|n| n.as_object().is_some_and(|o| !o.is_empty())) else { return false };
    let Some(old) = old.filter(|o| o.as_object().is_some_and(|o| !o.is_empty())) else { return true };
    if old.get("feel") != new.get("feel") {
        return true;
    }
    match (old.get("count").and_then(Value::as_f64), new.get("count").and_then(Value::as_f64)) {
        (Some(before), Some(after)) => {
            (after - before).abs() >= 3.0 && (after - before).abs() >= 0.25 * before.max(1.0)
        }
        (before, after) => before != after,
    }
}

/// Keep each session's crowd forecast current without churn: fill unknown forecasts, then re-check
/// sessions in the next 24 h every 30 min and update only on a significant change. Nothing within 1 h of
/// start, so imminent reminders aren't rescheduled.
pub fn refresh_crowd(db: &Connection, now: Ts) -> Result<Vec<Value>> {
    let model = CrowdModel::new(db, now)?;
    let mut changed = Vec::new();
    for mut session in PlannedSession::select(
        db,
        "WHERE status IN ('TENTATIVE', 'COMMITTED') AND planned_start_at > ?1 ORDER BY rowid",
        [now.mins(60)],
    )? {
        let old = session.plan("crowd_forecast").filter(|v| v.as_object().is_some_and(|o| !o.is_empty())).cloned();
        let checked = session.plan("crowd_checked_at").and_then(Value::as_str).and_then(|s| Ts::parse(s, None).ok());
        if old.is_some() && (session.planned_start_at > now + DAY || checked.is_some_and(|c| now - c < CROWD_RECHECK)) {
            continue;
        }
        let new = model.forecast(session.planned_start_at);
        let update = significant(old.as_ref(), new.as_ref());
        session.merge_plan(json!({"crowd_checked_at": now}));
        if update {
            session.merge_plan(json!({"crowd_forecast": new}));
            session.source_revision += 1;
        }
        session.save(db)?;
        if update {
            changed.push(json!({"session_id": session.id, "forecast": new}));
        }
    }
    Ok(changed)
}

/// Planned sessions store a copy of their template. After template edits or swaps, re-allocate from the
/// current template so the session and the workout use today's plan.
pub fn refresh_plans(db: &Connection) -> Result<Vec<String>> {
    let mut changed = Vec::new();
    for mut session in PlannedSession::select(
        db,
        "WHERE status IN ('TENTATIVE', 'COMMITTED') AND workout_template_id IS NOT NULL ORDER BY rowid",
        [],
    )? {
        let template_id = session.workout_template_id.clone().expect("filtered");
        if WorkoutTemplate::get(db, &template_id)?.is_none() {
            continue;
        }
        let current = serde_json::to_value(get_template(db, &template_id)?)?;
        let stored = session.plan("template").cloned().unwrap_or(json!({}));
        // Allocation tunes set duration from history; only the plan itself matters here.
        if ["name", "exercises", "alternatives"].iter().all(|k| stored.get(*k) == current.get(*k)) {
            continue;
        }
        session.workout_plan_json.0 = session.crowd_keys();
        allocation(db, &mut session)?;
        session.source_revision += 1;
        session.save(db)?;
        changed.push(session.id);
    }
    Ok(changed)
}

/// Draft the owner's very first week right after onboarding finishes: starts tomorrow (never
/// ambushing them with an immediate "Gym soon" reminder on setup day) and skips raising a shortfall
/// wake for the partial week. That is tomorrow's week: finished on a Sunday, it is next week, else
/// the wrap-up had no session to propose (2026-11-22). Returns the drafted week snapshot for the
/// wrap-up message.
pub fn draft_first_week(db: &Connection, template_id: &str, now: Ts) -> Result<Value> {
    get_template(db, template_id)?;
    let tz = get_profile(db)?.tz();
    let tomorrow = Ts(now.local(&tz).date().tomorrow()?.to_zoned(tz.clone())?.timestamp());
    let week = week_of(tomorrow, &tz);
    if PlannedSession::first(db, "WHERE week_id = ?1", [week.to_string()])?.is_none() {
        let key = first_plan_key(db, week, now, template_id)?;
        draft_week(db, week, now, Some(tomorrow), Some(&key), Some(template_id), true, &[])?;
        commit_upcoming(db, now)?;
    }
    get_week(db, week)
}

/// Deterministic upkeep: mark elapsed slots missed, close elapsed STARTED slots, inspect conflicts,
/// draft the current week when it is empty, refresh unlocked plan snapshots/crowd, and reconcile reminder
/// jobs.
/// Next week is planned only by the Sunday run (`weekly_plan`); if that run never happened, the
/// current week is drafted here once it starts. That draft is unrequested, so it starts tomorrow: drafted
/// right after setup, it put a workout an hour out and sent "Gym soon" a minute later (2026-11-21).
/// Today's session is the agent's to place when the owner asks for one. Trade-off: if the Sunday run
/// was missed (bot down at 23:00), Monday's catch-up draft starts Tuesday and the week may fall short.
pub fn rolling_plan(db: &Connection, template_id: &str, now: Ts) -> Result<Value> {
    get_template(db, template_id)?; // Fails fast on an unknown template.
    let tz = get_profile(db)?.tz();
    let current_week = week_of(now, &tz);
    let next_week = current_week.checked_add(days(7))?;
    let missed = mark_missed(db, now)?;
    let closed = close_started_slots(db, now)?;
    let warnings = inspect_weeks(db, &BTreeSet::from([current_week, next_week]), now)?;
    let created = if PlannedSession::first(db, "WHERE week_id = ?1", [current_week.to_string()])?.is_none() {
        let key = first_plan_key(db, current_week, now, template_id)?;
        let tomorrow = Ts(now.local(&tz).date().tomorrow()?.to_zoned(tz.clone())?.timestamp());
        draft_week(db, current_week, now, Some(tomorrow), Some(&key), Some(template_id), true, &[])?.created
    } else {
        vec![]
    };
    let stale = detect_stale_workouts(db, now)?;
    let _ = crate::domain::availability::check_ended_pauses(db, now)?;
    let plans = refresh_plans(db)?;
    let crowd = refresh_crowd(db, now)?;
    commit_upcoming(db, now)?;
    Ok(json!({"missed": missed, "closed_started": closed, "created": created, "crowd": crowd,
        "stale_workouts": stale, "refreshed_plans": plans, "warnings": warnings}))
}

/// Delete notes whose `expires_at` is strictly before today's local date. Returns count removed.
pub fn prune_expired_notes(db: &Connection, now: Ts) -> Result<usize> {
    let tz = get_profile(db)?.tz();
    let today = now.local(&tz).date().to_string();
    Ok(db.execute("DELETE FROM agent_note WHERE expires_at IS NOT NULL AND expires_at < ?1", [&today])?)
}

/// The Sunday run: rolling plan, prune expired notes & stale buttons. When the runtime is enabled,
/// next week is left for the agent to plan cleanly in one `week_set` call on `planning.weekly_briefing`
/// (with `draft_week` fallback in `release_recap` if the agent doesn't run).
pub fn weekly_plan(db: &Connection, template_id: &str, now: Ts) -> Result<Value> {
    if let Err(e) = prune_agent_buttons(db, now) {
        tracing::warn!("agent_button prune failed: {e}");
    }
    let tz = get_profile(db)?.tz();
    let _ = prune_expired_notes(db, now);
    let next_week = week_of(now, &tz).checked_add(days(7))?;
    rolling_plan(db, template_id, now)?;
    let agent_live = crate::runtime::outbox::runtime_authority(db).is_ok_and(|a| a.enabled);
    if !agent_live && PlannedSession::first(db, "WHERE week_id = ?1", [next_week.to_string()])?.is_none() {
        let key = format!("weekly-plan:{next_week}:{template_id}");
        draft_week(db, next_week, now, None, Some(&key), Some(template_id), true, &[])?;
    }
    Ok(json!({"week_start": next_week.to_string(), "plan": get_week(db, next_week)?}))
}

/// After the Sunday run: wake the agent for its weekly review, once per week. The recap waits for that
/// review (`release_recap`), so the owner sees the plan as the agent left it.
pub fn announce(db: &Connection, now: Ts) -> Result<Value> {
    let tz = get_profile(db)?.tz();
    let next_week = week_of(now, &tz).checked_add(days(7))?;
    let key = format!("weekly-brief:{next_week}");
    if let Some(event) = AgentEvent::first(db, "WHERE correlation_id = ?1", [&key])? {
        return Ok(json!({"event_id": event.id}));
    }
    let previous = next_week.checked_sub(days(7))?;
    let recent = recent_sessions(db, previous.checked_sub(days(7 * (REVIEW_WEEKS - 1)))?, next_week, &tz)?;
    let next_start = Ts(next_week.to_zoned(tz.clone())?.timestamp());
    let next_end = next_start + SignedDuration::from_hours(7 * 24);
    let busy: Vec<String> = crate::domain::calendar_busy::busy_intervals(db, next_start, next_end)?
        .into_iter()
        .map(|b| format!("{}–{}", b.start.local(&tz).strftime("%a %-d %b %H:%M"), b.end.local(&tz).strftime("%H:%M")))
        .collect();
    let mut payload = json!({
        "week_start": next_week.to_string(),
        "audit": audit_week(db, previous, now)?,
        "recent_sessions": recent,
        "instruction": WEEKLY_REVIEW,
    });
    if !busy.is_empty() {
        payload["next_week_busy"] = json!(busy);
    }
    let lift_trends = trends::weekly(db, previous, &tz)?;
    if !lift_trends.is_empty() {
        payload["trends"] = json!(lift_trends);
    }
    let mut event = emit(db, "planning.weekly_briefing", now, payload)?;
    event.correlation_id = Some(key);
    event.update(db)?;
    Ok(json!({"event_id": event.id}))
}

/// How long the recap waits for the agent's review when no review turn runs (agent down, owner
/// mid-conversation): longer than a turn's deadline plus the quiet period before a background wake.
const RECAP_HOLD: jiff::SignedDuration = jiff::SignedDuration::from_mins(30);

/// Queue the latest week's recap, rendered from the plan as it stands now, once per week. `reviewed`:
/// the agent's weekly-review turn just ended (well or not), so it goes now and the agent's take
/// follows it; otherwise it goes once the review is settled or `RECAP_HOLD` has passed. If the agent
/// left next week completely empty (e.g. outage/failure), falls back to `draft_week` before sending.
pub fn release_recap(db: &Connection, recipient: &str, now: Ts, reviewed: bool) -> Result<Option<String>> {
    let Some(briefing) =
        AgentEvent::first(db, "WHERE type = 'planning.weekly_briefing' ORDER BY created_at DESC, rowid DESC", [])?
    else {
        return Ok(None);
    };
    let Some(week) = briefing.payload_json["week_start"].as_str() else { return Ok(None) };
    let queued =
        AgentEvent::first(db, "WHERE type = 'planning.weekly_recap' AND payload_json ->> 'week_start' = ?1", [week])?;
    // Mid-workout the briefing is held (`events::wake_batch`), so the timeout waits for the workout too.
    let due = reviewed
        || briefing.handled_at.is_some()
        || (now - briefing.created_at >= RECAP_HOLD && !crate::domain::workout::live(db, now)?);
    if queued.is_some() || !due {
        return Ok(None);
    }
    let next_week: Date = week.parse()?;
    // Only fall back to code drafting when the agent never handled the briefing before RECAP_HOLD
    // expired; if the agent ran and intentionally left a holiday week empty, respect that decision.
    if !reviewed
        && briefing.handled_at.is_none()
        && PlannedSession::first(db, "WHERE week_id = ?1", [week])?.is_none()
        && let Ok(authority) = crate::runtime::outbox::runtime_authority(db)
        && let Some(template_id) = authority.template_id.as_deref()
    {
        let key = format!("weekly-plan-fallback:{week}:{template_id}");
        draft_week(db, next_week, now, None, Some(&key), Some(template_id), true, &[])?;
    }
    let (message, effect) = recap(db, next_week, now)?;
    let source = emit(db, "planning.weekly_recap", now, json!({"week_start": week, "effect": effect}))?;
    let delivery = crate::runtime::outbox::prepare_event_message(db, &source.id, &message, now, recipient)?;
    Ok(delivery["id"].as_str().map(String::from))
}

/// After the weekly briefing and recap have gone out, wake the agent in a separate turn to audit
/// its stored memory (notes, preferences, plan, goals, extensions, capability gaps) against recent
/// sessions, once per week.
pub fn announce_memory_review(db: &Connection, now: Ts) -> Result<Option<String>> {
    let Some(briefing) =
        AgentEvent::first(db, "WHERE type = 'planning.weekly_briefing' ORDER BY created_at DESC, rowid DESC", [])?
    else {
        return Ok(None);
    };
    if briefing.handled_at.is_none() || now - briefing.created_at > DAY {
        return Ok(None);
    }
    let Some(week) = briefing.payload_json["week_start"].as_str() else { return Ok(None) };
    let recap_sent =
        AgentEvent::first(db, "WHERE type = 'planning.weekly_recap' AND payload_json ->> 'week_start' = ?1", [week])?;
    if recap_sent.is_none() {
        return Ok(None);
    }
    let key = format!("memory-review:{week}");
    if AgentEvent::first(db, "WHERE correlation_id = ?1", [&key])?.is_some() {
        return Ok(None);
    }
    let tz = get_profile(db)?.tz();
    let next_week: Date = week.parse()?;
    let previous = next_week.checked_sub(days(7))?;
    let recent = recent_sessions(db, previous.checked_sub(days(7 * (REVIEW_WEEKS - 1)))?, next_week, &tz)?;
    let owner_msgs = recent_owner_messages(db, previous.checked_sub(days(7))?, next_week, &tz)?;
    let gaps: Vec<Value> = crate::domain::extensions::CapabilityGap::select(db, "ORDER BY id", [])?
        .into_iter()
        .map(|g| json!({"id": g.id, "at": g.at, "asked": g.asked, "why": g.why}))
        .collect();
    let mut payload = json!({
        "week_start": week,
        "recent_sessions": recent,
        "instruction": MEMORY_REVIEW,
    });
    if !owner_msgs.is_empty() {
        payload["recent_owner_messages"] = json!(owner_msgs);
    }
    if !gaps.is_empty() {
        payload["capability_gaps"] = json!(gaps);
    }
    let mut event = emit(db, "planning.memory_review", now, payload)?;
    event.correlation_id = Some(key);
    event.update(db)?;
    Ok(Some(event.id))
}

/// How the agent answers the weekly briefing. It rides on the event, so the guidance costs context once a
/// week instead of on every call.
const WEEKLY_REVIEW: &str = "Weekly planning: right after this turn the owner gets the pinned recap showing next week as you leave it.\n\
    1. Plan next week in ONE `week_set` call matching the owner's training plan, notes, rotation (longest-ago lift first), preferred slots/days, and avoiding `next_week_busy` calendar blocks.\n\
    2. If `trends` flags a stalled lift, consider mentioning a deload or rep bump briefly.\n\
    3. Reply: stay silent by default (`reply` with no fields) — the pinned recap already shows the numbers and next week's schedule. Speak ONLY if something genuinely needs the owner's input (one short line/question). Never repeat the plan or recap.";

/// How the agent runs the separate Sunday memory audit, after the recap has gone out.
const MEMORY_REVIEW: &str = "Weekly memory consolidation (separate from next week's plan, which was already sent): audit \
    Owner notes, Learned notes, Training plan, Profile, and Extensions against `recent_sessions` and `recent_owner_messages`.\n\
    1. Use `note` (action `batch`) to delete expired/obsolete notes, merge contradicting or duplicate notes, and add learned patterns that held for 2+ weeks.\n\
    2. If the owner clearly changed their split/frequency/rules in chat and `plan_set` or notes missed it, update them now.\n\
    3. Ask in one short line ONLY when behaviour contradicts an explicit owner preference and it's genuinely ambiguous. Otherwise stay silent (`reply` with no fields). Never repeat the recap.";

/// Weeks of sessions the Sunday review looks back on.
const REVIEW_WEEKS: i64 = 4;

/// Substantive owner messages (and 👎 reactions) from `from..until`, formatted concisely for weekly
/// memory synthesis so `planning.memory_review` sees real preferences, complaints, and plan changes.
fn recent_owner_messages(db: &Connection, from: Date, until: Date, tz: &TimeZone) -> Result<Vec<String>> {
    let rows = crate::db::models::ChatMessage::select(
        db,
        "WHERE role = 'owner' AND coalesce(meta_json ->> 'kind', '') NOT IN ('set', 'button') ORDER BY id DESC LIMIT 80",
        [],
    )?;
    let mut lines: Vec<String> = rows
        .into_iter()
        .filter(|m| (from..until).contains(&m.at.local(tz).date()))
        .take(40)
        .map(|m| {
            let text = m.text.replace('\n', " ");
            let clipped = if text.chars().count() > 240 {
                format!("{}…", text.chars().take(240).collect::<String>())
            } else {
                text
            };
            format!("{}: {}", m.at.local(tz).strftime("%a %b %-d %H:%M"), clipped)
        })
        .collect();
    lines.reverse();
    Ok(lines)
}

/// Sessions from `from` until `until` for the agent's weekly review, one line each in local time:
/// "Mon Nov 30 12:45 legs COMPLETED, started 13:47". Cancelled slots were moved or dropped, so they're left out.
fn recent_sessions(db: &Connection, from: Date, until: Date, tz: &TimeZone) -> Result<Vec<String>> {
    let sessions = PlannedSession::select(db, "WHERE status != 'CANCELLED' ORDER BY planned_start_at", [])?;
    let started: HashMap<String, Ts> =
        WorkoutSession::select(db, "WHERE planned_session_id IS NOT NULL AND started_at IS NOT NULL", [])?
            .into_iter()
            .filter_map(|w| Some((w.planned_session_id?, w.started_at?)))
            .collect();
    let when = |s: &PlannedSession| {
        format!(
            "{} {}",
            s.planned_start_at.local(tz).strftime("%a %b %-d %H:%M"),
            s.workout_template_id.as_deref().unwrap_or("workout")
        )
    };
    Ok(sessions
        .iter()
        .filter(|s| (from..until).contains(&s.planned_start_at.local(tz).date()))
        .map(|s| {
            let pick = if s.user_locked { " (owner's pick)" } else { "" };
            let actual = started
                .get(&s.id)
                .map(|at| format!(", started {}", at.local(tz).strftime("%H:%M")))
                .unwrap_or_default();
            let original = s.follows_session_id.as_ref().and_then(|id| sessions.iter().find(|o| &o.id == id));
            let follows = original.map(|o| format!(", make-up for {}", when(o))).unwrap_or_default();
            format!("{} {}{pick}{actual}{follows}", when(s), s.status.as_str())
        })
        .collect())
}

const CROWD_EMOJI: [(&str, &str); 4] = [("Empty", "🟢"), ("A few", "🟡"), ("Busy", "🟠"), ("Packed", "🔴")];
/// Below this the crowd model is mostly guessing; the briefing leaves crowd out instead.
const CROWD_MIN_CONFIDENCE: f64 = 0.5;

/// Consecutive weeks, ending with `week_start`, that hit the weekly session target.
fn streak(db: &Connection, week_start: Date, target: i64, zone: &TimeZone) -> Result<i64> {
    let mut counts: HashMap<Date, i64> = HashMap::new();
    for w in WorkoutSession::select(db, "WHERE status = 'PLAN_UPDATED' AND started_at IS NOT NULL", [])? {
        *counts.entry(week_of(w.started_at.expect("filtered"), zone)).or_default() += 1;
    }
    let mut weeks = 0;
    while target > 0 && counts.get(&week_start.checked_sub(days(7 * weeks))?).copied().unwrap_or(0) >= target {
        weeks += 1;
    }
    Ok(weeks)
}

/// "Bench 82.5 kg (+2.5)" for every exercise that progressed during `week_start`'s week.
fn new_targets(db: &Connection, week_start: Date, zone: &TimeZone) -> Result<Vec<String>> {
    let mut order: Vec<String> = Vec::new();
    let mut latest: HashMap<String, Value> = HashMap::new();
    for event in AgentEvent::select(db, "WHERE type = 'progression.updated' ORDER BY created_at", [])? {
        if week_of(event.created_at, zone) == week_start {
            let id = event.payload_json["exercise_id"].as_str().unwrap_or_default().to_string();
            if !latest.contains_key(&id) {
                order.push(id.clone());
            }
            latest.insert(id, event.payload_json.0);
        }
    }
    let mut targets = Vec::new();
    for id in order {
        let decision = &latest[&id];
        let workout = decision["workout_id"].as_str().unwrap_or_default();
        let row = WorkoutExercise::first(db, "WHERE workout_session_id = ?1 AND exercise_id = ?2", [workout, &id])?;
        let name = row.and_then(|r| r.config_json.get("name").and_then(Value::as_str).map(String::from)).unwrap_or(id);
        let (next, previous) =
            (decision["next_weight"].as_f64().unwrap_or(0.0), decision["previous_weight"].as_f64().unwrap_or(0.0));
        targets.push(format!("{name} {} kg (+{})", g(next), g(next - previous)));
    }
    Ok(targets)
}

/// "Oct 12–18", or "Oct 26 – Nov 1" across months.
fn span(week_start: Date) -> Result<String> {
    let end = week_start.checked_add(days(6))?;
    Ok(if week_start.month() == end.month() {
        format!("{} {}–{}", week_start.strftime("%b"), week_start.day(), end.day())
    } else {
        format!("{} {} – {} {}", week_start.strftime("%b"), week_start.day(), end.strftime("%b"), end.day())
    })
}

/// "2 h 41 min", or "48 min".
fn duration(seconds: i64) -> String {
    let minutes = seconds.div_euclid(60);
    if minutes >= 60 { format!("{} h {} min", minutes / 60, minutes % 60) } else { format!("{minutes} min") }
}

/// "Mon Push ✅ · Thu Legs ❌": every workout slot of the week in order, plus workouts done off-plan.
fn days_line(db: &Connection, week_start: Date, workouts: &[WorkoutSession], tz: &TimeZone) -> Result<String> {
    let mut days: Vec<(Ts, String)> = Vec::new();
    for plan in PlannedSession::select(db, "WHERE status != 'CANCELLED' ORDER BY planned_start_at", [])? {
        if week_of(plan.planned_start_at, tz) != week_start {
            continue;
        }
        let mark = match plan.status {
            SessionStatus::Started | SessionStatus::Completed => "✅",
            SessionStatus::Missed => "❌",
            SessionStatus::Skipped => "⏭",
            _ => "🕓",
        };
        let name = plan.plan("template").and_then(|t| t.get("name")).and_then(Value::as_str).map(String::from);
        let name = name.or(plan.workout_template_id.clone()).unwrap_or_else(|| "Workout".into());
        days.push((plan.planned_start_at, format!("{} {name} {mark}", plan.planned_start_at.local(tz).strftime("%a"))));
    }
    for w in workouts.iter().filter(|w| w.planned_session_id.is_none()) {
        let at = w.started_at.expect("finished workouts started");
        days.push((
            at,
            format!("{} {} ✅", at.local(tz).strftime("%a"), w.template_snapshot["name"].as_str().unwrap_or("Workout")),
        ));
    }
    days.sort_by_key(|(at, _)| *at);
    Ok(days.into_iter().map(|(_, day)| day).collect::<Vec<_>>().join(" · "))
}

/// Sunday Telegram message, sent by code before the agent's take on it. Last week: workouts by day,
/// time and volume trained, timed work (bike, plank), records, new targets, activities outside the gym,
/// progress toward each goal, body weight (the only place gymclaw asks for a weigh-in). Then next week's
/// sessions. 🔥 effect when the week hit its target.
pub fn recap(db: &Connection, week_start: Date, now: Ts) -> Result<(String, Option<&'static str>)> {
    let profile = get_profile(db)?;
    let tz = profile.tz();
    let previous = week_start.checked_sub(days(7))?;
    let plan = get_week(db, week_start)?;
    let sessions = plan["sessions"].as_array().cloned().unwrap_or_default();
    let workouts = highlights::finished_in(db, previous, &tz)?;
    let mut lines = vec![format!("📅 **Your week · {}**", span(previous)?)];
    let (done, target) = (workouts.len() as i64, profile.weekly_target_sessions);
    let hit = target > 0 && done >= target;
    let mut result = format!("{}**{done}/{target} workouts**", if hit { "✅ " } else { "" });
    let weeks = streak(db, previous, target, &tz)?;
    if weeks >= 2 {
        result += &format!(" · {weeks} weeks in a row 🔥");
    }
    lines.push(result);
    let by_day = days_line(db, previous, &workouts, &tz)?;
    if !by_day.is_empty() {
        lines.push(by_day);
    }
    if !workouts.is_empty() {
        let seconds: i64 = workouts.iter().filter_map(|w| w.actual_duration_seconds).sum();
        let mut trained = format!("⏱ {} trained", duration(seconds));
        let volume = highlights::total_volume(db, &workouts)?;
        if volume > 0.0 {
            trained += &format!(" · 💪 {:.1} t lifted", volume / 1000.0);
            let before =
                highlights::total_volume(db, &highlights::finished_in(db, previous.checked_sub(days(7))?, &tz)?)?;
            let change = if before > 0.0 { ((volume / before - 1.0) * 100.0).round() as i64 } else { 0 };
            if change != 0 {
                trained += &format!(" ({change:+}% vs the week before)");
            }
        }
        lines.push(trained);
    }
    let (mut records, mut timed) = (Vec::new(), Vec::<(String, i64)>::new());
    for w in &workouts {
        let h = highlights::workout(db, &w.id)?;
        for (name, seconds) in h.timed {
            match timed.iter_mut().find(|(n, _)| *n == name) {
                Some(total) => total.1 += seconds,
                None => timed.push((name, seconds)),
            }
        }
        for lift in h.lifts.into_iter().filter(|l| l.record()) {
            let set = if lift.weight == 0.0 {
                format!("{} reps", lift.reps)
            } else {
                format!("{} × {} kg", lift.reps, g(lift.weight))
            };
            records.push(format!("{} {set}", lift.name));
        }
    }
    if !timed.is_empty() {
        let parts: Vec<String> =
            timed.iter().map(|(name, seconds)| format!("{name} {}", format_time(*seconds))).collect();
        lines.push(format!("⏱ {}", parts.join(" · ")));
    }
    if !records.is_empty() {
        lines.push(format!("🏆 {}", records.join(" · ")));
    }
    let targets = new_targets(db, previous, &tz)?;
    if !targets.is_empty() {
        lines.push(format!("🎯 New targets: {}", targets.join(", ")));
    }
    if let Some(weight) = crate::domain::body::briefing_line(db, now)? {
        lines.push(weight);
    }
    lines.extend([String::new(), format!("🗓 **Next week · {}**", span(week_start)?)]);
    let mut listed = Vec::new();
    let mut flexible = Vec::new();
    for session in &sessions {
        let status = session["status"].as_str().unwrap_or_default();
        if !matches!(status, "TENTATIVE" | "COMMITTED") {
            continue;
        }
        let start = Ts::parse(session["start"].as_str().unwrap_or_default(), None)?;
        let finish = Ts::parse(session["end"].as_str().unwrap_or_default(), None)?;
        let at = start.local(&tz);
        let minutes = ((finish - start).as_secs_f64() / 60.0).round_ties_even() as i64;
        let name = session["workout_plan"]["template"]["name"].as_str().unwrap_or("Workout");
        let mut parts = vec![at.strftime("%a %H:%M").to_string(), format!("**{name}**"), format!("~{minutes} min")];
        let forecast = &session["workout_plan"]["crowd_forecast"];
        let label = forecast["feel"].as_str().filter(|_| forecast["confidence"].as_f64() >= Some(CROWD_MIN_CONFIDENCE));
        if let Some(label) = label {
            let emoji = CROWD_EMOJI.iter().find(|(l, _)| *l == label).map_or("", |(_, e)| *e);
            parts.push(format!("{emoji} {label}"));
        }
        listed.push(parts.join(" · "));
        if status == "TENTATIVE" {
            flexible.push(at.strftime("%a").to_string());
        }
    }
    if listed.is_empty() {
        lines.push("No sessions fit this week — calendar/recovery constraints kept.".into());
    }
    lines.extend(listed);
    if !flexible.is_empty() {
        // commit_upcoming confirms sessions 48 h ahead and reconciles reminders.
        let days = if flexible.len() == 1 {
            flexible[0].clone()
        } else {
            format!("{} & {}", flexible[..flexible.len() - 1].join(", "), flexible[flexible.len() - 1])
        };
        lines.push(format!("*{days} can still move if your calendar changes.*"));
    }
    Ok((lines.join("\n"), hit.then_some(crate::telegram::EFFECT_FIRE)))
}

/// Remove stale `agent_button` lookup rows older than 14 days (never touches Telegram messages).
pub fn prune_agent_buttons(db: &Connection, now: Ts) -> Result<usize> {
    let cutoff = now - SignedDuration::from_hours(24 * 14);
    Ok(db.execute("DELETE FROM agent_button WHERE created_at < ?1", [cutoff])?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::models::{AgentButton, AgentNote, ChatMessage, ChatRole, NoteKind, NotificationDelivery};
    use crate::domain::profile::update_profile;
    use crate::domain::workout::start;

    fn ts(text: &str) -> Ts {
        Ts::parse(text, None).unwrap()
    }

    /// Sunday 2026-10-11 19:00 Berlin, plus `minutes`.
    fn sunday(minutes: i64) -> Ts {
        ts("2026-10-11T17:00:00+00:00").mins(minutes)
    }

    fn db() -> Connection {
        crate::db::test::with_short_template()
    }

    fn sessions(db: &Connection) -> Vec<PlannedSession> {
        PlannedSession::select(db, "ORDER BY planned_start_at", []).unwrap()
    }

    fn row(db: &Connection, week: &str, status: SessionStatus, start: Ts, minutes: i64) -> PlannedSession {
        let mut s = PlannedSession::new(week.into(), Some("short".into()), false);
        s.status = status;
        (s.planned_start_at, s.planned_end_at, s.prep_start_at, s.leave_home_at) =
            (start, start.mins(minutes), start, start);
        s.insert(db).unwrap();
        s
    }

    #[test]
    fn audit_week_tracks_missed_slots_and_rotating_carryovers() {
        let db = db();
        weekly_plan(&db, "short", sunday(0)).unwrap();
        // Same local day after planned_end_at stays open; after midnight it is marked MISSED once.
        assert!(rolling_plan(&db, "short", sunday(26 * 60)).unwrap()["missed"].as_array().unwrap().is_empty());
        let next_day = sunday(36 * 60);
        assert_eq!(rolling_plan(&db, "short", next_day).unwrap()["missed"].as_array().unwrap().len(), 1);
        assert!(rolling_plan(&db, "short", next_day.mins(1)).unwrap()["missed"].as_array().unwrap().is_empty());

        let report = audit_week(&db, Date::constant(2026, 10, 12), next_day).unwrap();
        assert_eq!(
            (&report["completed_workouts"], &report["workouts"][0]),
            (&json!(0), &json!({"workout": "short", "outcome": "missed"}))
        );

        let base = sessions(&db).remove(0);
        let slot = |w: &str, status| PlannedSession { workout_template_id: Some(w.into()), status, ..base.clone() };
        use SessionStatus::*;
        let week = [
            slot("pull", Completed),
            slot("legs", Missed),
            slot("legs", Missed),
            slot("push", Skipped),
            slot("pull", Cancelled),
        ];
        let fmt = |slots: &[PlannedSession], rotates| -> Vec<String> {
            workout_outcomes(slots, &[], rotates)
                .iter()
                .map(|o| format!("{} {}", o["workout"].as_str().unwrap(), o["outcome"].as_str().unwrap()))
                .collect()
        };
        assert_eq!(fmt(&week, true), ["pull completed", "legs missed", "push skipped"]);
        assert_eq!(fmt(&[slot("legs", Missed), slot("legs", Completed)], true), ["legs completed"]);
        assert_eq!(fmt(&week, false).len(), 4);
    }

    #[test]
    fn recap_renders_outcomes_streak_progression_and_confident_crowd() {
        let db = db();
        let train = |day: i64, weight: f64, key: &str| {
            let at = sunday(-day * 24 * 60);
            let id = start(&db, Some("short"), None, false, at, &format!("{key}-s")).unwrap()["data"]["workout_id"]
                .as_str()
                .unwrap()
                .to_string();
            for n in 0..2 {
                let set = crate::domain::set_parser::SetInput::reps(weight, 8, SetType::Working);
                crate::domain::workout::log_set(&db, &id, &set, at.mins(5 + n * 5), &format!("{key}-{n}")).unwrap();
            }
            crate::domain::coach::handle_action(
                &db,
                crate::domain::coach::Action::End,
                None,
                None,
                None,
                false,
                at.mins(45),
                &format!("{key}-e"),
            )
            .unwrap();
        };
        for (day, weight, key) in
            [(13, 80.0, "p1"), (11, 80.0, "p2"), (9, 80.0, "p3"), (6, 80.0, "m"), (4, 82.5, "w"), (2, 85.0, "f")]
        {
            train(day, weight, key);
        }
        row(&db, "2026-10-05", SessionStatus::Missed, sunday(-5 * 24 * 60), 60);
        emit(
            &db,
            "progression.updated",
            sunday(-2 * 24 * 60),
            json!({"exercise_id": "bench", "previous_weight": 80, "next_weight": 82.5, "workout_id": "gone"}),
        )
        .unwrap();

        weekly_plan(&db, "short", sunday(0)).unwrap();
        let mut next =
            PlannedSession::select(&db, "WHERE week_id = '2026-10-12' ORDER BY planned_start_at", []).unwrap();
        next[0].merge_plan(json!({"crowd_forecast": {"feel": "Packed", "confidence": 0.7}}));
        next[1].merge_plan(json!({"crowd_forecast": {"feel": "Empty", "confidence": 0.3}}));
        next[0].save(&db).unwrap();
        next[1].save(&db).unwrap();

        let report = audit_week(&db, Date::constant(2026, 10, 5), sunday(0)).unwrap();
        assert_eq!((&report["completed_workouts"], &report["working_sets"]), (&json!(3), &json!(6)));
        let (text, effect) = recap(&db, Date::constant(2026, 10, 12), sunday(0)).unwrap();
        assert!(
            text.starts_with(
                "📅 **Your week · Oct 5–11**\n✅ **3/3 workouts** · 2 weeks in a row 🔥\n\
                 Mon Short ✅ · Tue short ❌ · Wed Short ✅ · Fri Short ✅\n\
                 ⏱ 2 h 15 min trained · 💪 4.0 t lifted (+3% vs the week before)\n\
                 🏆 Bench 8 × 82.5 kg · Bench 8 × 85 kg\n🎯 New targets: bench 82.5 kg (+2.5)\n"
            ),
            "{text}"
        );
        assert!(text.contains("🔴 Packed") && !text.contains("Empty"), "{text}");
        assert_eq!(effect, Some(crate::telegram::EFFECT_FIRE));
    }

    #[test]
    fn release_recap_respects_reviewed_empty_week_vs_unhandled_fallback() {
        let setup_live = || {
            let db = db();
            crate::db::test::authority().insert(&db).unwrap();
            db.execute(
                "INSERT INTO onboarding_state (id, interview_json, split_json) VALUES (1, '{}', '[\"short\"]')",
                [],
            )
            .unwrap();
            weekly_plan(&db, "short", sunday(0)).unwrap();
            announce(&db, sunday(0)).unwrap();
            assert!(PlannedSession::select(&db, "WHERE week_id = '2026-10-12'", []).unwrap().is_empty());
            db
        };

        // Reviewed = true: agent intentionally left a holiday week empty — no fallback draft.
        let holiday = setup_live();
        assert_eq!(release_recap(&holiday, "123", sunday(29), false).unwrap(), None);
        let id = release_recap(&holiday, "123", sunday(5), true).unwrap().unwrap();
        assert!(PlannedSession::select(&holiday, "WHERE week_id = '2026-10-12'", []).unwrap().is_empty());
        assert!(
            NotificationDelivery::get(&holiday, &id).unwrap().unwrap().message.contains("No sessions fit this week")
        );
        assert_eq!(release_recap(&holiday, "123", sunday(6), true).unwrap(), None);

        // Unhandled after RECAP_HOLD (waiting out any live workout): falls back to draft_week.
        let fallback = setup_live();
        start(&fallback, Some("short"), None, false, sunday(20), "live").unwrap();
        assert_eq!(release_recap(&fallback, "123", sunday(30), false).unwrap(), None);
        crate::domain::coach::discard_workout(&fallback, None, sunday(40), "discard").unwrap();
        let id = release_recap(&fallback, "123", sunday(40), false).unwrap().unwrap();
        assert_eq!(PlannedSession::select(&fallback, "WHERE week_id = '2026-10-12'", []).unwrap().len(), 3);
        assert!(
            NotificationDelivery::get(&fallback, &id)
                .unwrap()
                .unwrap()
                .message
                .contains("**Next week · Oct 12–18**\nMon ")
        );
    }

    #[test]
    fn announce_memory_review_gates_and_filters_owner_messages() {
        let db = db();
        let now = ts("2026-12-20T22:10:00Z");
        let mut briefing =
            emit(&db, "planning.weekly_briefing", now.mins(-5), json!({"week_start": "2026-12-21"})).unwrap();
        assert_eq!(announce_memory_review(&db, now).unwrap(), None); // Unhandled briefing.
        briefing.handled_at = Some(now.mins(-4));
        briefing.update(&db).unwrap();
        assert_eq!(announce_memory_review(&db, now).unwrap(), None); // Recap not yet sent.
        emit(&db, "planning.weekly_recap", now.mins(-3), json!({"week_start": "2026-12-21"})).unwrap();

        let at = ts("2026-12-17T12:00:00Z");
        for (role, text, meta) in [
            (ChatRole::Owner, "I want 2 cardio and 2 lifting per week", json!({})),
            (ChatRole::Owner, "8x80", json!({"kind": "set"})),
            (ChatRole::Owner, "Start", json!({"kind": "button"})),
            (ChatRole::Assistant, "Got it", json!({})),
        ] {
            ChatMessage::new(at, role, text.into(), None, meta).insert(&db).unwrap();
        }
        let id = announce_memory_review(&db, now).unwrap().expect("memory review emitted");
        assert_eq!(announce_memory_review(&db, now).unwrap(), None); // Idempotent per week.
        let ev = AgentEvent::get(&db, &id).unwrap().unwrap();
        let msgs: Vec<&str> =
            ev.payload_json["recent_owner_messages"].as_array().unwrap().iter().filter_map(Value::as_str).collect();
        assert_eq!(msgs.len(), 1, "{msgs:?}");
        assert!(msgs[0].contains("2 cardio and 2 lifting"));
    }

    #[test]
    fn close_started_slots_reconciles_unlinked_workout_or_marks_missed() {
        let db = db();
        let friday = ts("2026-11-13T10:00:00Z");
        let thursday = row(&db, "2026-11-09", SessionStatus::Started, friday.mins(-24 * 60), 60);
        let slot = row(&db, "2026-11-09", SessionStatus::Started, friday, 60);
        let workout = start(&db, Some("short"), None, false, friday.mins(5), "unlinked").unwrap()["data"]["workout_id"]
            .as_str()
            .unwrap()
            .to_string();

        assert_eq!(close_started_slots(&db, friday.mins(61)).unwrap(), vec![thursday.id.clone()]);
        assert_eq!(PlannedSession::get(&db, &thursday.id).unwrap().unwrap().status, SessionStatus::Missed);
        assert_eq!(PlannedSession::get(&db, &slot.id).unwrap().unwrap().status, SessionStatus::Started);

        db.execute(
            "UPDATE workout_session SET status = 'PLAN_UPDATED', completed_at = ?1 WHERE id = ?2",
            (friday.mins(70), &workout),
        )
        .unwrap();
        assert_eq!(close_started_slots(&db, friday.mins(71)).unwrap(), vec![slot.id.clone()]);
        assert_eq!(PlannedSession::get(&db, &slot.id).unwrap().unwrap().status, SessionStatus::Completed);
        assert_eq!(
            WorkoutSession::get(&db, &workout).unwrap().unwrap().planned_session_id.as_deref(),
            Some(slot.id.as_str())
        );
    }

    #[test]
    fn no_show_nudges_fire_once_and_suppress_when_unlinked_workout_started() {
        let db = db();
        weekly_plan(&db, "short", sunday(0)).unwrap();
        let first = sessions(&db).remove(0);
        assert!(no_show_nudges(&db, first.planned_start_at.mins(29)).unwrap().is_empty());
        assert_eq!(no_show_nudges(&db, first.planned_start_at.mins(31)).unwrap()[0].1, first.id);
        assert!(no_show_nudges(&db, first.planned_start_at.mins(32)).unwrap().is_empty());

        let tuesday = first.planned_start_at.mins(24 * 60);
        row(&db, "2026-10-12", SessionStatus::Committed, tuesday, 60);
        start(&db, Some("short"), None, false, tuesday.mins(5), "unlinked").unwrap();
        assert!(no_show_nudges(&db, tuesday.mins(31)).unwrap().is_empty());

        let wednesday = tuesday.mins(24 * 60);
        row(&db, "2026-10-12", SessionStatus::Committed, wednesday, 60);
        update_profile(&db, json!({"session_reminders": ["leave"]}).as_object().unwrap()).unwrap();
        assert!(no_show_nudges(&db, wednesday.mins(31)).unwrap().is_empty());
    }

    #[test]
    fn prune_expired_notes_and_agent_buttons_respect_cutoffs() {
        let db = crate::db::test::db();
        let now = ts("2026-11-20T22:00:00Z"); // 2026-11-20 23:00 Berlin.
        for (text, exp) in [("expired", Some("2026-11-19")), ("today", Some("2026-11-20")), ("permanent", None)] {
            AgentNote {
                id: None,
                kind: NoteKind::Owner,
                text: text.into(),
                expires_at: exp.map(String::from),
                created_at: now,
                updated_at: now,
            }
            .insert(&db)
            .unwrap();
        }
        assert_eq!(prune_expired_notes(&db, now).unwrap(), 1);
        let texts: Vec<_> = AgentNote::select(&db, "ORDER BY id", []).unwrap().into_iter().map(|n| n.text).collect();
        assert_eq!(texts, ["today", "permanent"]);

        for (id, days_ago) in [("old", 15), ("fresh", 3)] {
            AgentButton {
                id: id.into(),
                label: id.into(),
                value: id.into(),
                created_at: now - SignedDuration::from_hours(24 * days_ago),
            }
            .insert(&db)
            .unwrap();
        }
        assert_eq!(prune_agent_buttons(&db, now).unwrap(), 1);
        assert!(AgentButton::get(&db, "old").unwrap().is_none() && AgentButton::get(&db, "fresh").unwrap().is_some());
    }
}
