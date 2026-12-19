//! Regressions for `review-6538f553`: orphan-unwind live book fetches MUST synchronize single-leg
//! quote ordering, content, and original freshness watermarks without counting as valid dual-leg
//! observations, arming entry persistence, or vetoing necessary risk reductions.

use super::*;
use crate::daily_loss::utc_day_from_ms;
use crate::runtime::pair_basis_portfolio::PairPortfolioConfig;
use crate::runtime::venue_port::adapters::{SimOrderOutcome, SimVenuePort};
use crate::runtime::venue_port::{LegRole, VenueKind, VenueMarketSpec};
use crate::strategy::basis_core::{BasisToxicityGuardConfig, NormalizedLegBook};
use aleph_domain::VirtualClock;
use rust_decimal::Decimal;
use std::str::FromStr;

fn mk_spec(
    venue: VenueKind,
    market: &str,
    maker_bps: f64,
    taker_bps: f64,
    settlement: Option<&str>,
) -> VenueMarketSpec {
    VenueMarketSpec {
        venue,
        market: market.to_owned(),
        asset_class: "equity".to_owned(),
        tier: "default".to_owned(),
        settlement_currency: settlement.map(str::to_owned),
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
        pair_id: "uq_nvda".to_owned(),
        primary,
        hedge,
        entry_bp: 5.0,
        exit_bp: 0.0,
        max_entry_bp: 80.0,
        persist_ms: 0,
        post_trade_refresh_lock: true,
        clip_usd: 20.0,
        max_notional_usd: 40.0,
        max_order_usd: 50.0,
        max_total_notional_usd: 40.0,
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
        passive_exit_disable_during_us_rth: false,
        orphan_unwind_cooldown_ms: 30_000,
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

/// Full 48-case `review-6538f553` exit-unwind matrix across both first legs, fast/REST unwind
/// fetch paths, `persist_ms ∈ {0, 250}`, and all 6 post-unwind quote variants.
#[tokio::test]
async fn exit_unwind_live_book_records_quote_order_across_48_case_matrix() {
    let t0 = 1_780_000_000_000_u64;
    for first in [LegRole::Primary, LegRole::Hedge] {
        for persist in [0_u64, 250] {
            for fast in [false, true] {
                for variant in [
                    "prior",
                    "equal_rx",
                    "duplicate",
                    "regressed",
                    "conflict",
                    "fresh",
                ] {
                    let a = mk_spec(VenueKind::Arcus, "NVDA-USD", 0.0, 2.25, Some("USDG"));
                    let b = mk_spec(VenueKind::TradeXyz, "xyz:NVDA", 0.3, 0.90, Some("USDC"));
                    let mut cfg = mk_cfg(a.clone(), b.clone());
                    cfg.first_leg_override = Some(first);
                    cfg.persist_ms = persist;
                    let slip = cfg.orphan_unwind_slippage_bps;
                    let p = SimVenuePort::new(a, 500.0).unwrap();
                    let h = SimVenuePort::new(b, 500.0).unwrap();
                    let recovery = if first == LegRole::Primary { &h } else { &p };
                    let recover_hedge = first == LegRole::Primary;
                    if fast {
                        recovery.set_fast_book_max_age_ms(Some(5_000));
                    }
                    let mut c = PairBasisCoordinator::new(
                        cfg,
                        p.clone(),
                        h.clone(),
                        1_000.0,
                        utc_day_from_ms(t0),
                        None,
                    )
                    .unwrap();
                    assert!(c.audit().requires_cross_stablecoin_peg);
                    let count = || p.submitted_orders().len() + h.submitted_orders().len();

                    // Open initial paired position.
                    let open_times: &[u64] = if persist == 0 { &[250] } else { &[0, 250] };
                    for &dt in open_times {
                        p.set_book(book(t0 + dt, "99.98", "100.00"));
                        h.set_book(book(t0 + dt, "100.20", "100.22"));
                        let _ = c
                            .step_live(
                                &VirtualClock::new(t0 + dt),
                                |_, _, ts| Some(FxQuote::new(1.0, 1.0, ts)),
                                |_| None,
                            )
                            .await
                            .unwrap();
                    }
                    assert_eq!(count(), 2);

                    // Exit with Leg-2 reject -> unwind fetches live book B (+490 src / +500 rx).
                    let pa = book(t0 + 400, "100.10", "100.12");
                    let ha = book(t0 + 400, "100.00", "100.02");
                    p.set_book(pa.clone());
                    h.set_book(ha.clone());
                    recovery.push_outcome(SimOrderOutcome::Reject("ioc_miss".into()));
                    recovery.push_outcome(SimOrderOutcome::FillFull);
                    let mut book_b = if recover_hedge {
                        book(t0 + 500, "100.01", "100.03")
                    } else {
                        book(t0 + 500, "100.09", "100.11")
                    };
                    book_b.source_ms = t0 + 490;
                    let obs_before_exit = c.metrics().valid_observations;
                    let outcome = c
                        .step_live(
                            &VirtualClock::new(t0 + 500),
                            |_, _, ts| {
                                recovery.set_book(book_b.clone());
                                Some(FxQuote::new(1.0, 1.0, ts))
                            },
                            |_| None,
                        )
                        .await
                        .unwrap();
                    assert!(
                        matches!(
                            outcome,
                            PairStepOutcome::PairedExecuted {
                                kind: "exit",
                                orphan_unwound,
                                residual,
                                ..
                            } if orphan_unwound > Decimal::ZERO && residual.is_zero()
                        ),
                        "exit unwind failed: {outcome:?}"
                    );
                    assert!(p.position().is_zero() && h.position().is_zero());
                    assert_eq!(count(), 5);
                    // Unwind's single-leg fetch must NOT add a second dual-leg observation.
                    assert_eq!(c.metrics().valid_observations, obs_before_exit + 1);
                    let submitted = recovery.submitted_orders();
                    let rec = submitted.last().unwrap();
                    assert!(rec.reduce_only);
                    let book_a = if recover_hedge { ha } else { pa };
                    assert_eq!(
                        rec.limit_price,
                        protective_unwind_price(&book_b, rec.is_buy, slip).unwrap()
                    );
                    assert_ne!(
                        rec.limit_price,
                        protective_unwind_price(&book_a, rec.is_buy, slip).unwrap()
                    );

                    // Re-evaluate after unwind across all 6 variants.
                    let obs = c.metrics().valid_observations;
                    let eval_times: &[u64] = if persist == 0 { &[600] } else { &[600, 850] };
                    for &dt in eval_times {
                        let mut q = book_b.clone();
                        match variant {
                            "prior" => q = book_a.clone(),
                            "regressed" => q.source_ms = t0 + 450,
                            "conflict" => {
                                q.bid_sz += Decimal::ONE;
                                q.bids[0].1 = q.bid_sz;
                            }
                            "fresh" => q.source_ms = t0 + 550,
                            _ => {}
                        }
                        if variant != "equal_rx" {
                            q.receipt_ms = t0 + dt;
                        }
                        if recover_hedge {
                            p.set_book(book(t0 + dt, "99.78", "99.80"));
                            h.set_book(q);
                        } else {
                            h.set_book(book(t0 + dt, "100.32", "100.34"));
                            p.set_book(q);
                        }
                        let _ = c
                            .step_live(
                                &VirtualClock::new(t0 + dt),
                                |_, _, ts| Some(FxQuote::new(1.0, 1.0, ts)),
                                |_| None,
                            )
                            .await
                            .unwrap();
                    }
                    let after_flat = count() - 5;
                    let obs_added = c.metrics().valid_observations - obs;
                    if variant == "fresh" {
                        assert_eq!(
                            after_flat, 2,
                            "fresh must re-enter: first={first:?} fast={fast} persist={persist}"
                        );
                        assert!(!p.position().is_zero());
                    } else {
                        assert_eq!(
                            after_flat, 0,
                            "variant={variant} must not re-enter: first={first:?} fast={fast} persist={persist}"
                        );
                        assert!(p.position().is_zero());
                        if matches!(variant, "prior" | "regressed" | "conflict") {
                            assert_eq!(
                                obs_added, 0,
                                "variant={variant} must not add valid_observations"
                            );
                        }
                    }
                }
            }
        }
    }
}

/// Example multivenue portfolio config (`arcus_xyz_rklb`, 250ms persist, 2s toxicity age, 5s max
/// book age, 30s unwind cooldown) across 3.1s and 5.1s post-unwind gaps: duplicate, regressed, and
/// conflicting quotes MUST never re-enter or renew an expired duplicate's freshness.
#[tokio::test]
async fn example_portfolio_config_unwind_blocks_stale_duplicate_regressed_and_conflict_reentry() {
    let t0 = 1_780_000_000_000_u64;
    let example: PairPortfolioConfig = toml::from_str(include_str!(
        "../../config.pair_basis.multivenue_portfolio.example.toml"
    ))
    .unwrap();
    let (base_cfg, _) = example
        .expand_and_validate()
        .unwrap()
        .into_iter()
        .find(|(c, _)| c.pair_id == "arcus_xyz_rklb")
        .unwrap();
    for gap in [3_100_u64, 5_100] {
        for variant in [
            "prior",
            "equal_rx",
            "duplicate",
            "regressed",
            "conflict",
            "fresh",
        ] {
            let mut cfg = base_cfg.clone();
            cfg.dry_run = false;
            let slip = cfg.orphan_unwind_slippage_bps;
            let p = SimVenuePort::new(cfg.primary.clone(), 500.0).unwrap();
            let h = SimVenuePort::new(cfg.hedge.clone(), 500.0).unwrap();
            let mut c = PairBasisCoordinator::new(
                cfg,
                p.clone(),
                h.clone(),
                1_000.0,
                utc_day_from_ms(t0),
                None,
            )
            .unwrap();
            for dt in [0_u64, 250] {
                p.set_book(book(t0 + dt, "99.98", "100.00"));
                h.set_book(book(t0 + dt, "100.20", "100.22"));
                let _ = c
                    .step_live(
                        &VirtualClock::new(t0 + dt),
                        |_, _, ts| Some(FxQuote::new(1.0, 1.0, ts)),
                        |_| None,
                    )
                    .await
                    .unwrap();
            }
            let pa = book(t0 + 400, "100.10", "100.12");
            let ha = book(t0 + 400, "100.00", "100.02");
            p.set_book(pa.clone());
            h.set_book(ha);
            p.push_outcome(SimOrderOutcome::Reject("ioc_miss".into()));
            p.push_outcome(SimOrderOutcome::FillFull);
            let mut book_b = book(t0 + 500, "100.09", "100.11");
            book_b.source_ms = t0 + 490;
            let _ = c
                .step_live(
                    &VirtualClock::new(t0 + 500),
                    |_, _, ts| {
                        p.set_book(book_b.clone());
                        Some(FxQuote::new(1.0, 1.0, ts))
                    },
                    |_| None,
                )
                .await
                .unwrap();
            let rec = p.submitted_orders().last().unwrap().clone();
            assert_eq!(
                rec.limit_price,
                protective_unwind_price(&book_b, rec.is_buy, slip).unwrap()
            );
            assert_ne!(
                rec.limit_price,
                protective_unwind_price(&pa, rec.is_buy, slip).unwrap()
            );
            let before = p.submitted_orders().len() + h.submitted_orders().len();
            assert_eq!(before, 5);
            let obs = c.metrics().valid_observations;
            for dt in [500 + gap, 750 + gap] {
                let mut q = book_b.clone();
                match variant {
                    "prior" => q = pa.clone(),
                    "regressed" => q.source_ms = t0 + 450,
                    "conflict" => {
                        q.bid_sz += Decimal::ONE;
                        q.bids[0].1 = q.bid_sz;
                    }
                    "fresh" => q.source_ms = t0 + 500 + gap,
                    _ => {}
                }
                if variant != "equal_rx" {
                    q.receipt_ms = t0 + dt;
                }
                h.set_book(book(t0 + dt, "100.32", "100.34"));
                p.set_book(q);
                let _ = c
                    .step_live(
                        &VirtualClock::new(t0 + dt),
                        |_, _, ts| Some(FxQuote::new(1.0, 1.0, ts)),
                        |_| None,
                    )
                    .await
                    .unwrap();
            }
            let after_flat = p.submitted_orders().len() + h.submitted_orders().len() - before;
            let obs_added = c.metrics().valid_observations - obs;
            if variant == "fresh" {
                assert_eq!(after_flat, 2, "gap={gap} fresh must enter");
            } else {
                assert_eq!(after_flat, 0, "gap={gap} variant={variant} must not enter");
                if matches!(variant, "prior" | "regressed" | "conflict")
                    || (variant == "duplicate" && gap == 5_100)
                {
                    assert_eq!(obs_added, 0, "gap={gap} variant={variant} obs_added");
                }
            }
        }
    }
}

/// Edge-case regressions for unwind book handling: missing live fetch fallback, invalid/future
/// unwind timestamps (must not advance quote state or watermarks), entry-failure unwind, partial
/// Leg-2 fill triggering residual unwind, and `UncertainTimeout` fail-closed halt.
#[tokio::test]
async fn unwind_handles_fallback_invalid_future_entry_partial_and_uncertain_safely() {
    let t0 = 1_780_000_000_000_u64;

    // 1) Missing live fetch falls back to A; future/invalid unwind book does NOT poison state.
    for bad_kind in ["missing", "future_rx", "future_src"] {
        let a = mk_spec(VenueKind::Arcus, "NVDA-USD", 0.0, 2.25, None);
        let b = mk_spec(VenueKind::TradeXyz, "xyz:NVDA", 0.3, 0.90, None);
        let mut cfg = mk_cfg(a.clone(), b.clone());
        cfg.first_leg_override = Some(LegRole::Primary);
        cfg.orphan_unwind_cooldown_ms = 0;
        let p = SimVenuePort::new(a, 500.0).unwrap();
        let h = SimVenuePort::new(b, 500.0).unwrap();
        let mut c = PairBasisCoordinator::new(
            cfg,
            p.clone(),
            h.clone(),
            1_000.0,
            utc_day_from_ms(t0),
            None,
        )
        .unwrap();
        p.set_book(book(t0, "99.98", "100.00"));
        h.set_book(book(t0, "100.20", "100.22"));
        let _ = c
            .step_live(
                &VirtualClock::new(t0),
                |_, _, ts| Some(FxQuote::new(1.0, 1.0, ts)),
                |_| None,
            )
            .await
            .unwrap();
        let pa = book(t0 + 400, "100.10", "100.12");
        let ha = book(t0 + 400, "100.00", "100.02");
        p.set_book(pa);
        h.set_book(ha);
        h.push_outcome(SimOrderOutcome::Reject("ioc_miss".into()));
        h.push_outcome(SimOrderOutcome::FillFull);
        let out = c
            .step_live(
                &VirtualClock::new(t0 + 500),
                |_, _, ts| {
                    match bad_kind {
                        "missing" => h.clear_book(),
                        "future_rx" => {
                            let mut f = book(t0 + 5_000, "100.01", "100.03");
                            f.source_ms = t0 + 490;
                            h.set_book(f);
                        }
                        "future_src" => {
                            let mut f = book(t0 + 500, "100.01", "100.03");
                            f.source_ms = t0 + 50_000;
                            h.set_book(f);
                        }
                        _ => unreachable!(),
                    }
                    Some(FxQuote::new(1.0, 1.0, ts))
                },
                |_| None,
            )
            .await
            .unwrap();
        assert!(matches!(
            out,
            PairStepOutcome::PairedExecuted { kind: "exit", .. }
        ));
        assert!(p.position().is_zero() && h.position().is_zero());
        // A clean frame right after A (+400) at +450/+450 MUST still succeed (proving future/missing
        // unwind book did not poison hedge quote watermark to +5_000 or +50_000!).
        p.set_book(book(t0 + 600, "99.78", "99.80"));
        let mut h_next = book(t0 + 600, "100.05", "100.07");
        h_next.source_ms = t0 + 450;
        h.set_book(h_next);
        let out_next = c
            .step_live(
                &VirtualClock::new(t0 + 600),
                |_, _, ts| Some(FxQuote::new(1.0, 1.0, ts)),
                |_| None,
            )
            .await
            .unwrap();
        assert!(
            matches!(
                out_next,
                PairStepOutcome::PairedExecuted { kind: "enter", .. }
            ),
            "bad_kind={bad_kind} must not poison quote state: {out_next:?}"
        );
    }

    // 2) Entry-failure unwind AND partial Leg-2 fill unwind both record live book B and block
    //    duplicate/regressed re-entry, while UncertainTimeout halts fail-closed.
    for scenario in ["entry_unwind", "partial_leg2_unwind", "uncertain_unwind"] {
        let a = mk_spec(VenueKind::Arcus, "NVDA-USD", 0.0, 2.25, None);
        let b = mk_spec(VenueKind::TradeXyz, "xyz:NVDA", 0.3, 0.90, None);
        let mut cfg = mk_cfg(a.clone(), b.clone());
        cfg.first_leg_override = Some(LegRole::Primary);
        cfg.orphan_unwind_cooldown_ms = 0;
        if scenario == "partial_leg2_unwind" {
            // Ensure the 50% partial unwind clears `min_order_notional_usd = $10` at 99.95*(1-20bp).
            cfg.clip_usd = 24.0;
        }
        let p = SimVenuePort::new(a, 500.0).unwrap();
        let h = SimVenuePort::new(b, 500.0).unwrap();
        let mut c = PairBasisCoordinator::new(
            cfg,
            p.clone(),
            h.clone(),
            1_000.0,
            utc_day_from_ms(t0),
            None,
        )
        .unwrap();
        p.set_book(book(t0 + 400, "99.98", "100.00"));
        h.set_book(book(t0 + 400, "100.20", "100.22"));
        p.push_outcome(SimOrderOutcome::FillFull);
        match scenario {
            "entry_unwind" => {
                h.push_outcome(SimOrderOutcome::Reject("ioc_miss".into()));
                p.push_outcome(SimOrderOutcome::FillFull);
            }
            "partial_leg2_unwind" => {
                h.push_outcome(SimOrderOutcome::FillRatio(Decimal::new(5, 1)));
                p.push_outcome(SimOrderOutcome::FillFull);
            }
            "uncertain_unwind" => {
                h.push_outcome(SimOrderOutcome::Reject("ioc_miss".into()));
                p.push_outcome(SimOrderOutcome::UncertainTimeout);
            }
            _ => unreachable!(),
        }
        let mut book_b = book(t0 + 500, "99.95", "99.97");
        book_b.source_ms = t0 + 490;
        let out = c
            .step_live(
                &VirtualClock::new(t0 + 500),
                |_, _, ts| {
                    p.set_book(book_b.clone());
                    Some(FxQuote::new(1.0, 1.0, ts))
                },
                |_| None,
            )
            .await
            .unwrap();
        if scenario == "uncertain_unwind" {
            assert!(matches!(out, PairStepOutcome::HaltedUncertain { .. }));
            assert!(c.is_halted());
            continue;
        }
        assert!(matches!(
            out,
            PairStepOutcome::PairedExecuted { kind: "enter", orphan_unwound, .. }
                if orphan_unwound > Decimal::ZERO
        ));
        let before = p.submitted_orders().len() + h.submitted_orders().len();
        // Subsequent duplicate of B (rx bumped to +600) MUST NOT bypass refresh lock.
        let mut dup_b = book_b.clone();
        dup_b.receipt_ms = t0 + 600;
        p.set_book(dup_b);
        h.set_book(book(t0 + 600, "100.30", "100.32"));
        let out_dup = c
            .step_live(
                &VirtualClock::new(t0 + 600),
                |_, _, ts| Some(FxQuote::new(1.0, 1.0, ts)),
                |_| None,
            )
            .await
            .unwrap();
        assert!(
            matches!(out_dup, PairStepOutcome::Hold { ref reason } if reason == "awaiting_post_trade_refresh"),
            "scenario={scenario} duplicate must stay blocked: {out_dup:?}"
        );
        // Subsequent regressed source (+450 < +490) MUST be flagged as time regressed.
        let mut reg_b = book_b;
        reg_b.source_ms = t0 + 450;
        reg_b.receipt_ms = t0 + 650;
        p.set_book(reg_b);
        h.set_book(book(t0 + 650, "100.30", "100.32"));
        let out_reg = c
            .step_live(
                &VirtualClock::new(t0 + 650),
                |_, _, ts| Some(FxQuote::new(1.0, 1.0, ts)),
                |_| None,
            )
            .await
            .unwrap();
        assert!(
            matches!(out_reg, PairStepOutcome::Hold { ref reason } if reason == "primary_book_time_regressed"),
            "scenario={scenario} regressed must stay blocked: {out_reg:?}"
        );
        assert_eq!(
            p.submitted_orders().len() + h.submitted_orders().len(),
            before
        );
    }
}

/// Valid ordered Hedge orphan-unwind books MUST feed `hedge_mid_history` so a flash-jump that
/// triggered Leg-2 rejection still blocks immediate re-entry via `toxicity_hedge_jump_velocity`,
/// whereas a regressed Hedge unwind book MUST NOT poison jump history.
#[tokio::test]
async fn hedge_unwind_flash_jump_feeds_toxicity_history_while_regressed_unwind_does_not() {
    let t0 = 1_780_000_000_000_u64;
    for regressed_unwind in [false, true] {
        let a = mk_spec(VenueKind::Arcus, "NVDA-USD", 0.0, 2.25, None);
        let b = mk_spec(VenueKind::TradeXyz, "xyz:NVDA", 0.3, 0.90, None);
        let mut cfg = mk_cfg(a.clone(), b.clone());
        cfg.first_leg_override = Some(LegRole::Primary);
        cfg.toxicity_guard = BasisToxicityGuardConfig {
            enabled: true,
            jump_window_ms: 2_000,
            max_hedge_abs_move_bps: 30.0,
            ..BasisToxicityGuardConfig::default()
        };
        let p = SimVenuePort::new(a, 500.0).unwrap();
        let h = SimVenuePort::new(b, 500.0).unwrap();
        let mut c = PairBasisCoordinator::new(
            cfg,
            p.clone(),
            h.clone(),
            1_000.0,
            utc_day_from_ms(t0),
            None,
        )
        .unwrap();

        // Tick 0: paired entry at hedge mid 100.21.
        p.set_book(book(t0, "99.98", "100.00"));
        h.set_book(book(t0, "100.20", "100.22"));
        let _ = c
            .step_live(
                &VirtualClock::new(t0),
                |_, _, ts| Some(FxQuote::new(1.0, 1.0, ts)),
                |_| None,
            )
            .await
            .unwrap();

        // Tick 1 (+400): exit Leg-2 misses because Hedge flashed +80 bps to 100.81.
        p.set_book(book(t0 + 400, "100.10", "100.12"));
        h.set_book(book(t0 + 400, "100.00", "100.02"));
        h.push_outcome(SimOrderOutcome::Reject("ioc_miss".into()));
        h.push_outcome(SimOrderOutcome::FillFull);
        let mut flash_b = book(t0 + 500, "100.80", "100.82");
        flash_b.source_ms = if regressed_unwind { t0 + 300 } else { t0 + 490 };
        let out_exit = c
            .step_live(
                &VirtualClock::new(t0 + 500),
                |_, _, ts| {
                    h.set_book(flash_b.clone());
                    Some(FxQuote::new(1.0, 1.0, ts))
                },
                |_| None,
            )
            .await
            .unwrap();
        assert!(matches!(
            out_exit,
            PairStepOutcome::PairedExecuted { kind: "exit", .. }
        ));
        assert!(p.position().is_zero() && h.position().is_zero());

        // Tick 2 (+600, 100ms later inside 2_000ms jump window): Hedge snaps back to 100.21.
        p.set_book(book(t0 + 600, "99.98", "100.00"));
        h.set_book(book(t0 + 600, "100.20", "100.22"));
        let out_next = c
            .step_live(
                &VirtualClock::new(t0 + 600),
                |_, _, ts| Some(FxQuote::new(1.0, 1.0, ts)),
                |_| None,
            )
            .await
            .unwrap();
        if regressed_unwind {
            assert!(
                matches!(
                    out_next,
                    PairStepOutcome::PairedExecuted { kind: "enter", .. }
                ),
                "regressed hedge unwind must not poison jump history: {out_next:?}"
            );
        } else {
            assert!(
                matches!(out_next, PairStepOutcome::Hold { ref reason } if reason == "toxicity_hedge_jump_velocity"),
                "fresh +80 bps hedge unwind flash-jump must block re-entry: {out_next:?}"
            );
            assert_eq!(p.submitted_orders().len() + h.submitted_orders().len(), 5);
        }
    }
}
