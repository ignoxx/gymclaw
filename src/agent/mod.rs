//! The conversational agent: one turn = context from the DB, a tool loop over OpenRouter, and exactly
//! one outcome (reply text with optional buttons or exercise picture, a reaction, or silence).
//!
//! Tools are `tools::all()` plus `reply`, the turn's final answer. Each tool call runs in its own DB
//! transaction on the blocking pool; errors go back to
//! the model as `Error::to_json()`. Coach views a tool produced are rendered after the commit.
pub mod context;
pub mod eval;
pub mod failure;
pub mod media;
pub mod openrouter;
pub mod turnlog;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use regex::Regex;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::domain::extensions::{GapSource, Lesson, REFLECT_AFTER};
use crate::error::{Error, Result};
use crate::runtime::{blocking, in_tx};
use crate::telegram::Media;
use crate::telegram::coach::Coach;
use crate::time::Ts;
use crate::tools::{self, Effect};
use failure::{FailureState, diagnose, format_failure};
use turnlog::{TurnLog, clean, redact, scrub, sha};

/// Model round trips with tool calls per turn before the model must answer. Counted per round trip,
/// not per call: 7 parallel catalog searches and 3 template imports are 2 steps (2026-11-21: counted
/// per call, that plan import hit the cap and the owner got "I got stuck").
pub const STEP_CAP: usize = 12;
/// Tool calls per turn, however they are batched, before the model must answer.
pub const MAX_TOOL_CALLS: usize = 40;
/// Wall time for a whole turn.
pub const DEADLINE: Duration = Duration::from_secs(300);
/// Longest tool result the model gets back (chars); more is cut with a marker.
const MAX_RESULT: usize = 12_000;
const REPLY: &str = "reply";

#[derive(Clone, Debug, Default)]
pub struct Usage {
    pub input: Option<u64>,
    pub output: Option<u64>,
    pub reasoning: Option<u64>,
    pub cache_read: Option<u64>,
    /// Exact cost reported by the provider (OpenRouter `usage.cost`, in USD/credits), when present.
    pub cost: Option<f64>,
}

/// One assistant message from the model.
#[derive(Clone, Debug, Default)]
pub struct ModelReply {
    /// OpenAI-format assistant message (`content`, `tool_calls`).
    pub message: Value,
    pub finish_reason: Option<String>,
    pub usage: Usage,
    pub provider: Option<String>,
    /// OpenRouter's generation id: `GET /api/v1/generation?id=…` gives the exact cost.
    pub generation_id: Option<String>,
    /// Request settings as sent (model, max_tokens, reasoning, tool_choice, provider, cache_control).
    pub settings: Value,
    pub ms: u128,
    pub ttfb_ms: u128,
    pub req_bytes: usize,
    pub res_bytes: usize,
}

#[async_trait]
pub trait ChatModel: Send + Sync {
    /// `force_text`: no more tool calls, answer now.
    async fn complete(&self, model: &str, messages: &[Value], tools: &[Value], force_text: bool) -> Result<ModelReply>;
}

#[derive(Clone, Debug, PartialEq, Deserialize, JsonSchema)]
pub struct ReplyButton {
    /// Short label, e.g. "13:00".
    pub label: String,
    /// What the owner "says" by tapping it, as a plain request: "Move Push to 13:00".
    pub value: String,
}

/// A message to the owner. Buttons hang under its text, so there are no buttons without text.
#[derive(Clone, Debug, PartialEq, Deserialize, JsonSchema)]
pub struct Message {
    /// What the owner reads (Markdown: **bold**, `code`). Introduces the buttons when there are any.
    pub text: String,
    /// Choices as buttons under the text, one row each (at most 8).
    #[serde(default)]
    pub buttons: Vec<ReplyButton>,
    /// Catalog guide_ids to show as one picture (at most 12), e.g. alternatives or a template's
    /// exercises. The text becomes its caption.
    #[serde(default)]
    pub exercises: Vec<String>,
    /// The rendered picture of `exercises`, set by the agent loop.
    #[serde(skip)]
    pub photo: Option<PathBuf>,
}

/// The `reply` tool: how a turn ends. Unknown fields are an error, so a misplaced `text` or
/// `buttons` goes back to the model instead of becoming silence.
#[derive(Clone, Debug, Default, PartialEq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Reply {
    /// The message to send. Omit to send none.
    pub message: Option<Message>,
    /// One emoji reaction on the owner's message instead of (or with) a message, e.g. 👍 or 👌.
    pub react: Option<String>,
}

impl Reply {
    fn text(text: String) -> Self {
        Reply { message: Some(Message { text, buttons: vec![], exercises: vec![], photo: None }), react: None }
    }
}

/// `reply` arguments with `message` given as a string read as the message it means: a JSON object
/// in a string is that object, other text is the message's text. 2026-11-21: the model sent
/// `{"message": "{\"text\": …}"}` twice in one turn, each a wasted round trip; later the same with a
/// stray trailing `}`, which was sent to the owner as raw JSON. A string that starts like an object
/// but isn't one is left as is, so `Reply` rejects it and the model fixes it.
fn unstring_message(mut args: Value) -> Value {
    if let Some(text) = args.get("message").and_then(Value::as_str) {
        if text.trim_start().starts_with('{') {
            if let Some(object) = leading_object(text) {
                args["message"] = object;
            }
        } else {
            args["message"] = json!({"text": text});
        }
    }
    args
}

/// The JSON object `text` starts with, ignoring anything after it (a stray `}`).
fn leading_object(text: &str) -> Option<Value> {
    match serde_json::Deserializer::from_str(text.trim()).into_iter::<Value>().next()? {
        Ok(object @ Value::Object(_)) => Some(object),
        _ => None,
    }
}

/// The words in reply JSON written as text (`{"text": …}`, `{"buttons": …, "text": …}`,
/// `{"message": …}`, `{"react": …}`), or "" when unreadable. None for ordinary text.
fn leaked_reply(text: &str) -> Option<String> {
    let text = text.trim();
    if !text.starts_with('{') {
        return None;
    }
    let Some(object) = leading_object(text) else {
        // Broken JSON that looks like a reply payload (e.g. `{"text": broken`).
        return (text.contains("\"text\"") || text.contains("\"message\"")).then(String::new);
    };
    let map = object.as_object()?;
    if !["text", "message", "react"].iter().any(|k| map.contains_key(*k)) {
        return None;
    }
    let unwrapped = unstring_message(object);
    let words = unwrapped.pointer("/message/text").or_else(|| unwrapped.get("text")).and_then(Value::as_str);
    Some(words.unwrap_or_default().to_string())
}

/// How a turn ended. A failure is a reply with the sanitized line.
#[derive(Clone, Debug, PartialEq)]
pub struct Outcome {
    pub reply: Reply,
    pub failed: bool,
    pub run_id: String,
    /// Wake events this turn saw (open issues, `raised` results). Settled once its reply is delivered;
    /// empty when the turn failed, so they stay pending.
    pub settles: Vec<String>,
    /// What the turn's tool calls saved, one line each ("session_update {…}"), sessions named as they
    /// were before the call. Stored with the reply so later turns see what was done, not only what was said.
    pub actions: Vec<String>,
}

/// What a turn answers.
pub struct TurnInput {
    /// Idempotency prefix for this turn's tool calls: `tg-<message id>` or `tg-cb:<callback id>`.
    pub key: String,
    /// Photos/documents from this turn (owner messages are already in `chat_message`).
    pub images: Vec<Media>,
    /// Woken by background events, not by the owner: notes to itself ("nothing to report") are dropped.
    pub background: bool,
    /// Ephemeral user-role prompt for background/event turns (sent to the model without polluting `chat_message`).
    pub prompt: Option<String>,
    /// Lightweight scheduled trigger turn: minimal prompt, no full chat history, tiny tool subset.
    pub scoped_trigger: bool,
}

impl TurnInput {
    /// Standard turn input with no ephemeral prompt or trigger scoping.
    pub fn new(key: impl Into<String>, images: Vec<Media>, background: bool) -> TurnInput {
        TurnInput { key: key.into(), images, background, prompt: None, scoped_trigger: false }
    }
}

pub struct Agent {
    pub db_path: PathBuf,
    pub data_dir: PathBuf,
    pub recipient: Option<String>,
    pub model: Arc<dyn ChatModel>,
    pub chat_model: String,
    pub vision_model: String,
    /// Transcribes voice notes (`openrouter::transcribe`).
    pub audio_model: String,
    /// Optional model for silent post-turn memory curation (`None` disables the background curator, e.g. in unit tests).
    pub curator_model: Option<String>,
    pub coach: Option<Arc<Coach>>,
    pub log: TurnLog,
    /// Time source (tests pin it).
    pub clock: Arc<dyn Fn() -> Ts + Send + Sync>,
}

/// Tool definitions in OpenAI format, `reply` last: the tools the model is offered (see `tools::Listed`).
pub fn tool_specs(setup_done: bool) -> Vec<Value> {
    let mut specs: Vec<Value> = tools::all()
        .iter()
        .filter(|t| match t.listed {
            tools::Listed::Always => true,
            tools::Listed::Never => false,
            tools::Listed::InSetup => !setup_done,
        })
        .map(|t| json!({"type": "function", "function": {"name": t.name, "description": t.description, "parameters": (t.schema)()}}))
        .collect();
    specs.push(json!({"type": "function", "function": {"name": REPLY, "description": "Finish the turn: what the owner gets. Call it once, last. With no fields the owner gets nothing.", "parameters": tools::schema::<Reply>()}}));
    specs
}

/// Minimal tool set for scoped `extension.trigger` turns.
fn trigger_tool_specs() -> Vec<Value> {
    const ALLOWED: [&str; 2] = ["get_week", "workout"];
    let mut specs: Vec<Value> = tools::all()
        .iter()
        .filter(|t| ALLOWED.contains(&t.name))
        .map(|t| json!({"type": "function", "function": {"name": t.name, "description": t.description, "parameters": (t.schema)()}}))
        .collect();
    specs.push(json!({"type": "function", "function": {"name": REPLY, "description": "Finish the turn: what the owner gets. Call it once, last. With no fields the owner gets nothing.", "parameters": tools::schema::<Reply>()}}));
    specs
}

/// Strictly memory-only tool whitelist for the silent post-turn Memory Curator (Hermes/Muse pattern).
/// Never includes `reply`, `session_*`, `week_set`, `workout`, or any user-facing/scheduling tool.
const CURATOR_TOOLS: [&str; 3] = ["note", "plan_set", "profile_update"];
const CURATOR_STEP_CAP: usize = 3;

pub fn curator_tool_specs() -> Vec<Value> {
    tools::all()
        .iter()
        .filter(|t| CURATOR_TOOLS.contains(&t.name))
        .map(|t| json!({"type": "function", "function": {"name": t.name, "description": t.description, "parameters": (t.schema)()}}))
        .collect()
}

/// Decide whether a completed owner turn should trigger the silent post-turn Memory Curator.
/// Skips turns that already wrote to memory (`note`, `plan_set`, `profile_update`) and short trivial turns.
pub fn should_curate(owner_texts: &[&str], actions: &[String], has_voice_or_reaction: bool) -> bool {
    let already_saved = actions.iter().any(|a| {
        a.starts_with("note ")
            || a.starts_with("note_add ")
            || a.starts_with("note_edit ")
            || a.starts_with("note_batch ")
            || a.starts_with("plan_set ")
            || a.starts_with("profile_update ")
    });
    if already_saved {
        return false;
    }
    if has_voice_or_reaction {
        return true;
    }
    let combined = owner_texts.join(" ");
    let trimmed = combined.trim();
    if trimmed.is_empty() {
        return false;
    }
    if trimmed.chars().count() >= 45 {
        return true;
    }
    let lower = trimmed.to_lowercase();
    const CUES: [&str; 22] = [
        "prefer", "always", "never", "want", "remember", "don't", "dont", "per week", "a week", "times", "rest day",
        "holiday", "vacation", "travel", "injur", "hurt", "pain", "plan", "cardio", "told u", "told you", "schedule",
    ];
    CUES.iter().any(|cue| lower.contains(cue))
}

/// Start of tool-call markup models write as text: `<tool_call>`, `<|tool_call|>`, `<function_call>`,
/// `<tool_calls>`, `<function=workout>`.
static CALL_MARKUP: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)<\|?(tool_calls?|function_calls?)\b|<function=").unwrap());

/// A tool call written as text instead of made (markup, or the whole message as a `{"name", "arguments"}`
/// object). Returns the text before it, or None when there is none.
fn written_tool_call(text: &str) -> Option<&str> {
    if let Some(found) = CALL_MARKUP.find(text) {
        return Some(text[..found.start()].trim());
    }
    let json: Value = serde_json::from_str(text.trim()).ok()?;
    (json.get("name").is_some() && (json.get("arguments").is_some() || json.get("parameters").is_some())).then_some("")
}

fn cut(text: String) -> String {
    if text.len() <= MAX_RESULT {
        return text;
    }
    let mut end = MAX_RESULT;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…[cut {} chars; narrow the query]", &text[..end], text.len() - end)
}

/// History prefix the model sometimes copies onto its own reply ("[Tue 14:22, sent automatically] …", "[Sun 13:46] …").
static ECHOED_PREFIX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\[(?:[^\]\n]*sent automatically|[A-Z][a-z]{2} \d{1,2}:\d{2})\]\s*").unwrap());

/// A parenthesised note to itself with an explanation: "(nothing — already asked about Pull)".
static NOTE_TO_SELF: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?is)^\((nothing|no (reply|response|message|action)|already (asked|handled|sent))\b.*\)$").unwrap()
});

/// The whole reply is a note that there's nothing to say: "No reply needed.", "Nothing to report",
/// "(background events handled — nothing to report)".
static NOTHING_TO_SAY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^\(?([^()]*\s[—–-]\s*)?(heartbeat_ok|no (reply|response|message|action) (is )?(needed|required|necessary)|nothing (to (report|say|do|add)|(needs|requires) (saying|attention|action)))[.!]?\)?$").unwrap()
});

/// The text worth sending, if any: "NO_REPLY" and text without a word in it ("", "...", "…") mean
/// silence. On a background turn so does a note to itself ("No reply needed."); to the owner the same
/// words can be a real answer.
fn clean_text(text: &str, background: bool) -> Option<String> {
    let text = ECHOED_PREFIX.replace(text.trim(), "").trim().to_string();
    let wordless = text.chars().all(|c| c.is_whitespace() || c.is_ascii_punctuation() || c == '…');
    (!wordless
        && text != "NO_REPLY"
        && !(background && (NOTHING_TO_SAY.is_match(&text) || NOTE_TO_SELF.is_match(&text))))
    .then_some(text)
}

/// Messages for the trajectory, redacted, starting at index `from` of the request. The stable system
/// prompt (part one of message 0) is replaced by its blob hash; the "Now" part stays inline.
fn trajectory(messages: &[Value], from: usize, stable_blob: &str) -> Vec<Value> {
    let mut out: Vec<Value> = messages.iter().map(redact).collect();
    if from == 0
        && let Some(stable) = out.first_mut().and_then(|m| m.pointer_mut("/content/0"))
    {
        *stable = json!({"type": "text", "blob": stable_blob});
    }
    out
}

/// Turn-log label: owner turns and background-event turns read differently in `prod turns`.
fn trigger(input: &TurnInput) -> &'static str {
    if input.background { "event" } else { "user" }
}

/// What one tool call did.
struct Ran {
    /// The JSON the model sees.
    value: Value,
    ok: bool,
    /// What it saved, one line for the history; None when it changed nothing.
    saved: Option<String>,
    /// Decision events it raised (IDs, for `Outcome::settles`): this turn answers them, no background
    /// turn repeats them.
    raised: Vec<String>,
    /// The rows it changed, for the turn log (`turnlog::changes`).
    changes: Option<Value>,
}

impl Agent {
    /// Run one tool call in its own transaction, recording the rows it changes.
    async fn tool(&self, name: &str, args: Value, request_id: String) -> Ran {
        let now = (self.clock)();
        let data_dir = self.data_dir.clone();
        let recipient = self.recipient.clone();
        let name_owned = name.to_string();
        let result = blocking(&self.db_path, move |db| {
            // The transaction holds the write lock (`db::open`), so until commit only this call adds events.
            let tx = db.transaction()?;
            // This connection is the call's own, so the recording holds exactly its writes. Best effort:
            // logging never fails a call.
            let mut session = turnlog::record(&tx).inspect_err(|e| tracing::warn!("changes not recorded: {e}")).ok();
            let mark = crate::domain::events::mark(&tx)?;
            let before = tx.total_changes();
            let described = context::name_sessions(&tx, &format!("{name_owned} {}", scrub(&args.to_string(), 400)))?;
            let mut cx = tools::Ctx { db: &tx, now, request_id, data_dir: &data_dir, recipient, effects: vec![] };
            let mut value = tools::call(&mut cx, &name_owned, args)?;
            let effects = std::mem::take(&mut cx.effects);
            let saved = (tx.total_changes() > before).then(|| {
                match value.pointer("/data/session/id").and_then(Value::as_str) {
                    // A created session: its id, so a later cancel or move of it reads as the same one.
                    Some(id) if !described.contains(&id[..8]) => format!("{described} → new session {}", &id[..8]),
                    _ => described,
                }
            });
            let raised = crate::domain::events::raised_since(&tx, mark)?;
            if !raised.is_empty() {
                let shown: Vec<Value> =
                    raised.iter().map(|e| json!({"type": e.r#type, "payload": e.payload_json})).collect();
                value = match value {
                    Value::Object(mut map) => {
                        map.insert("raised".into(), json!(shown));
                        Value::Object(map)
                    }
                    other => json!({"result": other, "raised": shown}),
                };
            }
            let changes = session.as_mut().and_then(|s| turnlog::changes(s).ok().flatten());
            drop(session);
            tx.commit()?;
            Ok((value, effects, saved, raised.into_iter().map(|e| e.id).collect(), changes))
        })
        .await;
        match result {
            Ok((value, effects, saved, raised, changes)) => {
                for Effect::Coach(view) in effects {
                    if let Some(coach) = &self.coach
                        && let Err(e) = coach.apply(&view, None, None).await
                    {
                        tracing::warn!("coach card from {name} not shown: {e}");
                    }
                }
                Ran { value, ok: true, saved, raised, changes }
            }
            Err(e) => Ran { value: e.to_json(), ok: false, saved: None, raised: vec![], changes: None },
        }
    }

    /// One turn over the chat window. Never fails: problems become a sanitized reply.
    pub async fn turn(&self, input: TurnInput) -> Outcome {
        let run_id = crate::db::new_id();
        let started = Instant::now();
        let mut state = FailureState::default();
        let mut calls_log = vec![];
        let mut settles = vec![];
        let mut actions = vec![];
        // Snapshot the owner's message that started this turn, before the model runs (the owner
        // may send more messages while we're working, e.g. "thanks"). Background turns skip this.
        let asked_text = if !input.background {
            blocking(&self.db_path, |db| {
                Ok::<String, crate::error::Error>(
                    crate::db::models::ChatMessage::first(db, "WHERE role = 'owner' ORDER BY id DESC", [])?
                        .map_or_else(String::new, |m| m.text),
                )
            })
            .await
            .unwrap_or_default()
        } else {
            String::new()
        };
        let result = tokio::time::timeout(
            DEADLINE,
            self.run(&input, &run_id, &mut state, &mut calls_log, &mut settles, &mut actions),
        )
        .await;
        let deadline = result.is_err();
        let (reply, failed, error) = match result {
            Ok(Ok(reply)) => (reply, false, None),
            Ok(Err(e)) => {
                state.error = format!("{}: {e}", e.code());
                (Reply::text(format_failure(&state)), true, Some(state.error.clone()))
            }
            Err(_) => {
                self.gap(GapSource::Deadline, &run_id, state.ran.len()).await;
                state.error = "turn deadline exceeded".into();
                (Reply::text(format_failure(&state)), true, Some(state.error.clone()))
            }
        };
        let text = reply.message.as_ref().map(|m| m.text.as_str()).unwrap_or_default();
        // Outcome labels that need no owner input: failures and steps where tools were withheld.
        let mut flags: Vec<&str> = calls_log.iter().filter_map(|c| c["forced"].as_str()).collect();
        if failed {
            flags.push(if deadline { "deadline" } else { "failed" });
        }
        flags.sort_unstable();
        flags.dedup();
        let forced = flags.iter().copied().find(|f| matches!(*f, "step_cap" | "breaker" | "deadline"));
        self.log.log(json!({
            "ev": "run_end", "run": run_id, "session": "telegram:owner", "trigger": trigger(&input), "ok": !failed,
            "error": error.map(|e| scrub(&e, 500)), "diagnosis": failed.then(|| diagnose(&state)), "ms": started.elapsed().as_millis() as u64, "calls": calls_log,
            "noReply": (reply.message.is_none() && reply.react.is_none()).then_some(true), "reply": scrub(text, 4000),
            "flags": (!flags.is_empty()).then_some(flags),
        }));
        if failed {
            settles.clear();
        }
        // A hard owner turn is worth a playbook; background and failed turns (model/network errors) aren't.
        if !input.background && !failed && (state.ran.len() >= REFLECT_AFTER || forced.is_some()) {
            let (run, tools, forced, now, asked) =
                (run_id.clone(), state.ran.clone(), forced.map(String::from), (self.clock)(), asked_text);
            let raised = blocking(&self.db_path, move |db| {
                let lesson = Lesson::Hard { forced: forced.as_deref(), tools: &tools, asked: &asked };
                crate::domain::extensions::reflect(db, &run, lesson, now)
            })
            .await;
            if let Err(e) = raised {
                tracing::warn!("reflection not raised: {e}");
            }
        }
        Outcome { reply, failed, run_id, settles, actions }
    }

    async fn run(
        &self,
        input: &TurnInput,
        run_id: &str,
        state: &mut FailureState,
        calls_log: &mut Vec<Value>,
        settles: &mut Vec<String>,
        actions: &mut Vec<String>,
    ) -> Result<Reply> {
        let now = (self.clock)();
        let scoped = input.scoped_trigger;
        let ((stable, now_state, shown), history, tz, setup_done) = in_tx(&self.db_path, move |db| {
            let sys = if scoped { context::trigger_system(db, now)? } else { context::system(db, now)? };
            let hist = if scoped { vec![] } else { context::history(db)? };
            Ok((sys, hist, crate::domain::profile::get_profile(db)?.tz(), crate::domain::onboarding::finished(db)?))
        })
        .await?;
        settles.extend(shown);
        let system = format!("{stable}{now_state}");
        let mut messages = vec![json!({"role": "system", "content": [
            {"type": "text", "text": stable}, {"type": "text", "text": now_state},
        ]})];
        let history_chars = Value::Array(history.clone()).to_string().len();
        let history_len = history.len();
        messages.extend(history);
        if let Some(ephemeral) = &input.prompt {
            messages.push(json!({"role": "user", "content": ephemeral}));
        }
        let images = media::attach(&mut messages, &input.images).await;
        let model = if images > 0 { &self.vision_model } else { &self.chat_model };
        let specs = if scoped { trigger_tool_specs() } else { tool_specs(setup_done) };
        let prompt = messages
            .iter()
            .rev()
            .find(|m| m["role"] == "user")
            .map(|m| media::text_of(&m["content"]))
            .unwrap_or_default();
        let stable_blob = self.log.blob(&json!(stable));
        self.log.log(json!({
            "ev": "llm_input", "run": run_id, "session": "telegram:owner", "trigger": trigger(input), "provider": "openrouter", "model": model,
            "commit": turnlog::COMMIT, "stableBlob": stable_blob, "toolsBlob": self.log.blob(&json!(specs)),
            "history": history_len, "historyChars": history_chars, "systemChars": system.chars().count(), "systemSha": sha(&system),
            "tools": specs.len(), "toolsChars": Value::Array(specs.clone()).to_string().len(), "images": (images > 0).then_some(images),
            "chars": prompt.chars().count(), "prompt": scrub(&prompt, 4000),
        }));

        let mut steps = 0usize;
        let mut called = 0usize;
        // Calls made this turn: how often, the error of the first run if it failed, its result if it worked.
        let mut seen: HashMap<String, (u32, Option<String>, Option<Value>)> = HashMap::new();
        // Set once the model loops on one call: the next turn must answer in text.
        let mut looping = false;
        // Messages already in the trajectory: each step logs only what was added since.
        let mut logged = 0usize;
        loop {
            let capped = steps >= STEP_CAP || called >= MAX_TOOL_CALLS;
            let force_text = capped || looping;
            let forced = force_text.then_some(if capped { "step_cap" } else { "breaker" });
            state.observed_input = true;
            let call_started = Instant::now();
            let sent = trajectory(&messages[logged..], logged, &stable_blob);
            let from = std::mem::replace(&mut logged, messages.len());
            let reply = match self.model.complete(model, &messages, &specs, force_text).await {
                Ok(r) => r,
                Err(e) => {
                    self.log.log(json!({"ev": "model_call", "run": run_id, "call": calls_log.len(), "provider": "openrouter", "model": model,
                        "ms": call_started.elapsed().as_millis() as u64, "outcome": "error", "error": scrub(&e.to_string(), 500),
                        "from": from, "messages": sent, "forced": forced}));
                    return Err(e);
                }
            };
            state.stop = reply.finish_reason.clone();
            state.output = reply.usage.output;
            state.reasoning = reply.usage.reasoning;
            let tool_calls = reply.message["tool_calls"].as_array().cloned().unwrap_or_default();
            self.log.log(json!({"ev": "model_call", "run": run_id, "call": calls_log.len(), "provider": reply.provider, "model": model,
                "ms": reply.ms as u64, "ttfbMs": reply.ttfb_ms as u64, "outcome": "completed", "reqBytes": reply.req_bytes, "resBytes": reply.res_bytes,
                "from": from, "messages": sent, "settings": reply.settings, "forced": forced,
                "message": redact(&reply.message), "generationId": reply.generation_id}));
            let usage = json!({"input": reply.usage.input, "output": reply.usage.output, "reasoning": reply.usage.reasoning, "cacheRead": reply.usage.cache_read, "cost": reply.usage.cost});
            self.log.log(
                json!({"ev": "llm_output", "run": run_id, "model": model, "usage": usage, "stop": reply.finish_reason}),
            );
            let mut call = usage.clone();
            call["stop"] = json!(reply.finish_reason);
            call["toolCalls"] = json!(tool_calls.len());
            call["forced"] = json!(forced);
            calls_log.push(call);

            let content = reply.message["content"].as_str();
            if tool_calls.is_empty() || force_text {
                if force_text {
                    self.gap(
                        if looping { GapSource::RepeatedCall } else { GapSource::StepCap },
                        run_id,
                        state.ran.len(),
                    )
                    .await;
                }
                if reply.finish_reason.as_deref() == Some("length") && content.is_none_or(|c| c.trim().is_empty()) {
                    crate::bail!("OUTPUT_LIMIT", "model stopped at the output limit");
                }
                let written = content.and_then(written_tool_call);
                if written.is_some() && !force_text {
                    // It meant to call a tool: nothing ran, so say so and let it call properly.
                    steps += 1;
                    messages.push(json!({"role": "assistant", "content": content}));
                    messages.push(json!({"role": "user", "content": "[system] That tool call was written as text, so it did not run and the owner would have seen it. Call tools as function calls, or answer the owner."}));
                    continue;
                }
                let content = written.or(content);
                let leaked = content.and_then(leaked_reply);
                if leaked.is_some() && !force_text {
                    steps += 1;
                    messages.push(json!({"role": "assistant", "content": content}));
                    messages.push(json!({"role": "user", "content": "[system] That answer was reply JSON written as text; the owner would have seen the raw JSON. Call the reply tool with message as an object, or answer in plain words."}));
                    continue;
                }
                let content = leaked.as_deref().or(content);
                if force_text && content.is_none_or(|c| c.trim().is_empty()) {
                    crate::bail!("STUCK", "step limit reached without an answer");
                }
                return Ok(content
                    .and_then(|c| clean_text(c, input.background))
                    .map_or_else(Reply::default, Reply::text));
            }
            // Text next to tool calls is narration ("Moving it now…"): it never reaches the owner.
            messages.push(json!({"role": "assistant", "content": content, "tool_calls": tool_calls}));
            steps += 1;
            called += tool_calls.len();
            let mut finished: Option<Reply> = None;
            let mut step_failed = false;
            let mut reply_msg_idx: Option<usize> = None;
            for tc in &tool_calls {
                let id = tc["id"].as_str().unwrap_or_default().to_string();
                let name = tc.pointer("/function/name").and_then(Value::as_str).unwrap_or_default().to_string();
                let raw = tc.pointer("/function/arguments").and_then(Value::as_str).unwrap_or("{}");
                let args: std::result::Result<Value, _> =
                    if raw.trim().is_empty() { Ok(json!({})) } else { serde_json::from_str(raw) };
                let started = Instant::now();
                let mut changed = None;
                let (mut result, ok) = match (name.as_str(), args) {
                    (_, Err(e)) => (
                        tools::guide(&name, Error::domain("INVALID_JSON", format!("arguments are not JSON: {e}")))
                            .to_json(),
                        false,
                    ),
                    (REPLY, Ok(args)) => match serde_json::from_value::<Reply>(unstring_message(args)) {
                        // The call it meant didn't run; the owner must not get its markup or a silent reply.
                        // Its round trip counts as a step, so a model that keeps doing it is forced to answer in text.
                        Ok(reply) if reply.message.as_ref().and_then(|m| written_tool_call(&m.text)).is_some() => {
                            (Error::domain("WRITTEN_TOOL_CALL", "The reply text contains a tool call written as text; it did not run. Make it as a function call, then reply.").to_json(), false)
                        }
                        Ok(reply) if reply.message.as_ref().and_then(|m| leaked_reply(&m.text)).is_some() => {
                            (Error::domain("INVALID_ARGUMENTS", "reply: message.text is reply JSON, which the owner would see raw. Put only the words in text and the buttons in message.buttons.").to_json(), false)
                        }
                        Ok(mut reply) => match self.picture(reply.message.as_mut()).await {
                            Ok(()) => {
                                finished = Some(reply);
                                (json!({"ok": true}), true)
                            }
                            Err(e) => (e.to_json(), false),
                        },
                        Err(e) => (Error::domain("INVALID_ARGUMENTS", format!("reply: {e}")).to_json(), false),
                    },
                    (_, Ok(args)) => {
                        let key = format!("{name} {args}");
                        let (repeats, failed, done) = seen.entry(key.clone()).or_default();
                        *repeats += 1;
                        if *repeats == 2
                            && let Some(earlier) = done.clone()
                        {
                            // A model that repeats a call that worked wants confirmation, not an error to loop on.
                            let mut replay = earlier;
                            replay["already_done"] = json!(true);
                            (replay, true)
                        } else if *repeats >= 2 {
                            looping |= *repeats >= 3;
                            let message = match failed {
                                Some(error) => format!("This exact call already failed and will fail again: {error}\nChange the arguments as described, or tell the owner what's blocking."),
                                None => "Same call with the same arguments as before; the result won't change. Use the earlier result, try something else, or reply.".into(),
                            };
                            (Error::domain("REPEATED_CALL", message).to_json(), false)
                        } else {
                            let request_id = format!("{}-{}", input.key, state.ran.len() + 1);
                            let Ran { value: result, ok, saved, raised, changes } =
                                self.tool(&name, args, request_id).await;
                            state.ran.push(if ok { name.clone() } else { format!("{name} (failed)") });
                            settles.extend(raised);
                            let wrote = saved.is_some();
                            actions.extend(saved);
                            changed = changes;
                            if let Some(entry) = seen.get_mut(&key) {
                                if ok {
                                    entry.2 = Some(result.clone());
                                } else {
                                    entry.1 =
                                        result.pointer("/error/message").and_then(Value::as_str).map(str::to_string);
                                }
                            }
                            // State changed, so other earlier calls may now give a different answer.
                            if wrote {
                                seen.retain(|k, _| *k == key);
                            }
                            (result, ok)
                        }
                    }
                };
                if name != REPLY && !ok {
                    step_failed = true;
                }
                crate::time::localize(&mut result, &tz);
                self.log_tool(
                    run_id,
                    &id,
                    &name,
                    &serde_json::from_str(raw).unwrap_or(Value::Null),
                    &result,
                    ok,
                    started,
                    changed,
                );
                if name == REPLY && ok {
                    reply_msg_idx = Some(messages.len());
                }
                messages.push(json!({"role": "tool", "tool_call_id": id, "content": cut(result.to_string())}));
            }
            // Never deliver an optimistic parallel `reply` when a sibling tool call in the same step
            // failed: force the model to see the error, recover (e.g. condense notes), or tell the truth.
            if finished.is_some() && step_failed {
                finished = None;
                if let Some(idx) = reply_msg_idx {
                    messages[idx]["content"] = json!(Error::domain(
                        "SIBLING_TOOL_FAILED",
                        "A sibling tool call in this step failed; your reply was NOT sent. Fix the failed call or tell the owner accurately what happened, then reply again.",
                    )
                    .to_json()
                    .to_string());
                }
            }
            if let Some(mut reply) = finished {
                // Silence wins over buttons: "NO_REPLY" with buttons sends nothing.
                reply.message = reply.message.and_then(|mut m| {
                    m.text = clean_text(&m.text, input.background)?;
                    m.buttons.truncate(8);
                    Some(m)
                });
                return Ok(reply);
            }
        }
    }

    /// Silent post-turn Memory Curator (Hermes `background_review` / Muse Active Memory pattern).
    /// Runs with a memory-only tool whitelist (`note`, `plan_set`, `profile_update`), never sends
    /// user-facing replies or mutates workouts/schedules, and returns any saved memory actions.
    pub async fn curate_memory(&self, key: &str, recent_exchange: &[Value]) -> Result<Vec<String>> {
        let Some(model) = self.curator_model.as_deref() else {
            return Ok(vec![]);
        };
        let started = Instant::now();
        let now = (self.clock)();
        let (system, tz) = in_tx(&self.db_path, move |db| {
            Ok((context::curator_system(db, now)?, crate::domain::profile::get_profile(db)?.tz()))
        })
        .await?;
        let specs = curator_tool_specs();
        let mut messages = vec![json!({"role": "system", "content": system})];
        messages.extend(recent_exchange.iter().cloned());
        messages.push(json!({
            "role": "user",
            "content": "[curator] Review the exchange above. Save any lasting preference, plan/frequency/rest-day change, dated exception, or correction not yet saved; otherwise call no tools and reply OK."
        }));
        let mut saved_actions = Vec::new();
        let mut step_calls = 0usize;
        for step in 0..=CURATOR_STEP_CAP {
            let force_text = step == CURATOR_STEP_CAP;
            let reply = self.model.complete(model, &messages, &specs, force_text).await?;
            let tool_calls = reply.message["tool_calls"].as_array().cloned().unwrap_or_default();
            if tool_calls.is_empty() || force_text {
                break;
            }
            messages.push(json!({
                "role": "assistant",
                "content": reply.message["content"].as_str(),
                "tool_calls": tool_calls
            }));
            for tc in &tool_calls {
                step_calls += 1;
                let id = tc["id"].as_str().unwrap_or_default();
                let name = tc.pointer("/function/name").and_then(Value::as_str).unwrap_or_default();
                let raw = tc.pointer("/function/arguments").and_then(Value::as_str).unwrap_or("{}");
                let mut result = if !CURATOR_TOOLS.contains(&name) {
                    Error::domain(
                        "TOOL_NOT_ALLOWED",
                        format!("Memory curator may only call {}; `{name}` is forbidden.", CURATOR_TOOLS.join(", ")),
                    )
                    .to_json()
                } else {
                    match serde_json::from_str::<Value>(raw) {
                        Err(e) => Error::domain("INVALID_JSON", format!("{e}")).to_json(),
                        Ok(args) => {
                            let req_id = format!("{key}-{step_calls}");
                            let ran = self.tool(name, args, req_id).await;
                            saved_actions.extend(ran.saved);
                            ran.value
                        }
                    }
                };
                crate::time::localize(&mut result, &tz);
                messages.push(json!({"role": "tool", "tool_call_id": id, "content": cut(result.to_string())}));
            }
        }
        self.log.log(json!({
            "ev": "curator_end",
            "key": key,
            "model": model,
            "ms": started.elapsed().as_millis() as u64,
            "calls": step_calls,
            "saved": saved_actions,
        }));
        Ok(saved_actions)
    }

    /// Logs a capability gap for a turn that ran out of room (step cap, deadline, repeated call), for
    /// review. Never fails the turn.
    async fn gap(&self, source: GapSource, run_id: &str, calls: usize) {
        let (run, now) = (run_id.to_string(), (self.clock)());
        let logged =
            blocking(&self.db_path, move |db| crate::domain::extensions::log_turn_gap(db, source, &run, calls, now))
                .await;
        if let Err(e) = logged {
            tracing::warn!("capability gap not logged: {e}");
        }
    }

    /// Renders the message's `exercises` into one picture. Unknown ids or a caption Telegram would
    /// reject go back to the model to fix.
    async fn picture(&self, message: Option<&mut Message>) -> Result<()> {
        let Some(message) = message.filter(|m| !m.exercises.is_empty()) else { return Ok(()) };
        if message.exercises.len() > 12 {
            crate::bail!("TOO_MANY_EXERCISES", "Show at most 12 exercises in one picture.");
        }
        if message.text.chars().count() > 1000 {
            crate::bail!(
                "CAPTION_TOO_LONG",
                "With exercises the text is the picture's caption: keep it under 1000 characters."
            );
        }
        let (mut items, mut unknown) = (vec![], vec![]);
        for id in &message.exercises {
            match crate::domain::illustrations::for_exercise(id, Some(id)) {
                Some(e) => items.push((e.name, e.telegram_png)),
                None => unknown.push(id.as_str()),
            }
        }
        if !unknown.is_empty() {
            crate::bail!(
                "EXERCISE_UNKNOWN",
                "Not catalog guide_ids: {}. Find them with catalog_search.",
                unknown.join(", ")
            );
        }
        let root = self.data_dir.join("previews");
        let path = tokio::task::spawn_blocking(move || crate::domain::preview::render_grid(&items, &root))
            .await
            .map_err(|e| Error::domain("RENDER_FAILED", e.to_string()))??;
        message.photo = Some(path.into());
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn log_tool(
        &self,
        run: &str,
        call: &str,
        name: &str,
        args: &Value,
        result: &Value,
        ok: bool,
        started: Instant,
        changes: Option<Value>,
    ) {
        let text = result.to_string();
        let error = result
            .pointer("/error/code")
            .and_then(Value::as_str)
            .map(|code| format!("{code}: {}", result.pointer("/error/message").and_then(Value::as_str).unwrap_or("")));
        self.log.log(json!({
            "ev": "tool", "run": run, "call": call, "name": name, "ms": started.elapsed().as_millis() as u64, "ok": ok,
            "error": error.map(|e| scrub(&e, 500)), "args": clean(args, 1000, 0),
            "result": {"chars": text.len(), "sha": sha(&text), "preview": scrub(&text, 1000)}, "changes": changes,
        }));
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;
    use crate::db::Json;
    use crate::db::models::{AgentNote, ChatMessage, ChatRole};

    /// Plays back scripted assistant messages and records what it was sent.
    struct Script {
        replies: Mutex<Vec<Value>>,
        seen: Mutex<Vec<(usize, bool)>>,
        /// Messages of the latest call.
        last: Mutex<Vec<Value>>,
    }

    #[async_trait]
    impl ChatModel for Script {
        async fn complete(&self, _: &str, messages: &[Value], _: &[Value], force_text: bool) -> Result<ModelReply> {
            self.seen.lock().unwrap().push((messages.len(), force_text));
            *self.last.lock().unwrap() = messages.to_vec();
            let mut replies = self.replies.lock().unwrap();
            let message = if replies.is_empty() { json!({"content": "fallback"}) } else { replies.remove(0) };
            Ok(ModelReply { message, finish_reason: Some("stop".into()), ..ModelReply::default() })
        }
    }

    fn call(name: &str, args: Value) -> Value {
        json!({"content": "Working on it…", "tool_calls": [{"id": format!("c-{name}"), "type": "function", "function": {"name": name, "arguments": args.to_string()}}]})
    }

    fn scripted(replies: Vec<Value>) -> (Agent, Arc<Script>, PathBuf) {
        let (db_path, db) = crate::db::test::file();
        let dir = db_path.parent().unwrap().to_path_buf();
        let now = Ts::parse("2026-10-12T10:00:00Z", None).unwrap();
        ChatMessage {
            id: None,
            at: now,
            role: ChatRole::Owner,
            text: "remember I hate lunges".into(),
            telegram_message_id: Some(5),
            meta_json: Json(json!({})),
        }
        .insert(&db)
        .unwrap();
        let script =
            Arc::new(Script { replies: Mutex::new(replies), seen: Mutex::new(vec![]), last: Mutex::new(vec![]) });
        let agent = Agent {
            db_path,
            data_dir: dir.clone(),
            recipient: Some("1".into()),
            model: script.clone(),
            chat_model: "m".into(),
            vision_model: "v".into(),
            audio_model: "a".into(),
            curator_model: None,
            coach: None,
            log: TurnLog::default(),
            clock: Arc::new(move || now),
        };
        (agent, script, dir)
    }

    fn input() -> TurnInput {
        TurnInput::new("tg-5", vec![], false)
    }

    fn background() -> TurnInput {
        TurnInput::new("event-1", vec![], true)
    }

    #[tokio::test]
    async fn parallel_reply_is_held_back_when_sibling_tool_fails() {
        // Simulates Dec 13 (note_add fails NOTE_BUDGET alongside reply 👍) and Dec 20 (session_update fails alongside reply).
        let parallel = json!({
            "role": "assistant",
            "content": null,
            "tool_calls": [
                {"id": "c1", "type": "function", "function": {"name": "note_edit", "arguments": json!({"id": 999, "text": "missing"}).to_string()}},
                {"id": "c2", "type": "function", "function": {"name": "reply", "arguments": json!({"react": "👍"}).to_string()}},
            ]
        });
        let honest = call("reply", json!({"message": {"text": "Couldn't save that note yet."}}));
        let (agent, script, dir) = scripted(vec![parallel, honest]);
        let outcome = agent.turn(input()).await;
        assert!(!outcome.failed);
        assert_eq!(outcome.reply.react, None, "optimistic parallel reaction must not be delivered");
        assert_eq!(outcome.reply.message.unwrap().text, "Couldn't save that note yet.");
        let calls = script.seen.lock().unwrap();
        assert_eq!(calls.len(), 2, "model must get a second step after sibling failure");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn tool_then_one_reply_with_buttons_and_narration_dropped() {
        let reply = call(
            "reply",
            json!({"message": {"text": "Noted.", "buttons": [{"label": "Undo", "value": "Forget the lunges note"}]}}),
        );
        let (agent, script, dir) =
            scripted(vec![call("note_add", json!({"kind": "owner", "text": "Hates lunges"})), reply]);
        let outcome = agent.turn(input()).await;
        assert!(!outcome.failed);
        let message = outcome.reply.message.unwrap();
        assert_eq!(message.text, "Noted.");
        assert_eq!(message.buttons[0].value, "Forget the lunges note");
        // What the turn saved goes with the reply into the history.
        assert_eq!(outcome.actions, [r#"note_add {"kind":"owner","text":"Hates lunges"}"#]);
        let db = crate::db::open(&dir.join("gymclaw.db")).unwrap();
        assert_eq!(AgentNote::select(&db, "", []).unwrap()[0].text, "Hates lunges");
        // The note is in the next turn's prompt.
        assert!(
            context::system(&db, Ts::now()).unwrap().0.contains("] Hates lunges")
                && context::system(&db, Ts::now()).unwrap().0.contains("- [1 · ")
        );
        assert_eq!(script.seen.lock().unwrap().len(), 2);
    }

    /// The turn log alone rebuilds the exact request of every step (stable prompt from its blob), and
    /// records the rows each tool call changed.
    #[tokio::test]
    async fn turn_log_replays_the_exact_request() {
        let (mut agent, script, dir) = scripted(vec![
            call("note_add", json!({"kind": "owner", "text": "Hates lunges"})),
            json!({"content": "Noted.", "reasoning": "owner preference"}),
        ]);
        let turns = dir.join("turns");
        agent.log = TurnLog::new(Some(turns.clone()));
        agent.turn(input()).await;
        let mut events = vec![];
        for _ in 0..100 {
            events = turnlog::read(&turns).unwrap_or_default();
            if events.iter().any(|e| e["ev"] == "run_end") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let steps: Vec<&Value> = events.iter().filter(|e| e["ev"] == "model_call").collect();
        let mut rebuilt: Vec<Value> =
            steps.iter().flat_map(|e| e["messages"].as_array().unwrap().iter().cloned()).collect();
        let blob = steps[0]["messages"][0]["content"][0]["blob"].as_str().unwrap();
        let stable: Value =
            serde_json::from_str(&std::fs::read_to_string(turns.join(format!("blobs/{blob}.json"))).unwrap()).unwrap();
        rebuilt[0]["content"][0] = json!({"type": "text", "text": stable});
        assert_eq!(rebuilt, redact(&Value::Array(script.last.lock().unwrap().clone())).as_array().unwrap().clone());
        assert_eq!(steps[1]["message"]["reasoning"], "owner preference");
        let tool = events.iter().find(|e| e["ev"] == "tool").unwrap();
        assert_eq!(tool["changes"]["rows"], json!([{"table": "agent_note", "op": "insert", "pk": [1]}]));
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// "Send them as pic here": the reply carries one picture of the named exercises; a wrong id goes
    /// back to the model instead of reaching the owner.
    #[tokio::test]
    async fn reply_shows_exercises_as_one_picture() {
        let show =
            |ids: &[&str]| call("reply", json!({"message": {"text": "Your triceps options:", "exercises": ids}}));
        let (agent, script, dir) = scripted(vec![
            show(&["tricep-pushdown-rope", "skull-crusher"]),
            show(&["dumbbell-overhead-tricep-extension", "skull-crusher", "tricep-kickback"]),
        ]);
        let message = agent.turn(input()).await.reply.message.unwrap();
        assert!(
            Value::Array(script.last.lock().unwrap().clone())
                .to_string()
                .contains("Not catalog guide_ids: tricep-pushdown-rope.")
        );
        let photo = message.photo.unwrap();
        assert!(photo.starts_with(dir.join("previews")) && photo.exists());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn plain_text_is_the_reply_and_no_reply_is_silence() {
        let (agent, _, _) = scripted(vec![json!({"content": "  **Mon** Pull  "})]);
        assert_eq!(agent.turn(input()).await.reply.message.map(|m| m.text).as_deref(), Some("**Mon** Pull"));
        for silence in ["NO_REPLY", "...", "…"] {
            let (agent, _, _) = scripted(vec![json!({"content": silence})]);
            assert_eq!(agent.turn(input()).await.reply, Reply::default(), "{silence}");
        }
        // An echoed history prefix is never part of the message.
        let (agent, _, _) =
            scripted(vec![json!({"content": "[Tue 14:22, sent automatically] Pull moved to **13:30**."})]);
        assert_eq!(
            agent.turn(input()).await.reply.message.map(|m| m.text).as_deref(),
            Some("Pull moved to **13:30**.")
        );
        // After background events, notes to itself are silence; to the owner the same words can be answers.
        let notes = [
            "[Tue 14:22, sent automatically] (background events handled — nothing to report)",
            "No reply needed.",
            "Nothing to report",
            "nothing needs attention.",
        ];
        for note in notes {
            let (agent, _, _) = scripted(vec![json!({"content": note})]);
            assert_eq!(agent.turn(background()).await.reply, Reply::default(), "{note}");
        }
        for answer in ["No action needed.", "(Pull moved to 13:30)"] {
            let (agent, _, _) = scripted(vec![json!({"content": answer})]);
            assert_eq!(agent.turn(input()).await.reply.message.map(|m| m.text).as_deref(), Some(answer));
        }
        // Prod 2026-11-01: a note to itself, with the history timestamp copied on, reached the owner.
        let leak = "[Sun 13:46] (nothing — already asked whether to move or skip Pull; mark it as missed if the owner doesn't answer)";
        let (agent, _, _) = scripted(vec![json!({"content": leak})]);
        assert!(agent.turn(background()).await.reply.message.is_none());
        let (agent, _, _) = scripted(vec![json!({"content": "[Sun 13:46] Pull missed. Move it?"})]);
        assert_eq!(
            agent.turn(background()).await.reply.message.map(|m| m.text).as_deref(),
            Some("Pull missed. Move it?")
        );
        for message in [
            "Nothing to report on the crowd yet: no data for Fridays.",
            "(Pull moved to 13:30)",
            "Wed clash — move Pull?",
        ] {
            let (agent, _, _) = scripted(vec![json!({"content": message})]);
            assert_eq!(agent.turn(background()).await.reply.message.map(|m| m.text).as_deref(), Some(message));
        }
        let (agent, _, _) = scripted(vec![call("reply", json!({"react": "👍"}))]);
        assert_eq!(agent.turn(input()).await.reply.react.as_deref(), Some("👍"));
    }

    #[tokio::test]
    async fn tool_errors_go_back_to_the_model() {
        let (agent, script, _) =
            scripted(vec![call("sql_query", json!({"sql": "DELETE FROM agent_note"})), json!({"content": "Done."})]);
        let outcome = agent.turn(input()).await;
        assert_eq!(outcome.reply.message.map(|m| m.text).as_deref(), Some("Done."));
        assert_eq!(script.seen.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn identical_calls_are_blocked_then_the_model_must_answer() {
        let same = || call("sql_query", json!({"sql": "SELECT 1"}));
        let (agent, script, _) = scripted(vec![same(), same(), same(), json!({"content": "Couldn't do that."})]);
        let outcome = agent.turn(input()).await;
        assert!(!outcome.failed);
        assert_eq!(outcome.reply.message.map(|m| m.text).as_deref(), Some("Couldn't do that."));
        assert_eq!(script.seen.lock().unwrap().len(), 4);
        assert_eq!(gaps(&agent), [("repeated_call".to_string(), "remember I hate lunges".to_string())]);
    }

    /// Capability gaps the turn logged: (source, what it was answering).
    fn gaps(agent: &Agent) -> Vec<(String, String)> {
        let db = crate::db::open(&agent.db_path).unwrap();
        let mut stmt = db.prepare("SELECT source, asked FROM capability_gap ORDER BY id").unwrap();
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?))).unwrap().map(Result::unwrap).collect()
    }

    /// Prod 2026-10-22: a call missing required fields was repeated until STUCK. Both the error and
    /// its repeat must say how to call the tool.
    #[tokio::test]
    async fn wrong_arguments_come_back_with_usage_even_when_repeated() {
        let wrong = || call("session_create", json!({"fields": {"end": "2099-10-25T10:00"}}));
        let (agent, script, _) = scripted(vec![wrong(), wrong(), json!({"content": "Which workout?"})]);
        assert_eq!(agent.turn(input()).await.reply.message.map(|m| m.text).as_deref(), Some("Which workout?"));
        let last = script.last.lock().unwrap();
        let errors: Vec<&str> =
            last.iter().filter(|m| m["role"] == "tool").filter_map(|m| m["content"].as_str()).collect();
        assert!(errors[0].contains("start (string, required)"), "{}", errors[0]);
        assert!(
            errors[1].contains("REPEATED_CALL")
                && errors[1].contains("already failed")
                && errors[1].contains("template_id (string, required)"),
            "{}",
            errors[1]
        );
    }

    /// Prod 2026-11-04: the model repeated a session_update that had worked, got REPEATED_CALL twice and
    /// ended STUCK. A repeat of a successful call gets the earlier result back, flagged, and does not write again.
    #[tokio::test]
    async fn repeating_a_call_that_worked_replays_its_result() {
        let add = || call("note_add", json!({"kind": "owner", "text": "Hates lunges"}));
        let (agent, script, _) = scripted(vec![add(), add(), json!({"content": "Saved."})]);
        assert_eq!(agent.turn(input()).await.reply.message.map(|m| m.text).as_deref(), Some("Saved."));
        let last = script.last.lock().unwrap();
        let results: Vec<&str> =
            last.iter().filter(|m| m["role"] == "tool").filter_map(|m| m["content"].as_str()).collect();
        assert!(results[1].contains("already_done") && !results[1].contains("REPEATED_CALL"), "{}", results[1]);
        assert_eq!(results.len(), 2);
    }

    #[tokio::test]
    async fn a_write_lets_earlier_calls_run_again() {
        let check = || call("sql_query", json!({"sql": "SELECT count(*) AS n FROM agent_note"}));
        let (agent, script, _) = scripted(vec![
            check(),
            call("note_add", json!({"kind": "owner", "text": "Hates lunges"})),
            check(),
            json!({"content": "Saved."}),
        ]);
        assert_eq!(agent.turn(input()).await.reply.message.map(|m| m.text).as_deref(), Some("Saved."));
        let last = script.last.lock().unwrap();
        let rerun = last.last().unwrap()["content"].as_str().unwrap();
        assert!(rerun.contains("[[1]]"), "{rerun}");
    }

    #[tokio::test]
    async fn step_cap_forces_an_answer() {
        let calls: Vec<Value> = (0..20).map(|i| call("sql_query", json!({"sql": format!("SELECT {i}")}))).collect();
        let (agent, script, _) = scripted(calls);
        let outcome = agent.turn(input()).await;
        let seen = script.seen.lock().unwrap();
        assert_eq!(seen.len(), STEP_CAP + 1);
        assert!(seen.last().unwrap().1, "the last call forbids tools");
        // The script's 13th message still has tool calls; with tools forbidden its text is the answer.
        assert_eq!(outcome.reply.message.map(|m| m.text).as_deref(), Some("Working on it…"));
        assert_eq!(gaps(&agent), [("step_cap".to_string(), "remember I hate lunges".to_string())]);
        // It also wakes the agent later to save the steps as a playbook.
        let db = crate::db::open(&agent.db_path).unwrap();
        let woken = crate::domain::events::wake_pending(&db).unwrap();
        assert_eq!(woken[0]["payload"]["forced"], "step_cap");
        assert_eq!(woken[0]["payload"]["tools"].as_array().unwrap().len(), STEP_CAP);
    }

    #[tokio::test]
    async fn tool_call_written_as_text_never_reaches_the_owner() {
        let written = || json!({"content": "<tool_call>workout<arg_key>action</arg_key><arg_value>start</arg_value></tool_call>"});
        let (agent, script, _) = scripted(vec![written(), json!({"content": "Started."})]);
        assert_eq!(agent.turn(input()).await.reply.message.map(|m| m.text).as_deref(), Some("Started."));
        assert_eq!(script.seen.lock().unwrap().len(), 2);
        // Forced to answer, it can't retry: an honest failure beats leaking the markup.
        let calls: Vec<Value> = (0..STEP_CAP)
            .map(|i| call("sql_query", json!({"sql": format!("SELECT {i}")})))
            .chain([written()])
            .collect();
        let (agent, _, _) = scripted(calls);
        let outcome = agent.turn(input()).await;
        assert!(outcome.failed && !outcome.reply.message.unwrap().text.contains("<tool_call>"));
    }

    #[test]
    fn written_tool_calls_in_other_formats() {
        for text in [
            "<|tool_call|>workout",
            "Starting.\n<function_call>workout</function_call>",
            "<function=workout>{}</function>",
            r#"{"name": "workout", "arguments": {"action": "start"}}"#,
        ] {
            assert!(written_tool_call(text).is_some(), "{text}");
        }
        for text in ["Use the function of the hips.", r#"{"name": "Bench"}"#, "**Pull** at 13:30"] {
            assert_eq!(written_tool_call(text), None, "{text}");
        }
    }

    #[tokio::test]
    async fn buttons_outside_a_message_go_back_to_the_model() {
        let buttons = json!([{"label": "10:30", "value": "Move Sunday Pull to 10:30"}]);
        let (agent, script, _) = scripted(vec![
            call("reply", json!({"buttons": buttons})),
            call("reply", json!({"message": {"text": "Pick one:", "buttons": buttons}})),
        ]);
        let message = agent.turn(input()).await.reply.message.unwrap();
        assert_eq!((message.text.as_str(), message.buttons.len()), ("Pick one:", 1));
        assert_eq!(script.seen.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn reply_message_given_as_a_string_is_read_as_the_message() {
        let buttons = json!([{"label": "Yes", "value": "Yes, build the plan around it"}]);
        let encoded = json!({"text": "Legs, Push, Pull?", "buttons": buttons}).to_string();
        let (agent, script, _) = scripted(vec![call("reply", json!({"message": encoded}))]);
        let message = agent.turn(input()).await.reply.message.unwrap();
        assert_eq!((message.text.as_str(), message.buttons.len()), ("Legs, Push, Pull?", 1));
        assert_eq!(script.seen.lock().unwrap().len(), 1);
        let (agent, _, _) = scripted(vec![call("reply", json!({"message": "Saved."}))]);
        assert_eq!(agent.turn(input()).await.reply.message.map(|m| m.text).as_deref(), Some("Saved."));
    }

    /// 2026-11-21: a stringified message with a stray trailing `}` reached the owner as raw JSON.
    #[tokio::test]
    async fn reply_json_never_reaches_the_owner_as_text() {
        let (agent, _, _) = scripted(vec![call("reply", json!({"message": "{\"text\":\"Hi\",\"buttons\":[]}}"}))]);
        assert_eq!(agent.turn(input()).await.reply.message.map(|m| m.text).as_deref(), Some("Hi"));
        // Broken JSON goes back to the model, never to the owner as literal text.
        let broken = call("reply", json!({"message": "{\"text\": broken"}));
        let (agent, script, _) = scripted(vec![broken, json!({"content": "Hi there."})]);
        assert_eq!(agent.turn(input()).await.reply.message.map(|m| m.text).as_deref(), Some("Hi there."));
        let messages = script.last.lock().unwrap().clone();
        assert!(
            messages
                .iter()
                .any(|m| m["role"] == "tool" && m["content"].as_str().unwrap().contains("INVALID_ARGUMENTS"))
        );
        // Reply JSON as message.text or as plain-text content goes back too.
        let nested = call("reply", json!({"message": {"text": "{\"text\": \"Hi\"}"}}));
        let (agent, script, _) =
            scripted(vec![nested, json!({"content": "{\"text\": \"Hi\"}"}), json!({"content": "Hi."})]);
        assert_eq!(agent.turn(input()).await.reply.message.map(|m| m.text).as_deref(), Some("Hi."));
        assert_eq!(script.seen.lock().unwrap().len(), 3);
    }

    /// 2026-11-21: importing a plan took 7 parallel catalog searches and 3 template imports; counted per
    /// call, that hit the cap after three round trips and the owner got "I got stuck".
    #[tokio::test]
    async fn parallel_calls_count_as_one_step() {
        let batch = |round: usize| {
            let calls: Vec<Value> = (0..10)
                .map(|i| json!({"id": format!("c-{round}-{i}"), "type": "function", "function": {"name": "sql_query", "arguments": json!({"sql": format!("SELECT {round}{i}")}).to_string()}}))
                .collect();
            json!({"content": null, "tool_calls": calls})
        };
        let (agent, script, _) = scripted(vec![batch(1), batch(2), json!({"content": "Plan saved."})]);
        let outcome = agent.turn(input()).await;
        assert_eq!(outcome.reply.message.map(|m| m.text).as_deref(), Some("Plan saved."));
        assert!(script.seen.lock().unwrap().iter().all(|(_, forced)| !forced));
        // However they are batched, a turn's calls are capped.
        let (agent, script, _) = scripted((1..=5).map(batch).collect());
        agent.turn(input()).await;
        let seen = script.seen.lock().unwrap();
        assert!(seen.len() == MAX_TOOL_CALLS / 10 + 1 && seen.last().unwrap().1, "{seen:?}");
    }

    #[tokio::test]
    async fn reply_tool_with_a_written_call_goes_back_to_the_model() {
        let written = || call("reply", json!({"message": {"text": "<tool_call>workout</tool_call>"}}));
        let (agent, script, _) = scripted(vec![written(), json!({"content": "Started."})]);
        assert_eq!(agent.turn(input()).await.reply.message.map(|m| m.text).as_deref(), Some("Started."));
        assert_eq!(script.seen.lock().unwrap().len(), 2);
        // Doing it over and over still ends at the step cap with a forced text answer.
        let (agent, script, _) = scripted((0..20).map(|_| written()).collect());
        agent.turn(input()).await;
        let seen = script.seen.lock().unwrap();
        assert!(seen.len() == STEP_CAP + 1 && seen.last().unwrap().1, "{seen:?}");
    }

    /// A decision event the agent's own call raised is answered in that turn, not by a second turn
    /// that asks the owner the same question (2026-11-03: "which one drops?" sent twice).
    #[tokio::test]
    async fn own_warnings_come_back_in_the_tool_result_and_wake_nothing() {
        let create = call("session_create", json!({"start": "2026-10-13T12:00", "template_id": "push"}));
        let bump = call("profile_update", json!({"changes": {"weekly_target_sessions": 4, "weekly_max_sessions": 4}}));
        let (agent, script, dir) = scripted(vec![create, bump, json!({"content": "Target is 4 now."})]);
        let db = crate::db::open(&agent.db_path).unwrap();
        let template = serde_json::from_value(json!({"id": "push", "name": "Push", "exercises": [{"id": "bench", "name": "Bench", "role": "press", "target_weight": 0}]})).unwrap();
        crate::domain::templates::import_template(&db, &template).unwrap();
        let outcome = agent.turn(input()).await;
        assert!(!outcome.failed);
        let messages = script.last.lock().unwrap().clone();
        let results: Vec<&str> =
            messages.iter().filter(|m| m["role"] == "tool").filter_map(|m| m["content"].as_str()).collect();
        assert!(results.iter().any(|r| r.contains("\"raised\"") && r.contains("/4 sessions saved")), "{results:?}");
        // The turn settles exactly what it raised once its reply is out; until then nothing is lost.
        let pending: Vec<String> = crate::domain::events::wake_pending(&db)
            .unwrap()
            .iter()
            .map(|e| e["id"].as_str().unwrap().to_string())
            .collect();
        assert!(!pending.is_empty());
        assert_eq!(outcome.settles, pending);
        drop(db);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn should_curate_filters_trivial_and_already_saved_turns() {
        assert!(!should_curate(&["ok"], &[], false));
        assert!(!should_curate(&["thanks!"], &[], false));
        assert!(!should_curate(
            &["From now on I want 4 sessions a week: 2 lifting and 2 cardio"],
            &["plan_set {\"templates\":[\"push\"]}".into()],
            true
        ));
        assert!(should_curate(&["I want 2 cardio and 2 lifting per week"], &[], false));
        assert!(should_curate(&["short voice"], &[], true));
        assert!(should_curate(&["skipping today due to holidays, won't go to the gym until next week"], &[], false));
    }

    #[tokio::test]
    async fn curator_saves_missed_plan_and_blocks_disallowed_tools() {
        let forbidden = call("session_update", json!({"session_id": "s1", "fields": {"status": "CANCELLED"}}));
        let save_plan = call(
            "plan_set",
            json!({
                "templates": ["push", "cardio"],
                "plan": "4 a week: 2 lifting + 2 cardio; cardio needs no rest days",
                "weekly_target_sessions": 4
            }),
        );
        let save_note = call(
            "note",
            json!({"action": "add", "kind": "owner", "text": "Holidays until Dec 27", "expires_at": "2026-12-27"}),
        );
        let (mut agent, _script, dir) = scripted(vec![forbidden, save_plan, save_note, json!({"content": "OK"})]);
        agent.curator_model = Some("curator-m".into());
        let db = crate::db::open(&agent.db_path).unwrap();
        for (id, name) in [("push", "Push"), ("cardio", "Cardio")] {
            let tpl = serde_json::from_value(json!({"id": id, "name": name, "exercises": [{"id": format!("{id}-1"), "name": name, "role": "main", "target_weight": 0}]})).unwrap();
            crate::domain::templates::import_template(&db, &tpl).unwrap();
        }
        let exchange = vec![
            json!({"role": "user", "content": "I want 4 sessions/wk (2 lifting + 2 cardio). Also holidays until Dec 27."}),
            json!({"role": "assistant", "content": "Got it."}),
        ];
        let saved = agent.curate_memory("curate-tg-1", &exchange).await.unwrap();
        assert_eq!(saved.len(), 2, "expected plan_set + note saved (forbidden session_update blocked): {saved:?}");
        let profile = crate::domain::profile::get_profile(&db).unwrap();
        assert_eq!(profile.weekly_target_sessions, 4);
        assert_eq!(profile.minimum_full_rest_days_between_sessions, 0);
        let notes = crate::tools::meta::active_notes(&db, (agent.clock)()).unwrap();
        assert!(
            notes.iter().any(|n| n.text == "Holidays until Dec 27" && n.expires_at.as_deref() == Some("2026-12-27"))
        );
        drop(db);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
