//! detag-engine::pipeline — Engine trait + pipeline (P2-081, ADR-0143).
//!
//! Pipeline order (architecture doc): intake → detect (templates →
//! text det → merge) → mask plan → tiled inpaint → encode → QC.
//! The [`Engine`] trait is the seam Phase 3 wires into jobs; the
//! stage traits ([`DetectStage`], [`PlanStage`], [`InpaintStage`],
//! [`EncodeStage`], [`QcStage`]) are composable so tests can inject
//! fakes and later tickets can swap one stage without touching the
//! others. [`DefaultEngine`] wires the real stages.
//!
//! Contract: [`Engine::process`] returns `Ok` even when the gate
//! fails — the report carries the `Fail` verdict and the caller
//! (Phase 3 job) records `quality_failed` with the report attached.
//! `Err` is for stage failures (intake/detect/encode/guard): a
//! corrupt output is never delivered (PF-4006), and a 16-bit source
//! is refused — the v1 pipeline is 8-bit throughout (detectors and
//! inpainters are `RgbImage`), so a 16-bit input is a fail-closed
//! error, not a silent down-conversion (ADR-0143 §5).
//!
//! Modes: [`Engine::detect_only`] (P2-082) runs intake → detect →
//! plan only and returns no output bytes; [`Engine::metadata_only`]
//! (P2-083, ADR-0145) rewrites container metadata at the byte level
//! — EXIF/XMP stripped, C2PA preserved, stored pixels bit-exact —
//! and accepts 16-bit sources, because it never touches pixels.

use std::collections::BTreeMap;
use std::time::Instant;

use image::{DynamicImage, GrayImage, RgbImage, RgbaImage};
use thiserror::Error;

use crate::batch::model_version_entry;
use crate::budget::DecodeBudget;
use crate::detect::{match_pack_with_priors, MatchError, PositionPriors};
use crate::detection_result::{DetectionResult, DetectionThresholds, DetectionTimings};
use crate::encode::{
    encode_jpeg_with_icc, encode_png_with_icc, encode_webp_with_icc, scan_metadata_presence,
    verify_encoded_output, EncodePolicyError, JpegEncodeError, OutputGuardError, PngEncodeError,
    WebpEncodeError,
};
use crate::fallback::{FallbackConfig, FallbackError, TeleaInpainter};
use crate::gate::{evaluate, GateOutcome};
use crate::hints::{hints_to_mask, Hint, MAX_HINTS};
use crate::inpaint::{InpaintError, LamaInpainter};
use crate::intake::decode_image;
use crate::merge::{merge_masks, merge_regions_for_mode, original_dims, MergeMode};
use crate::metadata::{strip_metadata, MetadataError, MetadataOnlyOutput};
use crate::metrics::{masked_metrics, MaskedMetrics, MetricsError};
use crate::morphology::{dilate_mask, MorphologyConfig, MorphologyError};
use crate::nms::{merge_region_set, NmsError};
use crate::region::{Point, Region, RegionError, RegionKind, RegionSet, RegionShape};
use crate::report::{
    format_label, QualityReport, ReportEncode, ReportInput, ReportModels, ReportOutput,
    ReportRegion, REPORT_DETECTOR_LABEL, REPORT_INPAINTER_LABEL,
};
use crate::retry::{run_with_retry, Attempt, RetryOutcome};
use crate::suite::{run_intake, IntakeError};
use crate::template_pack::TemplatePack;
use crate::textdet::{DbNetDetector, TextDetError};
use detag_core::media::MediaKind;

/// Default mask dilation in px (P2-057 precedent: the inpaint
/// golden suite dilates the mask 6 px beyond the mark).
pub const DEFAULT_DILATE_PX: u8 = 6;
/// Default template `top_k` (the `pf-eval` call shape).
pub const DEFAULT_TEMPLATE_TOP_K: usize = 4;
/// Default NMS merge IoU threshold.
pub const DEFAULT_MERGE_IOU: f32 = 0.5;
/// Default upload cap in bytes (the Free-plan cap, P2-009).
pub const DEFAULT_MAX_BYTES: u64 = 26_214_400;

/// Inpaint backend selection. Telea is the default: pure Rust, no
/// model file, so the pipeline (and its e2e test) runs in CI.
/// LaMa needs a registered model file and fails closed without it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum InpaintBackend {
    /// Pure-Rust Telea fallback (P2-047).
    #[default]
    Telea,
    /// LaMa ONNX (P2-045).
    Lama,
}

/// Validated engine parameters (code-level; no new PF_ var — the
/// sub-configs already read their PF_ vars via `from_settings`).
#[derive(Debug, Clone, PartialEq)]
pub struct EngineParams {
    /// Upload cap in bytes (the intake guard's `max_bytes`).
    pub max_bytes: u64,
    /// Decode budget in bytes (the intake guard's budget).
    pub decode_budget_bytes: u64,
    /// Which inpainter runs.
    pub backend: InpaintBackend,
    /// Mask dilation in px applied by the Plan stage (0..=32).
    pub dilate_px: u8,
    /// Template `top_k` for the Detect stage (>= 1).
    pub template_top_k: usize,
    /// NMS merge IoU threshold (0.0..=1.0).
    pub merge_iou_threshold: f32,
    /// How detections and hints merge (P2-092, FR-D-03):
    /// `Auto` = detections only, `Manual` = hints only,
    /// `Union` = both, hints precedence. Default `Auto` — the
    /// pre-P2-092 behaviour, so existing callers are unaffected.
    pub mode: MergeMode,
    /// User hint regions in ORIGINAL (stored-file) space (P2-092,
    /// FR-D-03). Validated against the stored dims inside
    /// `prepare` (bounds + the 50-hint cap); the count is also
    /// checked by [`EngineParams::validate`].
    pub hints: Vec<Hint>,
}

impl Default for EngineParams {
    fn default() -> Self {
        Self {
            max_bytes: DEFAULT_MAX_BYTES,
            decode_budget_bytes: DecodeBudget::DEFAULT_MAX_BYTES,
            backend: InpaintBackend::Telea,
            dilate_px: DEFAULT_DILATE_PX,
            template_top_k: DEFAULT_TEMPLATE_TOP_K,
            merge_iou_threshold: DEFAULT_MERGE_IOU,
            mode: MergeMode::Auto,
            hints: Vec::new(),
        }
    }
}

impl EngineParams {
    /// Fail closed on out-of-range knobs.
    pub fn validate(&self) -> Result<(), EngineError> {
        if self.max_bytes == 0 {
            return Err(EngineError::InvalidParams(
                "max_bytes must be >= 1".to_string(),
            ));
        }
        if self.decode_budget_bytes == 0 {
            return Err(EngineError::InvalidParams(
                "decode_budget_bytes must be >= 1".to_string(),
            ));
        }
        if self.dilate_px > 32 {
            return Err(EngineError::InvalidParams(format!(
                "dilate_px must be <= 32, got {}",
                self.dilate_px
            )));
        }
        if self.template_top_k == 0 {
            return Err(EngineError::InvalidParams(
                "template_top_k must be >= 1".to_string(),
            ));
        }
        if !self.merge_iou_threshold.is_finite() || !(0.0..=1.0).contains(&self.merge_iou_threshold)
        {
            return Err(EngineError::InvalidParams(format!(
                "merge_iou_threshold must be finite in 0.0..=1.0, got {}",
                self.merge_iou_threshold
            )));
        }
        if self.hints.len() > MAX_HINTS {
            return Err(EngineError::InvalidParams(format!(
                "hints must be <= {MAX_HINTS}, got {}",
                self.hints.len()
            )));
        }
        Ok(())
    }
}

/// Why [`Engine::process`] failed. One variant per stage, so a
/// caller can tell an intake rejection (PF-2001/2003/2005/2007)
/// from a corrupt output (PF-4006) without string matching.
#[derive(Debug, Error)]
pub enum EngineError {
    /// Params failed validation.
    #[error("invalid engine params: {0}")]
    InvalidParams(String),
    /// The intake stage failed (sniff / guard / decode / EXIF /
    /// ICC / orientation / hash).
    #[error("intake failed: {0}")]
    Intake(#[from] IntakeError),
    /// The detect stage failed.
    #[error("detect failed: {0}")]
    Detect(String),
    /// The mask-plan stage failed.
    #[error("plan failed: {0}")]
    Plan(String),
    /// The inpaint stage failed.
    #[error("inpaint failed: {0}")]
    Inpaint(String),
    /// The encode stage failed, or the output guard refused the
    /// bytes (PF-4006 — corrupt output never delivered).
    #[error("encode failed: {0}")]
    Encode(String),
    /// The QC stage failed (metrics / gate / report).
    #[error("qc failed: {0}")]
    Qc(String),
    /// The input is a format the v1 pipeline cannot process
    /// losslessly: 16-bit sources (8-bit pipeline) or video
    /// (Phase 3 wires video).
    #[error("unsupported input: {0}")]
    Unsupported(String),
}

impl EngineError {
    /// The PF error code this failure maps to at the API layer,
    /// or `None` when the caller maps it to its own failure.
    pub fn pf_code(&self) -> Option<&'static str> {
        match self {
            EngineError::Intake(inner) => inner.pf_code(),
            _ => None,
        }
    }
}

impl From<MatchError> for EngineError {
    fn from(err: MatchError) -> Self {
        EngineError::Detect(err.to_string())
    }
}

impl From<RegionError> for EngineError {
    fn from(err: RegionError) -> Self {
        EngineError::Plan(err.to_string())
    }
}

impl From<NmsError> for EngineError {
    fn from(err: NmsError) -> Self {
        EngineError::Detect(err.to_string())
    }
}

impl From<MorphologyError> for EngineError {
    fn from(err: MorphologyError) -> Self {
        EngineError::Plan(err.to_string())
    }
}

impl From<TextDetError> for EngineError {
    fn from(err: TextDetError) -> Self {
        EngineError::Detect(err.to_string())
    }
}

impl From<FallbackError> for EngineError {
    fn from(err: FallbackError) -> Self {
        EngineError::Inpaint(err.to_string())
    }
}

impl From<InpaintError> for EngineError {
    fn from(err: InpaintError) -> Self {
        EngineError::Inpaint(err.to_string())
    }
}

impl From<JpegEncodeError> for EngineError {
    fn from(err: JpegEncodeError) -> Self {
        EngineError::Encode(err.to_string())
    }
}

impl From<PngEncodeError> for EngineError {
    fn from(err: PngEncodeError) -> Self {
        EngineError::Encode(err.to_string())
    }
}

impl From<WebpEncodeError> for EngineError {
    fn from(err: WebpEncodeError) -> Self {
        EngineError::Encode(err.to_string())
    }
}

impl From<EncodePolicyError> for EngineError {
    fn from(err: EncodePolicyError) -> Self {
        EngineError::Encode(err.to_string())
    }
}

impl From<OutputGuardError> for EngineError {
    fn from(err: OutputGuardError) -> Self {
        EngineError::Encode(err.to_string())
    }
}

impl From<MetricsError> for EngineError {
    fn from(err: MetricsError) -> Self {
        EngineError::Qc(err.to_string())
    }
}

impl From<MetadataError> for EngineError {
    fn from(err: MetadataError) -> Self {
        EngineError::Encode(err.to_string())
    }
}

/// The output of one [`Engine::process`] run.
#[derive(Debug)]
pub struct EngineOutput {
    /// The encoded output bytes (same format as the input —
    /// policy §1.1, output format always equals source format).
    pub output: Vec<u8>,
    /// The removal mask in decoded space (255 = removed).
    pub mask: GrayImage,
    /// The quality report (gate verdict inside; `Fail` is a
    /// returned outcome, not an error — see the module docs).
    pub report: QualityReport,
}

/// One encoded output: the bytes plus the report block the
/// encode stage already knows.
#[derive(Debug)]
pub struct EncodedOutput {
    /// The encoded bytes.
    pub bytes: Vec<u8>,
    /// The report encode block.
    pub report_encode: ReportEncode,
    /// Target JPEG quality, when the output is JPEG.
    pub jpeg_quality: Option<u8>,
}

/// Detect stage: find the watermark regions in the decoded
/// (upright) image.
pub trait DetectStage {
    /// Detect regions in `image` (decoded space, 8-bit RGB).
    fn detect(&self, image: &RgbImage, params: &EngineParams) -> Result<Vec<Region>, EngineError>;
}

/// Plan stage: turn regions into the removal mask.
pub trait PlanStage {
    /// Rasterize `regions` into a mask (`255` = remove) for a
    /// `width` x `height` image, then dilate per `params`.
    fn plan(
        &self,
        regions: &[Region],
        width: u32,
        height: u32,
        params: &EngineParams,
    ) -> Result<GrayImage, EngineError>;
}

/// Inpaint stage: fill the masked region.
pub trait InpaintStage {
    /// Fill `mask` (`>= 128` = remove) in `image`; returns the
    /// filled image at the original size, bit-exact outside the
    /// mask.
    fn inpaint(
        &self,
        image: &RgbImage,
        mask: &GrayImage,
        params: &EngineParams,
    ) -> Result<RgbImage, EngineError>;
}

/// Encode stage: encode the filled image back to bytes.
pub trait EncodeStage {
    /// Encode `image` as `kind` (output format always equals the
    /// source format); `source` is the original input bytes (the
    /// JPEG quality ladder estimates from them), `mask` is the
    /// removal mask (the PNG path verifies against it), `icc` is
    /// the source ICC profile bytes when present (preserved
    /// verbatim, P2-063; EXIF is stripped by default, P2-064).
    /// Runs the corrupted-output guard (PF-4006) before
    /// returning.
    fn encode(
        &self,
        image: &RgbImage,
        kind: MediaKind,
        source: &[u8],
        mask: &GrayImage,
        icc: Option<&[u8]>,
        params: &EngineParams,
    ) -> Result<EncodedOutput, EngineError>;
}

/// QC stage: score one attempt against the input.
pub trait QcStage {
    /// Score `output` against `input` on the mask complement
    /// and run the gate. Returns the complement metrics plus
    /// the gate outcome.
    fn check(
        &self,
        input: &GrayImage,
        output: &GrayImage,
        mask: &GrayImage,
    ) -> Result<(MaskedMetrics, GateOutcome), EngineError>;
}

/// The output of one [`Engine::detect_only`] run: the removal
/// mask plus the detection document. No output bytes — no pixel
/// can change (P2-082, ADR-0144, FR-D-04). The job layer writes
/// `mask.png` from `mask` and `detections.json` from
/// `detections.to_json()`.
#[derive(Debug, Clone)]
pub struct DetectOnlyOutput {
    /// The removal mask in decoded space (255 = would remove).
    pub mask: GrayImage,
    /// The detection document (versioned, validated).
    pub detections: DetectionResult,
}

/// The engine facade: one call runs the whole pipeline.
pub trait Engine {
    /// Run `input` through intake → detect → plan → inpaint →
    /// encode → QC and return `{output, mask, report}`. A gate
    /// failure is a returned outcome (report verdict `Fail`),
    /// not an error.
    fn process(&self, input: &[u8], params: &EngineParams) -> Result<EngineOutput, EngineError>;

    /// Dry run (FR-D-04): run intake → detect → plan only and
    /// return the mask + detections. No inpaint / encode / QC
    /// stage runs, so no pixel changes — the method returns no
    /// output bytes at all.
    fn detect_only(
        &self,
        input: &[u8],
        params: &EngineParams,
    ) -> Result<DetectOnlyOutput, EngineError>;

    /// Metadata-only rewrite (FR-D-09, NFR-43): strip EXIF/XMP
    /// at the byte level and return the rewritten container.
    /// The compressed pixel payload is copied, never
    /// re-encoded, so stored pixels are bit-exact; C2PA is
    /// preserved. TIFF/AVIF fail closed (no surgery path yet)
    /// and video fails closed at intake (Phase 3 wires the
    /// ffmpeg stream copy). Unlike `process`, this accepts
    /// 16-bit sources — it never touches pixels (ADR-0145).
    fn metadata_only(
        &self,
        input: &[u8],
        params: &EngineParams,
    ) -> Result<MetadataOnlyOutput, EngineError>;
}

/// Rasterize one region shape into `mask` (`true` = remove).
/// Box fills its rect; polygon uses the even-odd scanline rule;
/// RLE decodes its runs. Out-of-range shapes fail closed — a
/// region that does not fit the image is a bug, never silently
/// clipped (the P2-017 no-silent-clamp precedent).
pub fn rasterize_region(
    shape: &RegionShape,
    width: u32,
    height: u32,
    mask: &mut [bool],
) -> Result<(), EngineError> {
    match shape {
        RegionShape::Box {
            x,
            y,
            width: w,
            height: h,
        } => {
            let fits = x
                .checked_add(*w)
                .is_some_and(|end| end <= width && y.checked_add(*h).is_some_and(|e| e <= height));
            if !fits {
                return Err(EngineError::Plan(format!(
                    "box {x},{y} {w}x{h} does not fit {width}x{height}"
                )));
            }
            for row in *y..y + h {
                for col in *x..x + w {
                    mask[(row * width + col) as usize] = true;
                }
            }
            Ok(())
        }
        RegionShape::Polygon { points } => rasterize_polygon(points, width, height, mask),
        RegionShape::RleMask {
            width: rw,
            height: rh,
            runs,
        } => {
            if *rw != width || *rh != height {
                return Err(EngineError::Plan(format!(
                    "rle mask {rw}x{rh} does not match image {width}x{height}"
                )));
            }
            let total = width as usize * height as usize;
            let mut idx = 0usize;
            let mut foreground = false;
            for run in runs {
                let run = *run as usize;
                if idx + run > total {
                    return Err(EngineError::Plan(format!("rle runs exceed {total} pixels")));
                }
                if foreground {
                    mask[idx..idx + run].fill(true);
                }
                idx += run;
                foreground = !foreground;
            }
            if idx != total {
                return Err(EngineError::Plan(format!(
                    "rle runs sum to {idx} pixels, expected {total}"
                )));
            }
            Ok(())
        }
    }
}

/// Even-odd scanline fill of a closed polygon. Vertices are pixel
/// coordinates; a pixel centre inside the polygon is filled.
fn rasterize_polygon(
    points: &[Point],
    width: u32,
    height: u32,
    mask: &mut [bool],
) -> Result<(), EngineError> {
    if points.len() < 3 {
        return Err(EngineError::Plan(
            "polygon needs at least 3 points".to_string(),
        ));
    }
    for p in points {
        if p.x >= width || p.y >= height {
            return Err(EngineError::Plan(format!(
                "polygon point {},{} outside {width}x{height}",
                p.x, p.y
            )));
        }
    }
    let min_y = points.iter().map(|p| p.y).min().unwrap_or(0);
    let max_y = points.iter().map(|p| p.y).max().unwrap_or(0);
    let n = points.len();
    for y in min_y..=max_y {
        let yc = y as f64 + 0.5;
        let mut xs: Vec<f64> = Vec::new();
        for i in 0..n {
            let a = points[i];
            let b = points[(i + 1) % n];
            if (a.y as f64 + 0.5 - yc) * (b.y as f64 + 0.5 - yc) > 0.0 {
                continue;
            }
            if a.y == b.y {
                continue;
            }
            let t = (yc - (a.y as f64 + 0.5)) / (b.y as f64 - a.y as f64);
            let x = a.x as f64 + 0.5 + t * (b.x as f64 - a.x as f64);
            xs.push(x);
        }
        xs.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        for pair in xs.chunks(2) {
            if pair.len() < 2 {
                break;
            }
            let x0 = pair[0].ceil() as i64;
            let x1 = pair[1].floor() as i64;
            for x in x0..=x1 {
                if x >= 0 && (x as u32) < width {
                    mask[(y * width + x as u32) as usize] = true;
                }
            }
        }
    }
    Ok(())
}

/// The default Detect stage: template matching plus, when one is
/// configured, the ONNX text detector; merged via NMS.
pub struct DefaultDetect {
    pack: TemplatePack,
    priors: PositionPriors,
    textdet: Option<DbNetDetector>,
    textdet_label: &'static str,
}

impl DefaultDetect {
    /// Template-only detection (no model file needed).
    pub fn new(pack: TemplatePack, priors: PositionPriors) -> Self {
        Self {
            pack,
            priors,
            textdet: None,
            textdet_label: REPORT_DETECTOR_LABEL,
        }
    }

    /// Add the ONNX text detector (its label is the
    /// `source_model` string on the regions it produces).
    pub fn with_textdet(&mut self, detector: DbNetDetector, label: &'static str) -> &mut Self {
        self.textdet = Some(detector);
        self.textdet_label = label;
        self
    }

    /// Pack version stamped on dry-run results.
    pub fn pack_version(&self) -> u32 {
        self.pack.version
    }

    /// Pack stamp for reports (P2-087): the pack's `detector_id`
    /// (`"template-pack-prod-1"`) — the canonical provenance
    /// string (ADR-0087), the same string the batch stamps on
    /// its regions and the report's `models.template_pack`
    /// carries.
    pub fn pack_detector_id(&self) -> String {
        self.pack.detector_id()
    }

    /// Model version entry for the configured text detector, if
    /// it reports one (P2-087 — the batch's shared rule: a model
    /// reporting `i64::MAX` / no version contributes no entry).
    /// `None` on the template-only engine: no detector ran, so
    /// no entry is invented.
    pub fn textdet_model_version(&self) -> Option<(String, String)> {
        let detector = self.textdet.as_ref()?;
        model_version_entry(detector)
    }

    /// Per-template NCC thresholds, by template name (pack
    /// manifest — the thresholds that governed the run).
    pub fn match_thresholds(&self) -> BTreeMap<String, f32> {
        self.pack
            .templates
            .iter()
            .map(|t| (t.name.clone(), t.params.match_threshold))
            .collect()
    }

    /// Text-detector thresholds (bin / box / unclip) when one is
    /// configured, else `None`.
    pub fn text_thresholds(&self) -> Option<(f32, f32, f32)> {
        self.textdet.as_ref().map(|d| {
            let c = d.config();
            (c.bin_thresh, c.box_thresh, c.unclip_ratio)
        })
    }

    /// Whether the ONNX text detector is configured.
    pub fn has_textdet(&self) -> bool {
        self.textdet.is_some()
    }
}

impl DetectStage for DefaultDetect {
    fn detect(&self, image: &RgbImage, params: &EngineParams) -> Result<Vec<Region>, EngineError> {
        let rgba = RgbaImage::from_raw(
            image.width(),
            image.height(),
            image
                .pixels()
                .flat_map(|p| [p[0], p[1], p[2], 255])
                .collect(),
        )
        .ok_or_else(|| EngineError::Detect("cannot build RGBA image".to_string()))?;
        let matches =
            match_pack_with_priors(&rgba, &self.pack, params.template_top_k, &self.priors)?;
        let mut regions: Vec<Region> = matches
            .into_iter()
            .map(|m| Region {
                shape: RegionShape::Box {
                    x: m.bbox.x,
                    y: m.bbox.y,
                    width: m.bbox.width,
                    height: m.bbox.height,
                },
                kind: RegionKind::Template,
                confidence: m.score.clamp(0.0, 1.0),
                // P2-087: the pack's canonical detector_id, not
                // "template-pack v{}" — the batch stamps
                // detector_id() too, so both producers agree.
                source_model: Some(self.pack.detector_id()),
            })
            .collect();
        if let Some(detector) = &self.textdet {
            for text_box in detector.detect_boxes(image)? {
                regions.push(Region {
                    shape: RegionShape::Box {
                        x: text_box.x,
                        y: text_box.y,
                        width: text_box.width,
                        height: text_box.height,
                    },
                    kind: RegionKind::Text,
                    confidence: text_box.score.clamp(0.0, 1.0),
                    source_model: Some(self.textdet_label.to_string()),
                });
            }
        }
        if regions.is_empty() {
            return Ok(vec![]);
        }
        let set = RegionSet::new(image.width(), image.height(), regions);
        let (merged, _) = merge_region_set(&set, params.merge_iou_threshold)?;
        Ok(merged.regions)
    }
}

/// The default Plan stage: rasterize + dilate.
pub struct DefaultPlan;

impl PlanStage for DefaultPlan {
    fn plan(
        &self,
        regions: &[Region],
        width: u32,
        height: u32,
        params: &EngineParams,
    ) -> Result<GrayImage, EngineError> {
        let total = (width as usize)
            .checked_mul(height as usize)
            .ok_or_else(|| EngineError::Plan("image too large".to_string()))?;
        let mut bits = vec![false; total];
        for region in regions {
            region.validate(width, height).map_err(EngineError::from)?;
            rasterize_region(&region.shape, width, height, &mut bits)?;
        }
        if params.dilate_px > 0 {
            bits = dilate_mask(&bits, width, height, params.dilate_px)?;
        }
        let mut mask = GrayImage::new(width, height);
        for (i, px) in mask.pixels_mut().enumerate() {
            px[0] = if bits[i] { 255 } else { 0 };
        }
        Ok(mask)
    }
}

/// The default Inpaint stage: Telea, or LaMa when configured.
pub struct DefaultInpaint {
    telea: TeleaInpainter,
    lama: Option<LamaInpainter>,
}

impl DefaultInpaint {
    /// Telea-only (no model file needed).
    pub fn telea() -> Result<Self, EngineError> {
        Ok(Self {
            telea: TeleaInpainter::new(FallbackConfig::default())?,
            lama: None,
        })
    }

    /// Add a LaMa inpainter (built by the caller via
    /// [`build_inpainter`](crate::inpaint::build_inpainter)).
    pub fn with_lama(&mut self, lama: LamaInpainter) -> &mut Self {
        self.lama = Some(lama);
        self
    }

    /// The report label for the backend that will run.
    pub fn inpainter_label(&self, params: &EngineParams) -> &'static str {
        match params.backend {
            InpaintBackend::Telea => "telea-v1",
            InpaintBackend::Lama => REPORT_INPAINTER_LABEL,
        }
    }
}

impl InpaintStage for DefaultInpaint {
    fn inpaint(
        &self,
        image: &RgbImage,
        mask: &GrayImage,
        params: &EngineParams,
    ) -> Result<RgbImage, EngineError> {
        match params.backend {
            InpaintBackend::Telea => Ok(self.telea.inpaint(image, mask)?),
            InpaintBackend::Lama => match &self.lama {
                Some(lama) => Ok(lama.inpaint(image, mask)?),
                None => Err(EngineError::Inpaint(
                    "backend is LaMa but no LaMa inpainter was configured".to_string(),
                )),
            },
        }
    }
}

/// The default Encode stage: per-format encode + guard.
/// TIFF has no encoder yet and video is Phase 3 — both fail
/// closed here rather than silently re-encoding lossy.
pub struct DefaultEncode;

impl EncodeStage for DefaultEncode {
    fn encode(
        &self,
        image: &RgbImage,
        kind: MediaKind,
        source: &[u8],
        mask: &GrayImage,
        icc: Option<&[u8]>,
        _params: &EngineParams,
    ) -> Result<EncodedOutput, EngineError> {
        let dyn_image = DynamicImage::ImageRgb8(image.clone());
        let (bytes, report_encode, jpeg_quality) = match kind {
            MediaKind::Jpeg => {
                let encoded = encode_jpeg_with_icc(&dyn_image, source, icc)?;
                (
                    encoded.bytes,
                    ReportEncode::from_jpeg(&encoded.report),
                    Some(encoded.report.jpeg_quality),
                )
            }
            MediaKind::Png => {
                let encoded = encode_png_with_icc(&dyn_image, mask, icc)?;
                (
                    encoded.bytes,
                    ReportEncode {
                        color_mode: None,
                        estimated_source_q: None,
                    },
                    None,
                )
            }
            MediaKind::WebP => {
                let encoded = encode_webp_with_icc(&dyn_image, false, icc)?;
                (
                    encoded.bytes,
                    ReportEncode {
                        color_mode: None,
                        estimated_source_q: None,
                    },
                    None,
                )
            }
            MediaKind::Avif => {
                return Err(EngineError::Encode(
                    "AVIF encode needs the `avif` feature build".to_string(),
                ));
            }
            MediaKind::Tiff => {
                return Err(EngineError::Encode(
                    "TIFF encode is not implemented yet".to_string(),
                ));
            }
            MediaKind::Mp4 | MediaKind::Mkv | MediaKind::Webm => {
                return Err(EngineError::Unsupported(
                    "video encode is Phase 3 work".to_string(),
                ));
            }
        };
        verify_encoded_output(&bytes, kind, image.width(), image.height())?;
        Ok(EncodedOutput {
            bytes,
            report_encode,
            jpeg_quality,
        })
    }
}

/// The default QC stage: complement metrics + gate.
pub struct DefaultQc;

impl QcStage for DefaultQc {
    fn check(
        &self,
        input: &GrayImage,
        output: &GrayImage,
        mask: &GrayImage,
    ) -> Result<(MaskedMetrics, GateOutcome), EngineError> {
        let metrics = masked_metrics(input, output, mask)?;
        let outcome = evaluate(metrics.ssim_unmasked, metrics.psnr_unmasked_db);
        Ok((metrics, outcome))
    }
}

/// The default engine: the real stages, wired in pipeline
/// order. Construct with [`DefaultEngine::new`] (Telea) and add
/// LaMa / text detection with the `with_*` builders.
pub struct DefaultEngine {
    detect: DefaultDetect,
    plan: DefaultPlan,
    inpaint: DefaultInpaint,
    encode: DefaultEncode,
    qc: DefaultQc,
}

impl DefaultEngine {
    /// Template-only detection + Telea inpaint (no model files
    /// needed — the CI-safe configuration).
    pub fn new(pack: TemplatePack, priors: PositionPriors) -> Result<Self, EngineError> {
        Ok(Self {
            detect: DefaultDetect::new(pack, priors),
            plan: DefaultPlan,
            inpaint: DefaultInpaint::telea()?,
            encode: DefaultEncode,
            qc: DefaultQc,
        })
    }

    /// Add the ONNX text detector.
    pub fn with_textdet(mut self, detector: DbNetDetector, label: &'static str) -> Self {
        self.detect.with_textdet(detector, label);
        self
    }

    /// Add a LaMa inpainter (selected by
    /// `params.backend == Lama`).
    pub fn with_lama(mut self, lama: LamaInpainter) -> Self {
        self.inpaint.with_lama(lama);
        self
    }

    /// The shared intake → detect → plan prefix of `process`
    /// and `detect_only` (one source of truth; ADR-0144 §2).
    /// Returns the prepared input plus the detect-stage wall
    /// time in ms (for the dry-run timings).
    ///
    /// P2-092 (FR-D-03): the merge lives here. Detections run
    /// unless the mode is `Manual` (hints only — no model run to
    /// discard); the hint regions convert original → decoded
    /// space with the intake's transform; the reported region
    /// list is the mode merge, and the mask is the mode merge of
    /// the detection mask (Plan stage, inpaint-band dilation)
    /// with the hint mask (`hints_to_mask`, policy radius 2 px,
    /// ADR-0081) — see `crate::merge` and ADR-0153.
    fn prepare(
        &self,
        input: &[u8],
        params: &EngineParams,
    ) -> Result<(PreparedInput, u64), EngineError> {
        params.validate()?;
        let intake = run_intake(
            input,
            params.max_bytes,
            DecodeBudget::new(params.decode_budget_bytes),
        )?;
        if intake.bit_depth != 8 {
            return Err(EngineError::Unsupported(format!(
                "bit depth {} is not supported by the v1 pipeline (8-bit only)",
                intake.bit_depth
            )));
        }
        let kind = intake.kind;
        let (width, height) = (intake.width, intake.height);
        let image = intake.image.to_rgb8();
        let icc_bytes: Option<Vec<u8>> = intake.icc.bytes.clone();
        let transform = intake.orientation.transform;
        let (orig_width, orig_height) = original_dims(width, height, transform);
        let start = Instant::now();
        let detections = if params.mode == MergeMode::Manual {
            Vec::new()
        } else {
            self.detect.detect(&image, params)?
        };
        let detect_ms = start.elapsed().as_millis() as u64;
        let (regions, _) = merge_regions_for_mode(
            &detections,
            &params.hints,
            transform,
            orig_width,
            orig_height,
            params.mode,
            params.merge_iou_threshold,
        )
        .map_err(|e| EngineError::Plan(e.to_string()))?;
        let detection_mask = self.plan.plan(&detections, width, height, params)?;
        let hint_bits = hints_to_mask(
            &params.hints,
            transform,
            orig_width,
            orig_height,
            width,
            height,
            MorphologyConfig::default().dilate_radius,
        )
        .map_err(|e| EngineError::Plan(e.to_string()))?;
        let mut hint_mask = GrayImage::new(width, height);
        for (i, px) in hint_mask.pixels_mut().enumerate() {
            px[0] = if hint_bits[i] { 255 } else { 0 };
        }
        let mask = merge_masks(&detection_mask, &hint_mask, params.mode)
            .map_err(|e| EngineError::Plan(e.to_string()))?;
        Ok((
            PreparedInput {
                kind,
                width,
                height,
                image,
                icc: icc_bytes,
                regions,
                detections,
                hint_mask,
                mask,
            },
            detect_ms,
        ))
    }
}

/// The prepared input: everything intake → detect → plan
/// produces, shared by `process` and `detect_only`.
struct PreparedInput {
    kind: MediaKind,
    width: u32,
    height: u32,
    image: RgbImage,
    icc: Option<Vec<u8>>,
    /// The merged region list (mode merge) — what the report
    /// and the detections document carry.
    regions: Vec<Region>,
    /// The raw detections (pre-merge) — the retry re-plans from
    /// these so the hint mask is never re-dilated (ADR-0153).
    detections: Vec<Region>,
    /// The hint mask (`hints_to_mask`, policy radius) — fixed
    /// across attempts, including the retry.
    hint_mask: GrayImage,
    /// The mode-merged removal mask for the first attempt.
    mask: GrayImage,
}

impl Engine for DefaultEngine {
    fn process(&self, input: &[u8], params: &EngineParams) -> Result<EngineOutput, EngineError> {
        let (prepared, _) = self.prepare(input, params)?;
        let PreparedInput {
            kind,
            width,
            height,
            image,
            icc: icc_bytes,
            regions,
            detections,
            hint_mask,
            mask,
        } = prepared;
        let in_gray = image::imageops::grayscale(&image);

        // One attempt: inpaint + encode + score. The closure
        // shape lets the retry below reuse it.
        let run_attempt = |mask: &GrayImage,
                           params: &EngineParams|
         -> Result<
            (RgbImage, EncodedOutput, MaskedMetrics, GateOutcome),
            EngineError,
        > {
            let filled = self.inpaint.inpaint(&image, mask, params)?;
            let encoded =
                self.encode
                    .encode(&filled, kind, input, mask, icc_bytes.as_deref(), params)?;
            let out_gray = image::imageops::grayscale(&filled);
            let (metrics, outcome) = self.qc.check(&in_gray, &out_gray, mask)?;
            Ok((filled, encoded, metrics, outcome))
        };
        let (filled, mut encoded, mut metrics, outcome) = run_attempt(&mask, params)?;
        let mut outcome = outcome;

        // One stronger retry on gate failure (P2-077): wider
        // dilation, then re-inpaint + re-encode + re-score.
        // `run_with_retry` owns the gate flow; the closure
        // stashes the retry's bytes because `Attempt` carries
        // only the image + metrics.
        let mut retry_encoded: Option<EncodedOutput> = None;
        let mut retried = false;
        if !outcome.is_pass() {
            let mut retry_params = params.clone();
            retry_params.dilate_px = retry_params.dilate_px.saturating_add(2).min(32);
            // The retry widens the DETECTION mask only (P2-092):
            // the hint mask is policy-dilated (2 px, ADR-0081)
            // and never re-dilated — widening it would eat user
            // pixels the user never asked to remove. Re-merge
            // with the fixed hint mask.
            let retry_detection_mask = self.plan.plan(&detections, width, height, &retry_params)?;
            let retry_mask = merge_masks(&retry_detection_mask, &hint_mask, params.mode)
                .map_err(|e| EngineError::Plan(e.to_string()))?;
            let first = Attempt {
                image: filled,
                metrics,
            };
            let retry_outcome = run_with_retry(first, false, || {
                let (filled2, encoded2, metrics2, _) = run_attempt(&retry_mask, &retry_params)?;
                retry_encoded = Some(encoded2);
                Ok::<Attempt, EngineError>(Attempt {
                    image: filled2,
                    metrics: metrics2,
                })
            })?;
            retried = retry_outcome.retried();
            // The report describes the last attempt: take its
            // metrics / verdict / reasons from the outcome
            // before the match moves it.
            metrics = *retry_outcome.metrics();
            let verdict = retry_outcome.verdict();
            let reasons = retry_outcome.reasons().to_vec();
            let last_image = retry_outcome.image().clone();
            match retry_outcome {
                RetryOutcome::Passed { .. } => {
                    // Unreachable: the first attempt failed, so
                    // `run_with_retry` always ran the retry.
                    // Kept for exhaustiveness.
                }
                RetryOutcome::PassedAfterRetry { .. } => {
                    encoded = retry_encoded.take().ok_or_else(|| {
                        EngineError::Qc("retry passed but its bytes were not captured".to_string())
                    })?;
                    outcome = GateOutcome { verdict, reasons };
                }
                RetryOutcome::QualityFailed { .. } => {
                    // The last attempt's image, re-encoded with
                    // the retry params (deterministic — the same
                    // bytes the retry produced). The report
                    // describes this attempt; the output is NOT
                    // delivered by default (policy §4), but it
                    // is carried for the audit trail.
                    encoded = self.encode.encode(
                        &last_image,
                        kind,
                        input,
                        &retry_mask,
                        icc_bytes.as_deref(),
                        &retry_params,
                    )?;
                    outcome = GateOutcome { verdict, reasons };
                }
            }
        }
        let mut report_metrics = crate::report::ReportMetrics::from_masked(&metrics);
        report_metrics.gate = Some(outcome.verdict);
        report_metrics.gate_reasons = outcome.reasons.clone();
        let report = QualityReport::new(
            ReportModels {
                detector: REPORT_DETECTOR_LABEL.to_string(),
                inpainter: self.inpaint.inpainter_label(params).to_string(),
                // P2-087: the pack stamp, wired for real — the
                // pack that produced this report's template regions.
                template_pack: Some(self.detect.pack_detector_id()),
            },
            ReportInput {
                format: format_label(kind).to_string(),
                width,
                height,
                icc: icc_bytes.is_some(),
            },
            ReportOutput {
                format: format_label(kind).to_string(),
                width,
                height,
                jpeg_quality: encoded.jpeg_quality,
            },
            report_metrics,
            encoded.report_encode,
            regions
                .iter()
                .enumerate()
                .map(|(i, r)| ReportRegion::from_region(i as u32 + 1, r))
                .collect(),
            retried,
            0,
        );
        report
            .validate()
            .map_err(|e| EngineError::Qc(e.to_string()))?;
        Ok(EngineOutput {
            output: encoded.bytes,
            mask,
            report,
        })
    }

    fn detect_only(
        &self,
        input: &[u8],
        params: &EngineParams,
    ) -> Result<DetectOnlyOutput, EngineError> {
        let (prepared, detect_ms) = self.prepare(input, params)?;
        let PreparedInput {
            width,
            height,
            regions,
            mask,
            ..
        } = prepared;
        let mut thresholds = DetectionThresholds {
            match_thresholds: self.detect.match_thresholds(),
            ..Default::default()
        };
        if let Some((bin, box_t, unclip)) = self.detect.text_thresholds() {
            thresholds.text_bin_thresh = Some(bin);
            thresholds.text_box_thresh = Some(box_t);
            thresholds.text_unclip_ratio = Some(unclip);
        }
        // Per-stage timings are filled only when that stage ran
        // alone: template matching and text detection share one
        // `detect()` call, so a split would be invented (ADR-0144
        // §3). The total is always measured.
        let timings = DetectionTimings {
            match_ms: if self.detect.has_textdet() {
                None
            } else {
                Some(detect_ms)
            },
            total_ms: detect_ms,
            ..Default::default()
        };
        // Model versions (P2-087): the text detector's reported
        // version, if it reports one — empty on the template-only
        // engine (absence means "version unknown", never "model
        // did not run"; the stage's thresholds/timings show that).
        let mut model_versions = BTreeMap::new();
        if let Some((model_id, version)) = self.detect.textdet_model_version() {
            model_versions.insert(model_id, version);
        }
        let detections = DetectionResult::new(
            width,
            height,
            regions,
            Some(self.detect.pack_version()),
            model_versions,
            thresholds,
            timings,
        );
        // A returned dry run is always a valid document (the
        // CI-FAIL-040 lesson).
        detections
            .validate()
            .map_err(|e| EngineError::Detect(e.to_string()))?;
        Ok(DetectOnlyOutput { mask, detections })
    }

    fn metadata_only(
        &self,
        input: &[u8],
        params: &EngineParams,
    ) -> Result<MetadataOnlyOutput, EngineError> {
        params.validate()?;
        let intake = run_intake(
            input,
            params.max_bytes,
            DecodeBudget::new(params.decode_budget_bytes),
        )?;
        let kind = intake.kind;
        // Byte surgery exists only for JPEG/PNG/WebP (ADR-0145
        // §4): TIFF needs an IFD rewrite, AVIF a meta-box
        // rewrite, video is Phase 3 (ffmpeg stream copy).
        match kind {
            MediaKind::Jpeg | MediaKind::Png | MediaKind::WebP => {}
            other => {
                return Err(EngineError::Unsupported(format!(
                    "metadata_only has no byte-surgery path for {other:?} in this ticket"
                )));
            }
        }
        let mut stripped = strip_metadata(input, kind)?;
        // The orientation tag goes with the EXIF: record it so
        // the job layer can warn (stored pixels are unchanged,
        // but a viewer now shows stored orientation — ADR-0145 §5).
        stripped.orientation_tag_removed = intake
            .exif
            .orientation
            .is_some_and(|orientation| orientation != 1);
        // Prove the AC in production, not just in tests (the
        // P2-061/P2-069 precedent): the output re-scans with no
        // EXIF/XMP, and decodes to the same stored pixels as the
        // input. The reference is the raw decode — intake.image
        // is orientation-normalized, the container bytes are not.
        let presence =
            scan_metadata_presence(&stripped.output, kind).map_err(EngineError::Encode)?;
        if presence.exif || presence.xmp {
            return Err(EngineError::Encode(
                "metadata_only output still carries EXIF/XMP (PF-4006)".to_string(),
            ));
        }
        let reference =
            decode_image(input, kind).map_err(|e| EngineError::Encode(e.to_string()))?;
        let decoded =
            decode_image(&stripped.output, kind).map_err(|e| EngineError::Encode(e.to_string()))?;
        if decoded.image.color() != reference.image.color()
            || decoded.image.as_bytes() != reference.image.as_bytes()
        {
            return Err(EngineError::Encode(
                "metadata_only output pixels differ from input (PF-4006)".to_string(),
            ));
        }
        Ok(stripped)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::region::BoundingBox;

    fn params() -> EngineParams {
        EngineParams::default()
    }

    #[test]
    fn params_default_is_valid() {
        params().validate().unwrap();
    }

    #[test]
    fn params_rejects_zero_caps() {
        let mut p = params();
        p.max_bytes = 0;
        assert!(matches!(p.validate(), Err(EngineError::InvalidParams(_))));
        let mut p = params();
        p.decode_budget_bytes = 0;
        assert!(matches!(p.validate(), Err(EngineError::InvalidParams(_))));
    }

    #[test]
    fn params_rejects_bad_knobs() {
        let mut p = params();
        p.dilate_px = 33;
        assert!(p.validate().is_err());
        let mut p = params();
        p.template_top_k = 0;
        assert!(p.validate().is_err());
        let mut p = params();
        p.merge_iou_threshold = 1.5;
        assert!(p.validate().is_err());
        let mut p = params();
        p.merge_iou_threshold = f32::NAN;
        assert!(p.validate().is_err());
    }

    #[test]
    fn rasterize_box_fills_rect() {
        let mut mask = vec![false; 16];
        rasterize_region(
            &RegionShape::Box {
                x: 1,
                y: 1,
                width: 2,
                height: 2,
            },
            4,
            4,
            &mut mask,
        )
        .unwrap();
        assert_eq!(
            mask,
            vec![
                false, false, false, false, false, true, true, false, false, true, true, false,
                false, false, false, false,
            ]
        );
    }

    #[test]
    fn rasterize_box_out_of_bounds_fails_closed() {
        let mut mask = vec![false; 16];
        assert!(rasterize_region(
            &RegionShape::Box {
                x: 3,
                y: 3,
                width: 2,
                height: 2,
            },
            4,
            4,
            &mut mask,
        )
        .is_err());
    }

    #[test]
    fn rasterize_polygon_fills_interior() {
        let mut mask = vec![false; 25];
        rasterize_region(
            &RegionShape::Polygon {
                points: vec![
                    Point { x: 1, y: 1 },
                    Point { x: 3, y: 1 },
                    Point { x: 3, y: 3 },
                    Point { x: 1, y: 3 },
                ],
            },
            5,
            5,
            &mut mask,
        )
        .unwrap();
        // Interior pixel centres (2,2) are inside; the border
        // row/column centres sit on the edge lines.
        assert!(mask[2 * 5 + 2]);
        assert!(!mask[0]);
        assert!(!mask[24]);
    }

    #[test]
    fn rasterize_rle_roundtrip() {
        let mut mask = vec![false; 8];
        rasterize_region(
            &RegionShape::RleMask {
                width: 4,
                height: 2,
                runs: vec![5, 2, 1],
            },
            4,
            2,
            &mut mask,
        )
        .unwrap();
        assert_eq!(
            mask,
            vec![false, false, false, false, false, true, true, false]
        );
    }

    #[test]
    fn rasterize_rle_wrong_total_fails_closed() {
        let mut mask = vec![false; 8];
        assert!(rasterize_region(
            &RegionShape::RleMask {
                width: 4,
                height: 2,
                runs: vec![3, 2],
            },
            4,
            2,
            &mut mask,
        )
        .is_err());
    }

    #[test]
    fn plan_dilates_and_validates() {
        let plan = DefaultPlan;
        let regions = vec![Region {
            shape: RegionShape::Box {
                x: 2,
                y: 2,
                width: 1,
                height: 1,
            },
            kind: RegionKind::Template,
            confidence: 0.9,
            source_model: None,
        }];
        let mask = plan.plan(&regions, 5, 5, &params()).unwrap();
        // 1 px dilated by 6 covers the whole 5x5 image.
        assert!(mask.pixels().all(|p| p[0] == 255));
        let mut no_dilate = params();
        no_dilate.dilate_px = 0;
        let mask = plan.plan(&regions, 5, 5, &no_dilate).unwrap();
        assert_eq!(mask.get_pixel(2, 2)[0], 255);
        assert_eq!(mask.get_pixel(0, 0)[0], 0);
    }

    #[test]
    fn plan_empty_regions_is_empty_mask() {
        let mask = DefaultPlan.plan(&[], 4, 4, &params()).unwrap();
        assert!(mask.pixels().all(|p| p[0] == 0));
    }

    #[test]
    fn engine_error_pf_code_passthrough() {
        // Stage errors carry no code; only intake failures do.
        let err = EngineError::Detect("x".to_string());
        assert_eq!(err.pf_code(), None);
        let err = EngineError::Encode("corrupt".to_string());
        assert_eq!(err.pf_code(), None);
    }

    #[test]
    fn bbox_helper_matches_region() {
        let b = BoundingBox {
            x: 1,
            y: 2,
            width: 3,
            height: 4,
        };
        assert_eq!(b.area(), 12);
    }
}
