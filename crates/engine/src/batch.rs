//! Batched inference (P2-039, ADR-0102, FR-D-02).
//!
//! [`detect_batch`] runs detection over N images in one call and
//! returns one [`DetectionResult`](crate::detection_result::DetectionResult)
//! per image, in input order. The batch is the unit the video
//! pipeline (Phase 3) will feed frame-by-frame — "video mode
//! later" means a frame source, not a new batch shape.
//!
//! # What "batch" means here (ADR-0102 §1)
//!
//! Batching N IMAGES, not batching regions within/across images:
//! each image produces its own `DetectionResult`, the per-image
//! type P2-038 defined. Batching regions was considered and
//! rejected — per-box work is already cheap (the tile planner,
//! P2-016, owns region batching inside one image) and no
//! `DetectionResult` field could carry a cross-image region batch.
//!
//! # Where the throughput gain comes from (ADR-0102 §2)
//!
//! The per-image work is inherently per-image: the NCC sweep
//! (P2-024) scores every position of every image, and no template
//! preparation can be shared across different-size images (the
//! coarse scale derives from the image width). A sequential batch
//! would measure ~1.0x — the same work, regrouped. So the gain is
//! PARALLELISM: the batch runs images concurrently on scoped
//! threads (`std::thread::scope`, no new dependency), one chunk
//! per thread, results reassembled in input order. The matcher is
//! deterministic (FR-D-06) and every stage is pure per image, so
//! the threaded batch returns byte-identical results to the
//! sequential calls — the thread count changes timing, never
//! output. The bench leg (`batch_4x/*` in `benches/detect.rs`)
//! measures the gain against 4x the sequential `pipeline/*` leg.
//!
//! The ort session pool (P2-033) is shared, not duplicated: a
//! batch with a text detector passes the SAME detector to every
//! thread, and each image's `detect` checks a session out of the
//! pool and returns it — concurrent images block on the pool
//! (pool size 2 by default) instead of racing on one session.
//! That is why the [`TextDetector`](crate::textdet::TextDetector)
//! trait object the batch takes is `Sync` (proven for both
//! detectors by a compile-time assert in `textdet.rs`).
//!
//! # Caps (ADR-0102 §3)
//!
//! Two batch-level caps, both fail-closed for the WHOLE call
//! before any image is processed (no partial work on a
//! cap breach):
//! * [`DEFAULT_MAX_BATCH_IMAGES`] = 32 images — one second of
//!   30 fps video, plus margin.
//! * [`DEFAULT_MAX_BATCH_PIXELS`] = 512 MP total decoded pixels
//!   — admits 32x 4K (265 MP). The batch processes images
//!   sequentially within each thread and borrows the inputs, so
//!   it never holds more than one image's transient buffers plus
//!   the (small) results: this cap is a total-WORK bound per call,
//!   not a memory bound. The MEMORY bound stays per image — the
//!   P2-006 cap (8000 px per side, 64 MP), enforced per item
//!   below, exactly the cap
//!   [`DetectionResult::validate`](crate::detection_result::DetectionResult::validate)
//!   enforces on the built result.
//!
//! # Error shape (ADR-0102 §4)
//!
//! Batch-level failures ([`BatchError`]: too many images, too
//! many pixels, bad config) fail the whole call. Per-image
//! failures ([`BatchItemError`]) fail ONLY that item: the batch
//! still returns every other image's result, in input order, so
//! one bad frame never loses the rest of the second. A text-stage
//! failure fails its item too — a partial result (matcher regions
//! with no text regions, thresholds claiming text ran) would
//! misrepresent which stages ran, so the item fails closed
//! instead. An empty batch is a valid no-op (`Ok(vec![])`).
//!
//! # What the batch does NOT do
//!
//! * Overlay classification (P2-037) is NOT wired in: no
//!   `DetectionResult` field carries the per-region overlay
//!   verdict, and dropping scene-text regions would destroy
//!   information the pipeline needs. The batch returns every
//!   text region; overlay stays a pipeline-stage decision
//!   (Phase 3). `overlay_threshold` / `overlay_ms` stay `None`
//!   in batch results (the stage did not run).
//! * No production caller yet (the pipeline wires the batch in
//!   Phase 3; the P2-003–P2-021 parse-only precedent) — the batch
//!   is proven by the unit tests here and the bench leg, not by
//!   a caller.

use std::collections::BTreeMap;
use std::time::Instant;

use image::RgbaImage;
use thiserror::Error;

use crate::detect::{match_pack_with_priors, Match, MatchError, PositionPriors};
use crate::detection_result::{
    DetectionError, DetectionResult, DetectionThresholds, DetectionTimings,
};
use crate::region::{Region, RegionKind, RegionShape, MAX_REGION_DIMENSION, MAX_REGION_PIXELS};
use crate::template_pack::TemplatePack;
use crate::textdet::{TextDetError, TextDetector};

/// Most images one batch may hold (ADR-0102 §3): one second of
/// 30 fps video, plus margin.
pub const DEFAULT_MAX_BATCH_IMAGES: usize = 32;

/// Most total decoded pixels one batch may hold (ADR-0102 §3):
/// 512 MP admits 32x 4K (265 MP). A total-WORK bound per call —
/// the batch borrows its inputs and processes sequentially within
/// each thread, so it never holds more than one image's transient
/// buffers; the memory bound stays the per-image P2-006 cap.
pub const DEFAULT_MAX_BATCH_PIXELS: u64 = 512_000_000;

/// Most threads a batch may use (ADR-0102 §2): above this,
/// threads only add scheduling overhead on the build VM and the
/// 4-vCPU target. `threads = 0` means auto (available
/// parallelism, clamped to this).
pub const MAX_BATCH_THREADS: usize = 16;

/// Default `top_k` per template (ADR-0091, same as `pf-eval` and
/// the golden suite).
pub const DEFAULT_TOP_K: usize = 4;

/// Failures of the batch as a whole (ADR-0102 §4): a cap breach
/// or a bad config fails the call before any image is processed —
/// no partial work.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum BatchError {
    /// The batch holds more images than [`BatchConfig::max_images`].
    #[error("batch of {count} images exceeds the max of {max}")]
    TooManyImages {
        /// Images in the batch.
        count: usize,
        /// The configured cap.
        max: usize,
    },
    /// The batch's total decoded pixels exceed
    /// [`BatchConfig::max_total_pixels`].
    #[error("batch total {total} px exceeds the max of {max} px")]
    TooManyPixels {
        /// Total decoded pixels across the batch.
        total: u64,
        /// The configured cap.
        max: u64,
    },
    /// The [`BatchConfig`] itself is out of range.
    #[error("invalid batch config: {0}")]
    InvalidConfig(String),
}

/// Failures of ONE image inside a batch (ADR-0102 §4): the item
/// fails, the rest of the batch still returns. No panics: every
/// rejection is a value.
#[derive(Debug, Error)]
pub enum BatchItemError {
    /// The input image has a zero dimension.
    #[error("cannot detect in an empty image ({0}x{1})")]
    EmptyImage(u32, u32),
    /// The image exceeds the P2-006 intake cap (8000 px per side,
    /// 64 MP total) — the same cap
    /// [`DetectionResult::validate`](crate::detection_result::DetectionResult::validate)
    /// enforces, checked here so the error names the image.
    #[error("image {width}x{height} ({pixels} px) exceeds the 8000 px / 64 MP intake cap")]
    ImageTooLarge {
        /// Image width in pixels.
        width: u32,
        /// Image height in pixels.
        height: u32,
        /// Total pixels (`width * height`).
        pixels: u64,
    },
    /// The template matcher failed on this image.
    #[error("template match failed: {0}")]
    Match(#[from] MatchError),
    /// The text detector failed on this image (the item fails
    /// closed — a partial result would misrepresent which stages
    /// ran).
    #[error("text detection failed: {0}")]
    TextDetect(#[from] TextDetError),
    /// The result built for this image failed its own validation
    /// (defense: a match whose raw NCC score is negative can be
    /// kept by a prior boost past a low threshold, and a negative
    /// score is not a valid region confidence — the item fails
    /// instead of emitting an invalid result).
    #[error("built detection result failed validation: {0}")]
    InvalidResult(#[from] DetectionError),
}

/// How one batch runs: the caps, the per-template `top_k`, the
/// position priors, and the thread count.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BatchConfig {
    /// Most images per batch ([`DEFAULT_MAX_BATCH_IMAGES`]).
    pub max_images: usize,
    /// Most total decoded pixels per batch
    /// ([`DEFAULT_MAX_BATCH_PIXELS`]).
    pub max_total_pixels: u64,
    /// Most matches kept per template ([`DEFAULT_TOP_K`]).
    pub top_k: usize,
    /// Position priors for the matcher (ADR-0089).
    pub priors: PositionPriors,
    /// Threads for the batch (`0` = auto: available parallelism,
    /// clamped `1..=`[`MAX_BATCH_THREADS`]). `1` runs sequentially
    /// (same results, no threads spawned).
    pub threads: usize,
}

impl Default for BatchConfig {
    /// The documented defaults (ADR-0102 §2–§3): 32 images,
    /// 512 MP total, top_k 4, default priors, auto threads.
    fn default() -> Self {
        Self {
            max_images: DEFAULT_MAX_BATCH_IMAGES,
            max_total_pixels: DEFAULT_MAX_BATCH_PIXELS,
            top_k: DEFAULT_TOP_K,
            priors: PositionPriors::default(),
            threads: 0,
        }
    }
}

impl BatchConfig {
    /// Build with explicit values, validated fail-closed:
    /// `max_images >= 1`, `max_total_pixels >= 1`, `top_k >= 1`,
    /// `threads <= MAX_BATCH_THREADS` (`0` = auto).
    pub fn new(
        max_images: usize,
        max_total_pixels: u64,
        top_k: usize,
        priors: PositionPriors,
        threads: usize,
    ) -> Result<Self, BatchError> {
        if max_images == 0 {
            return Err(BatchError::InvalidConfig(
                "max_images must be >= 1, got 0".to_string(),
            ));
        }
        if max_total_pixels == 0 {
            return Err(BatchError::InvalidConfig(
                "max_total_pixels must be >= 1, got 0".to_string(),
            ));
        }
        if top_k == 0 {
            return Err(BatchError::InvalidConfig(
                "top_k must be >= 1, got 0".to_string(),
            ));
        }
        if threads > MAX_BATCH_THREADS {
            return Err(BatchError::InvalidConfig(format!(
                "threads must be 0 (auto) or 1..={MAX_BATCH_THREADS}, got {threads}"
            )));
        }
        Ok(Self {
            max_images,
            max_total_pixels,
            top_k,
            priors,
            threads,
        })
    }

    /// The thread count this batch actually uses: the configured
    /// value, or available parallelism (clamped
    /// `1..=`[`MAX_BATCH_THREADS`]) when the config says auto
    /// (0). Falls back to 1 if the parallelism query fails (it
    /// cannot fail on Linux, but a batch must not die on a query
    /// error — the [`OrtConfig::resolved_threads`](crate::ort_runtime::OrtConfig::resolved_threads)
    /// precedent).
    pub fn resolved_threads(&self) -> usize {
        if self.threads != 0 {
            return self.threads;
        }
        std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1)
            .clamp(1, MAX_BATCH_THREADS)
    }
}

/// Detect over N images in one call: one
/// [`DetectionResult`](crate::detection_result::DetectionResult)
/// per image, in input order (ADR-0102).
///
/// * `images` — the batch, borrowed (the caller keeps the pixels;
///   the batch never holds more than one image's transient
///   buffers per thread).
/// * `pack` — the template pack (shared across threads; the
///   matcher is pure per image).
/// * `config` — the caps, `top_k`, priors, and thread count.
/// * `text_detector` — when present, every image also runs text
///   detection (the SAME detector is shared across threads — it
///   must be `Sync`, and its pool serializes concurrent session
///   checkouts); when absent, the results carry matcher regions
///   only and the text thresholds stay `None`.
///
/// The caps are checked FIRST: a breach fails the whole call
/// ([`BatchError`]) before any image is processed. Per-image
/// failures surface as `Err` items in the returned `Vec` — the
/// rest of the batch still returns. An empty batch is `Ok(vec![])`.
/// Results are deterministic (FR-D-06): the thread count changes
/// timing, never output.
pub fn detect_batch(
    images: &[&RgbaImage],
    pack: &TemplatePack,
    config: &BatchConfig,
    text_detector: Option<&(dyn TextDetector + Sync)>,
) -> Result<Vec<Result<DetectionResult, BatchItemError>>, BatchError> {
    if images.len() > config.max_images {
        return Err(BatchError::TooManyImages {
            count: images.len(),
            max: config.max_images,
        });
    }
    let total_pixels = images.iter().fold(0u64, |sum, image| {
        sum.saturating_add(u64::from(image.width()) * u64::from(image.height()))
    });
    if total_pixels > config.max_total_pixels {
        return Err(BatchError::TooManyPixels {
            total: total_pixels,
            max: config.max_total_pixels,
        });
    }
    if images.is_empty() {
        return Ok(Vec::new());
    }
    let n_threads = config.resolved_threads().min(images.len());
    if n_threads <= 1 {
        return Ok(images
            .iter()
            .map(|image| detect_one(image, pack, config, text_detector))
            .collect());
    }
    // One chunk per thread, sequential within the chunk; the
    // chunks are reassembled in order, so the batch output is
    // input-ordered (and identical to the sequential run).
    let chunk = images.len().div_ceil(n_threads);
    let mut results: Vec<Result<DetectionResult, BatchItemError>> =
        Vec::with_capacity(images.len());
    std::thread::scope(|scope| {
        let mut handles = Vec::with_capacity(n_threads);
        for chunk_images in images.chunks(chunk) {
            handles.push(scope.spawn(move || {
                chunk_images
                    .iter()
                    .map(|image| detect_one(image, pack, config, text_detector))
                    .collect::<Vec<_>>()
            }));
        }
        for handle in handles {
            results.extend(handle.join().expect("batch worker thread must not panic"));
        }
    });
    Ok(results)
}

/// The per-template match thresholds that governed the run, taken
/// from the pack manifest itself (no invented values — the
/// P2-038 test helper, moved into the library so the batch and
/// the tests agree).
fn match_thresholds(pack: &TemplatePack) -> BTreeMap<String, f32> {
    pack.templates
        .iter()
        .map(|t| (t.name.clone(), t.params.match_threshold))
        .collect()
}

/// Convert matcher output to regions: kind `template`, confidence
/// = the raw measured NCC score, `source_model` = the pack's
/// `detector_id` (the P2-038 `regions_from_matches` conversion —
/// the batch is its first library caller).
fn regions_from_matches(pack: &TemplatePack, matches: &[Match]) -> Vec<Region> {
    matches
        .iter()
        .map(|m| Region {
            shape: RegionShape::Box {
                x: m.bbox.x,
                y: m.bbox.y,
                width: m.bbox.width,
                height: m.bbox.height,
            },
            kind: RegionKind::Template,
            confidence: m.score,
            source_model: Some(pack.detector_id()),
        })
        .collect()
}

/// The version entry a detector contributes to `model_versions`:
/// the decimal rendering of the reported version — EXCEPT
/// `i64::MAX`, which ONNX uses for "unset" (ADR-0098: the
/// PP-OCRv5 det model reports it), and which contributes NO entry,
/// exactly like a model that reports no version at all (ADR-0101).
/// Whether a model ran is shown by its stage's thresholds and
/// timings, never by this map's absence.
///
/// Shared with the pipeline (P2-087): the pipeline's `detect_only`
/// fills the same map from the same rule, so the two producers can
/// never disagree about what counts as a version.
pub(crate) fn model_version_entry(
    detector: &(dyn TextDetector + Sync),
) -> Option<(String, String)> {
    match detector.model_version() {
        Some(version) if version != i64::MAX => {
            Some((detector.model_id().to_string(), version.to_string()))
        }
        _ => None,
    }
}

/// The batch's per-image cap: zero dims fail, and the P2-006 cap
/// (8000 px per side, 64 MP) is enforced here so the error names
/// the image — the same cap `DetectionResult::validate` enforces
/// on the built result, so the two checks agree by construction
/// (both read `MAX_REGION_DIMENSION` / `MAX_REGION_PIXELS`).
fn check_dims(image: &RgbaImage) -> Result<(), BatchItemError> {
    let (width, height) = image.dimensions();
    if width == 0 || height == 0 {
        return Err(BatchItemError::EmptyImage(width, height));
    }
    let pixels = u64::from(width) * u64::from(height);
    if width > MAX_REGION_DIMENSION || height > MAX_REGION_DIMENSION || pixels > MAX_REGION_PIXELS {
        return Err(BatchItemError::ImageTooLarge {
            width,
            height,
            pixels,
        });
    }
    Ok(())
}

/// Convert decoded RGBA to the RGB the text detector takes: drop
/// the alpha channel (decoded pipeline images are opaque
/// post-orientation; the P2-035 detector takes `RgbImage` by
/// design). One allocation, exactly the RGB buffer — the
/// `ImageBuffer::from_fn` pixel-conversion precedent (exif / icc /
/// orientation).
fn to_rgb(image: &RgbaImage) -> image::RgbImage {
    image::RgbImage::from_fn(image.width(), image.height(), |x, y| {
        let px = image.get_pixel(x, y);
        image::Rgb([px[0], px[1], px[2]])
    })
}

/// Detect in one image: template match, then (when a detector is
/// given) text detection, assembled into a validated
/// [`DetectionResult`](crate::detection_result::DetectionResult).
/// Timings are measured wall time; a stage that did not run stays
/// `None`, and no stage can exceed the total (each stage is a
/// sub-interval of it, and `as_millis` is monotone).
fn detect_one(
    image: &RgbaImage,
    pack: &TemplatePack,
    config: &BatchConfig,
    text_detector: Option<&(dyn TextDetector + Sync)>,
) -> Result<DetectionResult, BatchItemError> {
    check_dims(image)?;
    let total_start = Instant::now();
    let match_start = Instant::now();
    let matches = match_pack_with_priors(image, pack, config.top_k, &config.priors)?;
    let match_ms = match_start.elapsed().as_millis() as u64;
    let mut regions = regions_from_matches(pack, &matches);
    let mut thresholds = DetectionThresholds {
        match_thresholds: match_thresholds(pack),
        ..Default::default()
    };
    let mut model_versions = BTreeMap::new();
    let mut text_detect_ms = None;
    if let Some(detector) = text_detector {
        let text_start = Instant::now();
        let text_regions = detector.detect(&to_rgb(image))?;
        text_detect_ms = Some(text_start.elapsed().as_millis() as u64);
        regions.extend(text_regions);
        let det_config = detector.config();
        thresholds.text_bin_thresh = Some(det_config.bin_thresh);
        thresholds.text_box_thresh = Some(det_config.box_thresh);
        thresholds.text_unclip_ratio = Some(det_config.unclip_ratio);
        if let Some((model_id, version)) = model_version_entry(detector) {
            model_versions.insert(model_id, version);
        }
    }
    let total_ms = total_start.elapsed().as_millis() as u64;
    let result = DetectionResult::new(
        image.width(),
        image.height(),
        regions,
        Some(pack.version),
        model_versions,
        thresholds,
        DetectionTimings {
            match_ms: Some(match_ms),
            text_detect_ms,
            overlay_ms: None,
            total_ms,
        },
    );
    result.validate()?;
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::region::RegionKind;
    use crate::textdet::{TextBox, TextDetConfig, MODEL_ID};
    use image::{RgbImage, Rgba};

    /// Repo `templates/prod`, loaded once per test (small: 8 PNGs).
    fn prod_pack() -> TemplatePack {
        let dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("templates")
            .join("prod");
        TemplatePack::load(&dir).expect("prod pack loads")
    }

    /// The pack reduced to one template (keeps unit tests fast: the
    /// sweep cost is per template-scale).
    fn single_pack(pack: &TemplatePack, name: &str) -> TemplatePack {
        let mut p = TemplatePack {
            pack: pack.pack.clone(),
            version: pack.version,
            label: pack.label.clone(),
            source: pack.source.clone(),
            templates: pack
                .templates
                .iter()
                .filter(|t| t.name == name)
                .cloned()
                .collect(),
        };
        p.templates.shrink_to_fit();
        p
    }

    /// Alpha-composite `fg` onto `bg` at `(x, y)` (straight alpha;
    /// the detect.rs test helper).
    fn paste(bg: &mut RgbaImage, fg: &RgbaImage, x: u32, y: u32) {
        for (dx, dy, px) in fg.enumerate_pixels() {
            let a = f32::from(px[3]) / 255.0;
            if a == 0.0 {
                continue;
            }
            let out = bg.get_pixel_mut(x + dx, y + dy);
            for c in 0..3 {
                out[c] = ((f32::from(px[c]) * a) + (f32::from(out[c]) * (1.0 - a))).round() as u8;
            }
            out[3] = 255;
        }
    }

    /// Flat mid-gray background (NCC denominator is zero on a flat
    /// image, so a lone template can only match where pasted).
    fn background(w: u32, h: u32) -> RgbaImage {
        RgbaImage::from_pixel(w, h, Rgba([128, 128, 128, 255]))
    }

    /// A badge pasted at (100, 50) on a 320x200 background — the
    /// detect.rs `exact_paste_is_found_at_scale_one` fixture.
    fn badge_image(pack: &TemplatePack) -> RgbaImage {
        let template = &pack.templates[0];
        let mut img = background(320, 200);
        paste(&mut img, &template.image, 100, 50);
        img
    }

    /// A test-only text detector: returns one canned text region
    /// (a 10x10 box at the origin, valid in every test image) or
    /// fails on images of `fail_on_width`. No model, no ort — the
    /// batch's text leg is proven without a model file.
    struct StubDetector {
        fail_on_width: Option<u32>,
        version: Option<i64>,
    }

    impl StubDetector {
        fn ok() -> Self {
            Self {
                fail_on_width: None,
                version: Some(7),
            }
        }

        fn failing_on(width: u32) -> Self {
            Self {
                fail_on_width: Some(width),
                version: Some(7),
            }
        }

        fn versionless() -> Self {
            Self {
                fail_on_width: None,
                version: None,
            }
        }
    }

    impl TextDetector for StubDetector {
        fn detect(&self, image: &RgbImage) -> Result<Vec<Region>, TextDetError> {
            if self.fail_on_width == Some(image.width()) {
                return Err(TextDetError::EmptyImage(image.width(), image.height()));
            }
            Ok(vec![TextBox {
                x: 0,
                y: 0,
                width: 10,
                height: 10,
                score: 0.9,
            }
            .to_region()])
        }

        fn config(&self) -> TextDetConfig {
            TextDetConfig::default()
        }

        fn model_id(&self) -> &'static str {
            MODEL_ID
        }

        fn model_version(&self) -> Option<i64> {
            self.version
        }
    }

    #[test]
    fn default_config_values() {
        let config = BatchConfig::default();
        assert_eq!(config.max_images, DEFAULT_MAX_BATCH_IMAGES);
        assert_eq!(config.max_images, 32);
        assert_eq!(config.max_total_pixels, DEFAULT_MAX_BATCH_PIXELS);
        assert_eq!(config.max_total_pixels, 512_000_000);
        assert_eq!(config.top_k, DEFAULT_TOP_K);
        assert_eq!(config.top_k, 4);
        assert_eq!(config.priors, PositionPriors::default());
        // 0 = auto threads.
        assert_eq!(config.threads, 0);
        assert!(config.resolved_threads() >= 1);
        assert!(config.resolved_threads() <= MAX_BATCH_THREADS);
    }

    #[test]
    fn config_validation_rejects_bad_values() {
        let priors = PositionPriors::default();
        assert!(matches!(
            BatchConfig::new(0, 512_000_000, 4, priors, 0),
            Err(BatchError::InvalidConfig(_))
        ));
        assert!(matches!(
            BatchConfig::new(32, 0, 4, priors, 0),
            Err(BatchError::InvalidConfig(_))
        ));
        assert!(matches!(
            BatchConfig::new(32, 512_000_000, 0, priors, 0),
            Err(BatchError::InvalidConfig(_))
        ));
        assert!(matches!(
            BatchConfig::new(32, 512_000_000, 4, priors, MAX_BATCH_THREADS + 1),
            Err(BatchError::InvalidConfig(_))
        ));
        // Boundary values are valid.
        assert!(BatchConfig::new(1, 1, 1, priors, MAX_BATCH_THREADS).is_ok());
        assert!(BatchConfig::new(32, 512_000_000, 4, priors, 0).is_ok());
    }

    #[test]
    fn empty_batch_is_empty_ok() {
        let pack = prod_pack();
        let results =
            detect_batch(&[], &pack, &BatchConfig::default(), None).expect("empty batch is Ok");
        assert!(results.is_empty());
    }

    #[test]
    fn too_many_images_fails_whole_batch() {
        let full = prod_pack();
        // Single-template pack: this test proves the COUNT cap,
        // not the matcher — the full pack would pay 8x the sweep
        // per image in debug builds for nothing.
        let pack = single_pack(&full, "badge-ai");
        let tiny = background(16, 16);
        let images: Vec<&RgbaImage> = vec![&tiny; DEFAULT_MAX_BATCH_IMAGES + 1];
        match detect_batch(&images, &pack, &BatchConfig::default(), None) {
            Err(BatchError::TooManyImages { count, max }) => {
                assert_eq!(count, DEFAULT_MAX_BATCH_IMAGES + 1);
                assert_eq!(max, DEFAULT_MAX_BATCH_IMAGES);
            }
            other => panic!("expected TooManyImages, got {other:?}"),
        }
        // Exactly at the cap is admitted (33rd image is the breach,
        // not the 32nd).
        let images: Vec<&RgbaImage> = vec![&tiny; DEFAULT_MAX_BATCH_IMAGES];
        let results = detect_batch(&images, &pack, &BatchConfig::default(), None)
            .expect("32 tiny images are admitted");
        assert_eq!(results.len(), DEFAULT_MAX_BATCH_IMAGES);
        assert!(results.iter().all(|r| r.is_ok()));
    }

    #[test]
    fn too_many_pixels_fails_whole_batch() {
        let pack = prod_pack();
        // Cap the batch at 100 px: one 16x16 image (256 px) breaches.
        let config =
            BatchConfig::new(32, 100, 4, PositionPriors::default(), 1).expect("config builds");
        let tiny = background(16, 16);
        match detect_batch(&[&tiny], &pack, &config, None) {
            Err(BatchError::TooManyPixels { total, max }) => {
                assert_eq!(total, 256);
                assert_eq!(max, 100);
            }
            other => panic!("expected TooManyPixels, got {other:?}"),
        }
        // Exactly at the cap is admitted.
        let config =
            BatchConfig::new(32, 256, 4, PositionPriors::default(), 1).expect("config builds");
        let results = detect_batch(&[&tiny], &pack, &config, None).expect("at-cap is admitted");
        assert_eq!(results.len(), 1);
        assert!(results[0].is_ok());
    }

    #[test]
    fn results_are_in_input_order() {
        let full = prod_pack();
        let pack = single_pack(&full, "badge-ai");
        let badge = badge_image(&pack);
        let clean = background(320, 200);
        let big = {
            let mut img = background(512, 288);
            paste(&mut img, &pack.templates[0].image, 300, 150);
            img
        };
        let images = vec![&badge, &clean, &big];
        let results =
            detect_batch(&images, &pack, &BatchConfig::default(), None).expect("batch runs");
        assert_eq!(results.len(), 3);
        // Input order, by dims: 320x200, 320x200, 512x288.
        let dims: Vec<(u32, u32)> = results
            .iter()
            .map(|r| {
                let ok = r.as_ref().expect("all items Ok");
                (ok.image_width, ok.image_height)
            })
            .collect();
        assert_eq!(dims, vec![(320, 200), (320, 200), (512, 288)]);
        // The badge images found their template; the clean one did not.
        let counts: Vec<usize> = results
            .iter()
            .map(|r| r.as_ref().expect("all items Ok").regions.len())
            .collect();
        assert_eq!(counts, vec![1, 0, 1]);
        // The found regions are the pasted boxes.
        let first = results[0].as_ref().expect("first Ok");
        assert_eq!(first.regions[0].kind, RegionKind::Template);
        assert!(first.regions[0].confidence > 0.95);
        assert_eq!(first.pack_version, Some(pack.version));
    }

    #[test]
    fn batch_matches_single_image_results() {
        // One image through the batch == the same image through
        // match_pack_with_priors + the P2-038 conversion: same
        // regions, same order, same confidence.
        let full = prod_pack();
        let pack = single_pack(&full, "badge-ai");
        let img = badge_image(&pack);
        let priors = PositionPriors::default();
        let single = match_pack_with_priors(&img, &pack, 4, &priors).expect("match runs");
        let results =
            detect_batch(&[&img], &pack, &BatchConfig::default(), None).expect("batch runs");
        let batched = results
            .into_iter()
            .next()
            .expect("one result")
            .expect("item Ok");
        assert_eq!(batched.regions.len(), single.len());
        for (region, m) in batched.regions.iter().zip(single.iter()) {
            assert_eq!(region.kind, RegionKind::Template);
            assert_eq!(region.confidence, m.score);
            assert_eq!(
                region.source_model.as_deref(),
                Some(pack.detector_id().as_str())
            );
            let shape = match region.shape {
                RegionShape::Box {
                    x,
                    y,
                    width,
                    height,
                } => (x, y, width, height),
                _ => panic!("template region is a box"),
            };
            assert_eq!(shape, (m.bbox.x, m.bbox.y, m.bbox.width, m.bbox.height));
        }
        // Thresholds + pack version are recorded from the pack.
        assert_eq!(
            batched.thresholds.match_thresholds.len(),
            pack.templates.len()
        );
        for template in &pack.templates {
            assert_eq!(
                batched.thresholds.match_thresholds[&template.name],
                template.params.match_threshold
            );
        }
        assert_eq!(batched.pack_version, Some(pack.version));
        // No text detector ran: text thresholds + timings are None,
        // the model map is empty.
        assert_eq!(batched.thresholds.text_bin_thresh, None);
        assert_eq!(batched.timings.text_detect_ms, None);
        assert!(batched.model_versions.is_empty());
        assert!(batched.timings.match_ms.is_some());
    }

    #[test]
    fn batch_is_deterministic_across_thread_counts() {
        // The thread count changes timing, never output: threads=1
        // (sequential) and auto (parallel) return identical results.
        let full = prod_pack();
        let pack = single_pack(&full, "badge-ai");
        let badge = badge_image(&pack);
        let clean = background(320, 200);
        let images = vec![&badge, &clean, &badge];
        let sequential = detect_batch(
            &images,
            &pack,
            &BatchConfig::new(32, 512_000_000, 4, PositionPriors::default(), 1)
                .expect("config builds"),
            None,
        )
        .expect("sequential batch runs");
        let parallel = detect_batch(&images, &pack, &BatchConfig::default(), None)
            .expect("parallel batch runs");
        // Timings differ (measured); everything else must match.
        let strip = |r: &DetectionResult| {
            let mut r = r.clone();
            r.timings = DetectionTimings::default();
            r
        };
        let seq: Vec<DetectionResult> = sequential
            .into_iter()
            .map(|r| strip(&r.expect("item Ok")))
            .collect();
        let par: Vec<DetectionResult> = parallel
            .into_iter()
            .map(|r| strip(&r.expect("item Ok")))
            .collect();
        assert_eq!(seq, par, "thread count must not change results");
    }

    #[test]
    fn bad_image_is_isolated() {
        let full = prod_pack();
        let pack = single_pack(&full, "badge-ai");
        let good = badge_image(&pack);
        let empty = RgbaImage::new(0, 0);
        let images = vec![&good, &empty, &good];
        let results =
            detect_batch(&images, &pack, &BatchConfig::default(), None).expect("batch runs");
        assert_eq!(results.len(), 3);
        assert!(results[0].is_ok(), "first good image returns");
        assert!(
            matches!(results[1], Err(BatchItemError::EmptyImage(0, 0))),
            "empty image fails as its own item: {:?}",
            results[1]
        );
        assert!(results[2].is_ok(), "second good image returns");
        assert_eq!(results[0].as_ref().expect("Ok").regions.len(), 1);
        assert_eq!(results[2].as_ref().expect("Ok").regions.len(), 1);
    }

    #[test]
    fn oversize_image_is_isolated() {
        let full = prod_pack();
        let pack = single_pack(&full, "badge-ai");
        let good = badge_image(&pack);
        // 8001 wide: over the P2-006 side cap, but only 32 KB
        // allocated (8001x1).
        let wide = RgbaImage::new(8001, 1);
        let images = vec![&good, &wide];
        let results =
            detect_batch(&images, &pack, &BatchConfig::default(), None).expect("batch runs");
        assert!(results[0].is_ok());
        assert!(
            matches!(
                results[1],
                Err(BatchItemError::ImageTooLarge {
                    width: 8001,
                    height: 1,
                    pixels: 8001,
                })
            ),
            "oversize image fails as its own item: {:?}",
            results[1]
        );
    }

    #[test]
    fn stub_detector_regions_thresholds_and_version() {
        let full = prod_pack();
        let pack = single_pack(&full, "badge-ai");
        let img = badge_image(&pack);
        let detector = StubDetector::ok();
        let results = detect_batch(&[&img], &pack, &BatchConfig::default(), Some(&detector))
            .expect("batch runs");
        let result = results
            .into_iter()
            .next()
            .expect("one result")
            .expect("item Ok");
        // Template region + stub text region, template first.
        assert_eq!(result.regions.len(), 2);
        assert_eq!(result.regions[0].kind, RegionKind::Template);
        assert_eq!(result.regions[1].kind, RegionKind::Text);
        assert_eq!(result.regions[1].confidence, 0.9);
        assert_eq!(result.regions[1].source_model.as_deref(), Some(MODEL_ID));
        // Text thresholds come from the detector's config.
        assert_eq!(result.thresholds.text_bin_thresh, Some(0.3));
        assert_eq!(result.thresholds.text_box_thresh, Some(0.5));
        assert_eq!(result.thresholds.text_unclip_ratio, Some(2.0));
        assert!(result.timings.text_detect_ms.is_some());
        // Model version is recorded as a decimal string.
        assert_eq!(
            result.model_versions.get(MODEL_ID).map(String::as_str),
            Some("7")
        );
    }

    #[test]
    fn versionless_detector_contributes_no_entry() {
        // A detector that reports no version (None — and, by the
        // same rule, i64::MAX) contributes NO model_versions entry:
        // absence means "version unknown", never "model did not run"
        // (the text thresholds still show it ran).
        let full = prod_pack();
        let pack = single_pack(&full, "badge-ai");
        let img = badge_image(&pack);
        let detector = StubDetector::versionless();
        let results = detect_batch(&[&img], &pack, &BatchConfig::default(), Some(&detector))
            .expect("batch runs");
        let result = results
            .into_iter()
            .next()
            .expect("one result")
            .expect("item Ok");
        assert!(result.model_versions.is_empty());
        assert_eq!(result.thresholds.text_bin_thresh, Some(0.3));
        assert_eq!(result.regions.len(), 2);
    }

    #[test]
    fn unset_version_contributes_no_entry() {
        // i64::MAX is ONNX "unset" (ADR-0098: the PP-OCRv5 case) —
        // it must not be recorded as the literal version "9223...".
        let full = prod_pack();
        let pack = single_pack(&full, "badge-ai");
        let img = badge_image(&pack);
        let detector = StubDetector {
            fail_on_width: None,
            version: Some(i64::MAX),
        };
        let results = detect_batch(&[&img], &pack, &BatchConfig::default(), Some(&detector))
            .expect("batch runs");
        let result = results
            .into_iter()
            .next()
            .expect("one result")
            .expect("item Ok");
        assert!(result.model_versions.is_empty());
        assert_eq!(result.regions.len(), 2);
    }

    #[test]
    fn text_stage_failure_isolates_its_item() {
        // The stub fails on 512-wide images only: the 320-wide
        // items return (with text regions), the 512-wide item
        // fails closed — the whole batch does NOT fail, and the
        // failed item carries no partial result.
        let full = prod_pack();
        let pack = single_pack(&full, "badge-ai");
        let small = badge_image(&pack);
        let wide = {
            let mut img = background(512, 288);
            paste(&mut img, &pack.templates[0].image, 300, 150);
            img
        };
        let detector = StubDetector::failing_on(512);
        let images = vec![&small, &wide, &small];
        let results = detect_batch(&images, &pack, &BatchConfig::default(), Some(&detector))
            .expect("batch runs");
        assert_eq!(results.len(), 3);
        assert_eq!(results[0].as_ref().expect("Ok").regions.len(), 2);
        assert!(
            matches!(results[1], Err(BatchItemError::TextDetect(_))),
            "512-wide item fails on the text stage: {:?}",
            results[1]
        );
        assert_eq!(results[2].as_ref().expect("Ok").regions.len(), 2);
    }

    #[test]
    fn timings_are_measured_and_consistent() {
        // Stages never exceed the total (the DetectionTimings
        // rule) — enforced by validate() on every built result,
        // asserted here explicitly on a two-stage run.
        let full = prod_pack();
        let pack = single_pack(&full, "badge-ai");
        let img = badge_image(&pack);
        let detector = StubDetector::ok();
        let results = detect_batch(&[&img], &pack, &BatchConfig::default(), Some(&detector))
            .expect("batch runs");
        let result = results
            .into_iter()
            .next()
            .expect("one result")
            .expect("item Ok");
        let timings = result.timings;
        assert!(timings.match_ms.is_some());
        assert!(timings.text_detect_ms.is_some());
        assert_eq!(timings.overlay_ms, None);
        assert!(timings.match_ms.expect("match ran") <= timings.total_ms);
        assert!(timings.text_detect_ms.expect("text ran") <= timings.total_ms);
        result.validate().expect("built result validates");
    }
}
