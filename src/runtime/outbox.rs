//! Outbox: every proactive owner message is a `notification_delivery` row committed before the send.
//!
//! PENDING → claim SENDING (committed, no network under the write lock) → send → SENT with the
//! Telegram message id. Ambiguous send errors (network, timeout, 5xx) → UNKNOWN plus a
//! `notifications.delivery_unknown` event, never retried automatically: Telegram has no idempotent
//! send, so the owner checks and resolves. Definitive 4xx rejections were not sent: 429 (rate limit)
//! and 401/404 (bad credentials) return the row to PENDING; 403 (bot blocked) cancels it; other 4xx
//! (such as 400) cancel the delivery without acknowledging its source event and record a
//! `notifications.delivery_failed` open issue.
//! Once a resend would no longer go out (`settle_unknown`), it closes itself without asking.
use std::path::Path;

use jiff::SignedDuration;
use serde::Serialize;
use serde_json::{Value, json};

use super::in_tx;
use crate::db::models::{
    AgentButton, AgentEvent, ChatMessage, ChatRole, DeliveryStatus, JobKind, JobStatus, NotificationDelivery,
    NotificationJob, OnboardingState, PlannedSession, RuntimeSettings, SessionStatus, WorkoutSession, WorkoutStatus,
};
use crate::db::{Connection, Json, new_id};
use crate::domain::view::Button;
use crate::domain::{availability, core::emit, workout};
use crate::error::{Error, Result};
use crate::telegram::Telegram;
use crate::time::Ts;

#[derive(Clone, Debug, Serialize)]
pub struct Authority {
    pub configured: bool,
    pub enabled: bool,
    pub template_id: Option<String>,
    pub crowd_polling_enabled: bool,
}

impl Authority {
    /// "on", "paused" or "not set up" (no `runtime_resume` yet).
    pub fn state(&self) -> &'static str {
        if self.enabled {
            "on"
        } else if self.configured {
            "paused"
        } else {
            "not set up"
        }
    }
}

/// The first template of the owner's confirmed split: what default drafts start from.
fn planning_template(db: &Connection) -> Result<Option<String>> {
    Ok(OnboardingState::get(db, 1)?.and_then(|row| row.split_json.0.first().cloned()))
}

/// What the runtime may do: send (enabled), plan with which template, poll the gym.
pub fn runtime_authority(db: &Connection) -> Result<Authority> {
    let Some(settings) = RuntimeSettings::get(db, 1)? else {
        return Ok(Authority {
            configured: false,
            enabled: false,
            template_id: planning_template(db)?,
            crowd_polling_enabled: false,
        });
    };
    Ok(Authority {
        configured: true,
        enabled: settings.enabled,
        template_id: planning_template(db)?,
        crowd_polling_enabled: settings.crowd_polling_enabled,
    })
}

/// Why a reminder/rest job (or its queued delivery) should no longer reach the owner.
fn stale_reason(
    db: &Connection,
    job: &NotificationJob,
    now: Ts,
    delivery: Option<&NotificationDelivery>,
) -> Result<Option<&'static str>> {
    if job.status == JobStatus::Cancelled {
        return Ok(Some("cancelled"));
    }
    if job.kind == JobKind::Rest {
        if !availability::blocks(db, now, now + SignedDuration::from_micros(1))?.is_empty() {
            return Ok(Some("availability_override"));
        }
        let workout = match &job.workout_session_id {
            Some(id) => WorkoutSession::get(db, id)?,
            None => None,
        };
        let Some(workout) =
            workout.filter(|w| !matches!(w.status, WorkoutStatus::WorkoutComplete | WorkoutStatus::PlanUpdated))
        else {
            return Ok(Some("workout_finished"));
        };
        if let Some(delivery) = delivery {
            let actual = workout::current(db, &workout.id, now)?;
            let expected = &delivery.result_json["data"];
            let moved =
                ["status", "active_exercise", "queue", "rest_job"].iter().any(|k| actual.get(*k) != expected.get(*k));
            if workout.last_action_at != job.handled_at || moved {
                return Ok(Some("workout_advanced"));
            }
        }
    } else {
        let planned = match &job.planned_session_id {
            Some(id) => PlannedSession::get(db, id)?,
            None => None,
        };
        let Some(planned) = planned.filter(|p| {
            p.status == SessionStatus::Committed
                && Some(p.source_revision) == job.payload_json.get("revision").and_then(Value::as_i64)
        }) else {
            return Ok(Some("plan_changed"));
        };
        if availability::session_blocked(db, &planned)? {
            return Ok(Some("availability_override"));
        }
        if now > job.due_at.mins(15) {
            return Ok(Some("reminder_expired"));
        }
    }
    Ok(None)
}

/// Why a queued proactive message (briefing, nudge, alert) no longer applies.
pub fn event_stale_reason(db: &Connection, row: &NotificationDelivery, now: Ts) -> Result<Option<&'static str>> {
    if now > row.created_at + SignedDuration::from_hours(24) {
        return Ok(Some("event_message_expired"));
    }
    let event = match &row.agent_event_id {
        Some(id) => AgentEvent::get(db, id)?,
        None => None,
    };
    if let Some(event) = event
        && event.r#type == "planning.no_show"
    {
        // Started, skipped, moved or already over: the question no longer applies.
        let planned = match event.payload_json["session_id"].as_str() {
            Some(id) => PlannedSession::get(db, id)?,
            None => None,
        };
        let open = planned.is_some_and(|p| {
            p.status == SessionStatus::Committed
                && p.planned_end_at > now
                && Some(p.planned_start_at.iso().as_str()) == event.payload_json["start"].as_str()
        });
        if !open {
            return Ok(Some("session_resolved"));
        }
    }
    Ok(None)
}

/// The delivery as tools and the CLI show it.
pub fn delivery_data(row: &NotificationDelivery) -> Value {
    json!({"id": row.id, "job_id": row.notification_job_id, "status": row.status, "created_at": row.created_at,
        "handled_at": row.handled_at, "external_message_id": row.external_message_id, "event_id": row.agent_event_id})
}

/// Mark the event a delivery was sent for handled: the owner has it, or it no longer applies.
fn acknowledge_delivery_event(db: &Connection, row: &NotificationDelivery, now: Ts) -> Result<()> {
    if let Some(id) = &row.agent_event_id
        && let Some(mut event) = AgentEvent::get(db, id)?
    {
        event.handled_at = Some(now);
        event.update(db)?;
    }
    Ok(())
}

fn new_delivery(
    job_id: Option<&str>,
    event_id: Option<&str>,
    recipient: &str,
    message: &str,
    result: Value,
    now: Ts,
) -> NotificationDelivery {
    NotificationDelivery {
        id: new_id(),
        notification_job_id: job_id.map(String::from),
        agent_event_id: event_id.map(String::from),
        recipient: recipient.into(),
        message: message.into(),
        result_json: Json(result),
        status: DeliveryStatus::Pending,
        created_at: now,
        handled_at: None,
        external_message_id: None,
    }
}

/// Advance a due job and queue its exact message in the same transaction. Returns the delivery to
/// send (the existing one on a retry), or None when the job is stale or has nothing to say.
pub fn prepare_notification(db: &Connection, job_id: &str, now: Ts, recipient: &str) -> Result<Option<String>> {
    let Some(mut job) = NotificationJob::get(db, job_id)? else {
        crate::bail!("JOB_NOT_FOUND", "Unknown notification job")
    };
    if let Some(existing) = NotificationDelivery::first(db, "WHERE notification_job_id = ?1", [job_id])? {
        if existing.recipient != recipient {
            crate::bail!("DELIVERY_ROUTE_MISMATCH", "Stored delivery belongs to a different owner");
        }
        return Ok(Some(existing.id));
    }
    if job.status != JobStatus::Pending {
        return Ok(None);
    }
    if now < job.due_at {
        crate::bail!("NOTIFICATION_NOT_DUE", "Notification has not reached due_at");
    }
    if let Some(reason) = stale_reason(db, &job, now, None)? {
        job.status = JobStatus::Cancelled;
        job.handled_at = Some(now);
        job.update(db)?;
        emit(db, "notifications.suppressed", now, json!({"job_id": job.id, "reason": reason}))?;
        return Ok(None);
    }
    let result = if job.kind == JobKind::Rest {
        workout::rest_complete(db, job_id, now, &format!("rest-due:{job_id}"))?
    } else {
        job.status = JobStatus::Fired;
        job.handled_at = Some(now);
        job.update(db)?;
        let event =
            emit(db, "notifications.due", now, json!({"job_id": job.id, "session_id": job.planned_session_id}))?;
        json!({"data": {"job_id": job.id}, "events": [{"id": event.id, "type": event.r#type}], "user_message_hint": job.payload_json["instruction"]})
    };
    let Some(message) = result["user_message_hint"].as_str().filter(|m| !m.is_empty()).map(String::from) else {
        return Ok(None);
    };
    let delivery = new_delivery(Some(job_id), None, recipient, &message, result, now);
    delivery.insert(db)?;
    Ok(Some(delivery.id))
}

/// Freeze a proactive message (briefing, nudge, alert): one delivery per durable event. A newer
/// calendar briefing supersedes any still-pending one.
pub fn prepare_event_message(
    db: &Connection,
    event_id: &str,
    message: &str,
    now: Ts,
    recipient: &str,
) -> Result<Value> {
    if AgentEvent::get(db, event_id)?.is_none() {
        crate::bail!("EVENT_NOT_FOUND", "Unknown proactive message event")
    }
    if let Some(existing) = NotificationDelivery::first(db, "WHERE agent_event_id = ?1", [event_id])? {
        if existing.recipient != recipient {
            crate::bail!("DELIVERY_ROUTE_MISMATCH", "Event delivery belongs to another owner");
        }
        return Ok(delivery_data(&existing));
    }
    let row = new_delivery(None, Some(event_id), recipient, message, json!({}), now);
    row.insert(db)?;
    Ok(delivery_data(&row))
}

/// Ids of PENDING deliveries for the owner, oldest first.
pub fn pending(db: &Connection, recipient: &str) -> Result<Vec<String>> {
    Ok(NotificationDelivery::select(
        db,
        "WHERE status = 'PENDING' AND recipient = ?1 ORDER BY created_at, id",
        [recipient],
    )?
    .into_iter()
    .map(|d| d.id)
    .collect())
}

/// Why a delivery (of `job`, if it has one) would no longer go out: the check `claim` makes before a send.
fn delivery_stale_reason(
    db: &Connection,
    row: &NotificationDelivery,
    job: Option<&NotificationJob>,
    now: Ts,
) -> Result<Option<&'static str>> {
    match job {
        Some(job) => stale_reason(db, job, now, Some(row)),
        None => event_stale_reason(db, row, now),
    }
}

/// Cancel a delivery that no longer applies and close what it left open: its source event and any
/// unanswered "did it arrive?" question.
fn suppress(db: &Connection, row: &mut NotificationDelivery, reason: &str, now: Ts) -> Result<()> {
    row.status = DeliveryStatus::Cancelled;
    row.handled_at = Some(now);
    row.update(db)?;
    acknowledge_delivery_event(db, row, now)?;
    close_unknown_question(db, &row.id, now)?;
    emit(db, "notifications.delivery_suppressed", now, json!({"delivery_id": row.id, "reason": reason}))?;
    Ok(())
}

/// Acknowledge the `notifications.delivery_unknown` event of a delivery.
fn close_unknown_question(db: &Connection, delivery_id: &str, now: Ts) -> Result<()> {
    db.execute(
        "UPDATE agent_event SET handled_at = ?1 WHERE type = 'notifications.delivery_unknown' AND handled_at IS NULL AND payload_json ->> 'delivery_id' = ?2",
        rusqlite::params![now, delivery_id],
    )?;
    Ok(())
}

/// Close UNKNOWN deliveries that a resend would no longer deliver (the session started or was
/// resolved, the reminder expired, the message is too old): asking the owner whether a "Gym soon" from
/// days ago arrived only confuses. A delivery that is still timely stays UNKNOWN for the owner to check.
pub fn settle_unknown(db: &Connection, recipient: &str, now: Ts) -> Result<Vec<String>> {
    let mut settled = Vec::new();
    for mut row in NotificationDelivery::select(
        db,
        "WHERE status = 'UNKNOWN' AND recipient = ?1 ORDER BY created_at, id",
        [recipient],
    )? {
        let job = match &row.notification_job_id {
            Some(id) => NotificationJob::get(db, id)?,
            None => None,
        };
        if let Some(reason) = delivery_stale_reason(db, &row, job.as_ref(), now)? {
            suppress(db, &mut row, reason, now)?;
            settled.push(row.id);
        }
    }
    Ok(settled)
}

enum Claim {
    Done(Value),
    Send { chat: i64, message: String, buttons: Vec<Vec<Button>>, session: Option<String>, recap: Option<Recap> },
}

/// The Sunday recap: sent with its effect, pinned in place of last week's.
struct Recap {
    effect: Option<String>,
    unpin: Option<i64>,
}

/// Check route, authority and staleness, then commit SENDING. Nothing goes out unless this says so.
fn claim(db: &Connection, delivery_id: &str, now: Ts) -> Result<Claim> {
    let Some(mut row) = NotificationDelivery::get(db, delivery_id)? else {
        crate::bail!("DELIVERY_NOT_FOUND", "Unknown notification delivery")
    };
    if let Some(settings) = RuntimeSettings::get(db, 1)?
        && (!settings.enabled || settings.recipient != row.recipient)
    {
        crate::bail!("RUNTIME_PAUSED", "Delivery authority paused or owner mismatch");
    }
    if row.status != DeliveryStatus::Pending {
        return Ok(Claim::Done(delivery_data(&row)));
    }
    let job = match &row.notification_job_id {
        Some(id) => NotificationJob::get(db, id)?,
        None => None,
    };
    if let Some(reason) = delivery_stale_reason(db, &row, job.as_ref(), now)? {
        suppress(db, &mut row, reason, now)?;
        return Ok(Claim::Done(delivery_data(&row)));
    }
    row.status = DeliveryStatus::Sending;
    row.handled_at = Some(now);
    row.update(db)?;
    let event = match &row.agent_event_id {
        Some(id) => AgentEvent::get(db, id)?,
        None => None,
    };
    let recap = match event.as_ref().filter(|e| e.r#type == "planning.weekly_recap") {
        Some(event) => Some(Recap {
            effect: event.payload_json["effect"].as_str().map(String::from),
            unpin: NotificationDelivery::first(
                db,
                "WHERE status = 'SENT' AND id != ?1 AND agent_event_id IN (SELECT id FROM agent_event WHERE type = 'planning.weekly_recap') ORDER BY created_at DESC",
                [&row.id],
            )?
            .and_then(|d| d.external_message_id?.parse().ok()),
        }),
        None => None,
    };
    let no_show = event.filter(|e| e.r#type == "planning.no_show");
    let session = match (&job, &no_show) {
        (Some(job), _) => job.planned_session_id.clone(),
        (None, Some(event)) => event.payload_json["session_id"].as_str().map(String::from),
        _ => None,
    };
    let buttons = match (&job, &session) {
        (Some(job), Some(id)) if job.kind == JobKind::SessionStart => vec![start_button(id)],
        (None, Some(id)) => no_show_buttons(db, id, now)?,
        _ => vec![],
    };
    let chat = row
        .recipient
        .parse()
        .map_err(|_| Error::domain("DELIVERY_ROUTE_MISMATCH", "Recipient is not a Telegram user id"))?;
    let message = row.message.clone();
    Ok(Claim::Send { chat, message, buttons, session, recap })
}

/// Starts the workout in one tap (handled by the coach, no model).
fn start_button(session_id: &str) -> Vec<Button> {
    let id: String = session_id.chars().take(8).collect();
    vec![Button { text: "▶️ Start workout".into(), data: format!("gc:begin:{id}") }]
}

/// Start, or hand skip/move to the agent as if the owner had typed it: those are decisions.
fn no_show_buttons(db: &Connection, session_id: &str, now: Ts) -> Result<Vec<Vec<Button>>> {
    let name = PlannedSession::get(db, session_id)?
        .and_then(|s| s.plan("template").and_then(|t| t.get("name")).and_then(Value::as_str).map(String::from));
    let name = name.unwrap_or_else(|| "workout".into());
    let mut choices = Vec::new();
    for (label, value) in [("Skip", format!("Skip today's {name}")), ("Move", format!("Move today's {name}"))] {
        let id = new_id()[..8].to_string();
        AgentButton { id: id.clone(), label: label.into(), value, created_at: now }.insert(db)?;
        choices.push(Button { text: label.into(), data: format!("btn:{id}") });
    }
    Ok(vec![start_button(session_id), choices])
}

/// Send one PENDING delivery. Returns its data; an ambiguous send error (network, timeout, 5xx)
/// leaves it UNKNOWN and returns TELEGRAM_DELIVERY_UNKNOWN. Definitive 4xx rejections were not
/// sent: 429/401/404 return the row to PENDING, 403 cancels and acknowledges, and other 4xx (e.g.
/// 400) cancel without acknowledging while recording a `notifications.delivery_failed` open issue.
pub async fn deliver(db_path: &Path, tg: &dyn Telegram, delivery_id: &str, now: Ts) -> Result<Value> {
    let id = delivery_id.to_string();
    let (chat, message, buttons, session, recap) = match in_tx(db_path, move |db| claim(db, &id, now)).await? {
        Claim::Done(data) => return Ok(data),
        Claim::Send { chat, message, buttons, session, recap } => (chat, message, buttons, session, recap),
    };
    let has_buttons = !buttons.is_empty();
    let id = delivery_id.to_string();
    let effect = recap.as_ref().and_then(|r| r.effect.as_deref());
    match tg.send(chat, &message, None, &buttons, effect).await {
        Err(error) => match error.telegram_status() {
            Some(429 | 401 | 404) => {
                tracing::warn!(
                    "delivery {delivery_id} deferred (status={:?}, retry_after={:?}): {error}",
                    error.telegram_status(),
                    error.retry_after()
                );
                in_tx(db_path, move |db| {
                    db.execute(
                        "UPDATE notification_delivery SET status = 'PENDING', handled_at = NULL WHERE id = ?1 AND status = 'SENDING'",
                        [&id],
                    )?;
                    Ok(())
                })
                .await?;
                Err(error)
            }
            Some(status) if (400..500).contains(&status) => {
                let blocked = status == 403;
                tracing::warn!(
                    "delivery {delivery_id} {} ({status}): {error}",
                    if blocked { "blocked" } else { "rejected" }
                );
                let err_msg = error.to_string();
                in_tx(db_path, move |db| {
                    if let Some(mut row) = NotificationDelivery::get(db, &id)?
                        && row.status == DeliveryStatus::Sending
                    {
                        row.status = DeliveryStatus::Cancelled;
                        row.handled_at = Some(now);
                        row.update(db)?;
                        // Only acknowledge on 403; for other 4xx the owner never saw the message.
                        if blocked {
                            acknowledge_delivery_event(db, &row, now)?;
                        }
                        let event =
                            if blocked { "notifications.delivery_blocked" } else { "notifications.delivery_failed" };
                        emit(db, event, now, json!({"delivery_id": row.id, "status": status, "error": err_msg}))?;
                    }
                    Ok(())
                })
                .await?;
                Err(error)
            }
            _ => {
                tracing::warn!("delivery {delivery_id} outcome unknown: {error}");
                in_tx(db_path, move |db| {
                    db.execute("UPDATE notification_delivery SET status = 'UNKNOWN' WHERE id = ?1 AND status = 'SENDING'", [&id])?;
                    emit(db, "notifications.delivery_unknown", now, json!({"delivery_id": id, "instruction": "Check Telegram before explicitly resolving; do not auto-retry."})).map(drop)
                })
                .await?;
                crate::bail!(
                    "TELEGRAM_DELIVERY_UNKNOWN",
                    "Delivery outcome unknown; inspect Telegram, then resolve it. No automatic resend."
                )
            }
        },
        Ok(message_id) => {
            let (data, replaced) = in_tx(db_path, move |db| {
                db.execute("UPDATE notification_delivery SET status = 'SENT', external_message_id = ?2 WHERE id = ?1 AND status = 'SENDING'", [&id, &message_id.to_string()])?;
                let row = NotificationDelivery::get(db, &id)?.expect("claimed row");
                acknowledge_delivery_event(db, &row, now)?;
                emit(db, "notifications.sent", now, json!({"delivery_id": id, "message_id": message_id.to_string()}))?;
                // A session keeps one message in the chat: each step replaces the one before.
                let replaced = match &session {
                    Some(session) => retire(db, "meta_json ->> 'session_id' = ?1 AND meta_json ->> 'removed' IS NULL", session, "removed")?,
                    None => vec![],
                };
                let meta = json!({"kind": "delivery", "delivery_id": id, "session_id": session, "buttons": has_buttons});
                ChatMessage::new(now, ChatRole::Bot, row.message.clone(), Some(message_id), meta).insert(db)?;
                Ok((delivery_data(&row), replaced))
            })
            .await?;
            for old in replaced {
                if let Err(e) = tg.remove(chat, old).await
                    && !crate::telegram::is_gone(&e)
                {
                    tracing::warn!("old session message {old} not removed: {e}");
                }
            }
            if let Some(recap) = recap {
                // The week's plan stays one tap away at the top of the chat. Pin first, so a failed pin
                // leaves last week's in place.
                match tg.pin(chat, message_id, true).await {
                    Err(e) => tracing::warn!("weekly recap not pinned: {e}"),
                    Ok(()) => {
                        if let Some(old) = recap.unpin {
                            let _ = tg.pin(chat, old, false).await;
                        }
                    }
                }
            }
            Ok(data)
        }
    }
}

/// Flag matching session messages (`removed` or `settled`) and return their Telegram ids.
fn retire(db: &Connection, filter: &str, arg: impl rusqlite::ToSql, flag: &str) -> Result<Vec<i64>> {
    let rows = ChatMessage::select(db, &format!("WHERE telegram_message_id IS NOT NULL AND {filter}"), [arg])?;
    for row in &rows {
        db.execute(
            &format!("UPDATE chat_message SET meta_json = json_set(meta_json, '$.{flag}', json('true')) WHERE id = ?1"),
            [row.id],
        )?;
    }
    Ok(rows.iter().filter_map(|r| r.telegram_message_id).collect())
}

/// Once a session can't be started anymore (started, skipped, cancelled, missed on an earlier day), its
/// message drops its buttons, so the chat never offers a choice that no longer applies.
pub async fn settle_session_messages(db_path: &Path, tg: &dyn Telegram, chat: i64, now: Ts) -> Result<()> {
    let done = in_tx(db_path, move |db| {
        let live =
            "meta_json ->> 'buttons' = 1 AND meta_json ->> 'removed' IS NULL AND meta_json ->> 'settled' IS NULL";
        let mut done = Vec::new();
        for row in ChatMessage::select(db, &format!("WHERE telegram_message_id IS NOT NULL AND {live}"), [])? {
            let session =
                row.meta_json["session_id"].as_str().map(|id| PlannedSession::get(db, id)).transpose()?.flatten();
            if session.map(|s| workout::startable(db, &s, now)).transpose()? != Some(true) {
                done.extend(retire(db, "id = ?1", row.id, "settled")?);
            }
        }
        Ok(done)
    })
    .await?;
    for message in done {
        // A no-op edit: a tap already cleared them.
        if let Err(e) = tg.edit_buttons(chat, message, &vec![]).await
            && !crate::telegram::is_gone(&e)
            && !crate::telegram::is_noop(&e)
        {
            tracing::warn!("buttons of session message {message} not cleared: {e}");
        }
    }
    Ok(())
}

/// The owner's answer about an ambiguous delivery: `sent` closes it, `not-sent` queues it again (the
/// claim still drops it if it no longer applies).
pub fn resolve_delivery(db: &Connection, delivery_id: &str, sent: bool, now: Ts) -> Result<Value> {
    let Some(mut row) = NotificationDelivery::get(db, delivery_id)? else {
        crate::bail!("DELIVERY_NOT_FOUND", "Unknown notification delivery")
    };
    if !matches!(row.status, DeliveryStatus::Unknown | DeliveryStatus::Sending) {
        crate::bail!("INVALID_DELIVERY_RESOLUTION", "Resolve only ambiguous delivery with sent or not-sent");
    }
    row.status = if sent { DeliveryStatus::Sent } else { DeliveryStatus::Pending };
    row.handled_at = Some(now);
    row.update(db)?;
    // The owner answered the open question either way; left open it sat in the agent's open issues.
    close_unknown_question(db, &row.id, now)?;
    if sent {
        acknowledge_delivery_event(db, &row, now)?;
    }
    let outcome = if sent { "sent" } else { "not-sent" };
    emit(
        db,
        "notifications.delivery_resolved",
        now,
        json!({"delivery_id": row.id, "outcome": outcome, "source": "operator_confirmation"}),
    )?;
    Ok(delivery_data(&row))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::telegram::coach::tests::{Call, FakeTelegram};

    fn now() -> Ts {
        Ts::parse("2026-10-12T10:00:00Z", None).unwrap()
    }

    fn briefing(db: &Connection, at: Ts) -> String {
        let event = emit(db, "test.message", at, json!({})).unwrap();
        prepare_event_message(db, &event.id, "Moved Push to 14:30.", at, "42").unwrap()["id"].as_str().unwrap().into()
    }

    struct RejectingTelegram(u16, Option<u64>, &'static str);
    #[async_trait::async_trait]
    impl Telegram for RejectingTelegram {
        async fn send(
            &self,
            _: i64,
            _: &str,
            _: Option<&Path>,
            _: &crate::telegram::Keyboard,
            _: Option<&str>,
        ) -> Result<i64> {
            Err(Error::telegram("sendMessage", self.0, self.2, self.1))
        }
        async fn edit(&self, _: i64, _: i64, _: &str, _: &crate::telegram::Keyboard, _: bool) -> Result<()> {
            Ok(())
        }
        async fn edit_buttons(&self, _: i64, _: i64, _: &crate::telegram::Keyboard) -> Result<()> {
            Ok(())
        }
        async fn remove(&self, _: i64, _: i64) -> Result<()> {
            Ok(())
        }
        async fn pin(&self, _: i64, _: i64, _: bool) -> Result<()> {
            Ok(())
        }
        async fn react(&self, _: i64, _: i64, _: Option<&str>) -> Result<()> {
            Ok(())
        }
        async fn typing(&self, _: i64) -> Result<()> {
            Ok(())
        }
        async fn answer_callback(&self, _: &str, _: Option<&str>) -> Result<()> {
            Ok(())
        }
        async fn updates(&self, _: i64, _: u64) -> Result<Vec<crate::telegram::Update>> {
            Ok(vec![])
        }
        async fn download(&self, _: &str) -> Result<Vec<u8>> {
            Ok(vec![])
        }
    }

    #[tokio::test]
    async fn exactly_once_delivery_crash_safety_and_staleness() {
        let (path, db) = crate::db::test::file();
        let id = briefing(&db, now());
        let event = NotificationDelivery::get(&db, &id).unwrap().unwrap().agent_event_id.unwrap();
        assert_eq!(prepare_event_message(&db, &event, "Moved Push to 14:30.", now(), "42").unwrap()["id"], id.as_str());
        let tg = FakeTelegram::new();
        assert_eq!(deliver(&path, tg.as_ref(), &id, now()).await.unwrap()["status"], "SENT");
        assert_eq!(deliver(&path, tg.as_ref(), &id, now().mins(1)).await.unwrap()["status"], "SENT");
        assert_eq!(tg.calls().len(), 1);
        assert!(matches!(&tg.calls()[0], Call::Send(t, _) if t == "Moved Push to 14:30."));
        assert!(AgentEvent::get(&db, &event).unwrap().unwrap().handled_at.is_some());

        // Crash after claim (SENDING) never auto-resends; expired delivery (>24h) cancels.
        let sending = briefing(&db, now());
        db.execute("UPDATE notification_delivery SET status = 'SENDING' WHERE id = ?1", [&sending]).unwrap();
        assert_eq!(deliver(&path, tg.as_ref(), &sending, now().mins(5)).await.unwrap()["status"], "SENDING");
        let expired = briefing(&db, now());
        assert_eq!(
            deliver(&path, tg.as_ref(), &expired, now().mins(24 * 60 + 1)).await.unwrap()["status"],
            "CANCELLED"
        );
        assert_eq!(tg.calls().len(), 1);
    }

    #[tokio::test]
    async fn unknown_delivery_never_resends_until_resolved_or_expired() {
        let open_unknown = |db: &Connection| {
            AgentEvent::first(db, "WHERE type = 'notifications.delivery_unknown' AND handled_at IS NULL", [])
                .unwrap()
                .is_some()
        };
        let (path, db) = crate::db::test::file();
        let id = briefing(&db, now());
        drop(db);
        let fail = Arc::new(FakeTelegram { fail_send: true, ..Arc::into_inner(FakeTelegram::new()).unwrap() });
        assert_eq!(deliver(&path, fail.as_ref(), &id, now()).await.unwrap_err().code(), "TELEGRAM_DELIVERY_UNKNOWN");
        let db = crate::db::open(&path).unwrap();
        assert_eq!(NotificationDelivery::get(&db, &id).unwrap().unwrap().status, DeliveryStatus::Unknown);
        assert!(open_unknown(&db));

        // Second attempt reports UNKNOWN without sending; timely settle keeps it open.
        let ok = FakeTelegram::new();
        assert_eq!(deliver(&path, ok.as_ref(), &id, now()).await.unwrap()["status"], "UNKNOWN");
        assert!(ok.calls().is_empty());
        assert!(settle_unknown(&db, "42", now().mins(5)).unwrap().is_empty());

        // Explicit not-sent resolution closes the question, requeues, and sends once.
        resolve_delivery(&db, &id, false, now()).unwrap();
        assert!(!open_unknown(&db));
        let data = deliver(&path, ok.as_ref(), &id, now()).await.unwrap();
        assert_eq!((data["status"].as_str(), data["external_message_id"].as_str()), (Some("SENT"), Some("100")));
        assert_eq!(ok.calls().len(), 1);

        // Expired UNKNOWN delivery closes itself without asking the owner.
        let stale = briefing(&db, now());
        drop(db);
        assert_eq!(deliver(&path, fail.as_ref(), &stale, now()).await.unwrap_err().code(), "TELEGRAM_DELIVERY_UNKNOWN");
        let db = crate::db::open(&path).unwrap();
        assert_eq!(settle_unknown(&db, "42", now().mins(24 * 60 + 1)).unwrap(), vec![stale.clone()]);
        assert_eq!(NotificationDelivery::get(&db, &stale).unwrap().unwrap().status, DeliveryStatus::Cancelled);
        assert!(!open_unknown(&db));
    }

    #[tokio::test]
    async fn runtime_authority_enforces_pause_resume_and_owner_match() {
        let (path, db) = crate::db::test::file();
        assert_eq!(runtime_authority(&db).unwrap().state(), "not set up");
        let mut settings = RuntimeSettings { enabled: false, ..crate::db::test::authority() };
        settings.insert(&db).unwrap();
        assert_eq!(runtime_authority(&db).unwrap().state(), "paused");

        let id = briefing(&db, now());
        let tg = FakeTelegram::new();
        assert_eq!(deliver(&path, tg.as_ref(), &id, now()).await.unwrap_err().code(), "RUNTIME_PAUSED");
        assert_eq!(NotificationDelivery::get(&db, &id).unwrap().unwrap().status, DeliveryStatus::Pending);

        // Wrong recipient still blocked even when enabled; matching owner delivers once.
        (settings.enabled, settings.recipient) = (true, "99".into());
        settings.update(&db).unwrap();
        assert_eq!(deliver(&path, tg.as_ref(), &id, now()).await.unwrap_err().code(), "RUNTIME_PAUSED");
        assert!(tg.calls().is_empty());

        settings.recipient = "42".into();
        settings.update(&db).unwrap();
        assert_eq!(runtime_authority(&db).unwrap().state(), "on");
        assert_eq!(deliver(&path, tg.as_ref(), &id, now()).await.unwrap()["status"], "SENT");
        assert_eq!(tg.calls().len(), 1);
    }

    #[tokio::test]
    async fn failed_send_http_classification_and_retry_backoff() {
        let (path, _) = crate::db::test::file();
        let attempt = |status: u16, retry: Option<u64>, msg: &'static str| {
            let p = path.clone();
            async move {
                let db = crate::db::open(&p).unwrap();
                let id = briefing(&db, now());
                let ev = NotificationDelivery::get(&db, &id).unwrap().unwrap().agent_event_id.unwrap();
                drop(db);
                let err = deliver(&p, &RejectingTelegram(status, retry, msg), &id, now()).await.unwrap_err();
                let db = crate::db::open(&p).unwrap();
                let row = NotificationDelivery::get(&db, &id).unwrap().unwrap();
                let handled = AgentEvent::get(&db, &ev).unwrap().unwrap().handled_at.is_some();
                (err, row, handled)
            }
        };

        // 429 preserves retry_after and requeues PENDING; 401 also stays PENDING.
        let (e429, r429, _) = attempt(429, Some(30), "Too Many Requests").await;
        assert_eq!((e429.telegram_status(), e429.retry_after()), (Some(429), Some(30)));
        assert_eq!((r429.status, r429.handled_at.is_none()), (DeliveryStatus::Pending, true));
        let (e401, r401, _) = attempt(401, None, "Unauthorized").await;
        assert_eq!((e401.telegram_status(), r401.status), (Some(401), DeliveryStatus::Pending));

        // 403 cancels and acknowledges without an open issue; 400 cancels without acking and opens delivery_failed.
        let (e403, r403, h403) = attempt(403, None, "Forbidden").await;
        assert_eq!((e403.telegram_status(), r403.status, h403), (Some(403), DeliveryStatus::Cancelled, true));
        let db = crate::db::open(&path).unwrap();
        assert!(crate::domain::events::open_issues(&db, Ts::now()).unwrap().is_empty());
        drop(db);
        let (e400, r400, h400) = attempt(400, None, "Bad Request").await;
        assert_eq!((e400.telegram_status(), r400.status, h400), (Some(400), DeliveryStatus::Cancelled, false));
        let db = crate::db::open(&path).unwrap();
        assert!(
            crate::domain::events::open_issues(&db, Ts::now())
                .unwrap()
                .iter()
                .any(|e| e.r#type == "notifications.delivery_failed")
        );
        drop(db);

        // 500 is ambiguous -> TELEGRAM_DELIVERY_UNKNOWN + UNKNOWN status + open delivery_unknown event.
        let (e500, r500, _) = attempt(500, None, "Internal Server Error").await;
        assert_eq!((e500.code(), r500.status), ("TELEGRAM_DELIVERY_UNKNOWN", DeliveryStatus::Unknown));
        let db = crate::db::open(&path).unwrap();
        assert!(AgentEvent::first(&db, "WHERE type = 'notifications.delivery_unknown'", []).unwrap().is_some());
    }
}
