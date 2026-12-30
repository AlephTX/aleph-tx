//! Milestone 16 (Pillar 16B) tests: live & shadow mid-sweep remaining-headroom clip downsizing
//! parity across `SlotPass::order_with_budget`, `step_portfolio_shadow_tick`, and live
//! `PairBasisCoordinator::step_live_with_entry_gate` (including pre-dispatch `Guard::check`).

use super::*;
use crate::runtime::venue_port::adapters::SimVenuePort;
use crate::runtime::venue_port::{VenueAccountState, VenueKind};
use crate::strategy::basis_core::NormalizedLegBook;
use crate::strategy::pair_basis::EntryGateDecision;
use crate::strategy::pair_basis::test_support::{test_cfg, test_spec};
use aleph_domain::VirtualClock;
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;
use std::str::FromStr;

const T0: u64 = 1_750_200_000_000;

fn dec(s: &str) -> Decimal {
    Decimal::from_str(s).unwrap()
}

fn mk_book(ts: u64, bid: &str, ask: &str, sz: &str) -> NormalizedLegBook {
    let b = dec(bid);
    let a = dec(ask);
    let q = dec(sz);
    NormalizedLegBook {
        bid_px: b,
        bid_sz: q,
        ask_px: a,
        ask_sz: q,
        bids: vec![(b, q)],
        asks: vec![(a, q)],
        source_ms: ts,
        receipt_ms: ts,
    }
}

#[allow(clippy::too_many_arguments)]
fn mk_slot(
    pair_id: &str,
    p_venue: VenueKind,
    p_mkt: &str,
    h_venue: VenueKind,
    h_mkt: &str,
    clip_usd: f64,
    min_notional: f64,
    dry_run: bool,
    today: i32,
) -> (
    PairBasisCoordinator<SimVenuePort, SimVenuePort>,
    SimVenuePort,
    SimVenuePort,
) {
    let mut primary = test_spec(p_venue, p_mkt);
    primary.step_size = dec("0.01");
    primary.min_order_size = dec("0.01");
    primary.min_order_notional_usd = min_notional;
    primary.settlement_currency = Some("USDC".to_owned());
    primary.taker_fee_bps = 1.0;
    let mut hedge = test_spec(h_venue, h_mkt);
    hedge.step_size = dec("0.01");
    hedge.min_order_size = dec("0.01");
    hedge.min_order_notional_usd = min_notional;
    hedge.settlement_currency = Some("USDC".to_owned());
    hedge.taker_fee_bps = 1.0;
    let mut cfg = test_cfg(pair_id, primary.clone(), hedge.clone());
    cfg.dry_run = dry_run;
    cfg.entry_bp = 5.0;
    cfg.exit_bp = 0.0;
    cfg.clip_usd = clip_usd;
    cfg.max_order_usd = clip_usd;
    cfg.max_notional_usd = clip_usd * 2.0;
    cfg.max_total_notional_usd = clip_usd * 4.0;
    cfg.slippage_bps = 15.0;
    cfg.daily_loss_limit_pct = 0.05;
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
        OrderIdentityScope::portfolio("m16b"),
    )
    .unwrap();
    (coord, p, h)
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
async fn m16b_shadow_sweep_downsizes_mid_sweep_clip_to_remaining_portfolio_headroom() {
    let today = utc_day_from_ms(T0);
    let clock = VirtualClock::new(T0);
    // Portfolio cap = $130 TwoLegGross => $65 one-side headroom.
    // Slot 0 ($40 clip, +30bp) fires full ~$39-$40, leaving ~$25 one-side headroom.
    // Slot 1 ($40 clip, min=$10, +25bp) MUST downsize into the ~$25 remaining headroom instead
    // of being blocked, leaving ~$0-$1 (< $5 min) so inferior Slot 2 ($10 clip, +15bp) is blocked!
    let (c0, p0, h0) = mk_slot(
        "s0_full",
        VenueKind::TradeXyz,
        "xyz:NVDA",
        VenueKind::Entropy,
        "io:NVDA",
        40.0,
        10.0,
        true,
        today,
    );
    let (c1, p1, h1) = mk_slot(
        "s1_downsize",
        VenueKind::TradeXyz,
        "xyz:AAPL",
        VenueKind::Entropy,
        "io:AAPL",
        40.0,
        10.0,
        true,
        today,
    );
    let (c2, p2, h2) = mk_slot(
        "s2_starved",
        VenueKind::TradeXyz,
        "xyz:MSFT",
        VenueKind::Entropy,
        "io:MSFT",
        10.0,
        5.0,
        true,
        today,
    );
    p0.set_book(mk_book(T0, "99.68", "99.70", "100"));
    h0.set_book(mk_book(T0, "100.00", "100.02", "100"));
    p1.set_book(mk_book(T0, "99.73", "99.75", "100"));
    h1.set_book(mk_book(T0, "100.00", "100.02", "100"));
    p2.set_book(mk_book(T0, "99.83", "99.85", "100"));
    h2.set_book(mk_book(T0, "100.00", "100.02", "100"));

    let mut coords = vec![c0, c1, c2];
    let caps = PortfolioRiskCaps {
        portfolio_max_notional_usd: 130.0,
        max_venue_margin_util: 0.70,
        max_venue_leverage: 3.0,
    };
    let telemetry = PortfolioTelemetry::new_shadow(&coords, caps, T0);
    let daily_loss = DailyLossGuard::open(None, 0.05, telemetry.total_equity_usd(), today).unwrap();
    let pass = SlotPass::new(coords.len());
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
        outcomes.iter().map(|(i, _)| *i).collect::<Vec<_>>(),
        vec![0, 1, 2]
    );
    let q0 = match outcomes[0].1 {
        PairStepOutcome::ShadowSignal {
            action_kind: "enter_pair_ioc",
            qty: Some(qty),
            ..
        } => qty,
        ref other => panic!("expected full enter signal on slot 0, got {other:?}"),
    };
    let q1 = match outcomes[1].1 {
        PairStepOutcome::ShadowSignal {
            action_kind: "enter_pair_ioc",
            qty: Some(qty),
            ..
        } => qty,
        ref other => panic!("expected downsized enter signal on slot 1, got {other:?}"),
    };
    assert!(q0 >= dec("0.39") && q0 <= dec("0.40"));
    assert!(
        q1 >= dec("0.20") && q1 < q0,
        "slot 1 must downsize strictly below full clip: q1={q1}, q0={q0}"
    );
    let total_one_side_usd = (q0 + q1).to_f64().unwrap() * 100.01;
    assert!(
        2.0 * total_one_side_usd <= 130.0 + 1e-6,
        "combined TwoLegGross notional must never exceed cap: {total_one_side_usd}"
    );
    assert_eq!(
        outcomes[2].1,
        PairStepOutcome::Hold {
            reason: "portfolio_notional_cap".to_owned()
        }
    );
    assert_eq!(budget_blocks[2].get("portfolio_notional_cap"), Some(&1));
}

#[tokio::test]
async fn m16b_live_execution_and_ranking_downsize_for_portfolio_and_venue_leverage_headroom() {
    let today = utc_day_from_ms(T0);
    let clock = VirtualClock::new(T0);
    // Live mode (dry_run = false): Slot 0 holds $30 open; portfolio cap = $110 TwoLegGross ($55 one-side => $25 rem).
    // Slot 1 has clip=$40, min=$10, +25bp; Slot 2 has clip=$20, min=$10, +12bp.
    let (mut s0, p0, h0) = mk_slot(
        "live_open",
        VenueKind::TradeXyz,
        "xyz:NVDA",
        VenueKind::Entropy,
        "io:NVDA",
        30.0,
        10.0,
        false,
        today,
    );
    p0.set_position(dec("0.30"));
    h0.set_position(dec("-0.30"));
    p0.set_book(mk_book(T0, "99.99", "100.01", "100"));
    h0.set_book(mk_book(T0, "99.99", "100.01", "100"));
    s0.reconcile_from_venues(T0).await.unwrap();
    let _ = s0
        .step_live(&clock, fx_none, |_| Some("block"))
        .await
        .unwrap();

    let (s1, p1, h1) = mk_slot(
        "live_high_edge",
        VenueKind::TradeXyz,
        "xyz:AAPL",
        VenueKind::Entropy,
        "io:AAPL",
        40.0,
        10.0,
        false,
        today,
    );
    let (s2, p2, h2) = mk_slot(
        "live_low_edge",
        VenueKind::TradeXyz,
        "xyz:MSFT",
        VenueKind::Entropy,
        "io:MSFT",
        20.0,
        10.0,
        false,
        today,
    );
    p1.set_book(mk_book(T0, "99.73", "99.75", "100"));
    h1.set_book(mk_book(T0, "100.00", "100.02", "100"));
    p2.set_book(mk_book(T0, "99.86", "99.88", "100"));
    h2.set_book(mk_book(T0, "100.00", "100.02", "100"));

    let mut coords = vec![s0, s1, s2];
    let caps = PortfolioRiskCaps {
        portfolio_max_notional_usd: 110.0,
        max_venue_margin_util: 0.70,
        max_venue_leverage: 2.0,
    };
    let mut telemetry = PortfolioTelemetry::from_env("m16b-live", T0);
    // TradeXyz equity=$25 * 2x = $50 max leverage; $30 open => $20 venue leverage headroom (< $25 port rem)!
    telemetry.record_venue_account(VenueKind::TradeXyz.as_str(), &acct(25.0, 20.0, T0));
    telemetry.record_venue_account(VenueKind::Entropy.as_str(), &acct(500.0, 500.0, T0));
    let daily_loss = DailyLossGuard::open(None, 0.05, telemetry.total_equity_usd(), today).unwrap();
    let pass = SlotPass::new(coords.len());
    let retry = [0_u64; 3];

    // 1. Ranking MUST put downsize-eligible +25bp Slot 1 ahead of lower-edge +12bp Slot 2!
    let budget = telemetry.ranking_budget(
        &coords,
        &daily_loss,
        caps,
        PortfolioNotionalCapBasis::TwoLegGross,
        &retry,
    );
    let order = pass.order_with_budget(&coords, T0, &mut fx_none, Some(budget));
    assert_eq!(order, vec![0, 1, 2]);

    // 2. Live step_live_with_entry_gate on Slot 1 MUST downsize to the tighter $20 TradeXyz leverage
    //    headroom (0.19 units = ~$19 <= $20) and execute a real live paired fill!
    let siblings = SiblingBudgetSnapshot::capture(
        &coords,
        1,
        VenueKind::TradeXyz.as_str(),
        VenueKind::Entropy.as_str(),
    );
    let out = coords[1]
        .step_live_with_entry_gate(&clock, fx_none, Some(&daily_loss), |ts, slot_val| {
            telemetry.resolve_entry_budget_with_extra_margin(
                siblings,
                slot_val,
                ts,
                40.0,
                10.0,
                (VenueKind::TradeXyz.as_str(), VenueKind::Entropy.as_str()),
                (0.0, 0.0),
                caps,
                PortfolioNotionalCapBasis::TwoLegGross,
            )
        })
        .await
        .unwrap();
    match out {
        PairStepOutcome::PairedExecuted {
            kind: "enter",
            first_filled,
            second_filled,
            ..
        } => {
            assert_eq!(first_filled, second_filled);
            assert!(
                first_filled >= dec("0.18") && first_filled <= dec("0.20"),
                "live fill must downsize to $20 venue leverage headroom, got {first_filled}"
            );
            let filled_usd = first_filled.to_f64().unwrap() * 100.01;
            assert!(filled_usd <= 20.0 + 1e-6);
            assert!(2.0 * (30.0 + filled_usd) <= 110.0 + 1e-6);
        }
        other => panic!("expected downsized live PairedExecuted enter, got {other:?}"),
    }

    // 3. Margin utilization hard cap STILL blocks even when leverage headroom exists.
    telemetry.record_venue_account(VenueKind::TradeXyz.as_str(), &acct(500.0, 100.0, T0));
    let dec_margin = telemetry.resolve_entry_budget_with_extra_margin(
        siblings,
        coords[2].slot_valuation(),
        T0,
        20.0,
        10.0,
        (VenueKind::TradeXyz.as_str(), VenueKind::Entropy.as_str()),
        (0.0, 0.0),
        caps,
        PortfolioNotionalCapBasis::TwoLegGross,
    );
    assert_eq!(
        dec_margin,
        EntryGateDecision::Block("portfolio_notional_cap")
    );

    // 4. Pre-dispatch Guard::check rejects fail-closed if AllowCapped shrinks below planned notional.
    let (mut s_guard, pg, hg) = mk_slot(
        "live_guard_shrink",
        VenueKind::TradeXyz,
        "xyz:META",
        VenueKind::Entropy,
        "io:META",
        40.0,
        10.0,
        false,
        today,
    );
    pg.set_book(mk_book(T0, "99.73", "99.75", "100"));
    hg.set_book(mk_book(T0, "100.00", "100.02", "100"));
    let calls = std::sync::atomic::AtomicU32::new(0);
    let out_guard = s_guard
        .step_live_with_entry_gate(&clock, fx_none, None, |_, _| {
            let n = calls.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            if n == 0 {
                EntryGateDecision::AllowCapped(25.0)
            } else {
                EntryGateDecision::AllowCapped(10.0)
            }
        })
        .await
        .unwrap();
    assert_eq!(
        out_guard,
        PairStepOutcome::Hold {
            reason: "portfolio_notional_cap".to_owned()
        }
    );
    assert_eq!(s_guard.metrics().executed_entries, 0);
}

#[tokio::test]
async fn m16b_p1_3_guard_enforces_allow_capped_on_fresh_fast_book_and_higher_primary_leg() {
    let today = utc_day_from_ms(T0);
    // (a) Pre-dispatch SHM fast-book rally bypass: decision at 99.70/99.75 vs 100.00/100.02
    // with slippage=100bps and AllowCapped(24.20) sizes qty=0.24 (0.24 * 100.7475 = 24.1794 <= 24.20).
    // Before wire send, fast books rally +92bp to 100.60/100.65 vs 100.92/100.94 (0.24 * 100.93 = 24.2232 > 24.20).
    // Guard::check MUST reject with portfolio_notional_cap instead of checking stale 100.01 hedge mid!
    let (s_rally_base, _, _) = mk_slot(
        "guard_rally",
        VenueKind::TradeXyz,
        "xyz:NVDA",
        VenueKind::Entropy,
        "io:NVDA",
        40.0,
        10.0,
        false,
        today,
    );
    let mut cfg_r = s_rally_base.config().clone();
    cfg_r.slippage_bps = 100.0;
    cfg_r.orphan_unwind_slippage_bps = 120.0;
    cfg_r.max_entry_bp = 200.0;
    let pr = SimVenuePort::new(cfg_r.primary.clone(), 500.0).unwrap();
    let hr = SimVenuePort::new(cfg_r.hedge.clone(), 500.0).unwrap();
    pr.set_fast_book_max_age_ms(Some(5_000));
    hr.set_fast_book_max_age_ms(Some(5_000));
    let mut s_rally =
        PairBasisCoordinator::new(cfg_r, pr.clone(), hr.clone(), 500.0, today, None).unwrap();
    pr.set_book(mk_book(T0, "99.70", "99.75", "100"));
    hr.set_book(mk_book(T0, "100.00", "100.02", "100"));
    let clock_r = VirtualClock::new(T0);
    let pr_c = pr.clone();
    let hr_c = hr.clone();
    let clock_rc = clock_r.clone();
    let calls_r = std::sync::atomic::AtomicU32::new(0);
    let out_rally = s_rally
        .step_live_with_entry_gate(&clock_r, fx_none, None, move |_, _| {
            let n = calls_r.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            if n == 0 {
                clock_rc.set_ms(T0 + 10);
                pr_c.set_book(mk_book(T0 + 10, "100.60", "100.65", "100"));
                hr_c.set_book(mk_book(T0 + 10, "100.92", "100.94", "100"));
            }
            EntryGateDecision::AllowCapped(24.20)
        })
        .await
        .unwrap();
    assert_eq!(
        out_rally,
        PairStepOutcome::Hold {
            reason: "portfolio_notional_cap".to_owned()
        }
    );
    assert!(pr.submitted_orders().is_empty());

    // (b) Higher-priced primary leg (`direction_primary_buy == false`): short primary at 102.00 /
    // buy hedge at 100.01 (hedge mid 100.00). Decision AllowCapped(25.00) sizes qty=0.24
    // (0.24 * 102.00 = 24.48 <= 25.00). Pre-dispatch cap tightens to AllowCapped(24.10):
    // 0.24 * 100.00 = 24.00 <= 24.10, BUT 0.24 * 102.00 = 24.48 > 24.10 -> MUST block!
    let (s_short_base, _, _) = mk_slot(
        "guard_short_p",
        VenueKind::TradeXyz,
        "xyz:AAPL",
        VenueKind::Entropy,
        "io:AAPL",
        40.0,
        10.0,
        false,
        today,
    );
    let mut cfg_s = s_short_base.config().clone();
    cfg_s.max_entry_bp = 250.0;
    let ps = SimVenuePort::new(cfg_s.primary.clone(), 500.0).unwrap();
    let hs = SimVenuePort::new(cfg_s.hedge.clone(), 500.0).unwrap();
    let mut s_short =
        PairBasisCoordinator::new(cfg_s, ps.clone(), hs.clone(), 500.0, today, None).unwrap();
    ps.set_book(mk_book(T0, "102.00", "102.02", "100"));
    hs.set_book(mk_book(T0, "99.99", "100.01", "100"));
    let clock_s = VirtualClock::new(T0);
    let calls_s = std::sync::atomic::AtomicU32::new(0);
    let out_short = s_short
        .step_live_with_entry_gate(&clock_s, fx_none, None, move |_, _| {
            let n = calls_s.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            if n == 0 {
                EntryGateDecision::AllowCapped(25.00)
            } else {
                EntryGateDecision::AllowCapped(24.10)
            }
        })
        .await
        .unwrap();
    assert_eq!(
        out_short,
        PairStepOutcome::Hold {
            reason: "portfolio_notional_cap".to_owned()
        }
    );
    assert!(ps.submitted_orders().is_empty());
}

#[tokio::test]
async fn m16b_p2_1_ieee754_one_microdollar_slack_on_min_entry_and_capped_sizing() {
    let today = utc_day_from_ms(T0);
    let mut tel = PortfolioTelemetry::from_env("m16b_p2_1", T0);
    let acct = VenueAccountState {
        equity_usd: 500.0,
        available_margin_usd: 500.0,
        position_qty: Decimal::ZERO,
        open_orders_count: 0,
        observed_at_ms: T0,
        is_authoritative: true,
    };
    tel.record_venue_account(VenueKind::TradeXyz.as_str(), &acct);
    tel.record_venue_account(VenueKind::Entropy.as_str(), &acct);
    let caps = PortfolioRiskCaps {
        portfolio_max_notional_usd: 60.0, // TwoLegGross => 30.0 one-side
        max_venue_margin_util: 0.90,
        max_venue_leverage: 10.0,
    };
    let siblings = SiblingBudgetSnapshot {
        agg_notional: 20.000_000_05, // port_rem = 9.99999995, within 1e-6 of min_entry_usd=10.0
        primary_venue_open: 0.0,
        hedge_venue_open: 0.0,
        valuation_window: Some((T0, T0 + 1_000)),
        pending_position_confirmation: false,
        confirmed_unplanned_residual: false,
    };
    let slot_val = crate::strategy::pair_basis::SlotValuation {
        open_notional_usd: 0.0,
        valid_window: Some((T0, T0 + 1_000)),
    };
    let dec_slack = tel.resolve_entry_budget_with_extra_margin(
        siblings,
        slot_val,
        T0,
        10.0,
        10.0,
        (VenueKind::TradeXyz.as_str(), VenueKind::Entropy.as_str()),
        (0.0, 0.0),
        caps,
        PortfolioNotionalCapBasis::TwoLegGross,
    );
    assert_eq!(
        dec_slack,
        EntryGateDecision::Allow,
        "port_rem=9.99999995 must stay within 1e-6 slack for clip==min==10.0"
    );

    // AllowCapped(19.999999999999996) at 100.00 with step 0.10 must preserve 0.20 (not truncate to 0.10).
    let (s_step_base, _, _) = mk_slot(
        "p2_1_step",
        VenueKind::TradeXyz,
        "xyz:MSFT",
        VenueKind::Entropy,
        "io:MSFT",
        40.0,
        10.0,
        false,
        today,
    );
    let mut cfg = s_step_base.config().clone();
    cfg.primary.step_size = dec("0.10");
    cfg.primary.min_order_size = dec("0.10");
    cfg.hedge.step_size = dec("0.10");
    cfg.hedge.min_order_size = dec("0.10");
    cfg.slippage_bps = 0.01;
    let p = SimVenuePort::new(cfg.primary.clone(), 500.0).unwrap();
    let h = SimVenuePort::new(cfg.hedge.clone(), 500.0).unwrap();
    let mut s_step =
        PairBasisCoordinator::new(cfg, p.clone(), h.clone(), 500.0, today, None).unwrap();
    p.set_book(mk_book(T0, "99.70", "99.72", "100"));
    h.set_book(mk_book(T0, "99.99", "100.00", "100"));
    let clock = VirtualClock::new(T0);
    let out = s_step
        .step_live_with_entry_gate(&clock, fx_none, None, |_, _| {
            EntryGateDecision::AllowCapped(19.999_999_999_999_996)
        })
        .await
        .unwrap();
    assert!(matches!(
        out,
        PairStepOutcome::PairedExecuted { kind: "enter", .. }
    ));
    assert_eq!(p.position(), dec("0.20"));
}
