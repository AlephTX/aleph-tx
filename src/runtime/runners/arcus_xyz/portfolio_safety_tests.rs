//! Regression tests for Batch 1 `arcus_xyz` portfolio P0/P1 safety fixes:
//! - P0-1: RAII `PortfolioSlotLoan` restores `dms_supervisor`, `daily_loss`, `halt_gate`,
//!   `order_budget`, and slot `engine` even when an inner closure returns `Err`, and clears
//!   undispatched `in_flight`.
//! - P0-2: Portfolio MTM drawdown stop-loss updates/persists across all slots and records sticky
//!   breach; `ArcusXyzPortfolioConfig::validate_canary_caps` blocks per-slot & portfolio-cap
//!   escalation above `base.canary_max_total_notional_usd`.
//! - P1: `build_portfolio_snapshot` sums `.abs()` cross-venue residuals so opposite-signed
//!   residuals across tickers never cancel out.

use super::budget::build_multi_bucket_order_budget;
use super::corporate_actions::{CorporateActionTracker, corporate_action_http_client};
use super::portfolio_config::{ArcusXyzPortfolioConfig, PortfolioSymbolSpec};
use super::portfolio_dispatch::{PortfolioSlotLoan, sync_portfolio_mtm_equity};
use super::portfolio_state::{
    PortfolioEquityBasis, PortfolioSlot, SharedPortfolioState, build_portfolio_snapshot,
};
use super::risk::{MtmStopStore, PersistentHaltGate};
use super::tests::example_cfg;
use super::venues::ARCUS_DMS_TRACK_ID;
use crate::daily_loss::DailyLossGuard;
use crate::exchanges::arcus::{Market as ArcusMarket, Network as ArcusNetwork};
use crate::exchanges::hyperliquid::{PerpAsset, PerpMarket};
use crate::execution::{DmsTrackStatus, PreTradeRiskPipeline};
use crate::runtime::app_harness::{DmsLeaseSpec, build_dms_supervisor, clock_to_monotonic_instant};
use crate::strategy::arcus_xyz_basis::ArcusXyzBasisEngine;
use aleph_domain::{Clock, SystemClock, VenueId};
use rust_decimal::Decimal;
use std::collections::VecDeque;
use std::fs;
use std::str::FromStr;

fn d(s: &str) -> Decimal {
    Decimal::from_str(s).unwrap()
}

fn mk_slot(arc_sym: &str, hl_coin: &str, mid: u16, sid: usize, mtm_pct: f64) -> PortfolioSlot {
    let mut cfg = example_cfg();
    cfg.arcus_symbol = arc_sym.to_owned();
    cfg.hl_dex = "xyz".to_owned();
    cfg.hl_coin = hl_coin.to_owned();
    cfg.shm_book_feed.symbol_id = sid;
    cfg.max_mtm_equity_drawdown_pct = mtm_pct;
    let engine = ArcusXyzBasisEngine::new(cfg.clone()).unwrap();
    let http = corporate_action_http_client().unwrap();
    let corp_tracker = CorporateActionTracker::new(http, ArcusNetwork::Testnet.base_url(), &cfg);
    PortfolioSlot {
        cfg,
        arc_market: ArcusMarket {
            market_id: mid,
            market_display_name: arc_sym.to_owned(),
            status: "ONLINE".into(),
            contract_type: "PERPETUAL".into(),
            base_asset: "SYM".into(),
            quote_asset: "USD".into(),
            tick_size: d("0.01"),
            step_size: d("0.01"),
            tick_tiers: Vec::new(),
            min_order_size: d("0.01"),
            max_order_size: d("100"),
            min_order_notional: d("5"),
            oracle_price: None,
            index_price: None,
            mark_price: None,
            funding_rate: None,
            next_funding_rate: None,
            next_funding_at: None,
        },
        hl_market: PerpMarket {
            asset_id: 100_000 + u32::from(mid),
            asset: PerpAsset {
                name: hl_coin.to_owned(),
                sz_decimals: 2,
                max_leverage: 2,
                is_delisted: false,
                growth_mode: Some("enabled".into()),
                deployer_fee_scale: Some("1.0".into()),
            },
            collateral_token: Some(0),
            mark_price: d("100"),
            oracle_price: d("100"),
            hourly_funding: Decimal::ZERO,
            open_interest: d("1000"),
        },
        shm_feed: None,
        engine,
        corp_tracker,
        last_arc_snap: None,
        pending_markouts: VecDeque::new(),
    }
}

#[test]
fn portfolio_canary_caps_reject_slot_and_portfolio_escalation_above_base_ceiling() {
    let mut base = example_cfg();
    base.hl_dex = "xyz".into();
    base.hl_coin = "xyz:MU".into();
    base.arcus_symbol = "MU-USD".into();
    base.dry_run = false;
    base.canary_max_total_notional_usd = 100.0;
    base.max_notional_usd = 50.0;
    base.clip_usd = 20.0;
    base.canary_max_order_usd = 50.0;

    let mut over_slot = ArcusXyzPortfolioConfig {
        portfolio_max_notional_usd: 80.0,
        base: base.clone(),
        symbols: vec![PortfolioSymbolSpec {
            arcus_symbol: "MU-USD".into(),
            hl_coin: "xyz:MU".into(),
            shm_symbol_id: 1006,
            entry_bp: None,
            exit_bp: None,
            clip_usd: Some(20.0),
            max_notional_usd: Some(150.0),
        }],
    };
    let slot_cfg = over_slot.symbol_config(&over_slot.symbols[0]);
    assert!(
        (slot_cfg.canary_max_total_notional_usd - 100.0).abs() < 1e-9,
        "symbol_config must NOT silently escalate canary_max_total_notional_usd"
    );
    assert!(over_slot.validate_canary_caps().is_err());

    over_slot.symbols[0].max_notional_usd = Some(50.0);
    over_slot.portfolio_max_notional_usd = 120.0;
    assert!(
        over_slot.validate_canary_caps().is_err(),
        "portfolio_max_notional_usd above base.canary_max_total_notional_usd must fail"
    );

    over_slot.portfolio_max_notional_usd = 80.0;
    assert!(over_slot.validate_canary_caps().is_ok());
}

#[test]
fn portfolio_snapshot_sums_absolute_residuals_without_cross_ticker_cancellation() {
    let dir = std::env::temp_dir().join(format!("pf_abs_res_{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&dir).unwrap();
    let mut s0 = mk_slot("NVDA-USD", "xyz:NVDA", 1, 1003, 0.0);
    let mut s1 = mk_slot("AAPL-USD", "xyz:AAPL", 2, 1015, 0.0);
    // +1.0 naked long on NVDA and -1.0 naked short on AAPL must report 2.0, NEVER 0.0!
    s0.engine
        .reconcile_positions(d("1.0"), Decimal::ZERO, 10, 10, 10);
    s1.engine
        .reconcile_positions(d("-1.0"), Decimal::ZERO, 10, 10, 10);
    let base = example_cfg();
    let p_cfg = ArcusXyzPortfolioConfig {
        portfolio_max_notional_usd: 100.0,
        base: base.clone(),
        symbols: Vec::new(),
    };
    let clock = SystemClock;
    let today = super::utc_day_from_clock(&clock);
    let shared = SharedPortfolioState {
        basis: PortfolioEquityBasis::fresh_for_test(&p_cfg, Decimal::from(100)),
        daily_loss: DailyLossGuard::open(None, 0.05, 200.0, today).unwrap(),
        halt_gate: PersistentHaltGate::open(None).unwrap(),
        mtm_store: MtmStopStore::open(&base),
        dms_supervisor: build_dms_supervisor(DmsLeaseSpec {
            track_id: ARCUS_DMS_TRACK_ID,
            venue_id: VenueId::ARCUS,
            account_index: 0,
            market_id: None,
            policy: base.dms_preset.policy(),
            max_daily_fires: base.dms_max_daily_fires,
            today_utc_day: today,
        })
        .unwrap(),
        order_budget: build_multi_bucket_order_budget(&base).unwrap(),
        risk_pipeline: PreTradeRiskPipeline::new(100.0).unwrap(),
        session_eq: 200.0,
        consecutive_poll_errors: 0,
        consecutive_lease_errors: 0,
        last_lease_recovery_mono_ns: None,
        consecutive_residual_rejects: 0,
        arcus_order_rate_limited: false,
        hl_order_rate_limited: false,
        process_started_mono_ns: 0,
    };
    let snap = build_portfolio_snapshot(&shared, 200.0, &[s0, s1], false, true, false);
    assert!(
        (snap.confirmed_position - 2.0).abs() < 1e-9,
        "expected abs residual sum 2.0, got {}",
        snap.confirmed_position
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn portfolio_mtm_sync_updates_all_slots_persists_and_records_sticky_halt() {
    let dir = std::env::temp_dir().join(format!("pf_mtm_sync_{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&dir).unwrap();
    let mut base = example_cfg();
    base.daily_loss_state_path = dir.join("daily_loss.json");
    base.halt_state_path = Some(dir.join("halt.json"));
    base.max_mtm_equity_drawdown_pct = 0.05;

    let mut slots = vec![
        mk_slot("NVDA-USD", "xyz:NVDA", 1, 1003, 0.05),
        mk_slot("AAPL-USD", "xyz:AAPL", 2, 1015, 0.05),
    ];
    let mut mtm_store = MtmStopStore::open(&base);
    let mut halt_gate = PersistentHaltGate::open(base.halt_state_path.clone()).unwrap();

    // Establish peak at $1000 -> no breach.
    let b0 = sync_portfolio_mtm_equity(&mut slots, &mut mtm_store, &mut halt_gate, 1_000.0, 1_000)
        .unwrap();
    assert!(!b0);
    assert!(halt_gate.sticky_reason().is_none());

    // 6% drawdown to $940 (> 5% cap) -> must breach ALL slots, persist MTM state, and arm sticky halt!
    let b1 = sync_portfolio_mtm_equity(&mut slots, &mut mtm_store, &mut halt_gate, 940.0, 2_000)
        .unwrap();
    assert!(b1);
    assert!(halt_gate.sticky_reason().is_some());
    assert!(mtm_store.load().unwrap().is_some());
    for s in &slots {
        assert!(s.engine.mtm_stop_state().is_some_and(|st| st.breached));
    }
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn portfolio_slot_loan_drop_restores_dms_and_shared_state_on_early_error() {
    let dir = std::env::temp_dir().join(format!("pf_loan_drop_{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&dir).unwrap();
    let mut base = example_cfg();
    base.daily_loss_state_path = dir.join("daily_loss.json");
    base.halt_state_path = Some(dir.join("halt.json"));
    let p_cfg = ArcusXyzPortfolioConfig {
        portfolio_max_notional_usd: 100.0,
        base: base.clone(),
        symbols: Vec::new(),
    };
    let clock = SystemClock;
    let today = super::utc_day_from_clock(&clock);
    let now_inst = clock_to_monotonic_instant(&clock);
    let mut dms = build_dms_supervisor(DmsLeaseSpec {
        track_id: ARCUS_DMS_TRACK_ID,
        venue_id: VenueId::ARCUS,
        account_index: 0,
        market_id: None,
        policy: base.dms_preset.policy(),
        max_daily_fires: base.dms_max_daily_fires,
        today_utc_day: today,
    })
    .unwrap();
    let _ = dms
        .begin_renewal(
            ARCUS_DMS_TRACK_ID,
            clock.now_unix_ms() * 1_000,
            now_inst,
            today,
        )
        .unwrap();
    dms.confirm_renewal(ARCUS_DMS_TRACK_ID, now_inst).unwrap();
    assert_eq!(
        dms.status(ARCUS_DMS_TRACK_ID, now_inst, today),
        Some(DmsTrackStatus::Armed)
    );

    let mut slot = mk_slot("NVDA-USD", "xyz:NVDA", 1, 1003, 0.0);
    let mut shared = SharedPortfolioState {
        basis: PortfolioEquityBasis::fresh_for_test(&p_cfg, Decimal::from(100)),
        daily_loss: DailyLossGuard::open(None, 0.05, 200.0, today).unwrap(),
        halt_gate: PersistentHaltGate::open(base.halt_state_path.clone()).unwrap(),
        mtm_store: MtmStopStore::open(&base),
        dms_supervisor: dms,
        order_budget: build_multi_bucket_order_budget(&base).unwrap(),
        risk_pipeline: PreTradeRiskPipeline::new(100.0).unwrap(),
        session_eq: 200.0,
        consecutive_poll_errors: 0,
        consecutive_lease_errors: 0,
        last_lease_recovery_mono_ns: None,
        consecutive_residual_rejects: 0,
        arcus_order_rate_limited: false,
        hl_order_rate_limited: false,
        process_started_mono_ns: 0,
    };

    // Simulate an early `?` error inside a borrowed slot scope WITHOUT calling `.restore()`.
    let res: anyhow::Result<()> = (|| {
        let mut loan =
            PortfolioSlotLoan::borrow_for_test(&mut slot, &mut shared, &p_cfg, 0, 100.0, &clock)?;
        loan.state_mut().arcus_order_rate_limited = true;
        loan.state_mut().consecutive_poll_errors = 7;
        loan.state_mut().consecutive_lease_errors = 3;
        anyhow::bail!("simulated gate failure before explicit restore");
    })();
    assert!(res.is_err());
    // Drop MUST have restored the Armed DMS supervisor, rate-limit flag, AND poll/lease counters!
    assert_eq!(
        shared
            .dms_supervisor
            .status(ARCUS_DMS_TRACK_ID, now_inst, today),
        Some(DmsTrackStatus::Armed)
    );
    assert!(shared.arcus_order_rate_limited);
    assert_eq!(shared.consecutive_poll_errors, 7);
    assert_eq!(shared.consecutive_lease_errors, 3);

    // Exception-safety check: if `borrow_inner` fails mid-construction (session_eq <= 0.0 fails
    // DailyLossGuard::open), neither `slot.engine` nor `shared.dms_supervisor` may be corrupted!
    shared.session_eq = 0.0;
    assert!(
        PortfolioSlotLoan::borrow_for_test(&mut slot, &mut shared, &p_cfg, 0, 100.0, &clock)
            .is_err()
    );
    assert_eq!(
        shared
            .dms_supervisor
            .status(ARCUS_DMS_TRACK_ID, now_inst, today),
        Some(DmsTrackStatus::Armed)
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn hl_perp_price_floor_prevents_normalize_order_from_rounding_above_clip_usd() {
    use crate::exchanges::hyperliquid::{PerpAsset, PerpOrder, TimeInForce};
    let asset = PerpAsset {
        name: "xyz:NVDA".into(),
        sz_decimals: 2,
        max_leverage: 10,
        is_delisted: false,
        growth_mode: Some("enabled".into()),
        deployer_fee_scale: None,
    };
    let q = Decimal::new(13, 2);
    let raw_cap = Decimal::from(20) / q;
    let decimals = asset.price_decimals_at(raw_cap).unwrap();
    let floored = raw_cap
        .round_dp_with_strategy(decimals, rust_decimal::RoundingStrategy::ToNegativeInfinity)
        .normalize();
    assert_eq!(floored, Decimal::new(15384, 2));
    let norm = asset
        .normalize_order(PerpOrder {
            is_buy: true,
            limit_price: floored,
            size: q,
            reduce_only: false,
            time_in_force: TimeInForce::Ioc,
            client_order_id: None,
        })
        .unwrap();
    assert_eq!(norm.limit_price, Decimal::new(15384, 2));
    assert!(norm.limit_price * norm.size <= Decimal::from(20));
}

#[tokio::test]
async fn shared_hl_private_ws_wildcard_caches_multiple_portfolio_coins() {
    use crate::exchanges::hyperliquid::{HyperliquidPrivateWsEvent, LocatedOrder, OpenOrder};
    use crate::runtime::runners::entropy_lighter::ws_state::SharedHlPrivateWs;
    use std::time::Duration;

    let (tx, rx) = tokio::sync::mpsc::channel(8);
    let ws = SharedHlPrivateWs::from_rx_for_test(rx, "*");
    let mk = |coin: &str, oid: u64, cloid: &str| LocatedOrder {
        order: OpenOrder {
            coin: coin.into(),
            side: "B".into(),
            limit_px: "100".into(),
            sz: "0".into(),
            oid,
            timestamp: 1_700_000_000_000,
            original_size: Some("1".into()),
            cloid: Some(cloid.into()),
        },
        status: "filled".into(),
        status_timestamp: 1_700_000_000_010,
    };
    let _ = tx
        .send(HyperliquidPrivateWsEvent::Ready {
            connection_epoch: 1,
        })
        .await;
    let _ = tx
        .send(HyperliquidPrivateWsEvent::OrderUpdate {
            connection_epoch: 1,
            is_snapshot: false,
            orders: vec![mk("xyz:MU", 11, "c-mu"), mk("xyz:NVDA", 22, "c-nvda")],
        })
        .await;
    for _ in 0..50 {
        if ws.lookup_order("c-nvda", 22).is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(ws.lookup_order("c-mu", 11).unwrap().order.coin, "xyz:MU");
    let nvda = ws.lookup_order("c-nvda", 22).unwrap();
    assert_eq!(nvda.order.coin, "xyz:NVDA");
}
