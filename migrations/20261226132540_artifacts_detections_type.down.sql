-- Roll back the P2-095 'detections' artifact type. Fails if a
-- 'detections' row exists — delete those artifacts first (they
-- only exist on phase-2 dev data; no production row can exist
-- before the P2-095 handler ships).
ALTER TABLE artifacts DROP CONSTRAINT artifacts_type_check;
ALTER TABLE artifacts ADD CONSTRAINT artifacts_type_check CHECK (type IN (
    'output', 'mask', 'preview_before', 'preview_after',
    'report', 'batch_zip'
));
