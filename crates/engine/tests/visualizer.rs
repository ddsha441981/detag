//! Integration proof for P2-020 (FR-D-04): the visualizer renders
//! a real RegionSet over a real decoded image — specific pixels,
//! not just "a file exists" — and the `pf-visualize` binary wires
//! the same path end to end (args → JSON → overlay → PNG out).

use std::fs;
use std::path::PathBuf;
use std::process::Command;

use detag_engine::region::{Point, Region, RegionKind, RegionSet, RegionShape};
use detag_engine::rle::encode_rle_shape;
use detag_engine::visualizer::overlay;
use image::{Rgba, RgbaImage};

/// Scratch dir for one test (removed afterwards). The name must
/// be unique per test: tests in one binary share a process id and
/// run in parallel, so a pid-only dir would race (one test deleting
/// the dir while another still writes into it).
fn scratch_dir(name: &str) -> PathBuf {
    std::env::temp_dir().join(format!("pf-visualize-test-{}-{name}", std::process::id()))
}

/// A 24x16 white image + a RegionSet with one of each shape:
/// a template box, a text polygon, a hint RLE mask.
fn fixture() -> (RgbaImage, RegionSet) {
    let image = RgbaImage::from_pixel(24, 16, Rgba([255, 255, 255, 255]));
    let mask = {
        let mut pixels = vec![false; 24 * 16];
        // Foreground block: rows 12..14, cols 18..22.
        for y in 12..14 {
            for x in 18..22 {
                pixels[y * 24 + x] = true;
            }
        }
        pixels
    };
    let regions = vec![
        Region {
            shape: RegionShape::Box {
                x: 2,
                y: 2,
                width: 8,
                height: 6,
            },
            kind: RegionKind::Template,
            confidence: 0.95,
            source_model: Some("template-pack v1".to_string()),
        },
        Region {
            shape: RegionShape::Polygon {
                points: vec![
                    Point { x: 14, y: 2 },
                    Point { x: 20, y: 2 },
                    Point { x: 14, y: 8 },
                ],
            },
            kind: RegionKind::Text,
            confidence: 0.8,
            source_model: None,
        },
        Region {
            shape: encode_rle_shape(&mask, 24, 16).expect("fixture mask encodes"),
            kind: RegionKind::Hint,
            confidence: 0.7,
            source_model: None,
        },
    ];
    (image, RegionSet::new(24, 16, regions))
}

#[test]
fn overlay_renders_all_three_shapes_with_exact_pixels() {
    let (image, set) = fixture();
    // Round-trip through the JSON the binary reads: the schema the
    // detectors speak, not the in-memory struct.
    let set = RegionSet::from_json(&set.to_json()).expect("fixture set parses");
    let out = overlay(&image, &set).expect("fixture set overlays");
    assert_eq!(out.dimensions(), (24, 16));

    // Template box: red border, white interior.
    let red = Rgba([255, 0, 0, 255]);
    let white = Rgba([255, 255, 255, 255]);
    assert_eq!(out.get_pixel(2, 2), &red);
    assert_eq!(out.get_pixel(9, 7), &red);
    assert_eq!(out.get_pixel(5, 4), &white);

    // Text polygon: green vertices + top edge, white interior.
    let green = Rgba([0, 255, 0, 255]);
    assert_eq!(out.get_pixel(14, 2), &green);
    assert_eq!(out.get_pixel(20, 2), &green);
    assert_eq!(out.get_pixel(17, 2), &green);
    assert_eq!(out.get_pixel(15, 4), &white);

    // Hint RLE mask: white (255,255,255) blended 50/50 with blue
    // (0,0,255) is (127,127,255); background stays white.
    let tinted = Rgba([127, 127, 255, 255]);
    assert_eq!(out.get_pixel(18, 12), &tinted);
    assert_eq!(out.get_pixel(21, 13), &tinted);
    assert_eq!(out.get_pixel(17, 12), &white);
    assert_eq!(out.get_pixel(0, 0), &white);
}

#[test]
fn overlay_output_encodes_as_png_and_decodes_back() {
    let dir = scratch_dir("png-roundtrip");
    fs::create_dir_all(&dir).expect("scratch dir");
    let (image, set) = fixture();
    let out = overlay(&image, &set).expect("fixture set overlays");
    let path = dir.join("overlay.png");
    out.save(&path).expect("overlay saves as PNG");
    let bytes = fs::read(&path).expect("overlay reads back");
    assert_eq!(&bytes[1..4], b"PNG", "output is a real PNG, not a stub");
    let decoded = image::load_from_memory(&bytes)
        .expect("output PNG decodes")
        .to_rgba8();
    assert_eq!(decoded.dimensions(), (24, 16));
    assert_eq!(decoded.get_pixel(2, 2), &Rgba([255, 0, 0, 255]));
    fs::remove_dir_all(&dir).expect("scratch dir removed");
}

#[test]
fn pf_visualize_binary_renders_end_to_end() {
    let dir = scratch_dir("binary-e2e");
    fs::create_dir_all(&dir).expect("scratch dir");
    let (image, set) = fixture();
    let image_path = dir.join("input.png");
    let json_path = dir.join("regions.json");
    let out_path = dir.join("out.png");
    image.save(&image_path).expect("fixture image saves");
    fs::write(&json_path, set.to_json()).expect("fixture JSON writes");

    let status = Command::new(env!("CARGO_BIN_EXE_pf-visualize"))
        .arg(&image_path)
        .arg(&json_path)
        .arg(&out_path)
        .status()
        .expect("pf-visualize runs");
    assert!(status.success(), "pf-visualize exits 0");

    let decoded = image::load_from_memory(&fs::read(&out_path).expect("output reads"))
        .expect("output PNG decodes")
        .to_rgba8();
    assert_eq!(decoded.dimensions(), (24, 16));
    assert_eq!(decoded.get_pixel(2, 2), &Rgba([255, 0, 0, 255]));
    assert_eq!(decoded.get_pixel(18, 12), &Rgba([127, 127, 255, 255]));
    fs::remove_dir_all(&dir).expect("scratch dir removed");
}

#[test]
fn pf_visualize_binary_rejects_wrong_arguments() {
    let status = Command::new(env!("CARGO_BIN_EXE_pf-visualize"))
        .arg("only-one-arg")
        .status()
        .expect("pf-visualize runs");
    assert_eq!(status.code(), Some(2), "wrong arg count exits 2");
}
