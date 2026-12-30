//! Permanent regression tests closing all four independent audit findings:
//! 1. Pre-dispatch / post-intent Leg-2 staleness & RTH open-blackout crossing + same-source duplicate.
//! 2. Shadow (`dry_run`) vs live exact parity on Leg-2 guard blocks, downsizing, and exits.
//! 3. Partial slot override inheritance (tested in `pair_basis_portfolio_config.rs`).
//! 4. Early-return `pair_basis_leg_clocks` forensic coverage + `ShmBookPort::last_depth_provenance`.

use super::*;
use crate::runtime::venue_port::adapters::{
    HybridBookPort, ShmBookPort, SimOrderOutcome, SimVenuePort,
};
use crate::runtime::venue_port::{VenueKind, VenueMarketSpec};
use crate::shm_book::{DepthOutcome, ShmPairFeedConfig};
use crate::strategy::basis_core::NormalizedLegBook;
use crate::strategy::pair_basis::FxQuote;
use crate::strategy::pair_basis::test_support::{dec, test_cfg, test_spec};
use aleph_domain::VirtualClock;
use anyhow::Result;
use chrono::DateTime;
use rust_decimal::Decimal;

fn l2_book(
    source_ms: u64,
    receipt_ms: u64,
    bid: &str,
    ask: &str,
    sz: Decimal,
) -> NormalizedLegBook {
    let half = sz / Decimal::from(2);
    NormalizedLegBook {
        source_ms,
        receipt_ms,
        bid_px: dec(bid),
        bid_sz: half,
        ask_px: dec(ask),
        ask_sz: half,
        bids: vec![(dec(bid), half), (dec(bid) - dec("0.01"), half)],
        asks: vec![(dec(ask), half), (dec(ask) + dec("0.01"), half)],
    }
}

fn arcus_xyz_specs() -> (VenueMarketSpec, VenueMarketSpec) {
    let mut primary = test_spec(VenueKind::Arcus, "NVDA-USD");
    primary.taker_fee_bps = 2.25;
    primary.maker_fee_bps = 0.0;
    primary.step_size = dec("0.05");
    primary.min_order_size = dec("0.05");
    primary.min_order_notional_usd = 1.0;
    let mut hedge = test_spec(VenueKind::TradeXyz, "xyz:NVDA");
    hedge.step_size = dec("0.05");
    hedge.min_order_size = dec("0.05");
    hedge.min_order_notional_usd = 1.0;
    (primary, hedge)
}

fn guarded_cfg(primary: VenueMarketSpec, hedge: VenueMarketSpec, dry_run: bool) -> PairBasisConfig {
    let mut cfg = test_cfg("audit_nvda", primary, hedge);
    cfg.dry_run = dry_run;
    cfg.first_leg_override = Some(LegRole::Hedge);
    cfg.clip_usd = 21.0;
    cfg.max_order_usd = 21.0;
    cfg.max_notional_usd = 100.0;
    cfg.max_total_notional_usd = 100.0;
    cfg.entry_bp = 5.0;
    cfg.exit_bp = 1.0;
    cfg.persist_ms = 0;
    cfg.leg2_liquidity_guard.enabled = true;
    cfg.leg2_liquidity_guard.min_coverage_ratio = 2.0;
    cfg.leg2_liquidity_guard.l1_only_min_coverage_ratio = 3.0;
    cfg.leg2_liquidity_guard.max_leg2_book_age_ms = 100;
    cfg
}

#[tokio::test]
async fn audit_fix_pre_dispatch_and_post_intent_leg2_staleness_blocks_before_leg1_submit()
-> Result<()> {
    let t0 = DateTime::parse_from_rfc3339("2026-12-18T16:00:00Z")
        .unwrap()
        .timestamp_millis() as u64;
    let (primary, hedge) = arcus_xyz_specs();
    let cfg = guarded_cfg(primary.clone(), hedge.clone(), false);

    // Case A: Decision at T+90 (< 100ms), callback advances VirtualClock by +20ms -> T+110 (> 100ms)
    // before network send. Must be blocked BEFORE Leg-1 submit!
    let p = SimVenuePort::new(primary.clone(), 100.0)?;
    let h = SimVenuePort::new(hedge.clone(), 100.0)?;
    let mut c = PairBasisCoordinator::new(cfg.clone(), p.clone(), h.clone(), 200.0, 20_000, None)?;
    p.set_book(l2_book(t0, t0, "99.98", "100.00", dec("5.00")));
    h.set_book(l2_book(t0, t0, "100.20", "100.22", dec("5.00")));

    let clock = VirtualClock::new(t0 + 90);
    let mut samples = Vec::new();
    let out = c
        .step_live(
            &clock,
            |_, _, _| Some(FxQuote::new(1.0, 1.0, t0 + 90)),
            |ts| {
                samples.push(ts);
                if samples.len() == 1 {
                    clock.advance_ms(20);
                }
                None
            },
        )
        .await?;
    assert_eq!(samples[0], t0 + 90);
    assert!(samples.iter().skip(1).any(|s| *s >= t0 + 110));
    assert_eq!(
        out,
        PairStepOutcome::Hold {
            reason: "stale_leg2_entry_book".to_owned()
        }
    );
    assert_eq!(c.metrics().leg2_liquidity_blocks, 1);
    assert!(h.submitted_orders().is_empty() && p.submitted_orders().is_empty());

    // Case B: Decision already at T+110 (> 100ms) is blocked at plan time with 0 submits.
    let p2 = SimVenuePort::new(primary, 100.0)?;
    let h2 = SimVenuePort::new(hedge, 100.0)?;
    let mut c2 = PairBasisCoordinator::new(cfg, p2.clone(), h2.clone(), 200.0, 20_000, None)?;
    p2.set_book(l2_book(t0, t0, "99.98", "100.00", dec("5.00")));
    h2.set_book(l2_book(t0, t0, "100.20", "100.22", dec("5.00")));
    let out2 = c2
        .step_live(
            &VirtualClock::new(t0 + 110),
            |_, _, _| Some(FxQuote::new(1.0, 1.0, t0 + 110)),
            |_| None,
        )
        .await?;
    assert_eq!(
        out2,
        PairStepOutcome::Hold {
            reason: "stale_leg2_entry_book".to_owned()
        }
    );
    assert_eq!(c2.metrics().leg2_liquidity_blocks, 1);
    assert!(h2.submitted_orders().is_empty() && p2.submitted_orders().is_empty());
    Ok(())
}

#[tokio::test]
async fn audit_fix_same_source_duplicate_never_refreshes_leg2_staleness_clock() -> Result<()> {
    let t0 = DateTime::parse_from_rfc3339("2026-12-18T16:00:00Z")
        .unwrap()
        .timestamp_millis() as u64;
    let (primary, hedge) = arcus_xyz_specs();
    let cfg = guarded_cfg(primary.clone(), hedge.clone(), false);
    let p = SimVenuePort::new(primary, 100.0)?;
    let h = SimVenuePort::new(hedge, 100.0)?;
    let mut c = PairBasisCoordinator::new(cfg, p.clone(), h.clone(), 200.0, 20_000, None)?;

    // Tick 1 (T0): flat basis, records Primary (Leg-2) original valid_receipt_ms = T0.
    p.set_book(l2_book(t0, t0, "99.98", "100.00", dec("5.00")));
    h.set_book(l2_book(t0, t0, "99.98", "100.00", dec("5.00")));
    let _ = c
        .step_live(
            &VirtualClock::new(t0),
            |_, _, ts| Some(FxQuote::new(1.0, 1.0, ts)),
            |_| None,
        )
        .await?;

    // Tick 2 (T0 + 110ms): Primary sends a SAME-SOURCE duplicate (`source_ms = t0`) stamped with a
    // brand-new raw `receipt_ms = t0 + 110`, while Hedge jumps to trigger an entry.
    // Effective receipt age is STILL 110ms > 100ms, so entry MUST be blocked!
    p.set_book(l2_book(t0, t0 + 110, "99.98", "100.00", dec("5.00")));
    h.set_book(l2_book(t0 + 110, t0 + 110, "100.20", "100.22", dec("5.00")));
    let out = c
        .step_live(
            &VirtualClock::new(t0 + 110),
            |_, _, ts| Some(FxQuote::new(1.0, 1.0, ts)),
            |_| None,
        )
        .await?;
    assert_eq!(
        out,
        PairStepOutcome::Hold {
            reason: "stale_leg2_entry_book".to_owned()
        }
    );
    assert_eq!(c.metrics().leg2_liquidity_blocks, 1);
    assert!(h.submitted_orders().is_empty() && p.submitted_orders().is_empty());
    Ok(())
}

#[tokio::test]
async fn audit_fix_pre_dispatch_rth_open_blackout_crossing_blocks_before_leg1_submit() -> Result<()>
{
    // 2026-12-18 14:30:00Z == 09:30:00 ET (NYSE opening bell).
    let open_ms = DateTime::parse_from_rfc3339("2026-12-18T14:30:00Z")
        .unwrap()
        .timestamp_millis() as u64;
    let t_pre = open_ms - 10;
    let (primary, hedge) = arcus_xyz_specs();
    let mut cfg = guarded_cfg(primary.clone(), hedge.clone(), false);
    cfg.leg2_liquidity_guard.max_leg2_book_age_ms = 5_000;
    cfg.leg2_liquidity_guard.rth_open_blackout_ms = 300_000;

    let p = SimVenuePort::new(primary, 100.0)?;
    let h = SimVenuePort::new(hedge, 100.0)?;
    let mut c = PairBasisCoordinator::new(cfg, p.clone(), h.clone(), 200.0, 20_000, None)?;
    p.set_book(l2_book(t_pre, t_pre, "99.98", "100.00", dec("5.00")));
    h.set_book(l2_book(t_pre, t_pre, "100.20", "100.22", dec("5.00")));

    // Decision fires 10ms before open (PreMarket, allowed), then clock advances +20ms across
    // `09:30:00 ET` (UsRth + opening blackout) BEFORE network dispatch -> blocked with 0 submits!
    let clock = VirtualClock::new(t_pre);
    let mut calls = 0usize;
    let out = c
        .step_live(
            &clock,
            |_, _, ts| Some(FxQuote::new(1.0, 1.0, ts)),
            |_| {
                calls += 1;
                if calls == 1 {
                    clock.advance_ms(20);
                }
                None
            },
        )
        .await?;
    assert!(
        matches!(
            &out,
            PairStepOutcome::Hold { reason }
                if reason == "rth_open_blackout" || reason == "entry_clock_or_session_changed"
        ),
        "unexpected out: {out:?}"
    );
    assert!(h.submitted_orders().is_empty() && p.submitted_orders().is_empty());

    // Direct verification that `leg2_entry_revalidation_block` enforces `rth_open_blackout` at
    // `09:30:00.010 ET` independently of session-regime transition checks.
    assert_eq!(
        crate::strategy::pair_basis::leg2_guard::leg2_entry_revalidation_block(
            c.config(),
            open_ms + 10,
            open_ms + 10,
            open_ms + 10,
        ),
        Some("rth_open_blackout")
    );
    Ok(())
}

#[tokio::test]
async fn audit_fix_shadow_and_live_exact_parity_across_block_downsize_stale_and_exit() -> Result<()>
{
    let t0 = DateTime::parse_from_rfc3339("2026-12-18T16:00:00Z")
        .unwrap()
        .timestamp_millis() as u64;
    let (primary, hedge) = arcus_xyz_specs();

    // 1) Thin Leg-2 book: live & shadow MUST both Hold("thin_leg2_entry_book"), blocks==1, 0 submits.
    for dry_run in [false, true] {
        let cfg = guarded_cfg(primary.clone(), hedge.clone(), dry_run);
        let p = SimVenuePort::new(primary.clone(), 100.0)?;
        let h = SimVenuePort::new(hedge.clone(), 100.0)?;
        let mut c = PairBasisCoordinator::new(cfg, p.clone(), h.clone(), 200.0, 20_000, None)?;
        p.set_book(l2_book(t0, t0, "99.98", "100.00", dec("0.08")));
        h.set_book(l2_book(t0, t0, "100.20", "100.22", dec("5.00")));
        let out = c
            .step_live(
                &VirtualClock::new(t0),
                |_, _, ts| Some(FxQuote::new(1.0, 1.0, ts)),
                |_| None,
            )
            .await?;
        assert_eq!(
            out,
            PairStepOutcome::Hold {
                reason: "thin_leg2_entry_book".to_owned()
            },
            "dry_run={dry_run}"
        );
        assert_eq!(c.metrics().leg2_liquidity_blocks, 1, "dry_run={dry_run}");
        assert!(p.submitted_orders().is_empty() && h.submitted_orders().is_empty());
        let cand = c.route.candidate.as_ref().expect("route candidate");
        assert_eq!(cand.reason, "thin_leg2_entry_book");
        assert_eq!(cand.effective_quantity, Decimal::ZERO);
    }

    // 2) Partially thin Leg-2 (visible=0.34, ratio=2.0 -> downsized 0.20 -> 0.15):
    //    Live executes 0.15; Shadow emits ShadowSignal(action_kind="enter_pair_ioc", qty=0.15) with 0 submits.
    let mut live_cand_eff = Decimal::ZERO;
    let mut shadow_cand_eff = Decimal::ZERO;
    for dry_run in [false, true] {
        let cfg = guarded_cfg(primary.clone(), hedge.clone(), dry_run);
        let p = SimVenuePort::new(primary.clone(), 100.0)?;
        let h = SimVenuePort::new(hedge.clone(), 100.0)?;
        let mut c = PairBasisCoordinator::new(cfg, p.clone(), h.clone(), 200.0, 20_000, None)?;
        p.set_book(l2_book(t0, t0, "99.98", "100.00", dec("0.34")));
        h.set_book(l2_book(t0, t0, "100.20", "100.22", dec("5.00")));
        let out = c
            .step_live(
                &VirtualClock::new(t0),
                |_, _, ts| Some(FxQuote::new(1.0, 1.0, ts)),
                |_| None,
            )
            .await?;
        let cand = c.route.candidate.as_ref().expect("route candidate");
        assert_eq!(cand.quantity, dec("0.20"));
        assert_eq!(cand.effective_quantity, dec("0.15"));
        if dry_run {
            shadow_cand_eff = cand.effective_quantity;
            assert!(
                matches!(
                    out,
                    PairStepOutcome::ShadowSignal {
                        action_kind: "enter_pair_ioc",
                        raw_edge_bp: Some(_),
                        req_edge_bp: Some(_),
                        qty: Some(q),
                    } if q == dec("0.15")
                ),
                "unexpected shadow out: {out:?}"
            );
            assert!(p.submitted_orders().is_empty() && h.submitted_orders().is_empty());
        } else {
            live_cand_eff = cand.effective_quantity;
            assert!(
                matches!(
                    out,
                    PairStepOutcome::PairedExecuted {
                        kind: "enter",
                        first_filled,
                        second_filled,
                        ..
                    } if first_filled == dec("0.15") && second_filled == dec("0.15")
                ),
                "unexpected live out: {out:?}"
            );
        }
        assert_eq!(c.metrics().leg2_liquidity_blocks, 0);
    }
    assert_eq!(live_cand_eff, shadow_cand_eff);

    // 3) Risk-reducing exit on thin book: BOTH live & shadow stay exempt from Leg-2 entry guard.
    let pos = dec("0.20");
    for dry_run in [false, true] {
        let cfg = guarded_cfg(primary.clone(), hedge.clone(), dry_run);
        let p = SimVenuePort::new(primary.clone(), 100.0)?;
        let h = SimVenuePort::new(hedge.clone(), 100.0)?;
        let mut c = PairBasisCoordinator::new(cfg, p.clone(), h.clone(), 200.0, 20_000, None)?;
        c.core
            .reconcile_positions(pos, -pos, t0 - 500, t0 - 500, t0 - 500);
        p.set_position(pos);
        h.set_position(-pos);
        // Only 0.25 visible (< 2.0 * 0.20 = 0.40) -> would fail entry guard, MUST pass exit!
        p.set_book(l2_book(t0, t0, "100.10", "100.12", dec("0.25")));
        h.set_book(l2_book(t0, t0, "99.98", "100.00", dec("5.00")));
        let out = c
            .step_live(
                &VirtualClock::new(t0),
                |_, _, ts| Some(FxQuote::new(1.0, 1.0, ts)),
                |_| None,
            )
            .await?;
        if dry_run {
            assert!(
                matches!(
                    out,
                    PairStepOutcome::ShadowSignal {
                        action_kind: "exit_pair_ioc",
                        raw_edge_bp: None,
                        req_edge_bp: None,
                        qty: Some(q),
                    } if q == pos
                ),
                "unexpected shadow exit out: {out:?}"
            );
            assert!(p.submitted_orders().is_empty() && h.submitted_orders().is_empty());
        } else {
            assert!(matches!(
                out,
                PairStepOutcome::PairedExecuted { kind: "exit", .. }
            ));
        }
        assert_eq!(c.metrics().leg2_liquidity_blocks, 0);
    }
    Ok(())
}

#[tokio::test]
async fn audit_fix_early_return_leg_clocks_and_shm_port_depth_provenance() -> Result<()> {
    // 1) Exercise early-return paths (`leg1_zero_fill` and `leg1_uncertain`) through `LegClocksGuard`.
    let t0 = DateTime::parse_from_rfc3339("2026-12-18T16:00:00Z")
        .unwrap()
        .timestamp_millis() as u64;
    let (primary, hedge) = arcus_xyz_specs();
    let cfg = guarded_cfg(primary.clone(), hedge.clone(), false);
    let p = SimVenuePort::new(primary, 100.0)?;
    let h = SimVenuePort::new(hedge, 100.0)?;
    h.push_outcome(SimOrderOutcome::Reject("ioc_miss".to_owned()));
    h.push_outcome(SimOrderOutcome::UncertainTimeout);
    let mut c = PairBasisCoordinator::new(cfg, p.clone(), h.clone(), 200.0, 20_000, None)?;
    p.set_book(l2_book(t0, t0, "99.98", "100.00", dec("5.00")));
    h.set_book(l2_book(t0, t0, "100.20", "100.22", dec("5.00")));
    let out_zero = c
        .step_live(
            &VirtualClock::new(t0),
            |_, _, ts| Some(FxQuote::new(1.0, 1.0, ts)),
            |_| None,
        )
        .await?;
    assert_eq!(
        out_zero,
        PairStepOutcome::Hold {
            reason: "leg1_hedge_zero_fill".to_owned()
        }
    );
    let out_unc = c
        .step_live(
            &VirtualClock::new(t0 + 10),
            |_, _, ts| Some(FxQuote::new(1.0, 1.0, ts)),
            |_| None,
        )
        .await?;
    assert!(matches!(out_unc, PairStepOutcome::HaltedUncertain { .. }));

    // 2) Verify `ShmBookPort` and `HybridBookPort` expose live per-read `DepthProvenance`
    //    for both `AlignedL2` and `Detached` SHM v12 layouts.
    use crate::shm_depth_reader::DEPTH_MAGIC_V12;
    use crate::shm_reader::{NUM_EXCHANGES, NUM_SYMBOLS, SHM_MAGIC_V12};
    let dir = std::env::temp_dir().join(format!("aleph_shm_port_prov_{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir)?;
    let bbo_path = dir.join("bbo.shm");
    let depth_path = dir.join("depth.shm");
    let missing_depth = dir.join("missing_depth.shm");
    let version_hdr = NUM_SYMBOLS * 8;
    let mut bbo_buf = vec![0u8; version_hdr + NUM_SYMBOLS * NUM_EXCHANGES * 64];
    let mut depth_buf = vec![0u8; version_hdr + NUM_SYMBOLS * NUM_EXCHANGES * 256];
    bbo_buf[version_hdr + 48..version_hdr + 64].copy_from_slice(&SHM_MAGIC_V12);
    depth_buf[version_hdr + 184..version_hdr + 200].copy_from_slice(&DEPTH_MAGIC_V12);
    let ts_ms: u64 = 1_790_000_000_000;
    let b_off = version_hdr + 7 * 64;
    bbo_buf[b_off..b_off + 4].copy_from_slice(&2_u32.to_le_bytes());
    bbo_buf[b_off + 4] = 1;
    bbo_buf[b_off + 5] = 7;
    bbo_buf[b_off + 8..b_off + 16].copy_from_slice(&(ts_ms * 1_000_000).to_le_bytes());
    bbo_buf[b_off + 16..b_off + 24].copy_from_slice(&100.0_f64.to_le_bytes());
    bbo_buf[b_off + 24..b_off + 32].copy_from_slice(&5.0_f64.to_le_bytes());
    bbo_buf[b_off + 32..b_off + 40].copy_from_slice(&100.1_f64.to_le_bytes());
    bbo_buf[b_off + 40..b_off + 48].copy_from_slice(&4.0_f64.to_le_bytes());
    bbo_buf[b_off + 48..b_off + 56].copy_from_slice(&(ts_ms * 1_000_000).to_ne_bytes());

    let d_off = version_hdr + 7 * 256;
    depth_buf[d_off..d_off + 4].copy_from_slice(&2_u32.to_le_bytes());
    depth_buf[d_off + 4] = 7;
    depth_buf[d_off + 16..d_off + 24].copy_from_slice(&((ts_ms - 80) * 1_000_000).to_le_bytes());
    for (i, (px, sz)) in [(100.0_f64, 5.0_f64), (99.9, 10.0)].into_iter().enumerate() {
        let p = d_off + 24 + i * 16;
        depth_buf[p..p + 8].copy_from_slice(&px.to_le_bytes());
        depth_buf[p + 8..p + 16].copy_from_slice(&sz.to_le_bytes());
    }
    for (i, (px, sz)) in [(100.1_f64, 4.0_f64), (100.2, 8.0)].into_iter().enumerate() {
        let p = d_off + 104 + i * 16;
        depth_buf[p..p + 8].copy_from_slice(&px.to_le_bytes());
        depth_buf[p + 8..p + 16].copy_from_slice(&sz.to_le_bytes());
    }
    std::fs::write(&bbo_path, &bbo_buf)?;
    std::fs::write(&depth_path, &depth_buf)?;

    let mut spec = test_spec(VenueKind::Arcus, "NVDA-USD");
    spec.shm_exchange_id = Some(7);

    // Attached aligned L2 depth -> `DepthOutcome::AlignedL2` with 80ms skew!
    let shm_aligned = ShmPairFeedConfig {
        enabled: true,
        bbo_shm_path: bbo_path.to_string_lossy().into_owned(),
        depth_shm_path: depth_path.to_string_lossy().into_owned(),
        symbol_id: 0,
        primary_exchange_id: 7,
        hedge_exchange_id: 10,
    };
    let port_l2 = ShmBookPort::open(spec.clone(), &shm_aligned)?;
    let _ = port_l2.try_read_sync()?;
    let prov_l2 = port_l2
        .last_depth_provenance()
        .expect("ShmBookPort L2 provenance");
    assert_eq!(prov_l2.outcome, DepthOutcome::Valid);
    assert_eq!(prov_l2.bbo_depth_skew_ms, Some(80));
    let hybrid_l2 = HybridBookPort::new(spec.clone(), Some(port_l2), 5_000)?;
    assert_eq!(
        hybrid_l2.last_depth_provenance().map(|p| p.outcome),
        Some(DepthOutcome::Valid)
    );

    // Missing depth file -> `DepthOutcome::Detached` cleanly surfaced!
    let shm_det = ShmPairFeedConfig {
        depth_shm_path: missing_depth.to_string_lossy().into_owned(),
        ..shm_aligned
    };
    let port_det = ShmBookPort::open(spec, &shm_det)?;
    let _ = port_det.try_read_sync()?;
    assert_eq!(
        port_det.last_depth_provenance().map(|p| p.outcome),
        Some(DepthOutcome::Detached)
    );

    // 3) Stale SHM read & HybridBookPort fallback must clear prior `last_depth_provenance`.
    let stale_ms = ts_ms + 60_000;
    assert!(port_det.try_read_fresh(stale_ms, Some(5_000)).is_none());
    assert!(
        port_det.last_depth_provenance().is_none(),
        "stale try_read_fresh must clear cached DepthProvenance"
    );
    let _ = port_det.try_read_sync()?;
    assert!(port_det.last_depth_provenance().is_some());
    assert!(port_det.fetch_book(stale_ms).await.is_err());
    assert!(
        port_det.last_depth_provenance().is_none(),
        "stale fetch_book must clear cached DepthProvenance"
    );
    let _ = port_det.try_read_sync()?;
    let hybrid_det = HybridBookPort::new(spec_for_fallback(), Some(port_det), 5_000)?;
    assert!(hybrid_det.last_depth_provenance().is_some());
    assert!(hybrid_det.try_read_fast_book(stale_ms).is_none());
    assert!(
        hybrid_det.last_depth_provenance().is_none(),
        "stale HybridBookPort fast read must clear cached DepthProvenance"
    );

    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

fn spec_for_fallback() -> VenueMarketSpec {
    let mut s = test_spec(VenueKind::Arcus, "NVDA-USD");
    s.shm_exchange_id = Some(7);
    s
}

#[test]
fn leg2_guard_validate_rejects_invalid_jump_window_configs() {
    let mut cfg = crate::strategy::pair_basis::Leg2LiquidityGuardConfig {
        enabled: true,
        jump_window_ms: 0,
        max_leg2_abs_move_bps: 25.0,
        ..Default::default()
    };
    assert!(
        cfg.validate().is_err(),
        "positive max_leg2_abs_move_bps with jump_window_ms=0 must fail validation"
    );
    cfg.jump_window_ms = 60_001;
    assert!(
        cfg.validate().is_err(),
        "jump_window_ms > 60_000 must fail validation"
    );
    cfg.jump_window_ms = 60_000;
    assert!(cfg.validate().is_ok());
}

#[tokio::test]
async fn dry_run_unfeasible_exit_never_halts_or_mutates_exit_state() -> Result<()> {
    let t0 = DateTime::parse_from_rfc3339("2026-12-18T16:00:00Z")
        .unwrap()
        .timestamp_millis() as u64;
    let (mut primary, mut hedge) = arcus_xyz_specs();
    primary.step_size = dec("0.20");
    primary.min_order_size = dec("0.20");
    hedge.step_size = dec("0.20");
    hedge.min_order_size = dec("0.20");
    let mut cfg = guarded_cfg(primary.clone(), hedge.clone(), true);
    cfg.clip_usd = 10.0;
    cfg.max_order_usd = 10.0;
    let p = SimVenuePort::new(primary, 500.0)?;
    let h = SimVenuePort::new(hedge, 500.0)?;
    p.set_position(dec("0.20"));
    h.set_position(dec("-0.20"));
    let p_book = l2_book(t0, t0, "100.10", "100.12", dec("10"));
    let h_book = l2_book(t0, t0, "99.98", "100.00", dec("10"));
    p.set_book(p_book.clone());
    h.set_book(h_book.clone());
    let mut c = PairBasisCoordinator::new(cfg, p, h, 1_000.0, 20_000, None)?;
    c.reconcile_from_venues(t0 - 100).await?;
    let admission =
        super::metrics::admit_raw_books(c.core.config(), t0, &p_book, &h_book, &mut c.book_order);
    // 0.20 * $105 = $21 > max_order_usd ($10) with step_size 0.20 -> `resolved = None` ("infeasible").
    let out = c
        .execute_paired_order(
            "exit",
            false,
            dec("0.20"),
            dec("105.00"),
            dec("105.00"),
            true,
            true,
            None,
            crate::strategy::pair_basis::FxScaleTriple::PARITY,
            None,
            &p_book,
            &p_book,
            &h_book,
            admission,
            (t0, t0),
            crate::strategy::kalman_basis::SessionRegime::UsRth,
            &VirtualClock::new(t0),
            None,
            None,
        )
        .await?;
    let cand = c
        .route
        .candidate
        .as_ref()
        .unwrap_or_else(|| panic!("expected route candidate (out={out:?})"));
    assert_eq!(cand.reason, "infeasible");
    assert_eq!(
        out,
        PairStepOutcome::Hold {
            reason: "pair_order_unfeasible_under_venue_limits".to_owned()
        }
    );
    assert!(!c.is_halted(), "dry_run must never set halted=true");
    assert_eq!(c.metrics().uncertain_halts, 0);
    Ok(())
}
