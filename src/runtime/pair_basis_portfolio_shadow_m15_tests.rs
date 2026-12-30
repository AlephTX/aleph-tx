//! Milestone 15 (Pillar 15A) tests: intra-sweep virtual notional, venue leverage, and venue
//! margin reservation in `step_portfolio_shadow_tick` preventing correlated-spike over-counting.

use super::*;
use crate::runtime::venue_port::adapters::SimVenuePort;
use crate::runtime::venue_port::{VenueAccountState, VenueKind};
use crate::strategy::basis_core::NormalizedLegBook;
use crate::strategy::pair_basis::test_support::{test_cfg, test_spec};
use aleph_domain::VirtualClock;
use rust_decimal::Decimal;
use std::str::FromStr;

const T0: u64 = 1_750_100_000_000;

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
        OrderIdentityScope::portfolio("shadow_m15"),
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
async fn shadow_tick_deduplicates_correlated_spike_against_two_leg_gross_headroom() {
    let today = utc_day_from_ms(T0);
    let clock = VirtualClock::new(T0);
    // Portfolio cap = $100 TwoLegGross => $50 one-side max!
    // Slot 0: $40 (+30bp), Slot 1: $40 (+25bp), Slot 2: $10 (+15bp).
    // Slot 0 fires ($40) -> Slot 1 ($40) MUST be blocked (40+40=80 > 50) -> Slot 2 ($10) fits (40+10=50 <= 50)!
    let (c0, p0, h0) = mk_slot(
        "spike_a",
        VenueKind::TradeXyz,
        "xyz:NVDA",
        VenueKind::Entropy,
        "io:NVDA",
        40.0,
        today,
    );
    // Slot 1 has min_order_notional = $15 (> $10 remaining after Slot 0's $40), so it cannot
    // downsize below its venue minimum and MUST yield to Slot 2 ($10, min $5).
    let (c1, p1, h1) = mk_slot_with_min(
        "spike_b",
        VenueKind::TradeXyz,
        "xyz:AAPL",
        VenueKind::Entropy,
        "io:AAPL",
        40.0,
        15.0,
        today,
    );
    let (c2, p2, h2) = mk_slot(
        "spike_c",
        VenueKind::TradeXyz,
        "xyz:MSFT",
        VenueKind::Entropy,
        "io:MSFT",
        10.0,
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
        portfolio_max_notional_usd: 100.0,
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
    // Milestone 18B: once Slot 0 claims $30, intra-sweep dynamic re-ranking moves executable
    // Slot 2 ahead of now-blocked Slot 1 (`[0, 2, 1]`).
    assert_eq!(
        outcomes.iter().map(|(i, _)| *i).collect::<Vec<_>>(),
        vec![0, 2, 1]
    );
    assert!(matches!(
        outcomes[0].1,
        PairStepOutcome::ShadowSignal {
            action_kind: "enter_pair_ioc",
            ..
        }
    ));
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
    assert_eq!(coords[0].metrics().signals_enter, 1);
    assert_eq!(coords[1].metrics().signals_enter, 0);
    assert_eq!(coords[2].metrics().signals_enter, 1);
    assert_eq!(budget_blocks[1].get("portfolio_notional_cap"), Some(&1));

    // A subsequent fresh poll tick resets the virtual sweep reservation cleanly.
    let t1 = T0 + 200;
    clock.set_ms(t1);
    for (p, h, bid, ask) in [
        (&p0, &h0, "99.68", "99.70"),
        (&p1, &h1, "99.73", "99.75"),
        (&p2, &h2, "99.83", "99.85"),
    ] {
        p.set_book(mk_book(t1, bid, ask, "100"));
        h.set_book(mk_book(t1, "100.00", "100.02", "100"));
    }
    let outcomes2 = step_portfolio_shadow_tick(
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
        outcomes2.iter().map(|(i, _)| *i).collect::<Vec<_>>(),
        vec![0, 2, 1]
    );
    assert!(matches!(
        outcomes2[0].1,
        PairStepOutcome::ShadowSignal { .. }
    ));
    assert!(matches!(
        outcomes2[1].1,
        PairStepOutcome::ShadowSignal { .. }
    ));
    assert_eq!(
        outcomes2[2].1,
        PairStepOutcome::Hold {
            reason: "portfolio_notional_cap".to_owned()
        }
    );
}

#[tokio::test]
async fn shadow_tick_reserves_per_venue_margin_and_leverage_isolating_disjoint_venues() {
    let today = utc_day_from_ms(T0);
    let clock = VirtualClock::new(T0);
    // TradeXyz equity=$100, available_margin=$70 (30% used), max_venue_margin_util=0.50, lev=2x.
    // Slot 0 (TradeXyz<->Entropy, $40, +35bp) consumes $20 margin on TradeXyz => util reaches 50%.
    // Slot 1 (TradeXyz<->Bulk, $40, +30bp) MUST be blocked on TradeXyz!
    // Slot 2 (Entropy<->Bulk, $40, +20bp) does NOT touch TradeXyz => MUST STILL FIRE!
    let (c0, p0, h0) = mk_slot(
        "xyz_ent",
        VenueKind::TradeXyz,
        "xyz:NVDA",
        VenueKind::Entropy,
        "io:NVDA",
        40.0,
        today,
    );
    let (c1, p1, h1) = mk_slot(
        "xyz_bulk",
        VenueKind::TradeXyz,
        "xyz:BTC",
        VenueKind::Bulk,
        "BTC-USD",
        40.0,
        today,
    );
    let (c2, p2, h2) = mk_slot(
        "ent_bulk",
        VenueKind::Entropy,
        "io:ETH",
        VenueKind::Bulk,
        "ETH-USD",
        40.0,
        today,
    );
    p0.set_book(mk_book(T0, "99.63", "99.65", "100"));
    h0.set_book(mk_book(T0, "100.00", "100.02", "100"));
    p1.set_book(mk_book(T0, "99.68", "99.70", "100"));
    h1.set_book(mk_book(T0, "100.00", "100.02", "100"));
    p2.set_book(mk_book(T0, "99.78", "99.80", "100"));
    h2.set_book(mk_book(T0, "100.00", "100.02", "100"));

    let mut coords = vec![c0, c1, c2];
    let caps = PortfolioRiskCaps {
        portfolio_max_notional_usd: 500.0,
        max_venue_margin_util: 0.50,
        max_venue_leverage: 2.0,
    };
    let mut telemetry = PortfolioTelemetry::new_shadow(&coords, caps, T0);
    telemetry.record_venue_account(VenueKind::TradeXyz.as_str(), &acct(100.0, 69.0, T0));
    telemetry.record_venue_account(VenueKind::Entropy.as_str(), &acct(500.0, 500.0, T0));
    telemetry.record_venue_account(VenueKind::Bulk.as_str(), &acct(500.0, 500.0, T0));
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
    // Milestone 18B: once Slot 0 exhausts TradeXyz margin, intra-sweep dynamic re-ranking
    // moves disjoint-venue Slot 2 ahead of blocked Slot 1 (`[0, 2, 1]`).
    assert_eq!(
        outcomes.iter().map(|(i, _)| *i).collect::<Vec<_>>(),
        vec![0, 2, 1]
    );
    assert!(matches!(
        outcomes[0].1,
        PairStepOutcome::ShadowSignal { .. }
    ));
    assert!(matches!(
        outcomes[1].1,
        PairStepOutcome::ShadowSignal { .. }
    ));
    assert_eq!(
        outcomes[2].1,
        PairStepOutcome::Hold {
            reason: "portfolio_notional_cap".to_owned()
        }
    );
}

#[tokio::test]
async fn shadow_tick_reserves_actual_l2_downsized_qty_and_never_charges_exit_signals() {
    let today = utc_day_from_ms(T0);
    let clock = VirtualClock::new(T0);
    // Slot 0 has clip=$40 but thin depth (0.20 qty => $20 actual shadow notional).
    // Slot 1 has clip=$30 (fits remaining $30 of $50 one-side cap ONLY if Slot 0 reserves $20, not $40!).
    // Slot 2 is an open position emitting exit_pair_ioc (MUST NOT consume entry headroom!).
    let (c0, p0, h0) = mk_slot(
        "thin_entry",
        VenueKind::TradeXyz,
        "xyz:NVDA",
        VenueKind::Entropy,
        "io:NVDA",
        40.0,
        today,
    );
    let (c1, p1, h1) = mk_slot(
        "peer_entry",
        VenueKind::TradeXyz,
        "xyz:AAPL",
        VenueKind::Entropy,
        "io:AAPL",
        30.0,
        today,
    );
    let (mut c2, p2, h2) = mk_slot(
        "open_exit",
        VenueKind::TradeXyz,
        "xyz:MSFT",
        VenueKind::Entropy,
        "io:MSFT",
        20.0,
        today,
    );
    // Open 0.20 ($20) on Slot 2 and set exit-favorable book so Slot 2 emits exit_pair_ioc ShadowSignal.
    p2.set_position(dec("0.20"));
    h2.set_position(dec("-0.20"));
    p2.set_book(mk_book(T0, "100.10", "100.12", "100"));
    h2.set_book(mk_book(T0, "99.90", "99.92", "100"));
    c2.reconcile_from_venues(T0).await.unwrap();
    // Refresh valuation window on a flat hold first, then flip book to exit.
    p2.set_book(mk_book(T0, "99.99", "100.01", "100"));
    h2.set_book(mk_book(T0, "99.99", "100.01", "100"));
    let _ = c2.step_live(&clock, fx_none, |_| None).await.unwrap();
    p2.set_book(mk_book(T0, "100.20", "100.22", "100"));
    h2.set_book(mk_book(T0, "99.80", "99.82", "100"));

    // Thin depth on Slot 0: only 0.20 qty available ($20 notional, < $40 clip).
    p0.set_book(mk_book(T0, "99.68", "99.70", "0.20"));
    h0.set_book(mk_book(T0, "100.00", "100.02", "0.20"));
    p1.set_book(mk_book(T0, "99.78", "99.80", "100"));
    h1.set_book(mk_book(T0, "100.00", "100.02", "100"));

    // Portfolio cap = $142 TwoLegGross => $71 one-side max:
    // Slot 2 open = ~$20 (emits exit_pair_ioc; does NOT add +$20 virtual entry!) -> ~$51 remaining.
    // Slot 0 thin entry = ~$20 actual (~$40 total, NOT $60 if full $40 clip were charged) -> ~$31 remaining.
    // Slot 1 entry = $30 (~$70 <= $71) -> FITS!
    let mut coords = vec![c0, c1, c2];
    let caps = PortfolioRiskCaps {
        portfolio_max_notional_usd: 142.0,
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
        vec![2, 0, 1]
    );
    assert!(matches!(
        outcomes[0].1,
        PairStepOutcome::ShadowSignal {
            action_kind: "exit_pair_ioc",
            ..
        }
    ));
    assert!(matches!(
        outcomes[1].1,
        PairStepOutcome::ShadowSignal {
            action_kind: "enter_pair_ioc",
            qty: Some(q),
            ..
        } if q <= dec("0.20")
    ));
    assert!(matches!(
        outcomes[2].1,
        PairStepOutcome::ShadowSignal {
            action_kind: "enter_pair_ioc",
            ..
        }
    ));
}
