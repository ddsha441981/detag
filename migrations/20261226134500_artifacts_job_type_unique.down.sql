-- Roll back the P2-095 (job_id, type) uniqueness on artifacts.
DROP INDEX IF EXISTS artifacts_job_type_unique_idx;
