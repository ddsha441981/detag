//! `pf-golden` — golden regression runner (P2-086, ADR-0148).
//!
//! Usage: `pf-golden` (human summary) or `pf-golden --json` (one JSON
//! object on stdout).
//!
//! JSON note: `psnr_db` is a number, except a complement with zero
//! error (PSNR `+inf`) serializes as the string `"+inf"` — serde_json
//! renders non-finite floats as `null`, which would be
//! indistinguishable from a genuinely missing metric, so the runner
//! writes the string instead. `passed` / `tripped` stay authoritative
//! in both modes.
//!
//! Runs the full engine pipeline ([`DefaultEngine::process`], auto mode,
//! Telea default, template-only detection — no model file, so this runs
//! in CI) over every fixture in the P2-026 detect-eval pack (68 fixtures:
//! 32 badge + 32 text + 4 clean) with the pinned prod pack, and gates
//! each fixture on the quality-policy §2 floors (SSIM >= 0.98, PSNR >=
//! 38 dB on the mask complement — [`thresholds`], FR-Q-01) plus dims
//! identical and format identical (FR-D-07). One row per fixture plus a
//! summary table; a failing row names the floor it tripped.
//!
//! The runner is the enforcement point the test suites are not: the
//! golden suites (`golden.rs`, `inpaint_golden.rs`, `textdet_golden.rs`)
//! assert their own bars inside `just verify`, but no single command
//! ran the whole fixture set end-to-end with a per-fixture report
//! until this bin. The report's own gate verdict is NOT trusted
//! blindly: the runner re-reads the report's metric values against
//! the single-source floors in [`thresholds`], re-decodes the output
//! to check dims/format itself, and fails closed (a missing metric, a
//! process error, or an invalid report is a FAIL, never a skip).
//!
//! Exit codes: 0 every fixture passed, 1 at least one fixture failed,
//! 2 on wrong arguments or a load failure (message on stderr).

use std::env;
use std::fs;
use std::path::PathBuf;
use std::process::ExitCode;

use detag_core::config::Settings;
use detag_core::media::{sniff_media, MediaKind, HEAD_SNIFF_LEN, TAIL_SNIFF_LEN};
use detag_engine::detect::PositionPriors;
use detag_engine::intake::decode_image;
use detag_engine::pipeline::{DefaultEngine, Engine, EngineParams};
use detag_engine::report::ENGINE_VERSION;
use detag_engine::template_pack::TemplatePack;
use detag_engine::thresholds::{PSNR_FLOOR_DB, SSIM_FLOOR};
use serde::{Deserialize, Serialize, Serializer};

/// Expected badge fixtures in the pack (P2-026, same guard as
/// `golden.rs` — a shrunk manifest must not silently weaken the gate).
const EXPECTED_BADGE: usize = 32;

/// Expected clean fixtures in the pack.
const EXPECTED_CLEAN: usize = 4;

/// Expected marked fixtures in the pack (badge + text).
const EXPECTED_MARKED: usize = 64;

#[derive(Debug, Deserialize)]
struct GoldenManifest {
    detector_id: String,
    pack_version: u32,
    fixtures: Vec<GoldenFixture>,
    clean: Vec<GoldenClean>,
}

#[derive(Debug, Deserialize)]
struct GoldenFixture {
    file: String,
    #[allow(dead_code)]
    template: String,
    kind: String,
    #[allow(dead_code)]
    #[serde(rename = "box")]
    bbox: GoldenBox,
}

#[derive(Debug, Deserialize, Clone, Copy)]
struct GoldenBox {
    #[allow(dead_code)]
    x: u32,
    #[allow(dead_code)]
    y: u32,
    #[allow(dead_code)]
    w: u32,
    #[allow(dead_code)]
    h: u32,
}

#[derive(Debug, Deserialize)]
struct GoldenClean {
    file: String,
}

/// One fixture's gate row.
#[derive(Debug, Serialize)]
struct Row {
    file: String,
    kind: String,
    ssim: Option<f32>,
    #[serde(serialize_with = "serialize_psnr")]
    psnr_db: Option<f32>,
    passed: bool,
    /// Floors this fixture tripped, in check order: `process-error`,
    /// `decode-error`, `report-invalid`, `no-metrics`, `ssim`, `psnr`,
    /// `dims`, `format`. Empty exactly when the fixture passed.
    tripped: Vec<&'static str>,
}

/// PSNR as JSON: a finite value stays a number; `+inf` (complement
/// bit-identical, MSE 0) becomes the string `"+inf"`, `-inf` / NaN
/// their strings, and a genuinely missing metric stays `null` —
/// so `null` always means "no metric", never "infinite".
fn serialize_psnr<S>(v: &Option<f32>, s: S) -> Result<S::Ok, S::Error>
where
    S: Serializer,
{
    match v {
        None => s.serialize_none(),
        Some(p) if p.is_infinite() => {
            s.serialize_str(if p.is_sign_positive() { "+inf" } else { "-inf" })
        }
        Some(p) if p.is_nan() => s.serialize_str("NaN"),
        Some(p) => s.serialize_f32(*p),
    }
}

/// Summary counts over all rows.
#[derive(Debug, Serialize)]
struct Summary {
    total: usize,
    passed: usize,
    failed: usize,
    /// Rows tripping each floor, by floor name.
    trips: Vec<(String, usize)>,
}

#[derive(Debug, Serialize)]
struct RunOutput {
    /// Engine version stamp (P2-087): the engine that produced
    /// this golden report, so a golden JSON is traceable to its
    /// build for support/debug. The model versions for the run
    /// are `detector_id` + `pack_version` below (template-only
    /// run: the pack IS the detector model).
    engine_version: String,
    detector_id: String,
    pack_version: u32,
    rows: Vec<Row>,
    summary: Summary,
}

/// The pure gate: metric values + dims/format/report checks against
/// the single-source floors. `ssim`/`psnr_db` are the report's
/// complement metrics (`None` = the report carried no metric, e.g. a
/// fully-masked fixture — fail-closed, the gate cannot be proven).
/// A floor holds exactly at its value (`>=`); anything below trips.
fn evaluate_row(
    ssim: Option<f32>,
    psnr_db: Option<f32>,
    dims_match: bool,
    format_match: bool,
    report_ok: bool,
) -> (bool, Vec<&'static str>) {
    let mut tripped: Vec<&'static str> = Vec::new();
    if !report_ok {
        tripped.push("report-invalid");
    }
    match (ssim, psnr_db) {
        (Some(s), Some(p)) => {
            if s < SSIM_FLOOR {
                tripped.push("ssim");
            }
            if p < PSNR_FLOOR_DB {
                tripped.push("psnr");
            }
        }
        _ => tripped.push("no-metrics"),
    }
    if !dims_match {
        tripped.push("dims");
    }
    if !format_match {
        tripped.push("format");
    }
    let passed = tripped.is_empty();
    (passed, tripped)
}

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
}

fn eval_dir() -> PathBuf {
    repo_root()
        .join("crates")
        .join("engine")
        .join("tests")
        .join("fixtures")
        .join("detect-eval")
}

fn load_manifest() -> Result<GoldenManifest, String> {
    let text = fs::read_to_string(eval_dir().join("manifest.json"))
        .map_err(|e| format!("read eval manifest: {e}"))?;
    serde_json::from_str(&text).map_err(|e| format!("parse eval manifest: {e}"))
}

fn sniff(bytes: &[u8]) -> Result<MediaKind, String> {
    let head_len = HEAD_SNIFF_LEN.min(bytes.len());
    let tail_len = TAIL_SNIFF_LEN.min(bytes.len());
    let head = &bytes[..head_len];
    let tail = &bytes[bytes.len() - tail_len..];
    sniff_media(head, tail, bytes.len() as u64).map_err(|e| format!("sniff: {e}"))
}

fn run() -> Result<RunOutput, String> {
    let settings = Settings::load().map_err(|e| format!("load settings: {e}"))?;
    let pack_dir = repo_root().join("templates").join("prod");
    let pack = TemplatePack::load_pinned(&pack_dir, settings.template_pack_version)
        .map_err(|e| format!("load pinned prod pack: {e}"))?;
    let manifest = load_manifest()?;

    // Coverage guard (the `golden.rs` precedent): a shrunk manifest
    // must fail the runner, not silently weaken the gate.
    let badge = manifest
        .fixtures
        .iter()
        .filter(|f| f.kind == "badge")
        .count();
    if badge != EXPECTED_BADGE {
        return Err(format!(
            "badge fixture count drifted: {badge} vs {EXPECTED_BADGE}"
        ));
    }
    if manifest.clean.len() != EXPECTED_CLEAN {
        return Err(format!(
            "clean fixture count drifted: {} vs {EXPECTED_CLEAN}",
            manifest.clean.len()
        ));
    }
    if manifest.fixtures.len() != EXPECTED_MARKED {
        return Err(format!(
            "marked fixture count drifted: {} vs {EXPECTED_MARKED}",
            manifest.fixtures.len()
        ));
    }

    let engine = DefaultEngine::new(pack, PositionPriors::default())
        .map_err(|e| format!("build engine: {e}"))?;
    let params = EngineParams::default();

    let mut rows: Vec<Row> = Vec::with_capacity(EXPECTED_MARKED + EXPECTED_CLEAN);
    for fixture in &manifest.fixtures {
        rows.push(run_fixture(&engine, &params, &fixture.file, &fixture.kind));
    }
    for clean in &manifest.clean {
        rows.push(run_fixture(&engine, &params, &clean.file, "clean"));
    }

    let passed = rows.iter().filter(|r| r.passed).count();
    let mut trips: Vec<(String, usize)> = Vec::new();
    for name in [
        "process-error",
        "decode-error",
        "report-invalid",
        "no-metrics",
        "ssim",
        "psnr",
        "dims",
        "format",
    ] {
        let n = rows.iter().filter(|r| r.tripped.contains(&name)).count();
        if n > 0 {
            trips.push((name.to_string(), n));
        }
    }
    let summary = Summary {
        total: rows.len(),
        passed,
        failed: rows.len() - passed,
        trips,
    };
    Ok(RunOutput {
        engine_version: ENGINE_VERSION.to_string(),
        detector_id: manifest.detector_id,
        pack_version: manifest.pack_version,
        rows,
        summary,
    })
}

/// One fixture through the full pipeline, gated. A process, decode,
/// or report failure is a FAIL row naming the failure — never a skip.
fn run_fixture(engine: &DefaultEngine, params: &EngineParams, file: &str, kind: &str) -> Row {
    let path = eval_dir().join(file);
    let input = match fs::read(&path) {
        Ok(b) => b,
        Err(_) => {
            return Row {
                file: file.to_string(),
                kind: kind.to_string(),
                ssim: None,
                psnr_db: None,
                passed: false,
                tripped: vec!["process-error"],
            };
        }
    };
    let in_kind = match sniff(&input) {
        Ok(k) => k,
        Err(_) => {
            return Row {
                file: file.to_string(),
                kind: kind.to_string(),
                ssim: None,
                psnr_db: None,
                passed: false,
                tripped: vec!["process-error"],
            };
        }
    };
    let in_decoded = match decode_image(&input, in_kind) {
        Ok(d) => d,
        Err(_) => {
            return Row {
                file: file.to_string(),
                kind: kind.to_string(),
                ssim: None,
                psnr_db: None,
                passed: false,
                tripped: vec!["decode-error"],
            };
        }
    };
    let (in_w, in_h) = (in_decoded.width(), in_decoded.height());

    let out = match engine.process(&input, params) {
        Ok(o) => o,
        Err(_) => {
            return Row {
                file: file.to_string(),
                kind: kind.to_string(),
                ssim: None,
                psnr_db: None,
                passed: false,
                tripped: vec!["process-error"],
            };
        }
    };
    let report_ok = out.report.validate().is_ok();
    let (ssim, psnr_db) = (
        out.report.metrics.ssim_unmasked,
        out.report.metrics.psnr_unmasked_db,
    );
    let (dims_match, format_match) = match sniff(&out.output)
        .ok()
        .and_then(|k| decode_image(&out.output, k).ok().map(|d| (k, d)))
    {
        Some((out_kind, out_decoded)) => (
            (out_decoded.width(), out_decoded.height()) == (in_w, in_h),
            out_kind == in_kind,
        ),
        None => (false, false),
    };
    let (passed, tripped) = evaluate_row(ssim, psnr_db, dims_match, format_match, report_ok);
    // When the output never decoded, dims + format both trip — the
    // row fails either way, and the trips say what could not be proven.
    Row {
        file: file.to_string(),
        kind: kind.to_string(),
        ssim,
        psnr_db,
        passed,
        tripped,
    }
}

fn print_human(out: &RunOutput) {
    println!(
        "golden: {} (pack v{}, {} fixtures) — engine {}",
        out.detector_id, out.pack_version, out.summary.total, out.engine_version
    );
    for row in &out.rows {
        let ssim = row
            .ssim
            .map(|s| format!("{s:.4}"))
            .unwrap_or_else(|| "—".to_string());
        let psnr = row
            .psnr_db
            .map(|p| format!("{p:.2}dB"))
            .unwrap_or_else(|| "—".to_string());
        let verdict = if row.passed { "PASS" } else { "FAIL" };
        if row.tripped.is_empty() {
            println!("{verdict}  {:<52} ssim={ssim} psnr={psnr}", row.file);
        } else {
            println!(
                "{verdict}  {:<52} ssim={ssim} psnr={psnr}  tripped: {}",
                row.file,
                row.tripped.join(", ")
            );
        }
    }
    println!();
    println!(
        "summary: total {}  passed {}  failed {}",
        out.summary.total, out.summary.passed, out.summary.failed
    );
    if out.summary.trips.is_empty() {
        println!("trips: none");
    } else {
        for (name, n) in &out.summary.trips {
            println!("trips: {name} x{n}");
        }
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    let json = match args.as_slice() {
        [] => false,
        [a] if a == "--json" => true,
        [a] if a == "--help" || a == "-h" => {
            println!("usage: pf-golden [--json]");
            return ExitCode::from(0);
        }
        _ => {
            eprintln!("usage: pf-golden [--json]");
            return ExitCode::from(2);
        }
    };
    match run() {
        Ok(out) => {
            if json {
                match serde_json::to_string_pretty(&out) {
                    Ok(s) => println!("{s}"),
                    Err(e) => {
                        eprintln!("render json: {e}");
                        return ExitCode::from(1);
                    }
                }
            } else {
                print_human(&out);
            }
            if out.summary.failed == 0 {
                ExitCode::from(0)
            } else {
                ExitCode::from(1)
            }
        }
        Err(e) => {
            eprintln!("pf-golden: {e}");
            ExitCode::from(2)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gate_passes_when_everything_holds() {
        let (passed, tripped) = evaluate_row(Some(0.999), Some(61.14), true, true, true);
        assert!(passed);
        assert!(tripped.is_empty());
    }

    #[test]
    fn gate_holds_exactly_at_the_floors() {
        // Floors are >= : exactly 0.98 / 38.0 passes.
        let (passed, tripped) =
            evaluate_row(Some(SSIM_FLOOR), Some(PSNR_FLOOR_DB), true, true, true);
        assert!(passed);
        assert!(tripped.is_empty());
    }

    #[test]
    fn gate_trips_ssim_below_the_floor() {
        let (passed, tripped) = evaluate_row(Some(0.9799), Some(61.14), true, true, true);
        assert!(!passed);
        assert_eq!(tripped, vec!["ssim"]);
    }

    #[test]
    fn gate_trips_psnr_below_the_floor() {
        let (passed, tripped) = evaluate_row(Some(0.999), Some(37.99), true, true, true);
        assert!(!passed);
        assert_eq!(tripped, vec!["psnr"]);
    }

    #[test]
    fn gate_trips_both_floors_together() {
        let (passed, tripped) = evaluate_row(Some(0.5), Some(20.0), true, true, true);
        assert!(!passed);
        assert_eq!(tripped, vec!["ssim", "psnr"]);
    }

    #[test]
    fn gate_fails_closed_on_missing_metrics() {
        let (passed, tripped) = evaluate_row(None, Some(61.14), true, true, true);
        assert!(!passed);
        assert_eq!(tripped, vec!["no-metrics"]);
        let (passed, tripped) = evaluate_row(Some(0.999), None, true, true, true);
        assert!(!passed);
        assert_eq!(tripped, vec!["no-metrics"]);
    }

    #[test]
    fn gate_trips_dims_format_and_report() {
        let (passed, tripped) = evaluate_row(Some(0.999), Some(61.14), false, true, true);
        assert!(!passed);
        assert_eq!(tripped, vec!["dims"]);
        let (passed, tripped) = evaluate_row(Some(0.999), Some(61.14), true, false, true);
        assert!(!passed);
        assert_eq!(tripped, vec!["format"]);
        let (passed, tripped) = evaluate_row(Some(0.999), Some(61.14), true, true, false);
        assert!(!passed);
        assert_eq!(tripped, vec!["report-invalid"]);
    }

    #[test]
    fn trips_accumulate_in_check_order() {
        let (passed, tripped) = evaluate_row(Some(0.5), Some(20.0), false, false, false);
        assert!(!passed);
        assert_eq!(
            tripped,
            vec!["report-invalid", "ssim", "psnr", "dims", "format"]
        );
    }

    #[test]
    fn json_renders_infinite_psnr_as_string_not_null() {
        let row = Row {
            file: "x.png".to_string(),
            kind: "badge".to_string(),
            ssim: Some(1.0),
            psnr_db: Some(f32::INFINITY),
            passed: true,
            tripped: vec![],
        };
        let json = serde_json::to_string(&row).expect("row serializes");
        assert!(
            json.contains(r#""psnr_db":"+inf""#),
            "infinite PSNR must be the string +inf, got: {json}"
        );
        let missing = Row {
            file: "y.png".to_string(),
            kind: "clean".to_string(),
            ssim: None,
            psnr_db: None,
            passed: false,
            tripped: vec!["no-metrics"],
        };
        let json = serde_json::to_string(&missing).expect("row serializes");
        assert!(
            json.contains(r#""psnr_db":null"#),
            "a missing metric must stay null, got: {json}"
        );
    }

    #[test]
    fn run_output_carries_engine_version() {
        // P2-087: the golden report stamps its engine + the model
        // versions (detector_id + pack_version) that produced it.
        let out = RunOutput {
            engine_version: ENGINE_VERSION.to_string(),
            detector_id: "template-pack-prod-1".to_string(),
            pack_version: 1,
            rows: vec![],
            summary: Summary {
                total: 0,
                passed: 0,
                failed: 0,
                trips: vec![],
            },
        };
        let value: serde_json::Value =
            serde_json::from_str(&serde_json::to_string(&out).expect("output serializes"))
                .expect("output parses as JSON");
        assert_eq!(value["engine_version"], "engine-0.1.0");
        assert_eq!(value["detector_id"], "template-pack-prod-1");
        assert_eq!(value["pack_version"], 1);
    }
}
