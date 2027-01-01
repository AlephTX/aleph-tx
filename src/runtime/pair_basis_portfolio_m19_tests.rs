//! Milestone 19 Live & Shadow portfolio regression tests:
//! - Pillar 19A: Per-venue intra-window realized cash loss & unpriced-reserve equity deduction
//!   (venue isolation, stale/non-authoritative reconcile fence, per-venue clearing, infinite
//!   reserve fail-closed, and intra-sweep tail re-ranking on realized loss).
//! - Pillar 19B: Funding-carry-adjusted flat-slot ranking & pre-settlement blackout parity
//!   (missing funding & directional adverse blackout demotion, carry-adjusted `NetEdgeBps` &
//!   `MarginEfficiency` leapfrogging, zero double-counting of imminent settlement vs continuous
//!   hold carry, asymmetric penalty, min carry floor, and config validation).

use super::*;
use crate::daily_loss::{DailyLossGuard, utc_day_from_ms};
use crate::runtime::pair_basis_portfolio::{
    PairPortfolioConfig, PairPortfolioSlotOverride, PortfolioFlatRankingMode, PortfolioLoopPolicy,
    PortfolioNotionalCapBasis, PortfolioRiskCaps,
};
use crate::runtime::venue_port::{
    VenueAccountState, VenueKind, VenueLegFundingSample, VenueMarketSpec,
    adapters::{SimOrderOutcome, SimVenuePort},
};
use crate::strategy::basis_core::NormalizedLegBook;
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

fn spec(venue: VenueKind, market: &str, min_notional: f64) -> VenueMarketSpec {
    let mut s = test_spec(venue, market);
    s.settlement_currency = Some("USDC".to_owned());
    s.taker_fee_bps = 1.0;
    s.maker_fee_bps = 0.0;
    s.step_size = dec("0.01");
    s.min_order_size = dec("0.01");
    s.min_order_notional_usd = min_notional;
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
    let mut cfg = test_cfg(pair_id, spec(p.0, p.1, 10.0), spec(h.0, h.1, 10.0));
    cfg.entry_bp = 5.0;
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

fn mk_coord(
    cfg: PairBasisConfig,
    p_eq: f64,
    h_eq: f64,
    pb: NormalizedLegBook,
    hb: NormalizedLegBook,
    today: i32,
) -> (
    PairBasisCoordinator<SimVenuePort, SimVenuePort>,
    SimVenuePort,
    SimVenuePort,
) {
    let p = mk_sim(cfg.primary.clone(), p_eq, pb, 0);
    let h = mk_sim(cfg.hedge.clone(), h_eq, hb, 0);
    let c = PairBasisCoordinator::new(cfg, p.clone(), h.clone(), p_eq + h_eq, today, None).unwrap();
    (c, p, h)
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

fn fsample(rate_bps: f64, period_ms: u64, next_ms: u64, now_ms: u64) -> VenueLegFundingSample {
    VenueLegFundingSample {
        rate_bps_per_period: rate_bps,
        period_ms,
        next_settlement_ms: next_ms,
        sampled_at_ms: now_ms,
    }
}

async fn run_shadow(
    coords: &mut [PairBasisCoordinator<SimVenuePort, SimVenuePort>],
    tele: &PortfolioTelemetry,
    dl: &DailyLossGuard,
    caps: PortfolioRiskCaps,
    policy: PortfolioLoopPolicy,
    clock: &StepClock,
) -> Vec<(usize, PairStepOutcome)> {
    let n = coords.len();
    let pass = SlotPass::new(n);
    let retry = vec![0_u64; n];
    let (mut fx_b, mut last_fx, mut bud_b) = (
        vec![BTreeMap::new(); n],
        vec![None; n],
        vec![BTreeMap::new(); n],
    );
    let mut fx = |_: &str, _: &str, _: u64| None;
    step_portfolio_shadow_tick_with_policy(
        coords,
        &pass,
        tele,
        dl,
        caps,
        policy,
        &retry,
        clock,
        &mut fx,
        &mut fx_b,
        &mut last_fx,
        &mut bud_b,
    )
    .await
    .expect("shadow tick")
}

#[tokio::test]
async fn m19_p19a_unpriced_reserve_contracts_venue_equity_fences_stale_reconcile_and_clears_per_venue()
 {
    let t0 = 1_798_470_000_000_u64;
    let t1 = t0 + 1_000;
    let clock = StepClock::new(t1);
    let today = utc_day_from_ms(t1);
    let pb = flat_book(t1, "99.98", "100.00", "5");

    let (c0, _, _) = mk_coord(
        mk_cfg(
            "xyz_ent_0",
            (VenueKind::TradeXyz, "xyz:NVDA"),
            (VenueKind::Entropy, "io:NVDA"),
            80.0,
            true,
        ),
        100.0,
        100.0,
        pb.clone(),
        flat_book(t1, "99.99", "100.01", "5"),
        today,
    );
    let (c1, _, _) = mk_coord(
        mk_cfg(
            "xyz_arc_1",
            (VenueKind::TradeXyz, "xyz:AMD"),
            (VenueKind::Arcus, "arcus:AMD"),
            80.0,
            true,
        ),
        100.0,
        500.0,
        pb.clone(),
        flat_book(t1, "100.30", "100.32", "5"),
        today,
    );
    let (c2, _, _) = mk_coord(
        mk_cfg(
            "arc_ent_2",
            (VenueKind::Arcus, "arcus:TSLA"),
            (VenueKind::Entropy, "io:TSLA"),
            60.0,
            true,
        ),
        500.0,
        100.0,
        pb,
        flat_book(t1, "100.28", "100.30", "5"),
        today,
    );
    let mut coords = vec![c0, c1, c2];
    coords[0].seed_unpriced_reserve_for_test(40.0, t1);

    let caps = PortfolioRiskCaps {
        portfolio_max_notional_usd: 500.0,
        max_venue_margin_util: 0.90,
        max_venue_leverage: 1.0,
    };
    let mut tele = PortfolioTelemetry::new_shadow(&coords, caps, t0);
    set_acct(&mut tele, "trade_xyz", 100.0, 100.0, t0, true);
    set_acct(&mut tele, "entropy", 100.0, 100.0, t0, true);
    set_acct(&mut tele, "arcus", 500.0, 500.0, t0, true);
    let dl = DailyLossGuard::open(None, 0.50, 700.0, today).unwrap();

    // 1. Both trade_xyz & entropy have obs=t0 < t1 => eff_equity = $60 on both; arcus = $500!
    assert!((tele.venue_intra_equity_deduction_usd(&coords, "trade_xyz") - 40.0).abs() < 1e-6);
    assert!((tele.venue_intra_equity_deduction_usd(&coords, "entropy") - 40.0).abs() < 1e-6);
    assert!(
        tele.venue_intra_equity_deduction_usd(&coords, "arcus")
            .abs()
            < 1e-6
    );

    let outcomes = run_shadow(
        &mut coords,
        &tele,
        &dl,
        caps,
        PortfolioLoopPolicy::default(),
        &clock,
    )
    .await;
    let by_idx: BTreeMap<usize, &PairStepOutcome> = outcomes.iter().map(|(i, o)| (*i, o)).collect();
    match by_idx[&1] {
        PairStepOutcome::ShadowSignal {
            action_kind: "enter_pair_ioc",
            qty,
            ..
        } => {
            let ntl = coords[1].estimate_shadow_signal_notional_usd(*qty);
            assert!(
                (58.0..=60.5).contains(&ntl),
                "expected Slot 1 downsized to ~$60, got {ntl}"
            );
        }
        other => panic!("expected downsized ShadowSignal for Slot 1, got {other:?}"),
    }

    // 2. Stale (obs = t1-1) & non-authoritative snapshots MUST NOT clear deduction:
    set_acct(&mut tele, "trade_xyz", 100.0, 100.0, t1 - 1, true);
    set_acct(&mut tele, "trade_xyz", 100.0, 100.0, t1 + 500, false);
    tele.clear_reconciled_unpriced_reserves(&mut coords);
    assert!((tele.venue_intra_equity_deduction_usd(&coords, "trade_xyz") - 40.0).abs() < 1e-6);

    // 3. Authoritative reconcile ONLY on trade_xyz clears trade_xyz while entropy remains deducted:
    set_acct(&mut tele, "trade_xyz", 95.0, 95.0, t1 + 1_000, true);
    tele.clear_reconciled_unpriced_reserves(&mut coords);
    assert!(
        tele.venue_intra_equity_deduction_usd(&coords, "trade_xyz")
            .abs()
            < 1e-6
    );
    assert!((tele.venue_intra_equity_deduction_usd(&coords, "entropy") - 40.0).abs() < 1e-6);
    assert!((coords[0].intra_window_unpriced_reserve_usd() - 40.0).abs() < 1e-6);

    // 4. Infinite unpriced reserve fails closed on new entries:
    coords[0].seed_unpriced_reserve_for_test(f64::INFINITY, t1 + 2_000);
    let sib = SiblingBudgetSnapshot::capture(&coords, 1, "trade_xyz", "arcus");
    let ded = tele.venue_equity_deductions_for_pair(&coords, "trade_xyz", "arcus");
    assert_eq!(
        tele.resolve_entry_budget_with_policy_and_deductions(
            sib,
            coords[1].slot_valuation(),
            t1 + 2_000,
            80.0,
            10.0,
            ("trade_xyz", "arcus"),
            (0.0, 0.0),
            ded,
            caps,
            PortfolioLoopPolicy::default(),
            None,
        ),
        EntryGateDecision::Block("portfolio_notional_cap")
    );
}

#[tokio::test]
async fn m19_p19a_realized_close_loss_tightens_margin_util_triggers_rerank_and_clears_cleanly() {
    let t0 = 1_798_470_000_000_u64;
    let t1 = t0 + 2_000;
    let clock = StepClock::new(t0);
    let today = utc_day_from_ms(t0);

    let cfg0 = mk_cfg(
        "xyz_ent_0",
        (VenueKind::TradeXyz, "xyz:NVDA"),
        (VenueKind::Entropy, "io:NVDA"),
        100.0,
        false,
    );
    let p0 = mk_sim(
        cfg0.primary.clone(),
        100.0,
        flat_book(t0, "99.98", "100.00", "5"),
        4,
    );
    let h0 = mk_sim(
        cfg0.hedge.clone(),
        1_000.0,
        flat_book(t0, "100.32", "100.34", "5"),
        4,
    );
    let c0 = PairBasisCoordinator::new(cfg0, p0.clone(), h0.clone(), 1_100.0, today, None).unwrap();
    let (c1, _, _) = mk_coord(
        mk_cfg(
            "xyz_arc_1",
            (VenueKind::TradeXyz, "xyz:AMD"),
            (VenueKind::Arcus, "arcus:AMD"),
            40.0,
            true,
        ),
        100.0,
        1_000.0,
        flat_book(t1, "99.98", "100.00", "5"),
        flat_book(t1, "100.34", "100.36", "5"),
        today,
    );
    let (c2, _, _) = mk_coord(
        mk_cfg(
            "arc_ent_2",
            (VenueKind::Arcus, "arcus:TSLA"),
            (VenueKind::Entropy, "io:TSLA"),
            40.0,
            true,
        ),
        1_000.0,
        1_000.0,
        flat_book(t1, "99.98", "100.00", "5"),
        flat_book(t1, "100.20", "100.22", "5"),
        today,
    );
    let mut coords = vec![c0, c1, c2];

    // Step 1: Enter Slot 0 Long 1.0 Primary ($100) / Short 1.0 Hedge ($100.32), then reconcile at t0+500:
    let enter = coords[0]
        .step_live_with_entry_gate(
            &clock,
            |_, _, _| None,
            None,
            |_, _| EntryGateDecision::Allow,
        )
        .await
        .expect("enter");
    assert!(matches!(
        enter,
        PairStepOutcome::PairedExecuted { kind: "enter", .. }
    ));

    let caps = PortfolioRiskCaps {
        portfolio_max_notional_usd: 500.0,
        max_venue_margin_util: 0.70,
        max_venue_leverage: 5.0,
    };
    let mut tele = PortfolioTelemetry::new_shadow(&coords, caps, t0 + 500);
    set_acct(&mut tele, "trade_xyz", 100.0, 45.0, t0 + 500, true); // $55 margin used (55% < 70%)
    set_acct(&mut tele, "entropy", 1_000.0, 900.0, t0 + 500, true);
    set_acct(&mut tele, "arcus", 1_000.0, 900.0, t0 + 500, true);
    tele.clear_reconciled_unpriced_reserves(&mut coords);
    assert!(
        tele.venue_intra_equity_deduction_usd(&coords, "trade_xyz")
            .abs()
            < 1e-6
    );

    // Step 2: Crash to $75 / $74.50 -> Slot 0 exits (trade_xyz realizes -$25 close loss + fee!):
    clock.set(t1);
    p0.set_book(flat_book(t1, "75.00", "75.02", "5"));
    h0.set_book(flat_book(t1, "74.48", "74.50", "5"));
    let before_sib = SlotSiblingState::capture(&coords[0]);
    let exit = coords[0]
        .step_live_with_entry_gate(
            &clock,
            |_, _, _| None,
            None,
            |_, _| EntryGateDecision::Allow,
        )
        .await
        .expect("exit");
    assert!(matches!(
        exit,
        PairStepOutcome::PairedExecuted { kind: "exit", .. }
    ));
    assert!(SlotSiblingState::capture(&coords[0]).changed_since(before_sib, t1));

    // trade_xyz eff_equity ~$75, used_margin=$55 => util = 73.3% >= 70% cap! entropy gained -> fee-only!
    let xyz_ded = tele.venue_intra_equity_deduction_usd(&coords, "trade_xyz");
    let ent_ded = tele.venue_intra_equity_deduction_usd(&coords, "entropy");
    assert!((24.5..=26.0).contains(&xyz_ded), "trade_xyz ded={xyz_ded}");
    assert!(ent_ded < 0.05, "entropy ded={ent_ded}");

    let dl = DailyLossGuard::open(None, 0.50, 2_100.0, today).unwrap();
    let pass = SlotPass::new(3);
    let retry = vec![0_u64; 3];
    let mut fx = |_: &str, _: &str, _: u64| None;
    let b = tele.ranking_budget(
        &coords,
        &dl,
        caps,
        PortfolioNotionalCapBasis::LegacyOneSide,
        &retry,
    );
    assert_eq!(pass.order_with_budget(&coords, t1, &mut fx, Some(b))[0], 2);

    let sib1 = SiblingBudgetSnapshot::capture(&coords, 1, "trade_xyz", "arcus");
    let ded1 = tele.venue_equity_deductions_for_pair(&coords, "trade_xyz", "arcus");
    assert_eq!(
        tele.resolve_entry_budget_with_policy_and_deductions(
            sib1,
            coords[1].slot_valuation(),
            t1,
            40.0,
            10.0,
            ("trade_xyz", "arcus"),
            (0.0, 0.0),
            ded1,
            caps,
            PortfolioLoopPolicy::default(),
            None,
        ),
        EntryGateDecision::Block("portfolio_notional_cap")
    );

    // Step 3: Authoritative reconcile at t1+1000 clears Slot 0's realized loss cleanly:
    set_acct(&mut tele, "trade_xyz", 75.0, 45.0, t1 + 1_000, true);
    tele.clear_reconciled_unpriced_reserves(&mut coords);
    assert!(
        tele.venue_intra_equity_deduction_usd(&coords, "trade_xyz")
            .abs()
            < 1e-6
    );
}

#[tokio::test]
async fn m19_p19b_live_shadow_funding_blackout_and_missing_sample_never_preempt_healthy_peer() {
    let now_ms = 1_798_470_000_000_u64;
    let settle_ms = now_ms + 60_000; // 60s before settlement (inside 120s blackout)
    let hour_ms = 3_600_000_u64;
    let clock = StepClock::new(now_ms);
    let today = utc_day_from_ms(now_ms);

    let mk_funded = |id: &str, pm: &str, hm: &str| {
        let mut c = mk_cfg(
            id,
            (VenueKind::TradeXyz, pm),
            (VenueKind::Entropy, hm),
            50.0,
            true,
        );
        c.market_meta.funding_settlement.enabled = true;
        c.market_meta.funding_settlement.pre_settlement_blackout_ms = 120_000;
        c.market_meta.funding_settlement.adverse_funding_block_bps = 1.0;
        c.market_meta.require_fresh_funding_for_entry = true;
        c
    };
    let pb = flat_book(now_ms, "99.98", "100.00", "5");
    // Slot 0 (+30bp): missing funding -> blocked; Slot 1 (+24bp): -8bp adverse -> blacked out; Slot 2 (+14bp): +4bp -> healthy!
    let (c0, _, _) = mk_coord(
        mk_funded("miss_hi", "xyz:NVDA", "io:NVDA"),
        500.0,
        500.0,
        pb.clone(),
        flat_book(now_ms, "100.34", "100.36", "5"),
        today,
    );
    let (c1, p1, h1) = mk_coord(
        mk_funded("blk_mid", "xyz:AMD", "io:AMD"),
        500.0,
        500.0,
        pb.clone(),
        flat_book(now_ms, "100.28", "100.30", "5"),
        today,
    );
    let (c2, p2, h2) = mk_coord(
        mk_funded("ok_lo", "xyz:TSLA", "io:TSLA"),
        500.0,
        500.0,
        pb,
        flat_book(now_ms, "100.18", "100.20", "5"),
        today,
    );
    p1.set_funding_sample(Some(fsample(10.0, hour_ms, settle_ms, now_ms)));
    h1.set_funding_sample(Some(fsample(2.0, hour_ms, settle_ms, now_ms)));
    p2.set_funding_sample(Some(fsample(1.0, hour_ms, settle_ms, now_ms)));
    h2.set_funding_sample(Some(fsample(5.0, hour_ms, settle_ms, now_ms)));
    let mut coords = vec![c0, c1, c2];

    let caps = PortfolioRiskCaps {
        portfolio_max_notional_usd: 50.0,
        max_venue_margin_util: 0.90,
        max_venue_leverage: 5.0,
    };
    let tele = PortfolioTelemetry::new_shadow(&coords, caps, now_ms);
    let dl = DailyLossGuard::open(None, 0.50, 1_000.0, today).unwrap();
    let pass = SlotPass::new(3);
    let retry = vec![0_u64; 3];
    let mut fx = |_: &str, _: &str, _: u64| None;

    let b = tele.ranking_budget(
        &coords,
        &dl,
        caps,
        PortfolioNotionalCapBasis::LegacyOneSide,
        &retry,
    );
    assert_eq!(
        pass.order_with_budget(&coords, now_ms, &mut fx, Some(b))[0],
        2
    );

    let outcomes = run_shadow(
        &mut coords,
        &tele,
        &dl,
        caps,
        PortfolioLoopPolicy::default(),
        &clock,
    )
    .await;
    assert_eq!(outcomes[0].0, 2);
    assert!(matches!(
        outcomes[0].1,
        PairStepOutcome::ShadowSignal {
            action_kind: "enter_pair_ioc",
            ..
        }
    ));

    // Directional parity: flipping Slot 1 to dir_buy=false turns carry to +8bp -> Slot 1 ranks #1!
    p1.set_book(flat_book(now_ms, "100.28", "100.30", "5"));
    h1.set_book(flat_book(now_ms, "99.98", "100.00", "5"));
    assert_eq!(
        pass.order_with_budget(&coords, now_ms, &mut fx, Some(b))[0],
        1
    );
}

#[tokio::test]
async fn m19_p19b_carry_adjusted_ranking_modes_non_double_count_and_validation() {
    let now_ms = 1_798_470_000_000_u64;
    let settle_ms = now_ms + 300_000; // 5 min before 1h settlement
    let hour_ms = 3_600_000_u64;
    let clock = StepClock::new(now_ms);
    let today = utc_day_from_ms(now_ms);

    let mk_imr = |id: &str, pm: &str, hm: &str| {
        let mut c = mk_cfg(
            id,
            (VenueKind::TradeXyz, pm),
            (VenueKind::Entropy, hm),
            50.0,
            true,
        );
        c.base_imr_fraction = Some(0.20);
        c
    };
    let pb = flat_book(now_ms, "99.98", "100.00", "5");
    let cfg_adv = mk_imr("adv_hi", "xyz:NVDA", "io:NVDA");
    let (c0, p0, h0) = mk_coord(
        cfg_adv.clone(),
        500.0,
        500.0,
        pb.clone(),
        flat_book(now_ms, "100.18", "100.20", "5"),
        today,
    );
    let (c1, p1, h1) = mk_coord(
        mk_imr("pos_lo", "xyz:AMD", "io:AMD"),
        500.0,
        500.0,
        pb.clone(),
        flat_book(now_ms, "100.14", "100.16", "5"),
        today,
    );
    let (c2, p2, h2) = mk_coord(
        mk_imr("neu_mid", "xyz:PLTR", "io:PLTR"),
        500.0,
        500.0,
        pb,
        flat_book(now_ms, "100.12", "100.14", "5"),
        today,
    );
    p0.set_funding_sample(Some(fsample(7.0, hour_ms, settle_ms, now_ms)));
    h0.set_funding_sample(Some(fsample(1.0, hour_ms, settle_ms, now_ms))); // -6bp
    p1.set_funding_sample(Some(fsample(1.0, hour_ms, settle_ms, now_ms)));
    h1.set_funding_sample(Some(fsample(5.0, hour_ms, settle_ms, now_ms))); // +4bp
    p2.set_funding_sample(Some(fsample(2.0, hour_ms, settle_ms, now_ms)));
    h2.set_funding_sample(Some(fsample(2.0, hour_ms, settle_ms, now_ms))); // 0bp
    let mut coords = vec![c0, c1, c2];

    let caps = PortfolioRiskCaps {
        portfolio_max_notional_usd: 50.0,
        max_venue_margin_util: 0.90,
        max_venue_leverage: 5.0,
    };
    let tele = PortfolioTelemetry::new_shadow(&coords, caps, now_ms);
    let dl = DailyLossGuard::open(None, 0.50, 1_000.0, today).unwrap();
    let pass = SlotPass::new(3);
    let retry = vec![0_u64; 3];
    let mut fx = |_: &str, _: &str, _: u64| None;

    // 1. Default disabled: legacy order [0 (+14), 1 (+10), 2 (+8)]!
    let leg_b = tele.ranking_budget_with_policy(
        &coords,
        &dl,
        caps,
        PortfolioLoopPolicy::default(),
        &retry,
        None,
    );
    assert_eq!(
        pass.order_with_budget(&coords, now_ms, &mut fx, Some(leg_b)),
        vec![0, 1, 2]
    );

    // 2. Non-double-counting check: 1h hold inside 1h imminent settlement = -6*1.5 = -9.0bp (NOT -18bp)!
    let carry_cfg = FundingCarryRankingConfig {
        enabled: true,
        expected_hold_hours: 1.0,
        carry_weight: 1.0,
        imminent_settlement_horizon_ms: 600_000,
        imminent_settlement_weight: 1.0,
        adverse_carry_penalty_multiplier: 1.5,
        max_abs_carry_adjust_bps: 25.0,
        min_carry_adjusted_edge_bps: Some(6.0),
    };
    let fc0 = coords[0].venue_funding_sample(now_ms);
    assert!(
        (funding_carry_adjustment_bps(&carry_cfg, fc0, now_ms, true, 24.0) - (-9.0)).abs() < 1e-6
    );
    let carry_3h = FundingCarryRankingConfig {
        expected_hold_hours: 3.0,
        ..carry_cfg
    };
    assert!(
        (funding_carry_adjustment_bps(&carry_3h, fc0, now_ms, true, 24.0) - (-25.0)).abs() < 1e-6
    );

    // 3. Enabled in NetEdgeBps & MarginEfficiency: [1 (+14), 2 (+8), 0 (+5 demoted below 6bp floor)]!
    for mode in [
        PortfolioFlatRankingMode::NetEdgeBps,
        PortfolioFlatRankingMode::MarginEfficiency {
            default_off_hours_imr_multiplier: 1.5,
        },
    ] {
        let pol = PortfolioLoopPolicy {
            notional_cap_basis: PortfolioNotionalCapBasis::LegacyOneSide,
            flat_ranking_mode: mode,
            funding_carry_ranking: carry_cfg,
            ..PortfolioLoopPolicy::default()
        };
        let b = tele.ranking_budget_with_policy(&coords, &dl, caps, pol, &retry, None);
        assert_eq!(
            pass.order_with_budget(&coords, now_ms, &mut fx, Some(b)),
            vec![1, 2, 0]
        );
    }

    // 4. Shadow sweep routes scarce $50 cap to positive-carry Slot 1 instead of adverse Slot 0:
    let pol = PortfolioLoopPolicy {
        notional_cap_basis: PortfolioNotionalCapBasis::LegacyOneSide,
        flat_ranking_mode: PortfolioFlatRankingMode::MarginEfficiency {
            default_off_hours_imr_multiplier: 1.5,
        },
        funding_carry_ranking: carry_cfg,
        ..PortfolioLoopPolicy::default()
    };
    let outcomes = run_shadow(&mut coords, &tele, &dl, caps, pol, &clock).await;
    assert_eq!(outcomes[0].0, 1);
    assert!(matches!(
        outcomes[0].1,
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

    // 5. Validation checks:
    let mk_pcfg = |fcr: FundingCarryRankingConfig| PairPortfolioConfig {
        portfolio_id: "m19_val".to_owned(),
        portfolio_max_notional_usd: 100.0,
        notional_cap_basis: PortfolioNotionalCapBasis::TwoLegGross,
        flat_ranking_mode: PortfolioFlatRankingMode::NetEdgeBps,
        funding_carry_ranking: fcr,
        cap_rotation: Default::default(),
        risk_cap_plan: None,
        max_venue_margin_util: 0.70,
        max_venue_leverage: 1.5,
        max_open_pairs: None,
        max_open_slots_per_venue: Default::default(),
        non_blocking_passive_supervision: false,
        base: cfg_adv.clone(),
        pairs: vec![PairPortfolioSlotOverride {
            pair_id: "slot_a".to_owned(),
            primary_market: "xyz:NVDA".to_owned(),
            hedge_market: "io:NVDA".to_owned(),
            ..Default::default()
        }],
    };
    assert!(mk_pcfg(carry_cfg).expand_and_validate().is_ok());
    for bad in [
        FundingCarryRankingConfig {
            expected_hold_hours: -1.0,
            ..carry_cfg
        },
        FundingCarryRankingConfig {
            adverse_carry_penalty_multiplier: 0.5,
            ..carry_cfg
        },
        FundingCarryRankingConfig {
            min_carry_adjusted_edge_bps: Some(f64::NAN),
            ..carry_cfg
        },
    ] {
        assert!(mk_pcfg(bad).expand_and_validate().is_err());
    }
}
