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

use detag_core::media::MediaKind;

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
}
