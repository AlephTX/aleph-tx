use super::example_cfg;
use crate::exchanges::arcus::OrderReceipt as ArcusOrderReceipt;
use crate::exchanges::hyperliquid::ExecutionStatus as HlExecutionStatus;
use crate::order_budget::{
    BudgetDecision, OrderIntentClass, VenueOrderBudget, looks_like_rate_limit_error,
};
use crate::runtime::runners::arcus_xyz::budget::{
    DualBudgetOutcome, HlSubmitOutcomeAdapter, admit_dual_venue_intent, classify_intent,
    is_arcus_rate_limit, is_hl_rate_limit,
};
use crate::runtime::runners::arcus_xyz::venues::{
    BudgetVenue, OracleFreshness, OracleGateOutcome, ShmBookFeed, adl_delta_blocks_action,
    convert_normalized_shm_pair, evaluate_action_oracle_gate, tag_venue_err, venue_from_error,
};
use crate::strategy::arcus_xyz_basis::{BasisAction, classify_arcus_submit, classify_hl_submit};
use crate::strategy::tail_risk::{AdlDeltaAction, PairedLeg};
use anyhow::Result;
use rust_decimal::Decimal;
use std::fs;
use std::path::PathBuf;

#[test]
fn classify_intent_maps_entries_exits_and_residual_hedges() {
    assert_eq!(classify_intent(&BasisAction::Hold { reason: "idle" }), None);
    assert_eq!(
        classify_intent(&BasisAction::EnterPairIoc {
            direction_arcus_buy: true,
            qty: Decimal::ONE,
            arcus_limit_px: Decimal::new(100, 0),
            xyz_limit_px: Decimal::new(100, 0),
            raw_edge_bp: 12.0,
            req_edge_bp: 10.0,
            brake_scale: 1.0,
        }),
        Some(OrderIntentClass::RiskIncreasingEntry)
    );
    assert_eq!(
        classify_intent(&BasisAction::ExitPairIoc {
            direction_arcus_buy: false,
            qty: Decimal::ONE,
            arcus_limit_px: Decimal::new(100, 0),
            xyz_limit_px: Decimal::new(100, 0),
            timed_out: false,
        }),
        Some(OrderIntentClass::ReduceOnlyExit)
    );
    assert_eq!(
        classify_intent(&BasisAction::HedgeResidualXyz {
            is_buy: true,
            qty: Decimal::ONE,
            limit_price: Decimal::new(100, 0),
            reduce_only: true,
        }),
        Some(OrderIntentClass::EmergencyHedge)
    );
    assert_eq!(
        classify_intent(&BasisAction::HedgeResidualXyz {
            is_buy: false,
            qty: Decimal::ONE,
            limit_price: Decimal::new(100, 0),
            reduce_only: false,
        }),
        Some(OrderIntentClass::EmergencyHedge)
    );
}

#[test]
fn admit_dual_venue_intent_handles_soft_cap_cooldown_exemptions_and_halt() {
    let cfg = crate::order_budget::OrderBudgetConfig {
        window_ms: 60_000,
        max_weight_per_window: 10,
        entry_soft_cap_pct: 80,
        cooldown_ms_on_rate_limit: 15_000,
        max_consecutive_rate_limits_before_halt: 5,
    };
    let mut arcus = VenueOrderBudget::new(cfg).unwrap();
    let mut hl = VenueOrderBudget::new(cfg).unwrap();

    assert_eq!(
        admit_dual_venue_intent(
            &mut arcus,
            &mut hl,
            1_000,
            OrderIntentClass::RiskIncreasingEntry
        ),
        DualBudgetOutcome::Allow
    );

    arcus.record_dispatch(1_000, 8);
    assert_eq!(
        admit_dual_venue_intent(
            &mut arcus,
            &mut hl,
            1_100,
            OrderIntentClass::RiskIncreasingEntry
        ),
        DualBudgetOutcome::SkipEntry {
            venue: "arcus",
            decision: BudgetDecision::BlockedSoftCap {
                used_weight: 8,
                soft_limit: 8,
            },
        }
    );
    assert_eq!(
        admit_dual_venue_intent(&mut arcus, &mut hl, 1_100, OrderIntentClass::ReduceOnlyExit),
        DualBudgetOutcome::Allow
    );
    assert_eq!(
        admit_dual_venue_intent(&mut arcus, &mut hl, 1_100, OrderIntentClass::EmergencyHedge),
        DualBudgetOutcome::Allow
    );

    assert!(!hl.record_rate_limit(70_000));
    assert_eq!(
        admit_dual_venue_intent(
            &mut arcus,
            &mut hl,
            75_000,
            OrderIntentClass::RiskIncreasingEntry
        ),
        DualBudgetOutcome::SkipEntry {
            venue: "hl",
            decision: BudgetDecision::BlockedCooldown {
                remaining_ms: 10_000,
            },
        }
    );
    assert_eq!(
        admit_dual_venue_intent(
            &mut arcus,
            &mut hl,
            75_000,
            OrderIntentClass::ReduceOnlyExit
        ),
        DualBudgetOutcome::Allow
    );
    assert_eq!(
        admit_dual_venue_intent(
            &mut arcus,
            &mut hl,
            75_000,
            OrderIntentClass::EmergencyHedge
        ),
        DualBudgetOutcome::Allow
    );

    assert_eq!(
        admit_dual_venue_intent(
            &mut arcus,
            &mut hl,
            85_000,
            OrderIntentClass::RiskIncreasingEntry
        ),
        DualBudgetOutcome::Allow
    );

    hl.record_success();
    for i in 0..4 {
        assert!(!hl.record_rate_limit(90_000 + i * 100));
    }
    assert!(hl.record_rate_limit(90_500));
    assert_eq!(
        admit_dual_venue_intent(
            &mut arcus,
            &mut hl,
            90_600,
            OrderIntentClass::RiskIncreasingEntry
        ),
        DualBudgetOutcome::HaltRequired { venue: "hl" }
    );
    assert_eq!(
        admit_dual_venue_intent(
            &mut arcus,
            &mut hl,
            90_600,
            OrderIntentClass::ReduceOnlyExit
        ),
        DualBudgetOutcome::Allow
    );
    assert_eq!(
        admit_dual_venue_intent(
            &mut arcus,
            &mut hl,
            90_600,
            OrderIntentClass::EmergencyHedge
        ),
        DualBudgetOutcome::Allow
    );
}

#[test]
fn rate_limit_helpers_detect_venue_errors_and_venue_tags() {
    let arc_err: Result<ArcusOrderReceipt> = Err(anyhow::anyhow!("HTTP 429 Too Many Requests"));
    let arc_out = classify_arcus_submit(&arc_err, "cid");
    assert!(is_arcus_rate_limit(&arc_err, &arc_out));

    let hl_err: Result<Vec<HlExecutionStatus>> =
        Err(anyhow::anyhow!("Too many cumulative requests: rate limit"));
    let hl_out = classify_hl_submit(&hl_err, Decimal::ONE);
    assert!(is_hl_rate_limit(&hl_err, &HlSubmitOutcomeAdapter(&hl_out)));

    let tagged =
        tag_venue_err(BudgetVenue::Arcus, anyhow::anyhow!("HTTP 429")).context("outer context");
    assert_eq!(venue_from_error(&tagged), Some(BudgetVenue::Arcus));
    assert!(looks_like_rate_limit_error(&format!("{tagged:#}")));
}

#[test]
fn shm_book_feed_reads_valid_bbo_and_depth_and_falls_back_on_stale_slot() {
    use crate::shm_depth_reader::DEPTH_MAGIC_V12;
    use crate::shm_reader::{NUM_EXCHANGES, NUM_SYMBOLS, SHM_MAGIC_V12};

    struct TempFileGuard(PathBuf);
    impl Drop for TempFileGuard {
        fn drop(&mut self) {
            let _ = fs::remove_file(&self.0);
        }
    }

    let dir = std::env::temp_dir();
    let uid = uuid::Uuid::new_v4();
    let bbo_path = dir.join(format!("test_bbo_{uid}.shm"));
    let depth_path = dir.join(format!("test_depth_{uid}.shm"));
    let _bbo_guard = TempFileGuard(bbo_path.clone());
    let _depth_guard = TempFileGuard(depth_path.clone());

    let version_hdr = NUM_SYMBOLS * 8;
    let bbo_total = version_hdr + NUM_SYMBOLS * NUM_EXCHANGES * 64;
    let mut bbo_buf = vec![0_u8; bbo_total];
    bbo_buf[version_hdr + 48..version_hdr + 64].copy_from_slice(&SHM_MAGIC_V12);

    let now_ms: u64 = 1_700_000_000_000;
    let write_bbo_slot = |buf: &mut [u8], exch: u8, ts_ns: u64, bid: f64, ask: f64| {
        let off = version_hdr + usize::from(exch) * 64;
        buf[off..off + 4].copy_from_slice(&2_u32.to_le_bytes());
        buf[off + 4] = 1;
        buf[off + 5] = exch;
        buf[off + 6..off + 8].copy_from_slice(&0_u16.to_le_bytes());
        buf[off + 8..off + 16].copy_from_slice(&ts_ns.to_le_bytes());
        buf[off + 16..off + 24].copy_from_slice(&bid.to_le_bytes());
        buf[off + 24..off + 32].copy_from_slice(&5.0_f64.to_le_bytes());
        buf[off + 32..off + 40].copy_from_slice(&ask.to_le_bytes());
        buf[off + 40..off + 48].copy_from_slice(&4.0_f64.to_le_bytes());
    };
    write_bbo_slot(&mut bbo_buf, 7, now_ms * 1_000_000, 100.0, 100.1);
    write_bbo_slot(&mut bbo_buf, 10, now_ms * 1_000_000, 100.2, 100.3);
    fs::write(&bbo_path, &bbo_buf).unwrap();

    let depth_total = version_hdr + NUM_SYMBOLS * NUM_EXCHANGES * 256;
    let mut depth_buf = vec![0_u8; depth_total];
    depth_buf[version_hdr + 184..version_hdr + 200].copy_from_slice(&DEPTH_MAGIC_V12);
    let d_off = version_hdr + 10 * 256;
    depth_buf[d_off..d_off + 4].copy_from_slice(&2_u32.to_le_bytes());
    depth_buf[d_off + 4] = 10;
    depth_buf[d_off + 6..d_off + 8].copy_from_slice(&0_u16.to_le_bytes());
    depth_buf[d_off + 16..d_off + 24].copy_from_slice(&(now_ms * 1_000_000).to_le_bytes());
    for (i, (px, sz)) in [(100.2_f64, 5.0_f64), (100.1_f64, 10.0_f64)]
        .into_iter()
        .enumerate()
    {
        let p_off = d_off + 24 + i * 16;
        depth_buf[p_off..p_off + 8].copy_from_slice(&px.to_le_bytes());
        depth_buf[p_off + 8..p_off + 16].copy_from_slice(&sz.to_le_bytes());
    }
    for (i, (px, sz)) in [(100.3_f64, 4.0_f64), (100.4_f64, 8.0_f64)]
        .into_iter()
        .enumerate()
    {
        let p_off = d_off + 104 + i * 16;
        depth_buf[p_off..p_off + 8].copy_from_slice(&px.to_le_bytes());
        depth_buf[p_off + 8..p_off + 16].copy_from_slice(&sz.to_le_bytes());
    }
    fs::write(&depth_path, &depth_buf).unwrap();

    let mut cfg = example_cfg();
    cfg.shm_book_feed.enabled = true;
    cfg.shm_book_feed.bbo_shm_path = bbo_path.display().to_string();
    cfg.shm_book_feed.depth_shm_path = depth_path.display().to_string();

    let mut feed = ShmBookFeed::try_open(&cfg).expect("SHM feed should open");
    assert!(feed.read_books(&cfg, now_ms).is_none());

    let (mut arc_norm, mut hl_norm) = feed.inner.read_pair().expect("raw V12 slots decode");
    assert!(arc_norm.feeder_receipt_ms.is_none());
    assert!(hl_norm.feeder_receipt_ms.is_none());

    arc_norm.feeder_receipt_ms = Some(now_ms);
    hl_norm.feeder_receipt_ms = Some(now_ms);
    let (arc, hl, rx_ms) =
        convert_normalized_shm_pair(&cfg, &cfg.hl_coin, now_ms, arc_norm, hl_norm)
            .expect("explicit independent feeder receipt clock should decode");
    assert_eq!(rx_ms, now_ms);
    assert_eq!(arc.bid_px, Decimal::from(100));
    assert_eq!(hl.bids.len(), 2);
    assert_eq!(hl.asks.len(), 2);

    let mut arc_skew = arc_norm;
    let mut hl_skew = hl_norm;
    arc_skew.source_ms = now_ms + 50;
    hl_skew.source_ms = now_ms + 50;
    arc_skew.feeder_receipt_ms = Some(now_ms);
    hl_skew.feeder_receipt_ms = Some(now_ms);
    let (arc_s, hl_s, rx_s) =
        convert_normalized_shm_pair(&cfg, &cfg.hl_coin, now_ms, arc_skew, hl_skew)
            .expect("small positive venue source lead should decode with true rx_ms");
    assert_eq!(rx_s, now_ms);
    assert_eq!(arc_s.source_ms, now_ms + 50);
    assert_eq!(hl_s.bbo.timestamp_ms, now_ms + 50);

    let mut arc_677 = arc_norm;
    let mut hl_677 = hl_norm;
    arc_677.source_ms = now_ms + 600;
    hl_677.source_ms = now_ms + 600;
    arc_677.feeder_receipt_ms = Some(now_ms);
    hl_677.feeder_receipt_ms = Some(now_ms);
    assert!(
        convert_normalized_shm_pair(&cfg, &cfg.hl_coin, now_ms + 500, arc_677, hl_677).is_none()
    );
}

#[test]
fn adl_delta_emergency_blocks_new_entries_and_permits_reduce_only_exits() {
    let adl_emergency = AdlDeltaAction::EmergencyReduceLeg {
        leg: PairedLeg::Primary,
        is_buy: false,
        qty_base: 2.0,
        reduce_only: true,
        elapsed_ms: 40,
        within_response_sla: true,
    };
    let adl_balanced = AdlDeltaAction::Balanced {
        net_delta_base: 0.0,
        delta_ratio: 0.0,
    };
    let entry = BasisAction::EnterPairIoc {
        direction_arcus_buy: true,
        qty: Decimal::ONE,
        arcus_limit_px: Decimal::from(100),
        xyz_limit_px: Decimal::from(100),
        raw_edge_bp: 12.0,
        req_edge_bp: 10.0,
        brake_scale: 1.0,
    };
    let exit = BasisAction::ExitPairIoc {
        direction_arcus_buy: false,
        qty: Decimal::ONE,
        arcus_limit_px: Decimal::from(100),
        xyz_limit_px: Decimal::from(100),
        timed_out: false,
    };
    let hedge_residual = BasisAction::HedgeResidualXyz {
        is_buy: false,
        qty: Decimal::ONE,
        limit_price: Decimal::from(100),
        reduce_only: true,
    };
    let hedge_residual_non_reduce = BasisAction::HedgeResidualXyz {
        is_buy: false,
        qty: Decimal::ONE,
        limit_price: Decimal::from(100),
        reduce_only: false,
    };

    assert!(adl_delta_blocks_action(&entry, &adl_emergency));
    assert!(!adl_delta_blocks_action(&exit, &adl_emergency));
    assert!(!adl_delta_blocks_action(&hedge_residual, &adl_emergency));
    assert!(adl_delta_blocks_action(
        &hedge_residual_non_reduce,
        &adl_emergency
    ));
    assert!(!adl_delta_blocks_action(&entry, &adl_balanced));
    assert!(!adl_delta_blocks_action(
        &hedge_residual_non_reduce,
        &adl_balanced
    ));
}

#[test]
fn oracle_gate_blocks_missing_or_divergent_new_entries_while_permitting_reduce_only_paths() {
    let entry = BasisAction::EnterPairIoc {
        direction_arcus_buy: true,
        qty: Decimal::ONE,
        arcus_limit_px: Decimal::from(100),
        xyz_limit_px: Decimal::from(100),
        raw_edge_bp: 12.0,
        req_edge_bp: 10.0,
        brake_scale: 1.0,
    };
    let exit = BasisAction::ExitPairIoc {
        direction_arcus_buy: false,
        qty: Decimal::ONE,
        arcus_limit_px: Decimal::from(100),
        xyz_limit_px: Decimal::from(100),
        timed_out: false,
    };
    let hedge_residual = BasisAction::HedgeResidualXyz {
        is_buy: false,
        qty: Decimal::ONE,
        limit_price: Decimal::from(100),
        reduce_only: true,
    };
    let hold = BasisAction::Hold { reason: "idle" };
    let max_div = 25.0;
    let fresh = OracleFreshness {
        source_ms: 1_000,
        now_ms: 1_000,
        max_age_ms: 2_000,
        max_future_skew_ms: 5_000,
    };

    assert_eq!(
        evaluate_action_oracle_gate(&entry, Decimal::from(100), None, max_div, fresh),
        OracleGateOutcome::BlockEntryMissingOracle
    );
    assert_eq!(
        evaluate_action_oracle_gate(
            &entry,
            "100.25".parse().unwrap(),
            Some(Decimal::from(100)),
            max_div,
            fresh,
        ),
        OracleGateOutcome::Allow
    );
    assert!(matches!(
        evaluate_action_oracle_gate(
            &entry,
            "100.25001".parse().unwrap(),
            Some(Decimal::from(100)),
            max_div,
            fresh,
        ),
        OracleGateOutcome::BlockEntryDiverged { divergence_bps } if divergence_bps > max_div
    ));
    assert!(matches!(
        evaluate_action_oracle_gate(
            &entry,
            Decimal::from(100),
            Some(Decimal::ZERO),
            max_div,
            fresh
        ),
        OracleGateOutcome::InvalidOracle { .. }
    ));

    let stale = OracleFreshness {
        source_ms: 1_000,
        now_ms: 3_001,
        max_age_ms: 2_000,
        max_future_skew_ms: 5_000,
    };
    assert!(matches!(
        evaluate_action_oracle_gate(&entry, Decimal::from(100), Some(Decimal::from(100)), max_div, stale),
        OracleGateOutcome::BlockEntryStaleOracle { age_ms } if age_ms == 2_001
    ));
    assert_eq!(
        evaluate_action_oracle_gate(
            &exit,
            Decimal::from(100),
            Some(Decimal::from(100)),
            max_div,
            stale
        ),
        OracleGateOutcome::Allow
    );
    assert_eq!(
        evaluate_action_oracle_gate(
            &hedge_residual,
            Decimal::from(100),
            Some(Decimal::from(100)),
            max_div,
            stale
        ),
        OracleGateOutcome::Allow
    );

    let zero_clock = OracleFreshness {
        source_ms: 0,
        now_ms: 0,
        max_age_ms: 2_000,
        max_future_skew_ms: 5_000,
    };
    assert!(matches!(
        evaluate_action_oracle_gate(
            &entry,
            Decimal::from(100),
            Some(Decimal::from(100)),
            max_div,
            zero_clock
        ),
        OracleGateOutcome::BlockEntryStaleOracle { .. }
    ));
    assert_eq!(
        evaluate_action_oracle_gate(
            &exit,
            Decimal::from(100),
            Some(Decimal::from(100)),
            max_div,
            zero_clock
        ),
        OracleGateOutcome::Allow
    );

    let future_skewed = OracleFreshness {
        source_ms: 6_001,
        now_ms: 1_000,
        max_age_ms: 2_000,
        max_future_skew_ms: 5_000,
    };
    assert!(matches!(
        evaluate_action_oracle_gate(
            &entry,
            Decimal::from(100),
            Some(Decimal::from(100)),
            max_div,
            future_skewed
        ),
        OracleGateOutcome::BlockEntryStaleOracle { .. }
    ));

    let bounded_skew = OracleFreshness {
        source_ms: 6_000,
        now_ms: 1_000,
        max_age_ms: 2_000,
        max_future_skew_ms: 5_000,
    };
    assert_eq!(
        evaluate_action_oracle_gate(
            &entry,
            Decimal::from(100),
            Some(Decimal::from(100)),
            max_div,
            bounded_skew
        ),
        OracleGateOutcome::Allow
    );

    for oracle_px in [None, Some(Decimal::from(99))] {
        assert_eq!(
            evaluate_action_oracle_gate(&exit, Decimal::from(100), oracle_px, max_div, fresh),
            OracleGateOutcome::Allow
        );
        assert_eq!(
            evaluate_action_oracle_gate(
                &hedge_residual,
                Decimal::from(100),
                oracle_px,
                max_div,
                fresh
            ),
            OracleGateOutcome::Allow
        );
        assert_eq!(
            evaluate_action_oracle_gate(&hold, Decimal::from(100), oracle_px, max_div, fresh),
            OracleGateOutcome::Allow
        );
    }
}
