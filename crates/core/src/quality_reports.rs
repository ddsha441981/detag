//! Quality-report retention (P2-078, FR-Q-02).
//!
//! Retention is per plan TTL: a report expires at `created +
//! plan result_ttl_hours` (Free 6 h, Pro 24 h, Business 72 h —
//! `plans::Entitlements::result_ttl_hours`). The TTL is resolved
//! by the caller (the future engine facade, which owns the job
//! and its owner's plan); this module only does the arithmetic,
//! so the GC can purge by `expires_at` alone without knowing
//! any plan (the artifacts.rs precedent).
//!
//! A TTL of 0 or less means "no retention": the report expires
//! at `now` and the next purge takes it. That is the fail-closed
//! reading of a missing/zero TTL (`Entitlements::from_value`
//! reads a missing `result_ttl_hours` as 0) — a report is never
//! kept past a TTL the plan does not grant. In practice the
//! caller passes a real plan TTL (> 0).

use chrono::{DateTime, Duration, Utc};

/// `now + ttl_hours`, the instant a report written at `now`
/// under this plan TTL stops being retained. Saturates at `now`
/// for a TTL of 0 or less (no retention — see the module docs).
pub fn expiry_for_ttl(ttl_hours: i64, now: DateTime<Utc>) -> DateTime<Utc> {
    if ttl_hours <= 0 {
        now
    } else {
        now + Duration::hours(ttl_hours)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn now() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, 17, 12, 0, 0).unwrap()
    }

    #[test]
    fn expiry_adds_the_plan_ttl() {
        assert_eq!(
            expiry_for_ttl(6, now()),
            Utc.with_ymd_and_hms(2026, 12, 17, 18, 0, 0).unwrap()
        );
        assert_eq!(
            expiry_for_ttl(72, now()),
            Utc.with_ymd_and_hms(2026, 12, 20, 12, 0, 0).unwrap()
        );
    }

    #[test]
    fn zero_or_negative_ttl_expires_at_once() {
        assert_eq!(expiry_for_ttl(0, now()), now());
        assert_eq!(expiry_for_ttl(-5, now()), now());
    }
}
