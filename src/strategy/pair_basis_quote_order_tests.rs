//! Unified per-leg quote ordering, same-ms conflict, receipt high-water mark, and original
//! freshness revalidation regressions covering `review-2409c937` P1-1 and P1-2.

use super::*;
use crate::daily_loss::{DailyLossGuard, utc_day_from_ms};
use crate::runtime::pair_basis_portfolio::{
    SiblingBudgetSnapshot, portfolio_notional_entry_block_reason,
};
use crate::runtime::venue_port::adapters::SimVenuePort;
use crate::runtime::venue_port::{VenueKind, VenueMarketSpec};
use crate::strategy::basis_core::{
    BasisCoreAction, BasisCoreBooksInput, BasisCoreEngine, BasisLegConstraints, BasisMarketContext,
    BasisToxicityGuardConfig, NormalizedLegBook,
};
use crate::strategy::kalman_basis::{KalmanBasisConfig, SessionRegime};
use aleph_domain::{JournalNs, VirtualClock};
use aleph_exec::journal::{ExecutionJournal, ExecutionJournalRecord};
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

fn mk_cfg(
    primary: VenueMarketSpec,
    hedge: VenueMarketSpec,
    dry_run: bool,
    persist_ms: u64,
) -> PairBasisConfig {
    PairBasisConfig {
        pair_id: "qo_nvda".to_owned(),
        primary,
        hedge,
        entry_bp: 5.0,
        exit_bp: 0.0,
        max_entry_bp: 80.0,
        persist_ms,
        post_trade_refresh_lock: false,
        clip_usd: 20.0,
        max_notional_usd: 20.0,
        max_order_usd: 20.0,
        max_total_notional_usd: 20.0,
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
        dry_run,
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

/// Covers all 20 scenarios from Codex `review-2409c937` `admission-matrix.rs` across both live and
/// Shadow (`dry_run`), plus same-ms size conflict, duplicate expiry bound, and post-highwater recovery.
#[tokio::test]
async fn quote_order_admission_matrix_blocks_reordered_and_conflicting_entries_in_live_and_shadow()
{
    let t0 = 1_780_000_000_000_u64;
    for dry in [false, true] {
        for mode in [
            "fresh",
            "hedge_source",
            "primary_source",
            "hedge_receipt",
            "primary_receipt",
            "same_source_conflict_hedge_px",
            "same_source_conflict_primary_sz",
            "same_unchanged",
            "persistence_gap",
            "persistence_ok",
            "highwater",
        ] {
            let a = mk_spec(VenueKind::Arcus, "NVDA-USD", 0.0, 2.25, None);
            let b = mk_spec(VenueKind::TradeXyz, "xyz:NVDA", 0.3, 0.90, None);
            let persist = mode.starts_with("persistence");
            let cfg = mk_cfg(a.clone(), b.clone(), dry, if persist { 250 } else { 0 });
            let p = SimVenuePort::new(a, 500.0).unwrap();
            let h = SimVenuePort::new(b, 500.0).unwrap();
            let mut c = PairBasisCoordinator::new(
                cfg,
                p.clone(),
                h.clone(),
                1000.0,
                utc_day_from_ms(t0),
                None,
            )
            .unwrap();

            let times: &[u64] = match mode {
                "persistence_gap" => &[0, 125, 250, 499, 500],
                "persistence_ok" => &[0, 125, 250],
                "highwater" => &[0, 100, 200, 300],
                "same_unchanged" => &[0, 100, 5_100],
                _ => &[0, 100],
            };
            let mut outcomes = Vec::new();
            let mut notionals = Vec::new();
            for &dt in times {
                let now = t0 + dt;
                let first_high = dt == 0
                    && !persist
                    && mode != "highwater"
                    && mode != "same_unchanged"
                    && mode != "same_source_conflict_primary_sz";
                let mut pb = if first_high {
                    book(now, "110.20", "110.22")
                } else {
                    book(now, "99.98", "100.00")
                };
                let mut hb = if first_high {
                    book(now, "110.20", "110.22")
                } else {
                    book(now, "100.20", "100.22")
                };
                if mode == "same_unchanged" {
                    pb = if dt == 5_100 {
                        // Present profitable entry edge at +5100ms while hedge is still an
                        // unchanged duplicate from t0 (inside 5000+250ms source skew, past
                        // original 5000ms receipt age) -> MUST block with stale_hedge_book!
                        book(now, "109.98", "110.00")
                    } else {
                        book(now, "110.20", "110.22")
                    };
                    hb = book(now, "110.20", "110.22");
                    hb.source_ms = t0;
                } else if mode == "same_source_conflict_primary_sz" && dt == 0 {
                    pb = book(now, "99.98", "100.00");
                    hb = book(now, "99.98", "100.00");
                }
                if dt > 0 {
                    match mode {
                        "hedge_source" => hb.source_ms = t0 - 500,
                        "primary_source" => pb.source_ms = t0 - 500,
                        "primary_receipt" => pb.receipt_ms = t0 - 100,
                        "hedge_receipt" => hb.receipt_ms = t0 - 100,
                        "same_source_conflict_hedge_px" => hb.source_ms = t0,
                        "same_source_conflict_primary_sz" => {
                            pb.source_ms = t0;
                            pb.ask_sz = Decimal::from(5);
                            pb.asks = vec![(pb.ask_px, pb.ask_sz)];
                        }
                        "persistence_gap" if dt == 125 => hb.source_ms = t0 - 500,
                        "highwater" if dt == 100 => {
                            hb = book(now, "110.20", "110.22");
                            hb.source_ms = t0;
                        }
                        "highwater" if dt == 200 => {
                            hb = book(t0 + 50, "80.00", "80.02");
                            hb.source_ms = t0 + 1;
                        }
                        "highwater" if dt == 300 => {
                            hb = book(t0 + 120, "80.00", "80.02");
                            hb.source_ms = t0 + 2;
                        }
                        _ => {}
                    }
                }
                if mode == "highwater" && dt > 0 {
                    p.clear_book();
                } else {
                    p.set_book(pb);
                }
                h.set_book(hb);
                let sib = SiblingBudgetSnapshot::capture(
                    std::slice::from_ref(&c),
                    0,
                    c.config().primary.venue.as_str(),
                    c.config().hedge.venue.as_str(),
                );
                let out = c
                    .step_live_with_valuation(
                        &VirtualClock::new(now),
                        |_, _, ts| Some(FxQuote::new(1.0, 1.0, ts)),
                        |ts, slot| {
                            let (win, agg, _, _) = sib.with_slot(slot);
                            portfolio_notional_entry_block_reason(
                                win, ts, agg, 20.0, 20.0, true, true,
                            )
                        },
                    )
                    .await
                    .unwrap();
                let tag = match &out {
                    PairStepOutcome::Hold { reason } => {
                        reason.split(':').next().unwrap().to_owned()
                    }
                    PairStepOutcome::PairedExecuted { kind, .. } => (*kind).to_owned(),
                    PairStepOutcome::ShadowSignal { action_kind, .. } => (*action_kind).to_owned(),
                    _ => "other".to_owned(),
                };
                outcomes.push(tag);
                notionals.push(c.open_notional_usd());
            }

            let orders = p.submitted_orders().len() + h.submitted_orders().len();
            let expect_enter = if dry { "enter_pair_ioc" } else { "enter" };
            match mode {
                "fresh" => {
                    assert_eq!(outcomes[1], expect_enter, "mode={mode} dry={dry}");
                    assert_eq!(c.metrics().valid_observations, 2, "mode={mode} dry={dry}");
                    if !dry {
                        assert_eq!(orders, 2);
                        assert!((notionals[1] - 19.94179).abs() < 1e-4);
                    }
                }
                "hedge_source" | "hedge_receipt" => {
                    assert_eq!(
                        outcomes[1], "hedge_book_time_regressed",
                        "mode={mode} dry={dry}"
                    );
                    assert_eq!(orders, 0);
                    assert_eq!(c.metrics().signals_enter, 0);
                    assert_eq!(c.metrics().valid_observations, 1);
                    assert!(c.metrics().best_long_primary_edge_bp < 0.0);
                }
                "primary_source" | "primary_receipt" => {
                    assert_eq!(
                        outcomes[1], "primary_book_time_regressed",
                        "mode={mode} dry={dry}"
                    );
                    assert_eq!(orders, 0);
                    assert_eq!(c.metrics().signals_enter, 0);
                    assert_eq!(c.metrics().valid_observations, 1);
                    assert!(c.metrics().best_long_primary_edge_bp < 0.0);
                }
                "same_source_conflict_hedge_px" => {
                    assert_eq!(
                        outcomes[1], "hedge_book_same_ms_conflict",
                        "mode={mode} dry={dry}"
                    );
                    assert_eq!(orders, 0);
                    assert_eq!(c.metrics().signals_enter, 0);
                    assert_eq!(c.metrics().valid_observations, 1);
                    assert!(c.metrics().best_long_primary_edge_bp < 0.0);
                }
                "same_source_conflict_primary_sz" => {
                    assert_eq!(
                        outcomes[1], "primary_book_same_ms_conflict",
                        "mode={mode} dry={dry}"
                    );
                    assert_eq!(orders, 0);
                    assert_eq!(c.metrics().signals_enter, 0);
                    assert_eq!(c.metrics().valid_observations, 1);
                    assert!(c.metrics().best_long_primary_edge_bp < 0.0);
                }
                "same_unchanged" => {
                    assert_eq!(c.metrics().valid_observations, 2, "mode={mode} dry={dry}");
                    assert_eq!(outcomes[2], "stale_hedge_book", "mode={mode} dry={dry}");
                }
                "persistence_gap" => {
                    assert_eq!(outcomes[0], "persistence_arming");
                    assert_eq!(outcomes[1], "hedge_book_time_regressed");
                    assert_eq!(outcomes[2], "persistence_arming");
                    assert_eq!(outcomes[3], "persistence_waiting");
                    assert_eq!(outcomes[4], expect_enter, "mode={mode} dry={dry}");
                    assert_eq!(c.metrics().valid_observations, 4);
                    if !dry {
                        assert_eq!(orders, 2);
                    }
                }
                "persistence_ok" => {
                    assert_eq!(outcomes[2], expect_enter, "mode={mode} dry={dry}");
                    assert_eq!(c.metrics().valid_observations, 3);
                }
                "highwater" if !dry => {
                    assert_eq!(outcomes[0], "enter");
                    assert!((notionals[0] - 19.94179).abs() < 1e-4);
                    assert!((notionals[1] - 21.93179).abs() < 1e-4);
                    assert!((notionals[2] - 21.93179).abs() < 1e-4);
                    assert!((notionals[3] - 15.92199).abs() < 1e-4);
                }
                "highwater" => {}
                _ => unreachable!(),
            }
        }
    }
}

/// Reordered or same-ms conflicting quotes MUST NOT block open-position paired exit or
/// single-leg emergency reduction, and single-leg fetch errors still advance the surviving leg's
/// watermark; FX ticks on an unchanged raw primary book stay benign duplicates.
#[tokio::test]
async fn reordered_quotes_preserve_exits_emergency_reduce_surviving_leg_watermark_and_fx_scale() {
    let t0 = 1_780_000_000_000_u64;
    let a = mk_spec(VenueKind::Arcus, "NVDA-USD", 0.0, 2.25, Some("USDC"));
    let b = mk_spec(VenueKind::TradeXyz, "xyz:NVDA", 0.3, 0.90, Some("USDG"));
    let cfg = mk_cfg(a.clone(), b.clone(), false, 0);
    let p = SimVenuePort::new(a, 500.0).unwrap();
    let h = SimVenuePort::new(b, 500.0).unwrap();
    let mut c =
        PairBasisCoordinator::new(cfg, p.clone(), h.clone(), 1000.0, utc_day_from_ms(t0), None)
            .unwrap();

    // 1) Open hedged position on fresh books.
    p.set_book(book(t0, "99.98", "100.00"));
    h.set_book(book(t0, "100.20", "100.22"));
    let out1 = c
        .step_live(
            &VirtualClock::new(t0),
            |_, _, ts| Some(FxQuote::new(1.0, 1.0, ts)),
            |_| None,
        )
        .await
        .unwrap();
    assert!(matches!(
        out1,
        PairStepOutcome::PairedExecuted { kind: "enter", .. }
    ));
    assert!(!p.position().is_zero());

    // 2) Profitable exit with REGRESSED hedge source_ms MUST STILL EXECUTE paired exit to flat!
    let t1 = t0 + 100;
    p.set_book(book(t1, "100.10", "100.12"));
    let mut regressed_exit_h = book(t1, "100.00", "100.02");
    regressed_exit_h.source_ms = t0 - 500;
    h.set_book(regressed_exit_h);
    let out2 = c
        .step_live(
            &VirtualClock::new(t1),
            |_, _, ts| Some(FxQuote::new(1.0, 1.0, ts)),
            |_| None,
        )
        .await
        .unwrap();
    assert!(matches!(
        out2,
        PairStepOutcome::PairedExecuted { kind: "exit", .. }
    ));
    assert!(p.position().is_zero() && h.position().is_zero());

    // 3) Single-leg hedge fetch error STILL advances primary watermark to t2 = t0 + 200;
    //    when hedge recovers at t3 = t0 + 300 while primary regresses to t0 + 150 -> entry blocked!
    let t2 = t0 + 200;
    p.set_book(book(t2, "100.00", "100.02"));
    h.clear_book();
    let out3 = c
        .step_live(
            &VirtualClock::new(t2),
            |_, _, ts| Some(FxQuote::new(1.0, 1.0, ts)),
            |_| None,
        )
        .await
        .unwrap();
    assert!(
        matches!(out3, PairStepOutcome::Hold { ref reason } if reason.starts_with("hedge_book_error"))
    );

    let t3 = t0 + 300;
    let mut regressed_p = book(t3, "99.98", "100.00");
    regressed_p.source_ms = t0 + 150;
    p.set_book(regressed_p);
    h.set_book(book(t3, "100.20", "100.22"));
    let out4 = c
        .step_live(
            &VirtualClock::new(t3),
            |_, _, ts| Some(FxQuote::new(1.0, 1.0, ts)),
            |_| None,
        )
        .await
        .unwrap();
    assert!(matches!(
        out4,
        PairStepOutcome::Hold { ref reason } if reason == "primary_book_time_regressed"
    ));
    assert!(p.position().is_zero());

    // 4) Unchanged raw primary book at source_ms = t4 with FX moving 1.0000 -> 1.0004 MUST remain
    //    a benign duplicate (NOT flagged as primary_book_same_ms_conflict)!
    let t4 = t0 + 400;
    let raw_p = book(t4, "99.98", "100.00");
    p.set_book(raw_p.clone());
    h.set_book(book(t4, "99.98", "100.00"));
    let _ = c
        .step_live(
            &VirtualClock::new(t4),
            |_, _, ts| Some(FxQuote::new(1.0, 1.0, ts)),
            |_| None,
        )
        .await
        .unwrap();
    let t5 = t0 + 450;
    let mut dup_p = raw_p;
    dup_p.receipt_ms = t5;
    p.set_book(dup_p);
    h.set_book(book(t5, "100.30", "100.32"));
    let out5 = c
        .step_live(
            &VirtualClock::new(t5),
            |_, _, ts| Some(FxQuote::new(1.0004, 1.0004, ts)),
            |_| None,
        )
        .await
        .unwrap();
    assert!(
        matches!(out5, PairStepOutcome::PairedExecuted { kind: "enter", .. }),
        "FX tick on unchanged raw primary must not false-trigger conflict: {out5:?}"
    );
    // 5) Unplanned single-leg residual MUST still trigger emergency reduction even under regressed quotes!
    let t6 = t0 + 500;
    p.set_book(book(t6, "100.10", "100.12"));
    h.set_book(book(t6, "100.00", "100.02"));
    let _ = c
        .step_live(
            &VirtualClock::new(t6),
            |_, _, ts| Some(FxQuote::new(1.0, 1.0, ts)),
            |_| None,
        )
        .await
        .unwrap();
    assert!(p.position().is_zero() && h.position().is_zero());
    // Inject an unplanned primary-only residual and sync via reconcile_from_venues.
    p.set_position(Decimal::new(2, 1));
    let _ = c.reconcile_from_venues(t6 + 10).await.unwrap();
    let t7 = t0 + 600;
    let mut regressed_p_emerg = book(t7, "100.00", "100.02");
    regressed_p_emerg.source_ms = t0;
    let mut regressed_h_emerg = book(t7, "100.00", "100.02");
    regressed_h_emerg.source_ms = t0;
    p.set_book(regressed_p_emerg);
    h.set_book(regressed_h_emerg);
    let out6 = c
        .step_live(
            &VirtualClock::new(t7),
            |_, _, ts| Some(FxQuote::new(1.0, 1.0, ts)),
            |_| None,
        )
        .await
        .unwrap();
    assert!(
        matches!(out6, PairStepOutcome::SingleLegReduced { .. }),
        "regressed quotes must not block emergency single-leg reduction: {out6:?}"
    );
    assert!(
        p.position().is_zero(),
        "emergency reduction flattened primary"
    );
}

/// Entry guard MUST enforce original admission `valid_receipt_ms` (not duplicate re-read
/// `book.receipt_ms`) both before and after journaling `IntentPendingCreate`.
#[tokio::test]
async fn entry_guard_rechecks_original_duplicate_freshness_before_and_after_journal() {
    let t0 = 1_780_000_000_000_u64;
    let a = mk_spec(VenueKind::Arcus, "NVDA-USD", 0.0, 2.25, None);
    let b = mk_spec(VenueKind::TradeXyz, "xyz:NVDA", 0.3, 0.90, None);
    let mut cfg = mk_cfg(a.clone(), b.clone(), false, 0);
    cfg.toxicity_guard = BasisToxicityGuardConfig {
        enabled: true,
        max_entry_primary_age_ms: 500,
        max_entry_hedge_age_ms: 500,
        ..BasisToxicityGuardConfig::default()
    };
    let dir = std::env::temp_dir().join(format!("aleph-qo-guard-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let mut journal = ExecutionJournal::open_and_check_restart(&dir.join("journal.jsonl")).unwrap();
    journal
        .write_session_start(
            "pair_basis",
            "arcus|tradexyz",
            "qo_nvda",
            JournalNs(t0 * 1_000_000),
        )
        .unwrap();
    let p = SimVenuePort::new(a, 500.0).unwrap();
    let h = SimVenuePort::new(b, 500.0).unwrap();
    let mut c = PairBasisCoordinator::new(
        cfg,
        p.clone(),
        h.clone(),
        1000.0,
        utc_day_from_ms(t0),
        Some(journal),
    )
    .unwrap();

    // Tick 0 at t0: primary recorded with valid_receipt_ms = t0 (no edge yet).
    let p0 = book(t0, "99.98", "100.00");
    p.set_book(p0.clone());
    h.set_book(book(t0, "99.98", "100.00"));
    let _ = c
        .step_live(
            &VirtualClock::new(t0),
            |_, _, ts| Some(FxQuote::new(1.0, 1.0, ts)),
            |_| None,
        )
        .await
        .unwrap();

    // Tick 1 at t0 + 400: primary is an identical duplicate (source_ms = t0, receipt_ms = t0 + 400 ->
    // valid_receipt_ms stays t0, only 100ms left before 500ms toxicity limit).
    let mut p_dup = p0;
    p_dup.receipt_ms = t0 + 400;
    p.set_book(p_dup);
    h.set_book(book(t0 + 400, "100.20", "100.22"));

    let clock = VirtualClock::new(t0 + 400);
    let sample_calls = std::sync::atomic::AtomicUsize::new(0);
    let out = c
        .step_live_with_valuation(
            &clock,
            |_, _, ts| Some(FxQuote::new(1.0, 1.0, ts)),
            |_, _| {
                let n = sample_calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                if n == 1 {
                    clock.advance_ms(150);
                }
                None
            },
        )
        .await
        .unwrap();

    assert!(
        matches!(out, PairStepOutcome::Hold { ref reason } if reason == "toxicity_stale_entry_primary"),
        "post-journal guard must catch original duplicate receipt expiry: {out:?}"
    );
    assert_eq!(p.submitted_orders().len() + h.submitted_orders().len(), 0);
    let raw = std::fs::read_to_string(dir.join("journal.jsonl")).unwrap();
    let cancelled = raw
        .lines()
        .filter_map(|ln| serde_json::from_str::<ExecutionJournalRecord>(ln).ok())
        .any(|rec| {
            matches!(
                rec,
                ExecutionJournalRecord::IntentCancelledLocally { ref reason, .. }
                    if reason == "toxicity_stale_entry_primary"
            )
        });
    assert!(cancelled, "post-journal cancellation record missing: {raw}");
    let _ = std::fs::remove_dir_all(&dir);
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

/// Duplicate re-polls of a pre-trade snapshot MUST preserve the original `valid_receipt_ms` into
/// `BasisCoreEngine::dual_refresh_ok` so `post_trade_refresh_lock` cannot be bypassed by polling.
#[tokio::test]
async fn duplicate_rereads_respect_post_trade_refresh_lock_on_scale_in() {
    let t0 = 1_780_000_000_000_u64;
    let a = mk_spec(VenueKind::Arcus, "NVDA-USD", 0.0, 2.25, None);
    let b = mk_spec(VenueKind::TradeXyz, "xyz:NVDA", 0.3, 0.90, None);
    let mut cfg = mk_cfg(a.clone(), b.clone(), false, 0);
    cfg.post_trade_refresh_lock = true;
    cfg.clip_usd = 20.0;
    cfg.max_notional_usd = 60.0;
    cfg.max_total_notional_usd = 60.0;
    let p = SimVenuePort::new(a, 500.0).unwrap();
    let h = SimVenuePort::new(b, 500.0).unwrap();
    let mut c =
        PairBasisCoordinator::new(cfg, p.clone(), h.clone(), 1000.0, utc_day_from_ms(t0), None)
            .unwrap();

    // Tick 0: Clip #1 enters cleanly on fresh t0 books.
    let p0 = book(t0, "99.98", "100.00");
    let h0 = book(t0, "100.20", "100.22");
    p.set_book(p0.clone());
    h.set_book(h0.clone());
    let out0 = step_at(&mut c, t0).await;
    assert!(matches!(
        out0,
        PairStepOutcome::PairedExecuted { kind: "enter", .. }
    ));
    assert_eq!(p.submitted_orders().len() + h.submitted_orders().len(), 2);

    // Tick 1 (+20ms): identical pre-trade snapshot re-polled with receipt_ms = t0 + 20 MUST block.
    let mut p_dup = p0;
    p_dup.receipt_ms = t0 + 20;
    let mut h_dup = h0.clone();
    h_dup.receipt_ms = t0 + 20;
    p.set_book(p_dup);
    h.set_book(h_dup);
    let out1 = step_at(&mut c, t0 + 20).await;
    assert!(
        matches!(out1, PairStepOutcome::Hold { ref reason } if reason == "awaiting_post_trade_refresh"),
        "duplicate re-poll must not bypass post_trade_refresh_lock: {out1:?}"
    );
    assert_eq!(p.submitted_orders().len() + h.submitted_orders().len(), 2);

    // Tick 2 (+30ms): only primary refreshed while hedge is still pre-trade duplicate -> MUST block.
    let p_fresh = book(t0 + 30, "99.98", "100.00");
    let mut h_still_dup = h0;
    h_still_dup.receipt_ms = t0 + 30;
    p.set_book(p_fresh.clone());
    h.set_book(h_still_dup);
    let out2 = step_at(&mut c, t0 + 30).await;
    assert!(
        matches!(out2, PairStepOutcome::Hold { ref reason } if reason == "awaiting_post_trade_refresh"),
        "partial single-leg refresh must keep post_trade_refresh_lock armed: {out2:?}"
    );
    assert_eq!(p.submitted_orders().len() + h.submitted_orders().len(), 2);

    // Tick 3 (+40ms): hedge now refreshes (primary stays post-trade duplicate from t0 + 30) -> Clip #2 enters.
    let mut p_post_dup = p_fresh;
    p_post_dup.receipt_ms = t0 + 40;
    p.set_book(p_post_dup);
    h.set_book(book(t0 + 40, "100.20", "100.22"));
    let out3 = step_at(&mut c, t0 + 40).await;
    assert!(
        matches!(out3, PairStepOutcome::PairedExecuted { kind: "enter", .. }),
        "genuinely post-trade refreshed quotes must allow Clip #2: {out3:?}"
    );
    assert_eq!(p.submitted_orders().len() + h.submitted_orders().len(), 4);
}

/// Reordered / conflicting quotes MUST NOT poison `hedge_mid_history` or `KalmanBasisFilter` or
/// misreport toxicity jump velocity for subsequent clean ticks.
#[tokio::test]
async fn reordered_quote_does_not_poison_hedge_jump_history_or_kalman_filter() {
    let t0 = 1_780_000_000_000_u64;
    let a = mk_spec(VenueKind::Arcus, "NVDA-USD", 0.0, 2.25, None);
    let b = mk_spec(VenueKind::TradeXyz, "xyz:NVDA", 0.3, 0.90, None);
    let mut cfg = mk_cfg(a.clone(), b.clone(), false, 0);
    cfg.toxicity_guard = BasisToxicityGuardConfig {
        enabled: true,
        jump_window_ms: 2_000,
        max_hedge_abs_move_bps: 30.0,
        ..BasisToxicityGuardConfig::default()
    };
    let p = SimVenuePort::new(a, 500.0).unwrap();
    let h = SimVenuePort::new(b, 500.0).unwrap();
    let mut c = PairBasisCoordinator::new(
        cfg.clone(),
        p.clone(),
        h.clone(),
        1000.0,
        utc_day_from_ms(t0),
        None,
    )
    .unwrap();

    // Smooth hedge drift 100.00 -> 101.00 across 10s (10 bps/s, well under 30 bps / 2s cap).
    for i in 0..=10_u64 {
        let ts = t0 + i * 1_000;
        let bid = format!("{:.2}", 100.0 + (i as f64) * 0.10);
        let ask = format!("{:.2}", 100.02 + (i as f64) * 0.10);
        p.set_book(book(ts, &bid, &ask));
        h.set_book(book(ts, &bid, &ask));
        let _ = step_at(&mut c, ts).await;
    }

    // Delayed regressed hedge quote (~100 bps away) MUST return hedge_book_time_regressed and
    // leave hedge_mid_history + toxicity_blocked_entries untouched.
    let t_bad = t0 + 10_100;
    p.set_book(book(t_bad, "100.73", "100.75"));
    let mut h_regressed = book(t_bad, "100.00", "100.02");
    h_regressed.source_ms = t0 + 7_000;
    h.set_book(h_regressed);
    let out_bad = step_at(&mut c, t_bad).await;
    assert!(
        matches!(out_bad, PairStepOutcome::Hold { ref reason } if reason == "hedge_book_time_regressed"),
        "regressed hedge must report quote reason, not jump velocity: {out_bad:?}"
    );
    assert_eq!(c.core().counters.toxicity_blocked_entries, 0);
    assert_eq!(p.submitted_orders().len() + h.submitted_orders().len(), 0);

    // Immediately following clean fresh tick MUST enter without false jump-velocity lockout.
    let t_ok = t0 + 10_200;
    p.set_book(book(t_ok, "100.73", "100.75"));
    h.set_book(book(t_ok, "101.00", "101.02"));
    let out_ok = step_at(&mut c, t_ok).await;
    assert!(
        matches!(
            out_ok,
            PairStepOutcome::PairedExecuted { kind: "enter", .. }
        ),
        "subsequent fresh tick must not be falsely blocked by jump history: {out_ok:?}"
    );

    // Direct BasisCoreEngine check: quote_block_reason skips Kalman mutation while allowing exits.
    let mut core_cfg = cfg.to_basis_core_config();
    core_cfg.kalman_basis = Some(KalmanBasisConfig::default());
    let mut engine = BasisCoreEngine::new(core_cfg, BasisLegConstraints::default()).unwrap();
    let dl = DailyLossGuard::open(None, 0.05, 1_000.0, utc_day_from_ms(t0)).unwrap();
    let eval = |e: &mut BasisCoreEngine,
                ts: u64,
                pb: &NormalizedLegBook,
                hb: &NormalizedLegBook,
                qblock: Option<&'static str>| {
        e.on_books_with_context(
            BasisCoreBooksInput {
                now_ms: ts,
                primary: pb,
                hedge: hb,
                daily_loss: &dl,
                primary_lease_ok: true,
                reference_oracle_px: None,
                regime: SessionRegime::UsRth,
            },
            BasisMarketContext {
                quote_block_reason: qblock,
                ..BasisMarketContext::default()
            },
        )
    };
    let _ = eval(
        &mut engine,
        t0,
        &book(t0, "99.98", "100.00"),
        &book(t0, "99.98", "100.00"),
        None,
    );
    let snap_before = engine.last_kalman_snapshot().expect("kalman initialized");
    let act_blocked = eval(
        &mut engine,
        t0 + 100,
        &book(t0 + 100, "100.00", "100.02"),
        &book(t0 + 100, "105.00", "105.02"),
        Some("hedge_book_time_regressed"),
    );
    assert!(matches!(
        act_blocked,
        BasisCoreAction::Hold {
            reason: "hedge_book_time_regressed"
        }
    ));
    assert_eq!(engine.last_kalman_snapshot(), Some(snap_before));
    assert_eq!(engine.counters.toxicity_blocked_entries, 0);

    // Open paired position MUST still allow profitable Priority 1 exit without mutating Kalman.
    engine.reconcile_positions(Decimal::new(2, 1), Decimal::new(-2, 1), t0, t0, t0 + 150);
    let act_exit = eval(
        &mut engine,
        t0 + 200,
        &book(t0 + 200, "100.20", "100.22"),
        &book(t0 + 200, "100.00", "100.02"),
        Some("hedge_book_time_regressed"),
    );
    assert!(matches!(act_exit, BasisCoreAction::ExitPairIoc { .. }));
    assert_eq!(engine.last_kalman_snapshot(), Some(snap_before));
}
