use super::example_cfg;
use crate::exchanges::hyperliquid::{self, PerpMarket};
use crate::execution::{
    CancelLeaseSupervisor, DefensiveMode, DmsTrackStatus, PreTradeRiskPipeline, RiskBlockReason,
    RiskVerdict, TrackLeaseRegistration, VenueId,
};
use crate::order_budget::{BudgetDecision, LinkedLimitWeightPair, OrderIntentClass};
use crate::runtime::app_harness::clock_to_monotonic_instant;
use crate::runtime::runners::arcus_xyz::budget::{
    DualBudgetOutcome, PreTradeRiskEvalInput, admit_multi_bucket_intent,
    build_multi_bucket_order_budget, classify_intent, evaluate_pretrade_risk_for_action,
};
use crate::runtime::runners::arcus_xyz::venues::{
    ARCUS_DMS_TRACK_ID, RuntimeHlMarketStatus, evaluate_runtime_hl_market_policy,
};
use crate::strategy::arcus_xyz_basis::{BasisAction, BasisDmsPreset};
use aleph_domain::VirtualClock;
use rust_decimal::Decimal;
use std::fs;
use std::time::Duration;

#[test]
fn wp1c_runtime_hl_market_policy_revalidates_growth_mode_fee_scale_and_delisting() {
    let cfg = example_cfg();
    let make_market =
        |growth_mode: Option<&str>, is_delisted: bool, fee_scale: Option<&str>| PerpMarket {
            asset_id: 110_000,
            asset: hyperliquid::PerpAsset {
                name: cfg.hl_coin.clone(),
                sz_decimals: 2,
                max_leverage: 10,
                is_delisted,
                growth_mode: growth_mode.map(str::to_owned),
                deployer_fee_scale: fee_scale.map(str::to_owned),
            },
            collateral_token: Some(0),
            mark_price: Decimal::from(100),
            oracle_price: Decimal::from(100),
            hourly_funding: Decimal::ZERO,
            open_interest: Decimal::from(1000),
        };

    assert_eq!(
        evaluate_runtime_hl_market_policy(
            Some(&make_market(Some("enabled"), false, Some("1.0"))),
            &cfg
        ),
        RuntimeHlMarketStatus::Normal
    );
    assert!(matches!(
        evaluate_runtime_hl_market_policy(
            Some(&make_market(Some("disabled"), false, Some("1.0"))),
            &cfg
        ),
        RuntimeHlMarketStatus::ReduceOnly { .. }
    ));
    assert!(matches!(
        evaluate_runtime_hl_market_policy(
            Some(&make_market(Some("enabled"), false, Some("2.0"))),
            &cfg
        ),
        RuntimeHlMarketStatus::ReduceOnly { .. }
    ));
    assert!(matches!(
        evaluate_runtime_hl_market_policy(
            Some(&make_market(Some("enabled"), true, Some("1.0"))),
            &cfg
        ),
        RuntimeHlMarketStatus::HaltAndFlatten { .. }
    ));
    assert!(matches!(
        evaluate_runtime_hl_market_policy(None, &cfg),
        RuntimeHlMarketStatus::ReduceOnly { .. }
    ));

    assert_eq!(
        classify_intent(&BasisAction::EmergencyReduceArcus {
            is_buy: false,
            qty: Decimal::ONE,
            limit_price: Decimal::from(100),
            reduce_only: true,
        }),
        Some(OrderIntentClass::EmergencyHedge)
    );
    assert_eq!(
        classify_intent(&BasisAction::HaltAndFlatten {
            net_delta_base: 1.0,
            elapsed_ms: 250,
            reason: "adl".into(),
        }),
        None
    );
}

#[test]
fn wave2_multi_bucket_order_budget_with_shared_quota_backing_enforces_cross_process_limits() {
    let root = std::env::temp_dir().join(format!(
        "arcus_xyz_wave2_shared_quota_{}",
        uuid::Uuid::new_v4()
    ));
    fs::create_dir_all(&root).unwrap();

    let mut cfg = example_cfg();
    cfg.order_budget.max_weight_per_window = 5;
    cfg.order_budget.entry_soft_cap_pct = 80;
    cfg.shared_quota.arcus_ledger_path = Some(root.join("arcus_quota.bin"));
    cfg.shared_quota.hl_ledger_path = Some(root.join("hl_quota.bin"));
    cfg.shared_quota.capacity = Some(32);

    let mut budget_a = build_multi_bucket_order_budget(&cfg).unwrap();
    let mut budget_b = build_multi_bucket_order_budget(&cfg).unwrap();
    let pairs = [
        LinkedLimitWeightPair::unit("arcus"),
        LinkedLimitWeightPair::unit("hl"),
    ];

    for i in 0..4 {
        assert_eq!(
            admit_multi_bucket_intent(
                &mut budget_a,
                10_000 + i,
                OrderIntentClass::RiskIncreasingEntry,
                &pairs
            ),
            DualBudgetOutcome::Allow
        );
        budget_a.record_linked_dispatch(10_000 + i, &pairs);
    }

    assert!(matches!(
        admit_multi_bucket_intent(
            &mut budget_b,
            10_100,
            OrderIntentClass::RiskIncreasingEntry,
            &pairs
        ),
        DualBudgetOutcome::SkipEntry {
            venue: "arcus",
            decision: BudgetDecision::BlockedSoftCap {
                used_weight: 4,
                soft_limit: 4
            }
        }
    ));
    assert_eq!(
        admit_multi_bucket_intent(
            &mut budget_b,
            10_100,
            OrderIntentClass::ReduceOnlyExit,
            &pairs
        ),
        DualBudgetOutcome::Allow
    );
    assert_eq!(
        admit_multi_bucket_intent(
            &mut budget_b,
            10_100,
            OrderIntentClass::EmergencyHedge,
            &[LinkedLimitWeightPair::unit("hl")]
        ),
        DualBudgetOutcome::Allow
    );

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn wave2_pretrade_risk_pipeline_blocks_entries_on_faults_while_exempting_exits_and_hedges() {
    let mut pipeline = PreTradeRiskPipeline::new(150.0).unwrap();
    let entry = BasisAction::EnterPairIoc {
        direction_arcus_buy: true,
        qty: Decimal::ONE,
        arcus_limit_px: Decimal::from(100),
        xyz_limit_px: Decimal::from(101),
        raw_edge_bp: 15.0,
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
    let hedge = BasisAction::HedgeResidualXyz {
        is_buy: false,
        qty: Decimal::ONE,
        limit_price: Decimal::from(100),
        reduce_only: true,
    };

    assert_eq!(
        evaluate_pretrade_risk_for_action(
            &mut pipeline,
            &PreTradeRiskEvalInput {
                action: &entry,
                inv_arc: Decimal::ZERO,
                inv_xyz: Decimal::ZERO,
                ref_px: Decimal::from(100),
                since_start: Duration::from_millis(100),
                daily_loss_breached: false,
                dms_valid: true,
                rate_budget_allowed: true,
                reduce_only_active: false,
            }
        ),
        RiskVerdict::Allowed
    );

    assert_eq!(
        evaluate_pretrade_risk_for_action(
            &mut pipeline,
            &PreTradeRiskEvalInput {
                action: &entry,
                inv_arc: Decimal::ONE,
                inv_xyz: Decimal::from(-1),
                ref_px: Decimal::from(100),
                since_start: Duration::from_millis(200),
                daily_loss_breached: false,
                dms_valid: true,
                rate_budget_allowed: true,
                reduce_only_active: false,
            }
        ),
        RiskVerdict::Blocked(RiskBlockReason::ExposureCapExceeded)
    );

    assert_eq!(
        evaluate_pretrade_risk_for_action(
            &mut pipeline,
            &PreTradeRiskEvalInput {
                action: &entry,
                inv_arc: Decimal::ZERO,
                inv_xyz: Decimal::ZERO,
                ref_px: Decimal::from(100),
                since_start: Duration::from_millis(300),
                daily_loss_breached: false,
                dms_valid: true,
                rate_budget_allowed: true,
                reduce_only_active: true,
            }
        ),
        RiskVerdict::Blocked(RiskBlockReason::DefensiveModeActive(
            DefensiveMode::ReduceOnly
        ))
    );
    assert_eq!(
        evaluate_pretrade_risk_for_action(
            &mut pipeline,
            &PreTradeRiskEvalInput {
                action: &exit,
                inv_arc: Decimal::ONE,
                inv_xyz: Decimal::from(-1),
                ref_px: Decimal::from(100),
                since_start: Duration::from_millis(310),
                daily_loss_breached: true,
                dms_valid: false,
                rate_budget_allowed: false,
                reduce_only_active: true,
            }
        ),
        RiskVerdict::Allowed
    );
    assert_eq!(
        evaluate_pretrade_risk_for_action(
            &mut pipeline,
            &PreTradeRiskEvalInput {
                action: &hedge,
                inv_arc: Decimal::ONE,
                inv_xyz: Decimal::ZERO,
                ref_px: Decimal::from(100),
                since_start: Duration::from_millis(320),
                daily_loss_breached: true,
                dms_valid: false,
                rate_budget_allowed: false,
                reduce_only_active: true,
            }
        ),
        RiskVerdict::Allowed
    );

    // P0-2: Fat-finger low limit prices ($1) must be valued at book ref_px ($200), blocking
    // RiskIncreasingEntry above the $150 cap while keeping ReduceOnlyExit & EmergencyHedge exempt.
    let fat_finger_entry = BasisAction::EnterPairIoc {
        direction_arcus_buy: true,
        qty: Decimal::ONE,
        arcus_limit_px: Decimal::ONE,
        xyz_limit_px: Decimal::ONE,
        raw_edge_bp: 10.0,
        req_edge_bp: 5.0,
        brake_scale: 1.0,
    };
    assert_eq!(
        evaluate_pretrade_risk_for_action(
            &mut pipeline,
            &PreTradeRiskEvalInput {
                action: &fat_finger_entry,
                inv_arc: Decimal::ZERO,
                inv_xyz: Decimal::ZERO,
                ref_px: Decimal::from(200),
                since_start: Duration::from_millis(400),
                daily_loss_breached: false,
                dms_valid: true,
                rate_budget_allowed: true,
                reduce_only_active: false,
            }
        ),
        RiskVerdict::Blocked(RiskBlockReason::ExposureCapExceeded)
    );
    assert_eq!(
        evaluate_pretrade_risk_for_action(
            &mut pipeline,
            &PreTradeRiskEvalInput {
                action: &fat_finger_entry,
                inv_arc: Decimal::ZERO,
                inv_xyz: Decimal::ZERO,
                ref_px: Decimal::from(-1),
                since_start: Duration::from_millis(410),
                daily_loss_breached: false,
                dms_valid: true,
                rate_budget_allowed: true,
                reduce_only_active: false,
            }
        ),
        RiskVerdict::Blocked(RiskBlockReason::ExposureCapExceeded)
    );
    let fat_finger_exit = BasisAction::ExitPairIoc {
        direction_arcus_buy: false,
        qty: Decimal::from(5),
        arcus_limit_px: Decimal::ONE,
        xyz_limit_px: Decimal::ONE,
        timed_out: false,
    };
    assert_eq!(
        evaluate_pretrade_risk_for_action(
            &mut pipeline,
            &PreTradeRiskEvalInput {
                action: &fat_finger_exit,
                inv_arc: Decimal::from(5),
                inv_xyz: Decimal::from(-5),
                ref_px: Decimal::from(200),
                since_start: Duration::from_millis(420),
                daily_loss_breached: true,
                dms_valid: false,
                rate_budget_allowed: false,
                reduce_only_active: true,
            }
        ),
        RiskVerdict::Allowed
    );
    let emergency_reduce = BasisAction::EmergencyReduceArcus {
        is_buy: false,
        qty: Decimal::from(5),
        limit_price: Decimal::ONE,
        reduce_only: true,
    };
    assert_eq!(
        evaluate_pretrade_risk_for_action(
            &mut pipeline,
            &PreTradeRiskEvalInput {
                action: &emergency_reduce,
                inv_arc: Decimal::from(5),
                inv_xyz: Decimal::ZERO,
                ref_px: Decimal::from(200),
                since_start: Duration::from_millis(430),
                daily_loss_breached: true,
                dms_valid: false,
                rate_budget_allowed: false,
                reduce_only_active: true,
            }
        ),
        RiskVerdict::Allowed
    );
}

#[test]
fn wave2_cancel_lease_supervisor_lifecycle_renewal_fire_cap_and_clean_disarm() {
    let mut sup = CancelLeaseSupervisor::new(2).unwrap();
    sup.register_track(
        TrackLeaseRegistration {
            track_id: ARCUS_DMS_TRACK_ID.to_string(),
            venue_id: VenueId::ARCUS,
            account_index: 0,
            market_id: Some(7),
            policy: BasisDmsPreset::HighSafety.policy(),
        },
        20_000,
    )
    .unwrap();

    let clk = VirtualClock::new(1_700_000_000_000);
    let t0 = clock_to_monotonic_instant(&clk);
    assert!(!sup.allows_new_exposure(ARCUS_DMS_TRACK_ID, t0, 20_000));
    let deadline = sup
        .begin_renewal(ARCUS_DMS_TRACK_ID, 1_700_000_000_000_000_000, t0, 20_000)
        .unwrap();
    assert!(deadline > 1_700_000_000_000_000);
    clk.advance_ms(20);
    sup.confirm_renewal(ARCUS_DMS_TRACK_ID, clock_to_monotonic_instant(&clk))
        .unwrap();
    clk.advance_ms(10);
    assert!(sup.allows_new_exposure(ARCUS_DMS_TRACK_ID, clock_to_monotonic_instant(&clk), 20_000));
    assert!(sup.verify_clean_shutdown().is_err());

    sup.confirm_disarm(ARCUS_DMS_TRACK_ID, Some(7), "disarmed")
        .unwrap();
    assert!(sup.verify_clean_shutdown().is_ok());

    sup.mark_reconciled(ARCUS_DMS_TRACK_ID).unwrap();
    assert_eq!(sup.record_dms_fire(ARCUS_DMS_TRACK_ID, 20_000).unwrap(), 1);
    sup.mark_reconciled(ARCUS_DMS_TRACK_ID).unwrap();
    assert_eq!(sup.record_dms_fire(ARCUS_DMS_TRACK_ID, 20_000).unwrap(), 2);
    assert_eq!(
        sup.status(ARCUS_DMS_TRACK_ID, clock_to_monotonic_instant(&clk), 20_000),
        Some(DmsTrackStatus::DailyFireLimitReached)
    );
    sup.mark_reconciled(ARCUS_DMS_TRACK_ID).unwrap();
    clk.advance_ms(10_000);
    assert!(
        sup.begin_renewal(
            ARCUS_DMS_TRACK_ID,
            1_700_000_010_000_000_000,
            clock_to_monotonic_instant(&clk),
            20_000
        )
        .is_err()
    );
}

#[test]
fn xyz_typestate_gate_flags_enforce_daily_loss_dms_and_rate_limit_while_exempting_exits() {
    use super::super::live_exec::xyz_typestate_gate_flags;
    use super::super::utc_day_from_clock;
    use crate::daily_loss::DailyLossGuard;
    use crate::runtime::live_dispatch::{TypestateDraftParams, build_and_reserve_intent};
    use aleph_domain::{Bps, LatencyTrace, PriceTicks, SizeLots, VenueMarketId};
    use aleph_exec::{ExecutionIntentKind, ExposureReservationLedger, OmsSide, OmsTimeInForce};
    use std::sync::Arc;

    let clk = VirtualClock::new(1_700_000_000_000);
    let day = utc_day_from_clock(&clk);
    let mut cfg = example_cfg();
    cfg.require_arcus_cancel_lease = true;

    let mut sup = CancelLeaseSupervisor::new(2).unwrap();
    sup.register_track(
        TrackLeaseRegistration {
            track_id: ARCUS_DMS_TRACK_ID.to_string(),
            venue_id: VenueId::ARCUS,
            account_index: 0,
            market_id: Some(7),
            policy: BasisDmsPreset::HighSafety.policy(),
        },
        day,
    )
    .unwrap();
    let t0 = clock_to_monotonic_instant(&clk);
    let _ = sup
        .begin_renewal(ARCUS_DMS_TRACK_ID, 1_700_000_000_000_000_000, t0, day)
        .unwrap();
    sup.confirm_renewal(ARCUS_DMS_TRACK_ID, t0).unwrap();

    let mut dl = DailyLossGuard::open(None, 0.05, 1_000.0, day).unwrap();
    let ledger = Arc::new(ExposureReservationLedger::new(SizeLots::new(100)));
    let reserve_with = |dl_guard: &DailyLossGuard,
                        sup_ref: &CancelLeaseSupervisor,
                        arc_rl: bool,
                        kind: ExecutionIntentKind,
                        cid: &str| {
        let (daily_loss_breached, dms_valid, rate_budget_allowed) =
            xyz_typestate_gate_flags(&cfg, dl_guard, sup_ref, arc_rl, false, &clk);
        let mut risk = PreTradeRiskPipeline::new(1_000.0).unwrap();
        let res = build_and_reserve_intent(
            TypestateDraftParams {
                client_id: cid.to_owned(),
                venue_id: VenueId::ARCUS,
                market_id: VenueMarketId(7),
                side: OmsSide::Buy,
                time_in_force: OmsTimeInForce::Ioc,
                reduce_only: matches!(kind, ExecutionIntentKind::ReduceOnlyExit),
                price_ticks: PriceTicks::new(10_000),
                lots: SizeLots::new(10),
                tick_size: Decimal::new(1, 2),
                lot_size: Decimal::new(1, 2),
                slippage_bps: Bps::ZERO,
                intent_kind: kind,
                projected_exposure_usd: 100.0,
                daily_loss_breached,
                dms_valid,
                rate_budget_allowed,
                trace: LatencyTrace::new(),
            },
            &mut risk,
            &ledger,
            &clk,
        );
        match res {
            Ok(r) => {
                r.abort("test");
                Ok(())
            }
            Err((_, reason)) => Err(reason),
        }
    };

    assert_eq!(
        reserve_with(
            &dl,
            &sup,
            true,
            ExecutionIntentKind::RiskIncreasingEntry,
            "rl-entry"
        ),
        Err(RiskBlockReason::RateBudgetBlocked)
    );
    assert!(
        reserve_with(
            &dl,
            &sup,
            true,
            ExecutionIntentKind::ReduceOnlyExit,
            "rl-exit"
        )
        .is_ok()
    );

    let mut sup_expired = CancelLeaseSupervisor::new(2).unwrap();
    sup_expired
        .register_track(
            TrackLeaseRegistration {
                track_id: ARCUS_DMS_TRACK_ID.to_string(),
                venue_id: VenueId::ARCUS,
                account_index: 0,
                market_id: Some(7),
                policy: BasisDmsPreset::HighSafety.policy(),
            },
            day,
        )
        .unwrap();
    assert_eq!(
        reserve_with(
            &dl,
            &sup_expired,
            false,
            ExecutionIntentKind::RiskIncreasingEntry,
            "dms-entry"
        ),
        Err(RiskBlockReason::DmsInvalid)
    );

    let _ = dl.check(900.0, day);
    assert_eq!(
        reserve_with(
            &dl,
            &sup,
            false,
            ExecutionIntentKind::RiskIncreasingEntry,
            "dl-entry"
        ),
        Err(RiskBlockReason::DailyLossBreached)
    );
    assert!(
        reserve_with(
            &dl,
            &sup,
            false,
            ExecutionIntentKind::ReduceOnlyExit,
            "dl-exit"
        )
        .is_ok()
    );
}
