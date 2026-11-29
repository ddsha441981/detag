//! Binary morphology on masks — dilate / erode / open / close
//! (P2-013, ADR-0081).
//!
//! The ops run on the same row-major `bool` masks the RLE codec
//! (P2-012) speaks, and on RLE runs directly, so callers never
//! hand-roll the mask <-> runs roundtrip. Underneath, the work is
//! delegated to `imageproc::morphology` — the tech-stack doc pins
//! "Mask ops: `imageproc` morphology + custom feather/blend" —
//! with one deliberate choice the ticket's spec leaves open: the
//! structuring norm is **LInf** (the square), so a radius `k`
//! means "a `k`-pixel band in every direction", which is what
//! "policy radius" means everywhere else in the kit (the metric
//! fairness dilation in `05-QUALITY/02-quality-benchmarks.md`).
//! L1 would give a diamond and L2 a disk-ish shape with a ceiling
//! quirk for `k <= 2` (see the imageproc docs), neither of which
//! is a uniform band.
//!
//! # Radii are config, not constants
//!
//! The quality policy (`02-REQUIREMENTS/04-quality-policy.md`
//! §7) names the dilation radius as tunable but never numbers it
//! — there is no numeric "policy radius" anywhere in the kit, so
//! this ticket CHOOSES the defaults and pins them in ADR-0081:
//! dilate 2 (the metric-fairness band: exclude a 2 px ring around
//! the mask edge from the unmasked comparison), erode / open /
//! close 1 (the smallest useful cleanup: 1 px specks, 1 px gaps).
//! The values live in [`MorphologyConfig`], fed from the
//! `PF_MORPH_*` env vars (`crates/core/src/config.rs`), capped at
//! [`MAX_MORPH_RADIUS`] = 64 — a structuring radius above 64 px
//! is outside any realistic mask cleanup or metric band, and the
//! cap keeps a misconfigured radius from silently becoming a
//! different operation. Changing a default needs an ADR + the
//! golden suite green, per the policy.
//!
//! # What this does NOT do
//!
//! No caller yet: the metrics module that dilates masks for fair
//! SSIM/PSNR (E2.7) and P2-014 (feather + blend) consume these
//! ops — like the P2-003–P2-012 parse-only pieces, this ticket
//! ships the ops + their proof and no fake caller was invented to
//! hide that. No fuzz target: the ops take no untrusted bytes —
//! the mask is validated before any allocation and the radius is
//! a `u8` — and the RLE decode leg they ride on is already
//! fuzzed (P2-012). No packed-byte wire form: the runs `Vec<u32>`
//! IS the wire form (P2-012).

use crate::region::{MAX_REGION_DIMENSION, MAX_REGION_PIXELS};
use crate::rle::{decode_rle, encode_rle, RleError};

/// Largest structuring radius any op accepts (ADR-0081 §3).
/// Re-exported from core config — the single source of truth
/// (the boot validator in `detag_core::config` enforces the same
/// bound, so the two can never disagree).
pub use detag_core::config::MAX_MORPH_RADIUS;

/// The four morphology ops, in the order the ticket lists them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MorphOp {
    /// Grow the foreground by `radius` (LInf square).
    Dilate,
    /// Shrink the foreground by `radius` (LInf square).
    Erode,
    /// Erode then dilate: removes specks smaller than the radius
    /// without moving large shapes.
    Open,
    /// Dilate then erode: fills gaps smaller than the radius
    /// without moving large shapes.
    Close,
}

/// Why a morphology op failed. No panics: every rejection is a
/// value.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum MorphologyError {
    /// The dims are outside 1..=8000 per side or exceed 64 MP
    /// (the P2-006 caps, shared with the RLE codec).
    #[error("morphology mask dims {0}x{1} are outside 1..=8000 per side or exceed 64 MP")]
    InvalidDims(u32, u32),
    /// The mask slice does not hold exactly `width * height`
    /// pixels.
    #[error("morphology mask length {0} does not match dims {1}x{2} ({3} px)")]
    LengthMismatch(usize, u32, u32, u64),
    /// The radius is above [`MAX_MORPH_RADIUS`].
    #[error("morphology radius {0} exceeds the {1} px cap")]
    RadiusTooLarge(u8, u8),
    /// The runs vector violates the RLE wire convention.
    #[error("morphology runs are invalid: {0}")]
    InvalidRuns(#[from] RleError),
}

/// Per-op structuring radii, in pixels (LInf square).
///
/// Defaults (ADR-0081 §3): dilate 2 — the metric-fairness band;
/// erode / open / close 1 — the smallest useful cleanup. Fed
/// from `PF_MORPH_DILATE_RADIUS` / `PF_MORPH_ERODE_RADIUS` /
/// `PF_MORPH_OPEN_RADIUS` / `PF_MORPH_CLOSE_RADIUS`
/// (`crates/core/src/config.rs`); each value is validated to
/// `0..=MAX_MORPH_RADIUS` at boot, so a bad env var fails the
/// service start instead of silently changing mask geometry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MorphologyConfig {
    /// Dilation radius — the metric-fairness band (default 2).
    pub dilate_radius: u8,
    /// Erosion radius (default 1).
    pub erode_radius: u8,
    /// Opening radius (default 1).
    pub open_radius: u8,
    /// Closing radius (default 1).
    pub close_radius: u8,
}

impl Default for MorphologyConfig {
    fn default() -> Self {
        Self {
            dilate_radius: 2,
            erode_radius: 1,
            open_radius: 1,
            close_radius: 1,
        }
    }
}

impl MorphologyConfig {
    /// The radius this config assigns to `op`.
    pub fn radius_for(&self, op: MorphOp) -> u8 {
        match op {
            MorphOp::Dilate => self.dilate_radius,
            MorphOp::Erode => self.erode_radius,
            MorphOp::Open => self.open_radius,
            MorphOp::Close => self.close_radius,
        }
    }

    /// Validate all four radii against the cap. A radius above
    /// [`MAX_MORPH_RADIUS`] is a config error, never a silent
    /// clamp — clamping would change mask geometry without
    /// telling the operator.
    pub fn validate(&self) -> Result<(), MorphologyError> {
        for radius in [
            self.dilate_radius,
            self.erode_radius,
            self.open_radius,
            self.close_radius,
        ] {
            if radius > MAX_MORPH_RADIUS {
                return Err(MorphologyError::RadiusTooLarge(radius, MAX_MORPH_RADIUS));
            }
        }
        Ok(())
    }

    /// Build the config from the service settings. The caller
    /// (worker / metrics, E2.7) owns the `Settings`; this is the
    /// only bridge, so engine tests can construct the config
    /// directly without a settings object.
    pub fn from_settings(settings: &detag_core::config::Settings) -> Self {
        Self {
            dilate_radius: settings.morph_dilate_radius,
            erode_radius: settings.morph_erode_radius,
            open_radius: settings.morph_open_radius,
            close_radius: settings.morph_close_radius,
        }
    }
}

/// Validate dims against the caps and return the pixel count.
/// The same rule as the RLE codec (`rle::checked_area`, kept
/// private there), so the two can never disagree about what "in
/// bounds" means.
fn checked_area(width: u32, height: u32) -> Result<u64, MorphologyError> {
    if width == 0 || width > MAX_REGION_DIMENSION || height == 0 || height > MAX_REGION_DIMENSION {
        return Err(MorphologyError::InvalidDims(width, height));
    }
    let area = u64::from(width) * u64::from(height);
    if area > MAX_REGION_PIXELS {
        return Err(MorphologyError::InvalidDims(width, height));
    }
    Ok(area)
}

fn check_mask(mask: &[bool], width: u32, height: u32) -> Result<u64, MorphologyError> {
    let area = checked_area(width, height)?;
    if mask.len() as u64 != area {
        return Err(MorphologyError::LengthMismatch(
            mask.len(),
            width,
            height,
            area,
        ));
    }
    Ok(area)
}

fn check_radius(radius: u8) -> Result<(), MorphologyError> {
    if radius > MAX_MORPH_RADIUS {
        return Err(MorphologyError::RadiusTooLarge(radius, MAX_MORPH_RADIUS));
    }
    Ok(())
}

/// Apply `op` at `radius` to a row-major binary mask.
///
/// Radius 0 is the identity for all four ops (short-circuited
/// before any imageproc call — a zero structuring element moves
/// nothing, so there is no distance transform to run).
/// The output is a fresh `Vec<bool>` of the same dims; the input
/// is never mutated.
///
/// # Degenerate masks (ADR-0081 §4)
///
/// Two short-circuits sit in front of imageproc, because its
/// distance transform has no seed pixel to measure from on a
/// uniform mask and falls back to `width + height` as the
/// distance — so `dilate` of an empty 1x1 mask at radius 2
/// returns FOREGROUND, and `erode` of a full 1x1 at radius 2
/// returns EMPTY (both wrong, both found by the targeted proof).
/// An empty mask maps to empty under all four ops, and a full
/// mask maps to full under all four ops — the convention the
/// rest of this module already follows (see below), so the
/// short-circuits change no non-degenerate result.
///
/// # Boundary convention
///
/// The structuring element is clipped to the image: erosion
/// removes only pixels with BACKGROUND within `radius` INSIDE
/// the image — a foreground region touching the border keeps its
/// border pixels, because imageproc measures distance to
/// background pixels that exist, not to the outside world. (A
/// full mask therefore erodes to itself.) Callers that need
/// border-aware erosion must pad the mask first; no caller does
/// today.
pub fn apply_morphology(
    mask: &[bool],
    width: u32,
    height: u32,
    op: MorphOp,
    radius: u8,
) -> Result<Vec<bool>, MorphologyError> {
    check_mask(mask, width, height)?;
    check_radius(radius)?;
    if radius == 0 {
        return Ok(mask.to_vec());
    }
    // Degenerate masks (ADR-0081 §4): imageproc's distance
    // transform has no seed pixel on a uniform mask and falls
    // back to `width + height` as the distance, which flips the
    // result when `radius >= width + height` (empty 1x1 dilates
    // to foreground, full 1x1 erodes to empty). Short-circuit
    // both, in the convention this module already follows.
    if !mask.iter().any(|&p| p) {
        return Ok(vec![false; mask.len()]);
    }
    if mask.iter().all(|&p| p) {
        return Ok(vec![true; mask.len()]);
    }
    // Open/close compose the primitive ops through THIS
    // function, not through imageproc's `open`/`close`: the
    // intermediate can be a uniform mask (erode empties a small
    // mask, dilate fills one), and the same no-seed quirk would
    // fire inside imageproc's second leg. Composing here runs
    // the short-circuits on the intermediate too.
    if op == MorphOp::Open {
        let eroded = apply_morphology(mask, width, height, MorphOp::Erode, radius)?;
        return apply_morphology(&eroded, width, height, MorphOp::Dilate, radius);
    }
    if op == MorphOp::Close {
        let dilated = apply_morphology(mask, width, height, MorphOp::Dilate, radius)?;
        return apply_morphology(&dilated, width, height, MorphOp::Erode, radius);
    }
    // Bridge to imageproc's GrayImage: foreground is 255,
    // background is 0 — the only values the morphology fns read
    // (a pixel is foreground iff non-zero).
    let mut image = image::GrayImage::new(width, height);
    for (i, &pixel) in mask.iter().enumerate() {
        if pixel {
            image[((i as u32) % width, (i as u32) / width)] = image::Luma([255u8]);
        }
    }
    let out = match op {
        MorphOp::Dilate => {
            imageproc::morphology::dilate(&image, imageproc::distance_transform::Norm::LInf, radius)
        }
        MorphOp::Erode => {
            imageproc::morphology::erode(&image, imageproc::distance_transform::Norm::LInf, radius)
        }
        // Open/close never reach here — they compose above, so
        // the intermediate uniform mask gets the short-circuit.
        MorphOp::Open | MorphOp::Close => unreachable!(),
    };
    Ok(out.pixels().map(|p| p[0] != 0).collect())
}

/// Grow the foreground by `radius` (LInf square).
pub fn dilate_mask(
    mask: &[bool],
    width: u32,
    height: u32,
    radius: u8,
) -> Result<Vec<bool>, MorphologyError> {
    apply_morphology(mask, width, height, MorphOp::Dilate, radius)
}

/// Shrink the foreground by `radius` (LInf square).
pub fn erode_mask(
    mask: &[bool],
    width: u32,
    height: u32,
    radius: u8,
) -> Result<Vec<bool>, MorphologyError> {
    apply_morphology(mask, width, height, MorphOp::Erode, radius)
}

/// Erode then dilate at `radius`.
pub fn open_mask(
    mask: &[bool],
    width: u32,
    height: u32,
    radius: u8,
) -> Result<Vec<bool>, MorphologyError> {
    apply_morphology(mask, width, height, MorphOp::Open, radius)
}

/// Dilate then erode at `radius`.
pub fn close_mask(
    mask: &[bool],
    width: u32,
    height: u32,
    radius: u8,
) -> Result<Vec<bool>, MorphologyError> {
    apply_morphology(mask, width, height, MorphOp::Close, radius)
}

/// Apply `op` at `radius` to RLE runs directly: decode, apply,
/// re-encode. The output runs are canonical (P2-012
/// encode-then-decode identity), so they always validate.
pub fn apply_morphology_runs(
    runs: &[u32],
    width: u32,
    height: u32,
    op: MorphOp,
    radius: u8,
) -> Result<Vec<u32>, MorphologyError> {
    let mask = decode_rle(runs, width, height)?;
    let out = apply_morphology(&mask, width, height, op, radius)?;
    Ok(encode_rle(&out, width, height)?)
}

/// Dilate RLE runs by `radius`.
pub fn dilate_runs(
    runs: &[u32],
    width: u32,
    height: u32,
    radius: u8,
) -> Result<Vec<u32>, MorphologyError> {
    apply_morphology_runs(runs, width, height, MorphOp::Dilate, radius)
}

/// Erode RLE runs by `radius`.
pub fn erode_runs(
    runs: &[u32],
    width: u32,
    height: u32,
    radius: u8,
) -> Result<Vec<u32>, MorphologyError> {
    apply_morphology_runs(runs, width, height, MorphOp::Erode, radius)
}

/// Open RLE runs at `radius`.
pub fn open_runs(
    runs: &[u32],
    width: u32,
    height: u32,
    radius: u8,
) -> Result<Vec<u32>, MorphologyError> {
    apply_morphology_runs(runs, width, height, MorphOp::Open, radius)
}

/// Close RLE runs at `radius`.
pub fn close_runs(
    runs: &[u32],
    width: u32,
    height: u32,
    radius: u8,
) -> Result<Vec<u32>, MorphologyError> {
    apply_morphology_runs(runs, width, height, MorphOp::Close, radius)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rle::validate_runs;

    /// The P2-011 example mask, reused from the codec tests: 4x2,
    /// row 0 = `00##`, row 1 = `##00` — runs `[2, 4, 2]`.
    fn example_mask() -> Vec<bool> {
        vec![
            false, false, true, true, //
            true, true, false, false,
        ]
    }

    /// Render a mask as rows of `#`/`.`, for readable failures.
    fn show(mask: &[bool], width: u32) -> String {
        mask.chunks(width as usize)
            .map(|row| {
                row.iter()
                    .map(|&p| if p { '#' } else { '.' })
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Deterministic xorshift64 — the property test needs a PRNG
    /// and the engine has no `rand` dep, so it owns a seeded one
    /// (the P2-012 precedent: the 1000 cases are identical on
    /// every run).
    struct XorShift64(u64);

    impl XorShift64 {
        fn next(&mut self) -> u64 {
            let mut x = self.0;
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            self.0 = x;
            x
        }
    }

    #[test]
    fn radius_zero_is_the_identity_for_all_ops() {
        let mask = example_mask();
        for op in [
            MorphOp::Dilate,
            MorphOp::Erode,
            MorphOp::Open,
            MorphOp::Close,
        ] {
            assert_eq!(
                apply_morphology(&mask, 4, 2, op, 0).expect("identity"),
                mask,
                "radius 0 must be the identity for {op:?}"
            );
            assert_eq!(
                apply_morphology_runs(&[2, 4, 2], 4, 2, op, 0).expect("identity"),
                vec![2, 4, 2],
                "radius-0 runs form must roundtrip for {op:?}"
            );
        }
    }

    #[test]
    fn dilate_single_pixel_linf_square() {
        // One foreground pixel in a 5x5 field: LInf radius 1 is
        // the 3x3 block, radius 2 the 5x5 block.
        let mut mask = vec![false; 25];
        mask[12] = true;
        let d1 = dilate_mask(&mask, 5, 5, 1).expect("dilates");
        let expected1 = [".....", ".###.", ".###.", ".###.", "....."].join("\n");
        assert_eq!(show(&d1, 5), expected1);
        let d2 = dilate_mask(&mask, 5, 5, 2).expect("dilates");
        assert!(d2.iter().all(|&p| p), "radius 2 covers the field");
    }

    #[test]
    fn erode_never_eats_the_image_border() {
        // Boundary convention (ADR-0081 §4): the structuring
        // element is clipped to the image — erosion removes only
        // pixels with background within the radius INSIDE the
        // image. A full mask has no background at all, so it
        // erodes to itself; a lone pixel surrounded by background
        // still erodes to empty.
        let mask = vec![true; 25];
        assert_eq!(
            erode_mask(&mask, 5, 5, 1).expect("erodes"),
            mask,
            "a full mask has no background to erode from"
        );
        assert_eq!(
            erode_mask(&mask, 5, 5, 2).expect("erodes"),
            mask,
            "same at radius 2"
        );
        let mut single = vec![false; 25];
        single[12] = true;
        assert!(erode_mask(&single, 5, 5, 1)
            .expect("erodes")
            .iter()
            .all(|&p| !p));
        // A 3x3 block inside a 1 px background border erodes to
        // its 1 px core — interior background is what erosion
        // measures against.
        let mut block = vec![false; 25];
        for y in 1..4 {
            for x in 1..4 {
                block[y * 5 + x] = true;
            }
        }
        let mut core = vec![false; 25];
        core[12] = true;
        assert_eq!(erode_mask(&block, 5, 5, 1).expect("erodes"), core);
    }

    #[test]
    fn degenerate_1x1_masks_are_total_at_any_radius() {
        // The no-seed quirk (ADR-0081 §4): without the
        // short-circuits, imageproc dilates an empty 1x1 at
        // radius >= 2 to foreground and erodes a full 1x1 at
        // radius >= 2 to empty (its fallback distance is
        // `width + height` = 2). Both must stay put.
        for radius in [0u8, 1, 2, 64] {
            for op in [
                MorphOp::Dilate,
                MorphOp::Erode,
                MorphOp::Open,
                MorphOp::Close,
            ] {
                assert_eq!(
                    apply_morphology(&[false], 1, 1, op, radius).expect("empty"),
                    vec![false],
                    "empty 1x1 stays empty under {op:?} r={radius}"
                );
                assert_eq!(
                    apply_morphology(&[true], 1, 1, op, radius).expect("full"),
                    vec![true],
                    "full 1x1 stays full under {op:?} r={radius}"
                );
            }
        }
    }

    #[test]
    fn empty_stays_empty_and_full_stays_full() {
        let empty = vec![false; 16];
        let full = vec![true; 16];
        for op in [
            MorphOp::Dilate,
            MorphOp::Erode,
            MorphOp::Open,
            MorphOp::Close,
        ] {
            assert!(
                apply_morphology(&empty, 4, 4, op, 2)
                    .expect("empty")
                    .iter()
                    .all(|&p| !p),
                "empty stays empty under {op:?}"
            );
        }
        // Full under dilate / open / close stays full; erode is
        // the only op that can eat a full mask (from the border).
        for op in [MorphOp::Dilate, MorphOp::Open, MorphOp::Close] {
            assert!(
                apply_morphology(&full, 4, 4, op, 2)
                    .expect("full")
                    .iter()
                    .all(|&p| p),
                "full stays full under {op:?}"
            );
        }
    }

    #[test]
    fn open_removes_specks_and_close_fills_pinholes() {
        // A 1 px speck on a 5x5 background: open(1) deletes it.
        let mut speck = vec![false; 25];
        speck[12] = true;
        assert!(open_mask(&speck, 5, 5, 1)
            .expect("opens")
            .iter()
            .all(|&p| !p));
        // A 1 px pinhole in a full mask: close(1) fills it.
        let mut hole = vec![true; 25];
        hole[12] = false;
        assert!(close_mask(&hole, 5, 5, 1)
            .expect("closes")
            .iter()
            .all(|&p| p));
    }

    #[test]
    fn open_and_close_are_idempotent() {
        // Idempotence is the ticket's AC: a second open/close at
        // the same radius must change nothing.
        let masks: Vec<(Vec<bool>, u32, u32)> = vec![
            (example_mask(), 4, 2),
            ((0..64).map(|i| (i / 8 + i % 8) % 2 == 0).collect(), 8, 8),
            ((0..64).map(|i| i % 3 == 0).collect(), 8, 8),
            ((0..25).map(|i| i % 2 == 0).collect(), 5, 5),
        ];
        for (mask, w, h) in &masks {
            for radius in [1u8, 2, 3] {
                let opened = open_mask(mask, *w, *h, radius).expect("opens");
                assert_eq!(
                    open_mask(&opened, *w, *h, radius).expect("re-opens"),
                    opened,
                    "open must be idempotent ({}x{}, r={radius})",
                    w,
                    h
                );
                let closed = close_mask(mask, *w, *h, radius).expect("closes");
                assert_eq!(
                    close_mask(&closed, *w, *h, radius).expect("re-closes"),
                    closed,
                    "close must be idempotent ({}x{}, r={radius})",
                    w,
                    h
                );
            }
        }
    }

    #[test]
    fn dilate_and_erode_are_not_idempotent_but_compose_by_radius() {
        // Dilate is NOT idempotent — each application grows the
        // mask — but under LInf the growth composes exactly:
        // dilate(dilate(m, 1), 1) == dilate(m, 2). Same for erode.
        let mut mask = vec![false; 25];
        mask[12] = true;
        let twice = dilate_mask(&dilate_mask(&mask, 5, 5, 1).expect("d1"), 5, 5, 1).expect("d2");
        assert_eq!(twice, dilate_mask(&mask, 5, 5, 2).expect("d2 direct"));
        assert_ne!(twice, dilate_mask(&mask, 5, 5, 1).expect("d1"));
        // Erode composition needs a mask with background: a 3x3
        // block in a 5x5 field erodes to its 1 px core at radius
        // 1, and to empty at radius 2 — composing 1+1 agrees.
        let mut block = vec![false; 25];
        for y in 1..4 {
            for x in 1..4 {
                block[y * 5 + x] = true;
            }
        }
        let e_twice = erode_mask(&erode_mask(&block, 5, 5, 1).expect("e1"), 5, 5, 1).expect("e2");
        assert_eq!(e_twice, erode_mask(&block, 5, 5, 2).expect("e2 direct"));
        assert!(e_twice.iter().all(|&p| !p), "radius 2 eats the block");
    }

    #[test]
    fn inclusion_bounds_hold() {
        // open(m) ⊆ m ⊆ close(m) and erode(m) ⊆ m ⊆ dilate(m),
        // element-wise, on every fixture.
        let masks: Vec<(Vec<bool>, u32, u32)> = vec![
            (example_mask(), 4, 2),
            ((0..64).map(|i| (i / 8 + i % 8) % 2 == 0).collect(), 8, 8),
            ((0..64).map(|i| i % 5 < 2).collect(), 8, 8),
        ];
        for (mask, w, h) in &masks {
            for radius in [1u8, 2, 3] {
                let opened = open_mask(mask, *w, *h, radius).expect("opens");
                let closed = close_mask(mask, *w, *h, radius).expect("closes");
                let dilated = dilate_mask(mask, *w, *h, radius).expect("dilates");
                let eroded = erode_mask(mask, *w, *h, radius).expect("erodes");
                for i in 0..mask.len() {
                    assert!(!opened[i] || mask[i], "open ⊆ mask");
                    assert!(!mask[i] || closed[i], "mask ⊆ close");
                    assert!(!eroded[i] || mask[i], "erode ⊆ mask");
                    assert!(!mask[i] || dilated[i], "mask ⊆ dilate");
                }
                // Monotone in radius: a bigger radius can only
                // grow the dilation.
                let dilated_bigger = dilate_mask(mask, *w, *h, radius + 1).expect("dilates bigger");
                for i in 0..mask.len() {
                    assert!(!dilated[i] || dilated_bigger[i], "dilate monotone");
                }
            }
        }
    }

    #[test]
    fn runs_form_matches_mask_form_and_reencodes_valid() {
        let mask = example_mask();
        for op in [
            MorphOp::Dilate,
            MorphOp::Erode,
            MorphOp::Open,
            MorphOp::Close,
        ] {
            for radius in [1u8, 2] {
                let via_runs =
                    apply_morphology_runs(&[2, 4, 2], 4, 2, op, radius).expect("runs op");
                let via_mask = encode_rle(
                    &apply_morphology(&mask, 4, 2, op, radius).expect("mask op"),
                    4,
                    2,
                )
                .expect("encodes");
                assert_eq!(
                    via_runs, via_mask,
                    "runs == mask form for {op:?} r={radius}"
                );
                validate_runs(&via_runs, 4, 2).expect("output runs validate");
            }
        }
    }

    #[test]
    fn invalid_inputs_are_typed_errors_not_panics() {
        let mask = vec![true; 6];
        assert_eq!(
            dilate_mask(&mask, 0, 2, 1),
            Err(MorphologyError::InvalidDims(0, 2))
        );
        assert_eq!(
            dilate_mask(&mask, 8001, 1, 1),
            Err(MorphologyError::InvalidDims(8001, 1))
        );
        assert_eq!(
            dilate_mask(&mask, 8000, 8001, 1),
            Err(MorphologyError::InvalidDims(8000, 8001))
        );
        assert_eq!(
            dilate_mask(&mask, 3, 3, 1),
            Err(MorphologyError::LengthMismatch(6, 3, 3, 9))
        );
        assert_eq!(
            dilate_mask(&mask, 3, 2, 65),
            Err(MorphologyError::RadiusTooLarge(65, MAX_MORPH_RADIUS))
        );
        assert_eq!(
            dilate_mask(&mask, 3, 2, 64),
            Ok(vec![true; 6]),
            "radius 64 is the cap, and a full mask dilates to itself"
        );
        // Bad runs surface as the RLE error, wrapped.
        assert!(matches!(
            dilate_runs(&[1, 1], 3, 2, 1),
            Err(MorphologyError::InvalidRuns(_))
        ));
    }

    #[test]
    fn config_defaults_and_validation() {
        let cfg = MorphologyConfig::default();
        assert_eq!(cfg.dilate_radius, 2);
        assert_eq!(cfg.erode_radius, 1);
        assert_eq!(cfg.open_radius, 1);
        assert_eq!(cfg.close_radius, 1);
        assert_eq!(cfg.radius_for(MorphOp::Dilate), 2);
        assert_eq!(cfg.radius_for(MorphOp::Close), 1);
        assert!(cfg.validate().is_ok());
        let mut bad = cfg;
        bad.dilate_radius = 65;
        assert_eq!(
            bad.validate(),
            Err(MorphologyError::RadiusTooLarge(65, MAX_MORPH_RADIUS))
        );
        // The Settings bridge carries the service defaults.
        let settings = detag_core::config::Settings::default();
        assert_eq!(MorphologyConfig::from_settings(&settings), cfg);
    }

    #[test]
    fn property_idempotence_and_bounds_1000_cases() {
        // Seeded xorshift, dims 1..=32, radius 0..=3: on every
        // random mask, open/close are idempotent, the inclusion
        // bounds hold, and the runs form agrees with the mask
        // form. This is the AC ("idempotence bounds tested") at
        // property scale, not just on fixtures.
        let mut rng = XorShift64(0x9E3779B97F4A7C15);
        for case in 0..1000 {
            let width = 1 + (rng.next() % 32) as u32;
            let height = 1 + (rng.next() % 32) as u32;
            let area = (width * height) as usize;
            let mask: Vec<bool> = (0..area).map(|_| rng.next().is_multiple_of(2)).collect();
            let radius = (rng.next() % 4) as u8;
            let opened = open_mask(&mask, width, height, radius).expect("opens");
            let closed = close_mask(&mask, width, height, radius).expect("closes");
            assert_eq!(
                open_mask(&opened, width, height, radius).expect("re-opens"),
                opened,
                "open idempotent, case {case} ({width}x{height} r={radius})"
            );
            assert_eq!(
                close_mask(&closed, width, height, radius).expect("re-closes"),
                closed,
                "close idempotent, case {case} ({width}x{height} r={radius})"
            );
            for i in 0..area {
                assert!(!opened[i] || mask[i], "open ⊆ mask, case {case}");
                assert!(!mask[i] || closed[i], "mask ⊆ close, case {case}");
            }
            let runs = encode_rle(&mask, width, height).expect("encodes");
            let via_runs = apply_morphology_runs(&runs, width, height, MorphOp::Open, radius)
                .expect("runs open");
            assert_eq!(
                via_runs,
                encode_rle(&opened, width, height).expect("re-encodes"),
                "runs == mask form, case {case}"
            );
        }
    }
}
