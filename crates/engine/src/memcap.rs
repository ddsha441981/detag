//! Per-job hard RSS cap — the P2-054 memory-cap path
//! (FR-D-02, FR-D-05, FR-D-06; ADR-0116).
//!
//! The estimate-based guards already in the tree cap what a job
//! is *expected* to allocate: the decode budget (P2-007,
//! [`crate::budget::DecodeBudget`]) and the tile engine's peak
//! estimate (P2-046, `TileEngineConfig::max_peak_bytes`). This
//! module is the measured backstop: a hard RSS budget per job,
//! checked against the process's CURRENT resident set
//! (`VmRSS`), so a job whose real footprint crosses the budget
//! fails fast as PF-4005 ([`MemoryCapError::Exceeded`]) instead
//! of growing until the kernel OOM-kills the worker — which
//! would take every other in-flight job down with it.
//!
//! # Why current RSS, not peak
//!
//! `VmHWM` (peak, [`crate::tile_engine::peak_rss_bytes`]) is
//! monotonic: one large job would poison the verdict for every
//! later job in the same process. The per-job verdict therefore
//! reads `VmRSS` at check time. The honest limit: RSS is a
//! process-wide number, so with concurrent jobs the cap is a
//! process budget shared by them — the facade (E2.8) owns
//! attributing a breach to the job that caused it; this module
//! only decides breach-or-not, fail-closed.
//!
//! # The number (ADR-0116)
//!
//! [`MemoryCap::DEFAULT_MAX_RSS_BYTES`] = 2 GiB. The P2-053
//! bench measured a 1026 MiB process peak for a 4K tiled run
//! (415 MiB after model load + the 4K f32 working set), so the
//! 1 GiB decode ceiling has ~0 headroom as a job cap; 2 GiB is
//! ~2x the measured peak, leaving room for the facade holding
//! the detector and inpainter sessions at once. Operators tune
//! it with `PF_ENGINE_JOB_RSS_CAP_MB` (default 2048).
//!
//! No caller yet: the engine facade (E2.8) wires
//! [`MemoryCap::check`] / [`run_capped`] around each job —
//! parse-only shape, no fake wiring, the P2-003–P2-006
//! precedent.

use detag_core::config::Settings;
use thiserror::Error;

/// A per-job hard RSS budget: the most resident bytes the
/// process may hold while running a job before the job fails
/// fast as PF-4005.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MemoryCap {
    /// Maximum current RSS in bytes.
    pub max_rss_bytes: u64,
}

impl MemoryCap {
    /// The default cap: 2 GiB (2,147,483,648 B) — ~2x the
    /// 1026 MiB peak the P2-053 bench measured for a 4K tiled
    /// run (ADR-0115/ADR-0116).
    pub const DEFAULT_MAX_RSS_BYTES: u64 = 2_147_483_648;

    /// A cap of `max_rss_bytes`. `0` rejects any measured RSS —
    /// fail-closed, the decode-budget precedent.
    pub const fn new(max_rss_bytes: u64) -> Self {
        Self { max_rss_bytes }
    }

    /// Build from [`Settings`]: `PF_ENGINE_JOB_RSS_CAP_MB`
    /// (MiB) converted to bytes, saturating.
    pub fn from_settings(settings: &Settings) -> Self {
        Self::new(settings.engine_job_rss_cap_mb.saturating_mul(1024 * 1024))
    }

    /// The verdict for a measured RSS: at or under the cap
    /// passes; over it fails as PF-4005 carrying both numbers,
    /// so the caller can report exactly what was refused.
    /// `None` (RSS unreadable — off-Linux, no `/proc`) fails
    /// CLOSED: a cap that cannot be measured cannot be proven
    /// respected.
    pub fn check_measured(&self, measured: Option<u64>) -> Result<(), MemoryCapError> {
        match measured {
            Some(rss) if rss <= self.max_rss_bytes => Ok(()),
            Some(rss) => Err(MemoryCapError::Exceeded {
                measured_bytes: rss,
                cap_bytes: self.max_rss_bytes,
            }),
            None => Err(MemoryCapError::Unmeasurable {
                cap_bytes: self.max_rss_bytes,
            }),
        }
    }

    /// Check the process's current RSS against the cap.
    pub fn check(&self) -> Result<(), MemoryCapError> {
        self.check_measured(current_rss_bytes())
    }
}

impl Default for MemoryCap {
    fn default() -> Self {
        Self::new(Self::DEFAULT_MAX_RSS_BYTES)
    }
}

/// Why a job was refused by the memory cap. Both variants map
/// to PF-4005 (`resource_budget_exceeded`, 500) at the facade.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum MemoryCapError {
    /// Current RSS is over the cap — fail fast, never OOM-kill.
    #[error("job RSS {measured_bytes} bytes exceeds the {cap_bytes} byte cap (PF-4005)")]
    Exceeded {
        /// Measured current RSS in bytes.
        measured_bytes: u64,
        /// The cap that was exceeded.
        cap_bytes: u64,
    },
    /// RSS could not be measured, so the cap cannot be proven
    /// respected — fail closed.
    #[error("job RSS unmeasurable; cannot prove the {cap_bytes} byte cap (PF-4005)")]
    Unmeasurable {
        /// The cap that could not be proven.
        cap_bytes: u64,
    },
}

impl MemoryCapError {
    /// The wire error code both variants map to.
    pub const fn code(&self) -> &'static str {
        "PF-4005"
    }
}

/// Run `job` under the cap: check before (a process already
/// over budget refuses new work) and after (a job that crossed
/// the cap mid-run fails even though it finished, so its
/// output is never shipped from an over-budget process).
/// The job's own error type is the caller's; a cap breach is
/// returned as the outer `Err`.
pub fn run_capped<T, E>(
    cap: &MemoryCap,
    job: impl FnOnce() -> Result<T, E>,
) -> Result<Result<T, E>, MemoryCapError> {
    cap.check()?;
    let out = job();
    cap.check()?;
    Ok(out)
}

/// The process's current RSS in bytes (Linux `VmRSS`), if
/// readable. `None` off-Linux or when `/proc/self/status` is
/// unreadable.
#[cfg(target_os = "linux")]
pub fn current_rss_bytes() -> Option<u64> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("VmRSS:") {
            let kb: u64 = rest.trim().trim_end_matches(" kB").parse().ok()?;
            return Some(kb * 1024);
        }
    }
    None
}

/// Off-Linux there is no `/proc/self/status` to read.
#[cfg(not(target_os = "linux"))]
pub fn current_rss_bytes() -> Option<u64> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_cap_is_two_gib() {
        assert_eq!(MemoryCap::default().max_rss_bytes, 2_147_483_648);
        // ~2x the P2-053 measured 4K peak (1026 MiB).
        const _: () = assert!(MemoryCap::DEFAULT_MAX_RSS_BYTES > 1026 * 1024 * 1024);
    }

    #[test]
    fn at_or_under_cap_passes() {
        let cap = MemoryCap::new(1000);
        assert_eq!(cap.check_measured(Some(0)), Ok(()));
        assert_eq!(cap.check_measured(Some(1000)), Ok(()));
    }

    #[test]
    fn over_cap_fails_fast_pf4005() {
        let cap = MemoryCap::new(1000);
        let err = cap.check_measured(Some(1001)).unwrap_err();
        assert_eq!(
            err,
            MemoryCapError::Exceeded {
                measured_bytes: 1001,
                cap_bytes: 1000
            }
        );
        assert_eq!(err.code(), "PF-4005");
    }

    #[test]
    fn unmeasurable_fails_closed() {
        let cap = MemoryCap::new(1000);
        let err = cap.check_measured(None).unwrap_err();
        assert_eq!(err, MemoryCapError::Unmeasurable { cap_bytes: 1000 });
        assert_eq!(err.code(), "PF-4005");
    }

    #[test]
    fn zero_cap_rejects_any_rss() {
        let cap = MemoryCap::new(0);
        assert!(cap.check_measured(Some(1)).is_err());
        assert_eq!(cap.check_measured(Some(0)), Ok(()));
    }

    #[test]
    fn from_settings_converts_mb() {
        let mut settings = Settings::default();
        assert_eq!(
            MemoryCap::from_settings(&settings).max_rss_bytes,
            MemoryCap::DEFAULT_MAX_RSS_BYTES
        );
        settings.engine_job_rss_cap_mb = 512;
        assert_eq!(
            MemoryCap::from_settings(&settings).max_rss_bytes,
            512 * 1024 * 1024
        );
    }

    /// Constrained-alloc test (the ticket AC): with a cap far
    /// below any real process RSS, a job that allocates is
    /// refused BEFORE it runs; with a generous cap the same
    /// allocating job runs and passes both checks.
    #[test]
    fn constrained_alloc_breach_fails_fast() {
        // 1-byte cap: any real process is already over it, so
        // the job must never run.
        let tiny = MemoryCap::new(1);
        let mut ran = false;
        let out: Result<Result<(), ()>, MemoryCapError> = run_capped(&tiny, || {
            ran = true;
            Ok(())
        });
        assert!(!ran, "job ran despite a breached cap");
        match out {
            Err(MemoryCapError::Exceeded { cap_bytes: 1, .. }) => {}
            other => panic!("expected Exceeded cap=1, got {other:?}"),
        }

        // Generous cap: allocate and touch 64 MiB inside the
        // job; both checks pass.
        let generous = MemoryCap::default();
        let out = run_capped(&generous, || {
            let mut buf = vec![0u8; 64 * 1024 * 1024];
            for chunk in buf.chunks_mut(4096) {
                chunk[0] = 1;
            }
            Ok::<usize, ()>(buf.iter().filter(|&&b| b == 1).count())
        });
        assert_eq!(out, Ok(Ok(16_384)));
    }

    #[test]
    fn current_rss_is_readable_on_linux() {
        #[cfg(target_os = "linux")]
        assert!(current_rss_bytes().is_some_and(|rss| rss > 0));
    }
}
