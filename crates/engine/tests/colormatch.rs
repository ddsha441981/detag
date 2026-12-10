//! P2-048 (ADR-0110): colour-match integration tests.
//!
//! Pure Rust — no model, no env gate: these run everywhere,
//! including CI. Each test takes a real Telea fill (P2-047), shifts
//! its tone by +25 levels (the tone patch the pass must remove),
//! runs `match_color`, and asserts the masked PSNR against the
//! clean ground truth recovers past the 38 dB bar — and that the
//! composite stays bit-exact outside the mask.

use detag_engine::colormatch::{match_color, ColorMatchConfig};
use detag_engine::fallback::TeleaInpainter;
use detag_engine::metrics::psnr_masked;
use image::{GrayImage, Luma, Rgb, RgbImage};

/// The flat-gradient fixture, the P2-045 construction (vertical
/// gradient 110 → 150, 40x20 mark at (236,246)–(276,266) set to
/// grey 40). Returns (clean, marked, mask).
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
            mask.put_pixel(x, y, Luma([255]));
        }
    }
    (clean, marked, mask)
}

/// The strip fixture, the P2-046 construction (vertical gradient
/// 110 → 150 on 1024x1024, a 600x40 mark at (212,500)–(812,540)
/// set to grey 40 — a text line). Returns (clean, marked, mask).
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

/// Shift every filled pixel +25 levels (the tone patch), then
/// recover with the colour match and measure against ground truth.
fn shift_and_recover(clean: &RgbImage, marked: &RgbImage, mask: &GrayImage, label: &str) {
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
    assert_outside_mask_exact(&matched, &shifted, mask);
    let clean_gray = image::imageops::grayscale(clean);
    let shifted_gray = image::imageops::grayscale(&shifted);
    let matched_gray = image::imageops::grayscale(&matched);
    let psnr_before = psnr_masked(&shifted_gray, &clean_gray, mask).expect("psnr before");
    let psnr_after = psnr_masked(&matched_gray, &clean_gray, mask).expect("psnr after");
    eprintln!(
        "{label}: masked PSNR shifted {psnr_before:.2} dB -> matched {psnr_after:.2} dB (bar 38 dB)"
    );
    assert!(
        psnr_after >= 38.0,
        "{label}: matched masked PSNR {psnr_after:.2} dB < bar 38 dB"
    );
    assert!(
        psnr_after - psnr_before >= 10.0,
        "{label}: match recovered only {psnr_after:.2} - {psnr_before:.2} dB (< 10 dB)"
    );
}

#[test]
fn flat_fixture_tone_shift_recovers() {
    let (clean, marked, mask) = flat_fixture();
    shift_and_recover(&clean, &marked, &mask, "flat");
}

#[test]
fn strip_fixture_tone_shift_recovers() {
    let (clean, marked, mask) = strip_fixture();
    shift_and_recover(&clean, &marked, &mask, "strip");
}
