-- Auto-expiring temporary notes (YYYY-MM-DD local date; NULL = lasting note).
ALTER TABLE agent_note ADD COLUMN expires_at TEXT;
