-- The gym chart, heat map and crowd model read readings by source and time; without this every read
-- scanned (and sorted) every reading ever polled.
CREATE INDEX IF NOT EXISTS ix_crowd_observation_source_observed_at
    ON crowd_observation (source, observed_at);
