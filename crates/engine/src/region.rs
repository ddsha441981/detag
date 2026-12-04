//! Region types — the E2.2 mask & region-ops domain types (P2-011,
//! FR-D-01/02/03/04).
//!
//! [`RegionSet`] is the versioned serde schema every detector, hint
//! path, and (later) job event speaks: a set of [`Region`]s over one
//! image, each with a [`RegionShape`] (box, polygon, or RLE mask), a
//! [`RegionKind`] (`template` | `text` | `hint`), a confidence in
//! `0.0..=1.0`, and the model that produced it (when any).
//!
//! # Coordinate space
//!
//! All coordinates are DECODED-image pixels, origin top-left, `x`
//! right, `y` down — the post-orientation-normalization pixels
//! (ADR-0085, P2-017): `spaces::Box2<Decoded>` is the typed form
//! of these bare rects, and `BoundingBox` converts into it with
//! `From`. Original-space geometry enters the pipeline only
//! through `Box2<Original>::to_decoded` (user hints, P2-090);
//! nothing in this module converts on its own.
//!
//! # Schema versioning
//!
//! `schema_version` is REQUIRED and must equal
//! [`REGION_SCHEMA_VERSION`] (1). [`RegionSet::from_json`] rejects
//! any other version (and a missing version) BEFORE deserializing
//! the body, so a v2 writer can never silently parse as v1. The
//! structs also carry `deny_unknown_fields`: within v1, an unknown
//! field is a hard error, not a silent drop — a reader that does not
//! understand a field must not pretend the region is intact.
//!
//! # RLE mask convention (the P2-012 codec implements exactly this)
//!
//! `runs` alternates starting with the BACKGROUND (0) count: runs[0]
//! background pixels, runs[1] foreground pixels, runs[2] background,
//! and so on, row-major over `width * height` pixels. Every run is
//! `> 0` — EXCEPT runs[0], which may be `0` when the mask starts
//! with a foreground pixel (the ADR-0080 correction, P2-012: a
//! binary string starting with `1` cannot be written as
//! background-first alternating runs with every run `> 0`, so the
//! literal rule made `encode` partial — half of all masks
//! unencodable. A zero run at any index `> 0` is still malformed).
//! The runs sum to exactly `width * height`. The codec ticket
//! (P2-012) owns encode/decode; this ticket owns only the shape +
//! its validation, so a region can already be constructed,
//! validated, and round-tripped before the codec exists.
//!
//! # Validation is fail-closed
//!
//! [`RegionSet::validate`] (and the per-shape validators) reject:
//! zero or over-cap image dims (the P2-006 8000x8000 / 64 MP cap),
//! empty boxes, out-of-bounds boxes/polygons, polygons with fewer
//! than 3 points, RLE masks whose runs do not sum to the mask area,
//! non-finite or out-of-range confidence, and an empty
//! `source_model`. Validation never allocates pixels and never
//! panics: every rejection is a typed [`RegionError`].
//!
//! # What this does NOT do
//!
//! No RLE encode/decode (P2-012), no morphology (P2-013), no NMS /
//! merge (P2-015 — it consumes `area()` + `bbox()` from here), no
//! coordinate-space conversions (P2-017), no job-event serialization
//! (P2-018 — it embeds `RegionSet` JSON), and no caller yet: the
//! detectors that PRODUCE regions land in E2.3, so like the P2-003–
//! P2-008 parse-only pieces, this ticket ships the types + their
//! proof and no fake caller was invented to hide that.

use serde::{Deserialize, Serialize};

/// The schema version every [`RegionSet`] carries. Bump ONLY with a
/// migration of the readers (P2-018 events, E2.3 detectors): old
/// versions must keep parsing or be explicitly rejected by
/// [`RegionSet::from_json`], never silently reinterpreted.
pub const REGION_SCHEMA_VERSION: u32 = 1;

/// Max side of an image a region may describe — the P2-006 intake
/// cap (8000 px). A region over a larger image cannot exist, because
/// the intake rejects the image first (PF-2005).
pub const MAX_REGION_DIMENSION: u32 = 8000;

/// Max pixels of an image a region may describe — the P2-006 cap
/// (8000 x 8000). Equals `MAX_REGION_DIMENSION` squared; checked
/// explicitly so the bound survives any future side-cap change.
pub const MAX_REGION_PIXELS: u64 = 64_000_000;

/// One pixel coordinate in DECODED-image space (origin top-left)
/// — ADR-0085, the same pin as `BoundingBox` below.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub struct Point {
    /// Column, `0..image_width`.
    pub x: u32,
    /// Row, `0..image_height`.
    pub y: u32,
}

/// An axis-aligned bounding box in DECODED-image space
/// (post-orientation-normalization pixels — ADR-0085): the only
/// pixels detectors, NMS, and tiles ever see. Original-space
/// geometry enters the pipeline only through
/// `spaces::Box2<Original>::to_decoded`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub struct BoundingBox {
    /// Left edge (inclusive).
    pub x: u32,
    /// Top edge (inclusive).
    pub y: u32,
    /// Width in pixels, always `>= 1`.
    pub width: u32,
    /// Height in pixels, always `>= 1`.
    pub height: u32,
}

impl BoundingBox {
    /// Area in pixels.
    pub fn area(&self) -> u64 {
        u64::from(self.width) * u64::from(self.height)
    }
}

/// Where a region came from. The kind decides the merge precedence
/// in P2-015: user hints win over automatic detections.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RegionKind {
    /// A template-pack match (FR-D-01 — deterministic badge/mark).
    Template,
    /// A text-detector hit (FR-D-02 — ONNX DBNet-class).
    Text,
    /// A user-supplied hint region (FR-D-03 — `manual` mode).
    Hint,
}

/// The geometry of one region. Internally tagged on `"type"`:
/// `{"type": "box", "x": …, …}`, `{"type": "polygon", "points":
/// […]}`, `{"type": "rle_mask", "width": …, "height": …, "runs":
/// […]}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum RegionShape {
    /// Axis-aligned rectangle. `width` / `height` are `>= 1`;
    /// `x + width <= image_width`, `y + height <= image_height`.
    Box {
        /// Left edge (inclusive).
        x: u32,
        /// Top edge (inclusive).
        y: u32,
        /// Width in pixels, `>= 1`.
        width: u32,
        /// Height in pixels, `>= 1`.
        height: u32,
    },
    /// Closed polygon: at least 3 points, every point inside the
    /// image. The edge from the last point back to the first closes
    /// the shape (no duplicated closing point is stored).
    Polygon {
        /// Vertices in order (clockwise or counter-clockwise).
        points: Vec<Point>,
    },
    /// Run-length-encoded binary mask, row-major over `width *
    /// height` pixels. Runs alternate starting with the background
    /// (0) count; runs[0] may be `0` when the mask starts with a
    /// foreground pixel (the ADR-0080 correction — the only zero
    /// run the format allows); every other run is `> 0`; the runs
    /// sum to exactly `width * height`. The codec is P2-012's; this
    /// is the data shape it encodes.
    RleMask {
        /// Mask width in pixels, `>= 1`.
        width: u32,
        /// Mask height in pixels, `>= 1`.
        height: u32,
        /// Alternating background/foreground run lengths.
        runs: Vec<u32>,
    },
}

impl RegionShape {
    /// Pixel area of the shape: box `w*h`, polygon shoelace area,
    /// RLE the sum of the foreground (odd-index) runs.
    pub fn area(&self) -> u64 {
        match self {
            RegionShape::Box { width, height, .. } => u64::from(*width) * u64::from(*height),
            RegionShape::Polygon { points } => polygon_area(points),
            RegionShape::RleMask { runs, .. } => runs
                .iter()
                .enumerate()
                .filter(|(i, _)| i % 2 == 1)
                .map(|(_, r)| u64::from(*r))
                .sum(),
        }
    }

    /// The conservative bounding box: the box itself, the polygon's
    /// min/max vertex box, or the full mask rect for an RLE mask
    /// (the mask may not touch the edges — P2-015 may tighten it
    /// from the decoded runs). `None` only for a polygon with no
    /// points (invalid, but `bbox` never panics on it).
    pub fn bbox(&self) -> Option<BoundingBox> {
        match self {
            RegionShape::Box {
                x,
                y,
                width,
                height,
            } => Some(BoundingBox {
                x: *x,
                y: *y,
                width: *width,
                height: *height,
            }),
            RegionShape::Polygon { points } => {
                let min_x = points.iter().map(|p| p.x).min()?;
                let min_y = points.iter().map(|p| p.y).min()?;
                let max_x = points.iter().map(|p| p.x).max()?;
                let max_y = points.iter().map(|p| p.y).max()?;
                Some(BoundingBox {
                    x: min_x,
                    y: min_y,
                    // Points are pixel coordinates, so the box spans
                    // max-min+1 pixels in each axis.
                    width: max_x - min_x + 1,
                    height: max_y - min_y + 1,
                })
            }
            RegionShape::RleMask { width, height, .. } => Some(BoundingBox {
                x: 0,
                y: 0,
                width: *width,
                height: *height,
            }),
        }
    }

    /// Fail-closed validation against the image dims. No panics, no
    /// allocation beyond the error string.
    pub fn validate(&self, image_width: u32, image_height: u32) -> Result<(), RegionError> {
        match self {
            RegionShape::Box {
                x,
                y,
                width,
                height,
            } => {
                if *width == 0 || *height == 0 {
                    return Err(RegionError::InvalidShape(format!(
                        "box {width}x{height} at ({x},{y}) has a zero side"
                    )));
                }
                if u64::from(*x) + u64::from(*width) > u64::from(image_width)
                    || u64::from(*y) + u64::from(*height) > u64::from(image_height)
                {
                    return Err(RegionError::InvalidShape(format!(
                        "box at ({x},{y}) size {width}x{height} exceeds image {image_width}x{image_height}"
                    )));
                }
                Ok(())
            }
            RegionShape::Polygon { points } => {
                if points.len() < 3 {
                    return Err(RegionError::InvalidShape(format!(
                        "polygon needs at least 3 points, got {}",
                        points.len()
                    )));
                }
                for point in points {
                    if point.x >= image_width || point.y >= image_height {
                        return Err(RegionError::InvalidShape(format!(
                            "polygon point ({},{}) is outside image {}x{}",
                            point.x, point.y, image_width, image_height
                        )));
                    }
                }
                Ok(())
            }
            RegionShape::RleMask {
                width,
                height,
                runs,
            } => {
                if *width == 0 || *height == 0 {
                    return Err(RegionError::InvalidShape(format!(
                        "rle mask {width}x{height} has a zero side"
                    )));
                }
                let mask_pixels = u64::from(*width) * u64::from(*height);
                let image_pixels = u64::from(image_width) * u64::from(image_height);
                if mask_pixels > image_pixels {
                    return Err(RegionError::InvalidShape(format!(
                        "rle mask {width}x{height} ({mask_pixels} px) exceeds image {image_width}x{image_height} ({image_pixels} px)"
                    )));
                }
                if runs.is_empty() {
                    return Err(RegionError::InvalidShape(
                        "rle mask has no runs".to_string(),
                    ));
                }
                let mut sum: u64 = 0;
                for (i, run) in runs.iter().enumerate() {
                    // runs[0] may be 0 (mask starts with foreground
                    // — the ADR-0080 correction); any later zero
                    // run is malformed.
                    if i > 0 && *run == 0 {
                        return Err(RegionError::InvalidShape(format!(
                            "rle mask run {i} is zero-length"
                        )));
                    }
                    sum += u64::from(*run);
                }
                if sum != mask_pixels {
                    return Err(RegionError::InvalidShape(format!(
                        "rle mask runs sum to {sum}, expected {mask_pixels} ({width}x{height})"
                    )));
                }
                Ok(())
            }
        }
    }
}

/// Shoelace area of a polygon (absolute value, halved). `i128`
/// accumulation: no overflow for any point count at the 8000-px cap
/// (each term is at most 8000*8000, so even a million vertices stay
/// far below the bound).
fn polygon_area(points: &[Point]) -> u64 {
    if points.len() < 3 {
        return 0;
    }
    let mut sum: i128 = 0;
    for i in 0..points.len() {
        let a = points[i];
        let b = points[(i + 1) % points.len()];
        sum += i128::from(a.x) * i128::from(b.y) - i128::from(b.x) * i128::from(a.y);
    }
    (sum.unsigned_abs() / 2) as u64
}

/// One detected / hinted region: its geometry, its provenance, and
/// how sure the producer was.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub struct Region {
    /// The geometry (box, polygon, or RLE mask).
    pub shape: RegionShape,
    /// Where it came from (template / text detector / user hint).
    pub kind: RegionKind,
    /// Producer confidence in `0.0..=1.0`. A user hint carries
    /// `1.0` — the user stated it, the model did not guess it.
    pub confidence: f32,
    /// The producing model, e.g. `"template-pack v3"` or
    /// `"dbnet v1"`; `None` for a user hint (no model involved).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_model: Option<String>,
}

impl Region {
    /// Pixel area of the region (delegates to the shape).
    pub fn area(&self) -> u64 {
        self.shape.area()
    }

    /// The region's bounding box (delegates to the shape).
    pub fn bbox(&self) -> Option<BoundingBox> {
        self.shape.bbox()
    }

    /// Fail-closed validation against the image dims: confidence in
    /// range, non-empty model name when present, shape valid.
    pub fn validate(&self, image_width: u32, image_height: u32) -> Result<(), RegionError> {
        if !self.confidence.is_finite() || !(0.0..=1.0).contains(&self.confidence) {
            return Err(RegionError::InvalidRegion(format!(
                "confidence {} is outside 0.0..=1.0",
                self.confidence
            )));
        }
        if let Some(model) = &self.source_model {
            if model.is_empty() {
                return Err(RegionError::InvalidRegion(
                    "source_model must not be empty when present".to_string(),
                ));
            }
        }
        self.shape.validate(image_width, image_height)?;
        Ok(())
    }
}

/// The versioned set of regions for one image — the unit detectors
/// return, hints merge into, and (from P2-018) job events carry.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub struct RegionSet {
    /// Schema version — must equal [`REGION_SCHEMA_VERSION`].
    pub schema_version: u32,
    /// Decoded-image width in pixels (ADR-0085 — detectors see
    /// post-orientation pixels, so regions are decoded-space).
    pub image_width: u32,
    /// Decoded-image height in pixels (ADR-0085).
    pub image_height: u32,
    /// The regions, in producer order (P2-015 sorts/merges them).
    /// Empty is valid: `detect_only` with no detections is a real
    /// outcome, not an error (FR-D-04).
    pub regions: Vec<Region>,
}

impl RegionSet {
    /// Build a set stamped with the current schema version.
    pub fn new(image_width: u32, image_height: u32, regions: Vec<Region>) -> Self {
        Self {
            schema_version: REGION_SCHEMA_VERSION,
            image_width,
            image_height,
            regions,
        }
    }

    /// Fail-closed validation: version, image dims (1..=8000 per
    /// side, <= 64 MP total — the P2-006 cap), then every region.
    pub fn validate(&self) -> Result<(), RegionError> {
        if self.schema_version != REGION_SCHEMA_VERSION {
            return Err(RegionError::UnknownSchemaVersion(u64::from(
                self.schema_version,
            )));
        }
        if self.image_width == 0
            || self.image_width > MAX_REGION_DIMENSION
            || self.image_height == 0
            || self.image_height > MAX_REGION_DIMENSION
        {
            return Err(RegionError::InvalidSet(format!(
                "image dims {}x{} are outside 1..={} per side",
                self.image_width, self.image_height, MAX_REGION_DIMENSION
            )));
        }
        let pixels = u64::from(self.image_width) * u64::from(self.image_height);
        if pixels > MAX_REGION_PIXELS {
            return Err(RegionError::InvalidSet(format!(
                "image {}x{} ({pixels} px) exceeds the {MAX_REGION_PIXELS} px cap",
                self.image_width, self.image_height
            )));
        }
        for region in &self.regions {
            region.validate(self.image_width, self.image_height)?;
        }
        Ok(())
    }

    /// Serialize to the exact JSON the schema pins (field order:
    /// `schema_version`, `image_width`, `image_height`, `regions`).
    pub fn to_json(&self) -> String {
        // Infallible in practice: every field is a serde type with no
        // custom serializer, so `to_string` cannot fail on a value
        // this struct can hold (the expect documents the invariant
        // rather than threading a Result through every caller).
        serde_json::to_string(self).expect("RegionSet is serializable by construction")
    }

    /// Serialize to a [`serde_json::Value`] (for embedding in job
    /// events / metadata from P2-018 onward).
    pub fn to_value(&self) -> serde_json::Value {
        // Same invariant as `to_json` (see there).
        serde_json::to_value(self).expect("RegionSet is serializable by construction")
    }

    /// Parse JSON, rejecting an unknown or missing `schema_version`
    /// BEFORE deserializing the body — a v2 document can never
    /// silently parse as v1. The parsed set is then fully validated
    /// (CI-FAIL-040): without this, an out-of-range confidence
    /// parsed Ok as f32 +inf, `to_json` emitted it as JSON `null`,
    /// and the re-parse failed — a broken set that could never
    /// round-trip. A parsed set is always a valid set.
    pub fn from_json(json: &str) -> Result<Self, RegionError> {
        let value: serde_json::Value = serde_json::from_str(json)?;
        let version = value
            .get("schema_version")
            .and_then(serde_json::Value::as_u64)
            .ok_or_else(|| RegionError::InvalidSet("schema_version is required".to_string()))?;
        if version != u64::from(REGION_SCHEMA_VERSION) {
            return Err(RegionError::UnknownSchemaVersion(version));
        }
        let set: Self = serde_json::from_value(value)?;
        set.validate()?;
        Ok(set)
    }
}

/// Why a region set failed to parse or validate. No panics: every
/// rejection is a value.
#[derive(Debug, thiserror::Error)]
pub enum RegionError {
    /// The document's `schema_version` is not the version this
    /// build reads — the reader must be migrated, not the document
    /// reinterpreted.
    #[error("unknown region schema version {0} (this build reads {REGION_SCHEMA_VERSION})")]
    UnknownSchemaVersion(u64),
    /// The set itself is malformed (bad dims, missing version).
    #[error("invalid region set: {0}")]
    InvalidSet(String),
    /// One region is malformed (confidence, source_model).
    #[error("invalid region: {0}")]
    InvalidRegion(String),
    /// One shape is malformed (empty box, short polygon, bad runs).
    #[error("invalid region shape: {0}")]
    InvalidShape(String),
    /// The JSON failed to parse (syntax, wrong types, unknown
    /// fields — `deny_unknown_fields` makes the last one an error).
    #[error("region JSON failed to parse: {0}")]
    Serde(#[from] serde_json::Error),
}

#[cfg(test)]
mod tests {
    use super::*;

    fn box_region() -> Region {
        Region {
            shape: RegionShape::Box {
                x: 10,
                y: 20,
                width: 30,
                height: 40,
            },
            kind: RegionKind::Template,
            confidence: 0.97,
            source_model: Some("template-pack v3".to_string()),
        }
    }

    fn polygon_region() -> Region {
        Region {
            shape: RegionShape::Polygon {
                points: vec![
                    Point { x: 0, y: 0 },
                    Point { x: 4, y: 0 },
                    Point { x: 0, y: 3 },
                ],
            },
            kind: RegionKind::Text,
            confidence: 0.82,
            source_model: Some("dbnet v1".to_string()),
        }
    }

    fn rle_region() -> Region {
        // 4x2 mask: runs [2, 2, 2, 2] decode row-major to row 0 =
        // 00##, row 1 = 00## (the runs continue across the row
        // boundary — the old comment said row 1 was ##00, which
        // would be runs [2, 4, 2]; corrected by P2-012).
        Region {
            shape: RegionShape::RleMask {
                width: 4,
                height: 2,
                runs: vec![2, 2, 2, 2],
            },
            kind: RegionKind::Hint,
            confidence: 1.0,
            source_model: None,
        }
    }

    fn set() -> RegionSet {
        RegionSet::new(100, 80, vec![box_region(), polygon_region(), rle_region()])
    }

    #[test]
    fn box_region_roundtrips_exact_json() {
        let json = set().to_json();
        assert_eq!(
            json,
            r#"{"schema_version":1,"image_width":100,"image_height":80,"regions":[{"shape":{"type":"box","x":10,"y":20,"width":30,"height":40},"kind":"template","confidence":0.97,"source_model":"template-pack v3"},{"shape":{"type":"polygon","points":[{"x":0,"y":0},{"x":4,"y":0},{"x":0,"y":3}]},"kind":"text","confidence":0.82,"source_model":"dbnet v1"},{"shape":{"type":"rle_mask","width":4,"height":2,"runs":[2,2,2,2]},"kind":"hint","confidence":1.0}]}"#
        );
        let back = RegionSet::from_json(&json).expect("roundtrip parses");
        assert_eq!(back, set());
        back.validate().expect("roundtripped set validates");
    }

    #[test]
    fn polygon_region_roundtrips() {
        let one = RegionSet::new(100, 80, vec![polygon_region()]);
        let back = RegionSet::from_json(&one.to_json()).expect("roundtrip parses");
        assert_eq!(back, one);
    }

    #[test]
    fn rle_mask_region_roundtrips() {
        let one = RegionSet::new(100, 80, vec![rle_region()]);
        let back = RegionSet::from_json(&one.to_json()).expect("roundtrip parses");
        assert_eq!(back, one);
    }

    #[test]
    fn all_three_kinds_roundtrip() {
        for kind in [RegionKind::Template, RegionKind::Text, RegionKind::Hint] {
            let region = Region {
                shape: RegionShape::Box {
                    x: 0,
                    y: 0,
                    width: 1,
                    height: 1,
                },
                kind,
                confidence: 0.5,
                source_model: None,
            };
            let one = RegionSet::new(10, 10, vec![region]);
            let back = RegionSet::from_json(&one.to_json()).expect("roundtrip parses");
            assert_eq!(back.regions[0].kind, kind);
        }
    }

    #[test]
    fn source_model_absent_is_omitted_not_null() {
        let json = RegionSet::new(10, 10, vec![rle_region()]).to_json();
        assert!(
            !json.contains("source_model"),
            "None must omit the key: {json}"
        );
        let back = RegionSet::from_json(&json).expect("roundtrip parses");
        assert_eq!(back.regions[0].source_model, None);
    }

    #[test]
    fn schema_version_is_one_in_json() {
        assert_eq!(set().to_value()["schema_version"], 1);
        assert_eq!(REGION_SCHEMA_VERSION, 1);
    }

    #[test]
    fn missing_schema_version_rejected() {
        let json = r#"{"image_width":100,"image_height":80,"regions":[]}"#;
        assert!(matches!(
            RegionSet::from_json(json),
            Err(RegionError::InvalidSet(_))
        ));
    }

    #[test]
    fn unknown_schema_version_rejected() {
        let json = r#"{"schema_version":2,"image_width":100,"image_height":80,"regions":[]}"#;
        assert!(matches!(
            RegionSet::from_json(json),
            Err(RegionError::UnknownSchemaVersion(2))
        ));
        // A constructed v2 set fails validate too (not just from_json).
        let mut v2 = set();
        v2.schema_version = 2;
        assert!(matches!(
            v2.validate(),
            Err(RegionError::UnknownSchemaVersion(2))
        ));
    }

    #[test]
    fn from_json_rejects_out_of_range_confidence() {
        // CI-FAIL-040: from_json used to accept any confidence that
        // deserialized — a 77-digit integer parsed Ok as f32 +inf,
        // to_json then emitted null for it, and the re-parse panicked
        // the region_serde fuzzer's round-trip expect. The parse path
        // must fail closed with the same bounds Region::validate
        // enforces (0.0..=1.0, finite).
        for confidence in [
            "1.5",
            "-0.1",
            "1033333333333333333333333333333333333333333333333333333333333333333333333333333",
        ] {
            let json = format!(
                r#"{{"schema_version":1,"image_width":100,"image_height":80,"regions":[{{"shape":{{"type":"box","x":0,"y":0,"width":1,"height":1}},"kind":"text","confidence":{confidence}}}]}}"#
            );
            assert!(
                matches!(
                    RegionSet::from_json(&json),
                    Err(RegionError::InvalidRegion(_))
                ),
                "confidence {confidence} must be rejected, got Ok"
            );
        }
        // The seed-corpus overflow form must be rejected too (whether
        // serde overflows it to +inf or errors on the literal, the
        // answer is Err, never a broken set).
        let json = r#"{"schema_version":1,"image_width":100,"image_height":80,"regions":[{"shape":{"type":"box","x":0,"y":0,"width":1,"height":1},"kind":"text","confidence":1e400}]}"#;
        assert!(
            RegionSet::from_json(json).is_err(),
            "confidence 1e400 must be rejected"
        );
    }

    #[test]
    fn unknown_shape_type_rejected() {
        let json = r#"{"schema_version":1,"image_width":100,"image_height":80,"regions":[{"shape":{"type":"circle","cx":5,"cy":5,"r":3},"kind":"text","confidence":0.5}]}"#;
        assert!(matches!(
            RegionSet::from_json(json),
            Err(RegionError::Serde(_))
        ));
    }

    #[test]
    fn unknown_kind_rejected() {
        let json = r#"{"schema_version":1,"image_width":100,"image_height":80,"regions":[{"shape":{"type":"box","x":0,"y":0,"width":1,"height":1},"kind":"logo","confidence":0.5}]}"#;
        assert!(matches!(
            RegionSet::from_json(json),
            Err(RegionError::Serde(_))
        ));
    }

    #[test]
    fn unknown_field_rejected() {
        // deny_unknown_fields: a typo'd / future field must fail,
        // never silently drop.
        let json = r#"{"schema_version":1,"image_width":100,"image_height":80,"regions":[],"future_field":true}"#;
        assert!(matches!(
            RegionSet::from_json(json),
            Err(RegionError::Serde(_))
        ));
        let json = r#"{"schema_version":1,"image_width":100,"image_height":80,"regions":[{"shape":{"type":"box","x":0,"y":0,"width":1,"height":1},"kind":"text","confidence":0.5,"score":0.5}]}"#;
        assert!(matches!(
            RegionSet::from_json(json),
            Err(RegionError::Serde(_))
        ));
    }

    #[test]
    fn box_zero_side_rejected() {
        for (w, h) in [(0, 5), (5, 0)] {
            let region = Region {
                shape: RegionShape::Box {
                    x: 0,
                    y: 0,
                    width: w,
                    height: h,
                },
                kind: RegionKind::Text,
                confidence: 0.5,
                source_model: None,
            };
            assert!(matches!(
                region.validate(100, 80),
                Err(RegionError::InvalidShape(_))
            ));
        }
    }

    #[test]
    fn box_out_of_bounds_and_overflow_rejected() {
        // Past the right edge.
        let region = Region {
            shape: RegionShape::Box {
                x: 90,
                y: 0,
                width: 20,
                height: 10,
            },
            kind: RegionKind::Text,
            confidence: 0.5,
            source_model: None,
        };
        assert!(matches!(
            region.validate(100, 80),
            Err(RegionError::InvalidShape(_))
        ));
        // u32 overflow of x + width must not wrap into validity.
        let region = Region {
            shape: RegionShape::Box {
                x: u32::MAX,
                y: 0,
                width: 1,
                height: 1,
            },
            kind: RegionKind::Text,
            confidence: 0.5,
            source_model: None,
        };
        assert!(matches!(
            region.validate(100, 80),
            Err(RegionError::InvalidShape(_))
        ));
        // Exactly at the edge is valid.
        let region = Region {
            shape: RegionShape::Box {
                x: 90,
                y: 70,
                width: 10,
                height: 10,
            },
            kind: RegionKind::Text,
            confidence: 0.5,
            source_model: None,
        };
        region
            .validate(100, 80)
            .expect("edge-touching box is valid");
    }

    #[test]
    fn polygon_needs_three_points_inside() {
        let two = Region {
            shape: RegionShape::Polygon {
                points: vec![Point { x: 0, y: 0 }, Point { x: 1, y: 1 }],
            },
            kind: RegionKind::Text,
            confidence: 0.5,
            source_model: None,
        };
        assert!(matches!(
            two.validate(100, 80),
            Err(RegionError::InvalidShape(_))
        ));
        let outside = Region {
            shape: RegionShape::Polygon {
                points: vec![
                    Point { x: 0, y: 0 },
                    Point { x: 4, y: 0 },
                    Point { x: 100, y: 3 },
                ],
            },
            kind: RegionKind::Text,
            confidence: 0.5,
            source_model: None,
        };
        assert!(matches!(
            outside.validate(100, 80),
            Err(RegionError::InvalidShape(_))
        ));
    }

    #[test]
    fn rle_runs_must_sum_to_mask_area() {
        let short = Region {
            shape: RegionShape::RleMask {
                width: 4,
                height: 2,
                runs: vec![2, 2, 2],
            },
            kind: RegionKind::Hint,
            confidence: 1.0,
            source_model: None,
        };
        assert!(matches!(
            short.validate(100, 80),
            Err(RegionError::InvalidShape(_))
        ));
    }

    #[test]
    fn rle_zero_run_past_first_and_empty_runs_rejected() {
        // A zero run past index 0 is malformed.
        let zero = Region {
            shape: RegionShape::RleMask {
                width: 4,
                height: 2,
                runs: vec![2, 0, 6],
            },
            kind: RegionKind::Hint,
            confidence: 1.0,
            source_model: None,
        };
        assert!(matches!(
            zero.validate(100, 80),
            Err(RegionError::InvalidShape(_))
        ));
        let empty = Region {
            shape: RegionShape::RleMask {
                width: 4,
                height: 2,
                runs: vec![],
            },
            kind: RegionKind::Hint,
            confidence: 1.0,
            source_model: None,
        };
        assert!(matches!(
            empty.validate(100, 80),
            Err(RegionError::InvalidShape(_))
        ));
    }

    #[test]
    fn rle_leading_zero_run_valid_for_foreground_first_mask() {
        // The ADR-0080 correction: runs[0] == 0 is the ONLY zero
        // run allowed — it says the mask starts with foreground.
        // [0, 8] is the all-foreground 4x2 mask.
        let all_fg = Region {
            shape: RegionShape::RleMask {
                width: 4,
                height: 2,
                runs: vec![0, 8],
            },
            kind: RegionKind::Hint,
            confidence: 1.0,
            source_model: None,
        };
        all_fg.validate(100, 80).expect("leading zero validates");
        assert_eq!(all_fg.area(), 8);
    }

    #[test]
    fn rle_mask_larger_than_image_rejected() {
        let big = Region {
            shape: RegionShape::RleMask {
                width: 200,
                height: 200,
                runs: vec![40_000],
            },
            kind: RegionKind::Hint,
            confidence: 1.0,
            source_model: None,
        };
        assert!(matches!(
            big.validate(100, 80),
            Err(RegionError::InvalidShape(_))
        ));
    }

    #[test]
    fn confidence_range_enforced() {
        for bad in [f32::NAN, f32::INFINITY, -0.1, 1.1] {
            let region = Region {
                shape: RegionShape::Box {
                    x: 0,
                    y: 0,
                    width: 1,
                    height: 1,
                },
                kind: RegionKind::Text,
                confidence: bad,
                source_model: None,
            };
            assert!(
                matches!(region.validate(10, 10), Err(RegionError::InvalidRegion(_))),
                "confidence {bad} must be rejected"
            );
        }
        for good in [0.0, 0.5, 1.0] {
            let region = Region {
                shape: RegionShape::Box {
                    x: 0,
                    y: 0,
                    width: 1,
                    height: 1,
                },
                kind: RegionKind::Text,
                confidence: good,
                source_model: None,
            };
            region
                .validate(10, 10)
                .expect("boundary confidence is valid");
        }
    }

    #[test]
    fn empty_source_model_rejected() {
        let region = Region {
            shape: RegionShape::Box {
                x: 0,
                y: 0,
                width: 1,
                height: 1,
            },
            kind: RegionKind::Template,
            confidence: 0.9,
            source_model: Some(String::new()),
        };
        assert!(matches!(
            region.validate(10, 10),
            Err(RegionError::InvalidRegion(_))
        ));
    }

    #[test]
    fn empty_regions_valid() {
        // detect_only with no detections is a real outcome (FR-D-04).
        let empty = RegionSet::new(100, 80, vec![]);
        empty.validate().expect("empty set validates");
        let back = RegionSet::from_json(&empty.to_json()).expect("roundtrip parses");
        assert_eq!(back, empty);
    }

    #[test]
    fn image_dims_capped_at_8000_and_64mp() {
        // Zero dims rejected.
        assert!(matches!(
            RegionSet::new(0, 80, vec![]).validate(),
            Err(RegionError::InvalidSet(_))
        ));
        // One side over the cap rejected.
        assert!(matches!(
            RegionSet::new(8001, 80, vec![]).validate(),
            Err(RegionError::InvalidSet(_))
        ));
        // Exactly 8000x8000 (64,000,000 px) admitted.
        RegionSet::new(8000, 8000, vec![])
            .validate()
            .expect("8000x8000 is admitted");
        assert_eq!(8000u64 * 8000, MAX_REGION_PIXELS);
    }

    #[test]
    fn area_is_shape_area() {
        assert_eq!(box_region().area(), 30 * 40);
        // Right triangle (0,0)-(4,0)-(0,3): shoelace = 12/2 = 6.
        assert_eq!(polygon_region().area(), 6);
        // RLE [2,2,2,2]: foreground runs are indices 1 and 3.
        assert_eq!(rle_region().area(), 4);
    }

    #[test]
    fn bbox_is_shape_box() {
        assert_eq!(
            box_region().bbox(),
            Some(BoundingBox {
                x: 10,
                y: 20,
                width: 30,
                height: 40
            })
        );
        // Polygon vertices (0,0),(4,0),(0,3) span 5x4 pixels.
        assert_eq!(
            polygon_region().bbox(),
            Some(BoundingBox {
                x: 0,
                y: 0,
                width: 5,
                height: 4
            })
        );
        // RLE bbox is the full mask rect.
        assert_eq!(
            rle_region().bbox(),
            Some(BoundingBox {
                x: 0,
                y: 0,
                width: 4,
                height: 2
            })
        );
        // An empty polygon has no box (and never panics).
        let empty = RegionShape::Polygon { points: vec![] };
        assert_eq!(empty.bbox(), None);
        assert_eq!(empty.area(), 0);
    }

    #[test]
    fn from_json_rejects_trailing_garbage() {
        let json = format!("{} garbage", set().to_json());
        assert!(matches!(
            RegionSet::from_json(&json),
            Err(RegionError::Serde(_))
        ));
    }

    #[test]
    fn to_value_shape() {
        let value = set().to_value();
        assert_eq!(value["image_width"], 100);
        assert_eq!(value["regions"][0]["shape"]["type"], "box");
        assert_eq!(value["regions"][1]["shape"]["type"], "polygon");
        assert_eq!(value["regions"][2]["shape"]["type"], "rle_mask");
        assert_eq!(value["regions"][2]["kind"], "hint");
    }
}
