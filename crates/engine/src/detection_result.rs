//! Detection result schema — the unified per-image detection
//! outcome (P2-038, ADR-0101, FR-D-02).
//!
//! [`DetectionResult`] is what the detection pipeline returns for
//! one image and what reports serialize: the regions found, which
//! template pack version and which model versions produced them,
//! the thresholds that governed the run, and per-stage timings.
//! The pipeline (Phase 3) and the report writers consume this
//! type; this ticket ships the type + its proof, no caller yet
//! (the P2-011/P2-033 parse-only precedent — no fake pipeline was
//! invented to hide that).
//!
//! # Schema versioning
//!
//! `schema_version` is REQUIRED and must equal
//! [`DETECTION_SCHEMA_VERSION`] (1). [`DetectionResult::from_json`]
//! rejects any other version (and a missing version) BEFORE
//! deserializing the body, so a v2 writer can never silently parse
//! as v1 — the [`RegionSet`](crate::region::RegionSet) precedent
//! (P2-011). The structs also carry `deny_unknown_fields`: within
//! v1, an unknown field is a hard error, not a silent drop.
//!
//! # What lives where
//!
//! * `regions` is a flat `Vec<Region>` (the spec's `regions[]`),
//!   NOT a nested [`RegionSet`](crate::region::RegionSet): the
//!   result already carries the image dims and its own schema
//!   version, so wrapping a `RegionSet` would duplicate both and
//!   let the two copies disagree. The region SHAPE is the shared
//!   `Region`/`RegionShape` type (same validation, same JSON), and
//!   every region is validated against the result's dims.
//! * `engine_version` is the [`ENGINE_VERSION`](crate::report::ENGINE_VERSION)
//!   stamp (P2-087): the engine build that produced this result.
//!   Required, never empty — a detection report without its engine
//!   version cannot be traced for support/debug.
//! * `pack_version` is the [`TemplatePack`](crate::template_pack::TemplatePack)
//!   version (`version`, integer `>= 1`) that produced the
//!   template regions; `None` when no template pack ran (a
//!   text-only run). The per-template match thresholds live in
//!   `thresholds.match_thresholds`, keyed by template name — the
//!   pack manifest is the source, this result just records what
//!   governed the run.
//! * `model_versions` maps a model id (registry `model_id`, e.g.
//!   `"pp-ocrv5-mobile-det"`) to the version string the model
//!   reports (the decimal rendering of
//!   [`OrtRuntime::model_version`](crate::ort_runtime::OrtRuntime::model_version)).
//!   A model that reports NO version contributes NO entry: the
//!   entry's absence means "version unknown", never "model did not
//!   run" — whether a model ran is shown by the thresholds and
//!   timings of its stage (the PP-OCRv5 det model reports
//!   `i64::MAX`, i.e. unset — ADR-0098 — so it contributes no
//!   entry today). Keys and values must both be non-empty.
//! * `thresholds` records the scalar thresholds that governed the
//!   run: per-template NCC thresholds from the pack, the DBNet
//!   triple from [`TextDetConfig`](crate::textdet::TextDetConfig),
//!   and the overlay threshold from
//!   [`OverlayConfig`](crate::overlay::OverlayConfig). Each is
//!   `None` when its stage did not run.
//! * `timings` records per-stage wall time in whole milliseconds
//!   plus the total. A stage that did not run is `None`; the total
//!   is always measured. A stage never exceeds the total (the
//!   stages are parts of the run, sequential or batched).
//!
//! # Serialization shape
//!
//! Maps and region lists are ALWAYS present (even when empty —
//! `model_versions: {}`, `match_thresholds: {}`, `regions: []` —
//! an empty result is a real outcome, FR-D-04). Scalar `Option`s
//! are SKIPPED when `None` (the `Region::source_model`
//! precedent), so a text-only result carries no `pack_version`
//! key at all. Field order is the declaration order below and is
//! pinned by the exact-JSON unit test + the insta snapshots in
//! `crates/engine/tests/detection_result.rs`.
//!
//! # Validation is fail-closed
//!
//! [`DetectionResult::validate`] (called by `from_json` after
//! parsing — the CI-FAIL-040 lesson: a parsed result is always a
//! valid result) rejects: a wrong schema version, an empty
//! `engine_version`, image dims
//! outside the P2-006 cap (1..=8000 per side, <= 64 MP), any
//! region that fails [`Region::validate`](crate::region::Region::validate),
//! a `pack_version` of 0, an empty model id or version, a
//! threshold outside its range (match `0.0 < t <= 1.0` — the pack's
//! own rule; bin/box/overlay `0.0..=1.0`; unclip `> 0`; all
//! finite), and any stage timing above the total. Validation never
//! panics: every rejection is a typed [`DetectionError`].

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::region::{Region, MAX_REGION_DIMENSION, MAX_REGION_PIXELS};
use crate::report::ENGINE_VERSION;

/// The schema version every [`DetectionResult`] carries. Bump ONLY
/// with a migration of the readers (pipeline, reports): old
/// versions must keep parsing or be explicitly rejected by
/// [`DetectionResult::from_json`], never silently reinterpreted.
pub const DETECTION_SCHEMA_VERSION: u32 = 1;

/// The thresholds that governed one detection run. Every field is
/// `None` when its stage did not run; `match_thresholds` is empty
/// when no template pack ran.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub struct DetectionThresholds {
    /// Per-template NCC match thresholds, by template name (from
    /// the pack manifest; the pack rule is `0.0 < t <= 1.0`).
    /// Empty when no template pack ran.
    pub match_thresholds: BTreeMap<String, f32>,
    /// DBNet binarize threshold (`TextDetConfig::bin_thresh`,
    /// default 0.3) when text detection ran.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text_bin_thresh: Option<f32>,
    /// DBNet box threshold (`TextDetConfig::box_thresh`, default
    /// 0.5) when text detection ran.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text_box_thresh: Option<f32>,
    /// DBNet unclip ratio (`TextDetConfig::unclip_ratio`, default
    /// 2.0) when text detection ran.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text_unclip_ratio: Option<f32>,
    /// Overlay-vs-scene threshold (`OverlayConfig::threshold`,
    /// default 0.30) when overlay classification ran.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub overlay_threshold: Option<f32>,
}

impl Default for DetectionThresholds {
    /// No stage ran: empty thresholds, every scalar `None`.
    fn default() -> Self {
        Self {
            match_thresholds: BTreeMap::new(),
            text_bin_thresh: None,
            text_box_thresh: None,
            text_unclip_ratio: None,
            overlay_threshold: None,
        }
    }
}

impl DetectionThresholds {
    /// Fail-closed validation: every present threshold finite and
    /// in its range (match `0.0 < t <= 1.0`, bin/box/overlay
    /// `0.0..=1.0`, unclip `> 0`).
    pub fn validate(&self) -> Result<(), DetectionError> {
        for (name, threshold) in &self.match_thresholds {
            if !threshold.is_finite() || !(0.0..=1.0).contains(threshold) || *threshold == 0.0 {
                return Err(DetectionError::InvalidThresholds(format!(
                    "match threshold for template {name} is {threshold}, must be finite with 0.0 < t <= 1.0"
                )));
            }
        }
        for (name, value) in [
            ("text_bin_thresh", self.text_bin_thresh),
            ("text_box_thresh", self.text_box_thresh),
            ("overlay_threshold", self.overlay_threshold),
        ] {
            if let Some(v) = value {
                if !v.is_finite() || !(0.0..=1.0).contains(&v) {
                    return Err(DetectionError::InvalidThresholds(format!(
                        "{name} is {v}, must be finite in 0.0..=1.0"
                    )));
                }
            }
        }
        if let Some(ratio) = self.text_unclip_ratio {
            if !ratio.is_finite() || ratio <= 0.0 {
                return Err(DetectionError::InvalidThresholds(format!(
                    "text_unclip_ratio is {ratio}, must be finite and > 0.0"
                )));
            }
        }
        Ok(())
    }
}

/// Per-stage wall time in whole milliseconds, plus the total. A
/// stage that did not run is `None`; the total is always measured.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub struct DetectionTimings {
    /// Template matching wall time (`match_pack_with_priors`).
    /// `None` when the matcher did not run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub match_ms: Option<u64>,
    /// Text detection wall time. `None` when no text detector ran.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text_detect_ms: Option<u64>,
    /// Overlay classification wall time. `None` when the overlay
    /// classifier did not run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub overlay_ms: Option<u64>,
    /// Total detection wall time for this result, ms.
    pub total_ms: u64,
}

impl Default for DetectionTimings {
    /// No stage ran and no time measured (tests / builders fill
    /// the real values in).
    fn default() -> Self {
        Self {
            match_ms: None,
            text_detect_ms: None,
            overlay_ms: None,
            total_ms: 0,
        }
    }
}

impl DetectionTimings {
    /// Fail-closed validation: a stage never exceeds the total
    /// (the stages are parts of the run, sequential or batched).
    pub fn validate(&self) -> Result<(), DetectionError> {
        for (name, value) in [
            ("match_ms", self.match_ms),
            ("text_detect_ms", self.text_detect_ms),
            ("overlay_ms", self.overlay_ms),
        ] {
            if let Some(v) = value {
                if v > self.total_ms {
                    return Err(DetectionError::InvalidTimings(format!(
                        "{name} is {v} ms, above the total of {} ms",
                        self.total_ms
                    )));
                }
            }
        }
        Ok(())
    }
}

/// The unified detection outcome for one image — what the
/// pipeline returns and what reports serialize.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub struct DetectionResult {
    /// Schema version — must equal [`DETECTION_SCHEMA_VERSION`].
    pub schema_version: u32,
    /// Engine version string ([`ENGINE_VERSION`], P2-087): every
    /// detection report carries the engine that produced it, so a
    /// `detections.json` is always traceable to its build for
    /// support/debug (FR-D-06 — determinism is per model version).
    pub engine_version: String,
    /// Decoded-image width in pixels (ADR-0085 — detectors see
    /// post-orientation pixels, so regions are decoded-space).
    pub image_width: u32,
    /// Decoded-image height in pixels (ADR-0085).
    pub image_height: u32,
    /// The regions found, in producer order. Empty is valid: a
    /// clean image with no detections is a real outcome, not an
    /// error (FR-D-04).
    pub regions: Vec<Region>,
    /// Template pack version that produced the template regions
    /// (`TemplatePack::version`, integer `>= 1`); `None` when no
    /// template pack ran. Skipped from the JSON when `None`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pack_version: Option<u32>,
    /// Model versions by registry model id (e.g.
    /// `"pp-ocrv5-mobile-det"`). Empty when no model ran — and
    /// when a model ran but reported no version (see the module
    /// docs). Keys and values must both be non-empty.
    pub model_versions: BTreeMap<String, String>,
    /// The thresholds that governed this run.
    pub thresholds: DetectionThresholds,
    /// The per-stage timings for this run.
    pub timings: DetectionTimings,
}

impl DetectionResult {
    /// Build a result stamped with the current schema version
    /// and engine version.
    pub fn new(
        image_width: u32,
        image_height: u32,
        regions: Vec<Region>,
        pack_version: Option<u32>,
        model_versions: BTreeMap<String, String>,
        thresholds: DetectionThresholds,
        timings: DetectionTimings,
    ) -> Self {
        Self {
            schema_version: DETECTION_SCHEMA_VERSION,
            engine_version: ENGINE_VERSION.to_string(),
            image_width,
            image_height,
            regions,
            pack_version,
            model_versions,
            thresholds,
            timings,
        }
    }

    /// Fail-closed validation: version, engine version, image dims (1..=8000 per
    /// side, <= 64 MP total — the P2-006 cap), every region,
    /// pack version, model versions, thresholds, timings.
    pub fn validate(&self) -> Result<(), DetectionError> {
        if self.schema_version != DETECTION_SCHEMA_VERSION {
            return Err(DetectionError::UnknownSchemaVersion(u64::from(
                self.schema_version,
            )));
        }
        if self.engine_version.is_empty() {
            return Err(DetectionError::InvalidResult(
                "engine_version must not be empty".to_string(),
            ));
        }
        if self.image_width == 0
            || self.image_width > MAX_REGION_DIMENSION
            || self.image_height == 0
            || self.image_height > MAX_REGION_DIMENSION
        {
            return Err(DetectionError::InvalidResult(format!(
                "image dims {}x{} are outside 1..={} per side",
                self.image_width, self.image_height, MAX_REGION_DIMENSION
            )));
        }
        let pixels = u64::from(self.image_width) * u64::from(self.image_height);
        if pixels > MAX_REGION_PIXELS {
            return Err(DetectionError::InvalidResult(format!(
                "image {}x{} ({pixels} px) exceeds the {MAX_REGION_PIXELS} px cap",
                self.image_width, self.image_height
            )));
        }
        for region in &self.regions {
            region
                .validate(self.image_width, self.image_height)
                .map_err(|e| DetectionError::InvalidResult(e.to_string()))?;
        }
        if let Some(version) = self.pack_version {
            if version < 1 {
                return Err(DetectionError::InvalidResult(format!(
                    "pack_version is {version}, must be >= 1 when present"
                )));
            }
        }
        for (model_id, version) in &self.model_versions {
            if model_id.is_empty() {
                return Err(DetectionError::InvalidResult(
                    "model_versions must not contain an empty model id".to_string(),
                ));
            }
            if version.is_empty() {
                return Err(DetectionError::InvalidResult(format!(
                    "model_versions[{model_id}] must not be empty (a model with no reported version contributes no entry)"
                )));
            }
        }
        self.thresholds.validate()?;
        self.timings.validate()?;
        Ok(())
    }

    /// Serialize to the exact JSON the schema pins (field order:
    /// `schema_version`, `engine_version`, `image_width`,
    /// `image_height`, `regions`, `pack_version`, `model_versions`,
    /// `thresholds`, `timings`).
    pub fn to_json(&self) -> String {
        // Infallible in practice: every field is a serde type with no
        // custom serializer, so `to_string` cannot fail on a value
        // this struct can hold (the expect documents the invariant
        // rather than threading a Result through every caller).
        serde_json::to_string(self).expect("DetectionResult is serializable by construction")
    }

    /// Serialize to a [`serde_json::Value`] (for embedding in job
    /// reports / metadata from Phase 3 onward).
    pub fn to_value(&self) -> serde_json::Value {
        // Same invariant as `to_json` (see there).
        serde_json::to_value(self).expect("DetectionResult is serializable by construction")
    }

    /// Parse JSON, rejecting an unknown or missing `schema_version`
    /// BEFORE deserializing the body — a v2 document can never
    /// silently parse as v1. The parsed result is then fully
    /// validated (the CI-FAIL-040 lesson): a parsed result is
    /// always a valid result.
    pub fn from_json(json: &str) -> Result<Self, DetectionError> {
        let value: serde_json::Value = serde_json::from_str(json)?;
        let version = value
            .get("schema_version")
            .and_then(serde_json::Value::as_u64)
            .ok_or_else(|| {
                DetectionError::InvalidResult("schema_version is required".to_string())
            })?;
        if version != u64::from(DETECTION_SCHEMA_VERSION) {
            return Err(DetectionError::UnknownSchemaVersion(version));
        }
        let result: Self = serde_json::from_value(value)?;
        result.validate()?;
        Ok(result)
    }
}

/// Why a detection result failed to parse or validate. No panics:
/// every rejection is a value.
#[derive(Debug, thiserror::Error)]
pub enum DetectionError {
    /// The document's `schema_version` is not the version this
    /// build reads — the reader must be migrated, not the document
    /// reinterpreted.
    #[error("unknown detection schema version {0} (this build reads {DETECTION_SCHEMA_VERSION})")]
    UnknownSchemaVersion(u64),
    /// The result itself is malformed (bad dims, bad pack version,
    /// empty model id/version, bad region).
    #[error("invalid detection result: {0}")]
    InvalidResult(String),
    /// A threshold is out of range (match, text, or overlay).
    #[error("invalid detection thresholds: {0}")]
    InvalidThresholds(String),
    /// A timing is inconsistent (a stage above the total).
    #[error("invalid detection timings: {0}")]
    InvalidTimings(String),
    /// The JSON failed to parse (syntax, wrong types, unknown
    /// fields — `deny_unknown_fields` makes the last one an error).
    #[error("detection JSON failed to parse: {0}")]
    Serde(#[from] serde_json::Error),
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::region::{RegionKind, RegionShape};

    fn template_region() -> Region {
        Region {
            shape: RegionShape::Box {
                x: 10,
                y: 20,
                width: 30,
                height: 40,
            },
            kind: RegionKind::Template,
            confidence: 0.97,
            source_model: Some("template-pack-prod-1".to_string()),
        }
    }

    fn text_region() -> Region {
        Region {
            shape: RegionShape::Box {
                x: 0,
                y: 0,
                width: 12,
                height: 8,
            },
            kind: RegionKind::Text,
            confidence: 0.82,
            source_model: Some("pp-ocrv5-mobile-det".to_string()),
        }
    }

    fn thresholds() -> DetectionThresholds {
        let mut match_thresholds = BTreeMap::new();
        match_thresholds.insert("badge-ai-generated".to_string(), 0.8);
        DetectionThresholds {
            match_thresholds,
            text_bin_thresh: Some(0.3),
            text_box_thresh: Some(0.5),
            text_unclip_ratio: Some(2.0),
            overlay_threshold: Some(0.3),
        }
    }

    fn timings() -> DetectionTimings {
        DetectionTimings {
            match_ms: Some(40),
            text_detect_ms: Some(320),
            overlay_ms: Some(5),
            total_ms: 365,
        }
    }

    fn result() -> DetectionResult {
        let mut model_versions = BTreeMap::new();
        // Synthetic test data (the quality-policy report-model
        // string): pins the map shape, claims no measured version.
        model_versions.insert("dbnet-det-v2".to_string(), "1".to_string());
        DetectionResult::new(
            100,
            80,
            vec![template_region(), text_region()],
            Some(1),
            model_versions,
            thresholds(),
            timings(),
        )
    }

    #[test]
    fn exact_json_roundtrip() {
        let json = result().to_json();
        assert_eq!(
            json,
            r#"{"schema_version":1,"engine_version":"engine-0.1.0","image_width":100,"image_height":80,"regions":[{"shape":{"type":"box","x":10,"y":20,"width":30,"height":40},"kind":"template","confidence":0.97,"source_model":"template-pack-prod-1"},{"shape":{"type":"box","x":0,"y":0,"width":12,"height":8},"kind":"text","confidence":0.82,"source_model":"pp-ocrv5-mobile-det"}],"pack_version":1,"model_versions":{"dbnet-det-v2":"1"},"thresholds":{"match_thresholds":{"badge-ai-generated":0.8},"text_bin_thresh":0.3,"text_box_thresh":0.5,"text_unclip_ratio":2.0,"overlay_threshold":0.3},"timings":{"match_ms":40,"text_detect_ms":320,"overlay_ms":5,"total_ms":365}}"#
        );
        let back = DetectionResult::from_json(&json).expect("roundtrip parses");
        assert_eq!(back, result());
        back.validate().expect("roundtripped result validates");
    }

    #[test]
    fn engine_version_stamped() {
        // P2-087: every result carries the engine that produced it.
        assert_eq!(result().engine_version, ENGINE_VERSION);
        assert_eq!(ENGINE_VERSION, "engine-0.1.0");
        assert_eq!(result().to_value()["engine_version"], "engine-0.1.0");
    }

    #[test]
    fn empty_engine_version_rejected() {
        let mut bad = result();
        bad.engine_version = String::new();
        assert!(matches!(
            bad.validate(),
            Err(DetectionError::InvalidResult(_))
        ));
        let json = r#"{"schema_version":1,"engine_version":"","image_width":100,"image_height":80,"regions":[],"model_versions":{},"thresholds":{"match_thresholds":{}},"timings":{"total_ms":0}}"#;
        assert!(matches!(
            DetectionResult::from_json(json),
            Err(DetectionError::InvalidResult(_))
        ));
    }

    #[test]
    fn schema_version_is_one_in_json() {
        assert_eq!(result().to_value()["schema_version"], 1);
        assert_eq!(DETECTION_SCHEMA_VERSION, 1);
    }

    #[test]
    fn empty_regions_valid() {
        // A clean image with no detections is a real outcome
        // (FR-D-04) — the empty result validates and round-trips.
        let empty = DetectionResult::new(
            100,
            80,
            vec![],
            Some(1),
            BTreeMap::new(),
            DetectionThresholds::default(),
            DetectionTimings {
                total_ms: 12,
                ..Default::default()
            },
        );
        empty.validate().expect("empty result validates");
        let back = DetectionResult::from_json(&empty.to_json()).expect("roundtrip parses");
        assert_eq!(back, empty);
    }

    #[test]
    fn missing_schema_version_rejected() {
        let json = r#"{"image_width":100,"image_height":80,"regions":[],"model_versions":{},"thresholds":{"match_thresholds":{}},"timings":{"total_ms":0}}"#;
        assert!(matches!(
            DetectionResult::from_json(json),
            Err(DetectionError::InvalidResult(_))
        ));
    }

    #[test]
    fn unknown_schema_version_rejected() {
        let json = r#"{"schema_version":2,"image_width":100,"image_height":80,"regions":[],"model_versions":{},"thresholds":{"match_thresholds":{}},"timings":{"total_ms":0}}"#;
        assert!(matches!(
            DetectionResult::from_json(json),
            Err(DetectionError::UnknownSchemaVersion(2))
        ));
        // A constructed v2 result fails validate too (not just from_json).
        let mut v2 = result();
        v2.schema_version = 2;
        assert!(matches!(
            v2.validate(),
            Err(DetectionError::UnknownSchemaVersion(2))
        ));
    }

    #[test]
    fn unknown_field_rejected() {
        // Top level.
        let json = r#"{"schema_version":1,"image_width":100,"image_height":80,"regions":[],"model_versions":{},"thresholds":{"match_thresholds":{}},"timings":{"total_ms":0},"future_field":true}"#;
        assert!(matches!(
            DetectionResult::from_json(json),
            Err(DetectionError::Serde(_))
        ));
        // Nested in thresholds.
        let json = r#"{"schema_version":1,"image_width":100,"image_height":80,"regions":[],"model_versions":{},"thresholds":{"match_thresholds":{},"future":0.5},"timings":{"total_ms":0}}"#;
        assert!(matches!(
            DetectionResult::from_json(json),
            Err(DetectionError::Serde(_))
        ));
        // Nested in timings.
        let json = r#"{"schema_version":1,"image_width":100,"image_height":80,"regions":[],"model_versions":{},"thresholds":{"match_thresholds":{}},"timings":{"total_ms":0,"future":1}}"#;
        assert!(matches!(
            DetectionResult::from_json(json),
            Err(DetectionError::Serde(_))
        ));
    }

    #[test]
    fn pack_version_zero_rejected() {
        let mut bad = result();
        bad.pack_version = Some(0);
        assert!(matches!(
            bad.validate(),
            Err(DetectionError::InvalidResult(_))
        ));
        let json = r#"{"schema_version":1,"engine_version":"engine-0.1.0","image_width":100,"image_height":80,"regions":[],"pack_version":0,"model_versions":{},"thresholds":{"match_thresholds":{}},"timings":{"total_ms":0}}"#;
        assert!(matches!(
            DetectionResult::from_json(json),
            Err(DetectionError::InvalidResult(_))
        ));
    }

    #[test]
    fn empty_model_id_or_version_rejected() {
        let mut bad = result();
        bad.model_versions = BTreeMap::from([("".to_string(), "1".to_string())]);
        assert!(matches!(
            bad.validate(),
            Err(DetectionError::InvalidResult(_))
        ));
        let mut bad = result();
        bad.model_versions = BTreeMap::from([("pp-ocrv5-mobile-det".to_string(), "".to_string())]);
        assert!(matches!(
            bad.validate(),
            Err(DetectionError::InvalidResult(_))
        ));
    }

    #[test]
    fn match_threshold_range_enforced() {
        // 0.0 is not a threshold (the pack rule is 0.0 < t).
        for bad in [0.0, -0.5, 1.5, f32::NAN, f32::INFINITY] {
            let mut t = DetectionThresholds::default();
            t.match_thresholds
                .insert("badge-ai-generated".to_string(), bad);
            assert!(
                matches!(t.validate(), Err(DetectionError::InvalidThresholds(_))),
                "match threshold {bad} must be rejected"
            );
        }
        // Boundary 1.0 is valid.
        let mut t = DetectionThresholds::default();
        t.match_thresholds
            .insert("badge-ai-generated".to_string(), 1.0);
        t.validate().expect("match threshold 1.0 is valid");
    }

    #[test]
    fn scalar_threshold_ranges_enforced() {
        // bin / box / overlay must be finite in 0.0..=1.0.
        for (field, value) in [
            ("bin", f32::NAN),
            ("bin", 1.5),
            ("box", -0.1),
            ("overlay", 1.1),
        ] {
            let t = match field {
                "bin" => DetectionThresholds {
                    text_bin_thresh: Some(value),
                    ..Default::default()
                },
                "box" => DetectionThresholds {
                    text_box_thresh: Some(value),
                    ..Default::default()
                },
                _ => DetectionThresholds {
                    overlay_threshold: Some(value),
                    ..Default::default()
                },
            };
            assert!(
                matches!(t.validate(), Err(DetectionError::InvalidThresholds(_))),
                "{field} threshold {value} must be rejected"
            );
        }
        // Unclip must be finite and > 0.
        for bad in [0.0, -2.0, f32::INFINITY] {
            let t = DetectionThresholds {
                text_unclip_ratio: Some(bad),
                ..Default::default()
            };
            assert!(
                matches!(t.validate(), Err(DetectionError::InvalidThresholds(_))),
                "unclip ratio {bad} must be rejected"
            );
        }
        // from_json rejects an out-of-range threshold too (the
        // CI-FAIL-040 lesson: parse must validate).
        let json = r#"{"schema_version":1,"engine_version":"engine-0.1.0","image_width":100,"image_height":80,"regions":[],"model_versions":{},"thresholds":{"match_thresholds":{},"text_bin_thresh":1.5},"timings":{"total_ms":0}}"#;
        assert!(matches!(
            DetectionResult::from_json(json),
            Err(DetectionError::InvalidThresholds(_))
        ));
    }

    #[test]
    fn stage_timing_above_total_rejected() {
        let bad = DetectionTimings {
            match_ms: Some(500),
            text_detect_ms: None,
            overlay_ms: None,
            total_ms: 100,
        };
        assert!(matches!(
            bad.validate(),
            Err(DetectionError::InvalidTimings(_))
        ));
        // Equal to the total is fine (a single-stage run).
        let ok = DetectionTimings {
            match_ms: Some(100),
            text_detect_ms: None,
            overlay_ms: None,
            total_ms: 100,
        };
        ok.validate().expect("stage equal to total is valid");
        // from_json rejects it too.
        let json = r#"{"schema_version":1,"engine_version":"engine-0.1.0","image_width":100,"image_height":80,"regions":[],"model_versions":{},"thresholds":{"match_thresholds":{}},"timings":{"match_ms":500,"total_ms":100}}"#;
        assert!(matches!(
            DetectionResult::from_json(json),
            Err(DetectionError::InvalidTimings(_))
        ));
    }

    #[test]
    fn region_validation_delegated() {
        // Bad confidence in a region fails the whole result.
        let mut bad = result();
        bad.regions[0].confidence = 1.5;
        assert!(matches!(
            bad.validate(),
            Err(DetectionError::InvalidResult(_))
        ));
        // Out-of-bounds box fails the whole result.
        let mut bad = result();
        bad.regions[0].shape = RegionShape::Box {
            x: 90,
            y: 0,
            width: 20,
            height: 10,
        };
        assert!(matches!(
            bad.validate(),
            Err(DetectionError::InvalidResult(_))
        ));
    }

    #[test]
    fn image_dims_capped_at_8000_and_64mp() {
        assert!(matches!(
            DetectionResult::new(
                0,
                80,
                vec![],
                None,
                BTreeMap::new(),
                DetectionThresholds::default(),
                DetectionTimings::default()
            )
            .validate(),
            Err(DetectionError::InvalidResult(_))
        ));
        assert!(matches!(
            DetectionResult::new(
                8001,
                80,
                vec![],
                None,
                BTreeMap::new(),
                DetectionThresholds::default(),
                DetectionTimings::default()
            )
            .validate(),
            Err(DetectionError::InvalidResult(_))
        ));
        DetectionResult::new(
            8000,
            8000,
            vec![],
            None,
            BTreeMap::new(),
            DetectionThresholds::default(),
            DetectionTimings::default(),
        )
        .validate()
        .expect("8000x8000 is admitted");
    }

    #[test]
    fn option_fields_skipped_when_none() {
        // A text-only result carries no pack_version key and no
        // text/overlay threshold keys it did not use — but the
        // maps are always present, even empty.
        let text_only = DetectionResult::new(
            100,
            80,
            vec![text_region()],
            None,
            BTreeMap::new(),
            DetectionThresholds {
                text_bin_thresh: Some(0.3),
                text_box_thresh: Some(0.5),
                text_unclip_ratio: Some(2.0),
                ..Default::default()
            },
            DetectionTimings {
                text_detect_ms: Some(320),
                total_ms: 320,
                ..Default::default()
            },
        );
        let json = text_only.to_json();
        assert!(
            !json.contains("pack_version"),
            "None pack_version must omit the key: {json}"
        );
        assert!(
            !json.contains("overlay_threshold"),
            "None overlay threshold must omit the key: {json}"
        );
        assert!(
            json.contains("\"model_versions\":{}"),
            "empty model_versions map must stay present: {json}"
        );
        assert!(
            json.contains("\"match_thresholds\":{}"),
            "empty match_thresholds map must stay present: {json}"
        );
        let back = DetectionResult::from_json(&json).expect("roundtrip parses");
        assert_eq!(back, text_only);
    }

    #[test]
    fn from_json_rejects_trailing_garbage() {
        let json = format!("{} garbage", result().to_json());
        assert!(matches!(
            DetectionResult::from_json(&json),
            Err(DetectionError::Serde(_))
        ));
    }

    #[test]
    fn to_value_shape() {
        let value = result().to_value();
        assert_eq!(value["image_width"], 100);
        assert_eq!(value["regions"][0]["kind"], "template");
        assert_eq!(value["regions"][1]["kind"], "text");
        assert_eq!(value["pack_version"], 1);
        assert_eq!(value["model_versions"]["dbnet-det-v2"], "1");
        // f32 0.8 round-trips through JSON as 0.800000011920929 in a
        // Value (the f64 of the f32); the JSON string form is "0.8"
        // (see the exact-JSON test) — compare as f64 with tolerance.
        let match_threshold = value["thresholds"]["match_thresholds"]["badge-ai-generated"]
            .as_f64()
            .expect("match threshold is a number");
        assert!((match_threshold - 0.8).abs() < 1e-6);
        assert_eq!(value["timings"]["total_ms"], 365);
    }
}
