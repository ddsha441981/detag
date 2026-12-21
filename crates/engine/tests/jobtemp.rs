//! P2-088 integration: per-job temp dirs end to end — isolation,
//! drop cleanup, boot sweep, disk-budget guard (ADR-0150, FR-D-06).

use std::fs;
use std::time::Duration;

use detag_engine::jobtemp::{
    job_temp_bytes, sweep_orphans, JobTempConfig, JobTempDir, JobTempError,
    DEFAULT_DISK_BUDGET_BYTES, DEFAULT_ORPHAN_AGE, JOB_TEMP_PREFIX,
};

fn test_root(tag: &str) -> std::path::PathBuf {
    let root = std::env::temp_dir().join(format!(
        "detag-jobtemp-it-{tag}-{}-{}",
        std::process::id(),
        uuid::Uuid::now_v7()
    ));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).expect("test root");
    root
}

fn config(root: &std::path::Path) -> JobTempConfig {
    JobTempConfig {
        root: root.to_path_buf(),
        disk_budget_bytes: DEFAULT_DISK_BUDGET_BYTES,
    }
}

#[test]
fn two_jobs_never_share_scratch() {
    let root = test_root("isolation");
    let a = JobTempDir::new(&config(&root)).expect("job a");
    let b = JobTempDir::new(&config(&root)).expect("job b");
    assert_ne!(a.path(), b.path());
    // Same child name in both jobs: each job sees only its own file.
    fs::write(a.join("tile-0.bin"), b"job-a-bytes").expect("write a");
    fs::write(b.join("tile-0.bin"), b"job-b-bytes").expect("write b");
    assert_eq!(
        fs::read(a.join("tile-0.bin")).expect("read a"),
        b"job-a-bytes"
    );
    assert_eq!(
        fs::read(b.join("tile-0.bin")).expect("read b"),
        b"job-b-bytes"
    );
    // Dropping job A removes only A's scratch.
    let a_path = a.path().to_path_buf();
    drop(a);
    assert!(!a_path.exists());
    assert!(b.join("tile-0.bin").exists());
    drop(b);
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn boot_sweep_collects_crash_orphans_only() {
    let root = test_root("bootsweep");
    // Simulate a crashed job: a job dir left behind (disarmed, so no
    // Drop cleanup), aged past the threshold by the sleep below.
    let crashed = JobTempDir::new(&config(&root)).expect("crashed job");
    fs::write(crashed.join("partial.bin"), vec![9u8; 200]).expect("partial");
    let crashed_path = crashed.into_path();
    std::thread::sleep(Duration::from_secs(2));
    // A live job starts at boot.
    let live = JobTempDir::new(&config(&root)).expect("live job");
    fs::write(live.join("tile.bin"), b"live").expect("live file");

    let report = sweep_orphans(&root, Duration::from_secs(1)).expect("boot sweep");
    assert_eq!(report.swept, vec![crashed_path.clone()]);
    assert_eq!(report.bytes_freed, 200);
    assert!(!crashed_path.exists(), "crash orphan collected");
    assert!(live.path().exists(), "live job untouched by the sweep");
    assert_eq!(report.skipped_live, 1);

    // Second boot with the default 24 h age: nothing swept, the live
    // job is counted as skipped-live.
    let report = sweep_orphans(&root, DEFAULT_ORPHAN_AGE).expect("second sweep");
    assert!(report.swept.is_empty());
    assert_eq!(report.bytes_freed, 0);
    assert_eq!(report.skipped_live, 1);
    drop(live);
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn disk_budget_guard_blocks_new_jobs_when_full() {
    let root = test_root("budget");
    // One crashed job's leftovers spend the budget.
    let spent = root.join(format!("{JOB_TEMP_PREFIX}leftover"));
    fs::create_dir(&spent).expect("leftover dir");
    fs::write(spent.join("blob.bin"), vec![0u8; 4096]).expect("leftover file");
    assert_eq!(job_temp_bytes(&root).expect("bytes"), 4096);

    let tiny = JobTempConfig {
        root: root.clone(),
        disk_budget_bytes: 1024,
    };
    let err = JobTempDir::new(&tiny).expect_err("full disk must refuse");
    assert!(
        matches!(
            err,
            JobTempError::DiskBudgetExceeded {
                used_bytes: 4096,
                budget_bytes: 1024
            }
        ),
        "{err:?}"
    );
    // Free the space with the boot sweep, and the next job goes through.
    let report = sweep_orphans(&root, Duration::ZERO).expect("sweep");
    assert_eq!(report.bytes_freed, 4096);
    let dir = JobTempDir::new(&tiny).expect("job after sweep");
    assert!(dir.path().exists());
    drop(dir);
    let _ = fs::remove_dir_all(&root);
}
