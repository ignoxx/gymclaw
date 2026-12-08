# Agent turns: capture, copy, query

Every agent turn is logged in full when `GYMCLAW_TURN_LOG_DIR` is set (the image sets it to
`data/turns`). The events and their fields are documented in
[`src/agent/turnlog.rs`](../src/agent/turnlog.rs).

The files hold full prompts (chat, notes, calendar), so they're owner-only (0600). Keep copies that
way and never commit them.

## Query with DuckDB

```sql
-- One row per event, every day file.
CREATE VIEW ev AS SELECT * FROM read_json_auto('~/gymclaw-turns/turns/*.jsonl', union_by_name = true);

-- Turns that went wrong, newest first.
SELECT ts, run, flags, error, reply FROM ev WHERE ev = 'run_end' AND (NOT ok OR flags IS NOT NULL) ORDER BY ts DESC;

-- Steps and tokens per run, and which release served it.
SELECT i.run, i.commit, i.model, count(*) AS steps, sum(o.usage.input) AS input, sum(o.usage.output) AS output
FROM ev i JOIN ev o ON o.run = i.run AND o.ev = 'llm_output'
WHERE i.ev = 'llm_input' GROUP BY ALL ORDER BY min(i.ts) DESC;

-- Tools that fail most.
SELECT name, count(*) FILTER (WHERE NOT ok) AS failed, count(*) AS calls FROM ev WHERE ev = 'tool' GROUP BY name ORDER BY failed DESC;

-- Typed sets the coach couldn't read (parser improvements).
SELECT ts, text, error FROM ev WHERE ev = 'fast' AND flow = 'text' AND NOT handled;
```

## Rewind a turn

`gymclaw rewind <run> --db copy.db --turns ~/gymclaw-turns/turns` undoes that run's tool calls on a
DB copy from their inverse changesets, so `gymclaw replay` starts from the state the turn saw. A row
changed since (a later turn, a tap) aborts the rewind without writing: rewind later runs first.
