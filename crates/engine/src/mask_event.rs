//! Mask snapshots in job events — P2-018 (ADR-0086, FR-J-04, FR-D-04).
//!
//! A snapshot is one per-stage mask for a job, carried in a
//! `job_events` row of `type = 'stage'` so the UI (FR-J-04: stage +
//! percent via SSE and polling) and debug tooling can replay a job's
//! masks without touching artifacts. The payload embeds the
//! [`RegionSet`] JSON as a nested `mask` object — the shape P2-012's
//! `rle.rs` header foresaw ("P2-018 embeds `RegionSet` JSON (whose
//! `rle_mask` shapes carry these runs) in job events") and the
//! seam `RegionSet::to_value` was built for.
//!
//! # Payload
//!
//! `{"event": "mask_snapshot", "stage": "detect" | "detect_refine",
//! "space": "decoded", "mask": {…RegionSet…}}`. The `space` tag is
//! a VALIDATED const, not an advisory label: [`MaskSnapshot::from_json`]
//! rejects any value other than `"decoded"` (ADR-0085 pins every
//! region to decoded space — the post-orientation pixels detectors
//! see). The `stage` is the closed [`MaskStage`] enum: `detect` is
//! the raw detector output before the P2-015 merge,
//! `detect_refine` is the post-merge refined mask — the mask the
//! pipeline actually inpaints. `detect_refine` is a snapshot point
//! INSIDE the detect stage, not a pipeline stage and not a metrics
//! label (the metrics vocabulary is `intake`, `detect`, `mask`,
//! `inpaint`, `encode`, `qc`); it must never be passed to
//! `QueueHooks::stage_finished`.
//!
//! # Size cap
//!
//! The serialized payload JSON is capped at
//! [`MAX_MASK_SNAPSHOT_BYTES`] (128 KiB), enforced in
//! [`MaskSnapshot::new`] — a snapshot that would bloat SSE/polling
//! or the jsonb row is rejected at construction, never stored. The
//! estimate behind the number is in ADR-0086: a dense 4000×300 text
//! band is ≈6k RLE runs ≈ 20–30 KB, so 128 KiB holds it with 4×+
//! headroom, while a pathological mask (100k+ runs, MBs) fails
//! closed. No denser packing: the runs `Vec<u32>` stays the wire
//! form (the `rle.rs` note does not trigger).
//!
//! # What this does NOT do
//!
//! No caller yet: the detectors that PRODUCE masks land in E2.3 and
//! the pipeline stages that would record snapshots land in Phase 3
//! — like the P2-003–P2-017 parse-only pieces, this ticket ships
//! the type + its proof and no fake caller was invented to hide
//! that. The DB write lives in `detag_core::repos::job_events`
//! (`record_stage_event` + `mask_snapshot_events_for_job`); this
//! module is pure and takes no pool. No fuzz: same reasoning as
//! P2-013–P2-017 — validated integers + a closed enum + JSON the
//! RegionSet validator already fail-closes. Property tests belong
//! to P2-019 (RLE roundtrip etc.), not this ticket.

use crate::region::{RegionError, RegionSet};
use serde::{Deserialize, Serialize};

/// Max serialized payload JSON bytes for one mask snapshot (128 KiB).
/// See ADR-0086 for the estimate behind the number.
pub const MAX_MASK_SNAPSHOT_BYTES: usize = 131_072;

/// The event tag every mask-snapshot payload carries — the tag the
/// core reader filters on (`payload ->> 'event' = 'mask_snapshot'`).
pub const MASK_SNAPSHOT_EVENT: &str = "mask_snapshot";

/// The space tag every mask-snapshot payload carries. Snapshots are
/// always decoded-space (ADR-0085); the reader rejects anything else.
pub const MASK_SNAPSHOT_SPACE: &str = "decoded";

/// The snapshot point inside the detect stage. Closed: a typo'd
/// stage can never silently land in `job_events`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MaskStage {
    /// Raw detector output, before the P2-015 hint/detection merge.
    Detect,
    /// Post-merge refined mask — the mask the pipeline inpaints.
    DetectRefine,
}

impl MaskStage {
    /// The wire string (`"detect"` / `"detect_refine"`).
    pub fn as_str(self) -> &'static str {
        match self {
            MaskStage::Detect => "detect",
            MaskStage::DetectRefine => "detect_refine",
        }
    }
}

/// Why a mask snapshot failed to build or parse. No panics: every
/// rejection is a value.
#[derive(Debug, thiserror::Error)]
pub enum MaskSnapshotError {
    /// The snapshot itself is malformed (wrong event/space tag).
    #[error("invalid mask snapshot: {0}")]
    Invalid(String),
    /// The serialized payload is over the cap.
    #[error("mask snapshot payload is {0} bytes, over the {MAX_MASK_SNAPSHOT_BYTES} byte cap")]
    TooLarge(usize),
    /// The embedded region set failed to validate.
    #[error("invalid region set: {0}")]
    Region(#[from] RegionError),
    /// The JSON failed to parse (syntax, wrong types, unknown
    /// fields — `deny_unknown_fields` makes the last one an error).
    #[error("mask snapshot JSON failed to parse: {0}")]
    Serde(#[from] serde_json::Error),
}

/// One per-stage mask snapshot: the stage, the decoded-space tag,
/// and the region set whose `rle_mask` shapes carry the RLE runs.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub struct MaskSnapshot {
    /// Always `"mask_snapshot"` — the event tag the core reader
    /// filters on.
    pub event: String,
    /// Which snapshot point inside the detect stage produced this.
    pub stage: MaskStage,
    /// Always `"decoded"` — snapshots are decoded-space by
    /// construction (ADR-0085); the reader rejects anything else.
    pub space: String,
    /// The mask itself: boxes, polygons, and RLE shapes in
    /// decoded-space pixels.
    pub mask: RegionSet,
}

impl MaskSnapshot {
    /// Build a snapshot, validating the region set first and then
    /// enforcing the size cap on the serialized payload — a snapshot
    /// that would bloat SSE/polling or the jsonb row is rejected
    /// here, never stored.
    pub fn new(stage: MaskStage, mask: RegionSet) -> Result<Self, MaskSnapshotError> {
        mask.validate()?;
        let snapshot = Self {
            event: MASK_SNAPSHOT_EVENT.to_string(),
            stage,
            space: MASK_SNAPSHOT_SPACE.to_string(),
            mask,
        };
        let len = snapshot.to_json().len();
        if len > MAX_MASK_SNAPSHOT_BYTES {
            return Err(MaskSnapshotError::TooLarge(len));
        }
        Ok(snapshot)
    }

    /// Serialize to the exact JSON the schema pins (field order:
    /// `event`, `stage`, `space`, `mask`). Deterministic: the same
    /// snapshot always yields the same bytes (FR-D-06).
    pub fn to_json(&self) -> String {
        // Infallible in practice: every field is a serde type with no
        // custom serializer, so `to_string` cannot fail on a value
        // this struct can hold (the expect documents the invariant
        // rather than threading a Result through every caller).
        serde_json::to_string(self).expect("MaskSnapshot is serializable by construction")
    }

    /// Serialize to a [`serde_json::Value`] (for embedding in a
    /// `job_events` payload from the core writer).
    pub fn to_value(&self) -> serde_json::Value {
        // Same invariant as `to_json` (see there).
        serde_json::to_value(self).expect("MaskSnapshot is serializable by construction")
    }

    /// Parse JSON, fail-closed: unknown fields and unknown stages
    /// are rejected by serde, a wrong or missing event/space tag is
    /// rejected here, the embedded region set is validated, and the
    /// canonical re-serialization is capped — a stored payload that
    /// parses was accepted at construction.
    pub fn from_json(json: &str) -> Result<Self, MaskSnapshotError> {
        let snapshot: Self = serde_json::from_str(json)?;
        if snapshot.event != MASK_SNAPSHOT_EVENT {
            return Err(MaskSnapshotError::Invalid(format!(
                "event is {:?}, expected {:?}",
                snapshot.event, MASK_SNAPSHOT_EVENT
            )));
        }
        if snapshot.space != MASK_SNAPSHOT_SPACE {
            return Err(MaskSnapshotError::Invalid(format!(
                "space is {:?}, expected {:?}",
                snapshot.space, MASK_SNAPSHOT_SPACE
            )));
        }
        snapshot.mask.validate()?;
        let len = snapshot.to_json().len();
        if len > MAX_MASK_SNAPSHOT_BYTES {
            return Err(MaskSnapshotError::TooLarge(len));
        }
        Ok(snapshot)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::region::{Region, RegionKind, RegionShape};
    use crate::rle::{decode_rle, encode_rle};

    fn box_region(x: u32, y: u32, w: u32, h: u32) -> Region {
        Region {
            shape: RegionShape::Box {
                x,
                y,
                width: w,
                height: h,
            },
            kind: RegionKind::Template,
            confidence: 0.9,
            source_model: Some("template-pack v3".to_string()),
        }
    }

    fn two_box_set() -> RegionSet {
        RegionSet::new(
            800,
            600,
            vec![box_region(10, 20, 100, 50), box_region(300, 400, 60, 60)],
        )
    }

    /// A valid RLE region for `width` x `height` whose runs are
    /// `n - 1` ones plus a final run making the sum the area — the
    /// dial that sizes a snapshot payload almost exactly.
    fn rle_region(width: u32, height: u32, n_runs: usize) -> Region {
        let area = u64::from(width) * u64::from(height);
        let mut runs = vec![1u32; n_runs - 1];
        runs.push((area - (n_runs as u64 - 1)) as u32);
        Region {
            shape: RegionShape::RleMask {
                width,
                height,
                runs,
            },
            kind: RegionKind::Text,
            confidence: 0.8,
            source_model: Some("dbnet v1".to_string()),
        }
    }

    #[test]
    fn roundtrip_box_regions() {
        let snapshot = MaskSnapshot::new(MaskStage::Detect, two_box_set()).unwrap();
        let json = snapshot.to_json();
        assert!(json.contains(r#""event":"mask_snapshot""#));
        assert!(json.contains(r#""stage":"detect""#));
        assert!(json.contains(r#""space":"decoded""#));
        let back = MaskSnapshot::from_json(&json).unwrap();
        assert_eq!(back, snapshot);
        assert_eq!(back.stage, MaskStage::Detect);
        assert_eq!(back.mask.regions.len(), 2);
    }

    #[test]
    fn roundtrip_detect_refine_rle_carries_the_mask() {
        // A real mask, not just metadata: encode it, snapshot it,
        // parse it back, decode it — the pixels must survive.
        let width = 8;
        let height = 4;
        let mask: Vec<bool> = (0..width * height).map(|i| i % 3 == 0).collect();
        let runs = encode_rle(&mask, width, height).unwrap();
        let set = RegionSet::new(
            width,
            height,
            vec![Region {
                shape: RegionShape::RleMask {
                    width,
                    height,
                    runs,
                },
                kind: RegionKind::Text,
                confidence: 0.8,
                source_model: Some("dbnet v1".to_string()),
            }],
        );
        let snapshot = MaskSnapshot::new(MaskStage::DetectRefine, set).unwrap();
        assert_eq!(snapshot.stage.as_str(), "detect_refine");
        let back = MaskSnapshot::from_json(&snapshot.to_json()).unwrap();
        assert_eq!(back, snapshot);
        let RegionShape::RleMask { runs, .. } = &back.mask.regions[0].shape else {
            panic!("expected an RLE shape back");
        };
        assert_eq!(decode_rle(runs, width, height).unwrap(), mask);
    }

    #[test]
    fn cap_rejects_oversize_snapshot() {
        // 70k runs on an 8000x8000 mask: ~140 KB of JSON, over the
        // 128 KiB cap — a pathological mask fails closed.
        let set = RegionSet::new(8000, 8000, vec![rle_region(8000, 8000, 70_000)]);
        let err = MaskSnapshot::new(MaskStage::Detect, set).unwrap_err();
        let MaskSnapshotError::TooLarge(len) = err else {
            panic!("expected TooLarge, got {err:?}");
        };
        assert!(
            len > MAX_MASK_SNAPSHOT_BYTES,
            "len {len} should exceed the cap"
        );
    }

    #[test]
    fn cap_boundary_accepts_just_under_and_rejects_just_over() {
        // Dial the run count until the canonical payload sits just
        // under the cap, then one run further — the constructor's
        // decision must match the measured size on both sides.
        let mut n = 60_000usize;
        let under_len = loop {
            let set = RegionSet::new(8000, 8000, vec![rle_region(8000, 8000, n)]);
            let snapshot = MaskSnapshot::new(MaskStage::Detect, set).unwrap();
            let len = snapshot.to_json().len();
            if len <= MAX_MASK_SNAPSHOT_BYTES && len > MAX_MASK_SNAPSHOT_BYTES - 100 {
                break len;
            }
            // Each added run costs exactly 2 JSON bytes (`,1`); step
            // to just under the cap from the measured length.
            assert!(
                len <= MAX_MASK_SNAPSHOT_BYTES,
                "overshot the cap at n={n} len={len}"
            );
            let step = (MAX_MASK_SNAPSHOT_BYTES - 50 - len) / 2;
            assert!(step > 0, "no step left at n={n} len={len}");
            n += step;
        };
        assert!(under_len <= MAX_MASK_SNAPSHOT_BYTES);
        // Grow one run at a time until the constructor refuses.
        loop {
            n += 1;
            let set = RegionSet::new(8000, 8000, vec![rle_region(8000, 8000, n)]);
            match MaskSnapshot::new(MaskStage::Detect, set) {
                Ok(snapshot) => {
                    assert!(snapshot.to_json().len() <= MAX_MASK_SNAPSHOT_BYTES);
                }
                Err(MaskSnapshotError::TooLarge(len)) => {
                    assert!(len > MAX_MASK_SNAPSHOT_BYTES);
                    return;
                }
                Err(err) => panic!("expected Ok or TooLarge, got {err:?}"),
            }
        }
    }

    #[test]
    fn from_json_rejects_unknown_stage() {
        let json = MaskSnapshot::new(MaskStage::Detect, two_box_set())
            .unwrap()
            .to_json()
            .replace(r#""stage":"detect""#, r#""stage":"bogus""#);
        assert!(matches!(
            MaskSnapshot::from_json(&json),
            Err(MaskSnapshotError::Serde(_))
        ));
    }

    #[test]
    fn from_json_rejects_wrong_space() {
        let json = MaskSnapshot::new(MaskStage::Detect, two_box_set())
            .unwrap()
            .to_json()
            .replace(r#""space":"decoded""#, r#""space":"original""#);
        assert!(matches!(
            MaskSnapshot::from_json(&json),
            Err(MaskSnapshotError::Invalid(_))
        ));
    }

    #[test]
    fn from_json_rejects_wrong_event() {
        let json = MaskSnapshot::new(MaskStage::Detect, two_box_set())
            .unwrap()
            .to_json()
            .replace(r#""event":"mask_snapshot""#, r#""event":"retry""#);
        assert!(matches!(
            MaskSnapshot::from_json(&json),
            Err(MaskSnapshotError::Invalid(_))
        ));
    }

    #[test]
    fn from_json_rejects_bad_mask_version() {
        let mut json = MaskSnapshot::new(MaskStage::Detect, two_box_set())
            .unwrap()
            .to_json();
        json = json.replace(r#""schema_version":1"#, r#""schema_version":99"#);
        assert!(matches!(
            MaskSnapshot::from_json(&json),
            Err(MaskSnapshotError::Region(_))
        ));
    }

    #[test]
    fn deterministic_json() {
        let a = MaskSnapshot::new(MaskStage::DetectRefine, two_box_set()).unwrap();
        let b = MaskSnapshot::new(MaskStage::DetectRefine, two_box_set()).unwrap();
        assert_eq!(a.to_json(), b.to_json());
    }

    #[test]
    fn new_rejects_invalid_mask() {
        // A box outside the image: the RegionSet validator rejects
        // it before the cap is even measured.
        let set = RegionSet::new(800, 600, vec![box_region(750, 550, 100, 100)]);
        assert!(matches!(
            MaskSnapshot::new(MaskStage::Detect, set),
            Err(MaskSnapshotError::Region(_))
        ));
    }
}
