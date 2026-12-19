//! Byte-level metadata rewrite — the P2-083 metadata_only path
//! (FR-D-09, NFR-43, ADR-0145).
//!
//! [`strip_metadata`] rewrites a still-image container IN PLACE
//! at the byte level: it drops the EXIF and XMP carriers and
//! copies every other byte verbatim — compressed pixel payload,
//! ICC profile, DPI, JFIF header, and the C2PA/JUMBF manifest
//! (PRESERVE is the default, `02-REQUIREMENTS/05-compliance-aup.md`).
//! Nothing is decoded or re-encoded, so the stored pixels are
//! bit-exact by construction; the caller ([`crate::pipeline`])
//! still proves that by decoding both sides (the P2-061/P2-069
//! prove-don't-trust precedent).
//!
//! Formats with a surgery path: JPEG (APP1 segments), PNG
//! (`eXIf` / XMP text chunks), WebP (`EXIF` / `XMP ` chunks,
//! VP8X flags cleared when their chunk is dropped, RIFF size
//! recomputed). TIFF needs an IFD rewrite, AVIF a meta-box
//! rewrite, video a true stream copy — all fail closed with
//! [`MetadataError::Unsupported`] (video is Phase 3, ffmpeg).
//!
//! What this does NOT do: no C2PA manifest parsing (presence is
//! structural — APP11/`JP`, `caBX`, `C2PA` chunk — not a
//! signature check; full c2pa-rs verification is P6-001), no
//! provenance strip (gated OFF, Phase 6), no pixel work of any
//! kind. A malformed container fails closed; truncated input is
//! never "repaired" into output.

use detag_core::media::MediaKind;

/// The output of one [`strip_metadata`] run — and of
/// [`crate::pipeline::Engine::metadata_only`].
#[derive(Debug, Clone)]
pub struct MetadataOnlyOutput {
    /// The rewritten container bytes (same format as the input).
    pub output: Vec<u8>,
    /// The container kind (== the input kind, always).
    pub kind: MediaKind,
    /// EXIF carriers dropped (JPEG APP1 / PNG `eXIf` / WebP
    /// `EXIF`).
    pub exif_removed: usize,
    /// XMP carriers dropped (JPEG APP1 / PNG iTXt-tEXt-zTXt /
    /// WebP `XMP `).
    pub xmp_removed: usize,
    /// A C2PA manifest carrier is present in the output (and
    /// was therefore preserved, byte-identical).
    pub c2pa_present: bool,
    /// The input carried a non-identity EXIF orientation tag
    /// (2..=8) that was stripped with the EXIF: the stored
    /// pixels are unchanged, but a viewer now shows stored
    /// orientation instead of the tagged one. Callers that
    /// need upright display must use `process()` (ADR-0145 §5).
    pub orientation_tag_removed: bool,
}

/// Why the metadata rewrite refused. Fail-closed: a malformed
/// container or an unhandled format never yields bytes.
#[derive(Debug, thiserror::Error)]
pub enum MetadataError {
    /// The bytes are not the claimed container.
    #[error("input is not a {kind:?} container: {detail}")]
    NotContainer {
        /// The kind the caller claimed.
        kind: MediaKind,
        /// What disagreed (header bytes, no content).
        detail: String,
    },
    /// A segment/chunk/box runs past the end of the input.
    #[error("truncated {kind:?} container at offset {offset}")]
    Truncated {
        /// The container kind being walked.
        kind: MediaKind,
        /// Byte offset where the walk stopped.
        offset: usize,
    },
    /// A segment length field is impossible (< 2 for JPEG).
    #[error("invalid {kind:?} segment length {length} at offset {offset}")]
    InvalidLength {
        /// The container kind being walked.
        kind: MediaKind,
        /// The declared length.
        length: usize,
        /// Byte offset of the length field.
        offset: usize,
    },
    /// The format has no byte-surgery path in this ticket.
    #[error("metadata_only has no byte-surgery path for {kind:?}: {reason}")]
    Unsupported {
        /// The refused kind.
        kind: MediaKind,
        /// Which ticket owns the path.
        reason: &'static str,
    },
}

/// XMP packet header in a JPEG APP1 segment (same constant as
/// `encode.rs` — the scanner there is the precedent).
const XMP_JPEG_HEADER: &[u8] = b"http://ns.adobe.com/xap/1.0/\0";
/// XMP keyword in PNG text chunks.
const XMP_PNG_KEYWORD: &[u8] = b"XML:com.adobe.xmp";

/// Rewrite `bytes` (of `kind`) with EXIF + XMP stripped and
/// everything else copied verbatim. JPEG/PNG/WebP only; TIFF,
/// AVIF and video fail closed with [`MetadataError::Unsupported`].
pub fn strip_metadata(bytes: &[u8], kind: MediaKind) -> Result<MetadataOnlyOutput, MetadataError> {
    let (output, exif_removed, xmp_removed) = match kind {
        MediaKind::Jpeg => strip_jpeg_metadata(bytes)?,
        MediaKind::Png => strip_png_metadata(bytes)?,
        MediaKind::WebP => strip_webp_metadata(bytes)?,
        MediaKind::Tiff => {
            return Err(MetadataError::Unsupported {
                kind,
                reason: "TIFF needs an IFD rewrite (follow-up ticket)",
            });
        }
        MediaKind::Avif => {
            return Err(MetadataError::Unsupported {
                kind,
                reason: "AVIF needs a meta-box rewrite (follow-up ticket)",
            });
        }
        MediaKind::Mp4 | MediaKind::Mkv | MediaKind::Webm => {
            return Err(MetadataError::Unsupported {
                kind,
                reason: "video stream copy is Phase 3 (ffmpeg)",
            });
        }
    };
    let c2pa_present = scan_c2pa_presence(&output, kind)?;
    Ok(MetadataOnlyOutput {
        output,
        kind,
        exif_removed,
        xmp_removed,
        c2pa_present,
        // The pipeline fills this in (it owns the intake EXIF
        // summary); the pure rewrite never sees it.
        orientation_tag_removed: false,
    })
}

/// Is a C2PA manifest carrier present? Structural only: JPEG
/// APP11 starting with `JP` (ISO 19566-5 packet framing),
/// PNG `caBX` chunk, WebP `C2PA` chunk. No manifest is parsed
/// and no signature is checked (P6-001 owns verification).
pub fn scan_c2pa_presence(bytes: &[u8], kind: MediaKind) -> Result<bool, MetadataError> {
    match kind {
        MediaKind::Jpeg => scan_jpeg_c2pa(bytes),
        MediaKind::Png => scan_png_c2pa(bytes),
        MediaKind::WebP => scan_webp_c2pa(bytes),
        other => Err(MetadataError::Unsupported {
            kind: other,
            reason: "no C2PA carrier scan for this kind",
        }),
    }
}

fn scan_jpeg_c2pa(bytes: &[u8]) -> Result<bool, MetadataError> {
    if bytes.len() < 2 || bytes[0] != 0xFF || bytes[1] != 0xD8 {
        return Err(MetadataError::NotContainer {
            kind: MediaKind::Jpeg,
            detail: "missing SOI marker".to_string(),
        });
    }
    let mut offset = 2usize;
    loop {
        if offset >= bytes.len() || bytes[offset] != 0xFF {
            return Err(MetadataError::Truncated {
                kind: MediaKind::Jpeg,
                offset,
            });
        }
        while offset < bytes.len() && bytes[offset] == 0xFF {
            offset += 1;
        }
        if offset >= bytes.len() {
            return Err(MetadataError::Truncated {
                kind: MediaKind::Jpeg,
                offset,
            });
        }
        let marker = bytes[offset];
        offset += 1;
        match marker {
            // SOS: entropy data follows; EOI: done.
            0xDA | 0xD9 => return Ok(false),
            0x01 | 0xD0..=0xD7 => continue,
            0x00 => {
                return Err(MetadataError::Truncated {
                    kind: MediaKind::Jpeg,
                    offset,
                });
            }
            _ => {}
        }
        if offset + 2 > bytes.len() {
            return Err(MetadataError::Truncated {
                kind: MediaKind::Jpeg,
                offset,
            });
        }
        let length = usize::from(u16::from_be_bytes([bytes[offset], bytes[offset + 1]]));
        if length < 2 || offset + length > bytes.len() {
            return Err(MetadataError::InvalidLength {
                kind: MediaKind::Jpeg,
                length,
                offset,
            });
        }
        let payload = &bytes[offset + 2..offset + length];
        // APP11 (0xEB) with the JUMBF packet header `JP`.
        if marker == 0xEB && payload.starts_with(b"JP") {
            return Ok(true);
        }
        offset += length;
    }
}

fn scan_png_c2pa(bytes: &[u8]) -> Result<bool, MetadataError> {
    const SIGNATURE: &[u8] = b"\x89PNG\r\n\x1a\n";
    if !bytes.starts_with(SIGNATURE) {
        return Err(MetadataError::NotContainer {
            kind: MediaKind::Png,
            detail: "missing PNG signature".to_string(),
        });
    }
    let mut offset = SIGNATURE.len();
    loop {
        if offset + 8 > bytes.len() {
            return Err(MetadataError::Truncated {
                kind: MediaKind::Png,
                offset,
            });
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
            return Err(MetadataError::Truncated {
                kind: MediaKind::Png,
                offset,
            });
        }
        if chunk_type == b"caBX" {
            return Ok(true);
        }
        if chunk_type == b"IEND" {
            return Ok(false);
        }
        offset = data_start + length + 4; // data + CRC
    }
}

fn scan_webp_c2pa(bytes: &[u8]) -> Result<bool, MetadataError> {
    if bytes.len() < 12 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WEBP" {
        return Err(MetadataError::NotContainer {
            kind: MediaKind::WebP,
            detail: "missing RIFF/WEBP header".to_string(),
        });
    }
    let mut offset = 12usize;
    while offset + 8 <= bytes.len() {
        let chunk_type = &bytes[offset..offset + 4];
        let length = u32::from_le_bytes([
            bytes[offset + 4],
            bytes[offset + 5],
            bytes[offset + 6],
            bytes[offset + 7],
        ]) as usize;
        if chunk_type == b"C2PA" {
            return Ok(true);
        }
        // Chunks are padded to even sizes.
        offset += 8 + length + (length % 2);
    }
    Ok(false)
}

/// JPEG: drop APP1 segments carrying EXIF (`Exif\0\0`) or XMP;
/// copy every other segment — and the whole entropy stream
/// after SOS — byte-identical.
fn strip_jpeg_metadata(bytes: &[u8]) -> Result<(Vec<u8>, usize, usize), MetadataError> {
    if bytes.len() < 2 || bytes[0] != 0xFF || bytes[1] != 0xD8 {
        return Err(MetadataError::NotContainer {
            kind: MediaKind::Jpeg,
            detail: "missing SOI marker".to_string(),
        });
    }
    let mut out = Vec::with_capacity(bytes.len());
    out.extend_from_slice(&bytes[..2]);
    let (mut exif_removed, mut xmp_removed) = (0usize, 0usize);
    let mut offset = 2usize;
    loop {
        if offset >= bytes.len() || bytes[offset] != 0xFF {
            return Err(MetadataError::Truncated {
                kind: MediaKind::Jpeg,
                offset,
            });
        }
        let marker_start = offset;
        while offset < bytes.len() && bytes[offset] == 0xFF {
            offset += 1;
        }
        if offset >= bytes.len() {
            return Err(MetadataError::Truncated {
                kind: MediaKind::Jpeg,
                offset,
            });
        }
        let marker = bytes[offset];
        offset += 1;
        match marker {
            // SOS: copy the scan header, then the entropy data
            // + EOI + any trailing bytes verbatim (0xFF00
            // stuffing means no marker parsing past here).
            0xDA => {
                if offset + 2 > bytes.len() {
                    return Err(MetadataError::Truncated {
                        kind: MediaKind::Jpeg,
                        offset,
                    });
                }
                let length = usize::from(u16::from_be_bytes([bytes[offset], bytes[offset + 1]]));
                if length < 2 || offset + length > bytes.len() {
                    return Err(MetadataError::InvalidLength {
                        kind: MediaKind::Jpeg,
                        length,
                        offset,
                    });
                }
                out.extend_from_slice(&bytes[marker_start..offset + length]);
                out.extend_from_slice(&bytes[offset + length..]);
                return Ok((out, exif_removed, xmp_removed));
            }
            // EOI: copy it and any trailing bytes verbatim.
            0xD9 => {
                out.extend_from_slice(&bytes[marker_start..offset]);
                out.extend_from_slice(&bytes[offset..]);
                return Ok((out, exif_removed, xmp_removed));
            }
            0x01 | 0xD0..=0xD7 => {
                out.extend_from_slice(&bytes[marker_start..offset]);
                continue;
            }
            0x00 => {
                return Err(MetadataError::Truncated {
                    kind: MediaKind::Jpeg,
                    offset,
                });
            }
            _ => {}
        }
        if offset + 2 > bytes.len() {
            return Err(MetadataError::Truncated {
                kind: MediaKind::Jpeg,
                offset,
            });
        }
        let length = usize::from(u16::from_be_bytes([bytes[offset], bytes[offset + 1]]));
        if length < 2 || offset + length > bytes.len() {
            return Err(MetadataError::InvalidLength {
                kind: MediaKind::Jpeg,
                length,
                offset,
            });
        }
        let payload = &bytes[offset + 2..offset + length];
        if marker == 0xE1 {
            if payload.starts_with(b"Exif\0\0") {
                exif_removed += 1;
                offset += length;
                continue;
            }
            if payload.starts_with(XMP_JPEG_HEADER) {
                xmp_removed += 1;
                offset += length;
                continue;
            }
        }
        out.extend_from_slice(&bytes[marker_start..offset + length]);
        offset += length;
    }
}

/// PNG: drop `eXIf` chunks and XMP text chunks (`iTXt` /
/// `tEXt` / `zTXt` with the `XML:com.adobe.xmp` keyword);
/// copy every other chunk — IDAT included — byte-identical.
fn strip_png_metadata(bytes: &[u8]) -> Result<(Vec<u8>, usize, usize), MetadataError> {
    const SIGNATURE: &[u8] = b"\x89PNG\r\n\x1a\n";
    if !bytes.starts_with(SIGNATURE) {
        return Err(MetadataError::NotContainer {
            kind: MediaKind::Png,
            detail: "missing PNG signature".to_string(),
        });
    }
    let mut out = Vec::with_capacity(bytes.len());
    out.extend_from_slice(SIGNATURE);
    let (mut exif_removed, mut xmp_removed) = (0usize, 0usize);
    let mut offset = SIGNATURE.len();
    loop {
        if offset + 8 > bytes.len() {
            return Err(MetadataError::Truncated {
                kind: MediaKind::Png,
                offset,
            });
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
            return Err(MetadataError::Truncated {
                kind: MediaKind::Png,
                offset,
            });
        }
        let chunk_end = data_start + length + 4; // data + CRC
        let data = &bytes[data_start..data_start + length];
        if chunk_type == b"eXIf" {
            exif_removed += 1;
            offset = chunk_end;
            continue;
        }
        if matches!(chunk_type, b"iTXt" | b"tEXt" | b"zTXt") {
            let keyword_end = data.iter().position(|&b| b == 0).unwrap_or(data.len());
            if &data[..keyword_end] == XMP_PNG_KEYWORD {
                xmp_removed += 1;
                offset = chunk_end;
                continue;
            }
        }
        out.extend_from_slice(&bytes[offset..chunk_end]);
        offset = chunk_end;
        if chunk_type == b"IEND" {
            // Trailing bytes after IEND (non-conformant but
            // harmless) are preserved verbatim.
            out.extend_from_slice(&bytes[offset..]);
            return Ok((out, exif_removed, xmp_removed));
        }
    }
}

/// WebP: drop `EXIF` / `XMP ` chunks; copy every other chunk
/// byte-identical; clear the VP8X EXIF/XMP flags when their
/// chunk was dropped (a set flag with no chunk would lie to
/// decoders); recompute the RIFF size.
fn strip_webp_metadata(bytes: &[u8]) -> Result<(Vec<u8>, usize, usize), MetadataError> {
    if bytes.len() < 12 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WEBP" {
        return Err(MetadataError::NotContainer {
            kind: MediaKind::WebP,
            detail: "missing RIFF/WEBP header".to_string(),
        });
    }
    let mut out = Vec::with_capacity(bytes.len());
    out.extend_from_slice(&bytes[..12]);
    let (mut exif_removed, mut xmp_removed) = (0usize, 0usize);
    // Offset of the VP8X flags byte in `out`, if a VP8X chunk
    // was copied (its flags are fixed up after the walk, once
    // we know which chunks were dropped).
    let mut vp8x_flags_out_offset: Option<usize> = None;
    let mut offset = 12usize;
    while offset + 8 <= bytes.len() {
        let chunk_type = &bytes[offset..offset + 4];
        let length = u32::from_le_bytes([
            bytes[offset + 4],
            bytes[offset + 5],
            bytes[offset + 6],
            bytes[offset + 7],
        ]) as usize;
        // Chunk body + pad byte, if the length is odd.
        let chunk_end = offset + 8 + length + (length % 2);
        if chunk_end > bytes.len() {
            return Err(MetadataError::Truncated {
                kind: MediaKind::WebP,
                offset,
            });
        }
        if chunk_type == b"EXIF" {
            exif_removed += 1;
            offset = chunk_end;
            continue;
        }
        if chunk_type == b"XMP " {
            xmp_removed += 1;
            offset = chunk_end;
            continue;
        }
        if chunk_type == b"VP8X" {
            // Flags byte is the first payload byte.
            if length >= 1 {
                vp8x_flags_out_offset = Some(out.len() + 8);
            }
        }
        out.extend_from_slice(&bytes[offset..chunk_end]);
        offset = chunk_end;
    }
    if offset != bytes.len() {
        return Err(MetadataError::Truncated {
            kind: MediaKind::WebP,
            offset,
        });
    }
    // VP8X flags: bit 3 (0x08) = EXIF present, bit 2 (0x04) =
    // XMP present. A dropped chunk must clear its flag.
    if let Some(flags_at) = vp8x_flags_out_offset {
        if exif_removed > 0 {
            out[flags_at] &= !0x08;
        }
        if xmp_removed > 0 {
            out[flags_at] &= !0x04;
        }
    }
    // RIFF size = file size - 8.
    let size = (out.len() - 8) as u32;
    out[4..8].copy_from_slice(&size.to_le_bytes());
    Ok((out, exif_removed, xmp_removed))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn exif_tiff() -> Vec<u8> {
        b"II*\0\x08\0\0\0\x00\x00".to_vec()
    }

    #[test]
    fn jpeg_drops_exif_and_xmp_keeps_app11_and_scan() {
        // SOI + APP1 Exif + APP1 XMP + APP11 JUMBF + APP0 JFIF
        // + SOS (empty scan) + EOI. No real pixels — surgery
        // is pure byte walking.
        let mut input = vec![0xFF, 0xD8];
        let segment = |marker: u8, payload: &[u8], buf: &mut Vec<u8>| {
            buf.push(0xFF);
            buf.push(marker);
            buf.extend_from_slice(&(payload.len() as u16 + 2).to_be_bytes());
            buf.extend_from_slice(payload);
        };
        let mut exif = b"Exif\0\0".to_vec();
        exif.extend_from_slice(&exif_tiff());
        segment(0xE1, &exif, &mut input);
        let mut xmp = XMP_JPEG_HEADER.to_vec();
        xmp.extend_from_slice(b"<x:xmpmeta/>");
        segment(0xE1, &xmp, &mut input);
        let mut jumbf = b"JP".to_vec();
        jumbf.extend_from_slice(b"FAKEJUMBF");
        segment(0xEB, &jumbf, &mut input);
        let mut jfif = b"JFIF\0".to_vec();
        jfif.extend_from_slice(&[1, 1, 0, 0, 1, 0, 1, 0, 1]);
        segment(0xE0, &jfif, &mut input);
        // SOS with an empty scan, then EOI.
        input.extend_from_slice(&[0xFF, 0xDA, 0x00, 0x08, 0x01, 0x01, 0x00, 0x00, 0x3F, 0x00]);
        input.extend_from_slice(&[0xFF, 0xD9]);

        let out = strip_metadata(&input, MediaKind::Jpeg).expect("strips");
        assert_eq!(out.exif_removed, 1);
        assert_eq!(out.xmp_removed, 1);
        assert!(out.c2pa_present);
        // APP11 + APP0 survive verbatim; APP1 segments are gone.
        assert!(
            out.output
                .windows(jumbf.len())
                .any(|w| w == jumbf.as_slice()),
            "JUMBF payload preserved"
        );
        assert!(
            !out.output.windows(6).any(|w| w == b"Exif\0\0"),
            "EXIF header gone"
        );
        assert!(
            !out.output.windows(6).any(|w| w == b"http:/"),
            "XMP header gone"
        );
        assert!(out.output.ends_with(&[0xFF, 0xD9]), "EOI kept");
    }

    #[test]
    fn jpeg_rejects_truncated_segment() {
        let input = vec![0xFF, 0xD8, 0xFF, 0xE1, 0xFF, 0xFF];
        assert!(matches!(
            strip_metadata(&input, MediaKind::Jpeg),
            Err(MetadataError::InvalidLength { .. })
        ));
    }

    #[test]
    fn jpeg_rejects_non_jpeg() {
        assert!(matches!(
            strip_metadata(b"not a jpeg", MediaKind::Jpeg),
            Err(MetadataError::NotContainer { .. })
        ));
    }

    #[test]
    fn png_drops_exif_and_xmp_keeps_cabx() {
        // Signature + IHDR (empty 1x1) + eXIf + iTXt XMP +
        // caBX + IEND. CRCs are zeroed — the stripper never
        // verifies them (it copies bytes, it does not decode).
        let mut input = b"\x89PNG\r\n\x1a\n".to_vec();
        let chunk = |ctype: &[u8; 4], data: &[u8], buf: &mut Vec<u8>| {
            buf.extend_from_slice(&(data.len() as u32).to_be_bytes());
            buf.extend_from_slice(ctype);
            buf.extend_from_slice(data);
            buf.extend_from_slice(&[0, 0, 0, 0]); // CRC (unchecked here)
        };
        let ihdr = [0, 0, 0, 1, 0, 0, 0, 1, 8, 2, 0, 0, 0];
        chunk(b"IHDR", &ihdr, &mut input);
        chunk(b"eXIf", &exif_tiff(), &mut input);
        let mut itxt = b"XML:com.adobe.xmp\0".to_vec();
        itxt.extend_from_slice(&[0, 0, 0, 0]);
        itxt.extend_from_slice(b"<x:xmpmeta/>");
        chunk(b"iTXt", &itxt, &mut input);
        let cabx = b"FAKEC2PA".to_vec();
        chunk(b"caBX", &cabx, &mut input);
        chunk(b"IEND", &[], &mut input);

        let out = strip_metadata(&input, MediaKind::Png).expect("strips");
        assert_eq!(out.exif_removed, 1);
        assert_eq!(out.xmp_removed, 1);
        assert!(out.c2pa_present);
        assert!(
            out.output.windows(cabx.len()).any(|w| w == cabx.as_slice()),
            "caBX payload preserved"
        );
        assert!(
            !out.output.windows(4).any(|w| w == b"eXIf"),
            "eXIf chunk gone"
        );
        assert!(out.output.windows(4).any(|w| w == b"IEND"), "IEND kept");
    }

    #[test]
    fn webp_drops_exif_xmp_clears_vp8x_flags_and_fixes_riff_size() {
        // RIFF/WEBP + VP8X (flags EXIF|XMP set) + VP8L (dummy)
        // + EXIF (odd length, padded) + XMP + C2PA.
        let mut input = b"RIFF".to_vec();
        input.extend_from_slice(&[0, 0, 0, 0]); // size (fixed below)
        input.extend_from_slice(b"WEBP");
        let chunk = |fourcc: &[u8; 4], payload: &[u8], buf: &mut Vec<u8>| {
            buf.extend_from_slice(fourcc);
            buf.extend_from_slice(&(payload.len() as u32).to_le_bytes());
            buf.extend_from_slice(payload);
            if payload.len() % 2 == 1 {
                buf.push(0);
            }
        };
        // VP8X: flags 0x0C (EXIF + XMP), 3 reserved, 0x0 canvas.
        let vp8x = vec![0x0C, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        chunk(b"VP8X", &vp8x, &mut input);
        chunk(b"VP8L", &[0x2F, 0x00, 0x00], &mut input);
        chunk(b"EXIF", &exif_tiff(), &mut input); // 10 bytes, even
        chunk(b"XMP ", b"<x:xmpmeta/>", &mut input); // 13 bytes, odd
        chunk(b"C2PA", b"FAKEC2PA", &mut input);
        let size = (input.len() - 8) as u32;
        input[4..8].copy_from_slice(&size.to_le_bytes());

        let out = strip_metadata(&input, MediaKind::WebP).expect("strips");
        assert_eq!(out.exif_removed, 1);
        assert_eq!(out.xmp_removed, 1);
        assert!(out.c2pa_present);
        // RIFF size recomputed.
        assert_eq!(
            u32::from_le_bytes([out.output[4], out.output[5], out.output[6], out.output[7]]),
            (out.output.len() - 8) as u32,
            "RIFF size matches the new length"
        );
        // VP8X flags cleared: 0x0C -> 0x00.
        assert_eq!(out.output[12 + 8], 0x00, "VP8X flags cleared");
        assert!(
            out.output.windows(8).any(|w| w == b"C2PA\x08\0\0\0"),
            "C2PA chunk preserved"
        );
        assert!(
            !out.output.windows(4).any(|w| w == b"EXIF"),
            "EXIF chunk gone"
        );
    }

    #[test]
    fn strip_rejects_unsupported_kinds() {
        for kind in [
            MediaKind::Tiff,
            MediaKind::Avif,
            MediaKind::Mp4,
            MediaKind::Mkv,
            MediaKind::Webm,
        ] {
            assert!(
                matches!(
                    strip_metadata(&[], kind),
                    Err(MetadataError::Unsupported { .. })
                ),
                "{kind:?} fails closed"
            );
        }
    }

    #[test]
    fn c2pa_scan_is_structural_not_substring() {
        // A PNG whose IDAT payload happens to contain the
        // letters "caBX" must NOT report C2PA — only a real
        // chunk counts (the scan_metadata_presence precedent).
        let mut input = b"\x89PNG\r\n\x1a\n".to_vec();
        let chunk = |ctype: &[u8; 4], data: &[u8], buf: &mut Vec<u8>| {
            buf.extend_from_slice(&(data.len() as u32).to_be_bytes());
            buf.extend_from_slice(ctype);
            buf.extend_from_slice(data);
            buf.extend_from_slice(&[0, 0, 0, 0]);
        };
        chunk(
            b"IHDR",
            &[0, 0, 0, 1, 0, 0, 0, 1, 8, 2, 0, 0, 0],
            &mut input,
        );
        chunk(b"IDAT", b"xxcaBXxx", &mut input);
        chunk(b"IEND", &[], &mut input);
        assert!(
            !scan_c2pa_presence(&input, MediaKind::Png).expect("scans"),
            "caBX inside IDAT is not a C2PA chunk"
        );
    }
}
