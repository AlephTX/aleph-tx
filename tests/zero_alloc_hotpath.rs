//! Thread-local zero-allocation hotpath gate for SHM polling, strategy signals,
//! toxicity/cancel shields, turnover control, and latency trace recording.

use aleph_tx::daily_loss::{DailyLossGuard, utc_day_from_ms};
use aleph_tx::execution::types::{
    LatencyHistogram6, LatencyStage, LatencyTrace, MonotonicNs, PipelineLatencyStage, ReceiptNs,
    SourceNs,
};
use aleph_tx::shm_reader::{
    Align64, FEEDER_RECEIPT_NS_OFFSET, NUM_EXCHANGES, NUM_SYMBOLS, SHM_MAGIC_V12, ShmBboMessage,
    ShmReader,
};
use aleph_tx::strategy::basis_core::{
    BasisCoreBooksInput, BasisCoreConfig, BasisCoreEngine, BasisLegConstraints, BasisMarketContext,
    NormalizedLegBook, session_regime_at,
};
use aleph_tx::strategy::basis_replay::{BookDepletionMode, BookDepletionState};
use aleph_tx::strategy::defense_fsm::DefenseState;
use aleph_tx::strategy::passive_internalize::{
    AssetRegime, HftTenDofConfig, Hip3GrowthModeGuard, InternalizeTickInput, MarketPairSpec,
    PassiveInternalizeController, ProjectedExposureTracker, SettlementDomain,
};
use aleph_tx::strategy::passive_internalize_sim::SimLegSpec;
use aleph_tx::strategy::quant_alpha_v2::{
    MonotonicToxicityClassifier, ToxicityFeatures, VolNormalizedSignal, VolNormalizerConfig,
};
use aleph_tx::strategy::queue_priority_mm::{
    InventoryState, MmAction, QueuePriorityMmConfig, QueuePriorityMmEngine, ReferenceBookUpdate,
    VenueBookUpdate,
};
use aleph_tx::strategy::sequential_basis::{
    EntropyLighterConfig, SequentialBasisEngine, SequentialBooksInput, SequentialLegConstraints,
};
use aleph_tx::strategy::single_venue_rh_sim::{
    SingleVenueRhConfig, SingleVenueRhController, SingleVenueTickInput,
};
use aleph_tx::strategy::tail_risk::PairedLeg;
use aleph_tx::strategy::track03_shield::{
    ArmWindowObservation, DirectionalSweepTracker, LagrangianControllerConfig,
    LagrangianTurnoverController, LeadVenueCancelShield, LeadVenueCancelShieldConfig,
    RefWindowAnchor,
};
use rust_decimal::Decimal;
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
        // SAFETY: forwards the caller's `layout` unchanged to `System`, which upholds the `GlobalAlloc` contract.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: `ptr` and `layout` come from a matching allocation by the caller, per the `GlobalAlloc` contract.
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        record_thread_alloc();
        // SAFETY: forwards the caller's `layout` unchanged to `System`, which upholds the `GlobalAlloc` contract.
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        record_thread_alloc();
        // SAFETY: `ptr`, `layout`, and `new_size` satisfy the `GlobalAlloc::realloc` contract by the caller.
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

#[test]
fn passive_internalize_controller_zero_alloc_hotpath() {
    let cfg = HftTenDofConfig::rwa_usdc_default();
    let spec = MarketPairSpec {
        regime: AssetRegime::Rwa,
        primary_domain: SettlementDomain::Usdc,
        hedge_domain: SettlementDomain::Usdc,
        allow_cross_domain: false,
        primary_tick_size: 0.01,
        hedge_tick_size: 0.01,
        clip_notional_usd: 200.0,
        max_book_age_ms: 2_500,
    };
    let mut ctrl = PassiveInternalizeController::new(cfg, spec).unwrap();
    let guard = Hip3GrowthModeGuard {
        venue_is_hip3: true,
        growth_mode_enabled: true,
        deployer_fee_scale: 1.0,
        is_delisted: false,
    };
    // Warm up controller outside allocation counting section.
    let warm_dec = ctrl.evaluate(InternalizeTickInput {
        now_ms: 1_000,
        primary_source_ms: 750,
        hedge_source_ms: 975,
        primary_bid: 99.90,
        primary_ask: 100.10,
        hedge_bid: 99.98,
        hedge_ask: 100.02,
        fast_mid: 100.00,
        mlofi_signed: 0.25,
        pair_equity_usd: 5_000.0,
        defense_state: DefenseState::Normal,
        growth_guard: guard,
        exposure: ProjectedExposureTracker::default(),
        resting_primary_bid: None,
        resting_primary_ask: None,
        resting_hedge_bid: None,
        resting_hedge_ask: None,
    });
    black_box(warm_dec);

    let counter = ScopedThreadAllocCounter::enter();
    for step in 1_u64..=1_000 {
        let now_ms = 1_000 + step * 50;
        let dec = ctrl.evaluate(InternalizeTickInput {
            now_ms,
            primary_source_ms: now_ms - 250,
            hedge_source_ms: now_ms - 25,
            primary_bid: 99.90 + ((step % 5) as f64) * 0.01,
            primary_ask: 100.10 + ((step % 5) as f64) * 0.01,
            hedge_bid: 99.98,
            hedge_ask: 100.02,
            fast_mid: 100.00,
            mlofi_signed: 0.15,
            pair_equity_usd: 5_000.0,
            defense_state: DefenseState::Normal,
            growth_guard: guard,
            exposure: ProjectedExposureTracker {
                net_primary_qty: if step % 3 == 0 { 1.0 } else { 0.0 },
                net_hedge_qty: 0.0,
                ..ProjectedExposureTracker::default()
            },
            resting_primary_bid: Some(99.90),
            resting_primary_ask: Some(100.10),
            resting_hedge_bid: Some(99.98),
            resting_hedge_ask: Some(100.02),
        });
        black_box(dec);
    }
    let allocs = counter.allocs();
    drop(counter);
    assert_eq!(
        allocs, 0,
        "expected 0 heap allocations in 1,000 passive internalize ticks, got {allocs}"
    );
}

#[test]
fn single_venue_rh_quote_zero_alloc_hotpath() {
    let cfg = SingleVenueRhConfig {
        shield_theta_bps: 1.0,
        shield_lookback_ms: 500,
        cancel_gate_bps: 0.35,
        skew_bps_per_clip: 0.50,
        clip_notional_usd: 200.0,
        q_max_usd: 400.0,
        max_hold_ms: 60_000,
        hazard_ioc_pnl_bps: -10.0,
        tick_size: 0.001,
        max_book_age_ms: 2_500,
        leg: SimLegSpec {
            order_delay_ms: 230,
            cancel_delay_ms: 230,
            maker_fee_bps: 0.0,
            taker_fee_bps: 0.0,
            lot_step_qty: 0.001,
        },
        taker_delay_ms: 330,
        initial_capital_usd: 5_000.0,
        enforce_lighter_budget: true,
        lighter_soft_cap_per_min: 30,
        drain_start_ms: 500_000,
    };
    let mut ctrl = SingleVenueRhController::new(cfg).unwrap();
    black_box(ctrl.evaluate(SingleVenueTickInput {
        now_ms: 1_000,
        book_source_ms: 975,
        bid: 99.98,
        ask: 100.02,
        fast_mid: 100.0,
        inv_qty: 0.0,
        avg_cost: 0.0,
        projected_abs_qty: 0.0,
        defense_state: DefenseState::Normal,
        resting_bid: None,
        resting_ask: None,
    }));

    let counter = ScopedThreadAllocCounter::enter();
    for step in 1_u64..=1_000 {
        let now_ms = 1_000 + step * 50;
        let dec = ctrl.evaluate(SingleVenueTickInput {
            now_ms,
            book_source_ms: now_ms - 25,
            bid: 99.98 + ((step % 5) as f64) * 0.001,
            ask: 100.02 + ((step % 5) as f64) * 0.001,
            fast_mid: 100.0 + ((step % 3) as f64) * 0.01,
            inv_qty: if step % 4 == 0 { 1.0 } else { 0.0 },
            avg_cost: 100.0,
            projected_abs_qty: if step % 4 == 0 { 1.0 } else { 0.0 },
            defense_state: DefenseState::Normal,
            resting_bid: Some(99.98),
            resting_ask: Some(100.02),
        });
        black_box(dec);
    }
    let allocs = counter.allocs();
    drop(counter);
    assert_eq!(
        allocs, 0,
        "expected 0 heap allocations in 1,000 single-venue RH ticks, got {allocs}"
    );
}

#[test]
fn queue_priority_mm_zero_alloc_hotpath() {
    let cfg = QueuePriorityMmConfig {
        require_validated_lead_ref: false,
        ..Default::default()
    };
    let mut eng = QueuePriorityMmEngine::new(cfg).unwrap();
    let mut target = VenueBookUpdate {
        bids: vec![(100.00, 10.0), (99.99, 12.0), (99.98, 15.0)],
        asks: vec![(100.10, 10.0), (100.11, 12.0), (100.12, 15.0)],
        received_at_ms: 10_000,
        source_ms: Some(10_000),
    };
    let mut refs = [ReferenceBookUpdate {
        venue_id: "lighter_core".to_owned(),
        bid: 100.03,
        ask: 100.07,
        received_at_ms: 10_000,
    }];
    let inv = InventoryState::default();
    let mut out: Vec<MmAction> = Vec::with_capacity(16);

    // Warm up venue key registration and fixed-capacity RefLeadState ring buffers.
    eng.evaluate_into(Some(&target), &refs, &[], inv, 10_000, &mut out);
    assert!(!out.is_empty());

    let counter = ScopedThreadAllocCounter::enter();
    for step in 1_u64..=10_000 {
        let now_ms = 10_000 + step * 50;
        let jitter = ((step % 5) as f64) * 0.01;
        target.bids[0].0 = 100.00 + jitter;
        target.asks[0].0 = 100.10 + jitter;
        target.received_at_ms = now_ms;
        target.source_ms = Some(now_ms);
        refs[0].bid = 100.03 + jitter;
        refs[0].ask = 100.07 + jitter;
        refs[0].received_at_ms = now_ms;
        eng.evaluate_into(Some(&target), &refs, &[], inv, now_ms, &mut out);
        black_box(out.len());
    }
    let allocs = counter.allocs();
    drop(counter);
    assert_eq!(
        allocs, 0,
        "expected 0 heap allocations in 10,000 QueuePriorityMmEngine steady-state ticks, got {allocs}"
    );
}

#[test]
fn basis_core_and_session_regime_zero_alloc_hotpath() {
    let cfg = BasisCoreConfig {
        primary_venue_id: "entropy".into(),
        hedge_venue_id: "lighter".into(),
        entry_bp: 8.0,
        exit_bp: 2.0,
        max_entry_bp: 80.0,
        persist_ms: 500,
        post_trade_refresh_lock: false,
        clip_usd: 100.0,
        max_notional_usd: 250.0,
        max_order_usd: 250.0,
        max_total_notional_usd: 250.0,
        ladder_floor_frac: 0.25,
        ladder_scale_bps: 0.0,
        ladder_convex_power: 1.0,
        max_hold_ms: 86_400_000,
        max_primary_book_age_ms: 5_000,
        max_hedge_book_age_ms: 5_000,
        max_venue_clock_skew_ms: 5_000,
        slippage_bps: 15.0,
        max_oracle_divergence_bps: 50.0,
        require_reference_oracle_for_entry: false,
        residual_policy: Default::default(),
        adl_delta_breaker: Default::default(),
        kalman_basis: None,
        funding_settlement: Default::default(),
        multi_oracle: None,
        latency_budget: Default::default(),
        spread_cost_entry_coeff: 0.0,
        primary_entry_fee_bps: 0.0,
        primary_exit_fee_bps: 0.0,
        hedge_entry_fee_bps: 0.0,
        hedge_exit_fee_bps: 0.0,
        fee_rebate_bps: 0.0,
        take_fraction: 1.0,
        session_bands: None,
        toxicity_guard: Default::default(),
    };
    let constraints = BasisLegConstraints {
        primary_step_size: Decimal::new(1, 2),
        primary_min_order_size: Decimal::new(1, 2),
        primary_min_order_notional_usd: 10.0,
        primary_full_close_min_size_exempt: false,
        hedge_step_size: Decimal::new(1, 2),
        hedge_min_order_size: Decimal::new(1, 2),
        hedge_min_order_notional_usd: 10.0,
        hedge_full_close_min_size_exempt: false,
    };
    let mut engine = BasisCoreEngine::new(cfg, constraints).expect("valid BasisCoreEngine");
    let base_ms: u64 = 1_774_272_600_000; // 2026-03-23 13:30:00 UTC (US RTH EDT)
    let daily_loss =
        DailyLossGuard::open(None, 0.10, 500.0, utc_day_from_ms(base_ms)).expect("daily_loss");
    let mut primary = NormalizedLegBook::from_l1(
        base_ms,
        base_ms,
        Decimal::new(9995, 2),
        Decimal::from(50),
        Decimal::new(9997, 2),
        Decimal::from(50),
    )
    .expect("primary l1");
    let mut hedge = NormalizedLegBook::from_l1(
        base_ms,
        base_ms,
        Decimal::new(10000, 2),
        Decimal::from(50),
        Decimal::new(10002, 2),
        Decimal::from(50),
    )
    .expect("hedge l1");

    // Warm up internal ring buffers on tick 0.
    let _ = engine.on_books_with_context(
        BasisCoreBooksInput {
            now_ms: base_ms,
            primary: &primary,
            hedge: &hedge,
            daily_loss: &daily_loss,
            primary_lease_ok: true,
            reference_oracle_px: None,
            regime: session_regime_at(base_ms),
        },
        BasisMarketContext::default(),
    );

    let counter = ScopedThreadAllocCounter::enter();
    for step in 1_u64..=10_000 {
        let now_ms = base_ms + step * 50;
        let offset = Decimal::new((step % 5) as i64, 3);
        primary.source_ms = now_ms;
        primary.receipt_ms = now_ms;
        primary.bid_px = Decimal::new(9995, 2) + offset;
        primary.ask_px = Decimal::new(9997, 2) + offset;
        primary.bids[0].0 = primary.bid_px;
        primary.asks[0].0 = primary.ask_px;
        hedge.source_ms = now_ms;
        hedge.receipt_ms = now_ms;
        hedge.bid_px = Decimal::new(10000, 2) + offset;
        hedge.ask_px = Decimal::new(10002, 2) + offset;
        hedge.bids[0].0 = hedge.bid_px;
        hedge.asks[0].0 = hedge.ask_px;
        let regime = session_regime_at(now_ms);
        let action = engine.on_books_with_context(
            BasisCoreBooksInput {
                now_ms,
                primary: &primary,
                hedge: &hedge,
                daily_loss: &daily_loss,
                primary_lease_ok: true,
                reference_oracle_px: None,
                regime,
            },
            BasisMarketContext::default(),
        );
        black_box((regime, action));
    }
    let allocs = counter.allocs();
    drop(counter);
    assert_eq!(
        allocs, 0,
        "expected 0 heap allocations in 10,000 BasisCoreEngine + session_regime_at steady-state ticks, got {allocs}"
    );
}

#[test]
fn sequential_basis_and_sparse_depletion_zero_alloc_hotpath() {
    let constraints = BasisLegConstraints {
        primary_step_size: Decimal::new(1, 2),
        primary_min_order_size: Decimal::new(1, 2),
        primary_min_order_notional_usd: 10.0,
        primary_full_close_min_size_exempt: false,
        hedge_step_size: Decimal::new(1, 2),
        hedge_min_order_size: Decimal::new(1, 2),
        hedge_min_order_notional_usd: 10.0,
        hedge_full_close_min_size_exempt: false,
    };
    let sq_cfg = EntropyLighterConfig {
        require_reference_oracle_for_entry: false,
        slow_band_enabled: false,
        entry_bp: 8.0,
        persist_ms: 500,
        ..Default::default()
    };
    let sq_constraints = SequentialLegConstraints::from_basis_constraints(&constraints).unwrap();
    let mut seq =
        SequentialBasisEngine::with_basis_constraints(sq_cfg, sq_constraints, constraints, 1, 1)
            .expect("valid SequentialBasisEngine");

    let base_ms: u64 = 1_774_272_600_000;
    let daily_loss = DailyLossGuard::open(None, 0.10, 500.0, utc_day_from_ms(base_ms)).unwrap();
    let mut primary = NormalizedLegBook::from_l1(
        base_ms,
        base_ms,
        Decimal::new(9995, 2),
        Decimal::from(50),
        Decimal::new(9997, 2),
        Decimal::from(50),
    )
    .unwrap();
    let mut hedge = NormalizedLegBook::from_l1(
        base_ms,
        base_ms,
        Decimal::new(10000, 2),
        Decimal::from(50),
        Decimal::new(10002, 2),
        Decimal::from(50),
    )
    .unwrap();

    // Exercise a depletion fill-then-refresh cycle during warmup so steady state starts clean.
    let mut dep = BookDepletionState::with_mode(BookDepletionMode::LegacyExactMatch);
    dep.record_fill(PairedLeg::Primary, &primary, true, Decimal::from(5));
    let mut refreshed = primary.clone();
    refreshed.ask_sz = Decimal::from(51);
    refreshed.asks[0].1 = Decimal::from(51);
    dep.sync_frame(&refreshed, &hedge);
    assert!(dep.primary.is_clean() && dep.hedge.is_clean());

    let _ = seq.on_books_with_context(
        SequentialBooksInput {
            now_ms: base_ms,
            mono_ns: 1_000_000,
            entropy_book: &primary,
            lighter_book: &hedge,
            daily_loss: &daily_loss,
            reference_oracle_px: None,
        },
        BasisMarketContext::default(),
    );

    let counter = ScopedThreadAllocCounter::enter();
    for step in 1_u64..=10_000 {
        let now_ms = base_ms + step * 50;
        let offset = Decimal::new((step % 5) as i64, 3);
        primary.source_ms = now_ms;
        primary.receipt_ms = now_ms;
        primary.bid_px = Decimal::new(9995, 2) + offset;
        primary.ask_px = Decimal::new(9997, 2) + offset;
        primary.bids[0].0 = primary.bid_px;
        primary.asks[0].0 = primary.ask_px;
        hedge.source_ms = now_ms;
        hedge.receipt_ms = now_ms;
        hedge.bid_px = Decimal::new(10000, 2) + offset;
        hedge.ask_px = Decimal::new(10002, 2) + offset;
        hedge.bids[0].0 = hedge.bid_px;
        hedge.asks[0].0 = hedge.ask_px;
        dep.sync_frame(&primary, &hedge);
        let vis_p = dep.materialized_book_cow(PairedLeg::Primary, &primary, true);
        let vis_h = dep.materialized_book_cow(PairedLeg::Hedge, &hedge, true);
        let action = seq.on_books_with_context(
            SequentialBooksInput {
                now_ms,
                mono_ns: 1_000_000 + step * 50_000_000,
                entropy_book: &vis_p,
                lighter_book: &vis_h,
                daily_loss: &daily_loss,
                reference_oracle_px: None,
            },
            BasisMarketContext::default(),
        );
        black_box(action);
    }
    let allocs = counter.allocs();
    drop(counter);
    assert_eq!(
        allocs, 0,
        "expected 0 heap allocations in 10,000 SequentialBasisEngine + BookDepletionState steady-state ticks, got {allocs}"
    );
}
