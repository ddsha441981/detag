//! Coordinate spaces (P2-017, ADR-0085).
//!
//! The pipeline works in FOUR pixel spaces, and until this ticket
//! they were all bare `u32` rects — a `BoundingBox` doc comment
//! claimed "original-image space" while every consumer (NMS merge,
//! tile planner, feather) ran on the decoded pixels, and nothing
//! in the type system could tell a tile-local rect from a
//! decoded-space one. That is exactly how an off-by-scale bug
//! ships: a bbox found at detector scale applied unscaled, a
//! tile-local point pasted without its tile origin, or an
//! original-space hint applied to rotated pixels.
//!
//! # The spaces (ADR-0085 pins them)
//!
//! * [`Original`] — stored-file coordinates, BEFORE orientation
//!   normalization: the dims the container reports (P2-002 decode),
//!   EXIF orientation not yet applied. User hints arrive here
//!   (P2-090: a hint is drawn on the file as stored, so a rotated
//!   JPEG's hint is in original space).
//! * [`Decoded`] — post-`normalize_orientation` pixels (P2-005):
//!   the pipeline's working space. Detectors, regions, and tiles
//!   all operate here. For EXIF 5–8 the decoded dims are the
//!   original dims SWAPPED — that swap is the single most likely
//!   off-by-scale bug, and it is why this space exists as a type.
//! * [`Tile`] — tile-local coordinates inside one P2-016 [`Tile`]:
//!   origin at the tile's decoded-space `(x, y)`. Inpainting
//!   (E2.5) and paste-back (P2-049) work here.
//! * [`Scaled`] — a detector's working scale of decoded space
//!   (FR-D-01 multi-scale template matching, P2-024): the same
//!   pixel grid divided by a [`Scale`] factor. A match found at
//!   scale 1/2 has coords in `Scaled`, never in `Decoded` — the
//!   conversion back is explicit and conservative (it never
//!   shrinks the box).
//!
//! # Rules
//!
//! * The space lives in the Rust type (`Pt<S>`, `Box2<S>`), never
//!   in a runtime flag — passing a `Box2<Scaled>` where a
//!   `Box2<Decoded>` is expected is a compile error, not a test
//!   failure. Serde stays plain (`x`/`y`/`width`/`height`, the
//!   `BoundingBox`/`Tile` precedent); in JSON the space lives in
//!   the FIELD NAME (e.g. `bbox_decoded`), never in a tag the
//!   reader could ignore.
//! * Conversions are explicit methods, never silent: original↔
//!   decoded needs the [`AppliedTransform`] (P2-005), decoded↔tile
//!   needs the tile, scaled↔decoded needs the [`Scale`]. The exact
//!   conversions FAIL (typed [`SpaceError`]) when the rect lies
//!   outside the source space; the CLAMP helpers are separate,
//!   named `clamp_*`, and return `Option` (`None` when nothing
//!   remains) — a clamp at a call site is visible, never hidden
//!   inside a conversion (the P2-016 no-silent-clamp precedent).
//! * Rects are half-open: `[x, x+width) × [y, y+height)`.
//!   Orientation mapping is done by mapping the two corners as
//!   POINTS and rebuilding the box — one source of truth, so a
//!   rect roundtrip is exact exactly when the point roundtrip is.
//! * Scale mapping is CONSERVATIVE: the origin floors, the far
//!   edge ceils, so a converted box always COVERS at least the
//!   same pixels — it never shrinks (a shrunk box could drop a
//!   watermark pixel out of the inpaint region). A decoded→scaled→
//!   decoded roundtrip therefore CONTAINS the original (tested),
//!   and is exact when the scale divides evenly. All arithmetic
//!   is `u64`: a `u32::MAX` corner plus a scale must not wrap.
//! * No config, no env vars, no caller yet: detectors (E2.3),
//!   inpainting (E2.5), hints (E2.9) and paste-back (P2-049)
//!   consume these types — the parse-only precedent (P2-003–
//!   P2-016). The quality policy forbids resizing the pipeline
//!   image, so `Scaled` is a DETECTOR working scale only, never
//!   a resized copy of the image.

use crate::orientation::AppliedTransform;
use crate::region::{BoundingBox, Point};
use crate::tiles::Tile;

/// Marker: stored-file coordinates, pre-orientation (see module docs).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Original;

/// Marker: post-`normalize_orientation` pixels — the working space.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Decoded;

/// Marker: tile-local coordinates inside one [`Tile`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TileSpace;

/// Marker: a detector's working scale of decoded space (see [`Scale`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Scaled;

/// Why a coordinate-space operation failed. No panics: every
/// rejection is a value.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum SpaceError {
    /// A box could not be built: zero width/height, or `x + width`
    /// / `y + height` overflows `u32` (half-open end must fit).
    #[error("invalid box: x={0} y={1} width={2} height={3} ({4})")]
    InvalidBox(u32, u32, u32, u32, &'static str),
    /// A point or box lies outside the image it was converted or
    /// clamped against (`{4}x{5}`).
    #[error("point/box ({0}, {1}, {2}x{3}) lies outside the {4}x{5} image")]
    OutsideImage(u32, u32, u32, u32, u32, u32),
    /// A point or box lies outside the tile it was converted into
    /// (tile origin `{4}, {5}`, `{6}x{7}`).
    #[error("point/box ({0}, {1}, {2}x{3}) lies outside tile at ({4}, {5}), {6}x{7}")]
    OutsideTile(u32, u32, u32, u32, u32, u32, u32, u32),
    /// A scale factor is invalid: numerator and denominator must
    /// both be `>= 1`.
    #[error("invalid scale {0}/{1}: numerator and denominator must both be >= 1")]
    InvalidScale(u32, u32),
    /// Adding a tile origin to a tile-local point/box overflows `u32`.
    #[error("tile-local point/box ({0}, {1}) plus tile origin ({2}, {3}) overflows u32")]
    TileOriginOverflow(u32, u32, u32, u32),
}

/// A detector working scale as an exact rational `num / den`
/// (FR-D-01 multi-scale matching, P2-024 hook): the working image
/// is the decoded image divided by this factor. `1/2` means the
/// detector ran at half resolution; `2/1` means it ran doubled.
/// Exact rationals keep the mapping deterministic (FR-D-06) — no
/// `f32` rounding anywhere in the pipeline.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Scale {
    /// Numerator of the working-scale factor, `>= 1`.
    pub num: u32,
    /// Denominator of the working-scale factor, `>= 1`.
    pub den: u32,
}

impl Scale {
    /// Build a scale factor; both parts must be `>= 1`.
    pub fn new(num: u32, den: u32) -> Result<Self, SpaceError> {
        if num == 0 || den == 0 {
            return Err(SpaceError::InvalidScale(num, den));
        }
        Ok(Self { num, den })
    }

    /// The identity scale (`1/1`): scaled space IS decoded space.
    pub fn identity() -> Self {
        Self { num: 1, den: 1 }
    }
}

/// One pixel coordinate in space `S` (origin top-left).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(bound = "")]
pub struct Pt<S> {
    /// Column, `0..width` of the space's image.
    pub x: u32,
    /// Row, `0..height` of the space's image.
    pub y: u32,
    /// The space this point lives in — zero-sized, type-level only.
    #[serde(skip)]
    pub _space: std::marker::PhantomData<S>,
}

impl<S> Pt<S> {
    /// Build a point. Any `u32` pair is a valid point — bounds are
    /// checked by the conversions, not the constructor.
    pub fn new(x: u32, y: u32) -> Self {
        Self {
            x,
            y,
            _space: std::marker::PhantomData,
        }
    }

    /// Clamp the point into the `width × height` image: a point
    /// past the edge lands ON the edge (always succeeds — a point
    /// has no extent to lose).
    pub fn clamp_to(&self, width: u32, height: u32) -> Self {
        Self::new(
            self.x.min(width.saturating_sub(1)),
            self.y.min(height.saturating_sub(1)),
        )
    }
}

/// An axis-aligned bounding box in space `S`, half-open:
/// `[x, x+width) × [y, y+height)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(bound = "")]
pub struct Box2<S> {
    /// Left edge (inclusive).
    pub x: u32,
    /// Top edge (inclusive).
    pub y: u32,
    /// Width in pixels, always `>= 1`.
    pub width: u32,
    /// Height in pixels, always `>= 1`.
    pub height: u32,
    /// The space this box lives in — zero-sized, type-level only.
    #[serde(skip)]
    pub _space: std::marker::PhantomData<S>,
}

impl<S> Box2<S> {
    /// Build a box: `width`/`height` must be `>= 1` and the
    /// half-open ends `x + width`, `y + height` must fit `u32`.
    pub fn new(x: u32, y: u32, width: u32, height: u32) -> Result<Self, SpaceError> {
        if width == 0 || height == 0 {
            return Err(SpaceError::InvalidBox(
                x,
                y,
                width,
                height,
                "width and height must both be >= 1",
            ));
        }
        if u64::from(x) + u64::from(width) > u64::from(u32::MAX)
            || u64::from(y) + u64::from(height) > u64::from(u32::MAX)
        {
            return Err(SpaceError::InvalidBox(
                x,
                y,
                width,
                height,
                "half-open end overflows u32",
            ));
        }
        Ok(Self {
            x,
            y,
            width,
            height,
            _space: std::marker::PhantomData,
        })
    }

    /// Right edge (exclusive) as `u64` — never wraps.
    pub fn right(&self) -> u64 {
        u64::from(self.x) + u64::from(self.width)
    }

    /// Bottom edge (exclusive) as `u64` — never wraps.
    pub fn bottom(&self) -> u64 {
        u64::from(self.y) + u64::from(self.height)
    }

    /// Area in pixels.
    pub fn area(&self) -> u64 {
        u64::from(self.width) * u64::from(self.height)
    }

    /// Whether the point lies inside this box.
    pub fn contains_pt(&self, p: Pt<S>) -> bool {
        p.x >= self.x
            && p.y >= self.y
            && u64::from(p.x) < self.right()
            && u64::from(p.y) < self.bottom()
    }

    /// Whether the box lies fully inside this box.
    pub fn contains_box(&self, other: Box2<S>) -> bool {
        other.x >= self.x
            && other.y >= self.y
            && other.right() <= self.right()
            && other.bottom() <= self.bottom()
    }

    /// Clamp the box into the `width × height` image: the
    /// intersection, or `None` when the box lies fully outside
    /// (there is nothing left to keep — a zero-size box is not a
    /// box). A partial overlap keeps the overlapping part.
    pub fn clamp_to(&self, width: u32, height: u32) -> Option<Self> {
        let x0 = u64::from(self.x).min(u64::from(width));
        let y0 = u64::from(self.y).min(u64::from(height));
        let x1 = self.right().min(u64::from(width));
        let y1 = self.bottom().min(u64::from(height));
        if x1 <= x0 || y1 <= y0 {
            return None;
        }
        // The intersection is non-empty and inside the image, so
        // `new` cannot fail; the `debug_assert!` pins that.
        let b = Self::new(x0 as u32, y0 as u32, (x1 - x0) as u32, (y1 - y0) as u32);
        debug_assert!(b.is_ok());
        b.ok()
    }

    /// Whether the box lies fully inside the `width × height` image.
    pub fn inside(&self, width: u32, height: u32) -> bool {
        u64::from(self.x) + u64::from(self.width) <= u64::from(width)
            && u64::from(self.y) + u64::from(self.height) <= u64::from(height)
    }
}

// --- Orientation mapping (P2-005's AppliedTransform) -----------------
//
// A point `(x, y)` in a `W × H` image maps under each EXIF
// transform to the point below in the target image (whose dims are
// `target_dims`); a rect maps by mapping its two corners
// `(x, y)` and `(x+width-1, y+height-1)` and rebuilding — one
// source of truth for points and rects.

/// The inverse of `t`: applying `t` then `inverse(t)` is the
/// identity (flips and 180° are their own inverse; 90° ↔ 270°;
/// transpose and transverse are their own inverse).
fn inverse_transform(t: AppliedTransform) -> AppliedTransform {
    match t {
        AppliedTransform::Identity => AppliedTransform::Identity,
        AppliedTransform::FlipHorizontal => AppliedTransform::FlipHorizontal,
        AppliedTransform::Rotate180 => AppliedTransform::Rotate180,
        AppliedTransform::FlipVertical => AppliedTransform::FlipVertical,
        AppliedTransform::Rotate90FlipH => AppliedTransform::Rotate90FlipH,
        AppliedTransform::Rotate90 => AppliedTransform::Rotate270,
        AppliedTransform::Rotate270FlipH => AppliedTransform::Rotate270FlipH,
        AppliedTransform::Rotate270 => AppliedTransform::Rotate90,
    }
}

/// Map a point `(x, y)` in a `w × h` image under `t`.
/// Caller guarantees `x < w` and `y < h`; arithmetic is `u64`.
fn map_point(t: AppliedTransform, x: u32, y: u32, w: u32, h: u32) -> (u32, u32) {
    let (x, y, w, h) = (u64::from(x), u64::from(y), u64::from(w), u64::from(h));
    let (nx, ny) = match t {
        AppliedTransform::Identity => (x, y),
        AppliedTransform::FlipHorizontal => (w - 1 - x, y),
        AppliedTransform::Rotate180 => (w - 1 - x, h - 1 - y),
        AppliedTransform::FlipVertical => (x, h - 1 - y),
        // Transpose (EXIF 5): swap the axes.
        AppliedTransform::Rotate90FlipH => (y, x),
        // Rotate 90° clockwise (EXIF 6): (x, y) -> (H-1-y, x).
        AppliedTransform::Rotate90 => (h - 1 - y, x),
        // Transverse (EXIF 7): (x, y) -> (H-1-y, W-1-x).
        AppliedTransform::Rotate270FlipH => (h - 1 - y, w - 1 - x),
        // Rotate 270° clockwise (EXIF 8): (x, y) -> (y, W-1-x).
        AppliedTransform::Rotate270 => (y, w - 1 - x),
    };
    (nx as u32, ny as u32)
}

/// Map a box under `t` by mapping its two corners as points and
/// rebuilding: the min corner becomes the origin, the max corner
/// plus one the far edge. Exact whenever the point map is exact.
fn map_box(t: AppliedTransform, b: (u32, u32, u32, u32), w: u32, h: u32) -> (u32, u32, u32, u32) {
    let (x, y, bw, bh) = b;
    let (x0, y0) = map_point(t, x, y, w, h);
    let (x1, y1) = map_point(t, x + bw - 1, y + bh - 1, w, h);
    let (nx, ny) = (x0.min(x1), y0.min(y1));
    let (nw, nh) = (x0.max(x1) - nx + 1, y0.max(y1) - ny + 1);
    (nx, ny, nw, nh)
}

// --- Original <-> Decoded (orientation) ------------------------------

impl Pt<Original> {
    /// Map this original-space point into decoded space under the
    /// orientation transform `t` that `normalize_orientation`
    /// applied. `orig_w`/`orig_h` are the ORIGINAL dims; fails
    /// when the point lies outside them.
    pub fn to_decoded(
        &self,
        t: AppliedTransform,
        orig_w: u32,
        orig_h: u32,
    ) -> Result<Pt<Decoded>, SpaceError> {
        if self.x >= orig_w || self.y >= orig_h {
            return Err(SpaceError::OutsideImage(
                self.x, self.y, 1, 1, orig_w, orig_h,
            ));
        }
        let (x, y) = map_point(t, self.x, self.y, orig_w, orig_h);
        Ok(Pt::new(x, y))
    }
}

impl Pt<Decoded> {
    /// Map this decoded-space point back into original space: the
    /// inverse of [`Pt<Original>::to_decoded`]. `dec_w`/`dec_h` are
    /// the DECODED dims; fails when the point lies outside them.
    pub fn to_original(
        &self,
        t: AppliedTransform,
        dec_w: u32,
        dec_h: u32,
    ) -> Result<Pt<Original>, SpaceError> {
        if self.x >= dec_w || self.y >= dec_h {
            return Err(SpaceError::OutsideImage(self.x, self.y, 1, 1, dec_w, dec_h));
        }
        let (x, y) = map_point(inverse_transform(t), self.x, self.y, dec_w, dec_h);
        Ok(Pt::new(x, y))
    }
}

impl Box2<Original> {
    /// Map this original-space box into decoded space under `t`.
    /// `orig_w`/`orig_h` are the ORIGINAL dims; fails when the box
    /// is not fully inside them.
    pub fn to_decoded(
        &self,
        t: AppliedTransform,
        orig_w: u32,
        orig_h: u32,
    ) -> Result<Box2<Decoded>, SpaceError> {
        if !self.inside(orig_w, orig_h) {
            return Err(SpaceError::OutsideImage(
                self.x,
                self.y,
                self.width,
                self.height,
                orig_w,
                orig_h,
            ));
        }
        let (x, y, w, h) = map_box(t, (self.x, self.y, self.width, self.height), orig_w, orig_h);
        // The mapped box is valid by construction (the source box
        // was valid and inside, the map is a bijection).
        Ok(Box2::new(x, y, w, h).expect("orientation-mapped box is valid"))
    }
}

impl Box2<Decoded> {
    /// Map this decoded-space box back into original space: the
    /// inverse of [`Box2<Original>::to_decoded`]. `dec_w`/`dec_h`
    /// are the DECODED dims; fails when the box is not fully inside
    /// them.
    pub fn to_original(
        &self,
        t: AppliedTransform,
        dec_w: u32,
        dec_h: u32,
    ) -> Result<Box2<Original>, SpaceError> {
        if !self.inside(dec_w, dec_h) {
            return Err(SpaceError::OutsideImage(
                self.x,
                self.y,
                self.width,
                self.height,
                dec_w,
                dec_h,
            ));
        }
        let (x, y, w, h) = map_box(
            inverse_transform(t),
            (self.x, self.y, self.width, self.height),
            dec_w,
            dec_h,
        );
        Ok(Box2::new(x, y, w, h).expect("orientation-mapped box is valid"))
    }
}

// --- Decoded <-> Tile -------------------------------------------------

impl Pt<TileSpace> {
    /// Map this tile-local point into decoded space by adding the
    /// tile's decoded-space origin. Fails only on `u32` overflow
    /// (impossible for real tiles — they live inside the 8000 px
    /// P2-006 caps — but the conversion never wraps silently).
    pub fn to_decoded(&self, tile: &Tile) -> Result<Pt<Decoded>, SpaceError> {
        let x = self.x.checked_add(tile.x);
        let y = self.y.checked_add(tile.y);
        match (x, y) {
            (Some(x), Some(y)) => Ok(Pt::new(x, y)),
            _ => Err(SpaceError::TileOriginOverflow(
                self.x, self.y, tile.x, tile.y,
            )),
        }
    }
}

impl Pt<Decoded> {
    /// Map this decoded-space point into tile-local coordinates.
    /// Fails when the point lies outside the tile — a tile-local
    /// point outside its tile is a bug, never a clamp.
    pub fn to_tile(&self, tile: &Tile) -> Result<Pt<TileSpace>, SpaceError> {
        if self.x < tile.x
            || self.y < tile.y
            || self.x >= tile.x + tile.width
            || self.y >= tile.y + tile.height
        {
            return Err(SpaceError::OutsideTile(
                self.x,
                self.y,
                1,
                1,
                tile.x,
                tile.y,
                tile.width,
                tile.height,
            ));
        }
        Ok(Pt::new(self.x - tile.x, self.y - tile.y))
    }
}

impl Box2<TileSpace> {
    /// Map this tile-local box into decoded space by adding the
    /// tile's decoded-space origin. Fails only on `u32` overflow.
    pub fn to_decoded(&self, tile: &Tile) -> Result<Box2<Decoded>, SpaceError> {
        let x = self.x.checked_add(tile.x);
        let y = self.y.checked_add(tile.y);
        match (x, y) {
            (Some(x), Some(y)) => Ok(Box2::new(x, y, self.width, self.height)
                .expect("tile-local box plus origin is valid")),
            _ => Err(SpaceError::TileOriginOverflow(
                self.x, self.y, tile.x, tile.y,
            )),
        }
    }
}

impl Box2<Decoded> {
    /// Map this decoded-space box into tile-local coordinates.
    /// EXACT: fails when the box is not FULLY inside the tile.
    /// For a box that only overlaps the tile, use
    /// [`Box2::clamp_to_tile`] — the clipping is then visible at
    /// the call site.
    pub fn to_tile(&self, tile: &Tile) -> Result<Box2<TileSpace>, SpaceError> {
        if self.x < tile.x
            || self.y < tile.y
            || self.right() > u64::from(tile.x) + u64::from(tile.width)
            || self.bottom() > u64::from(tile.y) + u64::from(tile.height)
        {
            return Err(SpaceError::OutsideTile(
                self.x,
                self.y,
                self.width,
                self.height,
                tile.x,
                tile.y,
                tile.width,
                tile.height,
            ));
        }
        Ok(
            Box2::new(self.x - tile.x, self.y - tile.y, self.width, self.height)
                .expect("box inside tile converts to a valid tile-local box"),
        )
    }

    /// Clip this decoded-space box to the tile and convert the
    /// overlap to tile-local coordinates, or `None` when the box
    /// does not touch the tile at all. This is the paste-back
    /// helper (P2-049): a box spanning several tiles is clipped
    /// per tile, never silently re-based.
    pub fn clamp_to_tile(&self, tile: &Tile) -> Option<Box2<TileSpace>> {
        let tile_box = Box2::<Decoded>::new(tile.x, tile.y, tile.width, tile.height)
            .expect("a tile is a valid decoded-space box");
        let x0 = u64::from(self.x).max(u64::from(tile_box.x));
        let y0 = u64::from(self.y).max(u64::from(tile_box.y));
        let x1 = self.right().min(tile_box.right());
        let y1 = self.bottom().min(tile_box.bottom());
        if x1 <= x0 || y1 <= y0 {
            return None;
        }
        Some(
            Box2::new(
                (x0 - u64::from(tile.x)) as u32,
                (y0 - u64::from(tile.y)) as u32,
                (x1 - x0) as u32,
                (y1 - y0) as u32,
            )
            .expect("tile intersection is a valid tile-local box"),
        )
    }
}

// --- Decoded <-> Scaled (detector working scale) ----------------------
//
// Conservative rounding: the origin floors, the far edge ceils,
// so the converted box always covers AT LEAST the same pixels.
// A decoded -> scaled -> decoded roundtrip therefore CONTAINS the
// original (never a subset); it is exact when the scale divides
// the coordinates evenly.

/// `a * num / den`, floored, in `u64` — never wraps.
fn mul_div_floor(a: u32, num: u32, den: u32) -> u64 {
    u64::from(a) * u64::from(num) / u64::from(den)
}

/// `a * num / den`, ceiled, in `u64` — never wraps.
fn mul_div_ceil(a: u32, num: u32, den: u32) -> u64 {
    (u64::from(a) * u64::from(num) + u64::from(den) - 1) / u64::from(den)
}

impl Pt<Decoded> {
    /// Map this decoded-space point into a detector's working
    /// scale (`scale` divides the coordinates). Floors, so the
    /// scaled point is the top-left pixel the decoded point
    /// lands in.
    pub fn to_scaled(&self, scale: Scale) -> Pt<Scaled> {
        Pt::new(
            mul_div_floor(self.x, scale.num, scale.den) as u32,
            mul_div_floor(self.y, scale.num, scale.den) as u32,
        )
    }
}

impl Pt<Scaled> {
    /// Map this scaled-space point back into decoded space
    /// (multiplies by the inverse factor). Floors; a point
    /// roundtrip is exact only when the scale divides evenly —
    /// use boxes (conservative) when coverage matters.
    pub fn to_decoded(&self, scale: Scale) -> Pt<Decoded> {
        Pt::new(
            mul_div_floor(self.x, scale.den, scale.num) as u32,
            mul_div_floor(self.y, scale.den, scale.num) as u32,
        )
    }
}

impl Box2<Decoded> {
    /// Map this decoded-space box into a detector's working scale.
    /// Conservative: origin floors, far edge ceils — the scaled
    /// box covers at least the same pixels.
    pub fn to_scaled(&self, scale: Scale) -> Box2<Scaled> {
        let x0 = mul_div_floor(self.x, scale.num, scale.den);
        let y0 = mul_div_floor(self.y, scale.num, scale.den);
        let x1 = mul_div_ceil(self.x + self.width, scale.num, scale.den);
        let y1 = mul_div_ceil(self.y + self.height, scale.num, scale.den);
        // Non-empty: the ceil of the far edge is strictly above
        // the floor of the origin (width >= 1 maps to >= 1 scaled
        // px when num >= 1... except a 1 px box at scale 1/1000:
        // floor and ceil can still coincide? No: ceil(x2) >
        // floor(x) whenever x2 > x, because ceil(x2) >= floor(x2)
        // >= floor(x), and ceil(x2) == floor(x) would need
        // x2 <= x — impossible. So width >= 1 always.)
        Box2::new(x0 as u32, y0 as u32, (x1 - x0) as u32, (y1 - y0) as u32)
            .expect("conservative scale mapping yields a valid box")
    }
}

impl Box2<Scaled> {
    /// Map this scaled-space box back into decoded space.
    /// Conservative: origin floors, far edge ceils.
    pub fn to_decoded(&self, scale: Scale) -> Box2<Decoded> {
        let x0 = mul_div_floor(self.x, scale.den, scale.num);
        let y0 = mul_div_floor(self.y, scale.den, scale.num);
        let x1 = mul_div_ceil(self.x + self.width, scale.den, scale.num);
        let y1 = mul_div_ceil(self.y + self.height, scale.den, scale.num);
        Box2::new(x0 as u32, y0 as u32, (x1 - x0) as u32, (y1 - y0) as u32)
            .expect("conservative scale mapping yields a valid box")
    }
}

// --- From conversions to the existing bare rects ----------------------
//
// ADR-0085 pins the reading: `BoundingBox` / `Region` / `Tile`
// all describe DECODED space (post-orientation pixels — the only
// pixels detectors, NMS, and tiles ever see). The old
// "original-image space" doc comment on `BoundingBox` was wrong
// and is corrected by this ticket; original-space geometry enters
// the pipeline only through `Box2<Original>::to_decoded`.

impl From<BoundingBox> for Box2<Decoded> {
    fn from(b: BoundingBox) -> Self {
        Box2::new(b.x, b.y, b.width, b.height).expect("a BoundingBox is a valid decoded-space box")
    }
}

impl From<Box2<Decoded>> for BoundingBox {
    fn from(b: Box2<Decoded>) -> Self {
        BoundingBox {
            x: b.x,
            y: b.y,
            width: b.width,
            height: b.height,
        }
    }
}

impl From<Tile> for Box2<Decoded> {
    fn from(t: Tile) -> Self {
        Box2::new(t.x, t.y, t.width, t.height).expect("a Tile is a valid decoded-space box")
    }
}

impl From<Point> for Pt<Decoded> {
    fn from(p: Point) -> Self {
        Pt::new(p.x, p.y)
    }
}

impl From<Pt<Decoded>> for Point {
    fn from(p: Pt<Decoded>) -> Self {
        Point { x: p.x, y: p.y }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// All eight EXIF transforms, in EXIF value order (1..=8).
    const TRANSFORMS: [AppliedTransform; 8] = [
        AppliedTransform::Identity,
        AppliedTransform::FlipHorizontal,
        AppliedTransform::Rotate180,
        AppliedTransform::FlipVertical,
        AppliedTransform::Rotate90FlipH,
        AppliedTransform::Rotate90,
        AppliedTransform::Rotate270FlipH,
        AppliedTransform::Rotate270,
    ];

    /// A 4×3 original (non-square, so a swapped-dims bug shows)
    /// with a 2×1 box at (1, 1) — asymmetric on both axes, so a
    /// wrong flip/rotation shows in every coordinate.
    const OW: u32 = 4;
    const OH: u32 = 3;

    fn obox() -> Box2<Original> {
        Box2::new(1, 1, 2, 1).unwrap()
    }

    fn opt() -> Pt<Original> {
        Pt::new(1, 1)
    }

    #[test]
    fn identity_maps_to_itself() {
        let t = AppliedTransform::Identity;
        assert_eq!(
            opt().to_decoded(t, OW, OH).unwrap(),
            Pt::<Decoded>::new(1, 1)
        );
        assert_eq!(
            obox().to_decoded(t, OW, OH).unwrap(),
            Box2::<Decoded>::new(1, 1, 2, 1).unwrap()
        );
    }

    #[test]
    fn flip_horizontal_mirrors_x() {
        let t = AppliedTransform::FlipHorizontal;
        // x=1 in a 4-wide image mirrors to x=2; the 2-wide box
        // [1,3) mirrors to [1,3) — symmetric case, so also check
        // the corner point (0,0) -> (3,0).
        assert_eq!(
            Pt::<Original>::new(0, 0).to_decoded(t, OW, OH).unwrap(),
            Pt::<Decoded>::new(3, 0)
        );
        assert_eq!(
            obox().to_decoded(t, OW, OH).unwrap(),
            Box2::<Decoded>::new(1, 1, 2, 1).unwrap()
        );
        assert_eq!(
            Box2::<Original>::new(0, 0, 1, 1)
                .unwrap()
                .to_decoded(t, OW, OH)
                .unwrap(),
            Box2::<Decoded>::new(3, 0, 1, 1).unwrap()
        );
    }

    #[test]
    fn rotate_180_mirrors_both_axes() {
        let t = AppliedTransform::Rotate180;
        assert_eq!(
            Pt::<Original>::new(0, 0).to_decoded(t, OW, OH).unwrap(),
            Pt::<Decoded>::new(3, 2)
        );
        assert_eq!(
            obox().to_decoded(t, OW, OH).unwrap(),
            Box2::<Decoded>::new(1, 1, 2, 1).unwrap()
        );
        assert_eq!(
            Box2::<Original>::new(0, 0, 1, 1)
                .unwrap()
                .to_decoded(t, OW, OH)
                .unwrap(),
            Box2::<Decoded>::new(3, 2, 1, 1).unwrap()
        );
    }

    #[test]
    fn flip_vertical_mirrors_y() {
        let t = AppliedTransform::FlipVertical;
        assert_eq!(
            Pt::<Original>::new(0, 0).to_decoded(t, OW, OH).unwrap(),
            Pt::<Decoded>::new(0, 2)
        );
        assert_eq!(
            Box2::<Original>::new(0, 0, 1, 1)
                .unwrap()
                .to_decoded(t, OW, OH)
                .unwrap(),
            Box2::<Decoded>::new(0, 2, 1, 1).unwrap()
        );
    }

    #[test]
    fn rotate_90_cw_swaps_dims_and_maps_corners() {
        let t = AppliedTransform::Rotate90;
        // (0,0) in 4x3 -> (2,0) in 3x4; (3,2) -> (0,3).
        assert_eq!(
            Pt::<Original>::new(0, 0).to_decoded(t, OW, OH).unwrap(),
            Pt::<Decoded>::new(2, 0)
        );
        assert_eq!(
            Pt::<Original>::new(3, 2).to_decoded(t, OW, OH).unwrap(),
            Pt::<Decoded>::new(0, 3)
        );
        // The 2x1 box at (1,1) becomes a 1x2 box at (1,1) in 3x4.
        assert_eq!(
            obox().to_decoded(t, OW, OH).unwrap(),
            Box2::<Decoded>::new(1, 1, 1, 2).unwrap()
        );
    }

    #[test]
    fn rotate_270_cw_swaps_dims_and_maps_corners() {
        let t = AppliedTransform::Rotate270;
        assert_eq!(
            Pt::<Original>::new(0, 0).to_decoded(t, OW, OH).unwrap(),
            Pt::<Decoded>::new(0, 3)
        );
        assert_eq!(
            Pt::<Original>::new(3, 2).to_decoded(t, OW, OH).unwrap(),
            Pt::<Decoded>::new(2, 0)
        );
        assert_eq!(
            obox().to_decoded(t, OW, OH).unwrap(),
            Box2::<Decoded>::new(1, 1, 1, 2).unwrap()
        );
    }

    #[test]
    fn transpose_swaps_axes() {
        let t = AppliedTransform::Rotate90FlipH;
        assert_eq!(
            Pt::<Original>::new(0, 0).to_decoded(t, OW, OH).unwrap(),
            Pt::<Decoded>::new(0, 0)
        );
        assert_eq!(
            Pt::<Original>::new(3, 2).to_decoded(t, OW, OH).unwrap(),
            Pt::<Decoded>::new(2, 3)
        );
        assert_eq!(
            obox().to_decoded(t, OW, OH).unwrap(),
            Box2::<Decoded>::new(1, 1, 1, 2).unwrap()
        );
    }

    #[test]
    fn transverse_swaps_axes_and_mirrors() {
        let t = AppliedTransform::Rotate270FlipH;
        assert_eq!(
            Pt::<Original>::new(0, 0).to_decoded(t, OW, OH).unwrap(),
            Pt::<Decoded>::new(2, 3)
        );
        assert_eq!(
            Pt::<Original>::new(3, 2).to_decoded(t, OW, OH).unwrap(),
            Pt::<Decoded>::new(0, 0)
        );
        assert_eq!(
            obox().to_decoded(t, OW, OH).unwrap(),
            Box2::<Decoded>::new(1, 1, 1, 2).unwrap()
        );
    }

    #[test]
    fn orientation_out_of_bounds_is_an_error_not_a_wrap() {
        let t = AppliedTransform::Rotate90;
        assert!(Pt::<Original>::new(4, 0).to_decoded(t, OW, OH).is_err());
        assert!(Pt::<Original>::new(0, 3).to_decoded(t, OW, OH).is_err());
        assert!(Box2::<Original>::new(3, 0, 2, 1)
            .unwrap()
            .to_decoded(t, OW, OH)
            .is_err());
    }

    /// Deterministic LCG (the P2-013/014/015/016 precedent — no
    /// RNG crate, no flaky seeds).
    struct Lcg(u64);
    impl Lcg {
        fn next(&mut self) -> u64 {
            self.0 = self
                .0
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            self.0 >> 33
        }
    }

    #[test]
    fn orientation_roundtrip_is_exact_for_all_transforms() {
        // 200 random boxes × all 8 transforms: decoded -> original
        // is the exact inverse of original -> decoded.
        let mut rng = Lcg(0x05ee_d017);
        for _ in 0..200 {
            let w = 1 + (rng.next() % 8000) as u32;
            let h = 1 + (rng.next() % 8000) as u32;
            let bw = 1 + (rng.next() % w as u64) as u32;
            let bh = 1 + (rng.next() % h as u64) as u32;
            let x = (rng.next() % (w - bw + 1) as u64) as u32;
            let y = (rng.next() % (h - bh + 1) as u64) as u32;
            let src = Box2::<Original>::new(x, y, bw, bh).unwrap();
            for t in TRANSFORMS {
                let dec = src.to_decoded(t, w, h).unwrap();
                let (dw, dh) = match t {
                    AppliedTransform::Identity
                    | AppliedTransform::FlipHorizontal
                    | AppliedTransform::Rotate180
                    | AppliedTransform::FlipVertical => (w, h),
                    _ => (h, w),
                };
                assert_eq!(
                    dec.to_original(t, dw, dh).unwrap(),
                    src,
                    "box roundtrip {t:?}"
                );
                let p = Pt::<Original>::new(x, y);
                let dp = p.to_decoded(t, w, h).unwrap();
                assert_eq!(
                    dp.to_original(t, dw, dh).unwrap(),
                    p,
                    "point roundtrip {t:?}"
                );
            }
        }
    }

    #[test]
    fn decoded_dims_swap_for_the_90_degree_family() {
        // The swap is what makes an original-space box wrong in
        // decoded space: prove it through the mapping, not the
        // dims function — a whole-image box maps to a swapped box.
        let whole = Box2::<Original>::new(0, 0, OW, OH).unwrap();
        for t in [
            AppliedTransform::Rotate90FlipH,
            AppliedTransform::Rotate90,
            AppliedTransform::Rotate270FlipH,
            AppliedTransform::Rotate270,
        ] {
            let dec = whole.to_decoded(t, OW, OH).unwrap();
            assert_eq!((dec.width, dec.height), (OH, OW), "{t:?} swaps dims");
            assert_eq!((dec.x, dec.y), (0, 0));
        }
        for t in [
            AppliedTransform::Identity,
            AppliedTransform::FlipHorizontal,
            AppliedTransform::Rotate180,
            AppliedTransform::FlipVertical,
        ] {
            let dec = whole.to_decoded(t, OW, OH).unwrap();
            assert_eq!((dec.width, dec.height), (OW, OH), "{t:?} keeps dims");
        }
    }

    fn tile() -> Tile {
        Tile {
            x: 100,
            y: 200,
            width: 64,
            height: 32,
        }
    }

    #[test]
    fn tile_local_roundtrip_is_exact() {
        let t = tile();
        let p = Pt::<TileSpace>::new(5, 7);
        let d = p.to_decoded(&t).unwrap();
        assert_eq!(d, Pt::<Decoded>::new(105, 207));
        assert_eq!(d.to_tile(&t).unwrap(), p);
        let b = Box2::<TileSpace>::new(5, 7, 10, 6).unwrap();
        let db = b.to_decoded(&t).unwrap();
        assert_eq!(db, Box2::<Decoded>::new(105, 207, 10, 6).unwrap());
        assert_eq!(db.to_tile(&t).unwrap(), b);
    }

    #[test]
    fn decoded_point_outside_tile_is_an_error() {
        let t = tile();
        assert!(Pt::<Decoded>::new(99, 207).to_tile(&t).is_err());
        assert!(Pt::<Decoded>::new(164, 207).to_tile(&t).is_err());
        assert!(Pt::<Decoded>::new(105, 232).to_tile(&t).is_err());
        // The tile's own far corner is exclusive: (164, 232) is out.
        assert!(Pt::<Decoded>::new(163, 231).to_tile(&t).is_ok());
    }

    #[test]
    fn decoded_box_must_fit_the_tile_exactly() {
        let t = tile();
        // Straddles the right edge: exact conversion fails...
        let b = Box2::<Decoded>::new(160, 207, 10, 6).unwrap();
        assert!(b.to_tile(&t).is_err());
        // ...but the visible clamp keeps the overlap, tile-local.
        assert_eq!(
            b.clamp_to_tile(&t).unwrap(),
            Box2::<TileSpace>::new(60, 7, 4, 6).unwrap()
        );
        // No overlap at all: None.
        let far = Box2::<Decoded>::new(0, 0, 10, 10).unwrap();
        assert_eq!(far.clamp_to_tile(&t), None);
        // Fully inside: exact and clamp agree.
        let inside = Box2::<Decoded>::new(110, 210, 10, 6).unwrap();
        assert_eq!(
            inside.to_tile(&t).unwrap(),
            inside.clamp_to_tile(&t).unwrap()
        );
    }

    #[test]
    fn scale_half_roundtrip_contains_and_exact_on_even_coords() {
        let scale = Scale::new(1, 2).unwrap();
        // Even coords: exact roundtrip.
        let even = Box2::<Decoded>::new(100, 200, 40, 30).unwrap();
        let scaled = even.to_scaled(scale);
        assert_eq!(scaled, Box2::<Scaled>::new(50, 100, 20, 15).unwrap());
        assert_eq!(scaled.to_decoded(scale), even);
        // Odd coords: the roundtrip CONTAINS the original (never
        // shrinks) — the conservative rule, by construction.
        let odd = Box2::<Decoded>::new(101, 201, 41, 31).unwrap();
        let back = odd.to_scaled(scale).to_decoded(scale);
        assert!(
            back.contains_box(odd),
            "roundtrip {back:?} must contain {odd:?}"
        );
        assert!(back.x <= odd.x && back.y <= odd.y);
        assert!(back.right() >= odd.right() && back.bottom() >= odd.bottom());
    }

    #[test]
    fn scale_up_and_down_are_inverse_on_multiples() {
        let up = Scale::new(2, 1).unwrap();
        let b = Box2::<Decoded>::new(10, 20, 30, 40).unwrap();
        assert_eq!(b.to_scaled(up).to_decoded(up), b);
        let down = Scale::new(1, 4).unwrap();
        let c = Box2::<Decoded>::new(100, 200, 40, 80).unwrap();
        assert_eq!(c.to_scaled(down).to_decoded(down), c);
    }

    #[test]
    fn scale_validation_rejects_zero_parts() {
        assert!(Scale::new(0, 2).is_err());
        assert!(Scale::new(2, 0).is_err());
        assert!(Scale::new(0, 0).is_err());
        assert_eq!(Scale::identity(), Scale::new(1, 1).unwrap());
    }

    #[test]
    fn point_clamp_lands_on_the_edge() {
        let p = Pt::<Decoded>::new(500, 5);
        assert_eq!(p.clamp_to(100, 100), Pt::<Decoded>::new(99, 5));
        assert_eq!(
            Pt::<Decoded>::new(5, 5).clamp_to(100, 100),
            Pt::<Decoded>::new(5, 5)
        );
    }

    #[test]
    fn box_clamp_keeps_the_overlap_or_nothing() {
        let b = Box2::<Decoded>::new(90, 90, 20, 20).unwrap();
        assert_eq!(
            b.clamp_to(100, 100).unwrap(),
            Box2::<Decoded>::new(90, 90, 10, 10).unwrap()
        );
        assert_eq!(b.clamp_to(50, 50), None);
        assert_eq!(
            Box2::<Decoded>::new(0, 0, 10, 10)
                .unwrap()
                .clamp_to(100, 100)
                .unwrap(),
            Box2::<Decoded>::new(0, 0, 10, 10).unwrap()
        );
    }

    #[test]
    fn box_new_rejects_zero_size_and_overflow() {
        assert!(Box2::<Decoded>::new(0, 0, 0, 10).is_err());
        assert!(Box2::<Decoded>::new(0, 0, 10, 0).is_err());
        assert!(Box2::<Decoded>::new(u32::MAX, 0, 1, 1).is_err());
        assert!(Box2::<Decoded>::new(1, 0, u32::MAX, 1).is_err());
        // A half-open end of exactly u32::MAX is fine (last pixel
        // u32::MAX - 1): the bound is "end fits u32", not "end < max".
        assert!(Box2::<Decoded>::new(0, 0, u32::MAX, 1).is_ok());
        assert!(Box2::<Decoded>::new(0, 0, 1, 1).is_ok());
    }

    #[test]
    fn from_conversions_pin_decoded_space() {
        // BoundingBox <-> Box2<Decoded> roundtrips exactly: the
        // ADR-0085 pin that BoundingBox IS decoded space.
        let bb = BoundingBox {
            x: 3,
            y: 4,
            width: 5,
            height: 6,
        };
        let b2 = Box2::<Decoded>::from(bb);
        assert_eq!(b2, Box2::<Decoded>::new(3, 4, 5, 6).unwrap());
        assert_eq!(BoundingBox::from(b2), bb);
        // Tile -> Box2<Decoded> is the tile's decoded-space rect.
        let t = tile();
        assert_eq!(
            Box2::<Decoded>::from(t),
            Box2::<Decoded>::new(100, 200, 64, 32).unwrap()
        );
        // Point <-> Pt<Decoded> roundtrips.
        let p = Point { x: 7, y: 8 };
        assert_eq!(Pt::<Decoded>::from(p), Pt::<Decoded>::new(7, 8));
        assert_eq!(Point::from(Pt::<Decoded>::new(7, 8)), p);
    }

    #[test]
    fn contains_helpers_agree_with_edges() {
        let b = Box2::<Decoded>::new(10, 10, 20, 20).unwrap();
        assert!(b.contains_pt(Pt::new(10, 10)));
        assert!(b.contains_pt(Pt::new(29, 29)));
        assert!(!b.contains_pt(Pt::new(30, 10)));
        assert!(b.contains_box(Box2::new(15, 15, 5, 5).unwrap()));
        assert!(!b.contains_box(Box2::new(25, 25, 10, 10).unwrap()));
        assert_eq!(b.area(), 400);
    }

    #[test]
    fn serde_roundtrips_plain_fields() {
        let b = Box2::<Decoded>::new(1, 2, 3, 4).unwrap();
        let json = serde_json::to_string(&b).unwrap();
        assert_eq!(json, r#"{"x":1,"y":2,"width":3,"height":4}"#);
        let back: Box2<Decoded> = serde_json::from_str(&json).unwrap();
        assert_eq!(back, b);
        let p = Pt::<TileSpace>::new(5, 6);
        assert_eq!(serde_json::to_string(&p).unwrap(), r#"{"x":5,"y":6}"#);
    }
}
