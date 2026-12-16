//! P2-072: PSNR validated against committed reference vectors.
//! The vectors were produced by an independent numpy
//! implementation (`scripts/gen_psnr_vectors.py`, ADR-0134); the
//! test images are rebuilt here from the same formulas so the
//! pixels are byte-identical, and every score must match the
//! stored expectation to 4 decimals (the ticket AC). A stored
//! `"inf"` expectation means MSE == 0 and the Rust score must be
//! exactly `f32::INFINITY`.

use std::path::PathBuf;

use detag_engine::metrics::{psnr, psnr_complement};
use image::{GrayImage, Luma};

fn gray_fn(w: u32, h: u32, f: impl Fn(u32, u32) -> u8) -> GrayImage {
    let mut img = GrayImage::new(w, h);
    for y in 0..h {
        for x in 0..w {
            img.put_pixel(x, y, Luma([f(x, y)]));
        }
    }
    img
}

fn gradient(w: u32, h: u32) -> GrayImage {
    gray_fn(w, h, |x, y| ((x * 3 + y * 7) % 256) as u8)
}

fn checker(w: u32, h: u32) -> GrayImage {
    gray_fn(
        w,
        h,
        |x, y| {
            if ((x / 8) + (y / 8)) % 2 == 1 {
                255
            } else {
                0
            }
        },
    )
}

fn lcg_noise(w: u32, h: u32, seed: i64) -> GrayImage {
    let mut state = seed;
    let mut img = GrayImage::new(w, h);
    for y in 0..h {
        for x in 0..w {
            state = (1103515245 * state + 12345) % (1i64 << 31);
            img.put_pixel(x, y, Luma([((state >> 16) % 256) as u8]));
        }
    }
    img
}

fn sine(w: u32, h: u32, phase: f64) -> GrayImage {
    gray_fn(w, h, |x, y| {
        (127.5 + 127.5 * ((x as f64 + phase) / 9.0).sin() * (y as f64 / 11.0).cos()).round() as u8
    })
}

fn plus(img: &GrayImage, delta: u8) -> GrayImage {
    gray_fn(img.width(), img.height(), |x, y| {
        img.get_pixel(x, y)[0].saturating_add(delta)
    })
}

fn case_images(name: &str) -> (GrayImage, GrayImage, Option<GrayImage>) {
    match name {
        "identical_gradient" => {
            let g = gradient(64, 64);
            (g.clone(), g, None)
        }
        "black_vs_white" => (
            GrayImage::from_pixel(32, 32, Luma([0])),
            GrayImage::from_pixel(32, 32, Luma([255])),
            None,
        ),
        "gradient_vs_gradient_plus10" => {
            let g = gradient(64, 64);
            let b = plus(&g, 10);
            (g, b, None)
        }
        "gradient_vs_checker" => (gradient(64, 64), checker(64, 64), None),
        "noise_vs_noise_shifted" => {
            let n = lcg_noise(64, 64, 42);
            let shifted = gray_fn(64, 64, |x, y| n.get_pixel((x + 63) % 64, y)[0]);
            (n, shifted, None)
        }
        "noise_vs_independent_noise" => (lcg_noise(64, 64, 42), lcg_noise(64, 64, 1337), None),
        "sine_vs_sine_phase" => (sine(96, 80, 0.0), sine(96, 80, 3.0), None),
        "small_16x16_gradient" => {
            let g = gradient(16, 16);
            let b = plus(&g, 25);
            (g, b, None)
        }
        "complement_damage_inside_mask" | "complement_damage_outside_mask" => {
            let g = gradient(64, 64);
            let mut b = g.clone();
            let mut mask = GrayImage::from_pixel(64, 64, Luma([0]));
            for y in 20..44 {
                for x in 20..44 {
                    mask.put_pixel(x, y, Luma([255]));
                }
            }
            if name == "complement_damage_inside_mask" {
                for y in 20..44 {
                    for x in 20..44 {
                        let v = b.get_pixel(x, y)[0];
                        b.put_pixel(x, y, Luma([255 - v]));
                    }
                }
            } else {
                for y in 0..10 {
                    for x in 0..10 {
                        let v = b.get_pixel(x, y)[0];
                        b.put_pixel(x, y, Luma([255 - v]));
                    }
                }
            }
            (g, b, Some(mask))
        }
        "complement_half_mask_plus10" => {
            let g = gradient(64, 64);
            let b = plus(&g, 10);
            let mut mask = GrayImage::from_pixel(64, 64, Luma([0]));
            for y in 0..64 {
                for x in 32..64 {
                    mask.put_pixel(x, y, Luma([255]));
                }
            }
            (g, b, Some(mask))
        }
        other => panic!("unknown psnr vector case {other}"),
    }
}

#[test]
fn psnr_matches_committed_reference_vectors() {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/psnr-vectors.json");
    let raw = std::fs::read_to_string(&path).expect("read psnr vectors");
    let doc: serde_json::Value = serde_json::from_str(&raw).expect("parse psnr vectors");
    let cases = doc["cases"].as_array().expect("cases array");
    assert!(cases.len() >= 11, "vector set must not shrink silently");
    for case in cases {
        let name = case["name"].as_str().expect("name");
        let kind = case["kind"].as_str().expect("kind");
        let expected = match &case["expected"] {
            serde_json::Value::String(s) if s == "inf" => f64::INFINITY,
            v => v.as_f64().expect("expected"),
        };
        let (a, b, mask) = case_images(name);
        assert_eq!(a.width() as u64, case["width"].as_u64().expect("width"));
        assert_eq!(a.height() as u64, case["height"].as_u64().expect("height"));
        let got = match (kind, &mask) {
            ("full", None) => psnr(&a, &b).expect("psnr"),
            ("complement", Some(m)) => psnr_complement(&a, &b, m).expect("psnr_complement"),
            other => panic!("case {name}: unexpected kind/mask {other:?}"),
        };
        if expected.is_infinite() {
            assert_eq!(got, f32::INFINITY, "case {name}: MSE 0 must be +inf");
        } else {
            assert!(
                (got as f64 - expected).abs() < 5e-5,
                "case {name}: got {got:.6}, expected {expected:.6} (4-decimal match required)"
            );
        }
    }
}
