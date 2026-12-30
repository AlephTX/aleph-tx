//! Permanent regressions for `review-229d631c`:
//! - P1-1: Passive Leg-1 supervision updates per-leg quote state, open-position valuation,
//!   post-trade refresh watermarks, and hedge jump-velocity history across fast & REST reads.
//! - P1-2: Exit quantity/notional rejection resets entry persistence arming immediately.
//! - P2-1: Confirmed `InvalidBook` hedge fills constrain open-position valuation fail-closed
//!   until a post-fill trusted hedge quote arrives (blocking pre-fill duplicates).
//! - P2-2: Entry clip sizing includes hedge mid in its denominator so post-fill marked notional
//!   never exceeds the reserved clip budget.

use super::*;
use crate::runtime::pair_basis_portfolio::{
    PairPortfolioConfig, SiblingBudgetSnapshot, portfolio_notional_entry_block_reason,
};
use crate::runtime::venue_port::OrderTimeInForce;
use crate::strategy::basis_core::BasisToxicityGuardConfig;
use aleph_domain::VirtualClock;
use rust_decimal::prelude::ToPrimitive;

fn mk_passive_slot(
    name: &str,
    first: LegRole,
    passive: bool,
) -> (
    PairBasisCoordinator<SimVenuePort, SimVenuePort>,
    SimVenuePort,
    SimVenuePort,
) {
    let a = mk_spec(VenueKind::Arcus, &format!("{name}-USD"), 0.0, 2.25, 0);
    let b = mk_spec(VenueKind::TradeXyz, &format!("xyz:{name}"), 0.30, 0.90, 0);
    let mut cfg = mk_cfg(a.clone(), b.clone(), false);
    cfg.first_leg_override = Some(first);
    cfg.pair_id = format!("passive_{name}");
    cfg.max_notional_usd = 60.0;
    cfg.max_total_notional_usd = 60.0;
    cfg.max_order_usd = 50.0;
    if passive {
        cfg.passive_exit_wait_ms = 500;
        cfg.passive_exit_ioc_bypass_edge_bp = Some(2.0);
        cfg.toxicity_guard = BasisToxicityGuardConfig {
            enabled: true,
            jump_window_ms: 1_000,
            max_hedge_abs_move_bps: 50.0,
            ..Default::default()
        };
    }
    let p = SimVenuePort::new(a, 500.0).unwrap();
    let h = SimVenuePort::new(b, 500.0).unwrap();
    let c = PairBasisCoordinator::new(
        cfg,
        p.clone(),
        h.clone(),
        1_000.0,
        utc_day_from_ms(T0),
        None,
    )
    .unwrap();
    (c, p, h)
}

fn example_rklb_cfg() -> PairBasisConfig {
    let example: PairPortfolioConfig = toml::from_str(include_str!(
        "../../config.pair_basis.multivenue_portfolio.example.toml"
    ))
    .unwrap();
    let (mut cfg, _) = example
        .expand_and_validate()
        .unwrap()
        .into_iter()
        .find(|(c, _)| c.pair_id == "arcus_xyz_rklb")
        .unwrap();
    cfg.dry_run = false;
    cfg
}

#[tokio::test]
async fn passive_supervision_primary_first_updates_valuation_and_jump_across_30_case_matrix() {
    let fx = |_: &str, _: &str, ts: u64| Some(FxQuote::new(1.0, 1.0, ts));
    for fast in [false, true] {
        for mode in [
            "decision",
            "watch",
            "watch_regressed",
            "watch_future",
            "watch_small",
        ] {
            for gate in ["portfolio", "primary", "hedge"] {
                let (mut c, p, h) = mk_passive_slot("NVDA", LegRole::Primary, true);
                let (sib, p1, h1) = mk_passive_slot("AAPL", LegRole::Primary, false);
                p.set_position(Decimal::new(2, 1));
                h.set_position(Decimal::new(-2, 1));
                c.reconcile_from_venues(T0 + 250).await.unwrap();
                if fast {
                    h.set_fast_book_max_age_ms(Some(5_000));
                }
                p.set_fast_terminal_push(true);
                p.push_outcome(SimOrderOutcome::RestUntilCanceled {
                    fill_on_cancel_ratio: Decimal::ZERO,
                });

                let mut a = book(T0 + 400, "100.00", "100.02");
                a.source_ms = T0 + 300;
                let mut b = if mode == "watch_small" {
                    book(T0 + 490, "100.18", "100.20")
                } else {
                    book(T0 + 490, "110.00", "110.02")
                };
                b.source_ms = if mode == "watch_regressed" {
                    T0 + 280
                } else {
                    T0 + 450
                };
                if mode == "watch_future" {
                    b.receipt_ms = T0 + 9_900;
                }
                p.set_book(book(T0 + 400, "100.03", "100.05"));
                h.set_book(if mode == "decision" { b.clone() } else { a });

                let start = std::time::Instant::now();
                let result = c
                    .step_live(
                        &VirtualClock::new(T0 + 500),
                        |_, _, ts| {
                            if !p.submitted_orders().is_empty() {
                                h.set_book(b.clone());
                            }
                            Some(FxQuote::new(1.0, 1.0, ts))
                        },
                        |_| None,
                    )
                    .await
                    .unwrap();
                let wait = start.elapsed().as_millis();
                assert_eq!(p.position(), Decimal::new(2, 1), "{mode} {result:?}");
                assert_eq!(p.position(), -h.position());
                if mode != "decision" {
                    assert_eq!(p.cancel_calls(), 1, "{mode} {result:?}");
                    assert!(wait < 400, "{mode} delayed cancel {wait}");
                    assert_eq!(p.submitted_orders()[0].tif, OrderTimeInForce::PostOnly);
                    if !fast {
                        assert_eq!(h.book_queries(), 2);
                    }
                }

                let seen = c.open_notional_usd();
                let mut coords = [c, sib];
                p1.set_book(book(T0 + 510, "99.98", "100.00"));
                h1.set_book(book(T0 + 510, "100.20", "100.22"));
                let s = SiblingBudgetSnapshot::capture(
                    &coords,
                    1,
                    coords[1].config().primary.venue.as_str(),
                    coords[1].config().hedge.venue.as_str(),
                );
                let _ = coords[1]
                    .step_live_with_valuation(&VirtualClock::new(T0 + 510), fx, |ts, v| {
                        let (win, agg, op, oh) = s.with_slot(v);
                        portfolio_notional_entry_block_reason(
                            win,
                            ts,
                            agg,
                            20.0,
                            if gate == "portfolio" { 41.0 } else { 90.0 },
                            gate != "primary" || op + 20.0 <= 41.0,
                            gate != "hedge" || oh + 20.0 <= 41.0,
                        )
                    })
                    .await
                    .unwrap();
                let sib_orders = p1.submitted_orders().len() + h1.submitted_orders().len();

                p.set_book(book(T0 + 600, "99.98", "100.00"));
                h.set_book(book(T0 + 600, "100.20", "100.22"));
                let pre = p.submitted_orders().len() + h.submitted_orders().len();
                let action = coords[0]
                    .step_live(&VirtualClock::new(T0 + 600), fx, |_| None)
                    .await
                    .unwrap();
                let added = p.submitted_orders().len() + h.submitted_orders().len() - pre;

                match mode {
                    "decision" | "watch" => {
                        assert!(
                            (seen - 22.002).abs() < 1e-6,
                            "fast={fast} mode={mode} gate={gate}: seen={seen}"
                        );
                        assert_eq!(
                            sib_orders, 0,
                            "fast={fast} mode={mode} gate={gate}: sibling breached $41 cap"
                        );
                        assert_eq!(
                            action,
                            PairStepOutcome::Hold {
                                reason: "toxicity_hedge_jump_velocity".to_owned()
                            },
                            "fast={fast} mode={mode} gate={gate}: missed jump guard"
                        );
                        assert_eq!(added, 0);
                    }
                    "watch_regressed" | "watch_future" => {
                        assert!(
                            (seen - 20.002).abs() < 1e-6,
                            "fast={fast} mode={mode}: abnormal book polluted valuation to {seen}"
                        );
                        assert_eq!(sib_orders, 2);
                        assert!(
                            matches!(
                                action,
                                PairStepOutcome::PairedExecuted { kind: "enter", .. }
                            ),
                            "fast={fast} mode={mode}: abnormal book poisoned jump history: {action:?}"
                        );
                        assert_eq!(added, 2);
                    }
                    "watch_small" => {
                        assert!((seen - 20.038).abs() < 1e-6);
                        assert_eq!(sib_orders, 2);
                        assert!(
                            matches!(
                                action,
                                PairStepOutcome::PairedExecuted { kind: "enter", .. }
                            ),
                            "fast={fast} mode=watch_small: false jump block: {action:?}"
                        );
                        assert_eq!(added, 2);
                    }
                    _ => unreachable!(),
                }
            }
        }
    }
}

#[tokio::test]
async fn passive_supervision_example_rklb_blocks_regressed_conflict_and_race_repoll_across_24_case_matrix()
 {
    let fx = |_: &str, _: &str, ts: u64| Some(FxQuote::new(1.0, 1.0, ts));
    for fast in [false, true] {
        for race in [false, true] {
            for mode in [
                "seen",
                "repoll",
                "conflict",
                "regressed",
                "fresh",
                "below_floor",
            ] {
                let cfg = example_rklb_cfg();
                assert_eq!(cfg.first_leg_override, Some(LegRole::Hedge));
                assert!(
                    cfg.post_trade_refresh_lock
                        && cfg.toxicity_guard.enabled
                        && cfg.persist_ms == 250
                        && cfg.passive_exit_wait_ms == 3_500
                );
                let p = SimVenuePort::new(cfg.primary.clone(), 500.0).unwrap();
                let h = SimVenuePort::new(cfg.hedge.clone(), 500.0).unwrap();
                let mut c = PairBasisCoordinator::new(
                    cfg,
                    p.clone(),
                    h.clone(),
                    1_000.0,
                    utc_day_from_ms(T0),
                    None,
                )
                .unwrap();
                let q = Decimal::new(15, 2);
                p.set_position(q);
                h.set_position(-q);
                c.reconcile_from_venues(T0 + 250).await.unwrap();
                if fast {
                    p.set_fast_book_max_age_ms(Some(5_000));
                }
                h.set_fast_terminal_push(true);
                h.set_tick_size(Decimal::new(1, 2));
                h.push_outcome(SimOrderOutcome::RestUntilCanceled {
                    fill_on_cancel_ratio: if race { Decimal::ONE } else { Decimal::ZERO },
                });
                p.set_book(book(T0 + 400, "100.03", "100.05"));
                h.set_book(book(T0 + 400, "100.00", "100.02"));
                let b = book(T0 + 490, "99.96", "99.98");

                let start = std::time::Instant::now();
                let res = c
                    .step_live(
                        &VirtualClock::new(T0 + 500),
                        |_, _, ts| {
                            if !h.submitted_orders().is_empty() {
                                p.set_book(b.clone());
                            }
                            Some(FxQuote::new(1.0, 1.0, ts))
                        },
                        |_| None,
                    )
                    .await
                    .unwrap();
                let wait = start.elapsed().as_millis();
                assert_eq!(h.cancel_calls(), 1, "{res:?} {mode}");
                assert!(wait < 1_000);
                assert_eq!(h.submitted_orders()[0].tif, OrderTimeInForce::PostOnly);
                assert_eq!(
                    p.position(),
                    if race { Decimal::ZERO } else { q },
                    "{res:?}"
                );
                assert_eq!(p.position(), -h.position());
                if !fast {
                    assert_eq!(p.book_queries(), if race { 3 } else { 2 });
                }
                if race {
                    assert_eq!(p.submitted_orders().len(), 1);
                    assert!(p.submitted_orders()[0].limit_price <= b.bid_px);
                }

                let pre = p.submitted_orders().len() + h.submitted_orders().len();
                let mut steps = Vec::new();
                for dt in [600_u64, 850] {
                    let mut replay = b.clone();
                    if mode != "seen" {
                        replay.receipt_ms = T0 + dt;
                    }
                    if mode == "regressed" {
                        replay.source_ms = T0 + 455;
                    }
                    if mode == "conflict" {
                        replay.bid_sz += Decimal::ONE;
                        replay.bids[0].1 = replay.bid_sz;
                    }
                    if matches!(mode, "fresh" | "below_floor") {
                        replay.source_ms = T0 + dt;
                    }
                    p.set_book(replay);
                    // Keep the original 14 bp book as a negative control. The other
                    // cases need headroom after protecting the second leg and fees.
                    let (bid, ask) = if mode == "below_floor" {
                        ("100.12", "100.14")
                    } else {
                        // 16 bp cross, below the 15 bp mid-move limit.
                        ("100.14", "100.16")
                    };
                    h.set_book(book(T0 + dt, bid, ask));
                    let out = c
                        .step_live(&VirtualClock::new(T0 + dt), fx, |_| None)
                        .await
                        .unwrap();
                    steps.push(match out {
                        PairStepOutcome::PairedExecuted { kind, .. } => kind.to_owned(),
                        PairStepOutcome::Hold { reason } => reason,
                        other => format!("other:{other:?}"),
                    });
                }
                let added = p.submitted_orders().len() + h.submitted_orders().len() - pre;

                match mode {
                    "regressed" => {
                        assert_eq!(added, 0, "fast={fast} race={race} regressed: {steps:?}");
                        assert!(
                            steps.iter().all(|s| s == "primary_book_time_regressed"),
                            "fast={fast} race={race} regressed: {steps:?}"
                        );
                    }
                    "conflict" => {
                        assert_eq!(added, 0, "fast={fast} race={race} conflict: {steps:?}");
                        assert!(
                            steps.iter().all(|s| s == "primary_book_same_ms_conflict"),
                            "fast={fast} race={race} conflict: {steps:?}"
                        );
                    }
                    "seen" | "repoll" if race => {
                        assert_eq!(added, 0, "fast={fast} race=true {mode}: {steps:?}");
                        assert!(
                            steps.iter().all(|s| s == "awaiting_post_trade_refresh"),
                            "fast={fast} race=true {mode}: {steps:?}"
                        );
                    }
                    "below_floor" => {
                        assert_eq!(added, 0, "fast={fast} race={race} below_floor: {steps:?}");
                        assert_eq!(
                            steps.last().map(String::as_str),
                            Some("entry_net_edge_floor")
                        );
                    }
                    "fresh" => {
                        assert_eq!(added, 2, "fast={fast} race={race} fresh: {steps:?}");
                        assert_eq!(steps.last().map(String::as_str), Some("enter"));
                    }
                    "seen" | "repoll" => {
                        // Zero-fill passive cancel does not mark `b` as traded; unchanged duplicate allowed.
                        assert_eq!(steps.last().map(String::as_str), Some("enter"));
                    }
                    _ => unreachable!(),
                }
            }
        }
    }
}

#[tokio::test]
async fn exit_qty_rejection_resets_entry_persistence_across_12_case_matrix_and_controls() {
    let fx = |_: &str, _: &str, ts: u64| Some(FxQuote::new(1.0, 1.0, ts));
    for mode in ["continuous", "neutral", "thin", "tiny"] {
        for hold in [249_u64, 250, 251] {
            let cfg = example_rklb_cfg();
            let p = SimVenuePort::new(cfg.primary.clone(), 500.0).unwrap();
            let h = SimVenuePort::new(cfg.hedge.clone(), 500.0).unwrap();
            let mut c = PairBasisCoordinator::new(
                cfg,
                p.clone(),
                h.clone(),
                1_000.0,
                utc_day_from_ms(T0),
                None,
            )
            .unwrap();
            let q = Decimal::new(15, 2);
            p.set_position(q);
            h.set_position(-q);
            c.reconcile_from_venues(T0).await.unwrap();

            let mut steps = Vec::new();
            let mut order_counts = Vec::new();
            for dt in [100, 200, 100 + hold, 100 + hold + 249, 100 + hold + 250] {
                let mut pb = book(T0 + dt, "99.78", "99.80");
                if dt == 200 {
                    if mode == "neutral" {
                        pb = book(T0 + dt, "100.00", "100.02");
                    } else if mode != "continuous" {
                        pb = book(T0 + dt, "100.10", "100.12");
                        pb.bid_sz = if mode == "tiny" {
                            Decimal::new(1, 4)
                        } else {
                            Decimal::new(1, 2)
                        };
                        pb.bids[0].1 = pb.bid_sz;
                    }
                }
                p.set_book(pb);
                h.set_book(book(T0 + dt, "100.00", "100.02"));
                let out = c
                    .step_live(&VirtualClock::new(T0 + dt), fx, |_| None)
                    .await
                    .unwrap();
                steps.push(match out {
                    PairStepOutcome::PairedExecuted { kind, .. } => kind.to_owned(),
                    PairStepOutcome::Hold { reason } => reason,
                    other => format!("other:{other:?}"),
                });
                order_counts.push(p.submitted_orders().len() + h.submitted_orders().len());
            }

            if mode == "continuous" {
                let expected_idx = if hold >= 250 { 2 } else { 3 };
                assert_eq!(
                    steps[expected_idx], "enter",
                    "continuous hold={hold} must enter cleanly: {steps:?}"
                );
                assert_eq!(order_counts[expected_idx], 2);
            } else {
                // Flip into neutral/thin/tiny exit territory MUST reset persistence so recovery
                // requires a full fresh 250ms wait (never firing at index 2 or index 3!).
                assert_eq!(
                    order_counts[2], 0,
                    "mode={mode} hold={hold} fired early at recovery: {steps:?}"
                );
                assert_eq!(
                    order_counts[3], 0,
                    "mode={mode} hold={hold} fired early at +249ms: {steps:?}"
                );
                assert_eq!(
                    steps[4], "enter",
                    "mode={mode} hold={hold} failed to fire at +250ms: {steps:?}"
                );
                assert_eq!(order_counts[4], 2);
            }
        }
    }

    // Flat-slot & persist_ms=0 controls keep exact normal entry behavior.
    for persist_ms in [0_u64, 250] {
        let mut cfg = example_rklb_cfg();
        cfg.persist_ms = persist_ms;
        let p = SimVenuePort::new(cfg.primary.clone(), 500.0).unwrap();
        let h = SimVenuePort::new(cfg.hedge.clone(), 500.0).unwrap();
        let mut c = PairBasisCoordinator::new(
            cfg,
            p.clone(),
            h.clone(),
            1_000.0,
            utc_day_from_ms(T0),
            None,
        )
        .unwrap();
        let dts: &[u64] = if persist_ms == 0 { &[100] } else { &[100, 350] };
        let mut last = None;
        for &dt in dts {
            p.set_book(book(T0 + dt, "99.78", "99.80"));
            h.set_book(book(T0 + dt, "100.00", "100.02"));
            last = Some(
                c.step_live(&VirtualClock::new(T0 + dt), fx, |_| None)
                    .await
                    .unwrap(),
            );
        }
        assert!(matches!(
            last,
            Some(PairStepOutcome::PairedExecuted { kind: "enter", .. })
        ));
    }
}

#[tokio::test]
async fn entry_clip_sizing_covers_post_fill_hedge_mid_valuation_in_both_directions() {
    let fx = |_: &str, _: &str, ts: u64| Some(FxQuote::new(1.0, 1.0, ts));
    for cap in [19.99, 20.0, 20.02] {
        for ask in ["20.001", "20.04"] {
            let cfg = example_rklb_cfg();
            let clip = cfg.clip_usd;
            assert_eq!(clip, 20.0);
            let p = SimVenuePort::new(cfg.primary.clone(), 500.0).unwrap();
            let h = SimVenuePort::new(cfg.hedge.clone(), 500.0).unwrap();
            let mut c = PairBasisCoordinator::new(
                cfg,
                p.clone(),
                h.clone(),
                1_000.0,
                utc_day_from_ms(T0),
                None,
            )
            .unwrap();
            let s = SiblingBudgetSnapshot::capture(
                std::slice::from_ref(&c),
                0,
                c.config().primary.venue.as_str(),
                c.config().hedge.venue.as_str(),
            );
            for dt in [0_u64, 250] {
                p.set_book(book(T0 + dt, "19.958", "19.96"));
                h.set_book(book(T0 + dt, "20.00", ask));
                let _ = c
                    .step_live_with_valuation(&VirtualClock::new(T0 + dt), fx, |ts, v| {
                        let (win, agg, _, _) = s.with_slot(v);
                        portfolio_notional_entry_block_reason(win, ts, agg, clip, cap, true, true)
                    })
                    .await
                    .unwrap();
            }
            let orders = p.submitted_orders().len() + h.submitted_orders().len();
            let marked = c.open_notional_usd();
            if cap < clip {
                assert_eq!(orders, 0, "cap={cap} ask={ask} should block");
                assert_eq!(marked, 0.0);
            } else {
                assert_eq!(orders, 2, "cap={cap} ask={ask} should enter");
                assert!(
                    marked <= clip + 1e-9 && marked <= cap + 1e-9,
                    "cap={cap} ask={ask}: marked={marked} exceeded clip={clip}/cap={cap}"
                );
            }
        }
    }

    // Reverse direction (short primary / long hedge) also stays bounded by clip_usd at hedge mid.
    let cfg = example_rklb_cfg();
    let clip = cfg.clip_usd;
    let p = SimVenuePort::new(cfg.primary.clone(), 500.0).unwrap();
    let h = SimVenuePort::new(cfg.hedge.clone(), 500.0).unwrap();
    let mut c = PairBasisCoordinator::new(
        cfg,
        p.clone(),
        h.clone(),
        1_000.0,
        utc_day_from_ms(T0),
        None,
    )
    .unwrap();
    let s = SiblingBudgetSnapshot::capture(
        std::slice::from_ref(&c),
        0,
        c.config().primary.venue.as_str(),
        c.config().hedge.venue.as_str(),
    );
    for dt in [0_u64, 250] {
        p.set_book(book(T0 + dt, "20.04", "20.042"));
        h.set_book(book(T0 + dt, "19.96", "20.00"));
        let _ = c
            .step_live_with_valuation(&VirtualClock::new(T0 + dt), fx, |ts, v| {
                let (win, agg, _, _) = s.with_slot(v);
                portfolio_notional_entry_block_reason(win, ts, agg, clip, 20.0, true, true)
            })
            .await
            .unwrap();
    }
    assert_eq!(p.submitted_orders().len() + h.submitted_orders().len(), 2);
    assert!(c.open_notional_usd() <= clip + 1e-9);
}

#[tokio::test]
async fn invalid_book_hedge_fill_constrains_valuation_before_repoll_across_24_case_matrix() {
    let fx = |_: &str, _: &str, ts: u64| Some(FxQuote::new(1.0, 1.0, ts));
    for rx in [380_u64, 500, 900, 0] {
        for mode in ["immediate", "repoll"] {
            for gate in ["portfolio", "primary", "hedge"] {
                let (mut c, p, h) = mk_passive_slot("NVDA", LegRole::Primary, false);
                let (sib, p1, h1) = mk_passive_slot("AAPL", LegRole::Primary, false);
                p.set_position(Decimal::new(4, 1));
                h.set_position(Decimal::new(-4, 1));
                c.reconcile_from_venues(T0 + 250).await.unwrap();

                let mut pa = book(T0 + 400, "100.10", "100.12");
                pa.bid_sz = Decimal::new(2, 1);
                pa.bids[0].1 = pa.bid_sz;
                let mut ha = book(T0 + 400, "100.00", "100.02");
                ha.source_ms = T0 + 300;
                p.set_book(pa);
                h.set_book(ha);
                h.push_outcome(SimOrderOutcome::Reject("ioc_miss".into()));
                h.push_outcome(SimOrderOutcome::FillFull);

                let mut b = book(T0 + rx, "110.00", "110.02");
                b.source_ms = T0 + 350;
                let out = c
                    .step_live(
                        &VirtualClock::new(T0 + 500),
                        |_, _, ts| {
                            h.set_book(b.clone());
                            Some(FxQuote::new(1.0, 1.0, ts))
                        },
                        |_| None,
                    )
                    .await
                    .unwrap();
                assert!(
                    matches!(
                        out,
                        PairStepOutcome::PairedExecuted {
                            kind: "exit",
                            orphan_unwound,
                            residual,
                            second_avg_px: Some(px),
                            ..
                        } if orphan_unwound > Decimal::ZERO
                            && residual.is_zero()
                            && px == Decimal::new(11002, 2)
                    ),
                    "rx={rx} mode={mode}: {out:?}"
                );
                assert_eq!(p.position(), Decimal::new(2, 1));
                assert_eq!(p.position(), -h.position());
                let actual = p.position().to_f64().unwrap() * 110.01;
                assert!(
                    c.open_notional_usd() >= actual - 1e-6,
                    "rx={rx}: immediate open_notional={} < {actual}",
                    c.open_notional_usd()
                );
                if rx == 900 {
                    assert!(
                        c.open_valuation_valid_window().is_none(),
                        "future-rx InvalidBook hedge fill must mark valid_window fail-closed"
                    );
                }

                if mode == "repoll" {
                    b.receipt_ms = T0 + 600;
                    p.set_book(book(T0 + 600, "110.00", "110.02"));
                    h.set_book(b);
                    let _ = c
                        .step_live(&VirtualClock::new(T0 + 600), fx, |_| None)
                        .await
                        .unwrap();
                    assert!(
                        c.open_valuation_valid_window().is_some(),
                        "rx={rx}: valid repoll must heal valid_window"
                    );
                }
                assert!(c.open_notional_usd() >= actual - 1e-6);

                let mut coords = [c, sib];
                p1.set_book(book(T0 + 600, "99.98", "100.00"));
                h1.set_book(book(T0 + 600, "100.20", "100.22"));
                let s = SiblingBudgetSnapshot::capture(
                    &coords,
                    1,
                    coords[1].config().primary.venue.as_str(),
                    coords[1].config().hedge.venue.as_str(),
                );
                let _ = coords[1]
                    .step_live_with_valuation(&VirtualClock::new(T0 + 600), fx, |ts, v| {
                        let (win, agg, op, oh) = s.with_slot(v);
                        portfolio_notional_entry_block_reason(
                            win,
                            ts,
                            agg,
                            20.0,
                            if gate == "portfolio" { 41.0 } else { 90.0 },
                            gate != "primary" || op + 20.0 <= 41.0,
                            gate != "hedge" || oh + 20.0 <= 41.0,
                        )
                    })
                    .await
                    .unwrap();
                let orders = p1.submitted_orders().len() + h1.submitted_orders().len();
                assert_eq!(
                    orders, 0,
                    "rx={rx} mode={mode} gate={gate}: sibling breached $41 cap"
                );
            }
        }
    }

    // Adversarial check: pre-unwind duplicate A (eff_rx=400 < unwind_ms=500) cannot clear
    // unverified_until_rx_ms or drop open_notional; a genuine post-unwind Fresh quote heals it.
    let (mut c, p, h) = mk_passive_slot("NVDA", LegRole::Primary, false);
    let (sib, p1, h1) = mk_passive_slot("AAPL", LegRole::Primary, false);
    p.set_position(Decimal::new(4, 1));
    h.set_position(Decimal::new(-4, 1));
    c.reconcile_from_venues(T0 + 250).await.unwrap();
    let mut pa = book(T0 + 400, "100.10", "100.12");
    pa.bid_sz = Decimal::new(2, 1);
    pa.bids[0].1 = pa.bid_sz;
    let mut ha = book(T0 + 400, "100.00", "100.02");
    ha.source_ms = T0 + 300;
    p.set_book(pa);
    h.set_book(ha.clone());
    h.push_outcome(SimOrderOutcome::Reject("ioc_miss".into()));
    h.push_outcome(SimOrderOutcome::FillFull);
    let mut stale_future = book(T0 + 900, "110.00", "110.02");
    stale_future.source_ms = T0 + 250;
    let _ = c
        .step_live(
            &VirtualClock::new(T0 + 500),
            |_, _, ts| {
                h.set_book(stale_future.clone());
                Some(FxQuote::new(1.0, 1.0, ts))
            },
            |_| None,
        )
        .await
        .unwrap();
    assert!(c.open_valuation_valid_window().is_none());
    assert!((c.open_notional_usd() - 22.004).abs() < 1e-6);

    // Re-poll pre-unwind A (source=300, eff_rx=400 < 500): MUST stay fail-closed and keep $22.004.
    let mut ha_repoll = ha;
    ha_repoll.receipt_ms = T0 + 600;
    p.set_book(book(T0 + 600, "100.00", "100.02"));
    h.set_book(ha_repoll);
    let _ = c
        .step_live(&VirtualClock::new(T0 + 600), fx, |_| None)
        .await
        .unwrap();
    assert!(c.open_valuation_valid_window().is_none());
    assert!((c.open_notional_usd() - 22.004).abs() < 1e-6);

    // Post-unwind Fresh quote (source=550, rx=700 >= 500) heals valid_window and permits sibling under $60 cap.
    let mut h_fresh = book(T0 + 700, "100.00", "100.02");
    h_fresh.source_ms = T0 + 550;
    p.set_book(book(T0 + 700, "100.00", "100.02"));
    h.set_book(h_fresh);
    let _ = c
        .step_live(&VirtualClock::new(T0 + 700), fx, |_| None)
        .await
        .unwrap();
    assert!(c.open_valuation_valid_window().is_some());
    assert!((c.open_notional_usd() - 20.002).abs() < 1e-6);

    let mut coords = [c, sib];
    p1.set_book(book(T0 + 700, "99.98", "100.00"));
    h1.set_book(book(T0 + 700, "100.20", "100.22"));
    let s = SiblingBudgetSnapshot::capture(
        &coords,
        1,
        coords[1].config().primary.venue.as_str(),
        coords[1].config().hedge.venue.as_str(),
    );
    let sib_out = coords[1]
        .step_live_with_valuation(&VirtualClock::new(T0 + 700), fx, |ts, v| {
            let (win, agg, _, _) = s.with_slot(v);
            portfolio_notional_entry_block_reason(win, ts, agg, 20.0, 60.0, true, true)
        })
        .await
        .unwrap();
    assert!(matches!(
        sib_out,
        PairStepOutcome::PairedExecuted { kind: "enter", .. }
    ));
}
