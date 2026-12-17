-- Quality-report retention (P2-078, FR-Q-02): the P0-038 table has
-- no expiry, so retention per plan TTL had nowhere to live.
-- expires_at = created + plan result_ttl_hours, set by the persist
-- caller via detag_core::quality_reports::expiry_for_ttl (the
-- caller resolves the plan; the repo never knows a plan — the
-- artifacts.rs precedent). The three-step add (nullable ->
-- backfill -> NOT NULL) keeps the migration green even if a row
-- already exists: existing rows expire 6 h after creation, the
-- Free plan TTL. No writer existed before this ticket, so no row
-- exists anywhere — the backfill is belt and braces.
-- schema_version is the P2-075 report schema the row was written
-- under, so a future reader can reject a row it cannot read.
-- DEFAULT 1: 1 is the current and only schema version.
ALTER TABLE quality_reports ADD COLUMN expires_at TIMESTAMPTZ;
UPDATE quality_reports SET expires_at = created_at + interval '6 hours' WHERE expires_at IS NULL;
ALTER TABLE quality_reports ALTER COLUMN expires_at SET NOT NULL;
ALTER TABLE quality_reports ADD COLUMN schema_version INTEGER NOT NULL DEFAULT 1;
CREATE INDEX quality_reports_expires_at_idx ON quality_reports (expires_at);
