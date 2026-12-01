//! `pf-visualize` — dev-only CLI overlay of masks on images (P2-020).
//!
//! Usage: `pf-visualize <image> <regions.json> <output.png>`
//!
//! Reads the image (png/jpeg/webp — the P2-002 decoder matrix),
//! parses the [`RegionSet`] JSON, paints every region onto the
//! image via [`overlay`], and writes the result as PNG. Dev-only
//! triage tool for golden debugging; it is NOT the pf-engine CLI
//! (P2-084) and claims nothing about the Phase 2 exit gate.
//!
//! Exit codes: 0 on success, 2 on wrong arguments, 1 on any
//! read/parse/overlay/write failure (message on stderr).

use std::env;
use std::fs;
use std::process::ExitCode;

use detag_engine::region::RegionSet;
use detag_engine::visualizer::overlay;
use image::ImageFormat;

const USAGE: &str = "usage: pf-visualize <image> <regions.json> <output.png>";

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    if args.len() != 3 {
        eprintln!("{USAGE}");
        return ExitCode::from(2);
    }
    match run(&args[0], &args[1], &args[2]) {
        Ok(summary) => {
            println!("{summary}");
            ExitCode::SUCCESS
        }
        Err(message) => {
            eprintln!("pf-visualize: error: {message}");
            ExitCode::from(1)
        }
    }
}

fn run(image_path: &str, regions_path: &str, output_path: &str) -> Result<String, String> {
    let image_bytes = fs::read(image_path).map_err(|e| format!("read {image_path}: {e}"))?;
    let image = image::load_from_memory(&image_bytes)
        .map_err(|e| format!("decode {image_path}: {e}"))?
        .to_rgba8();
    let regions_json =
        fs::read_to_string(regions_path).map_err(|e| format!("read {regions_path}: {e}"))?;
    let regions =
        RegionSet::from_json(&regions_json).map_err(|e| format!("parse {regions_path}: {e}"))?;
    let region_count = regions.regions.len();
    let overlaid = overlay(&image, &regions).map_err(|e| e.to_string())?;
    let (width, height) = overlaid.dimensions();
    overlaid
        .save_with_format(output_path, ImageFormat::Png)
        .map_err(|e| format!("write {output_path}: {e}"))?;
    Ok(format!(
        "wrote {output_path} ({width}x{height}, {region_count} regions)"
    ))
}
