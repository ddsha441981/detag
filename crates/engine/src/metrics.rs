//! detag-engine::metrics — image quality metrics (P2-045, ADR-0107,
//! FR-D-02): minimal luminance PSNR + windowed SSIM, mask-aware.
//!
//! Both metrics work on grayscale (luminance) images: the engine's
//! quality floors are defined on luminance (the quality policy §2),
//! and colour fidelity is the composite's job (the composite is
//! bit-exact outside the mask by construction, P2-045). PSNR is
//! `10 * log10(255^2 / MSE)`; SSIM is the standard Wang et al.
//! formula with a uniform 11x11 window (C1 = (0.01*255)^2,
//! C2 = (0.03*255)^2), local statistics via summed-area tables,
//! averaged over the whole image — or over the masked pixels only
//! for the `*_masked` variants. Identical images score PSNR
//! `f32::INFINITY` and SSIM exactly 1.0 (up to float error).
//!
//! No production caller yet (the pipeline wires the metrics in
//! P2-057's golden suite; the parse-only precedent) — the metrics
//! are proven by the unit tests here and by the P2-045 integration
//! test, which gates the flat-fixture inpaint on masked-region
//! PSNR >= 38 dB (ADR-0107 §3).

use image::GrayImage;
use thiserror::Error;

/// Failures of the quality metrics.
#[derive(Debug, Error)]
pub enum MetricsError {
    /// The two images have different dimensions.
    #[error("metric inputs have different dimensions: {0}x{1} vs {2}x{3}")]
    ShapeMismatch(u32, u32, u32, u32),
    /// An input image has a zero dimension.
    #[error("metric input is empty ({0}x{1})")]
    EmptyImage(u32, u32),
    /// The mask has different dimensions than the images.
    #[error("metric mask has different dimensions than the images: {0}x{1} vs {2}x{3}")]
    MaskMismatch(u32, u32, u32, u32),
    /// The mask selects no pixel (no pixel `>= 128`).
    #[error("metric mask selects no pixels")]
    EmptyMask,
    /// The mask complement selects no pixel (every pixel `>= 128`):
    /// a complement metric over zero pixels must fail closed, never
    /// report a vacuous perfect score (P2-071).
    #[error("metric mask complement selects no pixels")]
    EmptyComplement,
    /// A computed metric came out non-finite where only a real
    /// number (or PSNR `+inf`) is meaningful (P2-073 guard).
    #[error("metric computation produced a non-finite value")]
    NonFinite,
}

/// SSIM window side in px (Wang et al. use 11x11; at image edges
/// the window clamps to the image, so small images still work).
pub const SSIM_WINDOW: u32 = 11;

/// SSIM stabiliser C1 = (K1 * 255)^2 with K1 = 0.01.
pub const SSIM_C1: f64 = 6.5025;

/// SSIM stabiliser C2 = (K2 * 255)^2 with K2 = 0.03.
pub const SSIM_C2: f64 = 58.5225;

/// A pixel counts as masked when its mask value is `>=` this
/// (the binary-mask convention: 0 = keep, 255 = remove).
pub const MASK_THRESHOLD: u8 = 128;

fn check_pair(a: &GrayImage, b: &GrayImage) -> Result<(), MetricsError> {
    let (aw, ah) = a.dimensions();
    let (bw, bh) = b.dimensions();
    if aw == 0 || ah == 0 {
        return Err(MetricsError::EmptyImage(aw, ah));
    }
    if bw == 0 || bh == 0 {
        return Err(MetricsError::EmptyImage(bw, bh));
    }
    if (aw, ah) != (bw, bh) {
        return Err(MetricsError::ShapeMismatch(aw, ah, bw, bh));
    }
    Ok(())
}

fn check_mask(a: &GrayImage, mask: &GrayImage) -> Result<(), MetricsError> {
    let (aw, ah) = a.dimensions();
    let (mw, mh) = mask.dimensions();
    if (aw, ah) != (mw, mh) {
        return Err(MetricsError::MaskMismatch(mw, mh, aw, ah));
    }
    Ok(())
}

/// Peak signal-to-noise ratio of `a` vs `b` in dB
/// (`10 * log10(255^2 / MSE)`); `f32::INFINITY` when the images
/// are identical (MSE == 0).
pub fn psnr(a: &GrayImage, b: &GrayImage) -> Result<f32, MetricsError> {
    check_pair(a, b)?;
    let mut sum_sq: f64 = 0.0;
    for (x, y, px) in a.enumerate_pixels() {
        let d = px[0] as f64 - b.get_pixel(x, y)[0] as f64;
        sum_sq += d * d;
    }
    let n = (a.width() * a.height()) as f64;
    let mse = sum_sq / n;
    Ok(if mse == 0.0 {
        f32::INFINITY
    } else {
        (10.0 * (255.0f64 * 255.0 / mse).log10()) as f32
    })
}

/// Masked PSNR: the MSE is taken over the masked pixels only
/// (mask `>= 128`), so the number reads the inpainted region
/// against ground truth and says nothing about the untouched
/// rest. `f32::INFINITY` when every masked pixel matches exactly.
/// An empty mask (no pixel `>= 128`) is an error, not a vacuous
/// infinity — a caller that gates on this number must not pass a
/// mask that selects nothing.
pub fn psnr_masked(a: &GrayImage, b: &GrayImage, mask: &GrayImage) -> Result<f32, MetricsError> {
    check_pair(a, b)?;
    check_mask(a, mask)?;
    let mut sum_sq: f64 = 0.0;
    let mut n: u64 = 0;
    for (x, y, px) in a.enumerate_pixels() {
        if mask.get_pixel(x, y)[0] < MASK_THRESHOLD {
            continue;
        }
        let d = px[0] as f64 - b.get_pixel(x, y)[0] as f64;
        sum_sq += d * d;
        n += 1;
    }
    if n == 0 {
        return Err(MetricsError::EmptyMask);
    }
    Ok(mse_to_psnr(sum_sq / n as f64))
}

/// MSE (grey-levels squared) to PSNR dB; zero MSE is `+inf`,
/// never a capped finite number a gate could misread.
fn mse_to_psnr(mse: f64) -> f32 {
    if mse == 0.0 {
        f32::INFINITY
    } else {
        (10.0 * (255.0f64 * 255.0 / mse).log10()) as f32
    }
}

/// Complement PSNR (P2-072, FR-D-02): the MSE is taken over the
/// unmasked pixels only (mask `< 128`), which is how the quality
/// policy §2 scores input vs output outside the removed area
/// (floor [`crate::thresholds::PSNR_FLOOR_DB`]). Damage fully
/// inside the mask scores `f32::INFINITY` — unlike the gaussian
/// SSIM complement there is no window bleed. A mask covering
/// every pixel is [`MetricsError::EmptyComplement`], never a
/// vacuous infinity. Validated to 4 decimals against the
/// committed reference vectors
/// (`tests/fixtures/psnr-vectors.json`, generated by
/// `scripts/gen_psnr_vectors.py`, ADR-0134).
pub fn psnr_complement(
    a: &GrayImage,
    b: &GrayImage,
    mask: &GrayImage,
) -> Result<f32, MetricsError> {
    check_pair(a, b)?;
    check_mask(a, mask)?;
    let mut sum_sq: f64 = 0.0;
    let mut n: u64 = 0;
    for (x, y, px) in a.enumerate_pixels() {
        if mask.get_pixel(x, y)[0] >= MASK_THRESHOLD {
            continue;
        }
        let d = px[0] as f64 - b.get_pixel(x, y)[0] as f64;
        sum_sq += d * d;
        n += 1;
    }
    if n == 0 {
        return Err(MetricsError::EmptyComplement);
    }
    Ok(mse_to_psnr(sum_sq / n as f64))
}

/// A summed-area table (integral image) over one `f64` channel:
/// `table[(y+1) * (w+1) + (x+1)]` holds the sum of `values` over
/// the rectangle `[0..=x] x [0..=y]`, so any window sum is four
/// lookups. Built once per SSIM call; the five tables (x, y, x^2,
/// y^2, xy) make the per-pixel window statistics O(1).
struct IntegralImage {
    width: usize,
    table: Vec<f64>,
}

impl IntegralImage {
    fn new(width: usize, height: usize, values: &[f64]) -> Self {
        debug_assert_eq!(values.len(), width * height);
        let mut table = vec![0.0f64; (width + 1) * (height + 1)];
        for y in 0..height {
            let mut row_sum = 0.0f64;
            for x in 0..width {
                row_sum += values[y * width + x];
                table[(y + 1) * (width + 1) + (x + 1)] = table[y * (width + 1) + (x + 1)] + row_sum;
            }
        }
        Self { width, table }
    }

    /// Sum over the inclusive rectangle `[x0..=x1] x [y0..=y1]`.
    fn sum(&self, x0: usize, y0: usize, x1: usize, y1: usize) -> f64 {
        let w = self.width + 1;
        self.table[(y1 + 1) * w + (x1 + 1)]
            - self.table[y0 * w + (x1 + 1)]
            - self.table[(y1 + 1) * w + x0]
            + self.table[y0 * w + x0]
    }
}

/// Mean windowed SSIM of `a` vs `b` (Wang et al., uniform 11x11
/// window clamped at the edges, C1/C2 as above). 1.0 for identical
/// images (up to float error); near 0 for unrelated images (black
/// vs white scores ~0.0001: the luminance term collapses while the
/// contrast/structure term stays 1 on flat images).
pub fn ssim(a: &GrayImage, b: &GrayImage) -> Result<f32, MetricsError> {
    check_pair(a, b)?;
    let (w, h) = (a.width() as usize, a.height() as usize);
    let n = w * h;
    let mut x = vec![0.0f64; n];
    let mut y = vec![0.0f64; n];
    for (i, px) in a.pixels().enumerate() {
        x[i] = px[0] as f64;
    }
    for (i, px) in b.pixels().enumerate() {
        y[i] = px[0] as f64;
    }
    let x2: Vec<f64> = x.iter().map(|v| v * v).collect();
    let y2: Vec<f64> = y.iter().map(|v| v * v).collect();
    let xy: Vec<f64> = x.iter().zip(&y).map(|(a, b)| a * b).collect();
    let ix = IntegralImage::new(w, h, &x);
    let iy = IntegralImage::new(w, h, &y);
    let ix2 = IntegralImage::new(w, h, &x2);
    let iy2 = IntegralImage::new(w, h, &y2);
    let ixy = IntegralImage::new(w, h, &xy);
    let half = (SSIM_WINDOW / 2) as usize;
    let mut total = 0.0f64;
    for py in 0..h {
        for px in 0..w {
            let x0 = px.saturating_sub(half);
            let y0 = py.saturating_sub(half);
            let x1 = (px + half).min(w - 1);
            let y1 = (py + half).min(h - 1);
            let count = ((x1 - x0 + 1) * (y1 - y0 + 1)) as f64;
            let mux = ix.sum(x0, y0, x1, y1) / count;
            let muy = iy.sum(x0, y0, x1, y1) / count;
            let varx = (ix2.sum(x0, y0, x1, y1) / count - mux * mux).max(0.0);
            let vary = (iy2.sum(x0, y0, x1, y1) / count - muy * muy).max(0.0);
            let cov = ixy.sum(x0, y0, x1, y1) / count - mux * muy;
            let num = (2.0 * mux * muy + SSIM_C1) * (2.0 * cov + SSIM_C2);
            let den = (mux * mux + muy * muy + SSIM_C1) * (varx + vary + SSIM_C2);
            total += num / den;
        }
    }
    Ok((total / n as f64) as f32)
}

/// Masked SSIM: the per-pixel SSIM map (same windowed formula as
/// [`ssim`]) averaged over the masked pixels only (mask `>= 128`).
/// An empty mask is an error, like [`psnr_masked`].
pub fn ssim_masked(a: &GrayImage, b: &GrayImage, mask: &GrayImage) -> Result<f32, MetricsError> {
    check_pair(a, b)?;
    check_mask(a, mask)?;
    let (w, h) = (a.width() as usize, a.height() as usize);
    let n = w * h;
    let mut x = vec![0.0f64; n];
    let mut y = vec![0.0f64; n];
    for (i, px) in a.pixels().enumerate() {
        x[i] = px[0] as f64;
    }
    for (i, px) in b.pixels().enumerate() {
        y[i] = px[0] as f64;
    }
    let x2: Vec<f64> = x.iter().map(|v| v * v).collect();
    let y2: Vec<f64> = y.iter().map(|v| v * v).collect();
    let xy: Vec<f64> = x.iter().zip(&y).map(|(a, b)| a * b).collect();
    let ix = IntegralImage::new(w, h, &x);
    let iy = IntegralImage::new(w, h, &y);
    let ix2 = IntegralImage::new(w, h, &x2);
    let iy2 = IntegralImage::new(w, h, &y2);
    let ixy = IntegralImage::new(w, h, &xy);
    let half = (SSIM_WINDOW / 2) as usize;
    let mut total = 0.0f64;
    let mut count_masked: u64 = 0;
    for py in 0..h {
        for px in 0..w {
            if mask.get_pixel(px as u32, py as u32)[0] < MASK_THRESHOLD {
                continue;
            }
            let x0 = px.saturating_sub(half);
            let y0 = py.saturating_sub(half);
            let x1 = (px + half).min(w - 1);
            let y1 = (py + half).min(h - 1);
            let count = ((x1 - x0 + 1) * (y1 - y0 + 1)) as f64;
            let mux = ix.sum(x0, y0, x1, y1) / count;
            let muy = iy.sum(x0, y0, x1, y1) / count;
            let varx = (ix2.sum(x0, y0, x1, y1) / count - mux * mux).max(0.0);
            let vary = (iy2.sum(x0, y0, x1, y1) / count - muy * muy).max(0.0);
            let cov = ixy.sum(x0, y0, x1, y1) / count - mux * muy;
            let num = (2.0 * mux * muy + SSIM_C1) * (2.0 * cov + SSIM_C2);
            let den = (mux * mux + muy * muy + SSIM_C1) * (varx + vary + SSIM_C2);
            total += num / den;
            count_masked += 1;
        }
    }
    if count_masked == 0 {
        return Err(MetricsError::EmptyMask);
    }
    Ok((total / count_masked as f64) as f32)
}

/// Gaussian sigma of the P2-071 SSIM window (Wang et al. use an
/// 11x11 gaussian with sigma 1.5).
pub const SSIM_GAUSSIAN_SIGMA: f64 = 1.5;

/// The normalised 11-tap gaussian kernel (sigma
/// [`SSIM_GAUSSIAN_SIGMA`]) shared by both axes.
fn gaussian_kernel() -> [f64; SSIM_WINDOW as usize] {
    let half = (SSIM_WINDOW / 2) as i32;
    let mut k = [0.0f64; SSIM_WINDOW as usize];
    let mut sum = 0.0f64;
    for (i, tap) in k.iter_mut().enumerate() {
        let x = (i as i32 - half) as f64;
        *tap = (-(x * x) / (2.0 * SSIM_GAUSSIAN_SIGMA * SSIM_GAUSSIAN_SIGMA)).exp();
        sum += *tap;
    }
    for tap in k.iter_mut() {
        *tap /= sum;
    }
    k
}

/// Separable gaussian blur with edge replication (clamped indices;
/// clamped samples carry their full kernel weight, no
/// renormalisation). This exact convention is what the committed
/// reference vectors pin (P2-071, ADR-0133).
fn gaussian_blur(values: &[f64], w: usize, h: usize, k: &[f64; SSIM_WINDOW as usize]) -> Vec<f64> {
    let half = (SSIM_WINDOW / 2) as isize;
    let mut tmp = vec![0.0f64; w * h];
    for y in 0..h {
        for x in 0..w {
            let mut acc = 0.0f64;
            for (i, weight) in k.iter().enumerate() {
                let sx = (x as isize + i as isize - half).clamp(0, w as isize - 1) as usize;
                acc += weight * values[y * w + sx];
            }
            tmp[y * w + x] = acc;
        }
    }
    let mut out = vec![0.0f64; w * h];
    for y in 0..h {
        for x in 0..w {
            let mut acc = 0.0f64;
            for (i, weight) in k.iter().enumerate() {
                let sy = (y as isize + i as isize - half).clamp(0, h as isize - 1) as usize;
                acc += weight * tmp[sy * w + x];
            }
            out[y * w + x] = acc;
        }
    }
    out
}

/// The per-pixel gaussian-window SSIM map (P2-071): local
/// statistics from gaussian-weighted means/variances/covariance,
/// same C1/C2 stabilisers as [`ssim`].
fn ssim_gaussian_map(a: &GrayImage, b: &GrayImage) -> Vec<f64> {
    let (w, h) = (a.width() as usize, a.height() as usize);
    let n = w * h;
    let mut x = vec![0.0f64; n];
    let mut y = vec![0.0f64; n];
    for (i, px) in a.pixels().enumerate() {
        x[i] = px[0] as f64;
    }
    for (i, px) in b.pixels().enumerate() {
        y[i] = px[0] as f64;
    }
    let x2: Vec<f64> = x.iter().map(|v| v * v).collect();
    let y2: Vec<f64> = y.iter().map(|v| v * v).collect();
    let xy: Vec<f64> = x.iter().zip(&y).map(|(p, q)| p * q).collect();
    let k = gaussian_kernel();
    let mux = gaussian_blur(&x, w, h, &k);
    let muy = gaussian_blur(&y, w, h, &k);
    let ex2 = gaussian_blur(&x2, w, h, &k);
    let ey2 = gaussian_blur(&y2, w, h, &k);
    let exy = gaussian_blur(&xy, w, h, &k);
    (0..n)
        .map(|i| {
            let varx = (ex2[i] - mux[i] * mux[i]).max(0.0);
            let vary = (ey2[i] - muy[i] * muy[i]).max(0.0);
            let cov = exy[i] - mux[i] * muy[i];
            let num = (2.0 * mux[i] * muy[i] + SSIM_C1) * (2.0 * cov + SSIM_C2);
            let den = (mux[i] * mux[i] + muy[i] * muy[i] + SSIM_C1) * (varx + vary + SSIM_C2);
            num / den
        })
        .collect()
}

/// Mean gaussian-window SSIM of `a` vs `b` (P2-071, FR-D-02):
/// Wang et al. 11x11 gaussian (sigma 1.5) on luminance, edge
/// replication. Validated to 4 decimals against the committed
/// reference vectors (`tests/fixtures/ssim-vectors.json`, generated
/// by `scripts/gen_ssim_vectors.py`). This is the quality-gate
/// SSIM; the uniform-window [`ssim`] stays for the inpaint-region
/// checks that already pin it.
pub fn ssim_gaussian(a: &GrayImage, b: &GrayImage) -> Result<f32, MetricsError> {
    check_pair(a, b)?;
    let map = ssim_gaussian_map(a, b);
    Ok((map.iter().sum::<f64>() / map.len() as f64) as f32)
}

/// Gaussian SSIM restricted to the mask complement (P2-071): the
/// SSIM map averaged over the unmasked pixels only (mask `< 128`),
/// which is how the quality policy scores the untouched region
/// (input vs output outside the removed area). Windows near the
/// mask border still see masked pixels — that bleed is part of the
/// pinned convention, not an accident. A mask covering every pixel
/// is [`MetricsError::EmptyComplement`], never a vacuous 1.0.
pub fn ssim_gaussian_complement(
    a: &GrayImage,
    b: &GrayImage,
    mask: &GrayImage,
) -> Result<f32, MetricsError> {
    check_pair(a, b)?;
    check_mask(a, mask)?;
    let map = ssim_gaussian_map(a, b);
    let mut total = 0.0f64;
    let mut count: u64 = 0;
    for (i, px) in mask.pixels().enumerate() {
        if px[0] < MASK_THRESHOLD {
            total += map[i];
            count += 1;
        }
    }
    if count == 0 {
        return Err(MetricsError::EmptyComplement);
    }
    Ok((total / count as f64) as f32)
}

/// Why pixel metrics were skipped or read differently than the
/// plain complement case (P2-073). Serialised into the quality
/// report by P2-075; the gate (P2-076) decides what each note
/// means for pass/fail — the service only states the facts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MetricsNote {
    /// The mask covers every pixel: there is no untouched region
    /// to score, so both pixel metrics are `None` — never a
    /// vacuous perfect score (quality policy §2 measures the
    /// complement; an empty complement proves nothing).
    FullyMasked,
    /// The mask selects nothing: the complement is the whole
    /// frame, so the metrics read whole-image input vs output.
    EmptyMask,
}

/// Masked metric service result (P2-073, FR-D-02): the quality
/// policy §2 pair — gaussian SSIM + PSNR on the mask complement —
/// composed from input/output/mask in one call, with the pixel
/// counts a report needs to interpret them. Field names match the
/// §5 report schema (`ssim_unmasked`, `psnr_unmasked_db`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MaskedMetrics {
    /// Gaussian SSIM over unmasked pixels; `None` iff fully masked.
    pub ssim_unmasked: Option<f32>,
    /// PSNR dB over unmasked pixels (`+inf` when the complement is
    /// bit-identical); `None` iff fully masked.
    pub psnr_unmasked_db: Option<f32>,
    /// Pixels the mask selects (mask `>= 128`).
    pub masked_pixels: u64,
    /// Pixels scored (mask `< 128`).
    pub unmasked_pixels: u64,
    /// Edge-case note, if any.
    pub note: Option<MetricsNote>,
}

/// Compose input/output/mask into [`MaskedMetrics`] (P2-073).
///
/// Guards: dimension mismatches are errors (resolution is never
/// changed, policy §1.2); a fully-masked frame skips the pixel
/// metrics with [`MetricsNote::FullyMasked`] instead of erroring,
/// so a job whose removal legitimately covers the frame still
/// gets a truthful report; an empty mask scores the whole frame
/// with [`MetricsNote::EmptyMask`]. Non-finite guard: SSIM must be
/// finite and PSNR must not be NaN — `+inf` PSNR is the pinned
/// identical-complement value, anything else non-finite is
/// [`MetricsError::NonFinite`] rather than a number a gate could
/// misread.
pub fn masked_metrics(
    input: &GrayImage,
    output: &GrayImage,
    mask: &GrayImage,
) -> Result<MaskedMetrics, MetricsError> {
    check_pair(input, output)?;
    check_mask(input, mask)?;
    let masked = mask.pixels().filter(|px| px[0] >= MASK_THRESHOLD).count() as u64;
    let total = input.width() as u64 * input.height() as u64;
    let unmasked = total - masked;
    if unmasked == 0 {
        return Ok(MaskedMetrics {
            ssim_unmasked: None,
            psnr_unmasked_db: None,
            masked_pixels: masked,
            unmasked_pixels: 0,
            note: Some(MetricsNote::FullyMasked),
        });
    }
    let ssim = ssim_gaussian_complement(input, output, mask)?;
    let psnr = psnr_complement(input, output, mask)?;
    if !ssim.is_finite() || psnr.is_nan() {
        return Err(MetricsError::NonFinite);
    }
    Ok(MaskedMetrics {
        ssim_unmasked: Some(ssim),
        psnr_unmasked_db: Some(psnr),
        masked_pixels: masked,
        unmasked_pixels: unmasked,
        note: if masked == 0 {
            Some(MetricsNote::EmptyMask)
        } else {
            None
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{GrayImage, Luma};

    fn gray(w: u32, h: u32, v: u8) -> GrayImage {
        GrayImage::from_pixel(w, h, Luma([v]))
    }

    fn gray_fn(w: u32, h: u32, f: impl Fn(u32, u32) -> u8) -> GrayImage {
        let mut img = GrayImage::new(w, h);
        for y in 0..h {
            for x in 0..w {
                img.put_pixel(x, y, Luma([f(x, y)]));
            }
        }
        img
    }

    #[test]
    fn identical_images_score_perfect() {
        let a = gray_fn(64, 64, |x, y| ((x * 3 + y * 7) % 256) as u8);
        let b = a.clone();
        assert_eq!(psnr(&a, &b).expect("psnr"), f32::INFINITY);
        let s = ssim(&a, &b).expect("ssim");
        assert!(
            (s - 1.0).abs() < 1e-5,
            "identical SSIM must be 1.0, got {s}"
        );
    }

    #[test]
    fn black_vs_white_psnr_is_zero_and_ssim_near_zero() {
        let black = gray(32, 32, 0);
        let white = gray(32, 32, 255);
        let p = psnr(&black, &white).expect("psnr");
        assert!((p - 0.0).abs() < 1e-4, "MSE 255^2 => 0 dB, got {p}");
        let s = ssim(&black, &white).expect("ssim");
        assert!(s < 0.01, "black vs white SSIM must be near 0, got {s}");
        assert!(s >= 0.0, "SSIM must not go negative, got {s}");
    }

    #[test]
    fn psnr_matches_hand_computed_mse() {
        // 4x4, one pixel differs by 1: MSE = 1/16, PSNR =
        // 10*log10(255^2 * 16) = 10*log10(1040400) ≈ 60.17 dB.
        let mut a = gray(4, 4, 100);
        let mut b = gray(4, 4, 100);
        b.put_pixel(2, 2, Luma([101]));
        let p = psnr(&a, &b).expect("psnr");
        let expected = 10.0 * (255.0f64 * 255.0 * 16.0).log10();
        assert!(
            (p as f64 - expected).abs() < 1e-3,
            "got {p}, want {expected}"
        );
        a.put_pixel(2, 2, Luma([101]));
        assert_eq!(psnr(&a, &b).expect("psnr"), f32::INFINITY);
    }

    #[test]
    fn psnr_masked_reads_only_the_mask() {
        // 8x8: masked 2x2 block differs by 10, rest identical.
        // Masked MSE = 100, PSNR = 10*log10(255^2/100) ≈ 28.13 dB;
        // whole-image PSNR would be 10*log10(255^2/(100*4/64)) ≈ 40.17.
        let a = gray(8, 8, 100);
        let mut b = gray(8, 8, 100);
        let mut mask = gray(8, 8, 0);
        for y in 2..4 {
            for x in 2..4 {
                b.put_pixel(x, y, Luma([110]));
                mask.put_pixel(x, y, Luma([255]));
            }
        }
        let p = psnr_masked(&a, &b, &mask).expect("masked psnr");
        let expected = 10.0 * (255.0f64 * 255.0 / 100.0).log10();
        assert!(
            (p as f64 - expected).abs() < 1e-3,
            "got {p}, want {expected}"
        );
        // The whole-image number is higher (the error is diluted).
        let whole = psnr(&a, &b).expect("psnr");
        assert!(whole > p, "whole {whole} must exceed masked {p}");
    }

    #[test]
    fn ssim_masked_matches_ssim_on_a_full_mask() {
        let a = gray_fn(32, 32, |x, y| ((x + y * 2) % 200) as u8);
        let mut b = a.clone();
        b.put_pixel(5, 5, Luma([0]));
        let full = gray(32, 32, 255);
        let s = ssim(&a, &b).expect("ssim");
        let sm = ssim_masked(&a, &b, &full).expect("masked ssim");
        assert!(
            (s - sm).abs() < 1e-5,
            "full mask must equal whole: {s} vs {sm}"
        );
    }

    #[test]
    fn shape_mismatch_and_empty_mask_fail_closed() {
        let a = gray(8, 8, 100);
        let b = gray(9, 8, 100);
        assert!(matches!(psnr(&a, &b), Err(MetricsError::ShapeMismatch(..))));
        assert!(matches!(ssim(&a, &b), Err(MetricsError::ShapeMismatch(..))));
        let mask = gray(8, 8, 0);
        assert!(matches!(
            psnr_masked(&a, &a, &mask),
            Err(MetricsError::EmptyMask)
        ));
        assert!(matches!(
            ssim_masked(&a, &a, &mask),
            Err(MetricsError::EmptyMask)
        ));
        let wrong_mask = gray(7, 8, 255);
        assert!(matches!(
            psnr_masked(&a, &a, &wrong_mask),
            Err(MetricsError::MaskMismatch(..))
        ));
    }

    #[test]
    fn ssim_is_bounded_and_symmetric() {
        let a = gray_fn(48, 48, |x, y| ((x * x + y) % 256) as u8);
        let b = gray_fn(48, 48, |x, y| ((x + y * y) % 256) as u8);
        let sab = ssim(&a, &b).expect("ssim ab");
        let sba = ssim(&b, &a).expect("ssim ba");
        assert!(
            (sab - sba).abs() < 1e-5,
            "SSIM must be symmetric: {sab} vs {sba}"
        );
        assert!(
            (-1.0..=1.0).contains(&sab),
            "SSIM must be in [-1, 1], got {sab}"
        );
    }

    #[test]
    fn ssim_gaussian_identical_is_one_and_symmetric() {
        let a = gray_fn(64, 64, |x, y| ((x * 3 + y * 7) % 256) as u8);
        let s = ssim_gaussian(&a, &a).expect("gaussian ssim");
        assert!((s - 1.0).abs() < 1e-5, "identical must be 1.0, got {s}");
        let b = gray_fn(64, 64, |x, y| ((x + y * y) % 256) as u8);
        let sab = ssim_gaussian(&a, &b).expect("ab");
        let sba = ssim_gaussian(&b, &a).expect("ba");
        assert!((sab - sba).abs() < 1e-5, "symmetric: {sab} vs {sba}");
        assert!((-1.0..=1.0).contains(&sab), "bounded: {sab}");
    }

    #[test]
    fn ssim_gaussian_complement_empty_mask_is_whole_and_full_mask_errors() {
        let a = gray_fn(32, 32, |x, y| ((x + y * 2) % 200) as u8);
        let mut b = a.clone();
        b.put_pixel(5, 5, Luma([0]));
        let empty = gray(32, 32, 0);
        let whole = ssim_gaussian(&a, &b).expect("whole");
        let comp = ssim_gaussian_complement(&a, &b, &empty).expect("complement");
        assert!(
            (whole - comp).abs() < 1e-5,
            "empty mask complement = whole: {whole} vs {comp}"
        );
        let full = gray(32, 32, 255);
        assert!(matches!(
            ssim_gaussian_complement(&a, &b, &full),
            Err(MetricsError::EmptyComplement)
        ));
        let wrong = gray(31, 32, 0);
        assert!(matches!(
            ssim_gaussian_complement(&a, &b, &wrong),
            Err(MetricsError::MaskMismatch(..))
        ));
    }

    #[test]
    fn psnr_complement_reads_only_the_unmasked_region() {
        // 8x8: masked 2x2 block differs by 10, rest identical.
        // Complement MSE = 0 => +inf, however bad the mask is.
        let a = gray(8, 8, 100);
        let mut b = gray(8, 8, 100);
        let mut mask = gray(8, 8, 0);
        for y in 2..4 {
            for x in 2..4 {
                b.put_pixel(x, y, Luma([110]));
                mask.put_pixel(x, y, Luma([255]));
            }
        }
        assert_eq!(
            psnr_complement(&a, &b, &mask).expect("complement psnr"),
            f32::INFINITY
        );
        // One unmasked pixel off by 10: MSE = 100/60.
        b.put_pixel(0, 0, Luma([110]));
        let p = psnr_complement(&a, &b, &mask).expect("complement psnr");
        let expected = 10.0 * (255.0f64 * 255.0 * 60.0 / 100.0).log10();
        assert!(
            (p as f64 - expected).abs() < 1e-3,
            "got {p}, want {expected}"
        );
    }

    #[test]
    fn psnr_complement_empty_mask_is_whole_and_full_mask_errors() {
        let a = gray_fn(32, 32, |x, y| ((x + y * 2) % 200) as u8);
        let mut b = a.clone();
        b.put_pixel(5, 5, Luma([0]));
        let empty = gray(32, 32, 0);
        let whole = psnr(&a, &b).expect("whole");
        let comp = psnr_complement(&a, &b, &empty).expect("complement");
        assert!(
            (whole - comp).abs() < 1e-5,
            "empty mask complement = whole: {whole} vs {comp}"
        );
        let full = gray(32, 32, 255);
        assert!(matches!(
            psnr_complement(&a, &b, &full),
            Err(MetricsError::EmptyComplement)
        ));
        let wrong = gray(31, 32, 0);
        assert!(matches!(
            psnr_complement(&a, &b, &wrong),
            Err(MetricsError::MaskMismatch(..))
        ));
    }

    #[test]
    fn masked_metrics_composes_complement_pair() {
        let input = gray_fn(32, 32, |x, y| ((x * 3 + y * 7) % 256) as u8);
        let mut output = input.clone();
        let mut mask = gray(32, 32, 0);
        for y in 8..16 {
            for x in 8..16 {
                output.put_pixel(x, y, Luma([200]));
                mask.put_pixel(x, y, Luma([255]));
            }
        }
        let m = masked_metrics(&input, &output, &mask).expect("metrics");
        assert_eq!(m.masked_pixels, 64);
        assert_eq!(m.unmasked_pixels, 32 * 32 - 64);
        assert_eq!(m.note, None);
        // Complement bit-identical: PSNR +inf; SSIM near 1 (window
        // bleed at the mask border is the pinned convention).
        assert_eq!(m.psnr_unmasked_db, Some(f32::INFINITY));
        let s = m.ssim_unmasked.expect("ssim");
        assert!(s.is_finite() && s > 0.9, "ssim {s}");
    }

    #[test]
    fn masked_metrics_fully_masked_skips_with_note() {
        let input = gray(16, 16, 100);
        let output = gray(16, 16, 120);
        let full = gray(16, 16, 255);
        let m = masked_metrics(&input, &output, &full).expect("metrics");
        assert_eq!(m.ssim_unmasked, None);
        assert_eq!(m.psnr_unmasked_db, None);
        assert_eq!(m.masked_pixels, 256);
        assert_eq!(m.unmasked_pixels, 0);
        assert_eq!(m.note, Some(MetricsNote::FullyMasked));
    }

    #[test]
    fn masked_metrics_empty_mask_scores_whole_frame() {
        let input = gray_fn(32, 32, |x, y| ((x + y * 2) % 200) as u8);
        let mut output = input.clone();
        output.put_pixel(5, 5, Luma([0]));
        let empty = gray(32, 32, 0);
        let m = masked_metrics(&input, &output, &empty).expect("metrics");
        assert_eq!(m.note, Some(MetricsNote::EmptyMask));
        assert_eq!(m.masked_pixels, 0);
        let whole = psnr(&input, &output).expect("whole psnr");
        assert_eq!(m.psnr_unmasked_db, Some(whole));
        assert!(m.ssim_unmasked.expect("ssim").is_finite());
    }

    #[test]
    fn masked_metrics_identical_is_perfect_and_mismatch_errors() {
        let input = gray_fn(32, 32, |x, y| ((x * 5 + y) % 256) as u8);
        let mask = gray(32, 32, 0);
        let m = masked_metrics(&input, &input, &mask).expect("metrics");
        assert_eq!(m.psnr_unmasked_db, Some(f32::INFINITY));
        assert!((m.ssim_unmasked.expect("ssim") - 1.0).abs() < 1e-5);
        let wrong = gray(31, 32, 0);
        assert!(matches!(
            masked_metrics(&input, &input, &wrong),
            Err(MetricsError::MaskMismatch(..))
        ));
        let small = gray(16, 16, 0);
        assert!(matches!(
            masked_metrics(&input, &small, &mask),
            Err(MetricsError::ShapeMismatch(..))
        ));
    }
}
