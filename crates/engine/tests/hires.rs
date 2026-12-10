//! P2-050 (ADR-0112): hi-res mode integration test.
//!
//! The real-model run is ONE test sharing ONE runtime — NOT one
//! test per leg (the P2-045 / FLAKY-012 lesson: ort 2.0.0-rc.15
//! allows only one environment per process). It runs only when
//! `PF_ENGINE_MODELS_DIR` points at a dir holding
//! `lama_fp32.onnx` (the worker boot downloads it there; CI has
//! no model file, so the run skips there).
//!
//! Fixture: the P2-046 strip — a flat-gradient 1024x1024 image
//! (vertical gradient 110→150) with a 600x40 mark at
//! (212,500)–(812,540) set to grey 40, the mask DILATED 12 px
//! beyond the mark to (200,488)–(824,552) (area 39,936 px >
//! the 16,384 px threshold, so the first pass already routes
//! hi-res). The dilation is load-bearing, not cosmetic: the
//! retry's feather-8 paste-back blends up to 8 px inside the
//! mask edge, and with a mask hugging the mark exactly it
//! would blend grey mark pixels into the fill (ADR-0111 known
//! limit (c) — the P2-049 fixtures dilate 4 px for the default
//! feather 3; the retry's wider feather needs the wider
//! dilation, and a first run with mask == mark scored 25.27 dB
//! for exactly this reason).
//!
//! Gates (ADR-0112 §4–§5): `needs_hires` true for the strip
//! and false for a 64x64 mask; `retry_plan` returns the
//! hi-res plan on first failure and `None` once retried; the
//! retry-shaped `run_hires` (feather 8 + color-match) scores
//! masked PSNR `>= 38 dB` vs the clean ground truth (measured
//! 51.20 dB on this VM — the tiled-only probe was 43.72 dB,
//! the match_color + feather-8 chain improves it further);
//! `tiles_run == 2`; the composite is bit-exact outside the
//! mask dilated by the 8 px feather band; the boundary step
//! stays `<= 10` levels (measured 2).
//!
//! The multi-scale blend is NOT exercised here: both measured
//! low-frequency sources degrade the tiled result on this
//! fixture (ADR-0112 §3), so it is not wired into `run_hires`.
//! Its tone-transfer property is proven by the unit tests in
//! `hires.rs` on synthetic fills.

use std::path::PathBuf;

use detag_engine::colormatch::ColorMatchConfig;
use detag_engine::composite::{max_boundary_step, CompositeConfig};
use detag_engine::hires::{mask_area_px, needs_hires, retry_plan, run_hires, HiResConfig};
use detag_engine::inpaint::{build_inpainter, InpaintConfig};
use detag_engine::metrics::psnr_masked;
use detag_engine::ort_runtime::OrtConfig;
use image::{GrayImage, Luma, Rgb, RgbImage};

/// The strip-fixture masked-region PSNR bar (ADR-0112 §5): the
/// probe measured 43.72 dB tiled on this exact construction, so
/// 38 dB is the bar with ~5 dB of margin — honest and grounded
/// (the same bar as P2-045/P2-046).
const FLAT_PSNR_BAR_DB: f32 = 38.0;

/// The boundary-step bar (ADR-0112 §5): the P2-049 probe
/// measured seam 10 at feather 3 and 4 at feather 8 on the
/// offset fixture; 10 is generous for the retry's feather 8.
const BOUNDARY_STEP_BAR: u16 = 10;

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
}

fn repo_models_dir() -> PathBuf {
    repo_root().join("models")
}

/// The strip fixture: vertical gradient 110 (top) → 150
/// (bottom), all channels; a 600x40 mark at (212,500)–(812,540)
/// set to grey 40, the mask dilated 12 px beyond the mark to
/// (200,488)–(824,552). Returns (clean, marked, mask).
fn strip_fixture() -> (RgbImage, RgbImage, GrayImage) {
    let mut clean = RgbImage::new(1024, 1024);
    for y in 0..1024 {
        let v = (110.0 + 40.0 * y as f32 / 1023.0) as u8;
        for x in 0..1024 {
            clean.put_pixel(x, y, Rgb([v, v, v]));
        }
    }
    let mut marked = clean.clone();
    let mut mask = GrayImage::new(1024, 1024);
    for y in 500..540 {
        for x in 212..812 {
            marked.put_pixel(x, y, Rgb([40, 40, 40]));
        }
    }
    for y in 488..552 {
        for x in 200..824 {
            mask.put_pixel(x, y, Luma([255]));
        }
    }
    (clean, marked, mask)
}

/// Masked-region PSNR of `out` against the clean ground truth,
/// over the mask.
fn masked_psnr(out: &RgbImage, clean: &RgbImage, mask: &GrayImage) -> f32 {
    let out_gray = image::imageops::grayscale(out);
    let clean_gray = image::imageops::grayscale(clean);
    psnr_masked(&out_gray, &clean_gray, mask).expect("masked psnr")
}

/// The real-model hi-res retry end-to-end (ONE test, ONE
/// runtime — see the header note). Skips (does not fail) when
/// the model file is absent — CI has no model file.
#[test]
fn real_model_hires_retry_end_to_end() {
    let models_dir = match std::env::var("PF_ENGINE_MODELS_DIR") {
        Ok(dir) => PathBuf::from(dir),
        Err(_) => {
            eprintln!("SKIP: PF_ENGINE_MODELS_DIR not set (no model file in CI)");
            return;
        }
    };
    let model_path = models_dir.join("lama_fp32.onnx");
    if !model_path.is_file() {
        eprintln!("SKIP: model file absent at {}", model_path.display());
        return;
    }
    // Stage a models dir holding both the committed manifest and
    // the real model file (the factory reads both from one dir).
    let stage = std::env::temp_dir().join(format!("detag-p2-050-factory-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&stage);
    std::fs::create_dir_all(&stage).expect("stage dir");
    std::fs::copy(
        repo_models_dir().join("registry.json"),
        stage.join("registry.json"),
    )
    .expect("manifest copy");
    // Symlink, don't copy: the model is 208 MB and the stage dir
    // lives under /tmp (a 512 MB tmpfs) — the factory only READS
    // the file, so a link is identical for its purposes and costs
    // no bytes (the P2-045 precedent).
    std::os::unix::fs::symlink(&model_path, stage.join("lama_fp32.onnx")).expect("model link");
    let ort_config = OrtConfig {
        threads: 2,
        arena: true,
        gpu: false,
        pool_size: 1,
    };
    // The ONE runtime for this test: the hi-res run shares the
    // inpainter built from it.
    let inpainter = build_inpainter(&stage, &ort_config, &InpaintConfig::default())
        .expect("fp32 factory must build");

    let config = HiResConfig::default();
    let (clean, marked, mask) = strip_fixture();

    // Gate 1 — routing (ADR-0112 §2): the 39,936 px strip is
    // hi-res; a 4,096 px square is not.
    assert_eq!(mask_area_px(&mask), 39_936);
    assert!(needs_hires(&mask, &config), "strip must route hi-res");
    let mut small = GrayImage::new(1024, 1024);
    for y in 480..544 {
        for x in 480..544 {
            small.put_pixel(x, y, Luma([255]));
        }
    }
    assert_eq!(mask_area_px(&small), 4_096);
    assert!(!needs_hires(&small, &config), "64x64 must stay single-pass");

    // Gate 2 — the retry decision (ADR-0112 §4): first failure
    // retries with hi-res; an already-retried job does not.
    let plan = retry_plan(false, &config).expect("first failure must retry");
    assert!(plan.use_hires, "retry uses hi-res (the AC)");
    assert_eq!(plan.feather_radius_px, 8, "retry uses the wider feather");
    assert!(plan.color_match, "retry runs the color-match pass");
    assert_eq!(retry_plan(true, &config), None, "retry happens once");

    // Gate 3 — the retry-shaped run: tiled fill → color-match
    // → paste-back with the retry's feather 8.
    let composite = CompositeConfig {
        feather_radius_px: plan.feather_radius_px,
        poisson_lite: false,
        poisson_iterations: 200,
    };
    let result = run_hires(
        &marked,
        &mask,
        &config,
        &composite,
        &ColorMatchConfig::default(),
        |tile, tile_mask| inpainter.inpaint(tile, tile_mask),
    )
    .expect("hi-res run must succeed");
    assert_eq!(result.tiles_run, 2, "strip bbox splits into 2 tiles");
    assert_eq!(result.mask_area_px, 39_936);
    assert_eq!(result.image.dimensions(), (1024, 1024));
    assert!(
        result.peak_bytes < 1_073_741_824,
        "peak_bytes {} must stay under the 1 GiB cap",
        result.peak_bytes
    );

    // Gate 4 — quality (ADR-0112 §5): masked PSNR past the
    // 38 dB bar after the full chain.
    let psnr = masked_psnr(&result.image, &clean, &mask);
    eprintln!("strip fixture: hi-res retry masked PSNR {psnr:.2} dB (bar {FLAT_PSNR_BAR_DB})");
    assert!(
        psnr >= FLAT_PSNR_BAR_DB,
        "hi-res strip-fixture masked PSNR {psnr:.2} dB < bar {FLAT_PSNR_BAR_DB} dB"
    );

    // Gate 5 — the composite is bit-exact outside the mask
    // dilated by the 8 px feather band (the P2-049 contract:
    // output == original exactly outside mask ⊕ radius).
    let band = plan.feather_radius_px as i32;
    for y in 0..1024 {
        for x in 0..1024 {
            if mask.get_pixel(x, y)[0] >= 128 {
                continue;
            }
            // Chebyshev distance to the mask: any masked pixel
            // within `band` px puts this pixel inside the band.
            let mut in_band = false;
            'outer: for dy in -band..=band {
                for dx in -band..=band {
                    let (nx, ny) = (x as i32 + dx, y as i32 + dy);
                    if nx < 0 || ny < 0 || nx >= 1024 || ny >= 1024 {
                        continue;
                    }
                    if mask.get_pixel(nx as u32, ny as u32)[0] >= 128 {
                        in_band = true;
                        break 'outer;
                    }
                }
            }
            if !in_band {
                assert_eq!(
                    result.image.get_pixel(x, y),
                    marked.get_pixel(x, y),
                    "pixel ({x},{y}) outside the feather band must be bit-exact"
                );
            }
        }
    }

    // Gate 6 — no seam step: the boundary step across the mask
    // edge stays small with the retry's wider feather.
    let step = max_boundary_step(&result.image, &mask).expect("boundary step");
    eprintln!("strip fixture: boundary step {step} (bar {BOUNDARY_STEP_BAR})");
    assert!(
        step <= BOUNDARY_STEP_BAR,
        "boundary step {step} exceeds bar {BOUNDARY_STEP_BAR}"
    );

    let _ = std::fs::remove_dir_all(&stage);
}
