//! History import from other apps (CSV, screenshots, pasted logs).
use std::collections::BTreeMap;

use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::Value;

use super::{Ctx, Listed, Tool, ToolDef, def};
use crate::domain::import::{self, PastWorkout, Unit};
use crate::domain::profile::get_profile;
use crate::error::Result;

pub fn tools() -> Vec<ToolDef> {
    vec![def::<HistoryImport>()]
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct HistoryImport {
    /// Path of a Strong/Hevy CSV the owner sent.
    pub file: Option<String>,
    /// Or workouts read from screenshots or text.
    pub workouts: Option<Vec<PastWorkout>>,
    /// Source name → plan exercise id or guide_id; null keeps the owner's name. Matching names can be left out.
    #[serde(default)]
    pub exercises: BTreeMap<String, Option<String>>,
    /// Default kg.
    pub unit: Option<Unit>,
    #[serde(default)]
    pub dry_run: bool,
}

impl Tool for HistoryImport {
    const NAME: &'static str = "history_import";
    const DESCRIPTION: &'static str = "Import past workouts from another app (CSV, screenshots, pasted logs) so weights and trends start from real numbers. \
        Dry run first; ask once about unmatched names (buttons: closest matches + \"keep my name\"). Already logged workouts are skipped.";
    const LISTED: Listed = Listed::Always;

    fn run(self, cx: &mut Ctx) -> Result<Value> {
        let zone = get_profile(cx.db)?.tz();
        let history = match (&self.file, &self.workouts) {
            (Some(file), None) => {
                // Only files the bot saved: the parser's errors quote the file.
                let path = cx.confined_path("imports", std::path::Path::new(file), "IMPORT_FILE", "file")?;
                import::parse_csv(&std::fs::read_to_string(path)?, self.unit, &zone)?
            }
            (None, Some(workouts)) => import::from_chat(workouts, self.unit, &zone)?,
            _ => crate::bail!("ARGUMENT_REQUIRED", "Pass either file or workouts"),
        };
        import::import(cx.db, &history, &self.exercises, self.dry_run, cx.now, &cx.request_id)
    }
}
