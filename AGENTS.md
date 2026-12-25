# gymclaw

- Optional iPhone HEIC decoding needs system `libheif`: pass `--features heic` (Docker/CI enable it).
- Schema changes: add `src/db/migrations/<NNN>_<name>.sql`, register in `MIGRATIONS` (`src/db/mod.rs`), run `cargo test schema_snapshot`.
- Never test against a production DB; use temp copies.
