//! detag-engine::jobtemp — crash-safe per-job temp dirs (P2-088, ADR-0150, FR-D-06).
//!
//! Every engine job gets its own scratch directory,
//! `$root/detag-job-<uuid-v7>/`, so two jobs can never share — or
//! contaminate — each other's intermediate files (FR-D-06: identical
//! input + params + model version must give bit-identical output, and
//! a shared scratch dir is exactly how a stray file breaks that).
//!
//! Lifecycle:
//! * [`JobTempDir::new`] creates the dir (failing closed with
//!   [`JobTempError::DiskBudgetExceeded`] when the existing
//!   `detag-job-*` dirs already spend the disk budget — the guard runs
//!   *before* the new dir is created, so a full disk never gets a
//!   half-created job dir).
//! * [`Drop`] removes the dir recursively (best effort — a failed
//!   remove is ignored, never panics; the orphan sweep is the
//!   backstop).
//! * [`sweep_orphans`] is the boot sweep: it removes `detag-job-*`
//!   dirs older than a threshold (crashed jobs never ran their `Drop`)
//!   and leaves fresh dirs, non-`detag-job-*` entries, plain files and
//!   symlinks alone. The worker calls it at boot (Phase 3); the
//!   pipeline itself is in-memory today, so this module has no
//!   production caller yet — the sweep + guard are the deliverable,
//!   proven by tests, not by a stub call site.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use thiserror::Error;
use uuid::Uuid;

/// Prefix every job temp dir carries. The sweep only ever touches
/// entries whose file name starts with this.
pub const JOB_TEMP_PREFIX: &str = "detag-job-";

/// Default disk budget for all `detag-job-*` dirs under one root
/// (10 GiB). Jobs are images; a 4K RGBA intermediate is ~64 MiB, so
/// 10 GiB holds a generous backlog of concurrent jobs on a 150 GiB
/// disk while still failing closed long before the disk fills.
pub const DEFAULT_DISK_BUDGET_BYTES: u64 = 10 * 1024 * 1024 * 1024;

/// Default orphan age for the boot sweep (24 h). A job dir older than
/// this cannot be a live job — the engine's longest job is minutes —
/// so the sweep may remove it. Fresh dirs are never swept.
pub const DEFAULT_ORPHAN_AGE: Duration = Duration::from_secs(24 * 60 * 60);

/// Errors from the job-temp helpers. `Io` covers create/remove/list
/// failures; [`JobTempError::DiskBudgetExceeded`] is the fail-closed
/// guard — the caller must surface it (PF-4006's spirit: never
/// deliver a half-built result), never silently retry past it.
#[derive(Debug, Error)]
pub enum JobTempError {
    #[error("job temp io failed: {0}")]
    Io(#[from] io::Error),
    #[error("disk budget exceeded: {used_bytes} bytes already used by job temp dirs, budget {budget_bytes}")]
    DiskBudgetExceeded { used_bytes: u64, budget_bytes: u64 },
}

/// Configuration for [`JobTempDir::new`]. `root` defaults to the OS
/// temp dir; `disk_budget_bytes` defaults to
/// [`DEFAULT_DISK_BUDGET_BYTES`].
#[derive(Debug, Clone)]
pub struct JobTempConfig {
    pub root: PathBuf,
    pub disk_budget_bytes: u64,
}

impl Default for JobTempConfig {
    fn default() -> Self {
        Self {
            root: std::env::temp_dir(),
            disk_budget_bytes: DEFAULT_DISK_BUDGET_BYTES,
        }
    }
}

/// One job's scratch directory. Created by [`JobTempDir::new`],
/// removed on [`Drop`] unless [`JobTempDir::into_path`] disarms it
/// (debugging only — a disarmed dir is an orphan by definition and
/// the boot sweep will collect it once it ages out).
#[derive(Debug)]
pub struct JobTempDir {
    path: PathBuf,
    disarmed: bool,
}

impl JobTempDir {
    /// Create a fresh per-job dir under `config.root`. The name is
    /// `detag-job-<uuid-v7>` — v7 is time-ordered (an operator can
    /// read the age off the name) and unique per job, so two jobs
    /// never share a dir even on the same millisecond. Fails with
    /// [`JobTempError::DiskBudgetExceeded`] when the existing job
    /// dirs already spend the budget; fails with [`JobTempError::Io`]
    /// when the root cannot be created or the dir cannot be made.
    pub fn new(config: &JobTempConfig) -> Result<Self, JobTempError> {
        fs::create_dir_all(&config.root)?;
        let used = job_temp_bytes(&config.root)?;
        if used >= config.disk_budget_bytes {
            return Err(JobTempError::DiskBudgetExceeded {
                used_bytes: used,
                budget_bytes: config.disk_budget_bytes,
            });
        }
        let path = config
            .root
            .join(format!("{JOB_TEMP_PREFIX}{}", Uuid::now_v7()));
        fs::create_dir(&path)?;
        Ok(Self {
            path,
            disarmed: false,
        })
    }

    /// The job dir's path. Everything the job writes goes under here.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Join a child name onto the job dir (no validation — the caller
    /// owns the name; a `..` here would escape, so never pass
    /// user-controlled names unvalidated).
    pub fn join(&self, name: &str) -> PathBuf {
        self.path.join(name)
    }

    /// Disarm the cleanup and hand the path back. Debugging only: the
    /// dir survives as an orphan and the boot sweep collects it once
    /// it ages out.
    pub fn into_path(mut self) -> PathBuf {
        self.disarmed = true;
        std::mem::take(&mut self.path)
    }
}

impl Drop for JobTempDir {
    fn drop(&mut self) {
        if !self.disarmed && !self.path.as_os_str().is_empty() {
            // Best effort: a failed remove is the orphan sweep's job,
            // never a panic in a destructor.
            let _ = fs::remove_dir_all(&self.path);
        }
    }
}

/// What [`sweep_orphans`] removed.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct SweepReport {
    /// Orphan dirs removed.
    pub swept: Vec<PathBuf>,
    /// Bytes freed by the removals (sum of the removed dirs).
    pub bytes_freed: u64,
    /// `detag-job-*` dirs skipped because they are still fresh.
    pub skipped_live: usize,
}

/// Boot sweep: remove `detag-job-*` dirs under `root` whose mtime is
/// older than `older_than`. A missing root sweeps nothing (`Ok` with
/// an empty report — no orphans can exist there). Fresh dirs, entries
/// without the prefix, plain files and symlinks are never touched; a
/// dir whose mtime cannot be read is skipped (conservative: never
/// delete what cannot be aged). A removal failure aborts the sweep
/// with [`JobTempError::Io`] and the partial report is lost — the
/// next boot retries from scratch.
pub fn sweep_orphans(root: &Path, older_than: Duration) -> Result<SweepReport, JobTempError> {
    let mut report = SweepReport::default();
    if !root.exists() {
        return Ok(report);
    }
    let threshold = SystemTime::now()
        .checked_sub(older_than)
        .unwrap_or(SystemTime::UNIX_EPOCH);
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if !name.starts_with(JOB_TEMP_PREFIX) {
            continue;
        }
        // Symlinks are never followed: a link named like a job dir
        // must not delete whatever it points at.
        if entry.file_type()?.is_symlink() {
            continue;
        }
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let modified = match entry.metadata().and_then(|m| m.modified()) {
            Ok(modified) => modified,
            Err(_) => continue,
        };
        if modified > threshold {
            report.skipped_live += 1;
            continue;
        }
        let bytes = dir_size(&entry.path());
        fs::remove_dir_all(entry.path())?;
        report.bytes_freed += bytes;
        report.swept.push(entry.path());
    }
    Ok(report)
}

/// Bytes used by all `detag-job-*` dirs under `root` (0 when the root
/// is missing). The disk-budget guard's input; symlinks are never
/// followed.
pub fn job_temp_bytes(root: &Path) -> Result<u64, JobTempError> {
    if !root.exists() {
        return Ok(0);
    }
    let mut total = 0u64;
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        if !entry
            .file_name()
            .to_string_lossy()
            .starts_with(JOB_TEMP_PREFIX)
        {
            continue;
        }
        if entry.file_type()?.is_symlink() {
            continue;
        }
        if !entry.file_type()?.is_dir() {
            continue;
        }
        total += dir_size(&entry.path());
    }
    Ok(total)
}

/// Recursive byte sum of a dir tree. Unreadable entries contribute 0
/// (best effort — a size probe must never fail a job); symlinks are
/// never followed.
fn dir_size(path: &Path) -> u64 {
    let mut total = 0u64;
    let mut stack = vec![path.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if file_type.is_symlink() {
                continue;
            }
            if file_type.is_dir() {
                stack.push(entry.path());
            } else if let Ok(meta) = entry.metadata() {
                total += meta.len();
            }
        }
    }
    total
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_root(tag: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "detag-jobtemp-test-{tag}-{}-{}",
            std::process::id(),
            Uuid::now_v7()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).expect("test root");
        root
    }

    fn config(root: &Path) -> JobTempConfig {
        JobTempConfig {
            root: root.to_path_buf(),
            disk_budget_bytes: DEFAULT_DISK_BUDGET_BYTES,
        }
    }

    #[test]
    fn job_dirs_are_unique_and_cleaned_on_drop() {
        let root = test_root("unique");
        let a = JobTempDir::new(&config(&root)).expect("job dir a");
        let b = JobTempDir::new(&config(&root)).expect("job dir b");
        assert_ne!(a.path(), b.path());
        assert!(a.path().exists() && b.path().exists());
        // Names carry the prefix + a parseable v7 uuid.
        for dir in [&a, &b] {
            let name = dir.path().file_name().unwrap().to_string_lossy();
            let id = name.strip_prefix(JOB_TEMP_PREFIX).expect("prefix");
            let uuid = Uuid::parse_str(id).expect("uuid");
            assert_eq!(uuid.get_version_num(), 7);
        }
        let a_path = a.path().to_path_buf();
        drop(a);
        assert!(!a_path.exists(), "drop removes the dir");
        assert!(b.path().exists(), "dropping one job leaves the other");
        drop(b);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn into_path_disarms_cleanup() {
        let root = test_root("disarm");
        let dir = JobTempDir::new(&config(&root)).expect("job dir");
        let path = dir.into_path();
        assert!(path.exists(), "disarmed dir survives the drop");
        let _ = fs::remove_dir_all(&path);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn sweep_removes_only_aged_orphans() {
        let root = test_root("sweep");
        // Aged orphan: a job dir with a file, created first; the live
        // job dir is created after a 2 s sleep, so a 1 s sweep
        // threshold separates them deterministically.
        let orphan = root.join(format!("{JOB_TEMP_PREFIX}orphan"));
        fs::create_dir(&orphan).expect("orphan dir");
        fs::write(orphan.join("tile.bin"), vec![7u8; 100]).expect("orphan file");
        std::thread::sleep(Duration::from_secs(2));
        // Fresh job dir: created now, must survive the 1 s sweep.
        let live = JobTempDir::new(&config(&root)).expect("live job dir");
        fs::write(live.join("tile.bin"), vec![8u8; 50]).expect("live file");
        // Non-prefixed dir + a prefixed plain file: never touched.
        let other = root.join("other-work");
        fs::create_dir(&other).expect("other dir");
        fs::write(other.join("keep.txt"), b"keep").expect("other file");
        fs::write(root.join(format!("{JOB_TEMP_PREFIX}plain-file")), b"x").expect("prefixed file");

        let report = sweep_orphans(&root, Duration::from_secs(1)).expect("sweep");
        assert_eq!(report.swept, vec![orphan.clone()]);
        assert_eq!(report.bytes_freed, 100);
        assert!(!orphan.exists(), "orphan removed");
        assert!(live.path().exists(), "fresh job dir survives");
        assert!(
            other.join("keep.txt").exists(),
            "non-prefixed dir untouched"
        );
        assert!(
            root.join(format!("{JOB_TEMP_PREFIX}plain-file")).exists(),
            "prefixed plain file is not a dir — untouched"
        );

        let report = sweep_orphans(&root, DEFAULT_ORPHAN_AGE).expect("sweep 2");
        assert!(report.swept.is_empty());
        assert_eq!(report.skipped_live, 1, "the fresh dir is counted live");
        drop(live);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn sweep_on_missing_root_is_empty() {
        let root = test_root("missing");
        let _ = fs::remove_dir_all(&root);
        let report = sweep_orphans(&root, Duration::ZERO).expect("sweep");
        assert_eq!(report, SweepReport::default());
    }

    #[test]
    fn disk_budget_guard_fails_closed() {
        let root = test_root("budget");
        // Spend 100 bytes under the prefix, then a 50-byte budget
        // must refuse a new job dir.
        let spent = root.join(format!("{JOB_TEMP_PREFIX}spent"));
        fs::create_dir(&spent).expect("spent dir");
        fs::write(spent.join("blob.bin"), vec![0u8; 100]).expect("spent file");
        let tiny = JobTempConfig {
            root: root.clone(),
            disk_budget_bytes: 50,
        };
        let err = JobTempDir::new(&tiny).expect_err("over budget must fail");
        assert!(
            matches!(
                err,
                JobTempError::DiskBudgetExceeded {
                    used_bytes: 100,
                    budget_bytes: 50
                }
            ),
            "{err:?}"
        );
        assert_eq!(job_temp_bytes(&root).expect("bytes"), 100);
        // A budget above the spend lets the job through.
        let roomy = JobTempConfig {
            root: root.clone(),
            disk_budget_bytes: 101,
        };
        let dir = JobTempDir::new(&roomy).expect("roomy budget passes");
        assert!(dir.path().exists());
        drop(dir);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn job_temp_bytes_ignores_other_dirs() {
        let root = test_root("bytes");
        let other = root.join("not-a-job");
        fs::create_dir(&other).expect("other dir");
        fs::write(other.join("big.bin"), vec![0u8; 500]).expect("other file");
        assert_eq!(job_temp_bytes(&root).expect("bytes"), 0);
        let _ = fs::remove_dir_all(&root);
    }
}
