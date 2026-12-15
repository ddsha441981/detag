//! P2-068 (ADR-0130): encode suite — cross-format roundtrip
//! proof over the committed fixtures.
//!
//! The per-format unit tests in `encode.rs` prove each encoder
//! path in isolation (P2-059..P2-066). This suite proves the
//! assembled contract the pipeline relies on, end to end and
//! independently of the encoders' own decode-back checks:
//! sniff the source kind, decode through intake, encode with
//! the source ICC/DPI preserved, then re-sniff the output,
//! decode it back through intake, and assert format, dims,
//! ICC, DPI, quality settings and pixel fidelity from the
//! outside. A format swap, a dropped profile, a changed
//! dimension or a below-floor quality setting fails here even
//! if an encoder's internal proof were removed.

use detag_core::media::{sniff_media, MediaKind, HEAD_SNIFF_LEN, TAIL_SNIFF_LEN};
use detag_engine::encode::{
    encode_jpeg_with_metadata, encode_png_with_dpi, encode_policy, encode_webp_with_metadata,
    extract_dpi, ChromaSubsampling, Dpi, EncodeSettings, MetadataPolicy, SourceTraits,
};
use detag_engine::icc::extract_icc;
use detag_engine::intake::decode_image;
use image::{DynamicImage, GenericImageView, GrayImage};
use std::path::PathBuf;

fn fixture(name: &str) -> Vec<u8> {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join("fixtures/images")
        .join(name);
    std::fs::read(&path).unwrap_or_else(|e| panic!("fixture {}: {e}", path.display()))
}

fn icc_fixture(name: &str) -> Vec<u8> {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/icc")
        .join(name);
    std::fs::read(&path).unwrap_or_else(|e| panic!("fixture {}: {e}", path.display()))
}

fn sniff(bytes: &[u8]) -> MediaKind {
    let head = &bytes[..bytes.len().min(HEAD_SNIFF_LEN)];
    let tail = &bytes[bytes.len().saturating_sub(TAIL_SNIFF_LEN)..];
    sniff_media(head, tail, bytes.len() as u64).expect("bytes sniff as a known kind")
}

/// Independent decode-back: re-sniff, force-decode as that
/// kind, and return the image. Asserts the output kind.
fn decode_back(bytes: &[u8], expected: MediaKind) -> DynamicImage {
    assert_eq!(sniff(bytes), expected, "output format must equal source");
    let decoded = decode_image(bytes, expected).expect("output parses through intake");
    assert_eq!(decoded.format, expected);
    decoded.image
}

fn mean_abs_diff(a: &DynamicImage, b: &DynamicImage) -> f64 {
    let (a, b) = (a.to_rgb8(), b.to_rgb8());
    assert_eq!(a.dimensions(), b.dimensions());
    let total: u64 = a
        .as_raw()
        .iter()
        .zip(b.as_raw())
        .map(|(x, y)| u64::from(x.abs_diff(*y)))
        .sum();
    total as f64 / a.as_raw().len() as f64
}

#[test]
fn jpeg_512_roundtrip_format_dims_settings() {
    let source = fixture("img-512-jpg-clean.jpg");
    assert_eq!(sniff(&source), MediaKind::Jpeg);
    let image = decode_image(&source, MediaKind::Jpeg)
        .expect("source decodes")
        .image;
    assert_eq!(image.dimensions(), (512, 512));
    let icc = extract_icc(&source, MediaKind::Jpeg)
        .expect("icc extract")
        .bytes;

    let encoded = encode_jpeg_with_metadata(&image, &source, icc.as_deref(), MetadataPolicy::Strip)
        .expect("jpeg encodes");
    let report = encoded.report;
    assert_eq!((report.width, report.height), (512, 512));
    assert!(report.jpeg_quality >= 95, "FR-Q-03 floor");
    assert_eq!(report.color_mode, "444");
    assert_eq!(
        report.settings,
        EncodeSettings::Jpeg {
            quality: report.jpeg_quality,
            chroma: ChromaSubsampling::FourFourFour,
        }
    );
    assert!(report.exif_stripped);
    assert_eq!(report.icc_embedded, icc.is_some());
    assert_eq!(report.output_bytes, encoded.bytes.len());
    assert_eq!(report.source_bytes, source.len());

    let back = decode_back(&encoded.bytes, MediaKind::Jpeg);
    assert_eq!(back.dimensions(), (512, 512));
    // q>=95 4:4:4 re-encode of an already-decoded fixture:
    // near-lossless, never a smear. Bound is loose on purpose
    // (the exact ladder is unit-tested); this catches a
    // quality collapse, not encoder noise.
    let mad = mean_abs_diff(&image, &back);
    assert!(mad < 2.0, "jpeg roundtrip mean abs diff {mad}");
    assert_eq!(
        extract_icc(&encoded.bytes, MediaKind::Jpeg)
            .expect("icc extract")
            .bytes,
        icc,
        "ICC preserved byte-identical"
    );
    assert_eq!(
        extract_dpi(&encoded.bytes, MediaKind::Jpeg).expect("dpi extract"),
        extract_dpi(&source, MediaKind::Jpeg).expect("dpi extract"),
        "DPI preserved where declared"
    );
}

#[test]
fn png_512_roundtrip_bit_exact_settings() {
    let source = fixture("img-512-png-clean.png");
    assert_eq!(sniff(&source), MediaKind::Png);
    let image = decode_image(&source, MediaKind::Png)
        .expect("source decodes")
        .image;
    assert_eq!(image.dimensions(), (512, 512));
    let icc = extract_icc(&source, MediaKind::Png)
        .expect("icc extract")
        .bytes;
    let dpi = extract_dpi(&source, MediaKind::Png).expect("dpi extract");
    let mask = GrayImage::new(512, 512);

    let encoded = encode_png_with_dpi(&image, &mask, icc.as_deref(), MetadataPolicy::Strip, dpi)
        .expect("png encodes");
    let report = &encoded.report;
    assert_eq!(
        report.settings,
        EncodeSettings::PngLossless { bit_depth: 8 }
    );
    assert_eq!((report.width, report.height), (512, 512));
    assert_eq!(report.bit_depth, 8);
    assert_eq!(report.unmasked_pixels, 512 * 512);
    assert_eq!(report.masked_pixels, 0);
    assert!(report.exif_stripped);
    assert_eq!(report.icc_embedded, icc.is_some());
    assert_eq!(report.dpi, dpi);

    let back = decode_back(&encoded.bytes, MediaKind::Png);
    assert_eq!(back.dimensions(), (512, 512));
    assert_eq!(back.to_rgb8().as_raw(), image.to_rgb8().as_raw());
    assert_eq!(
        extract_icc(&encoded.bytes, MediaKind::Png)
            .expect("icc extract")
            .bytes,
        icc
    );
    assert_eq!(
        extract_dpi(&encoded.bytes, MediaKind::Png).expect("dpi extract"),
        dpi
    );
}

#[test]
fn webp_512_roundtrip_bit_exact_settings() {
    let source = fixture("img-512-webp-clean.webp");
    assert_eq!(sniff(&source), MediaKind::WebP);
    let image = decode_image(&source, MediaKind::WebP)
        .expect("source decodes")
        .image;
    assert_eq!(image.dimensions(), (512, 512));
    let icc = extract_icc(&source, MediaKind::WebP)
        .expect("icc extract")
        .bytes;

    // The 512 fixture is a lossy VP8 source: policy settings
    // say q90, the bytes are lossless VP8L (ADR-0124) and the
    // report must say so honestly.
    let encoded = encode_webp_with_metadata(&image, false, icc.as_deref(), MetadataPolicy::Strip)
        .expect("webp encodes");
    let report = &encoded.report;
    assert_eq!(report.settings, EncodeSettings::WebpLossy { quality: 90 });
    assert!(!report.source_lossless);
    assert!(report.actual_lossless);
    assert_eq!((report.width, report.height), (512, 512));
    assert!(report.exif_stripped);
    assert_eq!(report.icc_embedded, icc.is_some());

    let back = decode_back(&encoded.bytes, MediaKind::WebP);
    assert_eq!(back.dimensions(), (512, 512));
    assert_eq!(back.to_rgb8().as_raw(), image.to_rgb8().as_raw());
    assert_eq!(
        extract_icc(&encoded.bytes, MediaKind::WebP)
            .expect("icc extract")
            .bytes,
        icc
    );
    // WebP has no DPI carrier outside EXIF (ADR-0127).
    assert_eq!(
        extract_dpi(&encoded.bytes, MediaKind::WebP).expect("dpi extract"),
        None
    );
}

#[test]
fn icc_preserved_across_formats() {
    // Committed sRGB fixtures per format (P2-004): extract
    // the source profile, re-encode carrying it, and require
    // the output profile byte-identical from the outside.
    for (name, kind) in [
        ("jpeg-srgb.jpg", MediaKind::Jpeg),
        ("png-srgb.png", MediaKind::Png),
        ("webp-srgb.webp", MediaKind::WebP),
    ] {
        let source = icc_fixture(name);
        assert_eq!(sniff(&source), kind, "{name}");
        let profile = extract_icc(&source, kind)
            .expect("icc extract")
            .bytes
            .unwrap_or_else(|| panic!("{name} carries an ICC profile"));
        assert!(!profile.is_empty());
        let image = decode_image(&source, kind).expect("source decodes").image;
        let dims = image.dimensions();

        let (bytes, embedded) = match kind {
            MediaKind::Jpeg => {
                let out = encode_jpeg_with_metadata(
                    &image,
                    &source,
                    Some(&profile),
                    MetadataPolicy::Strip,
                )
                .expect("jpeg encodes");
                (out.bytes, out.report.icc_embedded)
            }
            MediaKind::Png => {
                let mask = GrayImage::new(dims.0, dims.1);
                let out =
                    encode_png_with_dpi(&image, &mask, Some(&profile), MetadataPolicy::Strip, None)
                        .expect("png encodes");
                (out.bytes, out.report.icc_embedded)
            }
            MediaKind::WebP => {
                let out =
                    encode_webp_with_metadata(&image, true, Some(&profile), MetadataPolicy::Strip)
                        .expect("webp encodes");
                (out.bytes, out.report.icc_embedded)
            }
            other => panic!("unexpected kind {other:?}"),
        };
        assert!(embedded, "{name} report says ICC embedded");
        let back = decode_back(&bytes, kind);
        assert_eq!(back.dimensions(), dims, "{name} dims preserved");
        assert_eq!(
            extract_icc(&bytes, kind).expect("icc extract").bytes,
            Some(profile),
            "{name} ICC byte-identical after roundtrip"
        );
    }
}

#[test]
fn dpi_preserved_jpeg_and_png() {
    // JPEG: patch the fixture's JFIF density to 300 dpi
    // (unit byte at 13, x/y density at 14..18 — the header
    // layout extract_dpi parses), then the encode must carry
    // it through and the outside extraction must agree.
    let mut source = fixture("img-512-jpg-clean.jpg");
    assert_eq!(&source[6..11], b"JFIF\0");
    source[13] = 1; // unit: dots per inch
    source[14..16].copy_from_slice(&300u16.to_be_bytes());
    source[16..18].copy_from_slice(&300u16.to_be_bytes());
    let dpi300 = Dpi::square(300).expect("300 dpi valid");
    assert_eq!(
        extract_dpi(&source, MediaKind::Jpeg).expect("dpi extract"),
        Some(dpi300)
    );
    let image = decode_image(&source, MediaKind::Jpeg)
        .expect("source decodes")
        .image;
    let encoded = encode_jpeg_with_metadata(&image, &source, None, MetadataPolicy::Strip)
        .expect("jpeg encodes");
    assert_eq!(encoded.report.dpi, Some(dpi300));
    assert_eq!(
        extract_dpi(&encoded.bytes, MediaKind::Jpeg).expect("dpi extract"),
        Some(dpi300)
    );
    assert_eq!(
        decode_back(&encoded.bytes, MediaKind::Jpeg).dimensions(),
        (512, 512)
    );

    // PNG: encode at 300 dpi, then re-encode preserving the
    // extracted resolution — the pipeline's actual flow.
    let source = fixture("img-512-png-clean.png");
    let image = decode_image(&source, MediaKind::Png)
        .expect("source decodes")
        .image;
    let mask = GrayImage::new(512, 512);
    let first = encode_png_with_dpi(&image, &mask, None, MetadataPolicy::Strip, Some(dpi300))
        .expect("png encodes");
    let carried = extract_dpi(&first.bytes, MediaKind::Png).expect("dpi extract");
    assert_eq!(carried, Some(dpi300));
    let second_image = decode_back(&first.bytes, MediaKind::Png);
    let second = encode_png_with_dpi(&second_image, &mask, None, MetadataPolicy::Strip, carried)
        .expect("png re-encodes");
    assert_eq!(second.report.dpi, Some(dpi300));
    assert_eq!(
        extract_dpi(&second.bytes, MediaKind::Png).expect("dpi extract"),
        Some(dpi300)
    );
}

#[test]
fn quality_settings_match_policy() {
    // The settings each encoder reports must be the policy
    // settings for that source (FR-Q-03 floors, format
    // preserved) — asserted against encode_policy directly,
    // not against literals copied from the encoders.
    let jpeg_policy = encode_policy(MediaKind::Jpeg, SourceTraits::default()).expect("jpeg policy");
    assert_eq!(jpeg_policy.output, MediaKind::Jpeg);
    jpeg_policy.validate().expect("jpeg policy valid");

    let png_policy = encode_policy(
        MediaKind::Png,
        SourceTraits {
            lossless: true,
            bit_depth: 8,
        },
    )
    .expect("png policy");
    assert_eq!(png_policy.output, MediaKind::Png);
    assert_eq!(
        png_policy.settings,
        EncodeSettings::PngLossless { bit_depth: 8 }
    );

    let webp_lossy = encode_policy(MediaKind::WebP, SourceTraits::default()).expect("webp policy");
    assert_eq!(webp_lossy.output, MediaKind::WebP);
    assert_eq!(
        webp_lossy.settings,
        EncodeSettings::WebpLossy { quality: 90 }
    );
    let webp_lossless = encode_policy(
        MediaKind::WebP,
        SourceTraits {
            lossless: true,
            bit_depth: 8,
        },
    )
    .expect("webp lossless policy");
    assert_eq!(webp_lossless.settings, EncodeSettings::WebpLossless);

    // And the reports from real encodes carry those settings.
    let source = fixture("img-512-png-clean.png");
    let image = decode_image(&source, MediaKind::Png)
        .expect("source decodes")
        .image;
    let mask = GrayImage::new(512, 512);
    let encoded =
        encode_png_with_dpi(&image, &mask, None, MetadataPolicy::Strip, None).expect("png encodes");
    assert_eq!(encoded.report.settings, png_policy.settings);
    assert!(encoded.report.summary().contains("png lossless 8-bit"));
}

#[test]
fn decode_back_rejects_wrong_kind() {
    // Format preservation is not just a sniff result: the
    // output bytes must refuse to decode as another format
    // (intake forces the kind, P2-002), so a swapped-format
    // output can never pass a downstream decode unnoticed.
    let source = fixture("img-512-png-clean.png");
    let image = decode_image(&source, MediaKind::Png)
        .expect("source decodes")
        .image;
    let mask = GrayImage::new(512, 512);
    let encoded =
        encode_png_with_dpi(&image, &mask, None, MetadataPolicy::Strip, None).expect("png encodes");
    assert!(decode_image(&encoded.bytes, MediaKind::Jpeg).is_err());
    assert!(decode_image(&encoded.bytes, MediaKind::WebP).is_err());
    assert!(decode_image(&encoded.bytes, MediaKind::Png).is_ok());
}
