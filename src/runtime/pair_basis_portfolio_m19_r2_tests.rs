//! Milestone 19 R2 regression tests closing all 4 Carbon High Round 9 findings:
//! - `[P1-1]` Portfolio-wide `effective_equity_usd` uses signed hedged net-cash so profitable
//!   hedged exits never false-trip `portfolio_daily_loss_halt` across all venues while isolated
//!   venue caps remain strictly loss-only and asymmetric venue polling prevents gain inflation.
//! - `[P1-2]` `min_carry_adjusted_edge_bps` hard-blocks entries in live & shadow `entry_gate`
//!   (and pre-dispatch `Guard::check`) even with ample headroom, matching `research-replay`.
//! - `[P1-3]` Independent per-leg decomposition in `funding_carry_adjustment_bps` preserves
//!   counter-leg carry on staggered settlements and matches live vs replay on `8h vs 1h` schedules.
//! - `[P2-1]` Monotonic authoritative watermark fence in `record_venue_account` prevents stale
//!   or non-authoritative equity regression; timestamped per-leg event lists prevent interleaved
//!   fills from double-deducting against async REST account snapshots.

use super::*;
use crate::daily_loss::{DailyLossGuard, utc_day_from_ms};
use crate::runtime::pair_basis_portfolio::{PortfolioLoopPolicy, PortfolioRiskCaps};
use crate::runtime::venue_port::{
    VenueAccountState, VenueKind, VenueLegFundingSample, VenueMarketSpec,
    adapters::{SimOrderOutcome, SimVenuePort},
};
use crate::strategy::basis_core::{FundingClockSample, NormalizedLegBook};
use crate::strategy::basis_funding_ranking::{
    FundingCarryRankingConfig, funding_carry_adjustment_bps,
};
use crate::strategy::pair_basis::{
    EntryGateDecision, PairBasisConfig, PairBasisCoordinator, PairStepOutcome,
    test_support::{test_cfg, test_spec},
};
use aleph_domain::Clock;
use rust_decimal::Decimal;
use std::collections::BTreeMap;
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};

#[derive(Clone)]
struct StepClock(Arc<AtomicU64>);
impl StepClock {
    fn new(ms: u64) -> Self {
        Self(Arc::new(AtomicU64::new(ms)))
    }
    fn set(&self, ms: u64) {
        self.0.store(ms, Ordering::SeqCst);
    }
}
impl Clock for StepClock {
    fn now_unix_ms(&self) -> u64 {
        self.0.load(Ordering::SeqCst)
    }
    fn now_unix_ns(&self) -> u64 {
        self.now_unix_ms().saturating_mul(1_000_000)
    }
    fn now_monotonic_ns(&self) -> aleph_domain::MonotonicNs {
        aleph_domain::MonotonicNs(self.now_unix_ns())
    }
}

fn dec(s: &str) -> Decimal {
    s.parse().expect("valid decimal")
}

fn spec(venue: VenueKind, market: &str) -> VenueMarketSpec {
    let mut s = test_spec(venue, market);
    s.settlement_currency = Some("USDC".to_owned());
    s.taker_fee_bps = 1.0;
    s.maker_fee_bps = 0.0;
    s.step_size = dec("0.01");
    s.min_order_size = dec("0.01");
    s.min_order_notional_usd = 10.0;
    s
}

fn flat_book(now_ms: u64, bid: &str, ask: &str, sz: &str) -> NormalizedLegBook {
    let (b, a, s) = (dec(bid), dec(ask), dec(sz));
    NormalizedLegBook {
        source_ms: now_ms,
        receipt_ms: now_ms,
        bid_px: b,
        bid_sz: s,
        ask_px: a,
        ask_sz: s,
        bids: vec![(b, s)],
        asks: vec![(a, s)],
    }
}

fn mk_cfg(
    pair_id: &str,
    p: (VenueKind, &str),
    h: (VenueKind, &str),
    clip_usd: f64,
    dry_run: bool,
) -> PairBasisConfig {
    let mut cfg = test_cfg(pair_id, spec(p.0, p.1), spec(h.0, h.1));
    cfg.entry_bp = 2.0;
    cfg.exit_bp = 2.0;
    cfg.max_entry_bp = 500.0;
    cfg.clip_usd = clip_usd;
    cfg.max_order_usd = clip_usd;
    cfg.max_notional_usd = clip_usd * 2.0;
    cfg.max_total_notional_usd = clip_usd * 2.0;
    cfg.slippage_bps = 15.0;
    cfg.dry_run = dry_run;
    cfg
}

fn mk_sim(s: VenueMarketSpec, eq: f64, book: NormalizedLegBook, fills: usize) -> SimVenuePort {
    let p = SimVenuePort::new(s, eq).expect("sim port");
    p.set_fast_book_max_age_ms(Some(5_000));
    p.set_book(book);
    for _ in 0..fills {
        p.push_outcome(SimOrderOutcome::FillRatio(Decimal::ONE));
    }
    p
}

fn set_acct(
    tele: &mut PortfolioTelemetry,
    venue: &'static str,
    eq: f64,
    avail: f64,
    obs_ms: u64,
    auth: bool,
) {
    tele.record_venue_account(
        venue,
        &VenueAccountState {
            equity_usd: eq,
            available_margin_usd: avail,
            position_qty: Decimal::ZERO,
            open_orders_count: 0,
            is_authoritative: auth,
            observed_at_ms: obs_ms,
        },
    );
}

#[tokio::test]
async fn m19_r2_p1_1_hedged_profitable_exit_never_false_trips_portfolio_daily_loss_and_handles_asymmetric_reconcile()
 {
    // Exact Carbon R9 [P1-1] Counterexample:
    // 4 venues @ $100 = $400 total (5% daily-loss limit => $380 breach floor), reconciled at t0.
    // Slot 0 (trade_xyz <-> entropy) opens Long 2.0 @ $100.00 / Short 2.0 @ $100.30 ($200 clip, 1bp fee=$0.02/leg),
    // then ETH drops 11% and Slot 0 profitably exits @ $89.00 Primary (-$22.04) / $88.90 Hedge (+$22.76 net).
    // True paired profit = +$0.72, true portfolio equity = $400.72.
    let t0 = 1_798_470_000_000_u64;
    let t1 = t0 + 1_000;
    let t2 = t0 + 2_000;
    let clock = StepClock::new(t1);
    let today = utc_day_from_ms(t1);

    let cfg0 = mk_cfg(
        "eth_xyz_ent",
        (VenueKind::TradeXyz, "xyz:ETH"),
        (VenueKind::Entropy, "io:ETH"),
        201.0,
        false,
    );
    let p0 = mk_sim(
        cfg0.primary.clone(),
        100.0,
        flat_book(t1, "99.98", "100.00", "10"),
        4,
    );
    let h0 = mk_sim(
        cfg0.hedge.clone(),
        100.0,
        flat_book(t1, "100.30", "100.32", "10"),
        4,
    );
    let c0 = PairBasisCoordinator::new(cfg0, p0.clone(), h0.clone(), 400.0, today, None).unwrap();

    let cfg1 = mk_cfg(
        "btc_arc_lit",
        (VenueKind::Arcus, "arcus:BTC"),
        (VenueKind::Lighter, "lit:BTC"),
        50.0,
        true,
    );
    let p1 = mk_sim(
        cfg1.primary.clone(),
        100.0,
        flat_book(t2, "99.98", "100.00", "10"),
        0,
    );
    let h1 = mk_sim(
        cfg1.hedge.clone(),
        100.0,
        flat_book(t2, "100.25", "100.27", "10"),
        0,
    );
    let c1 = PairBasisCoordinator::new(cfg1, p1, h1, 400.0, today, None).unwrap();
    let mut coords = vec![c0, c1];

    let caps = PortfolioRiskCaps {
        portfolio_max_notional_usd: 500.0,
        max_venue_margin_util: 0.90,
        max_venue_leverage: 5.0,
    };
    let mut tele = PortfolioTelemetry::from_env("m19_p1_1", t0);
    for v in ["trade_xyz", "entropy", "arcus", "lighter"] {
        set_acct(&mut tele, v, 100.0, 100.0, t0, true);
    }
    tele.finalize_session_start();
    let dl = DailyLossGuard::open(None, 0.05, 400.0, today).unwrap(); // breach floor = $380

    // Enter Long 2.0 Primary @ $100.00 / Short 2.0 Hedge @ $100.30 at t1:
    let ent = coords[0]
        .step_live_with_entry_gate(
            &clock,
            |_, _, _| None,
            None,
            |_, _| EntryGateDecision::Allow,
        )
        .await
        .expect("enter");
    assert!(matches!(
        ent,
        PairStepOutcome::PairedExecuted { kind: "enter", .. }
    ));

    // ETH drops 11% -> Exit @ $89.00 Primary / $88.90 Hedge at t2 (true profit +$0.72!):
    clock.set(t2);
    p0.set_book(flat_book(t2, "89.00", "89.02", "10"));
    h0.set_book(flat_book(t2, "88.88", "88.90", "10"));
    let ex = coords[0]
        .step_live_with_entry_gate(
            &clock,
            |_, _, _| None,
            None,
            |_, _| EntryGateDecision::Allow,
        )
        .await
        .expect("exit");
    assert!(matches!(
        ex,
        PairStepOutcome::PairedExecuted { kind: "exit", .. }
    ));

    // 1. Neither venue reconciled (t0):
    //    - Isolated trade_xyz venue deduction MUST stay ~$22.04 (loss-only!).
    //    - Isolated entropy venue deduction MUST stay ~$0.04 (fee-only!).
    //    - Portfolio-wide effective_equity_usd MUST be $400.00 (NO phantom halt; disjoint Slot 1 runs!).
    let xyz_ded = tele.venue_intra_equity_deduction_usd(&coords, "trade_xyz");
    let ent_ded = tele.venue_intra_equity_deduction_usd(&coords, "entropy");
    assert!(
        (xyz_ded - 22.0378).abs() < 0.05,
        "trade_xyz isolated loss={xyz_ded}"
    );
    assert!(ent_ded < 0.05, "entropy fee-only={ent_ded}");
    let eff_eq_neither = tele.effective_equity_usd(&coords);
    assert!(
        (eff_eq_neither - 400.0).abs() < 1e-6,
        "profitable hedged exit must not fabricate portfolio drawdown: eff_eq={eff_eq_neither}"
    );
    assert!(!dl.would_breach(eff_eq_neither, today));

    // Verify disjoint arcus<->lighter Slot 1 enters cleanly (NOT halted by portfolio_daily_loss_halt!):
    let pass = SlotPass::new(2);
    let retry = vec![0_u64; 2];
    let (mut fx_b, mut last_fx, mut bud_b) = (
        vec![BTreeMap::new(); 2],
        vec![None; 2],
        vec![BTreeMap::new(); 2],
    );
    let mut fx = |_: &str, _: &str, _: u64| None;
    let outcomes = step_portfolio_shadow_tick_with_policy(
        &mut coords,
        &pass,
        &tele,
        &dl,
        caps,
        PortfolioLoopPolicy::default(),
        &retry,
        &clock,
        &mut fx,
        &mut fx_b,
        &mut last_fx,
        &mut bud_b,
    )
    .await
    .expect("shadow tick");
    let slot1_out = outcomes
        .iter()
        .find(|(i, _)| *i == 1)
        .map(|(_, o)| o)
        .expect("slot 1");
    assert!(
        matches!(
            slot1_out,
            PairStepOutcome::ShadowSignal {
                action_kind: "enter_pair_ioc",
                ..
            }
        ),
        "disjoint arcus<->lighter MUST execute (not trip portfolio_daily_loss_halt), got {slot1_out:?}"
    );

    // 2. Winning venue (`entropy` = $122.76) reconciles first at t2+500 while `trade_xyz` is still stale ($100):
    //    effective_equity MUST deduct trade_xyz's -$22.04 => ~$400.72 (zero single-sided gain inflation!).
    let mut tele_win_first = PortfolioTelemetry::from_env("m19_win_first", t0);
    for v in ["trade_xyz", "arcus", "lighter"] {
        set_acct(&mut tele_win_first, v, 100.0, 100.0, t0, true);
    }
    set_acct(
        &mut tele_win_first,
        "entropy",
        122.76,
        122.76,
        t2 + 500,
        true,
    );
    let eff_win_first = tele_win_first.effective_equity_usd(&coords);
    assert!(
        (eff_win_first - 400.72).abs() < 0.05,
        "winning venue reconciling first must deduct stale losing venue: got {eff_win_first}"
    );

    // 3. Losing venue (`trade_xyz` = $77.96) reconciles first at t2+500 while `entropy` is still stale ($100):
    //    effective_equity MUST be $377.96 (NEVER double-deducts trade_xyz's loss to $355.92!).
    let mut tele_lose_first = PortfolioTelemetry::from_env("m19_lose_first", t0);
    for v in ["entropy", "arcus", "lighter"] {
        set_acct(&mut tele_lose_first, v, 100.0, 100.0, t0, true);
    }
    set_acct(
        &mut tele_lose_first,
        "trade_xyz",
        77.96,
        77.96,
        t2 + 500,
        true,
    );
    let eff_lose_first = tele_lose_first.effective_equity_usd(&coords);
    assert!(
        (eff_lose_first - 377.96).abs() < 1e-6,
        "losing venue reconciling first must NOT double-deduct loss: got {eff_lose_first}"
    );
}

#[tokio::test]
async fn m19_r2_p1_2_min_carry_adjusted_edge_hard_blocks_live_and_shadow_entries_even_with_ample_headroom()
 {
    // Exact Carbon R9 [P1-2] Counterexample:
    // funding_settlement.enabled = false, funding_carry_ranking.min_carry_adjusted_edge_bps = Some(1.0),
    // expected_hold_hours = 2.0, imminent_settlement_horizon_ms = 600_000, adverse_mult = 1.5.
    // Slot 0 has raw crossing-VWAP net_edge_bp = +4.0 bps and imminent (T - 3 min) -8.0 bps settlement
    // (weighted = -12.0 bps, plus 1 residual hour = -12.0 -> total -24.0 clamped or -12.0 for 1h hold)
    // => adj_edge_bp << 1.0 bps. Both Shadow AND Live MUST hard-block with "funding_carry_edge_below_min"
    // even with $500 unused headroom!
    let now_ms = 1_798_470_000_000_u64;
    let settle_ms = now_ms + 180_000; // T - 3 min
    let hour_ms = 3_600_000_u64;
    let clock = StepClock::new(now_ms);
    let today = utc_day_from_ms(now_ms);

    let carry_cfg = FundingCarryRankingConfig {
        enabled: true,
        expected_hold_hours: 2.0,
        carry_weight: 1.0,
        imminent_settlement_horizon_ms: 600_000,
        imminent_settlement_weight: 1.0,
        adverse_carry_penalty_multiplier: 1.5,
        max_abs_carry_adjust_bps: 25.0,
        min_carry_adjusted_edge_bps: Some(1.0),
    };
    let pol = PortfolioLoopPolicy {
        funding_carry_ranking: carry_cfg,
        ..PortfolioLoopPolicy::default()
    };
    let caps = PortfolioRiskCaps {
        portfolio_max_notional_usd: 500.0,
        max_venue_margin_util: 0.90,
        max_venue_leverage: 5.0,
    };

    let build_slot = |dry_run: bool| {
        let mut cfg = mk_cfg(
            "toxic_carry",
            (VenueKind::TradeXyz, "xyz:NVDA"),
            (VenueKind::Entropy, "io:NVDA"),
            50.0,
            dry_run,
        );
        cfg.market_meta.funding_settlement.enabled = false;
        // p_ask=100.00, h_bid=100.08 => raw=8.0bp, rt_fee=4.0bp => net_edge_bp = +4.0bp (>= entry_bp=2.0bp!)
        let p = mk_sim(
            cfg.primary.clone(),
            500.0,
            flat_book(now_ms, "99.98", "100.00", "10"),
            2,
        );
        let h = mk_sim(
            cfg.hedge.clone(),
            500.0,
            flat_book(now_ms, "100.08", "100.10", "10"),
            2,
        );
        p.set_funding_sample(Some(VenueLegFundingSample {
            rate_bps_per_period: 9.0,
            period_ms: hour_ms,
            next_settlement_ms: settle_ms,
            sampled_at_ms: now_ms,
        }));
        h.set_funding_sample(Some(VenueLegFundingSample {
            rate_bps_per_period: 1.0,
            period_ms: hour_ms,
            next_settlement_ms: settle_ms,
            sampled_at_ms: now_ms,
        }));
        PairBasisCoordinator::new(cfg, p, h, 1_000.0, today, None).unwrap()
    };

    // Subcase A: Shadow sweep with ample $500 headroom MUST hard-block (NOT emit ShadowSignal!).
    let mut shadow_coords = vec![build_slot(true)];
    let tele = PortfolioTelemetry::new_shadow(&shadow_coords, caps, now_ms);
    let dl = DailyLossGuard::open(None, 0.50, 1_000.0, today).unwrap();
    let pass = SlotPass::new(1);
    let retry = vec![0_u64; 1];
    let (mut fx_b, mut last_fx, mut bud_b) = (
        vec![BTreeMap::new(); 1],
        vec![None; 1],
        vec![BTreeMap::new(); 1],
    );
    let mut fx = |_: &str, _: &str, _: u64| None;
    let out = step_portfolio_shadow_tick_with_policy(
        &mut shadow_coords,
        &pass,
        &tele,
        &dl,
        caps,
        pol,
        &retry,
        &clock,
        &mut fx,
        &mut fx_b,
        &mut last_fx,
        &mut bud_b,
    )
    .await
    .expect("shadow tick");
    assert_eq!(
        out[0].1,
        PairStepOutcome::Hold {
            reason: "funding_carry_edge_below_min".to_owned()
        }
    );
    assert_eq!(
        bud_b[0].get("funding_carry_edge_below_min").copied(),
        Some(1)
    );

    // Subcase B: Live step (both Allow AND AllowCapped) MUST hard-block with 0 fills & 0 signals_enter!
    let mut live = build_slot(false);
    live.set_funding_carry_ranking(carry_cfg);
    for dec in [
        EntryGateDecision::Allow,
        EntryGateDecision::AllowCapped(30.0),
    ] {
        let res = live
            .step_live_with_entry_gate(&clock, |_, _, _| None, None, |_, _| dec)
            .await
            .expect("live step");
        assert_eq!(
            res,
            PairStepOutcome::Hold {
                reason: "funding_carry_edge_below_min".to_owned()
            }
        );
    }
    assert_eq!(live.metrics().executed_entries, 0);
    assert_eq!(live.metrics().signals_enter, 0);
}

#[test]
fn m19_r2_p1_3_per_leg_carry_decomposition_staggered_and_heterogeneous_8h_vs_1h() {
    // Exact Carbon R9 [P1-3] Case A: Staggered :00 vs :30 hourly legs
    // Primary +1.0bp/h (daily +24.0) settles at :00; Hedge -20.0bp/h (daily -480.0) settles at :30.
    // dir_buy_primary = true, expected_hold_hours = 1.0 => true 1h carry = -1.0 + (-20.0) = -21.0bp.
    let settle_00 = 1_798_470_000_000_u64;
    let cfg_a = FundingCarryRankingConfig {
        enabled: true,
        expected_hold_hours: 1.0,
        carry_weight: 1.0,
        imminent_settlement_horizon_ms: 600_000,
        imminent_settlement_weight: 1.0,
        adverse_carry_penalty_multiplier: 1.0,
        max_abs_carry_adjust_bps: 50.0,
        min_carry_adjusted_edge_bps: None,
    };
    let fc_staggered = Some(FundingClockSample {
        next_settlement_ms: settle_00,
        primary_funding_bps_per_period: 1.0,
        hedge_funding_bps_per_period: 0.0, // Hedge settles at :30, not :00!
        primary_daily_carry_bps: Some(24.0),
        hedge_daily_carry_bps: Some(-480.0),
        carry_rates_synchronous: false,
    });
    let at_11m =
        funding_carry_adjustment_bps(&cfg_a, fc_staggered, settle_00 - 660_000, true, 24.0);
    let at_5m = funding_carry_adjustment_bps(&cfg_a, fc_staggered, settle_00 - 300_000, true, 24.0);
    assert!(
        (at_11m - (-21.0)).abs() < 1e-6 && (at_5m - (-21.0)).abs() < 1e-6,
        "staggered counter-leg carry must stay continuous (-21.0bp): at_11m={at_11m}, at_5m={at_5m}"
    );

    // Exact Carbon R9 [P1-3] Case B: Coincident 8h Primary (+16bp/8h, daily +48) vs 1h Hedge (+2bp/1h, daily +48)
    // Both settle at 08:00 UTC (T - 5 min), dir_buy_primary = true, expected_hold_hours = 2.0:
    // True 2h carry = -16.0 + 2.0 + 2.0 = -12.0bp identically in BOTH live (sync=false) & replay (sync=true)!
    let cfg_b = FundingCarryRankingConfig {
        expected_hold_hours: 2.0,
        ..cfg_a
    };
    for sync_flag in [false, true] {
        let fc_het = Some(FundingClockSample {
            next_settlement_ms: settle_00,
            primary_funding_bps_per_period: 16.0,
            hedge_funding_bps_per_period: 2.0,
            primary_daily_carry_bps: Some(48.0),
            hedge_daily_carry_bps: Some(48.0),
            carry_rates_synchronous: sync_flag,
        });
        let adj_2h = funding_carry_adjustment_bps(&cfg_b, fc_het, settle_00 - 300_000, true, 24.0);
        assert!(
            (adj_2h - (-12.0)).abs() < 1e-6,
            "8h vs 1h coincident 2h carry (sync={sync_flag}) must be -12.0bp, got {adj_2h}"
        );
        let cfg_8h = FundingCarryRankingConfig {
            expected_hold_hours: 8.0,
            ..cfg_a
        };
        let adj_8h = funding_carry_adjustment_bps(&cfg_8h, fc_het, settle_00 - 300_000, true, 24.0);
        assert!(
            adj_8h.abs() < 1e-6,
            "8h vs 1h coincident 8h carry (sync={sync_flag}) must be 0.0bp (-16 + 8*2), got {adj_8h}"
        );
    }
}

#[tokio::test]
async fn m19_r2_p2_1_stale_non_auth_account_cannot_regress_and_interleaved_fills_no_double_deduct()
{
    // Exact Carbon R9 [P2-1] Counterexamples:
    let t_base = 1_798_470_000_000_u64;
    let t_fill1 = t_base + 1_000;
    let t_poll = t_base + 1_500;
    let t_fill2 = t_base + 2_000;
    let clock = StepClock::new(t_base);
    let today = utc_day_from_ms(t_base);

    let cfg0 = mk_cfg(
        "eth_xyz_ent",
        (VenueKind::TradeXyz, "xyz:ETH"),
        (VenueKind::Entropy, "io:ETH"),
        100.0,
        false,
    );
    let p0 = mk_sim(
        cfg0.primary.clone(),
        100.0,
        flat_book(t_base, "99.98", "100.00", "10"),
        8,
    );
    let h0 = mk_sim(
        cfg0.hedge.clone(),
        500.0,
        flat_book(t_base, "100.30", "100.32", "10"),
        8,
    );
    let mut coords =
        vec![PairBasisCoordinator::new(cfg0, p0.clone(), h0.clone(), 600.0, today, None).unwrap()];

    let mut tele = PortfolioTelemetry::from_env("m19_p2_1", t_base);
    set_acct(&mut tele, "trade_xyz", 100.0, 100.0, t_base, true);
    set_acct(&mut tele, "entropy", 500.0, 500.0, t_base, true);

    // 1. Open @ $100 -> Exit @ $80 at t_fill1 ($20 realized loss on trade_xyz):
    let _ = coords[0]
        .step_live_with_entry_gate(
            &clock,
            |_, _, _| None,
            None,
            |_, _| EntryGateDecision::Allow,
        )
        .await
        .expect("enter 1");
    clock.set(t_fill1);
    p0.set_book(flat_book(t_fill1, "80.00", "80.02", "10"));
    h0.set_book(flat_book(t_fill1, "79.90", "79.92", "10"));
    let _ = coords[0]
        .step_live_with_entry_gate(
            &clock,
            |_, _, _| None,
            None,
            |_, _| EntryGateDecision::Allow,
        )
        .await
        .expect("exit 1");

    // 2. Before async REST poll (obs = t_poll = 1_500, equity = $80) commits, Fill 2 opens @ $100 and
    //    exits @ $90 at t_fill2 = 2_000 ($10 realized loss on trade_xyz -> cumulative $30 in events):
    clock.set(t_fill2 - 100);
    p0.set_book(flat_book(t_fill2 - 100, "99.98", "100.00", "10"));
    h0.set_book(flat_book(t_fill2 - 100, "100.30", "100.32", "10"));
    let _ = coords[0]
        .step_live_with_entry_gate(
            &clock,
            |_, _, _| None,
            None,
            |_, _| EntryGateDecision::Allow,
        )
        .await
        .expect("enter 2");
    clock.set(t_fill2);
    p0.set_book(flat_book(t_fill2, "90.00", "90.02", "10"));
    h0.set_book(flat_book(t_fill2, "89.90", "89.92", "10"));
    let _ = coords[0]
        .step_live_with_entry_gate(
            &clock,
            |_, _, _| None,
            None,
            |_, _| EntryGateDecision::Allow,
        )
        .await
        .expect("exit 2");

    // Now async REST poll (obs = t_poll = 1_500, equity = $80) commits:
    set_acct(&mut tele, "trade_xyz", 80.0, 80.0, t_poll, true);
    tele.clear_reconciled_unpriced_reserves(&mut coords);
    // Fill 1 (t=1_000 <= 1_500) MUST be pruned while Fill 2 (t=2_000 > 1_500) stays active (~$10, NOT ~$30!):
    let rem_ded = tele.venue_intra_equity_deduction_usd(&coords, "trade_xyz");
    assert!(
        (9.5..=10.5).contains(&rem_ded),
        "interleaved poll at t_poll=1_500 must prune Fill 1 ($20) and keep only Fill 2 (~$10), got {rem_ded}"
    );

    // 3. Stale (obs = t_fill1 < t_poll) AND non-authoritative (obs = t_fill2 + 500, auth = false)
    //    snapshots MUST NOT regress venue_accounts["trade_xyz"] from $80 back to $100 or wipe intra margin!
    tele.record_intra_window_margin_entry("trade_xyz", 15.0);
    set_acct(&mut tele, "trade_xyz", 100.0, 100.0, t_fill1, true);
    set_acct(&mut tele, "trade_xyz", 100.0, 100.0, t_fill2 + 500, false);
    assert!(
        (tele.total_equity_usd() - 580.0).abs() < 1e-6,
        "stale/non-auth snapshot must NOT regress trade_xyz equity from $80 to $100: total={}",
        tele.total_equity_usd()
    );
    // Verify $15 intra-window margin reservation survived stale/non-auth calls:
    // trade_xyz equity=$80, avail=$80, intra=$15 -> used=$15, util=15/80=18.75% (under 18% cap MUST block!):
    assert!(!tele.venue_allows_entry("trade_xyz", 0.0, 10.0, 0.18, 5.0));
}
