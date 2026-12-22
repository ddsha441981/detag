//! detag-engine::hints — user hint regions (P2-090, FR-D-03, FR-J-01).
//!
//! The wire schema for `POST /v1/jobs` `hints[]` (documented in the
//! api-spec): each hint is one shape the user drew over the image.
//!
//! ```json
//! { "type": "box", "coords": [10, 20, 120, 40], "label": "logo" }
//! { "type": "polygon", "coords": [[10, 20], [130, 20], [130, 60], [10, 60]] }
//! ```
//!
//! - `box`: `coords` is exactly `[x, y, width, height]` in pixels;
//!   `width` / `height` are `>= 1` (mirrors [`RegionShape::Box`]).
//! - `polygon`: `coords` is `[[x, y], ...]`, at least 3 points
//!   (mirrors [`RegionShape::Polygon`]; no duplicated closing point).
//! - `label`: optional free text, at most 128 chars. It is a UI
//!   annotation only — it never affects the mask.
//! - At most [`MAX_HINTS`] hints per request; an empty list is valid
//!   (manual mode with no hints is an empty mask, not an error).
//!
//! [`validate_hints`] checks every hint against the image dimensions.
//! Any failure is a [`HintError`], which maps to
//! `AppError::InvalidHints` (PF-2008, 400) at the API boundary —
//! the specific reason stays in the engine error (logs / tests),
//! the served detail stays the variant's static safe detail.
//!
//! This ticket is schema + validation only. The hint → mask
//! conversion is P2-091; no production caller exists yet (job
//! creation is still the 501 stub), so nothing is wired into the
//! pipeline here.

use detag_core::error::AppError;
use serde::{Deserialize, Serialize};

use crate::region::RegionShape;

/// Maximum hints per request (spec: max 50).
pub const MAX_HINTS: usize = 50;

/// Maximum `label` length in chars (ADR decision, this ticket).
pub const MAX_LABEL_CHARS: usize = 128;

/// One user-drawn hint region, as sent on the wire.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum Hint {
    /// Axis-aligned rectangle: `coords` is `[x, y, width, height]`.
    Box {
        /// `[x, y, width, height]` in pixels.
        coords: [u32; 4],
        /// Optional UI annotation; never affects the mask.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        label: Option<String>,
    },
    /// Closed polygon: `coords` is `[[x, y], ...]`, at least 3 points.
    Polygon {
        /// Vertices in order (clockwise or counter-clockwise).
        coords: Vec<[u32; 2]>,
        /// Optional UI annotation; never affects the mask.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        label: Option<String>,
    },
}

impl Hint {
    /// The hint's label, if any.
    pub fn label(&self) -> Option<&str> {
        match self {
            Hint::Box { label, .. } | Hint::Polygon { label, .. } => label.as_deref(),
        }
    }

    /// The [`RegionShape`] this hint describes (bounds already
    /// validated by [`validate_hints`]; this does not re-check).
    pub fn to_region_shape(&self) -> RegionShape {
        match self {
            Hint::Box { coords, .. } => RegionShape::Box {
                x: coords[0],
                y: coords[1],
                width: coords[2],
                height: coords[3],
            },
            Hint::Polygon { coords, .. } => RegionShape::Polygon {
                points: coords
                    .iter()
                    .map(|&[x, y]| crate::region::Point { x, y })
                    .collect(),
            },
        }
    }
}

/// Why a hints list failed validation.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum HintError {
    /// More than [`MAX_HINTS`] hints in one request.
    #[error("too many hints: got {got}, max is {MAX_HINTS}")]
    TooManyHints {
        /// How many hints were sent.
        got: usize,
    },
    /// A box has a zero width or height.
    #[error("hint {index}: box has zero width or height")]
    BoxEmpty {
        /// Index of the offending hint.
        index: usize,
    },
    /// A box extends past the image edge.
    #[error(
        "hint {index}: box [{x},{y} {width}x{height}] exceeds image {image_width}x{image_height}"
    )]
    BoxOutOfBounds {
        /// Index of the offending hint.
        index: usize,
        /// Box left edge.
        x: u32,
        /// Box top edge.
        y: u32,
        /// Box width.
        width: u32,
        /// Box height.
        height: u32,
        /// Image width.
        image_width: u32,
        /// Image height.
        image_height: u32,
    },
    /// A polygon has fewer than 3 points.
    #[error("hint {index}: polygon needs at least 3 points, got {got}")]
    PolygonTooFewPoints {
        /// Index of the offending hint.
        index: usize,
        /// How many points were given.
        got: usize,
    },
    /// A polygon point lies outside the image.
    #[error("hint {index}: polygon point {point_index} [{x},{y}] is outside image {image_width}x{image_height}")]
    PointOutOfBounds {
        /// Index of the offending hint.
        index: usize,
        /// Index of the offending point.
        point_index: usize,
        /// Point x.
        x: u32,
        /// Point y.
        y: u32,
        /// Image width.
        image_width: u32,
        /// Image height.
        image_height: u32,
    },
    /// A label is longer than [`MAX_LABEL_CHARS`] chars.
    #[error("hint {index}: label is {got} chars, max is {MAX_LABEL_CHARS}")]
    LabelTooLong {
        /// Index of the offending hint.
        index: usize,
        /// Label length in chars.
        got: usize,
    },
}

impl From<HintError> for AppError {
    fn from(_: HintError) -> Self {
        AppError::InvalidHints
    }
}

/// Validate a hints list against the image dimensions.
///
/// Checks, in order: the 50-hint cap, then per hint (in list order)
/// the label length, the shape bounds, and — for polygons — the
/// point count and every point. The first failure wins; an empty
/// list is valid.
pub fn validate_hints(
    hints: &[Hint],
    image_width: u32,
    image_height: u32,
) -> Result<(), HintError> {
    if hints.len() > MAX_HINTS {
        return Err(HintError::TooManyHints { got: hints.len() });
    }
    for (index, hint) in hints.iter().enumerate() {
        if let Some(label) = hint.label() {
            let len = label.chars().count();
            if len > MAX_LABEL_CHARS {
                return Err(HintError::LabelTooLong { index, got: len });
            }
        }
        match hint {
            Hint::Box { coords, .. } => {
                let [x, y, width, height] = *coords;
                if width == 0 || height == 0 {
                    return Err(HintError::BoxEmpty { index });
                }
                if x.checked_add(width).is_none_or(|end| end > image_width)
                    || y.checked_add(height).is_none_or(|end| end > image_height)
                {
                    return Err(HintError::BoxOutOfBounds {
                        index,
                        x,
                        y,
                        width,
                        height,
                        image_width,
                        image_height,
                    });
                }
            }
            Hint::Polygon { coords, .. } => {
                if coords.len() < 3 {
                    return Err(HintError::PolygonTooFewPoints {
                        index,
                        got: coords.len(),
                    });
                }
                for (point_index, &[x, y]) in coords.iter().enumerate() {
                    if x >= image_width || y >= image_height {
                        return Err(HintError::PointOutOfBounds {
                            index,
                            point_index,
                            x,
                            y,
                            image_width,
                            image_height,
                        });
                    }
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn box_hint(x: u32, y: u32, w: u32, h: u32) -> Hint {
        Hint::Box {
            coords: [x, y, w, h],
            label: None,
        }
    }

    fn poly_hint(points: &[[u32; 2]]) -> Hint {
        Hint::Polygon {
            coords: points.to_vec(),
            label: None,
        }
    }

    #[test]
    fn valid_box_and_polygon_pass() {
        let hints = vec![
            box_hint(10, 20, 120, 40),
            poly_hint(&[[10, 20], [130, 20], [130, 60], [10, 60]]),
        ];
        assert!(validate_hints(&hints, 640, 480).is_ok());
    }

    #[test]
    fn box_exactly_at_edge_passes() {
        // x + width == image_width is in bounds (right edge inclusive
        // of the last covered pixel, exclusive of the image edge).
        assert!(validate_hints(&[box_hint(520, 0, 120, 480)], 640, 480).is_ok());
    }

    #[test]
    fn empty_list_passes() {
        assert!(validate_hints(&[], 640, 480).is_ok());
    }

    #[test]
    fn box_out_of_bounds_fails() {
        let err = validate_hints(&[box_hint(600, 0, 120, 40)], 640, 480).unwrap_err();
        assert_eq!(
            err,
            HintError::BoxOutOfBounds {
                index: 0,
                x: 600,
                y: 0,
                width: 120,
                height: 40,
                image_width: 640,
                image_height: 480,
            }
        );
    }

    #[test]
    fn box_zero_size_fails() {
        assert_eq!(
            validate_hints(&[box_hint(0, 0, 0, 40)], 640, 480).unwrap_err(),
            HintError::BoxEmpty { index: 0 }
        );
        assert_eq!(
            validate_hints(&[box_hint(0, 0, 40, 0)], 640, 480).unwrap_err(),
            HintError::BoxEmpty { index: 0 }
        );
    }

    #[test]
    fn polygon_too_few_points_fails() {
        assert_eq!(
            validate_hints(&[poly_hint(&[[10, 20], [30, 40]])], 640, 480).unwrap_err(),
            HintError::PolygonTooFewPoints { index: 0, got: 2 }
        );
    }

    #[test]
    fn polygon_point_outside_fails() {
        let err =
            validate_hints(&[poly_hint(&[[10, 20], [640, 20], [130, 60]])], 640, 480).unwrap_err();
        assert_eq!(
            err,
            HintError::PointOutOfBounds {
                index: 0,
                point_index: 1,
                x: 640,
                y: 20,
                image_width: 640,
                image_height: 480,
            }
        );
    }

    #[test]
    fn fifty_hints_pass_fifty_one_fails() {
        let fifty: Vec<Hint> = (0..50).map(|i| box_hint(i, 0, 1, 1)).collect();
        assert!(validate_hints(&fifty, 640, 480).is_ok());
        let mut fifty_one = fifty.clone();
        fifty_one.push(box_hint(0, 0, 1, 1));
        assert_eq!(
            validate_hints(&fifty_one, 640, 480).unwrap_err(),
            HintError::TooManyHints { got: 51 }
        );
    }

    #[test]
    fn label_too_long_fails() {
        let hint = Hint::Box {
            coords: [0, 0, 10, 10],
            label: Some("x".repeat(MAX_LABEL_CHARS + 1)),
        };
        assert_eq!(
            validate_hints(&[hint], 640, 480).unwrap_err(),
            HintError::LabelTooLong {
                index: 0,
                got: MAX_LABEL_CHARS + 1
            }
        );
    }

    #[test]
    fn wire_json_round_trips() {
        let hints = vec![
            Hint::Box {
                coords: [10, 20, 120, 40],
                label: Some("logo".to_string()),
            },
            poly_hint(&[[10, 20], [130, 20], [130, 60], [10, 60]]),
        ];
        let json = serde_json::to_value(&hints).unwrap();
        assert_eq!(
            json,
            serde_json::json!([
                {"type": "box", "coords": [10, 20, 120, 40], "label": "logo"},
                {"type": "polygon", "coords": [[10, 20], [130, 20], [130, 60], [10, 60]]},
            ])
        );
        let back: Vec<Hint> = serde_json::from_value(json).unwrap();
        assert_eq!(back, hints);
        assert!(validate_hints(&back, 640, 480).is_ok());
    }

    #[test]
    fn unknown_type_rejected_by_serde() {
        let err = serde_json::from_value::<Vec<Hint>>(
            serde_json::json!([{"type": "circle", "coords": [10, 20, 5]}]),
        )
        .unwrap_err();
        assert!(err.to_string().contains("unknown variant"));
    }

    #[test]
    fn hint_error_maps_to_pf_2008() {
        let err = HintError::TooManyHints { got: 51 };
        let app: AppError = err.into();
        assert_eq!(app.code(), "PF-2008");
        assert_eq!(app.status(), 400);
    }

    #[test]
    fn to_region_shape_matches_region() {
        let shape = box_hint(10, 20, 120, 40).to_region_shape();
        assert_eq!(
            shape,
            RegionShape::Box {
                x: 10,
                y: 20,
                width: 120,
                height: 40
            }
        );
        let shape = poly_hint(&[[1, 2], [3, 4], [5, 6]]).to_region_shape();
        assert_eq!(
            shape,
            RegionShape::Polygon {
                points: vec![
                    crate::region::Point { x: 1, y: 2 },
                    crate::region::Point { x: 3, y: 4 },
                    crate::region::Point { x: 5, y: 6 },
                ]
            }
        );
    }
}
