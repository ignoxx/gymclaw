//! Durable agent event inbox; acknowledgement never deletes history.
use serde_json::{Value, json};

use crate::db::Connection;
use crate::db::models::AgentEvent;
use crate::error::Result;
use crate::time::Ts;

/// Event types the agent deals with. Everything else is an audit record the code already handled
/// (state changes, timers, sends). A single failed crowd poll is such a record: the
/// owner hears about a lasting outage from `crowd::polling_alert`. A personal-calendar change is not
/// here: it never moves a session, and a conflict it causes arrives as `planning.attention`.
///
/// Only decisions wake the model. Delivery/permission issues stay open until explicitly resolved;
/// acknowledging a model wake must not imply the owner granted authority. A no-show is sent by the
/// outbox as the session's own message; the owner's answer reaches the agent. `extension.trigger` is a
/// conditional trigger the agent set itself.
const KINDS: [Kind; 10] = [
    Kind { name: "notifications.delivery_unknown", open: true, wake: false, mid_workout: false },
    Kind { name: "notifications.delivery_failed", open: true, wake: false, mid_workout: false },
    Kind { name: "planning.attention", open: true, wake: true, mid_workout: false },
    Kind { name: "planning.replan_required", open: true, wake: true, mid_workout: false },
    Kind { name: "planning.no_show", open: true, wake: false, mid_workout: false },
    Kind { name: "workout.missed", open: true, wake: true, mid_workout: false },
    Kind { name: "planning.weekly_briefing", open: true, wake: true, mid_workout: false },
    Kind { name: "planning.memory_review", open: false, wake: true, mid_workout: false },
    Kind { name: "workout.stale", open: true, wake: true, mid_workout: true },
    Kind { name: "extension.trigger", open: true, wake: true, mid_workout: false },
];

struct Kind {
    name: &'static str,
    /// An open issue in every turn's context until handled.
    open: bool,
    /// Wakes the agent for a background turn.
    wake: bool,
    /// Also wakes it while a workout runs. The rest wait for the workout to end: mid-set the owner
    /// hears only about the workout (2026-11-25: a planning warning woke the agent during the
    /// warm-up and it asked about next week's legs).
    mid_workout: bool,
}

/// The types `which` selects, as a SQL `IN (…)` list.
fn types(which: fn(&Kind) -> bool) -> String {
    let names: Vec<String> = KINDS.iter().filter(|k| which(k)).map(|k| format!("'{}'", k.name)).collect();
    format!("({})", names.join(", "))
}

/// Whether events of this type wake the agent.
pub fn wakes(kind: &str) -> bool {
    KINDS.iter().any(|k| k.wake && k.name == kind)
}

/// Whether an event may wake the agent during a live workout. `extension.trigger` opts in per trigger
/// via `payload.mid_workout`; everything else follows `KINDS`.
fn allows_mid_workout(kind: &str, payload: &Value) -> bool {
    if kind == crate::domain::extensions::TRIGGER_EVENT {
        return payload["mid_workout"].as_bool().unwrap_or(false);
    }
    KINDS.iter().any(|k| k.name == kind && k.mid_workout)
}

/// Held while the owner is mid-workout (`workout::live`): a wake that doesn't allow mid-workout.
fn held_mid_workout(kind: &str, payload: &Value) -> bool {
    wakes(kind) && !allows_mid_workout(kind, payload)
}

/// Earliest local wall-clock time for non-urgent morning follow-ups (`workout.missed` emitted at
/// midnight waits until morning so the bot doesn't message at 00:00).
fn is_overnight(db: &Connection, now: Ts) -> Result<bool> {
    let profile = crate::domain::profile::get_profile(db)?;
    let morning = profile
        .earliest_workout_start
        .clamp(jiff::civil::Time::constant(7, 0, 0, 0), jiff::civil::Time::constant(9, 0, 0, 0));
    Ok(now.local(&profile.tz()).time() < morning)
}

/// One event per distinct situation, including across restarts and acknowledgement. A quiet timer
/// never creates a new model turn for the same unchanged conflict.
pub fn request(db: &Connection, kind: &str, payload: Value, now: Ts) -> Result<()> {
    use sha2::{Digest, Sha256};
    let key = format!("agent:{kind}:{}", hex::encode(Sha256::digest(payload.to_string())));
    if AgentEvent::first(db, "WHERE correlation_id = ?1", [&key])?.is_none() {
        let mut event = crate::domain::core::emit(db, kind, now, payload)?;
        event.correlation_id = Some(key);
        event.update(db)?;
    }
    Ok(())
}

pub fn pending(db: &Connection, include_all: bool) -> Result<Vec<Value>> {
    let filter = if include_all { String::new() } else { format!("AND type IN {}", types(|k| k.open)) };
    Ok(AgentEvent::select(db, &format!("WHERE handled_at IS NULL {filter} ORDER BY created_at, id"), [])?
        .into_iter()
        .map(listed)
        .collect())
}

/// An event as `pending` and the wake batch show it.
fn listed(e: AgentEvent) -> Value {
    json!({"id": e.id, "type": e.r#type, "created_at": e.created_at, "payload": e.payload_json})
}

pub fn ack(db: &Connection, event_id: &str, now: Ts) -> Result<Value> {
    let Some(mut event) = AgentEvent::get(db, event_id)? else {
        crate::bail!("EVENT_NOT_FOUND", "Unknown event");
    };
    if now < event.created_at {
        crate::bail!("TIME_REVERSED", "Acknowledgement precedes event");
    }
    if event.handled_at.is_none() {
        event.handled_at = Some(now);
        event.update(db)?;
    }
    Ok(json!({"id": event.id, "handled_at": event.handled_at}))
}

/// Mark any open `planning.no_show` alert for `session_id` handled (the owner started, skipped, or cancelled it).
pub(crate) fn ack_no_show(db: &Connection, session_id: &str, now: Ts) -> Result<()> {
    db.execute(
        "UPDATE agent_event SET handled_at = ?1 WHERE type = 'planning.no_show' AND handled_at IS NULL AND payload_json ->> 'session_id' = ?2",
        (now, session_id),
    )?;
    Ok(())
}

/// Whether the latest of a lost/restored event pair is `lost`. Owner alerts dedupe on this, not on
/// `handled_at`: delivering the alert marks its event handled while the outage is still on.
pub fn outage_open(db: &Connection, lost: &str, restored: &str) -> Result<bool> {
    let latest = AgentEvent::first(db, "WHERE type IN (?1, ?2) ORDER BY created_at DESC, id DESC", [lost, restored])?;
    Ok(latest.is_some_and(|e| e.r#type == lost))
}

/// Unhandled wake events, oldest first. The weekly review wakes at once; the Sunday recap waits for it
/// (`weekly::release_recap`).
pub fn wake_pending(db: &Connection) -> Result<Vec<Value>> {
    Ok(AgentEvent::select(
        db,
        &format!("WHERE handled_at IS NULL AND type IN {} ORDER BY created_at, id LIMIT 20", types(|k| k.wake)),
        [],
    )?
    .into_iter()
    .map(listed)
    .collect())
}

/// Whether an event is held right now: mid-workout (unless it opts in) or overnight (`workout.missed`
/// waits until morning so a midnight miss doesn't wake the owner or get settled by another overnight turn).
fn is_held_now(kind: &str, payload: &Value, live: bool, overnight: bool) -> bool {
    (live && held_mid_workout(kind, payload)) || (overnight && kind == "workout.missed")
}

/// Unhandled actionable events, newest first: the "Open issue" lines of every turn's context, which
/// that turn settles. Held events (mid-workout or overnight) stay out, so a turn neither raises nor
/// settles them.
pub fn open_issues(db: &Connection, now: Ts) -> Result<Vec<AgentEvent>> {
    let live = crate::domain::workout::live(db, now)?;
    let overnight = is_overnight(db, now)?;
    let mut events = AgentEvent::select(
        db,
        &format!("WHERE handled_at IS NULL AND type IN {} ORDER BY created_at DESC, rowid DESC", types(|k| k.open)),
        [],
    )?;
    if live || overnight {
        events.retain(|e| !is_held_now(&e.r#type, &e.payload_json.0, live, overnight));
    }
    events.truncate(5);
    Ok(events)
}

/// Position in the event log; pass it to `raised_since` after a tool call.
pub fn mark(db: &Connection) -> Result<i64> {
    Ok(db.query_row("SELECT coalesce(max(rowid), 0) FROM agent_event", [], |r| r.get(0))?)
}

/// Unhandled wake events written after `mark`. Inside the transaction that read `mark` these are
/// that transaction's own: no other connection can commit while it holds its read lock.
pub fn raised_since(db: &Connection, mark: i64) -> Result<Vec<AgentEvent>> {
    AgentEvent::select(
        db,
        &format!("WHERE rowid > ?1 AND handled_at IS NULL AND type IN {} ORDER BY rowid", types(|k| k.wake)),
        [mark],
    )
}

/// Whether any pending wake event is runnable right now (respects live-workout and overnight holds,
/// matching `wake_batch`). Used by multi-tenant hosts (`gymclawd`) to avoid reopening idle runtimes
/// every minute while a midnight `workout.missed` event is held until morning.
pub fn has_runnable_wake(db: &Connection, now: Ts) -> Result<bool> {
    let live = crate::domain::workout::live(db, now)?;
    let overnight = is_overnight(db, now)?;
    let is_held = |e: &Value| is_held_now(e["type"].as_str().unwrap_or(""), &e["payload"], live, overnight);
    if let Some(batch) =
        AgentEvent::first(db, "WHERE type = 'runtime.agent_wake' AND handled_at IS NULL ORDER BY created_at, id", [])?
        && !batch.payload_json["events"].as_array().is_some_and(|es| es.iter().any(is_held))
    {
        return Ok(true);
    }
    Ok(wake_pending(db)?.iter().any(|e| !is_held(e)))
}

/// Freeze a decision batch before calling the model. A retry reuses this batch and its tool request
/// IDs even when new events arrive meanwhile, so a partial failed turn cannot duplicate mutations.
/// Mid-workout (`workout::live`) only `mid_workout` events go out: a frozen batch holding any other is
/// retired unsent (its events stay pending, like a batch an owner turn settled) and a filtered one follows.
/// Overnight (midnight until morning), `workout.missed` waits so a midnight miss doesn't wake the owner.
/// `planning.memory_review` always runs in its own isolated batch so attention/trigger events don't drown it out.
pub fn wake_batch(db: &Connection, now: Ts) -> Result<Option<AgentEvent>> {
    let live = crate::domain::workout::live(db, now)?;
    let overnight = is_overnight(db, now)?;
    let is_held = |e: &Value| is_held_now(e["type"].as_str().unwrap_or(""), &e["payload"], live, overnight);
    if let Some(batch) =
        AgentEvent::first(db, "WHERE type = 'runtime.agent_wake' AND handled_at IS NULL ORDER BY created_at, id", [])?
    {
        if !batch.payload_json["events"].as_array().is_some_and(|es| es.iter().any(is_held)) {
            return Ok(Some(batch));
        }
        ack(db, &batch.id, now)?;
    }
    let mut events = wake_pending(db)?;
    events.retain(|e| !is_held(e));
    if events.is_empty() {
        return Ok(None);
    }
    // Keep weekly memory synthesis in its own dedicated turn rather than mixing it with planning alerts.
    let has_other = events.iter().any(|e| e["type"] != "planning.memory_review");
    if has_other {
        events.retain(|e| e["type"] != "planning.memory_review");
    }
    Ok(Some(crate::domain::core::emit(db, "runtime.agent_wake", now, json!({"events": events}))?))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::path::Path;

    /// 2026-11-25: a planning warning woke the agent a minute into the warm-up and it asked about next
    /// week. Mid-workout only workout-time kinds wake it or show as open issues (so no turn settles
    /// the rest); a batch frozen before the workout is retired unsent; the rest go out once it ends.
    #[test]
    fn a_live_workout_holds_planning_wakes() {
        use serde_json::json;
        let db = crate::db::test::with_short_template();
        let now = crate::time::Ts::now();
        super::request(&db, "planning.attention", json!({"warnings": ["legs not booked"]}), now).unwrap();
        let frozen = super::wake_batch(&db, now).unwrap().unwrap();
        crate::domain::workout::start(&db, Some("short"), None, false, now, "start").unwrap();
        let types = |db: &crate::db::Connection| -> Vec<String> {
            super::open_issues(db, now).unwrap().into_iter().map(|e| e.r#type).collect()
        };
        assert!(types(&db).is_empty(), "an owner turn mid-workout doesn't see it");
        // Default triggers wait for the workout to end; only opt-in mid_workout triggers wake it.
        super::request(&db, "extension.trigger", json!({"trigger": "vitamins"}), now).unwrap();
        assert!(super::wake_batch(&db, now).unwrap().is_none(), "default trigger waits until workout ends");
        assert!(types(&db).is_empty(), "default trigger stays out of mid-workout open issues");
        super::request(&db, "extension.trigger", json!({"trigger": "water", "mid_workout": true}), now).unwrap();
        let batch = super::wake_batch(&db, now).unwrap().unwrap();
        assert_ne!(batch.id, frozen.id, "the frozen planning batch is retired");
        assert_eq!(batch.payload_json["events"].as_array().unwrap().len(), 1);
        assert_eq!(batch.payload_json["events"][0]["type"], "extension.trigger");
        assert_eq!(batch.payload_json["events"][0]["payload"]["trigger"], "water");
        super::ack(&db, &batch.id, now).unwrap();
        super::ack(&db, batch.payload_json["events"][0]["id"].as_str().unwrap(), now).unwrap();
        // Abandoned past the stale mark, the workout no longer holds anything.
        let later = now + crate::domain::weekly::STALE_WORKOUT;
        assert!(super::open_issues(&db, later).unwrap().iter().any(|e| e.r#type == "planning.attention"));
        crate::domain::coach::discard_workout(&db, None, now, "discard").unwrap();
        assert_eq!(types(&db).len(), 2);
        let after = super::wake_batch(&db, now).unwrap().unwrap();
        assert_eq!(after.payload_json["events"].as_array().unwrap().len(), 2);
    }

    /// Midnight misses wait until morning before waking the agent or appearing in open_issues,
    /// with morning clamped to 07:00–09:00 local.
    #[test]
    fn workout_missed_waits_until_morning() {
        use serde_json::json;
        let db = crate::db::test::db();
        // Default profile: Europe/Berlin (UTC+1 in Nov), earliest_workout_start 07:00 → morning 07:00.
        let midnight = crate::time::Ts::parse("2026-11-16T23:05:00Z", None).unwrap(); // 00:05 Berlin
        let early = crate::time::Ts::parse("2026-11-17T05:59:00Z", None).unwrap(); // 06:59 Berlin
        let seven = crate::time::Ts::parse("2026-11-17T06:00:00Z", None).unwrap(); // 07:00 Berlin
        let eight_59 = crate::time::Ts::parse("2026-11-17T07:59:00Z", None).unwrap(); // 08:59 Berlin
        let nine = crate::time::Ts::parse("2026-11-17T08:00:00Z", None).unwrap(); // 09:00 Berlin
        super::request(&db, "workout.missed", json!({"session_id": "s1"}), midnight).unwrap();
        assert!(super::wake_batch(&db, midnight).unwrap().is_none());
        assert!(super::open_issues(&db, midnight).unwrap().is_empty());
        assert!(super::wake_batch(&db, early).unwrap().is_none());
        assert!(super::open_issues(&db, early).unwrap().is_empty());
        // Early bird (05:30) still clamps up to 07:00.
        crate::domain::profile::update_profile(&db, json!({"earliest_workout_start": "05:30"}).as_object().unwrap())
            .unwrap();
        assert!(super::wake_batch(&db, early).unwrap().is_none());
        // Late riser (11:00) clamps down to 09:00.
        crate::domain::profile::update_profile(&db, json!({"earliest_workout_start": "11:00"}).as_object().unwrap())
            .unwrap();
        assert!(super::wake_batch(&db, seven).unwrap().is_none());
        assert!(super::wake_batch(&db, eight_59).unwrap().is_none());
        assert!(super::open_issues(&db, eight_59).unwrap().is_empty());
        let batch = super::wake_batch(&db, nine).unwrap().unwrap();
        assert_eq!(batch.payload_json["events"][0]["type"], "workout.missed");
        assert_eq!(super::open_issues(&db, nine).unwrap()[0].r#type, "workout.missed");
    }

    /// `has_runnable_wake` must match `wake_batch`'s overnight and live-workout holds so `gymclawd`
    /// never churns open/evict loops all night while `workout.missed` waits for morning.
    #[test]
    fn has_runnable_wake_respects_holds_and_isolates_memory_review() {
        use serde_json::json;
        let db = crate::db::test::db();
        let midnight = crate::time::Ts::parse("2026-12-24T23:05:00Z", None).unwrap(); // 00:05 Berlin
        let nine = crate::time::Ts::parse("2026-12-25T08:05:00Z", None).unwrap(); // 09:05 Berlin
        super::request(&db, "workout.missed", json!({"session_id": "s1"}), midnight).unwrap();
        assert!(!super::has_runnable_wake(&db, midnight).unwrap(), "held overnight miss must not wake runtime");
        assert!(super::has_runnable_wake(&db, nine).unwrap(), "morning miss must wake runtime");

        // `planning.memory_review` runs in its own isolated batch rather than mixing with planning.attention.
        super::request(&db, "planning.memory_review", json!({"week_start": "2026-12-28"}), nine).unwrap();
        super::request(&db, "planning.attention", json!({"warnings": ["clash"]}), nine).unwrap();
        let first = super::wake_batch(&db, nine).unwrap().unwrap();
        let first_types: Vec<&str> =
            first.payload_json["events"].as_array().unwrap().iter().filter_map(|e| e["type"].as_str()).collect();
        assert!(!first_types.contains(&"planning.memory_review"), "memory_review must stay isolated: {first_types:?}");
        for e in first.payload_json["events"].as_array().unwrap() {
            super::ack(&db, e["id"].as_str().unwrap(), nine).unwrap();
        }
        super::ack(&db, &first.id, nine).unwrap();
        let second = super::wake_batch(&db, nine).unwrap().unwrap();
        let second_types: Vec<&str> =
            second.payload_json["events"].as_array().unwrap().iter().filter_map(|e| e["type"].as_str()).collect();
        assert_eq!(second_types, vec!["planning.memory_review"]);
    }

    /// Every event type a query reads is written somewhere. Habit learning once read
    /// `planning.session_moved` for weeks after its writer was renamed to `planning.session_edited`.
    #[test]
    fn every_event_type_read_is_written() {
        fn sources(dir: &Path, out: &mut String) {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    sources(&path, out);
                } else if path.extension().is_some_and(|e| e == "rs") {
                    let text = std::fs::read_to_string(&path).unwrap();
                    out.push_str(text.split("#[cfg(test)]").next().unwrap());
                }
            }
        }
        let mut code = String::new();
        sources(&Path::new(env!("CARGO_MANIFEST_DIR")).join("src"), &mut code);
        let set = |pattern: &str| -> BTreeSet<String> {
            regex::Regex::new(pattern).unwrap().captures_iter(&code).map(|c| c[1].to_string()).collect()
        };
        // Reads are SQL literals ('…'); writers name their type as a Rust string ("…").
        let unwritten: Vec<_> =
            set(r"type = '([a-z_]+\.[a-z_]+)'").difference(&set(r#""([a-z_]+\.[a-z_]+)""#)).cloned().collect();
        assert!(unwritten.is_empty(), "read but never written: {unwritten:?}");
    }
}
