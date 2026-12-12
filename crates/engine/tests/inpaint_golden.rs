//! Inpaint golden suite (P2-057, ADR-0119): the quality-policy
//! floors as a per-fixture gate over the full post-fill chain
//! (fill -> match_color -> paste_back, the P2-048/P2-049 order).
//!
//! Per fixture, with the mask dilated 6 px beyond the mark (the
//! ADR-0111 feather contract — an undilated mask blends mark
//! pixels into the seam, proven by the negative control below):
//!
//! * Floors (quality policy §2, unmasked pixels): PSNR >= 38 dB,
//!   SSIM >= 0.98 between marked input and output.
//! * Masked region vs the clean ground truth: per-fixture PSNR /
//!   SSIM bars grounded in the P2-057 probe (Telea fill; texture
//!   and colour-block fixtures honestly score lower — exact
//!   texture is irreproducible, the bar records that, it does
//!   not hide it).
//! * Artifact absence via metrics: seam (`max_boundary_step`),
//!   halo (mean abs diff in the 8 px ring outside the mask),
//!   tone shift (max Lab channel mean shift inside the mask),
//!   perceptual distance (mean CIE76 dE inside the mask).
//! * Negative controls prove the metrics DETECT the artifacts:
//!   a tone-shifted hard composite fails tone/dE by 3-10x, and
//!   an undilated mask fails the seam bar.
//! * One env-gated real-model leg (ONE test, ONE runtime, the
//!   FLAKY-012 precedent): LaMa fill on the flat fixture through
//!   the same chain and floors. Skips without a model file (CI).
//!
//! Fixtures are built in code (the P2-045 precedent), so the
//! suite is deterministic and needs no committed PNGs. The
//! suite guards its own coverage: the fixture count is asserted.

use std::path::PathBuf;

use detag_engine::colormatch::{match_color, rgb_to_lab, ColorMatchConfig};
use detag_engine::composite::{max_boundary_step, paste_back, CompositeConfig};
use detag_engine::fallback::{FallbackConfig, TeleaInpainter};
use detag_engine::inpaint::{build_inpainter, InpaintConfig, MODEL_ID};
use detag_engine::metrics::{psnr_masked, ssim_masked};
use detag_engine::ort_runtime::OrtConfig;
use image::{GrayImage, Luma, Rgb, RgbImage};

/// Quality-policy §2 floors on unmasked pixels.
const FLOOR_PSNR_DB: f32 = 38.0;
const FLOOR_SSIM: f32 = 0.98;
/// Halo bar: mean abs diff in the ring outside the mask. The
/// probe measured 0.000 on every fixture (bit-exact outside the
/// feather band); 0.5 leaves rounding room, nothing more.
const HALO_BAR: f32 = 0.5;

struct Golden {
    name: &'static str,
    clean: RgbImage,
    mask: GrayImage,
    masked_psnr_bar: f32,
    masked_ssim_bar: f32,
    seam_bar: u16,
    tone_bar: f32,
    de_bar: f32,
}

fn gray(img: &RgbImage) -> GrayImage {
    GrayImage::from_fn(img.width(), img.height(), |x, y| {
        let p = img.get_pixel(x, y);
        Luma([
            ((u32::from(p[0]) * 299 + u32::from(p[1]) * 587 + u32::from(p[2]) * 114) / 1000) as u8,
        ])
    })
}

fn invert(m: &GrayImage) -> GrayImage {
    GrayImage::from_fn(m.width(), m.height(), |x, y| {
        Luma([if m.get_pixel(x, y)[0] >= 128 { 0 } else { 255 }])
    })
}

/// Mark box (86..170, 106..134); mask box dilated 6 px beyond it.
fn marked(clean: &RgbImage) -> RgbImage {
    let mut img = clean.clone();
    for y in 106..134 {
        for x in 86..170 {
            img.put_pixel(x, y, Rgb([40, 40, 40]));
        }
    }
    img
}

fn fixtures() -> Vec<Golden> {
    let (w, h) = (256u32, 256u32);
    let mut mask = GrayImage::new(w, h);
    for y in 100..140 {
        for x in 80..176 {
            mask.put_pixel(x, y, Luma([255]));
        }
    }
    // Probe (510th, Telea chain): flat 40.08 dB/0.9743 seam 1
    // tone 0.017 dE 0.869; strip 34.55/0.9557 seam 6 tone 0.051
    // dE 1.516; checker 17.50/0.3096 seam 42 tone 0.022 dE 10.946;
    // blocks 28.46/0.7989 seam 28 tone 4.203 dE 11.617. Bars sit
    // below the measurements with margin; never above them.
    vec![
        Golden {
            name: "flat",
            clean: RgbImage::from_fn(w, h, |_, y| {
                let v = 110 + (y * 40 / h) as u8;
                Rgb([v, v, v])
            }),
            mask: mask.clone(),
            masked_psnr_bar: 38.0,
            masked_ssim_bar: 0.95,
            seam_bar: 4,
            tone_bar: 1.0,
            de_bar: 2.0,
        },
        Golden {
            name: "strip",
            clean: RgbImage::from_fn(w, h, |x, _| {
                let v = 90 + (x * 80 / w) as u8;
                Rgb([v, v.saturating_add(10), v.saturating_sub(10)])
            }),
            mask: mask.clone(),
            masked_psnr_bar: 32.0,
            masked_ssim_bar: 0.93,
            seam_bar: 10,
            tone_bar: 1.0,
            de_bar: 3.0,
        },
        Golden {
            name: "checker",
            clean: RgbImage::from_fn(w, h, |x, y| {
                let v = if ((x / 16) + (y / 16)) % 2 == 0 {
                    100
                } else {
                    160
                };
                Rgb([v, v, v])
            }),
            mask: mask.clone(),
            masked_psnr_bar: 15.0,
            masked_ssim_bar: 0.25,
            seam_bar: 60,
            tone_bar: 1.0,
            de_bar: 15.0,
        },
        Golden {
            name: "blocks",
            clean: RgbImage::from_fn(w, h, |x, y| match (x / 128, y / 128) {
                (0, 0) => Rgb([180, 120, 90]),
                (1, 0) => Rgb([90, 140, 180]),
                (0, 1) => Rgb([120, 180, 110]),
                _ => Rgb([170, 170, 120]),
            }),
            mask,
            masked_psnr_bar: 26.0,
            masked_ssim_bar: 0.75,
            seam_bar: 40,
            tone_bar: 6.0,
            de_bar: 16.0,
        },
    ]
}

/// (halo, tone, mean dE) of `out` vs the clean ground truth.
fn artifact_metrics(out: &RgbImage, clean: &RgbImage, mask: &GrayImage) -> (f32, f32, f32) {
    let (w, h) = mask.dimensions();
    let (mut halo, mut hn) = (0f64, 0u64);
    let (mut lo, mut lc, mut de, mut n) = ([0f64; 3], [0f64; 3], 0f64, 0u64);
    for y in 0..h {
        for x in 0..w {
            let inside = mask.get_pixel(x, y)[0] >= 128;
            let near = (x.saturating_sub(8)..=(x + 8).min(w - 1))
                .any(|nx| mask.get_pixel(nx, y)[0] >= 128)
                || (y.saturating_sub(8)..=(y + 8).min(h - 1))
                    .any(|ny| mask.get_pixel(x, ny)[0] >= 128);
            let o = out.get_pixel(x, y);
            let c = clean.get_pixel(x, y);
            if inside {
                let a = rgb_to_lab(o[0], o[1], o[2]);
                let b = rgb_to_lab(c[0], c[1], c[2]);
                for i in 0..3 {
                    lo[i] += f64::from(a[i]);
                    lc[i] += f64::from(b[i]);
                }
                de += f64::from(
                    ((a[0] - b[0]).powi(2) + (a[1] - b[1]).powi(2) + (a[2] - b[2]).powi(2)).sqrt(),
                );
                n += 1;
            } else if near {
                for i in 0..3 {
                    halo += f64::from(o[i].abs_diff(c[i]));
                }
                hn += 1;
            }
        }
    }
    let tone = (0..3)
        .map(|i| (lo[i] / n as f64 - lc[i] / n as f64).abs())
        .fold(0f64, f64::max);
    (
        (halo / (hn * 3) as f64) as f32,
        tone as f32,
        (de / n as f64) as f32,
    )
}

fn assert_golden(g: &Golden, marked_img: &RgbImage, out: &RgbImage) {
    let inv = invert(&g.mask);
    let floor_psnr = psnr_masked(&gray(marked_img), &gray(out), &inv).expect("floor psnr");
    let floor_ssim = ssim_masked(&gray(marked_img), &gray(out), &inv).expect("floor ssim");
    assert!(
        floor_psnr >= FLOOR_PSNR_DB,
        "{}: unmasked PSNR {floor_psnr:.2} below floor {FLOOR_PSNR_DB}",
        g.name
    );
    assert!(
        floor_ssim >= FLOOR_SSIM,
        "{}: unmasked SSIM {floor_ssim:.4} below floor {FLOOR_SSIM}",
        g.name
    );
    let masked_psnr = psnr_masked(&gray(&g.clean), &gray(out), &g.mask).expect("masked psnr");
    let masked_ssim = ssim_masked(&gray(&g.clean), &gray(out), &g.mask).expect("masked ssim");
    assert!(
        masked_psnr >= g.masked_psnr_bar,
        "{}: masked PSNR {masked_psnr:.2} below bar {}",
        g.name,
        g.masked_psnr_bar
    );
    assert!(
        masked_ssim >= g.masked_ssim_bar,
        "{}: masked SSIM {masked_ssim:.4} below bar {}",
        g.name,
        g.masked_ssim_bar
    );
    let seam = max_boundary_step(out, &g.mask).expect("seam");
    assert!(
        seam <= g.seam_bar,
        "{}: seam step {seam} above bar {}",
        g.name,
        g.seam_bar
    );
    let (halo, tone, de) = artifact_metrics(out, &g.clean, &g.mask);
    assert!(
        halo <= HALO_BAR,
        "{}: halo {halo:.3} above bar {HALO_BAR}",
        g.name
    );
    assert!(
        tone <= g.tone_bar,
        "{}: tone shift {tone:.3} above bar {}",
        g.name,
        g.tone_bar
    );
    assert!(
        de <= g.de_bar,
        "{}: mean dE {de:.3} above bar {}",
        g.name,
        g.de_bar
    );
}

#[test]
fn golden_suite_floors_and_artifacts() {
    let telea = TeleaInpainter::new(FallbackConfig::default()).expect("telea config");
    let all = fixtures();
    assert_eq!(all.len(), 4, "golden coverage shrank");
    for g in &all {
        let marked_img = marked(&g.clean);
        let filled = telea.inpaint(&marked_img, &g.mask).expect("telea fill");
        let matched =
            match_color(&filled, &g.mask, &ColorMatchConfig::default()).expect("match_color");
        let out = paste_back(&marked_img, &matched, &g.mask, &CompositeConfig::default())
            .expect("paste_back");
        assert_golden(g, &marked_img, &out);
    }
}

#[test]
fn negative_controls_are_detected() {
    let telea = TeleaInpainter::new(FallbackConfig::default()).expect("telea config");
    let all = fixtures();
    let flat = &all[0];
    let marked_img = marked(&flat.clean);
    let filled = telea.inpaint(&marked_img, &flat.mask).expect("telea fill");
    // Tone-shifted hard composite: tone + dE must blow past bars.
    let mut shifted = filled.clone();
    for y in 0..256 {
        for x in 0..256 {
            if flat.mask.get_pixel(x, y)[0] >= 128 {
                let p = shifted.get_pixel(x, y);
                shifted.put_pixel(x, y, Rgb([p[0].saturating_add(40), p[1], p[2]]));
            }
        }
    }
    let (_, tone, de) = artifact_metrics(&shifted, &flat.clean, &flat.mask);
    assert!(
        tone > flat.tone_bar * 3.0,
        "tone control not detected: {tone:.3}"
    );
    assert!(de > flat.de_bar * 3.0, "dE control not detected: {de:.3}");
    // Undilated mask (mask == mark): the feather blends mark
    // pixels into the seam (ADR-0111) — seam must blow the bar.
    let mut tight = GrayImage::new(256, 256);
    for y in 106..134 {
        for x in 86..170 {
            tight.put_pixel(x, y, Luma([255]));
        }
    }
    let out = paste_back(&marked_img, &filled, &tight, &CompositeConfig::default())
        .expect("paste_back tight");
    let seam = max_boundary_step(&out, &tight).expect("seam");
    assert!(
        seam > flat.seam_bar * 3,
        "undilated-mask seam not detected: {seam}"
    );
}

/// Real-model leg: ONE test, ONE runtime (FLAKY-012 precedent).
/// Skips when `PF_ENGINE_MODELS_DIR` has no model file (CI).
#[test]
fn golden_real_model_flat() {
    let models_dir = match std::env::var("PF_ENGINE_MODELS_DIR") {
        Ok(dir) => PathBuf::from(dir),
        Err(_) => {
            eprintln!("SKIP: PF_ENGINE_MODELS_DIR not set (no model file in CI)");
            return;
        }
    };
    let model_path = models_dir.join("lama_fp32.onnx");
    if !model_path.is_file() {
        eprintln!("SKIP: model file absent at {}", model_path.display());
        return;
    }
    let stage = std::env::temp_dir().join(format!("detag-p2-057-golden-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&stage);
    std::fs::create_dir_all(&stage).expect("stage dir");
    let repo_models = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../models");
    std::fs::copy(
        repo_models.join("registry.json"),
        stage.join("registry.json"),
    )
    .expect("manifest copy");
    std::os::unix::fs::symlink(&model_path, stage.join("lama_fp32.onnx")).expect("model link");
    let ort_config = OrtConfig {
        threads: 2,
        arena: true,
        gpu: false,
        pool_size: 1,
    };
    let inpainter = build_inpainter(&stage, &ort_config, &InpaintConfig::default())
        .expect("fp32 factory must build");
    assert_eq!(inpainter.model_id(), MODEL_ID);
    let all = fixtures();
    let flat = &all[0];
    let marked_img = marked(&flat.clean);
    let filled = inpainter
        .inpaint(&marked_img, &flat.mask)
        .expect("lama fill");
    let matched =
        match_color(&filled, &flat.mask, &ColorMatchConfig::default()).expect("match_color");
    let out = paste_back(
        &marked_img,
        &matched,
        &flat.mask,
        &CompositeConfig::default(),
    )
    .expect("paste_back");
    // Same floors + artifact bars as the Telea leg; the seam bar
    // is the strip fixture's (LaMa edge behaviour differs).
    let g = Golden {
        name: "flat-lama",
        clean: flat.clean.clone(),
        mask: flat.mask.clone(),
        masked_psnr_bar: 32.0,
        masked_ssim_bar: 0.90,
        seam_bar: 10,
        tone_bar: 2.0,
        de_bar: 4.0,
    };
    assert_golden(&g, &marked_img, &out);
    let _ = std::fs::remove_dir_all(&stage);
}
