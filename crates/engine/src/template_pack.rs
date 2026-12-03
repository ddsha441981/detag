//! detag-engine::template_pack — template pack format + loader (P2-023, ADR-0087, FR-D-01).
//!
//! A template pack is a directory of synthesized badge/text templates
//! plus a `manifest.json` describing them. The format itself was
//! committed in P0-094 (`templates/prod/` + `templates/dev/`,
//! `templates/README.md`, generator `scripts/templates_gen.py`);
//! this module is the LOADER for that committed format — it invents
//! no new format. The phase-file shorthand ("Pack = dir of
//! {name}.png (RGBA) + manifest.json {name, sha256, scale range,
//! notes}") maps onto the committed manifest as ADR-0087 records:
//! "scale range" is `params.scales` (a discrete list, not min/max),
//! "notes" is the `params` render provenance (no free-text field
//! exists), and `pack_version` is an INTEGER (1), not semver.
//!
//! # What the loader enforces (fail-closed)
//!
//! * The manifest parses as the typed shape with
//!   `deny_unknown_fields` at all three levels (pack / template /
//!   params); `source` must be exactly `"synthesized"` (open-questions
//!   #16 — no scraped assets); `pack_version >= 1`.
//! * Every listed PNG exists, is the only files in the dir besides
//!   `manifest.json`, has the manifest's byte length (checked from
//!   metadata BEFORE reading — validate-before-allocate), hashes to
//!   the manifest sha256 (streamed, 8 KiB buffer, the checksum.rs
//!   pattern), and decodes as RGBA8 with the manifest's dims
//!   (header-probed first via `ImageReader::into_dimensions`, the
//!   P2-006 bomb pattern, so a bomb never decodes; dims then checked
//!   against `detag_core::media::validate_dimensions`, 8000/64 MP).
//! * `params.scales` is non-empty, all finite and `> 0.0`, strictly
//!   increasing; `match_threshold` is finite with `0.0 < t <= 1.0`.
//!
//! # What this does NOT do
//!
//! No caller yet: the matcher lands in P2-024 and the QC report
//! writer in E2.7/Phase 3 — like the P2-003–P2-021 parse-only pieces,
//! this ticket ships the type + its proof and no fake caller was
//! invented to hide that. The pack version reaches reports through
//! [`TemplatePack::detector_id`] — the exact string
//! (`template-pack-{pack}-{pack_version}`) the report writer must put
//! in `quality_reports.models.detector` (quality policy §5).

use std::collections::{BTreeMap, HashSet};
use std::fs::File;
use std::io::{self, BufReader, Read};
use std::path::{Path, PathBuf};

use detag_core::media::validate_dimensions;
use image::{ColorType, ImageFormat, ImageReader, RgbaImage};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;

/// Read buffer for streaming hashes: 8 KiB (the checksum.rs pattern).
const HASH_BUF_SIZE: usize = 8 * 1024;

/// The manifest file name inside a pack directory.
const MANIFEST_FILE: &str = "manifest.json";

/// Why a template pack failed to load. No panics: every failure is a
/// value the caller (matcher P2-024, report writer E2.7) maps to its
/// own error.
#[derive(Debug, Error)]
pub enum TemplatePackError {
    /// The given path is not a directory.
    #[error("pack dir {path} is not a directory")]
    NotADirectory {
        /// The path that was passed to [`TemplatePack::load`].
        path: PathBuf,
    },
    /// A filesystem read failed (dir listing, manifest read, PNG
    /// read, metadata).
    #[error("cannot read {path}: {source}")]
    Io {
        /// The path that failed.
        path: PathBuf,
        /// The underlying I/O error.
        #[source]
        source: io::Error,
    },
    /// The pack directory has no `manifest.json`.
    #[error("pack dir {path} has no manifest.json")]
    ManifestMissing {
        /// The pack directory.
        path: PathBuf,
    },
    /// The manifest is not valid JSON, or fails the shape/value
    /// validation (wrong source, bad version, bad scales, ...).
    #[error("manifest invalid: {reason}")]
    ManifestInvalid {
        /// What is wrong with the manifest.
        reason: String,
    },
    /// A template listed in the manifest has no file in the dir.
    #[error("template {template}: file {file} is missing from the pack dir")]
    MissingFile {
        /// The template name.
        template: String,
        /// The file the manifest lists.
        file: String,
    },
    /// The pack directory holds an entry the manifest does not list
    /// (an extra file, or a subdirectory — the dir must be exactly
    /// `manifest.json` + the listed PNGs).
    #[error("unexpected entry {file} in pack dir {dir}")]
    UnexpectedFile {
        /// The pack directory.
        dir: PathBuf,
        /// The unexpected entry's name.
        file: String,
    },
    /// The loaded pack's `pack_version` is not the pinned version
    /// (`PF_TEMPLATE_PACK_VERSION`, P2-028): the deployment expects
    /// one pack version and refuses to match against another, so a
    /// stale or unreviewed pack can never silently serve.
    #[error("pack version mismatch: pinned {expected}, pack has {actual}")]
    VersionMismatch {
        /// The pinned version the caller required.
        expected: u32,
        /// The version the loaded pack actually carries.
        actual: u32,
    },
    /// A PNG's bytes do not hash to the manifest sha256. A one-byte
    /// flip fails the load — the checksum covers content, not length.
    #[error("template {template}: sha256 mismatch (manifest {expected}, file {actual})")]
    ChecksumMismatch {
        /// The template name.
        template: String,
        /// The sha256 the manifest claims.
        expected: String,
        /// The sha256 the file actually hashes to.
        actual: String,
    },
    /// A PNG's byte length differs from the manifest's `bytes`.
    /// Checked from metadata before reading — the file is never read
    /// when its length already disproves the manifest.
    #[error("template {template}: file is {actual} bytes, manifest claims {expected}")]
    BytesMismatch {
        /// The template name.
        template: String,
        /// The byte length the manifest claims.
        expected: u64,
        /// The file's actual byte length.
        actual: u64,
    },
    /// The header-probed dims differ from the manifest's
    /// `width`/`height`.
    #[error("template {template}: image is {actual_width}x{actual_height}, manifest claims {expected_width}x{expected_height}")]
    DimsMismatch {
        /// The template name.
        template: String,
        /// The width the manifest claims.
        expected_width: u32,
        /// The height the manifest claims.
        expected_height: u32,
        /// The width the header reports.
        actual_width: u32,
        /// The height the header reports.
        actual_height: u32,
    },
    /// The header claims dims over the 8000x8000 / 64 MP cap (PF-2005).
    /// Carries the CLAIMED dims — the image was never decoded.
    #[error(
        "template {template}: image is {width}x{height}, over the 8000x8000 / 64 MP cap (PF-2005)"
    )]
    DimsOverCap {
        /// The template name.
        template: String,
        /// The claimed width in pixels.
        width: u32,
        /// The claimed height in pixels.
        height: u32,
    },
    /// The decoded image is not RGBA8. A palette/RGB/gray PNG is
    /// rejected even though it could be converted — the spec says
    /// RGBA, and silent conversion would hide a pack-authoring
    /// mistake.
    #[error("template {template}: image is {color}, not RGBA (spec requires RGBA)")]
    NotRgba {
        /// The template name.
        template: String,
        /// The decoded color type, as a debug string.
        color: String,
    },
    /// The PNG header could not be read (truncated, corrupt, or not
    /// a PNG at all) — fail closed, never admitted.
    #[error("template {template}: image dimensions unreadable: {source}")]
    UnreadableImage {
        /// The template name.
        template: String,
        /// The underlying image error.
        #[source]
        source: image::ImageError,
    },
}

/// Template kind: a badge (translucent rounded-rect pill + text) or
/// a text mark (transparent text only). Closed: any other value fails
/// the manifest parse.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TemplateKind {
    /// Translucent rounded-rect pill + text.
    Badge,
    /// Transparent text only.
    Text,
}

/// The matcher's per-template parameters, as the generator records
/// them: the render provenance (`text`, `font`, `font_size`,
/// `bg_rgba`, `fg_rgba`, `corner_radius`) plus what the matcher
/// actually consumes (`match_threshold`, `scales`). The loader
/// validates the shape of the render fields, not their content —
/// the generator owns the values.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TemplateParams {
    /// Background RGBA (transparent `[0, 0, 0, 0]` for text marks).
    pub bg_rgba: [u8; 4],
    /// Corner radius in pixels (0 for text marks).
    pub corner_radius: u32,
    /// Foreground (text) RGBA.
    pub fg_rgba: [u8; 4],
    /// Font file name (e.g. `DejaVuSans.ttf`).
    pub font: String,
    /// Font size in points.
    pub font_size: u32,
    /// NCC score at/above which the matcher calls it a match
    /// (generator: 0.8 badge, 0.75 text).
    pub match_threshold: f32,
    /// Recommended match scales, ascending (generator: 0.5, 0.75,
    /// 1.0, 1.5, 2.0). The matcher iterates these; multi-scale
    /// matching is the matcher's job (FR-D-01), not the pack's.
    pub scales: Vec<f32>,
    /// Rendered text (generic, e.g. "AI GENERATED" — no brand or
    /// stock-agency marks are synthesized or scraped).
    pub text: String,
}

/// One template entry in a pack manifest.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManifestTemplate {
    /// Byte length of the PNG file. The loader checks this from
    /// metadata before reading the file.
    pub bytes: u64,
    /// PNG file name inside the pack dir (explicit — the bench
    /// `benches/detect.rs` already reads `entry["file"]`). The dev
    /// pack prefixes it with `synthetic-`; the loader uses it as
    /// given, it does not derive it from `name`.
    pub file: String,
    /// The PNG carries an alpha channel (must be true — the spec
    /// says RGBA, and the decoded color must be RGBA8 too).
    pub has_alpha: bool,
    /// Template height in pixels (must equal the decoded height).
    pub height: u32,
    /// Badge or text mark.
    pub kind: TemplateKind,
    /// Template name, e.g. `badge-ai-generated`. Unique in the pack.
    pub name: String,
    /// Matcher parameters + render provenance.
    pub params: TemplateParams,
    /// Lowercase hex sha256 of the PNG file bytes.
    pub sha256: String,
    /// Template width in pixels (must equal the decoded width).
    pub width: u32,
}

/// A pack manifest (`manifest.json` at the pack dir root).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    /// Pack identity (`prod` / `dev`). A non-empty string, not a
    /// closed enum — a future pack name loads fine; choosing it as
    /// the production pack is P2-028's config decision.
    pub pack: String,
    /// Pack version (integer). Bumps when a template is added,
    /// removed or re-rendered; a shipped version's files are never
    /// mutated in place.
    pub pack_version: u32,
    /// Pack label (`null` for prod, `"SYNTHETIC-TEST-ONLY"` for dev).
    /// Informational only; the loader does not police it.
    #[serde(default)]
    pub label: Option<String>,
    /// Generator that rendered the pack (`scripts/templates_gen.py`).
    pub generator: String,
    /// Generator version.
    pub generator_version: u32,
    /// Provenance: must be exactly `"synthesized"` (open-questions
    /// #16 — no scraped assets; any other value is rejected).
    pub source: String,
    /// Tool versions the generator recorded (e.g. `pillow 10.2.0`).
    pub tool_versions: BTreeMap<String, String>,
    /// The templates in this pack (non-empty).
    pub templates: Vec<ManifestTemplate>,
}

impl Manifest {
    /// Parse a manifest from its JSON text. Fails closed on invalid
    /// JSON and on any shape/value violation (see [`Self::validate`]).
    pub fn from_json(json: &str) -> Result<Self, TemplatePackError> {
        let manifest: Manifest =
            serde_json::from_str(json).map_err(|e| TemplatePackError::ManifestInvalid {
                reason: format!("not valid manifest JSON: {e}"),
            })?;
        manifest.validate()?;
        Ok(manifest)
    }

    /// Serialize the manifest back to JSON (pretty-printed, like the
    /// generator writes it).
    pub fn to_json(&self) -> Result<String, TemplatePackError> {
        serde_json::to_string_pretty(self).map_err(|e| TemplatePackError::ManifestInvalid {
            reason: format!("manifest not serializable: {e}"),
        })
    }

    /// Validate the manifest's values (field shapes, cross-field
    /// rules). File existence, checksums and pixels are NOT checked
    /// here — [`TemplatePack::load`] does those against the dir.
    pub fn validate(&self) -> Result<(), TemplatePackError> {
        let invalid = |reason: String| TemplatePackError::ManifestInvalid { reason };
        if self.pack.is_empty() {
            return Err(invalid("pack must be non-empty".to_string()));
        }
        if self.pack_version < 1 {
            return Err(invalid("pack_version must be >= 1".to_string()));
        }
        if self.source != "synthesized" {
            return Err(invalid(format!(
                "source must be \"synthesized\", got {:?}",
                self.source
            )));
        }
        if self.generator.is_empty() {
            return Err(invalid("generator must be non-empty".to_string()));
        }
        if self.templates.is_empty() {
            return Err(invalid("templates must be non-empty".to_string()));
        }
        let mut names: HashSet<&str> = HashSet::new();
        let mut files: HashSet<&str> = HashSet::new();
        for template in &self.templates {
            if !is_valid_template_name(&template.name) {
                return Err(invalid(format!(
                    "template name {:?} must match [A-Za-z0-9][A-Za-z0-9_-]*",
                    template.name
                )));
            }
            if !names.insert(template.name.as_str()) {
                return Err(invalid(format!(
                    "duplicate template name {:?}",
                    template.name
                )));
            }
            if !is_valid_template_file(&template.file) {
                return Err(invalid(format!(
                    "template {:?}: file {:?} must be a plain .png file name (no separators, no ..)",
                    template.name, template.file
                )));
            }
            if !files.insert(template.file.as_str()) {
                return Err(invalid(format!(
                    "duplicate template file {:?}",
                    template.file
                )));
            }
            if !is_valid_sha256(&template.sha256) {
                return Err(invalid(format!(
                    "template {:?}: sha256 must be 64 lowercase hex chars",
                    template.name
                )));
            }
            if !template.has_alpha {
                return Err(invalid(format!(
                    "template {:?}: has_alpha must be true (spec requires RGBA)",
                    template.name
                )));
            }
            if template.params.text.is_empty() {
                return Err(invalid(format!(
                    "template {:?}: params.text must be non-empty",
                    template.name
                )));
            }
            if template.params.font.is_empty() {
                return Err(invalid(format!(
                    "template {:?}: params.font must be non-empty",
                    template.name
                )));
            }
            if template.params.font_size < 1 {
                return Err(invalid(format!(
                    "template {:?}: params.font_size must be >= 1",
                    template.name
                )));
            }
            if !is_valid_threshold(template.params.match_threshold) {
                return Err(invalid(format!(
                    "template {:?}: params.match_threshold must be finite with 0.0 < t <= 1.0",
                    template.name
                )));
            }
            if !is_valid_scales(&template.params.scales) {
                return Err(invalid(format!(
                    "template {:?}: params.scales must be non-empty, all finite and > 0.0, strictly increasing",
                    template.name
                )));
            }
        }
        Ok(())
    }
}

/// A loaded template: the manifest entry plus its decoded RGBA
/// pixels (the matcher needs the pixels; packs are small — 8 badge
/// PNGs, tens of KB).
#[derive(Debug, Clone)]
pub struct Template {
    /// Template name, e.g. `badge-ai-generated`.
    pub name: String,
    /// PNG file name inside the pack dir.
    pub file: String,
    /// Badge or text mark.
    pub kind: TemplateKind,
    /// Lowercase hex sha256 of the PNG file bytes (verified at load).
    pub sha256: String,
    /// Byte length of the PNG file (verified at load).
    pub bytes: u64,
    /// Template width in pixels (verified against the decoded image).
    pub width: u32,
    /// Template height in pixels (verified against the decoded image).
    pub height: u32,
    /// Matcher parameters + render provenance.
    pub params: TemplateParams,
    /// The decoded RGBA pixels.
    pub image: RgbaImage,
}

/// A loaded template pack: the manifest plus every template's
/// decoded pixels, all checksums verified.
#[derive(Debug)]
pub struct TemplatePack {
    /// Pack identity (`prod` / `dev`).
    pub pack: String,
    /// Pack version (integer).
    pub version: u32,
    /// Pack label (`None` for prod, `Some("SYNTHETIC-TEST-ONLY")`
    /// for dev).
    pub label: Option<String>,
    /// Provenance (`"synthesized"` — enforced at load).
    pub source: String,
    /// The templates, in manifest order.
    pub templates: Vec<Template>,
}

impl TemplatePack {
    /// Load a pack from `dir`: parse + validate `manifest.json`,
    /// then verify every listed PNG (bytes, sha256, dims, RGBA) and
    /// decode it. The directory must hold exactly `manifest.json` +
    /// the listed PNGs — anything else fails the load.
    pub fn load(dir: &Path) -> Result<Self, TemplatePackError> {
        if !dir.is_dir() {
            return Err(TemplatePackError::NotADirectory {
                path: dir.to_path_buf(),
            });
        }
        // The directory set: exactly manifest.json + the listed files.
        let mut actual: Vec<String> = Vec::new();
        let entries = std::fs::read_dir(dir).map_err(|e| TemplatePackError::Io {
            path: dir.to_path_buf(),
            source: e,
        })?;
        for entry in entries {
            let entry = entry.map_err(|e| TemplatePackError::Io {
                path: dir.to_path_buf(),
                source: e,
            })?;
            let name = entry.file_name().to_string_lossy().into_owned();
            if entry
                .file_type()
                .map_err(|e| TemplatePackError::Io {
                    path: dir.to_path_buf(),
                    source: e,
                })?
                .is_dir()
            {
                return Err(TemplatePackError::UnexpectedFile {
                    dir: dir.to_path_buf(),
                    file: name,
                });
            }
            actual.push(name);
        }
        actual.sort();
        // The manifest first: it defines the expected set.
        let manifest_path = dir.join(MANIFEST_FILE);
        let manifest_text =
            std::fs::read_to_string(&manifest_path).map_err(|e| match e.kind() {
                io::ErrorKind::NotFound => TemplatePackError::ManifestMissing {
                    path: dir.to_path_buf(),
                },
                _ => TemplatePackError::Io {
                    path: manifest_path.clone(),
                    source: e,
                },
            })?;
        let manifest = Manifest::from_json(&manifest_text)?;
        // Expected set vs actual set (fail-closed both ways).
        let mut expected: Vec<String> = manifest.templates.iter().map(|t| t.file.clone()).collect();
        expected.push(MANIFEST_FILE.to_string());
        expected.sort();
        for name in &actual {
            if !expected.contains(name) {
                return Err(TemplatePackError::UnexpectedFile {
                    dir: dir.to_path_buf(),
                    file: name.clone(),
                });
            }
        }
        // Every listed file, verified then decoded.
        let mut templates = Vec::with_capacity(manifest.templates.len());
        for entry in &manifest.templates {
            templates.push(load_template(dir, entry)?);
        }
        Ok(TemplatePack {
            pack: manifest.pack,
            version: manifest.pack_version,
            label: manifest.label,
            source: manifest.source,
            templates,
        })
    }

    /// Load a pack pinned to `expected` (`PF_TEMPLATE_PACK_VERSION`,
    /// P2-028): loads exactly like [`TemplatePack::load`], then
    /// refuses the pack when its `pack_version` differs — a stale or
    /// unreviewed pack version can never silently serve. The version
    /// bumps only via an upgrade ticket (detection eval before/after,
    /// ADR-0092).
    pub fn load_pinned(dir: &Path, expected: u32) -> Result<Self, TemplatePackError> {
        let pack = Self::load(dir)?;
        if pack.version != expected {
            return Err(TemplatePackError::VersionMismatch {
                expected,
                actual: pack.version,
            });
        }
        Ok(pack)
    }

    /// The detector id stamped into quality reports: the exact string
    /// the QC report writer must put in
    /// `quality_reports.models.detector` (quality policy §5), so a
    /// detection result is always traceable to the pack that produced
    /// it (templates README, Versioning).
    pub fn detector_id(&self) -> String {
        format!("template-pack-{}-{}", self.pack, self.version)
    }

    /// Find a template by name.
    pub fn get(&self, name: &str) -> Option<&Template> {
        self.templates.iter().find(|t| t.name == name)
    }
}

/// Load + verify + decode one listed template file.
fn load_template(dir: &Path, entry: &ManifestTemplate) -> Result<Template, TemplatePackError> {
    let path = dir.join(&entry.file);
    // Byte length from metadata, before reading — a mismatch already
    // disproves the manifest, so the file is never read.
    let len = std::fs::metadata(&path)
        .map_err(|e| match e.kind() {
            io::ErrorKind::NotFound => TemplatePackError::MissingFile {
                template: entry.name.clone(),
                file: entry.file.clone(),
            },
            _ => TemplatePackError::Io {
                path: path.clone(),
                source: e,
            },
        })?
        .len();
    if len != entry.bytes {
        return Err(TemplatePackError::BytesMismatch {
            template: entry.name.clone(),
            expected: entry.bytes,
            actual: len,
        });
    }
    // Streaming sha256 over the file bytes.
    let actual_sha = sha256_file(&path).map_err(|e| TemplatePackError::Io {
        path: path.clone(),
        source: e,
    })?;
    if actual_sha != entry.sha256 {
        return Err(TemplatePackError::ChecksumMismatch {
            template: entry.name.clone(),
            expected: entry.sha256.clone(),
            actual: actual_sha,
        });
    }
    // Header-first dims probe (P2-006 pattern): no pixel data is
    // decoded to decide, so a bomb's claimed dims are what gets
    // rejected, before any allocation. The format is forced to PNG —
    // the bytes are never re-guessed.
    let probe = || -> Result<ImageReader<BufReader<File>>, TemplatePackError> {
        let file = File::open(&path).map_err(|e| TemplatePackError::Io {
            path: path.clone(),
            source: e,
        })?;
        Ok(ImageReader::with_format(
            BufReader::new(file),
            ImageFormat::Png,
        ))
    };
    let (width, height) =
        probe()?
            .into_dimensions()
            .map_err(|e| TemplatePackError::UnreadableImage {
                template: entry.name.clone(),
                source: e,
            })?;
    if width != entry.width || height != entry.height {
        return Err(TemplatePackError::DimsMismatch {
            template: entry.name.clone(),
            expected_width: entry.width,
            expected_height: entry.height,
            actual_width: width,
            actual_height: height,
        });
    }
    let dims = (i32::try_from(width).ok(), i32::try_from(height).ok());
    validate_dimensions(dims.0, dims.1).map_err(|_| TemplatePackError::DimsOverCap {
        template: entry.name.clone(),
        width,
        height,
    })?;
    // Full decode, then the RGBA check (color first, convert after —
    // `into_rgba8` on an already-RGBA image returns its buffer).
    let decoded = probe()?
        .decode()
        .map_err(|e| TemplatePackError::UnreadableImage {
            template: entry.name.clone(),
            source: e,
        })?;
    if decoded.color() != ColorType::Rgba8 {
        return Err(TemplatePackError::NotRgba {
            template: entry.name.clone(),
            color: format!("{:?}", decoded.color()),
        });
    }
    Ok(Template {
        name: entry.name.clone(),
        file: entry.file.clone(),
        kind: entry.kind,
        sha256: entry.sha256.clone(),
        bytes: entry.bytes,
        width: entry.width,
        height: entry.height,
        params: entry.params.clone(),
        image: decoded.into_rgba8(),
    })
}

/// Streaming sha256 hex (lowercase) of a file's bytes, 8 KiB buffer
/// (the checksum.rs pattern, sync form — the loader is sync because
/// image decode is sync).
fn sha256_file(path: &Path) -> io::Result<String> {
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; HASH_BUF_SIZE];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect())
}

/// A template name: `[A-Za-z0-9][A-Za-z0-9_-]*` — safe to use as a
/// file stem and as an identifier in logs and reports.
fn is_valid_template_name(name: &str) -> bool {
    let mut chars = name.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphanumeric() => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

/// A template file name: a plain `.png` file name — one path
/// component, no separators (either slash), no `..`, non-empty stem.
/// A manifest must never make the loader read outside the pack dir.
fn is_valid_template_file(file: &str) -> bool {
    if file.len() <= 4 || !file.ends_with(".png") {
        return false;
    }
    if file.contains('/') || file.contains('\\') {
        return false;
    }
    if file.contains("..") {
        return false;
    }
    Path::new(file).components().count() == 1
}

/// A sha256 hex string: exactly 64 lowercase hex chars (the
/// registry precedent: `ModelEntry.sha256` is lowercase hex).
fn is_valid_sha256(sha: &str) -> bool {
    sha.len() == 64
        && sha
            .chars()
            .all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c))
}

/// A match threshold: finite with `0.0 < t <= 1.0`. A threshold of 0
/// would match everything; above 1.0 nothing can match.
fn is_valid_threshold(threshold: f32) -> bool {
    threshold.is_finite() && threshold > 0.0 && threshold <= 1.0
}

/// Recommended match scales: non-empty, all finite and `> 0.0`,
/// strictly increasing (the generator emits ascending; an unsorted
/// or duplicate list is a manifest error).
fn is_valid_scales(scales: &[f32]) -> bool {
    !scales.is_empty()
        && scales.iter().all(|s| s.is_finite() && *s > 0.0)
        && scales.windows(2).all(|w| w[0] < w[1])
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::codecs::png::PngEncoder;
    use image::{ImageBuffer, Rgba};
    use serde_json::{json, Value};
    use std::sync::atomic::{AtomicU64, Ordering};

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    fn repo_root() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("..").join("..")
    }

    /// A fresh empty temp dir, unique per test (pid + atomic counter —
    /// the P2-020 lesson: never share one pid-named dir between tests).
    /// Removed on drop.
    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(tag: &str) -> Self {
            let n = COUNTER.fetch_add(1, Ordering::SeqCst);
            let path =
                std::env::temp_dir().join(format!("detag-p2-023-{tag}-{}-{n}", std::process::id()));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).unwrap();
            Self { path }
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    /// Copy a whole pack dir (manifest + PNGs) into a fresh temp dir.
    fn copy_pack(src: &Path, tag: &str) -> TempDir {
        let tmp = TempDir::new(tag);
        for entry in std::fs::read_dir(src).unwrap() {
            let entry = entry.unwrap();
            let name = entry.file_name();
            std::fs::copy(entry.path(), tmp.path.join(name)).unwrap();
        }
        tmp
    }

    fn manifest_path(dir: &Path) -> PathBuf {
        dir.join(MANIFEST_FILE)
    }

    fn read_manifest_value(dir: &Path) -> Value {
        let text = std::fs::read_to_string(manifest_path(dir)).unwrap();
        serde_json::from_str(&text).unwrap()
    }

    fn write_manifest_value(dir: &Path, value: &Value) {
        let text = serde_json::to_string_pretty(value).unwrap();
        std::fs::write(manifest_path(dir), text).unwrap();
    }

    fn mutate_template<F: FnOnce(&mut Value)>(dir: &Path, index: usize, f: F) {
        let mut value = read_manifest_value(dir);
        let templates = value["templates"].as_array_mut().unwrap();
        f(&mut templates[index]);
        write_manifest_value(dir, &value);
    }

    fn mutate_manifest<F: FnOnce(&mut Value)>(dir: &Path, f: F) {
        let mut value = read_manifest_value(dir);
        f(&mut value);
        write_manifest_value(dir, &value);
    }

    /// Encode RGBA pixels as a PNG (the generator's format).
    fn png_rgba(width: u32, height: u32, pixel: [u8; 4]) -> Vec<u8> {
        let img: RgbaImage = ImageBuffer::from_pixel(width, height, Rgba(pixel));
        let mut buf = Vec::new();
        img.write_with_encoder(PngEncoder::new(&mut buf)).unwrap();
        buf
    }

    /// Encode RGB pixels as a PNG (NOT RGBA — must be rejected).
    fn png_rgb(width: u32, height: u32) -> Vec<u8> {
        let img: image::RgbImage =
            ImageBuffer::from_pixel(width, height, image::Rgb([200, 100, 50]));
        let mut buf = Vec::new();
        img.write_with_encoder(PngEncoder::new(&mut buf)).unwrap();
        buf
    }

    fn sha256_hex_bytes(bytes: &[u8]) -> String {
        let mut hasher = Sha256::new();
        hasher.update(bytes);
        hasher
            .finalize()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    }

    /// A minimal one-template manifest over a just-written PNG, built
    /// through the typed structs (so the test also proves the typed
    /// shape serializes into a loadable manifest).
    fn minimal_manifest(
        name: &str,
        file: &str,
        png_bytes: &[u8],
        width: u32,
        height: u32,
    ) -> Manifest {
        Manifest {
            pack: "test".to_string(),
            pack_version: 1,
            label: None,
            generator: "test".to_string(),
            generator_version: 1,
            source: "synthesized".to_string(),
            tool_versions: BTreeMap::from([("test".to_string(), "1".to_string())]),
            templates: vec![ManifestTemplate {
                bytes: png_bytes.len() as u64,
                file: file.to_string(),
                has_alpha: true,
                height,
                kind: TemplateKind::Badge,
                name: name.to_string(),
                params: TemplateParams {
                    bg_rgba: [255, 255, 255, 217],
                    corner_radius: 24,
                    fg_rgba: [30, 30, 30, 255],
                    font: "DejaVuSans.ttf".to_string(),
                    font_size: 44,
                    match_threshold: 0.8,
                    scales: vec![0.5, 1.0, 2.0],
                    text: "AI GENERATED".to_string(),
                },
                sha256: sha256_hex_bytes(png_bytes),
                width,
            }],
        }
    }

    fn write_minimal_pack(dir: &Path, png_bytes: &[u8], width: u32, height: u32) -> Manifest {
        let manifest = minimal_manifest("badge-test", "badge-test.png", png_bytes, width, height);
        std::fs::write(dir.join("badge-test.png"), png_bytes).unwrap();
        std::fs::write(manifest_path(dir), manifest.to_json().unwrap()).unwrap();
        manifest
    }

    #[test]
    fn prod_pack_loads() {
        let pack = TemplatePack::load(&repo_root().join("templates").join("prod")).unwrap();
        assert_eq!(pack.pack, "prod");
        assert_eq!(pack.version, 1);
        assert_eq!(pack.label, None);
        assert_eq!(pack.source, "synthesized");
        assert_eq!(pack.detector_id(), "template-pack-prod-1");
        assert_eq!(pack.templates.len(), 8);
        let names: Vec<&str> = pack.templates.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "badge-ai-generated",
                "badge-made-with-ai",
                "badge-ai",
                "badge-sparkle-ai",
                "text-ai-generated",
                "text-made-with-ai",
                "text-generated-with-ai",
                "text-ai",
            ]
        );
        let badge = pack.get("badge-ai-generated").unwrap();
        assert_eq!(badge.kind, TemplateKind::Badge);
        assert_eq!(badge.file, "badge-ai-generated.png");
        assert_eq!((badge.width, badge.height), (480, 120));
        assert_eq!(badge.params.match_threshold, 0.8);
        assert_eq!(badge.params.scales, vec![0.5, 0.75, 1.0, 1.5, 2.0]);
        assert_eq!(badge.image.dimensions(), (480, 120));
        let text = pack.get("text-ai").unwrap();
        assert_eq!(text.kind, TemplateKind::Text);
        assert_eq!((text.width, text.height), (160, 80));
        assert_eq!(text.params.match_threshold, 0.75);
    }

    #[test]
    fn load_pinned_accepts_matching_version() {
        let pack =
            TemplatePack::load_pinned(&repo_root().join("templates").join("prod"), 1).unwrap();
        assert_eq!(pack.pack, "prod");
        assert_eq!(pack.version, 1);
        assert_eq!(pack.detector_id(), "template-pack-prod-1");
    }

    #[test]
    fn load_pinned_rejects_mismatched_version() {
        let err =
            TemplatePack::load_pinned(&repo_root().join("templates").join("prod"), 2).unwrap_err();
        match &err {
            TemplatePackError::VersionMismatch { expected, actual } => {
                assert_eq!(*expected, 2);
                assert_eq!(*actual, 1);
            }
            other => panic!("wrong error: {other:?}"),
        }
        assert_eq!(
            err.to_string(),
            "pack version mismatch: pinned 2, pack has 1"
        );
    }

    #[test]
    fn dev_pack_loads() {
        let pack = TemplatePack::load(&repo_root().join("templates").join("dev")).unwrap();
        assert_eq!(pack.pack, "dev");
        assert_eq!(pack.version, 1);
        assert_eq!(pack.label.as_deref(), Some("SYNTHETIC-TEST-ONLY"));
        assert_eq!(pack.detector_id(), "template-pack-dev-1");
        assert_eq!(pack.templates.len(), 8);
        // Dev files are prefixed `synthetic-`; the pixels (hence the
        // checksums) are identical to prod — the README's whole point.
        let prod = TemplatePack::load(&repo_root().join("templates").join("prod")).unwrap();
        for template in &pack.templates {
            assert!(template.file.starts_with("synthetic-"), "{}", template.file);
            let prod_template = prod.get(&template.name).unwrap();
            assert_eq!(template.sha256, prod_template.sha256, "{}", template.name);
            assert_eq!(
                template.image.dimensions(),
                prod_template.image.dimensions()
            );
        }
    }

    #[test]
    fn checksum_mismatch_rejected() {
        let tmp = copy_pack(&repo_root().join("templates").join("prod"), "sha");
        mutate_template(&tmp.path, 0, |t| {
            t["sha256"] = json!("0000000000000000000000000000000000000000000000000000000000000000");
        });
        let err = TemplatePack::load(&tmp.path).unwrap_err();
        assert!(
            matches!(err, TemplatePackError::ChecksumMismatch { ref template, .. } if template == "badge-ai-generated"),
            "{err:?}"
        );
    }

    #[test]
    fn tampered_byte_rejected() {
        let tmp = copy_pack(&repo_root().join("templates").join("prod"), "tamper");
        // Flip one byte mid-file: same length, so the bytes check
        // passes and the checksum must catch it.
        let png_path = tmp.path.join("badge-ai-generated.png");
        let mut bytes = std::fs::read(&png_path).unwrap();
        bytes[100] ^= 0xFF;
        std::fs::write(&png_path, bytes).unwrap();
        let err = TemplatePack::load(&tmp.path).unwrap_err();
        assert!(
            matches!(err, TemplatePackError::ChecksumMismatch { ref template, .. } if template == "badge-ai-generated"),
            "{err:?}"
        );
    }

    #[test]
    fn missing_png_rejected() {
        let tmp = copy_pack(&repo_root().join("templates").join("prod"), "missing");
        std::fs::remove_file(tmp.path.join("badge-ai.png")).unwrap();
        let err = TemplatePack::load(&tmp.path).unwrap_err();
        assert!(
            matches!(err, TemplatePackError::MissingFile { ref template, .. } if template == "badge-ai"),
            "{err:?}"
        );
    }

    #[test]
    fn extra_file_rejected() {
        // An extra PNG the manifest does not list.
        let tmp = copy_pack(&repo_root().join("templates").join("prod"), "extra-png");
        std::fs::write(tmp.path.join("stray.png"), b"not a png").unwrap();
        let err = TemplatePack::load(&tmp.path).unwrap_err();
        assert!(
            matches!(err, TemplatePackError::UnexpectedFile { ref file, .. } if file == "stray.png"),
            "{err:?}"
        );
        // An extra non-PNG file is rejected the same way.
        let tmp = copy_pack(&repo_root().join("templates").join("prod"), "extra-txt");
        std::fs::write(tmp.path.join("README.txt"), b"notes").unwrap();
        let err = TemplatePack::load(&tmp.path).unwrap_err();
        assert!(
            matches!(err, TemplatePackError::UnexpectedFile { ref file, .. } if file == "README.txt"),
            "{err:?}"
        );
    }

    #[test]
    fn non_rgba_png_rejected() {
        let tmp = TempDir::new("rgb");
        let png = png_rgb(4, 3);
        write_minimal_pack(&tmp.path, &png, 4, 3);
        let err = TemplatePack::load(&tmp.path).unwrap_err();
        assert!(
            matches!(err, TemplatePackError::NotRgba { ref template, .. } if template == "badge-test"),
            "{err:?}"
        );
    }

    #[test]
    fn wrong_bytes_rejected() {
        let tmp = copy_pack(&repo_root().join("templates").join("prod"), "bytes");
        mutate_template(&tmp.path, 0, |t| {
            t["bytes"] = json!(t["bytes"].as_u64().unwrap() + 1);
        });
        let err = TemplatePack::load(&tmp.path).unwrap_err();
        assert!(
            matches!(err, TemplatePackError::BytesMismatch { ref template, .. } if template == "badge-ai-generated"),
            "{err:?}"
        );
    }

    #[test]
    fn wrong_dims_rejected() {
        let tmp = copy_pack(&repo_root().join("templates").join("prod"), "dims");
        mutate_template(&tmp.path, 0, |t| {
            t["width"] = json!(t["width"].as_u64().unwrap() + 1);
        });
        let err = TemplatePack::load(&tmp.path).unwrap_err();
        assert!(
            matches!(err, TemplatePackError::DimsMismatch { ref template, .. } if template == "badge-ai-generated"),
            "{err:?}"
        );
    }

    #[test]
    fn has_alpha_false_rejected() {
        let tmp = copy_pack(&repo_root().join("templates").join("prod"), "alpha");
        mutate_template(&tmp.path, 0, |t| {
            t["has_alpha"] = json!(false);
        });
        let err = TemplatePack::load(&tmp.path).unwrap_err();
        assert!(
            matches!(err, TemplatePackError::ManifestInvalid { .. }),
            "{err:?}"
        );
    }

    #[test]
    fn bad_kind_rejected() {
        let tmp = copy_pack(&repo_root().join("templates").join("prod"), "kind");
        mutate_template(&tmp.path, 0, |t| {
            t["kind"] = json!("logo");
        });
        let err = TemplatePack::load(&tmp.path).unwrap_err();
        assert!(
            matches!(err, TemplatePackError::ManifestInvalid { .. }),
            "{err:?}"
        );
    }

    #[test]
    fn bad_source_rejected() {
        let tmp = copy_pack(&repo_root().join("templates").join("prod"), "source");
        mutate_manifest(&tmp.path, |m| {
            m["source"] = json!("scraped");
        });
        let err = TemplatePack::load(&tmp.path).unwrap_err();
        assert!(
            matches!(err, TemplatePackError::ManifestInvalid { .. }),
            "{err:?}"
        );
    }

    #[test]
    fn pack_version_zero_rejected() {
        let tmp = copy_pack(&repo_root().join("templates").join("prod"), "version");
        mutate_manifest(&tmp.path, |m| {
            m["pack_version"] = json!(0);
        });
        let err = TemplatePack::load(&tmp.path).unwrap_err();
        assert!(
            matches!(err, TemplatePackError::ManifestInvalid { .. }),
            "{err:?}"
        );
    }

    #[test]
    fn empty_templates_rejected() {
        let tmp = copy_pack(&repo_root().join("templates").join("prod"), "empty");
        mutate_manifest(&tmp.path, |m| {
            m["templates"] = json!([]);
        });
        let err = TemplatePack::load(&tmp.path).unwrap_err();
        assert!(
            matches!(err, TemplatePackError::ManifestInvalid { .. }),
            "{err:?}"
        );
    }

    #[test]
    fn duplicate_name_rejected() {
        let tmp = copy_pack(&repo_root().join("templates").join("prod"), "dup");
        mutate_template(&tmp.path, 1, |t| {
            t["name"] = json!("badge-ai-generated");
        });
        let err = TemplatePack::load(&tmp.path).unwrap_err();
        assert!(
            matches!(err, TemplatePackError::ManifestInvalid { .. }),
            "{err:?}"
        );
    }

    #[test]
    fn scales_invalid_rejected() {
        // Empty scales.
        let tmp = copy_pack(&repo_root().join("templates").join("prod"), "scales-empty");
        mutate_template(&tmp.path, 0, |t| {
            t["params"]["scales"] = json!([]);
        });
        assert!(matches!(
            TemplatePack::load(&tmp.path).unwrap_err(),
            TemplatePackError::ManifestInvalid { .. }
        ));
        // Unsorted scales.
        let tmp = copy_pack(
            &repo_root().join("templates").join("prod"),
            "scales-unsorted",
        );
        mutate_template(&tmp.path, 0, |t| {
            t["params"]["scales"] = json!([1.0, 0.5]);
        });
        assert!(matches!(
            TemplatePack::load(&tmp.path).unwrap_err(),
            TemplatePackError::ManifestInvalid { .. }
        ));
        // A zero scale.
        let tmp = copy_pack(&repo_root().join("templates").join("prod"), "scales-zero");
        mutate_template(&tmp.path, 0, |t| {
            t["params"]["scales"] = json!([0.0, 1.0]);
        });
        assert!(matches!(
            TemplatePack::load(&tmp.path).unwrap_err(),
            TemplatePackError::ManifestInvalid { .. }
        ));
        // A duplicate scale (not strictly increasing).
        let tmp = copy_pack(&repo_root().join("templates").join("prod"), "scales-dup");
        mutate_template(&tmp.path, 0, |t| {
            t["params"]["scales"] = json!([0.5, 0.5, 1.0]);
        });
        assert!(matches!(
            TemplatePack::load(&tmp.path).unwrap_err(),
            TemplatePackError::ManifestInvalid { .. }
        ));
    }

    #[test]
    fn threshold_invalid_rejected() {
        // Zero matches everything.
        let tmp = copy_pack(&repo_root().join("templates").join("prod"), "thr-zero");
        mutate_template(&tmp.path, 0, |t| {
            t["params"]["match_threshold"] = json!(0.0);
        });
        assert!(matches!(
            TemplatePack::load(&tmp.path).unwrap_err(),
            TemplatePackError::ManifestInvalid { .. }
        ));
        // Above 1.0 nothing can match.
        let tmp = copy_pack(&repo_root().join("templates").join("prod"), "thr-high");
        mutate_template(&tmp.path, 0, |t| {
            t["params"]["match_threshold"] = json!(1.5);
        });
        assert!(matches!(
            TemplatePack::load(&tmp.path).unwrap_err(),
            TemplatePackError::ManifestInvalid { .. }
        ));
    }

    #[test]
    fn sha_format_rejected() {
        // Uppercase hex is not the lowercase-hex contract.
        let tmp = copy_pack(&repo_root().join("templates").join("prod"), "sha-upper");
        mutate_template(&tmp.path, 0, |t| {
            t["sha256"] = json!(t["sha256"].as_str().unwrap().to_uppercase());
        });
        assert!(matches!(
            TemplatePack::load(&tmp.path).unwrap_err(),
            TemplatePackError::ManifestInvalid { .. }
        ));
        // Too short.
        let tmp = copy_pack(&repo_root().join("templates").join("prod"), "sha-short");
        mutate_template(&tmp.path, 0, |t| {
            t["sha256"] = json!("abcd");
        });
        assert!(matches!(
            TemplatePack::load(&tmp.path).unwrap_err(),
            TemplatePackError::ManifestInvalid { .. }
        ));
        // Non-hex characters.
        let tmp = copy_pack(&repo_root().join("templates").join("prod"), "sha-nonhex");
        mutate_template(&tmp.path, 0, |t| {
            t["sha256"] = json!("zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz");
        });
        assert!(matches!(
            TemplatePack::load(&tmp.path).unwrap_err(),
            TemplatePackError::ManifestInvalid { .. }
        ));
    }

    #[test]
    fn name_invalid_rejected() {
        for bad in ["../x", "a/b", "", "a b", "-lead"] {
            let tmp = copy_pack(&repo_root().join("templates").join("prod"), "name");
            mutate_template(&tmp.path, 0, |t| {
                t["name"] = json!(bad);
            });
            assert!(
                matches!(
                    TemplatePack::load(&tmp.path).unwrap_err(),
                    TemplatePackError::ManifestInvalid { .. }
                ),
                "name {bad:?} was accepted"
            );
        }
    }

    #[test]
    fn file_traversal_rejected() {
        for bad in ["../secret.png", "/abs/x.png", "sub/x.png", "x.jpg", ".png"] {
            let tmp = copy_pack(&repo_root().join("templates").join("prod"), "file");
            mutate_template(&tmp.path, 0, |t| {
                t["file"] = json!(bad);
            });
            assert!(
                matches!(
                    TemplatePack::load(&tmp.path).unwrap_err(),
                    TemplatePackError::ManifestInvalid { .. }
                ),
                "file {bad:?} was accepted"
            );
        }
    }

    #[test]
    fn unknown_field_rejected() {
        // Unknown pack-level field.
        let tmp = copy_pack(&repo_root().join("templates").join("prod"), "unk-pack");
        mutate_manifest(&tmp.path, |m| {
            m["surprise"] = json!(true);
        });
        assert!(matches!(
            TemplatePack::load(&tmp.path).unwrap_err(),
            TemplatePackError::ManifestInvalid { .. }
        ));
        // Unknown template-level field.
        let tmp = copy_pack(&repo_root().join("templates").join("prod"), "unk-tpl");
        mutate_template(&tmp.path, 0, |t| {
            t["surprise"] = json!(true);
        });
        assert!(matches!(
            TemplatePack::load(&tmp.path).unwrap_err(),
            TemplatePackError::ManifestInvalid { .. }
        ));
        // Unknown params-level field.
        let tmp = copy_pack(&repo_root().join("templates").join("prod"), "unk-params");
        mutate_template(&tmp.path, 0, |t| {
            t["params"]["surprise"] = json!(true);
        });
        assert!(matches!(
            TemplatePack::load(&tmp.path).unwrap_err(),
            TemplatePackError::ManifestInvalid { .. }
        ));
    }

    #[test]
    fn manifest_roundtrip() {
        let text = std::fs::read_to_string(
            repo_root()
                .join("templates")
                .join("prod")
                .join("manifest.json"),
        )
        .unwrap();
        let manifest = Manifest::from_json(&text).unwrap();
        let roundtripped = Manifest::from_json(&manifest.to_json().unwrap()).unwrap();
        assert_eq!(manifest, roundtripped);
    }

    #[test]
    fn missing_manifest_rejected() {
        let tmp = copy_pack(&repo_root().join("templates").join("prod"), "nomanifest");
        std::fs::remove_file(manifest_path(&tmp.path)).unwrap();
        let err = TemplatePack::load(&tmp.path).unwrap_err();
        assert!(
            matches!(err, TemplatePackError::ManifestMissing { .. }),
            "{err:?}"
        );
    }

    #[test]
    fn invalid_json_rejected() {
        let tmp = copy_pack(&repo_root().join("templates").join("prod"), "badjson");
        std::fs::write(manifest_path(&tmp.path), "{ not json").unwrap();
        let err = TemplatePack::load(&tmp.path).unwrap_err();
        assert!(
            matches!(err, TemplatePackError::ManifestInvalid { .. }),
            "{err:?}"
        );
    }

    #[test]
    fn dims_over_cap_rejected() {
        // 8001 px wide: one pixel over the P2-006 side cap. The
        // header probe must reject it before any pixel decodes.
        let tmp = TempDir::new("cap");
        let png = png_rgba(8001, 1, [255, 255, 255, 217]);
        write_minimal_pack(&tmp.path, &png, 8001, 1);
        let err = TemplatePack::load(&tmp.path).unwrap_err();
        assert!(
            matches!(err, TemplatePackError::DimsOverCap { width: 8001, .. }),
            "{err:?}"
        );
    }

    #[test]
    fn scale_threshold_helpers_reject_non_finite() {
        // NaN/inf cannot arrive through JSON (serde_json rejects
        // them), so the helpers are tested directly.
        assert!(!is_valid_scales(&[f32::NAN]));
        assert!(!is_valid_scales(&[0.5, f32::INFINITY]));
        assert!(!is_valid_scales(&[f32::NEG_INFINITY, 1.0]));
        assert!(!is_valid_threshold(f32::NAN));
        assert!(!is_valid_threshold(f32::INFINITY));
        assert!(!is_valid_threshold(f32::NEG_INFINITY));
        assert!(is_valid_threshold(1.0));
        assert!(is_valid_scales(&[0.5, 0.75, 1.0, 1.5, 2.0]));
    }
}
