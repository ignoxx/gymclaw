//! Read-only SQL for open-ended questions, plus the notes included in every agent prompt.
use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};

use super::{Ctx, Listed, Tool, ToolDef, def};
use crate::db::Connection;
use crate::db::models::{AgentNote, NoteKind};
use crate::error::Result;

pub fn tools() -> Vec<ToolDef> {
    vec![
        def::<SqlQuery>(),
        def::<ChatSearch>(),
        def::<Note>(),
        def::<NoteAdd>(),
        def::<NoteEdit>(),
        def::<NoteDelete>(),
        def::<NoteBatch>(),
    ]
}

/// Tables holding OAuth tokens and the private feed URL stay outside model access and turn-log changesets.
pub const SECRET_TABLES: [&str; 2] = ["calendar_credential", "personal_calendar_state"];
/// Columns on otherwise readable tables that `sql_query` returns as NULL and the schema leaves out: the
/// feed secret, and Google-era columns nothing maintains any more.
const SECRET_COLUMNS: [(&str, &str); 3] = [
    ("user_profile", "ics_token"),
    ("planned_session", "calendar_event_id"),
    ("runtime_settings", "calendar_writes_enabled"),
];
/// Google Calendar sync tables nothing reads or writes since the ICS-only switch, kept until a follow-up
/// drops them; out of the model's schema and denied to `sql_query`, so it can't read stale state.
const UNUSED_TABLES: [&str; 3] = ["calendar_event_snapshot", "calendar_sync_state", "calendar_write"];
const MAX_ROWS: usize = 200;

/// Read-only pragmas the model may use to inspect the schema.
const SCHEMA_PRAGMAS: [&str; 5] = ["table_info", "table_xinfo", "index_list", "index_info", "foreign_key_list"];

fn cell(value: rusqlite::types::ValueRef<'_>) -> Value {
    use rusqlite::types::ValueRef::*;
    match value {
        Null => Value::Null,
        Integer(i) => json!(i),
        Real(f) => json!(f),
        Text(t) => {
            let text = String::from_utf8_lossy(t);
            // JSON columns come back as JSON.
            if text.starts_with('{') || text.starts_with('[') {
                serde_json::from_str(&text).unwrap_or(Value::String(text.into()))
            } else {
                Value::String(text.into())
            }
        }
        Blob(b) => json!(format!("<{} bytes>", b.len())),
    }
}

#[derive(Deserialize, JsonSchema)]
pub struct SqlQuery {
    pub sql: String,
}

impl Tool for SqlQuery {
    const NAME: &'static str = "sql_query";
    const DESCRIPTION: &'static str = "Read anything in the gymclaw database with one SELECT. Use it for history or analysis. The schema is in your instructions (\"Database\"); JOIN on *_id. Timestamps are stored as naive UTC text (compare against UTC in WHERE) but come back in the owner's local time with offset. JSON text columns. The lift_history view has each exercise of each finished workout with its reps per set and best estimated 1-rep max (e1rm): how a lift is going. \
Your chat only shows the latest messages; chat_message holds every one (role owner/assistant/bot, text, at), so for \"like last time\" or \"what did I say about…\" search it with text LIKE. At most 200 rows. OAuth credentials and private feed URLs are excluded.";

    fn run(self, cx: &mut Ctx) -> Result<Value> {
        // File-backed tools use an OS read-only handle. Tests/ephemeral databases get an
        // isolated copy; query_only and the authorizer enforce the same read contract.
        let db = match cx.db.path().filter(|p| !p.is_empty()) {
            Some(path) => crate::db::open_readonly(std::path::Path::new(path))?,
            None => {
                let mut copy = Connection::open_in_memory()?;
                rusqlite::backup::Backup::new(cx.db, &mut copy)?.run_to_completion(
                    100,
                    std::time::Duration::from_millis(1),
                    None,
                )?;
                copy.execute_batch("PRAGMA query_only=ON")?;
                copy
            }
        };
        db.authorizer(Some(|ctx: AuthContext<'_>| match ctx.action {
            AuthAction::Select | AuthAction::Recursive | AuthAction::Function { .. } => Authorization::Allow,
            AuthAction::Read { table_name, column_name } => {
                if SECRET_TABLES.contains(&table_name) || UNUSED_TABLES.contains(&table_name) {
                    Authorization::Deny
                } else if SECRET_COLUMNS.contains(&(table_name, column_name)) {
                    Authorization::Ignore
                } else {
                    Authorization::Allow
                }
            }
            AuthAction::Pragma { pragma_name, .. } if SCHEMA_PRAGMAS.contains(&pragma_name) => Authorization::Allow,
            _ => Authorization::Deny,
        }))?;
        {
            let mut stmt = match db.prepare(&self.sql) {
                Ok(stmt) => stmt,
                Err(e) if e.to_string().contains("no such ") => {
                    crate::bail!("SQL_SCHEMA", "{e}. {}", schema_hint(&db, &self.sql)?)
                }
                // Syntax errors and denied tables are a wrong query, not a broken database.
                Err(e) => crate::bail!("INVALID_SQL", "{e}"),
            };
            if !stmt.readonly() {
                crate::bail!("NOT_READ_ONLY", "sql_query only reads; use the session tools to change sessions");
            }
            let columns: Vec<String> = stmt.column_names().into_iter().map(String::from).collect();
            let mut rows = stmt.query([])?;
            let mut out = vec![];
            while let Some(row) = rows.next()? {
                if out.len() == MAX_ROWS {
                    return Ok(json!({"columns": columns, "rows": out, "truncated": true}));
                }
                out.push(Value::Array(
                    (0..columns.len()).map(|i| row.get_ref(i).map(cell)).collect::<rusqlite::Result<_>>()?,
                ));
            }
            Ok(json!({"columns": columns, "rows": out, "truncated": false}))
        }
    }
}

/// The model-visible schema, one `table(col, …)` line per table and view, read live so it always matches
/// the migrated DB. Goes into the system prompt and into failed-query errors.
pub fn schema(db: &Connection) -> Result<Vec<(String, String)>> {
    let mut stmt = db.prepare(
        "SELECT m.name, group_concat(p.name, ', ') FROM sqlite_master m JOIN pragma_table_info(m.name) p
         WHERE m.type IN ('table', 'view') AND m.name NOT LIKE 'sqlite_%' GROUP BY m.name ORDER BY m.name",
    )?;
    let rows = stmt
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows
        .into_iter()
        .filter(|(t, _)| !SECRET_TABLES.contains(&t.as_str()) && !UNUSED_TABLES.contains(&t.as_str()))
        .map(|(t, cols)| {
            let visible = cols
                .split(", ")
                .filter(|col| !SECRET_COLUMNS.contains(&(t.as_str(), *col)))
                .collect::<Vec<_>>()
                .join(", ");
            (t.clone(), format!("{t}({visible})"))
        })
        .collect())
}

/// Columns of the tables a failed query names (every table if it names none).
fn schema_hint(db: &Connection, sql: &str) -> Result<String> {
    let words: std::collections::HashSet<&str> = sql.split(|c: char| !(c.is_alphanumeric() || c == '_')).collect();
    let tables = schema(db)?;
    let named: Vec<&str> =
        tables.iter().filter(|(t, _)| words.contains(t.as_str())).map(|(_, line)| line.as_str()).collect();
    let lines = if named.is_empty() { tables.iter().map(|(_, line)| line.as_str()).collect() } else { named };
    Ok(format!("Schema: {}", lines.join("; ")))
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ChatSearch {
    /// Keywords or phrase to search in past owner/coach messages (case-insensitive; space-separated words all match).
    pub query: String,
    /// Optional lookback in days (e.g. 30). Omit to search all history.
    pub days: Option<i64>,
}

impl Tool for ChatSearch {
    const NAME: &'static str = "chat_search";
    const DESCRIPTION: &'static str = "Search past owner and coach messages (excludes reminders, cards, sets and system events). Use for \"what did I say about…\", past preferences or context that scrolled out of recent chat.";

    fn run(self, cx: &mut Ctx) -> Result<Value> {
        let terms: Vec<String> =
            self.query.split_whitespace().map(|t| t.trim().to_lowercase()).filter(|t| !t.is_empty()).collect();
        if terms.is_empty() {
            crate::bail!("INVALID_ARGUMENTS", "Pass a non-empty search query");
        }
        let tz = crate::domain::profile::get_profile(cx.db)?.tz();
        let cutoff = self.days.filter(|&d| d > 0).map(|d| cx.now - jiff::SignedDuration::from_hours(d * 24));
        let rows = crate::db::models::ChatMessage::select(
            cx.db,
            "WHERE (role = 'owner' AND coalesce(meta_json ->> 'kind', '') != 'set')
                OR (role = 'assistant' AND coalesce(meta_json ->> 'kind', '') != 'trigger_reminder')
             ORDER BY id DESC",
            [],
        )?;
        let mut hits = Vec::new();
        for m in rows {
            if let Some(since) = cutoff
                && m.at < since
            {
                break;
            }
            let lower = m.text.to_lowercase();
            if terms.iter().all(|t| lower.contains(t.as_str())) {
                let text = if m.text.chars().count() > 400 {
                    format!("{}…", m.text.chars().take(400).collect::<String>())
                } else {
                    m.text
                };
                hits.push(json!({
                    "at": m.at.local(&tz).strftime("%Y-%m-%d %H:%M").to_string(),
                    "role": m.role,
                    "text": text,
                }));
                if hits.len() >= 25 {
                    break;
                }
            }
        }
        hits.reverse();
        Ok(json!({"matches": hits, "count": hits.len()}))
    }
}

/// Parse an optional `YYYY-MM-DD` expiry date. Empty string returns `Ok(None)` (clears expiry on edit).
fn parse_expires(raw: Option<&str>) -> Result<Option<String>> {
    match raw.map(str::trim) {
        None | Some("") => Ok(None),
        Some(s) => {
            let d = super::date(s)?;
            Ok(Some(d.to_string()))
        }
    }
}

#[derive(Deserialize, JsonSchema)]
pub struct NoteAdd {
    /// `owner`: what the owner told you: a lasting preference or fact, or a dated exception. `learned`: what
    /// you learned: a mistake the owner corrected, or a pattern in their behaviour that held for at least two
    /// weeks (e.g. "late-morning slots get missed; early afternoon sticks"). Never current state (a missed
    /// session, an open question): the database already holds it.
    pub kind: NoteKind,
    /// One short line.
    pub text: String,
    /// Optional local expiry date `YYYY-MM-DD` for temporary exceptions (holidays, travel, one-off week).
    /// After this date the note drops out automatically.
    #[serde(default)]
    pub expires_at: Option<String>,
}

impl Tool for NoteAdd {
    const LISTED: Listed = Listed::Never;
    const NAME: &'static str = "note_add";
    const DESCRIPTION: &'static str = "Remember something for every future conversation (it goes into your instructions). Each kind \
has a character budget, shown with the notes; when it's full, use `note` action `batch` to condense and add atomically.";

    fn run(self, cx: &mut Ctx) -> Result<Value> {
        let expires_at = parse_expires(self.expires_at.as_deref())?;
        let note = AgentNote {
            id: None,
            kind: self.kind,
            text: self.text.trim().into(),
            expires_at,
            created_at: cx.now,
            updated_at: cx.now,
        };
        check_budget_at(cx.db, note.kind, None, &note.text, cx.now)?;
        note.insert(cx.db)?;
        Ok(json!({"id": cx.db.last_insert_rowid()}))
    }
}

#[derive(Deserialize, JsonSchema)]
pub struct NoteEdit {
    pub id: i64,
    pub text: String,
    /// Optional local expiry date `YYYY-MM-DD` (pass `""` to clear expiry; omit to keep current expiry).
    #[serde(default)]
    pub expires_at: Option<String>,
}

impl Tool for NoteEdit {
    const LISTED: Listed = Listed::Never;
    const NAME: &'static str = "note_edit";
    const DESCRIPTION: &'static str = "Rewrite a note (ids are shown with the notes in your instructions).";

    fn run(self, cx: &mut Ctx) -> Result<Value> {
        let Some(mut note) = AgentNote::get(cx.db, self.id)? else {
            crate::bail!("NOTE_NOT_FOUND", "No note {}", self.id)
        };
        check_budget_at(cx.db, note.kind, Some(&note), self.text.trim(), cx.now)?;
        note.text = self.text.trim().into();
        if let Some(raw) = &self.expires_at {
            note.expires_at = parse_expires(Some(raw))?;
        }
        note.updated_at = cx.now;
        note.update(cx.db)?;
        Ok(json!({"id": self.id}))
    }
}

#[derive(Deserialize, JsonSchema)]
pub struct NoteDelete {
    pub id: i64,
}

impl Tool for NoteDelete {
    const LISTED: Listed = Listed::Never;
    const NAME: &'static str = "note_delete";
    const DESCRIPTION: &'static str = "Forget a note that is wrong or outdated.";

    fn run(self, cx: &mut Ctx) -> Result<Value> {
        let deleted = cx.db.execute("DELETE FROM agent_note WHERE id = ?1", [self.id])?;
        Ok(json!({"deleted": deleted == 1}))
    }
}

/// One operation inside an atomic `note` batch.
#[derive(Deserialize, JsonSchema)]
#[serde(tag = "op", rename_all = "lowercase", deny_unknown_fields)]
pub enum NoteOp {
    Add {
        kind: NoteKind,
        text: String,
        #[serde(default)]
        expires_at: Option<String>,
    },
    Edit {
        id: i64,
        text: String,
        #[serde(default)]
        expires_at: Option<String>,
    },
    Delete {
        id: i64,
    },
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct NoteBatch {
    /// Atomic list of add/edit/delete operations; the char budget is checked once against the final state.
    pub operations: Vec<NoteOp>,
}

impl Tool for NoteBatch {
    const LISTED: Listed = Listed::Never;
    const NAME: &'static str = "note_batch";
    const DESCRIPTION: &'static str =
        "Apply several note edits, deletes and adds atomically; budget is checked against the final state.";

    fn run(self, cx: &mut Ctx) -> Result<Value> {
        if self.operations.is_empty() {
            crate::bail!("INVALID_ARGUMENTS", "Pass at least one operation in batch");
        }
        let before_owner = used_at(cx.db, NoteKind::Owner, cx.now)?;
        let before_learned = used_at(cx.db, NoteKind::Learned, cx.now)?;
        let mut touched = [false; 2];
        let mut added = Vec::new();
        for op in self.operations {
            match op {
                NoteOp::Add { kind, text, expires_at } => {
                    let note = AgentNote {
                        id: None,
                        kind,
                        text: text.trim().into(),
                        expires_at: parse_expires(expires_at.as_deref())?,
                        created_at: cx.now,
                        updated_at: cx.now,
                    };
                    note.insert(cx.db)?;
                    added.push(cx.db.last_insert_rowid());
                    touched[usize::from(kind == NoteKind::Learned)] = true;
                }
                NoteOp::Edit { id, text, expires_at } => {
                    let Some(mut note) = AgentNote::get(cx.db, id)? else {
                        crate::bail!("NOTE_NOT_FOUND", "No note {id}")
                    };
                    note.text = text.trim().into();
                    if let Some(raw) = &expires_at {
                        note.expires_at = parse_expires(Some(raw))?;
                    }
                    note.updated_at = cx.now;
                    note.update(cx.db)?;
                    touched[usize::from(note.kind == NoteKind::Learned)] = true;
                }
                NoteOp::Delete { id } => {
                    cx.db.execute("DELETE FROM agent_note WHERE id = ?1", [id])?;
                }
            }
        }
        for (kind, before, idx) in [(NoteKind::Owner, before_owner, 0), (NoteKind::Learned, before_learned, 1)] {
            if touched[idx] {
                let after = used_at(cx.db, kind, cx.now)?;
                let limit = budget(kind);
                if after > before && after > limit {
                    crate::bail!(
                        "NOTE_BUDGET",
                        "{} would be at {after}/{limit} chars after this batch (free at least {} more chars).",
                        label(kind),
                        after - limit
                    );
                }
            }
        }
        Ok(json!({
            "ok": true,
            "added_ids": added,
            "owner_used": used_at(cx.db, NoteKind::Owner, cx.now)?,
            "learned_used": used_at(cx.db, NoteKind::Learned, cx.now)?,
        }))
    }
}

/// Today's local date string (`YYYY-MM-DD`) in the owner's timezone (read-only safe: never inserts a profile row).
fn local_today(db: &Connection, now: crate::time::Ts) -> Result<String> {
    use rusqlite::OptionalExtension;
    let tz_name: Option<String> =
        db.query_row("SELECT timezone FROM user_profile WHERE id = 1", [], |r| r.get(0)).optional()?;
    let tz = tz_name.as_deref().and_then(|s| jiff::tz::TimeZone::get(s).ok()).unwrap_or(jiff::tz::TimeZone::UTC);
    Ok(now.local(&tz).date().to_string())
}

/// All notes in the DB, oldest first (including expired ones; prefer `active_notes` for prompts).
pub fn notes(db: &Connection) -> Result<Vec<AgentNote>> {
    AgentNote::select(db, "ORDER BY kind, id", [])
}

/// Non-expired notes as of `now` (owner-local date), oldest first.
pub fn active_notes(db: &Connection, now: crate::time::Ts) -> Result<Vec<AgentNote>> {
    let today = local_today(db, now)?;
    AgentNote::select(db, "WHERE expires_at IS NULL OR expires_at >= ?1 ORDER BY kind, id", [&today])
}

/// Delete notes whose `expires_at` is strictly before today's local date. Returns count removed.
pub fn prune_expired(db: &Connection, now: crate::time::Ts) -> Result<usize> {
    let today = local_today(db, now)?;
    Ok(db.execute("DELETE FROM agent_note WHERE expires_at IS NOT NULL AND expires_at < ?1", [&today])?)
}

/// Characters each kind of note may use in total. Memory goes into every prompt, so it stays small and
/// the agent has to choose: a new note past the budget fails until older ones are condensed.
pub fn budget(kind: NoteKind) -> usize {
    match kind {
        NoteKind::Owner => 2400,
        NoteKind::Learned => 1200,
    }
}

/// Characters the active notes of `kind` use as of `now`.
pub fn used_at(db: &Connection, kind: NoteKind, now: crate::time::Ts) -> Result<usize> {
    Ok(active_notes(db, now)?.iter().filter(|n| n.kind == kind).map(|n| n.text.chars().count()).sum())
}

/// Characters the notes of `kind` use now.
pub fn used(db: &Connection, kind: NoteKind) -> Result<usize> {
    used_at(db, kind, crate::time::Ts::now())
}

/// Refuse a write that grows `kind` past its budget. Shrinking is always allowed, so memory that is
/// already over (e.g. after the budget was lowered) can be condensed step by step.
fn check_budget_at(
    db: &Connection,
    kind: NoteKind,
    replacing: Option<&AgentNote>,
    text: &str,
    now: crate::time::Ts,
) -> Result<()> {
    let (old, new) = (replacing.map_or(0, |n| n.text.chars().count()), text.chars().count());
    let (used, limit) = (used_at(db, kind, now)?, budget(kind));
    if new > old && used.saturating_sub(old) + new > limit {
        crate::bail!(
            "NOTE_BUDGET",
            "{} are at {used}/{limit} chars and this needs {} more. Use note(action: \"batch\") to delete/shorten stale notes and add the new one atomically.",
            label(kind),
            new - old
        );
    }
    Ok(())
}

fn label(kind: NoteKind) -> &'static str {
    match kind {
        NoteKind::Owner => "Owner notes",
        NoteKind::Learned => "Learned notes",
    }
}

super::action_tool!(
    pub enum Note,
    "note",
    "Add, edit, delete or atomically batch-update remembered notes included in every prompt (kind owner or learned; ids are shown with the notes). Use `expires_at` (YYYY-MM-DD) for temporary exceptions so they auto-expire, and `batch` to condense and add in one call.",
    { Add(NoteAdd), Edit(NoteEdit), Delete(NoteDelete), Batch(NoteBatch) }
);

#[cfg(test)]
mod tests {
    use super::*;
    use crate::time::Ts;

    #[test]
    fn query_is_read_only_and_capped() {
        let db = crate::db::test::db();
        let dir = std::env::temp_dir();
        let mut cx = Ctx::test(&db, Ts::now(), "r", &dir);
        let query = |cx: &mut Ctx, sql: &str| SqlQuery { sql: sql.into() }.run(cx);
        assert!(query(&mut cx, "DELETE FROM agent_note RETURNING id").is_err());
        assert!(query(&mut cx, "PRAGMA query_only=OFF").is_err());
        assert!(query(&mut cx, "ATTACH DATABASE ':memory:' AS other").is_err());
        assert!(query(&mut cx, "SELECT * FROM calendar_credential").is_err());
        assert!(query(&mut cx, "SELECT * FROM calendar_write").is_err());
        let result =
            query(&mut cx, "WITH RECURSIVE n(x) AS (SELECT 1 UNION ALL SELECT x+1 FROM n WHERE x<201) SELECT x FROM n")
                .unwrap();
        assert_eq!(result["rows"].as_array().unwrap().len(), 200);
        assert_eq!(result["truncated"], true);
        assert!(!query(&mut cx, "SELECT name FROM sqlite_master").unwrap()["rows"].as_array().unwrap().is_empty());
        let guessed = query(&mut cx, "SELECT start_time FROM planned_session").unwrap_err().to_string();
        assert!(
            guessed.contains("planned_session(")
                && guessed.contains("planned_start_at")
                && !guessed.contains("set_log("),
            "{guessed}"
        );
        let missing = query(&mut cx, "SELECT * FROM sessions").unwrap_err().to_string();
        assert!(missing.contains("set_log(") && !missing.contains("calendar_credential"), "{missing}");
    }

    #[test]
    fn notes_stay_within_budget_but_can_always_shrink() {
        let db = crate::db::test::db();
        let dir = std::env::temp_dir();
        let now = Ts::parse("2026-12-20T12:00:00Z", None).unwrap();
        let mut cx = Ctx::test(&db, now, "r", &dir);
        let limit = budget(NoteKind::Learned);
        let add = |cx: &mut Ctx, text: String| NoteAdd { kind: NoteKind::Learned, text, expires_at: None }.run(cx);
        let id = add(&mut cx, "a".repeat(limit - 10)).unwrap()["id"].as_i64().unwrap();
        add(&mut cx, "b".repeat(10)).unwrap();
        let full = add(&mut cx, "c".into()).unwrap_err();
        assert_eq!(full.code(), "NOTE_BUDGET");
        assert!(full.to_string().contains(&format!("{limit}/{limit}")), "{full}");
        assert!(full.to_string().contains("batch"), "{full}");
        // Owner notes have their own budget.
        NoteAdd { kind: NoteKind::Owner, text: "Trains at noon".into(), expires_at: None }.run(&mut cx).unwrap();
        // Atomic batch can condense and add in one call even when full.
        NoteBatch {
            operations: vec![
                NoteOp::Edit { id, text: "a".repeat(100), expires_at: None },
                NoteOp::Add { kind: NoteKind::Learned, text: "c".into(), expires_at: None },
            ],
        }
        .run(&mut cx)
        .unwrap();
        // Over budget already (budget lowered): shrinking still works, growing doesn't.
        cx.db.execute("UPDATE agent_note SET text = ?1 WHERE id = ?2", (&"a".repeat(limit), id)).unwrap();
        assert!(NoteEdit { id, text: "a".repeat(limit + 1), expires_at: None }.run(&mut cx).is_err());
        NoteEdit { id, text: "a".repeat(limit - 1), expires_at: None }.run(&mut cx).unwrap();
        // Expired notes drop out of active_notes and free budget automatically.
        NoteAdd { kind: NoteKind::Owner, text: "Holiday week".into(), expires_at: Some("2026-12-19".into()) }
            .run(&mut cx)
            .unwrap();
        let active = active_notes(&db, now).unwrap();
        assert!(!active.iter().any(|n| n.text == "Holiday week"));
        assert_eq!(prune_expired(&db, now).unwrap(), 1);
    }

    #[test]
    fn chat_search_finds_owner_messages_and_ignores_system_noise() {
        let db = crate::db::test::db();
        let dir = std::env::temp_dir();
        let now = Ts::parse("2026-12-20T12:00:00Z", None).unwrap();
        let mut cx = Ctx::test(&db, now, "r", &dir);
        use crate::db::models::{ChatMessage, ChatRole};
        ChatMessage::new(
            now - jiff::SignedDuration::from_hours(48),
            ChatRole::Owner,
            "I want two cardio sessions per week".into(),
            None,
            json!({}),
        )
        .insert(&db)
        .unwrap();
        ChatMessage::new(
            now - jiff::SignedDuration::from_hours(24),
            ChatRole::Bot,
            "Background events cardio noise".into(),
            None,
            json!({"kind": "agent_event"}),
        )
        .insert(&db)
        .unwrap();
        ChatMessage::new(
            now - jiff::SignedDuration::from_hours(12),
            ChatRole::Assistant,
            "Vitamins cardio trigger".into(),
            None,
            json!({"kind": "trigger_reminder"}),
        )
        .insert(&db)
        .unwrap();
        let res = ChatSearch { query: "two cardio".into(), days: Some(7) }.run(&mut cx).unwrap();
        assert_eq!(res["count"], 1);
        assert!(res["matches"][0]["text"].as_str().unwrap().contains("two cardio"));
    }

    #[test]
    fn sql_query_masks_ics_token_and_hides_it_from_schema() {
        let (path, db) = crate::db::test::file();
        crate::domain::profile::get_profile(&db).unwrap();
        let token = "secret-ics-token-value";
        db.execute("UPDATE user_profile SET ics_token = ?1 WHERE id = 1", [token]).unwrap();
        let mut cx = Ctx {
            db: &db,
            now: crate::time::Ts::now(),
            request_id: "r1".into(),
            data_dir: path.parent().unwrap(),
            recipient: None,
            effects: vec![],
        };
        let direct = SqlQuery { sql: "SELECT ics_token FROM user_profile".into() }.run(&mut cx).unwrap();
        assert_eq!(direct["rows"], json!([[null]]));
        let star = SqlQuery { sql: "SELECT * FROM user_profile".into() }.run(&mut cx).unwrap();
        assert!(!star.to_string().contains(token));
        let cols = schema(&db).unwrap().into_iter().find(|(t, _)| t == "user_profile").unwrap().1;
        assert!(!cols.contains("ics_token"));
    }
}
