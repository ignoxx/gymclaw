//! Telegram coach flows: cards, taps and typed sets.
//!
//! Deterministic and model-free: a typed set, a button tap or an agent action in; a `CoachView` out
//! (see `view.rs` for what each flag means to the renderer). Button data is
//! `gc:<action>:<exercise-ref>[:args]` (≤ 64 bytes). The ref is the first 8 characters of the workout
//! exercise ID, so old buttons stop working once the workout has moved past that exercise.
mod app;
pub use app::*;

use std::path::Path;

use serde_json::{Map, Value, json};

use crate::db::Connection;
use crate::db::models::{
    ChatMessage, ExerciseStatus, PlannedSession, SetType, WorkoutExercise, WorkoutSession, WorkoutStatus,
};
use crate::domain::adaptation::{self, spec_of};
use crate::domain::audit;
use crate::domain::core::mutate;
use crate::domain::crowd::{LABELS, record_feedback};
use crate::domain::highlights::{self, Change};
use crate::domain::illustrations::{catalog, timed};
use crate::domain::profile::{get_profile, update_profile};
use crate::domain::set_parser::{SetInput, parse_block, parse_set, split_chunks};
use crate::domain::templates::{Load, Measure, SetKind, remember_swap};
use crate::domain::view::{Button, Card, CardKind, CoachView, Edit};
use crate::domain::workout::{
    self, active_workout, cut_rest, exercises, format_distance, format_time, g, guide_id, kind, log_set, logs, measure,
    name, pending_rest, rest_complete, set_rest, skip_rest, skip_warmup, start, unresolved, working_count,
};
use crate::error::{Error, Result};
use crate::time::Ts;

fn button(text: impl Into<String>, parts: &[&str]) -> Result<Button> {
    let data = format!("gc:{}", parts.join(":"));
    if data.len() > 64 {
        crate::bail!("CALLBACK_TOO_LONG", "Telegram callback data exceeds 64 bytes");
    }
    Ok(Button { text: text.into(), data })
}

fn card(text: String, buttons: Vec<Vec<Button>>) -> Card {
    Card { text, buttons, ..Card::default() }
}

fn reference(id: &str) -> &str {
    &id[..id.len().min(8)]
}

fn handled() -> CoachView {
    CoachView { handled: true, ..CoachView::default() }
}

fn acked(ack: impl Into<String>, cards: Vec<Card>) -> CoachView {
    CoachView { ack: Some(ack.into()), cards, ..handled() }
}

fn deleted(cards: Vec<Card>) -> CoachView {
    CoachView { delete: true, cards, ..handled() }
}

/// `workout::next_working_set`, or bodyweight reps (no weight to ask for). The set card, its quick
/// button and the rest countdown all show this, so they never disagree.
fn next_set(db: &Connection, row: &WorkoutExercise, bodyweight: bool) -> Result<Option<(f64, i64)>> {
    Ok(workout::next_working_set(db, row)?.or(bodyweight.then_some((0.0, row.rep_min))))
}

/// Card for whatever the owner should do next. Every set card carries the illustration.
pub fn exercise_card(db: &Connection, workout_id: &str, now: Ts) -> Result<Card> {
    let unit = get_profile(db)?.weight_unit;
    let data = workout::state(db, workout_id, now)?;
    let rows = exercises(db, workout_id)?;
    let deferred: Vec<&WorkoutExercise> = rows.iter().filter(|e| e.status == ExerciseStatus::Deferred).collect();
    let Some(active) = data.active_exercise else {
        let Some(waiting) = deferred.first() else {
            crate::bail!("NO_ACTIVE_EXERCISE", "Nothing left to act on; end the workout")
        };
        let r = reference(&waiting.id);
        return Ok(card(
            format!("Only **{}** left. It was taken earlier.", name(waiting)),
            vec![
                vec![button("✅ It's free now", &["free", r])?, button("🔄 Swap", &["swap", r])?],
                vec![button("⏭ Skip it", &["drop", r])?],
            ],
        ));
    };
    let r = reference(&active.id);
    let row = rows.iter().find(|e| e.id == active.id).expect("active row");
    if let Some(rest) = data.rest_job {
        // Resting there is nothing to log yet: just the countdown and ways to shorten it.
        let upcoming = if active.new_exercise {
            format!("next: **{}**", active.name)
        } else {
            format!("**{}** set {}/{}", active.name, active.set_number, active.working_sets)
        };
        let weight = if active.set_type == SetType::Warmup {
            active.target_weight
        } else {
            next_set(db, row, active.bodyweight)?.map_or(0.0, |(w, _)| w)
        };
        let target = if active.measure == Measure::Time {
            active.seconds.map_or("timed".into(), format_time)
        } else if active.measure == Measure::Distance {
            active.meters.map_or("distance".into(), format_distance)
        } else if weight > 0.0 {
            active.kind().in_unit(unit).weight(weight)
        } else if active.bodyweight {
            "Bodyweight".into()
        } else {
            format!("? {}", unit.label())
        };
        // Shorter or longer: a cut by a negative number adds time (a hard set needs more rest).
        return Ok(Card {
            text: format!("until {upcoming} · {target}"),
            photo: None,
            buttons: vec![
                vec![
                    button("−30s", &["cut", r, "30"])?,
                    button("−15s", &["cut", r, "15"])?,
                    button("+15s", &["cut", r, "-15"])?,
                    button("+30s", &["cut", r, "-30"])?,
                ],
                vec![button("⏭ Skip", &["skip", r])?],
            ],
            rest_until: Some(rest.due_at),
            kind: CardKind::Rest,
            effect: None,
            workout_id: Some(workout_id.into()),
            exercise_id: Some(active.id.clone()),
        });
    }
    let head =
        format!("**{}**{}", active.name, active.primary_muscle.as_ref().map(|m| format!(" · {m}")).unwrap_or_default());
    let set_kind = active.kind().in_unit(unit);
    let has_pending = rows.iter().any(|e| e.status == ExerciseStatus::Pending);
    let (mut lines, mut buttons) = if active.set_type == SetType::Warmup {
        let mut row2 = vec![button("🔄 Swap", &["swap", r])?];
        if has_pending {
            row2.push(button("↪ Later", &["later", r])?);
        }
        (
            vec![head, format!("Warm-up · {}", set_kind.target(active.rep_min, active.rep_max, active.target_weight))],
            vec![vec![button("✅ Warm-up done", &["warm", r])?, button("Skip warm-up", &["nowarm", r])?], row2],
        )
    } else {
        let set_line = format!("Set {}/{}", active.set_number, active.working_sets);
        let (mut lines, mut buttons) = (vec![head], vec![]);
        if active.measure == Measure::Time {
            // One tap logs the planned time; any other time is typed.
            let step = if active.working_sets > 1 { format!("{set_line} · ") } else { String::new() };
            if let Some(seconds) = active.seconds {
                let time = set_kind.reps(&format_time(seconds));
                lines.push(format!("{step}⏱ {time}"));
                lines.push("✍️ Other time? Reply it, e.g. `30 min`".into());
                buttons.push(vec![button(format!("✅ {time}"), &["time", r, &seconds.to_string()])?]);
            } else {
                lines.push(format!("{step}⏱ **? min**"));
                lines.push("✍️ **Reply the time:** `25 min`".into());
            }
        } else if active.measure == Measure::Distance {
            // Same as a time: one tap logs the planned distance.
            let step = if active.working_sets > 1 { format!("{set_line} · ") } else { String::new() };
            if let Some(meters) = active.meters {
                lines.push(format!("{step}📏 {}", format_distance(meters)));
                lines.push("✍️ Other distance? Reply it, e.g. `2.5 km`".into());
                let label = format!("✅ {}", format_distance(meters));
                buttons.push(vec![button(label, &["dist", r, &g(meters)])?]);
            } else {
                lines.push(format!("{step}📏 **? m**"));
                lines.push("✍️ **Reply the distance:** `2 km`".into());
            }
        } else if let Some((weight, reps)) = next_set(db, row, active.bodyweight)? {
            lines.push(format!("{set_line} · {}", set_kind.target(active.rep_min, active.rep_max, weight)));
            let label = format!("✅ {}", set_kind.set(weight, reps, None, None));
            buttons.push(vec![button(label, &["log", r, &g(weight), &reps.to_string()])?]);
        } else {
            // Unknown weight: the gap is the headline and the reply format is impossible to miss.
            let guess = guess_set(db, row, active.rep_min)?;
            let example = guess.as_ref().map_or(
                format!("{}x{}", active.rep_min, if unit == crate::db::models::WeightUnit::Lb { 90 } else { 40 }),
                |(w, reps, _)| format!("{reps}x{}", g(unit.to_display(*w))),
            );
            let reps = set_kind.target(active.rep_min, active.rep_max, 0.0);
            lines.push(format!("{set_line} · {} × **? {}**", reps.trim_end_matches(" reps"), set_kind.unit()));
            lines.push(format!("✍️ **Reply reps × weight:** `{example}`"));
            if let Some((weight, reps, source)) = guess {
                lines.push(format!("💡 Guess from {source}"));
                let label = format!("✅ {}?", set_kind.set(weight, reps, None, None));
                buttons.push(vec![button(label, &["log", r, &g(weight), &reps.to_string()])?]);
            }
        }
        // Swap / defer only before the first set: once the owner is on the machine it isn't taken.
        // On the final planned working set, offer a 1-tap `+1 set` button.
        let mut row_btns = if active.new_exercise { vec![button("🔄 Swap", &["swap", r])?] } else { vec![] };
        if active.new_exercise && has_pending {
            row_btns.push(button("↪ Later", &["later", r])?);
        }
        if active.measure == Measure::Reps && active.set_number == active.working_sets && active.working_sets < 12 {
            row_btns.push(button("➕ +1 set", &["extra", r])?);
        }
        row_btns.push(button(if active.new_exercise { "⏭ Skip" } else { "⏭ Next exercise" }, &["next", r])?);
        buttons.push(row_btns);
        (lines, buttons)
    };
    if active.new_exercise
        && active.measure == Measure::Reps
        && let Ok(Some(tip)) = crate::domain::trends::cue(db, &row.exercise_id, now)
    {
        lines.push(tip);
    }
    if let Some(first) = deferred.first() {
        buttons.push(vec![button(format!("↩ {} free?", name(first)), &["free", reference(&first.id)])?]);
    }
    Ok(Card {
        text: lines.join("\n"),
        photo: active.illustration.map(|i| i.telegram_png),
        buttons,
        rest_until: None,
        kind: CardKind::Set,
        effect: None,
        workout_id: Some(workout_id.into()),
        exercise_id: Some(active.id.clone()),
    })
}

/// Starting weight for an exercise with no history: the same movement under another name first
/// (renamed/swapped template entries), else your latest similar exercise (same muscle and equipment).
/// (weight, reps, source exercise name).
fn guess_set(db: &Connection, row: &WorkoutExercise, reps: i64) -> Result<Option<(f64, i64, String)>> {
    let Some(item) = guide_id(row).and_then(|g| catalog().get(g)) else { return Ok(None) };
    let mut stmt = db.prepare_cached(
        "SELECT s.weight, e.config_json FROM set_log s JOIN workout_exercise e ON e.id = s.workout_exercise_id \
         WHERE s.set_type = 'WORKING' AND e.exercise_id != ?1 ORDER BY s.logged_at DESC LIMIT 300",
    )?;
    let recent: Vec<(f64, crate::db::Json<Value>)> =
        stmt.query_map([&row.exercise_id], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<rusqlite::Result<_>>()?;
    for same in [true, false] {
        for (weight, config) in &recent {
            let Some(other) = config.get("guide_id").and_then(Value::as_str).and_then(|g| catalog().get(g)) else {
                continue;
            };
            let hit = if same {
                other.slug == item.slug
            } else {
                other.primary_muscle == item.primary_muscle && other.equipment == item.equipment
            };
            if hit {
                return Ok(Some((
                    *weight,
                    reps,
                    config.get("name").and_then(Value::as_str).unwrap_or_default().to_string(),
                )));
            }
        }
    }
    Ok(None)
}

/// "6.2 t" (kg) or "13.7k lb" (lb) from canonical kilograms.
fn tonnes(kg: f64, unit: crate::db::models::WeightUnit) -> String {
    match unit {
        crate::db::models::WeightUnit::Kg => format!("{:.1} t", kg / 1000.0),
        crate::db::models::WeightUnit::Lb => format!("{:.1}k lb", unit.to_display(kg) / 1000.0),
    }
}

/// One exercise's working sets for the details quote: "Bench 85 kg: 8 · 8 · 7" when the weight held,
/// else "Bench 8 × 85 · 7 × 82.5 kg"; "Dips 15 · 12 reps" for bodyweight; "Cycling 25 min" when timed,
/// "Rower 2 km" for distance. Added and assisted weights read "+10 kg" and "20 kg assist".
fn sets_line(name: &str, set_kind: SetKind, sets: &[Value]) -> String {
    let blocks: Vec<String> = sets
        .iter()
        .filter(|s| s["seconds"].is_i64() || s["meters"].is_f64())
        .map(|s| set_kind.set(0.0, 0, s["seconds"].as_i64(), s["meters"].as_f64()))
        .collect();
    if !blocks.is_empty() {
        return format!("{name} {}", blocks.join(" · "));
    }
    let pairs: Vec<(f64, i64)> =
        sets.iter().map(|s| (s["weight"].as_f64().unwrap_or(0.0), s["reps"].as_i64().unwrap_or(0))).collect();
    let reps =
        |pairs: &[(f64, i64)]| pairs.iter().map(|(_, r)| set_kind.reps(&r.to_string())).collect::<Vec<_>>().join(" · ");
    match pairs.first() {
        Some((w, _)) if pairs.iter().all(|(x, _)| x == w) && *w == 0.0 => {
            format!("{name} {}{}", reps(&pairs), if set_kind.per_side { "" } else { " reps" })
        }
        Some((w, _)) if pairs.iter().all(|(x, _)| x == w) => {
            format!("{name} {}: {}", set_kind.weight(*w), reps(&pairs))
        }
        _ => format!(
            "{name} {} {}",
            pairs
                .iter()
                .map(|(w, r)| format!("{} × {}", set_kind.reps(&r.to_string()), set_kind.number(*w)))
                .collect::<Vec<_>>()
                .join(" · "),
            set_kind.unit()
        ),
    }
}

/// "Legs Thu 18:00": the next planned session.
fn next_session(db: &Connection, now: Ts, tz: &jiff::tz::TimeZone) -> Result<Option<String>> {
    let next = PlannedSession::first(
        db,
        "WHERE status IN ('TENTATIVE', 'COMMITTED') AND planned_start_at > ?1 ORDER BY planned_start_at",
        [now],
    )?;
    Ok(next.map(|s| {
        let name = s.plan("template").and_then(|t| t.get("name")).and_then(Value::as_str).map(String::from);
        format!(
            "{} {}",
            name.or(s.workout_template_id.clone()).unwrap_or_else(|| "Workout".into()),
            s.planned_start_at.local(tz).strftime("%a %H:%M")
        )
    }))
}

/// The wrap-up card: totals, pace and volume against the last session of the same workout, every
/// lift that beat earlier sessions (🏆 for records, with confetti), next targets, where the week
/// stands, every set in a collapsed quote, then the crowd question.
fn summary_card(db: &Connection, report: &Value, now: Ts) -> Result<Card> {
    let workout_id = report["workout_id"].as_str().unwrap_or_default();
    let h = highlights::workout(db, workout_id)?;
    let profile = crate::domain::profile::get_profile(db)?;
    let tz = profile.tz();
    let volume = if h.volume > 0.0 { format!(" · {}", tonnes(h.volume, profile.weight_unit)) } else { String::new() };
    let sets = match h.sets {
        // Only timed work (a bike session): its minutes are the next lines, not "0 sets".
        0 if !h.timed.is_empty() => String::new(),
        1 => " · 1 set".to_string(),
        n => format!(" · {n} sets"),
    };
    let mut lines = vec![format!("🏁 **{} done** · {} min{sets}{volume}", h.name, h.minutes)];
    if let Some((minutes, volume)) = h.last {
        let mut versus = Vec::new();
        if minutes.abs_diff(h.minutes) >= 3 {
            versus.push(if h.minutes < minutes {
                format!("⚡ {} min faster", minutes - h.minutes)
            } else {
                format!("{} min slower", h.minutes - minutes)
            });
        }
        let change = if volume > 0.0 { ((h.volume / volume - 1.0) * 100.0).round() as i64 } else { 0 };
        if change != 0 {
            versus.push(if change > 0 { format!("📈 +{change}% volume") } else { format!("📉 {change}% volume") });
        }
        if !versus.is_empty() {
            lines.push(format!("{} vs last {}", versus.join(" · "), h.name));
        }
    }
    for (name, seconds) in &h.timed {
        lines.push(format!("⏱ **{name}** {}", format_time(*seconds)));
    }
    for (name, meters) in &h.distances {
        lines.push(format!("📏 **{name}** {}", format_distance(*meters)));
    }
    for lift in &h.lifts {
        let set = lift.kind.set(lift.weight, lift.reps, None, None);
        let (heaviest, heavier) =
            if lift.kind.load == Load::Assisted { ("least help ever", "less help") } else { ("heaviest ever", "was") };
        lines.push(match lift.change {
            Change::WeightRecord(was) => {
                format!("🏆 **{} {set}** · {heaviest} (was {})", lift.name, lift.kind.number(was))
            }
            Change::RepRecord(was) if lift.weight == 0.0 => {
                format!("🏆 **{} {set}** · most ever (was {was})", lift.name)
            }
            Change::RepRecord(was) => {
                format!("🏆 **{} {set}** · most reps at {} (was {was})", lift.name, lift.kind.weight(lift.weight))
            }
            Change::Heavier(was) if lift.kind.load == Load::Assisted => {
                format!("↑ {} {set} ({heavier}, was {})", lift.name, lift.kind.number(was))
            }
            Change::Heavier(was) => format!("↑ {} {set} ({heavier} {})", lift.name, lift.kind.number(was)),
            Change::MoreReps(was) => format!("↑ {} {set} (+{} reps)", lift.name, lift.reps - was),
        });
    }
    let exercises = report["exercises"].as_array().cloned().unwrap_or_default();
    let progressions = report["progressions"].as_array().cloned().unwrap_or_default();
    // How each exercise's sets read, by its workout row.
    let kinds: Vec<SetKind> = exercises
        .iter()
        .map(|e| {
            Ok(WorkoutExercise::get(db, e["id"].as_str().unwrap_or_default())?
                .map(|r| kind(&r).in_unit(profile.weight_unit))
                .unwrap_or_default())
        })
        .collect::<Result<_>>()?;
    let targets: Vec<String> = exercises
        .iter()
        .zip(&progressions)
        .zip(&kinds)
        .filter(|((_, p), _)| p["progressed"].as_bool() == Some(true))
        .map(|((e, p), k)| {
            format!("{} {}", e["name"].as_str().unwrap_or_default(), k.weight(p["next_weight"].as_f64().unwrap_or(0.0)))
        })
        .collect();
    if !targets.is_empty() {
        lines.push(format!("🎯 Next time: {}", targets.join(", ")));
    }
    // The week the workout started in: one that runs past Sunday midnight still counts for that week.
    let week = highlights::finished_in(db, crate::domain::calendar::week_of(h.started_at, &tz), &tz)?.len() as i64;
    let target = profile.weekly_target_sessions;
    let mut standing = if target > 0 && week >= target {
        format!("🗓 Week done: **{week}/{target}** ✅")
    } else {
        format!("🗓 This week **{week}/{target}**")
    };
    if let Some(next) = next_session(db, now, &tz)? {
        standing += &format!(" · next: {next}");
    }
    lines.push(standing);
    for (e, set_kind) in exercises.iter().zip(kinds) {
        let name = e["name"].as_str().unwrap_or_default();
        let sets = e["sets"].as_array().cloned().unwrap_or_default();
        if e["status"] == "SKIPPED" && sets.is_empty() {
            lines.push(format!(">> ~~{name}~~ skipped"));
        } else if !sets.is_empty() {
            lines.push(format!(">> {}", sets_line(name, set_kind, &sets)));
        }
    }
    let buttons = if crate::domain::crowd::should_ask_feedback(db)? {
        lines.push("How busy was the gym?".into());
        vec![crowd_buttons(workout_id)?]
    } else {
        vec![]
    };
    let effect = h.lifts.iter().any(|l| l.record()).then(|| crate::telegram::EFFECT_CONFETTI.to_string());
    Ok(Card {
        effect,
        kind: CardKind::Finish,
        workout_id: Some(workout_id.to_string()),
        ..card(lines.join("\n"), buttons)
    })
}

/// The ack a crowd answer leaves under the finish card.
/// The button data that starts a planned session (`begin`), as the reminder's Start button carries it.
pub fn begin_data(session_id: &str) -> String {
    format!("gc:begin:{}", reference(session_id))
}

/// "How busy was the gym?" after a workout: one button per rating (the finish card and the Mini App).
pub fn crowd_buttons(workout_id: &str) -> Result<Vec<Button>> {
    let r = reference(workout_id);
    LABELS.iter().map(|(value, label)| button(*label, &["crowd", value, r])).collect()
}

fn crowd_ack(rating: &str) -> String {
    let label = LABELS.iter().find(|(value, _)| value.eq_ignore_ascii_case(rating)).map_or(rating, |(_, label)| label);
    format!("Saved: {label}. Thanks.")
}

/// A finished workout's finish card, re-rendered from its sets as they are now, as an edit of the
/// message it went out as (empty while it runs, or when no finish card was recorded for it). The
/// stored chat text follows, so the agent's view of the chat never shows the old sets.
/// Called after anything changes a finished workout's sets: `set_edit`, a set added later, relabel.
pub fn finish_card_edits(db: &Connection, workout_id: &str, now: Ts) -> Result<Vec<Edit>> {
    let workout = workout::load_workout(db, workout_id, None)?;
    if workout.status != WorkoutStatus::PlanUpdated {
        return Ok(vec![]);
    }
    let Some(mut sent) = ChatMessage::first(
        db,
        "WHERE meta_json ->> 'card' = 'finish' AND meta_json ->> 'workout_id' = ?1
         AND telegram_message_id IS NOT NULL AND meta_json ->> 'removed' IS NULL ORDER BY id DESC",
        [workout_id],
    )?
    else {
        return Ok(vec![]);
    };
    // As of the finish, so "next:" and the week count read as they did then.
    let mut card = summary_card(db, &audit::report(db, workout_id)?, workout.completed_at.unwrap_or(now))?;
    card.effect = None;
    if let Some(rating) = &workout.crowd_feedback {
        // Answered already: the card looks the way the answer left it.
        card.text = format!("{}\n{}", card.text, crowd_ack(rating));
        card.buttons = vec![];
    }
    sent.text = card.text.clone();
    sent.update(db)?;
    Ok(vec![Edit { message_id: sent.telegram_message_id.expect("checked in the query"), card }])
}

/// For an owner's Telegram reply: what the coach card they replied to is about, e.g. "the **Dips**
/// card of workout 3f2a… (Push, Mon 16 Nov); its sets now: 1. 8 × 8 kg (set_id …)". None when the
/// message isn't a recorded card linked to a workout.
pub fn card_context(db: &Connection, telegram_message_id: i64) -> Result<Option<String>> {
    let Some(sent) = ChatMessage::first(
        db,
        "WHERE telegram_message_id = ?1 AND role != 'owner' ORDER BY id DESC",
        [telegram_message_id],
    )?
    else {
        return Ok(None);
    };
    let meta = &sent.meta_json.0;
    let Some(workout) = meta["workout_id"].as_str().map(|id| WorkoutSession::get(db, id)).transpose()?.flatten() else {
        return Ok(None);
    };
    let profile = get_profile(db)?;
    let tz = profile.tz();
    let when = workout.started_at.map(|t| format!(", {}", t.local(&tz).strftime("%a %-d %b"))).unwrap_or_default();
    let about =
        format!("workout {} ({}{when})", workout.id, workout.template_snapshot["name"].as_str().unwrap_or("Workout"));
    let exercise = meta["exercise_id"].as_str().map(|id| WorkoutExercise::get(db, id)).transpose()?.flatten();
    let Some(exercise) = exercise else {
        let card = if meta["card"] == "finish" { "finish card" } else { "card" };
        return Ok(Some(format!("the {card} of {about}")));
    };
    let shown = kind(&exercise).in_unit(profile.weight_unit);
    let sets: Vec<String> = logs(db, &exercise.id, None)?
        .iter()
        .map(|s| {
            let set = shown.set(s.weight, s.reps, s.seconds, s.meters);
            let warmup = if s.set_type == SetType::Warmup { "warm-up " } else { "" };
            format!("{}. {warmup}{set} (set_id {})", s.set_number, s.id)
        })
        .collect();
    let sets = if sets.is_empty() { "none logged".to_string() } else { sets.join(", ") };
    Ok(Some(format!("the **{}** card of {about}; its sets now: {sets}", name(&exercise))))
}

/// Next card, or finish + summary once every exercise is resolved.
fn after_change(db: &Connection, workout_id: &str, now: Ts, request_id: &str) -> Result<Vec<Card>> {
    let workout = workout::load_workout(db, workout_id, None)?;
    if workout.status == WorkoutStatus::WorkoutComplete {
        let finished = audit::finish(db, workout_id, now, &format!("{request_id}:finish"))?;
        return Ok(vec![summary_card(db, &finished["data"], now)?]);
    }
    Ok(vec![exercise_card(db, workout_id, now)?])
}

/// The chat after sets changed outside the coach's flow (`workout::settle` ran): the current card again,
/// the next exercise's card when the coach moved on, or the finish card when that was the last.
/// Nothing once the workout is finished.
pub fn after_fix(db: &Connection, workout_id: &str, now: Ts, request_id: &str) -> Result<Option<CoachView>> {
    if workout::load_workout(db, workout_id, None)?.status == WorkoutStatus::PlanUpdated {
        return Ok(None);
    }
    Ok(Some(acked("✏️ Sets fixed", after_change(db, workout_id, now, request_id)?)))
}

/// Typed text during a workout ("10x40", "25 min", "2 km"). `handled: false` when it isn't a set; the agent gets it.
pub fn handle_text(db: &Connection, text: &str, now: Ts, request_id: &str) -> Result<CoachView> {
    let unit = get_profile(db)?.weight_unit;
    Ok(log_text(db, text, None, unit, now, request_id)?.0)
}

/// `handle_text` for the agent's `workout log`. `warmup`: `Some` is the agent's word for it (the owner
/// said so: 2026-11-18 "warm-up done with 45 kg" became working set 1); `None` (typed by the owner)
/// reads a set easier than the working target, typed while the warm-up is pending, as the warm-up
/// (2026-11-25: "12x80kg" under an 8 × 55 kg warm-up card became working set 1 of 110 kg).
/// Also returns the logged set as `log_set` reports it (its exercise, type and number) and whether it
/// skipped a pending warm-up, so the agent's reply names where the set really went.
pub fn log_text(
    db: &Connection,
    text: &str,
    warmup: Option<bool>,
    default_unit: crate::db::models::WeightUnit,
    now: Ts,
    request_id: &str,
) -> Result<(CoachView, Value)> {
    let Some(workout) =
        active_workout(db)?.filter(|w| matches!(w.status, WorkoutStatus::SetActive | WorkoutStatus::Resting))
    else {
        return Ok((CoachView::default(), Value::Null));
    };
    let active = exercises(db, &workout.id)?.into_iter().find(|e| e.status == ExerciseStatus::Active);
    let unit = get_profile(db)?.weight_unit;
    let set_kind = active.as_ref().map(|r| kind(r).in_unit(unit)).unwrap_or_default();
    let chunks = split_chunks(text);
    if chunks.is_empty() {
        return Ok((CoachView::default(), Value::Null));
    }
    let parse_one = |chunk: &str| -> Result<Option<SetInput>> {
        let block = match &active {
            Some(row) => {
                let measured = measure(row);
                let fresh = working_count(db, &row.id)? == 0;
                match parse_block(chunk, measured) {
                    Some(v) if (measured != Measure::Reps || timed(guide_id(row))) && fresh => Some(v),
                    Some(v) if v.measure() == measured => Some(v),
                    _ if measured != Measure::Reps => return Ok(None),
                    _ => None,
                }
            }
            None => None,
        };
        if let Some(v) = block {
            return Ok(Some(v));
        }
        let reps_alone = active.as_ref().is_some_and(workout::reps_alone);
        let expected = active.as_ref().map(|row| workout::next_working_set(db, row)).transpose()?.flatten();
        match parse_set(chunk, expected.map(|(weight, _)| weight), reps_alone, default_unit) {
            Ok(v) => Ok(Some(v)),
            Err(Error::Domain { .. }) => Ok(None),
            Err(other) => Err(other),
        }
    };
    let mut parsed = Vec::with_capacity(chunks.len());
    for chunk in &chunks {
        let Some(v) = parse_one(chunk)? else {
            return Ok((CoachView::default(), Value::Null));
        };
        parsed.push(v);
    }
    let mut acks = Vec::with_capacity(parsed.len());
    let mut logged_sets = Vec::with_capacity(parsed.len());
    let mut any_warmup_skipped = false;
    for (idx, mut value) in parsed.into_iter().enumerate() {
        // Explicit warmup from agent param (`warmup: Some(true)`) or parser (`w 10x45`); otherwise
        // infer warmup when a lighter-than-target set arrives while the warm-up is still pending.
        let is_warmup = match (warmup, value.set_type == SetType::Warmup, &active) {
            (Some(said), _, _) => said,
            (None, true, _) => true,
            (None, false, Some(row)) => {
                let shown = |kg: f64| set_kind.signed(unit.to_display(kg));
                value.weight > 0.0
                    && shown(value.weight) < shown(row.target_weight)
                    && workout::warmup_pending(db, row)?
            }
            (None, false, None) => false,
        };
        if is_warmup {
            value.set_type = SetType::Warmup;
        }
        let req = if chunks.len() == 1 { request_id.to_string() } else { format!("{request_id}:s{idx}") };
        let result = log_set(db, &workout.id, &value, now, &req)?;
        let skipped = result["data"]["warmup_skipped"] == true;
        any_warmup_skipped |= skipped;
        let what = if value.set_type == SetType::Warmup { "Warm-up " } else { "" };
        acks.push(format!("{what}{}", set_kind.set(value.weight, value.reps, value.seconds, value.meters)));
        logged_sets.push(result["data"]["logged_set"].clone());
        // Stop logging further chunks if the workout finished early.
        if workout::load_workout(db, &workout.id, None)?.status == WorkoutStatus::WorkoutComplete {
            break;
        }
    }
    let mut ack = format!("✅ {}", acks.join(" · "));
    if any_warmup_skipped {
        ack.push_str(" · warm-up skipped");
    }
    let logged = if logged_sets.len() == 1 {
        json!({"logged": logged_sets.pop().unwrap_or(Value::Null), "warmup_skipped": any_warmup_skipped})
    } else {
        json!({"logged": logged_sets, "warmup_skipped": any_warmup_skipped})
    };
    Ok((CoachView { react: Some("👍".into()), ..acked(ack, after_change(db, &workout.id, now, request_id)?) }, logged))
}

fn invalid(message: &str) -> Error {
    Error::domain("INVALID_INPUT", message.to_string())
}

/// A `gc:<action>:<ref>` button tap (the `gc:` prefix is optional).
pub fn handle_tap(db: &Connection, payload: &str, now: Ts, request_id: &str) -> Result<CoachView> {
    let payload = payload.strip_prefix("gc:").unwrap_or(payload);
    let mut parts = payload.split(':');
    let action = parts.next().unwrap_or_default();
    let args: Vec<&str> = parts.collect();
    if action == "crowd" {
        let [rating, r] = args[..] else { return Err(invalid("crowd needs rating and workout ref")) };
        let Some(workout) = WorkoutSession::first(db, "WHERE substr(id, 1, length(?1)) = ?1", [r])? else {
            return Ok(acked("⌛ Old button.", vec![]));
        };
        record_feedback(db, &workout.id, rating, now, request_id)?;
        return Ok(acked(crowd_ack(rating), vec![]));
    }
    if action == "begin" {
        return begin(db, args.first().copied().unwrap_or_default(), now, request_id);
    }
    let Some(workout) = active_workout(db)? else { return Ok(acked("⌛ No workout running.", vec![])) };
    if action == "end" {
        if let Some(r) = args.first().copied().filter(|r| !r.is_empty())
            && !workout.id.starts_with(r)
        {
            return Ok(acked("⌛ Old button.", vec![]));
        }
        return end_workout(db, &workout, now, request_id);
    }
    let r = args.first().copied().unwrap_or_default();
    let row = if r.is_empty() { None } else { exercises(db, &workout.id)?.into_iter().find(|e| e.id.starts_with(r)) };
    let allowed: &[ExerciseStatus] = match action {
        "free" => &[ExerciseStatus::Deferred],
        "now" => &[ExerciseStatus::Pending, ExerciseStatus::Deferred],
        "drop" | "swap" | "sub" | "wait" => &[ExerciseStatus::Active, ExerciseStatus::Deferred],
        _ => &[ExerciseStatus::Active],
    };
    let Some(row) = row.filter(|row| allowed.contains(&row.status)) else {
        return Ok(acked("⌛ Old button.", vec![exercise_card(db, &workout.id, now)?]));
    };
    let id = workout.id.as_str();
    let arg = |i: usize| args.get(i).copied().ok_or_else(|| invalid("Button is missing an argument"));
    let next = |ack: Option<String>| -> Result<CoachView> {
        Ok(CoachView { ack, cards: after_change(db, id, now, request_id)?, ..handled() })
    };
    let set_kind = kind(&row).in_unit(get_profile(db)?.weight_unit);
    match action {
        "log" => {
            let weight: f64 = arg(1)?.parse().map_err(|_| invalid("Bad weight"))?;
            let reps: i64 = arg(2)?.parse().map_err(|_| invalid("Bad reps"))?;
            log_set(db, id, &SetInput::reps(weight, reps, SetType::Working), now, request_id)?;
            next(Some(format!("✅ {}", set_kind.set(weight, reps, None, None))))
        }
        "time" => {
            let seconds: i64 = arg(1)?.parse().map_err(|_| invalid("Bad seconds"))?;
            log_set(db, id, &SetInput::timed(seconds), now, request_id)?;
            next(Some(format!("✅ {}", set_kind.set(0.0, 0, Some(seconds), None))))
        }
        "dist" => {
            let meters: f64 = arg(1)?.parse().map_err(|_| invalid("Bad distance"))?;
            log_set(db, id, &SetInput::distance(meters), now, request_id)?;
            next(Some(format!("✅ {}", format_distance(meters))))
        }
        "warm" => {
            let target = workout::state(db, id, now)?
                .active_exercise
                .ok_or_else(|| Error::domain("NO_ACTIVE_EXERCISE", "No active exercise"))?;
            log_set(db, id, &SetInput::reps(target.target_weight, target.rep_max, SetType::Warmup), now, request_id)?;
            next(Some("✅ Warm-up".into()))
        }
        "nowarm" => {
            skip_warmup(db, id, now, request_id)?;
            next(Some("Warm-up skipped".into()))
        }
        "skip" => {
            skip_rest(db, id, now, request_id)?;
            Ok(deleted(after_change(db, id, now, request_id)?))
        }
        "cut" => {
            let seconds: i64 = arg(1)?.parse().map_err(|_| invalid("Bad seconds"))?;
            cut_rest(db, id, seconds, now, request_id)?;
            if pending_rest(db, id)?.is_none() {
                return Ok(deleted(after_change(db, id, now, request_id)?));
            }
            // Same countdown message, new time: no new notification on the phone.
            Ok(CoachView { refresh: true, cards: vec![exercise_card(db, id, now)?], ..handled() })
        }
        "swap" | "sub"
            if row.status == ExerciseStatus::Active && !logs(db, &row.id, Some(SetType::Working))?.is_empty() =>
        {
            // A set done means the owner is on that machine: finish it there. (A machine taken mid-way is
            // deferred first, and its remaining sets can then be swapped.) Naming an exercise in chat still works.
            Ok(acked(
                format!("Already started {}: finish it or tap Next.", name(&row)),
                vec![exercise_card(db, id, now)?],
            ))
        }
        "swap" => {
            // The card's own buttons become wait/later; options are sent below it. No extra menu message.
            let mut menu = vec![button(format!("↩ Keep {}", name(&row)), &["wait", r])?];
            if row.status == ExerciseStatus::Active
                && exercises(db, id)?.iter().any(|e| e.status == ExerciseStatus::Pending)
            {
                menu.push(button("↪ Do it later", &["later", r])?);
            }
            Ok(CoachView { keep: true, live_buttons: Some(vec![menu]), cards: swap_cards(db, id, &row)?, ..handled() })
        }
        "sub" => {
            let sub_id = arg(1)?;
            let result = adaptation::substitute(db, id, &row.id, sub_id, now, request_id)?;
            let replacement_id = result["data"]["replacement_exercise_id"].as_str().unwrap_or_default();
            if let (Some(replacement), Some(template_id)) =
                (WorkoutExercise::get(db, replacement_id)?, &workout.template_id)
            {
                let same_muscle = matches!(
                    (workout::muscle(&replacement), workout::muscle(&row)),
                    (Some(a), Some(b)) if a == b
                );
                let planned_alt = workout::field::<Vec<String>>(&row, "substitutes").iter().any(|s| s == sub_id);
                if same_muscle || planned_alt {
                    remember_swap(db, template_id, &row.exercise_id, &spec_of(&replacement)?)?;
                }
            }
            Ok(deleted(after_change(db, id, now, request_id)?))
        }
        "wait" => Ok(CoachView { restore: true, ..handled() }),
        "later" => {
            adaptation::machine_busy(db, id, Some(&row.id), now, request_id)?;
            Ok(deleted(after_change(db, id, now, request_id)?))
        }
        "next" => {
            adaptation::next_exercise(db, id, &row.id, now, request_id)?;
            next(Some("⏭ Moved on.".into()))
        }
        "now" => {
            // Out of order: the current exercise keeps its sets (or goes back in the queue if not started).
            adaptation::switch_to(db, id, &row.exercise_id, false, now, request_id)?;
            next(Some(format!("↪ Now {}.", name(&row))))
        }
        "free" => {
            adaptation::machine_free(db, id, &row.id, now, request_id)?;
            next(Some(format!("↩ Back to {}.", name(&row))))
        }
        "extra" => {
            let total = workout::add_working_set(db, id, &row.id, now, request_id)?;
            Ok(CoachView {
                refresh: true,
                ack: Some(format!("➕ {total} working sets")),
                cards: vec![exercise_card(db, id, now)?],
                ..handled()
            })
        }
        "drop" => {
            adaptation::skip_exercise(db, id, &row.id, "owner_skipped", now, request_id)?;
            next(Some(format!("Skipped {}.", name(&row))))
        }
        other => crate::bail!("UNKNOWN_ACTION", "Unknown coach action: {other}"),
    }
}

/// Chat fallback (when no Mini App URL is configured): one photo card per same-muscle alternative,
/// each with a single 'Use' button. The Mini App offers the full tiered picker (`app_swap`).
fn swap_cards(db: &Connection, workout_id: &str, row: &WorkoutExercise) -> Result<Vec<Card>> {
    let r = reference(&row.id);
    let options = adaptation::alternatives(db, workout_id, Some(&row.id), 3)?;
    if options.is_empty() {
        return Ok(vec![Card {
            kind: CardKind::Option,
            ..card("No alternatives for this muscle in the catalog.".into(), vec![])
        }]);
    }
    options
        .into_iter()
        .map(|o| {
            let label =
                if o.source == "workout" { format!("↩ Back to {}", o.name) } else { format!("Use {}", o.name) };
            Ok(Card {
                text: format!(
                    "**{}**{}",
                    o.name,
                    o.illustration.as_ref().map(|i| format!(" · {}", i.equipment)).unwrap_or_default()
                ),
                photo: o.illustration.map(|i| i.telegram_png),
                buttons: vec![vec![button(label, &["sub", r, &o.substitute_id])?]],
                kind: CardKind::Option,
                ..Card::default()
            })
        })
        .collect()
}

/// End early: skip what's left, finish, summary card.
pub fn end_workout(db: &Connection, workout: &WorkoutSession, now: Ts, request_id: &str) -> Result<CoachView> {
    for row in exercises(db, &workout.id)? {
        if unresolved(row.status) {
            adaptation::skip_exercise(
                db,
                &workout.id,
                &row.id,
                "ended_early",
                now,
                &format!("{request_id}:skip:{}", row.id),
            )?;
        }
    }
    Ok(CoachView { cards: after_change(db, &workout.id, now, request_id)?, ..handled() })
}

/// Delete a workout with nothing logged (the running one, or `workout_id`) and reopen its session. The
/// live card is retired only when it belongs to that workout. A retry returns the first result.
pub fn discard_workout(db: &Connection, workout_id: Option<&str>, now: Ts, request_id: &str) -> Result<CoachView> {
    let running = active_workout(db)?.map(|w| w.id);
    let result = mutate(db, "workout.discarded", request_id, json!({"workout_id": workout_id}), now, || {
        let Some(id) = workout_id.map(String::from).or_else(|| running.clone()) else {
            crate::bail!("NO_WORKOUT", "No workout running; pass workout_id to discard a finished one");
        };
        let name = workout::load_workout(db, &id, None)?.template_snapshot["name"].clone();
        let session = workout::discard(db, &id, now)?;
        Ok(json!({"workout_id": id, "name": name, "session": session.map(|s| json!({"id": s.id, "status": s.status}))}))
    })?;
    let data = &result["data"];
    let ack = format!("🗑 {} discarded", data["name"].as_str().unwrap_or("Workout"));
    let keep = running.as_deref() != data["workout_id"].as_str();
    Ok(CoachView { ack: Some(ack), keep, ..handled() })
}

/// The live countdown reached rest_until: close the rest and show the next set card.
pub fn handle_rest_over(db: &Connection, now: Ts) -> Result<CoachView> {
    let Some(workout) = active_workout(db)? else { return Ok(handled()) };
    let Some(job) = pending_rest(db, &workout.id)? else {
        // Rest already closed (skip, typed set, or the fallback ping): still replace the countdown.
        return Ok(deleted(after_change(db, &workout.id, now, "rest-over")?));
    };
    if job.due_at > now {
        return Ok(handled());
    }
    let request_id = format!("rest-due:{}", job.id);
    rest_complete(db, &job.id, now, &request_id)?;
    Ok(deleted(after_change(db, &workout.id, now, &request_id)?))
}

/// The `workout` tool's verbs that act on the running workout (documented on `WorkoutAction`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    Card,
    Swap,
    Later,
    Next,
    End,
    Switch,
    Rest,
}

/// Owner says a logged exercise was really `exercise`. `workout_id` picks any past workout; default
/// is the running workout, else the latest. A running workout gets its next card.
pub fn relabel(
    db: &Connection,
    workout_id: Option<&str>,
    exercise: &str,
    which: Option<&str>,
    now: Ts,
    request_id: &str,
) -> Result<CoachView> {
    let workout = match workout_id {
        Some(id) => WorkoutSession::get(db, id)?,
        None => match active_workout(db)? {
            Some(w) => Some(w),
            None => WorkoutSession::first(db, "ORDER BY started_at DESC", [])?,
        },
    };
    let Some(workout) = workout else { crate::bail!("NO_WORKOUT", "No workout to correct") };
    let result = adaptation::relabel(db, &workout.id, exercise, which, now, request_id)?;
    let label = result["data"]["name"]
        .as_str()
        .or_else(|| result["data"]["active_exercise"]["name"].as_str())
        .unwrap_or(exercise);
    if result["data"]["unchanged"] == true {
        let msg = if workout.status == WorkoutStatus::PlanUpdated {
            format!("Already logged as {label}.")
        } else {
            format!("Already doing {label}.")
        };
        return Ok(CoachView { keep: true, ..acked(msg, vec![]) });
    }
    let ack = format!("✏️ Saved as {label}.");
    if workout.status != WorkoutStatus::PlanUpdated {
        return Ok(acked(ack, after_change(db, &workout.id, now, request_id)?));
    }
    Ok(CoachView { edits: finish_card_edits(db, &workout.id, now)?, ..acked(ack, vec![]) })
}

/// Run a `workout` tool verb. The tool has already checked that Switch has `exercise` and Rest has
/// `seconds`; `remember` makes Rest's seconds the owner's default too.
#[allow(clippy::too_many_arguments)]
pub fn handle_action(
    db: &Connection,
    action: Action,
    exercise: Option<&str>,
    _which: Option<&str>,
    seconds: Option<i64>,
    remember: bool,
    now: Ts,
    request_id: &str,
) -> Result<CoachView> {
    let seconds = seconds.unwrap_or_default();
    if action == Action::Rest && remember {
        update_profile(db, &Map::from_iter([("rest_seconds".to_string(), json!(seconds))]))?;
    }
    let Some(workout) = active_workout(db)? else {
        if action == Action::Rest && remember {
            return Ok(acked(format!("Rest is {seconds}s from now on."), vec![]));
        }
        // Ending what just finished is done, not an error: the last set already ended it and sent the
        // finish card (prod 2026-11-19: a failed end read as "nothing wrapped up" and the reply asked
        // the crowd question a second time).
        if action == Action::End && WorkoutSession::first(db, "WHERE completed_at > ?1", [now.mins(-60)])?.is_some() {
            return Ok(acked("Already finished: its finish card is the wrap-up, crowd question included.", vec![]));
        }
        crate::bail!("NO_ACTIVE_WORKOUT", "No workout running; start one first");
    };
    let tap = match action {
        Action::Card => return Ok(CoachView { cards: after_change(db, &workout.id, now, request_id)?, ..handled() }),
        Action::End => return end_workout(db, &workout, now, request_id),
        Action::Rest => {
            set_rest(db, &workout.id, seconds, now, request_id)?;
            // The live card stays; the next rest uses the new time.
            return Ok(CoachView { keep: true, ..handled() });
        }
        Action::Switch => {
            adaptation::switch_to(db, &workout.id, exercise.unwrap_or_default(), true, now, request_id)?;
            return Ok(deleted(after_change(db, &workout.id, now, request_id)?));
        }
        Action::Swap => "swap",
        Action::Later => "later",
        Action::Next => "next",
    };
    let rows = exercises(db, &workout.id)?;
    let Some(row) = rows
        .iter()
        .find(|e| e.status == ExerciseStatus::Active)
        .or_else(|| rows.iter().find(|e| e.status == ExerciseStatus::Deferred))
    else {
        crate::bail!("NO_ACTIVE_EXERCISE", "Nothing left to act on; end the workout");
    };
    handle_tap(db, &format!("{tap}:{}", reference(&row.id)), now, request_id)
}

/// 'Start workout' on the session reminder: start that planned session's workout and send its first card.
fn begin(db: &Connection, r: &str, now: Ts, request_id: &str) -> Result<CoachView> {
    if let Some(running) = active_workout(db)? {
        return Ok(acked("Already running.", vec![exercise_card(db, &running.id, now)?]));
    }
    let planned = match PlannedSession::first(db, "WHERE substr(id, 1, length(?1)) = ?1", [r])? {
        Some(p) if workout::startable(db, &p, now)? => Some(p),
        _ => None,
    };
    let Some((planned, template_id)) = planned.and_then(|p| p.workout_template_id.clone().map(|t| (p, t))) else {
        return Ok(acked("⌛ This session can't be started anymore.", vec![]));
    };
    let started = start(db, Some(&template_id), Some(&planned.id), true, now, request_id)?;
    let workout_id = started["data"]["workout_id"].as_str().unwrap_or_default();
    Ok(acked("▶️ Started.", vec![exercise_card(db, workout_id, now)?]))
}

/// Session preview as a standalone coach message (the live card stays).
pub fn preview(db: &Connection, now: Ts, planned_session_id: Option<&str>, data_dir: &Path) -> Result<CoachView> {
    let card = crate::domain::preview::session_preview(db, now, planned_session_id, data_dir)?;
    Ok(CoachView { standalone: true, cards: vec![card], ..handled() })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::models::{AgentEvent, ExerciseProgression, JobStatus, NotificationJob, SessionStatus};
    use crate::db::test::db;
    use crate::domain::templates::{Template, import_template};
    use crate::domain::workout::tests::{at, spec};

    fn plan(db: &Connection, id: &str, name: &str, items: Vec<Value>) {
        import_template(
            db,
            &Template {
                id: id.into(),
                name: name.into(),
                exercises: items.into_iter().map(spec).collect(),
                alternatives: vec![],
                set_duration_seconds: 40,
                transition_seconds: 60,
                source: "user".into(),
            },
        )
        .unwrap();
        start(db, Some(id), None, false, at(0), &format!("start-{id}")).unwrap();
    }
    fn push(db: &Connection) {
        plan(
            db,
            "push",
            "Push",
            vec![
                json!({"id": "incline", "name": "Machine incline press", "role": "press", "guide_id": "incline-bench-press", "working_sets": 2, "target_weight": 0, "rest_seconds": 90}),
                json!({"id": "shoulder", "name": "Shoulder press", "role": "press", "guide_id": "machine-shoulder-press", "working_sets": 2, "target_weight": 25}),
                json!({"id": "fly", "name": "Cable fly", "role": "fly", "guide_id": "cable-fly", "working_sets": 2, "target_weight": 40}),
            ],
        );
    }
    fn buttons(card: &Card) -> Vec<(String, String)> {
        card.buttons.iter().flatten().map(|b| (b.text.clone(), b.data.trim_start_matches("gc:").to_string())).collect()
    }
    fn data(card: &Card, text: &str) -> String {
        buttons(card)
            .into_iter()
            .find(|(t, _)| t == text)
            .unwrap_or_else(|| panic!("no button {text}: {:?}", buttons(card)))
            .1
    }
    fn live(db: &Connection, now: Ts) -> Card {
        exercise_card(db, &active_workout(db).unwrap().unwrap().id, now).unwrap()
    }
    fn agent(db: &Connection, now: Ts, tool: &str, args: Value) -> Result<Value> {
        let mut cx = crate::tools::Ctx {
            db,
            now,
            request_id: format!("{tool}-{}", now.0.as_second()),
            data_dir: Path::new("/tmp"),
            recipient: None,
            effects: vec![],
        };
        crate::tools::call(&mut cx, tool, args)
    }

    #[test]
    fn full_workout_flow_warmup_progression_and_summary() {
        let db = db();
        plan(
            &db,
            "push",
            "Push",
            vec![
                json!({"id": "bench", "name": "Bench press", "role": "press", "primary": true, "working_sets": 2, "target_weight": 80, "warmup_weight": 40, "rest_seconds": 90}),
                json!({"id": "shoulder", "name": "Shoulder press", "role": "press", "working_sets": 1, "target_weight": 25}),
            ],
        );
        assert!(live(&db, at(0)).text.contains("Warm-up"));
        assert!(handle_text(&db, "10x40", at(5), "w1").unwrap().ack.unwrap().starts_with("✅ Warm-up"));
        let rest = handle_text(&db, "10x80", at(10), "s1").unwrap().cards.remove(0);
        assert_eq!((rest.kind, rest.rest_until), (CardKind::Rest, Some(at(100))));
        let longer = handle_tap(&db, &data(&rest, "+30s"), at(20), "more").unwrap();
        assert_eq!((longer.refresh, longer.cards[0].rest_until), (true, Some(at(130))));
        assert!(handle_rest_over(&db, at(131)).unwrap().delete);
        assert_eq!(NotificationJob::select(&db, "", []).unwrap()[0].status, JobStatus::Fired);
        let between = handle_text(&db, "10x80", at(140), "s2").unwrap().cards.remove(0);
        assert_eq!(between.text, "until next: **Shoulder press** · 25 kg");
        handle_tap(&db, &data(&between, "⏭ Skip"), at(150), "skip").unwrap();
        let summary = handle_text(&db, "10x25", at(600), "s3").unwrap().cards.remove(0);
        assert!(summary.text.starts_with("🏁 **Push done**") && summary.effect.is_none());
        assert_eq!(
            buttons(&summary).iter().map(|b| b.0.as_str()).collect::<Vec<_>>(),
            ["Empty", "A few", "Busy", "Packed"]
        );
        assert_eq!(ExerciseProgression::get(&db, "bench").unwrap().unwrap().next_weight, 82.5);
        assert!(
            handle_action(&db, Action::End, None, None, None, false, at(610), "end-dup")
                .unwrap()
                .ack
                .unwrap()
                .starts_with("Already finished")
        );

        // Second session beats previous weight & pace -> PR trophy, confetti, vs-last delta.
        start(&db, Some("push"), None, false, at(1000), "start-2").unwrap();
        assert!(handle_text(&db, "10x85", at(1010), "s4").unwrap().ack.unwrap().ends_with("· warm-up skipped"));
        handle_text(&db, "10x85", at(1100), "s5").unwrap();
        let second = handle_text(&db, "10x25", at(1240), "s6").unwrap().cards.remove(0);
        assert!(second.text.contains("vs last Push") && second.text.contains("🏆 **Bench press 10 × 85 kg**"));
        assert_eq!(second.effect.as_deref(), Some(crate::telegram::EFFECT_CONFETTI));
    }

    #[test]
    fn typed_set_logging_weight_time_distance_and_bodyweight() {
        let db = db();
        plan(
            &db,
            "mixed",
            "Mixed",
            vec![
                json!({"id": "incline", "name": "Incline press", "role": "press", "guide_id": "incline-bench-press", "working_sets": 1, "target_weight": 0}),
                json!({"id": "cycling", "name": "Cycling", "role": "conditioning", "guide_id": "cycling", "working_sets": 1, "target_weight": 0, "measure": "time", "minutes": 25}),
                json!({"id": "rower", "name": "Rower", "role": "conditioning", "working_sets": 1, "target_weight": 0, "measure": "distance", "meters": 2000}),
                json!({"id": "crunch", "name": "Crunch", "role": "core", "guide_id": "crunch", "working_sets": 1, "rep_min": 12, "rep_max": 15, "target_weight": 0}),
            ],
        );
        assert!(
            live(&db, at(0)).text.contains("**? kg**")
                && !handle_text(&db, "how long do I rest?", at(1), "chat").unwrap().handled
        );
        let r1 = handle_text(&db, "12x90kg", at(10), "m1").unwrap();
        assert_eq!(r1.ack.as_deref(), Some("✅ 12 × 90 kg"));
        let c2 = handle_tap(&db, &data(&r1.cards[0], "⏭ Skip"), at(15), "sk1").unwrap().cards.remove(0);
        assert!(c2.text.contains("⏱ 25 min") && !handle_text(&db, "10x40", at(20), "bad").unwrap().handled);
        let r2 = handle_text(&db, "27m", at(30), "m2").unwrap();
        assert_eq!(r2.ack.as_deref(), Some("✅ 27 min"));
        let c3 = handle_tap(&db, &data(&r2.cards[0], "⏭ Skip"), at(35), "sk2").unwrap().cards.remove(0);
        assert!(c3.text.contains("📏 2 km"));
        let r3 = handle_text(&db, "2.5 km", at(40), "m3").unwrap();
        assert_eq!(r3.ack.as_deref(), Some("✅ 2.5 km"));
        let c4 = handle_tap(&db, &data(&r3.cards[0], "⏭ Skip"), at(45), "sk3").unwrap().cards.remove(0);
        assert!(c4.text.contains("12–15 reps"));
        let done = handle_text(&db, "13 reps", at(50), "m4").unwrap();
        assert_eq!(done.ack.as_deref(), Some("✅ 13 reps"));
        assert!(
            done.cards[0].rest_until.is_none()
                && done.cards[0].text.contains("⏱ **Cycling** 27 min")
                && done.cards[0].text.contains("📏 **Rower** 2.5 km")
        );
        assert_eq!(ExerciseProgression::get(&db, "incline").unwrap().unwrap().next_weight, 90.0);
        assert!(ExerciseProgression::get(&db, "cycling").unwrap().is_none());
    }

    #[test]
    fn card_retirement_duplicate_tap_and_empty_workout_guard() {
        let db = db();
        push(&db);
        let first = live(&db, at(0));
        let r = &data(&first, "🔄 Swap")["swap:".len()..];
        assert_eq!(
            app_tap(&db, &format!("gc:log:{r}:90:12"), at(10), "app-1").unwrap().ack.as_deref(),
            Some("✅ 12 × 90 kg")
        );
        assert_eq!(AgentEvent::select(&db, "WHERE type = ?1", [APP_VIEW]).unwrap().len(), 1);
        assert_eq!(
            handle_tap(&db, &data(&first, "🔄 Swap"), at(11), "old-swap").unwrap().ack.as_deref(),
            Some("Already started Machine incline press: finish it or tap Next.")
        );
        handle_tap(&db, &format!("gc:next:{r}"), at(12), "next").unwrap();
        assert_eq!(
            handle_tap(&db, &data(&first, "⏭ Skip"), at(13), "old-skip").unwrap().ack.as_deref(),
            Some("⌛ Old button.")
        );
        assert_eq!(app_tap(&db, &format!("gc:log:{r}:90:12"), at(14), "stale").unwrap_err().code(), "COACH_STALE");
        handle_action(&db, Action::End, None, None, None, false, at(60), "end").unwrap();

        let mut ps = PlannedSession::new("2026-10-12".into(), Some("push".into()), false);
        ps.status = SessionStatus::Committed;
        (ps.planned_start_at, ps.planned_end_at, ps.prep_start_at, ps.leave_home_at) =
            (at(100), at(100).mins(60), at(100).mins(-30), at(100).mins(-15));
        ps.insert(&db).unwrap();
        let tap = format!("begin:{}", &ps.id[..8]);
        assert_eq!(handle_tap(&db, &tap, at(110), "b1").unwrap().ack.as_deref(), Some("▶️ Started."));
        assert_eq!(handle_tap(&db, &tap, at(111), "b2").unwrap().ack.as_deref(), Some("Already running."));
        assert_eq!(
            handle_action(&db, Action::End, None, None, None, false, at(120), "empty").unwrap_err().code(),
            "NOTHING_LOGGED"
        );
        let disc = discard_workout(&db, None, at(125), "disc").unwrap();
        assert_eq!(discard_workout(&db, None, at(126), "disc").unwrap().ack, disc.ack);
    }

    #[test]
    fn set_edit_mid_workout_and_post_workout_recomputation() {
        let db = db();
        plan(
            &db,
            "legs",
            "Legs",
            vec![
                json!({"id": "press", "name": "Leg press", "role": "press", "primary": true, "working_sets": 2, "target_weight": 85, "warmup_weight": 42.5}),
                json!({"id": "ext", "name": "Leg extension", "role": "accessory", "working_sets": 2, "target_weight": 75}),
                json!({"id": "curl", "name": "Leg curl", "role": "accessory", "working_sets": 2, "target_weight": 60}),
            ],
        );
        let id = active_workout(&db).unwrap().unwrap().id;
        assert_eq!(
            agent(&db, at(10), "workout", json!({"action": "log", "text": "8x45"})).unwrap()["warmup_skipped"],
            true
        );
        let fixed = agent(&db, at(20), "set_edit", json!({"which": "Leg press", "set": 1, "warmup": true})).unwrap();
        assert_eq!(fixed["data"]["coach_moved"], false);
        assert!(fixed["card"].as_str().unwrap().contains("set 1/2"));
        for (i, t) in ["8x90", "8x95", "10x75"].iter().enumerate() {
            handle_text(&db, t, at(100 + i as i64 * 100), &format!("s{i}")).unwrap();
        }
        agent(&db, at(350), "workout", json!({"action": "log", "text": "8x85", "which": "Leg curl"})).unwrap();
        let curl_set = logs(&db, &exercises(&db, &id).unwrap()[2].id, None).unwrap()[0].id.clone();
        let moved = agent(&db, at(360), "set_edit", json!({"set_id": curl_set, "exercise": "Leg extension"})).unwrap();
        assert_eq!(
            (moved["data"]["coach_moved"].as_bool(), workout::active_exercise(&db, &id).unwrap().exercise_id.as_str()),
            (Some(true), "curl")
        );
        assert_eq!(
            agent(&db, at(370), "set_edit", json!({"set_id": curl_set, "delete": true, "reps": 5})).unwrap_err().code(),
            "INVALID_ARGUMENT"
        );

        // Post-workout set_edit recomputes next_weight and rewrites the sent finish card in place.
        handle_text(&db, "10x65", at(400), "c1").unwrap();
        let summary = handle_text(&db, "8x60", at(450), "c2").unwrap().cards.remove(0);
        ChatMessage {
            id: None,
            at: at(450),
            role: crate::db::models::ChatRole::Bot,
            text: summary.text.clone(),
            telegram_message_id: Some(500),
            meta_json: crate::db::Json(summary.meta()),
        }
        .insert(&db)
        .unwrap();
        let second_curl = logs(&db, &exercises(&db, &id).unwrap()[2].id, None).unwrap()[1].id.clone();
        let mut cx = crate::tools::Ctx {
            db: &db,
            now: at(500),
            request_id: "post-fix".into(),
            data_dir: Path::new("/tmp"),
            recipient: None,
            effects: vec![],
        };
        crate::tools::call(&mut cx, "set_edit", json!({"set_id": second_curl, "weight": 65.0, "reps": 10})).unwrap();
        assert_eq!(ExerciseProgression::get(&db, "curl").unwrap().unwrap().next_weight, 70.0);
        let [crate::tools::Effect::Coach(CoachView { edits, .. })] = &cx.effects[..] else {
            panic!("{:?}", cx.effects)
        };
        let [Edit { message_id: 500, card }] = &edits[..] else { panic!("{edits:?}") };
        assert!(card.text.contains("Leg curl 65 kg: 10 · 10"), "{}", card.text);
        assert_eq!(ChatMessage::first(&db, "WHERE telegram_message_id = 500", []).unwrap().unwrap().text, card.text);
    }

    #[test]
    fn consecutive_bodyweight_step_down_and_weighted_guard() {
        let db = db();
        plan(
            &db,
            "pull",
            "Pull",
            vec![
                json!({"id": "back-extension", "name": "Back extension", "role": "back", "guide_id": "back-extension", "working_sets": 2, "target_weight": 40, "rep_min": 8, "rep_max": 12}),
                json!({"id": "row", "name": "Seated cable row", "role": "pull", "guide_id": "seated-cable-row", "working_sets": 2, "target_weight": 80, "rep_min": 8, "rep_max": 12}),
            ],
        );
        let run = |t: i64, inputs: [&str; 4]| {
            if t > 0 {
                start(&db, Some("pull"), None, false, at(t), &format!("s{t}")).unwrap();
            }
            for (i, s) in inputs.iter().enumerate() {
                handle_text(&db, s, at(t + 10 + i as i64 * 90), &format!("o{t}-{i}")).unwrap();
            }
        };
        run(0, ["12 reps (no weight)", "12 bw", "12 bw", "12 bw"]);
        assert_eq!(
            (
                ExerciseProgression::get(&db, "back-extension").unwrap().unwrap().next_weight,
                ExerciseProgression::get(&db, "row").unwrap().unwrap().next_weight
            ),
            (40.0, 80.0)
        );
        run(1000, ["12 reps (no weight)", "12 bw", "12 bw", "12 bw"]);
        assert_eq!(
            (
                ExerciseProgression::get(&db, "back-extension").unwrap().unwrap().next_weight,
                ExerciseProgression::get(&db, "row").unwrap().unwrap().next_weight
            ),
            (0.0, 80.0)
        );
        start(&db, Some("pull"), None, false, at(2000), "s2000").unwrap();
        let card = live(&db, at(2001));
        assert!(card.text.contains("8–12 reps") && !card.text.contains("40 kg") && !card.text.contains("? kg"));
        for (i, s) in ["12", "12", "10x75", "10x75"].iter().enumerate() {
            handle_text(&db, s, at(2010 + i as i64 * 90), &format!("o2000-{i}")).unwrap();
        }
        assert_eq!(ExerciseProgression::get(&db, "row").unwrap().unwrap().next_weight, 75.0);
        run(3000, ["12", "12", "10x8", "10x8"]);
        assert_eq!(ExerciseProgression::get(&db, "row").unwrap().unwrap().next_weight, 75.0);
    }

    #[test]
    fn superset_alternates_and_assisted_progresses_to_less_help() {
        let db = db();
        plan(
            &db,
            "ss",
            "Superset",
            vec![
                json!({"id": "row", "name": "Cable row", "role": "row", "working_sets": 2, "target_weight": 50, "group": "A"}),
                json!({"id": "chin", "name": "Assisted chin-up", "role": "pull", "working_sets": 2, "rep_max": 10, "target_weight": 2.5, "load": "assisted", "group": "A"}),
            ],
        );
        let next = handle_text(&db, "10x50", at(10), "m1").unwrap().cards.remove(0);
        assert_eq!((next.kind, next.rest_until), (CardKind::Set, None));
        let rest = handle_text(&db, "10x2.5", at(20), "m2").unwrap().cards.remove(0);
        assert!(rest.kind == CardKind::Rest && rest.text.contains("**Cable row** set 2/2"));
        handle_text(&db, "10x50", at(100), "m3").unwrap();
        handle_text(&db, "10x2.5", at(110), "m4").unwrap();
        assert_eq!(ExerciseProgression::get(&db, "chin").unwrap().unwrap().next_weight, 0.0);
        start(&db, Some("ss"), None, false, at(4000), "s2").unwrap();
        let chin = exercises(&db, &active_workout(&db).unwrap().unwrap().id).unwrap().remove(1);
        assert_eq!(workout::next_working_set(&db, &chin).unwrap(), Some((0.0, chin.rep_min)));
    }

    mod prop_tests {
        use proptest::prelude::*;

        use super::*;

        #[derive(Clone, Debug)]
        enum Action {
            /// Tap one of the current card's buttons.
            TapLive(usize),
            /// Replay a button seen earlier (including retired buttons from previous cards).
            TapRetired(usize),
            /// Type a valid set or bodyweight set.
            TypedSet { reps: u8, weight: u8, bw: bool },
            /// Type normal chat text that should fall through to the agent.
            Chat,
            /// Rest timer expires.
            RestOver,
        }

        fn action_strategy() -> impl Strategy<Value = Action> {
            prop_oneof![
                3 => (0usize..8).prop_map(Action::TapLive),
                2 => (0usize..16).prop_map(Action::TapRetired),
                3 => (1u8..=15, 10u8..=120, any::<bool>()).prop_map(|(reps, weight, bw)| Action::TypedSet { reps, weight, bw }),
                1 => Just(Action::Chat),
                2 => Just(Action::RestOver),
            ]
        }

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(32))]

            #[test]
            fn coach_state_machine_handles_arbitrary_taps_retired_buttons_and_sets(
                actions in prop::collection::vec(action_strategy(), 1..25)
            ) {
                let db = db();
                push(&db);
                let mut seen_buttons: Vec<String> = Vec::new();
                let mut t: i64 = 1;

                let record_buttons = |cards: &[Card], seen: &mut Vec<String>| -> std::result::Result<(), TestCaseError> {
                    for c in cards {
                        for row in &c.buttons {
                            for b in row {
                                prop_assert!(b.data.len() <= 64, "Telegram callback data > 64 bytes: {}", b.data);
                                if let Some(payload) = b.data.strip_prefix("gc:") {
                                    seen.push(payload.to_string());
                                }
                            }
                        }
                    }
                    Ok(())
                };

                if let Some(w) = active_workout(&db).unwrap()
                    && let Ok(c) = exercise_card(&db, &w.id, at(0))
                {
                    record_buttons(&[c], &mut seen_buttons)?;
                }

                for (i, act) in actions.into_iter().enumerate() {
                    t += 20;
                    let req = format!("step-{i}");
                    let view = match act {
                        Action::TapLive(idx) => {
                            let Some(w) = active_workout(&db).unwrap() else { continue };
                            let Ok(c) = exercise_card(&db, &w.id, at(t)) else { continue };
                            record_buttons(std::slice::from_ref(&c), &mut seen_buttons)?;
                            let live_btns = buttons(&c);
                            if live_btns.is_empty() {
                                continue;
                            }
                            let payload = &live_btns[idx % live_btns.len()].1;
                            let res = handle_tap(&db, payload, at(t), &req);
                            prop_assert!(
                                res.is_ok() || res.as_ref().is_err_and(|e| e.code() == "NOTHING_LOGGED"),
                                "live tap {:?} failed unexpectedly: {:?}",
                                payload,
                                res
                            );
                            res
                        }
                        Action::TapRetired(idx) => {
                            if seen_buttons.is_empty() {
                                continue;
                            }
                            let payload = seen_buttons[idx % seen_buttons.len()].clone();
                            handle_tap(&db, &payload, at(t), &req)
                        }
                        Action::TypedSet { reps, weight, bw } => {
                            let text = if bw { format!("{reps} bw") } else { format!("{reps}x{weight}kg") };
                            let res = handle_text(&db, &text, at(t), &req);
                            // When a set was logged, replaying the exact same request_id must be idempotent.
                            if let Ok(ref v) = res
                                && v.handled
                                && v.ack.is_some()
                                && let Some(w) = active_workout(&db).unwrap()
                            {
                                let count_before: usize = exercises(&db, &w.id)
                                    .unwrap()
                                    .iter()
                                    .map(|e| logs(&db, &e.id, None).unwrap().len())
                                    .sum();
                                let _ = handle_text(&db, &text, at(t), &req);
                                let count_after: usize = exercises(&db, &w.id)
                                    .unwrap()
                                    .iter()
                                    .map(|e| logs(&db, &e.id, None).unwrap().len())
                                    .sum();
                                prop_assert_eq!(count_before, count_after, "duplicate request_id logged twice");
                            }
                            res
                        }
                        Action::Chat => {
                            let v = handle_text(&db, "how was my week?", at(t), &req).unwrap();
                            prop_assert!(!v.handled, "plain chat must fall through to the agent");
                            Ok(v)
                        }
                        Action::RestOver => {
                            let res = handle_rest_over(&db, at(t));
                            prop_assert!(
                                res.is_ok() || res.as_ref().is_err_and(|e| e.code() == "NOTHING_LOGGED"),
                                "handle_rest_over failed unexpectedly: {:?}",
                                res
                            );
                            res
                        }
                    };

                    if let Ok(v) = view {
                        record_buttons(&v.cards, &mut seen_buttons)?;
                    }
                }

                // Finishing (or discarding if nothing was logged) must always leave no active workout behind.
                if let Some(w) = active_workout(&db).unwrap() {
                    if let Err(e) = end_workout(&db, &w, at(t + 10), "finish-prop") {
                        prop_assert_eq!(e.code(), "NOTHING_LOGGED", "unexpected end_workout error: {}", e);
                        let _ = discard_workout(&db, Some(&w.id), at(t + 10), "discard-prop").unwrap();
                    }
                    prop_assert!(active_workout(&db).unwrap().is_none());
                }
            }
        }
    }

    #[test]
    fn extra_set_button_warmup_prefix_and_multi_set_fast_lane() {
        let db = db();
        plan(
            &db,
            "push",
            "Push",
            vec![
                json!({"id": "bench", "name": "Bench", "role": "press", "primary": true, "working_sets": 2, "target_weight": 80, "warmup_weight": 40}),
            ],
        );
        let id = active_workout(&db).unwrap().unwrap().id;
        let btn = |c: &Card, needle: &str| {
            c.buttons.iter().flatten().find(|b| b.text.contains(needle)).map(|b| b.data.clone())
        };
        // 1. Explicit `w 10x45` logs as Warmup even if different from planned 40 kg warmup; warm-up goes straight to Set 1/2.
        let v = handle_text(&db, "w 10x45", at(10), "w1").unwrap();
        assert!(v.handled && v.ack.as_deref().unwrap().contains("Warm-up"));
        let set1_card = &v.cards[0];
        // On set 1/2, +1 set button is NOT shown yet; log set 1 -> skip rest -> on set 2/2, +1 set IS shown.
        assert!(set1_card.text.contains("Set 1/2") && btn(set1_card, "+1 set").is_none());
        let after1 = handle_text(&db, "8x80", at(30), "l1").unwrap();
        let rest_skip2 = btn(&after1.cards[0], "Skip").unwrap();
        let set2_card = handle_tap(&db, &rest_skip2, at(40), "s2").unwrap().cards.remove(0);
        let extra_btn = btn(&set2_card, "+1 set").expect("+1 set button on last working set");
        let expanded = handle_tap(&db, &extra_btn, at(50), "ex1").unwrap();
        assert!(expanded.refresh && expanded.cards[0].text.contains("Set 2/3"), "{}", expanded.cards[0].text);

        // 2. Multi-set shorthand logs the remaining 2 working sets (`8x80, 7x80`) in one message and finishes.
        let done = handle_text(&db, "8x80, 7x80", at(60), "multi1").unwrap();
        assert!(done.handled && done.cards[0].kind == CardKind::Finish);
        let working = logs(&db, &exercises(&db, &id).unwrap()[0].id, Some(SetType::Working)).unwrap();
        assert_eq!(working.len(), 3, "1 single + 2 multi-set working sets logged");
    }
}
