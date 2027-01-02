//! Process-local request weights for shutdown admission. Observe the real
//! adapters on each attempt, including requests that subsequently time out.
//! No refill credit, address, market or response data is stored. Separate
//! processes on the same IP still require independent headroom verification.
use super::SlidingWindowCounter;
use parking_lot::Mutex;
use std::sync::LazyLock;
use std::time::Instant;
mod arcus_http;
mod egress;
mod shared_ring;
mod stop_order;
pub(crate) use arcus_http::ArcusHttp;
use egress::Kind;
pub use egress::start_e4_producer;
use shared_ring::{RestVenueIdx, SharedRestLoadRing};
pub(crate) use stop_order::{ReceiptGap, StopOrderTrace};

/// AE44 marks an observation at the caller. It cannot reconstruct an earlier signal.
pub(crate) fn e4_boundary(phase: u8) -> Option<u64> {
    e4_boundary_after(phase, None)
}

pub(crate) fn e4_boundary_after(phase: u8, after_ns: Option<u64>) -> Option<u64> {
    if !(1..=5).contains(&phase) || !egress::orders_enabled() {
        return None;
    }
    let mut ns = egress::monotonic_ns()?;
    if let Some(prev) = after_ns {
        let mut spins = 0u32;
        while ns <= prev && spins < 10_000 {
            std::hint::spin_loop();
            ns = egress::monotonic_ns()?;
            spins += 1;
        }
    }
    let mut frame = [0; 13];
    frame[..4].copy_from_slice(b"AE44");
    frame[4..12].copy_from_slice(&ns.to_be_bytes());
    frame[12] = phase;
    egress::send_order_event(&frame);
    Some(ns)
}

#[cfg(all(
    test,
    any(target_os = "linux", target_os = "macos"),
    target_pointer_width = "64"
))]
pub(crate) use arcus_http::{with_test_http, with_test_witness};
#[cfg(all(
    test,
    any(target_os = "linux", target_os = "macos"),
    target_pointer_width = "64"
))]
pub(crate) use egress::with_test_sender;

static METER: LazyLock<Mutex<Meter>> = LazyLock::new(|| Mutex::new(Meter::default()));
static SHARED_RING: LazyLock<Option<SharedRestLoadRing>> =
    LazyLock::new(SharedRestLoadRing::open_configured);

fn unix_ms_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

#[derive(Default)]
struct Meter {
    start: Option<Instant>,
    hl: SlidingWindowCounter,
    arcus: SlidingWindowCounter,
    bulk: SlidingWindowCounter,
}

impl Meter {
    #[cfg(test)]
    fn update(&mut self, now: u64, hl: u32, arcus: u32) -> (u32, u32) {
        let (h, a, _) = self.update_all(now, hl, arcus, 0);
        (h, a)
    }
    fn update_all(&mut self, now: u64, hl: u32, arcus: u32, bulk: u32) -> (u32, u32, u32) {
        // Keep the boundary millisecond to avoid rounding an attempt out early.
        self.hl.prune(now, 60_001);
        self.arcus.prune(now, 60_001);
        self.bulk.prune(now, 60_001);
        self.hl.record(now, hl);
        self.arcus.record(now, arcus);
        self.bulk.record(now, bulk);
        (self.hl.weight, self.arcus.weight, self.bulk.weight)
    }
    fn hl_wait_ms_for_budget(&mut self, now: u64, needed: u32, max_60s: u32) -> u64 {
        self.hl.prune(now, 60_001);
        if needed == 0 || self.hl.weight.saturating_add(needed) <= max_60s {
            return 0;
        }
        // Never deadlock even if `needed > max_60s`: wait only until current
        // window weight drops to `max_60s.saturating_sub(needed)`.
        let target_remaining = max_60s.saturating_sub(needed);
        let mut freed = 0_u32;
        for &(ts, w) in &self.hl.events {
            freed = freed.saturating_add(w);
            if self.hl.weight.saturating_sub(freed) <= target_remaining {
                return ts.saturating_add(60_001).saturating_sub(now);
            }
        }
        self.hl
            .events
            .back()
            .map_or(0, |&(ts, _)| ts.saturating_add(60_001).saturating_sub(now))
    }
}

fn observe_all(hl: u32, arcus: u32, bulk: u32) -> (u32, u32, u32) {
    let local = {
        let mut meter = METER.lock();
        let now = meter
            .start
            .get_or_insert_with(Instant::now)
            .elapsed()
            .as_millis() as u64;
        meter.update_all(now, hl, arcus, bulk)
    };
    if let Some(ring) = SHARED_RING.as_ref() {
        let unix_now = unix_ms_now();
        if hl > 0 {
            ring.record(RestVenueIdx::Hl, unix_now, hl);
        }
        if arcus > 0 {
            ring.record(RestVenueIdx::Arcus, unix_now, arcus);
        }
        if bulk > 0 {
            ring.record(RestVenueIdx::Bulk, unix_now, bulk);
        }
        return (
            local.0.max(ring.sum_recent(RestVenueIdx::Hl, unix_now)),
            local.1.max(ring.sum_recent(RestVenueIdx::Arcus, unix_now)),
            local.2.max(ring.sum_recent(RestVenueIdx::Bulk, unix_now)),
        );
    }
    local
}

fn observe(hl: u32, arcus: u32) -> (u32, u32) {
    let (h, a, _) = observe_all(hl, arcus, 0);
    (h, a)
}

pub(crate) fn recent_all() -> (u32, u32, u32) {
    observe_all(0, 0, 0)
}

#[cfg(feature = "venue-bulk")]
pub(crate) fn bulk_req(weight: u32) {
    let _ = observe_all(0, 0, weight.max(1));
}

fn venue_idx_by_name(venue: &str) -> Option<RestVenueIdx> {
    match venue {
        "hyperliquid" | "trade_xyz" | "entropy" => Some(RestVenueIdx::Hl),
        "arcus" => Some(RestVenueIdx::Arcus),
        "bulk" => Some(RestVenueIdx::Bulk),
        _ => None,
    }
}

pub(crate) fn record_venue_cooldown_by_name(venue: &str, until_ms: u64) {
    if let (Some(ring), Some(idx)) = (SHARED_RING.as_ref(), venue_idx_by_name(venue)) {
        ring.record_cooldown(idx, until_ms);
    }
}

pub(crate) fn shared_venue_cooldown_until_ms(venue: &str) -> u64 {
    match (SHARED_RING.as_ref(), venue_idx_by_name(venue)) {
        (Some(ring), Some(idx)) => ring.cooldown_until_ms(idx),
        _ => 0,
    }
}

pub(crate) fn hl_wait_ms_for_budget(needed: u32, max_60s: u32) -> u64 {
    let local_wait = {
        let mut meter = METER.lock();
        let now = meter
            .start
            .get_or_insert_with(Instant::now)
            .elapsed()
            .as_millis() as u64;
        meter.hl_wait_ms_for_budget(now, needed, max_60s)
    };
    if let Some(ring) = SHARED_RING.as_ref() {
        return local_wait.max(ring.wait_ms_for_budget(
            RestVenueIdx::Hl,
            unix_ms_now(),
            needed,
            max_60s,
        ));
    }
    local_wait
}

fn classify_arcus_read(weight: u32, paged: bool) -> (Kind, u32) {
    match (weight, paged) {
        (2 | 3 | 20, false) => (Kind::ArcusRead, weight),
        (40 | 70, true) => (Kind::ArcusBound, weight),
        _ => (Kind::ArcusUnknown, 0),
    }
}

fn classify_hl_action(weight: u32) -> (Kind, u32) {
    if (1..=3).contains(&weight) {
        (Kind::HlAction, weight)
    } else {
        (Kind::HlUnknown, 0)
    }
}

fn arcus_kind(path: &str) -> Kind {
    match path {
        "/v1/placeOrder" | "/v1/modifyOrder" => Kind::ArcusOrderPool,
        "/v1/cancelOrder" => Kind::ArcusCancelPool,
        "/v1/cancelAllOrders" => Kind::ArcusCancelAllPool,
        "/v1/scheduleCancel" => Kind::ArcusSchedulePool,
        _ => Kind::ArcusAction,
    }
}

fn arcus_action_local_weight(kind: Kind) -> u32 {
    if matches!(kind, Kind::ArcusAction) {
        1500
    } else {
        0
    }
}

pub(crate) fn arcus_action(path: &str) -> ArcusHttp {
    // These individual actions draw on subaccount pools. Do not extend
    // the IP exemption to unclassified or batched endpoints.
    let kind = arcus_kind(path);
    let local_weight = arcus_action_local_weight(kind);
    if local_weight > 0 {
        observe(0, local_weight);
    }
    let attempt = egress::send(kind, 0);
    if path == "/v1/placeOrder" {
        stop_order::placement(attempt);
    }
    ArcusHttp::action(attempt, path)
}

pub(crate) fn hl_action(items: usize, response_type: &str) {
    let weight = 1 + (items / 40) as u32;
    observe(weight, 0);
    let (kind, wire_weight) = classify_hl_action(weight);
    let attempt = egress::send(kind, wire_weight);
    if response_type == "order" && items == 1 {
        stop_order::placement(attempt);
    }
}

fn info_weight(method: &str) -> u32 {
    match method {
        "l2Book"
        | "allMids"
        | "clearinghouseState"
        | "orderStatus"
        | "spotClearinghouseState"
        | "exchangeStatus" => 2,
        "userRole" => 60,
        "openOrders" | "perpDexs" | "meta" | "metaAndAssetCtxs" | "userAbstraction"
        | "activeAssetData" => 20,
        // Paged history has additional row charges. Treat unclassified
        // methods as unavailable headroom for new paired reductions.
        _ => 1200,
    }
}

pub(crate) fn hl_info(method: &str) {
    let weight = info_weight(method);
    observe(weight, 0);
    if weight == 1200 {
        egress::emit(Kind::HlUnknown, 0);
    } else {
        egress::emit(Kind::HlRead, weight);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arcus_pool_charges_only_classify_documented_individual_actions() {
        for path in ["/v1/placeOrder", "/v1/modifyOrder"] {
            assert!(matches!(arcus_kind(path), Kind::ArcusOrderPool));
        }
        assert!(matches!(
            arcus_kind("/v1/cancelOrder"),
            Kind::ArcusCancelPool
        ));
        assert!(matches!(
            arcus_kind("/v1/cancelAllOrders"),
            Kind::ArcusCancelAllPool
        ));
        assert!(matches!(
            arcus_kind("/v1/scheduleCancel"),
            Kind::ArcusSchedulePool
        ));
        for path in ["/v1/batchPlaceOrders", "/v1/cancelAll", ""] {
            let kind = arcus_kind(path);
            assert!(matches!(kind, Kind::ArcusAction));
            assert_eq!(arcus_action_local_weight(kind), 1500);
        }
        for path in [
            "/v1/placeOrder",
            "/v1/modifyOrder",
            "/v1/cancelOrder",
            "/v1/cancelAllOrders",
            "/v1/scheduleCancel",
        ] {
            assert_eq!(arcus_action_local_weight(arcus_kind(path)), 0);
        }
    }

    #[test]
    fn wire_classifiers_match_egress_protocol_weights() {
        assert!(matches!(
            classify_arcus_read(2, false),
            (Kind::ArcusRead, 2)
        ));
        assert!(matches!(
            classify_arcus_read(3, false),
            (Kind::ArcusRead, 3)
        ));
        assert!(matches!(
            classify_arcus_read(20, false),
            (Kind::ArcusRead, 20)
        ));
        assert!(matches!(
            classify_arcus_read(40, true),
            (Kind::ArcusBound, 40)
        ));
        assert!(matches!(
            classify_arcus_read(70, true),
            (Kind::ArcusBound, 70)
        ));
        assert!(matches!(
            classify_arcus_read(15, true),
            (Kind::ArcusUnknown, 0)
        ));
        assert!(matches!(
            classify_arcus_read(70, false),
            (Kind::ArcusUnknown, 0)
        ));
        assert!(matches!(classify_hl_action(1), (Kind::HlAction, 1)));
        assert!(matches!(classify_hl_action(3), (Kind::HlAction, 3)));
        assert!(matches!(classify_hl_action(4), (Kind::HlUnknown, 0)));
        assert!(matches!(classify_hl_action(0), (Kind::HlUnknown, 0)));
    }

    #[test]
    fn reconciliation_proof_and_retry_share_a_window_across_clients() {
        let mut meter = Meter::default();
        let dex = info_weight("clearinghouseState") + info_weight("openOrders");
        let group = 3 * dex + info_weight("spotClearinghouseState");
        assert_eq!(group, 68);
        for t in [1, 30_001] {
            for _ in 0..4 {
                meter.update(t, group, 44);
            }
        }
        assert_eq!(meter.update(60_001, 0, 44), (544, 396));
        assert_eq!(meter.update(60_002, 0, 0), (272, 220));
        assert_eq!(meter.update(90_002, info_weight("userRole"), 0), (60, 44));
        assert_eq!(meter.update(120_002, 0, 0), (60, 0));
        assert_eq!(info_weight("historicalOrders"), 1200);
    }

    #[test]
    fn hl_wait_ms_for_budget_computes_exact_rolloff_without_deadlock() {
        let mut meter = Meter::default();
        assert_eq!(meter.hl_wait_ms_for_budget(0, 20, 500), 0);
        meter.update(1_000, 200, 0);
        meter.update(5_000, 200, 0);
        meter.update(10_000, 100, 0);
        // Weight is 500: adding 20 requires freeing >= 20 -> oldest event (ts=1_000) rolls off at 61_001.
        assert_eq!(meter.hl_wait_ms_for_budget(10_000, 20, 500), 51_001);
        // Adding 220 requires freeing >= 220 -> ts=1_000 (200) + ts=5_000 (200) roll off at 65_001.
        assert_eq!(meter.hl_wait_ms_for_budget(10_000, 220, 500), 55_001);
        // At exact boundary 61_001, ts=1_000 is pruned (weight=300), so +20 fits immediately.
        assert_eq!(meter.hl_wait_ms_for_budget(61_001, 20, 500), 0);
        // Needed > cap never deadlocks: waits only for existing events to expire.
        assert_eq!(meter.hl_wait_ms_for_budget(61_001, 600, 500), 9_000);
    }
}
