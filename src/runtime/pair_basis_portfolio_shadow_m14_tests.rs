//! Milestone 14 (Pillar 14A) tests: shadow/canary portfolio budget-ranking-reserve parity
//! with live `pair_basis_portfolio.rs` under `SlotPass::order_with_budget`, `PortfolioRiskCaps`,
//! `PortfolioNotionalCapBasis` (`TwoLegGross` vs `LegacyOneSide`), per-venue leverage/margin/429
//! cooldowns, `slot_retry_after_ms`, `DailyLossGuard` + unpriced reserve, and sibling residuals.

use super::*;
use crate::runtime::venue_port::adapters::SimVenuePort;
use crate::runtime::venue_port::{VenueAccountState, VenueKind};
use crate::strategy::basis_core::NormalizedLegBook;
use crate::strategy::pair_basis::test_support::{test_cfg, test_spec};
use aleph_domain::VirtualClock;
use rust_decimal::Decimal;
use std::str::FromStr;

const T0: u64 = 1_750_000_000_000;

fn dec(s: &str) -> Decimal {
    Decimal::from_str(s).unwrap()
}

fn mk_book(ts: u64, bid: &str, ask: &str) -> NormalizedLegBook {
    let b = dec(bid);
    let a = dec(ask);
    NormalizedLegBook {
        bid_px: b,
        bid_sz: dec("100"),
        ask_px: a,
        ask_sz: dec("100"),
        bids: vec![(b, dec("100"))],
        asks: vec![(a, dec("100"))],
        source_ms: ts,
        receipt_ms: ts,
    }
}

#[allow(clippy::too_many_arguments)]
fn mk_slot_with_min(
    pair_id: &str,
    p_venue: VenueKind,
    p_mkt: &str,
    h_venue: VenueKind,
    h_mkt: &str,
    clip_usd: f64,
    min_notional_usd: f64,
    today: i32,
) -> (
    PairBasisCoordinator<SimVenuePort, SimVenuePort>,
    SimVenuePort,
    SimVenuePort,
) {
    let mut primary = test_spec(p_venue, p_mkt);
    primary.step_size = dec("0.01");
    primary.min_order_size = dec("0.01");
    primary.min_order_notional_usd = min_notional_usd;
    primary.settlement_currency = Some("USDC".to_owned());
    primary.taker_fee_bps = 1.0;
    let mut hedge = test_spec(h_venue, h_mkt);
    hedge.step_size = dec("0.01");
    hedge.min_order_size = dec("0.01");
    hedge.min_order_notional_usd = min_notional_usd;
    hedge.settlement_currency = Some("USDC".to_owned());
    hedge.taker_fee_bps = 1.0;
    let mut cfg = test_cfg(pair_id, primary.clone(), hedge.clone());
    cfg.dry_run = true;
    cfg.entry_bp = 5.0;
    cfg.exit_bp = 0.0;
    cfg.clip_usd = clip_usd;
    cfg.max_order_usd = clip_usd;
    cfg.max_notional_usd = clip_usd * 2.0;
    cfg.max_total_notional_usd = clip_usd * 4.0;
    cfg.slippage_bps = 15.0;
    cfg.daily_loss_limit_pct = 0.05;
    cfg.max_incomplete_cash_cycles = 2;
    cfg.toxicity_guard.enabled = false;
    cfg.leg2_liquidity_guard.enabled = false;
    let p = SimVenuePort::new(primary, 500.0).unwrap();
    let h = SimVenuePort::new(hedge, 500.0).unwrap();
    p.set_fast_book_max_age_ms(Some(5_000));
    h.set_fast_book_max_age_ms(Some(5_000));
    let coord = PairBasisCoordinator::new_for_portfolio(
        cfg,
        p.clone(),
        h.clone(),
        1_000.0,
        today,
        None,
        OrderIdentityScope::portfolio("shadow_m14"),
    )
    .unwrap();
    (coord, p, h)
}

fn mk_slot(
    pair_id: &str,
    p_venue: VenueKind,
    p_mkt: &str,
    h_venue: VenueKind,
    h_mkt: &str,
    clip_usd: f64,
    today: i32,
) -> (
    PairBasisCoordinator<SimVenuePort, SimVenuePort>,
    SimVenuePort,
    SimVenuePort,
) {
    mk_slot_with_min(
        pair_id, p_venue, p_mkt, h_venue, h_mkt, clip_usd, 5.0, today,
    )
}

fn acct(eq: f64, avail: f64, ts: u64) -> VenueAccountState {
    VenueAccountState {
        equity_usd: eq,
        available_margin_usd: avail,
        position_qty: Decimal::ZERO,
        open_orders_count: 0,
        is_authoritative: true,
        observed_at_ms: ts,
    }
}

fn fx_none(_: &str, _: &str, _: u64) -> Option<FxQuote> {
    None
}

#[tokio::test]
async fn shadow_tick_ranks_executable_smaller_clip_ahead_of_over_cap_peer_under_two_leg_gross() {
    let today = utc_day_from_ms(T0);
    let clock = VirtualClock::new(T0);
    let (c0, p0, h0) = mk_slot_with_min(
        "big_clip",
        VenueKind::TradeXyz,
        "xyz:NVDA",
        VenueKind::Entropy,
        "io:NVDA",
        60.0,
        55.0,
        today,
    );
    let (c1, p1, h1) = mk_slot(
        "fit_clip",
        VenueKind::TradeXyz,
        "xyz:AAPL",
        VenueKind::Entropy,
        "io:AAPL",
        40.0,
        today,
    );
    // Slot 0 has higher edge (+40 bp) than Slot 1 (+20 bp), but under TwoLegGross with
    // portfolio_max_notional_usd = $100 (max one-side = $50), Slot 0 ($60) exceeds cap while
    // Slot 1 ($40) fits cleanly.
    p0.set_book(mk_book(T0, "99.58", "99.60"));
    h0.set_book(mk_book(T0, "100.00", "100.02"));
    p1.set_book(mk_book(T0, "99.78", "99.80"));
    h1.set_book(mk_book(T0, "100.00", "100.02"));

    let mut coords = vec![c0, c1];
    let caps = PortfolioRiskCaps {
        portfolio_max_notional_usd: 100.0,
        max_venue_margin_util: 0.70,
        max_venue_leverage: 3.0,
    };
    let telemetry = PortfolioTelemetry::new_shadow(&coords, caps, T0);
    let daily_loss = DailyLossGuard::open(None, 0.05, telemetry.total_equity_usd(), today).unwrap();
    let pass = SlotPass::new(coords.len());
    let retry = vec![0_u64; coords.len()];
    let mut fx_blocks = vec![BTreeMap::new(); coords.len()];
    let mut last_fx = vec![None; coords.len()];
    let mut budget_blocks = vec![BTreeMap::new(); coords.len()];

    let outcomes = step_portfolio_shadow_tick(
        &mut coords,
        &pass,
        &telemetry,
        &daily_loss,
        caps,
        PortfolioNotionalCapBasis::TwoLegGross,
        &retry,
        &clock,
        &mut fx_none,
        &mut fx_blocks,
        &mut last_fx,
        &mut budget_blocks,
    )
    .await
    .unwrap();
    let order: Vec<usize> = outcomes.iter().map(|(i, _)| *i).collect();
    assert_eq!(
        order,
        vec![1, 0],
        "fit_clip must execute ahead of over-cap big_clip"
    );
    assert!(matches!(
        &outcomes[0].1,
        PairStepOutcome::ShadowSignal {
            action_kind: "enter_pair_ioc",
            ..
        }
    ));
    assert_eq!(
        outcomes[1].1,
        PairStepOutcome::Hold {
            reason: "portfolio_notional_cap".to_owned()
        }
    );
    assert_eq!(coords[1].metrics().signals_enter, 1);
    assert_eq!(coords[0].metrics().signals_enter, 0);
    assert_eq!(budget_blocks[0].get("portfolio_notional_cap"), Some(&1));
    assert!(budget_blocks[1].is_empty());

    // Under LegacyOneSide ($100 one-side cap), Slot 0 ($60) NOW fits and ranks ahead of Slot 1.
    let outcomes_legacy = step_portfolio_shadow_tick(
        &mut coords,
        &pass,
        &telemetry,
        &daily_loss,
        caps,
        PortfolioNotionalCapBasis::LegacyOneSide,
        &retry,
        &clock,
        &mut fx_none,
        &mut fx_blocks,
        &mut last_fx,
        &mut budget_blocks,
    )
    .await
    .unwrap();
    let legacy_order: Vec<usize> = outcomes_legacy.iter().map(|(i, _)| *i).collect();
    assert_eq!(legacy_order, vec![0, 1]);
    assert!(matches!(
        &outcomes_legacy[0].1,
        PairStepOutcome::ShadowSignal {
            action_kind: "enter_pair_ioc",
            ..
        }
    ));
    assert!(matches!(
        &outcomes_legacy[1].1,
        PairStepOutcome::ShadowSignal {
            action_kind: "enter_pair_ioc",
            ..
        }
    ));
}

#[tokio::test]
async fn shadow_tick_enforces_venue_leverage_margin_util_cooldown_and_retry_backoff() {
    let today = utc_day_from_ms(T0);
    let clock = VirtualClock::new(T0);
    let (c0, p0, h0) = mk_slot(
        "slot_bulk",
        VenueKind::Bulk,
        "BTC-USD",
        VenueKind::TradeXyz,
        "xyz:BTC",
        50.0,
        today,
    );
    let (c1, p1, h1) = mk_slot(
        "slot_ent",
        VenueKind::Entropy,
        "io:NVDA",
        VenueKind::TradeXyz,
        "xyz:NVDA",
        50.0,
        today,
    );
    p0.set_book(mk_book(T0, "99.58", "99.60"));
    h0.set_book(mk_book(T0, "100.00", "100.02"));
    p1.set_book(mk_book(T0, "99.78", "99.80"));
    h1.set_book(mk_book(T0, "100.00", "100.02"));

    let mut coords = vec![c0, c1];
    let caps = PortfolioRiskCaps {
        portfolio_max_notional_usd: 500.0,
        max_venue_margin_util: 0.70,
        max_venue_leverage: 2.0,
    };
    let mut telemetry = PortfolioTelemetry::new_shadow(&coords, caps, T0);
    // 1. Tight leverage on Bulk: $2 * 2x = $4 < $5 min_order_notional => Slot 0 deprioritized & blocked.
    telemetry.record_venue_account(VenueKind::Bulk.as_str(), &acct(2.0, 2.0, T0));
    telemetry.record_venue_account(VenueKind::Entropy.as_str(), &acct(500.0, 500.0, T0));
    telemetry.record_venue_account(VenueKind::TradeXyz.as_str(), &acct(500.0, 500.0, T0));
    let daily_loss = DailyLossGuard::open(None, 0.05, telemetry.total_equity_usd(), today).unwrap();
    let pass = SlotPass::new(coords.len());
    let mut fx_blocks = vec![BTreeMap::new(); coords.len()];
    let mut last_fx = vec![None; coords.len()];
    let mut budget_blocks = vec![BTreeMap::new(); coords.len()];

    let out1 = step_portfolio_shadow_tick(
        &mut coords,
        &pass,
        &telemetry,
        &daily_loss,
        caps,
        PortfolioNotionalCapBasis::TwoLegGross,
        &[0, 0],
        &clock,
        &mut fx_none,
        &mut fx_blocks,
        &mut last_fx,
        &mut budget_blocks,
    )
    .await
    .unwrap();
    assert_eq!(out1.iter().map(|(i, _)| *i).collect::<Vec<_>>(), vec![1, 0]);
    assert!(matches!(out1[0].1, PairStepOutcome::ShadowSignal { .. }));
    assert_eq!(
        out1[1].1,
        PairStepOutcome::Hold {
            reason: "portfolio_notional_cap".to_owned()
        }
    );

    // 2. High margin util on Bulk (80% >= 70%) even with ample equity => still blocked.
    telemetry.record_venue_account(VenueKind::Bulk.as_str(), &acct(500.0, 100.0, T0));
    let out2 = step_portfolio_shadow_tick(
        &mut coords,
        &pass,
        &telemetry,
        &daily_loss,
        caps,
        PortfolioNotionalCapBasis::TwoLegGross,
        &[0, 0],
        &clock,
        &mut fx_none,
        &mut fx_blocks,
        &mut last_fx,
        &mut budget_blocks,
    )
    .await
    .unwrap();
    assert_eq!(out2.iter().map(|(i, _)| *i).collect::<Vec<_>>(), vec![1, 0]);
    assert_eq!(
        out2[1].1,
        PairStepOutcome::Hold {
            reason: "portfolio_notional_cap".to_owned()
        }
    );

    // 3. Venue 429 cooldown on Bulk => Slot 0 blocked with venue_cooldown.
    telemetry.record_venue_account(VenueKind::Bulk.as_str(), &acct(500.0, 500.0, T0));
    telemetry.record_venue_error(VenueKind::Bulk.as_str(), true, true, T0);
    let out3 = step_portfolio_shadow_tick(
        &mut coords,
        &pass,
        &telemetry,
        &daily_loss,
        caps,
        PortfolioNotionalCapBasis::TwoLegGross,
        &[0, 0],
        &clock,
        &mut fx_none,
        &mut fx_blocks,
        &mut last_fx,
        &mut budget_blocks,
    )
    .await
    .unwrap();
    assert_eq!(out3.iter().map(|(i, _)| *i).collect::<Vec<_>>(), vec![1, 0]);
    assert_eq!(
        out3[1].1,
        PairStepOutcome::Hold {
            reason: "venue_cooldown".to_owned()
        }
    );
    assert_eq!(budget_blocks[0].get("venue_cooldown"), Some(&1));

    // 4. Slot retry backoff skips Slot 0 entirely (1-to-1 with live pair_basis_portfolio.rs).
    let t_after_cd = T0 + 120_000;
    clock.set_ms(t_after_cd);
    p0.set_book(mk_book(t_after_cd, "99.58", "99.60"));
    h0.set_book(mk_book(t_after_cd, "100.00", "100.02"));
    p1.set_book(mk_book(t_after_cd, "99.78", "99.80"));
    h1.set_book(mk_book(t_after_cd, "100.00", "100.02"));
    let out4 = step_portfolio_shadow_tick(
        &mut coords,
        &pass,
        &telemetry,
        &daily_loss,
        caps,
        PortfolioNotionalCapBasis::TwoLegGross,
        &[t_after_cd + 5_000, 0],
        &clock,
        &mut fx_none,
        &mut fx_blocks,
        &mut last_fx,
        &mut budget_blocks,
    )
    .await
    .unwrap();
    assert_eq!(out4.len(), 1);
    assert_eq!(out4[0].0, 1);
    assert!(matches!(out4[0].1, PairStepOutcome::ShadowSignal { .. }));
}

#[tokio::test]
async fn shadow_tick_enforces_unpriced_reserve_daily_loss_and_incomplete_cash_latch() {
    let today = utc_day_from_ms(T0);
    let clock = VirtualClock::new(T0);
    let (mut c0, p0, h0) = mk_slot(
        "slot_res",
        VenueKind::TradeXyz,
        "xyz:NVDA",
        VenueKind::Entropy,
        "io:NVDA",
        40.0,
        today,
    );
    let (c1, p1, h1) = mk_slot(
        "slot_peer",
        VenueKind::TradeXyz,
        "xyz:AAPL",
        VenueKind::Entropy,
        "io:AAPL",
        40.0,
        today,
    );
    p0.set_book(mk_book(T0, "99.58", "99.60"));
    h0.set_book(mk_book(T0, "100.00", "100.02"));
    p1.set_book(mk_book(T0, "99.78", "99.80"));
    h1.set_book(mk_book(T0, "100.00", "100.02"));

    // Seed $60 unpriced reserve on Slot 0 against $1,000 equity & 5% ($50) daily loss budget.
    c0.seed_unpriced_reserve_for_test(60.0, T0);
    let mut coords = vec![c0, c1];
    let caps = PortfolioRiskCaps {
        portfolio_max_notional_usd: 500.0,
        max_venue_margin_util: 0.70,
        max_venue_leverage: 3.0,
    };
    let mut telemetry = PortfolioTelemetry::new_shadow(&coords, caps, T0);
    telemetry.record_venue_account(VenueKind::TradeXyz.as_str(), &acct(500.0, 500.0, T0));
    telemetry.record_venue_account(VenueKind::Entropy.as_str(), &acct(500.0, 500.0, T0));
    let daily_loss = DailyLossGuard::open(None, 0.05, 1_000.0, today).unwrap();
    let pass = SlotPass::new(coords.len());
    let mut fx_blocks = vec![BTreeMap::new(); coords.len()];
    let mut last_fx = vec![None; coords.len()];
    let mut budget_blocks = vec![BTreeMap::new(); coords.len()];

    let out_breach = step_portfolio_shadow_tick(
        &mut coords,
        &pass,
        &telemetry,
        &daily_loss,
        caps,
        PortfolioNotionalCapBasis::TwoLegGross,
        &[0, 0],
        &clock,
        &mut fx_none,
        &mut fx_blocks,
        &mut last_fx,
        &mut budget_blocks,
    )
    .await
    .unwrap();
    assert_eq!(out_breach.len(), 2);
    for (_, outcome) in &out_breach {
        assert_eq!(
            *outcome,
            PairStepOutcome::Hold {
                reason: "portfolio_daily_loss_halt".to_owned()
            }
        );
    }
    assert_eq!(coords[0].metrics().signals_enter, 0);
    assert_eq!(coords[1].metrics().signals_enter, 0);
    assert_eq!(budget_blocks[0].get("portfolio_daily_loss_halt"), Some(&1));
    assert_eq!(budget_blocks[1].get("portfolio_daily_loss_halt"), Some(&1));

    // Attach persisted incomplete_cash_cycles == 2 (at limit 2) on a fresh Slot 0; Slot 1 must
    // rank FIRST and emit ShadowSignal while Slot 0 holds with incomplete_cash_cycles_limit.
    let dir = std::env::temp_dir().join(format!("pb-shad-m14-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let guard_path = dir.join("slot_res.cash_guard.json");
    std::fs::write(
        &guard_path,
        format!(
            r#"{{"utc_day":{today},"incomplete_cash_cycles":2,"unpriced_loss_reserve_usd":10.0,"intra_window_unpriced_reserve_usd":0.0,"last_unpriced_reserve_ms":{T0}}}"#
        ),
    )
    .unwrap();
    let (mut c0_fresh, p0_f, h0_f) = mk_slot(
        "slot_res",
        VenueKind::TradeXyz,
        "xyz:NVDA",
        VenueKind::Entropy,
        "io:NVDA",
        40.0,
        today,
    );
    p0_f.set_book(mk_book(T0, "99.58", "99.60"));
    h0_f.set_book(mk_book(T0, "100.00", "100.02"));
    c0_fresh.attach_cash_guard_path(guard_path, today).unwrap();
    coords[0] = c0_fresh;
    let out_latch = step_portfolio_shadow_tick(
        &mut coords,
        &pass,
        &telemetry,
        &daily_loss,
        caps,
        PortfolioNotionalCapBasis::TwoLegGross,
        &[0, 0],
        &clock,
        &mut fx_none,
        &mut fx_blocks,
        &mut last_fx,
        &mut budget_blocks,
    )
    .await
    .unwrap();
    assert_eq!(
        out_latch.iter().map(|(i, _)| *i).collect::<Vec<_>>(),
        vec![1, 0]
    );
    assert!(matches!(
        out_latch[0].1,
        PairStepOutcome::ShadowSignal { .. }
    ));
    assert_eq!(
        out_latch[1].1,
        PairStepOutcome::Hold {
            reason: "incomplete_cash_cycles_limit".to_owned()
        }
    );
    assert_eq!(
        budget_blocks[0].get("incomplete_cash_cycles_limit"),
        Some(&1)
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn shadow_tick_respects_open_headroom_confirmed_residual_priority_and_report_rollup() {
    let today = utc_day_from_ms(T0);
    let clock = VirtualClock::new(T0);
    let (c0, p0, h0) = mk_slot_with_min(
        "flat_big",
        VenueKind::TradeXyz,
        "xyz:NVDA",
        VenueKind::Entropy,
        "io:NVDA",
        30.0,
        25.0,
        today,
    );
    let (c1, p1, h1) = mk_slot(
        "flat_small",
        VenueKind::TradeXyz,
        "xyz:AAPL",
        VenueKind::Entropy,
        "io:AAPL",
        15.0,
        today,
    );
    let (mut c2, p2, h2) = mk_slot(
        "open_slot",
        VenueKind::TradeXyz,
        "xyz:MSFT",
        VenueKind::Entropy,
        "io:MSFT",
        40.0,
        today,
    );
    // Pre-seed balanced $40 open position on Slot 2 (0.40 @ 100.00).
    p2.set_position(dec("0.40"));
    h2.set_position(dec("-0.40"));
    p2.set_book(mk_book(T0, "99.99", "100.01"));
    h2.set_book(mk_book(T0, "99.99", "100.01"));
    c2.reconcile_from_venues(T0).await.unwrap();
    // Refresh Slot 2's valuation window via one dry-run hold tick.
    let _ = c2.step_live(&clock, fx_none, |_| None).await.unwrap();

    p0.set_book(mk_book(T0, "99.58", "99.60"));
    h0.set_book(mk_book(T0, "100.00", "100.02"));
    p1.set_book(mk_book(T0, "99.78", "99.80"));
    h1.set_book(mk_book(T0, "100.00", "100.02"));

    let mut coords = vec![c0, c1, c2];
    // portfolio_max_notional_usd = $120 TwoLegGross => $60 one-side max => $20 remaining after Slot 2's $40.
    let caps = PortfolioRiskCaps {
        portfolio_max_notional_usd: 120.0,
        max_venue_margin_util: 0.70,
        max_venue_leverage: 3.0,
    };
    let telemetry = PortfolioTelemetry::new_shadow(&coords, caps, T0);
    let daily_loss = DailyLossGuard::open(None, 0.05, telemetry.total_equity_usd(), today).unwrap();
    let pass = SlotPass::new(coords.len());
    let mut fx_blocks = vec![BTreeMap::new(); coords.len()];
    let mut last_fx = vec![None; coords.len()];
    let mut budget_blocks = vec![BTreeMap::new(); coords.len()];

    let out_open = step_portfolio_shadow_tick(
        &mut coords,
        &pass,
        &telemetry,
        &daily_loss,
        caps,
        PortfolioNotionalCapBasis::TwoLegGross,
        &[0, 0, 0],
        &clock,
        &mut fx_none,
        &mut fx_blocks,
        &mut last_fx,
        &mut budget_blocks,
    )
    .await
    .unwrap();
    assert_eq!(
        out_open.iter().map(|(i, _)| *i).collect::<Vec<_>>(),
        vec![2, 1, 0],
        "open slot runs first, then fitting flat_small, then over-cap flat_big"
    );
    assert!(matches!(
        out_open[1].1,
        PairStepOutcome::ShadowSignal { .. }
    ));
    assert_eq!(
        out_open[2].1,
        PairStepOutcome::Hold {
            reason: "portfolio_notional_cap".to_owned()
        }
    );

    // Confirmed unplanned residual on Slot 2 breaks before any non-residual flat slot runs.
    p2.set_position(dec("0.40"));
    h2.set_position(Decimal::ZERO);
    coords[2].reconcile_from_venues(T0 + 10).await.unwrap();
    clock.set_ms(T0 + 20);
    for (p, h) in [(&p0, &h0), (&p1, &h1), (&p2, &h2)] {
        p.set_book(mk_book(T0 + 20, "99.58", "99.60"));
        h.set_book(mk_book(T0 + 20, "100.00", "100.02"));
    }
    let out_res = step_portfolio_shadow_tick(
        &mut coords,
        &pass,
        &telemetry,
        &daily_loss,
        caps,
        PortfolioNotionalCapBasis::TwoLegGross,
        &[0, 0, 0],
        &clock,
        &mut fx_none,
        &mut fx_blocks,
        &mut last_fx,
        &mut budget_blocks,
    )
    .await
    .unwrap();
    assert_eq!(out_res.len(), 1);
    assert_eq!(out_res[0].0, 2);

    // Verify PortfolioShadowReport aggregates budget_block_reasons across slots cleanly.
    let rep = build_portfolio_shadow_report(
        "m14_rollup",
        5,
        "not_required",
        false,
        vec![
            PortfolioShadowSlotReport {
                pair_id: "s0".into(),
                primary: "tradexyz:xyz:NVDA".into(),
                hedge: "entropy:io:NVDA".into(),
                rt_taker_fee_bps: 2.0,
                best_edge_bp: 10.0,
                fx_block_reasons: BTreeMap::new(),
                last_fx_block_reason: None,
                budget_block_reasons: BTreeMap::from([("portfolio_notional_cap".into(), 2)]),
                metrics: PairBasisMetrics {
                    valid_observations: 1,
                    ..Default::default()
                },
                primary_shm_hits: 0,
                primary_rest_fallbacks: 0,
                hedge_shm_hits: 0,
                hedge_rest_fallbacks: 0,
            },
            PortfolioShadowSlotReport {
                pair_id: "s1".into(),
                primary: "tradexyz:xyz:AAPL".into(),
                hedge: "entropy:io:AAPL".into(),
                rt_taker_fee_bps: 2.0,
                best_edge_bp: 12.0,
                fx_block_reasons: BTreeMap::new(),
                last_fx_block_reason: None,
                budget_block_reasons: BTreeMap::from([
                    ("portfolio_notional_cap".into(), 1),
                    ("venue_cooldown".into(), 3),
                ]),
                metrics: PairBasisMetrics {
                    valid_observations: 1,
                    ..Default::default()
                },
                primary_shm_hits: 0,
                primary_rest_fallbacks: 0,
                hedge_shm_hits: 0,
                hedge_rest_fallbacks: 0,
            },
        ],
    );
    assert_eq!(rep.total_budget_blocks, 6);
    assert_eq!(
        rep.budget_block_reasons.get("portfolio_notional_cap"),
        Some(&3)
    );
    assert_eq!(rep.budget_block_reasons.get("venue_cooldown"), Some(&3));
}

#[tokio::test]
async fn shadow_tick_does_not_pass_n_venue_daily_loss_into_non_portfolio_slot() {
    // [P2-2]: Even if a non-portfolio-managed coordinator (small 2-venue $200 equity + tiny $1
    // reserve < 5% $10 budget) is passed into step_portfolio_shadow_tick alongside a large $10,000
    // N-venue DailyLossGuard, it must NOT falsely trip daily_loss_unpriced_reserve_breach.
    let today = utc_day_from_ms(T0);
    let clock = VirtualClock::new(T0);
    let mut primary = test_spec(VenueKind::TradeXyz, "xyz:NVDA");
    primary.step_size = dec("0.01");
    primary.min_order_size = dec("0.01");
    primary.min_order_notional_usd = 5.0;
    primary.settlement_currency = Some("USDC".to_owned());
    primary.taker_fee_bps = 1.0;
    let mut hedge = test_spec(VenueKind::Entropy, "io:NVDA");
    hedge.step_size = dec("0.01");
    hedge.min_order_size = dec("0.01");
    hedge.min_order_notional_usd = 5.0;
    hedge.settlement_currency = Some("USDC".to_owned());
    hedge.taker_fee_bps = 1.0;
    let mut cfg = test_cfg("non_port_slot", primary.clone(), hedge.clone());
    cfg.dry_run = true;
    cfg.entry_bp = 5.0;
    cfg.clip_usd = 40.0;
    cfg.max_order_usd = 40.0;
    cfg.max_notional_usd = 80.0;
    cfg.max_total_notional_usd = 160.0;
    cfg.slippage_bps = 15.0;
    cfg.daily_loss_limit_pct = 0.05;
    cfg.toxicity_guard.enabled = false;
    cfg.leg2_liquidity_guard.enabled = false;
    let p = SimVenuePort::new(primary, 100.0).unwrap();
    let h = SimVenuePort::new(hedge, 100.0).unwrap();
    p.set_fast_book_max_age_ms(Some(5_000));
    h.set_fast_book_max_age_ms(Some(5_000));
    p.set_book(mk_book(T0, "99.58", "99.60"));
    h.set_book(mk_book(T0, "100.00", "100.02"));
    let mut coord = PairBasisCoordinator::new(cfg, p, h, 200.0, today, None).unwrap();
    coord.seed_unpriced_reserve_for_test(1.0, T0);

    let mut coords = vec![coord];
    let caps = PortfolioRiskCaps {
        portfolio_max_notional_usd: 500.0,
        max_venue_margin_util: 0.70,
        max_venue_leverage: 3.0,
    };
    let mut telemetry = PortfolioTelemetry::new_shadow(&coords, caps, T0);
    telemetry.record_venue_account(VenueKind::TradeXyz.as_str(), &acct(5_000.0, 5_000.0, T0));
    telemetry.record_venue_account(VenueKind::Entropy.as_str(), &acct(5_000.0, 5_000.0, T0));
    let daily_loss = DailyLossGuard::open(None, 0.05, 10_000.0, today).unwrap();
    let pass = SlotPass::new(1);
    let mut fx_blocks = vec![BTreeMap::new()];
    let mut last_fx = vec![None];
    let mut budget_blocks = vec![BTreeMap::new()];

    let outcomes = step_portfolio_shadow_tick(
        &mut coords,
        &pass,
        &telemetry,
        &daily_loss,
        caps,
        PortfolioNotionalCapBasis::TwoLegGross,
        &[0],
        &clock,
        &mut fx_none,
        &mut fx_blocks,
        &mut last_fx,
        &mut budget_blocks,
    )
    .await
    .unwrap();
    assert!(
        matches!(
            &outcomes[0].1,
            PairStepOutcome::ShadowSignal {
                action_kind: "enter_pair_ioc",
                ..
            }
        ),
        "non-portfolio slot with healthy 2-venue equity must not false-trip against N-venue daily_loss: {:?}",
        outcomes[0].1
    );
    assert!(budget_blocks[0].is_empty());
}
