//! detag-worker — Apalis worker host library (P0-075).
//!
//! The binary (`main.rs`) only loads settings, builds the
//! monitor, and runs it until SIGTERM. Everything testable
//! lives here so integration tests (`apps/worker/tests/`)
//! can drive it without spawning the binary.

pub mod dlq;
pub mod envelope;
pub mod heartbeat;
pub mod mail_drain;
pub mod metrics_server;
pub mod nightly;
pub mod pipeline;
pub mod queue_hooks;
pub mod registry;
pub mod requeue;
pub mod retry;
pub mod storage_backend;
pub mod workers;
