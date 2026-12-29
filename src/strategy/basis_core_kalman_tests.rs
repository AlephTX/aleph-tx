use super::wp1_shared_fixtures::{dec, shared_basis_core_config, shared_constraints};
use super::*;
use crate::strategy::kalman_basis::KalmanBasisConfig;

fn base_config() -> BasisCoreConfig {
    let mut cfg = shared_basis_core_config();
    cfg.post_trade_refresh_lock = false;
    cfg.max_primary_book_age_ms = 5_000;
    cfg.max_hedge_book_age_ms = 5_000;
    cfg.max_venue_clock_skew_ms = 5_000;
    cfg.max_oracle_divergence_bps = 500.0;
    cfg.kalman_basis = Some(KalmanBasisConfig {
        ou_window: 16,
        ou_min_samples: 4,
        min_dislocation_bps: 2.0,
        max_dislocation_bps: 80.0,
        time_stop_half_life_mult: 1.0,
        max_hold_ms_cap: 600_000,
        ..KalmanBasisConfig::default()
    });
    cfg
}

#[test]
fn session_regime_override_selects_active_band_and_kalman_regime() {
    let mut cfg = base_config();
    cfg.session_bands = Some(BasisSessionBandsConfig {
        enabled: true,
        us_rth: BasisSessionBandParams {
            entry_bp: 5.0,
            exit_bp: 0.0,
            max_entry_bp: 60.0,
            slippage_bps: 4.0,
            persist_ms: Some(0),
        },
        non_rth: BasisSessionBandParams {
            entry_bp: 30.0,
            exit_bp: 0.0,
            max_entry_bp: 80.0,
            slippage_bps: 12.0,
            persist_ms: Some(0),
        },
    });
    let mut engine = BasisCoreEngine::new(cfg, shared_constraints()).unwrap();
    let guard = DailyLossGuard::open(None, 0.05, 500.0, 20261229).unwrap();
    let primary = NormalizedLegBook::from_l1(
        1_000,
        1_000,
        dec("99.90"),
        dec("10"),
        dec("100.00"),
        dec("10"),
    )
    .unwrap();
    let hedge = NormalizedLegBook::from_l1(
        1_000,
        1_000,
        dec("100.15"),
        dec("10"),
        dec("100.25"),
        dec("10"),
    )
    .unwrap();

    let ctx = BasisMarketContext {
        session_regime_override: Some(SessionRegime::OffHours),
        ..BasisMarketContext::default()
    };
    let action = engine.on_books_with_context(
        BasisCoreBooksInput {
            now_ms: 1_000,
            primary: &primary,
            hedge: &hedge,
            daily_loss: &guard,
            primary_lease_ok: true,
            reference_oracle_px: None,
            regime: SessionRegime::UsRth,
        },
        ctx,
    );
    assert!(matches!(action, BasisCoreAction::Hold { .. }));
    assert!((engine.last_eff_slippage_bps - 12.0).abs() < 1e-9);
    assert_eq!(
        engine.last_kalman_snapshot.unwrap().regime,
        SessionRegime::OffHours
    );
}

#[test]
fn kalman_dedups_repeated_frames_and_still_observes_when_entry_blocked() {
    let cfg = base_config();
    let mut engine = BasisCoreEngine::new(cfg, shared_constraints()).unwrap();
    let guard = DailyLossGuard::open(None, 0.05, 500.0, 20261229).unwrap();
    let p1 = NormalizedLegBook::from_l1(
        1_000,
        1_000,
        dec("99.99"),
        dec("10"),
        dec("100.01"),
        dec("10"),
    )
    .unwrap();
    let h1 = NormalizedLegBook::from_l1(
        1_000,
        1_000,
        dec("100.04"),
        dec("10"),
        dec("100.06"),
        dec("10"),
    )
    .unwrap();

    let _ = engine.on_books_with_context(
        BasisCoreBooksInput {
            now_ms: 1_000,
            primary: &p1,
            hedge: &h1,
            daily_loss: &guard,
            primary_lease_ok: true,
            reference_oracle_px: None,
            regime: SessionRegime::UsRth,
        },
        BasisMarketContext::default(),
    );
    let first = engine.last_kalman_snapshot.expect("initial kalman snap");

    // Identical repeated quote frame at a later wall clock must not collapse variance_p.
    for tick in 1..=5 {
        let _ = engine.on_books_with_context(
            BasisCoreBooksInput {
                now_ms: 1_000 + tick * 100,
                primary: &p1,
                hedge: &h1,
                daily_loss: &guard,
                primary_lease_ok: true,
                reference_oracle_px: None,
                regime: SessionRegime::UsRth,
            },
            BasisMarketContext::default(),
        );
    }
    let after_repeat = engine.last_kalman_snapshot.unwrap();
    assert_eq!(after_repeat.sample_count, first.sample_count);
    assert!((after_repeat.variance_p - first.variance_p).abs() < 1e-12);

    // Same-ms conflicting touch must not corrupt Kalman state.
    let p_conflict = NormalizedLegBook::from_l1(
        1_000,
        1_100,
        dec("99.95"),
        dec("10"),
        dec("100.05"),
        dec("10"),
    )
    .unwrap();
    let _ = engine.on_books_with_context(
        BasisCoreBooksInput {
            now_ms: 1_600,
            primary: &p_conflict,
            hedge: &h1,
            daily_loss: &guard,
            primary_lease_ok: true,
            reference_oracle_px: None,
            regime: SessionRegime::UsRth,
        },
        BasisMarketContext::default(),
    );
    assert_eq!(
        engine.last_kalman_snapshot.unwrap().sample_count,
        first.sample_count
    );

    // Blocked entry frame (e.g. FX/rate-limit block) MUST NOT mutate Kalman filter,
    // while `kalman_time_stop` still fires from the last valid snapshot's half-life.
    let p2 = NormalizedLegBook::from_l1(
        2_000,
        2_000,
        dec("99.99"),
        dec("10"),
        dec("100.01"),
        dec("10"),
    )
    .unwrap();
    let h2 = NormalizedLegBook::from_l1(
        2_000,
        2_000,
        dec("100.09"),
        dec("10"),
        dec("100.11"),
        dec("10"),
    )
    .unwrap();
    let _ = engine.on_books_with_context(
        BasisCoreBooksInput {
            now_ms: 2_000,
            primary: &p2,
            hedge: &h2,
            daily_loss: &guard,
            primary_lease_ok: true,
            reference_oracle_px: None,
            regime: SessionRegime::UsRth,
        },
        BasisMarketContext {
            entry_block_reason: Some("rate_budget_blocked"),
            ..BasisMarketContext::default()
        },
    );
    assert_eq!(engine.last_kalman_snapshot, Some(first));

    // Unblocked fresh quote advances sample_count cleanly.
    let _ = engine.on_books_with_context(
        BasisCoreBooksInput {
            now_ms: 2_000,
            primary: &p2,
            hedge: &h2,
            daily_loss: &guard,
            primary_lease_ok: true,
            reference_oracle_px: None,
            regime: SessionRegime::UsRth,
        },
        BasisMarketContext::default(),
    );
    let after_fresh = engine.last_kalman_snapshot.unwrap();
    assert_eq!(after_fresh.sample_count, first.sample_count + 1);
    assert_eq!(after_fresh.now_ms, 2_000);
}

#[test]
fn kalman_half_life_time_stop_still_fires_during_entry_block_without_mutating_filter() {
    let mut cfg = base_config();
    cfg.max_hold_ms = 600_000;
    cfg.kalman_basis = Some(KalmanBasisConfig {
        ou_window: 16,
        ou_min_samples: 6,
        phi_max_stationary: 0.98,
        min_dislocation_bps: 2.0,
        max_dislocation_bps: 80.0,
        time_stop_half_life_mult: 1.0,
        max_hold_ms_cap: 600_000,
        ..KalmanBasisConfig::default()
    });
    let mut engine = BasisCoreEngine::new(cfg, shared_constraints()).unwrap();
    let guard = DailyLossGuard::open(None, 0.05, 500.0, 20261229).unwrap();
    // Feed exponentially mean-reverting basis samples (0 < phi < 1) every 1000ms so OU fits a finite half-life.
    let offsets = [
        0.16, 0.08, 0.04, 0.02, 0.01, 0.0, -0.16, -0.08, -0.04, -0.02, -0.01, 0.0,
    ];
    for (idx, off) in offsets.iter().enumerate() {
        let ts = 1_000 + (idx as u64) * 1_000;
        let p =
            NormalizedLegBook::from_l1(ts, ts, dec("99.99"), dec("10"), dec("100.01"), dec("10"))
                .unwrap();
        let h_bid = Decimal::from_f64_retain(99.99 + off).unwrap().round_dp(4);
        let h_ask = Decimal::from_f64_retain(100.01 + off).unwrap().round_dp(4);
        let h = NormalizedLegBook::from_l1(ts, ts, h_bid, dec("10"), h_ask, dec("10")).unwrap();
        let _ = engine.on_books_with_context(
            BasisCoreBooksInput {
                now_ms: ts,
                primary: &p,
                hedge: &h,
                daily_loss: &guard,
                primary_lease_ok: true,
                reference_oracle_px: None,
                regime: SessionRegime::UsRth,
            },
            BasisMarketContext::default(),
        );
    }
    let prior = engine.last_kalman_snapshot.expect("fitted kalman snap");
    let hl_ms = prior.half_life_ms.expect("mean-reverting half-life fitted");
    assert!(hl_ms > 0.0 && hl_ms < 20_000.0);

    let open_ts = 14_000;
    engine.reconcile_positions(dec("0.2"), dec("-0.2"), open_ts, open_ts, open_ts);
    let stop_ts = open_ts + (hl_ms.ceil() as u64) + 500;
    let p_end = NormalizedLegBook::from_l1(
        stop_ts,
        stop_ts,
        dec("99.99"),
        dec("10"),
        dec("100.01"),
        dec("10"),
    )
    .unwrap();
    let h_end = NormalizedLegBook::from_l1(
        stop_ts,
        stop_ts,
        dec("100.20"),
        dec("10"),
        dec("100.22"),
        dec("10"),
    )
    .unwrap();
    let action = engine.on_books_with_context(
        BasisCoreBooksInput {
            now_ms: stop_ts,
            primary: &p_end,
            hedge: &h_end,
            daily_loss: &guard,
            primary_lease_ok: true,
            reference_oracle_px: None,
            regime: SessionRegime::UsRth,
        },
        BasisMarketContext {
            entry_block_reason: Some("cross_stablecoin_fx_blocked"),
            ..BasisMarketContext::default()
        },
    );
    assert!(
        matches!(
            action,
            BasisCoreAction::ExitPairIoc {
                timed_out: true,
                ..
            }
        ),
        "expected kalman_time_stop exit during entry block, got {action:?}"
    );
    assert_eq!(
        engine.last_kalman_snapshot,
        Some(prior),
        "blocked entry frame must not mutate Kalman filter"
    );
}
