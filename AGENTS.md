# gymclaw

- Build without system `libheif`: pass `--no-default-features` to cargo.
- Schema changes: add `src/db/migrations/<NNN>_<name>.sql`, register in `MIGRATIONS` (`src/db/mod.rs`), run `cargo test schema_snapshot`.
- Never test against a production DB; use temp copies.
