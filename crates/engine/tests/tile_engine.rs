//! P2-046 (ADR-0108): tile engine integration test.
//!
//! The real-model run is ONE test sharing ONE runtime — NOT one
//! test per leg (the P2-045 / FLAKY-012 lesson: ort 2.0.0-rc.15
//! allows only one environment per process). It runs only when
//! `PF_ENGINE_MODELS_DIR` points at a dir holding
//! `lama_fp32.onnx` (the worker boot downloads it there; CI has
//! no model file, so the run skips there).
//!
//! Fixture: a flat-gradient 1024x1024 image (vertical gradient
//! 110→150, the P2-045 construction, scaled up) with a 600x40
//! horizontal mark (a text-line shape) crossing a tile seam: the
//! mask bbox (212,500,600,40) plans into exactly 2 tiles
//! (tile 512 / overlap 64 / margin 32).
//!
//! Gates (ADR-0108 §5): masked-region PSNR vs the clean ground
//! truth `>= 38 dB` (the probe measured 44.45 dB blended,
//! 42.97/43.81 dB per tile — the 38 dB bar has ~5 dB of
//! margin); the tiled run must not degrade the model — its
//! masked PSNR is `>=` the single-pass masked PSNR on the same
//! fixture minus 1 dB (the probe: single-pass 24.93 dB, tiled
//! 44.45 dB — native-resolution tiles beat the downscaled
//! single pass by ~20 dB); the seam-step max across the
//! tile-boundary column (x=724) `<=` the non-seam-step max `+ 8`
//! levels on the masked rows (the probe: seam 1, non-seam 2 —
//! no seam at all); the composite bit-exact outside the mask;
//! `tiles_run == 2`; `peak_bytes < 1 GiB`.
//!
//! Why a strip, not a band: a full-span band (224 px tall,
//! full width — or the vertical twin) scores only ~17–19 dB
//! EVEN single-pass (probed 2026-12-08: the model fills the
//! middle of a wide hole ~25 levels too dark — the marked
//! 40-grey drags the interior, and a full-span mask leaves no
//! lateral context), so a band fixture would gate the MODEL,
//! not the engine (the P2-042 / ADR-0105 yardstick principle).
//! The strip is a realistic mark shape (a text line) that
//! exercises the seam while the model scores well on it.

use std::path::PathBuf;

use detag_engine::inpaint::{build_inpainter, InpaintConfig};
use detag_engine::metrics::psnr_masked;
use detag_engine::ort_runtime::OrtConfig;
use detag_engine::region::BoundingBox;
use detag_engine::tile_engine::{peak_rss_bytes, TileEngine, TileEngineConfig};
use detag_engine::tiles::{plan_tiles, TileConfig};
use image::{GrayImage, Luma, Rgb, RgbImage};

/// The strip-fixture masked-region PSNR bar (ADR-0108 §5): the
/// probe measured 44.45 dB blended on this exact construction,
/// so 38 dB is the bar with ~6 dB of margin — honest and
/// grounded (the same bar as P2-045).
const FLAT_PSNR_BAR_DB: f32 = 38.0;

/// How much worse the tiled run may be than the single-pass run
/// on the same fixture, in dB (ADR-0108 §5). The probe measured
/// tiled 44.45 dB vs single-pass 24.93 dB — tiling wins by ~20
/// dB — so 1 dB of slack is generous; the gate exists to catch
/// a blend that degrades the model, not to bless a tie.
const SINGLE_PASS_SLACK_DB: f32 = 1.0;

/// How much larger the worst step across a seam column may be
/// than the worst step anywhere else in the masked rows, in u8
/// grey levels (ADR-0108 §5). Model noise steps a few levels
/// everywhere; a hard seam would step far more. The probe
/// measured seam 1, non-seam 2.
const SEAM_STEP_TOLERANCE: i32 = 8;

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
/// set to grey 40. Returns (clean, marked, mask).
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
            mask.put_pixel(x, y, Luma([255]));
        }
    }
    (clean, marked, mask)
}

/// The composite is bit-exact outside the mask by construction:
/// every unmasked pixel of the output must equal the marked
/// input byte-for-byte.
fn assert_outside_mask_exact(out: &RgbImage, marked: &RgbImage, mask: &GrayImage) {
    let (w, h) = marked.dimensions();
    assert_eq!(out.dimensions(), (w, h));
    for y in 0..h {
        for x in 0..w {
            if mask.get_pixel(x, y)[0] < 128 {
                assert_eq!(
                    out.get_pixel(x, y),
                    marked.get_pixel(x, y),
                    "unmasked pixel ({x},{y}) must be bit-exact"
                );
            }
        }
    }
}

/// Masked-region PSNR of `out` against the clean ground truth,
/// over the mask.
fn masked_psnr(out: &RgbImage, clean: &RgbImage, mask: &GrayImage) -> f32 {
    let out_gray = image::imageops::grayscale(out);
    let clean_gray = image::imageops::grayscale(clean);
    psnr_masked(&out_gray, &clean_gray, mask).expect("masked psnr")
}

/// The real-model tiled end-to-end (ONE test, ONE runtime — see
/// the header note): the factory builds from the committed
/// manifest + the real model, the plan splits the strip's bbox
/// into 2 tiles, and the tiled run is gated on the flat-fixture
/// PSNR bar + the no-degradation comparison against the
/// single-pass run + the no-seam step metric. Skips (does not
/// fail) when the model file is absent — CI has no model file.
#[test]
fn real_model_tiled_end_to_end() {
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
    let stage = std::env::temp_dir().join(format!("detag-p2-046-factory-{}", std::process::id()));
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
    // The ONE runtime for this test: the tile engine shares the
    // inpainter built from it.
    let inpainter = build_inpainter(&stage, &ort_config, &InpaintConfig::default())
        .expect("fp32 factory must build");
    let engine =
        TileEngine::new(&inpainter, TileEngineConfig::default()).expect("tile engine must build");

    // The strip's bbox (212,500,600,40) with tile 512 / overlap
    // 64 / margin 32 plans into exactly 2 tiles: (212,500) and
    // (300,500) — the pulled-back last tile.
    let tile_config = TileConfig {
        tile_size: 512,
        overlap: 64,
        blend_margin: 32,
    };
    let plan = plan_tiles(
        1024,
        1024,
        &[BoundingBox {
            x: 212,
            y: 500,
            width: 600,
            height: 40,
        }],
        &tile_config,
    )
    .expect("plan must build");
    assert_eq!(plan.tiles.len(), 2, "plan must split into 2 tiles");

    let (clean, marked, mask) = strip_fixture();
    let rss_before = peak_rss_bytes();
    let result = engine
        .inpaint(&marked, &mask, &plan)
        .expect("tiled inpaint must run");
    let rss_after = peak_rss_bytes();
    assert_eq!(result.tiles_run, 2, "both tiles must run");
    assert_eq!(result.image.dimensions(), (1024, 1024));
    assert!(
        result.peak_bytes < 1_073_741_824,
        "peak_bytes {} must stay under the 1 GiB cap",
        result.peak_bytes
    );
    eprintln!(
        "tiled run: tiles={} peak_bytes={} rss_before={:?} rss_after={:?}",
        result.tiles_run, result.peak_bytes, rss_before, rss_after
    );

    // Gate 1 — quality (ADR-0108 §5): masked-region PSNR vs the
    // clean ground truth at the 38 dB bar.
    let tiled_psnr = masked_psnr(&result.image, &clean, &mask);
    eprintln!("strip fixture: tiled masked PSNR {tiled_psnr:.2} dB (bar {FLAT_PSNR_BAR_DB})");
    assert!(
        tiled_psnr >= FLAT_PSNR_BAR_DB,
        "tiled strip-fixture masked PSNR {tiled_psnr:.2} dB < bar {FLAT_PSNR_BAR_DB} dB"
    );

    // Gate 2 — no degradation (ADR-0108 §5): the tiled run must
    // be at least as good as the single-pass run on the same
    // fixture (minus 1 dB of slack) — tiling must not degrade
    // the model. The probe measured single-pass 24.93 dB.
    let single = inpainter
        .inpaint(&marked, &mask)
        .expect("single-pass inpaint must run");
    let single_psnr = masked_psnr(&single, &clean, &mask);
    eprintln!("strip fixture: single-pass masked PSNR {single_psnr:.2} dB");
    assert!(
        tiled_psnr >= single_psnr - SINGLE_PASS_SLACK_DB,
        "tiled PSNR {tiled_psnr:.2} dB must be >= single-pass {single_psnr:.2} dB - {SINGLE_PASS_SLACK_DB} dB"
    );

    // Gate 3 — no seams (ADR-0108 §5): the worst horizontal step
    // across the tile-boundary column (x=724: tile 0's right
    // edge) must not exceed the worst step anywhere else in the
    // masked rows by more than the tolerance. The ground truth
    // is flat horizontally, so every step here is model output.
    let out_gray = image::imageops::grayscale(&result.image);
    let mut seam_max = 0i32;
    let mut other_max = 0i32;
    for y in 500..540 {
        for x in 213..812 {
            let step =
                (out_gray.get_pixel(x, y)[0] as i32 - out_gray.get_pixel(x - 1, y)[0] as i32).abs();
            if x == 724 {
                seam_max = seam_max.max(step);
            } else {
                other_max = other_max.max(step);
            }
        }
    }
    eprintln!(
        "seam steps: seam_max={seam_max} other_max={other_max} (tolerance +{SEAM_STEP_TOLERANCE})"
    );
    assert!(
        seam_max <= other_max + SEAM_STEP_TOLERANCE,
        "seam step {seam_max} exceeds non-seam max {other_max} + {SEAM_STEP_TOLERANCE}"
    );

    // Gate 4 — the composite is bit-exact outside the mask.
    assert_outside_mask_exact(&result.image, &marked, &mask);
    let _ = std::fs::remove_dir_all(&stage);
}
