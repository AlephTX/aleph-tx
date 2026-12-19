use super::*;
use crate::daily_loss::utc_day_from_ms;
use crate::runtime::venue_port::VenueKind;
use crate::runtime::venue_port::adapters::{SimOrderOutcome, SimVenuePort};
use crate::strategy::basis_core::NormalizedLegBook;
use crate::strategy::kalman_basis::SessionRegime;
use aleph_domain::JournalNs;
use aleph_exec::journal::ExecutionJournal;
use rust_decimal::Decimal;
use std::path::PathBuf;

const T0: u64 = 1_797_200_000_000;

fn mk_spec(
    venue: VenueKind,
    market: &str,
    maker_fee_bps: f64,
    taker_fee_bps: f64,
    taker_delay_ms: u64,
) -> VenueMarketSpec {
    VenueMarketSpec {
        venue,
        market: market.to_owned(),
        asset_class: "equity".to_owned(),
        tier: "default".to_owned(),
        settlement_currency: None,
        maker_fee_bps,
        taker_fee_bps,
        maker_delay_ms: 0,
        taker_delay_ms,
        step_size: Decimal::new(1, 3),
        min_order_size: Decimal::new(1, 3),
        min_order_notional_usd: 5.0,
        shm_exchange_id: None,
        shm_symbol_id: None,
    }
}

fn mk_cfg(primary: VenueMarketSpec, hedge: VenueMarketSpec, dry_run: bool) -> PairBasisConfig {
    PairBasisConfig {
        pair_id: format!("{}_{}", primary.venue, hedge.venue),
        primary,
        hedge,
        entry_bp: 10.0,
        exit_bp: 0.0,
        max_entry_bp: 80.0,
        persist_ms: 0,
        post_trade_refresh_lock: true,
        clip_usd: 20.0,
        max_notional_usd: 40.0,
        max_order_usd: 20.0,
        max_total_notional_usd: 40.0,
        max_hold_ms: 3_600_000,
        max_book_age_ms: 5_000,
        max_venue_clock_skew_ms: 5_000,
        slippage_bps: 8.0,
        orphan_unwind_slippage_bps: 25.0,
        daily_loss_limit_pct: 0.05,
        first_leg_override: None,
        dual_taker_required: true,
        cross_stablecoin_max_depeg_bps: 30.0,
        cross_stablecoin_max_fx_age_ms: 60_000,
        dry_run,
        shm_bbo_path: None,
        shm_depth_path: None,
        leg1_edge_bounded_min_net_bps: None,
        passive_exit_wait_ms: 0,
        passive_exit_improve_inside_spread: false,
        passive_exit_cancel_edge_floor_bps: 0.5,
        passive_exit_ioc_bypass_edge_bp: None,
        passive_exit_disable_during_us_rth: false,
        orphan_unwind_cooldown_ms: 0,
        exit_taper_start_ms: None,
        exit_taper_floor_bp: None,
        timeout_exit_min_edge_bp: None,
        spread_cost_entry_coeff: 0.0,
        toxicity_guard: Default::default(),
    }
}

fn book(ts: u64, bid: &str, ask: &str) -> NormalizedLegBook {
    NormalizedLegBook::from_l1(
        ts,
        ts,
        bid.parse().expect("bid"),
        Decimal::new(100, 0),
        ask.parse().expect("ask"),
        Decimal::new(100, 0),
    )
    .expect("valid book")
}

fn temp_journal(tag: &str) -> (PathBuf, ExecutionJournal) {
    let dir = std::env::temp_dir().join(format!("pb-{tag}-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).expect("mkdir");
    let path = dir.join("journal.jsonl");
    let mut j = ExecutionJournal::open_and_check_restart(&path).expect("open journal");
    j.write_session_start("pair_basis", "track02", tag, JournalNs(T0 * 1_000_000))
        .expect("session start");
    (dir, j)
}

#[tokio::test]
async fn same_currency_bulk_hyperliquid_executes_paired_entry_without_fx_gate() {
    let mut bulk = mk_spec(VenueKind::Bulk, "BTC-USD", 0.0, 1.5, 0);
    bulk.asset_class = "crypto".to_owned();
    let mut hl = mk_spec(VenueKind::Hyperliquid, "BTC", 1.5, 4.5, 0);
    hl.asset_class = "crypto".to_owned();
    let cfg = mk_cfg(bulk.clone(), hl.clone(), false);

    let p = SimVenuePort::new(bulk, 500.0).expect("p");
    let h = SimVenuePort::new(hl, 500.0).expect("h");
    // 25 bps executable edge: buy Primary @ 100.00, sell Hedge @ 100.25 (> 12 bps 4-leg fee).
    p.set_book(book(T0, "99.98", "100.00"));
    h.set_book(book(T0, "100.25", "100.27"));

    let (dir, journal) = temp_journal("bulk_hl");
    let mut coord = PairBasisCoordinator::new(
        cfg,
        p.clone(),
        h.clone(),
        1000.0,
        utc_day_from_ms(T0),
        Some(journal),
    )
    .expect("coord");
    assert!(!coord.audit().requires_cross_stablecoin_peg);

    let out = coord
        .step(T0, None, SessionRegime::UsRth)
        .await
        .expect("step");
    match out {
        PairStepOutcome::PairedExecuted {
            kind,
            first_filled,
            second_filled,
            orphan_unwound,
            residual,
            ..
        } => {
            assert_eq!(kind, "enter");
            assert!(first_filled > Decimal::ZERO);
            assert_eq!(first_filled, second_filled);
            assert_eq!(orphan_unwound, Decimal::ZERO);
            assert_eq!(residual, Decimal::ZERO);
        }
        other => panic!("expected PairedExecuted, got {other:?}"),
    }
    assert_eq!(p.position() + h.position(), Decimal::ZERO);
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn cross_stablecoin_arcus_xyz_blocks_without_fx_and_executes_with_fresh_fx() {
    let arcus = mk_spec(VenueKind::Arcus, "NVDA-USD", 0.0, 2.25, 0);
    let xyz = mk_spec(VenueKind::TradeXyz, "xyz:NVDA", 0.30, 0.90, 0);
    let cfg = mk_cfg(arcus.clone(), xyz.clone(), false);

    let p = SimVenuePort::new(arcus, 500.0).expect("p");
    let h = SimVenuePort::new(xyz, 500.0).expect("h");
    p.set_book(book(T0, "100.00", "100.02"));
    h.set_book(book(T0, "100.25", "100.27"));

    let mut coord =
        PairBasisCoordinator::new(cfg, p.clone(), h.clone(), 1000.0, utc_day_from_ms(T0), None)
            .expect("coord");
    assert!(coord.audit().requires_cross_stablecoin_peg);

    // 1. Missing FX quote blocks cross-stablecoin entry fail-closed.
    let blocked = coord
        .step(T0, None, SessionRegime::UsRth)
        .await
        .expect("step none");
    assert!(matches!(blocked, PairStepOutcome::Hold { .. }));
    assert_eq!(coord.metrics().fx_blocks, 1);

    // 2. Depegged FX quote (> 30 bps) blocks entry fail-closed.
    let depeg = coord
        .step(
            T0 + 100,
            Some(FxQuote::new(0.995, 1.0, T0 + 100)),
            SessionRegime::UsRth,
        )
        .await
        .expect("step depeg");
    assert!(matches!(depeg, PairStepOutcome::Hold { .. }));
    assert_eq!(coord.metrics().fx_blocks, 2);

    // 2b. Healthy median FX accompanied by single-venue worst_depeg_bps > 30 bp ALSO blocks!
    let single_venue_depeg = coord
        .step(
            T0 + 150,
            Some(FxQuote {
                primary_usd: 0.9999,
                hedge_usd: 1.0,
                observed_at_ms: T0 + 150,
                worst_depeg_bps: Some(35.0),
            }),
            SessionRegime::UsRth,
        )
        .await
        .expect("step single-venue depeg");
    assert!(matches!(single_venue_depeg, PairStepOutcome::Hold { .. }));
    assert_eq!(coord.metrics().fx_blocks, 3);

    // 3. Fresh healthy FX quote permits entry.
    let ok = coord
        .step(
            T0 + 200,
            Some(FxQuote::new(0.9999, 1.0, T0 + 150)),
            SessionRegime::UsRth,
        )
        .await
        .expect("step ok");
    assert!(matches!(ok, PairStepOutcome::PairedExecuted { .. }));
}

#[tokio::test]
async fn leg2_rejection_triggers_bounded_reduce_only_orphan_unwind() {
    let xyz = mk_spec(VenueKind::TradeXyz, "xyz:NVDA", 0.30, 0.90, 0);
    let io = mk_spec(VenueKind::Entropy, "io:NVDA", 0.30, 0.90, 0);
    let cfg = mk_cfg(xyz.clone(), io.clone(), false);

    let p = SimVenuePort::new(xyz, 500.0).expect("p");
    let h = SimVenuePort::new(io, 500.0).expect("h");
    p.set_book(book(T0, "99.98", "100.00"));
    h.set_book(book(T0, "100.25", "100.27"));
    // Leg 1 fills, Leg 2 rejects -> Leg 1 protective reduce-only unwind fills.
    p.push_outcome(SimOrderOutcome::FillFull);
    h.push_outcome(SimOrderOutcome::Reject("ioc_no_liquidity".to_owned()));
    p.push_outcome(SimOrderOutcome::FillFull);

    let mut coord =
        PairBasisCoordinator::new(cfg, p.clone(), h.clone(), 1000.0, utc_day_from_ms(T0), None)
            .expect("coord");

    let out = coord
        .step(T0, None, SessionRegime::UsRth)
        .await
        .expect("step");
    match out {
        PairStepOutcome::PairedExecuted {
            first_filled,
            second_filled,
            orphan_unwound,
            residual,
            ..
        } => {
            assert!(first_filled > Decimal::ZERO);
            assert_eq!(second_filled, Decimal::ZERO);
            assert_eq!(orphan_unwound, first_filled);
            assert_eq!(residual, Decimal::ZERO);
        }
        other => panic!("expected unwind execution, got {other:?}"),
    }
    assert_eq!(p.position(), Decimal::ZERO);
    assert_eq!(h.position(), Decimal::ZERO);
    let orders = p.submitted_orders();
    assert_eq!(orders.len(), 2);
    assert!(orders[1].reduce_only);
}

#[tokio::test]
async fn shutdown_verification_is_strictly_fail_closed_on_account_failure_or_uncertain_intent() {
    let xyz = mk_spec(VenueKind::TradeXyz, "xyz:NVDA", 0.30, 0.90, 0);
    let io = mk_spec(VenueKind::Entropy, "io:NVDA", 0.30, 0.90, 0);
    let cfg = mk_cfg(xyz.clone(), io.clone(), false);

    let p = SimVenuePort::new(xyz, 500.0).expect("p");
    let h = SimVenuePort::new(io, 500.0).expect("h");
    p.set_book(book(T0, "99.98", "100.00"));
    h.set_book(book(T0, "100.25", "100.27"));

    // Case 1: Fresh account query fails on hedge -> ShutdownUnverified blocks restart.
    let (dir1, j1) = temp_journal("shut_fail");
    let path1 = dir1.join("journal.jsonl");
    let mut c1 = PairBasisCoordinator::new(
        cfg.clone(),
        p.clone(),
        h.clone(),
        1000.0,
        utc_day_from_ms(T0),
        Some(j1),
    )
    .expect("c1");
    h.fail_next_account_queries(1);
    assert!(c1.verify_clean_shutdown(T0 + 500).await.is_err());
    drop(c1);
    assert!(ExecutionJournal::check_clean_restart(&path1).is_err());
    let _ = std::fs::remove_dir_all(dir1);

    // Case 2: UncertainTimeout leaves unresolved intent -> halts & blocks CleanShutdown.
    let (dir2, j2) = temp_journal("shut_uncertain");
    let path2 = dir2.join("journal.jsonl");
    p.push_outcome(SimOrderOutcome::UncertainTimeout);
    let mut c2 = PairBasisCoordinator::new(
        cfg.clone(),
        p.clone(),
        h.clone(),
        1000.0,
        utc_day_from_ms(T0),
        Some(j2),
    )
    .expect("c2");
    let step = c2
        .step(T0, None, SessionRegime::UsRth)
        .await
        .expect("step uncertain");
    assert!(matches!(step, PairStepOutcome::HaltedUncertain { .. }));
    assert!(c2.is_halted());
    assert!(c2.verify_clean_shutdown(T0 + 600).await.is_err());
    drop(c2);
    assert!(ExecutionJournal::check_clean_restart(&path2).is_err());
    let _ = std::fs::remove_dir_all(dir2);

    // Case 3: Both accounts fresh, flat, 0 open orders, 0 unresolved -> CleanShutdown passes!
    let (dir3, j3) = temp_journal("shut_clean");
    let path3 = dir3.join("journal.jsonl");
    let mut c3 = PairBasisCoordinator::new(
        cfg,
        p.clone(),
        h.clone(),
        1000.0,
        utc_day_from_ms(T0),
        Some(j3),
    )
    .expect("c3");
    c3.verify_clean_shutdown(T0 + 700)
        .await
        .expect("clean shutdown");
    drop(c3);
    assert!(ExecutionJournal::check_clean_restart(&path3).is_ok());
    let _ = std::fs::remove_dir_all(dir3);
}

#[tokio::test]
async fn dry_run_and_zero_fill_do_not_stall_in_flight() {
    let xyz = mk_spec(VenueKind::TradeXyz, "xyz:NVDA", 0.30, 0.90, 0);
    let io = mk_spec(VenueKind::Entropy, "io:NVDA", 0.30, 0.90, 0);
    let p = SimVenuePort::new(xyz.clone(), 500.0).expect("p");
    let h = SimVenuePort::new(io.clone(), 500.0).expect("h");
    p.set_book(book(T0, "99.98", "100.00"));
    h.set_book(book(T0, "100.25", "100.27"));

    // Dry-run emits consecutive shadow signals without stalling in_flight.
    let mut shadow = PairBasisCoordinator::new(
        mk_cfg(xyz.clone(), io.clone(), true),
        p.clone(),
        h.clone(),
        1000.0,
        utc_day_from_ms(T0),
        None,
    )
    .expect("shadow");
    assert!(matches!(
        shadow
            .step(T0, None, SessionRegime::UsRth)
            .await
            .expect("s1"),
        PairStepOutcome::ShadowSignal {
            action_kind: "enter_pair_ioc",
            ..
        }
    ));
    assert!(matches!(
        shadow
            .step(T0 + 50, None, SessionRegime::UsRth)
            .await
            .expect("s2"),
        PairStepOutcome::ShadowSignal {
            action_kind: "enter_pair_ioc",
            ..
        }
    ));
    assert!(p.submitted_orders().is_empty());

    // Live leg1 rejection clears in_flight so next tick can still execute.
    p.push_outcome(SimOrderOutcome::Reject("ioc_miss".to_owned()));
    p.push_outcome(SimOrderOutcome::FillFull);
    h.push_outcome(SimOrderOutcome::FillFull);
    let mut live = PairBasisCoordinator::new(
        mk_cfg(xyz, io, false),
        p.clone(),
        h.clone(),
        1000.0,
        utc_day_from_ms(T0),
        None,
    )
    .expect("live");
    assert!(matches!(
        live.step(T0, None, SessionRegime::UsRth).await.expect("l1"),
        PairStepOutcome::Hold { .. }
    ));
    assert!(matches!(
        live.step(T0 + 50, None, SessionRegime::UsRth)
            .await
            .expect("l2"),
        PairStepOutcome::PairedExecuted { .. }
    ));
}

struct ReadOnlyWrapper(SimVenuePort);

#[async_trait::async_trait]
impl crate::runtime::venue_port::VenuePort for ReadOnlyWrapper {
    fn spec(&self) -> &VenueMarketSpec {
        self.0.spec()
    }
    async fn fetch_book(&self, now_ms: u64) -> anyhow::Result<NormalizedLegBook> {
        self.0.fetch_book(now_ms).await
    }
    async fn fetch_account(
        &self,
        now_ms: u64,
    ) -> anyhow::Result<crate::runtime::venue_port::VenueAccountState> {
        self.0.fetch_account(now_ms).await
    }
    async fn submit_order(
        &self,
        _req: &crate::runtime::venue_port::VenueOrderReq,
    ) -> anyhow::Result<crate::runtime::venue_port::VenueOrderResult> {
        anyhow::bail!("read-only port")
    }
    async fn cancel_all(&self) -> anyhow::Result<usize> {
        anyhow::bail!("read-only port")
    }
}

#[tokio::test]
async fn dry_run_shutdown_skips_write_cancel_all_but_keeps_authoritative_account_checks() {
    let bulk = mk_spec(VenueKind::Bulk, "MU-USD", 0.0, 3.50, 0);
    let xyz = mk_spec(VenueKind::TradeXyz, "xyz:MU", 0.30, 0.90, 0);
    let p_sim = SimVenuePort::new(bulk.clone(), 100.0).expect("p");
    let h_sim = SimVenuePort::new(xyz.clone(), 100.0).expect("h");

    // Dry-run with read-only primary succeeds when both accounts are fresh & flat.
    let mut dry = PairBasisCoordinator::new(
        mk_cfg(bulk.clone(), xyz.clone(), true),
        ReadOnlyWrapper(p_sim.clone()),
        h_sim.clone(),
        200.0,
        utc_day_from_ms(T0),
        None,
    )
    .expect("dry");
    dry.verify_clean_shutdown(T0 + 100)
        .await
        .expect("dry-run shutdown passes with read-only port");

    // Dry-run STILL fails closed when authoritative account query fails.
    p_sim.fail_next_account_queries(1);
    assert!(dry.verify_clean_shutdown(T0 + 200).await.is_err());

    // Live mode MUST fail closed when cancel_all errors on a read-only port.
    let mut live = PairBasisCoordinator::new(
        mk_cfg(bulk, xyz, false),
        ReadOnlyWrapper(p_sim),
        h_sim,
        200.0,
        utc_day_from_ms(T0),
        None,
    )
    .expect("live");
    assert!(live.verify_clean_shutdown(T0 + 300).await.is_err());
}

#[tokio::test]
async fn cross_stablecoin_unscales_primary_limit_prices_to_native_currency_and_rejects_future_fx() {
    use crate::runtime::venue_port::live::quantize_price_for_tick;

    let arcus = mk_spec(VenueKind::Arcus, "NVDA-USD", 0.0, 2.25, 0);
    let xyz = mk_spec(VenueKind::TradeXyz, "xyz:NVDA", 0.30, 0.90, 0);
    let cfg = mk_cfg(arcus.clone(), xyz.clone(), false);

    let p = SimVenuePort::new(arcus, 500.0).expect("p");
    let h = SimVenuePort::new(xyz, 500.0).expect("h");
    // Raw Arcus book is 100.00 / 100.02 USDG; TradeXYZ is 100.25 / 100.27 USDC (+23 bp raw edge > entry_bp).
    // With USDG = 0.9980 USD (within 30 bps depeg limit), scaled Arcus ask is ~99.82 USDC -> +43 bp edge.
    p.set_book(book(T0, "100.00", "100.02"));
    h.set_book(book(T0, "100.25", "100.27"));

    let mut coord =
        PairBasisCoordinator::new(cfg, p.clone(), h.clone(), 1000.0, utc_day_from_ms(T0), None)
            .expect("coord");

    // 1. Future FX timestamp beyond max_venue_clock_skew_ms MUST block entry cleanly,
    // while bounded minor NTP skew (<= max_venue_clock_skew_ms) is accepted.
    let future_fx = FxQuote::new(0.9980, 1.0, T0 + 5_001);
    let blocked = coord
        .step(T0, Some(future_fx), SessionRegime::UsRth)
        .await
        .expect("future fx step");
    assert!(matches!(
        blocked,
        PairStepOutcome::Hold { ref reason } if reason == "future_cross_stablecoin_fx"
    ));
    assert_eq!(coord.metrics().fx_blocks, 1);

    // 2. Valid non-unit FX (0.9980) with bounded minor future clock skew (+200ms <= 5000ms) MUST
    // succeed and unscale primary buy limit back to native USDG (~100.02 * 1.0008 = 100.100016),
    // NOT leave it at the scaled USDC value (~99.90)!
    p.push_outcome(SimOrderOutcome::FillFull);
    h.push_outcome(SimOrderOutcome::FillFull);
    let fx = FxQuote::new(0.9980, 1.0, T0 + 200);
    let entered = coord
        .step(T0, Some(fx), SessionRegime::UsRth)
        .await
        .expect("enter step");
    assert!(matches!(entered, PairStepOutcome::PairedExecuted { .. }));

    let p_orders = p.submitted_orders();
    assert_eq!(p_orders.len(), 1);
    let native_buy_limit = p_orders[0].limit_price;
    // Raw ask is 100.02 with 8 bp slippage => ~100.100016 USDG (strictly > 100.05, proving unscaling occurred!).
    assert!(
        native_buy_limit > Decimal::new(10005, 2) && native_buy_limit < Decimal::new(10015, 2),
        "expected unscaled native USDG buy limit ~100.10, got {native_buy_limit}"
    );
    // Conservative buy tick quantization rounds down to 100.10 (never exceeding unscaled limit).
    let tick = Decimal::new(1, 2);
    let q_buy = quantize_price_for_tick(native_buy_limit, tick, true);
    assert!(q_buy <= native_buy_limit);
    assert_eq!(q_buy, Decimal::new(10010, 2));

    // 3. ExitPairIoc with same 0.9980 FX must also unscale primary sell limit back to native USDG (~99.92 USDG).
    p.set_book(book(T0 + 500, "100.00", "100.02"));
    h.set_book(book(T0 + 500, "99.78", "99.80"));
    p.push_outcome(SimOrderOutcome::FillFull);
    h.push_outcome(SimOrderOutcome::FillFull);
    let fx_exit = FxQuote::new(0.9980, 1.0, T0 + 500);
    let exited = coord
        .step(T0 + 500, Some(fx_exit), SessionRegime::UsRth)
        .await
        .expect("exit step");
    assert!(matches!(exited, PairStepOutcome::PairedExecuted { .. }));
    let p_orders2 = p.submitted_orders();
    assert_eq!(p_orders2.len(), 2);
    let native_sell_limit = p_orders2[1].limit_price;
    // Raw bid is 100.00 with 8 bp slippage => ~99.92 USDG (strictly > 99.85, whereas scaled would be ~99.72!).
    assert!(
        native_sell_limit > Decimal::new(9985, 2) && native_sell_limit < Decimal::new(9995, 2),
        "expected unscaled native USDG sell limit ~99.92, got {native_sell_limit}"
    );
    let q_sell = quantize_price_for_tick(native_sell_limit, tick, false);
    assert!(q_sell >= native_sell_limit);
}

#[tokio::test]
async fn periodic_authoritative_open_order_latches_halt_before_inventory_update() {
    for primary_open in [true, false] {
        let p_spec = mk_spec(VenueKind::TradeXyz, "xyz:NVDA", 0.3, 0.9, 0);
        let h_spec = mk_spec(VenueKind::Entropy, "io:NVDA", 0.3, 0.9, 0);
        let cfg = mk_cfg(p_spec.clone(), h_spec.clone(), false);
        let p = SimVenuePort::new(p_spec, 500.0).expect("sim primary");
        let h = SimVenuePort::new(h_spec, 500.0).expect("sim hedge");
        let mut coord = PairBasisCoordinator::new(
            cfg,
            p.clone(),
            h.clone(),
            1_000.0,
            utc_day_from_ms(T0),
            None,
        )
        .expect("coordinator");
        coord.reconcile_from_venues(T0).await.expect("flat control");
        assert!(!coord.is_halted());

        p.set_position(Decimal::new(2, 1));
        h.set_position(Decimal::new(-2, 1));
        if primary_open {
            p.set_open_orders(1);
        } else {
            h.set_open_orders(1);
        }
        let err = coord
            .reconcile_from_venues(T0 + 1)
            .await
            .expect_err("open order blocks reconciliation");
        assert!(
            err.to_string()
                .contains("unexpected open orders during IOC reconciliation")
        );
        assert!(coord.is_halted());
        assert_eq!(coord.core().inv_primary(), Decimal::ZERO);
        assert_eq!(coord.core().inv_hedge(), Decimal::ZERO);
        let outcome = coord
            .step(T0 + 2, None, SessionRegime::UsRth)
            .await
            .expect("halted tick");
        assert!(matches!(outcome, PairStepOutcome::HaltedRisk { .. }));
        assert!(p.submitted_orders().is_empty());
        assert!(h.submitted_orders().is_empty());
    }
}

#[tokio::test]
async fn edge_bounded_leg1_limit_tightens_entry_and_normal_exit_but_preserves_timeout_exit() {
    let p_spec = mk_spec(VenueKind::TradeXyz, "xyz:MU", 0.30, 0.90, 0);
    let h_spec = mk_spec(VenueKind::Entropy, "io:MU", 0.30, 0.90, 0);
    let mut cfg = mk_cfg(p_spec.clone(), h_spec.clone(), false);
    cfg.entry_bp = 5.0;
    cfg.exit_bp = 0.0;
    cfg.slippage_bps = 15.0;
    cfg.max_hold_ms = 60_000;
    cfg.leg1_edge_bounded_min_net_bps = Some(2.0); // rt_fee=3.60 -> hurdle=5.60 bp

    let p = SimVenuePort::new(p_spec, 500.0).expect("sim p");
    let h = SimVenuePort::new(h_spec, 500.0).expect("sim h");
    // Entry: primary ask = 100.00, hedge bid = 100.12 (+12 bp raw).
    // Static 15bp slip would allow buy up to 100.15 (negative edge!), whereas
    // edge-bounded limit must cap Leg-1 buy at 100.12 * (1 - 0.00056) = 100.0639328!
    p.set_book(book(T0, "99.99", "100.00"));
    h.set_book(book(T0, "100.12", "100.13"));
    p.push_outcome(SimOrderOutcome::FillFull);
    h.push_outcome(SimOrderOutcome::FillFull);

    let mut coord = PairBasisCoordinator::new(
        cfg.clone(),
        p.clone(),
        h.clone(),
        1_000.0,
        utc_day_from_ms(T0),
        None,
    )
    .expect("coord");
    let entered = coord
        .step(T0, None, SessionRegime::UsRth)
        .await
        .expect("enter");
    assert!(matches!(entered, PairStepOutcome::PairedExecuted { .. }));
    let entry_lim = p.submitted_orders()[0].limit_price;
    assert!(
        entry_lim > Decimal::new(10006, 2) && entry_lim < Decimal::new(10007, 2),
        "expected edge-bounded entry buy limit ~100.0639, got {entry_lim}"
    );

    // Normal convergence exit (timed_out=false): primary bid=100.05, hedge ask=100.03.
    // Static 15bp slip would sell down to 99.90; exit edge guard (exit_bp=0 - 2bp tol) keeps floor >= 100.01!
    p.set_book(book(T0 + 500, "100.05", "100.06"));
    h.set_book(book(T0 + 500, "100.02", "100.03"));
    p.push_outcome(SimOrderOutcome::FillFull);
    h.push_outcome(SimOrderOutcome::FillFull);
    let exited = coord
        .step(T0 + 500, None, SessionRegime::UsRth)
        .await
        .expect("exit");
    assert!(matches!(exited, PairStepOutcome::PairedExecuted { .. }));
    let exit_lim = p.submitted_orders()[1].limit_price;
    assert!(
        exit_lim >= Decimal::new(10000, 2),
        "expected tight edge-bounded exit sell limit >= 100.00, got {exit_lim}"
    );

    // Forced timeout exit (timed_out=true) MUST preserve full static slippage_bps (~99.85).
    let (to_p, _) = cfg.bound_pair_limits(PairLimitContext {
        first_leg: LegRole::Primary,
        direction_primary_buy: false,
        reduce_only: true,
        timed_out: true,
        effective_exit_bp: cfg.exit_bp,
        eval_primary: &book(T0 + 6_000, "100.00", "100.01"),
        hedge_book: &book(T0 + 6_000, "100.02", "100.03"),
        primary_price_scale: Decimal::ONE,
        primary_native_limit: Decimal::new(9985, 2),
        hedge_native_limit: Decimal::new(10018, 2),
    });
    assert_eq!(to_p, Decimal::new(9985, 2));
}

#[tokio::test]
async fn passive_post_only_exit_inside_spread_fill_cancel_race_and_fail_closed() {
    use crate::runtime::venue_port::OrderTimeInForce;
    let p_spec = mk_spec(VenueKind::TradeXyz, "xyz:MU", 0.30, 0.90, 0);
    let h_spec = mk_spec(VenueKind::Entropy, "io:MU", 0.30, 0.90, 0);
    let mut cfg = mk_cfg(p_spec.clone(), h_spec.clone(), false);
    cfg.entry_bp = 5.0;
    cfg.exit_bp = 0.0;
    cfg.passive_exit_wait_ms = 60;
    cfg.passive_exit_improve_inside_spread = true;
    cfg.passive_exit_cancel_edge_floor_bps = 0.5;

    // 1. Inside-spread Post-Only exit fills passively via private-WS fast push after 1 tick -> Leg-2 IOC hedges!
    let p = SimVenuePort::new(p_spec.clone(), 500.0).expect("sim p");
    let h = SimVenuePort::new(h_spec.clone(), 500.0).expect("sim h");
    p.set_tick_size(Decimal::new(1, 2)); // $0.01 tick
    p.set_fast_terminal_push(true);
    p.set_book(book(T0, "99.95", "100.00"));
    h.set_book(book(T0, "100.12", "100.14"));
    p.push_outcome(SimOrderOutcome::FillFull);
    h.push_outcome(SimOrderOutcome::FillFull);

    let (jdir, journal) = temp_journal("passive_exit");
    let mut coord = PairBasisCoordinator::new(
        cfg.clone(),
        p.clone(),
        h.clone(),
        1_000.0,
        utc_day_from_ms(T0),
        Some(journal),
    )
    .expect("coord");
    assert!(matches!(
        coord.step(T0, None, SessionRegime::UsRth).await.unwrap(),
        PairStepOutcome::PairedExecuted { kind: "enter", .. }
    ));
    // Wide primary spread 100.00 / 100.10, hedge ask 100.00 -> sell PostOnly steps inside to 100.01!
    p.set_book(book(T0 + 300, "100.00", "100.10"));
    h.set_book(book(T0 + 300, "99.98", "100.00"));
    p.push_outcome(SimOrderOutcome::RestThenFill { after_polls: 1 });
    h.push_outcome(SimOrderOutcome::FillFull);
    let exited = coord
        .step(T0 + 300, None, SessionRegime::UsRth)
        .await
        .unwrap();
    assert!(matches!(
        exited,
        PairStepOutcome::PairedExecuted { kind: "exit", .. }
    ));
    let exit_req = &p.submitted_orders()[1];
    assert_eq!(exit_req.tif, OrderTimeInForce::PostOnly);
    assert!(exit_req.reduce_only);
    assert_eq!(exit_req.limit_price, Decimal::new(10001, 2));
    assert!(p.position().is_zero() && h.position().is_zero());
    coord.verify_clean_shutdown(T0 + 400).await.unwrap();
    let _ = std::fs::remove_dir_all(&jdir);

    // 2. Cancel-race fill (fill_on_cancel_ratio=1) hedges Leg-2 immediately with zero orphan;
    //    zero-fill cancel clears in_flight cleanly; uncertain post-cancel halts fail-closed!
    for (ratio, expect_halt) in [
        (Decimal::ZERO, false),
        (Decimal::ONE, false),
        (Decimal::ZERO, true),
    ] {
        let p2 = SimVenuePort::new(p_spec.clone(), 500.0).expect("sim p2");
        let h2 = SimVenuePort::new(h_spec.clone(), 500.0).expect("sim h2");
        p2.set_tick_size(Decimal::new(1, 2));
        p2.set_book(book(T0, "99.95", "100.00"));
        h2.set_book(book(T0, "100.12", "100.14"));
        p2.push_outcome(SimOrderOutcome::FillFull);
        h2.push_outcome(SimOrderOutcome::FillFull);
        let mut c2 = PairBasisCoordinator::new(
            cfg.clone(),
            p2.clone(),
            h2.clone(),
            1_000.0,
            utc_day_from_ms(T0),
            None,
        )
        .expect("c2");
        let _ = c2.step(T0, None, SessionRegime::UsRth).await.unwrap();

        p2.set_book(book(T0 + 300, "100.00", "100.10"));
        h2.set_book(book(T0 + 300, "99.98", "100.00"));
        if expect_halt {
            p2.push_outcome(SimOrderOutcome::RestUncertainAfterCancel);
        } else {
            p2.push_outcome(SimOrderOutcome::RestUntilCanceled {
                fill_on_cancel_ratio: ratio,
            });
            h2.push_outcome(SimOrderOutcome::FillFull);
        }
        let out = c2.step(T0 + 300, None, SessionRegime::UsRth).await.unwrap();
        assert!(p2.cancel_calls() >= 1);
        if expect_halt {
            assert!(matches!(out, PairStepOutcome::HaltedUncertain { .. }));
            assert!(c2.is_halted());
        } else if ratio == Decimal::ONE {
            assert!(matches!(
                out,
                PairStepOutcome::PairedExecuted { kind: "exit", .. }
            ));
            assert!(p2.position().is_zero() && h2.position().is_zero());
        } else {
            assert!(matches!(out, PairStepOutcome::Hold { .. }));
            assert!(!c2.is_halted());
        }
    }
}

#[path = "pair_basis_fx_tests.rs"]
mod fx;
#[path = "pair_basis_jump_and_fill_tests.rs"]
mod jump_and_fill;
#[path = "pair_basis_passive_supervision_tests.rs"]
mod passive_supervision;
#[path = "pair_basis_pin_and_kalman_tests.rs"]
mod pin_and_kalman;
#[path = "pair_basis_quote_guard_tests.rs"]
mod quote_guard;
#[path = "pair_basis_quote_order_tests.rs"]
mod quote_order;
#[path = "pair_basis_traded_book_tests.rs"]
mod traded_book;
#[path = "pair_basis_unwind_clock_tests.rs"]
mod unwind_clock;
#[path = "pair_basis_unwind_quote_tests.rs"]
mod unwind_quote;
#[path = "pair_basis_valuation_heal_tests.rs"]
mod valuation_heal;
