//! Planning tools: the week, sessions, profile, availability, crowd and events.
use jiff::civil::Date;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Map, Value, json};

use super::{Ctx, Listed, Tool, ToolDef, def};
use crate::db::models::{BlockKind, PlannedSession, SessionStatus};
use crate::domain::calendar::{get_week, week_of};
use crate::domain::profile::{get_profile, update_profile};
use crate::domain::{availability, crowd, personal_calendar, replanning, scheduling};
use crate::error::Result;
use crate::providers::http::Net;
use crate::time::Ts;

pub fn tools() -> Vec<ToolDef> {
    vec![
        def::<GetWeek>(),
        def::<SessionCreate>(),
        def::<SessionUpdate>(),
        def::<WeekSet>(),
        def::<PlanWeek>(),
        def::<ProfileUpdate>(),
        def::<Availability>(),
        def::<Crowd>(),
        def::<PersonalCalendar>(),
        def::<AvailabilityAdd>(),
        def::<AvailabilityRemove>(),
        def::<PersonalCalendarConnect>(),
        def::<PersonalCalendarStatus>(),
        def::<PersonalCalendarDisconnect>(),
        def::<CrowdFeedback>(),
        def::<CrowdStatus>(),
        def::<CrowdForecast>(),
    ]
}

/// The Monday of the week containing `day` (default: today, owner-local).
fn monday_of(cx: &Ctx, day: &Option<String>) -> Result<Date> {
    let tz = get_profile(cx.db)?.tz();
    Ok(match day {
        Some(d) => week_of(Ts(super::date(d)?.to_zoned(tz.clone())?.timestamp()), &tz),
        None => week_of(cx.now, &tz),
    })
}

/// Full session id from an id or a unique prefix (≥ 6 chars), so short ids from the state work.
fn session_id(cx: &Ctx, id: &str) -> Result<String> {
    let id = id.trim();
    if PlannedSession::get(cx.db, id)?.is_some() || id.len() < 6 {
        return Ok(id.to_string());
    }
    let matches = PlannedSession::select(cx.db, "WHERE id LIKE ?1 || '%' LIMIT 2", [id])?;
    match matches.as_slice() {
        [one] => Ok(one.id.clone()),
        [] => crate::bail!("SESSION_NOT_FOUND", "No session with id {id}"),
        _ => crate::bail!("SESSION_AMBIGUOUS", "Several sessions start with {id}; use the full id"),
    }
}

#[derive(Deserialize, JsonSchema)]
pub struct GetWeek {
    /// Any date in the week (YYYY-MM-DD). Default: this week.
    #[serde(default)]
    pub day: Option<String>,
}

impl Tool for GetWeek {
    const NAME: &'static str = "get_week";
    const DESCRIPTION: &'static str = "All planned sessions of a week (any status) with times, workout and crowd forecast, plus personal calendar busy blocks.";

    fn run(self, cx: &mut Ctx) -> Result<Value> {
        let week = monday_of(cx, &self.day)?;
        let mut data = get_week(cx.db, week)?;
        let tz = get_profile(cx.db)?.tz();
        let start = Ts(week.to_zoned(tz.clone())?.timestamp());
        let end = start + jiff::SignedDuration::from_hours(7 * 24);
        let busy: Vec<Value> = crate::domain::calendar_busy::busy_intervals(cx.db, start, end)?
            .into_iter()
            .map(|b| json!({"start": b.start, "end": b.end}))
            .collect();
        data["busy"] = json!(busy);
        Ok(data)
    }
}

/// Scheduling statuses editable via session tools (`STARTED` and `COMPLETED` belong to `workout` tools).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum EditableSessionStatus {
    Tentative,
    Committed,
    Cancelled,
    Skipped,
    Missed,
}

impl From<EditableSessionStatus> for SessionStatus {
    fn from(s: EditableSessionStatus) -> Self {
        match s {
            EditableSessionStatus::Tentative => SessionStatus::Tentative,
            EditableSessionStatus::Committed => SessionStatus::Committed,
            EditableSessionStatus::Cancelled => SessionStatus::Cancelled,
            EditableSessionStatus::Skipped => SessionStatus::Skipped,
            EditableSessionStatus::Missed => SessionStatus::Missed,
        }
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SessionFields {
    /// Exact start, owner-local unless an offset is supplied.
    pub start: Option<String>,
    /// Exact end. Default: preserve duration.
    pub end: Option<String>,
    /// A real workout template id.
    pub template_id: Option<String>,
    /// Scheduling status only (use `workout` to start/complete). CANCELLED calls it off; SKIPPED/MISSED are history.
    pub status: Option<EditableSessionStatus>,
}

impl SessionFields {
    fn patch(self, cx: &Ctx) -> Result<replanning::SessionPatch> {
        Ok(replanning::SessionPatch {
            start: cx.local_opt(&self.start)?,
            end: cx.local_opt(&self.end)?,
            template_id: self.template_id,
            status: self.status.map(Into::into),
        })
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SessionCreate {
    /// Exact start, owner-local unless an offset is supplied, e.g. "2026-10-25T09:00".
    pub start: String,
    /// A real workout template id, e.g. "push" (the workout_template table).
    pub template_id: String,
    /// Exact end. Default: start + the profile's workout duration.
    pub end: Option<String>,
    /// Default: COMMITTED within 48h, otherwise TENTATIVE.
    pub status: Option<EditableSessionStatus>,
}

impl Tool for SessionCreate {
    const NAME: &'static str = "session_create";
    const DESCRIPTION: &'static str =
        "Create one upcoming session (locks it and schedules reminders; rule breaks return warnings).";

    fn run(self, cx: &mut Ctx) -> Result<Value> {
        let fields = SessionFields {
            start: Some(self.start),
            end: self.end,
            template_id: Some(self.template_id),
            status: self.status,
        };
        replanning::edit_session(cx.db, None, fields.patch(cx)?, cx.now, &cx.request_id)
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SessionUpdate {
    /// planned_session.id from sql_query or get_week; a unique prefix works.
    pub session_id: String,
    /// Change any combination in one call. Omitted fields stay as saved.
    pub fields: SessionFields,
}

impl Tool for SessionUpdate {
    const NAME: &'static str = "session_update";
    const DESCRIPTION: &'static str = "Edit one session's time, template, or status (CANCELLED/SKIPPED/COMMITTED). Rescheduling a missed/skipped session creates a make-up session. Report warnings.";

    fn run(self, cx: &mut Ctx) -> Result<Value> {
        let id = session_id(cx, &self.session_id)?;
        replanning::edit_session(cx.db, Some(&id), self.fields.patch(cx)?, cx.now, &cx.request_id)
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WeekSlot {
    /// Exact start, owner-local unless an offset is supplied, e.g. "2026-12-15T12:45".
    pub start: String,
    /// A real workout template id, e.g. "push", "pull", "legs", "cardio".
    pub template_id: String,
    /// Optional exact end. Default: start + preferred workout minutes.
    #[serde(default)]
    pub end: Option<String>,
    /// Optional status (default TENTATIVE, or COMMITTED within 48h).
    #[serde(default)]
    pub status: Option<EditableSessionStatus>,
}

fn default_true() -> bool {
    true
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WeekSet {
    /// Any date in the target week (YYYY-MM-DD).
    pub day: String,
    /// The complete desired upcoming sessions for that week.
    pub sessions: Vec<WeekSlot>,
    /// Cancel existing open unstarted slots in that week before creating the new ones (default true).
    #[serde(default = "default_true")]
    pub replace_open: bool,
}

impl Tool for WeekSet {
    const NAME: &'static str = "week_set";
    const DESCRIPTION: &'static str = "Set a week's upcoming sessions atomically (replaces unlocked open slots when `replace_open` is true; returns warnings).";

    fn run(self, cx: &mut Ctx) -> Result<Value> {
        let week = monday_of(cx, &Some(self.day))?;
        let week_str = week.to_string();
        let intent = json!({"week": week_str, "replace_open": self.replace_open, "sessions": self.sessions.len()});
        let patches: Vec<replanning::SessionPatch> = self
            .sessions
            .into_iter()
            .map(|slot| {
                SessionFields {
                    start: Some(slot.start),
                    end: slot.end,
                    template_id: Some(slot.template_id),
                    status: slot.status,
                }
                .patch(cx)
            })
            .collect::<Result<_>>()?;
        let replace_open = self.replace_open;
        let now = cx.now;
        let req_id = cx.request_id.clone();
        // Whole week_set runs inside one idempotent mutation so retries never wipe newly created slots.
        crate::domain::core::mutate(cx.db, "planning.week_set", &req_id, intent, now, || {
            if replace_open {
                let open = PlannedSession::select(
                    cx.db,
                    "WHERE week_id = ?1 AND status IN ('TENTATIVE', 'COMMITTED') AND planned_end_at > ?2 AND NOT user_locked ORDER BY planned_start_at",
                    (&week_str, now),
                )?;
                for mut s in open {
                    let trained = crate::db::models::WorkoutSession::first(
                        cx.db,
                        "WHERE planned_session_id = ?1 AND started_at IS NOT NULL",
                        [&s.id],
                    )?
                    .is_some();
                    if !trained {
                        replanning::retire_session(cx.db, &mut s, SessionStatus::Cancelled, now)?;
                    }
                }
            }
            let mut warnings = Vec::new();
            for (idx, patch) in patches.into_iter().enumerate() {
                let res = replanning::edit_session(cx.db, None, patch, now, &format!("{req_id}:slot-{idx}"))?;
                if let Some(ws) = res.pointer("/data/warnings").and_then(Value::as_array) {
                    warnings.extend(ws.iter().filter_map(Value::as_str).map(String::from));
                }
            }
            replanning::commit_upcoming(cx.db, now)?;
            let mut data = get_week(cx.db, week)?;
            data["warnings"] = json!(warnings);
            Ok(data)
        })
    }
}

#[derive(Deserialize, JsonSchema)]
pub struct PlanWeek {
    /// Any date in the week (YYYY-MM-DD).
    pub day: String,
    /// Only when the owner wants this workout in every new slot. Default: the default rotation; then give each slot its workout.
    pub template_id: Option<String>,
}

impl Tool for PlanWeek {
    const LISTED: Listed = Listed::Never;
    const NAME: &'static str = "plan_week";
    const DESCRIPTION: &'static str =
        "Fill a week with sessions around the existing ones (normally automatic on Sundays and in the rolling plan).";

    fn run(self, cx: &mut Ctx) -> Result<Value> {
        let week = monday_of(cx, &Some(self.day))?;
        let result = crate::domain::core::mutate(
            cx.db,
            "planning.agent_week_planned",
            &cx.request_id,
            json!({"week": week.to_string(), "template_id": self.template_id}),
            cx.now,
            || {
                let rotate = self.template_id.is_none();
                let template = match self.template_id {
                    Some(id) => Some(id),
                    None => crate::runtime::outbox::runtime_authority(cx.db)?.template_id,
                };
                let draft = scheduling::draft_week(cx.db, week, cx.now, None, None, template.as_deref(), rotate, &[])?;
                // The agent placed these, like a session it creates: lock them.
                for id in &draft.created {
                    if let Some(mut session) = PlannedSession::get(cx.db, id)? {
                        session.user_locked = true;
                        session.save(cx.db)?;
                    }
                }
                let mut data = get_week(cx.db, week)?;
                data["created_count"] = json!(draft.created.len());
                data["minimum_met"] = json!(draft.minimum_met);
                data["shortfall"] = json!(draft.shortfall);
                Ok(data)
            },
        )?;
        Ok(result["data"].clone())
    }
}

#[derive(Deserialize, JsonSchema)]
pub struct ProfileUpdate {
    /// Profile fields to change, e.g. {"weekly_target_sessions": 4, "latest_workout_finish": "21:00"}.
    pub changes: Map<String, Value>,
}

impl Tool for ProfileUpdate {
    const NAME: &'static str = "profile_update";
    const DESCRIPTION: &'static str = "Change profile fields (validated as a whole). `session_reminders` takes any subset of [\"get_ready\", \"leave\", \"start\", \"no_show\"]. Existing sessions stay saved; `warnings` lists conflicts for you to resolve with session_update.";

    fn run(self, cx: &mut Ctx) -> Result<Value> {
        let mut data = serde_json::to_value(update_profile(cx.db, &self.changes)?)?;
        replanning::commit_upcoming(cx.db, cx.now)?;
        let weeks = availability::affected_weeks(cx.db, cx.now)?;
        data["warnings"] = json!(replanning::inspect_weeks(cx.db, &weeks, cx.now)?);
        Ok(data)
    }
}

#[derive(Deserialize, JsonSchema)]
pub struct AvailabilityAdd {
    pub kind: BlockKind,
    /// Local start (default now). Or `from_date` (YYYY-MM-DD).
    #[serde(default)]
    pub start: Option<String>,
    #[serde(default)]
    pub from_date: Option<String>,
    /// Exclusive local end. Or `through` (inclusive YYYY-MM-DD).
    #[serde(default)]
    pub end: Option<String>,
    #[serde(default)]
    pub through: Option<String>,
    /// Cancel open sessions in window (default true).
    #[serde(default = "default_true")]
    pub cancel_sessions: bool,
}

impl Tool for AvailabilityAdd {
    const LISTED: Listed = Listed::Never;
    const NAME: &'static str = "availability_add";
    const DESCRIPTION: &'static str = "Pause for travel/sick/holidays: stops reminders and cancels open sessions in that window by default. Starting a workout still works and auto-lifts the pause.";

    fn run(self, cx: &mut Ctx) -> Result<Value> {
        if self.start.is_some() && self.from_date.is_some() || self.end.is_some() && self.through.is_some() {
            crate::bail!("INVALID_ARGUMENTS", "Use either start/from_date and either end/through");
        }
        let tz = get_profile(cx.db)?.tz();
        let midnight = |d: Date| -> Result<Ts> { Ok(Ts(d.to_zoned(tz.clone())?.timestamp())) };
        let start = match (&self.start, &self.from_date) {
            (Some(s), _) => cx.local(s)?,
            (None, Some(d)) => midnight(super::date(d)?)?,
            (None, None) => cx.now,
        };
        let end = match (&self.end, &self.through) {
            (Some(e), _) => cx.local(e)?,
            (None, Some(d)) => midnight(super::date(d)?.tomorrow()?)?,
            (None, None) => crate::bail!("INVALID_ARGUMENTS", "Missing end or inclusive through"),
        };
        availability::add(cx.db, start, end, self.kind, self.cancel_sessions, cx.now, &cx.request_id)
    }
}

#[derive(Deserialize, JsonSchema)]
pub struct AvailabilityRemove {
    pub block_id: String,
}

impl Tool for AvailabilityRemove {
    const LISTED: Listed = Listed::Never;
    const NAME: &'static str = "availability_remove";
    const DESCRIPTION: &'static str = "Remove an away/sick/busy block; planning around it resumes.";

    fn run(self, cx: &mut Ctx) -> Result<Value> {
        availability::retract(cx.db, &self.block_id, cx.now, &cx.request_id)
    }
}

#[derive(Deserialize, JsonSchema)]
pub struct CrowdFeedback {
    pub workout_id: String,
    /// EMPTY, FINE ("a few"), BUSY or PACKED.
    pub rating: String,
}

impl Tool for CrowdFeedback {
    const LISTED: Listed = Listed::Never;
    const NAME: &'static str = "crowd_feedback";
    const DESCRIPTION: &'static str =
        "Record how busy the gym felt during a workout. Future crowd estimates learn from it.";

    fn run(self, cx: &mut Ctx) -> Result<Value> {
        crowd::record_feedback(cx.db, &self.workout_id, &self.rating, cx.now, &cx.request_id)
    }
}

#[derive(Deserialize, JsonSchema)]
pub struct CrowdStatus {}

impl Tool for CrowdStatus {
    const LISTED: Listed = Listed::Never;
    const NAME: &'static str = "crowd_status";
    const DESCRIPTION: &'static str = "Whether gym check-in data is flowing, and source health.";

    fn run(self, cx: &mut Ctx) -> Result<Value> {
        Ok(
            json!({"polling": crowd::polling_health(cx.db, cx.now)?, "sources": crowd::source_health(cx.db, cx.now)?["sources"]}),
        )
    }
}

#[derive(Deserialize, JsonSchema)]
pub struct CrowdForecast {
    /// When (owner-local unless offset). Default: now.
    #[serde(default)]
    pub at: Option<String>,
}

impl Tool for CrowdForecast {
    const LISTED: Listed = Listed::Never;
    const NAME: &'static str = "crowd_forecast";
    const DESCRIPTION: &'static str = "Expected crowd at a time: typical check-ins and the owner's felt crowd (Empty/A few/Busy/Packed) with confidence.";

    fn run(self, cx: &mut Ctx) -> Result<Value> {
        let at = cx.local_opt(&self.at)?.unwrap_or(cx.now);
        let model = crowd::CrowdModel::new(cx.db, cx.now)?;
        Ok(json!({"forecast": model.forecast(at), "prediction": model.predict(at).json}))
    }
}

#[derive(Deserialize, JsonSchema)]
pub struct PersonalCalendarConnect {
    /// The owner's published calendar link (webcal:// or https://, e.g. iCloud "Public Calendar").
    pub url: String,
}

impl Tool for PersonalCalendarConnect {
    const LISTED: Listed = Listed::Never;
    const NAME: &'static str = "personal_calendar_connect";
    const DESCRIPTION: &'static str = "Use the owner's personal calendar feed as read-only busy time. Fetches it now and reports affected sessions. Never repeat the URL back.";

    fn run(self, cx: &mut Ctx) -> Result<Value> {
        personal_calendar::connect(cx.db, &self.url, cx.now, &Net::new()?)
    }
}

#[derive(Deserialize, JsonSchema)]
pub struct PersonalCalendarStatus {}

impl Tool for PersonalCalendarStatus {
    const LISTED: Listed = Listed::Never;
    const NAME: &'static str = "personal_calendar_status";
    const DESCRIPTION: &'static str =
        "Whether a personal calendar feed is connected, its host, last fetch and blocker count.";

    fn run(self, cx: &mut Ctx) -> Result<Value> {
        personal_calendar::status(cx.db)
    }
}

#[derive(Deserialize, JsonSchema)]
pub struct PersonalCalendarDisconnect {}

impl Tool for PersonalCalendarDisconnect {
    const LISTED: Listed = Listed::Never;
    const NAME: &'static str = "personal_calendar_disconnect";
    const DESCRIPTION: &'static str =
        "Stop using the personal calendar feed; its blockers are dropped; existing sessions stay saved.";

    fn run(self, cx: &mut Ctx) -> Result<Value> {
        personal_calendar::disconnect(cx.db, cx.now)
    }
}

super::action_tool!(
    pub enum Availability,
    "availability",
    "Pause for travel/sick/holidays (cancels open sessions & reminders; starting a workout auto-resumes) or remove a pause.",
    { Add(AvailabilityAdd), Remove(AvailabilityRemove) }
);

super::action_tool!(
    pub enum Crowd,
    "crowd",
    "Record felt crowd feedback, check gym check-in polling health, or forecast expected crowd at a time.",
    { Feedback(CrowdFeedback), Status(CrowdStatus), Forecast(CrowdForecast) }
);

super::action_tool!(
    pub enum PersonalCalendar,
    "personal_calendar",
    "Connect, inspect or disconnect the owner's read-only personal ICS calendar feed (busy time only; never repeat the URL back).",
    { Connect(PersonalCalendarConnect), Status(PersonalCalendarStatus), Disconnect(PersonalCalendarDisconnect) }
);

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::db::Connection;
    use crate::domain::events;
    use crate::domain::templates::{Template, import_template};
    use crate::domain::weekly::weekly_plan;

    fn ts(text: &str) -> Ts {
        Ts::parse(text, None).unwrap()
    }

    fn sunday() -> Ts {
        ts("2026-10-11T17:00:00+00:00")
    }

    fn call(db: &Connection, tool: &str, args: Value, now: Ts, request_id: &str) -> Result<Value> {
        let dir = std::env::temp_dir();
        crate::tools::call(&mut Ctx::test(db, now, request_id, &dir), tool, args)
    }

    #[test]
    fn week_set_is_idempotent_on_retry_and_preserves_locked_slots() {
        let db = crate::db::test::with_short_template();
        let legs: Template = serde_json::from_value(json!({
            "id": "legs", "name": "Legs",
            "exercises": [{"id": "squat", "name": "Squat", "role": "squat", "target_weight": 100}]
        }))
        .unwrap();
        import_template(&db, &legs).unwrap();

        // Owner pins Tuesday 14:00 Legs (user_locked = true).
        let locked = call(
            &db,
            "session_create",
            json!({"start": "2026-10-13T14:00", "template_id": "legs"}),
            sunday(),
            "pin-tue",
        )
        .unwrap();
        let locked_id = locked["data"]["session"]["id"].as_str().unwrap().to_string();

        // Agent plans the week with week_set; a retry with the same request_id must return cached
        // results and NEVER cancel the newly created sessions.
        let args = json!({
            "day": "2026-10-12",
            "sessions": [
                {"start": "2026-10-14T12:00", "template_id": "short"},
                {"start": "2026-10-16T12:00", "template_id": "short"}
            ]
        });
        let first = call(&db, "week_set", args.clone(), sunday(), "sun-1").unwrap();
        let retry = call(&db, "week_set", args, sunday(), "sun-1").unwrap();
        assert_eq!(first, retry);
        let active: Vec<PlannedSession> =
            PlannedSession::select(&db, "WHERE week_id = '2026-10-12' AND status != 'CANCELLED'", []).unwrap();
        assert_eq!(active.len(), 3, "locked Tue + 2 new week_set slots must all remain active");
        assert!(active.iter().any(|s| s.id == locked_id), "owner-locked session must survive replace_open");
    }

    #[test]
    fn session_edits_reconcile_reminders_and_allow_past_end_skip() {
        let db = crate::db::test::with_short_template();
        let created = call(
            &db,
            "session_create",
            json!({"start": "2026-10-13T12:00", "template_id": "short"}),
            sunday(),
            "create",
        )
        .unwrap();
        let id = created["data"]["session"]["id"].as_str().unwrap();
        let jobs: i64 = db
            .query_row(
                "SELECT count(*) FROM notification_job WHERE planned_session_id = ?1 AND status = 'PENDING'",
                [id],
                |r| r.get(0),
            )
            .unwrap();
        assert!(jobs > 0);

        // Two hours after planned_end_at (still COMMITTED before midnight miss), SKIPPED must succeed.
        let after_end = ts("2026-10-13T15:00:00+02:00");
        let skipped = call(
            &db,
            "session_update",
            json!({"session_id": id, "fields": {"status": "SKIPPED"}}),
            after_end,
            "skip-late",
        )
        .unwrap();
        assert_eq!(skipped["data"]["session"]["status"], "SKIPPED");
        let remaining: i64 = db
            .query_row(
                "SELECT count(*) FROM notification_job WHERE planned_session_id = ?1 AND status = 'PENDING'",
                [id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(remaining, 0);

        // STARTED and COMPLETED belong to workout tools, never session_create/session_update.
        let bad = call(
            &db,
            "session_create",
            json!({"start": "2026-10-14T12:00", "template_id": "short", "status": "STARTED"}),
            sunday(),
            "bad-started",
        )
        .unwrap_err();
        assert_eq!(bad.code(), "INVALID_ARGUMENTS");
        let direct = replanning::edit_session(
            &db,
            None,
            replanning::SessionPatch {
                start: Some(sunday().mins(24 * 60)),
                end: None,
                template_id: Some("short".into()),
                status: Some(SessionStatus::Started),
            },
            sunday(),
            "bad-direct",
        )
        .unwrap_err();
        assert_eq!(direct.code(), "STATUS_OWNED_BY_WORKOUT");

        // Crowd feedback can be updated in place instead of failing with CROWD_FEEDBACK_EXISTS.
        let started = crate::domain::workout::start(&db, Some("short"), None, false, sunday(), "w-start").unwrap();
        let wid = started["data"]["workout_id"].as_str().unwrap();
        call(
            &db,
            "crowd",
            json!({"action": "feedback", "workout_id": wid, "rating": "FINE"}),
            sunday().mins(10),
            "cf1",
        )
        .unwrap();
        let updated = call(
            &db,
            "crowd",
            json!({"action": "feedback", "workout_id": wid, "rating": "PACKED"}),
            sunday().mins(20),
            "cf2",
        )
        .unwrap();
        assert_eq!(updated["data"]["rating"], "PACKED");
        assert_eq!(updated["data"]["updated"], true);
    }

    #[test]
    fn profile_window_change_reports_conflicts_and_dedupes_wake_events() {
        let db = crate::db::test::with_short_template();
        let before = weekly_plan(&db, "short", sunday()).unwrap()["plan"]["sessions"].as_array().unwrap().clone();
        let updated =
            call(&db, "profile_update", json!({"changes": {"earliest_workout_start": "11:00"}}), sunday(), "p")
                .unwrap();
        assert!(!updated["warnings"].as_array().unwrap().is_empty());
        for row in before {
            assert_eq!(
                PlannedSession::get(&db, row["id"].as_str().unwrap()).unwrap().unwrap().planned_start_at.iso(),
                row["start"]
            );
        }
        for event in events::wake_pending(&db).unwrap() {
            events::ack(&db, event["id"].as_str().unwrap(), sunday()).unwrap();
        }
        call(&db, "profile_update", json!({"changes": {"earliest_workout_start": "11:00"}}), sunday(), "p2").unwrap();
        assert!(events::wake_pending(&db).unwrap().is_empty());
    }
}
