//! ONNX Runtime bootstrap (P2-033, ADR-0096, FR-D-02).
//!
//! The text-model runtime (DBNet-class detectors land in P2-035 on top
//! of this): an [`OrtRuntime`] shares one process-wide ort
//! [`Environment`] (see [`shared_environment`]) and owns a small
//! pool of [`Session`]s built from a single model file, all sharing the
//! same session options (intra-op threads, CPU arena, optimization
//! level). Sessions are checked out with [`OrtRuntime::acquire`] and
//! returned on drop, so concurrent inferences never share one session
//! object even though `Session` itself is `Send + Sync`.
//!
//! CPU is the default supported path (P2-055, ADR-0117). CUDA needs
//! BOTH halves of the flag: the opt-in `gpu` cargo feature (which
//! compiles ort's CUDA execution provider in — and swaps the
//! downloaded ONNX Runtime binaries for the GPU build, so it must
//! never be a default) AND `PF_ENGINE_GPU > 0` at runtime
//! (`Settings::feature_flags().gpu`). A runtime GPU request on a
//! build without the feature FAILS CLOSED with a typed
//! [`OrtError::GpuUnavailable`], never a silent CPU fallback; with
//! the feature, the CUDA provider is registered with
//! `error_on_failure`, so a GPU host whose CUDA stack is broken
//! also fails at session build instead of quietly running CPU. The
//! session pool is the warm pool: every session is built eagerly
//! in [`OrtRuntime::new`], so CUDA context/graph setup is paid at
//! boot, not on the first job.
//!
//! The ONNX Runtime dylibs come from the `ort` crate's
//! `download-binaries` feature on machines that reach the pyke CDN.
//! On this VM the CDN is Cloudflare-blocked for the egress IP and
//! `microsoft/onnxruntime` is proxy-404, so local builds use the
//! official PyPI `onnxruntime==1.31.0` wheel instead (exact match for
//! ort 2.0.0-rc.15): see `scripts/ort_lib_setup.sh` and ADR-0096 §5.
//! CI needs nothing special — GitHub Actions reaches the CDN directly.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, OnceLock};

use detag_core::config::Settings;
use ort::session::{builder::GraphOptimizationLevel, Session};
use thiserror::Error;

/// Failures of the ort runtime bootstrap.
#[derive(Debug, Error)]
pub enum OrtError {
    /// The model file does not exist (checked before any session
    /// is built, so a typo fails fast instead of mid-pool).
    #[error("ort model file missing: {path}")]
    ModelMissing {
        /// The path that was passed to [`OrtRuntime::new`].
        path: PathBuf,
    },
    /// ort failed to build a session (bad model bytes, provider
    /// registration failure, missing dylibs).
    #[error("ort session build failed: {0}")]
    SessionBuild(#[from] ort::Error),
    /// GPU was requested (`PF_ENGINE_GPU > 0`) but this build has no
    /// CUDA execution provider compiled in. Fail-closed: run CPU-only
    /// (`PF_ENGINE_GPU=0`) or build with `--features gpu` on a GPU
    /// host (P2-055, ADR-0117).
    #[error("GPU requested (PF_ENGINE_GPU > 0) but no CUDA execution provider is compiled in; build with --features gpu on a GPU host, or set PF_ENGINE_GPU=0")]
    GpuUnavailable,
    /// The [`OrtConfig`] itself is out of range (threads > 32,
    /// pool size outside 1..=16). `Settings::validate` rejects
    /// these at boot; this is the defense for hand-built configs.
    #[error("invalid ort config: {0}")]
    InvalidConfig(String),
}

impl From<ort::Error<ort::session::builder::SessionBuilder>> for OrtError {
    /// Builder calls return `Error<SessionBuilder>` (ort's error is
    /// generic over the ok-type); ort converts that into the plain
    /// `Error<()>` — reuse the conversion, then wrap as a build
    /// failure. Without this, `?` on `with_*` calls cannot convert.
    fn from(err: ort::Error<ort::session::builder::SessionBuilder>) -> Self {
        OrtError::SessionBuild(ort::Error::from(err))
    }
}

/// Which execution provider a runtime's sessions run on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExecutionProviderKind {
    /// The default supported path (ADR-0093/ADR-0117).
    Cpu,
    /// NVIDIA CUDA, opt-in via the `gpu` cargo feature +
    /// `PF_ENGINE_GPU > 0`.
    Cuda,
}

impl ExecutionProviderKind {
    /// Stable lowercase name for logs/metrics.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Cpu => "cpu",
            Self::Cuda => "cuda",
        }
    }
}

/// Whether the CUDA execution provider is compiled into this build
/// (the opt-in `gpu` cargo feature, P2-055).
pub const CUDA_COMPILED: bool = cfg!(feature = "gpu");

/// Decide the provider from the two halves of the GPU flag.
/// CPU unless GPU was requested; a GPU request without the
/// compiled-in CUDA provider fails closed — never a silent CPU
/// fallback (the operator asked for GPU and must learn they did
/// not get it).
pub fn select_provider(
    gpu_requested: bool,
    cuda_compiled: bool,
) -> Result<ExecutionProviderKind, OrtError> {
    match (gpu_requested, cuda_compiled) {
        (false, _) => Ok(ExecutionProviderKind::Cpu),
        (true, true) => Ok(ExecutionProviderKind::Cuda),
        (true, false) => Err(OrtError::GpuUnavailable),
    }
}

/// Session options for [`OrtRuntime`], from [`Settings`].
///
/// `threads` is the CONFIG value: 0 means auto (available
/// parallelism, clamped 1..=32) — see [`OrtConfig::resolved_threads`].
/// `gpu` comes from `PF_ENGINE_GPU > 0` (`Settings::feature_flags().gpu`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OrtConfig {
    /// Intra-op threads per session. 0 = auto.
    pub threads: usize,
    /// Whether the CPU arena allocator is on.
    pub arena: bool,
    /// Whether CUDA was requested (`PF_ENGINE_GPU > 0`).
    pub gpu: bool,
    /// How many sessions the pool holds.
    pub pool_size: usize,
}

/// Maximum intra-op threads (ADR-0096): above this, threads only add
/// scheduling overhead on the 1.5-CPU build VM and the 4-vCPU target.
pub const ORT_THREADS_MAX: usize = 32;

/// Maximum session pool size (ADR-0096): each session holds the whole
/// model in memory, so the pool stays small by design.
pub const ORT_POOL_SIZE_MAX: usize = 16;

impl OrtConfig {
    /// Build from [`Settings`]: `PF_ENGINE_ORT_THREADS` /
    /// `PF_ENGINE_ORT_ARENA` / `PF_ENGINE_ORT_POOL_SIZE` plus the
    /// derived `gpu` flag. Validates the ranges `Settings::validate`
    /// enforces at boot, so a hand-mutated `Settings` still fails
    /// here instead of building a bad pool.
    pub fn from_settings(settings: &Settings) -> Result<Self, OrtError> {
        let config = Self {
            threads: settings.engine_ort_threads,
            arena: settings.engine_ort_arena,
            gpu: settings.feature_flags().gpu,
            pool_size: settings.engine_ort_pool_size,
        };
        config.validate()?;
        Ok(config)
    }

    /// Range-check the config. `threads == 0` (auto) is valid.
    pub fn validate(&self) -> Result<(), OrtError> {
        if self.threads > ORT_THREADS_MAX {
            return Err(OrtError::InvalidConfig(format!(
                "threads must be 0 (auto) or 1..={ORT_THREADS_MAX}, got {}",
                self.threads
            )));
        }
        if self.pool_size == 0 || self.pool_size > ORT_POOL_SIZE_MAX {
            return Err(OrtError::InvalidConfig(format!(
                "pool_size must be 1..={ORT_POOL_SIZE_MAX}, got {}",
                self.pool_size
            )));
        }
        Ok(())
    }

    /// The intra-op thread count a session is actually built with:
    /// the configured value, or available parallelism (clamped
    /// 1..=32) when the config says auto (0). Falls back to 2 if
    /// the parallelism query fails (it cannot fail on Linux, but
    /// a bootstrap must not die on a query error).
    pub fn resolved_threads(&self) -> usize {
        if self.threads != 0 {
            return self.threads;
        }
        std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(2)
            .clamp(1, ORT_THREADS_MAX)
    }

    /// The provider this config selects on this build
    /// ([`select_provider`] with [`CUDA_COMPILED`]).
    pub fn provider(&self) -> Result<ExecutionProviderKind, OrtError> {
        select_provider(self.gpu, CUDA_COMPILED)
    }
}

/// A checked-out session. Derefs to [`Session`]; dropping it returns
/// the session to the pool (and wakes one waiter, if any).
pub struct OrtSessionGuard<'a> {
    runtime: &'a OrtRuntime,
    session: Option<Session>,
}

impl std::ops::Deref for OrtSessionGuard<'_> {
    type Target = Session;

    fn deref(&self) -> &Session {
        self.session.as_ref().expect("guard always holds a session")
    }
}

impl std::ops::DerefMut for OrtSessionGuard<'_> {
    fn deref_mut(&mut self) -> &mut Session {
        self.session.as_mut().expect("guard always holds a session")
    }
}

impl Drop for OrtSessionGuard<'_> {
    fn drop(&mut self) {
        if let Some(session) = self.session.take() {
            let mut pool = self.runtime.pool.lock().unwrap_or_else(|e| e.into_inner());
            pool.push_back(session);
            self.runtime.available.notify_one();
        }
    }
}

/// The ort runtime: one environment plus a pool of sessions built
/// from one model file with one shared option set.
pub struct OrtRuntime {
    config: OrtConfig,
    provider: ExecutionProviderKind,
    model_path: PathBuf,
    /// The model version read from the first session's metadata at
    /// init (`None` when the model carries no version — logged, not
    /// fatal; P2-034's registry pins versions, P2-033 only reports).
    model_version: Option<i64>,
    /// Kept alive for the pool's lifetime: sessions borrow it.
    /// Shared process-wide (see [`shared_environment`]) — ort allows
    /// exactly one `Environment` per process, so a second
    /// [`OrtRuntime`] must reuse it, not build another.
    _environment: Arc<ort::environment::Environment>,
    pool: Mutex<VecDeque<Session>>,
    available: Condvar,
}

/// The one ort [`Environment`] for this process (FLAKY-012, strike nineteen).
///
/// ort allows exactly one environment per process: a second
/// `ort::init()...build()` while one lives fails with "only one
/// environment is allowed per process". Every [`OrtRuntime`] (text
/// detector, LaMa inpainter, tile engine — and, in production, the
/// facade holding both at once) must therefore share this one
/// environment instead of each building its own. Before this, two
/// tests in one binary each building a runtime raced: whichever
/// built second died (P2-046 verify attempt 3,
/// `factory_flag_switch_works` vs `detector_runs_real_model_when_present`;
/// the same race lurked in the `ort_runtime` and `inpaint` test
/// binaries, which passed attempt 3 by luck).
///
/// The build is guarded by a mutex so two threads racing the first
/// `new` cannot both build (one would fail against the other's
/// live environment); a failed build caches nothing, so a later
/// call retries instead of poisoning the process.
fn shared_environment() -> Result<Arc<ort::environment::Environment>, OrtError> {
    static ENVIRONMENT: OnceLock<Arc<ort::environment::Environment>> = OnceLock::new();
    static INIT_LOCK: Mutex<()> = Mutex::new(());
    if let Some(environment) = ENVIRONMENT.get() {
        return Ok(Arc::clone(environment));
    }
    let _guard = INIT_LOCK.lock().unwrap_or_else(|err| err.into_inner());
    if let Some(environment) = ENVIRONMENT.get() {
        return Ok(Arc::clone(environment));
    }
    let environment = Arc::new(ort::init().with_name("detag-engine").build()?);
    let _ = ENVIRONMENT.set(Arc::clone(&environment));
    Ok(environment)
}

impl OrtRuntime {
    /// Build the runtime: validate the config, select the provider
    /// (fail closed on a GPU request this build cannot serve),
    /// check the model file exists, then build `config.pool_size`
    /// sessions from it with the shared options (threads, CPU
    /// arena, `Level1` optimization, selected provider) — eagerly,
    /// so the pool is warm before the first job. Logs the model
    /// version + provider at init (the P2-033 AC).
    pub fn new(config: OrtConfig, model_path: impl AsRef<Path>) -> Result<Self, OrtError> {
        config.validate()?;
        let provider = config.provider()?;
        let model_path = model_path.as_ref().to_path_buf();
        if !model_path.is_file() {
            return Err(OrtError::ModelMissing { path: model_path });
        }
        let environment = shared_environment()?;
        // CPU EP is always registered last: ops CUDA cannot run
        // still execute (ONNX Runtime partitions the graph), but
        // the CUDA registration itself is `error_on_failure` — a
        // broken CUDA stack fails session build, never a silent
        // all-CPU pool behind a GPU flag.
        let cpu_ep = ort::ep::CPU::default()
            .with_arena_allocator(config.arena)
            .build();
        let eps = match provider {
            ExecutionProviderKind::Cpu => vec![cpu_ep],
            ExecutionProviderKind::Cuda => {
                #[cfg(feature = "gpu")]
                {
                    vec![
                        ort::ep::CUDA::default()
                            .with_device_id(0)
                            .build()
                            .error_on_failure(),
                        cpu_ep,
                    ]
                }
                #[cfg(not(feature = "gpu"))]
                {
                    // Unreachable: select_provider already refused.
                    return Err(OrtError::GpuUnavailable);
                }
            }
        };
        let mut builder = Session::builder(&environment)?
            .with_intra_threads(config.resolved_threads())?
            .with_optimization_level(GraphOptimizationLevel::Level1)?
            .with_execution_providers(eps)?;
        let mut sessions = VecDeque::with_capacity(config.pool_size);
        for _ in 0..config.pool_size {
            sessions.push_back(builder.commit_from_file(&model_path)?);
        }
        // All sessions share the model file, so the first session's
        // metadata is the pool's: read it once, then drop the borrow
        // (metadata borrows the session — it must not outlive this).
        let model_version = {
            let meta = sessions[0].metadata()?;
            meta.version()
        };
        tracing::info!(
            model = %model_path.display(),
            model_version = ?model_version,
            threads = config.resolved_threads(),
            arena = config.arena,
            pool_size = config.pool_size,
            provider = provider.as_str(),
            "ort runtime initialized",
        );
        Ok(Self {
            config,
            provider,
            model_path,
            model_version,
            _environment: environment,
            pool: Mutex::new(sessions),
            available: Condvar::new(),
        })
    }

    /// The config this runtime was built with.
    pub fn config(&self) -> OrtConfig {
        self.config
    }

    /// The execution provider this pool's sessions run on.
    pub fn provider(&self) -> ExecutionProviderKind {
        self.provider
    }

    /// The model file the pool was built from.
    pub fn model_path(&self) -> &Path {
        &self.model_path
    }

    /// The model version from the model metadata at init (`None`
    /// when the model carries no version).
    pub fn model_version(&self) -> Option<i64> {
        self.model_version
    }

    /// How many sessions the pool holds in total.
    pub fn pool_size(&self) -> usize {
        self.config.pool_size
    }

    /// How many sessions are free right now (for tests/metrics —
    /// a snapshot, not a reservation).
    pub fn free_sessions(&self) -> usize {
        self.pool.lock().unwrap_or_else(|e| e.into_inner()).len()
    }

    /// Check a session out of the pool. Blocks until one is free
    /// (a dropped guard returns its session and wakes a waiter).
    /// The pool never hands the same session to two callers.
    pub fn acquire(&self) -> OrtSessionGuard<'_> {
        let mut pool = self.pool.lock().unwrap_or_else(|e| e.into_inner());
        while pool.is_empty() {
            pool = self.available.wait(pool).unwrap_or_else(|e| e.into_inner());
        }
        let session = pool.pop_front().expect("pool non-empty after wait");
        OrtSessionGuard {
            runtime: self,
            session: Some(session),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_config() -> OrtConfig {
        OrtConfig {
            threads: 2,
            arena: true,
            gpu: false,
            pool_size: 2,
        }
    }

    #[test]
    fn select_provider_covers_the_flag_matrix() {
        // No request: CPU, feature or not (CPU is the default
        // supported path even on a GPU build).
        assert_eq!(
            select_provider(false, false).expect("cpu"),
            ExecutionProviderKind::Cpu
        );
        assert_eq!(
            select_provider(false, true).expect("cpu"),
            ExecutionProviderKind::Cpu
        );
        // Both halves: CUDA.
        assert_eq!(
            select_provider(true, true).expect("cuda"),
            ExecutionProviderKind::Cuda
        );
        // Request without the compiled provider: fail closed.
        assert!(matches!(
            select_provider(true, false),
            Err(OrtError::GpuUnavailable)
        ));
        assert_eq!(ExecutionProviderKind::Cpu.as_str(), "cpu");
        assert_eq!(ExecutionProviderKind::Cuda.as_str(), "cuda");
        assert_eq!(CUDA_COMPILED, cfg!(feature = "gpu"));
    }

    #[cfg(not(feature = "gpu"))]
    #[test]
    fn gpu_request_fails_closed_without_touching_disk() {
        // GpuUnavailable must win over ModelMissing: the GPU check
        // runs before the model file is even looked at.
        let config = OrtConfig {
            gpu: true,
            ..test_config()
        };
        let err = match OrtRuntime::new(config, "/does/not/exist.onnx") {
            Err(err) => err,
            Ok(_) => panic!("gpu must fail"),
        };
        assert!(matches!(err, OrtError::GpuUnavailable), "got: {err}");
    }

    /// With the `gpu` feature compiled in, a GPU request passes
    /// provider selection and reaches the model-file check (the
    /// flag-gated smoke on a real GPU host is the integration
    /// test; this proves selection does not refuse).
    #[cfg(feature = "gpu")]
    #[test]
    fn gpu_request_passes_selection_with_feature() {
        let config = OrtConfig {
            gpu: true,
            ..test_config()
        };
        assert_eq!(
            config.provider().expect("cuda selected"),
            ExecutionProviderKind::Cuda
        );
        match OrtRuntime::new(config, "/does/not/exist.onnx") {
            Err(OrtError::ModelMissing { .. }) => {}
            Err(other) => panic!("expected ModelMissing, got: {other}"),
            Ok(_) => panic!("missing model must fail"),
        }
    }

    #[test]
    fn missing_model_file_is_reported() {
        let err = match OrtRuntime::new(test_config(), "/does/not/exist.onnx") {
            Err(err) => err,
            Ok(_) => panic!("missing model must fail"),
        };
        match err {
            OrtError::ModelMissing { path } => {
                assert_eq!(path, PathBuf::from("/does/not/exist.onnx"));
            }
            other => panic!("expected ModelMissing, got: {other}"),
        }
    }

    #[test]
    fn invalid_config_rejected() {
        // `expect_err` needs `Debug` on `OrtRuntime` (it cannot derive
        // it — `ort::Session` has none), so match explicitly.
        for config in [
            OrtConfig {
                threads: ORT_THREADS_MAX + 1,
                ..test_config()
            },
            OrtConfig {
                pool_size: 0,
                ..test_config()
            },
            OrtConfig {
                pool_size: ORT_POOL_SIZE_MAX + 1,
                ..test_config()
            },
        ] {
            let err = config.validate().expect_err("out of range must fail");
            assert!(matches!(err, OrtError::InvalidConfig(_)), "got: {err}");
            match OrtRuntime::new(config, "/does/not/exist.onnx") {
                Err(OrtError::InvalidConfig(_)) => {}
                Err(other) => panic!("expected InvalidConfig, got: {other}"),
                Ok(_) => panic!("invalid config must fail before disk"),
            }
        }
    }

    #[test]
    fn threads_auto_resolves_within_bounds() {
        let auto = OrtConfig {
            threads: 0,
            ..test_config()
        };
        let resolved = auto.resolved_threads();
        assert!((1..=ORT_THREADS_MAX).contains(&resolved), "got: {resolved}");
        let explicit = OrtConfig {
            threads: 4,
            ..test_config()
        };
        assert_eq!(explicit.resolved_threads(), 4);
    }

    #[test]
    fn from_settings_reads_env_values() {
        let settings = Settings {
            engine_ort_threads: 4,
            engine_ort_arena: false,
            engine_ort_pool_size: 3,
            engine_gpu: 0,
            ..Settings::default()
        };
        let config = OrtConfig::from_settings(&settings).expect("settings must map");
        assert_eq!(config.threads, 4);
        assert!(!config.arena);
        assert!(!config.gpu);
        assert_eq!(config.pool_size, 3);

        let settings = Settings {
            engine_gpu: 2,
            ..settings
        };
        let config = OrtConfig::from_settings(&settings).expect("gpu settings must map");
        assert!(config.gpu);

        let settings = Settings {
            engine_ort_pool_size: 0,
            ..settings
        };
        let err = OrtConfig::from_settings(&settings).expect_err("bad pool must fail");
        assert!(matches!(err, OrtError::InvalidConfig(_)), "got: {err}");
    }
}
