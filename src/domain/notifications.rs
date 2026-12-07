//! Durable session reminders. The runtime scheduler fires them.
use serde_json::json;

use crate::db::models::{JobKind, JobStatus, NotificationJob, PlannedSession, SessionReminder, SessionStatus};
use crate::db::{Connection, Json, new_id};
use crate::domain::profile::get_profile;
use crate::error::Result;
use crate::time::Ts;

/// Cancel a planned session's pending reminders.
pub fn cancel_session_jobs(db: &Connection, session_id: &str, now: Ts) -> Result<()> {
    for mut job in NotificationJob::select(
        db,
        "WHERE planned_session_id = ?1 AND status = 'PENDING' ORDER BY rowid",
        [session_id],
    )? {
        job.status = JobStatus::Cancelled;
        job.handled_at = Some(now);
        job.update(db)?;
    }
    Ok(())
}

/// Enabled session reminders (from `profile.session_reminders`) for a committed session, once per revision.
pub fn schedule_session_jobs(db: &Connection, session: &PlannedSession, now: Ts) -> Result<()> {
    if session.status != SessionStatus::Committed {
        return Ok(());
    }
    if crate::domain::availability::session_blocked(db, session)? {
        return cancel_session_jobs(db, &session.id, now);
    }
    let reminders = get_profile(db)?.session_reminders;
    let all = [
        (SessionReminder::GetReady, JobKind::GetReady, session.prep_start_at, "Gym soon. Start getting ready now."),
        (SessionReminder::Leave, JobKind::Leave, session.leave_home_at, "Leave now. Gym session starts soon."),
        (
            SessionReminder::Start,
            JobKind::SessionStart,
            session.planned_start_at,
            "Gym session begins. Tap Start when you're there.",
        ),
    ];
    let desired: Vec<_> = all.into_iter().filter(|(r, _, _, _)| reminders.contains(r)).collect();
    let revision = json!(session.source_revision);
    // Cancel pending jobs from an older revision or for a reminder kind the owner turned off.
    for mut old in NotificationJob::select(
        db,
        "WHERE planned_session_id = ?1 AND status = 'PENDING' ORDER BY rowid",
        [&session.id],
    )? {
        let kept = old.payload_json.get("revision") == Some(&revision)
            && desired.iter().any(|(_, kind, due, _)| old.kind == *kind && old.due_at == *due);
        if !kept {
            old.status = JobStatus::Cancelled;
            old.handled_at = Some(now);
            old.update(db)?;
        }
    }
    let existing = NotificationJob::select(db, "WHERE planned_session_id = ?1", [&session.id])?;
    for (_, kind, due, message) in desired {
        if due <= now {
            continue;
        }
        if existing.iter().any(|j| {
            j.kind == kind
                && j.due_at == due
                && j.status != JobStatus::Cancelled
                && j.payload_json.get("revision") == Some(&revision)
        }) {
            continue;
        }
        let job = NotificationJob {
            id: new_id(),
            kind,
            workout_session_id: None,
            planned_session_id: Some(session.id.clone()),
            set_log_id: None,
            due_at: due,
            status: JobStatus::Pending,
            payload_json: Json(
                json!({"session_id": session.id, "revision": session.source_revision, "instruction": message}),
            ),
            handled_at: None,
        };
        job.insert(db)?;
    }
    Ok(())
}
