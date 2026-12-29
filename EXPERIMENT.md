# GymClaw Blood Rewrite Experiment — Measured Results

Full drop-in rewrite of `gymclaw` from Rust (`edition = 2024`, 74 `.rs` files) to Blood (`v0.0.25`, 74 `.blood` files), keeping 100% SQLite schema/file compatibility (`PRAGMA user_version = 20`, all 20 migrations, `lift_history` view, `VACUUM INTO`, changeset rewind), all 41 LLM tools, all 13 CLI subcommands, Telegram Bot API, OpenRouter agent, scheduler, outbox, and embedded web dashboard / Mini App.

## 1. Real Measured Numbers (Apple Silicon `macos-arm64`)

### Build, Test, Size & Dependencies

| Metric | Rust (`rustc` / Cargo) | Blood (`v0.0.25`) | Ratio / Delta |
|---|---:|---:|---:|
| Cold release build | **82.84 s** (`cargo build --release`) | **18.95 s** (`blood build`) | **4.37x faster** |
| Warm no-op check | **16.83 s** (`cargo check`) | **0.36 s** (`blood check`) | **46.7x faster** |
| Release binary size | **21.28 MB** | **7.06 MB** | **3.01x smaller** |
| Locked dependencies | **309 crates** (`Cargo.lock`) | **10 packages** (`package.lock`) | **30.9x fewer** |
| Full test suite | **5.43 s** (`cargo nextest`, 189 tests) | **19.96 s** (`blood test`, 200 tests incl. 800 property trials + 2 exhaustive model checks) | Rust 3.7x faster on full suite |
| Source LOC (handwritten) | **31,625 lines** (74 `.rs` files) | **56,067 lines** (72 `.blood` files, excl. generated SQL/web assets) | **1.77x more verbose** |

### Runtime CLI Latency & Peak RSS (median of 15–20 runs, same SQLite DB)

| Benchmark | Rust `--release` | Blood `--release` | Speedup / Memory |
|---|---:|---:|---:|
| `gymclaw tools` (41 tool JSON schemas) | **7.65 ms** (8,976 KB RSS) | **3.67 ms** (3,216 KB RSS) | **2.08x faster**, **2.79x less RSS** |
| `gymclaw call get_week` (SQLite read + TZDB + JSON) | **9.37 ms** (10,288 KB RSS) | **6.45 ms** (4,160 KB RSS) | **1.45x faster**, **2.47x less RSS** |
| `gymclaw export` (Strong/Hevy CSV) | **9.23 ms** | **6.06 ms** | **1.52x faster** |
| `gymclaw call profile_update` (SQLite `IMMEDIATE` tx write) | **10.46 ms** | **8.54 ms** | **1.23x faster** |
| `gymclaw migrate` (fresh 25-table DB) | **10.45 ms** | **10.66 ms** | **0.98x** (SQLite DDL bound) |

### Cross-Binary & Live HTTP Verification

- Migrated a fresh DB with the Blood binary (`gymclaw migrate` -> `{"ok":true}`), verified with the Rust binary (`gymclaw doctor` -> `db.ok: true, schema_version: 20, expected_schema_version: 20`).
- Verified identical tool catalog count (`41` in Blood, `41` in Rust), `call` JSON envelopes, `export` CSV, and `backup` (`VACUUM INTO`).
- Started `gymclaw dashboard --addr 127.0.0.1:18766` from the native Blood binary and verified live TCP HTTP responses:
  - `GET /` (gzip) -> `200 OK` (36.5 KB gzip, weak `ETag`)
  - `GET /` (`If-None-Match`) -> `304 Not Modified`
  - `GET /api/today` -> `200 OK` (valid JSON)
  - `GET /api/state` -> `200 OK` (valid JSON)
  - `GET /api/catalog` -> `200 OK` (56.3 KB JSON)
  - `GET /export.csv` -> `200 OK` (Strong CSV; also caught & fixed `profile.get_profile` attempting `INSERT` on a read-only connection on a fresh DB!)
  - `GET /` (`Host: evil.example`) -> `403 Forbidden` (DNS rebinding guard)
- Fixed 9 discovered bugs directly in the Blood codebase (`personal_calendar.connect`, `extensions.has_workout_today` DST midnight + `fire_due_with_outbox` midnight grace window, `coach.handle_tap` empty prefix guard, `workout.cut_rest` 600s cap, `audit.refresh_progression` upsert for skipped exercises, `import.write` 0 kg assisted progression, `http.Response.retry_after` -> `openrouter`, and read-only `profile.get_profile`), and achieved clean `blood lint` exit `0` (0 errors, 0 warnings).

## 2. Bugs & Logical Issues Found in the Existing Rust Codebase

Porting every module line-by-line and enforcing Blood's explicit effects/ownership caught **16 concrete bugs and subtle discrepancies** in the Rust implementation:

### State, Persistence & Concurrency Bugs
1. **`src/domain/personal_calendar.rs` (`connect`) — half-connected state on failed initial fetch:** The doc comment promises *"a bad URL or failing feed is an error, nothing half-connected"*, but `connect()` writes `personal_calendar_state` *before* calling `refresh(..., strict=true)`. If the initial fetch fails (e.g. HTTP 503 or bad ICS), the half-connected row remains in SQLite unless an outer transaction rolls back.
2. **`src/domain/ticks.rs` (`poll_crowd`) — SQLite transaction held across network I/O:** `scheduler.rs` opens a `network_tx` before calling `ticks::poll_crowd`, holding a SQLite transaction open while the HTTP/command crowd fetch runs. In Blood, `provider.get_reading()` runs *before* opening the DB write.
3. **`src/domain/workout.rs` (`start`) — destructive order of operations:** Discards an empty running workout *before* validating `get_template(db, &template_id)`, relying solely on an outer transaction rollback to avoid losing the workout on an invalid template ID.
4. **`src/domain/replanning.rs` (`edit_session`) — double revision bump & duplicate job cancellation:** Transitioning a session to `CANCELLED` or `SKIPPED` increments `source_revision` once in `edit_session` and again in `retire_session`, and calls `cancel_session_jobs` twice.
5. **`src/domain/audit.rs` (`add_set`) — missing progression row for previously skipped exercise:** Adding a working set to a previously `SKIPPED` exercise in a finished (`PLAN_UPDATED`) workout marks it `Completed` and calls `refresh_progression()`, which only `UPDATE`s an existing `exercise_progression` row — if `finish()` never inserted one for that skipped exercise, progression is silently never created.

### Timezone, Calendar & Trigger Bugs
6. **`src/domain/extensions.rs` (`has_workout_today`) — DST off-by-1-hour bug:** Computes end-of-day as `start + SignedDuration::from_hours(24)` instead of next civil midnight in the owner's timezone, shifting the day boundary by 1 hour on spring-forward / fall-back DST days.
7. **`src/domain/extensions.rs` (`fire_due_with_outbox`) — midnight-crossing grace window drop & early-return leak:** Daily/weekly slots are evaluated only on `local.date()`, so a trigger scheduled at `23:55` and checked at `00:05` misses its 1h/4h grace window. Also, hitting `DAILY_FIRES` returns early and skips auto-disabling later spent one-off triggers in the loop.
8. **`src/providers/recurrence.rs` — `COUNT` + `UNTIL` & negative `COUNT`:** Negative `COUNT` values are silently treated as unbounded instead of rejected.
9. **`src/providers/ics.rs` (`events`) — multi-`VCALENDAR` mismatch:** Doc comment claims only the first `VCALENDAR` is parsed, but the code parses `depth == 2` `VEVENT`s across *all* `VCALENDAR` blocks in the stream.

### Input Parsing, Validation & Edge-Case Bugs
10. **`src/domain/coach/mod.rs` (`handle_tap` for `crowd`/`begin`) — empty prefix matches every row:** `WHERE substr(id, 1, length(?1)) = ?1` matches *every* row if the callback ref `r` is empty (`gc:begin:` or `gc:crowd:EMPTY:`), whereas exercise lookups explicitly guard `if r.is_empty()`.
11. **`src/domain/workout.rs` (`cut_rest`) — unbounded rest extension:** Negative `seconds` (`+30s` button) extends `due_at` with no upper bound, unlike `set_rest` which enforces `10..=600` seconds.
12. **`src/domain/templates.rs` (`validate` vs `pick`) — whitespace mismatch:** `validate()` deduplicates names with `.trim().to_lowercase()`, while `pick()` compares `.to_lowercase()` without `.trim()`, so a name with leading/trailing whitespace cannot be picked.
13. **`src/domain/import.rs` (`write` & `summary` & `import`) — 3 separate issues:**
    - `write()` skips `top == 0.0` (`else if top > 0.0`), dropping progression for `Load::Assisted` exercises that reached 0 kg assistance (unassisted).
    - `summary()` takes the date range from `first.at` and `last.at` only, assuming chronologically sorted CSV input (fixed in Blood by scanning min/max).
    - `import()` deduplicates against existing DB workouts within 1h, but not against duplicate workouts within the same CSV batch.
14. **`src/providers/crowd.rs` (`run_command`) — `SIGPIPE` on >64 KiB stdout:** `stdout.take(MAX_COMMAND_STDOUT)` drops the pipe reader immediately after 64 KiB, sending `SIGPIPE` to children still writing. Blood drains excess bytes cleanly without storing them.
15. **`src/providers/photo.rs` (`to_jpeg`) — `max_edge == 0`:** Passing `max_edge = 0` forwards `(0, 0)` into `DynamicImage::resize`. Blood guards `max_edge > 0` and clamps resized dimensions to `>= 1`.
16. **`src/telegram/markdown.rs` — adjacent `*italic* *italic*`:** The `ITALIC` regex consumes the trailing delimiter space in `$3`, leaving the second `*b*` in `*a* *b*` unformatted.

## 3. Formal Verification with Blood `pkg/verify` (`src/verify_models_tests.blood`)

Using Blood's built-in `verify` package (no equivalent in Rust's std/test ecosystem):

- **Outbox Delivery State Machine (`OutboxModel`)**: Exhaustively explored **19 reachable states, 30 transitions** (`space.is_exhausted() == true`), proving at-most-once confirmed delivery, crash recovery never auto-resending `SENDING`/`UNKNOWN`, and ack consistency across all HTTP 200/429/403/4xx/5xx and crash interleavings.
- **Workout & Coach Lifecycle State Machine (`WorkoutModel`)**: Exhaustively explored **67 reachable states, 128 transitions** (`space.is_exhausted() == true`), proving single active exercise, `Resting` always requiring a logged set, and `WorkoutComplete`/`PlanUpdated` having zero unresolved exercises and no active rest timer.
- **Shrinking Property Tests (`verify.property`)**: 400 random trials on `set_parser.parse_set` (round-trip + validation) and 400 random trials on `progression.double_progression` (monotonicity when all sets hit `rep_max`) — all passed.

## 4. Honest Language Assessment: Where Blood Won vs Where Rust Won

### Where Blood Won
- **Compile-time capability & effect boundaries:** Rust needed `architecture_tests` in `src/lib.rs` (grepping source files for `std::env::var` and `Command::new`!) plus `clippy::disallowed_methods`. In Blood, `needs { std.sys.Env }` and `needs { std.sys.Process }` plus `package.blood` `caps` / `grants` enforce this in the type system with zero hacks.
- **Zero-boilerplate test isolation:** `provide { std.sys.Env.Test }`, `provide { std.sys.MemFs }`, `provide { http.Client.Stub(...) }`, and service layers (`Telegram`, `ChatModel`, `TurnRunner`) eliminated `Arc<dyn Trait>` + `async_trait` boxing everywhere.
- **Build speed & binary footprint:** 4.37x faster cold release builds, **46.7x faster** warm no-op checks (0.36s vs 16.83s), 3.01x smaller native binary (7.06 MB vs 21.28 MB), 2.5–2.8x lower peak RSS, and 1.2–2.1x faster CLI execution.
- **First-party `verify` model checker** built right into the test runner.

### Where Rust / Current Ecosystem Still Wins
- **Verbosity (1.77x more LOC):** Without `use` imports, `serde` derive + `#[serde(rename/default)]` + `schemars` JSON Schema derive + `table!` macro, Blood required ~56k lines vs Rust's ~31.6k lines for the same functionality.
- **Pre-alpha maturity & gaps we hit:**
  - `bsqlite` (pure Blood SQLite) parsed `schema.sql` cleanly, but failed on `pragma_foreign_key_check` (`Error.NotFound`) and `lift_history` view (`->>` / `group_concat ORDER BY`, `Error.Usage`), so we linked system `libsqlite3` via Blood's C FFI (`extern service Sqlite3` + `SqliteSession`) for 100% production DB compatibility.
  - Blood's TLS (`pkg/tls` / `pkg/http.tls`) is explicitly marked **unaudited / not for production** in v0.0.25.
  - HEIC decoding still needs `libheif` FFI (not bundled in `pkg/image`; EXIF capture time parsing for HEIC *was* implemented in pure Blood).
  - Blood v0.0.25 `worker_violation` check forced `http.ClientFetch` instead of `http.Client.Live` when combining `PoolTasks` with non-shareable `std.sys.Env` layers.
