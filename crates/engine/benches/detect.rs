//! Detect-stage benches (P0-097).
//!
//! What this measures TODAY (scaffold): the detect prologue — decode
//! the tier fixture + resize it to the 512-wide match scale (the
//! multi-scale matcher works downscaled first), and load + sha256
//! -verify the production template pack (the matcher verifies the
//! pack before matching; FR-D-01).
//!
//! What replaces it in Phase 2: the NCC template-match kernel itself
//! (template pass + text-det pass, ms per tier, per the benchmarks
//! doc). The naive NCC kernel is too slow to bench at full res with
//! the current `imageproc` implementation, so it is NOT faked here.

#[path = "support.rs"]
mod support;

use criterion::{criterion_group, criterion_main, BatchSize, Criterion};
use image::imageops::FilterType;
use serde_json::Value;
use std::hint::black_box;

fn bench_detect_prologue(c: &mut Criterion) {
    let mut group = c.benchmark_group("detect");
    for (tier, file, _, _) in support::TIERS {
        let bytes = support::load_fixture(file);
        group.bench_function(format!("prologue/{tier}"), |b| {
            b.iter_batched(
                || bytes.clone(),
                |bytes| {
                    let img = support::decode_png(&bytes);
                    // Multi-scale prologue: downscale to the 512-wide
                    // match scale (the matcher works up from here).
                    let small = image::imageops::resize(
                        &img,
                        512,
                        (512 * img.height()) / img.width(),
                        FilterType::Triangle,
                    );
                    black_box(small);
                },
                BatchSize::SmallInput,
            );
        });
    }
    group.finish();
}

fn bench_pack_verify(c: &mut Criterion) {
    let mut group = c.benchmark_group("detect");
    group.bench_function("pack_verify", |b| {
        b.iter(|| {
            let manifest_path = support::repo_root()
                .join("templates")
                .join("prod")
                .join("manifest.json");
            let manifest: Value = serde_json::from_str(
                &std::fs::read_to_string(manifest_path).expect("prod manifest exists"),
            )
            .expect("manifest parses");
            let templates = manifest["templates"].as_array().expect("templates array");
            let mut verified = 0;
            for entry in templates {
                let file = entry["file"].as_str().expect("file name");
                let bytes = std::fs::read(
                    support::repo_root()
                        .join("templates")
                        .join("prod")
                        .join(file),
                )
                .expect("template exists");
                assert_eq!(
                    support::sha256_hex(&bytes),
                    entry["sha256"].as_str().unwrap()
                );
                verified += 1;
            }
            black_box(verified);
        });
    });
    group.finish();
}

fn bench_matcher(c: &mut Criterion) {
    // P2-024: the NCC matcher itself, full prod pack against the
    // clean tier fixtures (worst-case cost: the full sweep runs,
    // nothing matches so no refine work). The AC is 4K < 2 s.
    use detag_engine::detect::match_pack;
    use detag_engine::template_pack::TemplatePack;
    let pack = TemplatePack::load(&support::repo_root().join("templates").join("prod"))
        .expect("prod pack loads");
    let mut group = c.benchmark_group("detect");
    for (tier, file, _, _) in support::TIERS {
        let bytes = support::load_fixture(file);
        group.bench_function(format!("matcher/{tier}"), |b| {
            b.iter_batched(
                || support::decode_png(&bytes),
                |img| {
                    let rgba = img.to_rgba8();
                    black_box(match_pack(&rgba, &pack, 3).expect("match runs"));
                },
                BatchSize::SmallInput,
            );
        });
    }
    group.finish();
}

fn bench_matcher_pipeline(c: &mut Criterion) {
    // P2-031: the NCC + prior pipeline as shipped — the production
    // call shape (`match_pack_with_priors`, top_k 4, default priors;
    // the same call `pf-eval` and the golden suite make) against the
    // clean tier fixtures (worst-case cost: the full sweep runs,
    // nothing matches so no refine work). Compare against `matcher/*`
    // (P2-024, priors disabled): the prior only touches the keep/rank
    // decision after refine, so the pipeline must cost ~the same.
    use detag_engine::detect::{match_pack_with_priors, PositionPriors};
    use detag_engine::template_pack::TemplatePack;
    let pack = TemplatePack::load(&support::repo_root().join("templates").join("prod"))
        .expect("prod pack loads");
    let priors = PositionPriors::default();
    let mut group = c.benchmark_group("detect");
    for (tier, file, _, _) in support::TIERS {
        let bytes = support::load_fixture(file);
        group.bench_function(format!("pipeline/{tier}"), |b| {
            b.iter_batched(
                || support::decode_png(&bytes),
                |img| {
                    let rgba = img.to_rgba8();
                    black_box(
                        match_pack_with_priors(&rgba, &pack, 4, &priors).expect("match runs"),
                    );
                },
                BatchSize::SmallInput,
            );
        });
    }
    group.finish();
}

fn bench_batch(c: &mut Criterion) {
    // P2-039: one batched call over 4 copies of the tier fixture
    // (matcher-only — no text detector, the ONNX model is not a
    // bench dependency) against the same clean tier fixtures as
    // `pipeline/*`. Compare against 4x the sequential pipeline
    // leg: the batch runs the 4 images concurrently (one chunk
    // per thread, ADR-0102 §2), so the gain is the parallelism,
    // not shared work — per-image NCC is inherently per-image.
    use detag_engine::batch::{detect_batch, BatchConfig};
    use detag_engine::template_pack::TemplatePack;
    let pack = TemplatePack::load(&support::repo_root().join("templates").join("prod"))
        .expect("prod pack loads");
    let config = BatchConfig::default();
    let mut group = c.benchmark_group("detect");
    for (tier, file, _, _) in support::TIERS {
        let bytes = support::load_fixture(file);
        group.bench_function(format!("batch_4x/{tier}"), |b| {
            b.iter_batched(
                || {
                    let img = support::decode_png(&bytes).to_rgba8();
                    vec![img.clone(), img.clone(), img.clone(), img]
                },
                |images| {
                    let refs: Vec<&image::RgbaImage> = images.iter().collect();
                    black_box(detect_batch(&refs, &pack, &config, None).expect("batch runs"));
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
    targets = bench_detect_prologue, bench_pack_verify, bench_matcher, bench_matcher_pipeline, bench_batch
);
criterion_main!(benches);
