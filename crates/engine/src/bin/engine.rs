//! `pf-engine` — dev-only engine CLI (P2-084, ADR-0146).
//!
//! Usage: `pf-engine <image> <out-dir> [--backend telea|lama]
//! [--models-dir <dir>] [--tile-size <px>] [--dilate <px>]
//! [--top-k <n>] [--dry-run] [--metadata-only] [--pack-dir <dir>]`
//!
//! Inspects one image through the [`DefaultEngine`] facade and
//! writes triage outputs into `<out-dir>` (created if missing):
//!
//! * default mode — `result.<ext>` (same format as the input),
//!   `mask.png`, `report.json`, `tiles.json`;
//! * `--dry-run` — `mask.png` + `detections.json` + `tiles.json`
//!   (no result, no report — the P2-082 artifacts);
//! * `--metadata-only` — `result.<ext>` + `metadata.json`
//!   (no mask, no report — there is no detection).
//!
//! `--tile-size` sets the tile edge of the triage tile plan in
//! `tiles.json` (the plan covering the removal mask's foreground
//! bbox, via [`plan_tiles`]); it does NOT re-tile the engine's
//! inpainting — `process` exposes no tile knob (ADR-0146 §2).
//! `--backend lama` needs a models dir (`--models-dir` or
//! `PF_ENGINE_MODELS_DIR`) holding the registry manifest; with
//! neither, it fails closed — never a silent Telea fallback.
//!
//! Exit codes: 0 on success, 2 on wrong arguments, 1 on any
//! load/engine/write failure (message on stderr). Dev-only
//! triage tool; it is NOT a job API and claims nothing about
//! the Phase 2 exit gate.

use std::env;
use std::fs;
use std::path::PathBuf;
use std::process::ExitCode;

use detag_core::config::Settings;
use detag_core::media::{sniff_media, HEAD_SNIFF_LEN, TAIL_SNIFF_LEN};
use detag_engine::detect::PositionPriors;
use detag_engine::inpaint::{build_inpainter, InpaintConfig};
use detag_engine::ort_runtime::OrtConfig;
use detag_engine::pipeline::{DefaultEngine, Engine, EngineParams, InpaintBackend};
use detag_engine::region::BoundingBox;
use detag_engine::template_pack::TemplatePack;
use detag_engine::tiles::{plan_tiles, TileConfig};

const USAGE: &str = "usage: pf-engine <image> <out-dir> [--backend telea|lama] [--models-dir <dir>] [--tile-size <px>] [--dilate <px>] [--top-k <n>] [--dry-run] [--metadata-only] [--pack-dir <dir>]";

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    if args.iter().any(|a| a == "--help") {
        println!("{USAGE}");
        return ExitCode::SUCCESS;
    }
    match parse(&args).and_then(run) {
        Ok(summary) => {
            println!("{summary}");
            ExitCode::SUCCESS
        }
        Err(Error::Usage) => {
            eprintln!("{USAGE}");
            ExitCode::from(2)
        }
        Err(Error::Failure(message)) => {
            eprintln!("pf-engine: error: {message}");
            ExitCode::from(1)
        }
    }
}

enum Error {
    /// A usage error (exit 2) — the invocation itself is wrong.
    Usage,
    /// Any other failure (exit 1) — the message goes to stderr.
    Failure(String),
}

fn failure(message: impl Into<String>) -> Error {
    Error::Failure(message.into())
}

fn usage() -> Error {
    Error::Usage
}

#[derive(Debug, Default)]
struct Options {
    image: PathBuf,
    out_dir: PathBuf,
    backend: InpaintBackend,
    models_dir: Option<PathBuf>,
    tile_size: Option<u32>,
    dilate: Option<u8>,
    top_k: Option<usize>,
    dry_run: bool,
    metadata_only: bool,
    pack_dir: Option<PathBuf>,
}

fn parse(args: &[String]) -> Result<Options, Error> {
    let mut opts = Options::default();
    let mut positional: Vec<&String> = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        match arg.as_str() {
            "--dry-run" => opts.dry_run = true,
            "--metadata-only" => opts.metadata_only = true,
            "--backend" | "--models-dir" | "--tile-size" | "--dilate" | "--top-k"
            | "--pack-dir" => {
                let value = args.get(i + 1).ok_or_else(usage)?;
                match arg.as_str() {
                    "--backend" => {
                        opts.backend = match value.as_str() {
                            "telea" => InpaintBackend::Telea,
                            "lama" => InpaintBackend::Lama,
                            other => {
                                return Err(failure(format!(
                                    "unknown backend {other:?} (telea|lama)"
                                )));
                            }
                        };
                    }
                    "--models-dir" => opts.models_dir = Some(PathBuf::from(value)),
                    "--tile-size" => {
                        opts.tile_size = Some(parse_u32(value, "--tile-size")?);
                    }
                    "--dilate" => {
                        opts.dilate = Some(parse_u8(value, "--dilate")?);
                    }
                    "--top-k" => {
                        opts.top_k = Some(parse_usize(value, "--top-k")?);
                    }
                    "--pack-dir" => opts.pack_dir = Some(PathBuf::from(value)),
                    _ => unreachable!(),
                }
                i += 1;
            }
            _ => {
                if arg.starts_with('-') {
                    return Err(usage());
                }
                positional.push(arg);
            }
        }
        i += 1;
    }
    if positional.len() != 2 {
        return Err(usage());
    }
    if opts.dry_run && opts.metadata_only {
        return Err(failure(
            "--dry-run and --metadata-only are mutually exclusive",
        ));
    }
    opts.image = PathBuf::from(positional[0]);
    opts.out_dir = PathBuf::from(positional[1]);
    Ok(opts)
}

fn parse_u32(value: &str, flag: &str) -> Result<u32, Error> {
    value
        .parse()
        .map_err(|_| failure(format!("{flag} must be an integer, got {value:?}")))
}

fn parse_u8(value: &str, flag: &str) -> Result<u8, Error> {
    value
        .parse()
        .map_err(|_| failure(format!("{flag} must be an integer 0..=255, got {value:?}")))
}

fn parse_usize(value: &str, flag: &str) -> Result<usize, Error> {
    value
        .parse()
        .map_err(|_| failure(format!("{flag} must be an integer, got {value:?}")))
}

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
}

fn run(opts: Options) -> Result<String, Error> {
    let settings = Settings::load().map_err(|e| failure(format!("load settings: {e}")))?;
    let pack_dir = opts
        .pack_dir
        .clone()
        .unwrap_or_else(|| repo_root().join("templates").join("prod"));
    let pack = TemplatePack::load_pinned(&pack_dir, settings.template_pack_version)
        .map_err(|e| failure(format!("load prod pack: {e}")))?;
    let mut engine = DefaultEngine::new(pack, PositionPriors::default())
        .map_err(|e| failure(format!("build engine: {e}")))?;

    if opts.backend == InpaintBackend::Lama {
        let models_dir = opts
            .models_dir
            .clone()
            .or_else(|| env::var("PF_ENGINE_MODELS_DIR").ok().map(PathBuf::from));
        let models_dir = models_dir.ok_or_else(|| {
            failure(
                "--backend lama needs a models dir: pass --models-dir <dir> \
                 or set PF_ENGINE_MODELS_DIR",
            )
        })?;
        let ort_config = OrtConfig {
            threads: 0,
            arena: true,
            gpu: false,
            pool_size: 1,
        };
        let lama = build_inpainter(
            &models_dir,
            &ort_config,
            &InpaintConfig::from_settings(&settings),
        )
        .map_err(|e| {
            failure(format!(
                "build LaMa inpainter from {}: {e}",
                models_dir.display()
            ))
        })?;
        engine = engine.with_lama(lama);
    }

    let input = fs::read(&opts.image)
        .map_err(|e| failure(format!("read {}: {e}", opts.image.display())))?;
    let head_len = HEAD_SNIFF_LEN.min(input.len());
    let tail_start = input.len().saturating_sub(TAIL_SNIFF_LEN);
    let kind = sniff_media(&input[..head_len], &input[tail_start..], input.len() as u64)
        .map_err(|e| failure(format!("sniff {}: {e}", opts.image.display())))?;
    let ext = kind.extension();

    fs::create_dir_all(&opts.out_dir)
        .map_err(|e| failure(format!("create {}: {e}", opts.out_dir.display())))?;

    if opts.dry_run {
        return run_dry(&engine, &input, &opts, &settings);
    }
    if opts.metadata_only {
        return run_metadata_only(&engine, &input, &opts, ext);
    }
    run_full(&engine, &input, &opts, &settings, ext)
}

fn run_full(
    engine: &DefaultEngine,
    input: &[u8],
    opts: &Options,
    settings: &Settings,
    ext: &str,
) -> Result<String, Error> {
    let out = engine
        .process(input, &params_of(opts))
        .map_err(|e| failure(format!("engine process: {e}")))?;
    let result_path = opts.out_dir.join(format!("result.{ext}"));
    fs::write(&result_path, &out.output)
        .map_err(|e| failure(format!("write {}: {e}", result_path.display())))?;
    let mask_path = opts.out_dir.join("mask.png");
    out.mask
        .save(&mask_path)
        .map_err(|e| failure(format!("write {}: {e}", mask_path.display())))?;
    let report_path = opts.out_dir.join("report.json");
    fs::write(&report_path, out.report.to_json())
        .map_err(|e| failure(format!("write {}: {e}", report_path.display())))?;
    let tiles_path = write_tiles(&out.mask, opts, settings)?;
    let verdict = out
        .report
        .metrics
        .gate
        .map(|g| format!("{g:?}"))
        .unwrap_or_else(|| "unscored".to_string());
    let backend = match opts.backend {
        InpaintBackend::Telea => "telea",
        InpaintBackend::Lama => "lama",
    };
    Ok(format!(
        "pf-engine: processed {} -> {} (backend {backend}, gate {verdict}, wrote {}, {}, {}, {})",
        opts.image.display(),
        opts.out_dir.display(),
        result_path.display(),
        mask_path.display(),
        report_path.display(),
        tiles_path.display()
    ))
}

fn run_dry(
    engine: &DefaultEngine,
    input: &[u8],
    opts: &Options,
    settings: &Settings,
) -> Result<String, Error> {
    let out = engine
        .detect_only(input, &params_of(opts))
        .map_err(|e| failure(format!("engine detect_only: {e}")))?;
    let mask_path = opts.out_dir.join("mask.png");
    out.mask
        .save(&mask_path)
        .map_err(|e| failure(format!("write {}: {e}", mask_path.display())))?;
    let detections_path = opts.out_dir.join("detections.json");
    fs::write(&detections_path, out.detections.to_json())
        .map_err(|e| failure(format!("write {}: {e}", detections_path.display())))?;
    let tiles_path = write_tiles(&out.mask, opts, settings)?;
    let backend = match opts.backend {
        InpaintBackend::Telea => "telea",
        InpaintBackend::Lama => "lama",
    };
    Ok(format!(
        "pf-engine: dry-run {} -> {} (backend {backend}, {} regions, wrote {}, {}, {})",
        opts.image.display(),
        opts.out_dir.display(),
        out.detections.regions.len(),
        mask_path.display(),
        detections_path.display(),
        tiles_path.display()
    ))
}

fn run_metadata_only(
    engine: &DefaultEngine,
    input: &[u8],
    opts: &Options,
    ext: &str,
) -> Result<String, Error> {
    let out = engine
        .metadata_only(input, &params_of(opts))
        .map_err(|e| failure(format!("engine metadata_only: {e}")))?;
    let result_path = opts.out_dir.join(format!("result.{ext}"));
    fs::write(&result_path, &out.output)
        .map_err(|e| failure(format!("write {}: {e}", result_path.display())))?;
    let metadata_path = opts.out_dir.join("metadata.json");
    let metadata_json = serde_json::json!({
        "kind": format!("{:?}", out.kind),
        "exif_removed": out.exif_removed,
        "xmp_removed": out.xmp_removed,
        "c2pa_present": out.c2pa_present,
        "orientation_tag_removed": out.orientation_tag_removed,
    });
    fs::write(
        &metadata_path,
        serde_json::to_string_pretty(&metadata_json).expect("metadata json renders"),
    )
    .map_err(|e| failure(format!("write {}: {e}", metadata_path.display())))?;
    Ok(format!(
        "pf-engine: metadata-only {} -> {} (exif_removed {}, xmp_removed {}, c2pa_present {}, wrote {}, {})",
        opts.image.display(),
        opts.out_dir.display(),
        out.exif_removed,
        out.xmp_removed,
        out.c2pa_present,
        result_path.display(),
        metadata_path.display()
    ))
}

fn params_of(opts: &Options) -> EngineParams {
    use detag_engine::pipeline::{DEFAULT_DILATE_PX, DEFAULT_TEMPLATE_TOP_K};
    EngineParams {
        backend: opts.backend,
        dilate_px: opts.dilate.unwrap_or(DEFAULT_DILATE_PX),
        template_top_k: opts.top_k.unwrap_or(DEFAULT_TEMPLATE_TOP_K),
        ..Default::default()
    }
}

/// Write `tiles.json`: the [`plan_tiles`] plan covering the
/// removal mask's foreground bbox at the configured tile edge.
/// An empty mask yields an empty plan (0 tiles), not an error.
fn write_tiles(
    mask: &image::GrayImage,
    opts: &Options,
    settings: &Settings,
) -> Result<PathBuf, Error> {
    let mut tile_config = TileConfig::from_settings(settings);
    if let Some(tile_size) = opts.tile_size {
        if tile_size > settings.engine_tiles_max {
            return Err(failure(format!(
                "--tile-size {tile_size} exceeds PF_ENGINE_TILES_MAX ({})",
                settings.engine_tiles_max
            )));
        }
        tile_config.tile_size = tile_size;
    }
    tile_config
        .validate()
        .map_err(|e| failure(format!("tile config: {e}")))?;
    let (width, height) = mask.dimensions();
    let mut bboxes: Vec<BoundingBox> = Vec::new();
    let mut min_x = width;
    let mut min_y = height;
    let mut max_x = 0u32;
    let mut max_y = 0u32;
    for (x, y, px) in mask.enumerate_pixels() {
        if px[0] >= 128 {
            min_x = min_x.min(x);
            min_y = min_y.min(y);
            max_x = max_x.max(x);
            max_y = max_y.max(y);
        }
    }
    if max_x >= min_x && max_y >= min_y {
        bboxes.push(BoundingBox {
            x: min_x,
            y: min_y,
            width: max_x - min_x + 1,
            height: max_y - min_y + 1,
        });
    }
    let plan = plan_tiles(width, height, &bboxes, &tile_config)
        .map_err(|e| failure(format!("plan tiles: {e}")))?;
    let tiles_path = opts.out_dir.join("tiles.json");
    let json = serde_json::to_string_pretty(&plan).expect("tile plan renders");
    fs::write(&tiles_path, json)
        .map_err(|e| failure(format!("write {}: {e}", tiles_path.display())))?;
    Ok(tiles_path)
}
