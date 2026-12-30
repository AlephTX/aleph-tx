//! Milestone 21 Pillar 21A tests: opt-in imminent-settlement adverse-funding proactive exit
//! guard across `ImminentFundingExitConfig`, `BasisCoreEngine`, pre-dispatch
//! `revalidate_entry_market_meta`, and live/shadow `PairBasisCoordinator` (including passive
//! Leg-1 bypass, `ExitGuard` L2 floor protection, and FX parity-fallback voluntary-exit gating).

use super::*;
use crate::daily_loss::{DailyLossGuard, utc_day_from_ms};
use crate::runtime::venue_port::adapters::{SimOrderOutcome, SimVenuePort};
use crate::runtime::venue_port::{VenueKind, VenueLegFundingSample, VenueMarketSpec};
use crate::strategy::basis_core::{
    BasisCoreAction, BasisCoreBooksInput, BasisCoreConfig, BasisCoreEngine, BasisLegConstraints,
    BasisMarketContext, NormalizedLegBook,
};
use crate::strategy::kalman_basis::SessionRegime;
use crate::strategy::pair_basis::market_meta::{
    EntryMarketMetaDecision, revalidate_entry_market_meta,
};
use crate::strategy::pair_basis::{
    PairBasisConfig, PairBasisCoordinator, PairStepOutcome, test_support,
};
use rust_decimal::Decimal;
use std::str::FromStr;

fn dec(s: &str) -> Decimal {
    Decimal::from_str(s).expect("valid decimal")
}

fn core_cfg(fs: FundingSettlementConfig) -> BasisCoreConfig {
    BasisCoreConfig {
        primary_venue_id: "trade_xyz".into(),
        hedge_venue_id: "entropy".into(),
        entry_bp: 5.0,
        exit_bp: 0.0,
        max_entry_bp: 80.0,
        persist_ms: 0,
        post_trade_refresh_lock: false,
        clip_usd: 100.0,
        max_notional_usd: 100.0,
        max_order_usd: 100.0,
        max_total_notional_usd: 100.0,
        ladder_floor_frac: 0.25,
        ladder_scale_bps: 0.0,
        ladder_convex_power: 1.0,
        max_hold_ms: 86_400_000,
        max_primary_book_age_ms: 5_000,
        max_hedge_book_age_ms: 5_000,
        max_venue_clock_skew_ms: 5_000,
        slippage_bps: 8.0,
        max_oracle_divergence_bps: 100.0,
        require_reference_oracle_for_entry: false,
        residual_policy: Default::default(),
        adl_delta_breaker: Default::default(),
        kalman_basis: None,
        funding_settlement: fs,
        multi_oracle: None,
        latency_budget: Default::default(),
        spread_cost_entry_coeff: 0.0,
        primary_entry_fee_bps: 0.0,
        primary_exit_fee_bps: 0.0,
        hedge_entry_fee_bps: 0.0,
        hedge_exit_fee_bps: 0.0,
        fee_rebate_bps: 0.0,
        take_fraction: 1.0,
        session_bands: None,
        toxicity_guard: Default::default(),
    }
}

fn mk_spec(venue: VenueKind, market: &str) -> VenueMarketSpec {
    let mut s = test_support::test_spec(venue, market);
    s.tier = "growth_mode".to_owned();
    s.settlement_currency = Some("USDC".to_owned());
    s.min_order_notional_usd = 10.0;
    s
}

fn mk_book(ts: u64, bid: &str, ask: &str) -> NormalizedLegBook {
    test_support::test_book_sz(ts, bid, "50", ask, "50")
}

#[test]
fn m21_p21a_imminent_funding_config_validation_and_serde_defaults() {
    let def = FundingSettlementConfig::default();
    assert!(!def.imminent_exit.enabled);
    assert!(def.validate().is_ok());

    // Default imminent_exit is omitted in JSON and round-trips bit-identically.
    let json = serde_json::to_string(&def).expect("serialize default");
    assert!(!json.contains("imminent_exit"));
    let back: FundingSettlementConfig = serde_json::from_str(&json).expect("deserialize legacy");
    assert_eq!(back, def);

    // Enabling imminent_exit without funding_settlement.enabled fails validation.
    let orphan = FundingSettlementConfig {
        enabled: false,
        imminent_exit: ImminentFundingExitConfig {
            enabled: true,
            ..Default::default()
        },
        ..Default::default()
    };
    assert!(orphan.validate().is_err());

    // Enabled imminent_exit requires horizon_ms > 0 and min_adverse_funding_bps > 0.
    let bad_horizon = FundingSettlementConfig {
        enabled: true,
        imminent_exit: ImminentFundingExitConfig {
            enabled: true,
            horizon_ms: 0,
            ..Default::default()
        },
        ..Default::default()
    };
    assert!(bad_horizon.validate().is_err());

    let bad_min_adv = FundingSettlementConfig {
        enabled: true,
        imminent_exit: ImminentFundingExitConfig {
            enabled: true,
            min_adverse_funding_bps: 0.0,
            ..Default::default()
        },
        ..Default::default()
    };
    assert!(bad_min_adv.validate().is_err());

    let bad_floor = FundingSettlementConfig {
        enabled: true,
        imminent_exit: ImminentFundingExitConfig {
            enabled: true,
            exit_edge_floor_bps: f64::NAN,
            ..Default::default()
        },
        ..Default::default()
    };
    assert!(bad_floor.validate().is_err());

    let ok = FundingSettlementConfig {
        enabled: true,
        imminent_exit: ImminentFundingExitConfig {
            enabled: true,
            horizon_ms: 300_000,
            min_adverse_funding_bps: 5.0,
            min_net_savings_bps: 2.0,
            exit_edge_floor_bps: -15.0,
            force_ioc: true,
        },
        ..Default::default()
    };
    assert!(ok.validate().is_ok());
}

#[test]
fn m21_p21a_basis_core_staggered_imminent_exit_floor_churn_guard_and_fx_block() {
    let now = 1_700_000_000_000_u64;
    let dl = DailyLossGuard::open(None, 0.05, 1_000.0, utc_day_from_ms(now)).unwrap();
    let constraints = BasisLegConstraints {
        primary_step_size: dec("0.01"),
        primary_min_order_size: dec("0.01"),
        primary_min_order_notional_usd: 5.0,
        hedge_step_size: dec("0.01"),
        hedge_min_order_size: dec("0.01"),
        hedge_min_order_notional_usd: 5.0,
        ..Default::default()
    };

    // Staggered :00 Primary (+15 bp) vs :30 Hedge (0.0 bp at :00): Long Primary pays 15 bp.
    let fs_disabled = FundingSettlementConfig {
        enabled: true,
        pre_settlement_blackout_ms: 60_000,
        adverse_funding_block_bps: 1.0,
        funding_exit_weight: 0.0,
        max_exit_bp_adjust: 0.0,
        imminent_exit: ImminentFundingExitConfig::default(),
    };
    let fs_enabled = FundingSettlementConfig {
        imminent_exit: ImminentFundingExitConfig {
            enabled: true,
            horizon_ms: 300_000,
            min_adverse_funding_bps: 5.0,
            min_net_savings_bps: 2.0,
            exit_edge_floor_bps: -15.0,
            force_ioc: true,
        },
        ..fs_disabled
    };

    // Close edge for Long Primary (+1) = (p_bid / h_ask - 1) * 1e4 = (99.94 / 100.00 - 1) * 1e4 = -6.0 bp.
    let p_m6 = mk_book(now, "99.94", "99.96");
    let h_m6 = mk_book(now, "99.98", "100.00");
    let fc_imminent = FundingClockSample {
        next_settlement_ms: now + 180_000, // 3 min: inside 5m horizon, OUTSIDE 1m blackout!
        primary_funding_bps_per_period: 15.0,
        hedge_funding_bps_per_period: 0.0,
        primary_daily_carry_bps: Some(360.0),
        hedge_daily_carry_bps: Some(360.0),
        carry_rates_synchronous: false,
    };

    // 1. Disabled config remains bit-identical (holds at -6 bp).
    let mut eng_off = BasisCoreEngine::new(core_cfg(fs_disabled), constraints).unwrap();
    eng_off.reconcile_positions(
        dec("0.50"),
        dec("-0.50"),
        now - 1000,
        now - 1000,
        now - 1000,
    );
    let act_off = eng_off.on_books_with_context(
        BasisCoreBooksInput {
            now_ms: now,
            primary: &p_m6,
            hedge: &h_m6,
            daily_loss: &dl,
            primary_lease_ok: true,
            reference_oracle_px: None,
            regime: SessionRegime::UsRth,
        },
        BasisMarketContext {
            funding_clock: Some(fc_imminent),
            ..Default::default()
        },
    );
    assert!(matches!(act_off, BasisCoreAction::Hold { .. }));
    assert!(!eng_off.last_exit_imminent_funding());
    assert!(!eng_off.last_exit_forces_ioc());

    // 2. Enabled engine guards: outside horizon, expired clock, favorable side, wide spread, FX block.
    let mut eng = BasisCoreEngine::new(core_cfg(fs_enabled), constraints).unwrap();
    eng.reconcile_positions(
        dec("0.50"),
        dec("-0.50"),
        now - 1000,
        now - 1000,
        now - 1000,
    );

    // 2a. Outside horizon (6 min > 5 min) -> holds.
    let fc_far = FundingClockSample {
        next_settlement_ms: now + 360_000,
        ..fc_imminent
    };
    let act_far = eng.on_books_with_context(
        BasisCoreBooksInput {
            now_ms: now,
            primary: &p_m6,
            hedge: &h_m6,
            daily_loss: &dl,
            primary_lease_ok: true,
            reference_oracle_px: None,
            regime: SessionRegime::UsRth,
        },
        BasisMarketContext {
            funding_clock: Some(fc_far),
            ..Default::default()
        },
    );
    assert!(matches!(act_far, BasisCoreAction::Hold { .. }));

    // 2b. Expired clock (next_settlement_ms < now) -> holds.
    let fc_exp = FundingClockSample {
        next_settlement_ms: now - 1,
        ..fc_imminent
    };
    let act_exp = eng.on_books_with_context(
        BasisCoreBooksInput {
            now_ms: now,
            primary: &p_m6,
            hedge: &h_m6,
            daily_loss: &dl,
            primary_lease_ok: true,
            reference_oracle_px: None,
            regime: SessionRegime::UsRth,
        },
        BasisMarketContext {
            funding_clock: Some(fc_exp),
            ..Default::default()
        },
    );
    assert!(matches!(act_exp, BasisCoreAction::Hold { .. }));

    // 2c. Blown-out spread (-16 bp < -15 bp floor and < -13 bp net savings target) -> holds!
    let p_wide = mk_book(now, "99.84", "99.86");
    let act_wide = eng.on_books_with_context(
        BasisCoreBooksInput {
            now_ms: now,
            primary: &p_wide,
            hedge: &h_m6,
            daily_loss: &dl,
            primary_lease_ok: true,
            reference_oracle_px: None,
            regime: SessionRegime::UsRth,
        },
        BasisMarketContext {
            funding_clock: Some(fc_imminent),
            ..Default::default()
        },
    );
    assert!(matches!(act_wide, BasisCoreAction::Hold { .. }));
    assert!((eng.last_eff_exit_bp() - (-13.0)).abs() < 1e-9);

    // 2d. Spread -14 bp (above -15 bp hard floor, below -13 bp min_net_savings target) -> holds!
    let p_m14 = mk_book(now, "99.86", "99.88");
    let act_m14 = eng.on_books_with_context(
        BasisCoreBooksInput {
            now_ms: now,
            primary: &p_m14,
            hedge: &h_m6,
            daily_loss: &dl,
            primary_lease_ok: true,
            reference_oracle_px: None,
            regime: SessionRegime::UsRth,
        },
        BasisMarketContext {
            funding_clock: Some(fc_imminent),
            ..Default::default()
        },
    );
    assert!(matches!(act_m14, BasisCoreAction::Hold { .. }));

    // 2e. Untrusted FX parity fallback blocks voluntary imminent exit cleanly.
    let act_fx = eng.on_books_with_context(
        BasisCoreBooksInput {
            now_ms: now,
            primary: &p_m6,
            hedge: &h_m6,
            daily_loss: &dl,
            primary_lease_ok: true,
            reference_oracle_px: None,
            regime: SessionRegime::UsRth,
        },
        BasisMarketContext {
            funding_clock: Some(fc_imminent),
            block_voluntary_exit: true,
            ..Default::default()
        },
    );
    assert_eq!(
        act_fx,
        BasisCoreAction::Hold {
            reason: "voluntary_exit_fx_untrusted"
        }
    );

    // 2f. Executable -6 bp inside horizon triggers voluntary imminent ExitPairIoc with force_ioc!
    let act_exit = eng.on_books_with_context(
        BasisCoreBooksInput {
            now_ms: now,
            primary: &p_m6,
            hedge: &h_m6,
            daily_loss: &dl,
            primary_lease_ok: true,
            reference_oracle_px: None,
            regime: SessionRegime::UsRth,
        },
        BasisMarketContext {
            funding_clock: Some(fc_imminent),
            ..Default::default()
        },
    );
    assert!(matches!(
        act_exit,
        BasisCoreAction::ExitPairIoc {
            direction_primary_buy: false,
            timed_out: false,
            ..
        }
    ));
    assert!(eng.last_exit_imminent_funding());
    assert!(eng.last_exit_forces_ioc());
    assert_eq!(eng.counters.imminent_funding_exits_emitted, 1);

    // 3. Favorable side (-1 Short Primary receives +15 bp) MUST NOT trigger imminent exit!
    let mut eng_fav = BasisCoreEngine::new(core_cfg(fs_enabled), constraints).unwrap();
    eng_fav.reconcile_positions(
        dec("-0.50"),
        dec("0.50"),
        now - 1000,
        now - 1000,
        now - 1000,
    );
    let p_fav = mk_book(now, "100.04", "100.06");
    let h_fav = mk_book(now, "100.00", "100.02");
    let act_fav = eng_fav.on_books_with_context(
        BasisCoreBooksInput {
            now_ms: now,
            primary: &p_fav,
            hedge: &h_fav,
            daily_loss: &dl,
            primary_lease_ok: true,
            reference_oracle_px: None,
            regime: SessionRegime::UsRth,
        },
        BasisMarketContext {
            funding_clock: Some(fc_imminent),
            ..Default::default()
        },
    );
    assert!(matches!(act_fav, BasisCoreAction::Hold { .. }));
    assert!(!eng_fav.last_exit_imminent_funding());

    // 4. Anti-churn guard: once flat inside imminent_exit.horizon_ms (3m < 5m, even outside
    //    pre_settlement_blackout_ms = 1m!), re-entering in the adverse +1 direction is blocked!
    eng.reconcile_positions(Decimal::ZERO, Decimal::ZERO, now, now, now);
    let p_ent = mk_book(now + 100, "99.88", "99.90");
    let h_ent = mk_book(now + 100, "100.10", "100.12");
    let act_churn = eng.on_books_with_context(
        BasisCoreBooksInput {
            now_ms: now + 100,
            primary: &p_ent,
            hedge: &h_ent,
            daily_loss: &dl,
            primary_lease_ok: true,
            reference_oracle_px: None,
            regime: SessionRegime::UsRth,
        },
        BasisMarketContext {
            funding_clock: Some(fc_imminent),
            ..Default::default()
        },
    );
    assert_eq!(
        act_churn,
        BasisCoreAction::Hold {
            reason: "funding_blackout_adverse_carry"
        }
    );
    // Opposite (favorable -1) direction remains open!
    let p_rev = mk_book(now + 100, "100.10", "100.12");
    let h_rev = mk_book(now + 100, "99.88", "99.90");
    let act_rev = eng.on_books_with_context(
        BasisCoreBooksInput {
            now_ms: now + 100,
            primary: &p_rev,
            hedge: &h_rev,
            daily_loss: &dl,
            primary_lease_ok: true,
            reference_oracle_px: None,
            regime: SessionRegime::UsRth,
        },
        BasisMarketContext {
            funding_clock: Some(fc_imminent),
            ..Default::default()
        },
    );
    assert!(matches!(
        act_rev,
        BasisCoreAction::EnterPairIoc {
            direction_primary_buy: false,
            ..
        }
    ));
}

#[tokio::test]
async fn m21_p21a_live_coordinator_proactive_exit_bypasses_passive_and_guards_entry_churn() {
    let t0 = 1_700_000_000_000_u64;
    let settle_ms = t0 + 180_000; // 3 min: inside 5m horizon, outside 1m blackout
    let mut cfg: PairBasisConfig = test_support::test_cfg(
        "hl_xyz_imminent_exit",
        mk_spec(VenueKind::TradeXyz, "xyz:NVDA"),
        mk_spec(VenueKind::Entropy, "io:NVDA"),
    );
    cfg.max_order_usd = 50.0;
    cfg.passive_exit_wait_ms = 5_000; // passive Leg-1 exit enabled in non-RTH!
    cfg.market_meta.funding_settlement = FundingSettlementConfig {
        enabled: true,
        pre_settlement_blackout_ms: 60_000,
        adverse_funding_block_bps: 1.0,
        funding_exit_weight: 0.0,
        max_exit_bp_adjust: 0.0,
        imminent_exit: ImminentFundingExitConfig {
            enabled: true,
            horizon_ms: 300_000,
            min_adverse_funding_bps: 5.0,
            min_net_savings_bps: 2.0,
            exit_edge_floor_bps: -15.0,
            force_ioc: true,
        },
    };
    cfg.validate().unwrap();

    // Verify pre-dispatch revalidate_entry_market_meta also enforces the anti-churn guard!
    let p_f = VenueLegFundingSample {
        rate_bps_per_period: 15.0,
        period_ms: 3_600_000,
        next_settlement_ms: settle_ms,
        sampled_at_ms: t0 - 500,
    };
    let h_f = VenueLegFundingSample {
        rate_bps_per_period: 0.0,
        period_ms: 3_600_000,
        next_settlement_ms: settle_ms + 1_800_000,
        sampled_at_ms: t0 - 500,
    };
    let p_open = mk_book(t0, "99.94", "99.96");
    let h_open = mk_book(t0, "99.98", "100.00");
    assert_eq!(
        revalidate_entry_market_meta(
            &cfg.market_meta,
            cfg.max_venue_clock_skew_ms,
            t0,
            &p_open,
            &h_open,
            EntryMarketMetaDecision {
                direction_primary_buy: true,
                primary_price_scale: Decimal::ONE,
                had_funding_at_decision: true,
                had_oracle_at_decision: false,
            },
            Some(p_f),
            Some(h_f),
            None,
            None,
        ),
        Some("funding_blackout_adverse_carry")
    );

    let p = SimVenuePort::new(cfg.primary.clone(), 200.0).unwrap();
    let h = SimVenuePort::new(cfg.hedge.clone(), 200.0).unwrap();
    // 1. Open Long Primary outside imminent horizon (settle_ms = t0 + 180s; open at t0 - 400s).
    let t_open = t0 - 400_000;
    p.set_book(mk_book(t_open, "99.98", "100.00"));
    h.set_book(mk_book(t_open, "100.20", "100.22"));
    p.set_funding_sample(Some(VenueLegFundingSample {
        sampled_at_ms: t_open - 500,
        ..p_f
    }));
    h.set_funding_sample(Some(VenueLegFundingSample {
        sampled_at_ms: t_open - 500,
        ..h_f
    }));
    p.push_outcome(SimOrderOutcome::FillRatio(Decimal::ONE));
    h.push_outcome(SimOrderOutcome::FillRatio(Decimal::ONE));

    let mut coord =
        PairBasisCoordinator::new(cfg, p.clone(), h.clone(), 400.0, 20_000, None).unwrap();
    let entered = coord
        .step(t_open, None, SessionRegime::OffHours)
        .await
        .unwrap();
    assert!(
        matches!(
            entered,
            PairStepOutcome::PairedExecuted { kind: "enter", .. }
        ),
        "expected initial open entry, got {entered:?}"
    );

    // 2. At t0 (3 min before settlement, inside 5m horizon): close edge = -6 bp (below 0 bp exit_bp,
    //    above -13 bp imminent hurdle) -> unwinds immediately via IOC bypassing 5s passive wait!
    p.set_book(p_open);
    h.set_book(h_open);
    p.set_funding_sample(Some(p_f));
    h.set_funding_sample(Some(h_f));
    p.push_outcome(SimOrderOutcome::FillRatio(Decimal::ONE));
    h.push_outcome(SimOrderOutcome::FillRatio(Decimal::ONE));
    let out = coord.step(t0, None, SessionRegime::OffHours).await.unwrap();
    match out {
        PairStepOutcome::PairedExecuted {
            kind,
            first_leg_passive,
            first_filled,
            second_filled,
            ..
        } => {
            assert_eq!(kind, "exit");
            assert!(
                !first_leg_passive,
                "force_ioc must bypass 5s passive PostOnly exit ahead of imminent adverse funding"
            );
            assert!(first_filled > Decimal::ZERO);
            assert_eq!(first_filled, second_filled);
        }
        other => panic!("expected immediate IOC proactive exit, got {other:?}"),
    }
    assert_eq!(coord.core().counters.imminent_funding_exits_emitted, 1);
}
