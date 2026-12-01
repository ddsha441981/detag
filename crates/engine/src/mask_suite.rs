//! The mask suite — the P2-019 end-to-end property suite for the
//! E2.2 mask ops (FR-D-04, FR-D-06).
//!
//! The four mask ops each carry their own 1000-case property test
//! (P2-012 RLE roundtrip, P2-013 open/close idempotence, P2-014
//! feather invariant, P2-016 tile coverage) — but each runs on its
//! OWN random masks, so a bug that only shows when the ops compose
//! on the SAME mask would slip through. This module is the suite
//! that closes that gap: [`run_mask_suite`] takes ONE mask (plus
//! the two images the feather leg blends) and runs all four legs
//! on it in pipeline order — RLE roundtrip, morphology
//! idempotence, feather invariant, tile coverage — and reports
//! each leg separately in a [`MaskSuiteReport`].
//!
//! # The legs, and what each pins
//!
//! * RLE roundtrip — `encode` then `decode` returns the mask
//!   bit-for-bit, the wire invariants hold (runs non-empty,
//!   runs[1..] all `> 0`, runs sum to the area, at most
//!   `area + 1` runs — ADR-0080), and re-encoding the decoded
//!   mask yields the same runs (canonical form).
//! * Morphology idempotence — `open(open(m)) == open(m)` and
//!   `close(close(m)) == close(m)` at the configured radii
//!   (dilate/erode are NOT idempotent by design — they compose
//!   by radius, P2-013 — so the spec's "morphology idempotence"
//!   can only mean open/close), and the runs form agrees exactly
//!   with the mask form (`open_runs`/`close_runs` on the encoded
//!   mask decode to the same mask as `open_mask`/`close_mask`).
//! * Feather invariant — the alpha map stays in `[0, 1]`, is
//!   exactly `0.0` wherever the radius-neighbourhood is all
//!   background, and blending under it leaves every pixel with
//!   `α == 0.0` BYTE-IDENTICAL to the original (the exact-equality
//!   leg — P2-014's property test pins `α == 0.0` + no-overshoot,
//!   its unit test pins exact equality on fixtures; this suite is
//!   the first place exact equality is checked at property
//!   scale), with no channel overshoot anywhere.
//! * Tile coverage — the tight foreground bbox of the mask is
//!   covered exactly by the planned tiles
//!   ([`tiles::tile_covers`]), every tile inside the image and
//!   `<= tile_size` on each side. An all-background mask has no
//!   bbox, so the leg is SKIPPED (`tiles_checked == false`) —
//!   never vacuously "covered".
//!
//! # Scale
//!
//! No new numbers: 1000 cases, seeded xorshift, dims 1..=64 — the
//! P2-012/P2-013/P2-014 precedent; feather radius 3 is the
//! ADR-0082 default, morphology radii are the ADR-0081 defaults,
//! tile geometry is the ADR-0084 default. The property test uses
//! a SMALL tile config (32/8/4) so most cases plan several tiles
//! instead of one — a test-only config, not a service default, so
//! no ADR is needed for it.
//!
//! # What this does NOT do
//!
//! No caller yet: the paste-back that CONSUMES this pipeline
//! lands in P2-049, and the dev visualizer in P2-020 — like the
//! P2-003–P2-018 parse-only pieces, this ticket ships the suite +
//! its proof and no fake caller was invented to hide that. No
//! fuzz target: the suite takes no untrusted bytes — the mask is
//! validated before any allocation and the RLE decode leg it
//! rides on is already fuzzed (P2-012).

use crate::feather::{blend_images, feather_mask, FeatherConfig, FeatherError};
use crate::morphology::{
    close_mask, close_runs, open_mask, open_runs, MorphologyConfig, MorphologyError,
};
use crate::region::BoundingBox;
use crate::rle::{decode_rle, encode_rle, RleError};
use crate::tiles::{plan_tiles, TileConfig, TileError};
use image::RgbImage;

/// Why a mask-suite run failed. No panics: every rejection is a
/// value. A leg that FAILS its property (rather than erroring)
/// does not produce this error — it reports `false` in the
/// [`MaskSuiteReport`], so the caller can see WHICH leg failed.
#[derive(Debug, thiserror::Error)]
pub enum MaskSuiteError {
    /// The RLE leg failed (bad dims, bad mask length).
    #[error("mask suite rle leg failed: {0}")]
    Rle(#[from] RleError),
    /// The morphology leg failed (bad dims, bad radius).
    #[error("mask suite morphology leg failed: {0}")]
    Morphology(#[from] MorphologyError),
    /// The feather leg failed (bad dims, bad radius, bad images).
    #[error("mask suite feather leg failed: {0}")]
    Feather(#[from] FeatherError),
    /// The tile leg failed (bad dims, bad tile config).
    #[error("mask suite tile leg failed: {0}")]
    Tiles(#[from] TileError),
}

/// Knobs for one suite run: the three configs the legs already
/// own, bundled so the pipeline runs on one consistent geometry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MaskSuiteConfig {
    /// Morphology radii (ADR-0081 defaults: dilate 2, rest 1).
    pub morph: MorphologyConfig,
    /// Feather radius in px (ADR-0082 default 3).
    pub feather_radius: u8,
    /// Tile geometry (ADR-0084 defaults: 1024/64/32).
    pub tiles: TileConfig,
}

impl Default for MaskSuiteConfig {
    fn default() -> Self {
        Self {
            morph: MorphologyConfig::default(),
            feather_radius: FeatherConfig::default().feather_radius,
            tiles: TileConfig::default(),
        }
    }
}

impl MaskSuiteConfig {
    /// Validate all three configs. A broken config is an error,
    /// never a silent clamp — the legs validate the same way, so
    /// this only fails fast with one error instead of four.
    pub fn validate(&self) -> Result<(), MaskSuiteError> {
        self.morph.validate()?;
        FeatherConfig {
            feather_radius: self.feather_radius,
        }
        .validate()?;
        self.tiles.validate()?;
        Ok(())
    }
}

/// The outcome of one [`run_mask_suite`] call: one boolean per
/// leg, plus the counts that prove the legs actually ran (a suite
/// that never sees a foreground pixel or an `α == 0.0` pixel has
/// proved nothing).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MaskSuiteReport {
    /// `decode(encode(mask)) == mask` on every pixel.
    pub rle_roundtrip: bool,
    /// Re-encoding the decoded mask yields the same runs
    /// (canonical form, ADR-0080).
    pub rle_canonical: bool,
    /// `open(open(m)) == open(m)` at the configured radius.
    pub open_idempotent: bool,
    /// `close(close(m)) == close(m)` at the configured radius.
    pub close_idempotent: bool,
    /// The runs form agrees exactly with the mask form for both
    /// open and close.
    pub morph_runs_agree: bool,
    /// Every alpha value lies in `[0, 1]`.
    pub feather_alpha_in_range: bool,
    /// Alpha is exactly `0.0` wherever the radius-neighbourhood
    /// is all background.
    pub feather_support_exact_zero: bool,
    /// Every pixel with `α == 0.0` is byte-identical to the
    /// original after blending (the exact-equality leg).
    pub feather_outside_untouched: bool,
    /// Every blended channel lies inside `[min(orig, new),
    /// max(orig, new)]` — no overshoot, no ringing.
    pub feather_no_overshoot: bool,
    /// Whether the tile leg ran at all — false only for an
    /// all-background mask, which has no bbox to cover.
    pub tiles_checked: bool,
    /// The planned tiles jointly cover the foreground bbox
    /// exactly (meaningless when `tiles_checked` is false).
    pub tiles_cover: bool,
    /// Tiles planned for the foreground bbox (0 when skipped).
    pub tiles_planned: usize,
    /// Foreground pixels in the mask.
    pub foreground_pixels: u64,
    /// Pixels with `α == 0.0` — the exact-equality leg's sample
    /// size.
    pub feather_zero_alpha_pixels: u64,
}

impl MaskSuiteReport {
    /// Whether every leg that ran passed. A skipped tile leg
    /// (all-background mask) does not fail the suite.
    pub fn all_passed(&self) -> bool {
        self.rle_roundtrip
            && self.rle_canonical
            && self.open_idempotent
            && self.close_idempotent
            && self.morph_runs_agree
            && self.feather_alpha_in_range
            && self.feather_support_exact_zero
            && self.feather_outside_untouched
            && self.feather_no_overshoot
            && (!self.tiles_checked || self.tiles_cover)
    }
}

/// The tight bounding box of the mask's foreground pixels, in
/// decoded-image pixels (origin top-left). `None` for an
/// all-background mask — there is nothing to bound.
pub fn foreground_bbox(mask: &[bool], width: u32, height: u32) -> Option<BoundingBox> {
    let mut min_x = width;
    let mut min_y = height;
    let mut max_x = 0u32;
    let mut max_y = 0u32;
    let mut found = false;
    for (i, &p) in mask.iter().enumerate() {
        if !p {
            continue;
        }
        found = true;
        let x = (i as u32) % width;
        let y = (i as u32) / width;
        min_x = min_x.min(x);
        min_y = min_y.min(y);
        max_x = max_x.max(x);
        max_y = max_y.max(y);
    }
    if !found {
        return None;
    }
    // `height` is only used to keep the row math honest — a mask
    // whose length disagrees with `width * height` is a caller
    // bug, and the legs below reject it; the bbox loop itself
    // only needs `width`.
    let _ = height;
    Some(BoundingBox {
        x: min_x,
        y: min_y,
        width: max_x - min_x + 1,
        height: max_y - min_y + 1,
    })
}

/// Run the four mask legs on ONE mask, in pipeline order, and
/// report each leg separately.
///
/// * `mask` is row-major `bool`s over `width * height` pixels;
/// * `original` / `replacement` are the two images the feather
///   leg blends — both must be exactly `width`x`height`;
/// * `config` carries the morphology radii, feather radius and
///   tile geometry for the run.
///
/// Deterministic (FR-D-06): the same mask, images and config
/// always yield the same report. No function here panics: every
/// rejection is a typed [`MaskSuiteError`].
pub fn run_mask_suite(
    mask: &[bool],
    width: u32,
    height: u32,
    original: &RgbImage,
    replacement: &RgbImage,
    config: &MaskSuiteConfig,
) -> Result<MaskSuiteReport, MaskSuiteError> {
    config.validate()?;
    let area = u64::from(width) * u64::from(height);

    // Leg 1 — RLE roundtrip (P2-012). `encode_rle` itself rejects
    // bad dims / a short mask, so no pre-check is needed here.
    let runs = encode_rle(mask, width, height)?;
    let rle_roundtrip = decode_rle(&runs, width, height)? == mask;
    let rle_canonical = encode_rle(&decode_rle(&runs, width, height)?, width, height)? == runs;
    // The wire invariants, checked on the encoding itself.
    debug_assert!(!runs.is_empty());
    debug_assert!(runs.iter().skip(1).all(|r| *r > 0));
    debug_assert_eq!(runs.iter().map(|r| u64::from(*r)).sum::<u64>(), area);

    // Leg 2 — morphology idempotence (P2-013): open/close only.
    let opened = open_mask(mask, width, height, config.morph.open_radius)?;
    let open_idempotent = open_mask(&opened, width, height, config.morph.open_radius)? == opened;
    let closed = close_mask(mask, width, height, config.morph.close_radius)?;
    let close_idempotent = close_mask(&closed, width, height, config.morph.close_radius)? == closed;
    let open_runs_agree = decode_rle(
        &open_runs(&runs, width, height, config.morph.open_radius)?,
        width,
        height,
    )? == opened;
    let close_runs_agree = decode_rle(
        &close_runs(&runs, width, height, config.morph.close_radius)?,
        width,
        height,
    )? == closed;
    let morph_runs_agree = open_runs_agree && close_runs_agree;

    // Leg 3 — feather invariant (P2-014), including the
    // exact-equality leg: blend, then compare byte-for-byte
    // wherever α is exactly 0.0.
    let radius = config.feather_radius;
    let alpha = feather_mask(mask, width, height, radius)?;
    let out = blend_images(original, replacement, &alpha)?;
    let support = i32::from(radius);
    let mut feather_alpha_in_range = true;
    let mut feather_support_exact_zero = true;
    let mut feather_outside_untouched = true;
    let mut feather_no_overshoot = true;
    let mut feather_zero_alpha_pixels = 0u64;
    for y in 0..height as i32 {
        for x in 0..width as i32 {
            let i = (y as u32 * width + x as u32) as usize;
            let a = alpha[i];
            if !(0.0..=1.0).contains(&a) {
                feather_alpha_in_range = false;
            }
            if a == 0.0 {
                feather_zero_alpha_pixels += 1;
            }
            // Neighbourhood inside the blur support?
            let mut any_fg = false;
            for dy in -support..=support {
                for dx in -support..=support {
                    let (nx, ny) = (x + dx, y + dy);
                    if nx < 0 || ny < 0 || nx >= width as i32 || ny >= height as i32 {
                        continue;
                    }
                    any_fg |= mask[(ny as u32 * width + nx as u32) as usize];
                }
            }
            if !any_fg && a != 0.0 {
                feather_support_exact_zero = false;
            }
            let o = original.get_pixel(x as u32, y as u32).0;
            let n = replacement.get_pixel(x as u32, y as u32).0;
            let v = out.get_pixel(x as u32, y as u32).0;
            if a == 0.0 && v != o {
                feather_outside_untouched = false;
            }
            for c in 0..3 {
                let (lo, hi) = (o[c].min(n[c]), o[c].max(n[c]));
                if !(lo..=hi).contains(&v[c]) {
                    feather_no_overshoot = false;
                }
            }
        }
    }

    // Leg 4 — tile coverage (P2-016) over the mask's own bbox.
    let bbox = foreground_bbox(mask, width, height);
    let (tiles_checked, tiles_cover, tiles_planned) = match bbox {
        None => (false, false, 0),
        Some(b) => {
            let plan = plan_tiles(width, height, &[b], &config.tiles)?;
            let covers = plan.covers(&b);
            let inside_and_bounded = plan.tiles.iter().all(|t| {
                t.width <= config.tiles.tile_size
                    && t.height <= config.tiles.tile_size
                    && u64::from(t.x) + u64::from(t.width) <= u64::from(width)
                    && u64::from(t.y) + u64::from(t.height) <= u64::from(height)
            });
            (true, covers && inside_and_bounded, plan.tiles.len())
        }
    };

    Ok(MaskSuiteReport {
        rle_roundtrip,
        rle_canonical,
        open_idempotent,
        close_idempotent,
        morph_runs_agree,
        feather_alpha_in_range,
        feather_support_exact_zero,
        feather_outside_untouched,
        feather_no_overshoot,
        tiles_checked,
        tiles_cover,
        tiles_planned,
        foreground_pixels: mask.iter().filter(|&&p| p).count() as u64,
        feather_zero_alpha_pixels,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::feather::{feather_mask, prepare_mask};
    use crate::morphology::{close_mask, open_mask};

    /// Deterministic xorshift64 — the property test needs a PRNG
    /// and the engine has no `rand` dep, so it owns a seeded one
    /// (the P2-012/P2-013/P2-014 precedent: the 1000 cases are
    /// identical on every run).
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

    /// Two random `width`x`height` images from the same RNG
    /// stream — the feather leg's blend inputs.
    fn random_images(rng: &mut XorShift64, width: u32, height: u32) -> (RgbImage, RgbImage) {
        let mut orig = RgbImage::new(width, height);
        let mut new = RgbImage::new(width, height);
        for y in 0..height {
            for x in 0..width {
                let o = [
                    (rng.next() % 256) as u8,
                    (rng.next() % 256) as u8,
                    (rng.next() % 256) as u8,
                ];
                let n = [
                    (rng.next() % 256) as u8,
                    (rng.next() % 256) as u8,
                    (rng.next() % 256) as u8,
                ];
                orig.put_pixel(x, y, image::Rgb(o));
                new.put_pixel(x, y, image::Rgb(n));
            }
        }
        (orig, new)
    }

    #[test]
    fn property_mask_suite_1000_shared_cases() {
        // AC: properties green — on SHARED masks. One random mask
        // per case flows through all four legs in pipeline order,
        // so a compose-only bug cannot hide between the per-op
        // property tests. Seeded xorshift, dims 1..=64, feather
        // radius 0..=3, small tile config (32/8/4) so most cases
        // plan several tiles.
        let mut rng = XorShift64(0x9E3779B97F4A7C15);
        let mut cases_with_bbox = 0u32;
        let mut zero_alpha_pixels = 0u64;
        for case in 0..1000 {
            let width = (rng.next() % 64 + 1) as u32;
            let height = (rng.next() % 64 + 1) as u32;
            let radius = (rng.next() % 4) as u8;
            let area = (width * height) as usize;
            let mask: Vec<bool> = (0..area).map(|_| rng.next().is_multiple_of(2)).collect();
            let (orig, new) = random_images(&mut rng, width, height);
            let config = MaskSuiteConfig {
                morph: MorphologyConfig::default(),
                feather_radius: radius,
                tiles: TileConfig {
                    tile_size: 32,
                    overlap: 8,
                    blend_margin: 4,
                },
            };
            let report = run_mask_suite(&mask, width, height, &orig, &new, &config)
                .unwrap_or_else(|e| panic!("case {case}: suite failed: {e}"));
            assert!(
                report.all_passed(),
                "case {case} ({width}x{height}, radius {radius}): {report:?}"
            );
            if report.tiles_checked {
                cases_with_bbox += 1;
            }
            zero_alpha_pixels += report.feather_zero_alpha_pixels;
        }
        // The guards against a vacuous pass: the tile leg must
        // have run on nearly every case, and the exact-equality
        // leg must have seen α == 0.0 pixels.
        assert!(
            cases_with_bbox >= 990,
            "tile leg ran on only {cases_with_bbox}/1000 cases"
        );
        assert!(
            zero_alpha_pixels > 0,
            "exact-equality leg saw no α == 0.0 pixel"
        );
    }

    #[test]
    fn suite_empty_mask() {
        // All background: RLE + morphology + feather still pass,
        // the blend is byte-identical to the original everywhere,
        // and the tile leg is SKIPPED, not vacuously covered.
        let (width, height) = (8, 6);
        let mask = vec![false; (width * height) as usize];
        let mut orig = RgbImage::new(width, height);
        let mut new = RgbImage::new(width, height);
        for y in 0..height {
            for x in 0..width {
                orig.put_pixel(x, y, image::Rgb([10, 20, 30]));
                new.put_pixel(x, y, image::Rgb([200, 210, 220]));
            }
        }
        let report = run_mask_suite(
            &mask,
            width,
            height,
            &orig,
            &new,
            &MaskSuiteConfig::default(),
        )
        .expect("empty mask suite runs");
        assert!(report.all_passed(), "{report:?}");
        assert!(!report.tiles_checked, "empty mask has no bbox");
        assert_eq!(report.tiles_planned, 0);
        assert_eq!(report.foreground_pixels, 0);
        assert_eq!(
            report.feather_zero_alpha_pixels,
            u64::from(width) * u64::from(height),
            "empty mask feathers to all-zero alpha"
        );
        assert_eq!(foreground_bbox(&mask, width, height), None);
    }

    #[test]
    fn suite_full_mask() {
        // All foreground: the bbox is the whole image, the plan
        // covers it, and the blend stays in range throughout.
        let (width, height) = (8, 6);
        let mask = vec![true; (width * height) as usize];
        let mut orig = RgbImage::new(width, height);
        let mut new = RgbImage::new(width, height);
        for y in 0..height {
            for x in 0..width {
                orig.put_pixel(x, y, image::Rgb([10, 20, 30]));
                new.put_pixel(x, y, image::Rgb([200, 210, 220]));
            }
        }
        let report = run_mask_suite(
            &mask,
            width,
            height,
            &orig,
            &new,
            &MaskSuiteConfig::default(),
        )
        .expect("full mask suite runs");
        assert!(report.all_passed(), "{report:?}");
        assert!(report.tiles_checked);
        assert!(report.tiles_cover);
        assert_eq!(
            foreground_bbox(&mask, width, height),
            Some(BoundingBox {
                x: 0,
                y: 0,
                width,
                height
            })
        );
    }

    #[test]
    fn suite_large_mask_tiles() {
        // The realistic scale: a 2500x1800 mask with a big
        // foreground rect, default tile geometry (1024/64/32) —
        // several tiles, all inside the image and bounded, and
        // the plan covers the bbox exactly.
        let (width, height) = (2500, 1800);
        let mut mask = vec![false; (width * height) as usize];
        for y in 50..1750 {
            for x in 100..2400 {
                mask[(y * width + x) as usize] = true;
            }
        }
        let orig = RgbImage::new(width, height);
        let new = RgbImage::new(width, height);
        let report = run_mask_suite(
            &mask,
            width,
            height,
            &orig,
            &new,
            &MaskSuiteConfig::default(),
        )
        .expect("large mask suite runs");
        assert!(report.all_passed(), "{report:?}");
        assert!(report.tiles_checked);
        assert!(report.tiles_cover);
        assert!(
            report.tiles_planned > 1,
            "big bbox needs several tiles, got {}",
            report.tiles_planned
        );
        assert_eq!(
            foreground_bbox(&mask, width, height),
            Some(BoundingBox {
                x: 100,
                y: 50,
                width: 2300,
                height: 1700
            })
        );
    }

    #[test]
    fn suite_prepare_mask_agrees_with_manual_chain() {
        // P2-014's `prepare_mask` (open → close → feather over
        // the runs form) must agree EXACTLY with the manual chain
        // the suite runs — the same ops on the same mask, so any
        // disagreement is a real bug, not float noise.
        let (width, height) = (12, 9);
        let mut mask = vec![false; (width * height) as usize];
        // A block, a 1 px speck, and a 1 px pinhole inside it.
        for y in 2..7 {
            for x in 2..9 {
                mask[(y * width + x) as usize] = true;
            }
        }
        mask[(8 * width + 11) as usize] = true;
        mask[(4 * width + 5) as usize] = false;
        let morph = MorphologyConfig::default();
        let prepared = prepare_mask(&mask, width, height, &morph, 3).expect("prepare_mask runs");
        let opened = open_mask(&mask, width, height, morph.open_radius).expect("open runs");
        let closed = close_mask(&opened, width, height, morph.close_radius).expect("close runs");
        let manual = feather_mask(&closed, width, height, 3).expect("feather runs");
        assert_eq!(prepared, manual, "prepare_mask must match the manual chain");
    }

    #[test]
    fn suite_rejects_bad_inputs() {
        let (width, height) = (4, 4);
        let mask = vec![false; (width * height) as usize];
        let orig = RgbImage::new(width, height);
        let new = RgbImage::new(width, height);
        let config = MaskSuiteConfig::default();
        // Zero width.
        assert!(run_mask_suite(&mask, 0, height, &orig, &new, &config).is_err());
        // Short mask.
        assert!(run_mask_suite(&mask[..8], width, height, &orig, &new, &config).is_err());
        // Image dims mismatch.
        let small = RgbImage::new(2, 2);
        assert!(run_mask_suite(&mask, width, height, &small, &new, &config).is_err());
        assert!(run_mask_suite(&mask, width, height, &orig, &small, &config).is_err());
        // Bad tile config (overlap >= tile size).
        let bad_tiles = MaskSuiteConfig {
            tiles: TileConfig {
                tile_size: 32,
                overlap: 32,
                blend_margin: 4,
            },
            ..config
        };
        assert!(run_mask_suite(&mask, width, height, &orig, &new, &bad_tiles).is_err());
        // Feather radius above the cap.
        let bad_feather = MaskSuiteConfig {
            feather_radius: 65,
            ..config
        };
        assert!(run_mask_suite(&mask, width, height, &orig, &new, &bad_feather).is_err());
    }

    #[test]
    fn suite_config_defaults() {
        let config = MaskSuiteConfig::default();
        assert_eq!(config.morph, MorphologyConfig::default());
        assert_eq!(config.feather_radius, 3, "ADR-0082 default");
        assert_eq!(config.tiles, TileConfig::default());
        config.validate().expect("defaults validate");
    }
}
