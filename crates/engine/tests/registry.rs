//! The committed registry manifest loads, validates, and ensures
//! empty against a scratch dir (P2-034, ADR-0097, FR-D-02).
//!
//! The manifest starts empty on purpose: no production model has
//! been chosen yet, so there is nothing to verify or download —
//! and this test pins that the committed file stays a valid,
//! empty registry until P2-035 lands the first real entry (with a
//! sha256 measured from the real artifact, never invented).

use detag_engine::registry::{ensure_models, RegistryManifest};
use std::path::PathBuf;

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
}

#[tokio::test]
async fn committed_manifest_loads_validates_and_ensures_empty() {
    let manifest =
        RegistryManifest::load(&repo_root().join("models")).expect("committed manifest loads");
    assert_eq!(manifest.registry_version, 1);
    assert!(
        manifest.models.is_empty(),
        "no production model chosen yet — P2-035 owns the first entry"
    );
    let dir = std::env::temp_dir().join(format!("detag-registry-committed-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let report = ensure_models(&dir, &manifest)
        .await
        .expect("empty manifest ensures");
    assert_eq!(report.verified, 0);
    assert_eq!(report.downloaded, 0);
    assert!(
        !dir.exists(),
        "an empty manifest must not create the models dir"
    );
}
