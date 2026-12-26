//! Read-only projection for the dashboard: the JSON `web/app.js` renders.
use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex, PoisonError};

use jiff::civil::{Date, DateTime};
use jiff::tz::TimeZone;
use jiff::{SignedDuration, ToSpan};
use serde::Serialize;
use serde_json::value::{RawValue, to_raw_value};
use serde_json::{Value, json};

use crate::db::Connection;
use crate::db::models::{
    AgentEvent, BodyWeight, CrowdFeedback, CrowdObservation, ExerciseProgression, NoteKind, PlannedSession,
    RuntimeSettings, SetLog, SetType, UserProfile, WeightUnit, WorkoutExercise, WorkoutSession, WorkoutTemplate,
};
use crate::domain::profile::{Profile, get_profile};
use crate::domain::templates::{ExerciseSpec, Load, Measure, get_template};
use crate::domain::{coach, crowd, illustrations, preview, workout};
use crate::error::Result;
use crate::time::Ts;

const ACTIVITY: [(&str, &str); 9] = [
    ("workout.started", "Workout started"),
    ("workout.completed", "Workout finished"),
    ("workout.discarded", "Workout discarded"),
    ("workout.set_logged", "Set logged"),
    ("workout.substituted", "Exercise swapped"),
    ("planning.week_planned", "Week planned"),
    ("planning.rotation_assigned", "Split rotated"),
    ("notifications.sent", "Reminder sent"),
    ("crowd.feedback_received", "Crowd rated"),
];

fn fmt(at: Ts, tz: &TimeZone, pattern: &str) -> String {
    at.local(tz).strftime(pattern).to_string()
}

/// Round to `digits` decimals, half to even.
fn round(x: f64, digits: i32) -> f64 {
    let scale = 10f64.powi(digits);
    (x * scale).round_ties_even() / scale
}

fn svg(name: &str, guide_id: Option<&str>) -> Option<String> {
    illustrations::for_exercise(name, guide_id).map(|e| e.svg_url)
}

fn start_of(day: Date, tz: &TimeZone) -> Result<Ts> {
    Ok(Ts(day.to_zoned(tz.clone())?.timestamp()))
}

/// The next seven days from today, each with its session (if any).
fn days(db: &Connection, tz: &TimeZone, today: Date) -> Result<Vec<Value>> {
    let start = start_of(today, tz)?;
    let end = start + SignedDuration::from_hours(24 * 7);
    let rows = PlannedSession::select(
        db,
        "WHERE planned_start_at >= ?1 AND planned_start_at < ?2 AND status NOT IN ('CANCELLED', 'MISSED') ORDER BY planned_start_at",
        [start, end],
    )?;
    let by_day: HashMap<Date, &PlannedSession> =
        rows.iter().map(|r| (r.planned_start_at.local(tz).date(), r)).collect();
    let mut out = vec![];
    for offset in 0..7 {
        let day = today.checked_add(offset.days())?;
        let session = by_day.get(&day).map(|row| {
            let forecast =
                row.workout_plan_json.get("crowd_forecast").filter(|f| f.is_object()).cloned().unwrap_or(json!({}));
            json!({"start": fmt(row.planned_start_at, tz, "%H:%M"), "end": fmt(row.planned_end_at, tz, "%H:%M"), "status": row.status,
                "template": row.workout_plan_json.pointer("/template/name").cloned().unwrap_or(json!("Workout")),
                "crowd": forecast.get("feel"), "count": forecast.get("count")})
        });
        out.push(json!({"name": day.strftime("%a").to_string(), "date": day.day(), "today": offset == 0, "session": session}));
    }
    Ok(out)
}

/// A plan exercise's target as the chat words it: "8–10 × 80 kg", "25 min", "2 km".
fn target(spec: &ExerciseSpec, weight: f64, unit: WeightUnit) -> String {
    match spec.measure {
        Measure::Time => spec.set_seconds().map_or("timed".into(), |s| spec.kind().reps(&workout::format_time(s))),
        Measure::Distance => spec.meters.map_or("distance".into(), workout::format_distance),
        Measure::Reps => spec.kind().in_unit(unit).target(spec.rep_min, spec.rep_max, weight),
    }
}

fn next_session(db: &Connection, tz: &TimeZone, now: Ts, unit: WeightUnit) -> Result<Value> {
    let Some(row) = PlannedSession::first(
        db,
        "WHERE status IN ('TENTATIVE', 'COMMITTED') AND planned_end_at > ?1 AND workout_template_id IS NOT NULL ORDER BY planned_start_at",
        [now],
    )?
    else {
        return Ok(Value::Null);
    };
    let template = get_template(db, row.workout_template_id.as_deref().unwrap_or_default())?;
    let progression: HashMap<String, f64> =
        ExerciseProgression::select(db, "", [])?.into_iter().map(|p| (p.exercise_id, p.next_weight)).collect();
    let sets = row.workout_plan_json.get("sets").cloned().unwrap_or(json!({}));
    let forecast = row.workout_plan_json.get("crowd_forecast").filter(|f| f.is_object()).cloned().unwrap_or(json!({}));
    let mut exercises = vec![];
    for spec in &template.exercises {
        let last = preview::last_set(db, &spec.id)?;
        let reps = if spec.rep_min == spec.rep_max {
            spec.rep_min.to_string()
        } else {
            format!("{}–{}", spec.rep_min, spec.rep_max)
        };
        let next_w = progression.get(&spec.id).copied().unwrap_or(spec.target_weight);
        exercises.push(json!({"id": spec.id, "name": spec.name, "svg_url": svg(&spec.name, spec.guide_id.as_deref()), "sets": sets.get(&spec.id).cloned().unwrap_or(json!(spec.working_sets)),
            "reps": reps, "time": spec.set_seconds().map(workout::format_time),
            // The target with this session's weight (progression included), worded like the plan list.
            "target": target(spec, next_w, unit),
            "last": last.map(|l| spec.kind().in_unit(unit).set(l.weight, l.reps, l.seconds, l.meters))}));
    }
    // Start shows from the session's "get ready" reminder on (the reminders' own Start button follows),
    // not all day: earlier it reads as "go now". "leave" only means today.
    let today = row.planned_start_at.local(tz).date() == now.local(tz).date();
    Ok(
        json!({"template": template.name, "when": fmt(row.planned_start_at, tz, "%a %H:%M"), "leave": fmt(row.leave_home_at, tz, "%H:%M"),
        "today": today,
        "begin": (now >= row.prep_start_at && workout::startable(db, &row, now)?).then(|| coach::begin_data(&row.id)),
        "crowd": forecast.get("feel"), "count": forecast.get("count"), "exercises": exercises}),
    )
}

/// The owner's workout plans (demo fixtures only when there are no others), each exercise with
/// the weight it will get next: the learned progression, else the plan's target.
fn plans(db: &Connection, unit: WeightUnit) -> Result<Vec<Value>> {
    let mut templates = WorkoutTemplate::select(db, "ORDER BY id", [])?;
    if templates.iter().any(|t| t.definition_json.get("source").and_then(Value::as_str) != Some("demo_fixture")) {
        templates.retain(|t| t.definition_json.get("source").and_then(Value::as_str) != Some("demo_fixture"));
    }
    let progression: HashMap<String, f64> =
        ExerciseProgression::select(db, "", [])?.into_iter().map(|p| (p.exercise_id, p.next_weight)).collect();
    let mut out = vec![];
    for row in templates {
        let template = get_template(db, &row.id)?;
        let mut exercises = vec![];
        for spec in &template.exercises {
            let next = progression.get(&spec.id).copied().unwrap_or(spec.target_weight);
            exercises.push(json!({"id": spec.id, "name": spec.name, "guide_id": spec.guide_id, "svg_url": svg(&spec.name, spec.guide_id.as_deref()),
                "muscle": illustrations::primary_muscle(spec.guide_id.as_deref()).or(spec.muscle.clone()), "bodyweight": illustrations::bodyweight(spec.guide_id.as_deref()),
                "sets": spec.working_sets, "rep_min": spec.rep_min, "rep_max": spec.rep_max, "weight": next, "rest_seconds": spec.rest_seconds,
                "measure": spec.measure, "load": spec.load,
                "equipment": spec.guide_id.as_deref().and_then(|g| illustrations::catalog().get(g)).map(|i| i.equipment.clone()),
                "time": spec.set_seconds().map(workout::format_time), "target": target(spec, next, unit)}));
        }
        out.push(json!({"id": template.id, "name": template.name, "exercises": exercises}));
    }
    Ok(out)
}

/// Every catalog entry, for the dashboard's catalog browser. Static, so it is not part of the state.
pub fn catalog() -> Vec<Value> {
    illustrations::catalog()
        .values()
        .map(|i| {
            json!({"guide_id": i.slug, "name": i.name, "equipment": i.equipment, "muscle": i.primary_muscle,
        "secondary_muscles": i.secondary_muscles, "svg_url": format!("/illustrations/{}.svg", i.slug)})
        })
        .collect()
}

/// Collect deduplicated `svg_url → data:image/png;base64,…` blurry placeholders for every exercise
/// URL referenced anywhere in `values`.
fn collect_previews(values: &[&Value]) -> BTreeMap<String, String> {
    fn walk(v: &Value, out: &mut BTreeMap<String, String>) {
        match v {
            Value::Object(map) => {
                if let Some(url) = map.get("svg_url").and_then(Value::as_str)
                    && !out.contains_key(url)
                    && let Some(slug) = url.strip_prefix("/illustrations/").and_then(|s| s.strip_suffix(".svg"))
                    && let Some(uri) = illustrations::lqip_data_uri(slug)
                {
                    out.insert(url.to_string(), uri);
                }
                for child in map.values() {
                    walk(child, out);
                }
            }
            Value::Array(arr) => {
                for child in arr {
                    walk(child, out);
                }
            }
            _ => {}
        }
    }
    let mut out = BTreeMap::new();
    for v in values {
        walk(v, &mut out);
    }
    out
}

fn active_workout(db: &Connection, tz: &TimeZone, now: Ts) -> Result<Value> {
    let Some(w) = WorkoutSession::first(
        db,
        "WHERE status != 'PLAN_UPDATED' AND started_at IS NOT NULL ORDER BY started_at DESC",
        [],
    )?
    else {
        return Ok(Value::Null);
    };
    let data = workout::current(db, &w.id, now)?;
    let mut exercises = vec![];
    for row in
        workout::exercises(db, &w.id)?.iter().filter(|r| r.status != crate::db::models::ExerciseStatus::Substituted)
    {
        let name = row.config_json["name"].as_str().unwrap_or_default();
        exercises.push(json!({"id": row.id, "exercise_id": row.exercise_id, "name": name, "svg_url": svg(name, row.config_json["guide_id"].as_str()), "sets": row.planned_working_sets,
            "done": workout::logs(db, &row.id, Some(SetType::Working))?.len(), "status": row.status}));
    }
    let active = &data["active_exercise"];
    let eta = data["eta"].as_str().and_then(|e| Ts::parse(e, None).ok()).map(|e| fmt(e, tz, "%H:%M"));
    let active = if active.is_object() {
        json!({"id": active["id"], "name": active["name"], "set_type": active["set_type"], "set_number": active["set_number"], "sets": active["working_sets"],
            "weight": active["target_weight"], "rep_min": active["rep_min"], "rep_max": active["rep_max"],
            "time": active["seconds"].as_i64().map(workout::format_time)})
    } else {
        Value::Null
    };
    // The last set with its exercise, so the app can fix it (`set_edit`).
    let last = coach::app_last(db, &w.id)?;
    Ok(
        json!({"id": w.id, "template": w.template_snapshot.get("name").cloned().unwrap_or(json!("Workout")), "eta": eta, "active": active,
        "rest_until": data["rest_job"].get("due_at"), "last_set": last["text"], "last": last, "exercises": exercises,
        "live": coach::app_live(db, &w.id, now)?}),
    )
}

/// Wall-clock minutes since 1970-01-01 in `tz`; lets the browser slice days/weeks without timezone math.
fn local_minutes(at: Ts, tz: &TimeZone) -> i64 {
    let local: DateTime = at.local(tz).datetime();
    let epoch = DateTime::constant(1970, 1, 1, 0, 0, 0, 0);
    local.duration_since(epoch).as_secs().div_euclid(60)
}

/// Gym readings of the last `lookback_days` as `[local minutes, count]`, oldest first.
fn crowd_series(db: &Connection, tz: &TimeZone, now: Ts, lookback_days: i64) -> Result<Value> {
    let rows = CrowdObservation::select(
        db,
        "WHERE source = 'GYM_API' AND observed_at <= ?1 AND observed_at >= ?2 ORDER BY observed_at",
        [now, now - SignedDuration::from_hours(24 * lookback_days)],
    )?;
    Ok(json!(rows.iter().map(|r| json!([local_minutes(r.observed_at, tz), r.raw_value])).collect::<Vec<_>>()))
}

/// The gym panel without its `series` (`crowd_series`): the latest reading within `lookback_days`
/// and polling health.
fn crowd_state(db: &Connection, tz: &TimeZone, now: Ts, polling: bool, lookback_days: i64) -> Result<Value> {
    let latest = CrowdObservation::select(
        db,
        "WHERE source = 'GYM_API' AND observed_at <= ?1 AND observed_at >= ?2 ORDER BY observed_at DESC LIMIT 1",
        [now, now - SignedDuration::from_hours(24 * lookback_days)],
    )?
    .pop()
    .map(|r| json!({"count": r.raw_value, "at": r.observed_at, "time": fmt(r.observed_at, tz, "%H:%M")}));
    Ok(json!({"now": latest, "local_now": local_minutes(now, tz), "polling": polling,
        "health": crowd::polling_health(db, now)?}))
}

fn crowd_sessions_window(
    db: &Connection,
    tz: &TimeZone,
    now: Ts,
    back_days: i64,
    ahead_days: i64,
) -> Result<Vec<Value>> {
    let rows = PlannedSession::select(
        db,
        "WHERE status != 'CANCELLED' AND planned_start_at >= ?1 AND planned_start_at < ?2 ORDER BY planned_start_at",
        [now - SignedDuration::from_hours(24 * back_days), now + SignedDuration::from_hours(24 * ahead_days)],
    )?;
    Ok(rows
        .iter()
        .map(|r| {
            json!({"start": local_minutes(r.planned_start_at, tz), "status": r.status,
        "name": r.workout_plan_json.pointer("/template/name").cloned().unwrap_or(json!("Workout"))})
        })
        .collect())
}

/// Planned workouts the attendance chart can show (same 400 days back as `series`, ~6 weeks ahead),
/// as `{start: local minutes, name, status}` so the browser draws them like the "now" line.
fn crowd_sessions(db: &Connection, tz: &TimeZone, now: Ts) -> Result<Vec<Value>> {
    crowd_sessions_window(db, tz, now, 400, 42)
}

fn label(rating: &str) -> Value {
    crowd::LABELS.iter().find(|(k, _)| *k == rating).map(|(_, v)| json!(v)).unwrap_or(Value::Null)
}

fn present(s: Option<&str>) -> Option<&str> {
    s.filter(|s| !s.is_empty())
}

/// Finished workouts, newest first, with every working set. PRs: a heavier top set than any earlier
/// session of that exercise.
fn history(db: &Connection, tz: &TimeZone, unit: WeightUnit) -> Result<Vec<Value>> {
    let workouts = WorkoutSession::select(
        db,
        "WHERE status = 'PLAN_UPDATED' AND completed_at IS NOT NULL ORDER BY completed_at",
        [],
    )?;
    let ask_crowd = crowd::should_ask_feedback(db)?;
    let ratings: HashMap<String, String> =
        CrowdFeedback::select(db, "", [])?.into_iter().map(|f| (f.workout_session_id, f.rating)).collect();
    // Early workouts predate guide_ids; current templates know each exercise's illustration/muscle.
    let mut guides: HashMap<String, Option<String>> = HashMap::new();
    for t in WorkoutTemplate::select(db, "", [])? {
        let list = |k: &str| t.definition_json.get(k).and_then(Value::as_array).cloned().unwrap_or_default();
        for spec in list("exercises").into_iter().chain(list("alternatives")) {
            if let Some(id) = spec["id"].as_str() {
                guides.insert(id.into(), spec["guide_id"].as_str().map(String::from));
            }
        }
    }
    let mut exercises_by_workout: HashMap<String, Vec<WorkoutExercise>> = HashMap::new();
    for row in WorkoutExercise::select(db, "ORDER BY position, id", [])? {
        exercises_by_workout.entry(row.workout_session_id.clone()).or_default().push(row);
    }
    let mut logs_by_exercise: HashMap<String, Vec<SetLog>> = HashMap::new();
    for log in SetLog::select(db, "WHERE set_type = ?1 ORDER BY logged_at, set_number", [SetType::Working])? {
        logs_by_exercise.entry(log.workout_exercise_id.clone()).or_default().push(log);
    }
    let mut best: HashMap<String, f64> = HashMap::new();
    let mut result = vec![];
    for w in &workouts {
        let (mut exercises, mut volume, mut sets, mut prs, mut last_log, mut abandoned) =
            (vec![], 0.0, 0, vec![], None::<Ts>, false);
        for row in exercises_by_workout.remove(&w.id).unwrap_or_default() {
            abandoned |= row.deferred_reason.as_deref() == Some("abandoned");
            let done = logs_by_exercise.remove(&row.id).unwrap_or_default();
            let Some(last) = done.last() else { continue };
            last_log = Some(last_log.map_or(last.logged_at, |l| l.max(last.logged_at)));
            let kind = workout::kind(&row).in_unit(unit);
            // Only kilograms lifted chart and count: not an assisted machine's help, a time or a distance.
            let lifted = workout::measure(&row) == Measure::Reps && kind.load != Load::Assisted;
            let top = done.iter().map(|s| kind.signed(s.weight)).fold(f64::MIN, f64::max);
            let name = row.config_json["name"].as_str().unwrap_or_default().to_string();
            if workout::measure(&row) == Measure::Reps {
                if best.get(&row.exercise_id).is_some_and(|b| top > *b) {
                    prs.push(name.clone());
                }
                let entry = best.entry(row.exercise_id.clone()).or_insert(f64::MIN);
                *entry = entry.max(top);
            }
            if lifted {
                volume += done.iter().map(|s| s.weight * s.reps as f64).sum::<f64>();
            }
            sets += done.iter().filter(|s| s.seconds.is_none() && s.meters.is_none()).count();
            let guide = present(row.config_json["guide_id"].as_str())
                .or_else(|| present(guides.get(&row.exercise_id).and_then(|g| g.as_deref())))
                .unwrap_or(&row.exercise_id);
            let muscle = illustrations::primary_muscle(Some(guide)).or_else(|| workout::muscle(&row));
            exercises.push(json!({"id": row.exercise_id, "name": name, "muscle": muscle, "svg_url": svg(&name, illustrations::catalog().contains_key(guide).then_some(guide)),
                "lifted": lifted, "unit": kind.unit(), "added": kind.load == Load::Added, "per_side": kind.per_side,
                "equipment": illustrations::catalog().get(guide).map(|i| i.equipment.clone()),
                "sets": done.iter().map(|s| json!({"id": s.id, "weight": s.weight, "reps": s.reps, "seconds": s.seconds, "meters": s.meters,
                    "text": kind.set(s.weight, s.reps, s.seconds, s.meters), "rank": kind.signed(s.weight)})).collect::<Vec<_>>()}));
        }
        let started_at = w.started_at.or(w.completed_at).expect("completed workout");
        let mut seconds = w.actual_duration_seconds.unwrap_or(0);
        if abandoned && let Some(last) = last_log {
            // Closed automatically hours later: count only the time actually training.
            seconds = (last - started_at).as_secs();
        }
        result.push(json!({"id": w.id, "date": started_at.local(tz).date().to_string(), "label": fmt(started_at, tz, "%a %-d %b"), "time": fmt(started_at, tz, "%H:%M"),
            "template": w.template_snapshot.get("name").cloned().unwrap_or(json!("Workout")), "minutes": seconds.div_euclid(60),
            "sets": sets, "volume": round(volume, 0) as i64, "prs": prs, "crowd": ratings.get(&w.id).map(|r| label(r)), "exercises": exercises,
            "finished_at": w.completed_at, "rate": if !ask_crowd || ratings.contains_key(&w.id) { vec![] } else { coach::crowd_buttons(&w.id)? }}));
    }
    // The newest workout's last set can still be fixed from its "done" card.
    if let Some(newest) = result.last_mut() {
        newest["last"] = coach::app_last(db, newest["id"].as_str().unwrap_or_default())?;
    }
    result.reverse();
    Ok(result)
}

/// Estimated 1-rep max (`trends::e1rm`), to the nearest 0.5 kg.
pub fn one_rep_max(weight: f64, reps: i64) -> f64 {
    round(crate::domain::trends::e1rm(weight, reps) * 2.0, 0) / 2.0
}

fn workout_date(w: &Value) -> Date {
    w["date"].as_str().and_then(|d| d.parse().ok()).expect("history date")
}

/// Numbers that answer: am I consistent, am I progressing, what am I training, when is it quiet.
fn insights(db: &Connection, tz: &TimeZone, now: Ts, profile: &Profile, done: &[Value]) -> Result<Value> {
    let today = now.local(tz).date();
    let monday = today.checked_sub((today.weekday().to_monday_zero_offset() as i64).days())?;
    let mut weeks = vec![];
    for back in (0..=7).rev() {
        let start = monday.checked_sub((7 * back).days())?;
        let end = start.checked_add(7.days())?;
        let count = done.iter().filter(|w| (start..end).contains(&workout_date(w))).count();
        weeks.push(json!({"label": start.strftime("%-d %b").to_string(), "start": start.to_string(), "count": count}));
    }
    let volume_between = |start: Date, end: Date| -> i64 {
        done.iter().filter(|w| (start..end).contains(&workout_date(w))).map(|w| w["volume"].as_i64().unwrap_or(0)).sum()
    };
    let mut order: Vec<String> = vec![];
    let mut progress: HashMap<String, Value> = HashMap::new();
    for w in done.iter().rev() {
        for exercise in w["exercises"].as_array().into_iter().flatten() {
            let sets = exercise["sets"].as_array().cloned().unwrap_or_default();
            if exercise["lifted"] == false {
                continue; // timed, distance or assisted: no 1-rep max to chart
            }
            // Best set by estimated 1-rep max, so 12 × 40 and 8 × 50 compare on one line (on a tie the first set wins).
            let key = |s: &Value| {
                (
                    one_rep_max(s["weight"].as_f64().unwrap_or(0.0), s["reps"].as_i64().unwrap_or(0)),
                    s["reps"].as_i64().unwrap_or(0),
                )
            };
            let Some(top) = sets.iter().fold(None::<&Value>, |best, s| match best {
                Some(b) if key(b).partial_cmp(&key(s)) != Some(std::cmp::Ordering::Less) => Some(b),
                _ => Some(s),
            }) else {
                continue;
            };
            let id = exercise["id"].as_str().unwrap_or_default().to_string();
            let entry = progress.entry(id.clone()).or_insert_with(|| {
                order.push(id.clone());
                json!({"id": id, "name": exercise["name"], "points": []})
            });
            let (weight, reps) = (top["weight"].as_f64().unwrap_or(0.0), top["reps"].as_i64().unwrap_or(0));
            entry["points"].as_array_mut().expect("points").push(json!({"date": w["date"], "label": w["label"], "weight": top["weight"], "reps": top["reps"], "e1rm": one_rep_max(weight, reps)}));
        }
    }
    let mut muscle_order: Vec<String> = vec![];
    let mut muscles: HashMap<String, (f64, i64)> = HashMap::new();
    let cutoff = today.checked_sub(28.days())?;
    for w in done.iter().filter(|w| workout_date(w) >= cutoff) {
        for exercise in w["exercises"].as_array().into_iter().flatten() {
            let key = exercise["muscle"].as_str().filter(|m| !m.is_empty()).unwrap_or("Other").to_string();
            let sets = exercise["sets"].as_array().cloned().unwrap_or_default();
            let entry = muscles.entry(key.clone()).or_insert_with(|| {
                muscle_order.push(key);
                (0.0, 0)
            });
            entry.0 += sets
                .iter()
                .filter(|_| exercise["lifted"] != false)
                .map(|s| s["weight"].as_f64().unwrap_or(0.0) * s["reps"].as_f64().unwrap_or(0.0))
                .sum::<f64>();
            entry.1 += sets.len() as i64;
        }
    }
    let mut muscle_list: Vec<(String, f64, i64)> =
        muscle_order.into_iter().map(|m| (m.clone(), muscles[&m].0, muscles[&m].1)).collect();
    muscle_list.sort_by(|a, b| b.1.total_cmp(&a.1));
    // Gym crowd by weekday × hour: recency-weighted mean of daily means (matches CrowdModel).
    let mut cells: BTreeMap<(i8, i8), BTreeMap<Date, Vec<f64>>> = BTreeMap::new();
    for row in CrowdObservation::select(
        db,
        "WHERE source = 'GYM_API' AND observed_at >= ?1",
        [now - SignedDuration::from_hours(24 * 90)],
    )? {
        let local = row.observed_at.local(tz);
        cells
            .entry((local.weekday().to_monday_zero_offset(), local.hour()))
            .or_default()
            .entry(local.date())
            .or_default()
            .push(row.raw_value);
    }
    let heatmap: Vec<Value> = cells
        .iter()
        .filter_map(|((d, h), dates)| {
            let (avg, days) = crowd::weighted_daily_mean(dates.iter().map(|(day, v)| (*day, v.as_slice())), today)?;
            Some(json!({"weekday": d, "hour": h, "count": round(avg, 1), "days": days}))
        })
        .collect();
    let recent_cut = today.checked_sub(30.days())?;
    let recent: Vec<&Value> = done.iter().filter(|w| workout_date(w) >= recent_cut).collect();
    Ok(json!({"target": profile.weekly_target_sessions, "weeks": weeks,
        "kpis": {"workouts_30d": recent.len(), "this_week": weeks.last().map(|w| w["count"].clone()),
            // Rolling windows: a Monday morning shouldn't read as "-100% vs last week".
            "volume_7d": volume_between(today.checked_sub(6.days())?, today.checked_add(1.day())?),
            "volume_prev_7d": volume_between(today.checked_sub(13.days())?, today.checked_sub(6.days())?),
            "prs_30d": recent.iter().map(|w| w["prs"].as_array().map_or(0, Vec::len)).sum::<usize>()},
        "progress": order.iter().map(|id| progress[id].clone()).collect::<Vec<_>>(),
        "muscles": muscle_list.into_iter().map(|(m, v, s)| json!({"muscle": m, "volume": round(v, 0) as i64, "sets": s})).collect::<Vec<_>>(),
        "heatmap": heatmap}))
}

/// Every weigh-in, oldest first, with the average of the 7 days up to it (the trend line).
fn body_weight(db: &Connection, tz: &TimeZone, now: Ts) -> Result<Vec<Value>> {
    let rows = BodyWeight::select(db, "WHERE measured_at <= ?1 ORDER BY measured_at", [now])?;
    Ok(rows
        .iter()
        .map(|row| {
            let week: Vec<f64> = rows.iter().filter(|r| row.measured_at - SignedDuration::from_hours(24 * 7) < r.measured_at && r.measured_at <= row.measured_at).map(|r| r.kg).collect();
            json!({"date": row.measured_at.local(tz).date().to_string(), "label": fmt(row.measured_at, tz, "%a %-d %b %Y"), "kg": row.kg, "avg": round(crowd::mean(&week), 1)})
        })
        .collect())
}

/// What the agent remembers: what the owner told it and what it learned from their behaviour, each oldest first, and how much of
/// each budget they use.
fn memory(db: &Connection) -> Result<Value> {
    let now = Ts::now();
    let notes = crate::tools::meta::active_notes(db, now)?;
    let list = |kind: NoteKind| -> Vec<Value> {
        notes
            .iter()
            .filter(|n| n.kind == kind)
            .map(|n| json!({"id": n.id, "text": n.text, "expires_at": n.expires_at, "updated_at": n.updated_at.iso()}))
            .collect()
    };
    let usage = |kind: NoteKind| -> Result<Value> {
        Ok(json!({"used": crate::tools::meta::used_at(db, kind, now)?, "limit": crate::tools::meta::budget(kind)}))
    };
    Ok(
        json!({"owner": list(NoteKind::Owner), "learned": list(NoteKind::Learned), "usage": {"owner": usage(NoteKind::Owner)?, "learned": usage(NoteKind::Learned)?}}),
    )
}

/// What the agent built, on or off, each with its versions newest first, and the latest capability gaps.
fn extensions(db: &Connection, tz: &TimeZone) -> Result<Value> {
    use crate::domain::extensions::{CapabilityGap, Extension, ExtensionVersion};
    let mut items = vec![];
    for e in Extension::select(db, "ORDER BY enabled DESC, kind, name", [])? {
        let versions: Vec<Value> = ExtensionVersion::select(
            db,
            "WHERE extension_id = ?1 ORDER BY version DESC",
            [e.id],
        )?
        .into_iter()
        .map(|v| {
            json!({"version": v.version, "author": v.author, "enabled": v.enabled, "summary": v.spec_json.summary(),
                "same": v.spec_json == e.spec_json, "when": fmt(v.created_at, tz, "%a %-d %b %H:%M")})
        })
        .collect();
        items.push(
            json!({"id": e.id, "kind": e.kind, "name": e.name, "enabled": e.enabled, "summary": e.spec_json.summary(),
            "spec": e.spec_json, "versions": versions}),
        );
    }
    let gaps: Vec<Value> = CapabilityGap::select(db, "ORDER BY id DESC LIMIT 20", [])?
        .into_iter()
        .map(|g| json!({"when": fmt(g.at, tz, "%a %-d %b %H:%M"), "source": g.source, "asked": g.asked, "tried": g.tried, "why": g.why}))
        .collect();
    Ok(json!({"items": items, "gaps": gaps}))
}

fn recent_activity(db: &Connection, tz: &TimeZone) -> Result<Vec<Value>> {
    let marks = ACTIVITY.iter().map(|(t, _)| format!("'{t}'")).collect::<Vec<_>>().join(", ");
    let events = AgentEvent::select(db, &format!("WHERE type IN ({marks}) ORDER BY created_at DESC LIMIT 12"), [])?;
    Ok(events
        .iter()
        .map(|e| {
            json!({"time": fmt(e.created_at, tz, "%H:%M"), "day": fmt(e.created_at, tz, "%a"),
                "text": ACTIVITY.iter().find(|(t, _)| *t == e.r#type).map(|(_, text)| *text)})
        })
        .collect())
}

fn week_range(today: Date) -> Result<String> {
    Ok(format!("{} – {}", today.strftime("%-d %b"), today.checked_add(6.days())?.strftime("%-d %b")))
}

/// How far back the gym chart reaches.
const CROWD_DAYS: i64 = 400;

/// `snapshot`'s slow parts, ~95% of its time with a year of data: workout history, insights and the
/// crowd series, kept serialized. They change only with the data or the date.
struct Heavy {
    history: Box<RawValue>,
    insights: Box<RawValue>,
    series: Box<RawValue>,
    /// `collect_previews` of the history.
    previews: BTreeMap<String, String>,
}

/// The last `Heavy`, kept until another connection commits or the local date changes. SQLite's
/// `PRAGMA data_version`, read on a connection of our own (`probe`), moves with every commit.
struct HeavyCache {
    path: String,
    probe: Connection,
    key: (i64, Date),
    heavy: Arc<Heavy>,
}

static HEAVY: Mutex<Option<HeavyCache>> = Mutex::new(None);

/// `Heavy` for `db`, from the cache when nothing was committed since. Rolling windows (90-day heat map,
/// 400-day series) move on with the next commit (crowd polling writes every 15 min) or day.
fn heavy(db: &Connection, tz: &TimeZone, now: Ts, profile: &Profile) -> Result<Arc<Heavy>> {
    let compute = || -> Result<Arc<Heavy>> {
        let done = history(db, tz, profile.weight_unit)?;
        let mut insights = insights(db, tz, now, profile, &done)?;
        insights["weight"] = json!(body_weight(db, tz, now)?);
        let history = json!(done);
        Ok(Arc::new(Heavy {
            previews: collect_previews(&[&history]),
            history: to_raw_value(&history)?,
            insights: to_raw_value(&insights)?,
            series: to_raw_value(&crowd_series(db, tz, now, CROWD_DAYS)?)?,
        }))
    };
    // In-memory DBs have no other connection to probe; inside a transaction `db` sees writes the probe can't.
    let Some(path) = db.path().filter(|p| !p.is_empty() && db.is_autocommit()) else { return compute() };
    let mut slot = HEAVY.lock().unwrap_or_else(PoisonError::into_inner);
    let probe = match slot.take().filter(|c| c.path == path) {
        Some(cache) => {
            let version = cache.probe.query_row("PRAGMA data_version", [], |r| r.get(0))?;
            if cache.key == (version, now.local(tz).date()) {
                let heavy = cache.heavy.clone();
                *slot = Some(cache);
                return Ok(heavy);
            }
            cache.probe
        }
        None => crate::db::open_readonly(std::path::Path::new(path))?,
    };
    // Read the version before computing: a commit midway makes the next request recompute.
    let version = probe.query_row("PRAGMA data_version", [], |r| r.get(0))?;
    let heavy = compute()?;
    *slot =
        Some(HeavyCache { path: path.to_string(), probe, key: (version, now.local(tz).date()), heavy: heavy.clone() });
    Ok(heavy)
}

/// The state's JSON: `head`, then the `Heavy` parts copied in as they were serialized.
#[derive(Serialize)]
struct Body<'a> {
    #[serde(flatten)]
    head: Value,
    crowd: Crowd<'a>,
    history: &'a RawValue,
    insights: &'a RawValue,
}

#[derive(Serialize)]
struct Crowd<'a> {
    #[serde(flatten)]
    head: Value,
    series: &'a RawValue,
}

/// The whole dashboard state, as JSON.
pub fn snapshot(db: &Connection, now: Ts) -> Result<Vec<u8>> {
    let profile = if UserProfile::get(db, 1)?.is_some() { get_profile(db)? } else { Profile::default() };
    let tz = profile.tz();
    let today = now.local(&tz).date();
    let settings = RuntimeSettings::get(db, 1)?;
    let heavy = heavy(db, &tz, now, &profile)?;
    let polling = settings.as_ref().is_some_and(|s| s.enabled && s.crowd_polling_enabled);
    let mut crowd = crowd_state(db, &tz, now, polling, CROWD_DAYS)?;
    crowd["sessions"] = json!(crowd_sessions(db, &tz, now)?);
    let next = next_session(db, &tz, now, profile.weight_unit)?;
    let workout = active_workout(db, &tz, now)?;
    let plans_val = json!(plans(db, profile.weight_unit)?);
    let mut previews = heavy.previews.clone();
    previews.extend(collect_previews(&[&next, &workout, &plans_val]));
    let head = json!({
        "captured_at": now.iso(), "timezone": profile.timezone, "unit": profile.weight_unit,
        "setup_done": crate::domain::onboarding::finished(db)?,
        "ics_path": crate::domain::profile::ics_token(db)?.map(|t| format!("/calendar/{t}.ics")),
        "profile": {
            "weekly_target_sessions": profile.weekly_target_sessions,
            "rest_seconds": profile.rest_seconds,
            "earliest_workout_start": profile.earliest_workout_start.strftime("%H:%M").to_string(),
            "latest_workout_finish": profile.latest_workout_finish.strftime("%H:%M").to_string(),
            "weight_unit": profile.weight_unit,
        },
        "runtime": {
            "enabled": settings.as_ref().is_some_and(|s| s.enabled),
            "crowd_polling_enabled": settings.as_ref().is_some_and(|s| s.crowd_polling_enabled),
        },
        "range": week_range(today)?,
        "days": days(db, &tz, today)?, "next": next, "workout": workout,
        "memory": memory(db)?, "extensions": extensions(db, &tz)?, "plans": plans_val,
        "previews": previews,
        "activity": recent_activity(db, &tz)?,
    });
    let body = Body {
        head,
        crowd: Crowd { head: crowd, series: &heavy.series },
        history: &heavy.history,
        insights: &heavy.insights,
    };
    Ok(serde_json::to_vec(&body)?)
}

/// Lightweight `{id, name}` list of the owner's workout templates for the Today quick-start picker.
fn start_templates(db: &Connection) -> Result<Vec<Value>> {
    let mut templates = WorkoutTemplate::select(db, "ORDER BY id", [])?;
    if templates.iter().any(|t| t.definition_json.get("source").and_then(Value::as_str) != Some("demo_fixture")) {
        templates.retain(|t| t.definition_json.get("source").and_then(Value::as_str) != Some("demo_fixture"));
    }
    Ok(templates
        .into_iter()
        .map(|row| {
            let name = row.definition_json.get("name").and_then(Value::as_str).unwrap_or(&row.id);
            json!({"id": row.id, "name": name})
        })
        .collect())
}

/// Typical hourly check-ins for today's weekday (last 13 weeks), matching `typicalDay` in `web/app.js`,
/// so `/api/today` can draw the typical curve and later-today forecast on the first paint.
fn crowd_typical_today(db: &Connection, tz: &TimeZone, now: Ts) -> Result<Vec<Value>> {
    let day = local_minutes(now, tz).div_euclid(1440) * 1440;
    let rows = CrowdObservation::select(
        db,
        "WHERE source = 'GYM_API' AND observed_at <= ?1 AND observed_at >= ?2 ORDER BY observed_at",
        [now, now - SignedDuration::from_hours(24 * 92)],
    )?;
    let mut hours: BTreeMap<i64, BTreeMap<i64, Vec<f64>>> = BTreeMap::new();
    for r in rows {
        let m = local_minutes(r.observed_at, tz);
        let back = day - m.div_euclid(1440) * 1440;
        if back <= 0 || back > 91 * 1440 || back % (7 * 1440) != 0 {
            continue;
        }
        let hour = (m.rem_euclid(1440)) / 60;
        hours.entry(hour).or_default().entry(back).or_default().push(r.raw_value);
    }
    let avg = |vals: &[f64]| vals.iter().sum::<f64>() / vals.len() as f64;
    Ok(hours
        .into_iter()
        .map(|(hour, dates)| {
            let day_means: Vec<f64> = dates.values().map(|v| avg(v)).collect();
            json!([day + hour * 60 + 30, round(avg(&day_means), 1)])
        })
        .collect())
}

/// Fast initial snapshot for cold loads on the Today tab: skips 400-day crowd history, full workout
/// history, insights, memory and extensions so the first paint arrives in ~2–3 KB gzipped.
pub fn today_snapshot(db: &Connection, now: Ts) -> Result<Value> {
    let profile = if UserProfile::get(db, 1)?.is_some() { get_profile(db)? } else { Profile::default() };
    let tz = profile.tz();
    let today = now.local(&tz).date();
    let settings = RuntimeSettings::get(db, 1)?;
    let polling = settings.as_ref().is_some_and(|s| s.enabled && s.crowd_polling_enabled);
    let mut crowd = crowd_state(db, &tz, now, polling, 2)?;
    crowd["series"] = crowd_series(db, &tz, now, 2)?;
    crowd["typical"] = json!(crowd_typical_today(db, &tz, now)?);
    crowd["sessions"] = json!(crowd_sessions_window(db, &tz, now, 2, 7)?);
    let next = next_session(db, &tz, now, profile.weight_unit)?;
    let workout = active_workout(db, &tz, now)?;
    let previews = collect_previews(&[&next, &workout]);
    Ok(json!({
        "captured_at": now.iso(), "timezone": profile.timezone, "unit": profile.weight_unit,
        "setup_done": crate::domain::onboarding::finished(db)?,
        "range": week_range(today)?,
        "days": days(db, &tz, today)?, "next": next, "workout": workout,
        "start_templates": start_templates(db)?,
        "crowd": crowd, "previews": previews,
        "activity": recent_activity(db, &tz)?,
    }))
}

/// Lightweight snapshot for the 3 s live-workout poll: skips 400-day crowd series and full history.
pub fn live_snapshot(db: &Connection, now: Ts) -> Result<Value> {
    let profile = if UserProfile::get(db, 1)?.is_some() { get_profile(db)? } else { Profile::default() };
    let tz = profile.tz();
    Ok(json!({
        "captured_at": now.iso(),
        "timezone": profile.timezone,
        "unit": profile.weight_unit,
        "setup_done": crate::domain::onboarding::finished(db)?,
        "workout": active_workout(db, &tz, now)?,
        "next": next_session(db, &tz, now, profile.weight_unit)?,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cached_parts_follow_commits_from_other_connections() {
        let (path, db) = crate::db::test::file();
        let reader = crate::db::open_readonly(&path).unwrap();
        let now = Ts::now();
        let weigh_ins = || {
            let state: Value = serde_json::from_slice(&snapshot(&reader, now).unwrap()).unwrap();
            state["insights"]["weight"].as_array().unwrap().len()
        };
        assert_eq!(weigh_ins(), 0);
        let at = (now - SignedDuration::from_hours(1)).db();
        db.execute("INSERT INTO body_weight VALUES ('w1', ?1, 80, ?1)", [&at]).unwrap();
        assert_eq!(weigh_ins(), 1);
        assert_eq!(weigh_ins(), 1);
    }

    #[test]
    fn one_rep_max_makes_different_rep_counts_comparable() {
        assert_eq!((one_rep_max(50.0, 8), one_rep_max(100.0, 1), one_rep_max(0.0, 15)), (63.5, 100.0, 0.0));
    }

    /// 2026-11-19: "Start Cardio" showed all day for an evening session. It shows from get-ready time on.
    #[test]
    fn start_shows_from_get_ready_time() {
        use crate::db::models::{PlannedSession, SessionStatus};
        use crate::domain::workout::tests::at;
        let db = crate::db::test::with_short_template();
        let start = at(6 * 3600);
        let mut plan = PlannedSession::new("2026-10-12".into(), Some("short".into()), false);
        plan.status = SessionStatus::Committed;
        (plan.planned_start_at, plan.planned_end_at, plan.prep_start_at, plan.leave_home_at) =
            (start, start.mins(60), start.mins(-45), start.mins(-20));
        plan.insert(&db).unwrap();
        let begin = |now| next_session(&db, &TimeZone::UTC, now, WeightUnit::Kg).unwrap()["begin"].clone();
        assert_eq!(begin(start.mins(-46)), Value::Null);
        assert_eq!(begin(start.mins(-45)), json!(coach::begin_data(&plan.id)));
    }

    #[test]
    fn history_bulk_loads_exercises_working_sets_and_prs() {
        let db = crate::db::test::with_short_template();
        let t1 = Ts::parse("2026-10-12T10:00:00Z", None).unwrap();
        let t2 = Ts::parse("2026-10-15T10:00:00Z", None).unwrap();
        let log_one = |at: Ts, weight: f64, key: &str| {
            let started = workout::start(&db, Some("short"), None, true, at, &format!("{key}-start")).unwrap();
            let wid = started["data"]["workout_id"].as_str().unwrap().to_string();
            workout::log_set(
                &db,
                &wid,
                &crate::domain::set_parser::SetInput::reps(50.0, 5, SetType::Warmup),
                at.mins(1),
                &format!("{key}-w"),
            )
            .unwrap();
            for n in 1..=2 {
                workout::log_set(
                    &db,
                    &wid,
                    &crate::domain::set_parser::SetInput::reps(weight, 8, SetType::Working),
                    at.mins(2 + n * 2),
                    &format!("{key}-{n}"),
                )
                .unwrap();
            }
            crate::domain::audit::finish(&db, &wid, at.mins(20), &format!("{key}-fin")).unwrap();
        };
        log_one(t1, 80.0, "w1");
        log_one(t2, 85.0, "w2");

        let tz = TimeZone::get("Europe/Berlin").unwrap();
        let hist = history(&db, &tz, WeightUnit::Kg).unwrap();
        assert_eq!(hist.len(), 2);
        // Newest first: 85 kg beats earlier 80 kg -> Bench PR; warmup excluded from working sets/volume.
        assert_eq!(hist[0]["volume"], 1360);
        assert_eq!(hist[0]["sets"], 2);
        assert_eq!(hist[0]["prs"], json!(["Bench"]));
        assert_eq!(hist[1]["volume"], 1280);
        assert_eq!(hist[1]["prs"], json!([]));
    }
}
