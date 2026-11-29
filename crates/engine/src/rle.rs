//! Binary RLE mask codec — the P2-012 codec for the P2-011
//! [`RegionShape::RleMask`](crate::region::RegionShape::RleMask)
//! shape (FR-D-04, FR-D-06).
//!
//! A binary mask (row-major `bool`s over `width * height` pixels)
//! encodes to alternating background/foreground run lengths, and
//! decodes back to exactly the same pixels. The codec is a pair of
//! pure functions: the same mask always encodes to the same runs
//! (FR-D-06 determinism), and decode is the exact inverse of encode
//! on every valid encoding.
//!
//! # Wire convention (ADR-0080 — corrects ADR-0079 §4)
//!
//! Runs alternate starting with the BACKGROUND (0) count: runs[0]
//! background pixels, runs[1] foreground pixels, runs[2]
//! background, and so on, row-major. Runs sum to exactly `width *
//! height`. Every run is `> 0` — EXCEPT runs[0], which may be `0`
//! when (and only when) the mask starts with a foreground pixel.
//!
//! The exception is forced, not chosen: a binary string that starts
//! with `1` cannot be written as background-first alternating runs
//! with every run `> 0` — the first background run would have to be
//! `0`. ADR-0079 pinned the literal "every run > 0" rule, under
//! which `encode` is partial: half of all masks (every mask whose
//! first pixel is foreground) would be unencodable, and a 1000-case
//! roundtrip property test would fail on ~500 of them. The codec
//! therefore allows the leading zero and nothing else — a zero run
//! at any index `> 0` is still malformed, and
//! [`RegionShape::validate`](crate::region::RegionShape::validate)
//! was amended the same way. This is the COCO RLE convention (a
//! leading zero count is the standard way to say "starts with
//! foreground").
//!
//! # Size bounds
//!
//! Dims are the P2-006 intake caps, reused from `region`
//! (`MAX_REGION_DIMENSION` / `MAX_REGION_PIXELS`): 1..=8000 per
//! side, at most 64 MP. `decode_rle` validates BEFORE allocating,
//! so a hostile runs vector can never force a 64 MB allocation
//! without first proving its runs sum to a capped area; the run
//! count itself is bounded by `area + 1` (each run is `>= 1` except
//! the optional leading zero), checked before the sum loop so the
//! loop is bounded by the capped area. `encode_rle` requires
//! `mask.len() == width * height` exactly. No function here panics:
//! every rejection is a typed [`RleError`].
//!
//! # What this does NOT do
//!
//! No caller yet: the detectors that PRODUCE masks land in E2.3,
//! and P2-018 embeds `RegionSet` JSON (whose `rle_mask` shapes
//! carry these runs) in job events — like the P2-003–P2-011
//! parse-only pieces, this ticket ships the codec + its proof and
//! no fake caller was invented to hide that. No packed-byte wire
//! form: the runs `Vec<u32>` IS the wire form (it rides inside the
//! `RegionSet` JSON); if P2-018's size cap needs a denser packing,
//! that ticket owns it.

use crate::region::{RegionShape, MAX_REGION_DIMENSION, MAX_REGION_PIXELS};

/// Max pixels a codec input may describe — the P2-006 cap.
pub const MAX_RLE_PIXELS: u64 = MAX_REGION_PIXELS;

/// Why an RLE encode or decode failed. No panics: every rejection
/// is a value.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum RleError {
    /// The dims are outside 1..=8000 per side or exceed 64 MP.
    #[error("rle mask dims {0}x{1} are outside 1..=8000 per side or exceed 64 MP")]
    InvalidDims(u32, u32),
    /// The mask slice does not hold exactly `width * height`
    /// pixels.
    #[error("rle mask length {0} does not match dims {1}x{2} ({3} px)")]
    LengthMismatch(usize, u32, u32, u64),
    /// The runs vector violates the wire convention (empty, a
    /// zero run past index 0, too many runs, or a sum that is not
    /// the mask area).
    #[error("rle runs are invalid: {0}")]
    InvalidRuns(String),
    /// The shape handed to a bridge function is not an RLE mask.
    #[error("rle shape is not an RLE mask")]
    NotRleMask,
}

/// Validate dims against the caps and return the pixel count.
/// Shared by encode, decode, and the run validator so the three
/// can never disagree about what "in bounds" means.
fn checked_area(width: u32, height: u32) -> Result<u64, RleError> {
    if width == 0 || width > MAX_REGION_DIMENSION || height == 0 || height > MAX_REGION_DIMENSION {
        return Err(RleError::InvalidDims(width, height));
    }
    let area = u64::from(width) * u64::from(height);
    if area > MAX_RLE_PIXELS {
        return Err(RleError::InvalidDims(width, height));
    }
    Ok(area)
}

/// Validate a runs vector against dims WITHOUT allocating pixels:
/// non-empty, at most `area + 1` runs (each run is `>= 1` except
/// the optional leading zero, so more runs than that cannot sum to
/// the area), no zero run past index 0, and the runs sum to
/// exactly the mask area. The sum loop is bounded by the capped
/// area because the count check runs first.
pub fn validate_runs(runs: &[u32], width: u32, height: u32) -> Result<(), RleError> {
    let area = checked_area(width, height)?;
    if runs.is_empty() {
        return Err(RleError::InvalidRuns("no runs".to_string()));
    }
    if runs.len() as u64 > area + 1 {
        return Err(RleError::InvalidRuns(format!(
            "{} runs exceed the {} px area + 1",
            runs.len(),
            area
        )));
    }
    let mut sum: u64 = 0;
    for (i, run) in runs.iter().enumerate() {
        if i > 0 && *run == 0 {
            return Err(RleError::InvalidRuns(format!("run {i} is zero-length")));
        }
        sum += u64::from(*run);
    }
    if sum != area {
        return Err(RleError::InvalidRuns(format!(
            "runs sum to {sum}, expected {area} ({width}x{height})"
        )));
    }
    Ok(())
}

/// Encode a row-major binary mask to alternating run lengths,
/// starting with the background count. The first run is `0` exactly
/// when the mask starts with a foreground pixel (the ADR-0080
/// leading-zero rule); every other run is `>= 1`; the runs sum to
/// `width * height`. Deterministic: the same mask always yields the
/// same runs (FR-D-06).
pub fn encode_rle(mask: &[bool], width: u32, height: u32) -> Result<Vec<u32>, RleError> {
    let area = checked_area(width, height)?;
    if mask.len() as u64 != area {
        return Err(RleError::LengthMismatch(mask.len(), width, height, area));
    }
    // Worst case is an alternating mask: area + 1 runs (the leading
    // zero plus one run per pixel). Pre-sizing to that bound would
    // over-allocate for ordinary masks; runs grow from a small
    // seed instead — the common case is a handful of runs.
    let mut runs: Vec<u32> = Vec::new();
    let mut current = false; // background
    let mut count: u32 = 0;
    for &pixel in mask {
        if pixel == current {
            count += 1;
        } else {
            // The push of `count == 0` happens exactly once, at the
            // first pixel, when the mask starts with foreground.
            runs.push(count);
            current = pixel;
            count = 1;
        }
    }
    // `count >= 1` here: the mask is non-empty (area >= 1), so the
    // last run always holds at least the final pixel.
    runs.push(count);
    Ok(runs)
}

/// Decode alternating run lengths back to a row-major binary mask.
/// Validates first (dims, run count, zero runs, sum) and only then
/// allocates the `width * height` output, so a malformed encoding
/// can never force an allocation.
pub fn decode_rle(runs: &[u32], width: u32, height: u32) -> Result<Vec<bool>, RleError> {
    validate_runs(runs, width, height)?;
    let area = u64::from(width) * u64::from(height);
    let mut mask = Vec::with_capacity(area as usize);
    let mut value = false; // background
    for &run in runs {
        mask.extend(std::iter::repeat_n(value, run as usize));
        value = !value;
    }
    debug_assert_eq!(mask.len() as u64, area, "validated runs sum to area");
    Ok(mask)
}

/// Encode a mask straight into the `RegionShape::RleMask` the
/// region schema carries — the bridge detectors (E2.3) and P2-018
/// use, so no caller hand-rolls the shape struct.
pub fn encode_rle_shape(mask: &[bool], width: u32, height: u32) -> Result<RegionShape, RleError> {
    Ok(RegionShape::RleMask {
        width,
        height,
        runs: encode_rle(mask, width, height)?,
    })
}

/// Decode a `RegionShape::RleMask` back to pixels. Any other shape
/// is a typed error, never a panic.
pub fn decode_rle_shape(shape: &RegionShape) -> Result<Vec<bool>, RleError> {
    match shape {
        RegionShape::RleMask {
            width,
            height,
            runs,
        } => decode_rle(runs, *width, *height),
        _ => Err(RleError::NotRleMask),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::region::{Region, RegionKind};

    /// The P2-011 example mask: 4x2, row 0 = `00##`, row 1 =
    /// `##00`. Row-major flattened that is `00111100`, so the
    /// runs are `[2, 4, 2]` — the two foreground rows merge into
    /// one run across the row boundary (the P2-011 fixture comment
    /// said `[2, 2, 2, 2]`, which decodes to row 0 = `00##`, row 1
    /// = `00##` instead; corrected here and in `region.rs`).
    fn example_mask() -> Vec<bool> {
        vec![
            false, false, true, true, //
            true, true, false, false,
        ]
    }

    #[test]
    fn all_background_encodes_to_one_run() {
        let mask = vec![false; 6];
        assert_eq!(encode_rle(&mask, 3, 2).expect("encodes"), vec![6]);
        assert_eq!(decode_rle(&[6], 3, 2).expect("decodes"), mask);
    }

    #[test]
    fn all_foreground_encodes_with_leading_zero() {
        // The ADR-0080 correction: a foreground-first mask needs
        // runs[0] == 0, the only zero run the format allows.
        let mask = vec![true; 8];
        assert_eq!(encode_rle(&mask, 4, 2).expect("encodes"), vec![0, 8]);
        assert_eq!(decode_rle(&[0, 8], 4, 2).expect("decodes"), mask);
    }

    #[test]
    fn p2_011_example_roundtrips() {
        let mask = example_mask();
        let runs = encode_rle(&mask, 4, 2).expect("encodes");
        assert_eq!(runs, vec![2, 4, 2]);
        assert_eq!(decode_rle(&runs, 4, 2).expect("decodes"), mask);
        // And the runs P2-011 pinned decode to the mask they
        // actually describe: row 0 = 00##, row 1 = 00##.
        assert_eq!(
            decode_rle(&[2, 2, 2, 2], 4, 2).expect("decodes"),
            vec![false, false, true, true, false, false, true, true]
        );
    }

    #[test]
    fn single_pixel_both_values() {
        assert_eq!(encode_rle(&[false], 1, 1).expect("encodes"), vec![1]);
        assert_eq!(encode_rle(&[true], 1, 1).expect("encodes"), vec![0, 1]);
        assert_eq!(decode_rle(&[1], 1, 1).expect("decodes"), vec![false]);
        assert_eq!(decode_rle(&[0, 1], 1, 1).expect("decodes"), vec![true]);
    }

    #[test]
    fn alternating_pixels_are_the_worst_case_run_count() {
        // 8 alternating pixels starting with foreground: runs
        // [0,1,1,1,1,1,1,1,1] — one run per pixel plus the leading
        // zero: area + 1 runs, the most any mask of this size can
        // produce.
        let mask: Vec<bool> = (0..8).map(|i| i % 2 == 0).collect();
        let runs = encode_rle(&mask, 8, 1).expect("encodes");
        assert_eq!(runs.len(), 9);
        assert_eq!(runs, vec![0, 1, 1, 1, 1, 1, 1, 1, 1]);
        assert_eq!(decode_rle(&runs, 8, 1).expect("decodes"), mask);
    }

    #[test]
    fn checkerboard_and_stripes_roundtrip() {
        let checker: Vec<bool> = (0..64).map(|i| (i / 8 + i % 8) % 2 == 0).collect();
        let runs = encode_rle(&checker, 8, 8).expect("encodes");
        assert_eq!(decode_rle(&runs, 8, 8).expect("decodes"), checker);
        let stripes: Vec<bool> = (0..64).map(|i| (i / 8) % 2 == 1).collect();
        let runs = encode_rle(&stripes, 8, 8).expect("encodes");
        assert_eq!(runs, vec![8, 8, 8, 8, 8, 8, 8, 8]);
        assert_eq!(decode_rle(&runs, 8, 8).expect("decodes"), stripes);
    }

    #[test]
    fn zero_dims_rejected() {
        for (w, h) in [(0, 5), (5, 0), (0, 0)] {
            assert!(matches!(
                encode_rle(&[], w, h),
                Err(RleError::InvalidDims(_, _))
            ));
            assert!(matches!(
                decode_rle(&[1], w, h),
                Err(RleError::InvalidDims(_, _))
            ));
        }
    }

    #[test]
    fn dims_over_cap_rejected() {
        // One side over the cap.
        assert!(matches!(
            encode_rle(&[], 8001, 80),
            Err(RleError::InvalidDims(8001, 80))
        ));
        // Exactly 8000x8000 validates (no pixel allocation in the
        // validator — the runs prove the area without decoding it).
        validate_runs(&[64_000_000], 8000, 8000).expect("8000x8000 admits");
        // 8000x8001 is over the side cap.
        assert!(matches!(
            validate_runs(&[1], 8000, 8001),
            Err(RleError::InvalidDims(8000, 8001))
        ));
    }

    #[test]
    fn mask_length_must_match_dims() {
        // 3x2 needs 6 pixels; 5 is short, 7 is long.
        assert!(matches!(
            encode_rle(&[false; 5], 3, 2),
            Err(RleError::LengthMismatch(5, 3, 2, 6))
        ));
        assert!(matches!(
            encode_rle(&[false; 7], 3, 2),
            Err(RleError::LengthMismatch(7, 3, 2, 6))
        ));
    }

    #[test]
    fn runs_sum_must_match_area() {
        // Short (7 != 8) and over (9 != 8).
        for runs in [vec![2, 2, 2, 1], vec![2, 2, 2, 3]] {
            assert!(
                matches!(decode_rle(&runs, 4, 2), Err(RleError::InvalidRuns(_))),
                "runs {runs:?} must be rejected"
            );
        }
    }

    #[test]
    fn zero_run_past_index_zero_rejected() {
        for runs in [vec![2, 0, 6], vec![2, 2, 0, 4], vec![1, 1, 1, 0, 5]] {
            assert!(
                matches!(decode_rle(&runs, 4, 2), Err(RleError::InvalidRuns(_))),
                "runs {runs:?} must be rejected"
            );
        }
        // But the leading zero alone is valid (all-foreground).
        decode_rle(&[0, 8], 4, 2).expect("leading zero decodes");
    }

    #[test]
    fn empty_runs_rejected() {
        assert!(matches!(
            decode_rle(&[], 4, 2),
            Err(RleError::InvalidRuns(_))
        ));
    }

    #[test]
    fn too_many_runs_rejected_without_summing_forever() {
        // 10 runs over a 4x2 (8 px) mask: more than area + 1, so
        // the count check fires before any sum.
        let runs = vec![1; 10];
        assert!(matches!(
            decode_rle(&runs, 4, 2),
            Err(RleError::InvalidRuns(_))
        ));
    }

    #[test]
    fn huge_run_value_rejected_without_allocation() {
        // u32::MAX in a 4x2 mask: the sum check rejects it, and the
        // decoder never allocates — a hostile encoding cannot force
        // a 4 GB Vec<bool> out of an 8-pixel mask.
        assert!(matches!(
            decode_rle(&[u32::MAX], 4, 2),
            Err(RleError::InvalidRuns(_))
        ));
        assert!(matches!(
            decode_rle(&[4, u32::MAX], 4, 2),
            Err(RleError::InvalidRuns(_))
        ));
    }

    #[test]
    fn leading_zero_decodes_to_foreground_first() {
        assert_eq!(decode_rle(&[0, 8], 4, 2).expect("decodes"), vec![true; 8]);
        // A leading zero followed by an alternating tail.
        assert_eq!(
            decode_rle(&[0, 1, 1, 6], 4, 2).expect("decodes"),
            vec![true, false, true, true, true, true, true, true]
        );
    }

    #[test]
    fn encode_is_deterministic_and_canonical() {
        let mask = example_mask();
        let once = encode_rle(&mask, 4, 2).expect("encodes");
        let twice = encode_rle(&mask, 4, 2).expect("encodes");
        assert_eq!(once, twice);
        // Decode-then-encode is the identity on runs, including the
        // leading-zero form: the codec has exactly one encoding per
        // mask (FR-D-06).
        for runs in [vec![2, 2, 2, 2], vec![0, 8], vec![8], vec![0, 1, 1, 6]] {
            let pixels = decode_rle(&runs, 4, 2).expect("decodes");
            assert_eq!(encode_rle(&pixels, 4, 2).expect("re-encodes"), runs);
        }
    }

    #[test]
    fn shape_bridge_roundtrips_and_rejects_other_shapes() {
        let mask = example_mask();
        let shape = encode_rle_shape(&mask, 4, 2).expect("encodes to shape");
        assert_eq!(
            shape,
            RegionShape::RleMask {
                width: 4,
                height: 2,
                runs: vec![2, 4, 2],
            }
        );
        assert_eq!(decode_rle_shape(&shape).expect("decodes shape"), mask);
        // A box is not an RLE mask — a typed error, never a panic.
        let box_shape = RegionShape::Box {
            x: 0,
            y: 0,
            width: 1,
            height: 1,
        };
        assert!(matches!(
            decode_rle_shape(&box_shape),
            Err(RleError::NotRleMask)
        ));
    }

    #[test]
    fn shape_with_leading_zero_validates_as_region() {
        // The ADR-0080 correction flows into region validation: an
        // all-foreground 4x2 mask is a valid region shape.
        let region = Region {
            shape: RegionShape::RleMask {
                width: 4,
                height: 2,
                runs: vec![0, 8],
            },
            kind: RegionKind::Hint,
            confidence: 1.0,
            source_model: None,
        };
        region
            .validate(100, 80)
            .expect("leading-zero shape validates");
        assert_eq!(region.area(), 8);
    }

    /// Deterministic xorshift64 — the property test needs a PRNG
    /// and `rand` is not a workspace dependency, so the test owns
    /// its own generator (seeded, so the 1000 cases are identical
    /// on every run — FR-D-06 determinism covers the test too).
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
    fn roundtrip_1000_random_cases() {
        // AC: roundtrip 1000 cases. Random dims 1..=64, random bits
        // — roughly half the masks start with a foreground pixel,
        // which is exactly the case the literal ADR-0079 rule could
        // not encode; every case must roundtrip exactly.
        let mut rng = XorShift64(0x9E3779B97F4A7C15);
        for case in 0..1000 {
            let width = (rng.next() % 64 + 1) as u32;
            let height = (rng.next() % 64 + 1) as u32;
            let area = (width * height) as usize;
            let mask: Vec<bool> = (0..area).map(|_| rng.next().is_multiple_of(2)).collect();
            let runs = encode_rle(&mask, width, height)
                .unwrap_or_else(|e| panic!("case {case}: encode {width}x{height} failed: {e}"));
            // The wire invariants hold on every encoding.
            assert!(!runs.is_empty(), "case {case}: no runs");
            assert!(
                runs.iter().skip(1).all(|r| *r > 0),
                "case {case}: zero run past index 0 in {runs:?}"
            );
            assert_eq!(
                runs.iter().map(|r| u64::from(*r)).sum::<u64>(),
                area as u64,
                "case {case}: runs do not sum to area"
            );
            assert!(
                runs.len() as u64 <= area as u64 + 1,
                "case {case}: too many runs"
            );
            let back = decode_rle(&runs, width, height)
                .unwrap_or_else(|e| panic!("case {case}: decode failed: {e}"));
            assert_eq!(back, mask, "case {case}: roundtrip differs");
        }
    }
}
