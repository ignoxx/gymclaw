-- Which built-in session reminders are enabled (get_ready, leave, start, no_show).
ALTER TABLE user_profile ADD COLUMN session_reminders JSON NOT NULL DEFAULT '["leave","no_show"]';
