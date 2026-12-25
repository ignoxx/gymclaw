//! Scheduled reminder trigger tools (`domain::extensions`) and capability gap logging.
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};

use super::{Ctx, Listed, Tool, ToolDef, def};
use crate::domain::extensions::{self as ext, Author, GapSource, Spec, When};
use crate::error::Result;

pub fn tools() -> Vec<ToolDef> {
    vec![def::<ExtensionTool>(), def::<ExtensionEdit>(), def::<CapabilityGapLog>(), def::<CapabilityGapDelete>()]
}

fn author(cx: &Ctx) -> Author {
    if cx.request_id.starts_with("dashboard:") || cx.request_id.starts_with("cli:") {
        Author::Owner
    } else {
        Author::Agent
    }
}

fn shown(e: &ext::Extension) -> Value {
    json!({"id": e.id, "kind": e.kind, "name": e.name, "enabled": e.enabled, "version": e.version})
}

#[derive(Deserialize, JsonSchema)]
pub struct TriggerSave {
    /// Short stable name, e.g. "vitamins" or "weigh-in". Saving the same name creates a new version.
    pub name: String,
    pub when: When,
    /// Fixed text sent directly via outbox with 0 LLM tokens (preferred for plain reminders).
    #[serde(default)]
    pub message: Option<String>,
    /// Instruction for the agent when a decision/check is needed (required if `message` is omitted).
    #[serde(default)]
    pub instruction: String,
    /// For direct `message` triggers: skip on days with a planned or finished workout.
    #[serde(default)]
    pub skip_on_workout_day: bool,
    /// Fire even during a live workout (default false: waits until workout ends).
    #[serde(default)]
    pub mid_workout: bool,
}

impl Tool for TriggerSave {
    const LISTED: Listed = Listed::Never;
    const NAME: &'static str = "trigger_save";
    const DESCRIPTION: &'static str = "Save a scheduled reminder trigger.";

    fn run(self, cx: &mut Ctx) -> Result<Value> {
        let spec = Spec::Trigger {
            when: self.when,
            instruction: self.instruction,
            message: self.message,
            skip_on_workout_day: self.skip_on_workout_day,
            mid_workout: self.mid_workout,
        };
        let saved = ext::save(cx.db, &self.name, spec, author(cx), cx.now)?;
        Ok(shown(&saved))
    }
}

#[derive(Deserialize, JsonSchema)]
pub struct ExtensionEdit {
    pub id: i64,
    /// Turn it off, or back on (only when the owner asks).
    pub enabled: Option<bool>,
    /// Roll back to this earlier version (history: sql_query extension_version).
    pub restore_version: Option<i64>,
}

impl Tool for ExtensionEdit {
    const LISTED: Listed = Listed::Never;
    const NAME: &'static str = "extension_edit";
    const DESCRIPTION: &'static str = "Turn a trigger off or on, or roll it back to an earlier version.";

    fn run(self, cx: &mut Ctx) -> Result<Value> {
        let author = author(cx);
        let mut current = None;
        if let Some(version) = self.restore_version {
            current = Some(ext::restore(cx.db, self.id, version, author, cx.now)?);
        }
        if let Some(enabled) = self.enabled {
            if enabled && cx.background() {
                crate::bail!("OWNER_REQUIRED", "Turning a trigger back on needs the owner's request");
            }
            current = Some(ext::set_enabled(cx.db, self.id, enabled, author, cx.now)?);
        }
        match current {
            Some(e) => Ok(shown(&e)),
            None => crate::bail!("NOTHING_TO_CHANGE", "Pass enabled or restore_version"),
        }
    }
}

#[derive(Deserialize, JsonSchema)]
pub struct CapabilityGapLog {
    pub asked: String,
    pub tried: String,
    pub why: String,
}

impl Tool for CapabilityGapLog {
    const LISTED: Listed = Listed::Never;
    const NAME: &'static str = "capability_gap";
    const DESCRIPTION: &'static str = "Log a request no tool can handle for the developer.";

    fn run(self, cx: &mut Ctx) -> Result<Value> {
        let id = ext::log_gap(cx.db, GapSource::Agent, &self.asked, &self.tried, &self.why, None, cx.now)?;
        Ok(json!({"id": id}))
    }
}

#[derive(Deserialize, JsonSchema)]
pub struct CapabilityGapDelete {
    pub id: i64,
}

impl Tool for CapabilityGapDelete {
    const LISTED: Listed = Listed::Never;
    const NAME: &'static str = "capability_gap_delete";
    const DESCRIPTION: &'static str = "Delete a resolved capability_gap entry.";

    fn run(self, cx: &mut Ctx) -> Result<Value> {
        let deleted = cx.db.execute("DELETE FROM capability_gap WHERE id = ?1", [self.id])?;
        Ok(json!({"deleted": deleted == 1}))
    }
}

super::action_tool!(
    pub enum ExtensionTool,
    "extension",
    "Save or toggle a scheduled reminder trigger (daily/weekly/once/session/workout_finished). Set `message` (+ optional `skip_on_workout_day`) for instant zero-LLM reminders; use `instruction` only when a check/decision is needed.",
    { Save(TriggerSave), Edit(ExtensionEdit) }
);
