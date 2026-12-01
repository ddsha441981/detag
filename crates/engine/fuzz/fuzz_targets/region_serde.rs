//! Region serde fuzz target (P2-021, FR-D-04/FR-D-06): feed
//! arbitrary bytes to [`RegionSet::from_json`] / [`to_json`] and
//! prove they never panic — any result (a set, or a typed error)
//! is fine, a panic or an ASan abort is a failure. Runs nightly
//! (`.github/workflows/nightly.yml`, `fuzz` job); the seed corpus
//! lives in `fuzz/corpus/region_serde/`.
//!
//! Input mapping: the bytes are read as UTF-8 lossily, so EVERY
//! input reaches the parser (no input is wasted on an encoding
//! guard) — the replacement character is still valid JSON string
//! content, and the fuzzer evolves toward structurally valid
//! documents from the seeds. On the success leg the set is
//! validated and round-tripped: `to_json` output must parse back
//! to the same set (the P2-011 serde invariant).
//!
//! Run locally with:
//! `cargo +nightly fuzz run region_serde -- -max_total_time=120`

#![no_main]

use detag_engine::region::RegionSet;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    // Lossy on purpose (see the module docs): every input reaches
    // from_json, and from_json must answer with a set or a typed
    // error, never a panic — including on huge dims, huge run
    // lists, out-of-range confidences, and truncated JSON.
    let json = String::from_utf8_lossy(data);
    let Ok(set) = RegionSet::from_json(&json) else {
        return;
    };

    // Validation is fail-closed with u64/i128 math (region.rs) —
    // it must answer Err on a malformed set, never panic.
    let _ = set.validate();

    // Roundtrip invariant: what to_json emits must parse back to
    // the identical set.
    let back = RegionSet::from_json(&set.to_json()).expect("to_json output must parse");
    assert_eq!(back, set);
});
