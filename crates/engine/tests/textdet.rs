//! P2-035 (ADR-0098): DBNet text-det integration tests.
//!
//! The manifest pin is always checked (the committed
//! `models/registry.json` must carry the measured entry). The
//! real-model run is env-gated: it runs only when
//! `PF_ENGINE_MODELS_DIR` points at a dir holding the model file
//! (the worker boot downloads it there; CI has no model file, so
//! the run skips there). The real-model end-to-end is otherwise
//! proven by the P2-035 probe (ADR-0098 §4).

use std::path::PathBuf;

use detag_engine::ort_runtime::{OrtConfig, OrtRuntime};
use detag_engine::registry::RegistryManifest;
use detag_engine::textdet::{DbNetDetector, TextDetConfig, MODEL_ID};
use image::{Rgb, RgbImage};

fn repo_models_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("models")
}

/// The committed manifest pins exactly the measured PP-OCRv5 mobile
/// det entry (sha measured from the real artifact, ADR-0098 §3).
#[test]
fn manifest_entry_is_pinned() {
    let manifest =
        RegistryManifest::load(&repo_models_dir()).expect("committed manifest must load");
    assert_eq!(manifest.models.len(), 1, "exactly one model pinned");
    let entry = &manifest.models[0];
    assert_eq!(entry.model_id, MODEL_ID);
    assert_eq!(entry.file, "PP-OCRv5_mobile_det_infer.onnx");
    assert_eq!(
        entry.sha256, "d7fe3ea74652890722c0f4d02458b7261d9f5ae6c92904d05707c9eb155c7924",
        "sha measured from the real artifact (ADR-0098 §3)"
    );
    assert_eq!(entry.license, "Apache-2.0");
    assert_eq!(
        entry.source_url,
        "https://huggingface.co/msbayindir/rag-chunker-models/resolve/main/PP-OCRv5_mobile_det_infer.onnx"
    );
}

/// The real model runs end-to-end when present: a blank white image
/// yields no boxes (no text), and the run completes without error.
/// Skips (does not fail) when the model file is absent — CI has no
/// model file; the worker boot downloads it.
#[test]
fn detector_runs_real_model_when_present() {
    let models_dir = match std::env::var("PF_ENGINE_MODELS_DIR") {
        Ok(dir) => PathBuf::from(dir),
        Err(_) => {
            eprintln!("SKIP: PF_ENGINE_MODELS_DIR not set (no model file in CI)");
            return;
        }
    };
    let model_path = models_dir.join("PP-OCRv5_mobile_det_infer.onnx");
    if !model_path.is_file() {
        eprintln!("SKIP: model file absent at {}", model_path.display());
        return;
    }
    let config = OrtConfig {
        threads: 2,
        arena: true,
        gpu: false,
        pool_size: 1,
    };
    let runtime = OrtRuntime::new(config, &model_path).expect("runtime must init");
    let detector =
        DbNetDetector::new(runtime, TextDetConfig::default()).expect("detector must build");
    // Blank white 256x256: no text, so no boxes — but the run must
    // complete and the post-processing must hold.
    let white = RgbImage::from_pixel(256, 256, Rgb([255, 255, 255]));
    let regions = detector.detect(&white).expect("detect must run");
    assert!(
        regions.is_empty(),
        "blank image must yield no boxes: {regions:?}"
    );
    // A black bar on white is not text, but the run must still
    // complete without error (the assertion is on the run, not on
    // detection — rectangles are not a detection fixture).
    let mut barred = RgbImage::from_pixel(256, 256, Rgb([255, 255, 255]));
    for y in 100..=120 {
        for x in 40..=200 {
            barred.put_pixel(x, y, Rgb([0, 0, 0]));
        }
    }
    let _ = detector.detect(&barred).expect("detect must run");
}
