//! detag-engine::report — the quality report struct (P2-075, ADR-0137,
//! FR-D-02).
//!
//! The quality policy §5 report, as a versioned serde contract: the
//! struct IS the consumer contract for web + API, and the insta JSON
//! snapshots in `crates/engine/tests/report.rs` lock the schema — a
//! changed snapshot is reviewed like a code change (see
//! `05-QUALITY/01-test-strategy.md`, "Snapshot testing").
//!
//! What the struct carries, in policy §5 order: `schema_version`
//! (the ticket's "versioned" requirement — the policy example
//! predates it), `engine_version` (`"engine-"` + the workspace
//! version), `models` (the ADR-0098 report labels, NOT registry
//! ids — plus the template pack's `detector_id`, P2-087), `input` / `output` dims + formats, `metrics` (the P2-073
//! complement pair + the P2-076 gate, `None` until it fills it),
//! `encode` (the P2-067 `JpegEncodeReport` fields), `regions`
//! (`{id, type, confidence, pixels}` per region), `retried`
//! (P2-077 sets it), `determinism_seed` (the `InpaintConfig.seed`,
//! FR-D-06).
//!
//! Deviations from the policy's illustrative JSON, recorded in
//! ADR-0137: region `type` is the `RegionKind`
//! (`template`/`text`/`hint`), not `"badge_template"` — `Region`
//! carries no template name; `determinism_seed` is a `u64`, not a
//! hex string — it is the actual inpaint seed. Additive fields
//! later (P2-076 `gate_reasons`, P2-079 LPIPS) are
//! `skip_serializing_if` + `#[serde(default)]`, so old JSON keeps
//! parsing; no struct here uses `deny_unknown_fields`, for the same
//! reason.
//!
//! Video extension fields (`vmaf`, `audio_hash_match`,
//! `duration_frames_delta`, per-segment table) are deferred to
//! Phase 3 — this report is image-only.
//!
//! No production caller yet (the P2-052 facade owns wiring, the
//! P2-048/P2-049 precedent); P2-078 lands the persistence layer
//! (`to_new_report` + the core repo) the facade will call.

use chrono::{DateTime, Utc};
use detag_core::media::MediaKind;
use detag_core::repos::quality_reports::NewQualityReport;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::encode::JpegEncodeReport;
use crate::gate::{evaluate, GateReason};
use crate::metrics::MaskedMetrics;
use crate::region::{Region, RegionKind, MAX_REGION_DIMENSION, MAX_REGION_PIXELS};

/// The schema version every [`QualityReport`] carries. Bump ONLY
/// with a migration of the readers (pipeline, reports, API): old
/// versions must keep parsing or be explicitly rejected by
/// [`QualityReport::from_json`], never silently reinterpreted.
pub const REPORT_SCHEMA_VERSION: u32 = 1;

/// The engine version string every report carries: `"engine-"` +
/// the workspace version (the quality policy §5 spelling).
pub const ENGINE_VERSION: &str = concat!("engine-", env!("CARGO_PKG_VERSION"));

/// Report label for the text detector (ADR-0098: a report label,
/// NOT the registry model id).
pub const REPORT_DETECTOR_LABEL: &str = "dbnet-det-v2";

/// Report label for the inpainter (ADR-0098: a report label, NOT
/// the registry model id).
pub const REPORT_INPAINTER_LABEL: &str = "lama-fp16-v1";

/// The gate verdict for one report. `None` on the report until
/// P2-076's `gate()` fills it — a report built before the gate
/// runs carries no verdict, never a faked one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum GateVerdict {
    /// Every floor held on the mask complement.
    Pass,
    /// At least one floor failed; P2-076 adds the reasons.
    Fail,
}

/// The models that produced one report (quality policy §5).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct ReportModels {
    /// The detector's report label ([`REPORT_DETECTOR_LABEL`]).
    pub detector: String,
    /// The inpainter's report label ([`REPORT_INPAINTER_LABEL`]).
    pub inpainter: String,
    /// The template pack that produced the template regions, as
    /// its [`detector_id`](crate::template_pack::TemplatePack::detector_id)
    /// (e.g. `"template-pack-prod-1"`, P2-087): the pack version
    /// is part of the report's provenance for support/debug
    /// (FR-D-01 — versioned template pack). `None` on reports
    /// built before P2-087 and on runs with no template pack —
    /// the field is `skip_serializing_if`, so old JSON keeps
    /// parsing (the additive-field precedent).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub template_pack: Option<String>,
}

/// The input side of one report (quality policy §5).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct ReportInput {
    /// Policy spelling of the input format (`"jpeg"`, `"png"`,
    /// `"webp"`, `"tiff"`, `"avif"`).
    pub format: String,
    /// Input width in pixels.
    pub width: u32,
    /// Input height in pixels.
    pub height: u32,
    /// True when the input carried an ICC profile.
    pub icc: bool,
}

/// The output side of one report (quality policy §5).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct ReportOutput {
    /// Policy spelling of the output format (same spellings as
    /// [`ReportInput::format`]).
    pub format: String,
    /// Output width in pixels (identical to the input — policy
    /// §1.2, resolution is never changed).
    pub width: u32,
    /// Output height in pixels (identical to the input).
    pub height: u32,
    /// Target JPEG quality actually encoded at; `None` for
    /// non-JPEG outputs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub jpeg_quality: Option<u8>,
}

/// The metrics block of one report (quality policy §5).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct ReportMetrics {
    /// Gaussian SSIM over unmasked pixels; `None` iff fully
    /// masked (P2-073 — the metric is skipped with a note, never
    /// a vacuous perfect score).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ssim_unmasked: Option<f32>,
    /// PSNR dB over unmasked pixels (`+inf` when the complement
    /// is bit-identical); `None` iff fully masked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub psnr_unmasked_db: Option<f32>,
    /// LPIPS-VGG distance, full image (P2-079, ADR-0141):
    /// informational only — the gate never reads it (ADR-0136).
    /// `None` until the LPIPS wiring ticket fills it; `Some`
    /// carries the calibrated value, lower = more similar.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lpips_unmasked: Option<f32>,
    /// The P2-076 gate verdict; `None` until the gate runs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gate: Option<GateVerdict>,
    /// Every reason the gate failed (P2-076); empty on pass and
    /// until the gate runs, and skipped from the JSON while empty
    /// so the P2-075 snapshots stay byte-identical.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub gate_reasons: Vec<GateReason>,
}

impl ReportMetrics {
    /// Compose the P2-073 complement pair into the report block.
    /// The gate stays `None` — [`Self::apply_gate`] fills it.
    pub fn from_masked(masked: &MaskedMetrics) -> Self {
        Self {
            ssim_unmasked: masked.ssim_unmasked,
            psnr_unmasked_db: masked.psnr_unmasked_db,
            lpips_unmasked: None,
            gate: None,
            gate_reasons: vec![],
        }
    }

    /// Run the P2-076 gate on the complement pair and fill
    /// [`Self::gate`] + [`Self::gate_reasons`] in place.
    pub fn apply_gate(&mut self) {
        let outcome = evaluate(self.ssim_unmasked, self.psnr_unmasked_db);
        self.gate = Some(outcome.verdict);
        self.gate_reasons = outcome.reasons;
    }
}

/// The encode block of one report (quality policy §5).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct ReportEncode {
    /// Chroma mode spelling for the report (`"444"`); `None`
    /// for non-JPEG outputs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color_mode: Option<String>,
    /// Estimated source JPEG quality, when the source DQT tables
    /// could be read; `None` for non-JPEG outputs or unreadable
    /// tables.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub estimated_source_q: Option<u8>,
}

impl ReportEncode {
    /// Compose the P2-067 JPEG encode report into the report
    /// block.
    pub fn from_jpeg(report: &JpegEncodeReport) -> Self {
        Self {
            color_mode: Some(report.color_mode.to_string()),
            estimated_source_q: report.estimated_source_q,
        }
    }
}

/// One detected region in a report (quality policy §5).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct ReportRegion {
    /// 1-based region number, in producer order.
    pub id: u32,
    /// Where the region came from (`template` / `text` /
    /// `hint`).
    #[serde(rename = "type")]
    pub kind: RegionKind,
    /// Producer confidence in `0.0..=1.0`.
    pub confidence: f32,
    /// Pixel area of the region.
    pub pixels: u64,
}

impl ReportRegion {
    /// Compose one [`Region`] into the report shape.
    pub fn from_region(id: u32, region: &Region) -> Self {
        Self {
            id,
            kind: region.kind,
            confidence: region.confidence,
            pixels: region.area(),
        }
    }
}

/// The policy spelling of a sniffed format for the report
/// (`"jpeg"`, `"png"`, `"webp"`, `"tiff"`, `"avif"`, `"mp4"`,
/// `"mkv"`, `"webm"`).
pub fn format_label(kind: MediaKind) -> &'static str {
    match kind {
        MediaKind::Png => "png",
        MediaKind::Jpeg => "jpeg",
        MediaKind::WebP => "webp",
        MediaKind::Tiff => "tiff",
        MediaKind::Mp4 => "mp4",
        MediaKind::Mkv => "mkv",
        MediaKind::Webm => "webm",
        MediaKind::Avif => "avif",
    }
}

/// The quality report (quality policy §5, schema v1).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct QualityReport {
    /// Schema version — must equal [`REPORT_SCHEMA_VERSION`].
    pub schema_version: u32,
    /// Engine version string ([`ENGINE_VERSION`]).
    pub engine_version: String,
    /// The models that produced this report.
    pub models: ReportModels,
    /// The input side of the report.
    pub input: ReportInput,
    /// The output side of the report.
    pub output: ReportOutput,
    /// The metrics block of the report.
    pub metrics: ReportMetrics,
    /// The encode block of the report.
    pub encode: ReportEncode,
    /// The detected regions, in producer order. Empty is valid:
    /// a clean image with no detections is a real outcome, not
    /// an error (FR-D-04).
    pub regions: Vec<ReportRegion>,
    /// True when the gate failed once and the P2-077 retry ran.
    pub retried: bool,
    /// The determinism seed that governed the run
    /// (`InpaintConfig.seed`, FR-D-06).
    pub determinism_seed: u64,
}

impl QualityReport {
    /// Build a report stamped with the current schema version
    /// and engine version. Callers supply every block; use the
    /// `from_*` converters to compose the existing parts.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        models: ReportModels,
        input: ReportInput,
        output: ReportOutput,
        metrics: ReportMetrics,
        encode: ReportEncode,
        regions: Vec<ReportRegion>,
        retried: bool,
        determinism_seed: u64,
    ) -> Self {
        Self {
            schema_version: REPORT_SCHEMA_VERSION,
            engine_version: ENGINE_VERSION.to_string(),
            models,
            input,
            output,
            metrics,
            encode,
            regions,
            retried,
            determinism_seed,
        }
    }

    /// Fail-closed validation: version, non-empty version and
    /// model labels (template pack non-empty when present), image dims (1..=8000 per side, <= 64 MP
    /// total — the P2-006 cap), output dims == input dims
    /// (policy §1.2), every region, jpeg quality, metric
    /// finiteness.
    pub fn validate(&self) -> Result<(), ReportError> {
        if self.schema_version != REPORT_SCHEMA_VERSION {
            return Err(ReportError::UnknownSchemaVersion(u64::from(
                self.schema_version,
            )));
        }
        if self.engine_version.is_empty() {
            return Err(ReportError::InvalidReport(
                "engine_version must not be empty".to_string(),
            ));
        }
        if self.models.detector.is_empty() {
            return Err(ReportError::InvalidReport(
                "models.detector must not be empty".to_string(),
            ));
        }
        if self.models.inpainter.is_empty() {
            return Err(ReportError::InvalidReport(
                "models.inpainter must not be empty".to_string(),
            ));
        }
        if let Some(pack) = &self.models.template_pack {
            if pack.is_empty() {
                return Err(ReportError::InvalidReport(
                    "models.template_pack must not be empty when present".to_string(),
                ));
            }
        }
        for (what, width, height) in [
            ("input", self.input.width, self.input.height),
            ("output", self.output.width, self.output.height),
        ] {
            if width == 0
                || width > MAX_REGION_DIMENSION
                || height == 0
                || height > MAX_REGION_DIMENSION
            {
                return Err(ReportError::InvalidReport(format!(
                    "{what} dims {width}x{height} are outside 1..={MAX_REGION_DIMENSION} per side"
                )));
            }
            let pixels = u64::from(width) * u64::from(height);
            if pixels > MAX_REGION_PIXELS {
                return Err(ReportError::InvalidReport(format!(
                    "{what} {width}x{height} ({pixels} px) exceeds the {MAX_REGION_PIXELS} px cap"
                )));
            }
        }
        if self.input.format.is_empty() || self.output.format.is_empty() {
            return Err(ReportError::InvalidReport(
                "input.format and output.format must not be empty".to_string(),
            ));
        }
        if self.output.width != self.input.width || self.output.height != self.input.height {
            return Err(ReportError::InvalidReport(format!(
                "output dims {}x{} differ from input dims {}x{} (resolution is never changed, policy §1.2)",
                self.output.width,
                self.output.height,
                self.input.width,
                self.input.height
            )));
        }
        if let Some(q) = self.output.jpeg_quality {
            if !(1..=100).contains(&q) {
                return Err(ReportError::InvalidReport(format!(
                    "output.jpeg_quality is {q}, must be 1..=100 when present"
                )));
            }
        }
        if let Some(ssim) = self.metrics.ssim_unmasked {
            if !ssim.is_finite() {
                return Err(ReportError::InvalidReport(
                    "metrics.ssim_unmasked must be finite when present".to_string(),
                ));
            }
        }
        if let Some(psnr) = self.metrics.psnr_unmasked_db {
            if psnr.is_nan() {
                return Err(ReportError::InvalidReport(
                    "metrics.psnr_unmasked_db must not be NaN when present".to_string(),
                ));
            }
        }
        if let Some(lpips) = self.metrics.lpips_unmasked {
            if !lpips.is_finite() {
                return Err(ReportError::InvalidReport(
                    "metrics.lpips_unmasked must be finite when present".to_string(),
                ));
            }
        }
        for region in &self.regions {
            if region.id == 0 {
                return Err(ReportError::InvalidReport(
                    "regions[].id is 0, must be >= 1".to_string(),
                ));
            }
            if !region.confidence.is_finite() || !(0.0..=1.0).contains(&region.confidence) {
                return Err(ReportError::InvalidReport(format!(
                    "regions[{}].confidence {} is outside 0.0..=1.0",
                    region.id, region.confidence
                )));
            }
            if region.pixels == 0 {
                return Err(ReportError::InvalidReport(format!(
                    "regions[{}].pixels is 0, must be >= 1",
                    region.id
                )));
            }
        }
        Ok(())
    }

    /// Serialize to the exact JSON the schema pins (field order:
    /// `schema_version`, `engine_version`, `models`, `input`,
    /// `output`, `metrics`, `encode`, `regions`, `retried`,
    /// `determinism_seed`).
    pub fn to_json(&self) -> String {
        // Infallible in practice: every field is a serde type with no
        // custom serializer, so `to_string` cannot fail on a value
        // this struct can hold (the expect documents the invariant
        // rather than threading a Result through every caller).
        serde_json::to_string(self).expect("QualityReport is serializable by construction")
    }

    /// Serialize to a [`serde_json::Value`] (for embedding in job
    /// metadata / API responses from Phase 4 onward).
    pub fn to_value(&self) -> serde_json::Value {
        // Same invariant as `to_json` (see there).
        serde_json::to_value(self).expect("QualityReport is serializable by construction")
    }

    /// Split the report into the persisted row parts (P2-078,
    /// FR-Q-02): the `models` / `metrics` / `encode` / `regions`
    /// blocks as JSON, the gate verdict denormalized to the
    /// `gate` column, the seed as a decimal string. The
    /// input/output blocks are NOT stored — they live on the
    /// upload / job / artifact rows (ADR-0140).
    ///
    /// Fails closed when the gate never ran (`metrics.gate` is
    /// `None`): a persisted report without a verdict would store
    /// a verdict that was never measured, so the caller must
    /// gate first (P2-076 `apply_gate`) and persist after. The
    /// `expires_at` comes from the caller's plan TTL via
    /// [`detag_core::quality_reports::expiry_for_ttl`].
    pub fn to_new_report(
        &self,
        job_id: Uuid,
        expires_at: DateTime<Utc>,
    ) -> Result<NewQualityReport, ReportError> {
        let verdict = self.metrics.gate.ok_or(ReportError::Ungated)?;
        Ok(NewQualityReport {
            job_id,
            schema_version: self.schema_version as i32,
            engine_version: self.engine_version.clone(),
            models: serde_json::to_value(&self.models)
                .expect("ReportModels is serializable by construction"),
            metrics: serde_json::to_value(&self.metrics)
                .expect("ReportMetrics is serializable by construction"),
            encode: serde_json::to_value(&self.encode)
                .expect("ReportEncode is serializable by construction"),
            regions: serde_json::to_value(&self.regions)
                .expect("ReportRegion is serializable by construction"),
            gate: match verdict {
                GateVerdict::Pass => "pass".to_string(),
                GateVerdict::Fail => "fail".to_string(),
            },
            retried: self.retried,
            seed: self.determinism_seed.to_string(),
            expires_at,
        })
    }

    /// Parse JSON, rejecting an unknown or missing `schema_version`
    /// BEFORE deserializing the body — a v2 document can never
    /// silently parse as v1. The parsed report is then fully
    /// validated (the CI-FAIL-040 lesson): a parsed report is
    /// always a valid report.
    pub fn from_json(json: &str) -> Result<Self, ReportError> {
        let value: serde_json::Value = serde_json::from_str(json)?;
        let version = value
            .get("schema_version")
            .and_then(serde_json::Value::as_u64)
            .ok_or(ReportError::UnknownSchemaVersion(0))?;
        if version != u64::from(REPORT_SCHEMA_VERSION) {
            return Err(ReportError::UnknownSchemaVersion(version));
        }
        let report: Self = serde_json::from_value(value)?;
        report.validate()?;
        Ok(report)
    }
}

/// Why a quality report is invalid or unparseable. Fail-closed:
/// a report that fails validation is never written or served.
#[derive(Debug, thiserror::Error)]
pub enum ReportError {
    /// The document's `schema_version` is unknown (or missing,
    /// reported as 0) — it must equal [`REPORT_SCHEMA_VERSION`].
    #[error("unknown quality-report schema version {0} (expected {REPORT_SCHEMA_VERSION})")]
    UnknownSchemaVersion(u64),
    /// A field value breaks the report contract.
    #[error("invalid quality report: {0}")]
    InvalidReport(String),
    /// The report has no gate verdict yet — gate it (P2-076
    /// `apply_gate`) before persisting (P2-078): a stored report
    /// without a verdict would be a verdict never measured.
    #[error("quality report has no gate verdict yet — gate it before persisting")]
    Ungated,
    /// The JSON itself is malformed or mistyped.
    #[error("quality report JSON: {0}")]
    Json(#[from] serde_json::Error),
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::encode::EncodeSettings;
    use crate::region::RegionShape;
    use chrono::TimeZone;
    use detag_core::media::MediaKind;

    /// The policy §5 example values, as a full report: every
    /// optional field populated, so the exact-JSON test pins the
    /// complete serialization shape.
    fn full_report() -> QualityReport {
        QualityReport::new(
            ReportModels {
                detector: REPORT_DETECTOR_LABEL.to_string(),
                inpainter: REPORT_INPAINTER_LABEL.to_string(),
                // P2-087: the pack stamp rides in the models block.
                template_pack: Some("template-pack-prod-1".to_string()),
            },
            ReportInput {
                format: format_label(MediaKind::Jpeg).to_string(),
                width: 4032,
                height: 3024,
                icc: true,
            },
            ReportOutput {
                format: format_label(MediaKind::Jpeg).to_string(),
                width: 4032,
                height: 3024,
                jpeg_quality: Some(95),
            },
            ReportMetrics {
                ssim_unmasked: Some(0.991),
                psnr_unmasked_db: Some(41.2),
                lpips_unmasked: None,
                gate: Some(GateVerdict::Pass),
                gate_reasons: vec![],
            },
            ReportEncode {
                color_mode: Some("444".to_string()),
                estimated_source_q: Some(92),
            },
            vec![ReportRegion {
                id: 1,
                kind: RegionKind::Template,
                confidence: 0.94,
                pixels: 18234,
            }],
            false,
            0,
        )
    }

    /// A minimal report: PNG output (no JPEG-only fields), no
    /// gate yet, empty regions — the empty result is a real
    /// outcome (FR-D-04), not an error.
    fn minimal_report() -> QualityReport {
        QualityReport::new(
            ReportModels {
                detector: REPORT_DETECTOR_LABEL.to_string(),
                inpainter: REPORT_INPAINTER_LABEL.to_string(),
                template_pack: None,
            },
            ReportInput {
                format: format_label(MediaKind::Png).to_string(),
                width: 512,
                height: 512,
                icc: false,
            },
            ReportOutput {
                format: format_label(MediaKind::Png).to_string(),
                width: 512,
                height: 512,
                jpeg_quality: None,
            },
            ReportMetrics {
                ssim_unmasked: Some(0.999),
                psnr_unmasked_db: Some(61.14),
                lpips_unmasked: None,
                gate: None,
                gate_reasons: vec![],
            },
            ReportEncode {
                color_mode: None,
                estimated_source_q: None,
            },
            vec![],
            false,
            42,
        )
    }

    #[test]
    fn schema_version_and_engine_version_are_pinned() {
        assert_eq!(REPORT_SCHEMA_VERSION, 1);
        assert_eq!(ENGINE_VERSION, "engine-0.1.0");
        assert_eq!(full_report().schema_version, 1);
        assert_eq!(full_report().engine_version, "engine-0.1.0");
    }

    #[test]
    fn full_report_exact_json() {
        let value = full_report().to_value();
        assert_eq!(value["schema_version"], 1);
        assert_eq!(value["engine_version"], "engine-0.1.0");
        assert_eq!(value["models"]["detector"], "dbnet-det-v2");
        assert_eq!(value["models"]["inpainter"], "lama-fp16-v1");
        assert_eq!(value["models"]["template_pack"], "template-pack-prod-1");
        assert_eq!(value["input"]["format"], "jpeg");
        assert_eq!(value["input"]["width"], 4032);
        assert_eq!(value["input"]["height"], 3024);
        assert_eq!(value["input"]["icc"], true);
        assert_eq!(value["output"]["format"], "jpeg");
        assert_eq!(value["output"]["jpeg_quality"], 95);
        // Floats are f32 on the struct: serde_json::Value holds them
        // as f64, so compare with an f32-sized epsilon, not exact
        // equality (0.991f32 is 0.9909999966621399 as f64). The
        // exact serialized text ("0.991") is pinned by the insta
        // snapshots in crates/engine/tests/report.rs.
        assert!((value["metrics"]["ssim_unmasked"].as_f64().unwrap() - 0.991).abs() < 1e-6);
        assert!((value["metrics"]["psnr_unmasked_db"].as_f64().unwrap() - 41.2).abs() < 1e-6);
        assert_eq!(value["metrics"]["gate"], "pass");
        assert_eq!(value["encode"]["color_mode"], "444");
        assert_eq!(value["encode"]["estimated_source_q"], 92);
        assert_eq!(value["regions"][0]["id"], 1);
        assert_eq!(value["regions"][0]["type"], "template");
        assert!((value["regions"][0]["confidence"].as_f64().unwrap() - 0.94).abs() < 1e-6);
        assert_eq!(value["regions"][0]["pixels"], 18234);
        assert_eq!(value["retried"], false);
        assert_eq!(value["determinism_seed"], 0);
        // The exact field order is the contract: schema first,
        // policy §5 order after. serde_json::Value sorts keys
        // (BTreeMap), so check the order on the serialized text.
        let json = full_report().to_json();
        let mut last = 0;
        for key in [
            "schema_version",
            "engine_version",
            "models",
            "input",
            "output",
            "metrics",
            "encode",
            "regions",
            "retried",
            "determinism_seed",
        ] {
            let pos = json[last..]
                .find(&format!("\"{key}\""))
                .map(|p| last + p)
                .expect("key present in serialized report");
            assert!(pos >= last, "field {key} out of order in {json}");
            last = pos + 1;
        }
    }

    #[test]
    fn minimal_report_skips_absent_optionals() {
        let value = minimal_report().to_value();
        assert!(value["output"].get("jpeg_quality").is_none());
        assert!(value["metrics"].get("gate").is_none());
        assert!(value["encode"].get("color_mode").is_none());
        assert!(value["encode"].get("estimated_source_q").is_none());
        // P2-087: a report with no pack stamp carries no key.
        assert!(value["models"].get("template_pack").is_none());
        assert_eq!(value["regions"].as_array().unwrap().len(), 0);
        assert_eq!(value["determinism_seed"], 42);
    }

    #[test]
    fn template_pack_stamp_roundtrips_and_validates() {
        // P2-087: the stamp is provenance, not decoration — it
        // round-trips through JSON and validates.
        let report = full_report();
        let back = QualityReport::from_json(&report.to_json()).expect("roundtrip parses");
        assert_eq!(
            back.models.template_pack.as_deref(),
            Some("template-pack-prod-1")
        );
        // Empty when present is rejected.
        let mut bad = full_report();
        bad.models.template_pack = Some(String::new());
        assert!(matches!(bad.validate(), Err(ReportError::InvalidReport(_))));
        // Old JSON without the key still parses (additive field):
        // the stamp is absent, never invented.
        let old = report
            .to_json()
            .replace(r#","template_pack":"template-pack-prod-1""#, "");
        let back = QualityReport::from_json(&old).expect("pre-P2-087 JSON parses");
        assert_eq!(back.models.template_pack, None);
        back.validate().expect("pre-P2-087 report validates");
    }

    #[test]
    fn fully_masked_metrics_are_none_not_vacuous() {
        let mut report = full_report();
        report.metrics = ReportMetrics {
            ssim_unmasked: None,
            psnr_unmasked_db: None,
            lpips_unmasked: None,
            gate: None,
            gate_reasons: vec![],
        };
        let value = report.to_value();
        assert!(value["metrics"].get("ssim_unmasked").is_none());
        assert!(value["metrics"].get("psnr_unmasked_db").is_none());
        assert!(report.validate().is_ok());
    }

    #[test]
    fn from_masked_composes_the_complement_pair() {
        let masked = MaskedMetrics {
            ssim_unmasked: Some(0.991),
            psnr_unmasked_db: Some(41.2),
            masked_pixels: 18234,
            unmasked_pixels: 100,
            note: None,
        };
        let metrics = ReportMetrics::from_masked(&masked);
        assert_eq!(metrics.ssim_unmasked, Some(0.991));
        assert_eq!(metrics.psnr_unmasked_db, Some(41.2));
        assert_eq!(metrics.gate, None);
        assert!(metrics.gate_reasons.is_empty());
    }

    #[test]
    fn apply_gate_fills_verdict_and_reasons() {
        let mut metrics = ReportMetrics::from_masked(&MaskedMetrics {
            ssim_unmasked: Some(0.97),
            psnr_unmasked_db: Some(30.0),
            masked_pixels: 18234,
            unmasked_pixels: 100,
            note: None,
        });
        metrics.apply_gate();
        assert_eq!(metrics.gate, Some(GateVerdict::Fail));
        assert_eq!(metrics.gate_reasons.len(), 2);
        // Reasons survive the JSON roundtrip (the API contract).
        let value = serde_json::to_value(&metrics).expect("metrics serialize");
        assert_eq!(value["gate"], "fail");
        assert_eq!(value["gate_reasons"].as_array().unwrap().len(), 2);
        assert!(value["gate_reasons"][0].get("ssim_below_floor").is_some());
        let mut passing = ReportMetrics::from_masked(&MaskedMetrics {
            ssim_unmasked: Some(0.991),
            psnr_unmasked_db: Some(41.2),
            masked_pixels: 18234,
            unmasked_pixels: 100,
            note: None,
        });
        passing.apply_gate();
        assert_eq!(passing.gate, Some(GateVerdict::Pass));
        assert!(passing.gate_reasons.is_empty());
        assert!(serde_json::to_value(&passing)
            .expect("metrics serialize")
            .get("gate_reasons")
            .is_none());
    }

    #[test]
    fn from_jpeg_composes_the_encode_block() {
        let jpeg = JpegEncodeReport {
            estimated_source_q: Some(92),
            jpeg_quality: 95,
            color_mode: "444",
            settings: EncodeSettings::jpeg(95).expect("fixture settings"),
            width: 4032,
            height: 3024,
            source_bytes: 1000,
            output_bytes: 900,
            icc_embedded: true,
            exif_stripped: true,
            dpi: None,
        };
        let encode = ReportEncode::from_jpeg(&jpeg);
        assert_eq!(encode.color_mode.as_deref(), Some("444"));
        assert_eq!(encode.estimated_source_q, Some(92));
    }

    #[test]
    fn from_region_maps_kind_confidence_and_area() {
        let region = Region {
            shape: RegionShape::Box {
                x: 0,
                y: 0,
                width: 100,
                height: 50,
            },
            kind: RegionKind::Text,
            confidence: 0.87,
            source_model: Some("dbnet v1".to_string()),
        };
        let report_region = ReportRegion::from_region(2, &region);
        assert_eq!(report_region.id, 2);
        assert_eq!(report_region.kind, RegionKind::Text);
        assert_eq!(report_region.confidence, 0.87);
        assert_eq!(report_region.pixels, 5000);
    }

    #[test]
    fn format_label_spells_the_policy_formats() {
        assert_eq!(format_label(MediaKind::Jpeg), "jpeg");
        assert_eq!(format_label(MediaKind::Png), "png");
        assert_eq!(format_label(MediaKind::WebP), "webp");
        assert_eq!(format_label(MediaKind::Tiff), "tiff");
        assert_eq!(format_label(MediaKind::Avif), "avif");
    }

    #[test]
    fn validate_rejects_output_dims_differing_from_input() {
        let mut report = full_report();
        report.output.width = 4031;
        assert!(report.validate().is_err());
    }

    #[test]
    fn validate_rejects_bad_confidence_and_quality() {
        let mut report = full_report();
        report.regions[0].confidence = 1.5;
        assert!(report.validate().is_err());
        let mut report = full_report();
        report.output.jpeg_quality = Some(0);
        assert!(report.validate().is_err());
    }

    #[test]
    fn validate_rejects_non_finite_metrics() {
        let mut report = full_report();
        report.metrics.ssim_unmasked = Some(f32::NAN);
        assert!(report.validate().is_err());
        let mut report = full_report();
        report.metrics.psnr_unmasked_db = Some(f32::NAN);
        assert!(report.validate().is_err());
        let mut report = full_report();
        report.metrics.lpips_unmasked = Some(f32::NAN);
        assert!(report.validate().is_err());
        let mut report = full_report();
        report.metrics.lpips_unmasked = Some(f32::INFINITY);
        assert!(report.validate().is_err());
    }

    #[test]
    fn lpips_unmasked_roundtrips_and_stays_out_of_snapshots_while_none() {
        // P2-079: the LPIPS field is additive — old snapshots stay
        // byte-identical while it is None, and a filled value
        // round-trips through the JSON contract.
        let json = full_report().to_json();
        assert!(!json.contains("lpips_unmasked"));
        let mut report = full_report();
        report.metrics.lpips_unmasked = Some(0.0044);
        assert!(report.validate().is_ok());
        let parsed = QualityReport::from_json(&report.to_json()).expect("lpips report parses");
        assert_eq!(parsed, report);
        assert_eq!(parsed.metrics.lpips_unmasked, Some(0.0044));
    }

    #[test]
    fn validate_rejects_zero_region_id_and_empty_labels() {
        let mut report = full_report();
        report.regions[0].id = 0;
        assert!(report.validate().is_err());
        let mut report = full_report();
        report.models.detector = String::new();
        assert!(report.validate().is_err());
    }

    #[test]
    fn from_json_roundtrip_and_rejects_unknown_version() {
        let json = full_report().to_json();
        let parsed = QualityReport::from_json(&json).expect("roundtrip parses");
        assert_eq!(parsed, full_report());
        let v2 = json.replace("\"schema_version\":1", "\"schema_version\":2");
        assert!(matches!(
            QualityReport::from_json(&v2),
            Err(ReportError::UnknownSchemaVersion(2))
        ));
        let no_version = json.replace("\"schema_version\":1,", "");
        assert!(matches!(
            QualityReport::from_json(&no_version),
            Err(ReportError::UnknownSchemaVersion(0))
        ));
    }

    #[test]
    fn to_new_report_splits_the_persisted_parts() {
        let job_id = Uuid::nil();
        let expires_at = Utc.with_ymd_and_hms(2026, 12, 17, 18, 0, 0).unwrap();
        let parts = full_report()
            .to_new_report(job_id, expires_at)
            .expect("gated report converts");
        assert_eq!(parts.job_id, job_id);
        assert_eq!(parts.schema_version, 1);
        assert_eq!(parts.engine_version, "engine-0.1.0");
        assert_eq!(parts.gate, "pass");
        assert!(!parts.retried);
        // Seed is the decimal string, not a number (data-model
        // "seed text" — a u64 does not fit a bigint at the top).
        assert_eq!(parts.seed, "0");
        assert_eq!(parts.expires_at, expires_at);
        // Blocks are the report's own blocks, serialized.
        assert_eq!(parts.models["detector"], "dbnet-det-v2");
        // f32 0.991 serializes as its f64 widening
        // (0.9909999966621399) — compare with an f32-sized
        // epsilon, not exact equality.
        let ssim = parts.metrics["ssim_unmasked"].as_f64().unwrap();
        assert!((ssim - 0.991f64).abs() < 1e-6);
        assert_eq!(parts.metrics["gate"], "pass");
        assert_eq!(parts.encode["estimated_source_q"], 92);
        assert_eq!(parts.regions[0]["pixels"], 18234);
    }

    #[test]
    fn to_new_report_fails_closed_when_ungated() {
        let job_id = Uuid::nil();
        let expires_at = Utc::now();
        // minimal_report() never ran the gate: no verdict to store.
        assert!(matches!(
            minimal_report().to_new_report(job_id, expires_at),
            Err(ReportError::Ungated)
        ));
    }
}
