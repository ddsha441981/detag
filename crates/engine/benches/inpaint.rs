//! Inpaint-stage benches (P0-097, real LaMa pass since P2-053).
//!
//! What this measures: the REAL tiled LaMa inpaint pass —
//! `single/<tier>` (whole-image single-pass `LamaInpainter::inpaint`,
//! the full-image 1080p/4K times), `tile/<size>` (one-tile inpaint at
//! tile sizes 256/512/1024 — tiles/s by tile size), `tiled/<tier>`
//! (the full production tiled run at the default 512 tile via
//! `TileEngine` + `plan_tiles`, the shape the P2-050 retry uses).
//!
//! The P0-097 Gaussian-blur proxy is GONE (P2-053): it measured a
//! harness number, not inpainting speed. The old proxy baselines in
//! `baselines/inpaint.json` (`tiles_*`) are replaced by the real
//! legs (`single_*`, `tile_*`, `tiled_*`).
//!
//! All legs are env-gated on `PF_ENGINE_MODELS_DIR` holding
//! `lama_fp32.onnx` (the P2-035/P2-043 pattern — CI has no model
//! file, so without it this registers nothing and `just bench`
//! keeps working; `bench_baseline.py` keeps the committed baseline
//! for a bench with no new estimates). The legs share ONE bench
//! function because ONNX Runtime allows only one environment per
//! process (FLAKY-012).
//!
//! Sample size is the criterion default 10: criterion 0.7
//! PANICS below 10 (`assertion failed: n >= 10`, lib.rs:510 —
//! proven by the P2-053 bench run 1, which died on `sample_size(3)`
//! before measuring anything). One LaMa pass is ~5-7 s on this
//! VM, so this binary takes ~15 min; the forward pass is
//! deterministic (P2-051), so 10 samples pin the baseline.
//!
//! Peak RSS: `peak_rss_bytes()` (Linux VmHWM, monotonic) is sampled
//! before the first leg and after each leg; the legs run lightest
//! to heaviest so each post-leg HWM is attributable to that leg.
//! The numbers are printed here and recorded in ADR-0115 —
//! criterion's committed baseline carries times only.

#[path = "support.rs"]
mod support;

use criterion::{criterion_group, criterion_main, BatchSize, Criterion, Throughput};
use image::{GrayImage, Luma};
use std::hint::black_box;
use std::time::Duration;

/// The synthetic strip mask: a horizontal strip (5/8 of the image
/// width, 40 px tall, centered) — the P2-050 strip shape, scaled
/// per tier. Deterministic, no fixture file needed.
fn strip_mask(width: u32, height: u32) -> GrayImage {
    let mut mask = GrayImage::new(width, height);
    let x0 = 3 * width / 16;
    let w = 5 * width / 8;
    let y0 = (height - 40) / 2;
    for y in y0..y0 + 40 {
        for x in x0..x0 + w {
            mask.put_pixel(x, y, Luma([255]));
        }
    }
    mask
}

/// Build the real LaMa inpainter when the model file is present;
/// `None` (skip) when `PF_ENGINE_MODELS_DIR` is unset or the model
/// file is absent — the P2-035/P2-042 env-gate. Same `OrtConfig`
/// as the P2-042 golden test (threads 2, arena on, CPU-only,
/// pool 1).
fn real_inpainter() -> Option<detag_engine::inpaint::LamaInpainter> {
    use detag_engine::inpaint::{InpaintConfig, LamaInpainter};
    use detag_engine::ort_runtime::{OrtConfig, OrtRuntime};
    let models_dir = match std::env::var("PF_ENGINE_MODELS_DIR") {
        Ok(dir) => std::path::PathBuf::from(dir),
        Err(_) => {
            eprintln!("SKIP: PF_ENGINE_MODELS_DIR not set (no model file in CI)");
            return None;
        }
    };
    let model_path = models_dir.join("lama_fp32.onnx");
    if !model_path.is_file() {
        eprintln!("SKIP: model file absent at {}", model_path.display());
        return None;
    }
    let config = OrtConfig {
        threads: 2,
        arena: true,
        gpu: false,
        pool_size: 1,
    };
    let runtime = OrtRuntime::new(config, &model_path).expect("runtime must init");
    Some(LamaInpainter::new(runtime, InpaintConfig::default()).expect("inpainter must build"))
}

/// Print the process peak RSS (VmHWM) after a leg, in MiB.
fn report_rss(leg: &str) {
    use detag_engine::tile_engine::peak_rss_bytes;
    match peak_rss_bytes() {
        Some(bytes) => eprintln!("RSS {leg}: peak {} MiB (VmHWM)", bytes / (1024 * 1024)),
        None => eprintln!("RSS {leg}: peak unavailable (non-Linux or /proc unreadable)"),
    }
}

fn bench_inpaint_real(c: &mut Criterion) {
    let Some(inpainter) = real_inpainter() else {
        eprintln!("SKIP: inpaint benches need PF_ENGINE_MODELS_DIR with the lama_fp32 model");
        return;
    };
    report_rss("before");

    // Leg 1 — single-pass whole image per tier (the full-image
    // 1080p/4K times). The measured call is the inpaint itself;
    // the fixture decodes in setup.
    let mut group = c.benchmark_group("inpaint");
    for (tier, file, width, height) in support::TIERS {
        let bytes = support::load_fixture(file);
        let mask = strip_mask(width, height);
        group.bench_function(format!("single/{tier}"), |b| {
            b.iter_batched(
                || support::decode_png(&bytes).to_rgb8(),
                |img| black_box(inpainter.inpaint(&img, &mask).expect("inpaint runs")),
                BatchSize::SmallInput,
            );
        });
    }
    group.finish();
    report_rss("single");

    // Leg 2 — one tile per tile size (tiles/s by tile size). The
    // tile is cropped from the 4K fixture, centred on the strip,
    // with the strip mask cropped to the same rect. A 1024 tile
    // runs through the model's fixed-512 path (downscaled 2x).
    let mut group = c.benchmark_group("inpaint");
    let (w4k, h4k) = (3840, 2160);
    let img4k = support::decode_png(&support::load_fixture("img-4k-png-clean.png")).to_rgb8();
    let mask4k = strip_mask(w4k, h4k);
    for size in [256u32, 512, 1024] {
        let x = 1920 - size / 2;
        let y = 1080 - size / 2;
        let tile = image::imageops::crop_imm(&img4k, x, y, size, size).to_image();
        let tile_mask = image::imageops::crop_imm(&mask4k, x, y, size, size).to_image();
        group.throughput(Throughput::Elements(1));
        group.bench_function(format!("tile/{size}"), |b| {
            b.iter(|| {
                black_box(
                    inpainter
                        .inpaint(&tile, &tile_mask)
                        .expect("tile inpaint runs"),
                )
            });
        });
    }
    group.finish();
    report_rss("tile");

    // Leg 3 — the full production tiled run per tier at the
    // default 512 tile (the P2-050 fine-tile default): plan over
    // the strip bbox, `TileEngine` runs it, blend + context pad
    // included. Throughput is tiles/s across the whole run.
    use detag_engine::region::BoundingBox;
    use detag_engine::tile_engine::{TileEngine, TileEngineConfig};
    use detag_engine::tiles::{plan_tiles, TileConfig};
    let tile_config = TileConfig {
        tile_size: 512,
        overlap: 64,
        blend_margin: 32,
    };
    let engine = TileEngine::new(&inpainter, TileEngineConfig::from_tile_config(&tile_config))
        .expect("tile engine builds");
    let mut group = c.benchmark_group("inpaint");
    for (tier, file, width, height) in support::TIERS {
        let bytes = support::load_fixture(file);
        let mask = strip_mask(width, height);
        let bbox = BoundingBox {
            x: 3 * width / 16,
            y: (height - 40) / 2,
            width: 5 * width / 8,
            height: 40,
        };
        let plan = plan_tiles(width, height, &[bbox], &tile_config).expect("plan builds");
        let tiles = plan.tiles.len() as u64;
        group.throughput(Throughput::Elements(tiles));
        group.bench_function(format!("tiled/{tier}"), |b| {
            b.iter_batched(
                || support::decode_png(&bytes).to_rgb8(),
                |img| {
                    let result = engine
                        .inpaint(&img, &mask, &plan)
                        .expect("tiled inpaint runs");
                    black_box(result.tiles_run)
                },
                BatchSize::SmallInput,
            );
        });
    }
    group.finish();
    report_rss("tiled");
}

criterion_group!(
    name = benches;
    config = Criterion::default()
        .sample_size(10)
        .measurement_time(Duration::from_secs(3))
        .warm_up_time(Duration::from_secs(1));
    targets = bench_inpaint_real
);
criterion_main!(benches);
