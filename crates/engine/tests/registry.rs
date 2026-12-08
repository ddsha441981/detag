//! The committed registry manifest loads, validates, and pins the
//! first real entries against a scratch dir (P2-034, ADR-0097;
//! P2-035, ADR-0098; P2-045, ADR-0107, FR-D-02).
//!
//! The manifest carried an empty registry by design until P2-035
//! landed the first production model (PP-OCRv5 mobile det, sha256
//! measured from the real artifact, never invented). P2-045 pinned
//! the second (big-lama, same rule). This test pins both entries:
//! the committed file must carry exactly the measured models, with
//! their file names, shas, licenses and source URLs.

use detag_engine::registry::RegistryManifest;
use std::path::PathBuf;

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
}

#[test]
fn committed_manifest_loads_validates_and_pins_first_entry() {
    let manifest =
        RegistryManifest::load(&repo_root().join("models")).expect("committed manifest loads");
    assert_eq!(manifest.registry_version, 1);
    assert_eq!(manifest.models.len(), 2, "exactly two models pinned");
    let entry = &manifest.models[0];
    assert_eq!(entry.model_id, "pp-ocrv5-mobile-det");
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
    let entry = &manifest.models[1];
    assert_eq!(entry.model_id, "big-lama");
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
