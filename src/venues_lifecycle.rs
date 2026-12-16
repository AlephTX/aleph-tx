//! Audited per-venue order lifecycle semantics and exchange DMS capability matrix.
//!
//! Centralizes venue-specific order state machine hazards (such as whether a rejected
//! modify preserves or destroys the parent order, pre-ack cancel safety, modify
//! pipelining, and exchange-side dead man's switch contracts) so OMS/runtime code
//! never hardcodes ad-hoc venue assumptions.

use super::{ScheduledCancelSupport, canonical_venue_id};
use serde::Serialize;

/// Canonical order lifecycle and exchange-side DMS semantics for a venue.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct VenueOrderLifecycle {
    pub venue_id: &'static str,
    /// `true` if a matching-engine rejection of a modify leaves the original resting
    /// order intact; `false` if the venue removes the parent order on modify reject.
    pub rejected_modify_keeps_parent: bool,
    /// `true` if a cancel submitted before placement ack is buffered/honored reliably
    /// without racing `ORDER_NOT_FOUND` and requiring recancel-on-open.
    pub cancels_before_ack: bool,
    /// `true` if multiple unacknowledged modifies may be pipelined safely for the same order.
    pub modify_pipelining: bool,
    /// `true` if exchange-side Dead Man's Switch (`scheduleCancel`) is audited and supported.
    pub supports_exchange_dms: bool,
    /// Minimum exchange-enforced DMS lead time in milliseconds (`None` if unsupported).
    pub dms_min_lead_ms: Option<u64>,
    /// Maximum exchange-enforced DMS triggers per UTC day (`None` if unsupported).
    pub dms_max_fires_per_utc_day: Option<u32>,
    /// Concise audit rationale referencing protocol/codec invariants.
    pub notes: &'static str,
}

const AUDITED_VENUE_LIFECYCLES: [VenueOrderLifecycle; 6] = [
    VenueOrderLifecycle {
        venue_id: "arcus",
        rejected_modify_keeps_parent: false,
        cancels_before_ack: false,
        modify_pipelining: false,
        supports_exchange_dms: true,
        dms_min_lead_ms: Some(5_000),
        dms_max_fires_per_utc_day: Some(10),
        notes: "Engine modifyOrder reject removes parent (RejectEffect::OriginalRemoved); \
                HTTP 4xx leaves parent intact; scheduleCancel window (5s, 300s], 10 fires/UTC day, \
                no cancel-on-disconnect.",
    },
    VenueOrderLifecycle {
        venue_id: "lighter",
        rejected_modify_keeps_parent: true,
        cancels_before_ack: false,
        modify_pipelining: false,
        supports_exchange_dms: false,
        dms_min_lead_ms: None,
        dms_max_fires_per_utc_day: None,
        notes: "zkLighter nonce-ordered L2 txs fail atomically without removing resting parent; \
                Standard speed-bumps 300ms (Premium 140ms taker); scheduled cancel unprobed \
                (SdkDocumentedProbeRequired).",
    },
    VenueOrderLifecycle {
        venue_id: "lighter_robinhood",
        rejected_modify_keeps_parent: true,
        cancels_before_ack: false,
        modify_pipelining: false,
        supports_exchange_dms: false,
        dms_min_lead_ms: None,
        dms_max_fires_per_utc_day: None,
        notes: "Lighter on Robinhood Chain (USDG) shares zkLighter atomic L2 tx semantics; \
                200ms post-only/cancel/modify speed-bump on Standard/Plus; scheduled cancel unprobed.",
    },
    VenueOrderLifecycle {
        venue_id: "hyperliquid",
        rejected_modify_keeps_parent: true,
        cancels_before_ack: false,
        modify_pipelining: false,
        supports_exchange_dms: true,
        dms_min_lead_ms: Some(5_000),
        dms_max_fires_per_utc_day: Some(10),
        notes: "Failed modify/batchModify preserves resting parent; scheduleCancel requires \
                >=5_000ms lead time, capped at 10 fires/UTC day (00:00 UTC rollover), \
                no cancel-on-disconnect.",
    },
    VenueOrderLifecycle {
        venue_id: "backpack",
        rejected_modify_keeps_parent: true,
        cancels_before_ack: false,
        modify_pipelining: false,
        supports_exchange_dms: false,
        dms_min_lead_ms: None,
        dms_max_fires_per_utc_day: None,
        notes: "REST-only execution with cancel-replace (no native modifyOrder); \
                no exchange-side scheduled cancel.",
    },
    VenueOrderLifecycle {
        venue_id: "bulk",
        rejected_modify_keeps_parent: true,
        cancels_before_ack: false,
        modify_pipelining: false,
        supports_exchange_dms: false,
        dms_min_lead_ms: None,
        dms_max_fires_per_utc_day: None,
        notes: "Read-only without BULK_PRIVATE_KEY / BULK_API_PRIVATE_KEY / \
                BULK_SIGNER_PRIVATE_KEY; BulkLivePort supports restricted IOC-only execution \
                (no native modifyOrder, no per-order cancel_order/query_order_terminal, \
                no exchange-side scheduled cancel).",
    },
];

/// Audited order lifecycle matrix covering all canonical venues in the AlephTX registry.
#[must_use]
pub const fn audited_venue_lifecycles() -> &'static [VenueOrderLifecycle] {
    &AUDITED_VENUE_LIFECYCLES
}

/// Look up audited order lifecycle semantics by canonical venue ID or known alias.
#[must_use]
pub fn venue_lifecycle(venue_id: &str) -> Option<VenueOrderLifecycle> {
    let canonical = canonical_venue_id(venue_id);
    AUDITED_VENUE_LIFECYCLES
        .iter()
        .copied()
        .find(|entry| entry.venue_id == canonical.as_ref())
}

/// Helper converting [`ScheduledCancelSupport`] to the strict fail-closed DMS boolean.
#[inline]
#[must_use]
pub const fn is_exchange_dms_verified(support: ScheduledCancelSupport) -> bool {
    matches!(support, ScheduledCancelSupport::Supported)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::exchanges::arcus::ws_codec::reject_effect;
    use crate::exchanges::hyperliquid::dms::{
        HL_MAX_FIRES_PER_UTC_DAY, MIN_HL_SCHEDULE_CANCEL_LEAD_MS,
    };
    use crate::venues::{audited_execution_capabilities, lookup_venue_transport_profile};
    use aleph_domain::RejectEffect;
    use aleph_exec::dms::{ARCUS_MAX_DAILY_DMS_FIRES_HARD, CancelLeasePreset};
    use std::collections::BTreeSet;

    #[test]
    fn every_audited_capability_venue_has_consistent_lifecycle_entry() {
        let all = audited_venue_lifecycles();
        let mut seen = BTreeSet::new();
        for entry in all {
            assert!(
                seen.insert(entry.venue_id),
                "duplicate lifecycle entry for {}",
                entry.venue_id
            );
            assert!(!entry.notes.trim().is_empty());
            if entry.supports_exchange_dms {
                assert!(entry.dms_min_lead_ms.is_some());
                assert!(entry.dms_max_fires_per_utc_day.is_some());
            } else {
                assert_eq!(entry.dms_min_lead_ms, None);
                assert_eq!(entry.dms_max_fires_per_utc_day, None);
            }
            let transport = lookup_venue_transport_profile(entry.venue_id)
                .unwrap_or_else(|| panic!("missing transport profile for {}", entry.venue_id));
            assert_eq!(
                entry.supports_exchange_dms,
                is_exchange_dms_verified(transport.scheduled_cancel),
                "DMS support mismatch between lifecycle and transport for {}",
                entry.venue_id
            );
            if !transport.supports_modify_order {
                assert!(
                    !entry.modify_pipelining,
                    "venue {} cannot enable modify_pipelining without modify support",
                    entry.venue_id
                );
            }
        }

        for expected in [
            "arcus",
            "lighter",
            "lighter_robinhood",
            "hyperliquid",
            "backpack",
            "bulk",
        ] {
            assert!(
                venue_lifecycle(expected).is_some(),
                "missing required canonical venue {expected}"
            );
        }

        for cap in audited_execution_capabilities() {
            let lifecycle = venue_lifecycle(cap.venue_id)
                .unwrap_or_else(|| panic!("missing lifecycle entry for {}", cap.venue_id));
            assert_eq!(
                lifecycle.supports_exchange_dms,
                is_exchange_dms_verified(cap.scheduled_cancel_support),
                "DMS support mismatch for {} tier {}",
                cap.venue_id,
                cap.tier
            );
        }

        // Known aliases resolve cleanly while unknown venues return None.
        assert_eq!(
            venue_lifecycle("hl").map(|v| v.venue_id),
            Some("hyperliquid")
        );
        assert_eq!(
            venue_lifecycle("lighter-rh").map(|v| v.venue_id),
            Some("lighter_robinhood")
        );
        assert_eq!(venue_lifecycle("bp").map(|v| v.venue_id), Some("backpack"));
        assert_eq!(venue_lifecycle("unknown_venue"), None);
    }

    #[test]
    fn lifecycle_matches_arcus_ws_codec_reject_semantics_and_dms_presets() {
        let arcus = venue_lifecycle("arcus").unwrap();
        assert!(!arcus.rejected_modify_keeps_parent);
        assert_eq!(
            reject_effect("modifyOrder", Some(200), Some("POST_ONLY_WOULD_CROSS")),
            RejectEffect::OriginalRemoved
        );
        assert_eq!(
            arcus.dms_max_fires_per_utc_day,
            Some(ARCUS_MAX_DAILY_DMS_FIRES_HARD)
        );

        let hl = venue_lifecycle("hyperliquid").unwrap();
        assert!(hl.rejected_modify_keeps_parent);
        assert_eq!(hl.dms_min_lead_ms, Some(MIN_HL_SCHEDULE_CANCEL_LEAD_MS));
        assert_eq!(hl.dms_max_fires_per_utc_day, Some(HL_MAX_FIRES_PER_UTC_DAY));

        for preset in [
            CancelLeasePreset::HighSafety,
            CancelLeasePreset::BudgetSaver,
        ] {
            let policy = preset.policy();
            assert!(policy.validate().is_ok());
            let lifetime_ms = u64::try_from(policy.lifetime.as_millis()).unwrap();
            assert!(lifetime_ms >= arcus.dms_min_lead_ms.unwrap());
            assert!(lifetime_ms >= hl.dms_min_lead_ms.unwrap());
        }
    }
}
