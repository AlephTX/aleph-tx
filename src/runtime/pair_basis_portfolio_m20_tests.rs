//! Milestone 20 Pillar 20A regression tests: Live & Shadow per-leg intra-window funding
//! settlement boundary tracking, isolated venue equity deduction, capped hedged portfolio
//! netting, cross-stablecoin FX mark scaling, single-pair daily-loss enforcement (exits
//! exempt), and pre-step sweep re-ranking with automatic reconcile expiry.

use super::*;
use crate::daily_loss::{DailyLossGuard, utc_day_from_ms};
use crate::runtime::pair_basis_portfolio::{PortfolioLoopPolicy, PortfolioRiskCaps};
use crate::runtime::venue_port::{
    LegRole, VenueAccountState, VenueKind, VenueLegFundingSample, VenueMarketSpec,
    adapters::{SimOrderOutcome, SimVenuePort},
};
use crate::strategy::basis_core::NormalizedLegBook;
use crate::strategy::kalman_basis::SessionRegime;
use crate::strategy::pair_basis::{
    EntryGateDecision, FxQuote, OrderIdentityScope, PairBasisConfig, PairBasisCoordinator,
    PairStepOutcome,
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

fn spec(venue: VenueKind, market: &str, ccy: &str) -> VenueMarketSpec {
    let mut s = test_spec(venue, market);
    s.settlement_currency = Some(ccy.to_owned());
    s.taker_fee_bps = 0.0;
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
    p: (VenueKind, &str, &str),
    h: (VenueKind, &str, &str),
    clip_usd: f64,
    dry_run: bool,
) -> PairBasisConfig {
    let mut cfg = test_cfg(pair_id, spec(p.0, p.1, p.2), spec(h.0, h.1, h.2));
    cfg.entry_bp = 2.0;
    cfg.exit_bp = 2.0;
    cfg.max_entry_bp = 500.0;
    cfg.clip_usd = clip_usd;
    cfg.max_order_usd = clip_usd;
    cfg.max_notional_usd = clip_usd * 4.0;
    cfg.max_total_notional_usd = clip_usd * 4.0;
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

fn set_acct(tele: &mut PortfolioTelemetry, venue: &'static str, eq: f64, avail: f64, obs_ms: u64) {
    tele.record_venue_account(
        venue,
        &VenueAccountState {
            equity_usd: eq,
            available_margin_usd: avail,
            position_qty: Decimal::ZERO,
            open_orders_count: 0,
            is_authoritative: true,
            observed_at_ms: obs_ms,
        },
    );
}

fn funding_sample(rate_bps: f64, next_ms: u64, sampled_ms: u64) -> VenueLegFundingSample {
    VenueLegFundingSample {
        rate_bps_per_period: rate_bps,
        period_ms: 3_600_000,
        next_settlement_ms: next_ms,
        sampled_at_ms: sampled_ms,
    }
}

#[tokio::test]
async fn m20_p20a_open_leg_adverse_funding_deducts_venue_cap_and_expires_on_reconcile() {
    let settle_ms = 1_798_470_000_000_u64;
    let t_before = settle_ms - 30_000;
    let t_after = settle_ms + 1_000;
    let t_after2 = settle_ms + 2_000;
    let today = utc_day_from_ms(t_before);
    let scope = OrderIdentityScope::portfolio("m20_p20a_cap");

    // Slot 0 opens Long 2.00 @ $100 on trade_xyz / Short 2.00 @ $100.30 on lighter ($200 open).
    let cfg0 = mk_cfg(
        "s0_xyz_lt",
        (VenueKind::TradeXyz, "xyz:NVDA", "USDC"),
        (VenueKind::Lighter, "NVDA", "USDC"),
        201.0,
        false,
    );
    let p0 = mk_sim(
        cfg0.primary.clone(),
        200.0,
        flat_book(t_before, "99.98", "100.00", "10"),
        4,
    );
    let h0 = mk_sim(
        cfg0.hedge.clone(),
        500.0,
        flat_book(t_before, "100.30", "100.32", "10"),
        4,
    );
    p0.set_funding_sample(Some(funding_sample(500.0, settle_ms, t_before))); // +500bp adverse on Long!
    h0.set_funding_sample(Some(funding_sample(0.0, settle_ms, t_before)));
    let mut c0 = PairBasisCoordinator::new_for_portfolio(
        cfg0,
        p0.clone(),
        h0.clone(),
        700.0,
        today,
        None,
        scope,
    )
    .unwrap();

    // Flat Slot 1 sharing trade_xyz (verifies flat crossing books $0 and later entry sees deduction).
    let cfg1 = mk_cfg(
        "s1_xyz_lt",
        (VenueKind::TradeXyz, "xyz:AAPL", "USDC"),
        (VenueKind::Lighter, "AAPL", "USDC"),
        100.0,
        true,
    );
    let p1 = mk_sim(
        cfg1.primary.clone(),
        200.0,
        flat_book(t_before, "99.98", "100.00", "10"),
        2,
    );
    let h1 = mk_sim(
        cfg1.hedge.clone(),
        500.0,
        flat_book(t_before, "100.00", "100.02", "10"),
        2,
    );
    p1.set_funding_sample(Some(funding_sample(500.0, settle_ms, t_before)));
    h1.set_funding_sample(Some(funding_sample(0.0, settle_ms, t_before)));
    let mut c1 = PairBasisCoordinator::new_for_portfolio(
        cfg1,
        p1.clone(),
        h1.clone(),
        700.0,
        today,
        None,
        scope,
    )
    .unwrap();

    // Before settlement: Slot 0 opens Long 2.00 on trade_xyz & latches settle_ms; Slot 1 stays flat & latches.
    let out0 = c0
        .step(t_before, None, SessionRegime::UsRth)
        .await
        .expect("slot 0 enter");
    assert!(matches!(
        out0,
        PairStepOutcome::PairedExecuted { kind: "enter", .. }
    ));
    let _ = c1
        .step(t_before, None, SessionRegime::UsRth)
        .await
        .expect("slot 1 flat tick");

    // Cross settlement at t_after: books flat so Slot 0 holds +2.00 while crossing settle_ms!
    // Long +2.00 @ $100.00 * 500bp = -$10.00 funding outflow on trade_xyz!
    p0.set_book(flat_book(t_after, "99.99", "100.01", "10"));
    h0.set_book(flat_book(t_after, "99.99", "100.01", "10"));
    p0.set_funding_sample(Some(funding_sample(10.0, settle_ms + 3_600_000, t_after)));
    h0.set_funding_sample(Some(funding_sample(0.0, settle_ms + 3_600_000, t_after)));
    p1.set_book(flat_book(t_after, "99.99", "100.01", "10"));
    h1.set_book(flat_book(t_after, "99.99", "100.01", "10"));
    p1.set_funding_sample(Some(funding_sample(10.0, settle_ms + 3_600_000, t_after)));
    let _ = c0
        .step(t_after, None, SessionRegime::UsRth)
        .await
        .expect("slot 0 post-settle");
    let _ = c1
        .step(t_after, None, SessionRegime::UsRth)
        .await
        .expect("slot 1 post-settle flat");

    assert_eq!(c0.metrics().intra_window_funding_settlements, 2);
    assert!(
        (c0.metrics().est_intra_window_funding_loss_usd - 10.0).abs() < 1e-6,
        "expected $10.00 funding outflow, got {}",
        c0.metrics().est_intra_window_funding_loss_usd
    );
    // Flat Slot 1 must book ZERO funding loss across the boundary!
    assert_eq!(c1.metrics().intra_window_funding_settlements, 0);
    assert_eq!(c1.metrics().est_intra_window_funding_loss_usd, 0.0);

    // Repeat tick at t_after2: must NOT double-book settle_ms!
    p0.set_book(flat_book(t_after2, "99.99", "100.01", "10"));
    h0.set_book(flat_book(t_after2, "99.99", "100.01", "10"));
    let _ = c0
        .step(t_after2, None, SessionRegime::UsRth)
        .await
        .expect("slot 0 repeat tick");
    assert_eq!(c0.metrics().intra_window_funding_settlements, 2);
    assert!((c0.metrics().est_intra_window_funding_loss_usd - 10.0).abs() < 1e-6);

    // Isolated venue headroom check: trade_xyz has equity=$200, max_lev=1.5 => $300 raw cap,
    // minus $200 open = $100 without funding deduction, vs ($200 - $10) * 1.5 - $200 = $85 with funding!
    let coords = vec![c0, c1];
    let mut tele = PortfolioTelemetry::from_env("m20_cap", t_before);
    set_acct(&mut tele, "trade_xyz", 200.0, 200.0, t_before);
    set_acct(&mut tele, "lighter", 500.0, 500.0, t_before);
    let caps = PortfolioRiskCaps {
        portfolio_max_notional_usd: 1_000.0,
        max_venue_margin_util: 0.90,
        max_venue_leverage: 1.5,
    };
    let siblings = SiblingBudgetSnapshot::capture(&coords, 1, "trade_xyz", "lighter");
    let ded = tele.venue_equity_deductions_for_pair(&coords, "trade_xyz", "lighter");
    assert!((ded.0 - 10.0).abs() < 1e-6);
    assert_eq!(ded.1, 0.0);
    let dec_downsized = tele.resolve_entry_budget_with_policy_and_deductions(
        siblings,
        coords[1].slot_valuation(),
        t_after2,
        100.0,
        50.0,
        ("trade_xyz", "lighter"),
        (0.0, 0.0),
        ded,
        caps,
        PortfolioLoopPolicy::default(),
        None,
    );
    match dec_downsized {
        EntryGateDecision::AllowCapped(c) => {
            assert!((c - 85.0).abs() < 1e-4, "expected $85, got {c}")
        }
        other => panic!("expected AllowCapped(85.0), got {other:?}"),
    }
    let dec_blocked = tele.resolve_entry_budget_with_policy_and_deductions(
        siblings,
        coords[1].slot_valuation(),
        t_after2,
        100.0,
        90.0,
        ("trade_xyz", "lighter"),
        (0.0, 0.0),
        ded,
        caps,
        PortfolioLoopPolicy::default(),
        None,
    );
    assert_eq!(
        dec_blocked,
        EntryGateDecision::Block("portfolio_notional_cap")
    );

    // Once trade_xyz REST account poll arrives at obs_ms >= settle_ms, the intra-window deduction expires!
    set_acct(&mut tele, "trade_xyz", 200.0, 200.0, t_after);
    let ded_after = tele.venue_equity_deductions_for_pair(&coords, "trade_xyz", "lighter");
    assert_eq!(
        ded_after.0, 0.0,
        "reconciled venue poll must expire funding deduction"
    );
    let dec_recovered = tele.resolve_entry_budget_with_policy_and_deductions(
        siblings,
        coords[1].slot_valuation(),
        t_after2,
        100.0,
        90.0,
        ("trade_xyz", "lighter"),
        (0.0, 0.0),
        ded_after,
        caps,
        PortfolioLoopPolicy::default(),
        None,
    );
    assert_eq!(dec_recovered, EntryGateDecision::Allow);
}

#[tokio::test]
async fn m20_p20a_hedged_sync_funding_prevents_false_daily_loss_halt_and_caps_surplus() {
    let settle_ms = 1_798_470_000_000_u64;
    let t_before = settle_ms - 10_000;
    let t_mid = settle_ms + 100;
    let t_after = settle_ms + 600;
    let today = utc_day_from_ms(t_before);
    let scope = OrderIdentityScope::portfolio("m20_hedged_sync");

    // Part A: Sync hedged funding across 500ms clock skew (within 5_000ms sync_tol_ms):
    // Primary Long +10 @ $100 pays +200bp (-$20.00); Hedge Short -10 @ $100 receives +180bp (+$18.00).
    // Isolated Primary deduction = $20.00; Isolated Hedge deduction = $0.00;
    // Portfolio DailyLossGuard net drawdown = $2.00 (below $10.00 limit => NO false halt!).
    let cfg = mk_cfg(
        "hedged_sync",
        (VenueKind::TradeXyz, "xyz:ETH", "USDC"),
        (VenueKind::Entropy, "io:ETH", "USDC"),
        1_005.0,
        false,
    );
    let p = mk_sim(
        cfg.primary.clone(),
        500.0,
        flat_book(t_before, "99.98", "100.00", "20"),
        4,
    );
    let h = mk_sim(
        cfg.hedge.clone(),
        500.0,
        flat_book(t_before, "100.30", "100.32", "20"),
        4,
    );
    p.set_funding_sample(Some(funding_sample(200.0, settle_ms, t_before)));
    h.set_funding_sample(Some(funding_sample(180.0, settle_ms + 500, t_before)));
    let mut c = PairBasisCoordinator::new_for_portfolio(
        cfg.clone(),
        p.clone(),
        h.clone(),
        1_000.0,
        today,
        None,
        scope,
    )
    .unwrap();
    let entered = c.step(t_before, None, SessionRegime::UsRth).await.unwrap();
    assert!(matches!(
        entered,
        PairStepOutcome::PairedExecuted { kind: "enter", .. }
    ));

    // Tick 1 (t_mid = settle_ms + 100): ONLY Primary crossed (-$20.00 booked).
    p.set_book(flat_book(t_mid, "99.99", "100.01", "20"));
    h.set_book(flat_book(t_mid, "99.99", "100.01", "20"));
    p.set_funding_sample(Some(funding_sample(0.0, settle_ms + 3_600_000, t_mid)));
    let _ = c.step(t_mid, None, SessionRegime::UsRth).await.unwrap();
    assert!((c.unreconciled_venue_equity_deduction_usd("trade_xyz", 0) - 20.0).abs() < 0.05);
    assert!((c.unreconciled_slot_realized_loss_usd(0, 0) - 20.0).abs() < 0.05);

    // Tick 2 (t_after = settle_ms + 600): Hedge crosses (+$18.00 within sync_tol_ms=5_000ms) -> pairs!
    p.set_book(flat_book(t_after, "99.99", "100.01", "20"));
    h.set_book(flat_book(t_after, "99.99", "100.01", "20"));
    h.set_funding_sample(Some(funding_sample(0.0, settle_ms + 3_600_500, t_after)));
    let _ = c.step(t_after, None, SessionRegime::UsRth).await.unwrap();
    assert!(
        (c.unreconciled_venue_equity_deduction_usd("trade_xyz", 0) - 20.0).abs() < 0.05,
        "isolated venue cap stays strictly loss-only"
    );
    assert_eq!(c.unreconciled_venue_equity_deduction_usd("entropy", 0), 0.0);
    let net_loss = c.unreconciled_slot_realized_loss_usd(0, 0);
    assert!(
        (net_loss - 2.0).abs() < 0.05,
        "paired sync funding must net to $2.00 drawdown, got {net_loss}"
    );
    let mut tele = PortfolioTelemetry::from_env("m20_sync", t_before);
    set_acct(&mut tele, "trade_xyz", 500.0, 500.0, t_before);
    set_acct(&mut tele, "entropy", 500.0, 500.0, t_before);
    let dl = DailyLossGuard::open(None, 0.01, 1_000.0, today).unwrap(); // $10.00 max loss
    let eff_eq = tele.effective_equity_usd(&[c]);
    assert!(
        !dl.would_breach(eff_eq, today),
        "eff_eq={eff_eq} must NOT false-halt"
    );

    // Part B: Unverified positive surplus cap! Primary pays -$20.00 (+200bp), Hedge receives +$35.00 (+350bp).
    // Hedge portfolio credit MUST be capped at +$20.00 (net $0.00, NOT +$15.00 surplus), so a
    // subsequent real -$12.00 single-leg loss STILL trips the $10.00 daily loss guard!
    let p2 = mk_sim(
        cfg.primary.clone(),
        500.0,
        flat_book(t_before, "99.98", "100.00", "20"),
        4,
    );
    let h2 = mk_sim(
        cfg.hedge.clone(),
        500.0,
        flat_book(t_before, "100.30", "100.32", "20"),
        4,
    );
    p2.set_funding_sample(Some(funding_sample(200.0, settle_ms, t_before)));
    h2.set_funding_sample(Some(funding_sample(350.0, settle_ms, t_before)));
    let mut c2 = PairBasisCoordinator::new_for_portfolio(
        cfg,
        p2.clone(),
        h2.clone(),
        1_000.0,
        today,
        None,
        scope,
    )
    .unwrap();
    let _ = c2.step(t_before, None, SessionRegime::UsRth).await.unwrap();
    p2.set_book(flat_book(t_after, "99.99", "100.01", "20"));
    h2.set_book(flat_book(t_after, "99.99", "100.01", "20"));
    p2.set_funding_sample(Some(funding_sample(0.0, settle_ms + 3_600_000, t_after)));
    h2.set_funding_sample(Some(funding_sample(0.0, settle_ms + 3_600_000, t_after)));
    let _ = c2.step(t_after, None, SessionRegime::UsRth).await.unwrap();
    assert_eq!(c2.unreconciled_slot_realized_loss_usd(0, 0), 0.0);

    // Now simulate a real -$12.00 loss on Primary at t_after + 500ms (e.g. second adverse settlement):
    p2.set_funding_sample(Some(funding_sample(120.0, t_after + 1_000, t_after)));
    h2.set_funding_sample(Some(funding_sample(0.0, t_after + 3_600_000, t_after)));
    p2.set_book(flat_book(t_after + 200, "99.99", "100.01", "20"));
    h2.set_book(flat_book(t_after + 200, "99.99", "100.01", "20"));
    let _ = c2
        .step(t_after + 200, None, SessionRegime::UsRth)
        .await
        .unwrap();
    p2.set_book(flat_book(t_after + 1_100, "99.99", "100.01", "20"));
    h2.set_book(flat_book(t_after + 1_100, "99.99", "100.01", "20"));
    let _ = c2
        .step(t_after + 1_100, None, SessionRegime::UsRth)
        .await
        .unwrap();
    let loss_after = c2.unreconciled_slot_realized_loss_usd(0, 0);
    assert!(
        (loss_after - 12.0).abs() < 0.05,
        "unverified funding surplus must NOT mask subsequent -$12 loss: got {loss_after}"
    );
    let eff_eq2 = tele.effective_equity_usd(&[c2]);
    assert!(
        dl.would_breach(eff_eq2, today),
        "eff_eq2={eff_eq2} must breach $10 limit"
    );
}

#[tokio::test]
async fn m20_p20a_single_pair_cross_fx_funding_blocks_entry_exempts_exit_and_clears_on_reconcile() {
    let settle_ms = 1_798_470_000_000_u64;
    let t_before = settle_ms - 10_000;
    let t_after = settle_ms + 1_000;
    let t_exit = settle_ms + 2_000;
    let today = utc_day_from_ms(t_before);

    // Cross-stablecoin USDG (0.9980 USD, 20bp depeg <= 30bp cap) vs USDC (1.00 USD): single-pair 1% ($10) limit.
    let mut cfg = mk_cfg(
        "single_fx_funding",
        (VenueKind::Arcus, "NVDA-USDG", "USDG"),
        (VenueKind::TradeXyz, "xyz:NVDA", "USDC"),
        1_005.0,
        false,
    );
    cfg.daily_loss_limit_pct = 0.01;
    cfg.cross_stablecoin_max_depeg_bps = 30.0;
    let fx = |ts| Some(FxQuote::new(0.9980, 1.00, ts));
    // Raw primary $100.00 * 0.9980 = $99.80 USD vs hedge $100.10 USD (~+30bp long primary entry!).
    let p = mk_sim(
        cfg.primary.clone(),
        500.0,
        flat_book(t_before, "99.98", "100.00", "20"),
        6,
    );
    let h = mk_sim(
        cfg.hedge.clone(),
        500.0,
        flat_book(t_before, "100.10", "100.12", "20"),
        6,
    );
    p.set_funding_sample(Some(funding_sample(150.0, settle_ms, t_before))); // +150bp on Long USDG
    h.set_funding_sample(Some(funding_sample(0.0, settle_ms, t_before)));
    let mut c = PairBasisCoordinator::new(cfg, p.clone(), h.clone(), 1_000.0, today, None).unwrap();

    // Open Long ~10.00 units.
    let out = c
        .step(t_before, fx(t_before), SessionRegime::UsRth)
        .await
        .unwrap();
    assert!(matches!(
        out,
        PairStepOutcome::PairedExecuted { kind: "enter", .. }
    ));
    let inv_p = c.core().inv_primary();
    assert!(inv_p > Decimal::ZERO);

    // Cross settlement at t_after: Primary mark = $100.00 * 0.9980 = $99.80 USD -> loss = inv_p * 99.80 * 150bp (~$14.97 > $10 limit!).
    p.set_book(flat_book(t_after, "99.99", "100.01", "20"));
    h.set_book(flat_book(t_after, "100.10", "100.12", "20")); // wide entry spread, would ladder-add if unblocked!
    p.set_funding_sample(Some(funding_sample(0.0, settle_ms + 3_600_000, t_after)));
    h.set_funding_sample(Some(funding_sample(0.0, settle_ms + 3_600_000, t_after)));
    let hold_after = c
        .step(t_after, fx(t_after), SessionRegime::UsRth)
        .await
        .unwrap();
    let expected_loss = inv_p.to_string().parse::<f64>().unwrap() * 100.0 * 0.9980 * 0.015;
    assert!(
        (c.metrics().est_intra_window_funding_loss_usd - expected_loss).abs() < 0.005,
        "FX-scaled funding loss expected ~{expected_loss}, got {}",
        c.metrics().est_intra_window_funding_loss_usd
    );
    assert_eq!(
        hold_after,
        PairStepOutcome::Hold {
            reason: "daily_loss_intra_window_breach".to_owned()
        },
        "single-pair funding loss exceeding daily_loss_limit_pct must block new entries"
    );

    // Exits MUST remain 100% exempt even while daily_loss_intra_window_breach is active!
    // Primary $100.50 * 0.9980 = $100.299 > Hedge ask $100.02 -> clean exit!
    p.set_book(flat_book(t_exit, "100.50", "100.52", "20"));
    h.set_book(flat_book(t_exit, "100.00", "100.02", "20"));
    let exit_out = c
        .step(t_exit, fx(t_exit), SessionRegime::UsRth)
        .await
        .unwrap();
    assert!(
        matches!(
            exit_out,
            PairStepOutcome::PairedExecuted { kind: "exit", .. }
        ),
        "risk-reducing exit must stay 100% exempt, got {exit_out:?}"
    );

    // Reconcile clears intra-window funding state at obs_ms > settle_ms!
    c.clear_reconciled_leg_intra_state(LegRole::Primary, t_exit);
    c.clear_reconciled_leg_intra_state(LegRole::Hedge, t_exit);
    assert!(
        c.incomplete_cash_or_reserve_entry_block(t_exit, None)
            .is_none()
    );
}

#[tokio::test]
async fn m20_p20a_shadow_sweep_pre_step_funding_deduction_blocks_affected_venue_only() {
    let settle_ms = 1_798_470_000_000_u64;
    let t_before = settle_ms - 1_000;
    let t_after = settle_ms + 1_000;
    let clock = StepClock::new(t_before);
    let today = utc_day_from_ms(t_before);
    let scope = OrderIdentityScope::portfolio("m20_shadow_sweep");

    // Slot 0: open Long 2.00 on trade_xyz ($200 open) / Short 2.00 on lighter.
    let cfg0 = mk_cfg(
        "s0_open",
        (VenueKind::TradeXyz, "xyz:NVDA", "USDC"),
        (VenueKind::Lighter, "NVDA", "USDC"),
        201.0,
        false,
    );
    let p0 = mk_sim(
        cfg0.primary.clone(),
        200.0,
        flat_book(t_before, "99.98", "100.00", "10"),
        4,
    );
    let h0 = mk_sim(
        cfg0.hedge.clone(),
        500.0,
        flat_book(t_before, "100.30", "100.32", "10"),
        4,
    );
    p0.set_funding_sample(Some(funding_sample(500.0, settle_ms, t_before))); // -$10.00 at settle_ms!
    h0.set_funding_sample(Some(funding_sample(0.0, settle_ms, t_before)));
    let mut c0 = PairBasisCoordinator::new_for_portfolio(
        cfg0,
        p0.clone(),
        h0.clone(),
        700.0,
        today,
        None,
        scope,
    )
    .unwrap();
    let _ = c0.step(t_before, None, SessionRegime::UsRth).await.unwrap();

    // Slot 1: flat on trade_xyz <-> lighter, clip=$100, min=$90 -> blocked once trade_xyz loses $10!
    let mut cfg1 = mk_cfg(
        "s1_affected",
        (VenueKind::TradeXyz, "xyz:AAPL", "USDC"),
        (VenueKind::Lighter, "AAPL", "USDC"),
        100.0,
        true,
    );
    cfg1.primary.min_order_notional_usd = 90.0;
    let p1 = mk_sim(
        cfg1.primary.clone(),
        200.0,
        flat_book(t_after, "99.98", "100.00", "10"),
        2,
    );
    let h1 = mk_sim(
        cfg1.hedge.clone(),
        500.0,
        flat_book(t_after, "100.25", "100.27", "10"),
        2,
    );
    let c1 =
        PairBasisCoordinator::new_for_portfolio(cfg1, p1, h1, 700.0, today, None, scope).unwrap();

    // Slot 2: flat on disjoint arcus <-> entropy, clip=$100 -> completely unaffected!
    let cfg2 = mk_cfg(
        "s2_disjoint",
        (VenueKind::Arcus, "MSFT-USDC", "USDC"),
        (VenueKind::Entropy, "io:MSFT", "USDC"),
        100.0,
        true,
    );
    let p2 = mk_sim(
        cfg2.primary.clone(),
        500.0,
        flat_book(t_after, "99.98", "100.00", "10"),
        2,
    );
    let h2 = mk_sim(
        cfg2.hedge.clone(),
        500.0,
        flat_book(t_after, "100.20", "100.22", "10"),
        2,
    );
    let c2 =
        PairBasisCoordinator::new_for_portfolio(cfg2, p2, h2, 1_000.0, today, None, scope).unwrap();

    // Advance clock past settlement boundary; put Slot 0 on retry backoff so ONLY sweep-top
    // `observe_portfolio_funding_settlements` catches Slot 0's boundary crossing before ranking!
    clock.set(t_after);
    p0.set_book(flat_book(t_after, "99.99", "100.01", "10"));
    h0.set_book(flat_book(t_after, "99.99", "100.01", "10"));
    p0.set_funding_sample(Some(funding_sample(0.0, settle_ms + 3_600_000, t_after)));
    h0.set_funding_sample(Some(funding_sample(0.0, settle_ms + 3_600_000, t_after)));

    let mut coords = vec![c0, c1, c2];
    let mut tele = PortfolioTelemetry::from_env("m20_shadow", t_before);
    set_acct(&mut tele, "trade_xyz", 200.0, 200.0, t_before);
    set_acct(&mut tele, "lighter", 500.0, 500.0, t_before);
    set_acct(&mut tele, "arcus", 500.0, 500.0, t_before);
    set_acct(&mut tele, "entropy", 500.0, 500.0, t_before);
    let dl = DailyLossGuard::open(None, 0.50, 1_700.0, today).unwrap();
    let caps = PortfolioRiskCaps {
        portfolio_max_notional_usd: 1_000.0,
        max_venue_margin_util: 0.90,
        max_venue_leverage: 1.5,
    };
    let pass = SlotPass::new(3);
    // Slot 0 is on retry cooldown until t_after + 5_000!
    let retry = vec![t_after + 5_000, 0, 0];
    let (mut fx_b, mut last_fx, mut bud_b) = (
        vec![BTreeMap::new(); 3],
        vec![None; 3],
        vec![BTreeMap::new(); 3],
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
    .expect("shadow sweep");

    // Slot 1 (trade_xyz) MUST be blocked by trade_xyz's funding deduction even though Slot 0 was on cooldown!
    let out1 = outcomes
        .iter()
        .find(|(i, _)| *i == 1)
        .map(|(_, o)| o)
        .unwrap();
    assert_eq!(
        out1,
        &PairStepOutcome::Hold {
            reason: "portfolio_notional_cap".to_owned()
        },
        "affected venue slot 1 must be blocked by slot 0 funding deduction, got {out1:?}"
    );
    // Slot 2 (disjoint arcus <-> entropy) MUST still emit ShadowSignal cleanly!
    let out2 = outcomes
        .iter()
        .find(|(i, _)| *i == 2)
        .map(|(_, o)| o)
        .unwrap();
    assert!(
        matches!(
            out2,
            PairStepOutcome::ShadowSignal {
                action_kind: "enter_pair_ioc",
                ..
            }
        ),
        "disjoint slot 2 must execute cleanly, got {out2:?}"
    );
}
