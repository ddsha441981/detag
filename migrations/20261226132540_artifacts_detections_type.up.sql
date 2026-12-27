-- Artifact type 'detections' (P2-095, FR-D-04): a detect_only job
-- writes detections.json as its own artifact, next to mask.png
-- (type 'mask') and the minimal report (type 'report'). The
-- CHECK gains exactly one value; no row changes, no backfill.
ALTER TABLE artifacts DROP CONSTRAINT artifacts_type_check;
ALTER TABLE artifacts ADD CONSTRAINT artifacts_type_check CHECK (type IN (
    'output', 'mask', 'preview_before', 'preview_after',
    'report', 'batch_zip', 'detections'
));
