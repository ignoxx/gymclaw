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
        let allowed = ["providers/crowd.rs", "lib.rs"];
        for rel in allowed {
            assert!(root.join(rel).exists(), "stale subprocess allowlist entry: {rel}");
        }
        let mut files = Vec::new();
        collect_rs(&root, &mut files);

        for path in files {
            let rel = path.strip_prefix(&root).unwrap().to_string_lossy();
            if allowed.iter().any(|a| *a == rel) {
                continue;
            }
            let body = fs::read_to_string(&path).unwrap();
            let prod = prod_part(&body);
            assert!(!prod.contains("Command::new"), "{rel} spawns a subprocess outside allowed providers");
        }
    }

    #[test]
    fn tools_never_import_telegram() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/tools");
        let mut files = Vec::new();
        collect_rs(&root, &mut files);
        assert!(!files.is_empty());

        for path in files {
            let body = fs::read_to_string(&path).unwrap();
            let prod = prod_part(&body);
            assert!(
                !prod.contains("crate::telegram"),
                "{} imports crate::telegram; tools push Effect::Coach or write to the outbox instead",
                path.display()
            );
        }
    }

    #[test]
    fn no_integration_tests_dir() {
        let tests_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests");
        assert!(!tests_dir.exists(), "tests live inline in #[cfg(test)] modules; do not create a tests/ dir");
    }

    #[test]
    fn every_module_has_doc_header() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut files = Vec::new();
        collect_rs(&root, &mut files);
        assert!(!files.is_empty());

        for path in files {
            let body = fs::read_to_string(&path).unwrap();
            let first = body.lines().next().unwrap_or("");
            assert!(
                first.starts_with("//!"),
                "{} must open with a `//!` module summary",
                path.strip_prefix(&root).unwrap().display()
            );
        }
    }
}
