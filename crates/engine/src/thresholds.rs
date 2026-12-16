//! detag-engine::thresholds — quality-gate floors, single source
//! (P2-072, ADR-0134, FR-D-02).
//!
//! The floors are the quality policy §2 image gates, measured on
//! the mask complement (unmasked pixels only): SSIM >= 0.98,
//! PSNR >= 38 dB. Every consumer reads them from here — the
//! fallback's ground-truth leg re-exports them, and P2-076 builds
//! `gate()` on this module. Changing a floor is an ADR +
//! calibration rerun (P2-076 spec), never a quiet edit.

/// PSNR floor in dB on unmasked pixels (quality policy §2).
pub const PSNR_FLOOR_DB: f32 = 38.0;

/// Windowed-SSIM floor on unmasked pixels (quality policy §2).
pub const SSIM_FLOOR: f32 = 0.98;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn floors_match_quality_policy_section_2() {
        // Pinned literals: a floor change must be a deliberate
        // ADR + calibration rerun, and this test is the tripwire.
        assert_eq!(PSNR_FLOOR_DB, 38.0);
        assert_eq!(SSIM_FLOOR, 0.98);
    }
}
