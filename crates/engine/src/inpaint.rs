//! LaMa ONNX inpainting runner (P2-045, ADR-0107, FR-D-02): the
//! big-lama model (`big-lama`) through the P2-033 `OrtRuntime`.
//!
//! Pipeline: [`preprocess`] (scale the max side to
//! [`MODEL_SIZE`] 512, black-pad the other side to 512x512, RGB
//! /255 + mask binarized to 0/1, NCHW f32) → one pooled ort session
//! run (inputs `image` / `mask`, output `output`, RGB 0–255) →
//! [`postprocess`] (clip + round to u8, crop the pad, resize back
//! to the original size, composite — model pixels inside the mask,
//! original pixels outside, so the composite is bit-exact outside
//! the mask by construction).
//!
//! The model input is FIXED 512x512 (probe-verified, ADR-0107 §2):
//! any other size goes through the resize/pad path, and P2-046's
//! tile engine owns the native-resolution path for large images.
//! The fp16 artifact is a DIFFERENT file (`lama_fp16.onnx`) — the
//! flag selects the fp16 registry entry once a follow-up pins it;
//! it never converts fp32 at runtime, and with no fp16 entry pinned
//! the factory fails closed with `ModelNotRegistered` (the P2-036
//! EAST precedent).
//!
//! No production caller yet (the pipeline wires the inpainter in
//! Phase 3; the parse-only precedent) — the runner is proven by
//! the unit tests here, the integration test in
//! `tests/inpaint.rs`, and the P2-045 probe (ADR-0107 §3).

use std::path::Path;

use image::{
    imageops::{self, FilterType},
    GrayImage, RgbImage,
};
use ort::{
    inputs,
    value::{Shape, Tensor},
};
use thiserror::Error;

use crate::ort_runtime::{OrtConfig, OrtError, OrtRuntime};
use crate::registry::{RegistryError, RegistryManifest};

/// The model this runner runs (ADR-0107 §1): the big-lama ONNX
/// export, pinned in `models/registry.json`.
pub const MODEL_ID: &str = "big-lama";

/// The fp16 model id (ADR-0107 §5): selected by
/// [`InpaintConfig::fp16`] — NOT registered yet, so the factory
/// fails closed with `ModelNotRegistered` until a follow-up pins
/// the fp16 artifact.
pub const FP16_MODEL_ID: &str = "big-lama-fp16";

/// The model's image input name (probe-verified, ADR-0107 §2).
pub const INPUT_IMAGE: &str = "image";

/// The model's mask input name (probe-verified, ADR-0107 §2).
pub const INPUT_MASK: &str = "mask";

/// The model's single output name (probe-verified, ADR-0107 §2):
/// the inpainted image, f32, `[1, 3, 512, 512]`, RGB 0–255.
pub const OUTPUT_NAME: &str = "output";

/// The model's fixed input edge in px (probe-verified, ADR-0107
/// §2): every image is scaled + padded to exactly this square.
pub const MODEL_SIZE: u32 = 512;

/// Failures of the inpainter.
#[derive(Debug, Error)]
pub enum InpaintError {
    /// The requested model has no pinned entry in the registry.
    #[error("inpaint model {0:?} is not registered (no registry entry)")]
    ModelNotRegistered(&'static str),
    /// The model registry failed to load.
    #[error("registry error: {0}")]
    Registry(#[from] RegistryError),
    /// The input image has a zero dimension.
    #[error("cannot inpaint an empty image ({0}x{1})")]
    EmptyImage(u32, u32),
    /// The mask dimensions differ from the image dimensions.
    #[error("mask {0}x{1} does not match image {2}x{3}")]
    ShapeMismatch(u32, u32, u32, u32),
    /// An expected model output is absent.
    #[error("inpaint model output {name:?} is absent")]
    MissingOutput {
        /// The missing output tensor name.
        name: &'static str,
    },
    /// The model output slice does not hold 3*512*512 floats.
    #[error("inpaint model output has {got} elements (want {want})")]
    OutputLength {
        /// Elements in the slice.
        got: usize,
        /// Elements expected (3 * 512 * 512).
        want: usize,
    },
    /// The model output tensor does not have the expected shape.
    #[error("inpaint model output has wrong shape {0:?} (want [1, 3, 512, 512])")]
    OutputShape(Vec<i64>),
    /// The ort runtime failed (model load, session acquire, run).
    #[error("ort error: {0}")]
    Ort(#[from] OrtError),
}

impl From<ort::Error> for InpaintError {
    /// Tensor build / session run / tensor extract all surface
    /// plain `ort::Error`; fold them into the runtime variant (the
    /// same conversion [`OrtError::SessionBuild`] uses).
    fn from(err: ort::Error) -> Self {
        InpaintError::Ort(OrtError::SessionBuild(err))
    }
}

/// Configuration for the inpainter (P2-045, ADR-0107 §5).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct InpaintConfig {
    /// Run the fp16 model instead of fp32 (`PF_ENGINE_INPAINT_FP16`).
    /// The fp16 artifact is a different file — this flag selects the
    /// `big-lama-fp16` registry entry, it never converts fp32 at
    /// runtime. Default false (fp32); with no fp16 entry pinned the
    /// factory fails closed.
    pub fp16: bool,
    /// Determinism seed (FR-D-06): RESERVED, not consumed by any
    /// production step today (P2-051, ADR-0113 §4). No production
    /// inpaint step is stochastic — the LaMa forward pass uses no
    /// RNG and the P2-047 Telea fallback is deterministic by
    /// construction with no RNG — so the seed changes nothing in
    /// the output; it is recorded for a future stochastic backend,
    /// which must wire it explicitly and re-prove FR-D-06. The
    /// P2-051 determinism test pins this: seed 42 hashes
    /// identical to seed 0. Default 0.
    pub seed: u64,
}

impl InpaintConfig {
    /// Build from [`Settings`]: the `PF_ENGINE_INPAINT_FP16` var
    /// (P2-045, ADR-0107 §5). The seed has no env var — it is
    /// fixed at 0 unless a caller sets it explicitly.
    pub fn from_settings(settings: &detag_core::config::Settings) -> Self {
        Self {
            fp16: settings.engine_inpaint_fp16,
            seed: 0,
        }
    }

    /// Fail closed on out-of-range knobs. Nothing to check today:
    /// `fp16` is a bool and `seed` accepts any `u64` — this is the
    /// hook future knobs validate through (the `TextDetConfig`
    /// shape), kept so a range never lands unvalidated.
    pub fn validate(&self) -> Result<(), InpaintError> {
        Ok(())
    }

    /// The registry id of the model this config runs.
    pub fn model_id(&self) -> &'static str {
        if self.fp16 {
            FP16_MODEL_ID
        } else {
            MODEL_ID
        }
    }
}

/// What [`preprocess`] did, so [`postprocess`] can map the model
/// output back to original-image coordinates.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PreprocessMeta {
    /// Original image width.
    pub orig_width: u32,
    /// Original image height.
    pub orig_height: u32,
    /// Width after the scale to [`MODEL_SIZE`] (before padding).
    pub scaled_width: u32,
    /// Height after the scale to [`MODEL_SIZE`] (before padding).
    pub scaled_height: u32,
    /// Left pad in px (the scaled image sits at `pad_left`).
    pub pad_left: u32,
    /// Top pad in px.
    pub pad_top: u32,
    /// The scale applied (max side → 512; `< 1` downscales,
    /// `> 1` upscales a small image).
    pub scale: f32,
}

/// The model-ready tensors: image NCHW f32 RGB /255 + mask NCHW
/// f32 0/1, both `[1, C, 512, 512]`, plus the [`PreprocessMeta`]
/// to map the output back.
#[derive(Debug, Clone, PartialEq)]
pub struct PreparedInput {
    /// Image tensor, NCHW f32, RGB /255, `[1, 3, 512, 512]`.
    pub image: Vec<f32>,
    /// Mask tensor, NCHW f32, 0/1 (1 = remove), `[1, 1, 512, 512]`.
    pub mask: Vec<f32>,
    /// How the input was transformed.
    pub meta: PreprocessMeta,
}

/// Pre-process one RGB image + mask for the model: scale so the
/// max side is exactly [`MODEL_SIZE`] (up or down), black-pad the
/// other side to 512x512, RGB /255, mask binarized at `>= 0.5`
/// (after the same scale + pad, Triangle filter) to 0/1, NCHW f32.
///
/// The mask is binarized at 0.5, not 0: a Triangle-resized edge
/// pixel carries a fractional value, and 0.5 is the midpoint —
/// the model-input mask then matches the composite mask to
/// sub-pixel accuracy (the composite itself uses the ORIGINAL
/// mask, so the model mask erring either way only shifts the
/// inpainted hole by a fraction of a pixel; the edge-aware
/// composite in P2-049 owns the seam behaviour).
pub fn preprocess(
    image: &RgbImage,
    mask: &GrayImage,
    config: &InpaintConfig,
) -> Result<PreparedInput, InpaintError> {
    config.validate()?;
    let (orig_w, orig_h) = image.dimensions();
    if orig_w == 0 || orig_h == 0 {
        return Err(InpaintError::EmptyImage(orig_w, orig_h));
    }
    let (mask_w, mask_h) = mask.dimensions();
    if (mask_w, mask_h) != (orig_w, orig_h) {
        return Err(InpaintError::ShapeMismatch(mask_w, mask_h, orig_w, orig_h));
    }
    let max_side = orig_w.max(orig_h) as f32;
    let scale = MODEL_SIZE as f32 / max_side;
    let scaled_w = ((orig_w as f32 * scale).round() as u32).max(1);
    let scaled_h = ((orig_h as f32 * scale).round() as u32).max(1);
    let pad_left = (MODEL_SIZE - scaled_w) / 2;
    let pad_top = (MODEL_SIZE - scaled_h) / 2;
    let meta = PreprocessMeta {
        orig_width: orig_w,
        orig_height: orig_h,
        scaled_width: scaled_w,
        scaled_height: scaled_h,
        pad_left,
        pad_top,
        scale,
    };
    let resized_image = if scaled_w == orig_w && scaled_h == orig_h {
        image.clone()
    } else {
        imageops::resize(image, scaled_w, scaled_h, FilterType::Triangle)
    };
    let resized_mask = if scaled_w == orig_w && scaled_h == orig_h {
        mask.clone()
    } else {
        imageops::resize(mask, scaled_w, scaled_h, FilterType::Triangle)
    };
    let mut image_tensor = vec![0.0f32; 3 * MODEL_SIZE as usize * MODEL_SIZE as usize];
    let mut mask_tensor = vec![0.0f32; MODEL_SIZE as usize * MODEL_SIZE as usize];
    for y in 0..scaled_h {
        for x in 0..scaled_w {
            let px = resized_image.get_pixel(x, y);
            let mx = resized_mask.get_pixel(x, y)[0];
            let ty = (pad_top + y) as usize;
            let tx = (pad_left + x) as usize;
            for c in 0..3 {
                image_tensor[c * MODEL_SIZE as usize * MODEL_SIZE as usize
                    + ty * MODEL_SIZE as usize
                    + tx] = px[c] as f32 / 255.0;
            }
            mask_tensor[ty * MODEL_SIZE as usize + tx] = if mx >= 128 { 1.0 } else { 0.0 };
        }
    }
    Ok(PreparedInput {
        image: image_tensor,
        mask: mask_tensor,
        meta,
    })
}

/// Post-process one model output into the final image: clip to
/// [0, 255] + round to u8 (the probe's `rint` convention), crop
/// the pad, resize back to the original size, then composite —
///
/// model pixels inside the mask (original mask, `>= 128` =
/// remove), original pixels outside. The composite copies the
/// original bytes outside the mask, so the output is bit-exact
/// there by construction, whatever the model returned.
pub fn postprocess(
    output: &[f32],
    meta: &PreprocessMeta,
    original: &RgbImage,
    mask: &GrayImage,
) -> Result<RgbImage, InpaintError> {
    let expected = 3 * MODEL_SIZE as usize * MODEL_SIZE as usize;
    if output.len() != expected {
        return Err(InpaintError::OutputLength {
            got: output.len(),
            want: expected,
        });
    }
    let (orig_w, orig_h) = (meta.orig_width, meta.orig_height);
    if original.dimensions() != (orig_w, orig_h) || mask.dimensions() != (orig_w, orig_h) {
        return Err(InpaintError::ShapeMismatch(
            mask.width(),
            mask.height(),
            orig_w,
            orig_h,
        ));
    }
    // Model output -> 512x512 u8 (clip + round, the probe's rint).
    let mut full = RgbImage::new(MODEL_SIZE, MODEL_SIZE);
    for y in 0..MODEL_SIZE {
        for x in 0..MODEL_SIZE {
            let mut px = [0u8; 3];
            for c in 0..3 {
                let v = output[c * MODEL_SIZE as usize * MODEL_SIZE as usize
                    + y as usize * MODEL_SIZE as usize
                    + x as usize];
                px[c] = v.clamp(0.0, 255.0).round() as u8;
            }
            full.put_pixel(x, y, image::Rgb(px));
        }
    }
    // Crop the pad, resize back to the original size.
    let cropped = imageops::crop_imm(
        &full,
        meta.pad_left,
        meta.pad_top,
        meta.scaled_width,
        meta.scaled_height,
    )
    .to_image();
    let back = if meta.scaled_width == orig_w && meta.scaled_height == orig_h {
        cropped
    } else {
        imageops::resize(&cropped, orig_w, orig_h, FilterType::Triangle)
    };
    // Composite: model inside the (original) mask, original outside.
    let mut out = RgbImage::new(orig_w, orig_h);
    for y in 0..orig_h {
        for x in 0..orig_w {
            let px = if mask.get_pixel(x, y)[0] >= 128 {
                *back.get_pixel(x, y)
            } else {
                *original.get_pixel(x, y)
            };
            out.put_pixel(x, y, px);
        }
    }
    Ok(out)
}

/// The LaMa inpainter: one [`OrtRuntime`] pool +
/// [`InpaintConfig`].
pub struct LamaInpainter {
    runtime: OrtRuntime,
    config: InpaintConfig,
}

impl LamaInpainter {
    /// Build from an already-initialized runtime (P2-033 shape).
    pub fn new(runtime: OrtRuntime, config: InpaintConfig) -> Result<Self, InpaintError> {
        config.validate()?;
        Ok(Self { runtime, config })
    }

    /// The config this inpainter runs with.
    pub fn config(&self) -> InpaintConfig {
        self.config
    }

    /// The registry model id this inpainter runs (e.g.
    /// [`MODEL_ID`]).
    pub fn model_id(&self) -> &'static str {
        self.config.model_id()
    }

    /// The model version from the ONNX metadata at init, RAW
    /// (big-lama reports `i64::MAX`, ONNX's "unset", like
    /// PP-OCRv5 — the consumer maps that to no `model_versions`
    /// entry, the `batch.rs::model_version_entry` rule).
    pub fn model_version(&self) -> Option<i64> {
        self.runtime.model_version()
    }

    /// Inpaint the masked region of one RGB image: `mask >= 128`
    /// means remove. Returns the composited image at the original
    /// size — model pixels inside the mask, original pixels
    /// outside (bit-exact outside by construction).
    pub fn inpaint(&self, image: &RgbImage, mask: &GrayImage) -> Result<RgbImage, InpaintError> {
        let prepared = preprocess(image, mask, &self.config)?;
        let meta = prepared.meta;
        let image_input = Tensor::<f32>::from_array((
            Shape::new([1, 3, MODEL_SIZE as i64, MODEL_SIZE as i64]),
            prepared.image,
        ))?;
        let mask_input = Tensor::<f32>::from_array((
            Shape::new([1, 1, MODEL_SIZE as i64, MODEL_SIZE as i64]),
            prepared.mask,
        ))?;
        let mut guard = self.runtime.acquire();
        let mut outputs = guard.run(inputs![
            INPUT_IMAGE => image_input,
            INPUT_MASK => mask_input,
        ])?;
        let value = outputs
            .remove(OUTPUT_NAME)
            .ok_or(InpaintError::MissingOutput { name: OUTPUT_NAME })?;
        let (shape, output) = value.try_extract_tensor::<f32>()?;
        if shape.len() != 4
            || shape[0] != 1
            || shape[1] != 3
            || shape[2] != MODEL_SIZE as i64
            || shape[3] != MODEL_SIZE as i64
        {
            return Err(InpaintError::OutputShape(shape.to_vec()));
        }
        postprocess(output, &meta, image, mask)
    }
}

/// Build the configured inpainter (P2-045, ADR-0107 §5): the
/// registry is the source of the model file, so a config whose
/// model has no pinned entry (fp16 today) fails closed with
/// [`InpaintError::ModelNotRegistered`] instead of inventing a
/// model. Takes the already-parsed configs so the factory stays
/// unit-testable without a full [`Settings`].
pub fn build_inpainter(
    models_dir: &Path,
    ort_config: &OrtConfig,
    inpaint_config: &InpaintConfig,
) -> Result<LamaInpainter, InpaintError> {
    let manifest = RegistryManifest::load(models_dir)?;
    let entry = manifest
        .entry(inpaint_config.model_id())
        .ok_or(InpaintError::ModelNotRegistered(inpaint_config.model_id()))?;
    let runtime = OrtRuntime::new(*ort_config, models_dir.join(&entry.file))?;
    LamaInpainter::new(runtime, *inpaint_config)
}

#[cfg(test)]
mod tests {
    use super::*;
    use detag_core::config::Settings;
    use image::{GrayImage, Luma, Rgb, RgbImage};

    fn cfg() -> InpaintConfig {
        InpaintConfig::default()
    }

    fn image_512() -> RgbImage {
        RgbImage::from_pixel(512, 512, Rgb([200, 200, 200]))
    }

    fn mask_512() -> GrayImage {
        let mut mask = GrayImage::new(512, 512);
        for y in 246..266 {
            for x in 236..276 {
                mask.put_pixel(x, y, Luma([255]));
            }
        }
        mask
    }

    #[test]
    fn config_defaults_are_fp32_seed_zero() {
        let c = InpaintConfig::default();
        assert!(!c.fp16);
        assert_eq!(c.seed, 0);
        assert_eq!(c.model_id(), MODEL_ID);
        assert!(c.validate().is_ok());
        let fp16 = InpaintConfig { fp16: true, ..c };
        assert_eq!(fp16.model_id(), FP16_MODEL_ID);
    }

    #[test]
    fn config_from_settings_reads_the_fp16_flag() {
        let settings = Settings {
            engine_inpaint_fp16: true,
            ..Settings::default()
        };
        let c = InpaintConfig::from_settings(&settings);
        assert!(c.fp16);
        assert_eq!(c.model_id(), FP16_MODEL_ID);
        assert_eq!(c.seed, 0);
        let settings = Settings::default();
        assert!(!InpaintConfig::from_settings(&settings).fp16);
    }

    #[test]
    fn preprocess_512_is_identity_geometry() {
        let image = image_512();
        let mask = mask_512();
        let prepared = preprocess(&image, &mask, &cfg()).expect("preprocess");
        let meta = prepared.meta;
        assert_eq!(meta.orig_width, 512);
        assert_eq!(meta.orig_height, 512);
        assert_eq!(meta.scaled_width, 512);
        assert_eq!(meta.scaled_height, 512);
        assert_eq!((meta.pad_left, meta.pad_top), (0, 0));
        assert_eq!(meta.scale, 1.0);
        assert_eq!(prepared.image.len(), 3 * 512 * 512);
        assert_eq!(prepared.mask.len(), 512 * 512);
        // Grey 200 -> 200/255 in the tensor (channel-major).
        let v = 200.0f32 / 255.0;
        assert!(
            (prepared.image[0] - v).abs() < 1e-6,
            "{}",
            prepared.image[0]
        );
        // Mask: 1.0 inside the box, 0.0 outside.
        assert_eq!(prepared.mask[246 * 512 + 236], 1.0);
        assert_eq!(prepared.mask[0], 0.0);
        assert_eq!(prepared.mask[265 * 512 + 275], 1.0);
        assert_eq!(prepared.mask[266 * 512 + 276], 0.0);
    }

    #[test]
    fn preprocess_scales_max_side_to_512_and_centres_the_pad() {
        // 256x384: max side 384 -> scale 512/384 = 4/3; scaled
        // 341x512 (341.33 rounds to 341), pad_left = (512-341)/2 = 85.
        let image = RgbImage::from_pixel(256, 384, Rgb([10, 20, 30]));
        let mask = GrayImage::new(256, 384);
        let prepared = preprocess(&image, &mask, &cfg()).expect("preprocess");
        let meta = prepared.meta;
        assert_eq!((meta.scaled_width, meta.scaled_height), (341, 512));
        assert_eq!((meta.pad_left, meta.pad_top), (85, 0));
        assert!((meta.scale - 512.0 / 384.0).abs() < 1e-6, "{}", meta.scale);
        assert_eq!(prepared.image.len(), 3 * 512 * 512);
        assert_eq!(prepared.mask.len(), 512 * 512);
        // The pad is black (0.0) — top-left corner of the tensor.
        assert_eq!(prepared.image[0], 0.0);
        assert_eq!(prepared.mask[0], 0.0);
    }

    #[test]
    fn preprocess_rejects_empty_image_and_shape_mismatch() {
        let empty = RgbImage::new(0, 0);
        let mask = GrayImage::new(0, 0);
        assert!(matches!(
            preprocess(&empty, &mask, &cfg()),
            Err(InpaintError::EmptyImage(0, 0))
        ));
        let image = RgbImage::new(64, 64);
        let wrong_mask = GrayImage::new(32, 64);
        assert!(matches!(
            preprocess(&image, &wrong_mask, &cfg()),
            Err(InpaintError::ShapeMismatch(32, 64, 64, 64))
        ));
    }

    #[test]
    fn postprocess_composites_model_inside_original_outside() {
        // Fake model output: every pixel (10, 20, 30). The mask
        // covers a 4x4 box; outside it the original (200 grey)
        // must survive bit-exact.
        let output = vec![10.0f32; 512 * 512]
            .into_iter()
            .chain(vec![20.0f32; 512 * 512])
            .chain(vec![30.0f32; 512 * 512])
            .collect::<Vec<f32>>();
        // The output tensor is channel-major [3, 512, 512] — build
        // it in that layout explicitly (the chain above already is).
        let image = image_512();
        let mut mask = GrayImage::new(512, 512);
        for y in 100..104 {
            for x in 100..104 {
                mask.put_pixel(x, y, Luma([255]));
            }
        }
        let meta = preprocess(&image, &mask, &cfg()).expect("meta").meta;
        let out = postprocess(&output, &meta, &image, &mask).expect("postprocess");
        assert_eq!(out.dimensions(), (512, 512));
        // Inside the mask: the model values.
        assert_eq!(*out.get_pixel(100, 100), Rgb([10, 20, 30]));
        assert_eq!(*out.get_pixel(103, 103), Rgb([10, 20, 30]));
        // Outside the mask: the original, bit-exact.
        assert_eq!(*out.get_pixel(0, 0), Rgb([200, 200, 200]));
        assert_eq!(*out.get_pixel(99, 100), Rgb([200, 200, 200]));
        assert_eq!(*out.get_pixel(104, 100), Rgb([200, 200, 200]));
    }

    #[test]
    fn postprocess_clips_and_rounds() {
        // Values outside [0, 255] clip; .5 rounds (f32::round —
        // half away from zero, the probe's rint on these inputs).
        let mut output = vec![0.0f32; 3 * 512 * 512];
        output[0] = -5.0; // channel 0, pixel (0,0)
        output[512 * 512] = 300.0; // channel 1, pixel (0,0)
        output[2 * 512 * 512] = 127.5; // channel 2, pixel (0,0)
        let image = image_512();
        let mut mask = GrayImage::new(512, 512);
        mask.put_pixel(0, 0, Luma([255]));
        let meta = preprocess(&image, &mask, &cfg()).expect("meta").meta;
        let out = postprocess(&output, &meta, &image, &mask).expect("postprocess");
        // f32::round(127.5) = 128 (half away from zero); the probe
        // used np.rint (banker's, 127.5 -> 128 as well — even).
        assert_eq!(*out.get_pixel(0, 0), Rgb([0, 255, 128]));
    }

    #[test]
    fn postprocess_rejects_wrong_output_length() {
        let image = image_512();
        let mask = mask_512();
        let meta = preprocess(&image, &mask, &cfg()).expect("meta").meta;
        let short = vec![0.0f32; 10];
        assert!(matches!(
            postprocess(&short, &meta, &image, &mask),
            Err(InpaintError::OutputLength { got: 10, .. })
        ));
    }

    #[test]
    fn factory_without_registry_entry_fails_closed() {
        let dir =
            std::env::temp_dir().join(format!("detag-p2-045-inpaint-nopin-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp dir");
        // No manifest at all: an empty registry, so big-lama is
        // unregistered — and so is big-lama-fp16.
        let err = match build_inpainter(
            &dir,
            &OrtConfig {
                threads: 0,
                arena: true,
                gpu: false,
                pool_size: 1,
            },
            &InpaintConfig::default(),
        ) {
            Ok(_) => panic!("fp32 with no registry entry must fail closed"),
            Err(err) => err,
        };
        assert!(
            matches!(err, InpaintError::ModelNotRegistered(MODEL_ID)),
            "{err:?}"
        );
        let err = match build_inpainter(
            &dir,
            &OrtConfig {
                threads: 0,
                arena: true,
                gpu: false,
                pool_size: 1,
            },
            &InpaintConfig {
                fp16: true,
                seed: 0,
            },
        ) {
            Ok(_) => panic!("fp16 with no registry entry must fail closed"),
            Err(err) => err,
        };
        assert!(
            matches!(err, InpaintError::ModelNotRegistered(FP16_MODEL_ID)),
            "{err:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
