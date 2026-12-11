# gymclaw

One Rust binary: Telegram bot, agent loop, scheduler, and training domain over one SQLite DB.

## Domain principles (judgment calls)
- **The agent is the brain**: code owns deterministic mechanics, defaults, warnings, and raw actions (taps, set logging, rest timers, reminders, idempotency, validation); planning decisions, slot selection, and exceptions belong to the agent. Rules are defaults plus warnings, never refusals or silent rewrites. Training preferences belong in agent context, not hardcoded in Rust.
- **Owner complaints get the general capability**: fix the whole class of request, not a narrow verb per complaint.
- **No valueless messages**: silence is the default; suppress empty/unchanged wakes at the emit source, not via an output filter.

## Glossary (owner's word → code)
- **session** = `planned_session`; **workout** = `workout_session` (+ `workout_exercise`, `set_log`)
- **workout plan / template** = `workout_template`; **the plan** = `onboarding_state.plan_text` (`split_json` = default rotation)
- **coach** = model-free workout loop (`src/domain/coach/mod.rs`); **agent** = LLM loop (`src/agent/`)
- **event** = `agent_event` (decision events wake the agent); **delivery / outbox** = `notification_delivery` (all proactive sends)

## Repo gotchas
- Build without system `libheif`: pass `--no-default-features` to cargo.
- Schema changes: add `src/db/migrations/<NNN>_<name>.sql`, register in `MIGRATIONS` (`src/db/mod.rs`), run `cargo test schema_snapshot`.
- Web UI (Mini-App-first): verify at 320px and 390px with `scripts/shot`. Never test against prod DB.
