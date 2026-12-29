# gymclaw (Blood runtime)

- Built with Blood (`v0.0.26`) workspace (`workspace.blood`: pure library `lib/` + CLI binary `cli/`) linking system `libsqlite3` and `libheif` (`lib/package.blood`).
- Schema changes: add `lib/src/db/migrations/<NNN>_<name>.sql`, regenerate `lib/src/db/schema_sql.blood`, and run `blood test lib/src/db/mod.blood`.
- Web asset changes: regenerate `lib/src/web/assets.blood` from `web/` and run `blood test lib/src/web/assets.blood`.
- Finish gate: `blood check --frozen && blood lint --frozen && blood test --frozen && blood build --frozen gymclaw_cli.main -o gymclaw`.
- Never test against a production DB; use in-memory SQLite (`gymclaw.db.test_db()`) or temp copies.
