//! Cross-slot valuation & cap enforcement regressions under primary/hedge book failures.

use super::*;
use crate::runtime::venue_port::adapters::SimVenuePort;
use crate::runtime::venue_port::{VenueKind, VenueMarketSpec};
use crate::strategy::basis_core::NormalizedLegBook;
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;
use std::time::Duration;

fn mk_spec(venue: VenueKind, market: &str) -> VenueMarketSpec {
    VenueMarketSpec {
        venue,
        market: market.to_owned(),
        asset_class: "equity".to_owned(),
        tier: "default".to_owned(),
        settlement_currency: None,
        maker_fee_bps: 0.30,
        taker_fee_bps: 0.90,
        maker_delay_ms: 0,
        taker_delay_ms: 0,
        step_size: Decimal::new(1, 3),
        min_order_size: Decimal::new(1, 3),
        min_order_notional_usd: 10.0,
        shm_exchange_id: None,
        shm_symbol_id: None,
    }
}

fn mk_cfg(name: &str, max_book_age_ms: u64) -> PairBasisConfig {
    PairBasisConfig {
        pair_id: format!("val_{name}"),
        primary: mk_spec(VenueKind::TradeXyz, &format!("xyz:{name}")),
        hedge: mk_spec(VenueKind::Entropy, &format!("io:{name}")),
        entry_bp: 5.0,
        exit_bp: 0.0,
        max_entry_bp: 80.0,
        persist_ms: 0,
        post_trade_refresh_lock: false,
        clip_usd: 20.0,
        max_notional_usd: 20.0,
        max_order_usd: 20.0,
        max_total_notional_usd: 20.0,
        max_hold_ms: 300_000,
        max_book_age_ms,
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
        orphan_unwind_cooldown_ms: 0,
        exit_taper_start_ms: None,
        exit_taper_floor_bp: None,
        timeout_exit_min_edge_bp: None,
        spread_cost_entry_coeff: 0.0,
        toxicity_guard: Default::default(),
    }
}

fn fresh_book(b_cents: i64, a_cents: i64) -> NormalizedLegBook {
    let ts = SystemClock.now_unix_ms();
    NormalizedLegBook::from_l1(
        ts,
        ts,
        Decimal::new(b_cents, 2),
        Decimal::TEN,
        Decimal::new(a_cents, 2),
        Decimal::TEN,
    )
    .unwrap()
}

async fn wait_until(mut cond: impl FnMut() -> bool, label: &str) {
    for _ in 0..400 {
        if cond() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!("timed out waiting for condition: {label}");
}

/// Real portfolio loop regression covering Codex `review-40002c31` P1-1:
/// - Control (primary ok) & stale primary block slot1 under $41 portfolio cap.
/// - Primary `fetch_book` Err with fresh hedge update MUST still refresh slot0 valuation and block
///   slot1 under (a) portfolio cap $41, (b) primary-venue cap $41 only, and (c) hedge-venue cap
///   $41 only, without increasing REST/book queries or counting invalid observations.
/// - Primary `fetch_book` Err when hedge price DROPS lowers slot0 valuation and frees capacity so
///   slot1 enters cleanly.
/// - After primary recovers, slot0 exits cleanly and verifies flat.
#[tokio::test]
async fn cross_slot_valuation_refreshes_on_primary_book_error_and_enforces_portfolio_and_venue_caps()
 {
    #[derive(Clone, Copy)]
    enum Scenario {
        Control,
        StalePrimary,
        MissingPrimaryPortfolioCap,
        MissingPrimaryPrimaryVenueCapOnly,
        MissingPrimaryHedgeVenueCapOnly,
        MissingPrimaryValuationDropAllowsEntry,
    }

    let cases = [
        ("control", Scenario::Control, 41.0, 100.0, 100.0, false),
        (
            "stale_primary",
            Scenario::StalePrimary,
            41.0,
            100.0,
            100.0,
            false,
        ),
        (
            "missing_primary_portfolio_cap",
            Scenario::MissingPrimaryPortfolioCap,
            41.0,
            100.0,
            100.0,
            false,
        ),
        (
            "missing_primary_primary_venue_cap",
            Scenario::MissingPrimaryPrimaryVenueCapOnly,
            100.0,
            41.0,
            200.0,
            false,
        ),
        (
            "missing_primary_hedge_venue_cap",
            Scenario::MissingPrimaryHedgeVenueCapOnly,
            100.0,
            200.0,
            41.0,
            false,
        ),
        (
            "missing_primary_valuation_drop",
            Scenario::MissingPrimaryValuationDropAllowsEntry,
            38.0,
            100.0,
            100.0,
            true,
        ),
    ];

    for (label, scenario, portfolio_cap, p_equity, h_equity, expect_slot1_entry) in cases {
        let c0 = mk_cfg("NVDA", 5_000);
        let c1 = mk_cfg("NBIS", 5_000);
        let p0 = SimVenuePort::new(c0.primary.clone(), p_equity).unwrap();
        let h0 = SimVenuePort::new(c0.hedge.clone(), h_equity).unwrap();
        let p1 = SimVenuePort::new(c1.primary.clone(), p_equity).unwrap();
        let h1 = SimVenuePort::new(c1.hedge.clone(), h_equity).unwrap();

        p0.set_book(fresh_book(9998, 10000));
        let entry_h0 = fresh_book(10020, 10022);
        let entry_h0_ts = entry_h0.source_ms;
        h0.set_book(entry_h0);
        p1.set_book(fresh_book(9998, 10000));
        h1.set_book(fresh_book(9998, 10000));

        let state_dir =
            std::env::temp_dir().join(format!("aleph-val-{label}-{}", uuid::Uuid::new_v4()));
        let opts = PairBasisRunOptions {
            state_dir: state_dir.clone(),
            confirm_live_canary: true,
            poll_ms: 5,
            reconcile_interval_ms: 500,
            max_duration_secs: Some(5),
            ..Default::default()
        };
        let stop = ShutdownLatch::new();
        let latch = stop.clone();
        let (p0d, h0d, p1d, h1d) = (p0.clone(), h0.clone(), p1.clone(), h1.clone());

        let driver = tokio::spawn(async move {
            wait_until(|| p0d.position() != Decimal::ZERO, label).await;
            let q0_before = h0d.book_queries();
            match scenario {
                Scenario::Control => {
                    p0d.set_book(fresh_book(10998, 11000));
                    h0d.set_book(fresh_book(11020, 11022));
                }
                Scenario::StalePrimary => {
                    let mut bad = fresh_book(10998, 11000);
                    bad.source_ms -= 60_000;
                    p0d.set_book(bad);
                    h0d.set_book(fresh_book(11020, 11022));
                }
                Scenario::MissingPrimaryPortfolioCap
                | Scenario::MissingPrimaryPrimaryVenueCapOnly
                | Scenario::MissingPrimaryHedgeVenueCapOnly => {
                    p0d.clear_book();
                    h0d.set_book(fresh_book(11020, 11022));
                }
                Scenario::MissingPrimaryValuationDropAllowsEntry => {
                    // Slot0 open notional drops from ~$19.94 to ~$15.92 (15.92 + 20 = 35.92 <= 38)
                    // on a strictly newer exchange quote.
                    p0d.clear_book();
                    let mut drop = fresh_book(8000, 8002);
                    let min_ts = entry_h0_ts + 1;
                    if drop.source_ms < min_ts {
                        drop.source_ms = min_ts;
                    }
                    if drop.receipt_ms < min_ts {
                        drop.receipt_ms = min_ts;
                    }
                    h0d.set_book(drop);
                }
            }
            // Wait until slot0 has processed at least one fresh hedge book fetch before opening
            // slot1's edge so both slots observe deterministic ordering without arbitrary sleeps.
            wait_until(|| h0d.book_queries() >= q0_before + 2, label).await;
            let q1_before = p1d.book_queries();
            h1d.set_book(fresh_book(10020, 10022));
            if expect_slot1_entry {
                wait_until(|| p1d.position() != Decimal::ZERO, label).await;
            } else {
                // Let slot1 evaluate several full ticks under the open edge and confirm zero orders.
                wait_until(|| p1d.book_queries() >= q1_before + 6, label).await;
            }

            let slot1_orders_during_gate =
                p1d.submitted_orders().len() + h1d.submitted_orders().len();
            let slot0_qty = p0d.position().abs().to_f64().unwrap();
            let slot1_qty = p1d.position().abs().to_f64().unwrap();

            // Recover primary on slot0 and present profitable paired exit on both slots.
            let exit_mid = if matches!(scenario, Scenario::MissingPrimaryValuationDropAllowsEntry) {
                (8005, 8006, 8000, 8001)
            } else {
                (11005, 11006, 11000, 11001)
            };
            p0d.set_book(fresh_book(exit_mid.0, exit_mid.1));
            h0d.set_book(fresh_book(exit_mid.2, exit_mid.3));
            p1d.set_book(fresh_book(10005, 10006));
            h1d.set_book(fresh_book(10000, 10001));
            wait_until(
                || p0d.position() == Decimal::ZERO && p1d.position() == Decimal::ZERO,
                label,
            )
            .await;
            latch.trigger();
            (slot1_orders_during_gate, slot0_qty, slot1_qty)
        });

        let caps = PortfolioRiskCaps {
            portfolio_max_notional_usd: portfolio_cap,
            max_venue_margin_util: 0.95,
            max_venue_leverage: 1.0,
        };
        let rep = run_guarded_portfolio_loop_with_caps(
            label,
            caps,
            vec![(c0, p0.clone(), h0.clone()), (c1, p1.clone(), h1.clone())],
            &opts,
            stop,
            |_, _, _| None,
        )
        .await
        .unwrap();
        let (slot1_orders, slot0_qty, slot1_qty) = driver.await.unwrap();
        let _ = std::fs::remove_dir_all(&state_dir);

        assert!(rep.all_clean_shutdown_verified, "{label}: clean shutdown");
        assert!(slot0_qty > 0.19, "{label}: slot0 opened");
        if expect_slot1_entry {
            assert_eq!(
                slot1_orders, 2,
                "{label}: valuation drop should unlock slot1 entry"
            );
            assert!(slot1_qty > 0.19, "{label}: slot1 filled");
        } else {
            assert_eq!(
                slot1_orders, 0,
                "{label}: slot1 must submit ZERO orders when slot0 revalued above cap"
            );
            assert_eq!(slot1_qty, 0.0, "{label}: slot1 must remain flat");
        }
        assert_eq!(
            rep.pairs[0].metrics.executed_entries, 1,
            "{label}: slot0 entries"
        );
        assert!(
            rep.pairs[0].metrics.executed_exits >= 1,
            "{label}: slot0 recovered and exited cleanly: {}",
            rep.pairs[0].metrics.executed_exits
        );
        assert_eq!(p0.position(), Decimal::ZERO, "{label}: slot0 flat");
        assert_eq!(h0.position(), Decimal::ZERO, "{label}: slot0 hedge flat");
        if matches!(
            scenario,
            Scenario::MissingPrimaryPortfolioCap
                | Scenario::MissingPrimaryPrimaryVenueCapOnly
                | Scenario::MissingPrimaryHedgeVenueCapOnly
                | Scenario::MissingPrimaryValuationDropAllowsEntry
        ) {
            assert!(
                rep.pairs[0].metrics.book_errors > 0,
                "{label}: primary book errors must still be counted"
            );
        }
    }
}

/// When an open slot loses valid hedge valuation (both legs error / stale hedge past age bound),
/// sibling slots MUST fail closed with zero new entries while open-position exit remains unblocked
/// once valid books return.
#[tokio::test]
async fn expired_or_unusable_hedge_valuation_blocks_sibling_entry_without_blocking_exit() {
    let c0 = mk_cfg("NVDA", 250);
    let c1 = mk_cfg("NBIS", 5_000);
    let p0 = SimVenuePort::new(c0.primary.clone(), 500.0).unwrap();
    let h0 = SimVenuePort::new(c0.hedge.clone(), 500.0).unwrap();
    let p1 = SimVenuePort::new(c1.primary.clone(), 500.0).unwrap();
    let h1 = SimVenuePort::new(c1.hedge.clone(), 500.0).unwrap();

    p0.set_book(fresh_book(9998, 10000));
    h0.set_book(fresh_book(10020, 10022));
    p1.set_book(fresh_book(9998, 10000));
    h1.set_book(fresh_book(9998, 10000));

    let state_dir =
        std::env::temp_dir().join(format!("aleph-val-expired-{}", uuid::Uuid::new_v4()));
    let opts = PairBasisRunOptions {
        state_dir: state_dir.clone(),
        confirm_live_canary: true,
        poll_ms: 5,
        reconcile_interval_ms: 500,
        max_duration_secs: Some(5),
        ..Default::default()
    };
    let stop = ShutdownLatch::new();
    let latch = stop.clone();
    let (p0d, h0d, p1d, h1d) = (p0.clone(), h0.clone(), p1.clone(), h1.clone());

    let driver = tokio::spawn(async move {
        // Keep slot0 books fresh during loop startup until slot0 enters.
        wait_until(
            || {
                if p0d.position() != Decimal::ZERO {
                    return true;
                }
                p0d.set_book(fresh_book(9998, 10000));
                h0d.set_book(fresh_book(10020, 10022));
                false
            },
            "slot0_enter",
        )
        .await;
        // Drop primary AND feed an invalid stale-source hedge book so slot0 cannot refresh.
        p0d.clear_book();
        let mut stale_h = fresh_book(8000, 8002);
        stale_h.source_ms -= 60_000;
        h0d.set_book(stale_h);
        // Wait past slot0's 250ms max_hedge_book_age_ms so slot0's old valuation expires.
        tokio::time::sleep(Duration::from_millis(320)).await;
        let q1_before = p1d.book_queries();
        h1d.set_book(fresh_book(10020, 10022));
        wait_until(|| p1d.book_queries() >= q1_before + 6, "slot1_blocked").await;
        let slot1_orders_while_expired =
            p1d.submitted_orders().len() + h1d.submitted_orders().len();

        // Keep slot1 flat (remove edge), restore fresh slot0 exit books -> slot0 exits cleanly!
        h1d.set_book(fresh_book(9998, 10000));
        wait_until(
            || {
                if p0d.position() == Decimal::ZERO {
                    return true;
                }
                p0d.set_book(fresh_book(10010, 10011));
                h0d.set_book(fresh_book(10000, 10001));
                false
            },
            "slot0_exit",
        )
        .await;
        latch.trigger();
        slot1_orders_while_expired
    });

    // Huge cap ($500) proves the block comes from stale/unusable valuation, not notional cap.
    let rep = run_guarded_portfolio_loop_with_caps(
        "expired_valuation_blocks_sibling",
        PortfolioRiskCaps::from_max_notional(500.0),
        vec![(c0, p0.clone(), h0.clone()), (c1, p1.clone(), h1.clone())],
        &opts,
        stop,
        |_, _, _| None,
    )
    .await
    .unwrap();
    let slot1_orders = driver.await.unwrap();
    let _ = std::fs::remove_dir_all(&state_dir);

    assert_eq!(
        slot1_orders, 0,
        "expired/unusable hedge valuation must fail closed on sibling new entries"
    );
    assert!(rep.all_clean_shutdown_verified);
    assert!(rep.pairs[0].metrics.executed_exits >= 1);
    assert_eq!(p0.position(), Decimal::ZERO);
}

/// Real portfolio loop regression covering Codex `review-c3327bbb` P1-1:
/// Delayed or reordered lower-price hedge quotes (`source_ms` regressed, both timestamps
/// regressed, `receipt_ms` regressed, or same-ms lower quote) MUST NEVER overwrite a newer
/// open-slot valuation to free portfolio notional cap, while a genuinely newer lower quote
/// DOES unlock sibling capacity and open-position exit recovers once newer quotes arrive.
#[tokio::test]
async fn regressed_or_same_ms_lower_hedge_quote_never_undervalues_open_slot() {
    #[derive(Clone, Copy)]
    enum RegressCase {
        FreshDrop,
        ExpiredDrop,
        SourceRegressed1s,
        SourceRegressed1sPrimaryMissing,
        BothRegressed1s,
        ReceiptRegressedNewerSource,
        SameMsLowerQuote,
    }

    let cases = [
        ("fresh_drop", RegressCase::FreshDrop, true),
        ("expired_drop", RegressCase::ExpiredDrop, false),
        ("source_regressed_1s", RegressCase::SourceRegressed1s, false),
        (
            "source_regressed_1s_primary_missing",
            RegressCase::SourceRegressed1sPrimaryMissing,
            false,
        ),
        ("both_regressed_1s", RegressCase::BothRegressed1s, false),
        (
            "receipt_regressed_newer_source",
            RegressCase::ReceiptRegressedNewerSource,
            false,
        ),
        ("same_ms_lower_quote", RegressCase::SameMsLowerQuote, false),
    ];

    for (label, case, expect_slot1_entry) in cases {
        let c0 = mk_cfg("NVDA", 5_000);
        let c1 = mk_cfg("NBIS", 5_000);
        let p0 = SimVenuePort::new(c0.primary.clone(), 500.0).unwrap();
        let h0 = SimVenuePort::new(c0.hedge.clone(), 500.0).unwrap();
        let p1 = SimVenuePort::new(c1.primary.clone(), 500.0).unwrap();
        let h1 = SimVenuePort::new(c1.hedge.clone(), 500.0).unwrap();

        let entry_p0 = fresh_book(9998, 10000);
        let entry_h0 = fresh_book(10020, 10022);
        let entry_ts = entry_h0.source_ms;
        p0.set_book(entry_p0);
        h0.set_book(entry_h0);
        p1.set_book(fresh_book(9998, 10000));
        h1.set_book(fresh_book(9998, 10000));

        let state_dir =
            std::env::temp_dir().join(format!("aleph-val-mono-{label}-{}", uuid::Uuid::new_v4()));
        let opts = PairBasisRunOptions {
            state_dir: state_dir.clone(),
            confirm_live_canary: true,
            poll_ms: 5,
            reconcile_interval_ms: 500,
            max_duration_secs: Some(5),
            ..Default::default()
        };
        let stop = ShutdownLatch::new();
        let latch = stop.clone();
        let (p0d, h0d, p1d, h1d) = (p0.clone(), h0.clone(), p1.clone(), h1.clone());

        let driver = tokio::spawn(async move {
            wait_until(|| p0d.position() != Decimal::ZERO, label).await;
            let q0_before = h0d.book_queries();
            let now = SystemClock.now_unix_ms();
            let mk_drop = |source_ms: u64, receipt_ms: u64| {
                NormalizedLegBook::from_l1(
                    source_ms,
                    receipt_ms,
                    Decimal::new(8000, 2),
                    Decimal::TEN,
                    Decimal::new(8002, 2),
                    Decimal::TEN,
                )
                .unwrap()
            };
            match case {
                RegressCase::FreshDrop => {
                    let ts = now.max(entry_ts + 1);
                    p0d.clear_book();
                    h0d.set_book(mk_drop(ts, ts));
                }
                RegressCase::ExpiredDrop => {
                    p0d.clear_book();
                    h0d.set_book(mk_drop(now.saturating_sub(60_000), now));
                }
                RegressCase::SourceRegressed1s => {
                    // Primary intact at fresh ts; hedge delivers delayed quote from 1s earlier.
                    p0d.set_book(fresh_book(8000, 8002));
                    h0d.set_book(mk_drop(entry_ts.saturating_sub(1_000), now.max(entry_ts)));
                }
                RegressCase::SourceRegressed1sPrimaryMissing => {
                    p0d.clear_book();
                    h0d.set_book(mk_drop(entry_ts.saturating_sub(1_000), now.max(entry_ts)));
                }
                RegressCase::BothRegressed1s => {
                    p0d.clear_book();
                    let old = entry_ts.saturating_sub(1_000);
                    h0d.set_book(mk_drop(old, old));
                }
                RegressCase::ReceiptRegressedNewerSource => {
                    p0d.clear_book();
                    h0d.set_book(mk_drop(entry_ts + 10, entry_ts.saturating_sub(1)));
                }
                RegressCase::SameMsLowerQuote => {
                    p0d.clear_book();
                    h0d.set_book(mk_drop(entry_ts, now.max(entry_ts)));
                }
            }
            wait_until(|| h0d.book_queries() >= q0_before + 3, label).await;

            let q1_before = p1d.book_queries();
            h1d.set_book(fresh_book(10020, 10022));
            if expect_slot1_entry {
                wait_until(|| p1d.position() != Decimal::ZERO, label).await;
            } else {
                wait_until(|| p1d.book_queries() >= q1_before + 6, label).await;
            }
            let slot1_orders = p1d.submitted_orders().len() + h1d.submitted_orders().len();

            // Restore strictly newer exit books so open positions close cleanly.
            let exit_ts = SystemClock.now_unix_ms().max(entry_ts + 20);
            let mk_exit = |b: i64, a: i64| {
                NormalizedLegBook::from_l1(
                    exit_ts,
                    exit_ts,
                    Decimal::new(b, 2),
                    Decimal::TEN,
                    Decimal::new(a, 2),
                    Decimal::TEN,
                )
                .unwrap()
            };
            p0d.set_book(mk_exit(10005, 10006));
            h0d.set_book(mk_exit(10000, 10001));
            p1d.set_book(mk_exit(10005, 10006));
            h1d.set_book(mk_exit(10000, 10001));
            wait_until(
                || p0d.position() == Decimal::ZERO && p1d.position() == Decimal::ZERO,
                label,
            )
            .await;
            latch.trigger();
            slot1_orders
        });

        let rep = run_guarded_portfolio_loop_with_caps(
            label,
            PortfolioRiskCaps::from_max_notional(38.0),
            vec![(c0, p0.clone(), h0.clone()), (c1, p1.clone(), h1.clone())],
            &opts,
            stop,
            |_, _, _| None,
        )
        .await
        .unwrap();
        let slot1_orders = driver.await.unwrap();
        let _ = std::fs::remove_dir_all(&state_dir);

        assert!(rep.all_clean_shutdown_verified, "{label}: clean shutdown");
        if expect_slot1_entry {
            assert_eq!(slot1_orders, 2, "{label}: fresh drop unlocks slot1");
        } else {
            assert_eq!(
                slot1_orders, 0,
                "{label}: regressed/expired/same-ms lower quote must NOT free cap"
            );
        }
        assert_eq!(p0.position(), Decimal::ZERO, "{label}: slot0 flat");
        assert_eq!(h0.position(), Decimal::ZERO, "{label}: slot0 hedge flat");
    }
}

/// Regressed or same-ms repeated hedge quotes MUST NOT renew valuation expiry: once the original
/// trusted quote ages past `max_hedge_book_age_ms`, sibling entries fail closed even if delayed
/// quotes keep arriving within `max_hedge_book_age_ms` of wall clock.
#[tokio::test]
async fn regressed_hedge_quote_does_not_renew_valuation_expiry() {
    let c0 = mk_cfg("NVDA", 250);
    let c1 = mk_cfg("NBIS", 5_000);
    let p0 = SimVenuePort::new(c0.primary.clone(), 500.0).unwrap();
    let h0 = SimVenuePort::new(c0.hedge.clone(), 500.0).unwrap();
    let p1 = SimVenuePort::new(c1.primary.clone(), 500.0).unwrap();
    let h1 = SimVenuePort::new(c1.hedge.clone(), 500.0).unwrap();

    p0.set_book(fresh_book(9998, 10000));
    let entry_h0 = fresh_book(10020, 10022);
    let mut entry_ts = entry_h0.source_ms;
    h0.set_book(entry_h0);
    p1.set_book(fresh_book(9998, 10000));
    h1.set_book(fresh_book(9998, 10000));

    let state_dir =
        std::env::temp_dir().join(format!("aleph-val-mono-expiry-{}", uuid::Uuid::new_v4()));
    let opts = PairBasisRunOptions {
        state_dir: state_dir.clone(),
        confirm_live_canary: true,
        poll_ms: 5,
        reconcile_interval_ms: 500,
        max_duration_secs: Some(5),
        ..Default::default()
    };
    let stop = ShutdownLatch::new();
    let latch = stop.clone();
    let (p0d, h0d, p1d, h1d) = (p0.clone(), h0.clone(), p1.clone(), h1.clone());

    let driver = tokio::spawn(async move {
        wait_until(
            || {
                if p0d.position() != Decimal::ZERO {
                    return true;
                }
                let hb = fresh_book(10020, 10022);
                entry_ts = hb.source_ms;
                p0d.set_book(fresh_book(9998, 10000));
                h0d.set_book(hb);
                false
            },
            "slot0_enter",
        )
        .await;
        p0d.clear_book();
        // Repeatedly feed a regressed-source quote with fresh receipt_ms while original quote ages
        // past its 250ms expiry window.
        let deadline = std::time::Instant::now() + Duration::from_millis(320);
        while std::time::Instant::now() < deadline {
            let now = SystemClock.now_unix_ms();
            let regressed = NormalizedLegBook::from_l1(
                entry_ts.saturating_sub(10),
                now,
                Decimal::new(8000, 2),
                Decimal::TEN,
                Decimal::new(8002, 2),
                Decimal::TEN,
            )
            .unwrap();
            h0d.set_book(regressed);
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let q1_before = p1d.book_queries();
        h1d.set_book(fresh_book(10020, 10022));
        wait_until(|| p1d.book_queries() >= q1_before + 6, "slot1_blocked").await;
        let slot1_orders = p1d.submitted_orders().len() + h1d.submitted_orders().len();

        h1d.set_book(fresh_book(9998, 10000));
        wait_until(
            || {
                if p0d.position() == Decimal::ZERO {
                    return true;
                }
                p0d.set_book(fresh_book(10010, 10011));
                h0d.set_book(fresh_book(10000, 10001));
                false
            },
            "slot0_exit",
        )
        .await;
        latch.trigger();
        slot1_orders
    });

    let rep = run_guarded_portfolio_loop_with_caps(
        "regressed_does_not_renew_expiry",
        PortfolioRiskCaps::from_max_notional(500.0),
        vec![(c0, p0.clone(), h0.clone()), (c1, p1.clone(), h1.clone())],
        &opts,
        stop,
        |_, _, _| None,
    )
    .await
    .unwrap();
    let slot1_orders = driver.await.unwrap();
    let _ = std::fs::remove_dir_all(&state_dir);

    assert_eq!(
        slot1_orders, 0,
        "regressed quote must not renew valuation expiry under $500 cap"
    );
    assert!(rep.all_clean_shutdown_verified);
    assert!(rep.pairs[0].metrics.executed_exits >= 1);
    assert_eq!(p0.position(), Decimal::ZERO);
}
