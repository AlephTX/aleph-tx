//! Process-local request weights for shutdown admission. Observe the real
//! adapters on each attempt, including requests that subsequently time out.
//! No refill credit, address, market or response data is stored. Separate
//! processes on the same IP still require independent headroom verification.
use super::SlidingWindowCounter;
use parking_lot::Mutex;
use std::sync::LazyLock;
use std::time::Instant;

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

pub(crate) fn arcus(weight: u32) {
    observe(0, weight);
}

pub(crate) fn hl_action(items: usize) {
    observe(1 + (items / 40) as u32, 0);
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
    observe(info_weight(method), 0);
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
