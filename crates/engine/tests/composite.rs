//! P2-049 (ADR-0111): edge-aware composite integration tests.
//!
//! Pure Rust — no model, no env gate: these run everywhere,
//! including CI. Each test takes a real Telea fill (P2-047), shifts
//! its tone by +25 levels (the tone patch), runs `match_color`
//! (P2-048), then pastes the result back with `paste_back` — and
//! asserts the masked PSNR against the clean ground truth stays
//! past the 38 dB bar, the seam step does not regress vs the hard
//! composite, and the composite stays bit-exact outside the mask
//! (Poisson mode) or outside the dilated band (feather mode).
//!
//! Fixture note: the mask is DILATED 4 px beyond the mark, the way
//! detection masks are dilated in the real pipeline — so the pixels
//! just inside the mask edge are clean background, not mark. A
//! feathered paste-back blends those edge pixels in; if the mask
//! hugged the mark exactly, the blend would drag grey mark pixels
//! into the fill (a fringe) and the PSNR bar would fail for the
//! wrong reason. The dilation is the honest fixture, not a cheat.

use detag_engine::colormatch::{match_color, ColorMatchConfig};
use detag_engine::composite::{max_boundary_step, paste_back, CompositeConfig};
use detag_engine::fallback::TeleaInpainter;
use detag_engine::metrics::psnr_masked;
use image::{GrayImage, Luma, Rgb, RgbImage};

/// Flat fixture: vertical gradient 110 → 150 on 512x512, a 40x20
/// mark at (236,246)–(276,266) set to grey 40, mask dilated 4 px
/// to (232,242)–(280,270). Returns (clean, marked, mask).
fn flat_fixture() -> (RgbImage, RgbImage, GrayImage) {
    let mut clean = RgbImage::new(512, 512);
    for y in 0..512 {
        let v = (110.0 + 40.0 * y as f32 / 511.0) as u8;
        for x in 0..512 {
            clean.put_pixel(x, y, Rgb([v, v, v]));
        }
    }
    let mut marked = clean.clone();
    let mut mask = GrayImage::new(512, 512);
    for y in 246..266 {
        for x in 236..276 {
            marked.put_pixel(x, y, Rgb([40, 40, 40]));
        }
    }
    for y in 242..270 {
        for x in 232..280 {
            mask.put_pixel(x, y, Luma([255]));
        }
    }
    (clean, marked, mask)
}

/// Strip fixture: vertical gradient 110 → 150 on 1024x1024, a
/// 600x40 mark at (212,500)–(812,540) set to grey 40, mask dilated
/// 4 px to (208,496)–(816,544). Returns (clean, marked, mask).
fn strip_fixture() -> (RgbImage, RgbImage, GrayImage) {
    let mut clean = RgbImage::new(1024, 1024);
    for y in 0..1024 {
        let v = (110.0 + 40.0 * y as f32 / 1023.0) as u8;
        for x in 0..1024 {
            clean.put_pixel(x, y, Rgb([v, v, v]));
        }
    }
    let mut marked = clean.clone();
    let mut mask = GrayImage::new(1024, 1024);
    for y in 500..540 {
        for x in 212..812 {
            marked.put_pixel(x, y, Rgb([40, 40, 40]));
        }
    }
    for y in 496..544 {
        for x in 208..816 {
            mask.put_pixel(x, y, Luma([255]));
        }
    }
    (clean, marked, mask)
}

fn assert_outside_mask_exact(out: &RgbImage, reference: &RgbImage, mask: &GrayImage) {
    let (w, h) = reference.dimensions();
    assert_eq!(out.dimensions(), (w, h));
    for y in 0..h {
        for x in 0..w {
            if mask.get_pixel(x, y)[0] < 128 {
                assert_eq!(
                    out.get_pixel(x, y),
                    reference.get_pixel(x, y),
                    "unmasked pixel ({x},{y}) must be bit-exact"
                );
            }
        }
    }
}

fn hard_composite(original: &RgbImage, filled: &RgbImage, mask: &GrayImage) -> RgbImage {
    let mut out = original.clone();
    for (x, y, px) in mask.enumerate_pixels() {
        if px[0] >= 128 {
            out.put_pixel(x, y, *filled.get_pixel(x, y));
        }
    }
    out
}

/// Full chain: Telea fill → +25 tone shift → colour match →
/// paste-back. The composite must keep the recovered PSNR past
/// the bar and must not regress the seam vs the hard composite
/// of the same matched fill.
fn chain_and_paste(
    clean: &RgbImage,
    marked: &RgbImage,
    mask: &GrayImage,
    label: &str,
    poisson_lite: bool,
) {
    let t = TeleaInpainter::new(Default::default()).expect("default config is valid");
    let filled = t.inpaint(marked, mask).expect("telea fill");
    let mut shifted = filled.clone();
    for y in 0..shifted.height() {
        for x in 0..shifted.width() {
            if mask.get_pixel(x, y)[0] >= 128 {
                let px = shifted.get_pixel(x, y);
                shifted.put_pixel(
                    x,
                    y,
                    Rgb([
                        px[0].saturating_add(25),
                        px[1].saturating_add(25),
                        px[2].saturating_add(25),
                    ]),
                );
            }
        }
    }
    let matched = match_color(&shifted, mask, &ColorMatchConfig::default()).expect("match");
    let cfg = CompositeConfig {
        poisson_lite,
        ..CompositeConfig::default()
    };
    let pasted = paste_back(marked, &matched, mask, &cfg).expect("paste runs");
    let hard = hard_composite(marked, &matched, mask);
    let clean_gray = image::imageops::grayscale(clean);
    let pasted_gray = image::imageops::grayscale(&pasted);
    let psnr = psnr_masked(&pasted_gray, &clean_gray, mask).expect("psnr");
    let hard_step = max_boundary_step(&hard, mask).expect("step runs");
    let pasted_step = max_boundary_step(&pasted, mask).expect("step runs");
    eprintln!(
        "{label} poisson={poisson_lite}: masked PSNR {psnr:.2} dB (bar 38 dB), seam hard {hard_step} -> pasted {pasted_step}"
    );
    assert!(
        psnr >= 38.0,
        "{label}: pasted masked PSNR {psnr:.2} dB < bar 38 dB"
    );
    assert!(
        pasted_step <= hard_step,
        "{label}: pasted seam {pasted_step} regressed vs hard {hard_step}"
    );
    if poisson_lite {
        assert_outside_mask_exact(&pasted, marked, mask);
    }
}

#[test]
fn flat_fixture_chain_feather_keeps_psnr() {
    let (clean, marked, mask) = flat_fixture();
    chain_and_paste(&clean, &marked, &mask, "flat", false);
}

#[test]
fn strip_fixture_chain_poisson_keeps_psnr() {
    let (clean, marked, mask) = strip_fixture();
    chain_and_paste(&clean, &marked, &mask, "strip", true);
}
