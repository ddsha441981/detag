//! Encode-stage benches (P2-067, replacing the P0-097 scaffold).
//!
//! Measures the REAL format-preserving encode paths per tier
//! (512², 1080p, 4K) on the clean fixtures of the same format:
//! - `jpeg/<tier>`: `encode_jpeg` (quality ladder from the source
//!   DQT, 4:4:4, metadata strip scan) on the JPEG fixture.
//! - `png/<tier>`: `encode_png` (lossless, `Best` compression,
//!   untouched-pixel proof against an empty mask) on the PNG
//!   fixture.
//! - `webp/<tier>`: `encode_webp` (lossless VP8L, bit-exact
//!   decode-back proof) on the WebP fixture. The fixture is a
//!   lossy source, so this leg also prices ADR-0124's
//!   lossless-for-all decision.
//!
//! AVIF has no leg: `encode_avif` is behind the opt-in `avif`
//! feature (ADR-0124) and the bench builds default features; its
//! timings live in the ADR-0124 probe.
//!
//! Size ratio (spec: "size-ratio report (no bloat)"): criterion
//! reports time, not bytes, so each leg encodes once at setup,
//! prints `SIZE_RATIO <fmt>/<tier> in=<n> out=<n> ratio=<r>`, and
//! asserts the output/input ratio stays under the per-format
//! ceiling below — a bloat regression fails the bench run instead
//! of landing silently. Ceilings are set from the P2-067 first
//! run with headroom; raising one needs an ADR (benchmarks doc
//! regression rule).

#[path = "support.rs"]
mod support;

use criterion::{criterion_group, criterion_main, BatchSize, Criterion};
use detag_core::media::MediaKind;
use detag_engine::encode::{encode_jpeg, encode_png, encode_webp};
use detag_engine::intake::decode_image;
use image::GrayImage;
use std::hint::black_box;

/// Output/input size-ratio ceilings per format (P2-067 first run,
/// see ADR-0129): JPEG q>=95 4:4:4 over a q~90 source, PNG `Best`
/// over the fixture's own compression, WebP lossless VP8L over a
/// lossy source (the ADR-0124 size cost).
const JPEG_MAX_RATIO: f64 = 1.6;
const PNG_MAX_RATIO: f64 = 1.2;
const WEBP_MAX_RATIO: f64 = 10.0;

fn report_ratio(fmt: &str, tier: &str, input: usize, output: usize, ceiling: f64) {
    let ratio = output as f64 / input as f64;
    eprintln!("SIZE_RATIO {fmt}/{tier} in={input} out={output} ratio={ratio:.3}");
    assert!(
        ratio <= ceiling,
        "encode bloat: {fmt}/{tier} ratio {ratio:.3} exceeds ceiling {ceiling} \
         (in={input} out={output}) — fix the encoder or raise the ceiling by ADR"
    );
}

fn bench_encode(c: &mut Criterion) {
    let mut group = c.benchmark_group("encode");
    for (tier, _, _, _) in support::TIERS {
        // JPEG leg: source bytes drive the quality ladder + DPI.
        let jpg = support::load_fixture(&format!("img-{tier}-jpg-clean.jpg"));
        let jpg_img = decode_image(&jpg, MediaKind::Jpeg)
            .expect("jpeg fixture decodes")
            .image;
        let probe = encode_jpeg(&jpg_img, &jpg).expect("jpeg encodes");
        report_ratio("jpeg", tier, jpg.len(), probe.bytes.len(), JPEG_MAX_RATIO);
        group.bench_function(format!("jpeg/{tier}"), |b| {
            b.iter_batched(
                || jpg_img.clone(),
                |img| {
                    let out = encode_jpeg(&img, &jpg).expect("jpeg encodes");
                    black_box(out.bytes.len());
                },
                BatchSize::SmallInput,
            );
        });

        // PNG leg: empty mask = every pixel must round-trip
        // bit-exact (the untouched-pixel proof runs in the leg).
        let png = support::load_fixture(&format!("img-{tier}-png-clean.png"));
        let png_img = decode_image(&png, MediaKind::Png)
            .expect("png fixture decodes")
            .image;
        let mask = GrayImage::new(png_img.width(), png_img.height());
        let probe = encode_png(&png_img, &mask).expect("png encodes");
        report_ratio("png", tier, png.len(), probe.bytes.len(), PNG_MAX_RATIO);
        group.bench_function(format!("png/{tier}"), |b| {
            b.iter_batched(
                || png_img.clone(),
                |img| {
                    let out = encode_png(&img, &mask).expect("png encodes");
                    black_box(out.bytes.len());
                },
                BatchSize::SmallInput,
            );
        });

        // WebP leg: lossless VP8L over the lossy fixture.
        let webp = support::load_fixture(&format!("img-{tier}-webp-clean.webp"));
        let webp_img = decode_image(&webp, MediaKind::WebP)
            .expect("webp fixture decodes")
            .image;
        let probe = encode_webp(&webp_img, false).expect("webp encodes");
        report_ratio("webp", tier, webp.len(), probe.bytes.len(), WEBP_MAX_RATIO);
        group.bench_function(format!("webp/{tier}"), |b| {
            b.iter_batched(
                || webp_img.clone(),
                |img| {
                    let out = encode_webp(&img, false).expect("webp encodes");
                    black_box(out.bytes.len());
                },
                BatchSize::SmallInput,
            );
        });
    }
    group.finish();
}

criterion_group!(
    name = benches;
    config = support::criterion();
    targets = bench_encode
);
criterion_main!(benches);
