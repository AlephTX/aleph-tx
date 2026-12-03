//! Thread-local zero-allocation hotpath gate for SHM polling, strategy signals,
//! toxicity/cancel shields, turnover control, and latency trace recording.

use aleph_tx::execution::types::{
    LatencyHistogram6, LatencyStage, LatencyTrace, MonotonicNs, PipelineLatencyStage, ReceiptNs,
    SourceNs,
};
use aleph_tx::shm_reader::{
    Align64, FEEDER_RECEIPT_NS_OFFSET, NUM_EXCHANGES, NUM_SYMBOLS, SHM_MAGIC_V12, ShmBboMessage,
    ShmReader,
};
use aleph_tx::strategy::quant_alpha_v2::{
    MonotonicToxicityClassifier, ToxicityFeatures, VolNormalizedSignal, VolNormalizerConfig,
};
use aleph_tx::strategy::track03_shield::{
    ArmWindowObservation, DirectionalSweepTracker, LagrangianControllerConfig,
    LagrangianTurnoverController, LeadVenueCancelShield, LeadVenueCancelShieldConfig,
    RefWindowAnchor,
};
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::hint::black_box;

thread_local! {
    static ALLOC_ACTIVE: Cell<bool> = const { Cell::new(false) };
    static ALLOC_COUNT: Cell<usize> = const { Cell::new(0) };
}

struct ThreadLocalCountingAllocator;

#[inline]
fn record_thread_alloc() {
    let _ = ALLOC_ACTIVE.try_with(|active| {
        if active.get() {
            let _ = ALLOC_COUNT.try_with(|count| count.set(count.get().saturating_add(1)));
        }
    });
}

// SAFETY: Delegates directly to `std::alloc::System` while counting allocations only on
// threads with `ALLOC_ACTIVE == true`, keeping background/test-runner threads isolated.
unsafe impl GlobalAlloc for ThreadLocalCountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        record_thread_alloc();
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        record_thread_alloc();
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        record_thread_alloc();
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static GLOBAL_ALLOC: ThreadLocalCountingAllocator = ThreadLocalCountingAllocator;

struct ScopedThreadAllocCounter {
    prev_active: bool,
    prev_count: usize,
}

impl ScopedThreadAllocCounter {
    fn enter() -> Self {
        let prev_active = ALLOC_ACTIVE.with(|a| a.replace(false));
        let prev_count = ALLOC_COUNT.with(|c| c.replace(0));
        ALLOC_ACTIVE.with(|a| a.set(true));
        Self {
            prev_active,
            prev_count,
        }
    }

    fn allocs(&self) -> usize {
        ALLOC_COUNT.with(Cell::get)
    }
}

impl Drop for ScopedThreadAllocCounter {
    fn drop(&mut self) {
        ALLOC_ACTIVE.with(|a| a.set(self.prev_active));
        ALLOC_COUNT.with(|c| c.set(self.prev_count));
    }
}

fn build_hotpath_shm_buffer() -> Box<[Align64]> {
    const VERSION_SIZE: usize = 8;
    const SLOT_SIZE: usize = 64;
    let total_bytes = NUM_SYMBOLS * VERSION_SIZE + 2 * NUM_EXCHANGES * SLOT_SIZE;
    let mut buf = vec![Align64::default(); total_bytes.div_ceil(SLOT_SIZE)].into_boxed_slice();

    let magic_offset = NUM_SYMBOLS * VERSION_SIZE + FEEDER_RECEIPT_NS_OFFSET;
    buf[magic_offset / 64].0[magic_offset % 64..magic_offset % 64 + 16]
        .copy_from_slice(&SHM_MAGIC_V12);
    buf[0].0[8..16].copy_from_slice(&1u64.to_ne_bytes());

    let mut msg = ShmBboMessage {
        seqlock: 2,
        msg_type: 1,
        exchange_id: 2,
        symbol_id: 1,
        timestamp_ns: 1_700_000_000_000,
        bid_price: 50_000.0,
        bid_size: 1.5,
        ask_price: 50_001.0,
        ask_size: 2.0,
        _reserved: [0; 16],
    };
    msg.set_feeder_receipt_ns(1_700_000_100_000);
    let slot_offset = NUM_SYMBOLS * VERSION_SIZE + (NUM_EXCHANGES + 2) * SLOT_SIZE;
    // SAFETY: `ShmBboMessage` is `#[repr(C, align(64))]` and exactly 64 bytes.
    let raw = unsafe { std::mem::transmute::<ShmBboMessage, [u8; 64]>(msg) };
    buf[slot_offset / 64].0.copy_from_slice(&raw);
    buf
}

#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn run_hotpath_step(
    iter: usize,
    reader: &mut ShmReader,
    vol_sig: &mut VolNormalizedSignal,
    tox_clf: &MonotonicToxicityClassifier,
    cancel_shield: &LeadVenueCancelShield,
    ref_anchor: &mut RefWindowAnchor,
    sweep_tracker: &mut DirectionalSweepTracker,
    turnover_ctrl: &mut LagrangianTurnoverController,
    latency_hist: &LatencyHistogram6,
) {
    let polled = reader.try_poll();
    let slots = reader.read_all_exchanges(1);
    let bbo = slots[2].1;
    black_box((polled, bbo.bid_price, bbo.ask_price));

    let ret = 0.0004 * ((iter % 7) as f64 - 3.0);
    let z = vol_sig.update(ret);

    let tox = tox_clf.score(ToxicityFeatures {
        spread_expansion_ratio: 1.15 + (iter % 3) as f64 * 0.05,
        imbalance_flip_magnitude: 0.25,
        flow_toxicity: 0.30,
    });

    let now_ms = 1_700_000_000_000_u64 + (iter as u64) * 5;
    let cur_mid = bbo.bid_price - ((iter % 5) as f64 * 2.0);
    let cancel_bid = cancel_shield.should_cancel_bid(bbo.bid_price, cur_mid);
    sweep_tracker.record(now_ms, iter.is_multiple_of(2), 250.0);
    let anchor_obs = ref_anchor.observe(
        now_ms,
        cur_mid - 0.5,
        cur_mid + 0.5,
        bbo.bid_size,
        bbo.ask_size,
        &cancel_shield.cfg(),
    );
    let anchor_sides = anchor_obs.map(|obs| {
        cancel_shield.check_ref_anchor_sides(
            &obs,
            bbo.bid_price,
            bbo.ask_price,
            now_ms,
            sweep_tracker,
            sweep_tracker,
        )
    });

    turnover_ctrl.observe_arm_window_ewma(ArmWindowObservation {
        dt_ms: 1_000,
        inst_rate_per_min: 11_500.0 + (iter % 10) as f64 * 100.0,
        realized_loss_usd: 12.5,
        arm_turnover_usd: 5_000.0,
        port_turnover_usd: 10_000.0,
        arm_pnl_usd: 40.0,
        port_pos_pnl_usd: 80.0,
        port_total_pnl_usd: 60.0,
        max_arm_pnl_usd: 40.0,
    });

    let base_ns = 100_000_u64 + ((iter as u64 % 50) * 1_000);
    let mut trace = LatencyTrace::new();
    trace.set_source(SourceNs(base_ns));
    trace.set_feed_receipt(ReceiptNs(base_ns + 5_000));
    trace.set_strategy_decision(MonotonicNs(base_ns + 15_000));
    trace.set_risk_admitted(MonotonicNs(base_ns + 20_000));
    trace.set_signed(MonotonicNs(base_ns + 55_000));
    trace.set_wire_sent(MonotonicNs(base_ns + 65_000));
    trace.record(
        LatencyStage::VenueAck,
        base_ns + 65_000 + (100 + (iter as u64 % 100)) * 1_000,
    );
    latency_hist.record_trace(&trace);

    black_box((
        z,
        tox,
        cancel_bid,
        anchor_sides,
        turnover_ctrl.spread_adjustment_bps(),
        trace.local_decision_to_ack_ns(),
    ));
}

#[test]
fn hotpath_steady_state_is_zero_alloc_on_current_thread() {
    // Verify the thread-local allocator counter observes intentional heap allocations.
    {
        let probe = ScopedThreadAllocCounter::enter();
        let boxed = black_box(Box::new(42u64));
        black_box(*boxed);
        assert!(
            probe.allocs() >= 1,
            "allocator probe failed to detect Box allocation"
        );
    }

    let mut buf = build_hotpath_shm_buffer();
    // SAFETY: `buf` outlives `reader` and is not mutated non-atomically for the duration of the test.
    let mut reader =
        unsafe { ShmReader::from_aligned_slice(&mut buf, 2).expect("valid aligned SHM") };
    let mut vol_sig = VolNormalizedSignal::new(VolNormalizerConfig::default());
    let tox_clf = MonotonicToxicityClassifier::default();
    let cancel_shield = LeadVenueCancelShield::new(LeadVenueCancelShieldConfig::default());
    assert!(
        std::mem::size_of::<RefWindowAnchor>() <= 2048,
        "RefWindowAnchor size {} exceeds L1 budget 2048",
        std::mem::size_of::<RefWindowAnchor>()
    );
    assert!(
        std::mem::size_of::<DirectionalSweepTracker>() <= 2048,
        "DirectionalSweepTracker size {} exceeds L1 budget 2048",
        std::mem::size_of::<DirectionalSweepTracker>()
    );
    let mut ref_anchor = RefWindowAnchor::new();
    let mut sweep_tracker = DirectionalSweepTracker::new();
    let mut turnover_ctrl =
        LagrangianTurnoverController::new(LagrangianControllerConfig::default());

    let warmup_hist = LatencyHistogram6::new();
    let latency_hist = LatencyHistogram6::new();

    // 1-iteration warm-up to initialize any lazy TLS/formatter state before measurement.
    run_hotpath_step(
        0,
        &mut reader,
        &mut vol_sig,
        &tox_clf,
        &cancel_shield,
        &mut ref_anchor,
        &mut sweep_tracker,
        &mut turnover_ctrl,
        &warmup_hist,
    );
    drop(reader);

    let counter = ScopedThreadAllocCounter::enter();
    // Also verify constructing `ShmReader::from_aligned_slice` itself is zero-alloc.
    // SAFETY: `buf` outlives `warm_reader` and is not mutated non-atomically.
    let mut warm_reader =
        unsafe { ShmReader::from_aligned_slice(&mut buf, 2).expect("valid aligned SHM") };
    for i in 1..=10_000 {
        run_hotpath_step(
            i,
            &mut warm_reader,
            &mut vol_sig,
            &tox_clf,
            &cancel_shield,
            &mut ref_anchor,
            &mut sweep_tracker,
            &mut turnover_ctrl,
            &latency_hist,
        );
    }
    let thread_allocs = counter.allocs();
    drop(counter);

    assert_eq!(
        thread_allocs, 0,
        "expected 0 heap allocations across 10,000 hotpath iterations, observed {thread_allocs}"
    );

    let summaries = latency_hist.snapshot_all();
    for stage in PipelineLatencyStage::ALL {
        let s = summaries[stage as usize];
        assert_eq!(s.count, 10_000, "unexpected count for {stage:?}");
        assert!(s.p50_us > 0, "expected positive p50 for {stage:?}");
        assert!(
            s.p50_us <= s.p95_us
                && s.p95_us <= s.p99_us
                && s.p99_us <= s.p99_9_us
                && s.p99_9_us <= s.max_us,
            "non-monotonic percentiles for {stage:?}: {s:?}"
        );
    }

    let wire = latency_hist.snapshot(PipelineLatencyStage::WireToAck);
    assert_eq!(wire.max_us, 199);
    assert!(
        (140..=165).contains(&wire.p50_us),
        "wire p50={}",
        wire.p50_us
    );
    assert!(
        (185..=199).contains(&wire.p95_us),
        "wire p95={}",
        wire.p95_us
    );
    assert!(
        (190..=199).contains(&wire.p99_us),
        "wire p99={}",
        wire.p99_us
    );

    let e2e = latency_hist.snapshot(PipelineLatencyStage::DecisionToAck);
    assert_eq!(e2e.max_us, 249);
    assert!((190..=215).contains(&e2e.p50_us), "e2e p50={}", e2e.p50_us);
    assert!((235..=249).contains(&e2e.p95_us), "e2e p95={}", e2e.p95_us);
}
