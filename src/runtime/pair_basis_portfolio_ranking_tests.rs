use super::*;
use crate::daily_loss::utc_day_from_ms;
use crate::runtime::pair_basis_portfolio::telemetry::prioritize_slot_indices;
use crate::runtime::venue_port::adapters::SimVenuePort;
use crate::runtime::venue_port::{VenueKind, VenueMarketSpec};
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
