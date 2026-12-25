# Self-hosting gymclaw

gymclaw is a single-owner app: one deployment, one Telegram user, one gym. Run your own copy.

## What you need

- A host with Docker (any small VPS works; it has to stay on, since gymclaw runs your week on a schedule).
- A Telegram bot token from [@BotFather](https://t.me/BotFather) and your numeric Telegram user ID
  (for example from [@userinfobot](https://t.me/userinfobot)).
- An [OpenRouter](https://openrouter.ai) API key. Set a spending limit on it.
- Optional: a read-only [workout calendar](#workout-calendar-read-only) subscription and a
  read-only [personal calendar](#personal-calendar-read-only) ICS feed.
- Optional: a live check-in count for your gym ([crowd data](crowd.md)). Without it, gymclaw
  still plans and coaches; it just can't pick quiet hours from data.

## Deploy

```bash
git clone https://github.com/ignoxx/gymclaw && cd gymclaw
cat > .env <<'EOF'
GYMCLAW_TELEGRAM_USER_ID=123456789
TELEGRAM_BOT_TOKEN=...
OPENROUTER_API_KEY=...
TZ=Europe/Berlin
EOF
docker compose up -d --build
```

Every setting is an environment variable; this table is the full list, and `.env.example` mirrors it.

| Variable | Required | Notes |
| --- | --- | --- |
| `GYMCLAW_TELEGRAM_USER_ID` | yes | The only Telegram user the bot answers. |
| `TELEGRAM_BOT_TOKEN` | yes | |
| `OPENROUTER_API_KEY` | yes | |
| `TZ` | no | Docker only: your IANA timezone; compose passes it on as `GYMCLAW_TIMEZONE`. Default `Europe/Berlin`. |
| `GYMCLAW_TIMEZONE` | no | Seeds the profile timezone on first start; later changes go through the profile. Default `Europe/Berlin`. |
| `GYMCLAW_MODEL` | no | OpenRouter chat model. Default `anthropic/claude-haiku-5.5`. |
| `GYMCLAW_PROVIDER` | no | OpenRouter provider tried first (e.g. `inference-net/fp4`). Unset or `auto`: OpenRouter picks. |
| `GYMCLAW_MODEL_VISION` | no | Reads photos (scale, plan screenshots). Default: `GYMCLAW_MODEL`. |
| `GYMCLAW_MODEL_AUDIO` | no | Transcribes voice notes; needs audio input. Default `google/gemini-3.5-flash-lite`. Adds ~1–3 s before a spoken set is logged. |
| `GYMCLAW_MODEL_CURATOR` | no | Silent post-turn memory curator model (saves missed preferences/plan changes). Default: `GYMCLAW_MODEL`. |
| `GYMCLAW_DASHBOARD_HOST` | no | Public HTTPS hostname of the dashboard behind your reverse proxy. The bot's Telegram menu button opens it as a Mini App. |
| `EGRESS_EXTRA_HOSTS` | no | Docker: extra hosts the egress proxy allows, e.g. your gym's crowd API or personal calendar feed. |
| `GYMCLAW_IMAGE_TAG` | no | Docker: image tag to run. Default `main`; a commit sha rolls back. |
| `GYMCLAW_DATA_DIR`, `GYMCLAW_DB` | no | Data directory (default `data`) and DB (default `<data dir>/gymclaw.db`). |
| `GYMCLAW_ASSETS_DIR`, `GYMCLAW_CROWD_CONFIG` | no | Exercise pictures (default `assets/workout-guide`) and [crowd source](crowd.md) (default `data/crowd-config.json`). |
| `GYMCLAW_TURN_LOG_DIR` | no | Where full agent turns are logged (`src/agent/turnlog.rs`); unset logs none. The image sets `data/turns`. |
| `GYMCLAW_BACKUP_KEEP` | no | How many archives `backup.sh` keeps; set it on the command (`GYMCLAW_BACKUP_KEEP=30 backup.sh`). Default 14. |
| `GYMCLAW_ALLOW_DIRECT_EGRESS` | no | `1` lets the container start with direct internet access (`docker run` only; compose never passes it). Local testing only. |

The stack is three containers: gymclaw (one Rust binary: bot, agent, coach, scheduler), an egress
proxy with a host allowlist, and the dashboard, the Mini App behind the bot's "Gym" menu button.
Reverse-proxy setup, backups and moving hosts: [deploy/README.md](../deploy/README.md).

## First run

1. **Verify the stack:** `docker compose exec gymclaw gymclaw doctor`
2. **Open your bot in Telegram and tap Start.** It asks three quick questions (goal; days and gym or
   home; your city, for timezone and kg/lb). Send a photo of your plan, a Strong/Hevy CSV
   export, or let it build one. Finishing setup turns on reminders and weekly planning automatically.
3. **Optional integrations:** subscribe to your workouts from any calendar app via the
   [read-only workout feed](#workout-calendar-read-only), and connect a read-only
   [personal calendar](#personal-calendar-read-only) so gymclaw avoids your meetings.

## Workout calendar (read-only)

The dashboard's settings hold a private `/calendar/<token>.ics` link. Subscribe to it from Apple,
Google or any calendar app to see your planned workouts; it always shows the current plan. It is
read-only: move or cancel a workout in Telegram or the Mini App, not in the calendar app.

## Personal calendar (read-only)

Your everyday calendar can block workout slots without gymclaw getting write access. It is read as
an ICS feed; gymclaw only GETs it and keeps busy start and end times, no titles or notes.

1. Apple Calendar: right-click the calendar → **Share Calendar…** → tick **Public Calendar** → copy
   the `webcal://…` link. (Google's **Secret address in iCal format** works the same way.)
2. On the Docker host, run `scripts/connect-personal-calendar` and paste the link at the hidden
   prompt. It checks the feed host is in `EGRESS_EXTRA_HOSTS` and connects it through stdin, so the
   link never lands in argv or shell history. `personal_calendar_status` shows its health.

The feed refreshes at most every 5 minutes. Events marked **Free** and cancelled events don't block.
A failed fetch keeps the last known blockers. Anyone holding the link can read the calendar; to
stop, call `personal_calendar_disconnect`, then turn off **Public Calendar** to revoke the link.

## Runtime authority

Reminders, rest timers and the Sunday plan run inside `gymclaw serve`. Finishing setup turns
reminders and weekly planning on automatically; crowd polling stays off until you ask. Ask the bot ("turn on reminders, and poll the gym's crowd"),
or:

```bash
docker compose exec gymclaw gymclaw call runtime_resume '{"owner_asked": true, "crowd_polling": true}'
```

`runtime_pause` stops everything; `runtime_resume` brings it back. `runtime_status` shows what's on.

## When a message goes missing

Proactive messages go through an outbox with delivery receipts; `deliveries` lists them. A delivery
stuck in SENDING or UNKNOWN is never retried automatically, since Telegram has no exactly-once
send. The bot asks you whether it arrived; you can also check the chat and resolve it:

```bash
docker compose exec gymclaw gymclaw call delivery_resolve '{"delivery_id": "ID", "outcome": "not-sent"}'
```

`not-sent` queues it again; `sent` closes it.

## Running it without Docker

Rust stable. The default `heic` feature (iPhone photos) needs system libheif ≥ 1.17 (Debian:
`libheif-dev` from bookworm-backports; macOS: `brew install libheif`); build with
`--no-default-features` without it.

```bash
cargo build --release
set -a; source .env; set +a   # .env is not loaded automatically; set GYMCLAW_TIMEZONE there, not TZ
target/release/gymclaw migrate   # create or upgrade data/gymclaw.db
target/release/gymclaw serve     # the bot
```

The container entrypoint runs `migrate` on every start; `serve` does not.

## Things to know

- `gymclaw call <tool> '<json>'` runs any agent tool by hand, exactly as the agent would (`-` reads
  the JSON from stdin); `gymclaw tools` lists them with their schemas.
- The DB and backups hold your private feed links and chat history ([SECURITY.md](../SECURITY.md)).
- Only one instance per bot token ([moving hosts](../deploy/README.md#moving-hosts)).
