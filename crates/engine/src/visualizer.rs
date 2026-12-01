//! Mask visualizer — dev-only overlay of regions on images (P2-020,
//! FR-D-04, FR-D-06).
//!
//! A triage tool for golden debugging: given a decoded image and the
//! [`RegionSet`] a detector (or a hint file) produced for it, paint
//! every region onto a copy of the image and return it. The input
//! pixels are never altered in place — [`overlay`] returns a new
//! image — and the output is deterministic for identical input
//! (FR-D-06): same regions, same colours, same pixels, every run.
//!
//! # Rendering rules
//!
//! * Box regions draw a 1 px rectangle outline in the kind colour.
//! * Polygon regions draw a 1 px closed outline (Bresenham segments
//!   between consecutive vertices, last back to first) in the kind
//!   colour.
//! * RLE-mask regions tint every foreground pixel: each channel is
//!   the 50/50 blend of the original pixel and the kind colour, so
//!   the underlying image stays visible through the mask.
//! * Regions draw in producer order, later regions over earlier
//!   ones; an empty set returns an unchanged copy of the image.
//!
//! # Colours (deterministic, one per [`RegionKind`])
//!
//! Template red `(255, 0, 0)`, text green `(0, 255, 0)`, hint blue
//! `(0, 0, 255)` — pure primaries, so a triage screenshot reads at
//! a glance and a test can assert an exact pixel. Dev-only: no ADR
//! numbers are pinned to these colours.
//!
//! # What this does NOT do
//!
//! No CLI argument parsing (the `pf-visualize` binary owns that),
//! no image decode/encode (the `image` crate, via the caller), no
//! detection (E2.3), no inpainting (E2.5). The pf-engine CLI proper
//! is P2-084 and the Phase 2 exit gate ("pf-engine CLI processes a
//! fixture end-to-end") belongs to that ticket — this module is a
//! dev triage tool only, not the gate.

use image::{Rgba, RgbaImage};

use crate::region::RegionError;
use crate::region::{RegionKind, RegionSet, RegionShape};
use crate::rle::{decode_rle_shape, RleError};

/// The colour a region kind draws in (see the module docs).
pub fn kind_color(kind: RegionKind) -> Rgba<u8> {
    match kind {
        RegionKind::Template => Rgba([255, 0, 0, 255]),
        RegionKind::Text => Rgba([0, 255, 0, 255]),
        RegionKind::Hint => Rgba([0, 0, 255, 255]),
    }
}

/// Why an overlay failed. No panics: every rejection is a value.
#[derive(Debug, thiserror::Error)]
pub enum VisualizerError {
    /// The set's dims do not match the image's dims.
    #[error(
        "region set dims {set_width}x{set_height} do not match image dims {image_width}x{image_height}"
    )]
    DimensionMismatch {
        /// `RegionSet::image_width`.
        set_width: u32,
        /// `RegionSet::image_height`.
        set_height: u32,
        /// Width of the image handed to [`overlay`].
        image_width: u32,
        /// Height of the image handed to [`overlay`].
        image_height: u32,
    },
    /// The region set failed validation (bad version, bad dims, a
    /// region outside the image — see [`RegionSet::validate`]).
    #[error("invalid region set: {0}")]
    InvalidRegionSet(#[from] RegionError),
    /// An RLE mask shape failed to decode.
    #[error("rle mask failed to decode: {0}")]
    Rle(#[from] RleError),
}

/// Paint every region in `regions` onto a copy of `image` and
/// return it. The input image is untouched.
///
/// Fail-closed: the set is validated first, then its dims must
/// match the image exactly — a set for another image is an error,
/// never a silently misaligned overlay.
pub fn overlay(image: &RgbaImage, regions: &RegionSet) -> Result<RgbaImage, VisualizerError> {
    regions.validate()?;
    if regions.image_width != image.width() || regions.image_height != image.height() {
        return Err(VisualizerError::DimensionMismatch {
            set_width: regions.image_width,
            set_height: regions.image_height,
            image_width: image.width(),
            image_height: image.height(),
        });
    }
    let mut out = image.clone();
    for region in &regions.regions {
        let color = kind_color(region.kind);
        match &region.shape {
            RegionShape::Box {
                x,
                y,
                width,
                height,
            } => draw_box_outline(&mut out, *x, *y, *width, *height, color),
            RegionShape::Polygon { points } => {
                draw_polygon_outline(&mut out, points, color);
            }
            RegionShape::RleMask { .. } => {
                let mask = decode_rle_shape(&region.shape)?;
                tint_mask(
                    &mut out,
                    &mask,
                    regions.image_width,
                    regions.image_height,
                    color,
                );
            }
        }
    }
    Ok(out)
}

/// Set one pixel, silently skipping out-of-bounds coordinates.
/// Callers validate first, so this never fires on a valid set —
/// it exists so a drawing helper can never panic the overlay.
fn set_pixel(image: &mut RgbaImage, x: u32, y: u32, color: Rgba<u8>) {
    if x < image.width() && y < image.height() {
        image.put_pixel(x, y, color);
    }
}

/// 1 px rectangle outline: top + bottom rows, left + right columns.
fn draw_box_outline(
    image: &mut RgbaImage,
    x: u32,
    y: u32,
    width: u32,
    height: u32,
    color: Rgba<u8>,
) {
    for dx in 0..width {
        set_pixel(image, x + dx, y, color);
        set_pixel(image, x + dx, y + height - 1, color);
    }
    for dy in 0..height {
        set_pixel(image, x, y + dy, color);
        set_pixel(image, x + width - 1, y + dy, color);
    }
}

/// Bresenham line between two pixel coordinates (inclusive).
fn draw_line(image: &mut RgbaImage, x0: u32, y0: u32, x1: u32, y1: u32, color: Rgba<u8>) {
    let (mut x0, mut y0) = (i64::from(x0), i64::from(y0));
    let (x1, y1) = (i64::from(x1), i64::from(y1));
    let dx = (x1 - x0).abs();
    let dy = -(y1 - y0).abs();
    let sx = if x0 < x1 { 1 } else { -1 };
    let sy = if y0 < y1 { 1 } else { -1 };
    let mut err = dx + dy;
    loop {
        // Coordinates are validated inside the image before this
        // runs, so the cast back is in range; the guard in
        // `set_pixel` is the belt-and-braces.
        if x0 >= 0 && y0 >= 0 {
            set_pixel(image, x0 as u32, y0 as u32, color);
        }
        if x0 == x1 && y0 == y1 {
            break;
        }
        let e2 = 2 * err;
        if e2 >= dy {
            err += dy;
            x0 += sx;
        }
        if e2 <= dx {
            err += dx;
            y0 += sy;
        }
    }
}

/// Closed 1 px outline through the vertices in order (last vertex
/// back to the first). Fewer than 2 points draw nothing — a
/// validated set always has >= 3, so this is unreachable in
/// practice; it keeps the helper total on degenerate input.
fn draw_polygon_outline(image: &mut RgbaImage, points: &[crate::region::Point], color: Rgba<u8>) {
    if points.len() < 2 {
        return;
    }
    for window in points.windows(2) {
        draw_line(
            image,
            window[0].x,
            window[0].y,
            window[1].x,
            window[1].y,
            color,
        );
    }
    let first = points[0];
    let last = points[points.len() - 1];
    draw_line(image, last.x, last.y, first.x, first.y, color);
}

/// Tint every foreground pixel of a row-major mask: each channel is
/// the 50/50 blend of the original pixel and the kind colour
/// (integer math, rounded down — deterministic). Alpha is kept from
/// the original pixel so a translucent input stays translucent.
fn tint_mask(image: &mut RgbaImage, mask: &[bool], width: u32, height: u32, color: Rgba<u8>) {
    debug_assert_eq!(
        mask.len(),
        usize::try_from(width).unwrap_or(0) * usize::try_from(height).unwrap_or(0)
    );
    for (idx, foreground) in mask.iter().enumerate() {
        if !foreground {
            continue;
        }
        let idx = u32::try_from(idx).unwrap_or(u32::MAX);
        let (x, y) = (idx % width, idx / width);
        let px = image.get_pixel(x, y);
        let blended = Rgba([
            blend_channel(px[0], color[0]),
            blend_channel(px[1], color[1]),
            blend_channel(px[2], color[2]),
            px[3],
        ]);
        image.put_pixel(x, y, blended);
    }
}

/// One channel of the 50/50 tint blend, in u16 so the sum cannot
/// overflow before the halving.
fn blend_channel(original: u8, tint: u8) -> u8 {
    ((u16::from(original) + u16::from(tint)) / 2) as u8
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::region::{BoundingBox, Point, Region};

    /// A solid image: every pixel the given colour.
    fn solid(width: u32, height: u32, color: Rgba<u8>) -> RgbaImage {
        RgbaImage::from_pixel(width, height, color)
    }

    fn white() -> Rgba<u8> {
        Rgba([255, 255, 255, 255])
    }

    fn box_region(x: u32, y: u32, width: u32, height: u32, kind: RegionKind) -> Region {
        Region {
            shape: RegionShape::Box {
                x,
                y,
                width,
                height,
            },
            kind,
            confidence: 0.9,
            source_model: None,
        }
    }

    #[test]
    fn kind_colors_are_distinct_primaries() {
        assert_eq!(kind_color(RegionKind::Template), Rgba([255, 0, 0, 255]));
        assert_eq!(kind_color(RegionKind::Text), Rgba([0, 255, 0, 255]));
        assert_eq!(kind_color(RegionKind::Hint), Rgba([0, 0, 255, 255]));
    }

    #[test]
    fn box_outline_draws_border_only() {
        let image = solid(8, 6, white());
        let set = RegionSet::new(8, 6, vec![box_region(1, 1, 4, 3, RegionKind::Template)]);
        let out = overlay(&image, &set).expect("valid set overlays");
        let red = Rgba([255, 0, 0, 255]);
        // Corners + edges are red.
        assert_eq!(out.get_pixel(1, 1), &red);
        assert_eq!(out.get_pixel(4, 1), &red);
        assert_eq!(out.get_pixel(1, 3), &red);
        assert_eq!(out.get_pixel(4, 3), &red);
        assert_eq!(out.get_pixel(2, 1), &red);
        assert_eq!(out.get_pixel(1, 2), &red);
        // Interior + outside stay white.
        assert_eq!(out.get_pixel(2, 2), &white());
        assert_eq!(out.get_pixel(3, 2), &white());
        assert_eq!(out.get_pixel(0, 0), &white());
        assert_eq!(out.get_pixel(7, 5), &white());
        assert_eq!(out.dimensions(), (8, 6));
    }

    #[test]
    fn box_one_pixel_is_a_single_dot() {
        let image = solid(4, 4, white());
        let set = RegionSet::new(4, 4, vec![box_region(2, 2, 1, 1, RegionKind::Hint)]);
        let out = overlay(&image, &set).expect("valid set overlays");
        assert_eq!(out.get_pixel(2, 2), &Rgba([0, 0, 255, 255]));
        assert_eq!(out.get_pixel(1, 2), &white());
        assert_eq!(out.get_pixel(2, 1), &white());
    }

    #[test]
    fn polygon_outline_draws_vertices_and_edges() {
        let image = solid(8, 8, white());
        let region = Region {
            shape: RegionShape::Polygon {
                points: vec![
                    Point { x: 1, y: 1 },
                    Point { x: 5, y: 1 },
                    Point { x: 1, y: 5 },
                ],
            },
            kind: RegionKind::Text,
            confidence: 0.8,
            source_model: None,
        };
        let set = RegionSet::new(8, 8, vec![region]);
        let out = overlay(&image, &set).expect("valid set overlays");
        let green = Rgba([0, 255, 0, 255]);
        // Vertices.
        assert_eq!(out.get_pixel(1, 1), &green);
        assert_eq!(out.get_pixel(5, 1), &green);
        assert_eq!(out.get_pixel(1, 5), &green);
        // Top edge midpoint + diagonal midpoint.
        assert_eq!(out.get_pixel(3, 1), &green);
        assert_eq!(out.get_pixel(3, 3), &green);
        // Interior stays white (outline only, no fill).
        assert_eq!(out.get_pixel(2, 2), &white());
    }

    #[test]
    fn rle_mask_tints_foreground_only_with_exact_blend() {
        // 4x3 mask, row-major: fg at (0,0),(1,0),(2,1),(3,1).
        // runs: [0 fg2][bg4][fg2][bg4] = [0, 2, 4, 2, 4].
        let image = solid(4, 3, Rgba([200, 100, 50, 255]));
        let region = Region {
            shape: RegionShape::RleMask {
                width: 4,
                height: 3,
                runs: vec![0, 2, 4, 2, 4],
            },
            kind: RegionKind::Hint,
            confidence: 0.7,
            source_model: None,
        };
        let set = RegionSet::new(4, 3, vec![region]);
        let out = overlay(&image, &set).expect("valid set overlays");
        // Hint blue (0,0,255) blended 50/50 with (200,100,50):
        // (100, 50, 152) — exact integer blend, not "looks blue".
        let tinted = Rgba([100, 50, 152, 255]);
        assert_eq!(out.get_pixel(0, 0), &tinted);
        assert_eq!(out.get_pixel(1, 0), &tinted);
        assert_eq!(out.get_pixel(2, 1), &tinted);
        assert_eq!(out.get_pixel(3, 1), &tinted);
        // Background pixels untouched.
        let orig = Rgba([200, 100, 50, 255]);
        assert_eq!(out.get_pixel(2, 0), &orig);
        assert_eq!(out.get_pixel(0, 1), &orig);
        assert_eq!(out.get_pixel(0, 2), &orig);
    }

    #[test]
    fn rle_all_background_mask_changes_nothing() {
        let image = solid(4, 3, white());
        let region = Region {
            shape: RegionShape::RleMask {
                width: 4,
                height: 3,
                runs: vec![12],
            },
            kind: RegionKind::Template,
            confidence: 0.9,
            source_model: None,
        };
        let set = RegionSet::new(4, 3, vec![region]);
        let out = overlay(&image, &set).expect("valid set overlays");
        assert_eq!(out, image);
    }

    #[test]
    fn empty_region_set_returns_unchanged_copy() {
        let image = solid(5, 5, white());
        let set = RegionSet::new(5, 5, vec![]);
        let out = overlay(&image, &set).expect("empty set overlays");
        assert_eq!(out, image);
        // And the input itself is never mutated.
        assert_eq!(image, solid(5, 5, white()));
    }

    #[test]
    fn later_regions_draw_over_earlier_ones() {
        let image = solid(6, 6, white());
        let set = RegionSet::new(
            6,
            6,
            vec![
                box_region(1, 1, 4, 4, RegionKind::Template),
                box_region(1, 1, 4, 4, RegionKind::Hint),
            ],
        );
        let out = overlay(&image, &set).expect("valid set overlays");
        // Same box twice: the later (hint blue) wins the border.
        assert_eq!(out.get_pixel(1, 1), &Rgba([0, 0, 255, 255]));
    }

    #[test]
    fn dimension_mismatch_is_an_error() {
        let image = solid(8, 6, white());
        let set = RegionSet::new(4, 3, vec![]);
        let err = overlay(&image, &set).expect_err("mismatched dims must fail");
        assert!(matches!(err, VisualizerError::DimensionMismatch { .. }));
        assert!(err.to_string().contains("4x3"));
        assert!(err.to_string().contains("8x6"));
    }

    #[test]
    fn invalid_region_set_is_an_error() {
        let image = solid(8, 6, white());
        // Box sticks out of the 8x6 image.
        let set = RegionSet::new(8, 6, vec![box_region(7, 5, 4, 4, RegionKind::Template)]);
        let err = overlay(&image, &set).expect_err("out-of-bounds box must fail");
        assert!(matches!(err, VisualizerError::InvalidRegionSet(_)));
    }

    #[test]
    fn unknown_schema_version_is_an_error() {
        let image = solid(4, 4, white());
        let mut set = RegionSet::new(4, 4, vec![]);
        set.schema_version = 99;
        let err = overlay(&image, &set).expect_err("unknown version must fail");
        assert!(matches!(err, VisualizerError::InvalidRegionSet(_)));
    }

    #[test]
    fn overlay_is_deterministic() {
        let image = solid(10, 10, Rgba([17, 34, 51, 255]));
        let set = RegionSet::new(
            10,
            10,
            vec![
                box_region(1, 1, 5, 5, RegionKind::Template),
                Region {
                    shape: RegionShape::RleMask {
                        width: 10,
                        height: 10,
                        runs: vec![0, 10, 90],
                    },
                    kind: RegionKind::Hint,
                    confidence: 0.5,
                    source_model: None,
                },
            ],
        );
        let first = overlay(&image, &set).expect("valid set overlays");
        let second = overlay(&image, &set).expect("valid set overlays");
        assert_eq!(first, second);
    }

    #[test]
    fn bounding_box_helper_is_used_by_visualizer_docs() {
        // Guard the `bbox()` contract the overlay relies on for
        // nothing yet — a box's bbox is itself (keeps the helper
        // wired into this module's test surface).
        let shape = RegionShape::Box {
            x: 2,
            y: 3,
            width: 4,
            height: 5,
        };
        assert_eq!(
            shape.bbox(),
            Some(BoundingBox {
                x: 2,
                y: 3,
                width: 4,
                height: 5
            })
        );
    }
}
