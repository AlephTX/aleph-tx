//! Regressions for hedge jump-velocity continuity across primary-leg faults, Priority 2
//! toxicity-staleness precedence, and `post_trade_refresh_lock` under regressed/conflicted quotes.

use super::*;
use crate::daily_loss::utc_day_from_ms;
use crate::runtime::venue_port::adapters::SimVenuePort;
use crate::runtime::venue_port::{VenueKind, VenueMarketSpec};
use crate::strategy::basis_core::{BasisToxicityGuardConfig, NormalizedLegBook};
use aleph_domain::VirtualClock;
use rust_decimal::Decimal;
use std::str::FromStr;

fn mk_spec(venue: VenueKind, market: &str, maker_bps: f64, taker_bps: f64) -> VenueMarketSpec {
    VenueMarketSpec {
        venue,
        market: market.to_owned(),
        asset_class: "equity".to_owned(),
        tier: "default".to_owned(),
        settlement_currency: None,
        maker_fee_bps: maker_bps,
        taker_fee_bps: taker_bps,
        maker_delay_ms: 0,
        taker_delay_ms: 0,
        step_size: Decimal::new(1, 3),
        min_order_size: Decimal::new(1, 3),
        min_order_notional_usd: 10.0,
        shm_exchange_id: None,
        shm_symbol_id: None,
    }
}

fn mk_cfg(primary: VenueMarketSpec, hedge: VenueMarketSpec) -> PairBasisConfig {
    PairBasisConfig {
        pair_id: "qg_nvda".to_owned(),
        primary,
        hedge,
        entry_bp: 5.0,
        exit_bp: 0.0,
        max_entry_bp: 80.0,
        persist_ms: 0,
        post_trade_refresh_lock: false,
        clip_usd: 20.0,
        max_notional_usd: 60.0,
        max_order_usd: 20.0,
        max_total_notional_usd: 60.0,
        max_hold_ms: 300_000,
        max_book_age_ms: 5_000,
        max_venue_clock_skew_ms: 250,
        slippage_bps: 10.0,
        orphan_unwind_slippage_bps: 20.0,
        daily_loss_limit_pct: 0.05,
        first_leg_override: None,
        dual_taker_required: true,
        cross_stablecoin_max_depeg_bps: 30.0,
        cross_stablecoin_max_fx_age_ms: 60_000,
        dry_run: false,
        shm_bbo_path: None,
        shm_depth_path: None,
        leg1_edge_bounded_min_net_bps: None,
        passive_exit_wait_ms: 0,
        passive_exit_improve_inside_spread: false,
        passive_exit_cancel_edge_floor_bps: 0.5,
        passive_exit_ioc_bypass_edge_bp: None,
        orphan_unwind_cooldown_ms: 0,
        exit_taper_start_ms: None,
        exit_taper_floor_bp: None,
        timeout_exit_min_edge_bp: None,
        spread_cost_entry_coeff: 0.0,
        toxicity_guard: BasisToxicityGuardConfig::default(),
    }
}

fn book(ts: u64, bid: &str, ask: &str) -> NormalizedLegBook {
    NormalizedLegBook::from_l1(
        ts,
        ts,
        Decimal::from_str(bid).unwrap(),
        Decimal::TEN,
        Decimal::from_str(ask).unwrap(),
        Decimal::TEN,
    )
    .unwrap()
}

async fn step_at(
    c: &mut PairBasisCoordinator<SimVenuePort, SimVenuePort>,
    ts: u64,
) -> PairStepOutcome {
    c.step_live(
        &VirtualClock::new(ts),
        |_, _, now| Some(FxQuote::new(1.0, 1.0, now)),
        |_| None,
    )
    .await
    .unwrap()
}

/// Primary-leg toxicity staleness, time regression, or fetch error MUST NOT blind
/// `hedge_mid_history` when the hedge leg delivers a valid fresh jump, and `toxicity_stale_entry_*`
/// MUST stay below `awaiting_post_trade_refresh` without dropping `valid_observations`.
#[tokio::test]
async fn primary_blocks_preserve_hedge_jump_velocity_valid_obs_and_gate_precedence() {
    let t0 = 1_780_000_000_000_u64;
    for fault in ["tox_stale_primary", "primary_regressed", "primary_error"] {
        let a = mk_spec(VenueKind::Arcus, "NVDA-USD", 0.0, 2.25);
        let b = mk_spec(VenueKind::TradeXyz, "xyz:NVDA", 0.3, 0.90);
        let mut cfg = mk_cfg(a.clone(), b.clone());
        cfg.toxicity_guard = BasisToxicityGuardConfig {
            enabled: true,
            max_entry_primary_age_ms: 200,
            jump_window_ms: 2_000,
            max_hedge_abs_move_bps: 30.0,
            ..BasisToxicityGuardConfig::default()
        };
        let p = SimVenuePort::new(a, 500.0).unwrap();
        let h = SimVenuePort::new(b, 500.0).unwrap();
        let mut c =
            PairBasisCoordinator::new(cfg, p.clone(), h.clone(), 1000.0, utc_day_from_ms(t0), None)
                .unwrap();

        // t = 1_000: baseline at 100.00 on both legs.
        let p0 = book(t0, "99.99", "100.01");
        p.set_book(p0.clone());
        h.set_book(book(t0, "99.99", "100.01"));
        let _ = step_at(&mut c, t0).await;
        assert_eq!(c.metrics().valid_observations, 1, "fault={fault}");

        // t = 1_250: primary experiences fault while hedge delivers a valid Fresh +80 bps spike.
        let t1 = t0 + 250;
        match fault {
            "tox_stale_primary" => {
                let mut p_dup = p0;
                p_dup.receipt_ms = t1;
                p.set_book(p_dup);
            }
            "primary_regressed" => {
                let mut p_reg = book(t1, "99.99", "100.01");
                p_reg.source_ms = t0 - 100;
                p.set_book(p_reg);
            }
            "primary_error" => p.clear_book(),
            _ => unreachable!(),
        }
        h.set_book(book(t1, "100.79", "100.81"));
        let out1 = step_at(&mut c, t1).await;
        match fault {
            "tox_stale_primary" => {
                assert!(
                    matches!(out1, PairStepOutcome::Hold { ref reason } if reason == "toxicity_stale_entry_primary"),
                    "expected toxicity_stale_entry_primary: {out1:?}"
                );
                assert_eq!(
                    c.metrics().valid_observations,
                    2,
                    "valid monotonic tick > max_entry_primary_age_ms must still count"
                );
            }
            "primary_regressed" => {
                assert!(
                    matches!(out1, PairStepOutcome::Hold { ref reason } if reason == "primary_book_time_regressed"),
                    "expected primary_book_time_regressed: {out1:?}"
                );
                assert_eq!(c.metrics().valid_observations, 1);
            }
            "primary_error" => {
                assert!(
                    matches!(out1, PairStepOutcome::Hold { ref reason } if reason.starts_with("primary_book_error")),
                    "expected primary_book_error: {out1:?}"
                );
            }
            _ => unreachable!(),
        }

        // t = 1_300: hedge reverts to 100.20 and primary refreshes to 100.00 -> MUST catch 80 bps spike!
        let t2 = t0 + 300;
        p.set_book(book(t2, "99.99", "100.01"));
        h.set_book(book(t2, "100.20", "100.22"));
        let out2 = step_at(&mut c, t2).await;
        assert!(
            matches!(out2, PairStepOutcome::Hold { ref reason } if reason == "toxicity_hedge_jump_velocity"),
            "fault={fault} must not blind hedge_mid_history: {out2:?}"
        );
        assert_eq!(p.submitted_orders().len() + h.submitted_orders().len(), 0);
    }

    // Precedence check: post_trade_refresh_lock runs BEFORE toxicity_stale_entry_* without
    // inflating toxicity_blocked_entries.
    let a = mk_spec(VenueKind::Arcus, "NVDA-USD", 0.0, 2.25);
    let b = mk_spec(VenueKind::TradeXyz, "xyz:NVDA", 0.3, 0.90);
    let mut cfg = mk_cfg(a.clone(), b.clone());
    cfg.post_trade_refresh_lock = true;
    cfg.toxicity_guard = BasisToxicityGuardConfig {
        enabled: true,
        max_entry_primary_age_ms: 200,
        ..BasisToxicityGuardConfig::default()
    };
    let p = SimVenuePort::new(a, 500.0).unwrap();
    let h = SimVenuePort::new(b, 500.0).unwrap();
    let mut c =
        PairBasisCoordinator::new(cfg, p.clone(), h.clone(), 1000.0, utc_day_from_ms(t0), None)
            .unwrap();
    let p0 = book(t0, "99.98", "100.00");
    let h0 = book(t0, "100.20", "100.22");
    p.set_book(p0.clone());
    h.set_book(h0.clone());
    assert!(matches!(
        step_at(&mut c, t0).await,
        PairStepOutcome::PairedExecuted { kind: "enter", .. }
    ));
    let mut p_dup = p0;
    p_dup.receipt_ms = t0 + 250;
    let mut h_dup = h0;
    h_dup.receipt_ms = t0 + 250;
    p.set_book(p_dup);
    h.set_book(h_dup);
    let out_wait = step_at(&mut c, t0 + 250).await;
    assert!(
        matches!(out_wait, PairStepOutcome::Hold { ref reason } if reason == "awaiting_post_trade_refresh"),
        "post_trade_refresh_lock must precede toxicity_stale_entry_primary: {out_wait:?}"
    );
    assert_eq!(c.core().counters.toxicity_blocked_entries, 0);
}

/// With `post_trade_refresh_lock = true`, regressed/conflicted quotes MUST NOT trigger a
/// non-timeout `ExitPairIoc`, while timeout exits remain unblocked and advance
/// `last_trade_*_rx_ms` to at least `valid_receipt_ms` so pre-exit duplicates stay blocked.
#[tokio::test]
async fn post_trade_refresh_lock_guards_non_timeout_exit_and_reconcile_watermark() {
    let t0 = 1_780_000_000_000_u64;
    let a = mk_spec(VenueKind::Arcus, "NVDA-USD", 0.0, 2.25);
    let b = mk_spec(VenueKind::TradeXyz, "xyz:NVDA", 0.3, 0.90);
    let mut cfg = mk_cfg(a.clone(), b.clone());
    cfg.post_trade_refresh_lock = true;
    let p = SimVenuePort::new(a, 500.0).unwrap();
    let h = SimVenuePort::new(b, 500.0).unwrap();
    let mut c =
        PairBasisCoordinator::new(cfg, p.clone(), h.clone(), 1000.0, utc_day_from_ms(t0), None)
            .unwrap();

    // Tick 0: open hedged position at t0.
    p.set_book(book(t0, "99.98", "100.00"));
    h.set_book(book(t0, "100.20", "100.22"));
    assert!(matches!(
        step_at(&mut c, t0).await,
        PairStepOutcome::PairedExecuted { kind: "enter", .. }
    ));
    assert_eq!(p.submitted_orders().len() + h.submitted_orders().len(), 2);

    // Tick 1 (t0 + 20, !timed_out): primary refreshes, hedge sends delayed pre-entry packet
    // (source_ms = t0 - 50, receipt_ms = t0 + 20) -> MUST NOT fire non-timeout ExitPairIoc!
    p.set_book(book(t0 + 20, "100.10", "100.12"));
    let mut h_reg = book(t0 + 20, "100.00", "100.02");
    h_reg.source_ms = t0 - 50;
    h.set_book(h_reg);
    let out_blocked = step_at(&mut c, t0 + 20).await;
    assert!(
        matches!(out_blocked, PairStepOutcome::Hold { ref reason } if reason == "hedge_book_time_regressed"),
        "regressed hedge must not bypass post_trade_refresh_lock on non-timeout exit: {out_blocked:?}"
    );
    assert_eq!(p.submitted_orders().len() + h.submitted_orders().len(), 2);

    // Advance valid watermarks at t0 + 299_500 with flat basis (neither scale-in nor exit).
    let t_pre = t0 + 299_500;
    let p_pre = book(t_pre, "99.98", "100.00");
    let h_pre = book(t_pre, "100.00", "100.02");
    p.set_book(p_pre.clone());
    h.set_book(h_pre.clone());
    let _ = step_at(&mut c, t_pre).await;
    assert_eq!(p.submitted_orders().len() + h.submitted_orders().len(), 2);

    // Tick at t0 + 300_100 (timed_out = true): hedge delivers a receipt-regressed quote
    // (receipt_ms = t0 + 299_200 < valid_receipt_ms = t0 + 299_500). Timeout exit MUST still execute
    // AND reconcile_positions MUST advance last_trade_hedge_rx_ms >= valid_receipt_ms (t0 + 299_500).
    let t_to = t0 + 300_100;
    p.set_book(book(t_to, "100.05", "100.07"));
    let mut h_to = book(t0 + 299_200, "100.05", "100.07");
    h_to.source_ms = t0 + 299_400;
    h.set_book(h_to);
    let out_to = step_at(&mut c, t_to).await;
    assert!(
        matches!(out_to, PairStepOutcome::PairedExecuted { kind: "exit", .. }),
        "timed_out exit must remain unblocked even on receipt-regressed hedge: {out_to:?}"
    );
    assert!(p.position().is_zero() && h.position().is_zero());

    // Immediately after timeout exit (t0 + 300_120): re-polling the pre-exit hedge snapshot from
    // t0 + 299_500 (SameSourceDuplicate -> effective_receipt_ms = t0 + 299_500) with profitable
    // fresh primary MUST stay blocked by awaiting_post_trade_refresh.
    let t_after = t0 + 300_120;
    p.set_book(book(t_after, "99.78", "99.80"));
    let mut h_pre_dup = h_pre;
    h_pre_dup.receipt_ms = t_after;
    h.set_book(h_pre_dup);
    let out_after = step_at(&mut c, t_after).await;
    assert!(
        matches!(out_after, PairStepOutcome::Hold { ref reason } if reason == "awaiting_post_trade_refresh"),
        "pre-exit duplicate must stay blocked after receipt-regressed timeout exit: {out_after:?}"
    );
    assert_eq!(p.submitted_orders().len() + h.submitted_orders().len(), 4);
}
