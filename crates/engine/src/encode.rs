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
//! - AVIF: q >= 90 at ravif speed 8, behind the `avif` cargo
//!   feature (ADR-0124 — speed 8 matched speed 6's size at
//!   half the encode time in the probe; speed 10 was 59%
//!   larger). Without the feature the policy fails closed
//!   with [`EncodePolicyError::FeatureDisabled`], the same
//!   gate intake puts on AVIF decode (ADR-0071).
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
//!
//! P2-069 (ADR-0131) adds the corrupted-output guard:
//! [`verify_encoded_output`] re-sniffs the finished bytes,
//! force-decodes them through intake as the intended kind,
//! and proves the dimensions before any encoder returns
//! success — a mismatch is PF-4006 and the bad bytes are
//! never delivered. Every image encoder path runs it last;
//! the E2.8 facade re-runs it at delivery as defense in
//! depth (bytes could corrupt between encode and upload).
//!
//! P2-066 (ADR-0128) adds output naming/keys: ADR-0011
//! storage keys (no PII, validated segments), content-type
//! from the sniffed kind, and a download filename mirroring
//! the input stem + suffix.
//!
//! P2-062 (ADR-0124) adds the WebP/AVIF paths and the format
//! matrix doc (`docs/format-matrix.md`). The `image` crate's
//! WebP encoder is lossless-only (VP8L; lossy needs libwebp),
//! so [`encode_webp`] writes lossless for BOTH source kinds:
//! a lossy source's q >= 90 floor (FR-Q-03) is exceeded, not
//! merely met — pixels round-trip bit-exact — at a size cost
//! the P2-067 bench measures. No libwebp native dependency
//! enters v1 for a smaller file. [`encode_avif`] exists only
//! under the `avif` feature; without it, it fails closed.
//!
//! P2-064 (ADR-0126) adds the EXIF/XMP strip policy
//! (NFR-43, ADR-0006): [`MetadataPolicy::Strip`] is the
//! default — encoders write from pixels, so no EXIF/XMP is
//! emitted, and the output container is scanned post-encode
//! to prove it (a leak is PF-4006, bytes never returned).
//! The per-job override [`MetadataPolicy::KeepExif`] embeds
//! the source EXIF blob verbatim; it is documented risky
//! (GPS/camera/software leak, orientation double-rotate —
//! orientation is already applied into pixels, P2-005) and
//! XMP is stripped even then (no encoder writes it).
//!
//! P2-061 (ADR-0123) adds the PNG lossless path: encode at the
//! source bit depth, decode the bytes back, and prove the
//! untouched (unmasked) pixels are bit-exact by hashing the
//! unmasked region of the reference and of the round-tripped
//! output. A mismatch is PF-4006 — a pipeline bug, never a
//! user-visible degradation — and the bad bytes are never
//! returned. The mask the caller passes defines "untouched":
//! pixels at or above [`PNG_MASK_THRESHOLD`] count as masked,
//! so a feathered composite (P2-049) must pass the mask dilated
//! by its feather radius, exactly the band ADR-0082 allows to
//! change.

use detag_core::media::{sniff_media, MediaKind, HEAD_SNIFF_LEN, TAIL_SNIFF_LEN};
use image::{
    codecs::{
        jpeg::{JpegEncoder, PixelDensity, PixelDensityUnit},
        png::{CompressionType, FilterType as PngFilterType, PngEncoder},
        webp::WebPEncoder,
    },
    ColorType, DynamicImage, GrayImage, ImageBuffer, ImageEncoder, Pixel,
};
use sha2::{Digest, Sha256};

/// P2-063 (ADR-0125): prove the embedded ICC blob is
/// byte-identical to the source profile by extracting it back
/// out of the encoded bytes (the P2-004 extractor) and binary
/// comparing. `Ok(())` when no profile was embedded. A
/// mismatch is PF-4006-class: the caller maps the detail into
/// its RoundtripMismatch variant and never returns the bytes.
fn verify_icc_embedded(bytes: &[u8], kind: MediaKind, icc: Option<&[u8]>) -> Result<(), String> {
    let Some(profile) = icc else { return Ok(()) };
    if profile.is_empty() {
        return Err("empty ICC profile refused".to_string());
    }
    let back = crate::icc::extract_icc(bytes, kind)
        .map_err(|e| format!("ICC extract-back failed: {e}"))?;
    if back.bytes.as_deref() == Some(profile) {
        Ok(())
    } else {
        Err(format!(
            "embedded ICC {} bytes != source {} bytes (binary compare)",
            back.len().unwrap_or(0),
            profile.len()
        ))
    }
}
/// P2-064 (ADR-0126): what happens to source EXIF/XMP on
/// encode (NFR-43, ADR-0006).
///
/// `Strip` is the default and the privacy-safe choice:
/// orientation was already applied into pixels at intake
/// (P2-005), so carrying the tag would double-rotate, and
/// GPS/camera/software fields must not leak into outputs.
/// `KeepExif` is the per-job override: the source EXIF blob
/// (raw TIFF payload — the bytes after `Exif\0\0` in a JPEG
/// APP1, the PNG eXIf / WebP EXIF chunk contents) is embedded
/// verbatim. RISKY, documented as such: it re-publishes
/// whatever the source carried (GPS, serials, software) and
/// an orientation tag in it will double-rotate in EXIF-aware
/// readers. XMP is stripped under BOTH policies — no encoder
/// here writes XMP, and the post-encode scan proves absence.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MetadataPolicy<'a> {
    /// Strip EXIF and XMP (default, NFR-43).
    #[default]
    Strip,
    /// Keep the source EXIF blob verbatim (risky override;
    /// XMP still stripped).
    KeepExif(&'a [u8]),
}

impl<'a> MetadataPolicy<'a> {
    /// True under the strip default.
    pub fn is_strip(self) -> bool {
        matches!(self, Self::Strip)
    }

    /// The EXIF blob to embed, under the override.
    pub fn exif_blob(self) -> Option<&'a [u8]> {
        match self {
            Self::Strip => None,
            Self::KeepExif(blob) => Some(blob),
        }
    }

    /// Refuse an empty override blob before encoding: an
    /// empty EXIF segment is never a deliberate keep.
    fn validate(self) -> Result<(), String> {
        if matches!(self, Self::KeepExif(blob) if blob.is_empty()) {
            return Err("empty EXIF blob refused under KeepExif".to_string());
        }
        Ok(())
    }
}

/// EXIF/XMP presence found by scanning an encoded container.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct MetadataPresence {
    /// An EXIF segment/chunk/item is present.
    pub exif: bool,
    /// An XMP segment/chunk/item is present.
    pub xmp: bool,
}

/// XMP packet header in a JPEG APP1 segment.
const XMP_JPEG_HEADER: &[u8] = b"http://ns.adobe.com/xap/1.0/\0";
/// XMP keyword in PNG text chunks.
const XMP_PNG_KEYWORD: &[u8] = b"XML:com.adobe.xmp";

/// Scan an encoded container for EXIF/XMP presence
/// (P2-064). Structured per format — segment/chunk/box
/// headers only, never a substring search over pixel data,
/// so compressed bytes that happen to contain "Exif" do
/// not false-positive. AVIF is the one heuristic: the
/// `meta` box (which holds no pixels) is searched for the
/// `Exif` item type and the XMP mime type. TIFF/video have
/// no encode path yet and fail closed.
pub fn scan_metadata_presence(bytes: &[u8], kind: MediaKind) -> Result<MetadataPresence, String> {
    match kind {
        MediaKind::Jpeg => scan_jpeg_metadata(bytes),
        MediaKind::Png => scan_png_metadata(bytes),
        MediaKind::WebP => scan_webp_metadata(bytes),
        MediaKind::Avif => scan_avif_metadata(bytes),
        other => Err(format!("no metadata scan for {other:?} (no encode path)")),
    }
}

fn scan_jpeg_metadata(bytes: &[u8]) -> Result<MetadataPresence, String> {
    if bytes.len() < 2 || bytes[0] != 0xFF || bytes[1] != 0xD8 {
        return Err("output is not a JPEG (missing SOI)".to_string());
    }
    let mut found = MetadataPresence::default();
    let mut offset = 2usize;
    loop {
        if offset >= bytes.len() || bytes[offset] != 0xFF {
            return Err(format!("truncated JPEG at offset {offset}"));
        }
        while offset < bytes.len() && bytes[offset] == 0xFF {
            offset += 1;
        }
        if offset >= bytes.len() {
            return Err("truncated JPEG marker".to_string());
        }
        let marker = bytes[offset];
        offset += 1;
        match marker {
            // SOS: entropy data follows; header scan ends.
            // EOI: done.
            0xDA | 0xD9 => break,
            0x01 | 0xD0..=0xD7 => continue,
            0x00 => return Err(format!("invalid JPEG marker at offset {offset}")),
            _ => {}
        }
        if offset + 2 > bytes.len() {
            return Err(format!("truncated JPEG segment at offset {offset}"));
        }
        let length = usize::from(u16::from_be_bytes([bytes[offset], bytes[offset + 1]]));
        if length < 2 || offset + length > bytes.len() {
            return Err(format!("invalid JPEG segment length {length}"));
        }
        let payload = &bytes[offset + 2..offset + length];
        if marker == 0xE1 {
            // APP1: EXIF or XMP (or other namespaces we do
            // not emit and do not flag).
            if payload.starts_with(b"Exif\0\0") {
                found.exif = true;
            } else if payload.starts_with(XMP_JPEG_HEADER) {
                found.xmp = true;
            }
        }
        offset += length;
    }
    Ok(found)
}

fn scan_png_metadata(bytes: &[u8]) -> Result<MetadataPresence, String> {
    const SIGNATURE: &[u8] = b"\x89PNG\r\n\x1a\n";
    if !bytes.starts_with(SIGNATURE) {
        return Err("output is not a PNG (missing signature)".to_string());
    }
    let mut found = MetadataPresence::default();
    let mut offset = SIGNATURE.len();
    loop {
        if offset + 8 > bytes.len() {
            return Err(format!("truncated PNG chunk at offset {offset}"));
        }
        let length = u32::from_be_bytes([
            bytes[offset],
            bytes[offset + 1],
            bytes[offset + 2],
            bytes[offset + 3],
        ]) as usize;
        let chunk_type = &bytes[offset + 4..offset + 8];
        let data_start = offset + 8;
        if data_start + length + 4 > bytes.len() {
            return Err(format!("truncated PNG chunk at offset {offset}"));
        }
        let data = &bytes[data_start..data_start + length];
        match chunk_type {
            b"eXIf" => found.exif = true,
            b"iTXt" | b"tEXt" | b"zTXt" => {
                let keyword_end = data.iter().position(|&b| b == 0).unwrap_or(data.len());
                if &data[..keyword_end] == XMP_PNG_KEYWORD {
                    found.xmp = true;
                }
            }
            b"IEND" => break,
            _ => {}
        }
        offset = data_start + length + 4; // data + CRC
    }
    Ok(found)
}

fn scan_webp_metadata(bytes: &[u8]) -> Result<MetadataPresence, String> {
    if bytes.len() < 12 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WEBP" {
        return Err("output is not a WebP (missing RIFF/WEBP)".to_string());
    }
    let mut found = MetadataPresence::default();
    let mut offset = 12usize;
    while offset + 8 <= bytes.len() {
        let chunk_type = &bytes[offset..offset + 4];
        let length = u32::from_le_bytes([
            bytes[offset + 4],
            bytes[offset + 5],
            bytes[offset + 6],
            bytes[offset + 7],
        ]) as usize;
        match chunk_type {
            b"EXIF" => found.exif = true,
            b"XMP " => found.xmp = true,
            _ => {}
        }
        // Chunks are padded to even sizes.
        offset += 8 + length + (length % 2);
    }
    Ok(found)
}

fn scan_avif_metadata(bytes: &[u8]) -> Result<MetadataPresence, String> {
    let mut found = MetadataPresence::default();
    let mut offset = 0usize;
    let mut saw_ftyp = false;
    while offset + 8 <= bytes.len() {
        let size32 = u32::from_be_bytes([
            bytes[offset],
            bytes[offset + 1],
            bytes[offset + 2],
            bytes[offset + 3],
        ]);
        let box_type = &bytes[offset + 4..offset + 8];
        let (header, size) = match size32 {
            1 => {
                if offset + 16 > bytes.len() {
                    return Err(format!("truncated AVIF box at offset {offset}"));
                }
                let large = u64::from_be_bytes([
                    bytes[offset + 8],
                    bytes[offset + 9],
                    bytes[offset + 10],
                    bytes[offset + 11],
                    bytes[offset + 12],
                    bytes[offset + 13],
                    bytes[offset + 14],
                    bytes[offset + 15],
                ]);
                (16usize, large as usize)
            }
            0 => (8usize, bytes.len() - offset),
            n => (8usize, n as usize),
        };
        if size < header || offset + size > bytes.len() {
            return Err(format!("invalid AVIF box size {size} at offset {offset}"));
        }
        let payload = &bytes[offset + header..offset + size];
        match box_type {
            b"ftyp" => saw_ftyp = true,
            b"meta" => {
                // meta holds item declarations, no pixels:
                // the Exif item type and the XMP mime type
                // appear verbatim when present.
                if payload.windows(4).any(|w| w == b"Exif") {
                    found.exif = true;
                }
                if payload
                    .windows(b"application/rdf+xml".len())
                    .any(|w| w == b"application/rdf+xml")
                {
                    found.xmp = true;
                }
            }
            _ => {}
        }
        offset += size;
    }
    if !saw_ftyp {
        return Err("output is not an AVIF (missing ftyp)".to_string());
    }
    Ok(found)
}

/// Prove the encoded bytes honour the metadata policy
/// (P2-064). Strip: no EXIF, no XMP by container scan, and
/// the intake EXIF parser (P2-003) finds an empty summary —
/// a parse error means a malformed EXIF segment is present,
/// which is a leak, not a pass. KeepExif: EXIF present,
/// XMP still absent. Any violation is PF-4006-class: the
/// caller maps the detail into its mismatch variant and
/// never returns the bytes.
fn verify_metadata_policy(
    bytes: &[u8],
    kind: MediaKind,
    policy: MetadataPolicy<'_>,
) -> Result<(), String> {
    let presence = scan_metadata_presence(bytes, kind)?;
    if presence.xmp {
        return Err("XMP present in output (stripped under every policy)".to_string());
    }
    match policy {
        MetadataPolicy::Strip => {
            if presence.exif {
                return Err("EXIF present in output under strip policy".to_string());
            }
            match crate::exif::parse_exif(bytes, kind) {
                Ok(summary) if summary.is_empty() => Ok(()),
                Ok(_) => Err("EXIF summary non-empty under strip policy".to_string()),
                Err(e) => Err(format!("EXIF parse on output failed under strip: {e}")),
            }
        }
        MetadataPolicy::KeepExif(blob) => {
            if blob.is_empty() {
                return Err("empty EXIF blob refused under KeepExif".to_string());
            }
            if presence.exif {
                Ok(())
            } else {
                Err("EXIF missing in output under KeepExif override".to_string())
            }
        }
    }
}

/// Output resolution in dots per inch (P2-065, ADR-0127).
/// Horizontal and vertical densities are kept separate so a
/// non-square-pixel source keeps its pixel aspect; the image
/// dimensions (and therefore the display aspect) never
/// change on encode. Both axes must be non-zero — a zero
/// density is not a resolution, it is a corrupt header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Dpi {
    /// Horizontal density, dots per inch.
    pub x: u16,
    /// Vertical density, dots per inch.
    pub y: u16,
}

impl Dpi {
    /// Square-pixel density (`72`, `300`, ...).
    pub fn square(dpi: u16) -> Result<Self, String> {
        Self::new(dpi, dpi)
    }

    /// Per-axis density; zero on either axis is refused.
    pub fn new(x: u16, y: u16) -> Result<Self, String> {
        if x == 0 || y == 0 {
            return Err(format!("zero DPI refused (x={x}, y={y})"));
        }
        Ok(Self { x, y })
    }
}

/// Read the resolution a container declares (P2-065).
/// JPEG: JFIF APP0 density (unit 1 = dpi, unit 2 = dots/cm
/// converted; unit 0 is pixel-aspect only, no resolution).
/// PNG: pHYs chunk (unit 1 = pixels/metre converted;
/// unit 0 is aspect only). WebP and AVIF have no DPI
/// carrier outside EXIF (stripped by default, P2-064), so
/// they honestly report `None` — DPI preservation is
/// "where supported" and these formats do not support it.
/// TIFF/video have no encode path yet and fail closed.
pub fn extract_dpi(bytes: &[u8], kind: MediaKind) -> Result<Option<Dpi>, String> {
    match kind {
        MediaKind::Jpeg => extract_jpeg_dpi(bytes),
        MediaKind::Png => extract_png_dpi(bytes),
        MediaKind::WebP | MediaKind::Avif => Ok(None),
        other => Err(format!("no DPI extraction for {other:?} (no encode path)")),
    }
}

fn extract_jpeg_dpi(bytes: &[u8]) -> Result<Option<Dpi>, String> {
    if bytes.len() < 2 || bytes[0] != 0xFF || bytes[1] != 0xD8 {
        return Err("output is not a JPEG (missing SOI)".to_string());
    }
    let mut offset = 2usize;
    loop {
        if offset >= bytes.len() || bytes[offset] != 0xFF {
            return Err(format!("truncated JPEG at offset {offset}"));
        }
        while offset < bytes.len() && bytes[offset] == 0xFF {
            offset += 1;
        }
        if offset >= bytes.len() {
            return Err("truncated JPEG marker".to_string());
        }
        let marker = bytes[offset];
        offset += 1;
        match marker {
            0xDA | 0xD9 => return Ok(None),
            0x01 | 0xD0..=0xD7 => continue,
            0x00 => return Err(format!("invalid JPEG marker at offset {offset}")),
            _ => {}
        }
        if offset + 2 > bytes.len() {
            return Err(format!("truncated JPEG segment at offset {offset}"));
        }
        let length = usize::from(u16::from_be_bytes([bytes[offset], bytes[offset + 1]]));
        if length < 2 || offset + length > bytes.len() {
            return Err(format!("invalid JPEG segment length {length}"));
        }
        let payload = &bytes[offset + 2..offset + length];
        // APP0 JFIF: "JFIF\0" ver(2) unit(1) xden(2) yden(2).
        if marker == 0xE0 && payload.len() >= 12 && payload.starts_with(b"JFIF\0") {
            let unit = payload[7];
            let x = u16::from_be_bytes([payload[8], payload[9]]);
            let y = u16::from_be_bytes([payload[10], payload[11]]);
            return match unit {
                0 => Ok(None),
                1 => Dpi::new(x, y).map(Some),
                // dots/cm -> dpi (x2.54, rounded).
                2 => Dpi::new(
                    ((u32::from(x) * 254 + 50) / 100) as u16,
                    ((u32::from(y) * 254 + 50) / 100) as u16,
                )
                .map(Some),
                other => Err(format!("unknown JFIF density unit {other}")),
            };
        }
        offset += length;
    }
}

fn extract_png_dpi(bytes: &[u8]) -> Result<Option<Dpi>, String> {
    const SIGNATURE: &[u8] = b"\x89PNG\r\n\x1a\n";
    if !bytes.starts_with(SIGNATURE) {
        return Err("output is not a PNG (missing signature)".to_string());
    }
    let mut offset = SIGNATURE.len();
    loop {
        if offset + 8 > bytes.len() {
            return Err(format!("truncated PNG chunk at offset {offset}"));
        }
        let length = u32::from_be_bytes([
            bytes[offset],
            bytes[offset + 1],
            bytes[offset + 2],
            bytes[offset + 3],
        ]) as usize;
        let chunk_type = &bytes[offset + 4..offset + 8];
        let data_start = offset + 8;
        if data_start + length + 4 > bytes.len() {
            return Err(format!("truncated PNG chunk at offset {offset}"));
        }
        let data = &bytes[data_start..data_start + length];
        match chunk_type {
            // pHYs: x ppm(4) y ppm(4) unit(1); 1 = metre.
            b"pHYs" if data.len() == 9 => {
                if data[8] != 1 {
                    return Ok(None);
                }
                let ppm = |v: &[u8]| u32::from_be_bytes([v[0], v[1], v[2], v[3]]);
                // ppm -> dpi: dpi = ppm * 0.0254, rounded.
                let to_dpi = |ppm: u32| ((u64::from(ppm) * 254 + 5000) / 10000) as u16;
                return Dpi::new(to_dpi(ppm(&data[0..4])), to_dpi(ppm(&data[4..8]))).map(Some);
            }
            b"IEND" => return Ok(None),
            _ => {}
        }
        offset = data_start + length + 4;
    }
}

/// PNG CRC-32 (IEEE, reflected) for chunk splicing.
fn png_crc32(data: &[u8]) -> u32 {
    let mut crc: u32 = 0xFFFF_FFFF;
    for &byte in data {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            crc = if crc & 1 != 0 {
                (crc >> 1) ^ 0xEDB8_8320
            } else {
                crc >> 1
            };
        }
    }
    !crc
}

/// Splice a pHYs chunk in right after IHDR (P2-065): the
/// `image` PNG encoder exposes no pixel-dimensions API, so
/// the chunk is written directly (length, type, data, CRC)
/// at the one position the PNG spec allows it before PLTE/
/// IDAT. dpi -> ppm is `round(dpi / 0.0254)`; 72 -> 2835
/// and 300 -> 11811, both of which extract back exactly.
fn splice_png_phys(bytes: &[u8], dpi: Dpi) -> Result<Vec<u8>, String> {
    const SIGNATURE: &[u8] = b"\x89PNG\r\n\x1a\n";
    if !bytes.starts_with(SIGNATURE) || bytes.len() < 33 || &bytes[12..16] != b"IHDR" {
        return Err("cannot splice pHYs: not a PNG with leading IHDR".to_string());
    }
    // signature(8) + IHDR chunk(4 len + 4 type + 13 data + 4 crc)
    let ihdr_end = 8 + 25;
    let to_ppm = |dpi: u16| ((u32::from(dpi) * 10000 + 127) / 254).to_be_bytes();
    let mut chunk = Vec::with_capacity(21);
    chunk.extend_from_slice(&9u32.to_be_bytes());
    let crc_start = chunk.len();
    chunk.extend_from_slice(b"pHYs");
    chunk.extend_from_slice(&to_ppm(dpi.x));
    chunk.extend_from_slice(&to_ppm(dpi.y));
    chunk.push(1); // unit: metre
    let crc = png_crc32(&chunk[crc_start..]);
    chunk.extend_from_slice(&crc.to_be_bytes());
    let mut out = Vec::with_capacity(bytes.len() + chunk.len());
    out.extend_from_slice(&bytes[..ihdr_end]);
    out.extend_from_slice(&chunk);
    out.extend_from_slice(&bytes[ihdr_end..]);
    Ok(out)
}

/// Prove the encoded bytes declare exactly the intended
/// DPI (P2-065), by extracting it back. `None` intended
/// means the output must declare no resolution either —
/// an encoder-invented default would silently change the
/// print size. Any mismatch is PF-4006-class.
fn verify_dpi(bytes: &[u8], kind: MediaKind, dpi: Option<Dpi>) -> Result<(), String> {
    let back = extract_dpi(bytes, kind)?;
    if back == dpi {
        Ok(())
    } else {
        Err(format!("output DPI {back:?} != intended {dpi:?}"))
    }
}

/// P2-069 (ADR-0131): proof that finished output bytes are
/// deliverable — the guard re-sniffed them as the intended
/// kind, intake force-decoded them, and the decoded
/// dimensions matched the reference.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OutputGuardReport {
    /// The kind the bytes sniffed and decoded as.
    pub kind: MediaKind,
    /// Decoded width (== reference width).
    pub width: u32,
    /// Decoded height (== reference height).
    pub height: u32,
    /// Output byte length that was proven.
    pub output_bytes: usize,
}

/// Why the corrupted-output guard refused delivery.
/// Always PF-4006: the pipeline produced bytes it cannot
/// prove are the intended image, so the job fails and no
/// file is delivered — never a best-effort download.
#[derive(Debug, thiserror::Error)]
pub enum OutputGuardError {
    /// Sniff, decode-back, or dimension proof failed.
    #[error("corrupted output guard (PF-4006): {detail}")]
    Mismatch {
        /// What disagreed (kinds/dims/errors, no pixel dump).
        detail: String,
    },
}

impl OutputGuardError {
    /// The PF error code: always PF-4006 (roundtrip
    /// mismatch, 500 — a pipeline bug, not a user error).
    pub fn pf_code(&self) -> Option<&'static str> {
        Some("PF-4006")
    }

    /// The detail string, for mapping into a per-format
    /// encoder error's RoundtripMismatch variant.
    pub fn detail(&self) -> &str {
        match self {
            Self::Mismatch { detail } => detail,
        }
    }
}

/// P2-069 (ADR-0131): the corrupted-output guard. Prove
/// `bytes` are a deliverable `kind` image of exactly
/// `width`x`height` before success is reported anywhere:
///
/// 1. Non-empty bytes and non-zero reference dims.
/// 2. Re-sniff (head+tail magic, P2-001): the sniffed kind
///    must equal the intended kind — a format swap or a
///    truncated container tail fails here.
/// 3. Force-decode through intake (P2-002) as `kind`:
///    corrupt/truncated payloads fail, and a kind this
///    build cannot decode (feature off, video) fails
///    closed — unprovable bytes are never delivered.
/// 4. Decoded dims must equal the reference dims.
///
/// Pixel fidelity stays with the per-format proofs
/// (PNG/WebP bit-exact, JPEG quality ladder); this guard
/// is the format/decode/dims floor every path shares,
/// including JPEG, which previously returned bytes with
/// only container scans. Callers map the error to
/// PF-4006 and fail the job; the bytes are dropped.
pub fn verify_encoded_output(
    bytes: &[u8],
    kind: MediaKind,
    width: u32,
    height: u32,
) -> Result<OutputGuardReport, OutputGuardError> {
    let mismatch = |detail: String| OutputGuardError::Mismatch { detail };
    if bytes.is_empty() {
        return Err(mismatch(format!("empty {kind:?} output")));
    }
    if width == 0 || height == 0 {
        return Err(mismatch(format!(
            "zero reference dimensions {width}x{height} for {kind:?} output"
        )));
    }
    let head = &bytes[..bytes.len().min(HEAD_SNIFF_LEN)];
    let tail = &bytes[bytes.len().saturating_sub(TAIL_SNIFF_LEN)..];
    let sniffed = sniff_media(head, tail, bytes.len() as u64)
        .map_err(|e| mismatch(format!("output does not sniff as {kind:?}: {e}")))?;
    if sniffed != kind {
        return Err(mismatch(format!(
            "output sniffs as {sniffed:?}, intended {kind:?} (format swap refused)"
        )));
    }
    let decoded = crate::intake::decode_image(bytes, kind)
        .map_err(|e| mismatch(format!("output does not decode as {kind:?}: {e}")))?;
    let (dw, dh) = (decoded.width(), decoded.height());
    if (dw, dh) != (width, height) {
        return Err(mismatch(format!(
            "decoded {dw}x{dh} != reference {width}x{height} for {kind:?} output"
        )));
    }
    Ok(OutputGuardReport {
        kind,
        width,
        height,
        output_bytes: bytes.len(),
    })
}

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
/// AVIF re-encode quality floor (ADR-0124: same floor as
/// WebP lossy; FR-Q-03 names no AVIF number, so the policy
/// adopts the nearest still-image floor instead of the
/// encoder's q80 default).
pub const AVIF_MIN_QUALITY: u8 = 90;
/// Default AVIF quality: the floor.
pub const AVIF_DEFAULT_QUALITY: u8 = AVIF_MIN_QUALITY;
/// Default ravif speed (1 slowest/best ..= 10 fastest).
/// ADR-0124 probe (512x512, release): speed 6 = 2173 ms /
/// 23882 B, speed 8 = 1126 ms / 23847 B, speed 10 = 364 ms /
/// 37902 B — speed 8 keeps speed 6's size at half the time.
pub const AVIF_DEFAULT_SPEED: u8 = 8;
/// Slowest ravif speed.
pub const AVIF_MIN_SPEED: u8 = 1;
/// Fastest ravif speed.
pub const AVIF_MAX_SPEED: u8 = 10;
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
    /// AVIF lossy at `quality` (>= 90) and ravif `speed`
    /// (1..=10, default 8 — ADR-0124). Only encodable under
    /// the `avif` cargo feature.
    Avif {
        /// Encoder quality, 90..=100.
        quality: u8,
        /// ravif speed, 1..=10 (higher is faster).
        speed: u8,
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

    /// AVIF settings at `quality`/`speed`; rejects
    /// below-floor quality or an off-scale speed.
    pub fn avif(quality: u8, speed: u8) -> Result<Self, EncodePolicyError> {
        let settings = Self::Avif { quality, speed };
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
            Self::Avif { quality, speed } => {
                check_quality("avif", quality, AVIF_MIN_QUALITY)?;
                if !(AVIF_MIN_SPEED..=AVIF_MAX_SPEED).contains(&speed) {
                    return Err(EncodePolicyError::InvalidAvifSpeed { speed });
                }
                Ok(())
            }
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
            Self::Avif { quality, speed } => format!("avif q{quality} speed{speed}"),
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
    /// AVIF speed off the ravif scale (not 1..=10).
    #[error("invalid avif speed {speed} (scale is 1..=10)")]
    InvalidAvifSpeed {
        /// The rejected speed.
        speed: u8,
    },
    /// The format needs a cargo feature that is off (AVIF
    /// without `avif`); fail closed, never swap format.
    #[error("encode policy for {kind:?} needs the '{feature}' feature")]
    FeatureDisabled {
        /// The gated kind.
        kind: MediaKind,
        /// The cargo feature that enables it.
        feature: &'static str,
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
            #[cfg(feature = "avif")]
            {
                EncodeSettings::avif(AVIF_DEFAULT_QUALITY, AVIF_DEFAULT_SPEED)?
            }
            #[cfg(not(feature = "avif"))]
            {
                return Err(EncodePolicyError::FeatureDisabled {
                    kind: MediaKind::Avif,
                    feature: "avif",
                });
            }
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
    /// True when the source ICC profile was embedded and
    /// binary-compared post-encode (P2-063, ADR-0125).
    pub icc_embedded: bool,
    /// True when EXIF/XMP were stripped and the output
    /// container scan proved it (P2-064, ADR-0126); false
    /// only under the risky KeepExif override.
    pub exif_stripped: bool,
    /// Resolution declared in the output JFIF header,
    /// preserved from the source (P2-065, ADR-0127);
    /// `None` when the source declared none.
    pub dpi: Option<Dpi>,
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
    /// Embedded ICC does not binary-compare with the source
    /// profile (PF-4006): bad bytes are never returned.
    #[error("JPEG ICC roundtrip mismatch (PF-4006): {detail}")]
    IccMismatch {
        /// What disagreed (lengths only, no profile bytes).
        detail: String,
    },
    /// Output EXIF/XMP presence violates the metadata
    /// policy (PF-4006): bad bytes are never returned.
    #[error("JPEG metadata policy mismatch (PF-4006): {detail}")]
    MetadataMismatch {
        /// What leaked or went missing (no metadata bytes).
        detail: String,
    },
    /// The corrupted-output guard (P2-069) refused the
    /// finished bytes: sniff/decode-back/dims proof failed
    /// (PF-4006), bad bytes are never returned.
    #[error("JPEG roundtrip mismatch (PF-4006): {detail}")]
    RoundtripMismatch {
        /// What disagreed (kinds/dims/errors, no pixel dump).
        detail: String,
    },
    /// The underlying encoder failed.
    #[error("JPEG encode failed: {0}")]
    Image(#[from] image::ImageError),
}

impl JpegEncodeError {
    /// The PF error code this failure maps to, or `None`:
    /// the round-trip proofs (ICC, metadata, guard) are
    /// PF-4006, the same shape as the PNG/WebP/AVIF errors.
    pub fn pf_code(&self) -> Option<&'static str> {
        match self {
            Self::IccMismatch { .. }
            | Self::MetadataMismatch { .. }
            | Self::RoundtripMismatch { .. } => Some("PF-4006"),
            _ => None,
        }
    }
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
    encode_jpeg_with_icc(image, source, None)
}

/// [`encode_jpeg`] embedding the source ICC profile verbatim
/// (P2-063): APP2 `ICC_PROFILE` chunks, binary-compared
/// post-encode; mismatch is PF-4006, bytes never returned.
pub fn encode_jpeg_with_icc(
    image: &DynamicImage,
    source: &[u8],
    icc: Option<&[u8]>,
) -> Result<EncodedJpeg, JpegEncodeError> {
    encode_jpeg_with_metadata(image, source, icc, MetadataPolicy::Strip)
}

/// [`encode_jpeg_with_icc`] with an explicit EXIF/XMP
/// policy (P2-064): strip by default, or the risky
/// KeepExif override embedding the source blob verbatim.
/// Either way the output container is scanned post-encode;
/// a policy violation is PF-4006, bytes never returned.
pub fn encode_jpeg_with_metadata(
    image: &DynamicImage,
    source: &[u8],
    icc: Option<&[u8]>,
    policy: MetadataPolicy<'_>,
) -> Result<EncodedJpeg, JpegEncodeError> {
    let estimated = estimate_jpeg_source_quality(source)?.estimated_quality;
    // P2-065: preserve the source resolution where the
    // format supports it (JFIF APP0). A malformed density
    // header fails closed rather than guessing a print size.
    let dpi = extract_dpi(source, MediaKind::Jpeg)
        .map_err(|detail| JpegEncodeError::MetadataMismatch { detail })?;
    encode_jpeg_inner(image, Some(estimated), source.len(), icc, policy, dpi)
}

/// Re-encode `image` as JPEG at the ladder target for an
/// already-estimated (or unknown) source quality.
pub fn encode_jpeg_with_estimated_quality(
    image: &DynamicImage,
    estimated_source_q: Option<u8>,
    source_bytes: usize,
) -> Result<EncodedJpeg, JpegEncodeError> {
    encode_jpeg_inner(
        image,
        estimated_source_q,
        source_bytes,
        None,
        MetadataPolicy::Strip,
        None,
    )
}

fn encode_jpeg_inner(
    image: &DynamicImage,
    estimated_source_q: Option<u8>,
    source_bytes: usize,
    icc: Option<&[u8]>,
    policy: MetadataPolicy<'_>,
    dpi: Option<Dpi>,
) -> Result<EncodedJpeg, JpegEncodeError> {
    policy
        .validate()
        .map_err(|detail| JpegEncodeError::MetadataMismatch { detail })?;
    let (width, height) = (image.width(), image.height());
    if width == 0 || height == 0 || width > u32::from(u16::MAX) || height > u32::from(u16::MAX) {
        return Err(JpegEncodeError::InvalidDimensions { width, height });
    }
    let target = jpeg_target_quality(estimated_source_q);
    let settings = EncodeSettings::jpeg(target)?;
    let mut out = Cursor::new(Vec::new());
    let mut encoder = JpegEncoder::new_with_quality(&mut out, target);
    if let Some(dpi) = dpi {
        encoder.set_pixel_density(PixelDensity {
            density: (dpi.x, dpi.y),
            unit: PixelDensityUnit::Inches,
        });
    }
    if let Some(profile) = icc {
        encoder
            .set_icc_profile(profile.to_vec())
            .map_err(|e| JpegEncodeError::IccMismatch {
                detail: e.to_string(),
            })?;
    }
    if let Some(blob) = policy.exif_blob() {
        encoder.set_exif_metadata(blob.to_vec()).map_err(|e| {
            JpegEncodeError::MetadataMismatch {
                detail: e.to_string(),
            }
        })?;
    }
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
    verify_icc_embedded(&bytes, MediaKind::Jpeg, icc)
        .map_err(|detail| JpegEncodeError::IccMismatch { detail })?;
    verify_metadata_policy(&bytes, MediaKind::Jpeg, policy)
        .map_err(|detail| JpegEncodeError::MetadataMismatch { detail })?;
    verify_dpi(&bytes, MediaKind::Jpeg, dpi)
        .map_err(|detail| JpegEncodeError::MetadataMismatch { detail })?;
    // P2-069 guard last: re-sniff + decode-back + dims
    // before success (JPEG previously had container scans
    // only). Mismatch is PF-4006, bytes never returned.
    verify_encoded_output(&bytes, MediaKind::Jpeg, width, height).map_err(|e| {
        JpegEncodeError::RoundtripMismatch {
            detail: e.detail().to_string(),
        }
    })?;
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
            icc_embedded: icc.is_some(),
            exif_stripped: policy.is_strip(),
            dpi,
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

// ---- P2-061 PNG lossless verify ----

/// Mask values at or above this count as masked (filled);
/// below it the pixel is untouched and must round-trip
/// bit-exact. The same threshold the composite uses
/// (P2-049), so one mask means one thing across the pipeline.
pub const PNG_MASK_THRESHOLD: u8 = 128;

/// The SHA-256 of an image's unmasked region, with the pixel
/// counts that produced it. The hash input is canonical:
/// a versioned header (dimensions, colour type, bit depth)
/// followed by every unmasked pixel's samples in raster
/// order (8-bit raw, 16-bit big-endian — PNG's own sample
/// order), so two hashes are comparable only for the same
/// shape and colour type, never by accident.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnmaskedRegionHash {
    /// Lowercase hex SHA-256 of the unmasked region.
    pub sha256: String,
    /// Pixels below [`PNG_MASK_THRESHOLD`] (hashed).
    pub unmasked_pixels: u64,
    /// Pixels at or above [`PNG_MASK_THRESHOLD`] (skipped).
    pub masked_pixels: u64,
}

/// The encode settings + lossless proof stored for the
/// quality report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PngEncodeReport {
    /// The validated policy settings used (`png lossless
    /// 8-bit` / `16-bit`).
    pub settings: EncodeSettings,
    /// Output width in pixels (identical to the input).
    pub width: u32,
    /// Output height in pixels (identical to the input).
    pub height: u32,
    /// Bits per channel preserved: 8 or 16.
    pub bit_depth: u8,
    /// Colour type preserved exactly (no channel drop/add).
    pub color: ColorType,
    /// Untouched pixels proven bit-exact.
    pub unmasked_pixels: u64,
    /// Masked pixels (may differ from the reference).
    pub masked_pixels: u64,
    /// SHA-256 of the unmasked region — identical for the
    /// reference and the decoded output, or the encode
    /// would have failed with PF-4006.
    pub unmasked_sha256: String,
    /// Output byte length, for the size-ratio record.
    pub output_bytes: usize,
    /// True when the source ICC profile was embedded and
    /// binary-compared post-encode (P2-063, ADR-0125).
    pub icc_embedded: bool,
    /// True when EXIF/XMP were stripped and proven absent
    /// post-encode (P2-064, ADR-0126); false only under
    /// the risky KeepExif override.
    pub exif_stripped: bool,
    /// Resolution declared in the output pHYs chunk
    /// (P2-065, ADR-0127); `None` when none was preserved.
    pub dpi: Option<Dpi>,
}

impl PngEncodeReport {
    /// One-line settings summary for logs and the report.
    pub fn summary(&self) -> String {
        format!(
            "{} (unmasked {} px bit-exact, sha256 {})",
            self.settings.summary(),
            self.unmasked_pixels,
            &self.unmasked_sha256[..12]
        )
    }
}

/// A re-encoded PNG plus the settings/proof report. Only
/// ever constructed after the decode-back verify passes —
/// a mismatch returns PF-4006 instead of the bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncodedPng {
    /// The encoded PNG bytes (signature..IEND).
    pub bytes: Vec<u8>,
    /// Settings used + lossless proof, for the report.
    pub report: PngEncodeReport,
}

/// Why the PNG path refused or failed. Fail-closed: an
/// unsupported colour type is never silently converted, and
/// a round-trip mismatch is PF-4006 (a pipeline bug), never
/// a degraded file handed to the user.
#[derive(Debug, thiserror::Error)]
pub enum PngEncodeError {
    /// The encode policy rejected the settings.
    #[error(transparent)]
    Policy(#[from] EncodePolicyError),
    /// The image colour type cannot be PNG-encoded without
    /// losing data (float channels have no PNG form).
    #[error("PNG encode does not accept {color:?} without lossy conversion")]
    UnsupportedColorType {
        /// The refused colour type.
        color: ColorType,
    },
    /// Zero dimensions: nothing to encode or verify.
    #[error("invalid PNG dimensions {width}x{height}")]
    InvalidDimensions {
        /// Image width.
        width: u32,
        /// Image height.
        height: u32,
    },
    /// Image and mask dimensions differ.
    #[error("shape mismatch: image {iw}x{ih}, mask {mw}x{mh}")]
    MaskShapeMismatch {
        /// Image width.
        iw: u32,
        /// Image height.
        ih: u32,
        /// Mask width.
        mw: u32,
        /// Mask height.
        mh: u32,
    },
    /// The decoded output does not reproduce the reference:
    /// undecodable bytes, wrong dimensions/colour type, or
    /// an unmasked-region hash mismatch. PF-4006, 500 — a
    /// pipeline bug, never user-visible degradation.
    #[error("PNG roundtrip mismatch (PF-4006): {detail}")]
    RoundtripMismatch {
        /// What disagreed (hashes/dims/colour, no pixels).
        detail: String,
    },
    /// The underlying encoder failed.
    #[error("PNG encode failed: {0}")]
    Image(#[from] image::ImageError),
}

impl PngEncodeError {
    /// The PF error code this failure maps to at the API
    /// layer, or `None` when the caller maps it itself:
    /// only the round-trip mismatch has a PF code
    /// (PF-4006) — the same shape as `DecodeError::pf_code`.
    pub fn pf_code(&self) -> Option<&'static str> {
        match self {
            Self::RoundtripMismatch { .. } => Some("PF-4006"),
            _ => None,
        }
    }
}

/// Bit depth of a PNG-carryable colour type, or `None` for
/// the float types PNG cannot represent.
fn png_bit_depth(color: ColorType) -> Option<u8> {
    match color {
        ColorType::L8 | ColorType::La8 | ColorType::Rgb8 | ColorType::Rgba8 => Some(8),
        ColorType::L16 | ColorType::La16 | ColorType::Rgb16 | ColorType::Rgba16 => Some(16),
        _ => None,
    }
}

/// Stable colour-type tag for the unmasked-region hash
/// header. Explicit numbers, never a Debug spelling, so
/// the hash cannot drift with a crate rename.
fn png_color_tag(color: ColorType) -> u8 {
    match color {
        ColorType::L8 => 0,
        ColorType::La8 => 1,
        ColorType::Rgb8 => 2,
        ColorType::Rgba8 => 3,
        ColorType::L16 => 4,
        ColorType::La16 => 5,
        ColorType::Rgb16 => 6,
        ColorType::Rgba16 => 7,
        _ => 255,
    }
}

/// Validate shape + colour type before any encode/hash
/// work; returns the bit depth on success.
fn check_png_image(image: &DynamicImage, mask: &GrayImage) -> Result<u8, PngEncodeError> {
    let (width, height) = (image.width(), image.height());
    if width == 0 || height == 0 {
        return Err(PngEncodeError::InvalidDimensions { width, height });
    }
    if mask.dimensions() != (width, height) {
        return Err(PngEncodeError::MaskShapeMismatch {
            iw: width,
            ih: height,
            mw: mask.width(),
            mh: mask.height(),
        });
    }
    png_bit_depth(image.color()).ok_or(PngEncodeError::UnsupportedColorType {
        color: image.color(),
    })
}

/// One sample's canonical hash bytes.
trait SampleBytes {
    fn hash_into(&self, hasher: &mut Sha256);
}

impl SampleBytes for u8 {
    fn hash_into(&self, hasher: &mut Sha256) {
        hasher.update([*self]);
    }
}

impl SampleBytes for u16 {
    fn hash_into(&self, hasher: &mut Sha256) {
        // Big-endian: PNG's own 16-bit sample order.
        hasher.update(self.to_be_bytes());
    }
}

/// Hash one buffer's unmasked pixels into `hasher`;
/// returns (unmasked, masked) pixel counts.
fn hash_unmasked_buffer<P, S>(
    buffer: &ImageBuffer<P, Vec<S>>,
    mask: &GrayImage,
    hasher: &mut Sha256,
) -> (u64, u64)
where
    P: Pixel<Subpixel = S>,
    S: SampleBytes,
{
    let (mut unmasked, mut masked) = (0u64, 0u64);
    for (pixel, mask_pixel) in buffer.pixels().zip(mask.pixels()) {
        if mask_pixel[0] >= PNG_MASK_THRESHOLD {
            masked += 1;
        } else {
            unmasked += 1;
            for sample in pixel.channels() {
                sample.hash_into(hasher);
            }
        }
    }
    (unmasked, masked)
}

/// Hash the unmasked region of `image` under `mask`.
///
/// This is the PF-4006 yardstick: the reference image and
/// the decoded output must produce the same
/// [`UnmaskedRegionHash::sha256`]. Deterministic (FR-D-06):
/// same pixels + same mask, same hash, no I/O, no state.
pub fn hash_unmasked_region(
    image: &DynamicImage,
    mask: &GrayImage,
) -> Result<UnmaskedRegionHash, PngEncodeError> {
    let bit_depth = check_png_image(image, mask)?;
    let mut hasher = Sha256::new();
    hasher.update(b"detag-png-unmasked-v1\0");
    hasher.update(image.width().to_be_bytes());
    hasher.update(image.height().to_be_bytes());
    hasher.update([png_color_tag(image.color()), bit_depth]);
    let (unmasked_pixels, masked_pixels) = match image {
        DynamicImage::ImageLuma8(buf) => hash_unmasked_buffer(buf, mask, &mut hasher),
        DynamicImage::ImageLumaA8(buf) => hash_unmasked_buffer(buf, mask, &mut hasher),
        DynamicImage::ImageRgb8(buf) => hash_unmasked_buffer(buf, mask, &mut hasher),
        DynamicImage::ImageRgba8(buf) => hash_unmasked_buffer(buf, mask, &mut hasher),
        DynamicImage::ImageLuma16(buf) => hash_unmasked_buffer(buf, mask, &mut hasher),
        DynamicImage::ImageLumaA16(buf) => hash_unmasked_buffer(buf, mask, &mut hasher),
        DynamicImage::ImageRgb16(buf) => hash_unmasked_buffer(buf, mask, &mut hasher),
        DynamicImage::ImageRgba16(buf) => hash_unmasked_buffer(buf, mask, &mut hasher),
        other => {
            return Err(PngEncodeError::UnsupportedColorType {
                color: other.color(),
            });
        }
    };
    let digest = hasher.finalize();
    let mut sha256 = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write as _;
        // Writing to a String cannot fail.
        let _ = write!(sha256, "{byte:02x}");
    }
    Ok(UnmaskedRegionHash {
        sha256,
        unmasked_pixels,
        masked_pixels,
    })
}

/// Verify encoded PNG `bytes` against the `reference`
/// image: the bytes must decode as PNG (format forced,
/// P2-002), with identical dimensions and colour type,
/// and the unmasked region must hash identically —
/// untouched pixels bit-exact. Masked pixels may differ
/// (that is the fill's whole point); everything else is
/// PF-4006. This is the check P2-069's corrupted-output
/// guard will run before delivery.
pub fn verify_png_lossless(
    reference: &DynamicImage,
    bytes: &[u8],
    mask: &GrayImage,
) -> Result<PngEncodeReport, PngEncodeError> {
    let bit_depth = check_png_image(reference, mask)?;
    let expected = hash_unmasked_region(reference, mask)?;
    let decoded = crate::intake::decode_image(bytes, MediaKind::Png).map_err(|e| {
        PngEncodeError::RoundtripMismatch {
            detail: format!("output does not decode as PNG: {e}"),
        }
    })?;
    let output = &decoded.image;
    if (output.width(), output.height()) != (reference.width(), reference.height()) {
        return Err(PngEncodeError::RoundtripMismatch {
            detail: format!(
                "dimensions {}x{} != reference {}x{}",
                output.width(),
                output.height(),
                reference.width(),
                reference.height()
            ),
        });
    }
    if output.color() != reference.color() {
        return Err(PngEncodeError::RoundtripMismatch {
            detail: format!(
                "colour type {:?} != reference {:?}",
                output.color(),
                reference.color()
            ),
        });
    }
    let actual = hash_unmasked_region(output, mask)?;
    if actual.sha256 != expected.sha256 {
        return Err(PngEncodeError::RoundtripMismatch {
            detail: format!(
                "unmasked region hash {} != reference {} ({} untouched px)",
                actual.sha256, expected.sha256, expected.unmasked_pixels
            ),
        });
    }
    let settings = EncodeSettings::PngLossless { bit_depth };
    settings.validate()?;
    Ok(PngEncodeReport {
        settings,
        width: reference.width(),
        height: reference.height(),
        bit_depth,
        color: reference.color(),
        unmasked_pixels: expected.unmasked_pixels,
        masked_pixels: expected.masked_pixels,
        unmasked_sha256: expected.sha256,
        output_bytes: bytes.len(),
        icc_embedded: false,
        exif_stripped: true,
        dpi: None,
    })
}

/// Encode `image` as lossless PNG at its own bit depth
/// (FR-Q-03), then prove it: the bytes are decoded back
/// and verified against `image` under `mask`
/// ([`verify_png_lossless`]), and additionally against an
/// empty mask, so the WHOLE frame — masked pixels
/// included — is bit-exact through the encoder, not only
/// the untouched region. Any mismatch is PF-4006 and the
/// bytes are never returned.
///
/// Compression is `Best` with adaptive filtering: PNG is
/// lossless at every level, so the choice trades encode
/// time for size only (the size-ratio bench is P2-067).
/// ICC/EXIF/DPI embedding is P2-063..P2-065, not this path.
pub fn encode_png(image: &DynamicImage, mask: &GrayImage) -> Result<EncodedPng, PngEncodeError> {
    encode_png_with_icc(image, mask, None)
}

/// [`encode_png`] embedding the source ICC profile verbatim
/// (P2-063): iCCP chunk, binary-compared post-encode;
/// mismatch is PF-4006, bytes never returned.
pub fn encode_png_with_icc(
    image: &DynamicImage,
    mask: &GrayImage,
    icc: Option<&[u8]>,
) -> Result<EncodedPng, PngEncodeError> {
    encode_png_with_metadata(image, mask, icc, MetadataPolicy::Strip)
}

/// [`encode_png_with_icc`] with an explicit EXIF/XMP
/// policy (P2-064): strip by default, or the risky
/// KeepExif override (eXIf chunk). The output container
/// is scanned post-encode; a violation is PF-4006.
pub fn encode_png_with_metadata(
    image: &DynamicImage,
    mask: &GrayImage,
    icc: Option<&[u8]>,
    policy: MetadataPolicy<'_>,
) -> Result<EncodedPng, PngEncodeError> {
    encode_png_with_dpi(image, mask, icc, policy, None)
}

/// [`encode_png_with_metadata`] preserving the source
/// resolution (P2-065): a pHYs chunk is spliced after IHDR
/// and extracted back for proof; mismatch is PF-4006,
/// bytes never returned. Dimensions never change, so the
/// aspect is preserved by construction and by the
/// lossless decode-back verify below.
pub fn encode_png_with_dpi(
    image: &DynamicImage,
    mask: &GrayImage,
    icc: Option<&[u8]>,
    policy: MetadataPolicy<'_>,
    dpi: Option<Dpi>,
) -> Result<EncodedPng, PngEncodeError> {
    policy
        .validate()
        .map_err(|detail| PngEncodeError::RoundtripMismatch { detail })?;
    check_png_image(image, mask)?;
    let mut out = Cursor::new(Vec::new());
    let mut encoder =
        PngEncoder::new_with_quality(&mut out, CompressionType::Best, PngFilterType::Adaptive);
    if let Some(profile) = icc {
        encoder.set_icc_profile(profile.to_vec()).map_err(|e| {
            PngEncodeError::RoundtripMismatch {
                detail: e.to_string(),
            }
        })?;
    }
    if let Some(blob) = policy.exif_blob() {
        encoder.set_exif_metadata(blob.to_vec()).map_err(|e| {
            PngEncodeError::RoundtripMismatch {
                detail: e.to_string(),
            }
        })?;
    }
    image.write_with_encoder(encoder)?;
    let bytes = match dpi {
        Some(dpi) => splice_png_phys(&out.into_inner(), dpi)
            .map_err(|detail| PngEncodeError::RoundtripMismatch { detail })?,
        None => out.into_inner(),
    };
    verify_icc_embedded(&bytes, MediaKind::Png, icc)
        .map_err(|detail| PngEncodeError::RoundtripMismatch { detail })?;
    verify_metadata_policy(&bytes, MediaKind::Png, policy)
        .map_err(|detail| PngEncodeError::RoundtripMismatch { detail })?;
    verify_dpi(&bytes, MediaKind::Png, dpi)
        .map_err(|detail| PngEncodeError::RoundtripMismatch { detail })?;
    let mut report = verify_png_lossless(image, &bytes, mask)?;
    report.icc_embedded = icc.is_some();
    report.exif_stripped = policy.is_strip();
    report.dpi = dpi;
    // Whole-frame proof: an all-unmasked mask hashes every
    // pixel, so this catches encoder corruption inside the
    // fill region too, before the bytes can leave.
    let empty_mask = GrayImage::new(image.width(), image.height());
    verify_png_lossless(image, &bytes, &empty_mask)?;
    // P2-069 guard last: shared sniff/decode/dims floor.
    verify_encoded_output(&bytes, MediaKind::Png, image.width(), image.height()).map_err(|e| {
        PngEncodeError::RoundtripMismatch {
            detail: e.detail().to_string(),
        }
    })?;
    Ok(EncodedPng { bytes, report })
}

// ---- P2-062 WebP / AVIF encoder paths (ADR-0124) ----

/// The encode settings + proof stored for the quality
/// report on the WebP path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebpEncodeReport {
    /// The validated policy settings: `webp lossless` for a
    /// lossless source, `webp q90` for a lossy one. The
    /// bytes are lossless either way (see
    /// `actual_lossless`).
    pub settings: EncodeSettings,
    /// True when the source encoding was lossless (VP8L).
    pub source_lossless: bool,
    /// Always true in v1: the `image` crate's WebP encoder
    /// is lossless-only, so a lossy source is re-encoded
    /// bit-exact instead of at q90 (ADR-0124). Recorded so
    /// the report never claims a lossy encode happened.
    pub actual_lossless: bool,
    /// Output width in pixels (identical to the input).
    pub width: u32,
    /// Output height in pixels (identical to the input).
    pub height: u32,
    /// Colour type encoded (Rgb8 or Rgba8).
    pub color: ColorType,
    /// Output byte length, for the size-ratio record.
    pub output_bytes: usize,
    /// True when the source ICC profile was embedded and
    /// binary-compared post-encode (P2-063, ADR-0125).
    pub icc_embedded: bool,
    /// True when EXIF/XMP were stripped and proven absent
    /// post-encode (P2-064, ADR-0126); false only under
    /// the risky KeepExif override.
    pub exif_stripped: bool,
}

impl WebpEncodeReport {
    /// One-line settings summary for logs and the report.
    pub fn summary(&self) -> String {
        format!(
            "{} (encoded lossless VP8L, bit-exact verified)",
            self.settings.summary()
        )
    }
}

/// A re-encoded WebP plus its report. Only constructed
/// after the decode-back pixel-exact verify passes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncodedWebp {
    /// The encoded WebP bytes (RIFF/WEBP, VP8L chunk).
    pub bytes: Vec<u8>,
    /// Settings used + lossless proof, for the report.
    pub report: WebpEncodeReport,
}

/// Why the WebP path refused or failed. Fail-closed: an
/// unsupported colour type is never silently converted
/// (16-bit would downsample), and a round-trip mismatch
/// is PF-4006, never a degraded file.
#[derive(Debug, thiserror::Error)]
pub enum WebpEncodeError {
    /// The encode policy rejected the settings.
    #[error(transparent)]
    Policy(#[from] EncodePolicyError),
    /// The image colour type cannot be WebP-encoded
    /// without losing data (only Rgb8/Rgba8 are accepted;
    /// decoded WebP is always one of those).
    #[error("WebP encode does not accept {color:?} without lossy conversion")]
    UnsupportedColorType {
        /// The refused colour type.
        color: ColorType,
    },
    /// Zero dimensions: nothing to encode.
    #[error("invalid WebP dimensions {width}x{height}")]
    InvalidDimensions {
        /// Image width.
        width: u32,
        /// Image height.
        height: u32,
    },
    /// The decoded output does not reproduce the reference
    /// bit-exact. PF-4006, 500 — a pipeline bug.
    #[error("WebP roundtrip mismatch (PF-4006): {detail}")]
    RoundtripMismatch {
        /// What disagreed (dims/pixels, no pixel dump).
        detail: String,
    },
    /// The underlying encoder failed.
    #[error("WebP encode failed: {0}")]
    Image(#[from] image::ImageError),
}

impl WebpEncodeError {
    /// The PF error code this failure maps to, or `None`:
    /// only the round-trip mismatch has one (PF-4006).
    pub fn pf_code(&self) -> Option<&'static str> {
        match self {
            Self::RoundtripMismatch { .. } => Some("PF-4006"),
            _ => None,
        }
    }
}

/// Encode `image` as WebP under the P2-059 policy for a
/// source whose losslessness is `source_lossless`.
///
/// The bytes are ALWAYS lossless VP8L (ADR-0124): the
/// `image` crate has no lossy WebP encoder, and adding
/// libwebp for a smaller file is not a v1 trade. A lossless
/// source stays lossless (FR-Q-03); a lossy source's q90
/// floor is exceeded — the decode-back verify proves the
/// output pixels are bit-exact, alpha included, or the
/// encode fails PF-4006 and returns no bytes. ICC/EXIF/DPI
/// embedding is P2-063..P2-065, not this path.
pub fn encode_webp(
    image: &DynamicImage,
    source_lossless: bool,
) -> Result<EncodedWebp, WebpEncodeError> {
    encode_webp_with_icc(image, source_lossless, None)
}

/// [`encode_webp`] embedding the source ICC profile
/// verbatim (P2-063): ICCP chunk (VP8X container),
/// binary-compared post-encode; mismatch is PF-4006.
pub fn encode_webp_with_icc(
    image: &DynamicImage,
    source_lossless: bool,
    icc: Option<&[u8]>,
) -> Result<EncodedWebp, WebpEncodeError> {
    encode_webp_with_metadata(image, source_lossless, icc, MetadataPolicy::Strip)
}

/// [`encode_webp_with_icc`] with an explicit EXIF/XMP
/// policy (P2-064): strip by default, or the risky
/// KeepExif override (EXIF chunk). The output container
/// is scanned post-encode; a violation is PF-4006.
pub fn encode_webp_with_metadata(
    image: &DynamicImage,
    source_lossless: bool,
    icc: Option<&[u8]>,
    policy: MetadataPolicy<'_>,
) -> Result<EncodedWebp, WebpEncodeError> {
    policy
        .validate()
        .map_err(|detail| WebpEncodeError::RoundtripMismatch { detail })?;
    let (width, height) = (image.width(), image.height());
    if width == 0 || height == 0 {
        return Err(WebpEncodeError::InvalidDimensions { width, height });
    }
    if !matches!(image.color(), ColorType::Rgb8 | ColorType::Rgba8) {
        return Err(WebpEncodeError::UnsupportedColorType {
            color: image.color(),
        });
    }
    let settings = encode_policy(
        MediaKind::WebP,
        SourceTraits {
            lossless: source_lossless,
            bit_depth: 8,
        },
    )?
    .settings;
    let mut out = Cursor::new(Vec::new());
    let mut encoder = WebPEncoder::new_lossless(&mut out);
    if let Some(profile) = icc {
        encoder.set_icc_profile(profile.to_vec()).map_err(|e| {
            WebpEncodeError::RoundtripMismatch {
                detail: e.to_string(),
            }
        })?;
    }
    if let Some(blob) = policy.exif_blob() {
        encoder.set_exif_metadata(blob.to_vec()).map_err(|e| {
            WebpEncodeError::RoundtripMismatch {
                detail: e.to_string(),
            }
        })?;
    }
    image.write_with_encoder(encoder)?;
    let bytes = out.into_inner();
    verify_icc_embedded(&bytes, MediaKind::WebP, icc)
        .map_err(|detail| WebpEncodeError::RoundtripMismatch { detail })?;
    verify_metadata_policy(&bytes, MediaKind::WebP, policy)
        .map_err(|detail| WebpEncodeError::RoundtripMismatch { detail })?;
    // Decode-back proof: forced WebP decode (P2-002), same
    // dims, pixels bit-exact in RGBA space (an Rgb8 source
    // decodes with alpha 255, so the comparison is exact,
    // not approximate).
    let decoded = crate::intake::decode_image(&bytes, MediaKind::WebP).map_err(|e| {
        WebpEncodeError::RoundtripMismatch {
            detail: format!("output does not decode as WebP: {e}"),
        }
    })?;
    let output = &decoded.image;
    if (output.width(), output.height()) != (width, height) || output.to_rgba8() != image.to_rgba8()
    {
        return Err(WebpEncodeError::RoundtripMismatch {
            detail: format!(
                "decoded {}x{} {:?} != reference {width}x{height} {:?} bit-exact",
                output.width(),
                output.height(),
                output.color(),
                image.color()
            ),
        });
    }
    // P2-069 guard last: shared sniff/decode/dims floor.
    verify_encoded_output(&bytes, MediaKind::WebP, width, height).map_err(|e| {
        WebpEncodeError::RoundtripMismatch {
            detail: e.detail().to_string(),
        }
    })?;
    Ok(EncodedWebp {
        report: WebpEncodeReport {
            settings,
            source_lossless,
            actual_lossless: true,
            width,
            height,
            color: image.color(),
            output_bytes: bytes.len(),
            icc_embedded: icc.is_some(),
            exif_stripped: policy.is_strip(),
        },
        bytes,
    })
}

/// The encode settings stored for the quality report on
/// the AVIF path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AvifEncodeReport {
    /// The validated policy settings (`avif q90 speed8`).
    pub settings: EncodeSettings,
    /// Output width in pixels (identical to the input).
    pub width: u32,
    /// Output height in pixels (identical to the input).
    pub height: u32,
    /// Colour type encoded (Rgb8 or Rgba8, 8-bit only —
    /// ravif here is BitDepth::Eight, ADR-0124).
    pub color: ColorType,
    /// Output byte length, for the size-ratio record.
    pub output_bytes: usize,
    /// Always false in v1: the `image` AVIF encoder has no
    /// ICC embedding (no `set_icc_profile` override), so a
    /// profile is refused fail-closed, never silently
    /// dropped (P2-063, ADR-0125).
    pub icc_embedded: bool,
    /// True when EXIF/XMP were stripped and proven absent
    /// post-encode (P2-064, ADR-0126); false only under
    /// the risky KeepExif override.
    pub exif_stripped: bool,
}

impl AvifEncodeReport {
    /// One-line settings summary for logs and the report.
    pub fn summary(&self) -> String {
        format!("{} (decode-back dims verified)", self.settings.summary())
    }
}

/// A re-encoded AVIF plus its report. Only constructed
/// after the decode-back dimension verify passes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncodedAvif {
    /// The encoded AVIF bytes (ftyp `avif` brand).
    pub bytes: Vec<u8>,
    /// Settings used, for the report.
    pub report: AvifEncodeReport,
}

/// Why the AVIF path refused or failed. Fail-closed: the
/// feature gate, an unsupported colour type (16-bit would
/// downsample to ravif's 8-bit), or a decode-back mismatch
/// (PF-4006) — never a silent format swap or degradation.
#[derive(Debug, thiserror::Error)]
pub enum AvifEncodeError {
    /// The encode policy rejected the settings.
    #[error(transparent)]
    Policy(#[from] EncodePolicyError),
    /// The `avif` cargo feature is off.
    #[error("AVIF encode needs the 'avif' feature")]
    FeatureDisabled,
    /// A source ICC profile was supplied but the AVIF
    /// encoder cannot embed it — refused fail-closed,
    /// never silently dropped (P2-063, ADR-0125).
    #[error("AVIF ICC embedding unsupported by encoder; profile refused, not dropped")]
    IccUnsupported,
    /// The image colour type cannot be AVIF-encoded
    /// without losing data (only Rgb8/Rgba8 accepted).
    #[error("AVIF encode does not accept {color:?} without lossy conversion")]
    UnsupportedColorType {
        /// The refused colour type.
        color: ColorType,
    },
    /// Zero dimensions: nothing to encode.
    #[error("invalid AVIF dimensions {width}x{height}")]
    InvalidDimensions {
        /// Image width.
        width: u32,
        /// Image height.
        height: u32,
    },
    /// The decoded output does not match the reference
    /// dimensions. PF-4006, 500 — a pipeline bug.
    #[error("AVIF roundtrip mismatch (PF-4006): {detail}")]
    RoundtripMismatch {
        /// What disagreed (dims, no pixel dump).
        detail: String,
    },
    /// The underlying encoder failed.
    #[error("AVIF encode failed: {0}")]
    Image(#[from] image::ImageError),
}

impl AvifEncodeError {
    /// The PF error code this failure maps to, or `None`:
    /// only the round-trip mismatch has one (PF-4006).
    pub fn pf_code(&self) -> Option<&'static str> {
        match self {
            Self::RoundtripMismatch { .. } => Some("PF-4006"),
            _ => None,
        }
    }
}

/// Encode `image` as AVIF at the policy settings
/// (q90, ravif speed 8 — ADR-0124), then decode the bytes
/// back and verify the dimensions before returning them.
/// AVIF is lossy, so there is no pixel-exact proof; the
/// quality floor is the policy's, and the corrupted-output
/// guard (P2-069) re-checks decodeability at delivery.
///
/// Without the `avif` cargo feature this fails closed
/// with [`AvifEncodeError::FeatureDisabled`] — the same
/// gate intake puts on AVIF decode (ADR-0071). ICC/EXIF/
/// DPI embedding is P2-063..P2-065, not this path.
pub fn encode_avif(image: &DynamicImage) -> Result<EncodedAvif, AvifEncodeError> {
    encode_avif_with_icc(image, None)
}

/// [`encode_avif`] with the source ICC profile: the `image`
/// AVIF encoder cannot embed ICC (no `set_icc_profile`
/// override in 0.25.10), so a present profile fails closed
/// with [`AvifEncodeError::IccUnsupported`] instead of being
/// silently dropped (P2-063, ADR-0125).
pub fn encode_avif_with_icc(
    image: &DynamicImage,
    icc: Option<&[u8]>,
) -> Result<EncodedAvif, AvifEncodeError> {
    encode_avif_with_metadata(image, icc, MetadataPolicy::Strip)
}

/// [`encode_avif_with_icc`] with an explicit EXIF/XMP
/// policy (P2-064): strip by default; the risky KeepExif
/// override embeds via ravif's exif item (unlike ICC,
/// the AVIF encoder supports EXIF). The output container
/// is scanned post-encode; a violation is PF-4006.
pub fn encode_avif_with_metadata(
    image: &DynamicImage,
    icc: Option<&[u8]>,
    policy: MetadataPolicy<'_>,
) -> Result<EncodedAvif, AvifEncodeError> {
    policy
        .validate()
        .map_err(|detail| AvifEncodeError::RoundtripMismatch { detail })?;
    if icc.is_some_and(|p| !p.is_empty()) {
        return Err(AvifEncodeError::IccUnsupported);
    }
    let (width, height) = (image.width(), image.height());
    if width == 0 || height == 0 {
        return Err(AvifEncodeError::InvalidDimensions { width, height });
    }
    if !matches!(image.color(), ColorType::Rgb8 | ColorType::Rgba8) {
        return Err(AvifEncodeError::UnsupportedColorType {
            color: image.color(),
        });
    }
    let settings = encode_policy(MediaKind::Avif, SourceTraits::default())
        .map_err(|e| match e {
            EncodePolicyError::FeatureDisabled { .. } => AvifEncodeError::FeatureDisabled,
            other => AvifEncodeError::Policy(other),
        })?
        .settings;
    #[cfg(feature = "avif")]
    {
        let EncodeSettings::Avif { quality, speed } = settings else {
            unreachable!("avif policy returns avif settings");
        };
        let mut out = Cursor::new(Vec::new());
        let mut encoder =
            image::codecs::avif::AvifEncoder::new_with_speed_quality(&mut out, speed, quality);
        if let Some(blob) = policy.exif_blob() {
            encoder.set_exif_metadata(blob.to_vec()).map_err(|e| {
                AvifEncodeError::RoundtripMismatch {
                    detail: e.to_string(),
                }
            })?;
        }
        image.write_with_encoder(encoder)?;
        let bytes = out.into_inner();
        verify_metadata_policy(&bytes, MediaKind::Avif, policy)
            .map_err(|detail| AvifEncodeError::RoundtripMismatch { detail })?;
        // P2-069 guard: re-sniff + decode-back + dims
        // (AVIF is lossy, so no pixel-exact proof; the
        // quality floor is the policy's).
        verify_encoded_output(&bytes, MediaKind::Avif, width, height).map_err(|e| {
            AvifEncodeError::RoundtripMismatch {
                detail: e.detail().to_string(),
            }
        })?;
        Ok(EncodedAvif {
            report: AvifEncodeReport {
                settings,
                width,
                height,
                color: image.color(),
                output_bytes: bytes.len(),
                icc_embedded: false,
                exif_stripped: policy.is_strip(),
            },
            bytes,
        })
    }
    #[cfg(not(feature = "avif"))]
    {
        // encode_policy above already returned
        // FeatureDisabled; this is unreachable in practice
        // but keeps the fail-closed shape explicit.
        let _ = settings;
        Err(AvifEncodeError::FeatureDisabled)
    }
}

/// P2-066 (ADR-0128): output naming + storage keys.
///
/// Storage keys follow ADR-0011 exactly:
/// `{env}/{yyyy-mm}/{job_id}/{artifact_type}.{ext}` — no PII
/// (no email/username/filename) ever enters a key, so a leaked
/// URL leaks nothing about the user. The builder validates
/// every segment and fails closed: env is the PF_ENVIRONMENT
/// allowlist (dev|stage|prod), job_id must be UUID-shaped, and
/// the type/ext come from the closed tables below — there is
/// no free-form segment a caller could smuggle PII through.
///
/// The download filename is the opposite surface: it mirrors
/// the input stem + suffix for the user, so it is sanitized
/// (directories stripped, unsafe chars replaced, length
/// capped) and its extension is the canonical output
/// extension, never the claimed input one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ArtifactType {
    Output,
    Mask,
    PreviewBefore,
    PreviewAfter,
    Report,
    BatchZip,
}

impl ArtifactType {
    /// The `artifacts.type` DB value (migration CHECK list).
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Output => "output",
            Self::Mask => "mask",
            Self::PreviewBefore => "preview_before",
            Self::PreviewAfter => "preview_after",
            Self::Report => "report",
            Self::BatchZip => "batch_zip",
        }
    }

    /// Canonical extension. Output/previews carry the media
    /// kind's extension (format preserved, FR-D-07); mask is
    /// always PNG (detect-only artifacts are mask.png), the
    /// report is JSON, the batch archive is ZIP. `kind` is
    /// required exactly for the media-carrying types.
    pub fn extension(self, kind: Option<MediaKind>) -> Result<&'static str, String> {
        match self {
            Self::Output | Self::PreviewBefore | Self::PreviewAfter => kind
                .map(MediaKind::extension)
                .ok_or_else(|| format!("{} artifact needs a media kind", self.as_str())),
            Self::Mask => Ok("png"),
            Self::Report => Ok("json"),
            Self::BatchZip => Ok("zip"),
        }
    }

    /// Content-Type to store/serve with the object — set from
    /// the sniffed kind, never from a client-claimed type.
    pub fn content_type(self, kind: Option<MediaKind>) -> Result<&'static str, String> {
        match self {
            Self::Output | Self::PreviewBefore | Self::PreviewAfter => kind
                .map(MediaKind::mime)
                .ok_or_else(|| format!("{} artifact needs a media kind", self.as_str())),
            Self::Mask => Ok("image/png"),
            Self::Report => Ok("application/json"),
            Self::BatchZip => Ok("application/zip"),
        }
    }

    /// Filename suffix after the input stem: the output is
    /// `{stem}-detag.{ext}`; side artifacts name themselves.
    fn filename_suffix(self) -> &'static str {
        match self {
            Self::Output => "detag",
            Self::Mask => "mask",
            Self::PreviewBefore => "preview-before",
            Self::PreviewAfter => "preview-after",
            Self::Report => "report",
            Self::BatchZip => "batch",
        }
    }
}

/// Everything the caller needs to insert the artifact row and
/// PUT the object: ADR-0011 key, download filename, and the
/// Content-Type. Bytes/sha256/expires_at stay the caller's.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArtifactNaming {
    pub artifact_type: ArtifactType,
    pub storage_key: String,
    pub filename: String,
    pub content_type: &'static str,
}

fn valid_job_id(job_id: &str) -> bool {
    // UUID-shaped only: 8-4-4-4-12 hex. Anything else (an
    // email, a username, a path) is refused — ADR-0011.
    let parts: Vec<&str> = job_id.split('-').collect();
    parts.len() == 5
        && [8usize, 4, 4, 4, 12]
            .iter()
            .zip(&parts)
            .all(|(len, part)| part.len() == *len && part.chars().all(|c| c.is_ascii_hexdigit()))
}

/// ADR-0011 storage key for one artifact. Fails closed on any
/// segment outside its allowlist.
pub fn artifact_storage_key(
    env: &str,
    year: u16,
    month: u8,
    job_id: &str,
    artifact_type: ArtifactType,
    kind: Option<MediaKind>,
) -> Result<String, String> {
    if !matches!(env, "dev" | "stage" | "prod") {
        return Err(format!("env {env:?} not in dev|stage|prod"));
    }
    if !(2020..=2100).contains(&year) || !(1..=12).contains(&month) {
        return Err(format!("bad yyyy-mm {year}-{month:02}"));
    }
    if !valid_job_id(job_id) {
        return Err("job_id is not UUID-shaped (ADR-0011: no PII in keys)".to_string());
    }
    let ext = artifact_type.extension(kind)?;
    Ok(format!(
        "{env}/{year}-{month:02}/{job_id}/{}.{ext}",
        artifact_type.as_str()
    ))
}

/// Sanitized input stem: directories stripped (both
/// separators), final extension dropped, only
/// `[A-Za-z0-9._-]` kept (everything else becomes `-`),
/// runs of `-`/`.` collapsed at the edges, capped at 100
/// chars. Empty after sanitizing becomes `output`. The
/// result is safe in a Content-Disposition filename (no
/// quotes, no CR/LF, no path separators).
fn sanitized_stem(input_filename: &str) -> String {
    let base = input_filename
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(input_filename);
    let stem = match base.rsplit_once('.') {
        Some((stem, _ext)) => stem,
        _ => base,
    };
    let mut out = String::with_capacity(stem.len());
    for c in stem.chars() {
        if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
            out.push(c);
        } else {
            out.push('-');
        }
    }
    let out = out.trim_matches(['.', '-', '_']).to_string();
    let out: String = out.chars().take(100).collect();
    let out = out.trim_end_matches(['.', '-', '_']).to_string();
    if out.is_empty() {
        "output".to_string()
    } else {
        out
    }
}

/// Download filename mirroring the input stem + suffix, with
/// the canonical output extension (a `.jpeg` input downloads
/// as `.jpg`; a misnamed input cannot smuggle its claimed
/// extension onto the output).
pub fn artifact_filename(
    input_filename: &str,
    artifact_type: ArtifactType,
    kind: Option<MediaKind>,
) -> Result<String, String> {
    let ext = artifact_type.extension(kind)?;
    Ok(format!(
        "{}-{}.{ext}",
        sanitized_stem(input_filename),
        artifact_type.filename_suffix()
    ))
}

/// Key + filename + content-type in one call, so the three
/// can never disagree about type/kind.
pub fn artifact_naming(
    env: &str,
    year: u16,
    month: u8,
    job_id: &str,
    input_filename: &str,
    artifact_type: ArtifactType,
    kind: Option<MediaKind>,
) -> Result<ArtifactNaming, String> {
    Ok(ArtifactNaming {
        artifact_type,
        storage_key: artifact_storage_key(env, year, month, job_id, artifact_type, kind)?,
        filename: artifact_filename(input_filename, artifact_type, kind)?,
        content_type: artifact_type.content_type(kind)?,
    })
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
                #[cfg(feature = "avif")]
                Ok(EncodeSettings::Avif {
                    quality: 90,
                    speed: 8,
                }),
                #[cfg(not(feature = "avif"))]
                Err(EncodePolicyError::FeatureDisabled {
                    kind: MediaKind::Avif,
                    feature: "avif",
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
    // ---- P2-061 PNG lossless verify ----

    fn mask_rect(width: u32, height: u32, x0: u32, y0: u32, x1: u32, y1: u32) -> GrayImage {
        GrayImage::from_fn(width, height, |x, y| {
            if (x0..x1).contains(&x) && (y0..y1).contains(&y) {
                image::Luma([255])
            } else {
                image::Luma([0])
            }
        })
    }

    #[test]
    fn png_roundtrip_unmasked_bit_exact_rgb8() {
        // The AC: untouched pixels bit-exact after roundtrip,
        // proven by the unmasked-region hash.
        let image = gradient_rgb_image();
        let mask = mask_rect(48, 32, 10, 8, 30, 24);
        let encoded = encode_png(&image, &mask).expect("png encodes + verifies");
        assert_eq!(encoded.report.width, 48);
        assert_eq!(encoded.report.height, 32);
        assert_eq!(encoded.report.bit_depth, 8);
        assert_eq!(encoded.report.color, ColorType::Rgb8);
        assert_eq!(
            encoded.report.settings,
            EncodeSettings::PngLossless { bit_depth: 8 }
        );
        assert_eq!(encoded.report.masked_pixels, 20 * 16);
        assert_eq!(encoded.report.unmasked_pixels, 48 * 32 - 20 * 16);
        assert_eq!(encoded.report.output_bytes, encoded.bytes.len());
        assert_eq!(
            encoded.report.unmasked_sha256,
            hash_unmasked_region(&image, &mask).unwrap().sha256
        );
        assert!(encoded.report.summary().starts_with("png lossless 8-bit"));
        // PNG signature + the standalone verify agrees.
        assert_eq!(&encoded.bytes[..8], b"\x89PNG\r\n\x1a\n");
        let verified = verify_png_lossless(&image, &encoded.bytes, &mask).expect("verify passes");
        assert_eq!(verified, encoded.report);
        // Whole frame bit-exact, masked pixels included.
        let decoded =
            crate::intake::decode_image(&encoded.bytes, MediaKind::Png).expect("output decodes");
        assert_eq!(decoded.image.as_rgb8(), image.as_rgb8());
    }

    #[test]
    fn png_colour_matrix_roundtrip() {
        // Every PNG-carryable colour type keeps its channels
        // and bit depth: alpha is never dropped, 16-bit is
        // never downsampled (FR-D-07).
        let variants: Vec<DynamicImage> = vec![
            DynamicImage::ImageLuma8(image::ImageBuffer::from_fn(16, 12, |x, y| {
                image::Luma([((x * 13 + y * 7) % 256) as u8])
            })),
            DynamicImage::ImageLumaA8(image::ImageBuffer::from_fn(16, 12, |x, y| {
                image::LumaA([((x * 13 + y * 7) % 256) as u8, (x * 16) as u8])
            })),
            DynamicImage::ImageRgb8(image::ImageBuffer::from_fn(16, 12, |x, y| {
                image::Rgb([(x * 16) as u8, (y * 21) as u8, ((x + y) * 9) as u8])
            })),
            DynamicImage::ImageRgba8(image::ImageBuffer::from_fn(16, 12, |x, y| {
                // Alpha 0 with non-zero RGB must survive too.
                image::Rgba([
                    (x * 16) as u8,
                    (y * 21) as u8,
                    99,
                    ((x + y) % 2 * 255) as u8,
                ])
            })),
            DynamicImage::ImageLuma16(image::ImageBuffer::from_fn(16, 12, |x, y| {
                image::Luma([(x * 4096 + y * 257) as u16])
            })),
            DynamicImage::ImageLumaA16(image::ImageBuffer::from_fn(16, 12, |x, y| {
                image::LumaA([(x * 4096 + y) as u16, (65535 - x * 1000) as u16])
            })),
            DynamicImage::ImageRgb16(image::ImageBuffer::from_fn(16, 12, |x, y| {
                image::Rgb([
                    (x * 4096 + y) as u16,
                    (y * 5000 + x) as u16,
                    (65535 - x * 2000 - y) as u16,
                ])
            })),
            DynamicImage::ImageRgba16(image::ImageBuffer::from_fn(16, 12, |x, y| {
                image::Rgba([
                    (x * 4096 + y) as u16,
                    (y * 5000 + x) as u16,
                    4242,
                    (x * 3000) as u16,
                ])
            })),
        ];
        let mask = mask_rect(16, 12, 4, 3, 12, 9);
        let empty = GrayImage::new(16, 12);
        for image in &variants {
            let encoded = encode_png(image, &mask).expect("variant encodes");
            let expected_depth = if matches!(
                image.color(),
                ColorType::L16 | ColorType::La16 | ColorType::Rgb16 | ColorType::Rgba16
            ) {
                16
            } else {
                8
            };
            assert_eq!(
                encoded.report.bit_depth,
                expected_depth,
                "{:?}",
                image.color()
            );
            assert_eq!(encoded.report.color, image.color());
            let decoded = crate::intake::decode_image(&encoded.bytes, MediaKind::Png)
                .expect("variant decodes");
            assert_eq!(decoded.image.color(), image.color());
            // Full-frame hash equality: every sample exact,
            // including 16-bit low bytes and alpha.
            assert_eq!(
                hash_unmasked_region(&decoded.image, &empty).unwrap().sha256,
                hash_unmasked_region(image, &empty).unwrap().sha256,
                "full-frame bit-exact for {:?}",
                image.color()
            );
        }
    }

    #[test]
    fn png_bit_exact_on_committed_fixtures() {
        // The AC on real fixtures: 512-tier clean + badge
        // PNGs, centre masked as if filled.
        for name in ["img-512-png-clean.png", "img-512-png-badge.png"] {
            let bytes = std::fs::read(
                std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("../../fixtures/images")
                    .join(name),
            )
            .expect("fixture readable");
            let decoded =
                crate::intake::decode_image(&bytes, MediaKind::Png).expect("fixture decodes");
            let mask = mask_rect(512, 512, 200, 200, 312, 312);
            let encoded = encode_png(&decoded.image, &mask).expect("fixture re-encodes");
            assert_eq!((encoded.report.width, encoded.report.height), (512, 512));
            assert_eq!(encoded.report.masked_pixels, 112 * 112);
            assert_eq!(encoded.report.unmasked_pixels, 512 * 512 - 112 * 112);
            assert_eq!(
                encoded.report.unmasked_sha256,
                hash_unmasked_region(&decoded.image, &mask).unwrap().sha256,
                "{name} unmasked hash"
            );
        }
    }

    #[test]
    fn masked_pixels_may_differ_unmasked_may_not() {
        let image = gradient_rgb_image();
        let mask = mask_rect(48, 32, 10, 8, 30, 24);
        // Fill changes masked pixels only: verify passes.
        let mut filled = gradient_rgb_image();
        if let DynamicImage::ImageRgb8(rgb) = &mut filled {
            for y in 8..24 {
                for x in 10..30 {
                    rgb.put_pixel(x, y, image::Rgb([1, 2, 3]));
                }
            }
        }
        let encoded = encode_png(&filled, &mask).expect("filled encodes");
        verify_png_lossless(&image, &encoded.bytes, &mask)
            .expect("masked-only change is the fill's job");
        // One untouched pixel changed: PF-4006, never silent.
        let mut tampered = gradient_rgb_image();
        if let DynamicImage::ImageRgb8(rgb) = &mut tampered {
            let p = *rgb.get_pixel(0, 0);
            rgb.put_pixel(0, 0, image::Rgb([p[0] ^ 1, p[1], p[2]]));
        }
        let encoded = encode_png(&tampered, &mask).expect("tampered encodes vs itself");
        let err = verify_png_lossless(&image, &encoded.bytes, &mask)
            .expect_err("unmasked change must fail");
        assert!(matches!(err, PngEncodeError::RoundtripMismatch { .. }));
        assert_eq!(err.pf_code(), Some("PF-4006"));
    }

    #[test]
    fn corrupt_output_is_pf4006() {
        let image = gradient_rgb_image();
        let mask = mask_rect(48, 32, 10, 8, 30, 24);
        let encoded = encode_png(&image, &mask).expect("encodes");
        // Truncated bytes, foreign format, wrong dims and
        // wrong colour type are all the same pipeline bug.
        let truncated = &encoded.bytes[..encoded.bytes.len() / 2];
        for bad in [truncated, &jpeg_at_quality(90)[..]] {
            let err = verify_png_lossless(&image, bad, &mask).expect_err("corrupt fails");
            assert_eq!(err.pf_code(), Some("PF-4006"));
        }
        let small =
            DynamicImage::ImageRgb8(image::ImageBuffer::from_pixel(8, 8, image::Rgb([9, 9, 9])));
        let small_encoded = encode_png(&small, &GrayImage::new(8, 8)).expect("small encodes");
        let err =
            verify_png_lossless(&image, &small_encoded.bytes, &mask).expect_err("wrong dims fail");
        assert_eq!(err.pf_code(), Some("PF-4006"));
        let rgba = DynamicImage::ImageRgba8(image::ImageBuffer::from_pixel(
            48,
            32,
            image::Rgba([9, 9, 9, 255]),
        ));
        let rgba_encoded = encode_png(&rgba, &mask).expect("rgba encodes");
        let err = verify_png_lossless(&image, &rgba_encoded.bytes, &mask)
            .expect_err("wrong colour type fails");
        assert_eq!(err.pf_code(), Some("PF-4006"));
    }

    #[test]
    fn png_path_fails_closed() {
        let image = gradient_rgb_image();
        // Mask shape mismatch.
        assert!(matches!(
            encode_png(&image, &GrayImage::new(10, 10)),
            Err(PngEncodeError::MaskShapeMismatch { .. })
        ));
        // Float channels have no PNG form: never converted.
        let float = DynamicImage::ImageRgb32F(image::ImageBuffer::from_pixel(
            4,
            4,
            image::Rgb([0.5, 0.25, 0.125]),
        ));
        assert!(matches!(
            encode_png(&float, &GrayImage::new(4, 4)),
            Err(PngEncodeError::UnsupportedColorType { .. })
        ));
        // Zero dimensions.
        let empty = DynamicImage::ImageRgb8(image::ImageBuffer::new(0, 4));
        assert!(matches!(
            encode_png(&empty, &GrayImage::new(0, 4)),
            Err(PngEncodeError::InvalidDimensions { .. })
        ));
        // None of the refusals carry the PF-4006 code: they
        // are caught before encode, not round-trip bugs.
        let err = encode_png(&float, &GrayImage::new(4, 4)).unwrap_err();
        assert_eq!(err.pf_code(), None);
    }

    #[test]
    fn png_mask_threshold_boundary() {
        // 127 = untouched (hashed), 128 = masked (skipped):
        // the composite's threshold, pinned.
        let image = DynamicImage::ImageRgb8(image::ImageBuffer::from_fn(2, 1, |x, _| {
            image::Rgb([(x * 100) as u8, 7, 9])
        }));
        let mask = GrayImage::from_fn(2, 1, |x, _| image::Luma([if x == 0 { 127 } else { 128 }]));
        let hash = hash_unmasked_region(&image, &mask).expect("hashes");
        assert_eq!(hash.unmasked_pixels, 1);
        assert_eq!(hash.masked_pixels, 1);
        // Changing the masked pixel cannot move the hash;
        // changing the unmasked one must.
        let mut changed_masked = image.clone();
        if let DynamicImage::ImageRgb8(rgb) = &mut changed_masked {
            rgb.put_pixel(1, 0, image::Rgb([255, 255, 255]));
        }
        assert_eq!(
            hash_unmasked_region(&changed_masked, &mask).unwrap().sha256,
            hash.sha256
        );
        let mut changed_unmasked = image.clone();
        if let DynamicImage::ImageRgb8(rgb) = &mut changed_unmasked {
            rgb.put_pixel(0, 0, image::Rgb([1, 7, 9]));
        }
        assert_ne!(
            hash_unmasked_region(&changed_unmasked, &mask)
                .unwrap()
                .sha256,
            hash.sha256
        );
    }

    #[test]
    fn encode_png_deterministic_and_full_mask() {
        let image = gradient_rgb_image();
        let mask = mask_rect(48, 32, 10, 8, 30, 24);
        let a = encode_png(&image, &mask).expect("first encode");
        let b = encode_png(&image, &mask).expect("second encode");
        assert_eq!(a.bytes, b.bytes);
        assert_eq!(a.report, b.report);
        // Full mask: nothing untouched, hash is header-only,
        // verify passes whatever the fill did.
        let full = GrayImage::from_pixel(48, 32, image::Luma([255]));
        let hash = hash_unmasked_region(&image, &full).expect("full-mask hash");
        assert_eq!(hash.unmasked_pixels, 0);
        assert_eq!(hash.masked_pixels, 48 * 32);
        let other = DynamicImage::ImageRgb8(image::ImageBuffer::from_pixel(
            48,
            32,
            image::Rgb([3, 1, 4]),
        ));
        let encoded = encode_png(&other, &full).expect("other encodes");
        let report =
            verify_png_lossless(&image, &encoded.bytes, &full).expect("full mask verifies");
        assert_eq!(report.unmasked_pixels, 0);
        assert_eq!(report.unmasked_sha256, hash.sha256);
    }
    // ---- P2-062 WebP / AVIF policies (ADR-0124) ----

    #[test]
    fn avif_constructor_rejects_below_floor_and_off_scale_speed() {
        assert!(matches!(
            EncodeSettings::avif(89, 8),
            Err(EncodePolicyError::BelowFloor { .. })
        ));
        assert!(EncodeSettings::avif(90, 8).is_ok());
        assert!(EncodeSettings::avif(100, 1).is_ok());
        assert_eq!(
            EncodeSettings::avif(90, 0),
            Err(EncodePolicyError::InvalidAvifSpeed { speed: 0 })
        );
        assert_eq!(
            EncodeSettings::avif(90, 11),
            Err(EncodePolicyError::InvalidAvifSpeed { speed: 11 })
        );
        assert_eq!(
            EncodeSettings::avif(90, 8).unwrap().summary(),
            "avif q90 speed8"
        );
    }

    #[test]
    fn webp_lossless_source_encodes_bit_exact_vp8l() {
        let image = gradient_rgb_image();
        let encoded = encode_webp(&image, true).expect("webp encode");
        assert_eq!(&encoded.bytes[0..4], b"RIFF");
        assert_eq!(&encoded.bytes[8..12], b"WEBP");
        assert_eq!(&encoded.bytes[12..16], b"VP8L");
        assert_eq!(encoded.report.settings, EncodeSettings::WebpLossless);
        assert!(encoded.report.source_lossless);
        assert!(encoded.report.actual_lossless);
        let decoded = crate::intake::decode_image(&encoded.bytes, MediaKind::WebP)
            .expect("decode back")
            .image;
        assert_eq!(decoded.to_rgba8(), image.to_rgba8());
    }

    #[test]
    fn webp_lossy_source_exceeds_q90_floor_bit_exact() {
        // ADR-0124: no lossy encoder in-tree, so a lossy
        // source is re-encoded lossless — the q90 policy
        // setting is recorded, the bytes are VP8L, and the
        // pixels are bit-exact (floor exceeded, not met).
        let image = gradient_rgb_image();
        let encoded = encode_webp(&image, false).expect("webp encode");
        assert_eq!(
            encoded.report.settings,
            EncodeSettings::WebpLossy { quality: 90 }
        );
        assert!(!encoded.report.source_lossless);
        assert!(encoded.report.actual_lossless);
        assert_eq!(&encoded.bytes[12..16], b"VP8L");
        let decoded = crate::intake::decode_image(&encoded.bytes, MediaKind::WebP)
            .expect("decode back")
            .image;
        assert_eq!(decoded.to_rgba8(), image.to_rgba8());
    }

    #[test]
    fn webp_rgba_alpha_round_trips_exact() {
        let image = DynamicImage::ImageRgba8(ImageBuffer::from_fn(16, 16, |x, y| {
            image::Rgba([(x * 16) as u8, (y * 16) as u8, 128, (x * y % 256) as u8])
        }));
        let encoded = encode_webp(&image, true).expect("webp rgba encode");
        assert_eq!(encoded.report.color, ColorType::Rgba8);
        let decoded = crate::intake::decode_image(&encoded.bytes, MediaKind::WebP)
            .expect("decode back")
            .image;
        assert_eq!(decoded.to_rgba8(), image.to_rgba8());
    }

    #[test]
    fn webp_and_avif_reject_16_bit_and_zero_dims() {
        let rgb16 = DynamicImage::ImageRgb16(ImageBuffer::from_pixel(
            4,
            4,
            image::Rgb([1000u16, 2000, 3000]),
        ));
        assert!(matches!(
            encode_webp(&rgb16, true),
            Err(WebpEncodeError::UnsupportedColorType { .. })
        ));
        assert!(matches!(
            encode_avif(&rgb16),
            Err(AvifEncodeError::UnsupportedColorType { .. })
        ));
        let empty = DynamicImage::ImageRgb8(ImageBuffer::new(0, 0));
        assert!(matches!(
            encode_webp(&empty, true),
            Err(WebpEncodeError::InvalidDimensions { .. })
        ));
        assert!(matches!(
            encode_avif(&empty),
            Err(AvifEncodeError::InvalidDimensions { .. })
        ));
    }

    #[cfg(not(feature = "avif"))]
    #[test]
    fn avif_encode_fails_closed_without_feature() {
        let image = gradient_rgb_image();
        assert!(matches!(
            encode_avif(&image),
            Err(AvifEncodeError::FeatureDisabled)
        ));
        assert_eq!(
            encode_policy(MediaKind::Avif, SourceTraits::default()),
            Err(EncodePolicyError::FeatureDisabled {
                kind: MediaKind::Avif,
                feature: "avif",
            })
        );
    }

    #[cfg(feature = "avif")]
    #[test]
    fn avif_encode_round_trips_dims_at_policy_settings() {
        let image = DynamicImage::ImageRgb8(ImageBuffer::from_fn(32, 24, |x, y| {
            image::Rgb([(x * 8) as u8, (y * 10) as u8, 96])
        }));
        let encoded = encode_avif(&image).expect("avif encode");
        assert_eq!(&encoded.bytes[4..8], b"ftyp");
        assert_eq!(&encoded.bytes[8..12], b"avif");
        assert_eq!(
            encoded.report.settings,
            EncodeSettings::Avif {
                quality: 90,
                speed: 8
            }
        );
        let decoded = crate::intake::decode_image(&encoded.bytes, MediaKind::Avif)
            .expect("decode back")
            .image;
        assert_eq!((decoded.width(), decoded.height()), (32, 24));
    }

    #[test]
    fn format_matrix_doc_covers_every_kind() {
        // P2-062 AC: the format matrix doc exists and names
        // every sniffed kind + the encode policy per format.
        let path =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/format-matrix.md");
        let doc = std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
        for needle in [
            "JPEG", "PNG", "WebP", "TIFF", "AVIF", "MP4", "MKV", "WebM", "q95", "4:4:4",
            "lossless", "q90", "speed 8", "CRF 16", "PF-4006",
        ] {
            assert!(doc.contains(needle), "format matrix missing {needle}");
        }
    }

    // ---- P2-063 ICC preservation (ADR-0125) ----

    const SRGB_ICC: &[u8] = include_bytes!("../tests/fixtures/icc/srgb.icc");
    const P3_ICC: &[u8] = include_bytes!("../tests/fixtures/icc/display-p3.icc");
    const JPEG_SRGB_SRC: &[u8] = include_bytes!("../tests/fixtures/icc/jpeg-srgb.jpg");

    fn assert_icc_byte_identical(bytes: &[u8], kind: MediaKind, profile: &[u8]) {
        let back = crate::icc::extract_icc(bytes, kind).expect("extract back");
        assert_eq!(back.bytes.as_deref(), Some(profile), "{kind:?} ICC");
    }

    #[test]
    fn icc_jpeg_embedded_byte_identical() {
        let image = gradient_rgb_image();
        let encoded = encode_jpeg_with_icc(&image, JPEG_SRGB_SRC, Some(P3_ICC)).expect("jpeg+icc");
        assert!(encoded.report.icc_embedded);
        assert_icc_byte_identical(&encoded.bytes, MediaKind::Jpeg, P3_ICC);
        let plain = encode_jpeg(&image, JPEG_SRGB_SRC).expect("jpeg plain");
        assert!(!plain.report.icc_embedded);
        assert!(!crate::icc::extract_icc(&plain.bytes, MediaKind::Jpeg)
            .expect("extract")
            .present());
    }

    #[test]
    fn icc_png_embedded_byte_identical() {
        let image = gradient_rgb_image();
        let mask = GrayImage::new(image.width(), image.height());
        let encoded = encode_png_with_icc(&image, &mask, Some(SRGB_ICC)).expect("png+icc");
        assert!(encoded.report.icc_embedded);
        assert_icc_byte_identical(&encoded.bytes, MediaKind::Png, SRGB_ICC);
    }

    #[test]
    fn icc_webp_embedded_byte_identical() {
        let image = gradient_rgb_image();
        let encoded = encode_webp_with_icc(&image, true, Some(SRGB_ICC)).expect("webp+icc");
        assert!(encoded.report.icc_embedded);
        assert_icc_byte_identical(&encoded.bytes, MediaKind::WebP, SRGB_ICC);
    }

    #[test]
    fn icc_avif_refused_fail_closed_never_dropped() {
        let image = gradient_rgb_image();
        assert!(matches!(
            encode_avif_with_icc(&image, Some(SRGB_ICC)),
            Err(AvifEncodeError::IccUnsupported)
        ));
    }

    #[test]
    fn icc_empty_profile_refused() {
        let image = gradient_rgb_image();
        let mask = GrayImage::new(image.width(), image.height());
        assert!(encode_png_with_icc(&image, &mask, Some(&[])).is_err());
        assert!(encode_webp_with_icc(&image, true, Some(&[])).is_err());
        assert!(encode_jpeg_with_icc(&image, JPEG_SRGB_SRC, Some(&[])).is_err());
    }

    #[test]
    fn icc_verify_helper_binary_compare() {
        // Direct proof of the compare: wrong profile fails,
        // right profile passes, None always passes.
        let image = gradient_rgb_image();
        let mask = GrayImage::new(image.width(), image.height());
        let encoded = encode_png_with_icc(&image, &mask, Some(SRGB_ICC)).expect("png+icc");
        assert!(verify_icc_embedded(&encoded.bytes, MediaKind::Png, Some(SRGB_ICC)).is_ok());
        assert!(verify_icc_embedded(&encoded.bytes, MediaKind::Png, Some(P3_ICC)).is_err());
        assert!(verify_icc_embedded(&encoded.bytes, MediaKind::Png, None).is_ok());
    }

    // ---- P2-064 EXIF strip policy (ADR-0126) ----

    /// Minimal TIFF/EXIF payload (orientation 6, make/model/
    /// software) — the blob form every encoder embeds
    /// verbatim (the exif.rs test-helper layout).
    fn exif_blob() -> Vec<u8> {
        let u16 = |v: u16| v.to_le_bytes();
        let u32 = |v: u32| v.to_le_bytes();
        let mut out = Vec::new();
        out.extend_from_slice(b"II");
        out.extend_from_slice(&u16(42));
        out.extend_from_slice(&u32(8));
        let ifd_len = 2 + 4 * 12 + 4;
        let strings_at = 8 + ifd_len as u32;
        let make = b"Acme\0";
        let model = b"X100V\0";
        let software = b"Detag 1.0\0";
        out.extend_from_slice(&u16(4));
        let entry = |tag: u16, typ: u16, count: u32, value: [u8; 4]| {
            let mut e = Vec::with_capacity(12);
            e.extend_from_slice(&u16(tag));
            e.extend_from_slice(&u16(typ));
            e.extend_from_slice(&u32(count));
            e.extend_from_slice(&value);
            e
        };
        let mut orient = [0u8; 4];
        orient[..2].copy_from_slice(&u16(6));
        out.extend_from_slice(&entry(0x0112, 3, 1, orient));
        let mut off = strings_at;
        for (tag, bytes) in [
            (0x010f_u16, make.as_slice()),
            (0x0110_u16, model.as_slice()),
            (0x0131_u16, software.as_slice()),
        ] {
            out.extend_from_slice(&entry(tag, 2, bytes.len() as u32, u32(off)));
            off += bytes.len() as u32;
        }
        out.extend_from_slice(&u32(0));
        out.extend_from_slice(make);
        out.extend_from_slice(model);
        out.extend_from_slice(software);
        out
    }

    fn assert_stripped(bytes: &[u8], kind: MediaKind) {
        let presence = scan_metadata_presence(bytes, kind).expect("scan");
        assert_eq!(presence, MetadataPresence::default(), "{kind:?} presence");
        assert!(
            crate::exif::parse_exif(bytes, kind)
                .expect("parse")
                .is_empty(),
            "{kind:?} summary"
        );
    }

    #[test]
    fn exif_strip_is_the_default_policy() {
        assert_eq!(MetadataPolicy::default(), MetadataPolicy::Strip);
        assert!(MetadataPolicy::Strip.is_strip());
        assert_eq!(MetadataPolicy::Strip.exif_blob(), None);
    }

    #[test]
    fn exif_stripped_by_default_jpeg_png_webp() {
        // The AC: strip default verified on every encode
        // path that exists (TIFF has none yet).
        let image = gradient_rgb_image();
        let jpeg = encode_jpeg(&image, JPEG_SRGB_SRC).expect("jpeg");
        assert!(jpeg.report.exif_stripped);
        assert_stripped(&jpeg.bytes, MediaKind::Jpeg);
        let mask = GrayImage::new(image.width(), image.height());
        let png = encode_png(&image, &mask).expect("png");
        assert!(png.report.exif_stripped);
        assert_stripped(&png.bytes, MediaKind::Png);
        let webp = encode_webp(&image, true).expect("webp");
        assert!(webp.report.exif_stripped);
        assert_stripped(&webp.bytes, MediaKind::WebP);
    }

    #[test]
    fn exif_keep_override_embeds_blob_jpeg_png_webp() {
        // The risky per-job override: blob embedded verbatim,
        // intake parser reads it back, XMP still absent.
        let image = gradient_rgb_image();
        let blob = exif_blob();
        let policy = MetadataPolicy::KeepExif(&blob);
        let jpeg =
            encode_jpeg_with_metadata(&image, JPEG_SRGB_SRC, None, policy).expect("jpeg keep");
        assert!(!jpeg.report.exif_stripped);
        let mask = GrayImage::new(image.width(), image.height());
        let png = encode_png_with_metadata(&image, &mask, None, policy).expect("png keep");
        assert!(!png.report.exif_stripped);
        let webp = encode_webp_with_metadata(&image, true, None, policy).expect("webp keep");
        assert!(!webp.report.exif_stripped);
        for (bytes, kind) in [
            (jpeg.bytes.as_slice(), MediaKind::Jpeg),
            (png.bytes.as_slice(), MediaKind::Png),
            (webp.bytes.as_slice(), MediaKind::WebP),
        ] {
            let presence = scan_metadata_presence(bytes, kind).expect("scan");
            assert!(presence.exif && !presence.xmp, "{kind:?} {presence:?}");
            let summary = crate::exif::parse_exif(bytes, kind).expect("parse");
            assert_eq!(summary.orientation, Some(6), "{kind:?}");
            assert_eq!(summary.make.as_deref(), Some("Acme"), "{kind:?}");
            assert_eq!(summary.model.as_deref(), Some("X100V"), "{kind:?}");
        }
    }

    #[test]
    fn exif_empty_blob_refused_everywhere() {
        let image = gradient_rgb_image();
        let mask = GrayImage::new(image.width(), image.height());
        let policy = MetadataPolicy::KeepExif(&[]);
        assert!(encode_jpeg_with_metadata(&image, JPEG_SRGB_SRC, None, policy).is_err());
        assert!(encode_png_with_metadata(&image, &mask, None, policy).is_err());
        assert!(encode_webp_with_metadata(&image, true, None, policy).is_err());
        assert!(encode_avif_with_metadata(&image, None, policy).is_err());
    }

    #[test]
    fn xmp_scanner_detects_and_strip_verify_rejects() {
        // Crafted containers carrying XMP: the scanner must
        // flag each, and the strip verify must reject them
        // (XMP is stripped under every policy).
        let mut jpeg = vec![0xff, 0xd8, 0xff, 0xe1];
        let mut seg = XMP_JPEG_HEADER.to_vec();
        seg.extend_from_slice(b"<x:xmpmeta/>");
        jpeg.extend_from_slice(&((seg.len() + 2) as u16).to_be_bytes());
        jpeg.extend_from_slice(&seg);
        jpeg.extend_from_slice(&[0xff, 0xd9]);
        assert!(
            scan_metadata_presence(&jpeg, MediaKind::Jpeg)
                .expect("scan")
                .xmp
        );
        assert!(verify_metadata_policy(&jpeg, MediaKind::Jpeg, MetadataPolicy::Strip).is_err());

        let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
        let chunk = |typ: &[u8; 4], data: &[u8]| {
            let mut c = Vec::new();
            c.extend_from_slice(&(data.len() as u32).to_be_bytes());
            c.extend_from_slice(typ);
            c.extend_from_slice(data);
            c.extend_from_slice(&[0, 0, 0, 0]);
            c
        };
        let mut itxt = XMP_PNG_KEYWORD.to_vec();
        itxt.extend_from_slice(b"\0\0\0\0\0<x:xmpmeta/>");
        png.extend_from_slice(&chunk(b"IHDR", &[0u8; 13]));
        png.extend_from_slice(&chunk(b"iTXt", &itxt));
        png.extend_from_slice(&chunk(b"IEND", &[]));
        assert!(
            scan_metadata_presence(&png, MediaKind::Png)
                .expect("scan")
                .xmp
        );
        assert!(verify_metadata_policy(&png, MediaKind::Png, MetadataPolicy::Strip).is_err());

        let mut webp = b"RIFF".to_vec();
        webp.extend_from_slice(&0u32.to_le_bytes());
        webp.extend_from_slice(b"WEBP");
        webp.extend_from_slice(b"XMP ");
        webp.extend_from_slice(&4u32.to_le_bytes());
        webp.extend_from_slice(b"<x/>");
        assert!(
            scan_metadata_presence(&webp, MediaKind::WebP)
                .expect("scan")
                .xmp
        );
        assert!(verify_metadata_policy(&webp, MediaKind::WebP, MetadataPolicy::Strip).is_err());
    }

    #[test]
    fn scanner_ignores_metadata_words_in_other_segments() {
        // Structured scan, not substring: "Exif" inside a
        // JPEG COM segment or a PNG tEXt chunk is not EXIF.
        let mut jpeg = vec![0xff, 0xd8, 0xff, 0xfe];
        let com = b"Exif\0\0 not really";
        jpeg.extend_from_slice(&((com.len() + 2) as u16).to_be_bytes());
        jpeg.extend_from_slice(com);
        jpeg.extend_from_slice(&[0xff, 0xd9]);
        assert_eq!(
            scan_metadata_presence(&jpeg, MediaKind::Jpeg).expect("scan"),
            MetadataPresence::default()
        );
        let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
        let chunk = |typ: &[u8; 4], data: &[u8]| {
            let mut c = Vec::new();
            c.extend_from_slice(&(data.len() as u32).to_be_bytes());
            c.extend_from_slice(typ);
            c.extend_from_slice(data);
            c.extend_from_slice(&[0, 0, 0, 0]);
            c
        };
        png.extend_from_slice(&chunk(b"IHDR", &[0u8; 13]));
        png.extend_from_slice(&chunk(b"tEXt", b"Comment\0Exif XML:com.adobe.xmp"));
        png.extend_from_slice(&chunk(b"IEND", &[]));
        assert_eq!(
            scan_metadata_presence(&png, MediaKind::Png).expect("scan"),
            MetadataPresence::default()
        );
    }

    #[cfg(not(feature = "avif"))]
    #[test]
    fn exif_avif_keep_fails_closed_without_feature() {
        // Never silently stripped: without the feature the
        // override cannot be honoured, so it errors.
        let image = gradient_rgb_image();
        let blob = exif_blob();
        assert!(matches!(
            encode_avif_with_metadata(&image, None, MetadataPolicy::KeepExif(&blob)),
            Err(AvifEncodeError::FeatureDisabled)
        ));
    }

    #[cfg(feature = "avif")]
    #[test]
    fn exif_avif_strip_and_keep() {
        let image = gradient_rgb_image();
        let stripped = encode_avif(&image).expect("avif strip");
        assert!(stripped.report.exif_stripped);
        assert_stripped(&stripped.bytes, MediaKind::Avif);
        let blob = exif_blob();
        let kept = encode_avif_with_metadata(&image, None, MetadataPolicy::KeepExif(&blob))
            .expect("avif keep");
        assert!(!kept.report.exif_stripped);
        let presence = scan_metadata_presence(&kept.bytes, MediaKind::Avif).expect("scan");
        assert!(presence.exif && !presence.xmp, "{presence:?}");
    }

    // ---- P2-065 DPI/aspect metadata (ADR-0127) ----

    /// Patch a JPEG's JFIF density in place: the fixture
    /// source for the preservation tests (72 / 300 dpi).
    fn jpeg_source_with_dpi(image: &DynamicImage, dpi: u16) -> Vec<u8> {
        let plain = encode_jpeg_with_estimated_quality(image, Some(90), 0).expect("seed jpeg");
        let mut bytes = plain.bytes;
        // APP0 sits right after SOI in our encoder's output:
        // FF D8 | FF E0 len(2) "JFIF\0" ver(2) unit xden yden.
        assert_eq!(&bytes[6..11], b"JFIF\0");
        bytes[13] = 1; // unit: dpi
        bytes[14..16].copy_from_slice(&dpi.to_be_bytes());
        bytes[16..18].copy_from_slice(&dpi.to_be_bytes());
        bytes
    }

    #[test]
    fn dpi_jpeg_preserved_72_and_300() {
        let image = gradient_rgb_image(); // 48x32, non-square
        for dpi in [72u16, 300] {
            let source = jpeg_source_with_dpi(&image, dpi);
            assert_eq!(
                extract_dpi(&source, MediaKind::Jpeg).expect("extract"),
                Some(Dpi::square(dpi).unwrap())
            );
            let encoded = encode_jpeg(&image, &source).expect("jpeg dpi");
            assert_eq!(encoded.report.dpi, Some(Dpi::square(dpi).unwrap()));
            assert_eq!(
                extract_dpi(&encoded.bytes, MediaKind::Jpeg).expect("extract back"),
                Some(Dpi::square(dpi).unwrap())
            );
            // Aspect never changes: dims identical.
            assert_eq!((encoded.report.width, encoded.report.height), (48, 32));
        }
    }

    #[test]
    fn dpi_jpeg_absent_stays_absent() {
        // Aspect-only JFIF (unit 0, the encoder default) is
        // not a resolution and must not invent one.
        let image = gradient_rgb_image();
        let source = encode_jpeg_with_estimated_quality(&image, Some(90), 0)
            .expect("seed")
            .bytes;
        assert_eq!(extract_dpi(&source, MediaKind::Jpeg).unwrap(), None);
        let encoded = encode_jpeg(&image, &source).expect("jpeg no dpi");
        assert_eq!(encoded.report.dpi, None);
        assert_eq!(extract_dpi(&encoded.bytes, MediaKind::Jpeg).unwrap(), None);
    }

    #[test]
    fn dpi_png_preserved_72_and_300() {
        let image = gradient_rgb_image();
        let mask = GrayImage::new(image.width(), image.height());
        for dpi in [72u16, 300] {
            let encoded = encode_png_with_dpi(
                &image,
                &mask,
                None,
                MetadataPolicy::Strip,
                Some(Dpi::square(dpi).unwrap()),
            )
            .expect("png dpi");
            assert_eq!(encoded.report.dpi, Some(Dpi::square(dpi).unwrap()));
            assert_eq!(
                extract_dpi(&encoded.bytes, MediaKind::Png).expect("extract back"),
                Some(Dpi::square(dpi).unwrap())
            );
            assert_eq!((encoded.report.width, encoded.report.height), (48, 32));
            // pHYs is a well-formed chunk: decode still works.
            let decoded = crate::intake::decode_image(&encoded.bytes, MediaKind::Png)
                .expect("decode back")
                .image;
            assert_eq!((decoded.width(), decoded.height()), (48, 32));
        }
        let plain = encode_png(&image, &mask).expect("png plain");
        assert_eq!(plain.report.dpi, None);
        assert_eq!(extract_dpi(&plain.bytes, MediaKind::Png).unwrap(), None);
    }

    #[test]
    fn dpi_non_square_axes_preserved() {
        let image = gradient_rgb_image();
        let mask = GrayImage::new(image.width(), image.height());
        let dpi = Dpi::new(300, 150).unwrap();
        let encoded = encode_png_with_dpi(&image, &mask, None, MetadataPolicy::Strip, Some(dpi))
            .expect("png dpi xy");
        assert_eq!(
            extract_dpi(&encoded.bytes, MediaKind::Png).unwrap(),
            Some(dpi)
        );
    }

    #[test]
    fn dpi_webp_avif_have_no_carrier() {
        // Where supported = JPEG/PNG. WebP/AVIF declare no
        // DPI outside EXIF, so extraction honestly says None.
        let image = gradient_rgb_image();
        let webp = encode_webp(&image, true).expect("webp");
        assert_eq!(extract_dpi(&webp.bytes, MediaKind::WebP).unwrap(), None);
        assert!(extract_dpi(&webp.bytes, MediaKind::Tiff).is_err());
    }

    #[test]
    fn dpi_zero_refused() {
        assert!(Dpi::square(0).is_err());
        assert!(Dpi::new(300, 0).is_err());
        assert!(Dpi::new(0, 300).is_err());
    }

    const JOB: &str = "019aa1b2-c3d4-7e5f-8000-000000000001";

    #[test]
    fn naming_storage_key_matches_adr_0011() {
        // {env}/{yyyy-mm}/{job_id}/{artifact_type}.{ext}
        assert_eq!(
            artifact_storage_key(
                "prod",
                2026,
                12,
                JOB,
                ArtifactType::Output,
                Some(MediaKind::Jpeg)
            )
            .unwrap(),
            format!("prod/2026-12/{JOB}/output.jpg")
        );
        assert_eq!(
            artifact_storage_key("dev", 2026, 1, JOB, ArtifactType::Mask, None).unwrap(),
            format!("dev/2026-01/{JOB}/mask.png")
        );
        assert_eq!(
            artifact_storage_key("stage", 2026, 12, JOB, ArtifactType::Report, None).unwrap(),
            format!("stage/2026-12/{JOB}/report.json")
        );
        assert_eq!(
            artifact_storage_key("prod", 2026, 12, JOB, ArtifactType::BatchZip, None).unwrap(),
            format!("prod/2026-12/{JOB}/batch_zip.zip")
        );
        assert_eq!(
            artifact_storage_key(
                "prod",
                2026,
                12,
                JOB,
                ArtifactType::PreviewAfter,
                Some(MediaKind::WebP)
            )
            .unwrap(),
            format!("prod/2026-12/{JOB}/preview_after.webp")
        );
    }

    #[test]
    fn naming_key_refuses_pii_and_bad_segments() {
        // No PII in keys (ADR-0011): emails/usernames/paths as
        // job_id, free-form env, bad dates all fail closed.
        for bad_job in [
            "user@example.com",
            "alice",
            "../etc",
            "",
            "019aa1b2c3d47e5f8000000000000001",
        ] {
            assert!(
                artifact_storage_key(
                    "prod",
                    2026,
                    12,
                    bad_job,
                    ArtifactType::Output,
                    Some(MediaKind::Png)
                )
                .is_err(),
                "job {bad_job:?}"
            );
        }
        for bad_env in ["production", "PROD", "prod/../x", ""] {
            assert!(
                artifact_storage_key(
                    bad_env,
                    2026,
                    12,
                    JOB,
                    ArtifactType::Output,
                    Some(MediaKind::Png)
                )
                .is_err(),
                "env {bad_env:?}"
            );
        }
        assert!(artifact_storage_key("prod", 2026, 0, JOB, ArtifactType::Mask, None).is_err());
        assert!(artifact_storage_key("prod", 2026, 13, JOB, ArtifactType::Mask, None).is_err());
        assert!(artifact_storage_key("prod", 2019, 12, JOB, ArtifactType::Mask, None).is_err());
        // Media-carrying types require the sniffed kind.
        assert!(artifact_storage_key("prod", 2026, 12, JOB, ArtifactType::Output, None).is_err());
        assert!(ArtifactType::PreviewBefore.content_type(None).is_err());
    }

    #[test]
    fn naming_content_type_from_sniffed_kind() {
        for kind in ALL_KINDS {
            assert_eq!(
                ArtifactType::Output.content_type(Some(kind)).unwrap(),
                kind.mime()
            );
            assert_eq!(
                ArtifactType::Output.extension(Some(kind)).unwrap(),
                kind.extension()
            );
        }
        assert_eq!(ArtifactType::Mask.content_type(None).unwrap(), "image/png");
        assert_eq!(
            ArtifactType::Report.content_type(None).unwrap(),
            "application/json"
        );
        assert_eq!(
            ArtifactType::BatchZip.content_type(None).unwrap(),
            "application/zip"
        );
    }

    #[test]
    fn naming_filename_mirrors_stem_plus_suffix() {
        assert_eq!(
            artifact_filename("photo.jpeg", ArtifactType::Output, Some(MediaKind::Jpeg)).unwrap(),
            "photo-detag.jpg"
        );
        assert_eq!(
            artifact_filename("my pic (1).PNG", ArtifactType::Output, Some(MediaKind::Png))
                .unwrap(),
            "my-pic--1-detag.png"
        );
        assert_eq!(
            artifact_filename(
                "clip.mp4",
                ArtifactType::PreviewBefore,
                Some(MediaKind::Mp4)
            )
            .unwrap(),
            "clip-preview-before.mp4"
        );
        assert_eq!(
            artifact_filename("photo.png", ArtifactType::Mask, None).unwrap(),
            "photo-mask.png"
        );
        assert_eq!(
            artifact_filename("photo.png", ArtifactType::Report, None).unwrap(),
            "photo-report.json"
        );
    }

    #[test]
    fn naming_filename_sanitizes_hostile_input() {
        // Path traversal, quotes/CRLF (Content-Disposition
        // injection), dotfiles, empty and over-long stems.
        assert_eq!(
            artifact_filename(
                "../../etc/passwd.png",
                ArtifactType::Output,
                Some(MediaKind::Png)
            )
            .unwrap(),
            "passwd-detag.png"
        );
        assert_eq!(
            artifact_filename(
                "C:\\Users\\a\\x.jpg",
                ArtifactType::Output,
                Some(MediaKind::Jpeg)
            )
            .unwrap(),
            "x-detag.jpg"
        );
        let hostile = artifact_filename(
            "a\"b\r\nSet-Cookie: x.png",
            ArtifactType::Output,
            Some(MediaKind::Png),
        )
        .unwrap();
        assert!(!hostile.contains(['"', '\r', '\n', ':', ' ']), "{hostile}");
        assert_eq!(
            artifact_filename(".png", ArtifactType::Output, Some(MediaKind::Png)).unwrap(),
            "output-detag.png"
        );
        assert_eq!(
            artifact_filename("", ArtifactType::Output, Some(MediaKind::Png)).unwrap(),
            "output-detag.png"
        );
        let long = artifact_filename(
            &format!("{}.png", "a".repeat(300)),
            ArtifactType::Output,
            Some(MediaKind::Png),
        )
        .unwrap();
        assert_eq!(long.len(), 100 + "-detag.png".len());
        // Misnamed input cannot smuggle its claimed extension.
        assert_eq!(
            artifact_filename("evil.exe", ArtifactType::Output, Some(MediaKind::Png)).unwrap(),
            "evil-detag.png"
        );
    }

    #[test]
    fn naming_bundle_agrees_on_type_and_kind() {
        let n = artifact_naming(
            "prod",
            2026,
            12,
            JOB,
            "holiday.tiff",
            ArtifactType::Output,
            Some(MediaKind::Tiff),
        )
        .unwrap();
        assert_eq!(n.artifact_type, ArtifactType::Output);
        assert_eq!(n.storage_key, format!("prod/2026-12/{JOB}/output.tiff"));
        assert_eq!(n.filename, "holiday-detag.tiff");
        assert_eq!(n.content_type, "image/tiff");
    }

    // ---- P2-069 corrupted-output guard (ADR-0131) ----

    fn guard_fixture_bytes() -> (Vec<u8>, Vec<u8>, Vec<u8>) {
        let image = gradient_rgb_image();
        let jpeg = encode_jpeg_with_estimated_quality(&image, Some(95), 0)
            .expect("jpeg encodes")
            .bytes;
        let mask = GrayImage::new(image.width(), image.height());
        let png = encode_png(&image, &mask).expect("png encodes").bytes;
        let webp = encode_webp(&image, true).expect("webp encodes").bytes;
        (jpeg, png, webp)
    }

    #[test]
    fn guard_accepts_valid_outputs_all_formats() {
        let (jpeg, png, webp) = guard_fixture_bytes();
        for (bytes, kind) in [
            (&jpeg, MediaKind::Jpeg),
            (&png, MediaKind::Png),
            (&webp, MediaKind::WebP),
        ] {
            let report = verify_encoded_output(bytes, kind, 48, 32)
                .unwrap_or_else(|e| panic!("valid {kind:?} output refused: {e}"));
            assert_eq!(report.kind, kind);
            assert_eq!((report.width, report.height), (48, 32));
            assert_eq!(report.output_bytes, bytes.len());
        }
    }

    #[test]
    fn guard_rejects_corrupt_and_truncated_outputs() {
        let (jpeg, png, webp) = guard_fixture_bytes();
        for (bytes, kind) in [
            (&jpeg, MediaKind::Jpeg),
            (&png, MediaKind::Png),
            (&webp, MediaKind::WebP),
        ] {
            // Truncated to a third: container tail gone.
            let truncated = &bytes[..bytes.len() / 3];
            let err = verify_encoded_output(truncated, kind, 48, 32)
                .expect_err("truncated output must never be delivered");
            assert_eq!(err.pf_code(), Some("PF-4006"), "{kind:?} truncated");
            // Empty output.
            let err = verify_encoded_output(&[], kind, 48, 32)
                .expect_err("empty output must never be delivered");
            assert_eq!(err.pf_code(), Some("PF-4006"), "{kind:?} empty");
            // Zero reference dims cannot prove anything.
            assert!(verify_encoded_output(bytes, kind, 0, 32).is_err());
        }
        // Payload corruption with magic intact: flip bytes
        // through the PNG body so decode/CRC must refuse.
        let mut corrupt = png.clone();
        for b in corrupt.iter_mut().skip(64).step_by(7) {
            *b ^= 0xFF;
        }
        assert!(
            verify_encoded_output(&corrupt, MediaKind::Png, 48, 32).is_err(),
            "corrupted PNG payload must be refused"
        );
    }

    #[test]
    fn guard_rejects_wrong_kind_and_wrong_dims() {
        let (jpeg, png, _webp) = guard_fixture_bytes();
        // Format swap: JPEG bytes claimed as PNG and back.
        assert!(verify_encoded_output(&jpeg, MediaKind::Png, 48, 32).is_err());
        assert!(verify_encoded_output(&png, MediaKind::Jpeg, 48, 32).is_err());
        // Dims mismatch both ways.
        assert!(verify_encoded_output(&png, MediaKind::Png, 47, 32).is_err());
        assert!(verify_encoded_output(&png, MediaKind::Png, 48, 33).is_err());
        assert!(verify_encoded_output(&jpeg, MediaKind::Jpeg, 32, 48).is_err());
        // Video kinds are not image outputs: fail closed
        // (Phase 3 owns the video guard).
        assert!(verify_encoded_output(&png, MediaKind::Mp4, 48, 32).is_err());
    }

    #[test]
    fn guard_error_is_pf_4006_with_detail() {
        let err = verify_encoded_output(b"not an image", MediaKind::Png, 48, 32)
            .expect_err("garbage refused");
        assert_eq!(err.pf_code(), Some("PF-4006"));
        assert!(err.to_string().contains("PF-4006"));
        assert!(!err.detail().is_empty());
    }
}
