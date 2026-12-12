//! P2-033 (ADR-0096): the ort runtime boots from a real model file —
//! sessions initialize, the model version is reported, the pool hands
//! out distinct sessions and returns them on drop.
//!
//! The fixture is a hand-built Identity model
//! (`tests/fixtures/ort-identity-v1.onnx`, model_version 1, generated
//! by `.scratch/gen_ort_identity.py` with the pip `onnx` package —
//! authoring-time only; the committed file is the fixture). It proves
//! the bootstrap shape, not any detector: DBNet integration is P2-035.

use std::path::PathBuf;
use std::sync::mpsc;
use std::time::Duration;

use detag_engine::ort_runtime::{OrtConfig, OrtRuntime};
use ort::{
    inputs,
    value::{Shape, Tensor},
};

fn fixture_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/ort-identity-v1.onnx")
}

fn test_config() -> OrtConfig {
    OrtConfig {
        threads: 2,
        arena: true,
        gpu: false,
        pool_size: 2,
    }
}

/// AC: sessions initialize + init logs (reports) the model version.
#[test]
fn runtime_initializes_and_reports_model_version() {
    let runtime = OrtRuntime::new(test_config(), fixture_path()).expect("runtime must init");
    assert_eq!(runtime.model_version(), Some(1));
    assert_eq!(runtime.pool_size(), 2);
    assert_eq!(runtime.free_sessions(), 2);
    assert_eq!(runtime.model_path(), &fixture_path());
}

/// An acquired session actually runs: Identity [2.5] -> [2.5].
/// (The `metadata` borrow must end before `run` — `ModelMetadata`
/// borrows the session; see the probe notes in ADR-0096 §3.)
#[test]
fn acquired_session_runs_identity() {
    let runtime = OrtRuntime::new(test_config(), fixture_path()).expect("runtime must init");
    let mut guard = runtime.acquire();
    assert_eq!(runtime.free_sessions(), 1);
    let input =
        Tensor::<f32>::from_array((Shape::new([1]), vec![2.5f32])).expect("tensor must build");
    {
        // `outputs` borrows the session (the guard) — it must drop
        // before the guard is returned to the pool.
        let mut outputs = guard.run(inputs![input]).expect("run must succeed");
        let out = outputs.remove("output").expect("output");
        let (_shape, values) = out
            .try_extract_tensor::<f32>()
            .expect("output must extract");
        assert_eq!(values, &[2.5f32]);
    }
    drop(guard);
    assert_eq!(runtime.free_sessions(), 2);
}

/// The pool hands out distinct sessions and blocks while all are
/// checked out: a third acquire waits until a guard is dropped.
#[test]
fn pool_blocks_while_exhausted_then_releases() {
    let runtime = OrtRuntime::new(test_config(), fixture_path()).expect("runtime must init");
    let _first = runtime.acquire();
    let _second = runtime.acquire();
    assert_eq!(runtime.free_sessions(), 0);

    let (tx, rx) = mpsc::channel();
    std::thread::scope(|s| {
        let handle = s.spawn(|| {
            let _third = runtime.acquire();
            tx.send(()).expect("send must work");
        });
        // The waiter must NOT acquire while both sessions are held.
        assert!(
            rx.recv_timeout(Duration::from_millis(500)).is_err(),
            "third acquire returned while the pool was exhausted"
        );
        // Dropping one guard frees a session; the waiter acquires.
        drop(_first);
        rx.recv_timeout(Duration::from_secs(30))
            .expect("waiter must acquire after a release");
        handle.join().expect("waiter thread must not panic");
    });
    assert_eq!(runtime.free_sessions(), 1);
}

/// P2-055 flag-gated GPU smoke (AC: "flag-gated smoke green (if GPU
/// present)"). Runs ONLY on a GPU host: built with `--features gpu`
/// AND `PF_ENGINE_GPU_SMOKE=1` in the environment (the operator
/// asserts a CUDA device is present). Everywhere else it is a
/// no-op pass — CPU remains the default supported path, and the
/// provider-selection matrix is unit-tested in ort_runtime.rs.
/// On a GPU host it proves the warm pool boots on CUDA and a
/// session runs Identity [2.5] -> [2.5] through the CUDA EP.
#[test]
fn gpu_smoke_when_flagged() {
    #[cfg(feature = "gpu")]
    {
        if std::env::var("PF_ENGINE_GPU_SMOKE").as_deref() != Ok("1") {
            return;
        }
        use detag_engine::ort_runtime::ExecutionProviderKind;
        let config = OrtConfig {
            gpu: true,
            ..test_config()
        };
        let runtime = OrtRuntime::new(config, fixture_path()).expect("gpu runtime must init");
        assert_eq!(runtime.provider(), ExecutionProviderKind::Cuda);
        assert_eq!(runtime.free_sessions(), 2, "warm pool built eagerly");
        let mut guard = runtime.acquire();
        let input =
            Tensor::<f32>::from_array((Shape::new([1]), vec![2.5f32])).expect("tensor must build");
        let mut outputs = guard.run(inputs![input]).expect("gpu run must succeed");
        let out = outputs.remove("output").expect("output");
        let (_shape, values) = out
            .try_extract_tensor::<f32>()
            .expect("output must extract");
        assert_eq!(values, &[2.5f32]);
    }
}
