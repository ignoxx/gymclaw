-- Drop tables for deleted features (goals, activities, gym_locations, agent_data)
-- and retired Google Calendar sync tables (replaced by read-only ICS feed).
DROP TABLE IF EXISTS goal;
DROP TABLE IF EXISTS activity;
DROP TABLE IF EXISTS gym_location;
DROP TABLE IF EXISTS agent_data;
DROP TABLE IF EXISTS calendar_event_snapshot;
DROP TABLE IF EXISTS calendar_sync_state;
DROP TABLE IF EXISTS calendar_write;
