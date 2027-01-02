//! Milestone 22 Round 2 live & shadow regression tests closing Carbon High Round 3 findings:
//! - `[P1-1]`: Shadow sweep virtual exit release of one-side notional, per-venue open notional,
//!   and booked intra-window margin unblocks the challenger on the exact same sweep.
//! - `[P1-2]`: Live & shadow `MarginEfficiency` promotes `challenger_slot_idx` ahead of
//!   higher-efficiency, sub-hurdle low-IMR flat peers so freed cap is never stolen.
//! - `[P1-3]`: Live `ExitGuard` pre-dispatch abort rolls back `BasisCoreCounters` &
//!   `PairBasisMetrics` (`cap_rotation_exits_emitted` and `imminent_funding_exits_emitted`)
//!   and never arms `cooldown_ms`.

use super::*;
use crate::daily_loss::{DailyLossGuard, utc_day_from_ms};
use crate::runtime::pair_basis_portfolio::{
    PortfolioFlatRankingMode, PortfolioLoopPolicy, PortfolioNotionalCapBasis, PortfolioRiskCaps,
};
use crate::runtime::venue_port::{
    LegRole, VenueAccountState, VenueKind, VenueLegFundingSample, VenueMarketSpec,
    adapters::{SimOrderOutcome, SimVenuePort},
};
use crate::strategy::basis_core::{
    FundingSettlementConfig, ImminentFundingExitConfig, NormalizedLegBook,
};
use crate::strategy::basis_rotation::CapRotationConfig;
use crate::strategy::kalman_basis::SessionRegime;
use crate::strategy::pair_basis::{
    FxQuote, OrderIdentityScope, PairBasisCoordinator, PairCycleCash, PairStepOutcome,
    test_support::{test_cfg, test_spec},
};
use aleph_domain::Clock;
use rust_decimal::Decimal;
use std::collections::BTreeMap;
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicU64, Ordering},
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
    sym: &str,
    p_ccy: &str,
    dry_run: bool,
    imr: Option<f64>,
) -> crate::strategy::pair_basis::PairBasisConfig {
    let mut cfg = test_cfg(
        pair_id,
        spec(VenueKind::TradeXyz, &format!("xyz:{sym}"), p_ccy),
        spec(VenueKind::Entropy, &format!("io:{sym}"), "USDC"),
    );
    cfg.dry_run = dry_run;
    cfg.entry_bp = 5.0;
    cfg.exit_bp = 2.0;
    cfg.max_entry_bp = 500.0;
    cfg.persist_ms = 0;
    cfg.clip_usd = 100.0;
    cfg.max_notional_usd = 100.0;
    cfg.max_order_usd = 100.0;
    cfg.max_total_notional_usd = 100.0;
    cfg.slippage_bps = 15.0;
    cfg.post_trade_refresh_lock = false;
    cfg.passive_exit_wait_ms = 0;
    cfg.base_imr_fraction = imr;
    cfg
}

fn build_coord(
    cfg: crate::strategy::pair_basis::PairBasisConfig,
    t0: u64,
    p_px: (&str, &str),
    h_px: (&str, &str),
    fills: usize,
    scope: OrderIdentityScope<'_>,
) -> PairBasisCoordinator<SimVenuePort, SimVenuePort> {
    let (p, h) = (
        SimVenuePort::new(cfg.primary.clone(), 500.0).unwrap(),
        SimVenuePort::new(cfg.hedge.clone(), 500.0).unwrap(),
    );
    for (port, px) in [(&p, p_px), (&h, h_px)] {
        port.set_fast_book_max_age_ms(Some(5_000));
        port.set_book(flat_book(t0, px.0, px.1, "10"));
        for _ in 0..fills {
            port.push_outcome(SimOrderOutcome::FillRatio(Decimal::ONE));
        }
    }
    PairBasisCoordinator::new_for_portfolio(cfg, p, h, 1_000.0, utc_day_from_ms(t0), None, scope)
        .unwrap()
}

fn mk_coord(
    id: (&str, &str, &str),
    dry_run: bool,
    imr: Option<f64>,
    t0: u64,
    px: ((&str, &str), (&str, &str)),
    fills: usize,
    scope: OrderIdentityScope<'_>,
) -> PairBasisCoordinator<SimVenuePort, SimVenuePort> {
    build_coord(
        mk_cfg(id.0, id.1, id.2, dry_run, imr),
        t0,
        px.0,
        px.1,
        fills,
        scope,
    )
}

fn set_pair_books(
    coord: &PairBasisCoordinator<SimVenuePort, SimVenuePort>,
    ts: u64,
    p_px: (&str, &str),
    h_px: (&str, &str),
) {
    coord
        .primary_port()
        .set_book(flat_book(ts, p_px.0, p_px.1, "10"));
    coord
        .hedge_port()
        .set_book(flat_book(ts, h_px.0, h_px.1, "10"));
}

fn mk_tele(id: &str, eq: f64, avail: f64, ts: u64) -> PortfolioTelemetry {
    let mut tele = PortfolioTelemetry::from_env(id, ts);
    for venue in ["trade_xyz", "entropy"] {
        tele.record_venue_account(
            venue,
            &VenueAccountState {
                equity_usd: eq,
                available_margin_usd: avail,
                position_qty: Decimal::ZERO,
                open_orders_count: 0,
                observed_at_ms: ts,
                is_authoritative: true,
            },
        );
    }
    tele.finalize_session_start();
    tele
}

fn rot_cfg() -> CapRotationConfig {
    CapRotationConfig {
        enabled: true,
        min_hold_dwell_ms: 5_000,
        min_net_rotation_gain_bps: 10.0,
        exit_edge_floor_bps: -10.0,
        max_incumbent_carry_bps: None,
        cooldown_ms: 30_000,
        force_ioc: true,
        ..Default::default()
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_sweep<F>(
    coords: &mut [PairBasisCoordinator<SimVenuePort, SimVenuePort>],
    pass: &SlotPass,
    tele: &PortfolioTelemetry,
    dl: &DailyLossGuard,
    caps: PortfolioRiskCaps,
    policy: PortfolioLoopPolicy,
    rot_state: &mut PortfolioRotationState,
    clock: &StepClock,
    fx_provider: &mut F,
) -> (Vec<(usize, PairStepOutcome)>, Vec<BTreeMap<String, u64>>)
where
    F: FnMut(&str, &str, u64) -> Option<FxQuote> + Send,
{
    let n = coords.len();
    let retry = vec![0_u64; n];
    let mut fx_blocks = vec![BTreeMap::new(); n];
    let mut last_fx = vec![None; n];
    let mut budget_blocks = vec![BTreeMap::new(); n];
    let out = step_portfolio_shadow_tick_with_rotation(
        coords,
        pass,
        tele,
        dl,
        caps,
        policy,
        &retry,
        rot_state,
        clock,
        fx_provider,
        &mut fx_blocks,
        &mut last_fx,
        &mut budget_blocks,
    )
    .await
    .unwrap();
    (out, budget_blocks)
}

#[tokio::test]
async fn m22_r2_p1_1_shadow_rotation_releases_virtual_notional_and_intra_margin_and_unblocks_challenger()
 {
    let t0 = 1_798_470_000_000_u64;
    let scope = OrderIdentityScope::portfolio("m22_r2_p1_1");
    let clock = StepClock::new(t0);
    let dl = DailyLossGuard::open(None, 0.20, 1_000.0, utc_day_from_ms(t0)).unwrap();
    let mut no_fx = |_: &str, _: &str, _: u64| None::<FxQuote>;

    // Part A: Portfolio notional cap saturated ($100). Slot 0 pre-seeded open via venue reconcile
    // in dry_run shadow mode; Slot 1 flat at +20 bp. Virtual exit release must unblock Slot 1 on
    // the exact same sweep!
    let mut coords = vec![
        mk_coord(
            ("s0_inc", "NVDA", "USDC"),
            true,
            Some(0.20),
            t0,
            (("99.99", "100.01"), ("99.98", "100.00")),
            0,
            scope,
        ),
        mk_coord(
            ("s1_chal", "TSLA", "USDC"),
            true,
            Some(0.20),
            t0,
            (("99.98", "100.00"), ("100.20", "100.22")),
            0,
            scope,
        ),
    ];
    coords[0].primary_port().set_position(dec("1.0"));
    coords[0].hedge_port().set_position(dec("-1.0"));
    coords[0].reconcile_from_venues(t0).await.unwrap();
    let _ = coords[0]
        .step(t0, None, SessionRegime::UsRth)
        .await
        .unwrap();
    assert!((coords[0].open_notional_usd() - 100.0).abs() < 1.0);

    let t_rot = t0 + 10_000;
    clock.set(t_rot);
    set_pair_books(
        &coords[0],
        t_rot - 10,
        ("99.99", "100.01"),
        ("99.98", "100.00"),
    );
    set_pair_books(
        &coords[1],
        t_rot - 10,
        ("99.98", "100.00"),
        ("100.20", "100.22"),
    );
    let _ = coords[0]
        .step(t_rot, None, SessionRegime::UsRth)
        .await
        .unwrap();

    let tele = mk_tele("m22_r2_p1_1_a", 500.0, 500.0, t_rot);
    let caps = PortfolioRiskCaps {
        portfolio_max_notional_usd: 100.0,
        max_venue_margin_util: 0.90,
        max_venue_leverage: 10.0,
    };
    let policy = PortfolioLoopPolicy {
        notional_cap_basis: PortfolioNotionalCapBasis::LegacyOneSide,
        cap_rotation: rot_cfg(),
        ..PortfolioLoopPolicy::default()
    };
    let (outcomes, budget_blocks) = run_sweep(
        &mut coords,
        &SlotPass::new(2),
        &tele,
        &dl,
        caps,
        policy,
        &mut PortfolioRotationState::new(2),
        &clock,
        &mut no_fx,
    )
    .await;
    assert_eq!(outcomes.len(), 2);
    assert_eq!(outcomes[0].0, 0);
    assert!(matches!(
        outcomes[0].1,
        PairStepOutcome::ShadowSignal {
            action_kind: "exit_pair_ioc",
            ..
        }
    ));
    assert_eq!(outcomes[1].0, 1);
    assert!(
        matches!(
            outcomes[1].1,
            PairStepOutcome::ShadowSignal {
                action_kind: "enter_pair_ioc",
                ..
            }
        ),
        "shadow challenger must be unblocked on same sweep, got {:?}",
        outcomes[1].1
    );
    assert_eq!(coords[0].metrics().cap_rotation_exits_emitted, 1);
    assert!(budget_blocks[1].is_empty());

    // Part B: Intra-window booked venue margin cap ($25 max margin, $20 booked by Slot 0 -> $5
    // remaining < $20 required by Slot 1 under MarginEfficiency). Virtual booked margin release
    // must unblock Slot 1 on the exact same shadow sweep.
    let mut tele_mgn = mk_tele("m22_r2_p1_1_b", 100.0, 100.0, t_rot);
    let pol_mgn = PortfolioLoopPolicy {
        notional_cap_basis: PortfolioNotionalCapBasis::LegacyOneSide,
        flat_ranking_mode: PortfolioFlatRankingMode::MarginEfficiency {
            default_off_hours_imr_multiplier: 1.0,
        },
        cap_rotation: rot_cfg(),
        ..PortfolioLoopPolicy::default()
    };
    let fake_enter = PairStepOutcome::PairedExecuted {
        kind: "enter",
        first_leg: LegRole::Primary,
        first_leg_passive: false,
        first_filled: dec("1.0"),
        second_filled: dec("1.0"),
        orphan_unwound: Decimal::ZERO,
        residual: Decimal::ZERO,
        first_avg_px: Some(dec("100.0")),
        second_avg_px: Some(dec("100.0")),
        realized_edge_bps: Some(20.0),
        est_cycle_fee_bps: 0.0,
        est_fee_usd: 0.0,
        cash: Box::new(PairCycleCash {
            fx_basis: "parity",
            primary_is_buy: true,
            unwind_avg_px: None,
            trade_cash_usd: Some(Decimal::ZERO),
            est_fee_usd: Some(Decimal::ZERO),
            est_net_cash_usd: Some(Decimal::ZERO),
            gross_notional_usd: Some(dec("200.0")),
            entry_unwind_round_trip_usd: None,
        }),
        exec_ms: t_rot,
    };
    tele_mgn.record_paired_outcome_margin(
        &fake_enter,
        100.0,
        10.0,
        pol_mgn.flat_ranking_mode,
        coords[0].config(),
        t_rot,
    );
    let caps_mgn = PortfolioRiskCaps {
        portfolio_max_notional_usd: 500.0,
        max_venue_margin_util: 0.21, // $21 max margin - $20 booked = $1 ($5 clip < $10 min -> blocked!)
        max_venue_leverage: 10.0,
    };
    let dl_mgn = DailyLossGuard::open(None, 0.20, 200.0, utc_day_from_ms(t0)).unwrap();
    let (out_b, bb_b) = run_sweep(
        &mut coords,
        &SlotPass::new(2),
        &tele_mgn,
        &dl_mgn,
        caps_mgn,
        pol_mgn,
        &mut PortfolioRotationState::new(2),
        &clock,
        &mut no_fx,
    )
    .await;
    assert!(matches!(
        out_b[0].1,
        PairStepOutcome::ShadowSignal {
            action_kind: "exit_pair_ioc",
            ..
        }
    ));
    assert!(
        matches!(
            out_b[1].1,
            PairStepOutcome::ShadowSignal {
                action_kind: "enter_pair_ioc",
                ..
            }
        ),
        "virtual intra-margin release must unblock challenger, got {:?}",
        out_b[1].1
    );
    assert!(bb_b[1].is_empty());
}

#[tokio::test]
async fn m22_r2_p1_2_live_and_shadow_margin_efficiency_promotes_challenger_over_low_imr_peer() {
    for dry_run in [false, true] {
        let t0 = 1_798_470_000_000_u64;
        let scope = OrderIdentityScope::portfolio("m22_r2_p1_2");
        let clock = StepClock::new(t0);
        let dl = DailyLossGuard::open(None, 0.20, 1_000.0, utc_day_from_ms(t0)).unwrap();
        let mut no_fx = |_: &str, _: &str, _: u64| None::<FxQuote>;

        // Carbon High Counterexample B:
        // Slot 0: IMR=0.05, +7 bp (Eff=140, fails +10 bp hurdle)
        // Slot 1: open $100 incumbent (3 bp sacrifice)
        // Slot 2: IMR=0.20, +20 bp (Eff=100, challenger_slot_idx=2)
        let mut coords = vec![
            mk_coord(
                ("s0_peer", "PEER", "USDC"),
                dry_run,
                Some(0.05),
                t0,
                (("99.98", "100.00"), ("100.00", "100.02")),
                4,
                scope,
            ),
            mk_coord(
                ("s1_inc", "INC", "USDC"),
                dry_run,
                Some(0.20),
                t0,
                (("99.98", "100.00"), ("100.20", "100.22")),
                4,
                scope,
            ),
            mk_coord(
                ("s2_chal", "CHAL", "USDC"),
                dry_run,
                Some(0.20),
                t0,
                (("99.98", "100.00"), ("100.00", "100.02")),
                4,
                scope,
            ),
        ];
        if dry_run {
            coords[1].primary_port().set_position(dec("1.0"));
            coords[1].hedge_port().set_position(dec("-1.0"));
            coords[1].reconcile_from_venues(t0).await.unwrap();
            let _ = coords[1]
                .step(t0, None, SessionRegime::UsRth)
                .await
                .unwrap();
        } else {
            let e = coords[1]
                .step(t0, None, SessionRegime::UsRth)
                .await
                .unwrap();
            assert!(matches!(
                e,
                PairStepOutcome::PairedExecuted { kind: "enter", .. }
            ));
        }

        let t_rot = t0 + 10_000;
        clock.set(t_rot);
        set_pair_books(&coords[0], t_rot, ("99.98", "100.00"), ("100.07", "100.09"));
        set_pair_books(&coords[1], t_rot, ("99.99", "100.01"), ("99.98", "100.00"));
        set_pair_books(&coords[2], t_rot, ("99.98", "100.00"), ("100.20", "100.22"));
        let _ = coords[1]
            .step(t_rot, None, SessionRegime::UsRth)
            .await
            .unwrap();

        let tele = mk_tele("m22_r2_p1_2", 500.0, 500.0, t_rot);
        let caps = PortfolioRiskCaps {
            portfolio_max_notional_usd: 100.0,
            max_venue_margin_util: 0.90,
            max_venue_leverage: 10.0,
        };
        let policy = PortfolioLoopPolicy {
            notional_cap_basis: PortfolioNotionalCapBasis::LegacyOneSide,
            flat_ranking_mode: PortfolioFlatRankingMode::MarginEfficiency {
                default_off_hours_imr_multiplier: 1.0,
            },
            cap_rotation: rot_cfg(),
            ..PortfolioLoopPolicy::default()
        };
        let (outcomes, _) = run_sweep(
            &mut coords,
            &SlotPass::new(3),
            &tele,
            &dl,
            caps,
            policy,
            &mut PortfolioRotationState::new(3),
            &clock,
            &mut no_fx,
        )
        .await;

        assert_eq!(outcomes.len(), 3);
        assert_eq!(outcomes[0].0, 1);
        assert_eq!(
            outcomes[1].0, 2,
            "dry_run={dry_run}: Slot 2 must precede low-IMR Slot 0"
        );
        assert_eq!(outcomes[2].0, 0);
        if dry_run {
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
                    ..
                }
            ));
            assert!(matches!(outcomes[2].1, PairStepOutcome::Hold { .. }));
        } else {
            assert!(matches!(
                outcomes[0].1,
                PairStepOutcome::PairedExecuted { kind: "exit", .. }
            ));
            assert!(matches!(
                outcomes[1].1,
                PairStepOutcome::PairedExecuted { kind: "enter", .. }
            ));
            assert!(matches!(outcomes[2].1, PairStepOutcome::Hold { .. }));
            assert!(!coords[0].has_open_position());
            assert!(!coords[1].has_open_position());
            assert!(coords[2].has_open_position());
        }
        assert_eq!(coords[1].metrics().cap_rotation_exits_emitted, 1);
    }
}

#[tokio::test]
async fn m22_r2_p1_3_live_exit_guard_abort_rolls_back_counters_and_skips_cooldown() {
    let t0 = 1_798_470_000_000_u64;
    let scope = OrderIdentityScope::portfolio("m22_r2_p1_3");
    let clock = StepClock::new(t0);
    let dl = DailyLossGuard::open(None, 0.20, 1_000.0, utc_day_from_ms(t0)).unwrap();

    // Use USDG vs USDC so ExitGuard re-invokes `fx_provider` right before Leg-1 wire send,
    // deterministically injecting a mid-flight fast-book blowout (`-30 bp`) on Slot 0!
    let mut coords = vec![
        mk_coord(
            ("s0_eg", "NVDA", "USDG"),
            false,
            Some(0.20),
            t0,
            (("99.98", "100.00"), ("100.20", "100.22")),
            4,
            scope,
        ),
        mk_coord(
            ("s1_chal", "TSLA", "USDC"),
            false,
            Some(0.20),
            t0,
            (("99.98", "100.00"), ("100.00", "100.02")),
            4,
            scope,
        ),
    ];
    let enter0 = coords[0]
        .step_live(
            &clock,
            |_, _, ts| Some(FxQuote::new(1.0, 1.0, ts)),
            |_| None,
        )
        .await
        .unwrap();
    assert!(matches!(
        enter0,
        PairStepOutcome::PairedExecuted { kind: "enter", .. }
    ));

    // Refresh Slot 0's open valuation at t_rot - 1000 so open_valuation_valid_window is fresh at t_rot.
    let t_warm = t0 + 9_000;
    clock.set(t_warm);
    set_pair_books(&coords[0], t_warm, ("99.99", "100.01"), ("99.98", "100.00"));
    let _ = coords[0]
        .step_live(
            &clock,
            |_, _, ts| Some(FxQuote::new(1.0, 1.0, ts)),
            |_| None,
        )
        .await
        .unwrap();

    let t_rot = t0 + 10_000;
    clock.set(t_rot);
    set_pair_books(
        &coords[0],
        t_rot - 10,
        ("99.99", "100.01"),
        ("99.98", "100.00"),
    );
    set_pair_books(
        &coords[1],
        t_rot - 10,
        ("99.98", "100.00"),
        ("100.20", "100.22"),
    );

    let tele = mk_tele("m22_r2_p1_3", 500.0, 500.0, t_rot);
    let caps = PortfolioRiskCaps {
        portfolio_max_notional_usd: 100.0,
        max_venue_margin_util: 0.90,
        max_venue_leverage: 10.0,
    };
    let policy = PortfolioLoopPolicy {
        notional_cap_basis: PortfolioNotionalCapBasis::LegacyOneSide,
        cap_rotation: rot_cfg(),
        ..PortfolioLoopPolicy::default()
    };
    let pass = SlotPass::new(2);
    let mut rot_state = PortfolioRotationState::new(2);
    let p0_handle = coords[0].primary_port().clone();
    let fx_calls = AtomicU64::new(0);
    // Call 1: plan_tick (Slot 0); Call 2: step_live decision (Slot 0) -> blow out book for Call 3 (ExitGuard)!
    let mut blowout_fx = |_: &str, _: &str, ts: u64| {
        if fx_calls.fetch_add(1, Ordering::SeqCst) == 2 {
            p0_handle.set_book(flat_book(ts, "99.88", "99.90", "10"));
        }
        Some(FxQuote::new(1.0, 1.0, ts))
    };
    let (outcomes, _) = run_sweep(
        &mut coords,
        &pass,
        &tele,
        &dl,
        caps,
        policy,
        &mut rot_state,
        &clock,
        &mut blowout_fx,
    )
    .await;
    assert!(
        matches!(outcomes[0].1, PairStepOutcome::Hold { ref reason } if reason == "pre_dispatch_exit_edge_evaporated"),
        "expected ExitGuard pre-dispatch abort, got {:?}",
        outcomes[0].1
    );
    assert_eq!(coords[0].core().counters.cap_rotation_exits_emitted, 0);
    assert_eq!(coords[0].metrics().cap_rotation_exits_emitted, 0);
    assert!(!rot_state.is_reentry_blocked(0, t_rot));

    // Next tick (+100ms, well inside 30s cooldown_ms): spread heals -> rotation MUST still run!
    let t_heal = t_rot + 100;
    clock.set(t_heal);
    set_pair_books(&coords[0], t_heal, ("99.99", "100.01"), ("99.98", "100.00"));
    set_pair_books(
        &coords[1],
        t_heal,
        ("99.98", "100.00"),
        ("100.20", "100.22"),
    );
    let mut parity_fx = |_: &str, _: &str, ts: u64| Some(FxQuote::new(1.0, 1.0, ts));
    let (out_heal, _) = run_sweep(
        &mut coords,
        &pass,
        &tele,
        &dl,
        caps,
        policy,
        &mut rot_state,
        &clock,
        &mut parity_fx,
    )
    .await;
    assert!(matches!(
        out_heal[0].1,
        PairStepOutcome::PairedExecuted { kind: "exit", .. }
    ));
    assert!(matches!(
        out_heal[1].1,
        PairStepOutcome::PairedExecuted { kind: "enter", .. }
    ));
    assert_eq!(coords[0].metrics().cap_rotation_exits_emitted, 1);

    // Imminent-funding voluntary exit aborted by ExitGuard must also roll back BOTH counters.
    let mut cfg_im = mk_cfg("imm_eg_abort", "AMD", "USDG", false, None);
    cfg_im.slippage_bps = 25.0;
    cfg_im.market_meta.funding_settlement = FundingSettlementConfig {
        enabled: true,
        pre_settlement_blackout_ms: 2_000,
        adverse_funding_block_bps: 1.0,
        funding_exit_weight: 0.0,
        max_exit_bp_adjust: 0.0,
        imminent_exit: ImminentFundingExitConfig {
            enabled: true,
            horizon_ms: 5_000,
            min_adverse_funding_bps: 5.0,
            min_net_savings_bps: 2.0,
            exit_edge_floor_bps: -15.0,
            force_ioc: true,
        },
    };
    let mut cim = build_coord(
        cfg_im,
        t0,
        ("99.98", "100.00"),
        ("100.20", "100.22"),
        4,
        OrderIdentityScope::portfolio("m22_r2_imm"),
    );
    let im_clock = StepClock::new(t0);
    assert!(matches!(
        cim.step_live(
            &im_clock,
            |_, _, ts| Some(FxQuote::new(1.0, 1.0, ts)),
            |_| None
        )
        .await
        .unwrap(),
        PairStepOutcome::PairedExecuted { kind: "enter", .. }
    ));
    let t_im = t0 + 1_000;
    im_clock.set(t_im);
    cim.primary_port()
        .set_funding_sample(Some(VenueLegFundingSample {
            rate_bps_per_period: 25.0,
            period_ms: 3_600_000,
            next_settlement_ms: t_im + 3_000,
            sampled_at_ms: t_im,
        }));
    cim.hedge_port()
        .set_funding_sample(Some(VenueLegFundingSample {
            rate_bps_per_period: 0.0,
            period_ms: 3_600_000,
            next_settlement_ms: t_im + 3_000,
            sampled_at_ms: t_im,
        }));
    set_pair_books(&cim, t_im - 10, ("99.99", "100.01"), ("99.98", "100.00"));
    let pim_handle = cim.primary_port().clone();
    let swapped = AtomicBool::new(false);
    let im_out = cim
        .step_live(
            &im_clock,
            |_, _, ts| {
                if swapped.swap(true, Ordering::SeqCst) {
                    pim_handle.set_book(flat_book(ts, "99.80", "99.82", "10"));
                }
                Some(FxQuote::new(1.0, 1.0, ts))
            },
            |_| None,
        )
        .await
        .unwrap();
    assert!(
        matches!(im_out, PairStepOutcome::Hold { ref reason } if reason == "pre_dispatch_exit_edge_evaporated"),
        "expected imminent-funding ExitGuard abort, got {im_out:?}"
    );
    assert_eq!(cim.core().counters.imminent_funding_exits_emitted, 0);
    assert_eq!(cim.metrics().imminent_funding_exits_emitted, 0);
}
