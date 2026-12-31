//! Milestone 24 live & shadow end-to-end regression tests covering:
//! - Pillar 24A: L2-feasible partial-tranche + downsized-challenger co-sizing (`allow_downsized_challenger`)
//!   with exact challenger rescoring on downsized clips and `allow_downsized_challenger = false` control.
//! - Pillar 24B: Structured `RotationAttributionSummary` across Live (`realized_edge_bps` slippage),
//!   Shadow (`PortfolioShadowReport::with_rotation_attribution` + serde omission when empty), and
//!   multi-poll passive preemption (`T0 -> T1` executed vs vanished-challenger non-attribution).

use super::*;
use crate::daily_loss::{DailyLossGuard, utc_day_from_ms};
use crate::runtime::pair_basis_portfolio::{
    PortfolioFlatRankingMode, PortfolioLoopPolicy, PortfolioNotionalCapBasis, PortfolioRiskCaps,
};
use crate::runtime::venue_port::{
    VenueAccountState, VenueKind, VenueMarketSpec,
    adapters::{SimOrderOutcome, SimVenuePort},
};
use crate::strategy::basis_core::NormalizedLegBook;
use crate::strategy::basis_rotation::CapRotationConfig;
use crate::strategy::pair_basis::{
    FxQuote, OrderIdentityScope, PairBasisCoordinator, PairStepOutcome,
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

fn spec(venue: VenueKind, market: &str, min_notional_usd: f64) -> VenueMarketSpec {
    let mut s = test_spec(venue, market);
    s.settlement_currency = Some("USDC".to_owned());
    s.taker_fee_bps = 0.0;
    s.maker_fee_bps = 0.0;
    s.step_size = dec("0.1");
    s.min_order_size = dec("0.1");
    s.min_order_notional_usd = min_notional_usd;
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
    sym: &str,
    clip_usd: f64,
    max_notional_usd: f64,
    min_order_notional_usd: f64,
    passive_wait_ms: u64,
    dry_run: bool,
) -> crate::strategy::pair_basis::PairBasisConfig {
    let mut cfg = test_cfg(
        pair_id,
        spec(
            VenueKind::TradeXyz,
            &format!("xyz:{sym}"),
            min_order_notional_usd,
        ),
        spec(
            VenueKind::Entropy,
            &format!("io:{sym}"),
            min_order_notional_usd,
        ),
    );
    cfg.dry_run = dry_run;
    cfg.entry_bp = 5.0;
    cfg.exit_bp = 2.0;
    cfg.max_entry_bp = 500.0;
    cfg.persist_ms = 0;
    cfg.clip_usd = clip_usd;
    cfg.max_notional_usd = max_notional_usd;
    cfg.max_order_usd = max_notional_usd * 1.1;
    cfg.max_total_notional_usd = max_notional_usd;
    cfg.slippage_bps = 15.0;
    cfg.post_trade_refresh_lock = false;
    cfg.passive_exit_wait_ms = passive_wait_ms;
    cfg.non_blocking_passive_supervision = passive_wait_ms > 0;
    cfg
}

fn set_pair_books(
    coord: &PairBasisCoordinator<SimVenuePort, SimVenuePort>,
    ts: u64,
    p_px: (&str, &str),
    h_px: (&str, &str),
) {
    coord
        .primary_port()
        .set_book(flat_book(ts, p_px.0, p_px.1, "20"));
    coord
        .hedge_port()
        .set_book(flat_book(ts, h_px.0, h_px.1, "20"));
}

fn mk_telemetry(
    coords: &[PairBasisCoordinator<SimVenuePort, SimVenuePort>],
    caps: PortfolioRiskCaps,
    t0: u64,
) -> PortfolioTelemetry {
    let mut tele = PortfolioTelemetry::new_shadow(coords, caps, t0);
    let acct = VenueAccountState {
        equity_usd: 2_000.0,
        available_margin_usd: 2_000.0,
        position_qty: Decimal::ZERO,
        open_orders_count: 0,
        observed_at_ms: t0,
        is_authoritative: true,
    };
    for venue in ["trade_xyz", "entropy"] {
        tele.record_venue_account(venue, &acct);
    }
    tele.finalize_session_start();
    tele
}

#[tokio::test]
async fn m24_p24a_live_and_shadow_cosizing_and_structured_attribution() {
    for dry_run in [false, true] {
        for allow_downsized in [false, true] {
            let t0 = 1_767_200_000_000_u64;
            let clock = StepClock::new(t0);
            let scope = OrderIdentityScope::portfolio("m24_cosize");
            let caps = PortfolioRiskCaps {
                portfolio_max_notional_usd: 300.0,
                max_venue_margin_util: 0.90,
                max_venue_leverage: 10.0,
            };

            // SYM_A builds 3 clips ($300) while live; for shadow we build position in live mode
            // and flip to dry_run on the rotation tick via a second coordinator? Simpler: build
            // SYM_A using a live coordinator, or test live execution directly and shadow signal
            // via build_portfolio_shadow_report! Wait: in shadow mode, coords[0] can hold an
            // existing position if opened before dry_run or we test live full flow + shadow signal.
            let cfg_a = mk_cfg("xyz_a", "A", 100.0, 350.0, 10.0, 0, false);
            let cfg_b = mk_cfg("xyz_b", "B", 200.0, 300.0, 100.0, 0, dry_run);
            let (pa, ha) = (
                SimVenuePort::new(cfg_a.primary.clone(), 1_000.0).unwrap(),
                SimVenuePort::new(cfg_a.hedge.clone(), 1_000.0).unwrap(),
            );
            let (pb, hb) = (
                SimVenuePort::new(cfg_b.primary.clone(), 1_000.0).unwrap(),
                SimVenuePort::new(cfg_b.hedge.clone(), 1_000.0).unwrap(),
            );
            for port in [&pa, &ha, &pb, &hb] {
                port.set_fast_book_max_age_ms(Some(5_000));
            }
            let mut coords = vec![
                PairBasisCoordinator::new_for_portfolio(
                    cfg_a,
                    pa,
                    ha,
                    1_000.0,
                    utc_day_from_ms(t0),
                    None,
                    scope,
                )
                .unwrap(),
                PairBasisCoordinator::new_for_portfolio(
                    cfg_b,
                    pb,
                    hb,
                    1_000.0,
                    utc_day_from_ms(t0),
                    None,
                    scope,
                )
                .unwrap(),
            ];
            let tele = mk_telemetry(&coords, caps, t0);
            let dl = DailyLossGuard::open(None, 0.50, 4_000.0, utc_day_from_ms(t0)).unwrap();
            let pass = SlotPass::new(2);
            let retry = vec![0_u64; 2];
            let mut fx = |_: &str, _: &str, ts: u64| Some(FxQuote::new(1.0, 1.0, ts));
            let mut fx_b = vec![BTreeMap::new(); 2];
            let mut last_fx = vec![None; 2];
            let mut bud_b = vec![BTreeMap::new(); 2];

            // Build 3 clips on SYM_A (3.0 units @ ~$100 = $300 one-side, saturating $300 cap).
            let mut policy = PortfolioLoopPolicy {
                notional_cap_basis: PortfolioNotionalCapBasis::LegacyOneSide,
                flat_ranking_mode: PortfolioFlatRankingMode::NetEdgeBps,
                cap_rotation: CapRotationConfig::default(),
                ..Default::default()
            };
            let mut rot_state = PortfolioRotationState::new(2);
            for step in 0..3_u64 {
                let ts = t0 + step * 1_000;
                clock.set(ts);
                set_pair_books(&coords[0], ts, ("99.78", "99.80"), ("99.98", "100.00"));
                set_pair_books(&coords[1], ts, ("99.99", "100.01"), ("99.99", "100.01"));
                step_portfolio_shadow_tick_with_rotation(
                    &mut coords,
                    &pass,
                    &tele,
                    &dl,
                    caps,
                    policy,
                    &retry,
                    &mut rot_state,
                    &clock,
                    &mut fx,
                    &mut fx_b,
                    &mut last_fx,
                    &mut bud_b,
                )
                .await
                .unwrap();
            }
            assert_eq!(coords[0].core().inv_primary(), dec("3.0"));
            assert_eq!(coords[1].core().inv_primary(), Decimal::ZERO);

            // Refresh valuation window before t_rot (within 5_000 ms max_book_age_ms), then at
            // t_rot: SYM_A close book has 1.2 qty @ 99.98 (-2 bp vs H ask 100.00, clean!)
            // and deeper L2 @ 99.74 (-11.6 bp across 2.0 qty < -10 floor, beyond slippage_bps).
            // SYM_B requests $200 (min $100) with +20 bp edge!
            let t_rot = t0 + 6_500;
            clock.set(t_rot);
            coords[0].primary_port().set_book(NormalizedLegBook {
                source_ms: t_rot,
                receipt_ms: t_rot,
                bid_px: dec("99.98"),
                bid_sz: dec("1.2"),
                ask_px: dec("100.02"),
                ask_sz: dec("10"),
                bids: vec![(dec("99.98"), dec("1.2")), (dec("99.74"), dec("10"))],
                asks: vec![(dec("100.02"), dec("10"))],
            });
            coords[0]
                .hedge_port()
                .set_book(flat_book(t_rot, "99.98", "100.00", "20"));
            set_pair_books(&coords[1], t_rot, ("99.78", "99.80"), ("99.98", "100.00"));

            policy.cap_rotation = CapRotationConfig {
                enabled: true,
                min_hold_dwell_ms: 5_000,
                min_net_rotation_gain_bps: 5.0,
                exit_edge_floor_bps: -10.0,
                cooldown_ms: 60_000,
                force_ioc: true,
                allow_partial_tranche: true,
                preempt_resting_passive_exit: false,
                allow_downsized_challenger: allow_downsized,
                ..Default::default()
            };
            let outs = step_portfolio_shadow_tick_with_rotation(
                &mut coords,
                &pass,
                &tele,
                &dl,
                caps,
                policy,
                &retry,
                &mut rot_state,
                &clock,
                &mut fx,
                &mut fx_b,
                &mut last_fx,
                &mut bud_b,
            )
            .await
            .unwrap();

            let attr = rot_state.finalize_attribution(&coords);
            if !allow_downsized {
                assert_eq!(coords[0].metrics().cap_rotation_exits_emitted, 0);
                assert_eq!(coords[0].core().inv_primary(), dec("3.0"));
                assert_eq!(coords[1].core().inv_primary(), Decimal::ZERO);
                assert!(attr.is_none(), "zero rotations must yield None attribution");
                let shadow_rep =
                    build_portfolio_shadow_report("m24_empty", 10, "not_required", false, vec![])
                        .with_rotation_attribution(attr);
                let js = serde_json::to_string(&shadow_rep).unwrap();
                assert!(
                    !js.contains("rotation_attribution"),
                    "None rotation_attribution must be omitted from JSON: {js}"
                );
            } else {
                assert_eq!(coords[0].metrics().cap_rotation_exits_emitted, 1);
                assert_eq!(
                    coords[0].core().inv_primary(),
                    dec("1.8"),
                    "co-sizer must unwind exact 1.2 L2-feasible partial tranche leaving 1.8 open"
                );
                if dry_run {
                    let b_sig = outs.iter().find_map(|(i, o)| {
                        (*i == 1).then_some(o).and_then(|o| match o {
                            PairStepOutcome::ShadowSignal {
                                action_kind: "enter_pair_ioc",
                                qty,
                                ..
                            } => *qty,
                            _ => None,
                        })
                    });
                    let q = b_sig.expect("shadow challenger B must emit downsized enter_pair_ioc");
                    assert!(
                        q >= dec("1.0") && q <= dec("1.2"),
                        "unexpected shadow qty: {q}"
                    );
                } else {
                    let b_inv = coords[1].core().inv_primary();
                    assert!(
                        b_inv >= dec("1.0") && b_inv <= dec("1.2"),
                        "live challenger B must enter downsized clip in [1.0, 1.2], got {b_inv}"
                    );
                }
                let sum = attr.expect("rotation_attribution must be populated");
                assert_eq!(sum.total_rotations, 1);
                assert_eq!(sum.total_partial_tranches, 1);
                assert_eq!(sum.total_downsized_challengers, 1);
                assert_eq!(sum.total_passive_preempts, 0);
                assert!(
                    (sum.total_rotated_notional_usd - 120.0).abs() < 2.0,
                    "expected ~$120 rotated notional, got {}",
                    sum.total_rotated_notional_usd
                );
                assert!(
                    (sum.realized_sacrifice_bps - 4.0).abs() < 0.25,
                    "expected ~4.0 bp realized sacrifice (2.0 - (-2.0)), got {}",
                    sum.realized_sacrifice_bps
                );
                assert_eq!(sum.pairs.len(), 1);
                assert_eq!(sum.pairs[0].incumbent_symbol, "xyz_a");
                assert_eq!(sum.pairs[0].challenger_symbol, "xyz_b");

                let shadow_rep =
                    build_portfolio_shadow_report("m24_active", 10, "not_required", false, vec![])
                        .with_rotation_attribution(Some(sum));
                let js = serde_json::to_string(&shadow_rep).unwrap();
                assert!(js.contains("\"rotation_attribution\""));
                assert!(js.contains("\"downsized_challengers\":1"));
            }
        }
    }
}

#[tokio::test]
async fn m24_p24b_live_passive_preempt_slippage_and_vanished_challenger_attribution() {
    for challenger_persists in [true, false] {
        let t0 = 1_767_210_000_000_u64;
        let clock = StepClock::new(t0);
        let scope = OrderIdentityScope::portfolio("m24_preempt_attr");
        let caps = PortfolioRiskCaps {
            portfolio_max_notional_usd: 100.0,
            max_venue_margin_util: 0.90,
            max_venue_leverage: 10.0,
        };
        let cfg_a = mk_cfg("xyz_a", "A", 100.0, 150.0, 10.0, 30_000, false);
        let cfg_b = mk_cfg("xyz_b", "B", 100.0, 150.0, 10.0, 0, false);
        let (pa, ha) = (
            SimVenuePort::new(cfg_a.primary.clone(), 1_000.0).unwrap(),
            SimVenuePort::new(cfg_a.hedge.clone(), 1_000.0).unwrap(),
        );
        let (pb, hb) = (
            SimVenuePort::new(cfg_b.primary.clone(), 1_000.0).unwrap(),
            SimVenuePort::new(cfg_b.hedge.clone(), 1_000.0).unwrap(),
        );
        for port in [&pa, &ha, &pb, &hb] {
            port.set_fast_book_max_age_ms(Some(5_000));
        }
        pa.push_outcome(SimOrderOutcome::FillRatio(Decimal::ONE));
        pa.push_outcome(SimOrderOutcome::RestUntilCanceled {
            fill_on_cancel_ratio: Decimal::ZERO,
        });
        pa.push_outcome(SimOrderOutcome::FillRatio(Decimal::ONE));
        let mut coords = vec![
            PairBasisCoordinator::new_for_portfolio(
                cfg_a,
                pa,
                ha,
                1_000.0,
                utc_day_from_ms(t0),
                None,
                scope,
            )
            .unwrap(),
            PairBasisCoordinator::new_for_portfolio(
                cfg_b,
                pb,
                hb,
                1_000.0,
                utc_day_from_ms(t0),
                None,
                scope,
            )
            .unwrap(),
        ];
        let tele = mk_telemetry(&coords, caps, t0);
        let dl = DailyLossGuard::open(None, 0.50, 4_000.0, utc_day_from_ms(t0)).unwrap();
        let pass = SlotPass::new(2);
        let retry = vec![0_u64; 2];
        let mut fx = |_: &str, _: &str, ts: u64| Some(FxQuote::new(1.0, 1.0, ts));
        let mut fx_b = vec![BTreeMap::new(); 2];
        let mut last_fx = vec![None; 2];
        let mut bud_b = vec![BTreeMap::new(); 2];
        let mut policy = PortfolioLoopPolicy {
            notional_cap_basis: PortfolioNotionalCapBasis::LegacyOneSide,
            flat_ranking_mode: PortfolioFlatRankingMode::NetEdgeBps,
            cap_rotation: CapRotationConfig::default(),
            ..Default::default()
        };
        let mut rot_state = PortfolioRotationState::new(2);

        // 1. Open 1 clip on SYM_A (1.0 unit @ ~$100).
        set_pair_books(&coords[0], t0, ("99.78", "99.80"), ("99.98", "100.00"));
        set_pair_books(&coords[1], t0, ("99.99", "100.01"), ("99.99", "100.01"));
        step_portfolio_shadow_tick_with_rotation(
            &mut coords,
            &pass,
            &tele,
            &dl,
            caps,
            policy,
            &retry,
            &mut rot_state,
            &clock,
            &mut fx,
            &mut fx_b,
            &mut last_fx,
            &mut bud_b,
        )
        .await
        .unwrap();
        assert_eq!(coords[0].core().inv_primary(), dec("1.0"));

        // 2. Rest a non-blocking passive exit on SYM_A (within max_book_age_ms and passive_wait_ms).
        let t_rest = t0 + 4_000;
        clock.set(t_rest);
        set_pair_books(
            &coords[0],
            t_rest,
            ("100.03", "100.05"),
            ("99.98", "100.00"),
        );
        set_pair_books(
            &coords[1],
            t_rest,
            ("100.00", "100.02"),
            ("100.00", "100.02"),
        );
        step_portfolio_shadow_tick_with_rotation(
            &mut coords,
            &pass,
            &tele,
            &dl,
            caps,
            policy,
            &retry,
            &mut rot_state,
            &clock,
            &mut fx,
            &mut fx_b,
            &mut last_fx,
            &mut bud_b,
        )
        .await
        .unwrap();
        assert!(coords[0].has_active_passive_exit());

        // 3. T0: Preempt resting passive exit (inside 30_000ms wait window & past 5_000ms dwell).
        let t_preempt = t0 + 6_500;
        clock.set(t_preempt);
        coords[0].primary_port().set_cancel_settle_delay_polls(1);
        set_pair_books(
            &coords[0],
            t_preempt,
            ("99.98", "100.00"),
            ("99.98", "100.00"),
        );
        set_pair_books(
            &coords[1],
            t_preempt,
            ("99.75", "99.77"),
            ("99.98", "100.00"),
        );
        policy.cap_rotation = CapRotationConfig {
            enabled: true,
            min_hold_dwell_ms: 5_000,
            min_net_rotation_gain_bps: 5.0,
            exit_edge_floor_bps: -10.0,
            cooldown_ms: 60_000,
            force_ioc: true,
            allow_partial_tranche: false,
            preempt_resting_passive_exit: true,
            allow_downsized_challenger: false,
            ..Default::default()
        };
        step_portfolio_shadow_tick_with_rotation(
            &mut coords,
            &pass,
            &tele,
            &dl,
            caps,
            policy,
            &retry,
            &mut rot_state,
            &clock,
            &mut fx,
            &mut fx_b,
            &mut last_fx,
            &mut bud_b,
        )
        .await
        .unwrap();
        assert_eq!(coords[0].metrics().cap_rotation_passive_preempts, 1);
        assert!(coords[0].has_active_passive_exit());

        // 4. T1: Cancel settles; either challenger persists (IOC executes at -4.0 bp -> 6.0 bp
        //    realized sacrifice!) or challenger vanishes (zero IOC exit, zero rotations attributed).
        let t_settle = t_preempt + 100;
        clock.set(t_settle);
        if challenger_persists {
            set_pair_books(
                &coords[0],
                t_settle,
                ("99.96", "100.00"),
                ("99.98", "100.00"),
            );
            set_pair_books(
                &coords[1],
                t_settle,
                ("99.75", "99.77"),
                ("99.98", "100.00"),
            );
        } else {
            set_pair_books(
                &coords[0],
                t_settle,
                ("99.98", "100.00"),
                ("99.98", "100.00"),
            );
            set_pair_books(
                &coords[1],
                t_settle,
                ("100.00", "100.02"),
                ("100.00", "100.02"),
            );
        }
        step_portfolio_shadow_tick_with_rotation(
            &mut coords,
            &pass,
            &tele,
            &dl,
            caps,
            policy,
            &retry,
            &mut rot_state,
            &clock,
            &mut fx,
            &mut fx_b,
            &mut last_fx,
            &mut bud_b,
        )
        .await
        .unwrap();

        let sum = rot_state
            .finalize_attribution(&coords)
            .expect("preempt must be recorded");
        assert_eq!(sum.total_passive_preempts, 1);
        assert_eq!(sum.pairs.len(), 1);
        assert_eq!(sum.pairs[0].passive_preempts, 1);
        if challenger_persists {
            assert_eq!(sum.total_rotations, 1);
            assert_eq!(sum.total_partial_tranches, 0);
            assert!((sum.total_rotated_notional_usd - 100.0).abs() < 1.5);
            assert!(
                (sum.realized_sacrifice_bps - 6.0).abs() < 0.2,
                "live realized_sacrifice_bps must reflect actual 99.96 slippage fill (6.0 bp), got {}",
                sum.realized_sacrifice_bps
            );
        } else {
            assert_eq!(sum.total_rotations, 0);
            assert_eq!(sum.total_rotated_notional_usd, 0.0);
            assert_eq!(sum.realized_sacrifice_bps, 0.0);
        }
    }
}

#[path = "pair_basis_portfolio_m24_r2_tests.rs"]
mod r2;

#[path = "pair_basis_portfolio_m25_tests.rs"]
mod m25;

#[path = "pair_basis_portfolio_m26_tests.rs"]
mod m26;
