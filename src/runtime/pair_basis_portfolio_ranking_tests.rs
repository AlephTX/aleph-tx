use super::*;
use crate::daily_loss::{DailyLossGuard, utc_day_from_ms};
use crate::runtime::pair_basis_portfolio::PortfolioRiskCaps;
use crate::runtime::pair_basis_portfolio::config::PortfolioNotionalCapBasis;
use crate::runtime::pair_basis_portfolio::telemetry::{
    PortfolioTelemetry, prioritize_slot_indices,
};
use crate::runtime::venue_port::adapters::SimVenuePort;
use crate::runtime::venue_port::{VenueAccountState, VenueKind, VenueMarketSpec};
use crate::strategy::basis_core::NormalizedLegBook;
use crate::strategy::pair_basis::test_support::{dec, fx_one, test_cfg, test_spec};
use crate::strategy::pair_basis::{PairBasisConfig, PairStepOutcome};
use aleph_domain::VirtualClock;

const T0: u64 = 1_798_000_000_000;

fn mk_spec(venue: VenueKind, market: &str, ccy: &str) -> VenueMarketSpec {
    let mut s = test_spec(venue, market);
    s.tier = "growth_mode".to_owned();
    s.settlement_currency = Some(ccy.to_owned());
    s.step_size = dec("0.01");
    s.min_order_size = dec("0.25");
    s.min_order_notional_usd = 15.0;
    s
}

fn l2_book(ts: u64, bids: &[(&str, &str)], asks: &[(&str, &str)]) -> NormalizedLegBook {
    let b: Vec<(Decimal, Decimal)> = bids.iter().map(|(p, q)| (dec(p), dec(q))).collect();
    let a: Vec<(Decimal, Decimal)> = asks.iter().map(|(p, q)| (dec(p), dec(q))).collect();
    NormalizedLegBook {
        source_ms: ts,
        receipt_ms: ts,
        bid_px: b[0].0,
        bid_sz: b[0].1,
        ask_px: a[0].0,
        ask_sz: a[0].1,
        bids: b,
        asks: a,
    }
}

fn mk_slot(
    pair_id: &str,
    p_ccy: &str,
    h_ccy: &str,
    entry_bp: f64,
    p_book: NormalizedLegBook,
    h_book: NormalizedLegBook,
    mutate: impl FnOnce(&mut PairBasisConfig),
) -> PairBasisCoordinator<SimVenuePort, SimVenuePort> {
    let p_spec = mk_spec(VenueKind::TradeXyz, "XYZ-TEST", p_ccy);
    let h_spec = mk_spec(VenueKind::Hyperliquid, "HL-TEST", h_ccy);
    let mut cfg = test_cfg(pair_id, p_spec.clone(), h_spec.clone());
    cfg.entry_bp = entry_bp;
    cfg.exit_bp = 0.0;
    cfg.max_entry_bp = 100.0;
    cfg.clip_usd = 100.0;
    cfg.max_order_usd = 100.0;
    cfg.max_notional_usd = 200.0;
    cfg.max_total_notional_usd = 400.0;
    cfg.slippage_bps = 15.0;
    cfg.entry_take_fraction = 1.0;
    cfg.primary.taker_fee_bps = 1.0;
    cfg.hedge.taker_fee_bps = 1.0;
    cfg.spread_cost_entry_coeff = 0.0;
    cfg.toxicity_guard.enabled = false;
    cfg.leg2_liquidity_guard.enabled = false;
    mutate(&mut cfg);
    let p_port = SimVenuePort::new(p_spec, 500.0).expect("p_port");
    let h_port = SimVenuePort::new(h_spec, 500.0).expect("h_port");
    p_port.set_book(p_book);
    h_port.set_book(h_book);
    p_port.set_fast_book_max_age_ms(Some(5_000));
    h_port.set_fast_book_max_age_ms(Some(5_000));
    PairBasisCoordinator::new(cfg, p_port, h_port, 1_000.0, utc_day_from_ms(T0), None)
        .expect("slot coordinator")
}

#[test]
fn dust_l1_stub_with_gapped_l2_loses_to_genuine_deep_slot() {
    // Slot 0: L1 ask gives +40 bp edge for 0.01 qty (< min_order_size 0.25), L2 is outside 15 bp slippage.
    let s0 = mk_slot(
        "dust-ghost",
        "USDC",
        "USDC",
        6.0,
        l2_book(
            T0,
            &[("99.55", "50")],
            &[("99.60", "0.01"), ("101.00", "50")],
        ),
        l2_book(T0, &[("100.00", "50")], &[("100.05", "50")]),
        |_| {},
    );
    // Slot 1: Deep +15 bp gross (+11 bp net after 4 bp RT fees), actionable.
    let s1 = mk_slot(
        "deep-alpha",
        "USDC",
        "USDC",
        6.0,
        l2_book(T0, &[("99.80", "50")], &[("99.85", "50")]),
        l2_book(T0, &[("100.00", "50")], &[("100.05", "50")]),
        |_| {},
    );
    let coords = [s0, s1];
    let mut no_fx = |_: &str, _: &str, _: u64| None;
    let sc0 = estimate_fast_net_entry_edge_bp(&coords[0], T0, &mut no_fx);
    assert!(
        sc0.is_none_or(|s| !s.actionable && s.net_edge_bp < 0.0),
        "dust +40 bp L1 ask must be rejected (only negative opposite side may remain), got {sc0:?}"
    );
    let sc1 = estimate_fast_net_entry_edge_bp(&coords[1], T0, &mut no_fx).expect("slot 1 score");
    assert!(sc1.actionable);
    assert!(sc1.net_edge_bp > 10.0, "got {}", sc1.net_edge_bp);
    assert_eq!(prioritize_slot_indices(&coords, T0, &mut no_fx), vec![1, 0]);

    // When both sides have dust L1 + gapped L2, the slot fails closed completely (`None`).
    let both_dust = mk_slot(
        "both-dust",
        "USDC",
        "USDC",
        6.0,
        l2_book(
            T0,
            &[("99.55", "0.01"), ("98.00", "50")],
            &[("99.60", "0.01"), ("101.00", "50")],
        ),
        l2_book(T0, &[("100.00", "50")], &[("100.05", "50")]),
        |_| {},
    );
    assert_eq!(
        estimate_fast_net_entry_edge_bp(&both_dust, T0, &mut no_fx),
        None
    );
}

#[test]
fn dust_l1_stub_with_in_limit_l2_cliff_uses_clip_vwap_not_l1_touch() {
    // Slot 0: L1 is +40 bp for 0.01 qty; L2 inside 50 bp slippage is +4 bp for 50 qty.
    // True clip VWAP (~1.0 qty) is ~+4.36 bp gross (~+0.36 bp net), NOT +36 bp!
    let s0 = mk_slot(
        "l2-cliff-ghost",
        "USDC",
        "USDC",
        8.0,
        l2_book(
            T0,
            &[("99.55", "50")],
            &[("99.60", "0.01"), ("99.96", "50")],
        ),
        l2_book(T0, &[("100.00", "50")], &[("100.05", "50")]),
        |c| {
            c.slippage_bps = 50.0;
            c.orphan_unwind_slippage_bps = 60.0;
        },
    );
    // Slot 1: Genuine deep +14 bp gross (+10 bp net, actionable).
    let s1 = mk_slot(
        "deep-steady",
        "USDC",
        "USDC",
        8.0,
        l2_book(T0, &[("99.80", "50")], &[("99.86", "50")]),
        l2_book(T0, &[("100.00", "50")], &[("100.05", "50")]),
        |c| {
            c.slippage_bps = 50.0;
            c.orphan_unwind_slippage_bps = 60.0;
        },
    );
    let coords = [s0, s1];
    let mut no_fx = |_: &str, _: &str, _: u64| None;
    let sc0 = estimate_fast_net_entry_edge_bp(&coords[0], T0, &mut no_fx).expect("slot 0 score");
    let sc1 = estimate_fast_net_entry_edge_bp(&coords[1], T0, &mut no_fx).expect("slot 1 score");
    assert!(!sc0.actionable, "dust L1 + weak L2 must not be actionable");
    assert!(
        sc0.net_edge_bp < 2.0,
        "slot 0 must be scored at clip L2 VWAP, not L1 touch (+36 bp), got {}",
        sc0.net_edge_bp
    );
    assert!(sc1.actionable);
    assert!(sc1.net_edge_bp > 9.0, "got {}", sc1.net_edge_bp);
    assert_eq!(prioritize_slot_indices(&coords, T0, &mut no_fx), vec![1, 0]);
}

#[test]
fn mid_fx_spread_mirage_defeated_by_sided_fx_scaling() {
    // Slot 0: Cross-stablecoin USDG/USDC with mid FX = 1.0000, but 20 bp FX bid/ask spread
    // (primary_bid = 0.9990, primary_ask = 1.0010 => buy_primary scale = 1.0010 = +10 bp cost).
    // Raw +15 bp edge looks like +11 bp net under mid FX, but true sided edge is ~+5 bp gross (~+1 bp net).
    let s0 = mk_slot(
        "usdg-mid-mirage",
        "USDG",
        "USDC",
        6.0,
        l2_book(T0, &[("99.80", "50")], &[("99.85", "50")]),
        l2_book(T0, &[("100.00", "50")], &[("100.05", "50")]),
        |_| {},
    );
    // Slot 1: Same-currency USDC/USDC with +12 bp gross (+8 bp net, actionable).
    let s1 = mk_slot(
        "usdc-clean",
        "USDC",
        "USDC",
        6.0,
        l2_book(T0, &[("99.83", "50")], &[("99.88", "50")]),
        l2_book(T0, &[("100.00", "50")], &[("100.05", "50")]),
        |_| {},
    );
    let coords = [s0, s1];
    let mut wide_fx = |_: &str, _: &str, ts: u64| {
        Some(FxQuote::new(1.0, 1.0, ts).with_sided_bbo(0.9990, 1.0010, 1.0, 1.0))
    };
    let sc0 = estimate_fast_net_entry_edge_bp(&coords[0], T0, &mut wide_fx).expect("slot 0 score");
    let sc1 = estimate_fast_net_entry_edge_bp(&coords[1], T0, &mut wide_fx).expect("slot 1 score");
    assert!(
        !sc0.actionable,
        "sided FX spread erodes +15 bp mirage below 10 bp hurdle"
    );
    assert!(
        sc0.net_edge_bp < 2.0,
        "slot 0 net edge must pay +10 bp buy_primary FX spread, got {}",
        sc0.net_edge_bp
    );
    assert!(sc1.actionable);
    assert!(sc1.net_edge_bp > 7.5, "got {}", sc1.net_edge_bp);
    assert_eq!(
        prioritize_slot_indices(&coords, T0, &mut wide_fx),
        vec![1, 0]
    );
}

#[test]
fn corrupt_unsorted_l2_book_fails_closed() {
    // Even with thick L1 (50 qty), a corrupt BBO-violating L2 ask at index 1 must fail closed.
    let corrupt = mk_slot(
        "corrupt-l2",
        "USDC",
        "USDC",
        5.0,
        l2_book(T0, &[("99.75", "50")], &[("99.80", "50"), ("99.78", "50")]),
        l2_book(T0, &[("100.00", "50")], &[("100.05", "50")]),
        |_| {},
    );
    let mut no_fx = |_: &str, _: &str, _: u64| None;
    assert_eq!(
        estimate_fast_net_entry_edge_bp(&corrupt, T0, &mut no_fx),
        None
    );
}

#[test]
fn leg2_liquidity_guard_disqualifies_thin_second_leg_ghost() {
    // Second leg is Hedge; with coverage_ratio = 3.0 and hedge visible size 0.30, safe_qty = 0.10 < min 0.25.
    let s0 = mk_slot(
        "thin-leg2",
        "USDC",
        "USDC",
        5.0,
        l2_book(T0, &[("99.75", "50")], &[("99.80", "50")]),
        l2_book(T0, &[("100.00", "0.30")], &[("100.05", "50")]),
        |c| {
            c.leg2_liquidity_guard.enabled = true;
            c.leg2_liquidity_guard.min_coverage_ratio = 3.0;
            c.leg2_liquidity_guard.l1_only_min_coverage_ratio = 3.0;
            c.leg2_liquidity_guard.require_l2_depth = false;
        },
    );
    let s1 = mk_slot(
        "deep-leg2",
        "USDC",
        "USDC",
        5.0,
        l2_book(T0, &[("99.83", "50")], &[("99.88", "50")]),
        l2_book(T0, &[("100.00", "50")], &[("100.05", "50")]),
        |c| {
            c.leg2_liquidity_guard.enabled = true;
            c.leg2_liquidity_guard.min_coverage_ratio = 3.0;
            c.leg2_liquidity_guard.l1_only_min_coverage_ratio = 3.0;
            c.leg2_liquidity_guard.require_l2_depth = false;
        },
    );
    let coords = [s0, s1];
    let mut no_fx = |_: &str, _: &str, _: u64| None;
    let sc0 = estimate_fast_net_entry_edge_bp(&coords[0], T0, &mut no_fx);
    assert!(
        sc0.is_none_or(|s| !s.actionable && s.net_edge_bp < 0.0),
        "thin Leg-2 bid (+20 bp direction) must be disqualified by leg2_liquidity_guard, got {sc0:?}"
    );
    let sc1 = estimate_fast_net_entry_edge_bp(&coords[1], T0, &mut no_fx).expect("slot 1 score");
    assert!(sc1.actionable);
    assert_eq!(prioritize_slot_indices(&coords, T0, &mut no_fx), vec![1, 0]);

    // When both sides of second leg are thin, the slot is completely disqualified (`None`).
    let both_thin = mk_slot(
        "thin-leg2-both",
        "USDC",
        "USDC",
        5.0,
        l2_book(T0, &[("99.75", "50")], &[("99.80", "50")]),
        l2_book(T0, &[("100.00", "0.30")], &[("100.05", "0.30")]),
        |c| {
            c.leg2_liquidity_guard.enabled = true;
            c.leg2_liquidity_guard.min_coverage_ratio = 3.0;
            c.leg2_liquidity_guard.l1_only_min_coverage_ratio = 3.0;
            c.leg2_liquidity_guard.require_l2_depth = false;
        },
    );
    assert_eq!(
        estimate_fast_net_entry_edge_bp(&both_thin, T0, &mut no_fx),
        None
    );
}

#[test]
fn actionable_slot_beats_higher_edge_non_actionable_slot() {
    // Slot 0 has high entry_bp = 25.0: book offers +18 bp gross (+14 bp net), deep but non-actionable.
    let s0 = mk_slot(
        "high-threshold-idle",
        "USDC",
        "USDC",
        25.0,
        l2_book(T0, &[("99.77", "50")], &[("99.82", "50")]),
        l2_book(T0, &[("100.00", "50")], &[("100.05", "50")]),
        |_| {},
    );
    // Slot 1 has entry_bp = 5.0: book offers +12 bp gross (+8 bp net), actionable right now.
    let s1 = mk_slot(
        "actionable-now",
        "USDC",
        "USDC",
        5.0,
        l2_book(T0, &[("99.83", "50")], &[("99.88", "50")]),
        l2_book(T0, &[("100.00", "50")], &[("100.05", "50")]),
        |_| {},
    );
    let coords = [s0, s1];
    let mut no_fx = |_: &str, _: &str, _: u64| None;
    let sc0 = estimate_fast_net_entry_edge_bp(&coords[0], T0, &mut no_fx).expect("slot 0 score");
    let sc1 = estimate_fast_net_entry_edge_bp(&coords[1], T0, &mut no_fx).expect("slot 1 score");
    assert!(!sc0.actionable);
    assert!(sc1.actionable);
    assert!(sc0.net_edge_bp > sc1.net_edge_bp);
    assert_eq!(prioritize_slot_indices(&coords, T0, &mut no_fx), vec![1, 0]);
}

#[tokio::test]
async fn leg2_liquidity_guard_downsized_slot_executes_safe_qty_and_blocks_stale_leg2() {
    // Reproduces [P1-1] boundary: clip_usd = 100 (cap 1.00), Hedge visible = 1.20, ratio = 3.0
    // => safe_qty = 0.40 >= min_order_size (0.25). Both ranking AND step_live (via
    // pair_basis_route::plan_pair_dispatch) downsize to 0.40 and execute cleanly!
    let mut s0 = mk_slot(
        "downsized-leg2",
        "USDC",
        "USDC",
        5.0,
        l2_book(T0, &[("99.75", "50")], &[("99.80", "50")]),
        l2_book(T0, &[("100.00", "1.20")], &[("100.05", "50")]),
        |c| {
            c.leg2_liquidity_guard.enabled = true;
            c.leg2_liquidity_guard.min_coverage_ratio = 3.0;
            c.leg2_liquidity_guard.l1_only_min_coverage_ratio = 3.0;
            c.leg2_liquidity_guard.require_l2_depth = false;
        },
    );
    let mut no_fx = |_: &str, _: &str, _: u64| None;
    let sc0 = estimate_fast_net_entry_edge_bp(&s0, T0, &mut no_fx).expect("downsized score");
    assert!(sc0.actionable, "0.40 safe_qty clears mins and hurdle");
    let clock = VirtualClock::new(T0);
    let out = s0.step_live(&clock, fx_one, |_| None).await.expect("step");
    assert!(
        matches!(
            out,
            PairStepOutcome::PairedExecuted {
                kind: "enter",
                first_filled,
                second_filled,
                orphan_unwound,
                residual,
                ..
            } if first_filled == dec("0.40")
                && second_filled == dec("0.40")
                && orphan_unwound.is_zero()
                && residual.is_zero()
        ),
        "step_live must downsize to safe_qty = 0.40 via plan_pair_dispatch, got {out:?}"
    );

    // Stale Leg-2 book (> max_leg2_book_age_ms) must be rejected by leg2_guard_entry_block_reason.
    let stale_leg2 = mk_slot(
        "stale-leg2",
        "USDC",
        "USDC",
        5.0,
        l2_book(T0 + 1_000, &[("99.75", "50")], &[("99.80", "50")]),
        l2_book(T0, &[("100.00", "50")], &[("100.05", "50")]),
        |c| {
            c.leg2_liquidity_guard.enabled = true;
            c.leg2_liquidity_guard.min_coverage_ratio = 3.0;
            c.leg2_liquidity_guard.l1_only_min_coverage_ratio = 3.0;
            c.leg2_liquidity_guard.require_l2_depth = false;
            c.leg2_liquidity_guard.max_leg2_book_age_ms = 500;
        },
    );
    assert_eq!(
        estimate_fast_net_entry_edge_bp(&stale_leg2, T0 + 1_000, &mut no_fx),
        None
    );
}

#[tokio::test]
async fn portfolio_ranking_budget_demotes_over_headroom_cooled_and_reserve_breached_slots() {
    let mk_venue_slot = |pair_id: &str,
                         pv: VenueKind,
                         hv: VenueKind,
                         clip_usd: f64,
                         min_notional: f64,
                         p_ask: &str| {
        let mut p_spec = mk_spec(pv, &format!("{pair_id}-P"), "USDC");
        let mut h_spec = mk_spec(hv, &format!("{pair_id}-H"), "USDC");
        p_spec.min_order_size = dec("0.01");
        h_spec.min_order_size = dec("0.01");
        p_spec.min_order_notional_usd = min_notional;
        h_spec.min_order_notional_usd = min_notional;
        let mut cfg = test_cfg(pair_id, p_spec.clone(), h_spec.clone());
        cfg.entry_bp = 5.0;
        cfg.exit_bp = 0.0;
        cfg.max_entry_bp = 100.0;
        cfg.clip_usd = clip_usd;
        cfg.max_order_usd = clip_usd;
        cfg.max_notional_usd = 200.0;
        cfg.max_total_notional_usd = 200.0;
        cfg.slippage_bps = 15.0;
        cfg.primary.taker_fee_bps = 1.0;
        cfg.hedge.taker_fee_bps = 1.0;
        cfg.toxicity_guard.enabled = false;
        cfg.leg2_liquidity_guard.enabled = false;
        let p_port = SimVenuePort::new(p_spec, 100.0).unwrap();
        let h_port = SimVenuePort::new(h_spec, 100.0).unwrap();
        p_port.set_book(l2_book(T0, &[("99.70", "50")], &[(p_ask, "50")]));
        h_port.set_book(l2_book(T0, &[("100.00", "50")], &[("100.05", "50")]));
        p_port.set_fast_book_max_age_ms(Some(5_000));
        h_port.set_fast_book_max_age_ms(Some(5_000));
        let coord = PairBasisCoordinator::new(
            cfg,
            p_port.clone(),
            h_port.clone(),
            200.0,
            utc_day_from_ms(T0),
            None,
        )
        .unwrap();
        (coord, p_port, h_port)
    };

    // Slot 0: open sibling holding $30 notional (0.30 @ $100) with fresh valuation at T0.
    let (mut s0, p0, h0) = mk_venue_slot(
        "open-sib",
        VenueKind::TradeXyz,
        VenueKind::Hyperliquid,
        20.0,
        5.0,
        "99.90",
    );
    p0.set_position(dec("0.30"));
    h0.set_position(dec("-0.30"));
    s0.reconcile_from_venues(T0).await.unwrap();
    let clk = VirtualClock::new(T0);
    // Refresh last_mid valuation via a Hold tick (spread too wide to exit).
    let _ = s0
        .step_live(&clk, fx_one, |_| Some("block_entry"))
        .await
        .unwrap();

    // Slot 1: flat, high edge (+20 bp) but min_order_notional = $15 exceeds $11 remaining headroom
    // under portfolio_max_notional_usd = $82 TwoLegGross (($30 + $15)*2 = $90 > $82).
    let (s1, _, _) = mk_venue_slot(
        "big-clip-blocked",
        VenueKind::TradeXyz,
        VenueKind::Entropy,
        20.0,
        15.0,
        "99.80",
    );
    // Slot 2: flat, lower edge (+12 bp) with clip_usd = $10 fitting exact remaining headroom (($30 + $10)*2 = $80).
    let (s2, _, _) = mk_venue_slot(
        "small-clip-fits",
        VenueKind::TradeXyz,
        VenueKind::Entropy,
        10.0,
        5.0,
        "99.88",
    );

    let coords = [s0, s1, s2];
    let mut tel = PortfolioTelemetry::from_env("m13-rank", T0);
    let acct = VenueAccountState {
        equity_usd: 100.0,
        available_margin_usd: 100.0,
        position_qty: Decimal::ZERO,
        open_orders_count: 0,
        observed_at_ms: T0,
        is_authoritative: true,
    };
    tel.record_venue_account("trade_xyz", &acct);
    tel.record_venue_account("hyperliquid", &acct);
    tel.record_venue_account("entropy", &acct);
    let dl = DailyLossGuard::open(None, 0.05, 300.0, utc_day_from_ms(T0)).unwrap();
    let caps = PortfolioRiskCaps {
        portfolio_max_notional_usd: 82.0,
        max_venue_margin_util: 0.70,
        max_venue_leverage: 1.5,
    };
    let retry = [0_u64; 3];
    let mut no_fx = |_: &str, _: &str, _: u64| None;

    // 1. Remaining portfolio headroom demotes over-budget Slot 1 ($20) behind executable Slot 2 ($10).
    let budget = tel.ranking_budget(
        &coords,
        &dl,
        caps,
        PortfolioNotionalCapBasis::TwoLegGross,
        &retry,
    );
    assert_eq!(
        prioritize_slot_indices_with_budget(&coords, T0, &mut no_fx, Some(budget)),
        vec![0, 2, 1]
    );

    // 2. Per-slot retry backoff demotes Slot 2 behind Slot 1 when headroom allows both.
    let generous_caps = PortfolioRiskCaps {
        portfolio_max_notional_usd: 200.0,
        max_venue_margin_util: 0.70,
        max_venue_leverage: 1.5,
    };
    let retry_s1 = [0_u64, T0 + 5_000, 0_u64];
    let b_retry = tel.ranking_budget(
        &coords,
        &dl,
        generous_caps,
        PortfolioNotionalCapBasis::TwoLegGross,
        &retry_s1,
    );
    assert_eq!(
        prioritize_slot_indices_with_budget(&coords, T0, &mut no_fx, Some(b_retry)),
        vec![0, 2, 1]
    );

    // 3. Portfolio unpriced reserve breaching DailyLossGuard ($20 > 5% of $300 = $15) demotes ALL
    //    flat slots (restoring deterministic config order [1, 2]) while keeping open exit Slot 0 first.
    let mut b_breach = tel.ranking_budget(
        &coords,
        &dl,
        generous_caps,
        PortfolioNotionalCapBasis::TwoLegGross,
        &retry,
    );
    b_breach.portfolio_unpriced_reserve_usd = 20.0;
    assert_eq!(
        prioritize_slot_indices_with_budget(&coords, T0, &mut no_fx, Some(b_breach)),
        vec![0, 1, 2]
    );

    // 4. [P1-2]: Non-portfolio-managed 2-venue slot ($200 equity) with small $0.50 reserve must NOT
    //    be compared against 3-venue portfolio DailyLossGuard ($300 baseline -> $285 floor)!
    let (mut s_hi, _, _) = mk_venue_slot(
        "two-venue-hi",
        VenueKind::TradeXyz,
        VenueKind::Entropy,
        10.0,
        5.0,
        "99.80",
    );
    let (s_lo, _, _) = mk_venue_slot(
        "two-venue-lo",
        VenueKind::TradeXyz,
        VenueKind::Entropy,
        10.0,
        5.0,
        "99.88",
    );
    s_hi.seed_unpriced_reserve_for_test(0.50, T0);
    let coords_p12 = [s_lo, s_hi];
    let retry2 = [0_u64; 2];
    let b_p12 = tel.ranking_budget(
        &coords_p12,
        &dl,
        generous_caps,
        PortfolioNotionalCapBasis::TwoLegGross,
        &retry2,
    );
    assert_eq!(
        prioritize_slot_indices_with_budget(&coords_p12, T0, &mut no_fx, Some(b_p12)),
        vec![1, 0],
        "small $0.50 reserve on 2-venue slot must not falsely trip 3-venue portfolio DailyLossGuard"
    );

    // 5. [P1-1]: Portfolio-managed slot MUST NOT clear intra_window_unpriced_reserve_usd on internal
    //    reconcile_from_venues; clears ONLY after PortfolioTelemetry records authoritative finite
    //    positive snapshots for BOTH venues at observed_at_ms >= last_unpriced_reserve_ms!
    let mut p_spec = mk_spec(VenueKind::TradeXyz, "P11-P", "USDC");
    let mut h_spec = mk_spec(VenueKind::Hyperliquid, "P11-H", "USDC");
    p_spec.min_order_size = dec("0.01");
    h_spec.min_order_size = dec("0.01");
    p_spec.min_order_notional_usd = 5.0;
    h_spec.min_order_notional_usd = 5.0;
    let p11_cfg = test_cfg("p11-slot", p_spec.clone(), h_spec.clone());
    let p11_p = SimVenuePort::new(p_spec, 100.0).unwrap();
    let p11_h = SimVenuePort::new(h_spec, 100.0).unwrap();
    let mut p11_coord = PairBasisCoordinator::new_for_portfolio(
        p11_cfg,
        p11_p,
        p11_h,
        200.0,
        utc_day_from_ms(T0),
        None,
        crate::strategy::pair_basis::OrderIdentityScope::portfolio("p11-test"),
    )
    .unwrap();
    p11_coord.seed_unpriced_reserve_for_test(20.0, T0 + 50);
    p11_coord.reconcile_from_venues(T0 + 100).await.unwrap();
    assert_eq!(p11_coord.intra_window_unpriced_reserve_usd(), 20.0);
    tel.maybe_clear_slot_unpriced_reserve(&mut p11_coord);
    assert_eq!(p11_coord.intra_window_unpriced_reserve_usd(), 20.0);
    let acct_fresh = VenueAccountState {
        observed_at_ms: T0 + 100,
        ..acct
    };
    let acct_non_auth = VenueAccountState {
        observed_at_ms: T0 + 100,
        is_authoritative: false,
        ..acct
    };
    tel.record_venue_account("trade_xyz", &acct_fresh);
    tel.record_venue_account("hyperliquid", &acct_non_auth);
    tel.maybe_clear_slot_unpriced_reserve(&mut p11_coord);
    assert_eq!(p11_coord.intra_window_unpriced_reserve_usd(), 20.0);
    tel.record_venue_account("hyperliquid", &acct_fresh);
    tel.maybe_clear_slot_unpriced_reserve(&mut p11_coord);
    assert_eq!(p11_coord.intra_window_unpriced_reserve_usd(), 0.0);

    // 6. [P2-1]: Flat slot with pending_position_confirmation == true MUST be demoted behind clean peer.
    let (mut s_pend, _, _) = mk_venue_slot(
        "flat-pending",
        VenueKind::TradeXyz,
        VenueKind::Entropy,
        10.0,
        5.0,
        "99.80",
    );
    let (s_clean, _, _) = mk_venue_slot(
        "flat-clean",
        VenueKind::TradeXyz,
        VenueKind::Entropy,
        10.0,
        5.0,
        "99.88",
    );
    s_pend.set_pending_position_confirmation_for_test(true);
    let coords_p21 = [s_pend, s_clean];
    assert_eq!(
        prioritize_slot_indices(&coords_p21, T0, &mut no_fx),
        vec![1, 0],
        "flat slot with pending_position_confirmation must be demoted behind clean lower-edge peer"
    );
}

#[test]
fn m49_ranking_marks_entry_floor_rejected_slot_non_actionable_and_admits_decoupled_reserve() {
    // Both slots have +12 bp gross edge (`100.00` ask vs `100.12` bid), RT fee = 4.0 bp,
    // `slippage_bps = 15.0`, `entry_bp = 2.0` -> req_edge_bp = 6.0 bp.
    // Slot 0 (`leg1_edge_bounded_min_net_bps = Some(1.0)`, `leg2_entry_slip_reserve_bps = None`):
    //   worst-case wire hurdle = 15 + 4 + 1 = 20 bp > 12 bp -> floor-rejected => actionable = false!
    // Slot 1 (`leg1_edge_bounded_min_net_bps = Some(1.0)`, `leg2_entry_slip_reserve_bps = Some(2.0)`):
    //   decoupled hurdle = 2 + 4 + 1 = 7 bp <= 12 bp -> executable => actionable = true!
    let p_book = l2_book(T0, &[("99.99", "10.0")], &[("100.00", "10.0")]);
    let h_book_high = l2_book(T0, &[("100.14", "10.0")], &[("100.15", "10.0")]);
    let h_book_ok = l2_book(T0, &[("100.12", "10.0")], &[("100.13", "10.0")]);
    let s_starved = mk_slot(
        "starved",
        "USDC",
        "USDC",
        2.0,
        p_book.clone(),
        h_book_high,
        |c| {
            c.leg1_edge_bounded_min_net_bps = Some(1.0);
            c.leg2_entry_slip_reserve_bps = None;
        },
    );
    let s_decoupled = mk_slot("decoupled", "USDC", "USDC", 2.0, p_book, h_book_ok, |c| {
        c.leg1_edge_bounded_min_net_bps = Some(1.0);
        c.leg2_entry_slip_reserve_bps = Some(2.0);
    });
    let mut no_fx = |_a: &str, _b: &str, _ms: u64| None;
    let sc0 = estimate_fast_net_entry_edge_bp(&s_starved, T0, &mut no_fx).unwrap();
    let sc1 = estimate_fast_net_entry_edge_bp(&s_decoupled, T0, &mut no_fx).unwrap();
    assert!(
        !sc0.actionable,
        "floor-rejected slot must NEVER rank actionable=true"
    );
    assert!(
        sc1.actionable,
        "decoupled reserve slot must rank actionable=true"
    );
    let coords = [s_starved, s_decoupled];
    assert_eq!(
        prioritize_slot_indices(&coords, T0, &mut no_fx),
        vec![1, 0],
        "executable decoupled slot must strictly outrank higher-raw-edge floor-rejected slot"
    );
}
