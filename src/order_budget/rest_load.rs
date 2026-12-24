//! Process-local request weights for shutdown admission. Observe the real
//! adapters on each attempt, including requests that subsequently time out.
//! No refill credit, address, market or response data is stored. Separate
//! processes on the same IP still require independent headroom verification.
use super::SlidingWindowCounter;
use parking_lot::Mutex;
use std::sync::LazyLock;
use std::time::Instant;
mod egress;
use egress::Kind;

static METER: LazyLock<Mutex<Meter>> = LazyLock::new(|| Mutex::new(Meter::default()));

#[derive(Default)]
struct Meter {
    start: Option<Instant>,
    hl: SlidingWindowCounter,
    arcus: SlidingWindowCounter,
}

impl Meter {
    fn update(&mut self, now: u64, hl: u32, arcus: u32) -> (u32, u32) {
        // Keep the boundary millisecond to avoid rounding an attempt out early.
        self.hl.prune(now, 60_001);
        self.arcus.prune(now, 60_001);
        self.hl.record(now, hl);
        self.arcus.record(now, arcus);
        (self.hl.weight, self.arcus.weight)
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

fn observe(hl: u32, arcus: u32) -> (u32, u32) {
    let mut meter = METER.lock();
    let now = meter
        .start
        .get_or_insert_with(Instant::now)
        .elapsed()
        .as_millis() as u64;
    meter.update(now, hl, arcus)
}

pub(crate) fn recent() -> (u32, u32) {
    observe(0, 0)
}

pub(crate) fn hl_wait_ms_for_budget(needed: u32, max_60s: u32) -> u64 {
    let mut meter = METER.lock();
    let now = meter
        .start
        .get_or_insert_with(Instant::now)
        .elapsed()
        .as_millis() as u64;
    meter.hl_wait_ms_for_budget(now, needed, max_60s)
}

pub(crate) fn arcus(weight: u32, paged: bool) {
    observe(0, weight);
    let (kind, wire_weight) = classify_arcus_read(weight, paged);
    egress::emit(kind, wire_weight);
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

pub(crate) fn arcus_action(path: &str) {
    // These individual actions draw on subaccount pools. Do not extend
    // the IP exemption to unclassified or batched endpoints.
    let kind = arcus_kind(path);
    let local_weight = arcus_action_local_weight(kind);
    if local_weight > 0 {
        observe(0, local_weight);
    }
    egress::emit(kind, 0);
}

pub(crate) fn hl_action(items: usize) {
    let weight = 1 + (items / 40) as u32;
    observe(weight, 0);
    let (kind, wire_weight) = classify_hl_action(weight);
    egress::emit(kind, wire_weight);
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
