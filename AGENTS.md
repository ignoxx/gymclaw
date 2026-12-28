# gymclaw (Blood runtime)

- Built with Blood (`v0.0.26`) linking system `libsqlite3` and `libheif` (`package.blood`).
- Schema changes: add `src/db/migrations/<NNN>_<name>.sql`, regenerate `src/db/schema_sql.blood`, and run `blood test src/db/mod.blood`.
- Web asset changes: regenerate `src/web/assets.blood` from `web/` and run `blood test src/web/assets.blood`.
- Finish gate: `blood check && blood lint && blood test && blood build`.
- Never test against a production DB; use in-memory SQLite (`gymclaw.db.test_db()`) or temp copies.
