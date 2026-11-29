//! RLE codec fuzz target (P2-012, FR-D-04/FR-D-06): feed arbitrary
//! bytes to [`encode_rle`] / [`decode_rle`] and prove they never
//! panic — any result (a mask, runs, or a typed error) is fine, a
//! panic or an ASan abort is a failure. Runs nightly
//! (`.github/workflows/nightly.yml`, `fuzz` job); the seed corpus
//! lives in `fuzz/corpus/rle_codec/`.
//!
//! Input layout: byte 0 = width (1..=16), byte 1 = height
//! (1..=16), the remaining bytes are mask bits (MSB-first) for the
//! encode leg and raw `u32` little-endian runs for the decode leg.
//! Dims stay small so a decode can never allocate more than 256
//! bools; the size-bound proofs for capped dims live in the unit
//! tests (`rle.rs`), not here.
//!
//! Run locally with:
//! `cargo +nightly fuzz run rle_codec -- -max_total_time=120`

#![no_main]

use detag_engine::rle::{decode_rle, encode_rle};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    if data.len() < 2 {
        return;
    }
    let width = (data[0] % 16 + 1) as u32;
    let height = (data[1] % 16 + 1) as u32;
    let area = (width * height) as usize;

    // Encode leg: the tail bytes are mask bits, MSB-first. Every
    // encoding the encoder produces must decode back to the same
    // mask (the roundtrip invariant, including foreground-first
    // masks, whose encoding carries the leading zero run).
    let mut mask = Vec::with_capacity(area);
    for i in 0..area {
        let byte = data.get(2 + i / 8).copied().unwrap_or(0);
        mask.push(byte & (0x80 >> (i % 8)) != 0);
    }
    if let Ok(runs) = encode_rle(&mask, width, height) {
        let back = decode_rle(&runs, width, height).expect("encode output must decode");
        assert_eq!(back, mask);
    }

    // Decode leg: the tail bytes are raw u32 little-endian runs —
    // arbitrary counts, including 0 and u32::MAX, against small
    // dims. The decoder must answer with a mask or a typed error,
    // never a panic and never an allocation beyond the capped area
    // (validate_runs runs before any allocation).
    let mut runs = Vec::new();
    for chunk in data[2..].chunks_exact(4) {
        runs.push(u32::from_le_bytes(chunk.try_into().unwrap()));
    }
    let _ = decode_rle(&runs, width, height);
});
