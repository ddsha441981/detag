//! Tile planner (P2-016, FR-D-05, ADR-0084).
//!
//! LaMa inpaints at most 1024 px per side (tech stack: "tiled <=
//! 1024 px with overlap blend"), so a mask bigger than one tile
//! must be split into a grid of tiles, each fed to the model
//! separately and blended back. This module plans that grid from
//! the P2-015 merged regions' bboxes — it computes WHERE the tiles
//! go, not what fills them (no ONNX call here, no caller yet: the
//! LaMa inpainting in E2.5 and the P2-049 paste-back consume the
//! plan — the parse-only precedent, P2-003–P2-015).
//!
//! # Rules (ADR-0084 pins them)
//!
//! * One tile per grid cell over each bbox: step
//!   `tile_size - overlap` along each axis, the last tile on each
//!   axis pulled back so it ends exactly at the bbox end. A bbox
//!   that fits one tile yields exactly one tile; a bigger bbox
//!   splits into a grid. Identical tiles from different bboxes are
//!   deduplicated (first occurrence kept).
//! * Coverage is the AC and holds by construction: consecutive
//!   tiles on one axis overlap by at least `overlap` (more at the
//!   pulled-back last tile), so every pixel of every bbox lies
//!   inside at least one tile. [`tile_covers`] checks it
//!   independently, exactly, with a scanline — the planner never
//!   trusts its own arithmetic.
//! * The overlap is exactly twice the blend margin (64 / 32): the
//!   shared band gives each abutting tile a 32 px ramp in which
//!   P2-049 can cross-fade, so no seam can show a hard edge. The
//!   planner does NOT pad bboxes — the feather (P2-014, radius 3)
//!   and the 32 px blend margin live INSIDE the tile overlap, not
//!   outside the bbox.
//! * `PF_ENGINE_TILES_MAX` is the max tile EDGE in pixels (1024)
//!   — the tech-stack's "tiled <= 1024 px". Its name reads as a
//!   count cap, but 1024 as a count would never bind (an 8000 px
//!   image needs at most 81 tiles) and no doc ever said "count";
//!   this ticket pins the edge reading in the config doc comment.
//! * Image dims are validated against the P2-006 caps
//!   (1..=8000 per side, ≤ 64 MP) and every bbox against the
//!   image, defensively — `Region` validation already guarantees
//!   it, but the planner never trusts its caller. All arithmetic
//!   is `u64`: a `u32::MAX` bbox corner plus a step must not wrap.

use crate::region::{BoundingBox, MAX_REGION_DIMENSION, MAX_REGION_PIXELS};

/// Default max tile edge in px (ADR-0084): the tech-stack cap,
/// "tiled <= 1024 px". This is the default of the existing
/// `PF_ENGINE_TILES_MAX` config field, whose semantics this ticket
/// pins (see ADR-0084 §2).
pub const DEFAULT_TILE_SIZE: u32 = 1024;

/// Default tile overlap in px (ADR-0084): exactly twice the blend
/// margin, so each abutting tile gets a full blend ramp.
pub const DEFAULT_TILE_OVERLAP: u32 = 64;

/// Default blend margin in px (ADR-0084): the cross-fade ramp
/// P2-049 blends inside on tile edges.
pub const DEFAULT_TILE_BLEND_MARGIN: u32 = 32;

/// Why a tile plan failed. No panics: every rejection is a value.
#[derive(Debug, thiserror::Error)]
pub enum TileError {
    /// The image dims are outside 1..=8000 per side or exceed
    /// 64 MP (the P2-006 caps).
    #[error("tile plan dims {0}x{1} are outside 1..=8000 per side or exceed 64 MP")]
    InvalidDims(u32, u32),
    /// A bbox lies outside the image (or is empty — a
    /// `BoundingBox` is `width/height >= 1` by contract).
    #[error("bbox {0:?} lies outside the {1}x{2} image")]
    BboxOutsideImage(BoundingBox, u32, u32),
    /// The tile config breaks a structural invariant (see
    /// [`TileConfig::validate`]).
    #[error("invalid tile config: {0}")]
    InvalidConfig(String),
}

/// One tile: an axis-aligned rect in DECODED-image pixels
/// (post-orientation-normalization — ADR-0085), origin top-left.
/// A tile never extends past the image edge.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub struct Tile {
    /// Left edge (inclusive).
    pub x: u32,
    /// Top edge (inclusive).
    pub y: u32,
    /// Width in pixels, always `>= 1`.
    pub width: u32,
    /// Height in pixels, always `>= 1`.
    pub height: u32,
}

impl Tile {
    /// Whether the pixel `(px, py)` lies inside this tile.
    pub fn contains(&self, px: u32, py: u32) -> bool {
        px >= self.x
            && py >= self.y
            && u64::from(px) < u64::from(self.x) + u64::from(self.width)
            && u64::from(py) < u64::from(self.y) + u64::from(self.height)
    }

    /// Whether this single tile covers the whole bbox.
    pub fn covers(&self, bbox: &BoundingBox) -> bool {
        bbox.x >= self.x
            && bbox.y >= self.y
            && u64::from(bbox.x) + u64::from(bbox.width)
                <= u64::from(self.x) + u64::from(self.width)
            && u64::from(bbox.y) + u64::from(bbox.height)
                <= u64::from(self.y) + u64::from(self.height)
    }

    /// Area in pixels.
    pub fn area(&self) -> u64 {
        u64::from(self.width) * u64::from(self.height)
    }
}

/// The planned cover for one image: every tile the inpainting
/// pass needs, in first-occurrence order.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub struct TilePlan {
    /// Image width in pixels.
    pub image_width: u32,
    /// Image height in pixels.
    pub image_height: u32,
    /// The tiles, deduplicated, first-occurrence order.
    pub tiles: Vec<Tile>,
}

impl TilePlan {
    /// Whether the plan's tiles jointly cover the whole bbox —
    /// the P2-016 AC, checked exactly (see [`tile_covers`]).
    pub fn covers(&self, bbox: &BoundingBox) -> bool {
        tile_covers(self, bbox)
    }
}

/// Tile geometry knobs (ADR-0084). The tile edge comes from the
/// existing `PF_ENGINE_TILES_MAX`; the overlap and blend margin
/// are new fields this ticket adds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TileConfig {
    /// Max tile edge in px (default 1024 — `PF_ENGINE_TILES_MAX`).
    pub tile_size: u32,
    /// Tile overlap in px (default 64 — `PF_TILE_OVERLAP_PX`).
    pub overlap: u32,
    /// Blend margin in px (default 32 — `PF_TILE_BLEND_MARGIN_PX`).
    pub blend_margin: u32,
}

impl Default for TileConfig {
    fn default() -> Self {
        Self {
            tile_size: DEFAULT_TILE_SIZE,
            overlap: DEFAULT_TILE_OVERLAP,
            blend_margin: DEFAULT_TILE_BLEND_MARGIN,
        }
    }
}

impl TileConfig {
    /// Validate the structural invariants. A broken config is an
    /// error, never a silent clamp — clamping would change tile
    /// geometry without telling the operator.
    ///
    /// * `tile_size >= 1` (a 0-px tile covers nothing);
    /// * `overlap < tile_size` (otherwise the grid step is 0 and
    ///   planning never terminates);
    /// * `2 * blend_margin <= overlap` (each abutting tile needs
    ///   a full blend ramp inside the shared band).
    pub fn validate(&self) -> Result<(), TileError> {
        if self.tile_size == 0 {
            return Err(TileError::InvalidConfig(
                "tile_size must be >= 1".to_string(),
            ));
        }
        if self.overlap >= self.tile_size {
            return Err(TileError::InvalidConfig(format!(
                "overlap {} must be < tile_size {}",
                self.overlap, self.tile_size
            )));
        }
        if u64::from(self.blend_margin) * 2 > u64::from(self.overlap) {
            return Err(TileError::InvalidConfig(format!(
                "2 * blend_margin {} must be <= overlap {}",
                self.blend_margin, self.overlap
            )));
        }
        Ok(())
    }

    /// Build from the core settings — the only core→engine
    /// bridge; the engine never reads `Settings` elsewhere.
    pub fn from_settings(settings: &detag_core::config::Settings) -> Self {
        Self {
            tile_size: settings.engine_tiles_max,
            overlap: settings.tile_overlap_px,
            blend_margin: settings.tile_blend_margin_px,
        }
    }
}

/// Validate dims against the caps and return the pixel count.
/// The same rule as the RLE codec (`rle::checked_area`, kept
/// private there) and the feather/morphology modules, so the
/// engine can never disagree about what "in bounds" means.
fn checked_area(width: u32, height: u32) -> Result<u64, TileError> {
    if width == 0 || width > MAX_REGION_DIMENSION || height == 0 || height > MAX_REGION_DIMENSION {
        return Err(TileError::InvalidDims(width, height));
    }
    let area = u64::from(width) * u64::from(height);
    if area > MAX_REGION_PIXELS {
        return Err(TileError::InvalidDims(width, height));
    }
    Ok(area)
}

/// Origins along one axis for a bbox span `[start, start + len)`.
/// Step `tile_size - overlap`; the last origin is pulled back so
/// the last tile ends exactly at the span end. Sorted ascending,
/// deduplicated — a span that fits one tile yields exactly
/// `[start]`.
fn axis_origins(start: u32, len: u32, tile_size: u32, step: u32) -> Vec<u32> {
    if len <= tile_size {
        return vec![start];
    }
    let end = u64::from(start) + u64::from(len);
    let mut origins = Vec::new();
    let mut origin = u64::from(start);
    while origin + u64::from(tile_size) < end {
        origins.push(origin as u32);
        origin += u64::from(step);
    }
    // The pulled-back last tile: ends exactly at the span end.
    origins.push((end - u64::from(tile_size)) as u32);
    origins.sort_unstable();
    origins.dedup();
    origins
}

/// Plan the tiles covering every bbox of one image.
///
/// * `bboxes` are the P2-015 merged regions' boxes, in
///   decoded-image pixels (ADR-0085). An empty list plans zero tiles (an
///   image with no detections needs no inpainting) — not an error.
/// * Every tile is `<= tile_size` on each side and inside the
///   image; consecutive tiles on one axis overlap by at least
///   `overlap` px; the union of the tiles covers every bbox
///   fully (check it with [`tile_covers`]).
///
/// Deterministic: the same image, bboxes and config always yield
/// the same plan in the same order (FR-D-06).
pub fn plan_tiles(
    image_width: u32,
    image_height: u32,
    bboxes: &[BoundingBox],
    config: &TileConfig,
) -> Result<TilePlan, TileError> {
    checked_area(image_width, image_height)?;
    config.validate()?;
    let step = config.tile_size - config.overlap;
    let mut tiles: Vec<Tile> = Vec::new();
    for bbox in bboxes {
        if bbox.width == 0
            || bbox.height == 0
            || u64::from(bbox.x) + u64::from(bbox.width) > u64::from(image_width)
            || u64::from(bbox.y) + u64::from(bbox.height) > u64::from(image_height)
        {
            return Err(TileError::BboxOutsideImage(
                *bbox,
                image_width,
                image_height,
            ));
        }
        let xs = axis_origins(bbox.x, bbox.width, config.tile_size, step);
        let ys = axis_origins(bbox.y, bbox.height, config.tile_size, step);
        let end_x = u64::from(bbox.x) + u64::from(bbox.width);
        let end_y = u64::from(bbox.y) + u64::from(bbox.height);
        for &x in &xs {
            for &y in &ys {
                // The last tile on each axis ends at the bbox end;
                // every other tile is a full `tile_size` wide.
                // The bbox is inside the image, so the tile is too.
                let width = (u64::from(config.tile_size)).min(end_x - u64::from(x)) as u32;
                let height = (u64::from(config.tile_size)).min(end_y - u64::from(y)) as u32;
                let tile = Tile {
                    x,
                    y,
                    width,
                    height,
                };
                if !tiles.contains(&tile) {
                    tiles.push(tile);
                }
            }
        }
    }
    Ok(TilePlan {
        image_width,
        image_height,
        tiles,
    })
}

/// Whether the plan's tiles jointly cover the whole bbox — the
/// P2-016 AC, checked EXACTLY with a scanline, independently of
/// the planner's own arithmetic.
///
/// The y-edges of the bbox and of every tile touching it split
/// the bbox into horizontal bands; inside one band the covering
/// tiles do not start or end, so the band is covered iff the
/// tiles' x-intervals (clipped to the bbox) merge into one
/// interval spanning the bbox width. Every band must pass.
pub fn tile_covers(plan: &TilePlan, bbox: &BoundingBox) -> bool {
    if bbox.width == 0 || bbox.height == 0 {
        return false;
    }
    let bx0 = u64::from(bbox.x);
    let by0 = u64::from(bbox.y);
    let bx1 = bx0 + u64::from(bbox.width);
    let by1 = by0 + u64::from(bbox.height);
    // Y-edges inside the bbox: its own edges plus every tile edge
    // that cuts through it.
    let mut edges: Vec<u64> = vec![by0, by1];
    for tile in &plan.tiles {
        let ty0 = u64::from(tile.y);
        let ty1 = ty0 + u64::from(tile.height);
        if ty0 > by0 && ty0 < by1 {
            edges.push(ty0);
        }
        if ty1 > by0 && ty1 < by1 {
            edges.push(ty1);
        }
    }
    edges.sort_unstable();
    edges.dedup();
    for band in edges.windows(2) {
        let (y0, y1) = (band[0], band[1]);
        if y1 <= y0 {
            continue;
        }
        // X-intervals of tiles spanning this whole band.
        let mut xs: Vec<(u64, u64)> = Vec::new();
        for tile in &plan.tiles {
            let ty0 = u64::from(tile.y);
            let ty1 = ty0 + u64::from(tile.height);
            if ty0 <= y0 && ty1 >= y1 {
                let tx0 = u64::from(tile.x).max(bx0);
                let tx1 = (u64::from(tile.x) + u64::from(tile.width)).min(bx1);
                if tx1 > tx0 {
                    xs.push((tx0, tx1));
                }
            }
        }
        xs.sort_unstable();
        // Merge and check the union spans the bbox width.
        let mut covered_to = bx0;
        for (x0, x1) in xs {
            if x0 > covered_to {
                return false;
            }
            covered_to = covered_to.max(x1);
            if covered_to >= bx1 {
                break;
            }
        }
        if covered_to < bx1 {
            return false;
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bbox(x: u32, y: u32, width: u32, height: u32) -> BoundingBox {
        BoundingBox {
            x,
            y,
            width,
            height,
        }
    }

    #[test]
    fn single_small_bbox_is_one_tile() {
        let plan = plan_tiles(800, 600, &[bbox(10, 20, 100, 80)], &TileConfig::default()).unwrap();
        assert_eq!(plan.tiles.len(), 1);
        assert_eq!(
            plan.tiles[0],
            Tile {
                x: 10,
                y: 20,
                width: 100,
                height: 80,
            }
        );
        assert!(plan.covers(&bbox(10, 20, 100, 80)));
    }

    #[test]
    fn bbox_exactly_one_tile_is_one_tile() {
        let plan = plan_tiles(
            1024,
            1024,
            &[bbox(0, 0, 1024, 1024)],
            &TileConfig::default(),
        )
        .unwrap();
        assert_eq!(plan.tiles.len(), 1);
        assert_eq!(
            plan.tiles[0],
            Tile {
                x: 0,
                y: 0,
                width: 1024,
                height: 1024,
            }
        );
        assert!(plan.covers(&bbox(0, 0, 1024, 1024)));
    }

    #[test]
    fn bbox_one_px_over_a_tile_splits_in_two() {
        let plan =
            plan_tiles(2048, 1024, &[bbox(0, 0, 1025, 100)], &TileConfig::default()).unwrap();
        assert_eq!(plan.tiles.len(), 2);
        assert_eq!(
            plan.tiles[0],
            Tile {
                x: 0,
                y: 0,
                width: 1024,
                height: 100
            }
        );
        assert_eq!(
            plan.tiles[1],
            Tile {
                x: 1,
                y: 0,
                width: 1024,
                height: 100
            }
        );
        // The two tiles overlap by 1023 px — far more than the
        // 64 px minimum, because the pulled-back last tile starts
        // 1 px in.
        assert!(plan.covers(&bbox(0, 0, 1025, 100)));
    }

    #[test]
    fn bbox_twice_a_tile_is_three_tiles_with_step_overlap() {
        let plan =
            plan_tiles(2048, 1024, &[bbox(0, 0, 2048, 100)], &TileConfig::default()).unwrap();
        assert_eq!(plan.tiles.len(), 3);
        assert_eq!(
            plan.tiles[0],
            Tile {
                x: 0,
                y: 0,
                width: 1024,
                height: 100
            }
        );
        assert_eq!(
            plan.tiles[1],
            Tile {
                x: 960,
                y: 0,
                width: 1024,
                height: 100
            }
        );
        assert_eq!(
            plan.tiles[2],
            Tile {
                x: 1024,
                y: 0,
                width: 1024,
                height: 100
            }
        );
        // The first pair overlaps by exactly 64 px (the step
        // deficit, 1024 - 960); the pulled-back last tile overlaps
        // the middle one by 960 px — more, never less.
        assert!(plan.covers(&bbox(0, 0, 2048, 100)));
    }

    #[test]
    fn huge_mask_splits_into_81_tiles_all_within_caps() {
        let plan = plan_tiles(
            8000,
            8000,
            &[bbox(0, 0, 8000, 8000)],
            &TileConfig::default(),
        )
        .unwrap();
        assert_eq!(plan.tiles.len(), 81);
        for tile in &plan.tiles {
            assert!(tile.width <= 1024 && tile.height <= 1024);
            assert!(u64::from(tile.x) + u64::from(tile.width) <= 8000);
            assert!(u64::from(tile.y) + u64::from(tile.height) <= 8000);
        }
        // First tile at the origin, last tile ends at the far edge.
        assert_eq!(
            plan.tiles[0],
            Tile {
                x: 0,
                y: 0,
                width: 1024,
                height: 1024
            }
        );
        assert_eq!(
            plan.tiles[80],
            Tile {
                x: 6976,
                y: 6976,
                width: 1024,
                height: 1024
            }
        );
        assert!(plan.covers(&bbox(0, 0, 8000, 8000)));
    }

    #[test]
    fn corner_masks_stay_inside_the_image() {
        // Top-left corner.
        let plan = plan_tiles(8000, 8000, &[bbox(0, 0, 100, 100)], &TileConfig::default()).unwrap();
        assert_eq!(
            plan.tiles,
            vec![Tile {
                x: 0,
                y: 0,
                width: 100,
                height: 100
            }]
        );
        assert!(plan.covers(&bbox(0, 0, 100, 100)));
        // Bottom-right corner: the tile ends exactly at the image edge.
        let plan = plan_tiles(
            8000,
            8000,
            &[bbox(7900, 7900, 100, 100)],
            &TileConfig::default(),
        )
        .unwrap();
        assert_eq!(
            plan.tiles,
            vec![Tile {
                x: 7900,
                y: 7900,
                width: 100,
                height: 100
            }]
        );
        assert!(plan.covers(&bbox(7900, 7900, 100, 100)));
        // A corner mask bigger than a tile: grid starts at the
        // corner, last tile ends at the mask end (not the image end).
        let plan = plan_tiles(
            8000,
            8000,
            &[bbox(7000, 7000, 1000, 1000)],
            &TileConfig::default(),
        )
        .unwrap();
        assert_eq!(plan.tiles.len(), 1);
        assert_eq!(
            plan.tiles[0],
            Tile {
                x: 7000,
                y: 7000,
                width: 1000,
                height: 1000
            }
        );
        assert!(plan.covers(&bbox(7000, 7000, 1000, 1000)));
    }

    #[test]
    fn tiny_one_px_bbox_is_one_one_px_tile() {
        let plan = plan_tiles(100, 100, &[bbox(50, 50, 1, 1)], &TileConfig::default()).unwrap();
        assert_eq!(
            plan.tiles,
            vec![Tile {
                x: 50,
                y: 50,
                width: 1,
                height: 1
            }]
        );
        assert!(plan.covers(&bbox(50, 50, 1, 1)));
    }

    #[test]
    fn empty_bbox_list_plans_zero_tiles() {
        let plan = plan_tiles(800, 600, &[], &TileConfig::default()).unwrap();
        assert_eq!(plan.tiles.len(), 0);
        assert_eq!(plan.image_width, 800);
        assert_eq!(plan.image_height, 600);
    }

    #[test]
    fn identical_tiles_from_overlapping_bboxes_deduplicate() {
        // The second bbox's tile is exactly the second tile of the
        // first bbox's grid, so it must not appear twice.
        let plan = plan_tiles(
            2048,
            100,
            &[bbox(0, 0, 1500, 100), bbox(476, 0, 1024, 100)],
            &TileConfig::default(),
        )
        .unwrap();
        assert_eq!(plan.tiles.len(), 2);
        assert_eq!(
            plan.tiles[0],
            Tile {
                x: 0,
                y: 0,
                width: 1024,
                height: 100
            }
        );
        assert_eq!(
            plan.tiles[1],
            Tile {
                x: 476,
                y: 0,
                width: 1024,
                height: 100
            }
        );
        assert!(plan.covers(&bbox(0, 0, 1500, 100)));
        assert!(plan.covers(&bbox(476, 0, 1024, 100)));
        // The same bbox twice plans each tile once.
        let plan = plan_tiles(
            800,
            600,
            &[bbox(10, 20, 100, 80), bbox(10, 20, 100, 80)],
            &TileConfig::default(),
        )
        .unwrap();
        assert_eq!(plan.tiles.len(), 1);
    }

    #[test]
    fn tile_contains_and_covers_helpers() {
        let tile = Tile {
            x: 10,
            y: 20,
            width: 100,
            height: 80,
        };
        assert!(tile.contains(10, 20));
        assert!(tile.contains(109, 99));
        assert!(!tile.contains(110, 20));
        assert!(!tile.contains(10, 100));
        assert!(!tile.contains(9, 20));
        assert!(tile.covers(&bbox(10, 20, 100, 80)));
        assert!(tile.covers(&bbox(50, 50, 10, 10)));
        assert!(!tile.covers(&bbox(10, 20, 101, 80)));
        assert!(!tile.covers(&bbox(0, 20, 100, 80)));
        assert_eq!(tile.area(), 8000);
    }

    #[test]
    fn tile_covers_reports_a_real_gap() {
        // A hand-made plan that misses the bbox's right edge — the
        // checker must say so (it is not vacuous: it finds gaps).
        let plan = TilePlan {
            image_width: 800,
            image_height: 600,
            tiles: vec![Tile {
                x: 0,
                y: 0,
                width: 100,
                height: 100,
            }],
        };
        assert!(!plan.covers(&bbox(0, 0, 200, 100)));
        assert!(!tile_covers(&plan, &bbox(0, 0, 0, 100)));
        // Two tiles that leave a 1 px vertical gap between them.
        let plan = TilePlan {
            image_width: 800,
            image_height: 600,
            tiles: vec![
                Tile {
                    x: 0,
                    y: 0,
                    width: 100,
                    height: 100,
                },
                Tile {
                    x: 101,
                    y: 0,
                    width: 100,
                    height: 100,
                },
            ],
        };
        assert!(!plan.covers(&bbox(0, 0, 201, 100)));
        // And the same two tiles touching cover it.
        let plan = TilePlan {
            image_width: 800,
            image_height: 600,
            tiles: vec![
                Tile {
                    x: 0,
                    y: 0,
                    width: 100,
                    height: 100,
                },
                Tile {
                    x: 100,
                    y: 0,
                    width: 100,
                    height: 100,
                },
            ],
        };
        assert!(plan.covers(&bbox(0, 0, 200, 100)));
    }

    #[test]
    fn plan_is_deterministic_for_same_input() {
        let bboxes = [bbox(0, 0, 3000, 2000), bbox(2500, 1500, 1500, 1500)];
        let cfg = TileConfig::default();
        let first = plan_tiles(8000, 8000, &bboxes, &cfg).unwrap();
        let second = plan_tiles(8000, 8000, &bboxes, &cfg).unwrap();
        assert_eq!(first, second);
        // And the plan round-trips through JSON (P2-018 embeds it).
        let json = serde_json::to_string(&first).unwrap();
        let back: TilePlan = serde_json::from_str(&json).unwrap();
        assert_eq!(first, back);
    }

    #[test]
    fn invalid_dims_rejected() {
        let cfg = TileConfig::default();
        assert!(matches!(
            plan_tiles(0, 600, &[bbox(0, 0, 10, 10)], &cfg),
            Err(TileError::InvalidDims(0, 600))
        ));
        assert!(matches!(
            plan_tiles(8001, 600, &[bbox(0, 0, 10, 10)], &cfg),
            Err(TileError::InvalidDims(8001, 600))
        ));
        assert!(matches!(
            plan_tiles(8000, 8001, &[bbox(0, 0, 10, 10)], &cfg),
            Err(TileError::InvalidDims(8000, 8001))
        ));
    }

    #[test]
    fn bbox_outside_image_rejected() {
        let cfg = TileConfig::default();
        // Past the right edge.
        assert!(matches!(
            plan_tiles(800, 600, &[bbox(750, 0, 100, 10)], &cfg),
            Err(TileError::BboxOutsideImage(_, 800, 600))
        ));
        // Past the bottom edge.
        assert!(matches!(
            plan_tiles(800, 600, &[bbox(0, 590, 10, 100)], &cfg),
            Err(TileError::BboxOutsideImage(_, 800, 600))
        ));
        // Empty bbox (zero width) — a BoundingBox is >= 1 by contract.
        assert!(matches!(
            plan_tiles(800, 600, &[bbox(0, 0, 0, 10)], &cfg),
            Err(TileError::BboxOutsideImage(_, 800, 600))
        ));
    }

    #[test]
    fn config_defaults_and_validation() {
        let cfg = TileConfig::default();
        assert_eq!(cfg.tile_size, 1024);
        assert_eq!(cfg.overlap, 64);
        assert_eq!(cfg.blend_margin, 32);
        assert!(cfg.validate().is_ok());
        // Zero overlap + zero margin is coherent (tiles abut).
        let mut ok = cfg;
        ok.overlap = 0;
        ok.blend_margin = 0;
        assert!(ok.validate().is_ok());
        // Zero margin with overlap is coherent (hard seams allowed).
        let mut ok = cfg;
        ok.blend_margin = 0;
        assert!(ok.validate().is_ok());
        let mut bad = cfg;
        bad.tile_size = 0;
        assert!(matches!(bad.validate(), Err(TileError::InvalidConfig(_))));
        let mut bad = cfg;
        bad.overlap = 1024;
        assert!(matches!(bad.validate(), Err(TileError::InvalidConfig(_))));
        let mut bad = cfg;
        bad.overlap = 2048;
        assert!(matches!(bad.validate(), Err(TileError::InvalidConfig(_))));
        let mut bad = cfg;
        bad.blend_margin = 33;
        assert!(matches!(bad.validate(), Err(TileError::InvalidConfig(_))));
        // The Settings bridge carries the service defaults.
        let settings = detag_core::config::Settings::default();
        assert_eq!(TileConfig::from_settings(&settings), cfg);
    }

    /// Deterministic xorshift64 — the property test needs a PRNG
    /// and the engine has no `rand` dep, so it owns a seeded one
    /// (the P2-012/P2-013 precedent: the 1000 cases are identical
    /// on every run).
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
    fn property_coverage_and_bounds_1000_cases() {
        // Seeded xorshift, dims 1..=512, 0..=4 bboxes, tile sizes
        // 256/512/1024, overlaps 0/32/64, margins 0/16/32 (with
        // 2*margin <= overlap): on every random plan, every bbox
        // is fully covered, every tile is inside the image and
        // <= tile_size, the plan is deterministic, and the tile
        // count stays within the per-bbox grid bound.
        let mut rng = XorShift64(0x9E3779B97F4A7C15);
        for _case in 0..1000 {
            let width = 1 + (rng.next() % 512) as u32;
            let height = 1 + (rng.next() % 512) as u32;
            let tile_size = [256, 512, 1024][(rng.next() % 3) as usize];
            let overlap = [0, 32, 64][(rng.next() % 3) as usize];
            let blend_margin = [0, 16, 32][(rng.next() % 3) as usize];
            let cfg = TileConfig {
                tile_size,
                overlap,
                blend_margin,
            };
            if cfg.validate().is_err() {
                continue;
            }
            let n_boxes = (rng.next() % 5) as usize;
            let mut bboxes = Vec::new();
            for _ in 0..n_boxes {
                let bw = 1 + (rng.next() % u64::from(width)) as u32;
                let bh = 1 + (rng.next() % u64::from(height)) as u32;
                let bx = (rng.next() % u64::from(width - bw + 1)) as u32;
                let by = (rng.next() % u64::from(height - bh + 1)) as u32;
                bboxes.push(bbox(bx, by, bw, bh));
            }
            let plan = plan_tiles(width, height, &bboxes, &cfg).unwrap();
            for b in &bboxes {
                assert!(plan.covers(b), "bbox {b:?} uncovered in {plan:?}");
            }
            for tile in &plan.tiles {
                assert!(tile.width <= tile_size && tile.height <= tile_size);
                assert!(u64::from(tile.x) + u64::from(tile.width) <= u64::from(width));
                assert!(u64::from(tile.y) + u64::from(tile.height) <= u64::from(height));
            }
            // Determinism: the same inputs plan identically.
            let again = plan_tiles(width, height, &bboxes, &cfg).unwrap();
            assert_eq!(plan, again);
            // Tile-count bound: step >= 192 here, dims <= 512, so
            // at most 4 origins per axis per bbox (16 tiles).
            assert!(plan.tiles.len() <= bboxes.len() * 16);
        }
    }
}
