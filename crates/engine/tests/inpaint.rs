//! P2-045 (ADR-0107): LaMa ONNX runner integration tests.
//!
//! The manifest pin is always checked (the committed
//! `models/registry.json` must carry the measured big-lama entry).
//! The real-model runs are env-gated: they run only when
//! `PF_ENGINE_MODELS_DIR` points at a dir holding
//! `lama_fp32.onnx` (the worker boot downloads it there; CI has
//! no model file, so the runs skip there). The real-model
//! end-to-end is otherwise proven by the P2-045 probe
//! (ADR-0107 §3).
//!
//! Fixtures are built in code, not committed PNGs — the flat
//! gradient fixture is exactly the probe's construction (vertical
//! gradient 110→150, 40x20 mark at (236,246)–(276,266) set to 40
//! grey), so the 38 dB bar is grounded in the probe's measured
//! 40.97 dB on the same construction; the noisy fixture reuses the
//! repo's `fixtures/images/img-512-png-clean.png` with the probe's
//! 120x60 mark, where the masked PSNR is MEASURED and reported,
//! not gated (19.06 dB in the probe — exact noise is
//! irreproducible, NOT a model failure).

use std::path::PathBuf;

use detag_engine::inpaint::{
    build_inpainter, InpaintConfig, InpaintError, FP16_MODEL_ID, MODEL_ID,
};
use detag_engine::metrics::{psnr_masked, ssim_masked};
use detag_engine::ort_runtime::OrtConfig;
use detag_engine::registry::RegistryManifest;
use image::{GrayImage, Luma, Rgb, RgbImage};

/// The flat-fixture masked-region PSNR bar (ADR-0107 §3): the
/// probe measured 40.97 dB on this exact construction, so 38 dB
/// is the bar with ~3 dB of margin — honest and grounded.
const FLAT_PSNR_BAR_DB: f32 = 38.0;

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
}

fn repo_models_dir() -> PathBuf {
    repo_root().join("models")
}

/// The committed manifest pins the measured big-lama entry (sha
/// measured from the real artifact, ADR-0107 §1).
#[test]
fn manifest_entry_is_pinned() {
    let manifest =
        RegistryManifest::load(&repo_models_dir()).expect("committed manifest must load");
    let entry = manifest
        .entry(MODEL_ID)
        .expect("big-lama must be registered");
    assert_eq!(entry.file, "lama_fp32.onnx");
    assert_eq!(
        entry.sha256, "1faef5301d78db7dda502fe59966957ec4b79dd64e16f03ed96913c7a4eb68d6",
        "sha measured from the real artifact (ADR-0107 §1)"
    );
    assert_eq!(entry.license, "Apache-2.0");
    assert_eq!(
        entry.source_url,
        "https://huggingface.co/Carve/LaMa-ONNX/resolve/main/lama_fp32.onnx"
    );
}

/// The real-model runs are ONE test (see `real_model_end_to_end`)
/// sharing ONE runtime — NOT one test per leg. ort 2.0.0-rc.15
/// allows only one environment per process:
/// `EnvironmentBuilder::build` refuses when its `CURRENT_ENV`
/// `OnceLock` is set, and a `OnceLock` stays set forever once
/// written, even after the environment drops — so a SECOND runtime
/// build in the same process ALWAYS fails sequentially, while two
/// concurrent builds can both pass the check-then-insert race
/// (which is why the textdet binary usually goes green and
/// sometimes fails: FLAKY-012 strikes sixteen/seventeen). A
/// per-test mutex would FORCE the sequential failure, so the fix
/// is structural — one test, one runtime — the P2-043 bench
/// precedent (two bench legs merged into one function for the
/// same rule).
///
/// The flat-gradient fixture, exactly the probe's construction:
/// vertical gradient 110 (top) → 150 (bottom), all channels; a
/// 40x20 mark at (236,246)–(276,266) set to grey 40. Returns
/// (clean, marked, mask).
fn flat_fixture() -> (RgbImage, RgbImage, GrayImage) {
    let mut clean = RgbImage::new(512, 512);
    for y in 0..512 {
        let v = (110.0 + 40.0 * y as f32 / 511.0) as u8;
        for x in 0..512 {
            clean.put_pixel(x, y, Rgb([v, v, v]));
        }
    }
    let mut marked = clean.clone();
    let mut mask = GrayImage::new(512, 512);
    for y in 246..266 {
        for x in 236..276 {
            marked.put_pixel(x, y, Rgb([40, 40, 40]));
            mask.put_pixel(x, y, Luma([255]));
        }
    }
    (clean, marked, mask)
}

/// The noisy fixture, the probe's construction: the repo's clean
/// 512 PNG with a 120x60 dark mark at (200,220)–(320,280).
/// Returns (clean, marked, mask).
fn noisy_fixture() -> (RgbImage, RgbImage, GrayImage) {
    let path = repo_root()
        .join("fixtures")
        .join("images")
        .join("img-512-png-clean.png");
    let bytes = std::fs::read(&path).expect("read clean fixture");
    let clean = image::load_from_memory(&bytes)
        .expect("decode clean fixture")
        .to_rgb8();
    assert_eq!(
        clean.dimensions(),
        (512, 512),
        "clean fixture must be 512x512"
    );
    let mut marked = clean.clone();
    let mut mask = GrayImage::new(512, 512);
    for y in 220..280 {
        for x in 200..320 {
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

/// The real-model end-to-end (ONE test, ONE runtime — see the
/// header note): the factory builds from the committed manifest +
/// the real model, the fp16 flag fails closed, and the flat /
/// noisy / determinism / non-square legs all run on the one
/// inpainter. Skips (does not fail) when the model file is
/// absent — CI has no model file; the worker boot downloads it.
#[test]
fn real_model_end_to_end() {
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
    let stage = std::env::temp_dir().join(format!("detag-p2-045-factory-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&stage);
    std::fs::create_dir_all(&stage).expect("stage dir");
    std::fs::copy(
        repo_models_dir().join("registry.json"),
        stage.join("registry.json"),
    )
    .expect("manifest copy");
    // Symlink, don't copy: the model is 208 MB and the stage dir
    // lives under /tmp (a 512 MB tmpfs, already full on this VM) —
    // the factory only READS the file, so a link is identical for
    // its purposes and costs no bytes.
    std::os::unix::fs::symlink(&model_path, stage.join("lama_fp32.onnx")).expect("model link");
    let ort_config = OrtConfig {
        threads: 2,
        arena: true,
        gpu: false,
        pool_size: 1,
    };
    // fp16 first: it fails at the registry lookup, so NO runtime
    // is built — the one environment in this process is still
    // free for the fp32 build below.
    let err = match build_inpainter(
        &stage,
        &ort_config,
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
    // The ONE runtime for this test: every leg below shares it.
    let inpainter = build_inpainter(&stage, &ort_config, &InpaintConfig::default())
        .expect("fp32 factory must build");
    assert_eq!(inpainter.model_id(), MODEL_ID);
    // big-lama reports i64::MAX — ONNX's "unset" (like
    // PP-OCRv5) — and the consumer maps that to no
    // `model_versions` entry (the `batch.rs` rule); the runtime
    // itself returns the raw value.
    assert_eq!(
        inpainter.model_version(),
        Some(i64::MAX),
        "big-lama carries no model version (ONNX unset)"
    );

    // Leg 1 — the AC gate (ADR-0107 §3): on the flat-gradient
    // fixture the masked region inpaints to within the 38 dB bar
    // (the probe measured 40.97 dB on this construction), and the
    // composite is bit-exact outside the mask.
    let (clean, marked, mask) = flat_fixture();
    let out = inpainter.inpaint(&marked, &mask).expect("inpaint must run");
    assert_outside_mask_exact(&out, &marked, &mask);
    let out_gray = image::imageops::grayscale(&out);
    let clean_gray = image::imageops::grayscale(&clean);
    let masked_psnr = psnr_masked(&out_gray, &clean_gray, &mask).expect("masked psnr");
    let masked_ssim = ssim_masked(&out_gray, &clean_gray, &mask).expect("masked ssim");
    eprintln!(
        "flat fixture: masked-region PSNR {masked_psnr:.2} dB (bar {FLAT_PSNR_BAR_DB}), masked SSIM {masked_ssim:.4}"
    );
    assert!(
        masked_psnr >= FLAT_PSNR_BAR_DB,
        "flat-fixture masked PSNR {masked_psnr:.2} dB < bar {FLAT_PSNR_BAR_DB} dB"
    );
    assert!(
        (0.0..=1.0).contains(&masked_ssim),
        "masked SSIM must be in [0, 1], got {masked_ssim}"
    );

    // Leg 2 — the noisy fixture is MEASURED, not gated (ADR-0107
    // §3): exact noise is irreproducible, so a low masked PSNR
    // here (~19 dB in the probe) is not a model failure. The run
    // must still complete and the composite must stay bit-exact
    // outside the mask.
    let (clean, marked, mask) = noisy_fixture();
    let out = inpainter.inpaint(&marked, &mask).expect("inpaint must run");
    assert_outside_mask_exact(&out, &marked, &mask);
    let out_gray = image::imageops::grayscale(&out);
    let clean_gray = image::imageops::grayscale(&clean);
    let masked_psnr = psnr_masked(&out_gray, &clean_gray, &mask).expect("masked psnr");
    eprintln!("noisy fixture: masked-region PSNR {masked_psnr:.2} dB (measured, not gated)");
    assert!(
        masked_psnr.is_finite() && masked_psnr > 0.0,
        "masked PSNR must be a finite positive measurement, got {masked_psnr}"
    );

    // Leg 3 — determinism (FR-D-06): the same input twice gives a
    // bit-identical output — the P2-051 gate's rehearsal.
    let (_, marked, mask) = flat_fixture();
    let out1 = inpainter
        .inpaint(&marked, &mask)
        .expect("first inpaint must run");
    let out2 = inpainter
        .inpaint(&marked, &mask)
        .expect("second inpaint must run");
    assert_eq!(
        out1, out2,
        "same input twice must be bit-identical (FR-D-06)"
    );

    // Leg 4 — a non-square image round-trips through the scale+pad
    // path: the output has the original size and the composite is
    // bit-exact outside the mask. No quality gate here — the tile
    // engine (P2-046) owns native-resolution quality.
    let mut image = RgbImage::new(256, 384);
    for y in 0..384 {
        let v = (110.0 + 40.0 * y as f32 / 383.0) as u8;
        for x in 0..256 {
            image.put_pixel(x, y, Rgb([v, v, v]));
        }
    }
    let mut marked = image.clone();
    let mut mask = GrayImage::new(256, 384);
    for y in 180..200 {
        for x in 118..138 {
            marked.put_pixel(x, y, Rgb([40, 40, 40]));
            mask.put_pixel(x, y, Luma([255]));
        }
    }
    let out = inpainter.inpaint(&marked, &mask).expect("inpaint must run");
    assert_outside_mask_exact(&out, &marked, &mask);
    let _ = std::fs::remove_dir_all(&stage);
}
