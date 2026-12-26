//! Scheduled reminder triggers (`extension`) and the `capability_gap` log.
//!
//! Triggers fire daily/weekly at a local time, once at a local date/time, or offset from a planned
//! session or workout start/finish. Plain reminders set `message` (+ optional `skip_on_workout_day`)
//! for direct zero-LLM outbox delivery; conditional triggers omit `message` and wake the agent via
//! `extension.trigger`. Every change appends an `extension_version` row and can be restored.
use std::fmt::Write;

use jiff::SignedDuration;
use jiff::civil::{Date, DateTime, Time, Weekday};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::db::models::{AgentEvent, PlannedSession, WorkoutSession, WorkoutTemplate};
use crate::db::{Connection, Json};
use crate::error::Result;
use crate::time::Ts;
use crate::{sql_enum, table};

const TRIGGER_KIND: &str = "trigger";
sql_enum!(Author { Agent = "agent", Owner = "owner" });
sql_enum!(GapSource { StepCap = "step_cap", Deadline = "deadline", RepeatedCall = "repeated_call" });

/// The wake event a conditional trigger raises.
pub const TRIGGER_EVENT: &str = "extension.trigger";
/// How late a conditional trigger may still fire after a restart or pause.
const GRACE: SignedDuration = SignedDuration::from_hours(1);
/// Direct reminders wait through a live workout (up to 4h) so long sessions never drop a reminder.
const DIRECT_GRACE: SignedDuration = SignedDuration::from_hours(4);
/// Trigger fires per local day across all triggers: a runaway trigger can't flood the owner.
const DAILY_FIRES: i64 = 8;
/// Enabled triggers at once.
pub const LIMIT: usize = 20;

/// Stored JSON spec of a trigger. Ignores legacy `"kind": "trigger"` tags when reading existing rows.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Spec {
    pub when: When,
    /// What to check and when to message (required unless `message` is set).
    #[serde(default)]
    pub instruction: String,
    /// Fixed text sent directly via the outbox with 0 LLM tokens (preferred for plain reminders).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    /// For direct `message` triggers: stay silent on days with a planned or finished workout.
    #[serde(default, skip_serializing_if = "is_false")]
    pub skip_on_workout_day: bool,
    /// Fire even while a workout is running. Default false (waits until the workout finishes).
    #[serde(default, skip_serializing_if = "is_false")]
    pub mid_workout: bool,
}

fn is_false(b: &bool) -> bool {
    !*b
}

/// When a trigger fires, in the owner's local time.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct When {
    /// daily (at), weekly (day+at), once (date+at), or session/workout_started/workout_finished (minutes offset, optional workout template_id).
    pub on: Repeat,
    /// Local "HH:MM" (daily/weekly/once).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at: Option<String>,
    /// Weekly only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub day: Option<Day>,
    /// Once only: local "YYYY-MM-DD".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub date: Option<String>,
    /// Offset in minutes for session/workout_* (e.g. -60 before, 60 after).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub minutes: Option<i64>,
    /// Optional template_id filter for session/workout_*.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workout: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Repeat {
    Daily,
    Weekly,
    Once,
    Session,
    WorkoutStarted,
    WorkoutFinished,
}

/// A validated `When`.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Slot {
    Daily(Time),
    Weekly(Weekday, Time),
    Once(DateTime),
    Event { on: Repeat, minutes: i64, workout: Option<String> },
}

impl When {
    /// When it fires, in words: "daily 14:00", "60 min before each legs session", "after each workout".
    pub fn phrase(&self) -> String {
        let at = self.at.as_deref().unwrap_or("?");
        let (moment, minutes) = match self.on {
            Repeat::Daily => return format!("daily {at}"),
            Repeat::Weekly => return format!("{} {at}", self.day.map_or("?".into(), |d| format!("{d:?}"))),
            Repeat::Once => return format!("{} {at}", self.date.as_deref().unwrap_or("?")),
            Repeat::Session => ("session", self.minutes.unwrap_or(0)),
            Repeat::WorkoutStarted => ("workout start", self.minutes.unwrap_or(0)),
            Repeat::WorkoutFinished => ("workout", self.minutes.unwrap_or(0)),
        };
        let what = match &self.workout {
            Some(workout) => format!("each {workout} {moment}"),
            None => format!("each {moment}"),
        };
        match minutes {
            0 if self.on == Repeat::Session => format!("at {what}"),
            0 => format!("after {what}"),
            m if m < 0 => format!("{} min before {what}", -m),
            m => format!("{m} min after {what}"),
        }
    }

    /// Refuses a schedule that is missing its time or day.
    fn slot(&self) -> Result<Slot> {
        let at = || match &self.at {
            Some(at) => clock(at),
            None => crate::bail!("INVALID_EXTENSION", "A {:?} trigger needs `at` (local HH:MM)", self.on),
        };
        Ok(match self.on {
            Repeat::Daily => Slot::Daily(at()?),
            Repeat::Weekly => match self.day {
                Some(day) => Slot::Weekly(day.weekday(), at()?),
                None => crate::bail!("INVALID_EXTENSION", "A weekly trigger needs `day` (mon…sun)"),
            },
            Repeat::Once => {
                let Some(date) = &self.date else {
                    crate::bail!("INVALID_EXTENSION", "A once trigger needs `date` (local YYYY-MM-DD) and `at`")
                };
                let Ok(date) = date.trim().parse::<Date>() else {
                    crate::bail!("INVALID_EXTENSION", "Trigger date must be local YYYY-MM-DD, got {date:?}")
                };
                Slot::Once(date.to_datetime(at()?))
            }
            on => {
                let minutes = self.minutes.unwrap_or(0);
                let earliest = if on == Repeat::Session { -1440 } else { 0 };
                if !(earliest..=1440).contains(&minutes) {
                    crate::bail!("INVALID_EXTENSION", "A {on:?} trigger's `minutes` is {earliest}–1440");
                }
                Slot::Event { on, minutes, workout: self.workout.clone() }
            }
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum Day {
    Mon,
    Tue,
    Wed,
    Thu,
    Fri,
    Sat,
    Sun,
}

impl Day {
    fn weekday(self) -> Weekday {
        match self {
            Day::Mon => Weekday::Monday,
            Day::Tue => Weekday::Tuesday,
            Day::Wed => Weekday::Wednesday,
            Day::Thu => Weekday::Thursday,
            Day::Fri => Weekday::Friday,
            Day::Sat => Weekday::Saturday,
            Day::Sun => Weekday::Sunday,
        }
    }
}

impl Spec {
    /// One line for the prompt and the dashboard.
    pub fn summary(&self) -> String {
        let mut tags = String::new();
        if self.skip_on_workout_day {
            tags.push_str(" (rest days)");
        }
        if self.mid_workout {
            tags.push_str(" (mid-workout)");
        }
        let text = self.message.as_deref().filter(|m| !m.trim().is_empty()).unwrap_or(&self.instruction);
        format!("{}{tags}: {}", self.when.phrase(), short(text, 120))
    }

    fn check(&self) -> Result<()> {
        let line = |text: &str, max: usize, what: &str| -> Result<()> {
            let n = text.trim().chars().count();
            if n == 0 || n > max {
                crate::bail!("INVALID_EXTENSION", "{what} must be 1–{max} characters (is {n})");
            }
            Ok(())
        };
        match self.message.as_deref().map(str::trim).filter(|m| !m.is_empty()) {
            Some(msg) => line(msg, 500, "message")?,
            None => line(&self.instruction, 500, "instruction")?,
        }
        self.when.slot().map(drop)
    }
}

fn clock(at: &str) -> Result<Time> {
    at.trim().parse::<Time>().map_err(|_| {
        crate::error::Error::domain("INVALID_EXTENSION", format!("Trigger time must be local HH:MM, got {at:?}"))
    })
}

fn short(text: &str, max: usize) -> String {
    let text = text.trim().replace('\n', " ");
    if text.chars().count() <= max { text } else { format!("{}…", text.chars().take(max).collect::<String>()) }
}

table!(Extension = "extension" {
    id: Option<i64>,
    kind: String,
    name: String,
    spec_json: Json<Spec>,
    enabled: bool,
    version: i64,
    created_at: Ts,
    updated_at: Ts,
});

table!(ExtensionVersion = "extension_version" {
    id: Option<i64>,
    extension_id: i64,
    version: i64,
    spec_json: Json<Spec>,
    enabled: bool,
    author: Author,
    created_at: Ts,
});

table!(CapabilityGap = "capability_gap" {
    id: Option<i64>,
    at: Ts,
    source: GapSource,
    asked: String,
    tried: String,
    why: String,
    run_id: Option<String>,
});

impl Extension {
    fn id(&self) -> i64 {
        self.id.unwrap_or_default()
    }
}

/// Creates a trigger, or saves a new version of the one with this name. A spent one-off trigger
/// (auto-disabled after firing) is re-enabled when saved with a new future time; one the owner
/// turned off stays off.
pub fn save(db: &Connection, name: &str, spec: Spec, author: Author, now: Ts) -> Result<Extension> {
    let name = name.trim();
    if name.is_empty() || name.chars().count() > 40 {
        crate::bail!("INVALID_EXTENSION", "Name must be 1–40 characters");
    }
    spec.check()?;
    let is_once = match spec.when.slot()? {
        Slot::Once(at) => {
            let tz = crate::domain::profile::get_profile(db)?.tz();
            if Ts(at.to_zoned(tz)?.timestamp()) <= now {
                crate::bail!("INVALID_EXTENSION", "{at} has passed (owner-local); pick a later date or time");
            }
            true
        }
        Slot::Event { workout: Some(id), .. } if WorkoutTemplate::get(db, id.as_str())?.is_none() => {
            crate::bail!("INVALID_EXTENSION", "No workout template {id:?}; pass a template id or leave `workout` out")
        }
        _ => false,
    };
    let mut ext = match Extension::first(db, "WHERE kind = ?1 AND name = ?2", (TRIGGER_KIND, name))? {
        Some(ext) if *ext.spec_json == spec => return Ok(ext),
        Some(mut ext) => {
            ext.spec_json = Json(spec);
            if !ext.enabled && is_once {
                let turned_off: Option<Author> = db
                    .query_row(
                        "SELECT author FROM extension_version
                         WHERE extension_id = ?1 AND NOT enabled
                           AND version > COALESCE((SELECT MAX(version) FROM extension_version WHERE extension_id = ?1 AND enabled), 0)
                         ORDER BY version ASC LIMIT 1",
                        [ext.id()],
                        |r| r.get(0),
                    )
                    .ok();
                if turned_off == Some(Author::Agent) {
                    check_room(db)?;
                    ext.enabled = true;
                }
            }
            ext
        }
        None => {
            check_room(db)?;
            let ext = Extension {
                id: None,
                kind: TRIGGER_KIND.into(),
                name: name.into(),
                spec_json: Json(spec),
                enabled: true,
                version: 0,
                created_at: now,
                updated_at: now,
            };
            ext.insert(db)?;
            Extension { id: Some(db.last_insert_rowid()), ..ext }
        }
    };
    commit(db, &mut ext, author, now)?;
    Ok(ext)
}

pub fn set_enabled(db: &Connection, id: i64, enabled: bool, author: Author, now: Ts) -> Result<Extension> {
    let mut ext = get(db, id)?;
    if ext.enabled == enabled {
        return Ok(ext);
    }
    if enabled {
        check_room(db)?;
    }
    ext.enabled = enabled;
    commit(db, &mut ext, author, now)?;
    Ok(ext)
}

pub fn restore(db: &Connection, id: i64, version: i64, author: Author, now: Ts) -> Result<Extension> {
    let mut ext = get(db, id)?;
    let Some(old) = ExtensionVersion::first(db, "WHERE extension_id = ?1 AND version = ?2", [id, version])? else {
        crate::bail!("VERSION_NOT_FOUND", "Extension {id} has versions 1–{}", ext.version)
    };
    if ext.spec_json == old.spec_json {
        return Ok(ext);
    }
    ext.spec_json = old.spec_json;
    commit(db, &mut ext, author, now)?;
    Ok(ext)
}

fn get(db: &Connection, id: i64) -> Result<Extension> {
    match Extension::get(db, id)? {
        Some(ext) => Ok(ext),
        None => crate::bail!("EXTENSION_NOT_FOUND", "No extension {id}"),
    }
}

fn check_room(db: &Connection) -> Result<()> {
    if enabled(db)?.len() >= LIMIT {
        crate::bail!(
            "EXTENSION_LIMIT",
            "{LIMIT} triggers are on, the most the prompt holds. Turn off one first via `extension` (action `edit`)."
        );
    }
    Ok(())
}

fn commit(db: &Connection, ext: &mut Extension, author: Author, now: Ts) -> Result<()> {
    ext.version += 1;
    ext.updated_at = now;
    ext.update(db)?;
    ExtensionVersion {
        id: None,
        extension_id: ext.id(),
        version: ext.version,
        spec_json: ext.spec_json.clone(),
        enabled: ext.enabled,
        author,
        created_at: now,
    }
    .insert(db)
}

pub fn enabled(db: &Connection) -> Result<Vec<Extension>> {
    Extension::select(db, "WHERE enabled AND kind = 'trigger' ORDER BY name", [])
}

/// Prompt section listing active triggers (ids for `extension` action `edit`).
pub fn prompt(db: &Connection) -> Result<Option<String>> {
    let all = enabled(db)?;
    if all.is_empty() {
        return Ok(None);
    }
    let mut out = String::from("\n\n## Scheduled triggers (`extension` tool; ids in brackets)");
    for e in &all {
        let _ = write!(out, "\n- [{}] {}: {}", e.id(), e.name, e.spec_json.summary());
    }
    Ok(Some(out))
}

fn has_workout_today(db: &Connection, now: Ts, tz: &jiff::tz::TimeZone) -> Result<bool> {
    let today = now.local(tz).date();
    let start = Ts(today.to_zoned(tz.clone())?.timestamp());
    let end = start + SignedDuration::from_hours(24);
    let planned: i64 = db.query_row(
        "SELECT count(*) FROM planned_session WHERE planned_start_at >= ?1 AND planned_start_at < ?2 AND status NOT IN ('CANCELLED', 'SKIPPED')",
        [start, end],
        |r| r.get(0),
    )?;
    if planned > 0 {
        return Ok(true);
    }
    let done: i64 = db.query_row(
        "SELECT count(*) FROM workout_session WHERE started_at >= ?1 AND started_at < ?2",
        [start, end],
        |r| r.get(0),
    )?;
    Ok(done > 0)
}

/// Raises `extension.trigger` wakes (and queues deterministic `message` reminders directly to the
/// outbox when `recipient` is provided, using 0 LLM tokens). Returns how many triggers fired.
pub fn fire_due_with_outbox(db: &Connection, recipient: Option<&str>, now: Ts) -> Result<usize> {
    let tz = crate::domain::profile::get_profile(db)?.tz();
    let local = now.local(&tz);
    let midnight = Ts(local.date().to_zoned(tz.clone())?.timestamp());
    let mut fired_today: i64 = db.query_row(
        "SELECT count(*) FROM agent_event WHERE type = 'extension.trigger' AND created_at >= ?1",
        [midnight],
        |r| r.get(0),
    )?;
    let mut fired = 0;
    for trigger in Extension::select(db, "WHERE enabled AND kind = 'trigger' ORDER BY id", [])? {
        let Spec { when, instruction, message, skip_on_workout_day, mid_workout } = &*trigger.spec_json;
        let direct = message.as_deref().map(str::trim).filter(|m| !m.is_empty());
        let grace = if direct.is_some() { DIRECT_GRACE } else { GRACE };
        let since = trigger.updated_at.max(now - grace);
        let mut due: Vec<(String, Value)> = vec![];
        let mut spent = false;
        let slot = when.slot()?;
        match &slot {
            Slot::Daily(at) | Slot::Weekly(_, at) => {
                let day_ok = match slot {
                    Slot::Weekly(day, _) => local.weekday() == day,
                    _ => true,
                };
                let slot_ts = Ts(local.date().to_datetime(*at).to_zoned(tz.clone())?.timestamp());
                if day_ok && since <= slot_ts && slot_ts <= now {
                    due.push((local.date().to_string(), json!({})));
                }
            }
            Slot::Once(at) => {
                let slot_ts = Ts(at.to_zoned(tz.clone())?.timestamp());
                if since <= slot_ts && slot_ts <= now {
                    due.push((at.to_string(), json!({})));
                }
                spent = slot_ts + grace < now;
            }
            Slot::Event { on, minutes, workout } => {
                let offset = SignedDuration::from_mins(*minutes);
                let (from, to) = (since - offset, now - offset);
                let of = |template: Option<&String>| workout.is_none() || workout.as_ref() == template;
                match on {
                    Repeat::Session => {
                        let (open, after) = if *minutes < 0 {
                            ("status IN ('TENTATIVE', 'COMMITTED')", now)
                        } else {
                            ("status != 'CANCELLED'", from)
                        };
                        let sessions = PlannedSession::select(
                            db,
                            &format!(
                                "WHERE {open} AND planned_start_at > ?1 AND planned_start_at <= ?2 AND planned_start_at > ?3 ORDER BY planned_start_at"
                            ),
                            (from, to, after),
                        )?;
                        for s in sessions.into_iter().filter(|s| of(s.workout_template_id.as_ref())) {
                            let key = format!("{}@{}", s.id, s.planned_start_at.0.as_second());
                            due.push((
                                key,
                                json!({"session_id": s.id, "starts_at": s.planned_start_at, "status": s.status}),
                            ));
                        }
                    }
                    _ => {
                        let column = if *on == Repeat::WorkoutStarted { "started_at" } else { "completed_at" };
                        let finished = if *on == Repeat::WorkoutFinished { "status = 'PLAN_UPDATED' AND" } else { "" };
                        let workouts = WorkoutSession::select(
                            db,
                            &format!("WHERE {finished} {column} > ?1 AND {column} <= ?2 ORDER BY {column}"),
                            [from, to],
                        )?;
                        for w in workouts.into_iter().filter(|w| of(w.template_id.as_ref())) {
                            due.push((w.id.clone(), json!({"workout_id": w.id, "status": w.status})));
                        }
                    }
                }
            }
        }
        for (slot_key, extra) in due {
            let key = format!("trigger:{}:{slot_key}", trigger.id());
            if fired_today >= DAILY_FIRES {
                return Ok(fired);
            }
            if AgentEvent::first(db, "WHERE correlation_id = ?1", [&key])?.is_some() {
                continue;
            }
            if let (Some(msg), Some(to)) = (direct, recipient) {
                if !*mid_workout && crate::domain::workout::live(db, now)? {
                    continue;
                }
                let skipped = *skip_on_workout_day && has_workout_today(db, now, &tz)?;
                let mut event = crate::domain::core::emit(
                    db,
                    TRIGGER_EVENT,
                    now,
                    json!({"trigger_id": trigger.id(), "trigger": trigger.name, "direct": true, "skipped": skipped}),
                )?;
                event.correlation_id = Some(key);
                event.handled_at = Some(now);
                event.update(db)?;
                if !skipped {
                    crate::runtime::outbox::prepare_event_message(db, &event.id, msg, now, to)?;
                }
                fired_today += 1;
                fired += 1;
                if matches!(&slot, Slot::Once(_)) {
                    spent = true;
                }
                continue;
            }
            let mut payload = json!({"trigger_id": trigger.id(), "trigger": trigger.name, "instruction": instruction});
            if *mid_workout {
                payload["mid_workout"] = json!(true);
            }
            if let (Some(p), Value::Object(extra)) = (payload.as_object_mut(), extra) {
                p.extend(extra);
            }
            let mut event = crate::domain::core::emit(db, TRIGGER_EVENT, now, payload)?;
            event.correlation_id = Some(key);
            event.update(db)?;
            fired_today += 1;
            fired += 1;
            if matches!(&slot, Slot::Once(_)) {
                spent = true;
            }
        }
        if spent {
            set_enabled(db, trigger.id(), false, Author::Agent, now)?;
        }
    }
    Ok(fired)
}

fn log_gap(
    db: &Connection,
    source: GapSource,
    asked: &str,
    tried: &str,
    why: &str,
    run_id: Option<&str>,
    now: Ts,
) -> Result<i64> {
    CapabilityGap {
        id: None,
        at: now,
        source,
        asked: short(asked, 500),
        tried: short(tried, 500),
        why: short(why, 500),
        run_id: run_id.map(String::from),
    }
    .insert(db)?;
    Ok(db.last_insert_rowid())
}

/// Logs a turn that ran out of room (`step_cap`, `deadline`, `repeated_call`), using the prompt the
/// turn actually answered (owner message or ephemeral event prompt).
pub fn log_turn_gap(
    db: &Connection,
    source: GapSource,
    asked: &str,
    run_id: &str,
    calls: usize,
    now: Ts,
) -> Result<i64> {
    let why = match source {
        GapSource::StepCap => "hit the step cap before finishing",
        GapSource::Deadline => "ran past the turn deadline",
        GapSource::RepeatedCall => "kept repeating the same call",
    };
    log_gap(db, source, asked, &format!("{calls} tool calls (turn log run {run_id})"), why, Some(run_id), now)
}

/// `/extensions`: active and paused triggers, one line each.
pub fn overview(db: &Connection) -> Result<String> {
    let all = Extension::select(db, "WHERE kind = 'trigger' ORDER BY name", [])?;
    if all.is_empty() {
        return Ok("No scheduled triggers yet.".into());
    }
    let mut lines = vec!["**Triggers**".to_string()];
    for e in &all {
        let on = if e.enabled { "✅" } else { "⏸" };
        lines.push(format!("{on} {} {} · {}", e.id(), e.name.replace(['-', '_'], " "), e.spec_json.when.phrase()));
    }
    lines.push(String::new());
    let id = all[0].id();
    lines.push(format!("`/extensions off {id}` turns one off, `on {id}` back on."));
    Ok(lines.join("\n"))
}

pub fn owner_switch(db: &Connection, args: &str, now: Ts) -> Result<String> {
    let mut words = args.split_whitespace();
    let (Some(action), Some(Ok(id))) = (words.next(), words.next().map(str::parse::<i64>)) else {
        return overview(db);
    };
    let on = match action {
        "on" => true,
        "off" => false,
        _ => return overview(db),
    };
    let ext = set_enabled(db, id, on, Author::Owner, now)?;
    Ok(format!("{} {} **{}** is {}.", if on { "✅" } else { "⏸" }, ext.kind, ext.name, if on { "on" } else { "off" }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::models::NotificationDelivery;

    fn at(text: &str) -> Ts {
        Ts::parse(text, None).unwrap()
    }

    #[test]
    fn direct_reminder_delivers_zero_llm_skips_workout_days_and_survives_long_workout() {
        let db = crate::db::test::with_short_template();
        let spec = Spec {
            when: When {
                on: Repeat::Daily,
                at: Some("14:00".into()),
                day: None,
                date: None,
                minutes: None,
                workout: None,
            },
            instruction: String::new(),
            message: Some("Vitamins and creatine now.".into()),
            skip_on_workout_day: true,
            mid_workout: false,
        };
        save(&db, "vitamins", spec, Author::Agent, at("2026-12-10T08:00:00+01:00")).unwrap();

        // Day 1: rest day -> queues direct outbox delivery and marks event handled (no LLM wake).
        assert_eq!(fire_due_with_outbox(&db, Some("42"), at("2026-12-11T14:05:00+01:00")).unwrap(), 1);
        assert!(crate::domain::events::wake_pending(&db).unwrap().is_empty());
        let deliveries = NotificationDelivery::select(&db, "ORDER BY created_at", []).unwrap();
        assert_eq!(deliveries.len(), 1);
        assert_eq!(deliveries[0].message, "Vitamins and creatine now.");

        // Day 2: workout is live from 13:30 to 15:30 (2h > 1h GRACE) -> direct reminder waits, then
        // skips because today had a workout! Also test non-skipping direct reminder survives 2h workout.
        let weigh = Spec {
            when: When {
                on: Repeat::Daily,
                at: Some("14:00".into()),
                day: None,
                date: None,
                minutes: None,
                workout: None,
            },
            instruction: String::new(),
            message: Some("Step on the scale.".into()),
            skip_on_workout_day: false,
            mid_workout: false,
        };
        save(&db, "scale", weigh, Author::Agent, at("2026-12-10T08:00:00+01:00")).unwrap();
        let w = crate::domain::workout::start(&db, Some("short"), None, false, at("2026-12-12T13:30:00+01:00"), "w1")
            .unwrap();
        let wid = w["data"]["workout_id"].as_str().unwrap().to_string();
        assert_eq!(fire_due_with_outbox(&db, Some("42"), at("2026-12-12T14:15:00+01:00")).unwrap(), 0);
        // Workout finishes 2 hours later at 15:30: `scale` still fires (within 4h DIRECT_GRACE), `vitamins` skips.
        db.execute(
            "UPDATE workout_session SET status = 'PLAN_UPDATED', completed_at = ?1 WHERE id = ?2",
            (at("2026-12-12T15:30:00+01:00"), &wid),
        )
        .unwrap();
        assert_eq!(fire_due_with_outbox(&db, Some("42"), at("2026-12-12T15:35:00+01:00")).unwrap(), 2);
        let texts: Vec<String> = NotificationDelivery::select(&db, "ORDER BY created_at", [])
            .unwrap()
            .into_iter()
            .map(|d| d.message)
            .collect();
        assert_eq!(texts, vec!["Vitamins and creatine now.", "Step on the scale."]);
    }

    #[test]
    fn once_trigger_auto_disables_and_version_rollback_restores_prior_spec() {
        let db = crate::db::test::db();
        let t0 = at("2026-12-10T08:00:00+01:00");
        let spec1 = Spec {
            when: When {
                on: Repeat::Once,
                at: Some("09:00".into()),
                day: None,
                date: Some("2026-12-11".into()),
                minutes: None,
                workout: None,
            },
            instruction: "Buy chalk".into(),
            message: None,
            skip_on_workout_day: false,
            mid_workout: false,
        };
        let ext = save(&db, "chalk", spec1.clone(), Author::Agent, t0).unwrap();
        let id = ext.id();
        assert_eq!(fire_due_with_outbox(&db, None, at("2026-12-11T09:05:00+01:00")).unwrap(), 1);
        assert!(!Extension::get(&db, id).unwrap().unwrap().enabled, "one-off disables after firing");

        // Saving a new future one-off re-enables an agent-disabled trigger; rolling back restores v1.
        let spec2 = Spec {
            when: When {
                on: Repeat::Once,
                at: Some("10:00".into()),
                day: None,
                date: Some("2026-12-12".into()),
                minutes: None,
                workout: None,
            },
            instruction: "Buy straps".into(),
            message: None,
            skip_on_workout_day: false,
            mid_workout: false,
        };
        let updated = save(&db, "chalk", spec2, Author::Agent, at("2026-12-11T10:00:00+01:00")).unwrap();
        assert!(updated.enabled);
        let rolled = restore(&db, id, 1, Author::Owner, at("2026-12-11T10:05:00+01:00")).unwrap();
        assert_eq!(*rolled.spec_json, spec1);
    }

    #[test]
    fn legacy_tagged_spec_json_deserializes_and_round_trips() {
        let db = crate::db::test::db();
        let legacy = r#"{"kind":"trigger","when":{"on":"daily","at":"14:00"},"instruction":"","message":"Take creatine","skip_on_workout_day":true}"#;
        let parsed: Spec = serde_json::from_str(legacy).expect("legacy tagged JSON must deserialize");
        assert_eq!(parsed.when.on, Repeat::Daily);
        assert_eq!(parsed.when.at.as_deref(), Some("14:00"));
        assert_eq!(parsed.message.as_deref(), Some("Take creatine"));
        assert!(parsed.skip_on_workout_day);
        assert!(!parsed.mid_workout);

        // Round-trip via flat JSON and via an existing DB row storing the legacy tagged JSON.
        let flat = serde_json::to_string(&parsed).unwrap();
        assert!(!flat.contains("\"kind\""), "flattened spec omits redundant kind tag: {flat}");
        assert_eq!(serde_json::from_str::<Spec>(&flat).unwrap(), parsed);

        db.execute(
            "INSERT INTO extension (kind, name, spec_json, enabled, version, created_at, updated_at)
             VALUES ('trigger', 'creatine', ?1, 1, 1, '2026-12-10 08:00:00', '2026-12-10 08:00:00')",
            [legacy],
        )
        .unwrap();
        let loaded = enabled(&db).unwrap();
        assert_eq!(loaded.len(), 1);
        assert_eq!(*loaded[0].spec_json, parsed);
    }
}
