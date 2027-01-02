//! Lean (`--no-default-features`) thread-local zero-allocation hot-path gate for:
//! 1. Direct lock-free mmap/file-backed SHM BBO + L2 Depth reads via [`SharedShmFeedHandle`]
//!    and [`ShmBookPort`] (zero thread spawn, zero per-read channel/heap allocation),
//! 2. [`BasisCoreEngine`] (`on_books` and `on_books_with_context`) tick evaluation driven by
//!    real mmap SHM books, and
//! 3. Multi-slot (`34`-pair) `pair_basis` portfolio slot ranking & scoring hot loop.

use aleph_tx::daily_loss::{DailyLossGuard, utc_day_from_ms};
use aleph_tx::runtime::pair_basis_portfolio::PortfolioSlotCaps;
use aleph_tx::runtime::venue_port::adapters::{SharedShmFeedHandle, ShmBookPort};
use aleph_tx::runtime::venue_port::{LegRole, VenueKind, VenueMarketSpec};
use aleph_tx::shm_book::{DepthOutcome, MAX_SHM_DEPTH_LEVELS, ShmPairFeedConfig};
use aleph_tx::shm_depth_reader::{DEPTH_LEVELS, DEPTH_MAGIC_V12};
use aleph_tx::shm_reader::{FEEDER_RECEIPT_NS_OFFSET, NUM_EXCHANGES, NUM_SYMBOLS, SHM_MAGIC_V12};
use aleph_tx::strategy::basis_core::{
    BasisCoreBooksInput, BasisCoreConfig, BasisCoreEngine, BasisLegConstraints, BasisMarketContext,
    BasisSessionBandParams, BasisSessionBandsConfig, BasisToxicityGuardConfig,
    FundingSettlementConfig, LatencyBudgetConfig, NormalizedLegBook, ResidualRecoveryPolicy,
    plan_arb, quantize_shared_step_qty, session_regime_at,
};
use aleph_tx::strategy::kalman_basis::KalmanBasisConfig;
use aleph_tx::strategy::pair_basis::{FxQuote, PairBasisConfig, PairMarketMetaConfig};
use aleph_tx::strategy::tail_risk::AdlDeltaBreakerConfig;
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::hint::black_box;
use std::path::PathBuf;
use std::sync::Arc;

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
// threads with `ALLOC_ACTIVE == true`, isolating background and test-harness threads.
unsafe impl GlobalAlloc for ThreadLocalCountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        record_thread_alloc();
        // SAFETY: Forwards `layout` unchanged to `System`, upholding `GlobalAlloc`.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: `ptr` and `layout` match a prior `System` allocation per `GlobalAlloc`.
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        record_thread_alloc();
        // SAFETY: Forwards `layout` unchanged to `System`, upholding `GlobalAlloc`.
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        record_thread_alloc();
        // SAFETY: Forwards caller-validated arguments unchanged to `System`.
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

struct TempShmFiles {
    bbo_path: PathBuf,
    depth_path: PathBuf,
}

impl Drop for TempShmFiles {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.bbo_path);
        let _ = std::fs::remove_file(&self.depth_path);
    }
}

#[derive(Clone, Copy)]
struct SlotSeed {
    symbol_id: usize,
    exch: u8,
    ts_ms: u64,
    receipt_ms: u64,
    bid: f64,
    ask: f64,
}

fn write_bbo_and_depth_slot(bbo_buf: &mut [u8], depth_buf: &mut [u8], seed: SlotSeed) {
    let SlotSeed {
        symbol_id,
        exch,
        ts_ms,
        receipt_ms,
        bid,
        ask,
    } = seed;
    let hdr = NUM_SYMBOLS * 8;
    let b_off = hdr + (symbol_id * NUM_EXCHANGES + usize::from(exch)) * 64;
    bbo_buf[b_off..b_off + 4].copy_from_slice(&2_u32.to_le_bytes());
    bbo_buf[b_off + 4] = 1;
    bbo_buf[b_off + 5] = exch;
    bbo_buf[b_off + 6..b_off + 8].copy_from_slice(&(symbol_id as u16).to_le_bytes());
    bbo_buf[b_off + 8..b_off + 16].copy_from_slice(&(ts_ms * 1_000_000).to_le_bytes());
    bbo_buf[b_off + 16..b_off + 24].copy_from_slice(&bid.to_le_bytes());
    bbo_buf[b_off + 24..b_off + 32].copy_from_slice(&12.0_f64.to_le_bytes());
    bbo_buf[b_off + 32..b_off + 40].copy_from_slice(&ask.to_le_bytes());
    bbo_buf[b_off + 40..b_off + 48].copy_from_slice(&10.0_f64.to_le_bytes());
    bbo_buf[b_off + FEEDER_RECEIPT_NS_OFFSET..b_off + FEEDER_RECEIPT_NS_OFFSET + 8]
        .copy_from_slice(&(receipt_ms * 1_000_000).to_ne_bytes());

    let d_off = hdr + (symbol_id * NUM_EXCHANGES + usize::from(exch)) * 256;
    depth_buf[d_off..d_off + 4].copy_from_slice(&2_u32.to_le_bytes());
    depth_buf[d_off + 4] = exch;
    depth_buf[d_off + 6..d_off + 8].copy_from_slice(&(symbol_id as u16).to_le_bytes());
    depth_buf[d_off + 16..d_off + 24].copy_from_slice(&(ts_ms * 1_000_000).to_le_bytes());
    for lvl in 0..DEPTH_LEVELS {
        let step = (lvl as f64) * 0.05;
        let bid_px = bid - step;
        let bid_sz = 12.0 + (lvl as f64) * 5.0;
        let ask_px = ask + step;
        let ask_sz = 10.0 + (lvl as f64) * 5.0;
        let b_pos = d_off + 24 + lvl * 16;
        depth_buf[b_pos..b_pos + 8].copy_from_slice(&bid_px.to_le_bytes());
        depth_buf[b_pos + 8..b_pos + 16].copy_from_slice(&bid_sz.to_le_bytes());
        let a_pos = d_off + 104 + lvl * 16;
        depth_buf[a_pos..a_pos + 8].copy_from_slice(&ask_px.to_le_bytes());
        depth_buf[a_pos + 8..a_pos + 16].copy_from_slice(&ask_sz.to_le_bytes());
    }
}

fn create_shm_fixture(prefix: &str, fill: impl FnOnce(&mut [u8], &mut [u8])) -> TempShmFiles {
    let dir = std::env::temp_dir();
    let uid = uuid::Uuid::new_v4();
    let bbo_path = dir.join(format!("{prefix}_bbo_{uid}.shm"));
    let depth_path = dir.join(format!("{prefix}_depth_{uid}.shm"));

    let hdr = NUM_SYMBOLS * 8;
    let mut bbo_buf = vec![0_u8; hdr + NUM_SYMBOLS * NUM_EXCHANGES * 64];
    bbo_buf[hdr + FEEDER_RECEIPT_NS_OFFSET..hdr + FEEDER_RECEIPT_NS_OFFSET + 16]
        .copy_from_slice(&SHM_MAGIC_V12);
    let mut depth_buf = vec![0_u8; hdr + NUM_SYMBOLS * NUM_EXCHANGES * 256];
    depth_buf[hdr + 184..hdr + 200].copy_from_slice(&DEPTH_MAGIC_V12);

    fill(&mut bbo_buf, &mut depth_buf);
    std::fs::write(&bbo_path, &bbo_buf).expect("write temp BBO SHM");
    std::fs::write(&depth_path, &depth_buf).expect("write temp Depth SHM");
    TempShmFiles {
        bbo_path,
        depth_path,
    }
}

fn make_spec(venue: VenueKind, market: &str, shm_ex: u8, shm_sym: usize) -> VenueMarketSpec {
    VenueMarketSpec {
        venue,
        market: market.to_owned(),
        asset_class: "equity".to_owned(),
        tier: "default".to_owned(),
        settlement_currency: None,
        maker_fee_bps: 0.0,
        taker_fee_bps: 1.0,
        maker_delay_ms: 0,
        taker_delay_ms: 0,
        step_size: Decimal::new(1, 2),
        min_order_size: Decimal::new(1, 2),
        min_order_notional_usd: 10.0,
        shm_exchange_id: Some(shm_ex),
        shm_symbol_id: Some(shm_sym),
    }
}

fn preallocated_leg_book() -> NormalizedLegBook {
    NormalizedLegBook {
        source_ms: 0,
        receipt_ms: 0,
        bid_px: Decimal::ZERO,
        bid_sz: Decimal::ZERO,
        ask_px: Decimal::ZERO,
        ask_sz: Decimal::ZERO,
        bids: Vec::with_capacity(MAX_SHM_DEPTH_LEVELS),
        asks: Vec::with_capacity(MAX_SHM_DEPTH_LEVELS),
    }
}

fn make_pair_basis_config(slot_idx: usize, cross_ccy: bool) -> PairBasisConfig {
    let mut primary = make_spec(
        if cross_ccy {
            VenueKind::Arcus
        } else {
            VenueKind::TradeXyz
        },
        &format!("SYM{slot_idx}-P"),
        if cross_ccy { 7 } else { 10 },
        slot_idx,
    );
    let mut hedge = make_spec(VenueKind::Entropy, &format!("SYM{slot_idx}-H"), 9, slot_idx);
    primary.taker_fee_bps = if cross_ccy { 2.25 } else { 0.90 };
    hedge.taker_fee_bps = 0.90;
    PairBasisConfig {
        pair_id: format!("lean-slot-{slot_idx}"),
        primary,
        hedge,
        entry_bp: 6.0,
        exit_bp: 1.0,
        max_entry_bp: 80.0,
        persist_ms: 250,
        post_trade_refresh_lock: false,
        clip_usd: 150.0,
        max_notional_usd: 300.0,
        max_order_usd: 150.0,
        max_total_notional_usd: 600.0,
        max_hold_ms: 28_800_000,
        max_book_age_ms: 5_000,
        max_venue_clock_skew_ms: 5_000,
        slippage_bps: 15.0,
        orphan_unwind_slippage_bps: 25.0,
        daily_loss_limit_pct: 0.05,
        first_leg_override: Some(LegRole::Primary),
        dual_taker_required: true,
        cross_stablecoin_max_depeg_bps: 50.0,
        cross_stablecoin_max_fx_age_ms: 60_000,
        dry_run: true,
        shm_bbo_path: None,
        shm_depth_path: None,
        leg1_edge_bounded_min_net_bps: None,
        leg2_entry_slip_reserve_bps: None,
        post_leg1_min_roundtrip_net_bps: None,
        passive_exit_min_notional_mult: None,
        passive_exit_wait_ms: 0,
        non_blocking_passive_supervision: false,
        passive_exit_improve_inside_spread: false,
        passive_exit_cancel_edge_floor_bps: 0.5,
        passive_exit_ioc_bypass_edge_bp: None,
        passive_exit_disable_during_us_rth: false,
        passive_exit_rth_fee_scaled_ioc: None,
        orphan_unwind_cooldown_ms: 30_000,
        exit_taper_start_ms: None,
        exit_taper_floor_bp: None,
        timeout_exit_min_edge_bp: None,
        spread_cost_entry_coeff: 0.25,
        toxicity_guard: BasisToxicityGuardConfig::default(),
        entry_take_fraction: 0.8,
        leg2_liquidity_guard: Default::default(),
        market_meta: PairMarketMetaConfig::default(),
        max_incomplete_cash_cycles: 3,
        base_imr_fraction: Some(0.20),
        off_hours_imr_multiplier: Some(1.5),
        session_bands: Some(BasisSessionBandsConfig {
            enabled: true,
            us_rth: BasisSessionBandParams {
                entry_bp: 6.0,
                exit_bp: 1.0,
                max_entry_bp: 80.0,
                slippage_bps: 15.0,
                persist_ms: Some(250),
            },
            non_rth: BasisSessionBandParams {
                entry_bp: 8.0,
                exit_bp: 1.5,
                max_entry_bp: 80.0,
                slippage_bps: 15.0,
                persist_ms: Some(250),
            },
        }),
        kalman_basis: Some(KalmanBasisConfig::default()),
    }
}

#[test]
fn allocator_probe_detects_intentional_heap_allocations() {
    {
        let probe = ScopedThreadAllocCounter::enter();
        let boxed = black_box(Box::new(42_u64));
        black_box(*boxed);
        assert!(
            probe.allocs() >= 1,
            "TLS allocator probe failed to observe Box allocation"
        );
    }
    {
        let probe = ScopedThreadAllocCounter::enter();
        let sum: u64 = (1_u64..=64).map(black_box).sum();
        black_box(sum);
        assert_eq!(probe.allocs(), 0, "pure stack loop must record 0 allocs");
    }
}

#[test]
fn shm_book_port_direct_mmap_bbo_and_depth_zero_alloc_hotpath() {
    let base_ms: u64 = 1_795_000_000_000;
    let files = create_shm_fixture("zero_alloc_lean_port", |bbo, depth| {
        write_bbo_and_depth_slot(
            bbo,
            depth,
            SlotSeed {
                symbol_id: 1,
                exch: 7,
                ts_ms: base_ms,
                receipt_ms: base_ms + 4,
                bid: 100.00,
                ask: 100.05,
            },
        );
        write_bbo_and_depth_slot(
            bbo,
            depth,
            SlotSeed {
                symbol_id: 1,
                exch: 10,
                ts_ms: base_ms,
                receipt_ms: base_ms + 5,
                bid: 100.20,
                ask: 100.25,
            },
        );
    });

    let cfg = ShmPairFeedConfig {
        enabled: true,
        bbo_shm_path: files.bbo_path.display().to_string(),
        depth_shm_path: files.depth_path.display().to_string(),
        symbol_id: 1,
        primary_exchange_id: 7,
        hedge_exchange_id: 10,
    };
    let feed = SharedShmFeedHandle::open(&cfg)
        .expect("open SharedShmFeedHandle")
        .expect("SHM enabled");
    let primary_port = Arc::new(
        ShmBookPort::from_shared_feed(
            make_spec(VenueKind::Arcus, "NVDA-USD", 7, 1),
            7,
            feed.clone(),
        )
        .expect("primary ShmBookPort"),
    );
    let hedge_port = Arc::new(
        ShmBookPort::from_shared_feed(
            make_spec(VenueKind::TradeXyz, "xyz:NVDA", 10, 1),
            10,
            feed.clone(),
        )
        .expect("hedge ShmBookPort"),
    );

    let mut primary_book = preallocated_leg_book();
    let mut hedge_book = preallocated_leg_book();

    // Warm up and prove bit-for-bit parity between `try_read_sync_into` and `try_read_sync`.
    primary_port
        .try_read_sync_into(&mut primary_book)
        .expect("warm primary read");
    hedge_port
        .try_read_sync_into(&mut hedge_book)
        .expect("warm hedge read");
    assert_eq!(primary_book, primary_port.try_read_sync().expect("sync p"));
    assert_eq!(hedge_book, hedge_port.try_read_sync().expect("sync h"));
    assert_eq!(primary_book.bids.len(), DEPTH_LEVELS);
    assert_eq!(primary_book.asks.len(), DEPTH_LEVELS);
    assert_eq!(
        primary_port.last_depth_provenance().map(|p| p.outcome),
        Some(DepthOutcome::Valid)
    );

    // 1. Direct lock-free SHM reads via SharedShmFeedHandle and ShmBookPort must allocate 0 times.
    let counter = ScopedThreadAllocCounter::enter();
    for _ in 0..10_000 {
        let (raw_p, prov_p) = feed.read_exchange_with_provenance(7);
        let (raw_h, prov_h) = feed.read_exchange_with_provenance(10);
        let fast_p = feed.read_exchange_fast(7);
        let snap_p = primary_port.try_read_snapshot().expect("snapshot primary");
        let snap_h = hedge_port.try_read_snapshot().expect("snapshot hedge");
        primary_port
            .try_read_sync_into(&mut primary_book)
            .expect("in-place primary");
        hedge_port
            .try_read_sync_into(&mut hedge_book)
            .expect("in-place hedge");
        let fresh_p = primary_port.try_read_fresh_into(base_ms + 25, None, &mut primary_book);
        let fresh_h = hedge_port.try_read_fresh_into(base_ms + 25, None, &mut hedge_book);
        let last_prov = primary_port.last_depth_provenance();
        black_box((
            raw_p,
            raw_h,
            prov_p,
            prov_h,
            fast_p,
            snap_p,
            snap_h,
            fresh_p,
            fresh_h,
            last_prov,
            primary_book.bid_px,
            hedge_book.ask_px,
        ));
    }
    let allocs = counter.allocs();
    drop(counter);
    assert_eq!(
        allocs, 0,
        "expected 0 heap allocations across 10,000 direct mmap SHM BBO+Depth reads, got {allocs}"
    );

    // 2. Prove `ShmBookPort::try_read_sync` itself adds ZERO SHM/channel/lock allocations:
    //    only the 2 Vec allocations inherent to constructing a fresh `NormalizedLegBook`.
    let sync_counter = ScopedThreadAllocCounter::enter();
    let fresh_book = black_box(primary_port.try_read_sync().expect("try_read_sync"));
    let sync_allocs = sync_counter.allocs();
    drop(sync_counter);
    assert_eq!(fresh_book.bids.len(), DEPTH_LEVELS);
    assert_eq!(fresh_book.asks.len(), DEPTH_LEVELS);
    assert_eq!(
        sync_allocs, 2,
        "expected exactly 2 Vec allocs (bids+asks) in try_read_sync with 0 channel/lock allocs, got {sync_allocs}"
    );

    // 3. Prove concurrent multi-thread `&self` reads over shared `Arc<ShmBookPort>` succeed lock-free.
    let workers: Vec<_> = [Arc::clone(&primary_port), Arc::clone(&hedge_port)]
        .into_iter()
        .map(|port| {
            std::thread::spawn(move || {
                let mut local = preallocated_leg_book();
                for _ in 0..500 {
                    port.try_read_sync_into(&mut local)
                        .expect("concurrent try_read_sync_into");
                    assert_eq!(local.bids.len(), DEPTH_LEVELS);
                    assert_eq!(local.asks.len(), DEPTH_LEVELS);
                }
            })
        })
        .collect();
    for handle in workers {
        handle.join().expect("worker thread joined cleanly");
    }
}

#[test]
fn basis_core_on_books_from_live_shm_zero_alloc_hotpath() {
    let base_ms: u64 = 1_774_272_600_000; // 2026-03-23 13:30:00 UTC (US RTH EDT)
    let files = create_shm_fixture("zero_alloc_lean_core", |bbo, depth| {
        write_bbo_and_depth_slot(
            bbo,
            depth,
            SlotSeed {
                symbol_id: 2,
                exch: 7,
                ts_ms: base_ms,
                receipt_ms: base_ms + 2,
                bid: 99.95,
                ask: 99.97,
            },
        );
        write_bbo_and_depth_slot(
            bbo,
            depth,
            SlotSeed {
                symbol_id: 2,
                exch: 10,
                ts_ms: base_ms,
                receipt_ms: base_ms + 3,
                bid: 100.05,
                ask: 100.07,
            },
        );
    });
    let shm_cfg = ShmPairFeedConfig {
        enabled: true,
        bbo_shm_path: files.bbo_path.display().to_string(),
        depth_shm_path: files.depth_path.display().to_string(),
        symbol_id: 2,
        primary_exchange_id: 7,
        hedge_exchange_id: 10,
    };
    let feed = SharedShmFeedHandle::open(&shm_cfg)
        .expect("open SHM feed")
        .expect("SHM enabled");
    let p_port = ShmBookPort::from_shared_feed(
        make_spec(VenueKind::Arcus, "NVDA-USD", 7, 2),
        7,
        feed.clone(),
    )
    .expect("p_port");
    let h_port =
        ShmBookPort::from_shared_feed(make_spec(VenueKind::TradeXyz, "xyz:NVDA", 10, 2), 10, feed)
            .expect("h_port");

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
    let cfg = BasisCoreConfig {
        primary_venue_id: "arcus".to_owned(),
        hedge_venue_id: "trade_xyz".to_owned(),
        entry_bp: 8.0,
        exit_bp: 2.0,
        max_entry_bp: 80.0,
        persist_ms: 500,
        post_trade_refresh_lock: false,
        clip_usd: 150.0,
        max_notional_usd: 300.0,
        max_order_usd: 150.0,
        max_total_notional_usd: 600.0,
        ladder_floor_frac: 0.25,
        ladder_scale_bps: 0.0,
        ladder_convex_power: 1.0,
        max_hold_ms: 28_800_000,
        max_primary_book_age_ms: 600_000,
        max_hedge_book_age_ms: 600_000,
        max_venue_clock_skew_ms: 5_000,
        slippage_bps: 15.0,
        max_oracle_divergence_bps: 50.0,
        require_reference_oracle_for_entry: false,
        residual_policy: ResidualRecoveryPolicy::PreferReduceOnlySurvivingLeg,
        adl_delta_breaker: AdlDeltaBreakerConfig::default(),
        kalman_basis: Some(KalmanBasisConfig::default()),
        funding_settlement: FundingSettlementConfig::default(),
        multi_oracle: None,
        latency_budget: LatencyBudgetConfig {
            enabled: true,
            ..Default::default()
        },
        spread_cost_entry_coeff: 0.25,
        primary_entry_fee_bps: 2.25,
        primary_exit_fee_bps: 2.25,
        hedge_entry_fee_bps: 0.90,
        hedge_exit_fee_bps: 0.90,
        fee_rebate_bps: 0.0,
        take_fraction: 0.5,
        session_bands: Some(BasisSessionBandsConfig {
            enabled: true,
            us_rth: BasisSessionBandParams::default(),
            non_rth: BasisSessionBandParams::default(),
        }),
        toxicity_guard: BasisToxicityGuardConfig {
            enabled: true,
            max_entry_combined_spread_bps: 40.0,
            max_hedge_abs_move_bps: 50.0,
            ..Default::default()
        },
    };
    let mut engine = BasisCoreEngine::new(cfg, constraints).expect("valid BasisCoreEngine");
    let daily_loss =
        DailyLossGuard::open(None, 0.10, 500.0, utc_day_from_ms(base_ms)).expect("daily_loss");

    let mut primary = preallocated_leg_book();
    let mut hedge = preallocated_leg_book();
    p_port
        .try_read_sync_into(&mut primary)
        .expect("read primary SHM");
    h_port
        .try_read_sync_into(&mut hedge)
        .expect("read hedge SHM");

    // Warm up internal Kalman/RTT/toxicity buffers on tick 0.
    let _ = engine.on_books(BasisCoreBooksInput {
        now_ms: base_ms + 10,
        primary: &primary,
        hedge: &hedge,
        daily_loss: &daily_loss,
        primary_lease_ok: true,
        reference_oracle_px: None,
        regime: session_regime_at(base_ms + 10),
    });

    let counter = ScopedThreadAllocCounter::enter();
    for step in 1_u64..=10_000 {
        let now_ms = base_ms + 10 + step * 50;
        p_port
            .try_read_sync_into(&mut primary)
            .expect("shm primary tick");
        h_port
            .try_read_sync_into(&mut hedge)
            .expect("shm hedge tick");
        let jitter = Decimal::new((step % 5) as i64, 3);
        primary.source_ms = now_ms;
        primary.receipt_ms = now_ms;
        primary.bid_px += jitter;
        primary.ask_px += jitter;
        primary.bids[0].0 = primary.bid_px;
        primary.asks[0].0 = primary.ask_px;
        hedge.source_ms = now_ms;
        hedge.receipt_ms = now_ms;
        hedge.bid_px += jitter;
        hedge.ask_px += jitter;
        hedge.bids[0].0 = hedge.bid_px;
        hedge.asks[0].0 = hedge.ask_px;

        let regime = session_regime_at(now_ms);
        let input = BasisCoreBooksInput {
            now_ms,
            primary: &primary,
            hedge: &hedge,
            daily_loss: &daily_loss,
            primary_lease_ok: true,
            reference_oracle_px: None,
            regime,
        };
        let action = if step.is_multiple_of(2) {
            engine.on_books(input)
        } else {
            engine.on_books_with_context(
                input,
                BasisMarketContext {
                    hedge_rtt_ms: Some(15.0 + (step % 7) as f64),
                    realized_vol_bps_per_sqrt_s: Some(1.2),
                    ..Default::default()
                },
            )
        };
        black_box((regime, action));
    }
    let allocs = counter.allocs();
    drop(counter);
    assert_eq!(
        allocs, 0,
        "expected 0 heap allocations across 10,000 SHM + BasisCoreEngine ticks, got {allocs}"
    );
}

#[derive(Clone, Copy)]
struct SlotRankKey {
    actionable: bool,
    net_edge_bp: f64,
    slot_idx: usize,
}

#[test]
fn pair_basis_portfolio_slot_ranking_scoring_zero_alloc_hotpath() {
    const SLOTS: usize = 34;
    let base_ms: u64 = 1_774_272_600_000;
    let files = create_shm_fixture("zero_alloc_lean_portfolio", |bbo, depth| {
        for slot in 0..SLOTS {
            // Leave slot 0 empty (unpopulated SHM) and slot 1 stale so the hot-path
            // zero-alloc gate exercises empty-slot, stale-slot, and fresh-slot reads.
            if slot == 0 {
                continue;
            }
            let cross_ccy = slot.is_multiple_of(2);
            let p_ex = if cross_ccy { 7_u8 } else { 10_u8 };
            let h_ex = 9_u8;
            let (slot_ts_ms, slot_receipt_ms) = if slot == 1 {
                (base_ms - 60_000, base_ms - 59_998)
            } else {
                (base_ms, base_ms + 2)
            };
            // Construct monotonic dispersion so slot `SLOTS - 1` has the highest net edge.
            let edge_bump = 0.05 + (slot as f64) * 0.008;
            write_bbo_and_depth_slot(
                bbo,
                depth,
                SlotSeed {
                    symbol_id: slot,
                    exch: p_ex,
                    ts_ms: slot_ts_ms,
                    receipt_ms: slot_receipt_ms,
                    bid: 99.90,
                    ask: 99.92,
                },
            );
            write_bbo_and_depth_slot(
                bbo,
                depth,
                SlotSeed {
                    symbol_id: slot,
                    exch: h_ex,
                    ts_ms: slot_ts_ms,
                    receipt_ms: slot_receipt_ms + 1,
                    bid: 99.92 + edge_bump,
                    ask: 99.94 + edge_bump,
                },
            );
        }
    });

    struct SlotFixture {
        cfg: PairBasisConfig,
        core_cfg: BasisCoreConfig,
        constraints: BasisLegConstraints,
        p_port: ShmBookPort,
        h_port: ShmBookPort,
        p_book: NormalizedLegBook,
        h_book: NormalizedLegBook,
        requires_peg: bool,
    }

    let mut slots: Vec<SlotFixture> = Vec::with_capacity(SLOTS);
    for slot in 0..SLOTS {
        let cross_ccy = slot.is_multiple_of(2);
        let p_ex = if cross_ccy { 7_u8 } else { 10_u8 };
        let h_ex = 9_u8;
        let cfg = make_pair_basis_config(slot, cross_ccy);
        let core_cfg = cfg.to_basis_core_config();
        let constraints = cfg.to_leg_constraints().expect("constraints");
        let shm_cfg = ShmPairFeedConfig {
            enabled: true,
            bbo_shm_path: files.bbo_path.display().to_string(),
            depth_shm_path: files.depth_path.display().to_string(),
            symbol_id: slot,
            primary_exchange_id: p_ex,
            hedge_exchange_id: h_ex,
        };
        let feed = SharedShmFeedHandle::open(&shm_cfg)
            .expect("open slot feed")
            .expect("slot feed enabled");
        let p_port = ShmBookPort::from_shared_feed(cfg.primary.clone(), p_ex, feed.clone())
            .expect("slot p_port");
        let h_port =
            ShmBookPort::from_shared_feed(cfg.hedge.clone(), h_ex, feed).expect("slot h_port");
        slots.push(SlotFixture {
            cfg,
            core_cfg,
            constraints,
            p_port,
            h_port,
            p_book: preallocated_leg_book(),
            h_book: preallocated_leg_book(),
            requires_peg: cross_ccy,
        });
    }

    let slot_caps = PortfolioSlotCaps::default()
        .with_max_open_pairs(12)
        .with_venue_cap(VenueKind::Arcus, 6)
        .with_venue_cap(VenueKind::TradeXyz, 8)
        .with_venue_cap(VenueKind::Entropy, 10);

    let slip_mult_buy = Decimal::new(10_015, 4); // +15 bps
    let slip_mult_sell = Decimal::new(9_985, 4); // -15 bps
    let fx_quote = FxQuote::new(1.0, 1.0, base_ms).with_sided_bbo(0.9999, 1.0001, 0.9999, 1.0001);

    let mut rank_keys = [SlotRankKey {
        actionable: false,
        net_edge_bp: f64::NEG_INFINITY,
        slot_idx: 0,
    }; SLOTS];

    let mut score_all_slots = |now_ms: u64, keys: &mut [SlotRankKey; SLOTS]| {
        let regime = session_regime_at(now_ms);
        for (idx, s) in slots.iter_mut().enumerate() {
            let mut key = SlotRankKey {
                actionable: false,
                net_edge_bp: f64::NEG_INFINITY,
                slot_idx: idx,
            };
            if slot_caps
                .entry_block_reason(
                    2,
                    (s.cfg.primary.venue.as_str(), 1),
                    (s.cfg.hedge.venue.as_str(), 1),
                )
                .is_some()
            {
                keys[idx] = key;
                continue;
            }
            if !s.p_port.try_read_fresh_into(now_ms, None, &mut s.p_book)
                || !s.h_port.try_read_fresh_into(now_ms, None, &mut s.h_book)
            {
                keys[idx] = key;
                continue;
            }
            if s.core_cfg
                .book_problem(now_ms, &s.p_book, &s.h_book)
                .is_some()
            {
                keys[idx] = key;
                continue;
            }
            if s.requires_peg {
                let Ok(resolved) = s.cfg.resolve_fx(true, Some(fx_quote), now_ms) else {
                    keys[idx] = key;
                    continue;
                };
                if resolved.entry_block_reason.is_some() || resolved.parity_fallback {
                    keys[idx] = key;
                    continue;
                }
            }
            let rt_fee_bps = 2.0 * (s.cfg.primary.taker_fee_bps + s.cfg.hedge.taker_fee_bps);
            let req_edge_bp = s.cfg.entry_bp + rt_fee_bps;
            for dir_buy in [true, false] {
                let p_lim = if dir_buy {
                    s.p_book.ask_px * slip_mult_buy
                } else {
                    s.p_book.bid_px * slip_mult_sell
                };
                let h_lim = if dir_buy {
                    s.h_book.bid_px * slip_mult_sell
                } else {
                    s.h_book.ask_px * slip_mult_buy
                };
                if let Some(plan) = plan_arb(
                    &s.p_book,
                    &s.h_book,
                    dir_buy,
                    req_edge_bp,
                    p_lim,
                    h_lim,
                    s.cfg.entry_take_fraction,
                ) && let Ok(qty) = quantize_shared_step_qty(
                    plan.scaled_qty.min(Decimal::from(2)),
                    s.constraints.primary_step_size,
                    s.constraints.hedge_step_size,
                ) && qty > Decimal::ZERO
                    && let (Some(p_vwap), Some(h_vwap)) = (
                        s.p_book.vwap_within_limit(dir_buy, p_lim, qty),
                        s.h_book.vwap_within_limit(!dir_buy, h_lim, qty),
                    )
                    && let (Some(pf), Some(hf)) = (p_vwap.to_f64(), h_vwap.to_f64())
                {
                    let raw_bp = if dir_buy {
                        (hf / pf - 1.0) * 1e4
                    } else {
                        (pf / hf - 1.0) * 1e4
                    };
                    let net_bp = raw_bp - rt_fee_bps;
                    if net_bp > key.net_edge_bp {
                        key.actionable = true;
                        key.net_edge_bp = net_bp;
                    }
                }
            }
            black_box(regime);
            keys[idx] = key;
        }
        keys.sort_by(|a, b| {
            b.actionable
                .cmp(&a.actionable)
                .then_with(|| b.net_edge_bp.total_cmp(&a.net_edge_bp))
                .then_with(|| a.slot_idx.cmp(&b.slot_idx))
        });
    };

    // Warm up one full 34-slot ranking pass outside allocation counting.
    score_all_slots(base_ms + 20, &mut rank_keys);
    assert!(rank_keys[0].actionable);
    assert_eq!(
        rank_keys[0].slot_idx,
        SLOTS - 1,
        "highest-edge slot must rank #1"
    );
    assert!(
        !rank_keys[SLOTS - 1].actionable && !rank_keys[SLOTS - 2].actionable,
        "empty (slot 0) and stale (slot 1) slots must be non-actionable"
    );

    let counter = ScopedThreadAllocCounter::enter();
    for pass in 1_u64..=1_000 {
        let now_ms = base_ms + 20 + (pass % 200);
        score_all_slots(now_ms, &mut rank_keys);
        black_box(rank_keys[0].slot_idx);
    }
    let allocs = counter.allocs();
    drop(counter);
    assert_eq!(
        allocs, 0,
        "expected 0 heap allocations across 1,000 full 34-slot portfolio ranking passes, got {allocs}"
    );
}
