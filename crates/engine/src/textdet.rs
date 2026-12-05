//! DBNet text detection (P2-035, ADR-0098): the PP-OCRv5 mobile det
//! ONNX model (`pp-ocrv5-mobile-det`) through the P2-033 `OrtRuntime`.
//!
//! Pipeline: [`preprocess`] (scale to `limit_side`, zero-pad to a
//! multiple of 32, ImageNet-normalize, NCHW f32) → one pooled ort
//! session run (input `x`, output `fetch_name_0`, the probability
//! map at full input resolution for this export) → [`postprocess`]
//! (binarize, connected components, per-box mean score, unclip,
//! rescale to original-image coordinates) → [`Region`]s of kind
//! [`Text`](crate::region::RegionKind::Text).
//!
//! v1 returns BOXES, not polygons — the P2-035 spec says "boxes to
//! regions", and a cv2-style polygon unclip is deferred (ADR-0098
//! §3). The box score is the mean probability inside the box
//! rectangle (the box approximation of PaddleOCR's mean-inside-
//! polygon); the unclip grows the box by linear factor
//! `sqrt(unclip_ratio)` around its center (the box approximation of
//! PaddleOCR's area-based unclip, which grows area by
//! `unclip_ratio`).
//!
//! No production caller yet (the pipeline wires the detector in
//! P2-038+; the P2-003–P2-021 parse-only precedent) — the detector
//! is proven by the unit tests here, the integration test in
//! `tests/textdet.rs`, and the P2-035 probe (ADR-0098 §4).

use image::{
    imageops::{self, FilterType},
    RgbImage,
};
use ort::{
    inputs,
    value::{Shape, Tensor},
};
use thiserror::Error;

use crate::ort_runtime::{OrtError, OrtRuntime};
use crate::region::{Region, RegionKind, RegionShape};

/// The model this detector runs (ADR-0098 §1): the PP-OCRv5 mobile
/// det ONNX export, pinned in `models/registry.json`.
pub const MODEL_ID: &str = "pp-ocrv5-mobile-det";

/// The model's single input name (probe-verified, ADR-0098 §4).
pub const INPUT_NAME: &str = "x";

/// The model's single output name (probe-verified, ADR-0098 §4):
/// the probability map, f32, `[1, 1, H, W]` at full input
/// resolution for this export.
pub const OUTPUT_NAME: &str = "fetch_name_0";

/// ImageNet channel means (PaddleOCR det pre-processing).
pub const NORM_MEAN: [f32; 3] = [0.485, 0.456, 0.406];

/// ImageNet channel stds (PaddleOCR det pre-processing).
pub const NORM_STD: [f32; 3] = [0.229, 0.224, 0.225];

/// DBNet backbone stride: input dims must be multiples of this.
pub const STRIDE: u32 = 32;

/// Failures of the text detector.
#[derive(Debug, Error)]
pub enum TextDetError {
    /// `bin_thresh` must be in `[0, 1]`.
    #[error("bin_thresh must be in [0, 1], got {0}")]
    BinThresh(f32),
    /// `box_thresh` must be in `[0, 1]`.
    #[error("box_thresh must be in [0, 1], got {0}")]
    BoxThresh(f32),
    /// `unclip_ratio` must be in `[1, 10]`.
    #[error("unclip_ratio must be in [1, 10], got {0}")]
    UnclipRatio(f32),
    /// `limit_side` must be in `[32, 4096]`.
    #[error("limit_side must be in [32, 4096], got {0}")]
    LimitSide(u32),
    /// The input image has a zero dimension.
    #[error("cannot detect text in an empty image ({0}x{1})")]
    EmptyImage(u32, u32),
    /// The probability map is empty (zero pixels).
    #[error("probability map is empty (0x0)")]
    EmptyProbabilityMap,
    /// The probability map length does not match its declared shape.
    #[error("probability map length {got} does not match shape {width}x{height}")]
    ProbabilityShape {
        /// Declared width.
        width: u32,
        /// Declared height.
        height: u32,
        /// Actual slice length.
        got: usize,
    },
    /// The ort runtime failed (model load, session acquire, run).
    #[error("ort error: {0}")]
    Ort(#[from] OrtError),
}

impl From<ort::Error> for TextDetError {
    /// Tensor build / session run / tensor extract all surface
    /// plain `ort::Error`; fold them into the runtime variant (the
    /// same conversion [`OrtError::SessionBuild`] uses).
    fn from(err: ort::Error) -> Self {
        TextDetError::Ort(OrtError::SessionBuild(err))
    }
}

/// Thresholds + geometry for the detector (PaddleOCR det defaults;
/// ADR-0098 §4). The four `PF_ENGINE_TEXTDET_*` vars map onto this
/// struct in core config.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TextDetConfig {
    /// Binarize threshold for the probability map
    /// (`det_db_thresh`, default 0.3).
    pub bin_thresh: f32,
    /// Minimum mean-probability score for a box to be kept
    /// (`det_db_box_thresh`, default 0.5).
    pub box_thresh: f32,
    /// Unclip ratio (`det_db_unclip_ratio`, default 2.0): the box
    /// grows by linear factor `sqrt(unclip_ratio)` around its
    /// center (the box approximation of PaddleOCR's area-based
    /// unclip).
    pub unclip_ratio: f32,
    /// Max input side in px (`limit_side_len`, default 960):
    /// larger images are scaled down, never up.
    pub limit_side: u32,
}

impl Default for TextDetConfig {
    fn default() -> Self {
        Self {
            bin_thresh: 0.3,
            box_thresh: 0.5,
            unclip_ratio: 2.0,
            limit_side: 960,
        }
    }
}

impl TextDetConfig {
    /// Build from [`Settings`]: the four `PF_ENGINE_TEXTDET_*`
    /// vars (P2-035, ADR-0098). Validates the ranges
    /// `Settings::validate` enforces at boot.
    pub fn from_settings(settings: &detag_core::config::Settings) -> Result<Self, TextDetError> {
        let config = Self {
            bin_thresh: settings.engine_textdet_bin_thresh,
            box_thresh: settings.engine_textdet_box_thresh,
            unclip_ratio: settings.engine_textdet_unclip_ratio,
            limit_side: settings.engine_textdet_limit_side,
        };
        config.validate()?;
        Ok(config)
    }

    /// Fail closed on out-of-range thresholds (same shape as
    /// [`PositionPriors::new`](crate::detect::PositionPriors::new)).
    pub fn validate(&self) -> Result<(), TextDetError> {
        if !(0.0..=1.0).contains(&self.bin_thresh) {
            return Err(TextDetError::BinThresh(self.bin_thresh));
        }
        if !(0.0..=1.0).contains(&self.box_thresh) {
            return Err(TextDetError::BoxThresh(self.box_thresh));
        }
        if !(1.0..=10.0).contains(&self.unclip_ratio) {
            return Err(TextDetError::UnclipRatio(self.unclip_ratio));
        }
        if !(32..=4096).contains(&self.limit_side) {
            return Err(TextDetError::LimitSide(self.limit_side));
        }
        Ok(())
    }
}

/// What [`preprocess`] did, so [`postprocess`] can map boxes back
/// to original-image coordinates.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PreprocessMeta {
    /// Original image width.
    pub orig_width: u32,
    /// Original image height.
    pub orig_height: u32,
    /// Width after the `limit_side` scale (before padding).
    pub scaled_width: u32,
    /// Height after the `limit_side` scale (before padding).
    pub scaled_height: u32,
    /// Padded width fed to the model (multiple of [`STRIDE`]).
    pub padded_width: u32,
    /// Padded height fed to the model (multiple of [`STRIDE`]).
    pub padded_height: u32,
    /// The scale applied (`<= 1`, never an upscale).
    pub scale: f32,
}

/// Round `v` up to a multiple of [`STRIDE`] (already-multiple stays).
fn round_up_stride(v: u32) -> u32 {
    v.div_ceil(STRIDE) * STRIDE
}

/// Pre-process one RGB image for the model: scale so the max side
/// is `<= limit_side` (never upscale), zero-pad H/W up to a
/// multiple of [`STRIDE`] (padding, not rounding down — rounding
/// down would crop content), ImageNet-normalize, NCHW f32.
pub fn preprocess(
    image: &RgbImage,
    config: &TextDetConfig,
) -> Result<(Vec<f32>, PreprocessMeta), TextDetError> {
    config.validate()?;
    let (orig_w, orig_h) = image.dimensions();
    if orig_w == 0 || orig_h == 0 {
        return Err(TextDetError::EmptyImage(orig_w, orig_h));
    }
    let max_side = orig_w.max(orig_h) as f32;
    let scale = (config.limit_side as f32 / max_side).min(1.0);
    let scaled_w = ((orig_w as f32 * scale).round() as u32).max(1);
    let scaled_h = ((orig_h as f32 * scale).round() as u32).max(1);
    let padded_w = round_up_stride(scaled_w);
    let padded_h = round_up_stride(scaled_h);
    let resized = if scaled_w == orig_w && scaled_h == orig_h {
        image.clone()
    } else {
        imageops::resize(image, scaled_w, scaled_h, FilterType::Triangle)
    };
    let mut tensor = vec![0.0f32; 3 * padded_w as usize * padded_h as usize];
    for y in 0..scaled_h {
        for x in 0..scaled_w {
            let px = resized.get_pixel(x, y);
            for c in 0..3 {
                let v = px[c] as f32 / 255.0;
                let norm = (v - NORM_MEAN[c]) / NORM_STD[c];
                let idx = c * padded_w as usize * padded_h as usize
                    + y as usize * padded_w as usize
                    + x as usize;
                tensor[idx] = norm;
            }
        }
    }
    Ok((
        tensor,
        PreprocessMeta {
            orig_width: orig_w,
            orig_height: orig_h,
            scaled_width: scaled_w,
            scaled_height: scaled_h,
            padded_width: padded_w,
            padded_height: padded_h,
            scale,
        },
    ))
}

/// One detected text box, in ORIGINAL-image coordinates.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TextBox {
    /// Left edge (inclusive).
    pub x: u32,
    /// Top edge (inclusive).
    pub y: u32,
    /// Width in pixels, `>= 1`.
    pub width: u32,
    /// Height in pixels, `>= 1`.
    pub height: u32,
    /// Mean probability inside the box, `0.0..=1.0`.
    pub score: f32,
}

impl TextBox {
    /// The pipeline region for this box (ADR-0098 §3).
    pub fn to_region(&self) -> Region {
        Region {
            shape: RegionShape::Box {
                x: self.x,
                y: self.y,
                width: self.width,
                height: self.height,
            },
            kind: RegionKind::Text,
            confidence: self.score,
            source_model: Some(MODEL_ID.to_string()),
        }
    }
}

/// A union-find over probability-map pixels (4-connected
/// components of the binarized map).
struct UnionFind {
    parent: Vec<usize>,
}

impl UnionFind {
    fn new(n: usize) -> Self {
        Self {
            parent: (0..n).collect(),
        }
    }

    fn find(&mut self, mut x: usize) -> usize {
        while self.parent[x] != x {
            self.parent[x] = self.parent[self.parent[x]];
            x = self.parent[x];
        }
        x
    }

    fn union(&mut self, a: usize, b: usize) {
        let ra = self.find(a);
        let rb = self.find(b);
        if ra != rb {
            self.parent[rb] = ra;
        }
    }
}

/// Post-process one probability map into boxes in ORIGINAL-image
/// coordinates: binarize at `bin_thresh`, connected components,
/// per-box mean score, drop below `box_thresh`, unclip by
/// `sqrt(unclip_ratio)` around the box center, clamp to the image,
/// rescale by `1 / scale`.
pub fn postprocess(
    prob: &[f32],
    prob_width: u32,
    prob_height: u32,
    meta: &PreprocessMeta,
    config: &TextDetConfig,
) -> Result<Vec<TextBox>, TextDetError> {
    config.validate()?;
    if prob_width == 0 || prob_height == 0 {
        return Err(TextDetError::EmptyProbabilityMap);
    }
    let expected = prob_width as usize * prob_height as usize;
    if prob.len() != expected {
        return Err(TextDetError::ProbabilityShape {
            width: prob_width,
            height: prob_height,
            got: prob.len(),
        });
    }
    let w = prob_width as usize;
    let h = prob_height as usize;
    let foreground: Vec<bool> = prob.iter().map(|&p| p >= config.bin_thresh).collect();
    let mut uf = UnionFind::new(expected);
    for y in 0..h {
        for x in 0..w {
            let i = y * w + x;
            if !foreground[i] {
                continue;
            }
            if x + 1 < w && foreground[i + 1] {
                uf.union(i, i + 1);
            }
            if y + 1 < h && foreground[i + w] {
                uf.union(i, i + w);
            }
        }
    }
    // Per-component bbox (in probability-map pixels) + prob sum.
    // (root, min_x, min_y, max_x, max_y, sum, count)
    let mut comps: Vec<(usize, u32, u32, u32, u32, f32, u32)> = Vec::new();
    for y in 0..h {
        for x in 0..w {
            let i = y * w + x;
            if !foreground[i] {
                continue;
            }
            let root = uf.find(i);
            let (xu, yu) = (x as u32, y as u32);
            match comps.iter_mut().find(|c| c.0 == root) {
                Some(c) => {
                    c.1 = c.1.min(xu);
                    c.2 = c.2.min(yu);
                    c.3 = c.3.max(xu);
                    c.4 = c.4.max(yu);
                    c.5 += prob[i];
                    c.6 += 1;
                }
                None => comps.push((root, xu, yu, xu, yu, prob[i], 1)),
            }
        }
    }
    let expand = config.unclip_ratio.sqrt();
    let mut boxes = Vec::new();
    for (_, min_x, min_y, max_x, max_y, _, _) in comps {
        // Score = mean probability inside the box rectangle (the
        // box approximation of PaddleOCR's mean-inside-polygon).
        let bw = (max_x - min_x + 1) as usize;
        let bh = (max_y - min_y + 1) as usize;
        let mut sum = 0.0f32;
        for yy in min_y as usize..=max_y as usize {
            for xx in min_x as usize..=max_x as usize {
                sum += prob[yy * w + xx];
            }
        }
        let score = sum / (bw * bh) as f32;
        if score < config.box_thresh {
            continue;
        }
        // Unclip: grow around the box center, clamp to the padded
        // image, then rescale to original-image coordinates.
        let cx = (min_x + max_x) as f32 / 2.0;
        let cy = (min_y + max_y) as f32 / 2.0;
        let half_w = (max_x - min_x + 1) as f32 / 2.0 * expand;
        let half_h = (max_y - min_y + 1) as f32 / 2.0 * expand;
        let x0 = (cx - half_w).max(0.0);
        let y0 = (cy - half_h).max(0.0);
        let x1 = (cx + half_w).min(meta.padded_width as f32);
        let y1 = (cy + half_h).min(meta.padded_height as f32);
        // Back to original-image coordinates (the padded map was
        // scaled by `meta.scale` from the original).
        let inv = 1.0 / meta.scale;
        let ox0 = (x0 * inv).floor().max(0.0) as u32;
        let oy0 = (y0 * inv).floor().max(0.0) as u32;
        let ox1 = (x1 * inv).ceil() as u32;
        let oy1 = (y1 * inv).ceil() as u32;
        let ox1 = ox1.min(meta.orig_width);
        let oy1 = oy1.min(meta.orig_height);
        if ox1 <= ox0 || oy1 <= oy0 {
            continue;
        }
        boxes.push(TextBox {
            x: ox0,
            y: oy0,
            width: ox1 - ox0,
            height: oy1 - oy0,
            score,
        });
    }
    // Deterministic order: top-to-bottom, then left-to-right.
    boxes.sort_by_key(|b| (b.y, b.x));
    Ok(boxes)
}

/// The DBNet detector: one [`OrtRuntime`] pool + [`TextDetConfig`].
pub struct DbNetDetector {
    runtime: OrtRuntime,
    config: TextDetConfig,
}

impl DbNetDetector {
    /// Build from an already-initialized runtime (P2-033 shape).
    pub fn new(runtime: OrtRuntime, config: TextDetConfig) -> Result<Self, TextDetError> {
        config.validate()?;
        Ok(Self { runtime, config })
    }

    /// The config this detector runs with.
    pub fn config(&self) -> TextDetConfig {
        self.config
    }

    /// Detect text boxes in one RGB image, as pipeline regions.
    pub fn detect(&self, image: &RgbImage) -> Result<Vec<Region>, TextDetError> {
        Ok(self
            .detect_boxes(image)?
            .iter()
            .map(TextBox::to_region)
            .collect())
    }

    /// Detect text boxes in one RGB image, in original-image
    /// coordinates (the region conversion is [`TextBox::to_region`]).
    pub fn detect_boxes(&self, image: &RgbImage) -> Result<Vec<TextBox>, TextDetError> {
        let (tensor, meta) = preprocess(image, &self.config)?;
        let input = Tensor::<f32>::from_array((
            Shape::new([1, 3, meta.padded_height as i64, meta.padded_width as i64]),
            tensor,
        ))?;
        let mut guard = self.runtime.acquire();
        let mut outputs = guard.run(inputs![input])?;
        let value = outputs
            .remove(OUTPUT_NAME)
            .ok_or(TextDetError::EmptyProbabilityMap)?;
        let (shape, prob) = value.try_extract_tensor::<f32>()?;
        if shape.len() != 4 {
            return Err(TextDetError::EmptyProbabilityMap);
        }
        postprocess(
            prob,
            meta.padded_width,
            meta.padded_height,
            &meta,
            &self.config,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::RgbImage;

    fn cfg() -> TextDetConfig {
        TextDetConfig::default()
    }

    fn meta_for(w: u32, h: u32) -> PreprocessMeta {
        PreprocessMeta {
            orig_width: w,
            orig_height: h,
            scaled_width: w,
            scaled_height: h,
            padded_width: round_up_stride(w),
            padded_height: round_up_stride(h),
            scale: 1.0,
        }
    }

    /// A probability map with one hot blob: rows y0..=y1, cols
    /// x0..=x1 at `v`, everything else 0.
    fn blob_map(w: u32, h: u32, x0: u32, y0: u32, x1: u32, y1: u32, v: f32) -> Vec<f32> {
        let mut map = vec![0.0f32; w as usize * h as usize];
        for y in y0..=y1 {
            for x in x0..=x1 {
                map[y as usize * w as usize + x as usize] = v;
            }
        }
        map
    }

    #[test]
    fn config_defaults_are_paddleocr_defaults() {
        let c = TextDetConfig::default();
        assert_eq!(c.bin_thresh, 0.3);
        assert_eq!(c.box_thresh, 0.5);
        assert_eq!(c.unclip_ratio, 2.0);
        assert_eq!(c.limit_side, 960);
        assert!(c.validate().is_ok());
    }

    #[test]
    fn config_validation_fails_closed() {
        let mut c = cfg();
        c.bin_thresh = 1.5;
        assert!(matches!(c.validate(), Err(TextDetError::BinThresh(_))));
        let mut c = cfg();
        c.box_thresh = -0.1;
        assert!(matches!(c.validate(), Err(TextDetError::BoxThresh(_))));
        let mut c = cfg();
        c.unclip_ratio = 0.5;
        assert!(matches!(c.validate(), Err(TextDetError::UnclipRatio(_))));
        let mut c = cfg();
        c.limit_side = 16;
        assert!(matches!(c.validate(), Err(TextDetError::LimitSide(_))));
    }

    #[test]
    fn preprocess_pads_to_stride_multiple() {
        // 100x70: no scale (max side < 960), padded to 128x96.
        let img = RgbImage::new(100, 70);
        let (tensor, meta) = preprocess(&img, &cfg()).expect("preprocess");
        assert_eq!(meta.scaled_width, 100);
        assert_eq!(meta.scaled_height, 70);
        assert_eq!(meta.padded_width, 128);
        assert_eq!(meta.padded_height, 96);
        assert_eq!(meta.scale, 1.0);
        assert_eq!(tensor.len(), 3 * 128 * 96);
    }

    #[test]
    fn preprocess_scales_large_images_down_never_up() {
        // 1920x1080 -> scale 0.5 -> 960x540 -> padded 960x544.
        let img = RgbImage::new(1920, 1080);
        let (tensor, meta) = preprocess(&img, &cfg()).expect("preprocess");
        assert_eq!(meta.scale, 0.5);
        assert_eq!(meta.scaled_width, 960);
        assert_eq!(meta.scaled_height, 540);
        assert_eq!(meta.padded_width, 960);
        assert_eq!(meta.padded_height, 544);
        assert_eq!(tensor.len(), 3 * 960 * 544);
        // A small image is never upscaled.
        let img = RgbImage::new(64, 32);
        let (_, meta) = preprocess(&img, &cfg()).expect("preprocess");
        assert_eq!(meta.scale, 1.0);
        assert_eq!(meta.scaled_width, 64);
    }

    #[test]
    fn preprocess_normalizes_black_to_negative_mean_over_std() {
        // A black pixel normalizes to -mean/std per channel.
        let img = RgbImage::new(32, 32);
        let (tensor, _) = preprocess(&img, &cfg()).expect("preprocess");
        let expected = (0.0 - NORM_MEAN[0]) / NORM_STD[0];
        assert!((tensor[0] - expected).abs() < 1e-6);
    }

    #[test]
    fn postprocess_one_blob_becomes_one_box() {
        let meta = meta_for(32, 32);
        let map = blob_map(32, 32, 4, 6, 11, 13, 0.9);
        let boxes = postprocess(&map, 32, 32, &meta, &cfg()).expect("postprocess");
        assert_eq!(boxes.len(), 1);
        let b = boxes[0];
        // Blob 8x8 at (4,6); unclip sqrt(2) ≈ 1.414 grows half-extent
        // 4 -> 5.66, so the box spans roughly x 2..14, y 4..16.
        assert!((b.score - 0.9).abs() < 1e-5, "{b:?}");
        assert!(b.x <= 4 && b.x + b.width >= 12, "{b:?}");
        assert!(b.y <= 6 && b.y + b.height >= 14, "{b:?}");
        assert!(b.width >= 8 && b.height >= 8, "{b:?}");
    }

    #[test]
    fn postprocess_two_blobs_become_two_boxes_sorted() {
        let meta = meta_for(64, 64);
        let mut map = blob_map(64, 64, 40, 40, 47, 47, 0.9);
        for y in 4..=11 {
            for x in 4..=11 {
                map[y as usize * 64 + x as usize] = 0.9;
            }
        }
        let boxes = postprocess(&map, 64, 64, &meta, &cfg()).expect("postprocess");
        assert_eq!(boxes.len(), 2);
        // Sorted top-to-bottom: the (4,4) blob first.
        assert!(boxes[0].y < boxes[1].y, "{boxes:?}");
        assert!((boxes[0].score - 0.9).abs() < 1e-5, "{boxes:?}");
        assert!((boxes[1].score - 0.9).abs() < 1e-5, "{boxes:?}");
    }

    #[test]
    fn postprocess_low_score_blob_is_dropped() {
        let meta = meta_for(32, 32);
        // Blob at 0.4: above bin_thresh 0.3 (so it IS a component)
        // but its mean score 0.4 is below box_thresh 0.5.
        let map = blob_map(32, 32, 4, 4, 11, 11, 0.4);
        let boxes = postprocess(&map, 32, 32, &meta, &cfg()).expect("postprocess");
        assert!(boxes.is_empty(), "{boxes:?}");
    }

    #[test]
    fn postprocess_below_bin_thresh_is_background() {
        let meta = meta_for(32, 32);
        // 0.2 never binarizes at bin_thresh 0.3: no components at all.
        let map = blob_map(32, 32, 4, 4, 11, 11, 0.2);
        let boxes = postprocess(&map, 32, 32, &meta, &cfg()).expect("postprocess");
        assert!(boxes.is_empty(), "{boxes:?}");
    }

    #[test]
    fn postprocess_empty_map_yields_no_boxes() {
        let meta = meta_for(32, 32);
        let map = vec![0.0f32; 32 * 32];
        let boxes = postprocess(&map, 32, 32, &meta, &cfg()).expect("postprocess");
        assert!(boxes.is_empty());
    }

    #[test]
    fn postprocess_rejects_shape_mismatch() {
        let meta = meta_for(32, 32);
        let map = vec![0.0f32; 10];
        assert!(matches!(
            postprocess(&map, 32, 32, &meta, &cfg()),
            Err(TextDetError::ProbabilityShape { .. })
        ));
    }

    #[test]
    fn postprocess_unclip_clamps_to_image() {
        let meta = meta_for(32, 32);
        // Blob touching the corner: unclip must not escape the image.
        let map = blob_map(32, 32, 0, 0, 7, 7, 0.9);
        let boxes = postprocess(&map, 32, 32, &meta, &cfg()).expect("postprocess");
        assert_eq!(boxes.len(), 1);
        let b = boxes[0];
        assert_eq!(b.x, 0);
        assert_eq!(b.y, 0);
        assert!(b.x + b.width <= 32 && b.y + b.height <= 32, "{b:?}");
    }

    #[test]
    fn textbox_to_region_is_text_kind() {
        let b = TextBox {
            x: 2,
            y: 3,
            width: 10,
            height: 5,
            score: 0.87,
        };
        let r = b.to_region();
        assert_eq!(r.kind, RegionKind::Text);
        assert_eq!(r.confidence, 0.87);
        assert_eq!(r.source_model.as_deref(), Some(MODEL_ID));
        assert_eq!(
            r.shape,
            RegionShape::Box {
                x: 2,
                y: 3,
                width: 10,
                height: 5
            }
        );
    }
}
