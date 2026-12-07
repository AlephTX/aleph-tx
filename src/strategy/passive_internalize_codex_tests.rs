//! Regression tests locking Codex's terminal-drain and depth-bound counterexamples.

use super::*;
use crate::strategy::basis_core::NormalizedLegBook;
use crate::strategy::passive_internalize_sim::{
    PassiveSimConfig, PassiveSimFrame, SimLegSpec, run_passive_internalize_sim,
};
use rust_decimal::Decimal;

fn d(s: &str) -> Decimal {
    s.parse().unwrap()
}

fn ok_growth() -> Hip3GrowthModeGuard {
    Hip3GrowthModeGuard {
        venue_is_hip3: true,
        growth_mode_enabled: true,
        deployer_fee_scale: 1.0,
        is_delisted: false,
    }
}

fn base_sim_cfg(regime: AssetRegime) -> PassiveSimConfig {
    PassiveSimConfig {
        strategy: if matches!(regime, AssetRegime::Crypto) {
            HftTenDofConfig::crypto_usdc_default()
        } else {
            HftTenDofConfig::rwa_usdc_default()
        },
        spec: MarketPairSpec {
            regime,
            primary_domain: SettlementDomain::Usdc,
            hedge_domain: SettlementDomain::Usdc,
            allow_cross_domain: false,
            primary_tick_size: 0.01,
            hedge_tick_size: 0.01,
            clip_notional_usd: 200.0,
            max_book_age_ms: 2_500,
        },
        growth_guard: ok_growth(),
        primary_leg: SimLegSpec {
            order_delay_ms: 25,
            cancel_delay_ms: 10,
            maker_fee_bps: 0.30,
            taker_fee_bps: 0.90,
            lot_step_qty: 0.01,
        },
        hedge_leg: SimLegSpec {
            order_delay_ms: 25,
            cancel_delay_ms: 300,
            maker_fee_bps: 0.0,
            taker_fee_bps: 0.0,
            lot_step_qty: 0.01,
        },
        initial_capital_usd: 5_000.0,
        lighter_soft_cap_per_min: 40,
        hip3_growth_req_cap_per_min: 60,
        drain_start_ms: 1_600,
    }
}

/// Codex counterexample #1 (`offset.csv`): opposing legs (`+2` Primary, `-2` Hedge) liquidate
/// individually at terminal BBO, realize exact net cash `-1.783904`, and keep passive fill counts pure.
#[test]
fn codex_offset_legs_liquidate_individually_and_realize_exact_net_cash() {
    let cfg = base_sim_cfg(AssetRegime::Crypto);
    let frames = vec![
        PassiveSimFrame {
            now_ms: 1_000,
            primary: NormalizedLegBook::from_l1(
                1_000,
                1_000,
                d("99.90"),
                d("1.0"),
                d("100.10"),
                d("1.0"),
            )
            .unwrap(),
            hedge: NormalizedLegBook::from_l1(
                1_000,
                1_000,
                d("99.98"),
                d("1.0"),
                d("100.02"),
                d("1.0"),
            )
            .unwrap(),
            fast_mid: 100.0,
            mlofi_signed: 0.0,
            defense_state: DefenseState::Normal,
        },
        PassiveSimFrame {
            now_ms: 1_200,
            primary: NormalizedLegBook::from_l1(
                1_200,
                1_200,
                d("99.90"),
                d("1.0"),
                d("100.10"),
                d("1.0"),
            )
            .unwrap(),
            hedge: NormalizedLegBook::from_l1(
                1_200,
                1_200,
                d("99.98"),
                d("1.0"),
                d("100.02"),
                d("1.0"),
            )
            .unwrap(),
            fast_mid: 100.0,
            mlofi_signed: 0.0,
            defense_state: DefenseState::Normal,
        },
        PassiveSimFrame {
            now_ms: 1_500,
            primary: NormalizedLegBook::from_l1(
                1_500,
                1_500,
                d("99.75"),
                d("1.0"),
                d("99.80"),
                d("5.0"),
            )
            .unwrap(),
            hedge: NormalizedLegBook::from_l1(
                1_500,
                1_500,
                d("100.20"),
                d("5.0"),
                d("100.25"),
                d("1.0"),
            )
            .unwrap(),
            fast_mid: 100.0,
            mlofi_signed: 0.0,
            defense_state: DefenseState::Normal,
        },
        PassiveSimFrame {
            now_ms: 2_000,
            primary: NormalizedLegBook::from_l1(
                2_000,
                2_000,
                d("99.50"),
                d("5.0"),
                d("100.50"),
                d("5.0"),
            )
            .unwrap(),
            hedge: NormalizedLegBook::from_l1(
                2_000,
                2_000,
                d("99.50"),
                d("5.0"),
                d("100.50"),
                d("5.0"),
            )
            .unwrap(),
            fast_mid: 100.0,
            mlofi_signed: 0.0,
            defense_state: DefenseState::Normal,
        },
        PassiveSimFrame {
            now_ms: 2_500,
            primary: NormalizedLegBook::from_l1(
                2_500,
                2_500,
                d("99.50"),
                d("5.0"),
                d("100.50"),
                d("5.0"),
            )
            .unwrap(),
            hedge: NormalizedLegBook::from_l1(
                2_500,
                2_500,
                d("99.50"),
                d("5.0"),
                d("100.50"),
                d("5.0"),
            )
            .unwrap(),
            fast_mid: 100.0,
            mlofi_signed: 0.0,
            defense_state: DefenseState::Normal,
        },
    ];
    let rep = run_passive_internalize_sim(&cfg, &frames).unwrap();
    assert_eq!(rep.passive_primary_fills, 1);
    assert_eq!(rep.passive_hedge_fills, 1);
    assert_eq!(rep.terminal_ioc_fills, 2);
    assert!(rep.primary_end_qty.abs() < 1e-9);
    assert!(rep.hedge_end_qty.abs() < 1e-9);
    assert!(rep.terminal_drain_verified);
    assert!(
        (rep.net_cash_usd - (-1.783904)).abs() < 1e-6,
        "net_cash={}",
        rep.net_cash_usd
    );
    assert!((rep.mark_to_market_net_cash_usd - rep.net_cash_usd).abs() < 1e-6);
    assert_eq!(rep.excursion.cycles_closed, 1);
}

/// Codex counterexample #2 (`shallow`): thin terminal bid depth (`0.25`) must cap terminal IOC,
/// preserve exact residual (`1.75` or `>1.5`), mark `terminal_drain_verified == false`, and never bump `passive_hedge_fills`.
#[test]
fn codex_shallow_terminal_depth_bounds_ioc_and_preserves_unfilled_residual() {
    let mut cfg = base_sim_cfg(AssetRegime::Rwa);
    cfg.primary_leg.lot_step_qty = 0.1;
    cfg.hedge_leg.lot_step_qty = 0.1;
    let frames = vec![
        PassiveSimFrame {
            now_ms: 1_000,
            primary: NormalizedLegBook::from_l1(
                1_000,
                1_000,
                d("99.90"),
                d("1.0"),
                d("100.10"),
                d("1.0"),
            )
            .unwrap(),
            hedge: NormalizedLegBook::from_l1(
                1_000,
                1_000,
                d("99.98"),
                d("1.0"),
                d("100.02"),
                d("1.0"),
            )
            .unwrap(),
            fast_mid: 100.0,
            mlofi_signed: 0.0,
            defense_state: DefenseState::Normal,
        },
        PassiveSimFrame {
            now_ms: 1_200,
            primary: NormalizedLegBook::from_l1(
                1_200,
                1_200,
                d("99.90"),
                d("1.0"),
                d("100.10"),
                d("1.0"),
            )
            .unwrap(),
            hedge: NormalizedLegBook::from_l1(
                1_200,
                1_200,
                d("99.98"),
                d("1.0"),
                d("100.02"),
                d("1.0"),
            )
            .unwrap(),
            fast_mid: 100.0,
            mlofi_signed: 0.0,
            defense_state: DefenseState::Normal,
        },
        PassiveSimFrame {
            now_ms: 1_500,
            primary: NormalizedLegBook::from_l1(
                1_500,
                1_500,
                d("99.75"),
                d("1.0"),
                d("99.80"),
                d("5.0"),
            )
            .unwrap(),
            hedge: NormalizedLegBook::from_l1(
                1_500,
                1_500,
                d("99.98"),
                d("1.0"),
                d("100.02"),
                d("1.0"),
            )
            .unwrap(),
            fast_mid: 100.0,
            mlofi_signed: 0.0,
            defense_state: DefenseState::Normal,
        },
        PassiveSimFrame {
            now_ms: 2_000,
            primary: NormalizedLegBook::from_l1(
                2_000,
                2_000,
                d("99.50"),
                d("5.0"),
                d("100.50"),
                d("5.0"),
            )
            .unwrap(),
            hedge: NormalizedLegBook::from_l1(
                2_000,
                2_000,
                d("99.50"),
                d("5.0"),
                d("100.50"),
                d("5.0"),
            )
            .unwrap(),
            fast_mid: 100.0,
            mlofi_signed: 0.0,
            defense_state: DefenseState::Normal,
        },
        PassiveSimFrame {
            now_ms: 2_500,
            primary: NormalizedLegBook::from_l1(
                2_500,
                2_500,
                d("99.50"),
                d("0.25"),
                d("100.50"),
                d("5.0"),
            )
            .unwrap(),
            hedge: NormalizedLegBook::from_l1(
                2_500,
                2_500,
                d("99.50"),
                d("0.25"),
                d("100.50"),
                d("5.0"),
            )
            .unwrap(),
            fast_mid: 100.0,
            mlofi_signed: 0.0,
            defense_state: DefenseState::Normal,
        },
    ];
    let rep = run_passive_internalize_sim(&cfg, &frames).unwrap();
    assert_eq!(rep.passive_primary_fills, 1);
    assert_eq!(rep.passive_hedge_fills, 0);
    assert_eq!(rep.terminal_ioc_fills, 1);
    assert!(!rep.terminal_drain_verified);
    assert!(
        (rep.primary_end_qty - 1.8).abs() < 1e-9,
        "primary_end={}",
        rep.primary_end_qty
    );
    assert!((rep.terminal_unfilled_qty - 1.8).abs() < 1e-9);
    assert_eq!(rep.excursion.cycles_closed, 0);
}

/// Regression guard: local entry throttling (`block_on_full = true`) increments
/// `rate_limit_blocked_entries` without false-reporting `hip3_quota_overflows`.
#[test]
fn r13_hip3_local_entry_throttle_does_not_count_as_quota_overflow() {
    let mut cfg = base_sim_cfg(AssetRegime::Rwa);
    cfg.hip3_growth_req_cap_per_min = 1;
    let frames = vec![
        PassiveSimFrame {
            now_ms: 1_000,
            primary: NormalizedLegBook::from_l1(
                1_000,
                1_000,
                d("99.90"),
                d("1.0"),
                d("100.10"),
                d("1.0"),
            )
            .unwrap(),
            hedge: NormalizedLegBook::from_l1(
                1_000,
                1_000,
                d("99.98"),
                d("1.0"),
                d("100.02"),
                d("1.0"),
            )
            .unwrap(),
            fast_mid: 100.0,
            mlofi_signed: 0.0,
            defense_state: DefenseState::Normal,
        },
        PassiveSimFrame {
            now_ms: 1_200,
            primary: NormalizedLegBook::from_l1(
                1_200,
                1_200,
                d("99.90"),
                d("1.0"),
                d("100.10"),
                d("1.0"),
            )
            .unwrap(),
            hedge: NormalizedLegBook::from_l1(
                1_200,
                1_200,
                d("99.98"),
                d("1.0"),
                d("100.02"),
                d("1.0"),
            )
            .unwrap(),
            fast_mid: 100.0,
            mlofi_signed: 0.0,
            defense_state: DefenseState::Normal,
        },
    ];
    let rep = run_passive_internalize_sim(&cfg, &frames).unwrap();
    assert!(rep.rate_limit_blocked_entries >= 2);
    assert_eq!(rep.hip3_quota_overflows, 0);
    assert!(rep.quota_feasible);
}
