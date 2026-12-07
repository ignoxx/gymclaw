//! gymclaw: a private Telegram gym coach. One binary owns the bot, the agent, the scheduler and the
//! training domain over one SQLite file.
pub mod agent;
pub mod config;
pub mod db;
pub mod domain;
pub mod error;
pub mod providers;
pub mod runtime;
pub mod telegram;
pub mod time;
pub mod tools;
pub mod web;

#[cfg(test)]
mod architecture_tests {
    use std::fs;
    use std::path::{Path, PathBuf};

    fn collect_rs(dir: &Path, out: &mut Vec<PathBuf>) {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                collect_rs(&path, out);
            } else if path.extension().and_then(|s| s.to_str()) == Some("rs") {
                out.push(path);
            }
        }
    }

    /// Production code preceding the file's trailing `#[cfg(test)] mod ... {` block.
    /// Does not truncate at top-level `#[cfg(test)] mod foo;` declarations.
    fn prod_part(source: &str) -> &str {
        for (idx, _) in source.match_indices("#[cfg(test)]") {
            let after = &source[idx + "#[cfg(test)]".len()..];
            let trimmed = after.trim_start();
            if let Some(rest) = trimmed.strip_prefix("mod ") {
                let header = rest.lines().next().unwrap_or("");
                if header.contains('{') {
                    return &source[..idx];
                }
            }
        }
        source
    }

    #[test]
    fn domain_never_imports_web_agent_tools_or_telegram_client() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/domain");
        let mut files = Vec::new();
        collect_rs(&root, &mut files);
        assert!(!files.is_empty());

        let forbidden = ["crate::web", "crate::agent", "crate::tools", "crate::telegram::client"];
        for path in files {
            let body = fs::read_to_string(&path).unwrap();
            let prod = prod_part(&body);
            for pat in forbidden {
                assert!(
                    !prod.contains(pat),
                    "{} references forbidden layer `{pat}` in production code",
                    path.display()
                );
            }
        }
    }

    #[test]
    fn env_vars_are_read_only_in_config() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut files = Vec::new();
        collect_rs(&root, &mut files);

        for path in files {
            let rel = path.strip_prefix(&root).unwrap().to_string_lossy();
            if rel == "config.rs" || rel == "lib.rs" {
                continue;
            }
            let body = fs::read_to_string(&path).unwrap();
            let prod = prod_part(&body);
            assert!(!prod.contains("std::env::var"), "{rel} reads env vars directly; use crate::config");
        }
    }

    #[test]
    fn subprocesses_are_restricted_to_allowed_modules() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut files = Vec::new();
        collect_rs(&root, &mut files);

        for path in files {
            let rel = path.strip_prefix(&root).unwrap().to_string_lossy();
            if rel == "providers/crowd.rs" || rel == "lib.rs" || rel == "agent/backfill.rs" {
                continue;
            }
            let body = fs::read_to_string(&path).unwrap();
            let prod = prod_part(&body);
            assert!(!prod.contains("Command::new"), "{rel} spawns a subprocess outside allowed providers");
        }
    }
}
