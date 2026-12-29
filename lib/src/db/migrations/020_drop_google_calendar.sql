-- Drop the remaining Google Calendar OAuth table and dead columns (replaced by read-only ICS feed).
DROP TABLE IF EXISTS calendar_credential;

-- planned_session.calendar_event_id has a UNIQUE constraint, so rebuild (foreign keys are off while migrating).
CREATE TABLE planned_session_new (
	id VARCHAR NOT NULL,
	week_id VARCHAR NOT NULL,
	workout_template_id VARCHAR,
	status VARCHAR NOT NULL,
	planned_start_at DATETIME NOT NULL,
	planned_end_at DATETIME NOT NULL,
	prep_start_at DATETIME NOT NULL,
	leave_home_at DATETIME NOT NULL,
	user_locked BOOLEAN NOT NULL,
	source_revision INTEGER NOT NULL,
	created_at DATETIME NOT NULL,
	updated_at DATETIME NOT NULL,
	workout_plan_json JSON DEFAULT '{}' NOT NULL,
	follows_session_id VARCHAR REFERENCES planned_session (id),
	PRIMARY KEY (id),
	CHECK (status IN ('TENTATIVE','COMMITTED','STARTED','COMPLETED','CANCELLED','SKIPPED','MISSED'))
);
INSERT INTO planned_session_new (
	id, week_id, workout_template_id, status, planned_start_at, planned_end_at,
	prep_start_at, leave_home_at, user_locked, source_revision, created_at, updated_at,
	workout_plan_json, follows_session_id
)
SELECT
	id, week_id, workout_template_id, status, planned_start_at, planned_end_at,
	prep_start_at, leave_home_at, user_locked, source_revision, created_at, updated_at,
	workout_plan_json, follows_session_id
FROM planned_session;
DROP TABLE planned_session;
ALTER TABLE planned_session_new RENAME TO planned_session;
CREATE INDEX ix_planned_session_week_id ON planned_session (week_id);

ALTER TABLE runtime_settings DROP COLUMN calendar_writes_enabled;
