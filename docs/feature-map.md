# gymclaw Feature Map

What exists from the owner's point of view, how it is reached, and how an agent verifies it
deterministically.

| Feature | How it is reached | Deterministic proof |
| --- | --- | --- |
| **Model-free workout coach** | Start a session, tap `gc:…` buttons (log, skip, cut rest, swap, busy, end) | `cargo test --no-default-features --lib domain::coach` (unit + `proptest` state machine) |
| **Typed set & block parser** | Reply `"9x80"`, `"80kg x 9"`, `"12 bw"`, `"90s"`, `"2 km"` during a workout | `cargo test --no-default-features --lib domain::set_parser` (unit + `proptest`) |
| **Progression & deloads** | Next weight/rep targets after finishing a workout | `cargo test --no-default-features --lib domain::progression` |
| **Week planning & replanning** | Agent tools (`plan_set`, `session_create`, `session_update`, `session_delete`) | `cargo test --no-default-features --lib domain::planning` + `gymclaw call <tool> '<json>'` |
| **Personal ICS busy feed & outbound `.ics`** | Incoming ICS URL (`providers::ics`, `recurrence`) + `GET /calendar/<token>.ics` | `cargo test --no-default-features --lib providers::recurrence` + `web::tests` |
| **Crowd tracking** | Background tick polling configured crowd source | `cargo test --no-default-features --lib domain::crowd` + `gymclaw crowd-test` |
| **Onboarding** | Fresh user `/start` interview & first-week draft | `cargo test --no-default-features --lib domain::onboarding` |
| **Outbox & reminders** | Proactive notifications & timed reminders (`notification_delivery`, `notification_job`) | `cargo test --no-default-features --lib runtime::outbox` + `domain::ticks` |
| **Web UI / Telegram Mini App** | Bot "Gym" menu button or `cargo run --no-default-features -- dashboard` on `:8766` | `node --check web/app.js && node --check web/sw.js` + `scripts/shot http://127.0.0.1:8766 /tmp/ui-390.png 390 844` (also check `320 568`) |
| **DB migrations & schema snapshot** | `gymclaw migrate` | `cargo test --no-default-features --lib schema_snapshot` |
| **Agent turn diagnosis & evals** | `gymclaw backfill`, `gymclaw rewind`, `gymclaw replay`, `gymclaw eval` (see `docs/turns.md`) | `cargo test --no-default-features --lib agent::` + `gymclaw eval` |
