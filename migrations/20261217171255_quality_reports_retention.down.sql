-- Down migration for P2-078 (quality-report retention).
DROP INDEX IF EXISTS quality_reports_expires_at_idx;
ALTER TABLE quality_reports DROP COLUMN IF EXISTS schema_version;
ALTER TABLE quality_reports DROP COLUMN IF EXISTS expires_at;
