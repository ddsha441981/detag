//! P2-051 (ADR-0113): end-to-end determinism tests (FR-D-06).
//!
//! Per-module double-run bit-identical tests already exist
//! (colormatch, composite both modes, fallback, detect, hires,
//! batch) — the gap this pins is END-TO-END: the composed inpaint
//! chain (LaMa/tiled → match_color → paste_back, and the hi-res
//! retry chain) run twice on real fixtures with output hashes
//! compared.
//!
//! The real-model run is ONE test sharing ONE runtime — NOT one
//! test per leg (the P2-045 / FLAKY-012 lesson: ort 2.0.0-rc.15
//! allows only one environment per process; the environment is
//! process-wide-shared, so a second inpainter built from it with a
//! different seed is safe — the probe built three inpainters in one
//! process). It runs only when `PF_ENGINE_MODELS_DIR` points at a
//! dir holding `lama_fp32.onnx` (the worker boot downloads it
//! there; CI has no model file, so the run skips there).
//!
//! Fixture: the P2-050 strip — a flat-gradient 1024x1024 image
//! (vertical gradient 110→150) with a 600x40 mark at
//! (212,500)–(812,540) set to grey 40, the mask DILATED 12 px
//! beyond the mark to (200,488)–(824,552) (the ADR-0112 §6
//! fixture rule — the retry's feather-8 paste-back blends up to
//! 8 px inside the mask edge).
//!
//! Gates (ADR-0113 §3): the single-pass inpaint run twice under
//! the same config is bit-identical (sha256 equal); the
//! retry-shaped `run_hires` chain run twice under the same config
//! is bit-identical; and the retry chain with `InpaintConfig.seed`
//! 42 hashes identical to seed 0 — the seed is a reserved no-op
//! (no production step is stochastic), so it must leak no
//! nondeterminism into the output.
//!
//! Thread count is NOT part of the determinism params on the
//! measured evidence (ADR-0113 §2): the probe ran the same
//! single-pass inpaint under threads=1, threads=2 and threads=0
//! (auto) and all three hashes were identical
//! (`eb762bdb…4f095`). The test pins same-config equality, which
//! is what FR-D-06's "identical input + params + model version"
//! requires.

use std::path::PathBuf;

use detag_engine::colormatch::ColorMatchConfig;
use detag_engine::composite::CompositeConfig;
use detag_engine::hires::{retry_plan, run_hires, HiResConfig};
use detag_engine::inpaint::{build_inpainter, InpaintConfig, LamaInpainter};
use detag_engine::ort_runtime::OrtConfig;
use image::{GrayImage, Luma, Rgb, RgbImage};
use sha2::{Digest, Sha256};

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
}

fn repo_models_dir() -> PathBuf {
    repo_root().join("models")
}

/// The P2-050 strip fixture: vertical gradient 110 (top) → 150
/// (bottom), all channels; a 600x40 mark at (212,500)–(812,540)
/// set to grey 40, the mask dilated 12 px beyond the mark to
/// (200,488)–(824,552). Returns (marked, mask).
fn strip_fixture() -> (RgbImage, GrayImage) {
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
    (marked, mask)
}

/// sha256 of the image's raw bytes, as lowercase hex.
fn sha256_hex(img: &RgbImage) -> String {
    let mut h = Sha256::new();
    h.update(img.as_raw());
    h.finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<String>()
}

/// The retry-shaped chain: tiled fill → color-match → paste-back
/// with the retry plan's feather 8 (ADR-0112 §4).
fn retry_chain(marked: &RgbImage, mask: &GrayImage, inpainter: &LamaInpainter) -> RgbImage {
    let config = HiResConfig::default();
    let plan = retry_plan(false, &config).expect("first failure must retry");
    let composite = CompositeConfig {
        feather_radius_px: plan.feather_radius_px,
        poisson_lite: false,
        poisson_iterations: 200,
    };
    run_hires(
        marked,
        mask,
        &config,
        &composite,
        &ColorMatchConfig::default(),
        |tile, tile_mask| inpainter.inpaint(tile, tile_mask),
    )
    .expect("hi-res run must succeed")
    .image
}

/// The composed inpaint chain is deterministic end to end (ONE
/// test, ONE shared runtime — see the header note). Skips (does
/// not fail) when the model file is absent — CI has no model file.
#[test]
fn composed_chain_is_bit_identical_twice() {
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
    let stage = std::env::temp_dir().join(format!("detag-p2-051-factory-{}", std::process::id()));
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
    // The ONE runtime for this test: the single-pass and the
    // retry-shaped runs share the inpainter built from it.
    let inpainter = build_inpainter(&stage, &ort_config, &InpaintConfig::default())
        .expect("fp32 factory must build");

    let (marked, mask) = strip_fixture();

    // Gate 1 — the single-pass LaMa fill, run twice under the
    // same config, is bit-identical (FR-D-06).
    let single_a = inpainter.inpaint(&marked, &mask).expect("single-pass a");
    let single_b = inpainter.inpaint(&marked, &mask).expect("single-pass b");
    let (hash_a, hash_b) = (sha256_hex(&single_a), sha256_hex(&single_b));
    eprintln!("single-pass run1 sha256 {hash_a}");
    eprintln!("single-pass run2 sha256 {hash_b}");
    assert_eq!(
        hash_a, hash_b,
        "same input + params + model twice must be bit-identical (single-pass)"
    );

    // Gate 2 — the retry-shaped chain (tiled fill → match_color
    // → paste_back, feather 8), run twice under the same config,
    // is bit-identical.
    let retry_a = retry_chain(&marked, &mask, &inpainter);
    let retry_b = retry_chain(&marked, &mask, &inpainter);
    let (rhash_a, rhash_b) = (sha256_hex(&retry_a), sha256_hex(&retry_b));
    eprintln!("retry-chain run1 sha256 {rhash_a}");
    eprintln!("retry-chain run2 sha256 {rhash_b}");
    assert_eq!(
        rhash_a, rhash_b,
        "same input + params + model twice must be bit-identical (retry chain)"
    );

    // Gate 3 — the seed leaks no nondeterminism: the retry chain
    // with `InpaintConfig.seed` 42 hashes identical to seed 0.
    // The seed is a reserved no-op today (ADR-0113 §4 — no
    // production step is stochastic), so a different seed value
    // must not change the output.
    let inpainter_42 = build_inpainter(
        &stage,
        &ort_config,
        &InpaintConfig {
            seed: 42,
            ..InpaintConfig::default()
        },
    )
    .expect("seed-42 factory must build");
    let retry_42 = retry_chain(&marked, &mask, &inpainter_42);
    let rhash_42 = sha256_hex(&retry_42);
    eprintln!("retry-chain seed=42 sha256 {rhash_42}");
    assert_eq!(
        rhash_a, rhash_42,
        "seed 42 must hash identical to seed 0 (the seed is reserved, not consumed)"
    );

    let _ = std::fs::remove_dir_all(&stage);
}
