//! detag-engine::registry — model registry (P2-034, ADR-0097, FR-D-02).
//!
//! The registry is the single source of truth for which ONNX models
//! the engine requires: a committed manifest (`models/registry.json`,
//! [`RegistryManifest`]) lists each model as `{model_id, file,
//! sha256, license, source_url}`. At boot the worker loads the
//! manifest from `{PF_ENGINE_MODELS_DIR}/registry.json` and
//! [`ensure_models`] makes the models dir match it: a model already
//! on disk is verified by streaming sha256 (P0-084), a missing model
//! is downloaded from its `source_url` and verified before it is
//! moved into place, and a corrupt model — on disk or just
//! downloaded — refuses start with a typed
//! [`RegistryError::ShaMismatch`] plus a structured
//! `tracing::error!` alert (system-architecture failure table:
//! "Model download corrupt | checksum verify at boot → refuse
//! start, alert"). A corrupt file is NEVER silently re-downloaded:
//! re-downloading would mask disk tampering, and the spec says
//! corrupt refuses start.
//!
//! The manifest starts EMPTY (no models): no production model has
//! been chosen yet — the DBNet entry lands in P2-035 with a sha256
//! measured from the real artifact, never invented. The machinery
//! (parse, validate, download, verify, refuse) is real and tested
//! here; the empty manifest keeps boot behaviour identical to
//! Phase 0 (an empty registry verifies 0 models and never touches
//! the filesystem).

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use detag_core::checksum::sha256_reader;
use detag_core::db::ComponentHealth;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;
use tokio::io::AsyncWriteExt;

/// File name of the registry manifest inside the models directory.
pub const REGISTRY_FILE: &str = "registry.json";

/// Registry manifest version. Only 1 exists; a bump is a format
/// change owned by a later ticket (and an ADR).
pub const REGISTRY_VERSION: u32 = 1;

/// Maximum bytes a single model download may write (1 GiB). The
/// largest foreseen v1 model is LaMa (~150 MB); 1 GiB is ~6x
/// headroom and bounds a runaway download from filling the disk.
/// A bigger model needs an ADR, not a quiet bump.
pub const MAX_MODEL_DOWNLOAD_BYTES: u64 = 1 << 30;

/// Failures of the model registry: manifest problems, a missing or
/// corrupt model, or a failed download. Every variant names the
/// model, so a boot refusal is diagnosable from the message alone.
#[derive(Debug, Error)]
pub enum RegistryError {
    /// Filesystem failure reading the manifest or a model file.
    #[error("model registry io error at {path}: {source}")]
    Io {
        /// The path that failed.
        path: PathBuf,
        /// The underlying error.
        #[source]
        source: std::io::Error,
    },
    /// The manifest is not valid JSON for the registry shape
    /// (including unknown fields — a typo tripwire).
    #[error("model registry manifest parse error: {0}")]
    Parse(String),
    /// The manifest parsed but violates a registry rule (bad
    /// version, duplicate id, bad sha256, unsafe file name, bad
    /// URL, empty license).
    #[error("invalid model registry: {0}")]
    Invalid(String),
    /// A required model file is absent — `verify_models`'s
    /// missing-file error. (`ensure_models` downloads a missing
    /// file instead of failing, so this only surfaces from the
    /// verify path or when a download cannot be attempted.)
    #[error("model {model_id} missing: {path} not found")]
    ModelMissing {
        /// The registry id of the missing model.
        model_id: String,
        /// The path that does not exist.
        path: PathBuf,
    },
    /// A model file — on disk or just downloaded — does not hash
    /// to the pinned sha256. This is the boot refusal: corrupt
    /// refuses start, plus the `tracing::error!` alert.
    #[error(
        "model {model_id} sha256 mismatch: {path} hashes to {actual}, registry pins {expected}"
    )]
    ShaMismatch {
        /// The registry id of the corrupt model.
        model_id: String,
        /// The file that failed verification.
        path: PathBuf,
        /// The sha256 the manifest pins.
        expected: String,
        /// The sha256 the bytes actually hash to.
        actual: String,
    },
    /// The download itself failed (connection, HTTP status, or a
    /// write error mid-stream).
    #[error("model {model_id} download failed from {source_url}: {reason}")]
    Download {
        /// The registry id of the model that failed to download.
        model_id: String,
        /// The URL that was fetched.
        source_url: String,
        /// What went wrong.
        reason: String,
    },
    /// The download passed the byte cap — aborted, temp file
    /// removed, nothing left in place.
    #[error("model {model_id} download exceeds the {limit} byte cap")]
    DownloadTooLarge {
        /// The registry id of the oversized download.
        model_id: String,
        /// The cap that was exceeded.
        limit: u64,
    },
}

/// A model the engine requires: a file under the models directory
/// plus the sha256 the file must hash to, the license the model
/// ships under, and the URL a missing file is downloaded from.
/// All five fields are required in the manifest — a model with no
/// license or no source cannot be audited or fetched, so it cannot
/// be registered.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelEntry {
    /// Registry id, used in logs and error messages
    /// (e.g. `"dbnet-det-v1"`).
    pub model_id: String,
    /// File name relative to the models directory — a plain file
    /// name only, never a path (validated: no `/`, no `..`).
    pub file: String,
    /// Lowercase hex sha256 of the file.
    pub sha256: String,
    /// License the model ships under (e.g. `"Apache-2.0"`).
    /// Recorded, not enforced — the license audit is P2-044's
    /// model cards; an empty license is still rejected.
    pub license: String,
    /// URL a missing file is downloaded from (http/https).
    pub source_url: String,
}

/// The committed registry manifest: `{registry_version, models}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RegistryManifest {
    /// Manifest format version; only [`REGISTRY_VERSION`] (1).
    pub registry_version: u32,
    /// The required models, in load order.
    pub models: Vec<ModelEntry>,
}

impl RegistryManifest {
    /// An empty registry: no models required. This is the Phase-2
    /// bootstrap state (and what a missing manifest file loads as).
    pub fn empty() -> Self {
        Self {
            registry_version: REGISTRY_VERSION,
            models: Vec::new(),
        }
    }

    /// The entry for `model_id`, if registered (P2-036: the
    /// detector factory resolves a kind's model through this).
    pub fn entry(&self, model_id: &str) -> Option<&ModelEntry> {
        self.models.iter().find(|e| e.model_id == model_id)
    }

    /// Load the manifest from `{models_dir}/registry.json`. A
    /// missing file is an empty registry, NOT an error: a fresh
    /// checkout or a fresh models volume has no manifest yet, and
    /// boot must work the same as Phase 0 until the first entry
    /// lands (P2-035). A present-but-invalid manifest refuses
    /// start — a broken registry must never boot silently empty.
    pub fn load(models_dir: &Path) -> Result<Self, RegistryError> {
        let path = models_dir.join(REGISTRY_FILE);
        match std::fs::read_to_string(&path) {
            Ok(text) => text.parse(),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(Self::empty()),
            Err(err) => Err(RegistryError::Io { path, source: err }),
        }
    }

    /// Rule-check a parsed manifest. Fail-closed: any violation is
    /// an error naming the rule, never a skipped entry.
    pub fn validate(&self) -> Result<(), RegistryError> {
        if self.registry_version != REGISTRY_VERSION {
            return Err(RegistryError::Invalid(format!(
                "registry_version must be {REGISTRY_VERSION}, got {}",
                self.registry_version
            )));
        }
        let mut seen = HashSet::new();
        for entry in &self.models {
            if entry.model_id.trim().is_empty() {
                return Err(RegistryError::Invalid(
                    "model_id must not be empty".to_string(),
                ));
            }
            if !seen.insert(&entry.model_id) {
                return Err(RegistryError::Invalid(format!(
                    "duplicate model_id: {}",
                    entry.model_id
                )));
            }
            validate_file_name(&entry.file)?;
            if !is_valid_sha256(&entry.sha256) {
                return Err(RegistryError::Invalid(format!(
                    "model {} sha256 must be 64 lowercase hex chars",
                    entry.model_id
                )));
            }
            if entry.license.trim().is_empty() {
                return Err(RegistryError::Invalid(format!(
                    "model {} license must not be empty",
                    entry.model_id
                )));
            }
            let url = reqwest::Url::parse(&entry.source_url).map_err(|_| {
                RegistryError::Invalid(format!(
                    "model {} source_url is not a valid URL: {}",
                    entry.model_id, entry.source_url
                ))
            })?;
            if url.scheme() != "http" && url.scheme() != "https" {
                return Err(RegistryError::Invalid(format!(
                    "model {} source_url must be http(s): {}",
                    entry.model_id, entry.source_url
                )));
            }
        }
        Ok(())
    }
}

impl FromStr for RegistryManifest {
    type Err = RegistryError;

    /// Parse + validate manifest text (the committed
    /// `models/registry.json` shape).
    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let manifest: Self =
            serde_json::from_str(text).map_err(|err| RegistryError::Parse(err.to_string()))?;
        manifest.validate()?;
        Ok(manifest)
    }
}

/// A model `file` must be a plain file name: exactly one normal
/// path component. Anything else (`../x`, `sub/x`, `/abs/x`) could
/// escape the models directory, so it is rejected at manifest
/// load — before any file is opened or written.
fn validate_file_name(file: &str) -> Result<(), RegistryError> {
    let mut components = Path::new(file).components();
    match (components.next(), components.next()) {
        (Some(std::path::Component::Normal(_)), None) => Ok(()),
        _ => Err(RegistryError::Invalid(format!(
            "model file must be a plain file name, got {file:?}"
        ))),
    }
}

/// A pinned sha256 is exactly 64 lowercase hex chars. Uppercase
/// is rejected (not normalized): the manifest is the canonical
/// spelling, and a case difference is a typo worth failing on.
fn is_valid_sha256(sha256: &str) -> bool {
    sha256.len() == 64
        && sha256
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// What [`ensure_models`] did: how many models verified in place
/// and how many downloaded.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct EnsureReport {
    /// Models already on disk whose sha256 matched the pin.
    pub verified: usize,
    /// Models downloaded from `source_url` and verified.
    pub downloaded: usize,
}

/// Verify every required model: the file exists under `models_dir`
/// and hashes to the pinned sha256 (streamed, never loaded whole —
/// model files are large). Returns the verified count. A missing
/// file or a hash mismatch is an error naming the model. The models
/// directory itself is never created or required: with an empty
/// registry this returns `Ok(0)` without touching the filesystem,
/// so a worker boots fine with no `./models` directory at all.
/// (Kept for the P0-084 call shape; [`ensure_models`] is the boot
/// path now — it downloads a missing file instead of failing.)
pub async fn verify_models(models_dir: &Path, entries: &[ModelEntry]) -> Result<usize, String> {
    let mut verified = 0;
    for entry in entries {
        verify_entry(models_dir, entry)
            .await
            .map_err(|err| err.to_string())?;
        verified += 1;
    }
    Ok(verified)
}

/// Verify one entry, typed: file present + sha256 matches. The
/// `String` messages `verify_models` used to build inline live
/// here now, so both callers report the same words.
async fn verify_entry(models_dir: &Path, entry: &ModelEntry) -> Result<(), RegistryError> {
    let path = models_dir.join(&entry.file);
    let file = tokio::fs::File::open(&path).await.map_err(|err| {
        if err.kind() == std::io::ErrorKind::NotFound {
            RegistryError::ModelMissing {
                model_id: entry.model_id.clone(),
                path: path.clone(),
            }
        } else {
            RegistryError::Io {
                path: path.clone(),
                source: err,
            }
        }
    })?;
    let actual = sha256_reader(file).await.map_err(|err| RegistryError::Io {
        path: path.clone(),
        source: std::io::Error::other(format!("model {} unreadable: {err}", entry.model_id)),
    })?;
    if actual != entry.sha256 {
        return Err(RegistryError::ShaMismatch {
            model_id: entry.model_id.clone(),
            path,
            expected: entry.sha256.clone(),
            actual,
        });
    }
    Ok(())
}

/// Boot path: make the models dir match the manifest. A model
/// already on disk is verified (sha256); a missing model is
/// downloaded from its `source_url` and verified before it is
/// moved into place; a corrupt model — on disk or just downloaded
/// — is a [`RegistryError::ShaMismatch`] plus a structured
/// `tracing::error!` alert, and boot must refuse start on it (the
/// worker exits 1). An empty manifest returns `Ok(0, 0)` without
/// touching the filesystem. Uses the default reqwest client (env
/// proxies respected); tests use [`ensure_models_with_client`].
pub async fn ensure_models(
    models_dir: &Path,
    manifest: &RegistryManifest,
) -> Result<EnsureReport, RegistryError> {
    ensure_models_with_client(models_dir, manifest, &reqwest::Client::new()).await
}

/// [`ensure_models`] with an explicit client — the test seam (a
/// `no_proxy` client keeps the download tests off the VM proxy).
/// Production callers use [`ensure_models`].
pub async fn ensure_models_with_client(
    models_dir: &Path,
    manifest: &RegistryManifest,
    client: &reqwest::Client,
) -> Result<EnsureReport, RegistryError> {
    let mut report = EnsureReport::default();
    if manifest.models.is_empty() {
        return Ok(report);
    }
    tokio::fs::create_dir_all(models_dir)
        .await
        .map_err(|err| RegistryError::Io {
            path: models_dir.to_path_buf(),
            source: err,
        })?;
    for entry in &manifest.models {
        let path = models_dir.join(&entry.file);
        if path.exists() {
            if let Err(err) = verify_entry(models_dir, entry).await {
                alert_corrupt(entry, &err);
                return Err(err);
            }
            report.verified += 1;
        } else {
            if let Err(err) = download_model(models_dir, entry, client).await {
                if matches!(err, RegistryError::ShaMismatch { .. }) {
                    alert_corrupt(entry, &err);
                }
                return Err(err);
            }
            report.downloaded += 1;
        }
    }
    Ok(report)
}

/// The alert half of "corrupt refuses start + alert": a structured
/// error log naming the model and both hashes. There is no
/// ops-alerting pipeline yet (the mailer sends user mail, not ops
/// alerts), so the structured log + the worker's non-zero exit IS
/// the alert — recorded in ADR-0097.
fn alert_corrupt(entry: &ModelEntry, err: &RegistryError) {
    if let RegistryError::ShaMismatch { path, actual, .. } = err {
        tracing::error!(
            model_id = %entry.model_id,
            path = %path.display(),
            expected_sha256 = %entry.sha256,
            actual_sha256 = %actual,
            "corrupt model refused at boot — sha256 mismatch, start refused"
        );
    }
}

/// Download one missing model: stream the response body to a temp
/// file next to its final path, hashing incrementally (never held
/// in memory), then verify the hash and atomically rename into
/// place. Any failure removes the temp file and leaves no model
/// file behind.
async fn download_model(
    models_dir: &Path,
    entry: &ModelEntry,
    client: &reqwest::Client,
) -> Result<(), RegistryError> {
    let temp_path = models_dir.join(format!("{}.download", entry.file));
    let final_path = models_dir.join(&entry.file);
    match download_to_temp(entry, client, &temp_path).await {
        Ok(actual) => {
            if actual != entry.sha256 {
                let _ = tokio::fs::remove_file(&temp_path).await;
                return Err(RegistryError::ShaMismatch {
                    model_id: entry.model_id.clone(),
                    path: final_path,
                    expected: entry.sha256.clone(),
                    actual,
                });
            }
            tokio::fs::rename(&temp_path, &final_path)
                .await
                .map_err(|err| RegistryError::Io {
                    path: final_path.clone(),
                    source: err,
                })?;
            Ok(())
        }
        Err(err) => {
            let _ = tokio::fs::remove_file(&temp_path).await;
            Err(err)
        }
    }
}

/// Fetch `source_url` and stream it to `temp_path`, returning the
/// lowercase hex sha256 of exactly the bytes written. The byte cap
/// ([`MAX_MODEL_DOWNLOAD_BYTES`]) aborts a runaway download.
async fn download_to_temp(
    entry: &ModelEntry,
    client: &reqwest::Client,
    temp_path: &Path,
) -> Result<String, RegistryError> {
    let download_err = |reason: String| RegistryError::Download {
        model_id: entry.model_id.clone(),
        source_url: entry.source_url.clone(),
        reason,
    };
    let mut response = client
        .get(&entry.source_url)
        .send()
        .await
        .map_err(|err| download_err(err.to_string()))?;
    response = response
        .error_for_status()
        .map_err(|err| download_err(err.to_string()))?;
    let mut file = tokio::fs::File::create(temp_path)
        .await
        .map_err(|err| RegistryError::Io {
            path: temp_path.to_path_buf(),
            source: err,
        })?;
    let mut hasher = Sha256::new();
    let mut written: u64 = 0;
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|err| download_err(err.to_string()))?
    {
        written += chunk.len() as u64;
        if written > MAX_MODEL_DOWNLOAD_BYTES {
            return Err(RegistryError::DownloadTooLarge {
                model_id: entry.model_id.clone(),
                limit: MAX_MODEL_DOWNLOAD_BYTES,
            });
        }
        hasher.update(&chunk);
        file.write_all(&chunk)
            .await
            .map_err(|err| RegistryError::Io {
                path: temp_path.to_path_buf(),
                source: err,
            })?;
    }
    file.flush().await.map_err(|err| RegistryError::Io {
        path: temp_path.to_path_buf(),
        source: err,
    })?;
    // Lowercase hex, the checksum.rs spelling (its hex_encode is
    // private; GenericArray has no LowerHex impl).
    let digest = hasher.finalize();
    let mut actual = String::with_capacity(64);
    for b in digest {
        actual.push_str(&format!("{b:02x}"));
    }
    Ok(actual)
}

/// Health probe for the `/readyz` models component (P0-066,
/// FR-X-02; made REAL in P2-035, ADR-0098): the registry state.
/// A missing manifest is an empty registry (healthy — a fresh
/// volume has no manifest yet, P2-034). An empty registry is ok —
/// the detail says so plainly. With entries, every registered
/// file must exist on disk with a matching streaming sha256;
/// a missing or corrupt entry is unhealthy (the worker boot
/// refuses start in the same case — this probe is the readyz
/// mirror of that gate). The latency is the real cost of the
/// reads/hashes, not a faked number.
///
/// NOTE (ADR-0098 §6): compose mounts the models volume only
/// into the WORKER today, so the API's default `./models` usually
/// has no manifest and reports healthy-empty; the worker boot
/// remains the enforcement point. This probe fires whenever
/// `PF_ENGINE_MODELS_DIR` points at a dir with a manifest.
pub async fn models_health(models_dir: impl AsRef<Path>) -> ComponentHealth {
    let started = std::time::Instant::now();
    let models_dir = models_dir.as_ref();
    let (ok, detail) = match RegistryManifest::load(models_dir) {
        Err(err) => (false, format!("registry unreadable: {err}")),
        Ok(manifest) if manifest.models.is_empty() => (
            true,
            "no models registered — none required until Phase 2".to_string(),
        ),
        Ok(manifest) => {
            let mut bad: Option<String> = None;
            for entry in &manifest.models {
                if let Err(err) = verify_entry(models_dir, entry).await {
                    bad = Some(format!("model {} unhealthy: {err}", entry.model_id));
                    break;
                }
            }
            match bad {
                Some(detail) => (false, detail),
                None => (true, format!("{} model(s) verified", manifest.models.len())),
            }
        }
    };
    ComponentHealth::timed("models", ok, detail, started)
}

#[cfg(test)]
mod tests {
    use super::*;
    use detag_core::checksum::sha256_hex;
    use std::str::FromStr;

    /// A scratch models dir under the temp dir, unique per test —
    /// the tests run in parallel in one process, so a shared dir
    /// would let one test's file leak into another's assertions.
    fn scratch_dir(name: &str) -> std::path::PathBuf {
        let dir =
            std::env::temp_dir().join(format!("detag-registry-test-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create scratch models dir");
        dir
    }

    /// An entry for `content`, with the pinned sha256 measured from
    /// the bytes — the honest way to build a test entry (never a
    /// hardcoded hash).
    fn entry(model_id: &str, file: &str, content: &[u8]) -> ModelEntry {
        ModelEntry {
            model_id: model_id.to_string(),
            file: file.to_string(),
            sha256: sha256_hex(content),
            license: "Apache-2.0".to_string(),
            source_url: "https://example.invalid/models/dbnet.onnx".to_string(),
        }
    }

    /// Serialize a manifest the way the committed file is written.
    fn manifest_json(models: &[ModelEntry]) -> String {
        serde_json::to_string(&RegistryManifest {
            registry_version: 1,
            models: models.to_vec(),
        })
        .expect("serialize test manifest")
    }

    /// A reqwest client that never touches a proxy: the download
    /// tests serve from 127.0.0.1, and a proxy hop would fail them
    /// for environmental reasons, not code ones.
    fn test_client() -> reqwest::Client {
        reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("test client")
    }

    /// A one-shot local HTTP server: binds 127.0.0.1:0, serves one
    /// response (status + body) to the first request, then stops.
    /// Returns the base URL (no trailing slash). The listener is
    /// already bound when this returns, so the server is listening
    /// before any caller GETs from it.
    async fn serve_once(status: u16, body: Vec<u8>) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind test server");
        let addr = listener.local_addr().expect("test server addr");
        tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            if let Ok((mut socket, _)) = listener.accept().await {
                let mut buf = [0u8; 4096];
                // One read is enough for a small GET's headers.
                let _ = socket.read(&mut buf).await;
                let reason = match status {
                    200 => "OK",
                    404 => "Not Found",
                    _ => "Error",
                };
                let header = format!(
                    "HTTP/1.1 {status} {reason}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = socket.write_all(header.as_bytes()).await;
                let _ = socket.write_all(&body).await;
            }
        });
        format!("http://{addr}")
    }

    #[tokio::test]
    async fn empty_registry_is_ok_but_honest() {
        let dir = scratch_dir("health-empty");
        let health = models_health(&dir).await;
        assert_eq!(health.name, "models");
        assert!(health.ok, "no model is required in Phase 0: {health:?}");
        assert!(
            health.detail.contains("Phase 2"),
            "detail must say this is a Phase 0 state: {}",
            health.detail
        );
        // P0-066: every component reports its probe latency.
        assert!(
            health.latency_ms < 2000,
            "registry read must be fast: {health:?}"
        );
    }

    #[tokio::test]
    async fn health_verifies_a_present_model_and_fails_a_missing_one() {
        // One entry, file present with the right hash: ok.
        let dir = scratch_dir("health-present");
        std::fs::create_dir_all(&dir).expect("scratch dir");
        let content = b"fake model bytes";
        std::fs::write(dir.join("m.onnx"), content).expect("write model");
        let manifest = RegistryManifest {
            registry_version: 1,
            models: vec![ModelEntry {
                model_id: "test-model".to_string(),
                file: "m.onnx".to_string(),
                sha256: sha256_hex(content),
                license: "Apache-2.0".to_string(),
                source_url: "https://example.invalid/m.onnx".to_string(),
            }],
        };
        std::fs::write(
            dir.join(REGISTRY_FILE),
            serde_json::to_string(&manifest).expect("manifest json"),
        )
        .expect("write manifest");
        let health = models_health(&dir).await;
        assert!(health.ok, "present + matching model must be ok: {health:?}");
        assert!(
            health.detail.contains("1 model(s) verified"),
            "{}",
            health.detail
        );
        // Same manifest, file deleted: unhealthy, naming the model.
        std::fs::remove_file(dir.join("m.onnx")).expect("remove model");
        let health = models_health(&dir).await;
        assert!(!health.ok, "missing model must be unhealthy: {health:?}");
        assert!(health.detail.contains("test-model"), "{}", health.detail);
    }

    #[tokio::test]
    async fn empty_registry_verifies_without_touching_the_filesystem() {
        // The models dir does not even exist — with no required
        // models that must still be Ok(0, 0), so a worker boots fine
        // with no ./models directory at all.
        let missing_dir =
            std::env::temp_dir().join(format!("detag-registry-absent-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&missing_dir);
        let report = ensure_models(&missing_dir, &RegistryManifest::empty())
            .await
            .expect("empty registry ensures");
        assert_eq!(report.verified, 0);
        assert_eq!(report.downloaded, 0);
        assert!(
            !missing_dir.exists(),
            "an empty registry must not create the models dir"
        );
    }

    #[tokio::test]
    async fn matching_sha256_verifies() {
        let dir = scratch_dir("matching");
        let content = b"fake model bytes";
        std::fs::write(dir.join("lama.onnx"), content).expect("write model file");
        let entry = entry("lama", "lama.onnx", content);
        assert_eq!(verify_models(&dir, &[entry]).await, Ok(1));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn wrong_sha256_fails_naming_the_model() {
        let dir = scratch_dir("wrong-sha");
        std::fs::write(dir.join("lama.onnx"), b"tampered").expect("write model file");
        let entry = ModelEntry {
            model_id: "lama".to_string(),
            file: "lama.onnx".to_string(),
            sha256: "0000000000000000000000000000000000000000000000000000000000000000".to_string(),
            license: "Apache-2.0".to_string(),
            source_url: "https://example.invalid/models/lama.onnx".to_string(),
        };
        let err = verify_models(&dir, &[entry])
            .await
            .expect_err("tampered model must fail");
        assert!(err.contains("lama"), "error must name the model: {err}");
        assert!(err.contains("mismatch"), "error must say mismatch: {err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn missing_file_fails_naming_the_model() {
        let dir = scratch_dir("missing");
        let entry = ModelEntry {
            model_id: "lama".to_string(),
            file: "lama.onnx".to_string(),
            sha256: "0000000000000000000000000000000000000000000000000000000000000000".to_string(),
            license: "Apache-2.0".to_string(),
            source_url: "https://example.invalid/models/lama.onnx".to_string(),
        };
        let err = verify_models(&dir, &[entry])
            .await
            .expect_err("missing model must fail");
        assert!(err.contains("lama"), "error must name the model: {err}");
        assert!(err.contains("missing"), "error must say missing: {err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    // --- Manifest parsing + validation (P2-034) ---

    #[test]
    fn manifest_parses_and_validates() {
        let text = manifest_json(&[entry("dbnet-det-v1", "dbnet.onnx", b"model")]);
        let manifest = RegistryManifest::from_str(&text).expect("valid manifest parses");
        assert_eq!(manifest.registry_version, 1);
        assert_eq!(manifest.models.len(), 1);
        assert_eq!(manifest.models[0].model_id, "dbnet-det-v1");
        assert_eq!(manifest.models[0].license, "Apache-2.0");
        assert_eq!(
            manifest.models[0].source_url,
            "https://example.invalid/models/dbnet.onnx"
        );
    }

    #[test]
    fn manifest_rejects_unknown_fields() {
        // Unknown keys are a typo tripwire: a misspelled field must
        // fail loudly instead of being silently ignored.
        let text = r#"{"registry_version":1,"models":[{"model_id":"dbnet","file":"dbnet.onnx","sha256":"0000000000000000000000000000000000000000000000000000000000000000","license":"Apache-2.0","source_url":"https://example.invalid/m","sha512":"abc"}]}"#;
        let err = RegistryManifest::from_str(text).expect_err("unknown field must fail");
        assert!(
            matches!(err, RegistryError::Parse(_)),
            "unknown field is a parse error: {err}"
        );
        let text = r#"{"registry_version":1,"models":[],"comment":"hi"}"#;
        assert!(
            RegistryManifest::from_str(text).is_err(),
            "unknown top-level field must fail"
        );
    }

    #[test]
    fn manifest_rejects_bad_version() {
        let text = r#"{"registry_version":2,"models":[]}"#;
        let err = RegistryManifest::from_str(text).expect_err("version 2 must fail");
        assert!(
            matches!(err, RegistryError::Invalid(_)),
            "bad version is an Invalid error: {err}"
        );
    }

    #[test]
    fn manifest_rejects_duplicate_model_id() {
        let text = manifest_json(&[
            entry("dbnet", "a.onnx", b"a"),
            entry("dbnet", "b.onnx", b"b"),
        ]);
        assert!(
            RegistryManifest::from_str(&text).is_err(),
            "duplicate model_id must fail"
        );
    }

    #[test]
    fn manifest_rejects_bad_sha256() {
        for bad in [
            "abc",                                                              // too short
            "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA", // uppercase
            "zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz", // non-hex
        ] {
            let text = format!(
                r#"{{"registry_version":1,"models":[{{"model_id":"dbnet","file":"dbnet.onnx","sha256":"{bad}","license":"Apache-2.0","source_url":"https://example.invalid/m"}}]}}"#
            );
            assert!(
                RegistryManifest::from_str(&text).is_err(),
                "bad sha256 must fail: {bad}"
            );
        }
    }

    #[test]
    fn manifest_rejects_path_traversal() {
        for bad in ["../evil.onnx", "sub/dbnet.onnx", "/abs/dbnet.onnx", ""] {
            let text = format!(
                r#"{{"registry_version":1,"models":[{{"model_id":"dbnet","file":"{bad}","sha256":"0000000000000000000000000000000000000000000000000000000000000000","license":"Apache-2.0","source_url":"https://example.invalid/m"}}]}}"#
            );
            assert!(
                RegistryManifest::from_str(&text).is_err(),
                "unsafe file name must fail: {bad:?}"
            );
        }
    }

    #[test]
    fn manifest_rejects_bad_source_url_and_empty_license() {
        let mut bad = entry("dbnet", "dbnet.onnx", b"m");
        bad.source_url = "ftp://example.invalid/m".to_string();
        assert!(
            RegistryManifest::from_str(&manifest_json(&[bad])).is_err(),
            "non-http(s) source_url must fail"
        );
        let mut bad = entry("dbnet", "dbnet.onnx", b"m");
        bad.source_url = "not a url".to_string();
        assert!(
            RegistryManifest::from_str(&manifest_json(&[bad])).is_err(),
            "unparsable source_url must fail"
        );
        let mut bad = entry("dbnet", "dbnet.onnx", b"m");
        bad.license = String::new();
        assert!(
            RegistryManifest::from_str(&manifest_json(&[bad])).is_err(),
            "empty license must fail"
        );
    }

    #[test]
    fn load_missing_manifest_is_empty_registry() {
        let dir =
            std::env::temp_dir().join(format!("detag-registry-nofile-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let manifest = RegistryManifest::load(&dir).expect("missing manifest loads empty");
        assert_eq!(manifest.registry_version, 1);
        assert!(manifest.models.is_empty());
    }

    #[test]
    fn load_reads_a_manifest_from_disk() {
        let dir = scratch_dir("load-disk");
        std::fs::write(
            dir.join("registry.json"),
            manifest_json(&[entry("dbnet", "dbnet.onnx", b"m")]),
        )
        .expect("write manifest");
        let manifest = RegistryManifest::load(&dir).expect("manifest loads from disk");
        assert_eq!(manifest.models.len(), 1);
        assert_eq!(manifest.models[0].model_id, "dbnet");
        let _ = std::fs::remove_dir_all(&dir);
    }

    // --- ensure: verify / download / refuse (P2-034 AC) ---

    /// The AC: a corrupt model refuses start. `ensure_models` must
    /// error naming the model, and the corrupt bytes must be left
    /// exactly as found — never silently re-downloaded or deleted.
    #[tokio::test]
    async fn corrupt_model_refuses_start() {
        let dir = scratch_dir("corrupt-refusal");
        let content = b"tampered bytes, not the pinned model";
        std::fs::write(dir.join("dbnet.onnx"), content).expect("write corrupt model");
        let manifest = RegistryManifest {
            registry_version: 1,
            models: vec![entry("dbnet-det-v1", "dbnet.onnx", b"the real model bytes")],
        };
        let err = ensure_models_with_client(&dir, &manifest, &test_client())
            .await
            .expect_err("corrupt model must refuse start");
        assert!(
            matches!(err, RegistryError::ShaMismatch { .. }),
            "corrupt model is a ShaMismatch error: {err}"
        );
        assert!(
            err.to_string().contains("dbnet-det-v1"),
            "error names model: {err}"
        );
        assert!(
            err.to_string().contains("mismatch"),
            "error says mismatch: {err}"
        );
        assert_eq!(
            std::fs::read(dir.join("dbnet.onnx")).expect("read back"),
            content,
            "corrupt bytes are left untouched"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn matching_model_verifies_without_downloading() {
        // source_url points at a closed port: any download attempt
        // would fail, so a green result proves no download happened.
        let dir = scratch_dir("verify-no-download");
        let content = b"real model bytes";
        std::fs::write(dir.join("dbnet.onnx"), content).expect("write model file");
        let mut e = entry("dbnet-det-v1", "dbnet.onnx", content);
        e.source_url = "http://127.0.0.1:1/dbnet.onnx".to_string();
        let manifest = RegistryManifest {
            registry_version: 1,
            models: vec![e],
        };
        let report = ensure_models_with_client(&dir, &manifest, &test_client())
            .await
            .expect("matching model ensures");
        assert_eq!(report.verified, 1);
        assert_eq!(report.downloaded, 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn missing_model_downloads_and_verifies() {
        let dir = scratch_dir("download-ok");
        let content = b"freshly downloaded model bytes";
        let base = serve_once(200, content.to_vec()).await;
        let mut e = entry("dbnet-det-v1", "dbnet.onnx", content);
        e.source_url = format!("{base}/dbnet.onnx");
        let manifest = RegistryManifest {
            registry_version: 1,
            models: vec![e],
        };
        let report = ensure_models_with_client(&dir, &manifest, &test_client())
            .await
            .expect("missing model downloads");
        assert_eq!(report.verified, 0);
        assert_eq!(report.downloaded, 1);
        assert_eq!(
            std::fs::read(dir.join("dbnet.onnx")).expect("read downloaded model"),
            content
        );
        assert!(
            !dir.join("dbnet.onnx.download").exists(),
            "temp file must be renamed away"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn downloaded_wrong_bytes_refuse_start() {
        let dir = scratch_dir("download-corrupt");
        let base = serve_once(200, b"bytes the server sent, not the pinned model".to_vec()).await;
        let mut e = entry("dbnet-det-v1", "dbnet.onnx", b"the pinned model bytes");
        e.source_url = format!("{base}/dbnet.onnx");
        let manifest = RegistryManifest {
            registry_version: 1,
            models: vec![e],
        };
        let err = ensure_models_with_client(&dir, &manifest, &test_client())
            .await
            .expect_err("wrong downloaded bytes must refuse start");
        assert!(
            matches!(err, RegistryError::ShaMismatch { .. }),
            "wrong download is a ShaMismatch error: {err}"
        );
        assert!(
            !dir.join("dbnet.onnx").exists(),
            "a failed download must not leave a model file"
        );
        assert!(
            !dir.join("dbnet.onnx.download").exists(),
            "a failed download must clean up its temp file"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn download_http_error_refuses_start() {
        let dir = scratch_dir("download-404");
        let base = serve_once(404, b"not found".to_vec()).await;
        let mut e = entry("dbnet-det-v1", "dbnet.onnx", b"the pinned model bytes");
        e.source_url = format!("{base}/dbnet.onnx");
        let manifest = RegistryManifest {
            registry_version: 1,
            models: vec![e],
        };
        let err = ensure_models_with_client(&dir, &manifest, &test_client())
            .await
            .expect_err("a 404 download must refuse start");
        assert!(
            matches!(err, RegistryError::Download { .. }),
            "a 404 is a Download error: {err}"
        );
        assert!(
            !dir.join("dbnet.onnx").exists(),
            "a failed download must not leave a model file"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn download_unreachable_host_refuses_start() {
        let dir = scratch_dir("download-unreachable");
        let mut e = entry("dbnet-det-v1", "dbnet.onnx", b"the pinned model bytes");
        e.source_url = "http://127.0.0.1:1/dbnet.onnx".to_string();
        let manifest = RegistryManifest {
            registry_version: 1,
            models: vec![e],
        };
        let err = ensure_models_with_client(&dir, &manifest, &test_client())
            .await
            .expect_err("an unreachable host must refuse start");
        assert!(
            matches!(err, RegistryError::Download { .. }),
            "an unreachable host is a Download error: {err}"
        );
        assert!(!dir.join("dbnet.onnx").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
