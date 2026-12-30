//! Milestone 20 R2 regression tests closing Carbon High Round 11 Pillar 20A findings:
//! - `[P1-1]` Single-pair `commit_reconciled_accounts_equity_and_intra_state` locks
//!   `last_reconciled_equity_usd` updates and per-leg intra-window loss pruning behind one
//!   dual-authoritative monotonic `observed_at_ms` fence so partial-authoritative or stale
//!   account snapshots can never erase intra-window losses against an un-updated equity baseline.
//! - `[P1-2]` Deferred pre-step funding settlements firing inside `evaluate_tick` propagate
//!   via `SlotValuation::slot_deductions` + `ActiveSlotGateBudget` so same-tick ladder-add
//!   entries immediately see both portfolio daily-loss and isolated venue-leverage deductions.

use super::*;
use crate::daily_loss::{DailyLossGuard, utc_day_from_ms};
use crate::runtime::pair_basis_portfolio::{PortfolioLoopPolicy, PortfolioRiskCaps};
use crate::runtime::venue_port::{
    VenueAccountState, VenueKind, VenueLegFundingSample, VenueMarketSpec,
    adapters::{SimOrderOutcome, SimVenuePort},
};
use crate::strategy::basis_core::NormalizedLegBook;
use crate::strategy::kalman_basis::SessionRegime;
use crate::strategy::pair_basis::{
    OrderIdentityScope, PairBasisCoordinator, PairStepOutcome,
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

fn funding_sample(rate_bps: f64, next_ms: u64, sampled_ms: u64) -> VenueLegFundingSample {
    VenueLegFundingSample {
        rate_bps_per_period: rate_bps,
        period_ms: 3_600_000,
        next_settlement_ms: next_ms,
        sampled_at_ms: sampled_ms,
    }
}

fn mk_acct(eq: f64, pos: Decimal, obs_ms: u64, auth: bool) -> VenueAccountState {
    VenueAccountState {
        equity_usd: eq,
        available_margin_usd: eq,
        position_qty: pos,
        open_orders_count: 0,
        is_authoritative: auth,
        observed_at_ms: obs_ms,
    }
}

#[tokio::test]
async fn m20_r2_p1_1_single_pair_partial_auth_and_stale_obs_reconcile_preserve_intra_loss_breach() {
    // Exact Carbon R11 [P1-1] Counterexamples 1 & 2:
    // Single-pair starts at $1,000 ($500 Primary + $500 Hedge), 2% daily_loss_limit_pct ($20 max loss,
    // breach floor = $980). Opens Long 10.00 / Short 10.00 @ $100 ($1,000 notional).
    let settle_ms = 1_798_470_000_000_u64;
    let t_open = settle_ms - 10_000;
    let t_settle = settle_ms + 100;
    let t_rec_partial = settle_ms + 500;
    let t_rec_valid = settle_ms + 1_000;
    let t_settle2 = settle_ms + 2_000;
    let t_rec_stale = settle_ms + 2_500;
    let t_rec_final = settle_ms + 3_000;
    let today = utc_day_from_ms(t_open);

    let mut cfg = test_cfg(
        "sp_p1_1",
        spec(VenueKind::TradeXyz, "xyz:ETH"),
        spec(VenueKind::Entropy, "io:ETH"),
    );
    cfg.entry_bp = 2.0;
    cfg.exit_bp = 2.0;
    cfg.max_entry_bp = 500.0;
    cfg.clip_usd = 1_005.0;
    cfg.max_order_usd = 1_005.0;
    cfg.max_notional_usd = 4_000.0;
    cfg.max_total_notional_usd = 4_000.0;
    cfg.slippage_bps = 15.0;
    cfg.daily_loss_limit_pct = 0.02; // $20.00 breach threshold ($980 floor)

    let p = SimVenuePort::new(cfg.primary.clone(), 500.0).unwrap();
    let h = SimVenuePort::new(cfg.hedge.clone(), 500.0).unwrap();
    p.set_book(flat_book(t_open, "99.98", "100.00", "50"));
    h.set_book(flat_book(t_open, "100.30", "100.32", "50"));
    p.push_outcome(SimOrderOutcome::FillRatio(Decimal::ONE));
    h.push_outcome(SimOrderOutcome::FillRatio(Decimal::ONE));
    // Primary Long pays +150bp (-$15.00), Hedge Short pays -100bp (-$10.00) => total -$25.00!
    p.set_funding_sample(Some(funding_sample(150.0, settle_ms, t_open)));
    h.set_funding_sample(Some(funding_sample(-100.0, settle_ms, t_open)));

    let mut coord =
        PairBasisCoordinator::new(cfg, p.clone(), h.clone(), 1_000.0, today, None).unwrap();
    let entered = coord
        .step(t_open, None, SessionRegime::UsRth)
        .await
        .unwrap();
    assert!(matches!(
        entered,
        PairStepOutcome::PairedExecuted { kind: "enter", .. }
    ));
    let inv_p = coord.core().inv_primary();
    let inv_h = coord.core().inv_hedge();

    // Cross settlement: -$15.00 Primary + -$10.00 Hedge = -$25.00 -> eff_eq = $975 < $980 -> blocked!
    p.set_book(flat_book(t_settle, "99.99", "100.01", "50"));
    h.set_book(flat_book(t_settle, "100.30", "100.32", "50"));
    p.set_funding_sample(Some(funding_sample(0.0, t_settle2, t_settle)));
    h.set_funding_sample(Some(funding_sample(-100.0, t_settle2, t_settle)));
    let blocked = coord
        .step(t_settle, None, SessionRegime::UsRth)
        .await
        .unwrap();
    assert_eq!(
        blocked,
        PairStepOutcome::Hold {
            reason: "daily_loss_intra_window_breach".to_owned()
        }
    );

    // Counterexample 1: Partial-authoritative reconcile (Primary non-auth $500, Hedge auth $490).
    // Must NOT prune Hedge's -$10 loss while last_reconciled_equity_usd stays at $1,000!
    coord.commit_reconciled_accounts_equity_and_intra_state(
        &mk_acct(500.0, inv_p, t_rec_partial, false),
        &mk_acct(490.0, inv_h, t_rec_partial, true),
        t_rec_partial,
    );
    assert_eq!(
        coord.incomplete_cash_or_reserve_entry_block(t_rec_partial + 50, None),
        Some("daily_loss_intra_window_breach"),
        "partial-authoritative reconcile must NOT clear intra-window loss breach"
    );

    // Valid dual-authoritative monotonic reconcile at t_rec_valid ($485 + $500 = $985):
    // updates baseline to $985 and advances watermarks to t_rec_valid.
    coord.commit_reconciled_accounts_equity_and_intra_state(
        &mk_acct(485.0, inv_p, t_rec_valid, true),
        &mk_acct(500.0, inv_h, t_rec_valid, true),
        t_rec_valid,
    );
    assert_eq!(
        coord.incomplete_cash_or_reserve_entry_block(t_rec_valid + 10, None),
        None
    );

    // Cross second settlement at t_settle2: Hedge Short pays -$10.00 -> eff_eq = $985 - $10 = $975 < $980!
    p.set_book(flat_book(t_settle2 + 50, "99.99", "100.01", "50"));
    h.set_book(flat_book(t_settle2 + 50, "100.30", "100.32", "50"));
    p.set_funding_sample(Some(funding_sample(
        0.0,
        t_settle2 + 3_600_000,
        t_settle2 + 50,
    )));
    h.set_funding_sample(Some(funding_sample(
        0.0,
        t_settle2 + 3_600_000,
        t_settle2 + 50,
    )));
    let blocked2 = coord
        .step(t_settle2 + 50, None, SessionRegime::UsRth)
        .await
        .unwrap();
    assert_eq!(
        blocked2,
        PairStepOutcome::Hold {
            reason: "daily_loss_intra_window_breach".to_owned()
        }
    );

    // Counterexample 2: Stale Primary observed_at_ms (t_open < t_rec_valid) with old pre-loss $500
    // paired with fresh Hedge ($490 @ t_rec_stale): must NOT regress last_reconciled_equity_usd to $990
    // or prune Hedge's -$10 loss!
    coord.commit_reconciled_accounts_equity_and_intra_state(
        &mk_acct(500.0, inv_p, t_open, true),
        &mk_acct(490.0, inv_h, t_rec_stale, true),
        t_rec_stale,
    );
    assert_eq!(
        coord.incomplete_cash_or_reserve_entry_block(t_rec_stale + 50, None),
        Some("daily_loss_intra_window_breach"),
        "stale observed_at_ms must NOT regress equity or prune newer hedge loss"
    );

    // Fresh dual-authoritative monotonic reconcile with recovered equity ($498 + $498 = $996) clears cleanly.
    coord.commit_reconciled_accounts_equity_and_intra_state(
        &mk_acct(498.0, inv_p, t_rec_final, true),
        &mk_acct(498.0, inv_h, t_rec_final, true),
        t_rec_final,
    );
    assert_eq!(
        coord.incomplete_cash_or_reserve_entry_block(t_rec_final + 50, None),
        None
    );
}

#[tokio::test]
async fn m20_r2_p1_2_deferred_pre_step_funding_loss_blocks_same_tick_ladder_add_on_portfolio_and_venue_caps()
 {
    // Exact Carbon R11 [P1-2] Counterexample:
    // Slot 0 has NO SHM fast-book feed (`fast_book_max_age_ms = None`) and `max_book_age_ms = 5_000`.
    // Opens Clip #1 (Long 3.00 @ $100 = $300 open) at t_before = settle_ms - 10_000, latching +500bp
    // (-$15.00 adverse funding on trade_xyz at settle_ms).
    // Next tick is t_after = settle_ms + 1_000 (11s later > 5s last_mid window):
    // pre-step funding observation DEFERS booking (`marks = [None, None]`), then `evaluate_tick`
    // fetches fresh books and books -$15.00 BEFORE emitting ladder-add Clip #2 ($100).
    let settle_ms = 1_798_470_000_000_u64;
    let t_before = settle_ms - 10_000;
    let t_after = settle_ms + 1_000;
    let today = utc_day_from_ms(t_before);
    let scope = OrderIdentityScope::portfolio("m20_r2_p1_2");

    let build_open_slot = || async {
        let mut cfg = test_cfg(
            "s0_deferred",
            spec(VenueKind::TradeXyz, "xyz:NVDA"),
            spec(VenueKind::Lighter, "NVDA"),
        );
        cfg.entry_bp = 2.0;
        cfg.exit_bp = 2.0;
        cfg.max_entry_bp = 500.0;
        cfg.clip_usd = 301.0;
        cfg.max_order_usd = 301.0;
        cfg.max_notional_usd = 600.0;
        cfg.max_total_notional_usd = 600.0;
        cfg.slippage_bps = 15.0;
        cfg.max_book_age_ms = 5_000;
        cfg.dry_run = false;

        // Explicitly NO fast-book feed -> observe_pre_step_funding_settlements relies on last_mid,
        // which is stale after 11s (> 5s), forcing deferral into evaluate_tick!
        let p = SimVenuePort::new(cfg.primary.clone(), 270.0).unwrap();
        let h = SimVenuePort::new(cfg.hedge.clone(), 500.0).unwrap();
        p.set_book(flat_book(t_before, "99.98", "100.00", "20"));
        h.set_book(flat_book(t_before, "100.30", "100.32", "20"));
        p.push_outcome(SimOrderOutcome::FillRatio(Decimal::ONE));
        h.push_outcome(SimOrderOutcome::FillRatio(Decimal::ONE));
        p.set_funding_sample(Some(funding_sample(500.0, settle_ms, t_before))); // -$15.00 on +3.00 @ $100
        h.set_funding_sample(Some(funding_sample(0.0, settle_ms, t_before)));

        let mut c = PairBasisCoordinator::new_for_portfolio(
            cfg,
            p.clone(),
            h.clone(),
            770.0,
            today,
            None,
            scope,
        )
        .unwrap();
        let out = c.step(t_before, None, SessionRegime::UsRth).await.unwrap();
        assert!(matches!(
            out,
            PairStepOutcome::PairedExecuted { kind: "enter", .. }
        ));
        assert_eq!(c.core().inv_primary(), dec("3.00"));

        // Reconfigure Clip #2 to $100 with $90 min notional (dry_run=true for shadow sweep test),
        // and advance books to t_after with wide entry spread (+30bp) so BasisCore emits ladder-add!
        p.set_book(flat_book(t_after, "99.98", "100.00", "20"));
        h.set_book(flat_book(t_after, "100.30", "100.32", "20"));
        p.set_funding_sample(Some(funding_sample(0.0, settle_ms + 3_600_000, t_after)));
        h.set_funding_sample(Some(funding_sample(0.0, settle_ms + 3_600_000, t_after)));
        p.push_outcome(SimOrderOutcome::FillRatio(Decimal::ONE));
        h.push_outcome(SimOrderOutcome::FillRatio(Decimal::ONE));
        c
    };

    // Subcase A: Deferred -$15.00 funding breaches portfolio daily-loss ($500 * 1% = $5.00 max loss)
    // on the EXACT same tick -> ladder-add MUST be blocked with "portfolio_daily_loss_halt"!
    let mut coords_a = vec![build_open_slot().await];
    let mut tele_a = PortfolioTelemetry::from_env("m20_r2_dl", t_before);
    tele_a.record_venue_account("trade_xyz", &mk_acct(250.0, Decimal::ZERO, t_before, true));
    tele_a.record_venue_account("lighter", &mk_acct(250.0, Decimal::ZERO, t_before, true));
    let dl_a = DailyLossGuard::open(None, 0.01, 500.0, today).unwrap(); // $5.00 max drawdown ($495 floor)
    let caps_a = PortfolioRiskCaps {
        portfolio_max_notional_usd: 2_000.0,
        max_venue_margin_util: 0.95,
        max_venue_leverage: 10.0,
    };
    let clock = StepClock::new(t_after);
    let pass = SlotPass::new(1);
    let retry = vec![0_u64];
    let (mut fx_b, mut last_fx, mut bud_b) =
        (vec![BTreeMap::new()], vec![None], vec![BTreeMap::new()]);
    let mut fx = |_: &str, _: &str, _: u64| None;

    let outs_a = step_portfolio_shadow_tick_with_policy(
        &mut coords_a,
        &pass,
        &tele_a,
        &dl_a,
        caps_a,
        PortfolioLoopPolicy::default(),
        &retry,
        &clock,
        &mut fx,
        &mut fx_b,
        &mut last_fx,
        &mut bud_b,
    )
    .await
    .expect("subcase A tick");
    assert_eq!(
        outs_a[0].1,
        PairStepOutcome::Hold {
            reason: "portfolio_daily_loss_halt".to_owned()
        },
        "deferred funding loss must block same-tick ladder-add via portfolio_daily_loss_halt, got {:?}",
        outs_a[0].1
    );
    // +3.00 @ $99.99 mid * 500bp = $14.9985 adverse funding outflow!
    assert!(
        (coords_a[0].metrics().est_intra_window_funding_loss_usd - 14.9985).abs() < 1e-6,
        "expected $14.9985 funding outflow, got {}",
        coords_a[0].metrics().est_intra_window_funding_loss_usd
    );

    // Subcase B: Ample daily-loss (50%), tight trade_xyz leverage ($270 equity * 1.5 = $405 pre-funding
    // => $105 headroom >= $100 clip; post-funding ($270 - $15) * 1.5 - $300 = $82.50 headroom!):
    // Downsized clip on same tick must fill ONLY <= $82.50 (<= 0.82 lots, NOT full 3.00 lots)!
    let mut coords_b = vec![build_open_slot().await];
    let mut tele_b = PortfolioTelemetry::from_env("m20_r2_lev", t_before);
    tele_b.record_venue_account("trade_xyz", &mk_acct(270.0, Decimal::ZERO, t_before, true));
    tele_b.record_venue_account("lighter", &mk_acct(500.0, Decimal::ZERO, t_before, true));
    let dl_b = DailyLossGuard::open(None, 0.50, 770.0, today).unwrap();
    let caps_b = PortfolioRiskCaps {
        portfolio_max_notional_usd: 2_000.0,
        max_venue_margin_util: 0.95,
        max_venue_leverage: 1.5,
    };
    let (mut fx_b2, mut last_fx2, mut bud_b2) =
        (vec![BTreeMap::new()], vec![None], vec![BTreeMap::new()]);
    let outs_b = step_portfolio_shadow_tick_with_policy(
        &mut coords_b,
        &pass,
        &tele_b,
        &dl_b,
        caps_b,
        PortfolioLoopPolicy::default(),
        &retry,
        &clock,
        &mut fx,
        &mut fx_b2,
        &mut last_fx2,
        &mut bud_b2,
    )
    .await
    .expect("subcase B tick");
    match outs_b[0].1 {
        PairStepOutcome::PairedExecuted {
            kind: "enter",
            first_filled,
            ..
        } => {
            assert!(
                first_filled <= dec("0.83"),
                "same-tick ladder-add must be downsized to <= $82.50 (<= 0.83 lots) after -$15 deferred funding, got {first_filled}"
            );
            assert!(
                first_filled >= dec("0.75"),
                "expected downsized fill near 0.82 lots, got {first_filled}"
            );
        }
        ref other => panic!("expected downsized ladder-add enter <= 0.83 lots, got {other:?}"),
    }
}
