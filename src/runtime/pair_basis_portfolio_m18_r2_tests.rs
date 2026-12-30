//! Milestone 18 R2 regression tests closing all 4 Carbon High Round 7 findings:
//! - `[P1-1]` `MarginEfficiency` same-venue (`p_venue == h_venue`) 2x per-leg notional accounting
//! - `[P1-2]` Per-slot intra-window margin booking cap across `UsRth -> OffHours` and pre-reconcile exits
//! - `[P2-1]` Intra-sweep tail re-ranking on open-slot `Hold` valuation refresh / notional change

use super::*;
use crate::daily_loss::{DailyLossGuard, utc_day_from_ms};
use crate::runtime::pair_basis_portfolio::{
    PortfolioFlatRankingMode, PortfolioLoopPolicy, PortfolioNotionalCapBasis, PortfolioRiskCaps,
};
use crate::runtime::venue_port::{
    LegRole, VenueAccountState, VenueKind, VenueMarketSpec,
    adapters::{SimOrderOutcome, SimVenuePort},
};
use crate::strategy::basis_core::NormalizedLegBook;
use crate::strategy::pair_basis::{
    EntryGateDecision, PairBasisConfig, PairBasisCoordinator, PairStepOutcome, SlotValuation,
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
    p_venue: VenueKind,
    p_mkt: &str,
    h_venue: VenueKind,
    h_mkt: &str,
    clip_usd: f64,
    dry_run: bool,
) -> PairBasisConfig {
    let mut cfg = test_cfg(
        pair_id,
        spec(p_venue, p_mkt, 10.0),
        spec(h_venue, h_mkt, 10.0),
    );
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

fn mk_sim(
    spec: VenueMarketSpec,
    equity_usd: f64,
    book: NormalizedLegBook,
    fills: usize,
) -> SimVenuePort {
    let p = SimVenuePort::new(spec, equity_usd).expect("sim port");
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
    equity_usd: f64,
    avail_usd: f64,
    observed_at_ms: u64,
) {
    tele.record_venue_account(
        venue,
        &VenueAccountState {
            equity_usd,
            available_margin_usd: avail_usd,
            position_qty: Decimal::ZERO,
            open_orders_count: 0,
            is_authoritative: true,
            observed_at_ms,
        },
    );
}

#[tokio::test]
async fn m18_r2_p1_1_margin_efficiency_same_venue_2x_notional_prevents_leverage_breach() {
    // Exact Carbon R7 [P1-1] Verification:
    // Part A: Direct unit proof of same-venue (`p_venue == h_venue`) 2x per-leg notional
    // defense-in-depth in `resolve_entry_budget_with_policy` & `SiblingBudgetSnapshot::with_slot_mode`
    // (`audit_pair_capabilities` bars same-domain pairs on `PairBasisCoordinator::new`, so this tests
    // the budget/snapshot layer directly under `MarginEfficiency` vs legacy `NetEdgeBps`).
    let now_ms = 1_798_470_000_000_u64;
    let clock = StepClock::new(now_ms);
    let today = utc_day_from_ms(now_ms);
    let caps = PortfolioRiskCaps {
        portfolio_max_notional_usd: 500.0,
        max_venue_margin_util: 0.90,
        max_venue_leverage: 1.0,
    };
    let me_pol = PortfolioLoopPolicy {
        notional_cap_basis: PortfolioNotionalCapBasis::LegacyOneSide,
        flat_ranking_mode: PortfolioFlatRankingMode::MarginEfficiency {
            default_off_hours_imr_multiplier: 1.5,
        },
    };
    let mut tele_unit = PortfolioTelemetry::from_env("m18_p1_1", now_ms);
    set_acct(&mut tele_unit, "trade_xyz", 100.0, 100.0, now_ms);
    set_acct(&mut tele_unit, "entropy", 1_000.0, 1_000.0, now_ms);

    let empty_sib = SiblingBudgetSnapshot {
        pending_position_confirmation: false,
        confirmed_unplanned_residual: false,
        valuation_window: Some((0, u64::MAX)),
        agg_notional: 0.0,
        primary_venue_open: 0.0,
        hedge_venue_open: 0.0,
    };
    let flat_slot = SlotValuation {
        open_notional_usd: 0.0,
        valid_window: Some((0, u64::MAX)),
    };
    // 1. Flat same-venue slot (clip=$80, equity=$100, lev=1.0 -> $50 one-side = $100 two-leg gross):
    match tele_unit.resolve_entry_budget_with_policy(
        empty_sib,
        flat_slot,
        now_ms,
        80.0,
        10.0,
        ("trade_xyz", "trade_xyz"),
        (0.0, 0.0),
        caps,
        me_pol,
        Some(0.20),
    ) {
        EntryGateDecision::AllowCapped(c) => assert!((c - 50.0).abs() < 1e-6, "got {c}"),
        other => panic!("expected AllowCapped(50.0), got {other:?}"),
    }
    // 2. Half-open same-venue ladder add ($25 one-side = $50 two-leg gross -> $25 one-side left, NOT $37.5):
    let active_open_25 = SlotValuation {
        open_notional_usd: 25.0,
        valid_window: Some((0, u64::MAX)),
    };
    match tele_unit.resolve_entry_budget_with_policy(
        empty_sib,
        active_open_25,
        now_ms,
        80.0,
        10.0,
        ("trade_xyz", "trade_xyz"),
        (0.0, 0.0),
        caps,
        me_pol,
        Some(0.20),
    ) {
        EntryGateDecision::AllowCapped(c) => assert!((c - 25.0).abs() < 1e-6, "got {c}"),
        other => panic!("expected AllowCapped(25.0), got {other:?}"),
    }
    // 3. Full-open same-venue ladder add ($50 one-side = $100 two-leg gross -> MUST block, NOT $25!):
    let active_open_50 = SlotValuation {
        open_notional_usd: 50.0,
        valid_window: Some((0, u64::MAX)),
    };
    assert_eq!(
        tele_unit.resolve_entry_budget_with_policy(
            empty_sib,
            active_open_50,
            now_ms,
            80.0,
            10.0,
            ("trade_xyz", "trade_xyz"),
            (0.0, 0.0),
            caps,
            me_pol,
            Some(0.20),
        ),
        EntryGateDecision::Block("portfolio_notional_cap"),
        "same-venue ladder add at $50 one-side ($100 two-leg) MUST block under MarginEfficiency"
    );
    // 4. `with_slot_mode` 1x (legacy) vs 2x (MarginEfficiency same-venue) exact parity:
    let (_, agg_1x, p_1x, h_1x) = empty_sib.with_slot_mode(active_open_50, false);
    let (_, agg_2x, p_2x, h_2x) = empty_sib.with_slot_mode(active_open_50, true);
    assert!((agg_1x - 50.0).abs() < 1e-6 && (agg_2x - 50.0).abs() < 1e-6);
    assert!((p_1x - 50.0).abs() < 1e-6 && (h_1x - 50.0).abs() < 1e-6);
    assert!((p_2x - 100.0).abs() < 1e-6 && (h_2x - 100.0).abs() < 1e-6);
    // 5. Cross-venue sibling seeing 2x ($100) open notional on trade_xyz MUST block:
    let sib_2x_100 = SiblingBudgetSnapshot {
        primary_venue_open: 100.0,
        agg_notional: 50.0,
        ..empty_sib
    };
    assert_eq!(
        tele_unit.resolve_entry_budget_with_policy(
            sib_2x_100,
            flat_slot,
            now_ms,
            50.0,
            10.0,
            ("trade_xyz", "entropy"),
            (0.0, 0.0),
            caps,
            me_pol,
            Some(0.20),
        ),
        EntryGateDecision::Block("portfolio_notional_cap")
    );

    // Part B: End-to-end 4-slot cross-venue MarginEfficiency shadow sweep sharing `trade_xyz`
    // ($100 hard leverage cap): Slot 0 ($80) enters, Slot 1 ($50 clip) downsizes to ~$20 without
    // overshoot, Slot 2 (disjoint Arcus<->Entropy, $50) runs unimpeded, Slot 3 (TradeXyz) blocks.
    let mut c0 = mk_cfg(
        "xyz_ent_0",
        VenueKind::TradeXyz,
        "xyz:NVDA",
        VenueKind::Entropy,
        "io:NVDA",
        80.0,
        true,
    );
    c0.base_imr_fraction = Some(0.20);
    let mut c1 = mk_cfg(
        "xyz_arc_1",
        VenueKind::TradeXyz,
        "xyz:AMD",
        VenueKind::Arcus,
        "arcus:AMD",
        50.0,
        true,
    );
    c1.base_imr_fraction = Some(0.20);
    let mut c2 = mk_cfg(
        "arc_ent_2",
        VenueKind::Arcus,
        "arcus:TSLA",
        VenueKind::Entropy,
        "io:TSLA",
        50.0,
        true,
    );
    c2.base_imr_fraction = Some(0.20);
    let mut c3 = mk_cfg(
        "xyz_ent_3",
        VenueKind::TradeXyz,
        "xyz:PLTR",
        VenueKind::Entropy,
        "io:PLTR",
        30.0,
        true,
    );
    c3.base_imr_fraction = Some(0.20);

    let pb = flat_book(now_ms, "99.98", "100.00", "5");
    let mut coords = vec![
        PairBasisCoordinator::new(
            c0.clone(),
            mk_sim(c0.primary.clone(), 100.0, pb.clone(), 0),
            mk_sim(
                c0.hedge.clone(),
                1_000.0,
                flat_book(now_ms, "100.34", "100.36", "5"),
                0,
            ), // +30bp
            100.0,
            today,
            None,
        )
        .unwrap(),
        PairBasisCoordinator::new(
            c1.clone(),
            mk_sim(c1.primary.clone(), 100.0, pb.clone(), 0),
            mk_sim(
                c1.hedge.clone(),
                1_000.0,
                flat_book(now_ms, "100.24", "100.26", "5"),
                0,
            ), // +20bp
            100.0,
            today,
            None,
        )
        .unwrap(),
        PairBasisCoordinator::new(
            c2.clone(),
            mk_sim(c2.primary.clone(), 1_000.0, pb.clone(), 0),
            mk_sim(
                c2.hedge.clone(),
                1_000.0,
                flat_book(now_ms, "100.20", "100.22", "5"),
                0,
            ), // +16bp (disjoint)
            1_000.0,
            today,
            None,
        )
        .unwrap(),
        PairBasisCoordinator::new(
            c3.clone(),
            mk_sim(c3.primary.clone(), 100.0, pb, 0),
            mk_sim(
                c3.hedge.clone(),
                1_000.0,
                flat_book(now_ms, "100.16", "100.18", "5"),
                0,
            ), // +12bp (blocked)
            100.0,
            today,
            None,
        )
        .unwrap(),
    ];

    let mut tele = PortfolioTelemetry::new_shadow(&coords, caps, now_ms);
    set_acct(&mut tele, "trade_xyz", 100.0, 100.0, now_ms);
    set_acct(&mut tele, "entropy", 1_000.0, 1_000.0, now_ms);
    set_acct(&mut tele, "arcus", 1_000.0, 1_000.0, now_ms);
    let dl = DailyLossGuard::open(None, 0.50, 2_100.0, today).unwrap();
    let pass = SlotPass::new(4);
    let retry = vec![0_u64; 4];
    let (mut fx_b, mut last_fx, mut bud_b) = (
        vec![BTreeMap::new(); 4],
        vec![None; 4],
        vec![BTreeMap::new(); 4],
    );
    let mut fx = |_: &str, _: &str, _: u64| None;

    let outcomes = step_portfolio_shadow_tick_with_policy(
        &mut coords,
        &pass,
        &tele,
        &dl,
        caps,
        me_pol,
        &retry,
        &clock,
        &mut fx,
        &mut fx_b,
        &mut last_fx,
        &mut bud_b,
    )
    .await
    .expect("shadow tick");

    let by_idx: BTreeMap<usize, &PairStepOutcome> = outcomes.iter().map(|(i, o)| (*i, o)).collect();
    match by_idx[&0] {
        PairStepOutcome::ShadowSignal {
            action_kind: "enter_pair_ioc",
            qty,
            ..
        } => {
            let ntl = coords[0].estimate_shadow_signal_notional_usd(*qty);
            assert!((ntl - 80.0).abs() < 1.5, "slot 0 notional={ntl}");
        }
        other => panic!("slot 0 expected ShadowSignal, got {other:?}"),
    }
    match by_idx[&1] {
        PairStepOutcome::ShadowSignal {
            action_kind: "enter_pair_ioc",
            qty,
            ..
        } => {
            let ntl = coords[1].estimate_shadow_signal_notional_usd(*qty);
            assert!(
                (18.0..=20.5).contains(&ntl),
                "slot 1 should downsize to remaining ~$20 on trade_xyz, got {ntl}"
            );
        }
        other => panic!("slot 1 expected downsized ShadowSignal, got {other:?}"),
    }
    match by_idx[&2] {
        PairStepOutcome::ShadowSignal {
            action_kind: "enter_pair_ioc",
            qty,
            ..
        } => {
            let ntl = coords[2].estimate_shadow_signal_notional_usd(*qty);
            assert!((ntl - 50.0).abs() < 1.5, "disjoint slot 2 notional={ntl}");
        }
        other => panic!("disjoint slot 2 expected ShadowSignal, got {other:?}"),
    }
    assert_eq!(
        *by_idx[&3],
        PairStepOutcome::Hold {
            reason: "portfolio_notional_cap".to_owned()
        },
        "slot 3 sharing exhausted trade_xyz MUST block"
    );
}

#[test]
fn m18_r2_p1_2_margin_exit_clamped_to_per_slot_window_booking_across_rth_offhours() {
    // Exact Carbon R7 [P1-2] Counterexample:
    // 15:59:55 ET (UsRth): trade_xyz reconciles flat ($100 equity, $100 avail, max_margin_util=0.30).
    // 15:59:58 ET (UsRth, eff_imr=0.10): slot_a enters $100 (+$10), slot_b enters $150 (+$15) => $25.
    // 16:00:01 ET (OffHours, eff_imr=0.20): slot_a exits $100 (computed release $20, MUST clamp to $10!).
    // Remaining intra-window margin MUST be $15 (protecting slot_b!), so slot_c ($125 clip) is capped
    // to ($30 - $15) / 0.20 = $75 (NOT $125!).
    let rth_ms = 1_798_491_598_000_u64; // 2026-12-28 20:59:58 UTC = 15:59:58 EST (UsRth)
    let off_ms = 1_798_491_601_000_u64; // 2026-12-28 21:00:01 UTC = 16:00:01 EST (PostMarket != UsRth)
    let me_mode = PortfolioFlatRankingMode::MarginEfficiency {
        default_off_hours_imr_multiplier: 2.0,
    };
    let me_pol = PortfolioLoopPolicy {
        notional_cap_basis: PortfolioNotionalCapBasis::LegacyOneSide,
        flat_ranking_mode: me_mode,
    };
    let mut cfg_a = mk_cfg(
        "slot_a",
        VenueKind::TradeXyz,
        "xyz:NVDA",
        VenueKind::Entropy,
        "io:NVDA",
        100.0,
        false,
    );
    cfg_a.base_imr_fraction = Some(0.10);
    let mut cfg_b = mk_cfg(
        "slot_b",
        VenueKind::TradeXyz,
        "xyz:TSLA",
        VenueKind::Entropy,
        "io:TSLA",
        150.0,
        false,
    );
    cfg_b.base_imr_fraction = Some(0.10);

    let mut tele = PortfolioTelemetry::from_env("m18_p1_2", rth_ms);
    set_acct(&mut tele, "trade_xyz", 100.0, 100.0, rth_ms);
    set_acct(&mut tele, "entropy", 10_000.0, 10_000.0, rth_ms);

    let mk_paired = |kind: &'static str, qty: &str| PairStepOutcome::PairedExecuted {
        kind,
        first_leg: LegRole::Primary,
        first_leg_passive: false,
        first_filled: dec(qty),
        second_filled: dec(qty),
        orphan_unwound: Decimal::ZERO,
        residual: Decimal::ZERO,
        first_avg_px: Some(dec("100.0")),
        second_avg_px: Some(dec("100.0")),
        realized_edge_bps: Some(10.0),
        est_cycle_fee_bps: 4.0,
        est_fee_usd: 0.04,
        cash: Box::new(crate::strategy::pair_basis::PairCycleCash {
            fx_basis: "same_currency",
            unwind_avg_px: None,
            trade_cash_usd: None,
            est_fee_usd: None,
            est_net_cash_usd: None,
            entry_unwind_round_trip_usd: None,
        }),
        exec_ms: rth_ms,
    };
    // Enter slot_a ($100 * 0.10 = $10) and slot_b ($150 * 0.10 = $15) during UsRth:
    tele.record_paired_outcome_margin(
        &mk_paired("enter", "1.00"),
        100.0,
        5.0,
        me_mode,
        &cfg_a,
        rth_ms,
    );
    tele.record_paired_outcome_margin(
        &mk_paired("enter", "1.50"),
        150.0,
        5.0,
        me_mode,
        &cfg_b,
        rth_ms,
    );
    // Exit slot_a ($100 * 0.20 = $20 computed) during OffHours -> MUST clamp release to slot_a's $10!
    tele.record_paired_outcome_margin(
        &mk_paired("exit", "1.00"),
        100.0,
        5.0,
        me_mode,
        &cfg_a,
        off_ms,
    );

    let caps = PortfolioRiskCaps {
        portfolio_max_notional_usd: 1_000.0,
        max_venue_margin_util: 0.30,
        max_venue_leverage: 5.0,
    };
    let empty_sib = SiblingBudgetSnapshot {
        pending_position_confirmation: false,
        confirmed_unplanned_residual: false,
        valuation_window: Some((0, u64::MAX)),
        agg_notional: 0.0,
        primary_venue_open: 0.0,
        hedge_venue_open: 0.0,
    };
    let flat_slot = SlotValuation {
        open_notional_usd: 0.0,
        valid_window: Some((0, u64::MAX)),
    };
    // Remaining margin headroom = $30 - $15 (slot_b) = $15 -> at eff_imr=0.20 => AllowCapped($75.0)!
    match tele.resolve_entry_budget_with_policy(
        empty_sib,
        flat_slot,
        off_ms,
        125.0,
        10.0,
        ("trade_xyz", "entropy"),
        (0.0, 0.0),
        caps,
        me_pol,
        Some(0.20),
    ) {
        EntryGateDecision::AllowCapped(c) => assert!(
            (c - 75.0).abs() < 1e-6,
            "expected slot_c capped to $75.0 (protecting slot_b's $15 margin), got {c}"
        ),
        other => panic!("expected AllowCapped(75.0), got {other:?}"),
    }

    // Subcase B: Pre-reconcile exit after record_venue_account clears window MUST NOT erase slot_b!
    set_acct(&mut tele, "trade_xyz", 100.0, 90.0, off_ms); // $10 already used on exchange (e.g. slot_a)
    tele.record_paired_outcome_margin(
        &mk_paired("enter", "0.50"),
        50.0,
        5.0,
        me_mode,
        &cfg_b,
        off_ms,
    ); // +$10 -> $20 used
    tele.record_paired_outcome_margin(
        &mk_paired("exit", "1.00"),
        100.0,
        5.0,
        me_mode,
        &cfg_a,
        off_ms,
    ); // slot_a booked $0 in this window -> releases $0!
    // Used margin MUST stay $20 -> remaining $10 / 0.20 = $50.0 (NOT $100.0)!
    match tele.resolve_entry_budget_with_policy(
        empty_sib,
        flat_slot,
        off_ms,
        125.0,
        10.0,
        ("trade_xyz", "entropy"),
        (0.0, 0.0),
        caps,
        me_pol,
        Some(0.20),
    ) {
        EntryGateDecision::AllowCapped(c) => assert!(
            (c - 50.0).abs() < 1e-6,
            "pre-reconcile exit must not release unbooked margin; expected $50.0, got {c}"
        ),
        other => panic!("expected AllowCapped(50.0), got {other:?}"),
    }
}

#[tokio::test]
async fn m18_r2_p2_1_open_slot_hold_valuation_refresh_triggers_intra_sweep_rerank() {
    // Exact Carbon R7 [P2-1] Counterexample:
    // Cap=$50 (LegacyOneSide).
    // - Slot 0 holds 0.20 ($20) open position whose valuation window expired before t1!
    // - Slot 1 (flat_lo, clip=$30, +8bp net) and Slot 2 (flat_hi, clip=$30, +28bp net).
    // At t1 sweep start, stale Slot 0 causes BOTH flat slots to score None -> order=[0, 1, 2].
    // At pos=0, Slot 0 steps, refreshes its book/valuation to $100, and returns `Hold`!
    // Intra-sweep tail re-ranking detects `SlotSiblingState::changed_since` and re-ranks [1, 2] -> [2, 1],
    // so Slot 2 (+28bp) captures the $30 headroom and Slot 1 (+8bp) is blocked!
    let t0 = 1_798_470_000_000_u64;
    let t1 = t0 + 10_000; // > max_book_age_ms (5_000) so Slot 0's t0 valuation expires!
    let clock = StepClock::new(t0);
    let today = utc_day_from_ms(t0);

    let mut c0 = mk_cfg(
        "open_0",
        VenueKind::TradeXyz,
        "xyz:NVDA",
        VenueKind::Entropy,
        "io:NVDA",
        20.0,
        false,
    );
    c0.max_book_age_ms = 5_000;
    let c1 = mk_cfg(
        "flat_lo",
        VenueKind::TradeXyz,
        "xyz:AMD",
        VenueKind::Entropy,
        "io:AMD",
        30.0,
        true,
    );
    let c2 = mk_cfg(
        "flat_hi",
        VenueKind::TradeXyz,
        "xyz:PLTR",
        VenueKind::Entropy,
        "io:PLTR",
        30.0,
        true,
    );

    let p0 = mk_sim(
        c0.primary.clone(),
        500.0,
        flat_book(t0, "99.98", "100.00", "5"),
        2,
    );
    let h0 = mk_sim(
        c0.hedge.clone(),
        500.0,
        flat_book(t0, "100.30", "100.32", "5"),
        2,
    );
    let p1 = mk_sim(
        c1.primary.clone(),
        500.0,
        flat_book(t1, "99.98", "100.00", "5"),
        0,
    );
    let h1 = mk_sim(
        c1.hedge.clone(),
        500.0,
        flat_book(t1, "100.12", "100.14", "5"),
        0,
    ); // +8bp net
    let p2 = mk_sim(
        c2.primary.clone(),
        500.0,
        flat_book(t1, "99.98", "100.00", "5"),
        0,
    );
    let h2 = mk_sim(
        c2.hedge.clone(),
        500.0,
        flat_book(t1, "100.32", "100.34", "5"),
        0,
    ); // +28bp net

    let mut coords = vec![
        PairBasisCoordinator::new(c0, p0.clone(), h0.clone(), 500.0, today, None).unwrap(),
        PairBasisCoordinator::new(c1, p1, h1, 500.0, today, None).unwrap(),
        PairBasisCoordinator::new(c2, p2, h2, 500.0, today, None).unwrap(),
    ];
    // Open Slot 0 legitimately at t0 ($20 position), then advance clock to t1 so Slot 0's valuation is stale!
    let open_res = coords[0]
        .step_live_with_entry_gate(
            &clock,
            |_, _, _| None,
            None,
            |_, _| EntryGateDecision::Allow,
        )
        .await
        .expect("open slot 0");
    assert!(matches!(
        open_res,
        PairStepOutcome::PairedExecuted { kind: "enter", .. }
    ));
    assert!(coords[0].has_open_position());

    // Refresh Slot 0's venue books to flat (Hold, no exit!) at t1 while Slot 0's cached last_mid is still at t0!
    clock.set(t1);
    p0.set_book(flat_book(t1, "99.99", "100.01", "5"));
    h0.set_book(flat_book(t1, "99.99", "100.01", "5"));

    let caps = PortfolioRiskCaps {
        portfolio_max_notional_usd: 50.0,
        max_venue_margin_util: 0.90,
        max_venue_leverage: 5.0,
    };
    let tele = PortfolioTelemetry::new_shadow(&coords, caps, t1);
    let dl = DailyLossGuard::open(None, 0.50, 1_000.0, today).unwrap();
    let pass = SlotPass::new(3);
    let retry = vec![0_u64; 3];
    let mut fx = |_: &str, _: &str, _: u64| None;

    // Verify pre-sweep order places flat_lo (1) ahead of flat_hi (2) due to stale Slot 0 valuation:
    let init_b = tele.ranking_budget(
        &coords,
        &dl,
        caps,
        PortfolioNotionalCapBasis::LegacyOneSide,
        &retry,
    );
    assert_eq!(
        pass.order_with_budget(&coords, t1, &mut fx, Some(init_b)),
        vec![0, 1, 2]
    );

    let (mut fx_b, mut last_fx, mut bud_b) = (
        vec![BTreeMap::new(); 3],
        vec![None; 3],
        vec![BTreeMap::new(); 3],
    );
    let outcomes = step_portfolio_shadow_tick(
        &mut coords,
        &pass,
        &tele,
        &dl,
        caps,
        PortfolioNotionalCapBasis::LegacyOneSide,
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
        outcomes.iter().map(|(i, _)| *i).collect::<Vec<_>>(),
        vec![0, 2, 1],
        "Slot 0 Hold refreshing stale valuation MUST re-rank [1, 2] -> [2, 1]!"
    );
    assert!(matches!(outcomes[0].1, PairStepOutcome::Hold { .. }));
    assert!(matches!(
        outcomes[1].1,
        PairStepOutcome::ShadowSignal {
            action_kind: "enter_pair_ioc",
            ..
        }
    ));
    assert_eq!(
        outcomes[2].1,
        PairStepOutcome::Hold {
            reason: "portfolio_notional_cap".to_owned()
        }
    );
}
