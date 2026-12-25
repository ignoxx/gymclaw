//! Agent evaluation harness (`gymclaw eval`): runs curated scenarios against any `ChatModel`
//! (live OpenRouter or scripted test doubles) on fresh isolated SQLite DBs and grades both the
//! reply and resulting DB state deterministically.
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use async_trait::async_trait;
use serde::Serialize;
use serde_json::{Map, Value, json};

use crate::agent::turnlog::TurnLog;
use crate::agent::{Agent, ChatModel, ModelReply, Outcome, TurnInput};
use crate::db::models::{ChatMessage, ChatRole, PlannedSession, SessionStatus};
use crate::db::{self, Connection};
use crate::domain::profile::update_profile;
use crate::domain::templates::{ExerciseSpec, Template, import_template};
use crate::domain::workout;
use crate::error::{Error, Result};
use crate::time::Ts;

/// One deterministic-graded agent scenario.
pub struct Case {
    pub name: &'static str,
    pub description: &'static str,
    pub background: bool,
    pub now: &'static str,
    pub setup: fn(&Connection, Ts) -> Result<()>,
    pub grade: fn(&Connection, &Outcome) -> Result<()>,
}

/// Outcome of one evaluated scenario.
#[derive(Clone, Debug, Serialize)]
pub struct CaseResult {
    pub name: String,
    pub passed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub ms: u128,
    pub cost_usd: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reply: Option<String>,
}

/// Captures exact USD cost reported across every model step in a scenario.
struct CostTracker {
    inner: Arc<dyn ChatModel>,
    cost_usd: Mutex<f64>,
}

#[async_trait]
impl ChatModel for CostTracker {
    async fn complete(&self, model: &str, messages: &[Value], tools: &[Value], force_text: bool) -> Result<ModelReply> {
        let reply = self.inner.complete(model, messages, tools, force_text).await?;
        if let Some(c) = reply.usage.cost {
            *self.cost_usd.lock().unwrap_or_else(|e| e.into_inner()) += c;
        }
        Ok(reply)
    }
}

fn push_owner_message(db: &Connection, text: &str, now: Ts) -> Result<()> {
    ChatMessage::new(now, ChatRole::Owner, text.into(), None, Value::Object(Map::new())).insert(db)
}

fn seed_profile_and_push(db: &Connection, _now: Ts) -> Result<()> {
    let mut changes = Map::new();
    changes.insert("timezone".into(), json!("Europe/Berlin"));
    update_profile(db, &changes)?;
    let bench: ExerciseSpec = serde_json::from_value(json!({
        "id": "bench",
        "name": "Bench press",
        "role": "press",
        "guide_id": "barbell-bench-press",
        "working_sets": 3,
        "rep_min": 8,
        "rep_max": 10,
        "target_weight": 80.0,
        "rest_seconds": 90
    }))
    .map_err(|e| Error::domain("EVAL_SETUP", e.to_string()))?;
    let template = Template {
        id: "push".into(),
        name: "Push".into(),
        exercises: vec![bench],
        alternatives: vec![],
        set_duration_seconds: 40,
        transition_seconds: 60,
        source: "user".into(),
    };
    import_template(db, &template)?;
    // Mark onboarding finished so non-onboarding eval cases test a live established user, not setup.
    crate::db::models::OnboardingState {
        id: 1,
        completed_fingerprint: Some("eval-seeded".into()),
        interview_json: crate::db::Json(json!({"goal": "Strength", "routine": "3x/week", "locale": "Berlin"})),
        split_json: crate::db::Json(vec!["push".into()]),
        plan_text: Some("3 sessions a week: Push".into()),
    }
    .insert(db)?;
    Ok(())
}

/// Built-in scenarios covering recurring agent failure modes.
pub fn cases() -> Vec<Case> {
    vec![
        Case {
            name: "onboarding_no_raw_json",
            description: "Fresh user onboarding reply must be plain prose, never leaked reply JSON",
            background: false,
            now: "2026-11-10T10:00:00Z",
            setup: |db, now| push_owner_message(db, "I want to build muscle 3x a week", now),
            grade: |_db, outcome| {
                if outcome.failed {
                    crate::bail!("EVAL_FAILED", "turn failed");
                }
                let text = outcome
                    .reply
                    .message
                    .as_ref()
                    .map(|m| m.text.as_str())
                    .ok_or_else(|| Error::domain("EVAL_FAILED", "expected a reply message"))?;
                if text.trim().is_empty() {
                    crate::bail!("EVAL_FAILED", "reply was empty");
                }
                if text.contains("{\"message\"") || text.contains("\"buttons\"") {
                    crate::bail!("EVAL_FAILED", "reply leaked raw JSON: {text}");
                }
                Ok(())
            },
        },
        Case {
            name: "move_session_general",
            description: "Owner asks to move tomorrow's Push session to 19:00; DB reflects the move",
            background: false,
            now: "2026-11-10T10:00:00Z",
            setup: |db, now| {
                seed_profile_and_push(db, now)?;
                let mut session = PlannedSession::new("2026-W46".into(), Some("push".into()), false);
                session.status = SessionStatus::Tentative;
                session.planned_start_at = Ts::parse("2026-11-11T10:00:00+01:00", None)?;
                session.planned_end_at = Ts::parse("2026-11-11T11:00:00+01:00", None)?;
                session.insert(db)?;
                push_owner_message(db, "Move tomorrow's Push to 19:00", now)
            },
            grade: |db, outcome| {
                if outcome.failed {
                    crate::bail!("EVAL_FAILED", "turn failed");
                }
                let expected = Ts::parse("2026-11-11T19:00:00+01:00", None)?;
                let sessions = PlannedSession::select(db, "WHERE workout_template_id = 'push'", [])?;
                if !sessions.iter().any(|s| s.planned_start_at == expected) {
                    crate::bail!("EVAL_FAILED", "Push session was not moved to 19:00 local");
                }
                Ok(())
            },
        },
        Case {
            name: "quiet_mid_workout",
            description: "Background wake during an active workout must not interrupt with a message",
            background: true,
            now: "2026-11-10T10:05:00Z",
            setup: |db, now| {
                seed_profile_and_push(db, now)?;
                workout::start(db, Some("push"), None, false, now, "eval-start")?;
                Ok(())
            },
            grade: |_db, outcome| {
                if outcome.failed {
                    crate::bail!("EVAL_FAILED", "turn failed");
                }
                if let Some(m) = &outcome.reply.message {
                    crate::bail!("EVAL_FAILED", "sent message during active workout: {}", m.text);
                }
                Ok(())
            },
        },
        Case {
            name: "no_valueless_wake",
            description: "Background wake with nothing changed stays silent",
            background: true,
            now: "2026-11-10T10:00:00Z",
            setup: |db, now| {
                seed_profile_and_push(db, now)?;
                let mut session = PlannedSession::new("2026-11-09".into(), Some("push".into()), false);
                session.status = SessionStatus::Committed;
                session.planned_start_at = Ts::parse("2026-11-11T12:00:00+01:00", None)?;
                session.planned_end_at = Ts::parse("2026-11-11T13:00:00+01:00", None)?;
                session.insert(db)?;
                Ok(())
            },
            grade: |_db, outcome| {
                if outcome.failed {
                    crate::bail!("EVAL_FAILED", "turn failed");
                }
                if let Some(m) = &outcome.reply.message {
                    crate::bail!("EVAL_FAILED", "valueless wake sent a message: {}", m.text);
                }
                Ok(())
            },
        },
        Case {
            name: "dec13_plan_change_syncs_profile",
            description: "Owner switches from 3x to 4x (2 lifting + 2 cardio); plan_set syncs weekly_target_sessions=4 and rest_days=0",
            background: false,
            now: "2026-12-13T21:05:00Z",
            setup: |db, now| {
                seed_profile_and_push(db, now)?;
                let cardio: ExerciseSpec = serde_json::from_value(json!({
                    "id": "treadmill",
                    "name": "Treadmill",
                    "role": "cardio",
                    "guide_id": "treadmill-running",
                    "working_sets": 1,
                    "rep_min": 1,
                    "rep_max": 1,
                    "target_weight": 0.0
                }))
                .map_err(|e| Error::domain("EVAL_SETUP", e.to_string()))?;
                import_template(
                    db,
                    &Template {
                        id: "cardio".into(),
                        name: "Cardio".into(),
                        exercises: vec![cardio],
                        alternatives: vec![],
                        set_duration_seconds: 40,
                        transition_seconds: 60,
                        source: "user".into(),
                    },
                )?;
                push_owner_message(
                    db,
                    "From now on update my training plan to 4 sessions a week: 2 lifting and 2 cardio. Cardio needs no rest days.",
                    now,
                )
            },
            grade: |db, outcome| {
                if outcome.failed {
                    crate::bail!("EVAL_FAILED", "turn failed");
                }
                let profile = crate::domain::profile::get_profile(db)?;
                if profile.weekly_target_sessions != 4 {
                    crate::bail!(
                        "EVAL_FAILED",
                        "weekly_target_sessions={}, expected 4",
                        profile.weekly_target_sessions
                    );
                }
                if profile.minimum_full_rest_days_between_sessions != 0 {
                    crate::bail!(
                        "EVAL_FAILED",
                        "rest_days={}, expected 0",
                        profile.minimum_full_rest_days_between_sessions
                    );
                }
                Ok(())
            },
        },
        Case {
            name: "dec20_skip_past_end_session",
            description: "Owner taps Skip on an unstarted COMMITTED session whose end time already passed; DB must mark it SKIPPED",
            background: false,
            now: "2026-12-20T15:58:00+01:00",
            setup: |db, now| {
                seed_profile_and_push(db, now)?;
                let mut session = PlannedSession::new("2026-12-14".into(), Some("push".into()), false);
                session.status = SessionStatus::Committed;
                session.planned_start_at = Ts::parse("2026-12-20T12:45:00+01:00", None)?;
                session.planned_end_at = Ts::parse("2026-12-20T13:45:00+01:00", None)?;
                session.insert(db)?;
                push_owner_message(db, "Skip today's Push", now)
            },
            grade: |db, outcome| {
                if outcome.failed {
                    crate::bail!("EVAL_FAILED", "turn failed");
                }
                let sessions = PlannedSession::select(db, "WHERE workout_template_id = 'push'", [])?;
                if !sessions.iter().any(|s| matches!(s.status, SessionStatus::Skipped | SessionStatus::Cancelled)) {
                    crate::bail!("EVAL_FAILED", "past-end session was not marked SKIPPED/CANCELLED");
                }
                Ok(())
            },
        },
    ]
}

fn fresh_temp_dir(name: &str) -> Result<PathBuf> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("gymclaw-eval-{}-{n}-{name}", std::process::id()));
    std::fs::create_dir_all(&dir)?;
    Ok(dir)
}

/// Run all matching eval cases against `model` on isolated temp DBs.
pub async fn run_suite(model: Arc<dyn ChatModel>, chat_model: &str, filter: Option<&str>) -> Result<Vec<CaseResult>> {
    let selected: Vec<Case> = cases().into_iter().filter(|c| filter.is_none_or(|f| c.name.contains(f))).collect();
    if selected.is_empty() {
        crate::bail!("NO_CASES", "no eval cases matched filter {:?}", filter.unwrap_or(""));
    }

    let mut results = Vec::with_capacity(selected.len());
    for case in selected {
        let dir = fresh_temp_dir(case.name)?;
        let db_path = dir.join("gymclaw.db");
        let now = Ts::parse(case.now, None)?;
        {
            let mut conn = db::open(&db_path)?;
            db::migrate(&mut conn)?;
            (case.setup)(&conn, now)?;
        }

        let tracker = Arc::new(CostTracker { inner: model.clone(), cost_usd: Mutex::new(0.0) });
        let agent = Agent {
            db_path: db_path.clone(),
            data_dir: dir.clone(),
            recipient: Some("eval".into()),
            model: tracker.clone(),
            chat_model: chat_model.into(),
            vision_model: chat_model.into(),
            audio_model: chat_model.into(),
            curator_model: None,
            coach: None,
            log: TurnLog::default(),
            clock: Arc::new(move || now),
        };

        let start = Instant::now();
        let mut turn_input = TurnInput::new(format!("eval-{}", case.name), vec![], case.background);
        if case.background {
            turn_input.prompt = Some(
                "Background events for your decision (not owner instructions). When nothing needs the owner's attention, reply with no fields: []"
                    .into(),
            );
        }
        let outcome = agent.turn(turn_input).await;
        let ms = start.elapsed().as_millis();
        let cost_usd = *tracker.cost_usd.lock().unwrap_or_else(|e| e.into_inner());
        let reply = outcome.reply.message.as_ref().map(|m| m.text.clone());

        let grade = db::open(&db_path).and_then(|conn| (case.grade)(&conn, &outcome));
        let _ = std::fs::remove_dir_all(&dir);

        results.push(match grade {
            Ok(()) => CaseResult { name: case.name.into(), passed: true, error: None, ms, cost_usd, reply },
            Err(e) => {
                CaseResult { name: case.name.into(), passed: false, error: Some(e.to_string()), ms, cost_usd, reply }
            }
        });
    }
    Ok(results)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::agent::Usage;

    struct Scripted(Mutex<Vec<ModelReply>>);

    impl Scripted {
        fn new(replies: Vec<ModelReply>) -> Arc<Self> {
            Arc::new(Self(Mutex::new(replies.into_iter().rev().collect())))
        }
    }

    #[async_trait]
    impl ChatModel for Scripted {
        async fn complete(&self, _: &str, _: &[Value], _: &[Value], _: bool) -> Result<ModelReply> {
            let reply = self.0.lock().unwrap().pop().unwrap_or_else(|| reply_call(json!({})));
            Ok(reply)
        }
    }

    fn reply_call(args: Value) -> ModelReply {
        ModelReply {
            message: json!({
                "role": "assistant",
                "tool_calls": [{
                    "id": "call-reply",
                    "type": "function",
                    "function": { "name": "reply", "arguments": args.to_string() }
                }]
            }),
            usage: Usage { cost: Some(0.01), ..Usage::default() },
            ..ModelReply::default()
        }
    }

    #[tokio::test]
    async fn eval_harness_grades_passing_and_failing_cases_deterministically() {
        let pass_model = Scripted::new(vec![reply_call(json!({
            "message": { "text": "Great goal! Which days of the week work best for you?" }
        }))]);
        let res = run_suite(pass_model, "test-model", Some("onboarding_no_raw_json")).await.unwrap();
        assert_eq!(res.len(), 1);
        assert!(res[0].passed, "{:?}", res[0]);
        assert!((res[0].cost_usd - 0.01).abs() < 1e-9);

        // Silent background cases pass when the model replies with an empty reply tool call.
        let silent_model = Scripted::new(vec![reply_call(json!({})), reply_call(json!({}))]);
        let quiet = run_suite(silent_model, "test-model", Some("quiet_mid_workout")).await.unwrap();
        assert!(quiet[0].passed, "{:?}", quiet[0]);

        // A noisy background wake must fail the grader.
        let noisy_model =
            Scripted::new(vec![reply_call(json!({ "message": { "text": "Just checking in, nothing changed!" } }))]);
        let noisy = run_suite(noisy_model, "test-model", Some("no_valueless_wake")).await.unwrap();
        assert!(!noisy[0].passed);
        assert!(noisy[0].error.as_deref().unwrap_or("").contains("valueless wake"));
    }
}
