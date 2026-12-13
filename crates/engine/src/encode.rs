//! P2-059 (ADR-0121): encode policy engine — same-as-source
//! output settings per format.
//!
//! The policy decides HOW an output is encoded, from the sniffed
//! source kind ([`MediaKind`], P2-001) and two source traits —
//! nothing else. It is a pure function: it encodes no pixels,
//! reads no global state, and is deterministic by construction
//! (FR-D-06 — a unit test pins double-call equality). The encoder
//! paths that consume it land per-ticket: JPEG P2-060, PNG verify
//! P2-061, WebP/AVIF P2-062, ICC P2-063, EXIF P2-064, DPI P2-065.
//! No caller yet: the E2.8 facade (P2-081+) owns wiring (the
//! parse-only precedent).
//!
//! Rules (FR-Q-03, FR-D-07, quality policy §1.3 + §2 + §3):
//! - Format is preserved: output kind == source kind, always.
//!   A container/codec swap is never this policy's silent choice.
//! - JPEG: quality >= 95, 4:4:4 chroma (no subsampling loss).
//! - PNG: lossless, source bit depth preserved (8 or 16).
//! - WebP: lossless when the source is lossless, else q >= 90.
//! - TIFF: lossless, source bit depth preserved (8 or 16).
//! - Video (MP4/MKV/WebM): H.264, CRF <= 16, preset slow,
//!   yuv420p, audio stream-copy (`-c:a copy`, bit-exact). The
//!   container stays the source container; Phase 3 owns any
//!   container/codec swap rule.
//! - AVIF: deferred to P2-062 (feature flag + ADR on encode
//!   speed/quality). The policy fails closed with
//!   [`EncodePolicyError::Deferred`] instead of inventing a
//!   quality floor or silently swapping format — intake already
//!   feature-gates AVIF decode (ADR-0071), so an AVIF job only
//!   reaches encode when the operator opted in.
//!
//! The floors are constants, and every constructor validates
//! against them: a later ticket may raise quality above a floor
//! (the P2-060 JPEG ladder) but can never construct a
//! below-floor policy. [`EncodePolicy::validate`] re-checks a
//! hand-built policy the same way (defense in depth — the fields
//! are public for the report, so the check must not rely on the
//! constructors alone).
//!
//! P2-060 (ADR-0122) adds the JPEG encoder path below the policy:
//! estimate the source quality from its DQT quantization tables
//! (nearest IJG/libjpeg-scaled standard table by log-ratio
//! distance), choose the target on the quality ladder
//! (`max(95, estimated)`), re-encode 4:4:4, and return the
//! settings in a report struct for the quality report. ICC,
//! EXIF and DPI preservation are P2-063..P2-065, not this path.

use detag_core::media::MediaKind;
use image::{codecs::jpeg::JpegEncoder, ColorType, DynamicImage};
use std::io::Cursor;

/// JPEG re-encode quality floor (FR-Q-03). The P2-060 ladder may
/// pick above this from the estimated source quality, never below.
pub const JPEG_MIN_QUALITY: u8 = 95;
/// Default JPEG quality when no ladder input exists: the floor.
pub const JPEG_DEFAULT_QUALITY: u8 = JPEG_MIN_QUALITY;
/// WebP lossy re-encode quality floor (FR-Q-03).
pub const WEBP_MIN_QUALITY: u8 = 90;
/// Default WebP lossy quality: the floor.
pub const WEBP_DEFAULT_QUALITY: u8 = WEBP_MIN_QUALITY;
/// Video CRF ceiling (FR-Q-03: CRF <= 16; lower is better).
pub const VIDEO_MAX_CRF: u8 = 16;
/// Default video CRF: the ceiling.
pub const VIDEO_DEFAULT_CRF: u8 = VIDEO_MAX_CRF;
/// Highest quality value the JPEG/WebP scales accept.
pub const MAX_QUALITY: u8 = 100;
/// Highest CRF value libx264 accepts.
pub const MAX_CRF: u8 = 51;

/// Chroma subsampling for lossy still-image encode. Only 4:4:4
/// exists in v1: subsampling would throw away colour detail the
/// quality policy promises to keep (FR-Q-03), so the type makes
/// the lossy choice unrepresentable rather than merely checked.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ChromaSubsampling {
    /// No subsampling: full-resolution chroma.
    FourFourFour,
}

impl ChromaSubsampling {
    /// The report spelling (`color_mode` in quality policy §5).
    pub fn report_name(self) -> &'static str {
        match self {
            Self::FourFourFour => "444",
        }
    }
}

/// Video encoder speed preset. Only `slow` exists in v1
/// (FR-Q-03; quality policy §1.5: speed trades for quality,
/// never the reverse).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum VideoPreset {
    /// libx264 `slow`.
    Slow,
}

impl VideoPreset {
    /// The ffmpeg preset name.
    pub fn name(self) -> &'static str {
        match self {
            Self::Slow => "slow",
        }
    }
}

/// What happens to a video's audio stream. Only stream-copy
/// exists in v1: re-encoding audio would break the bit-exact
/// audio gate (quality policy §3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AudioPolicy {
    /// `-c:a copy`: the audio stream is copied bit-exact.
    StreamCopy,
}

/// The encoder settings one output is written with. Construct
/// through the validating constructors (`jpeg`, `webp_lossy`,
/// `video`, …) or [`encode_policy`]; [`Self::validate`]
/// re-checks the FR-Q-03 floors either way.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EncodeSettings {
    /// JPEG at `quality` (>= 95) with 4:4:4 chroma.
    Jpeg {
        /// Encoder quality, 95..=100.
        quality: u8,
        /// Chroma subsampling (always 4:4:4 in v1).
        chroma: ChromaSubsampling,
    },
    /// PNG, lossless, at the source bit depth.
    PngLossless {
        /// Bits per channel: 8 or 16, as decoded.
        bit_depth: u8,
    },
    /// WebP lossless (source was lossless).
    WebpLossless,
    /// WebP lossy at `quality` (>= 90).
    WebpLossy {
        /// Encoder quality, 90..=100.
        quality: u8,
    },
    /// TIFF, lossless, at the source bit depth.
    TiffLossless {
        /// Bits per channel: 8 or 16, as decoded.
        bit_depth: u8,
    },
    /// Video: H.264 at `crf` (<= 16), preset slow, yuv420p,
    /// audio stream-copy.
    Video {
        /// libx264 CRF, 0..=16 (lower is better).
        crf: u8,
        /// Encoder preset (always slow in v1).
        preset: VideoPreset,
        /// Audio handling (always stream-copy in v1).
        audio: AudioPolicy,
    },
}

impl EncodeSettings {
    /// JPEG settings at `quality`; rejects anything below the
    /// FR-Q-03 floor or above the scale.
    pub fn jpeg(quality: u8) -> Result<Self, EncodePolicyError> {
        let settings = Self::Jpeg {
            quality,
            chroma: ChromaSubsampling::FourFourFour,
        };
        settings.validate()?;
        Ok(settings)
    }

    /// WebP lossy settings at `quality`; rejects below-floor.
    pub fn webp_lossy(quality: u8) -> Result<Self, EncodePolicyError> {
        let settings = Self::WebpLossy { quality };
        settings.validate()?;
        Ok(settings)
    }

    /// Video settings at `crf`; rejects anything above the
    /// FR-Q-03 ceiling or the libx264 scale.
    pub fn video(crf: u8) -> Result<Self, EncodePolicyError> {
        let settings = Self::Video {
            crf,
            preset: VideoPreset::Slow,
            audio: AudioPolicy::StreamCopy,
        };
        settings.validate()?;
        Ok(settings)
    }

    /// Re-check the FR-Q-03 floors. Constructors call this;
    /// callers holding a hand-built value must too (via
    /// [`EncodePolicy::validate`]).
    pub fn validate(&self) -> Result<(), EncodePolicyError> {
        match *self {
            Self::Jpeg { quality, .. } => check_quality("jpeg", quality, JPEG_MIN_QUALITY),
            Self::PngLossless { bit_depth } => check_bit_depth("png", bit_depth),
            Self::WebpLossless => Ok(()),
            Self::WebpLossy { quality } => check_quality("webp", quality, WEBP_MIN_QUALITY),
            Self::TiffLossless { bit_depth } => check_bit_depth("tiff", bit_depth),
            Self::Video { crf, .. } => {
                if crf > MAX_CRF {
                    Err(EncodePolicyError::InvalidCrf { crf })
                } else if crf > VIDEO_MAX_CRF {
                    Err(EncodePolicyError::BelowFloor {
                        format: "video",
                        detail: format!("crf {crf} exceeds the FR-Q-03 ceiling {VIDEO_MAX_CRF}"),
                    })
                } else {
                    Ok(())
                }
            }
        }
    }

    /// One-line summary for the quality report / encoder log
    /// (quality policy §2/§3: settings are recorded, not implied).
    pub fn summary(&self) -> String {
        match *self {
            Self::Jpeg { quality, chroma } => {
                format!("jpeg q{quality} {}", chroma.report_name())
            }
            Self::PngLossless { bit_depth } => {
                format!("png lossless {bit_depth}-bit")
            }
            Self::WebpLossless => "webp lossless".to_string(),
            Self::WebpLossy { quality } => format!("webp q{quality}"),
            Self::TiffLossless { bit_depth } => {
                format!("tiff lossless {bit_depth}-bit")
            }
            Self::Video { crf, preset, .. } => format!(
                "video h264 crf{crf} preset {} yuv420p audio copy",
                preset.name()
            ),
        }
    }
}

fn check_quality(format: &'static str, quality: u8, floor: u8) -> Result<(), EncodePolicyError> {
    if quality > MAX_QUALITY {
        Err(EncodePolicyError::InvalidQuality { format, quality })
    } else if quality < floor {
        Err(EncodePolicyError::BelowFloor {
            format,
            detail: format!("quality {quality} is below the FR-Q-03 floor {floor}"),
        })
    } else {
        Ok(())
    }
}

fn check_bit_depth(format: &'static str, bit_depth: u8) -> Result<(), EncodePolicyError> {
    if bit_depth == 8 || bit_depth == 16 {
        Ok(())
    } else {
        Err(EncodePolicyError::InvalidBitDepth { format, bit_depth })
    }
}

/// The source traits the policy reads. Everything else about
/// the source (dimensions, ICC, EXIF, DPI) is preserved by its
/// own ticket and never changes the encode settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SourceTraits {
    /// True when the source encoding is lossless (WebP VP8L,
    /// PNG, TIFF). A lossless source must stay lossless where
    /// the format allows it (P2-062); it is never re-encoded
    /// lossy just because the default is lossy.
    pub lossless: bool,
    /// Bits per channel as decoded: 8 or 16 (intake preserves
    /// 16-bit, P2-002). Ignored by formats with no bit-depth
    /// choice (JPEG, WebP, video).
    pub bit_depth: u8,
}

impl Default for SourceTraits {
    fn default() -> Self {
        Self {
            lossless: false,
            bit_depth: 8,
        }
    }
}

/// The encode decision for one source: same kind out as in,
/// with the settings the encoder path must use.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EncodePolicy {
    /// The sniffed source kind.
    pub source: MediaKind,
    /// The output kind. Always == `source` (FR-D-07,
    /// quality policy §1.3); the field exists so the report
    /// records the promise explicitly.
    pub output: MediaKind,
    /// The encoder settings for the output.
    pub settings: EncodeSettings,
}

impl EncodePolicy {
    /// Re-check the policy invariants: format preserved and
    /// settings at or above the FR-Q-03 floors. The facade
    /// calls this before handing the policy to an encoder path,
    /// so a hand-built below-floor policy fails closed instead
    /// of degrading output.
    pub fn validate(&self) -> Result<(), EncodePolicyError> {
        if self.output != self.source {
            return Err(EncodePolicyError::FormatSwap {
                source_kind: self.source,
                output_kind: self.output,
            });
        }
        self.settings.validate()
    }
}

/// Why no policy could be built, or a built policy is invalid.
/// No PF code: a below-floor or swapped policy is an internal
/// bug caught before encode, never a user-visible degradation
/// (the PF-4006 corrupted-output guard is P2-061/P2-069).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum EncodePolicyError {
    /// Settings below an FR-Q-03 floor (or above the video
    /// CRF ceiling).
    #[error("encode policy below floor for {format}: {detail}")]
    BelowFloor {
        /// The format whose floor was missed.
        format: &'static str,
        /// The measured value vs the floor.
        detail: String,
    },
    /// Quality above the encoder scale (> 100).
    #[error("invalid {format} quality {quality} (scale is 0..=100)")]
    InvalidQuality {
        /// The format with the bad quality.
        format: &'static str,
        /// The rejected quality.
        quality: u8,
    },
    /// CRF above the libx264 scale (> 51).
    #[error("invalid video crf {crf} (scale is 0..=51)")]
    InvalidCrf {
        /// The rejected CRF.
        crf: u8,
    },
    /// Bit depth the lossless formats do not carry (not 8/16).
    #[error("invalid {format} bit depth {bit_depth} (only 8 or 16)")]
    InvalidBitDepth {
        /// The format with the bad bit depth.
        format: &'static str,
        /// The rejected bit depth.
        bit_depth: u8,
    },
    /// Output kind differs from source kind. Format swaps are
    /// never silent (quality policy §1.3).
    #[error("encode policy swaps format {source_kind:?} -> {output_kind:?}; format is preserved")]
    FormatSwap {
        /// The source kind.
        source_kind: MediaKind,
        /// The rejected output kind.
        output_kind: MediaKind,
    },
    /// The format's encode policy is owned by a later ticket;
    /// fail closed rather than invent settings.
    #[error("encode policy for {kind:?} is deferred to {ticket}")]
    Deferred {
        /// The deferred kind.
        kind: MediaKind,
        /// The ticket that owns its policy.
        ticket: &'static str,
    },
}

/// The same-as-source encode policy for `source`.
///
/// Pure and deterministic: same input, same policy, no I/O.
/// Defaults sit exactly on the FR-Q-03 floors; later tickets
/// may raise quality through the validating constructors
/// (e.g. the P2-060 JPEG ladder), never lower it.
pub fn encode_policy(
    source: MediaKind,
    traits: SourceTraits,
) -> Result<EncodePolicy, EncodePolicyError> {
    let settings = match source {
        MediaKind::Jpeg => EncodeSettings::jpeg(JPEG_DEFAULT_QUALITY)?,
        MediaKind::Png => {
            let settings = EncodeSettings::PngLossless {
                bit_depth: traits.bit_depth,
            };
            settings.validate()?;
            settings
        }
        MediaKind::WebP => {
            if traits.lossless {
                EncodeSettings::WebpLossless
            } else {
                EncodeSettings::webp_lossy(WEBP_DEFAULT_QUALITY)?
            }
        }
        MediaKind::Tiff => {
            let settings = EncodeSettings::TiffLossless {
                bit_depth: traits.bit_depth,
            };
            settings.validate()?;
            settings
        }
        MediaKind::Mp4 | MediaKind::Mkv | MediaKind::Webm => {
            EncodeSettings::video(VIDEO_DEFAULT_CRF)?
        }
        MediaKind::Avif => {
            return Err(EncodePolicyError::Deferred {
                kind: MediaKind::Avif,
                ticket: "P2-062",
            });
        }
    };
    let policy = EncodePolicy {
        source,
        output: source,
        settings,
    };
    policy.validate()?;
    Ok(policy)
}

/// IJG Annex K luma quantization table, raster order. The
/// estimator scales this (and the chroma table) by the libjpeg
/// quality formula for every candidate quality and picks the
/// nearest match to the source DQT tables.
const STD_LUMA_QTABLE: [u16; 64] = [
    16, 11, 10, 16, 24, 40, 51, 61, //
    12, 12, 14, 19, 26, 58, 60, 55, //
    14, 13, 16, 24, 40, 57, 69, 56, //
    14, 17, 22, 29, 51, 87, 80, 62, //
    18, 22, 37, 56, 68, 109, 103, 77, //
    24, 35, 55, 64, 81, 104, 113, 92, //
    49, 64, 78, 87, 103, 121, 120, 101, //
    72, 92, 95, 98, 112, 100, 103, 99,
];

/// IJG Annex K chroma quantization table, raster order.
const STD_CHROMA_QTABLE: [u16; 64] = [
    17, 18, 24, 47, 99, 99, 99, 99, //
    18, 21, 26, 66, 99, 99, 99, 99, //
    24, 26, 56, 99, 99, 99, 99, 99, //
    47, 66, 99, 99, 99, 99, 99, 99, //
    99, 99, 99, 99, 99, 99, 99, 99, //
    99, 99, 99, 99, 99, 99, 99, 99, //
    99, 99, 99, 99, 99, 99, 99, 99, //
    99, 99, 99, 99, 99, 99, 99, 99,
];

/// DQT payload order (zigzag) -> raster index. JPEG stores
/// quantization values in zigzag scan order; the standard
/// tables above are raster order, so parsed values are mapped
/// through this permutation before comparison.
const UNZIGZAG: [usize; 64] = [
    0, 1, 8, 16, 9, 2, 3, 10, //
    17, 24, 32, 25, 18, 11, 4, 5, //
    12, 19, 26, 33, 40, 48, 41, 34, //
    27, 20, 13, 6, 7, 14, 21, 28, //
    35, 42, 49, 56, 57, 50, 43, 36, //
    29, 22, 15, 23, 30, 37, 44, 51, //
    58, 59, 52, 45, 38, 31, 39, 46, //
    53, 60, 61, 54, 47, 55, 62, 63,
];

/// Estimated JPEG source quality from q-table distance.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct JpegSourceQuality {
    /// Nearest IJG/libjpeg quality, 1..=100.
    pub estimated_quality: u8,
    /// Mean squared log-ratio distance to that quality's
    /// standard tables. Zero means the source tables are
    /// exactly the standard tables at `estimated_quality`;
    /// custom-table encoders (mozjpeg and friends) land near
    /// their nominal quality with a small non-zero distance.
    pub distance: f64,
}

/// The encode settings stored for the quality report
/// (quality policy §5: `output.jpeg_quality`,
/// `encode.color_mode`, `encode.estimated_source_q`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JpegEncodeReport {
    /// Estimated source quality, when the source DQT tables
    /// could be read.
    pub estimated_source_q: Option<u8>,
    /// Target quality actually encoded at (the ladder result).
    pub jpeg_quality: u8,
    /// Chroma mode spelling for the report (`"444"`).
    pub color_mode: &'static str,
    /// The validated policy settings used.
    pub settings: EncodeSettings,
    /// Output width in pixels (identical to the input).
    pub width: u32,
    /// Output height in pixels (identical to the input).
    pub height: u32,
    /// Source byte length, for the size-ratio record.
    pub source_bytes: usize,
    /// Output byte length, for the size-ratio record.
    pub output_bytes: usize,
}

impl JpegEncodeReport {
    /// One-line settings summary for logs and the report.
    pub fn summary(&self) -> String {
        match self.estimated_source_q {
            Some(q) => format!("{} (estimated_source_q {q})", self.settings.summary()),
            None => format!("{} (estimated_source_q unknown)", self.settings.summary()),
        }
    }
}

/// A re-encoded JPEG plus the settings report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncodedJpeg {
    /// The encoded JPEG bytes (SOI..EOI).
    pub bytes: Vec<u8>,
    /// Settings used, for the quality report.
    pub report: JpegEncodeReport,
}

/// Why the JPEG path refused or failed. Fail-closed: an
/// unsupported colour type is never silently converted or
/// downsampled to make the encode succeed.
#[derive(Debug, thiserror::Error)]
pub enum JpegEncodeError {
    /// The encode policy rejected the settings.
    #[error(transparent)]
    Policy(#[from] EncodePolicyError),
    /// Source bytes do not start with the JPEG SOI marker.
    #[error("source is not a JPEG (missing SOI marker)")]
    NotJpeg,
    /// A marker segment runs past the end of the source.
    #[error("truncated JPEG segment at offset {offset}")]
    Truncated {
        /// Byte offset where the segment started.
        offset: usize,
    },
    /// A segment length field is impossible (< 2).
    #[error("invalid JPEG segment length {length} for marker 0x{marker:02x}")]
    InvalidSegmentLength {
        /// The marker byte after 0xFF.
        marker: u8,
        /// The declared segment length.
        length: usize,
    },
    /// No DQT segment before SOS/EOI: quality cannot be
    /// estimated from tables that are not there.
    #[error("JPEG has no quantization tables (DQT) before the scan")]
    MissingQuantizationTables,
    /// A DQT table header is malformed.
    #[error("invalid JPEG quantization table id {id} precision {precision}")]
    InvalidQuantizationTable {
        /// Table identifier (only 0..=3 exist).
        id: u8,
        /// Precision nibble (0 = 8-bit, 1 = 16-bit).
        precision: u8,
    },
    /// The image colour type cannot be JPEG-encoded without
    /// losing alpha or bit depth.
    #[error("JPEG encode does not accept {color:?} without lossy conversion")]
    UnsupportedColorType {
        /// The refused colour type.
        color: ColorType,
    },
    /// Zero or > 65535 dimensions (JPEG frame header limit).
    #[error("invalid JPEG dimensions {width}x{height}")]
    InvalidDimensions {
        /// Image width.
        width: u32,
        /// Image height.
        height: u32,
    },
    /// The underlying encoder failed.
    #[error("JPEG encode failed: {0}")]
    Image(#[from] image::ImageError),
}

/// The JPEG quality ladder: never below the FR-Q-03 floor,
/// never below the estimated source quality. A q92 source
/// re-encodes at q95; a q98 source stays q98; unknown source
/// quality uses the floor.
pub fn jpeg_target_quality(estimated_source_q: Option<u8>) -> u8 {
    estimated_source_q
        .unwrap_or(JPEG_MIN_QUALITY)
        .clamp(JPEG_MIN_QUALITY, MAX_QUALITY)
}

/// Estimate a JPEG's source quality from its DQT tables.
///
/// Parses marker segments up to SOS, collects the quantization
/// tables (8-bit and 16-bit precision, several tables per DQT
/// segment, last definition wins), then scores every candidate
/// quality 1..=100 by mean squared log-ratio distance between
/// the source tables (id 0 = luma, id 1 = chroma) and the
/// IJG standard tables scaled by the libjpeg formula. The
/// nearest candidate wins; exact standard tables score 0.
pub fn estimate_jpeg_source_quality(source: &[u8]) -> Result<JpegSourceQuality, JpegEncodeError> {
    let tables = parse_quantization_tables(source)?;
    let mut best: Option<JpegSourceQuality> = None;
    for quality in 1..=MAX_QUALITY {
        let mut sum = 0.0f64;
        let mut count = 0usize;
        for (id, standard) in [(0usize, &STD_LUMA_QTABLE), (1, &STD_CHROMA_QTABLE)] {
            if let Some(actual) = &tables[id] {
                for (a, b) in actual.iter().zip(standard.iter()) {
                    let candidate = scaled_qvalue(*b, quality);
                    let ratio = f64::from(*a) / f64::from(candidate);
                    sum += ratio.ln().powi(2);
                    count += 1;
                }
            }
        }
        if count == 0 {
            return Err(JpegEncodeError::MissingQuantizationTables);
        }
        let distance = sum / count as f64;
        if best.is_none_or(|b| distance < b.distance) {
            best = Some(JpegSourceQuality {
                estimated_quality: quality,
                distance,
            });
        }
    }
    // The loop always runs (1..=100) and count > 0 was checked.
    Ok(best.expect("candidate loop always sets best"))
}

/// Re-encode `image` as JPEG, choosing the target quality
/// from the source bytes' estimated quality (the ladder).
///
/// Only `Luma8` and `Rgb8` are accepted — the shapes a JPEG
/// source decodes to. Alpha and 16-bit images fail closed
/// instead of being silently converted. Output dimensions
/// are identical to the input; chroma is 4:4:4 (every
/// component sampling factor 1x1).
pub fn encode_jpeg(image: &DynamicImage, source: &[u8]) -> Result<EncodedJpeg, JpegEncodeError> {
    let estimated = estimate_jpeg_source_quality(source)?.estimated_quality;
    encode_jpeg_with_estimated_quality(image, Some(estimated), source.len())
}

/// Re-encode `image` as JPEG at the ladder target for an
/// already-estimated (or unknown) source quality.
pub fn encode_jpeg_with_estimated_quality(
    image: &DynamicImage,
    estimated_source_q: Option<u8>,
    source_bytes: usize,
) -> Result<EncodedJpeg, JpegEncodeError> {
    let (width, height) = (image.width(), image.height());
    if width == 0 || height == 0 || width > u32::from(u16::MAX) || height > u32::from(u16::MAX) {
        return Err(JpegEncodeError::InvalidDimensions { width, height });
    }
    let target = jpeg_target_quality(estimated_source_q);
    let settings = EncodeSettings::jpeg(target)?;
    let mut out = Cursor::new(Vec::new());
    let mut encoder = JpegEncoder::new_with_quality(&mut out, target);
    match image {
        DynamicImage::ImageLuma8(gray) => encoder.encode_image(gray)?,
        DynamicImage::ImageRgb8(rgb) => encoder.encode_image(rgb)?,
        other => {
            return Err(JpegEncodeError::UnsupportedColorType {
                color: other.color(),
            });
        }
    }
    let bytes = out.into_inner();
    Ok(EncodedJpeg {
        report: JpegEncodeReport {
            estimated_source_q,
            jpeg_quality: target,
            color_mode: ChromaSubsampling::FourFourFour.report_name(),
            settings,
            width,
            height,
            source_bytes,
            output_bytes: bytes.len(),
        },
        bytes,
    })
}

/// libjpeg quality scaling for one standard-table value.
fn scaled_qvalue(base: u16, quality: u8) -> u16 {
    let quality = u32::from(quality.clamp(1, 100));
    let scale = if quality < 50 {
        5000 / quality
    } else {
        200 - quality * 2
    };
    ((u32::from(base) * scale + 50) / 100).clamp(1, 255) as u16
}

/// Collect DQT tables (raster order) by table id, scanning
/// marker segments until SOS or EOI.
fn parse_quantization_tables(source: &[u8]) -> Result<[Option<[u16; 64]>; 4], JpegEncodeError> {
    if source.len() < 2 || source[0] != 0xFF || source[1] != 0xD8 {
        return Err(JpegEncodeError::NotJpeg);
    }
    let mut tables: [Option<[u16; 64]>; 4] = [None; 4];
    let mut offset = 2usize;
    loop {
        // Markers are 0xFF-prefixed; encoders may pad with
        // extra 0xFF fill bytes before the marker code.
        if offset >= source.len() {
            return Err(JpegEncodeError::Truncated { offset });
        }
        if source[offset] != 0xFF {
            return Err(JpegEncodeError::Truncated { offset });
        }
        while offset < source.len() && source[offset] == 0xFF {
            offset += 1;
        }
        if offset >= source.len() {
            return Err(JpegEncodeError::Truncated { offset });
        }
        let marker = source[offset];
        offset += 1;
        match marker {
            // EOI or SOS: header data ends here.
            0xD9 | 0xDA => break,
            // Standalone markers carry no segment: TEM, RST0-7.
            0x01 | 0xD0..=0xD7 => continue,
            0x00 => return Err(JpegEncodeError::Truncated { offset }),
            _ => {}
        }
        if offset + 2 > source.len() {
            return Err(JpegEncodeError::Truncated { offset });
        }
        let length = usize::from(u16::from_be_bytes([source[offset], source[offset + 1]]));
        if length < 2 {
            return Err(JpegEncodeError::InvalidSegmentLength { marker, length });
        }
        if offset + length > source.len() {
            return Err(JpegEncodeError::Truncated { offset });
        }
        let payload = &source[offset + 2..offset + length];
        if marker == 0xDB {
            parse_dqt_payload(payload, &mut tables)?;
        }
        offset += length;
    }
    if tables[0].is_none() && tables[1].is_none() {
        return Err(JpegEncodeError::MissingQuantizationTables);
    }
    Ok(tables)
}

/// Parse one DQT segment payload: one or more tables, each
/// headed by a precision/id byte.
fn parse_dqt_payload(
    payload: &[u8],
    tables: &mut [Option<[u16; 64]>; 4],
) -> Result<(), JpegEncodeError> {
    let mut rest = payload;
    while !rest.is_empty() {
        let header = rest[0];
        let precision = header >> 4;
        let id = header & 0x0F;
        if id > 3 || precision > 1 {
            return Err(JpegEncodeError::InvalidQuantizationTable { id, precision });
        }
        let value_bytes = if precision == 0 { 64 } else { 128 };
        if rest.len() < 1 + value_bytes {
            return Err(JpegEncodeError::Truncated { offset: 0 });
        }
        let mut table = [0u16; 64];
        for (zigzag_index, &raster_index) in UNZIGZAG.iter().enumerate() {
            table[raster_index] = if precision == 0 {
                u16::from(rest[1 + zigzag_index])
            } else {
                u16::from_be_bytes([rest[1 + zigzag_index * 2], rest[2 + zigzag_index * 2]])
            };
        }
        tables[usize::from(id)] = Some(table);
        rest = &rest[1 + value_bytes..];
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL_KINDS: [MediaKind; 8] = [
        MediaKind::Png,
        MediaKind::Jpeg,
        MediaKind::WebP,
        MediaKind::Tiff,
        MediaKind::Mp4,
        MediaKind::Mkv,
        MediaKind::Webm,
        MediaKind::Avif,
    ];

    #[test]
    fn policy_table_matches_fr_q_03() {
        // The AC: the whole table, one row per sniffed kind.
        let cases: [(
            MediaKind,
            SourceTraits,
            Result<EncodeSettings, EncodePolicyError>,
        ); 8] = [
            (
                MediaKind::Png,
                SourceTraits::default(),
                Ok(EncodeSettings::PngLossless { bit_depth: 8 }),
            ),
            (
                MediaKind::Jpeg,
                SourceTraits::default(),
                Ok(EncodeSettings::Jpeg {
                    quality: 95,
                    chroma: ChromaSubsampling::FourFourFour,
                }),
            ),
            (
                MediaKind::WebP,
                SourceTraits::default(),
                Ok(EncodeSettings::WebpLossy { quality: 90 }),
            ),
            (
                MediaKind::Tiff,
                SourceTraits::default(),
                Ok(EncodeSettings::TiffLossless { bit_depth: 8 }),
            ),
            (
                MediaKind::Mp4,
                SourceTraits::default(),
                Ok(EncodeSettings::Video {
                    crf: 16,
                    preset: VideoPreset::Slow,
                    audio: AudioPolicy::StreamCopy,
                }),
            ),
            (
                MediaKind::Mkv,
                SourceTraits::default(),
                Ok(EncodeSettings::Video {
                    crf: 16,
                    preset: VideoPreset::Slow,
                    audio: AudioPolicy::StreamCopy,
                }),
            ),
            (
                MediaKind::Webm,
                SourceTraits::default(),
                Ok(EncodeSettings::Video {
                    crf: 16,
                    preset: VideoPreset::Slow,
                    audio: AudioPolicy::StreamCopy,
                }),
            ),
            (
                MediaKind::Avif,
                SourceTraits::default(),
                Err(EncodePolicyError::Deferred {
                    kind: MediaKind::Avif,
                    ticket: "P2-062",
                }),
            ),
        ];
        for (kind, traits, expected) in cases {
            let got = encode_policy(kind, traits).map(|p| p.settings);
            assert_eq!(got, expected, "policy row for {kind:?}");
        }
    }

    #[test]
    fn output_format_always_equals_source() {
        for kind in ALL_KINDS {
            if let Ok(policy) = encode_policy(kind, SourceTraits::default()) {
                assert_eq!(policy.source, kind);
                assert_eq!(policy.output, kind, "format preserved for {kind:?}");
                policy.validate().expect("built policy validates");
            }
        }
    }

    #[test]
    fn lossless_webp_source_stays_lossless() {
        let traits = SourceTraits {
            lossless: true,
            bit_depth: 8,
        };
        let policy = encode_policy(MediaKind::WebP, traits).unwrap();
        assert_eq!(policy.settings, EncodeSettings::WebpLossless);
    }

    #[test]
    fn png_and_tiff_preserve_16_bit() {
        let traits = SourceTraits {
            lossless: true,
            bit_depth: 16,
        };
        assert_eq!(
            encode_policy(MediaKind::Png, traits).unwrap().settings,
            EncodeSettings::PngLossless { bit_depth: 16 }
        );
        assert_eq!(
            encode_policy(MediaKind::Tiff, traits).unwrap().settings,
            EncodeSettings::TiffLossless { bit_depth: 16 }
        );
    }

    #[test]
    fn invalid_bit_depth_rejected() {
        let traits = SourceTraits {
            lossless: true,
            bit_depth: 12,
        };
        assert_eq!(
            encode_policy(MediaKind::Png, traits),
            Err(EncodePolicyError::InvalidBitDepth {
                format: "png",
                bit_depth: 12
            })
        );
        assert!(matches!(
            encode_policy(MediaKind::Tiff, traits),
            Err(EncodePolicyError::InvalidBitDepth { .. })
        ));
    }

    #[test]
    fn constructors_reject_below_floor() {
        // One step below each FR-Q-03 floor must fail closed;
        // the floor itself and above must pass (P2-060 ladder).
        assert!(matches!(
            EncodeSettings::jpeg(94),
            Err(EncodePolicyError::BelowFloor { .. })
        ));
        assert!(EncodeSettings::jpeg(95).is_ok());
        assert!(EncodeSettings::jpeg(100).is_ok());
        assert!(matches!(
            EncodeSettings::webp_lossy(89),
            Err(EncodePolicyError::BelowFloor { .. })
        ));
        assert!(EncodeSettings::webp_lossy(90).is_ok());
        assert!(matches!(
            EncodeSettings::video(17),
            Err(EncodePolicyError::BelowFloor { .. })
        ));
        assert!(EncodeSettings::video(16).is_ok());
        assert!(EncodeSettings::video(0).is_ok());
    }

    #[test]
    fn constructors_reject_off_scale() {
        assert_eq!(
            EncodeSettings::jpeg(101),
            Err(EncodePolicyError::InvalidQuality {
                format: "jpeg",
                quality: 101
            })
        );
        assert!(matches!(
            EncodeSettings::webp_lossy(255),
            Err(EncodePolicyError::InvalidQuality { .. })
        ));
        assert_eq!(
            EncodeSettings::video(52),
            Err(EncodePolicyError::InvalidCrf { crf: 52 })
        );
    }

    #[test]
    fn hand_built_below_floor_policy_fails_validate() {
        // Fields are public for the report; validate() is the
        // gate that keeps a hand-built policy honest.
        let policy = EncodePolicy {
            source: MediaKind::Jpeg,
            output: MediaKind::Jpeg,
            settings: EncodeSettings::Jpeg {
                quality: 80,
                chroma: ChromaSubsampling::FourFourFour,
            },
        };
        assert!(matches!(
            policy.validate(),
            Err(EncodePolicyError::BelowFloor { .. })
        ));
    }

    #[test]
    fn format_swap_fails_validate() {
        let policy = EncodePolicy {
            source: MediaKind::Png,
            output: MediaKind::Jpeg,
            settings: EncodeSettings::jpeg(95).unwrap(),
        };
        assert_eq!(
            policy.validate(),
            Err(EncodePolicyError::FormatSwap {
                source_kind: MediaKind::Png,
                output_kind: MediaKind::Jpeg
            })
        );
    }

    #[test]
    fn policy_is_deterministic() {
        for kind in ALL_KINDS {
            let a = encode_policy(kind, SourceTraits::default());
            let b = encode_policy(kind, SourceTraits::default());
            assert_eq!(a, b, "double-call equality for {kind:?}");
        }
    }

    #[test]
    fn summaries_name_the_settings_for_the_report() {
        assert_eq!(
            encode_policy(MediaKind::Jpeg, SourceTraits::default())
                .unwrap()
                .settings
                .summary(),
            "jpeg q95 444"
        );
        assert_eq!(
            encode_policy(
                MediaKind::Png,
                SourceTraits {
                    lossless: true,
                    bit_depth: 16
                }
            )
            .unwrap()
            .settings
            .summary(),
            "png lossless 16-bit"
        );
        assert_eq!(
            encode_policy(MediaKind::WebP, SourceTraits::default())
                .unwrap()
                .settings
                .summary(),
            "webp q90"
        );
        assert_eq!(
            encode_policy(MediaKind::Mp4, SourceTraits::default())
                .unwrap()
                .settings
                .summary(),
            "video h264 crf16 preset slow yuv420p audio copy"
        );
    }

    // ---- P2-060 JPEG encoder path ----

    fn gradient_rgb_image() -> DynamicImage {
        DynamicImage::ImageRgb8(image::ImageBuffer::from_fn(48, 32, |x, y| {
            image::Rgb([
                ((x * 5 + y * 3) % 256) as u8,
                ((x * 2 + y * 7) % 256) as u8,
                ((x + y * 11) % 256) as u8,
            ])
        }))
    }

    fn jpeg_at_quality(quality: u8) -> Vec<u8> {
        let image = gradient_rgb_image();
        let DynamicImage::ImageRgb8(rgb) = &image else {
            unreachable!("gradient is rgb8")
        };
        let mut out = Cursor::new(Vec::new());
        JpegEncoder::new_with_quality(&mut out, quality)
            .encode_image(rgb)
            .expect("test jpeg encodes");
        out.into_inner()
    }

    /// Component sampling bytes from the first SOF segment.
    fn sof_sampling(bytes: &[u8]) -> Vec<u8> {
        let mut offset = 2usize;
        loop {
            assert_eq!(bytes[offset], 0xFF, "marker prefix at {offset}");
            let marker = bytes[offset + 1];
            offset += 2;
            if marker == 0xDA || marker == 0xD9 {
                panic!("no SOF before scan/end");
            }
            let length = usize::from(u16::from_be_bytes([bytes[offset], bytes[offset + 1]]));
            let payload = &bytes[offset + 2..offset + length];
            if matches!(marker, 0xC0..=0xCF) && !matches!(marker, 0xC4 | 0xC8 | 0xCC) {
                let components = usize::from(payload[5]);
                return (0..components).map(|i| payload[6 + i * 3 + 1]).collect();
            }
            offset += length;
        }
    }

    #[test]
    fn estimated_source_q_exact_for_standard_tables() {
        // The AC: q-table distance recovers the encoded quality
        // exactly when the source used the standard tables.
        for quality in [50u8, 75, 85, 90, 92, 95, 98, 100] {
            let estimate =
                estimate_jpeg_source_quality(&jpeg_at_quality(quality)).expect("estimate succeeds");
            assert_eq!(estimate.estimated_quality, quality, "q{quality}");
            assert_eq!(estimate.distance, 0.0, "exact tables at q{quality}");
        }
    }

    #[test]
    fn estimated_source_q_on_committed_fixtures() {
        // Pillow/libjpeg fixtures: tier JPEGs are q90, the ICC
        // fixture is q95 (intake.rs records both).
        let tier = std::fs::read(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../fixtures/images/img-512-jpg-clean.jpg"),
        )
        .expect("tier fixture readable");
        assert_eq!(
            estimate_jpeg_source_quality(&tier)
                .expect("tier estimate")
                .estimated_quality,
            90
        );
        let icc = include_bytes!("../tests/fixtures/icc/jpeg-srgb.jpg");
        assert_eq!(
            estimate_jpeg_source_quality(icc)
                .expect("icc estimate")
                .estimated_quality,
            95
        );
    }

    #[test]
    fn jpeg_ladder_never_below_floor_or_source() {
        assert_eq!(jpeg_target_quality(None), 95);
        assert_eq!(jpeg_target_quality(Some(50)), 95);
        assert_eq!(jpeg_target_quality(Some(92)), 95);
        assert_eq!(jpeg_target_quality(Some(95)), 95);
        assert_eq!(jpeg_target_quality(Some(98)), 98);
        assert_eq!(jpeg_target_quality(Some(100)), 100);
    }

    #[test]
    fn encode_jpeg_reports_settings_and_keeps_444() {
        let source = jpeg_at_quality(90);
        let encoded = encode_jpeg(&gradient_rgb_image(), &source).expect("encode succeeds");
        assert_eq!(encoded.report.estimated_source_q, Some(90));
        assert_eq!(encoded.report.jpeg_quality, 95);
        assert_eq!(encoded.report.color_mode, "444");
        assert_eq!(encoded.report.width, 48);
        assert_eq!(encoded.report.height, 32);
        assert_eq!(encoded.report.source_bytes, source.len());
        assert_eq!(encoded.report.output_bytes, encoded.bytes.len());
        assert_eq!(
            encoded.report.summary(),
            "jpeg q95 444 (estimated_source_q 90)"
        );
        // 4:4:4 on the wire: every component samples 1x1.
        assert_eq!(sof_sampling(&encoded.bytes), vec![0x11, 0x11, 0x11]);
        let decoded =
            crate::intake::decode_image(&encoded.bytes, MediaKind::Jpeg).expect("output decodes");
        assert_eq!((decoded.width(), decoded.height()), (48, 32));
        // The output's own tables estimate back to the target.
        assert_eq!(
            estimate_jpeg_source_quality(&encoded.bytes)
                .expect("output estimate")
                .estimated_quality,
            95
        );
    }

    #[test]
    fn encode_jpeg_high_quality_source_stays_high() {
        let source = jpeg_at_quality(98);
        let encoded = encode_jpeg(&gradient_rgb_image(), &source).expect("encode succeeds");
        assert_eq!(encoded.report.estimated_source_q, Some(98));
        assert_eq!(encoded.report.jpeg_quality, 98);
    }

    #[test]
    fn encode_jpeg_grayscale_stays_single_component() {
        let gray = DynamicImage::ImageLuma8(image::ImageBuffer::from_fn(24, 16, |x, y| {
            image::Luma([((x * 9 + y * 4) % 256) as u8])
        }));
        let encoded = encode_jpeg(&gray, &jpeg_at_quality(85)).expect("gray encodes");
        assert_eq!(sof_sampling(&encoded.bytes), vec![0x11]);
        assert_eq!(encoded.report.jpeg_quality, 95);
    }

    #[test]
    fn encode_jpeg_is_deterministic() {
        let source = jpeg_at_quality(92);
        let a = encode_jpeg(&gradient_rgb_image(), &source).expect("first encode");
        let b = encode_jpeg(&gradient_rgb_image(), &source).expect("second encode");
        assert_eq!(a.bytes, b.bytes);
        assert_eq!(a.report, b.report);
    }

    #[test]
    fn estimate_handles_16_bit_and_multi_table_dqt() {
        // Synthetic header: one DQT segment carrying both
        // tables at 16-bit precision, scaled for q90.
        let mut payload = Vec::new();
        for (id, standard) in [(0u8, &STD_LUMA_QTABLE), (1, &STD_CHROMA_QTABLE)] {
            payload.push(0x10 | id);
            for &raster in &UNZIGZAG {
                payload.extend_from_slice(&scaled_qvalue(standard[raster], 90).to_be_bytes());
            }
        }
        let mut bytes = vec![0xFF, 0xD8, 0xFF, 0xDB];
        bytes.extend_from_slice(&((payload.len() + 2) as u16).to_be_bytes());
        bytes.extend_from_slice(&payload);
        bytes.extend_from_slice(&[0xFF, 0xD9]);
        let estimate = estimate_jpeg_source_quality(&bytes).expect("16-bit DQT parses");
        assert_eq!(estimate.estimated_quality, 90);
        assert_eq!(estimate.distance, 0.0);
    }

    #[test]
    fn jpeg_path_fails_closed() {
        let source = jpeg_at_quality(90);
        // Alpha and 16-bit would need lossy conversion.
        let rgba = DynamicImage::ImageRgba8(image::ImageBuffer::from_pixel(
            4,
            4,
            image::Rgba([10, 20, 30, 255]),
        ));
        assert!(matches!(
            encode_jpeg(&rgba, &source),
            Err(JpegEncodeError::UnsupportedColorType { .. })
        ));
        let rgb16 = DynamicImage::ImageRgb16(image::ImageBuffer::from_pixel(
            4,
            4,
            image::Rgb([1000, 2000, 3000]),
        ));
        assert!(matches!(
            encode_jpeg(&rgb16, &source),
            Err(JpegEncodeError::UnsupportedColorType { .. })
        ));
        // Not a JPEG, truncated JPEG, and JPEG without DQT.
        assert!(matches!(
            estimate_jpeg_source_quality(b"not a jpeg"),
            Err(JpegEncodeError::NotJpeg)
        ));
        assert!(matches!(
            estimate_jpeg_source_quality(&source[..10]),
            Err(JpegEncodeError::Truncated { .. })
        ));
        assert!(matches!(
            estimate_jpeg_source_quality(&[0xFF, 0xD8, 0xFF, 0xD9]),
            Err(JpegEncodeError::MissingQuantizationTables)
        ));
    }
}
