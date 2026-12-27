-- One artifact of each type per job (P2-095): a job produces one
-- output, one mask, one report, one detections document — never
-- two of a kind. The unique index makes the worker's artifact
-- writes retry-safe: a retried job re-inserts the same three
-- rows and the ON CONFLICT update refreshes them instead of
-- duplicating them. No writer exists yet (the first insert lands
-- with P2-095), so no duplicate can exist to break the index.
CREATE UNIQUE INDEX artifacts_job_type_unique_idx ON artifacts (job_id, type);
