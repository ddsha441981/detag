//! P2-047 (ADR-0109): Telea fallback integration tests.
//!
//! Pure Rust — no model, no env gate: these run everywhere,
//! including CI. The flat fixture gates the 38 dB bar (the
//! P2-045 yardstick); the strip fixture gates the realistic
//! text-line mark at the same bar; both assert the composite
//! stays bit-exact outside the mask and the outcome is Pass.

use detag_engine::fallback::{FallbackOutcome, TeleaInpainter, PSNR_FLOOR_DB, SSIM_FLOOR};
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

/// The composite is bit-exact outside the mask by construction:
/// every unmasked pixel of the output must equal the marked
/// input byte-for-byte.
fn assert_outside_mask_exact(out: &RgbImage, marked: &RgbImage, mask: &GrayImage) {
    let (w, h) = marked.dimensions();
    assert_eq!(out.dimensions(), (w, h));
    for y in 0..h {
        for x in 0..w {
            if mask.get_pixel(x, y)[0] < 128 {
                assert_eq!(
                    out.get_pixel(x, y),
                    marked.get_pixel(x, y),
                    "unmasked pixel ({x},{y}) must be bit-exact"
                );
            }
        }
    }
}

/// The AC gate (ADR-0109 §3): on the flat-gradient fixture the
/// fallback passes the floors — masked PSNR >= 38 dB, masked
/// SSIM >= 0.98, outcome Pass — and the composite is bit-exact
/// outside the mask.
#[test]
fn flat_fixture_passes_the_floors() {
    let (clean, marked, mask) = flat_fixture();
    let t = TeleaInpainter::new(Default::default()).expect("default config is valid");
    let (out, assessment) = t
        .inpaint_assessed(&marked, &mask, Some(&clean))
        .expect("assessed");
    assert_outside_mask_exact(&out, &marked, &mask);
    let psnr = assessment.psnr_masked.expect("psnr with ground truth");
    let ssim = assessment.ssim_masked.expect("ssim with ground truth");
    eprintln!(
        "flat fixture: masked PSNR {psnr:.2} dB (bar {PSNR_FLOOR_DB}), masked SSIM {ssim:.4} (floor {SSIM_FLOOR}), max distance {:.1} px, ring stddev {:.2}",
        assessment.max_fill_distance_px, assessment.boundary_stddev
    );
    assert_eq!(assessment.outcome, FallbackOutcome::Pass);
    assert!(
        psnr >= PSNR_FLOOR_DB,
        "flat-fixture masked PSNR {psnr:.2} dB < bar {PSNR_FLOOR_DB} dB"
    );
    assert!(
        ssim >= SSIM_FLOOR,
        "flat-fixture masked SSIM {ssim:.4} < floor {SSIM_FLOOR}"
    );
}

/// The realistic-mark gate (ADR-0109 §3): a 600x40 text line on
/// the 1024 gradient passes the same floors — the fallback must
/// handle the mark shape it will actually see, not just the
/// small flat-fixture hole.
#[test]
fn strip_fixture_passes_the_floors() {
    let (clean, marked, mask) = strip_fixture();
    let t = TeleaInpainter::new(Default::default()).expect("default config is valid");
    let (out, assessment) = t
        .inpaint_assessed(&marked, &mask, Some(&clean))
        .expect("assessed");
    assert_outside_mask_exact(&out, &marked, &mask);
    let psnr = assessment.psnr_masked.expect("psnr with ground truth");
    let ssim = assessment.ssim_masked.expect("ssim with ground truth");
    eprintln!(
        "strip fixture: masked PSNR {psnr:.2} dB (bar {PSNR_FLOOR_DB}), masked SSIM {ssim:.4} (floor {SSIM_FLOOR}), max distance {:.1} px, ring stddev {:.2}",
        assessment.max_fill_distance_px, assessment.boundary_stddev
    );
    assert_eq!(assessment.outcome, FallbackOutcome::Pass);
    assert!(
        psnr >= PSNR_FLOOR_DB,
        "strip-fixture masked PSNR {psnr:.2} dB < bar {PSNR_FLOOR_DB} dB"
    );
    assert!(
        ssim >= SSIM_FLOOR,
        "strip-fixture masked SSIM {ssim:.4} < floor {SSIM_FLOOR}"
    );
}
