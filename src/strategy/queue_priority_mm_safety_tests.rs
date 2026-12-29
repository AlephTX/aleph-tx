use super::tests::{base_cfg, book};
use super::*;

#[test]
fn nan_or_inf_inputs_fail_closed() {
    let mut eng = QueuePriorityMmEngine::new(base_cfg()).unwrap();
    let resting = vec![RestingQuote {
        client_id: "b1".into(),
        side: QuoteSide::Bid,
        price: 100.00,
        qty: 0.30,
        level_idx: 0,
        placed_at_ms: 1_000,
    }];
    let nan_book = VenueBookUpdate {
        bids: vec![(f64::NAN, 10.0)],
        asks: vec![(100.04, 10.0)],
        received_at_ms: 1_000,
        source_ms: Some(1_000),
    };
    assert_eq!(
        eng.evaluate(
            Some(&nan_book),
            &[],
            &resting,
            InventoryState::default(),
            1_000
        ),
        vec![MmAction::Cancel {
            client_id: "b1".into(),
            side: QuoteSide::Bid,
            reason: "stale_or_invalid_target_book"
        }]
    );
    let good_book = book(100.00, 10.0, 100.04, 10.0, 1_000);
    let bad_inv = InventoryState {
        target_qty: f64::INFINITY,
        ..Default::default()
    };
    assert_eq!(
        eng.evaluate(Some(&good_book), &[], &resting, bad_inv, 1_000),
        vec![MmAction::Cancel {
            client_id: "b1".into(),
            side: QuoteSide::Bid,
            reason: "invalid_inventory_state"
        }]
    );
    let bad_ref = [ReferenceBookUpdate {
        venue_id: "arcus".into(),
        bid: f64::NAN,
        ask: 100.02,
        received_at_ms: 1_000,
    }];
    assert_eq!(
        eng.evaluate(
            Some(&good_book),
            &bad_ref,
            &resting,
            InventoryState::default(),
            1_000
        ),
        vec![MmAction::Cancel {
            client_id: "b1".into(),
            side: QuoteSide::Bid,
            reason: "stale_reference_book"
        }]
    );
}

#[test]
fn slow_venue_profile_uses_10s_lead_validation_and_5s_markout_horizon() {
    let profile = VenueExecutionProfile {
        profile_name: "trade_xyz_growth",
        submit_rtt_ms: 250.0,
        cancel_rtt_ms: 540.0,
        maker_fee_bps: 0.30,
        taker_fee_bps: 0.90,
        supports_alo_skip_speedbump: false,
        supports_priority_cancel: false,
        supports_batch_modify: false,
        supports_dms: false,
    };
    let cfg = QueuePriorityMmConfig::for_profile(&profile, 0.01, 0.01, 10.0, 50.0, 100.0, 5.0);
    assert_eq!(cfg.lead_validation_horizon_ms, 10_000);
    assert_eq!(cfg.markout_shield_horizon_ms, 5_000);
}

#[test]
fn toxicity_circuit_breaker_suppresses_opening_quotes_while_keeping_reduce_only_exits() {
    let mut cfg = base_cfg();
    cfg.min_penny_spread_ticks = 99;
    cfg.markout_shield_horizon_ms = 500;
    cfg.markout_shield_adverse_threshold_bps = 100.0;
    cfg.toxicity_pause_ewma_bps = 2.0;
    cfg.toxicity_pause_ms = 3_000;
    cfg.toxicity_min_fills = 3;
    let mut eng = QueuePriorityMmEngine::new(cfg).unwrap();

    eng.on_fill(QuoteSide::Bid, 100.10, 0.3, 1_000);
    eng.on_fill(QuoteSide::Ask, 99.90, 0.3, 1_050);
    let b_mid = book(99.98, 10.0, 100.02, 10.0, 1_600);
    let acts_pre = eng.evaluate(Some(&b_mid), &[], &[], InventoryState::default(), 1_600);
    assert!(!eng.telemetry().toxicity_paused);
    assert!(acts_pre.iter().any(|a| matches!(
        a,
        MmAction::PlaceAlo {
            reduce_only: false,
            ..
        }
    )));

    eng.on_fill(QuoteSide::Bid, 100.10, 0.3, 1_200);
    let resting = vec![
        RestingQuote {
            client_id: "b_open".into(),
            side: QuoteSide::Bid,
            price: 99.98,
            qty: 0.30,
            level_idx: 0,
            placed_at_ms: 1_600,
        },
        RestingQuote {
            client_id: "a_open".into(),
            side: QuoteSide::Ask,
            price: 100.02,
            qty: 0.30,
            level_idx: 0,
            placed_at_ms: 1_600,
        },
    ];
    let b_trig = book(99.98, 10.0, 100.02, 10.0, 1_800);
    let acts_paused = eng.evaluate(
        Some(&b_trig),
        &[],
        &resting,
        InventoryState::default(),
        1_800,
    );
    assert!(eng.telemetry().toxicity_paused);
    assert!(eng.telemetry().symbol_toxicity_ewma_bps < -2.0);
    assert!(acts_paused.iter().any(|a| matches!(a, MmAction::Cancel { client_id, reason: "toxicity_circuit_breaker", .. } if client_id == "b_open")));
    assert!(acts_paused.iter().any(|a| matches!(a, MmAction::Cancel { client_id, reason: "toxicity_circuit_breaker", .. } if client_id == "a_open")));
    assert!(
        !acts_paused
            .iter()
            .any(|a| matches!(a, MmAction::PlaceAlo { .. }))
    );

    let inv_long = InventoryState {
        target_qty: 0.30,
        ..Default::default()
    };
    let acts_red = eng.evaluate(Some(&b_trig), &[], &resting, inv_long, 2_000);
    assert!(acts_red.iter().any(|a| matches!(a, MmAction::Keep { client_id, side: QuoteSide::Ask, .. } if client_id == "a_open")));
    assert!(acts_red.iter().any(|a| matches!(a, MmAction::Cancel { client_id, side: QuoteSide::Bid, reason: "toxicity_circuit_breaker" } if client_id == "b_open")));

    let acts_red_place = eng.evaluate(Some(&b_trig), &[], &[], inv_long, 2_100);
    assert!(acts_red_place.iter().any(|a| matches!(
        a,
        MmAction::PlaceAlo {
            side: QuoteSide::Ask,
            reduce_only: true,
            ..
        }
    )));
    assert!(!acts_red_place.iter().any(|a| matches!(
        a,
        MmAction::PlaceAlo {
            side: QuoteSide::Bid,
            ..
        }
    )));

    let b_resumed = book(99.98, 10.0, 100.02, 10.0, 5_000);
    let acts_resumed = eng.evaluate(Some(&b_resumed), &[], &[], InventoryState::default(), 5_000);
    assert!(!eng.telemetry().toxicity_paused);
    let open_alos = acts_resumed
        .iter()
        .filter(|a| {
            matches!(
                a,
                MmAction::PlaceAlo {
                    reduce_only: false,
                    ..
                }
            )
        })
        .count();
    assert_eq!(open_alos, 2);
}

#[test]
fn opening_quote_dwell_and_deadband_suppress_benign_reprice_churn_only() {
    let mut cfg = base_cfg();
    cfg.min_penny_spread_ticks = 99;
    cfg.max_queue_keep_ticks = 0;
    cfg.min_entry_edge_bps = 0.20;
    cfg.min_opening_quote_dwell_ms = 2_000;
    cfg.opening_requote_deadband_bps = 1.5;
    cfg.quote_notional_usd = 650.0;
    cfg.max_position_notional_usd = 1_300.0;
    let mut eng = QueuePriorityMmEngine::new(cfg).unwrap();

    // High-priced stock ($650, $0.01 tick): 6 ticks = 0.92 bp <= 1.5 bp deadband -> kept even after dwell expires.
    let resting = vec![RestingQuote {
        client_id: "b_meta".into(),
        side: QuoteSide::Bid,
        price: 649.80,
        qty: 1.0,
        level_idx: 0,
        placed_at_ms: 10_000,
    }];
    let b_small_drift = book(649.86, 10.0, 650.14, 10.0, 15_000);
    let acts_deadband = eng.evaluate(
        Some(&b_small_drift),
        &[],
        &resting,
        InventoryState::default(),
        15_000,
    );
    assert!(acts_deadband.iter().any(|a| matches!(
        a,
        MmAction::Keep {
            client_id,
            side: QuoteSide::Bid,
            ..
        } if client_id == "b_meta"
    )));

    // Larger drift (+$0.20 = 3.08 bp > 1.5 bp deadband), still safe & edge-ok:
    // kept while age < 2_000 ms, then cancelled once dwell expires.
    let b_wide_drift_early = book(650.00, 10.0, 650.30, 10.0, 11_000);
    let acts_dwell = eng.evaluate(
        Some(&b_wide_drift_early),
        &[],
        &resting,
        InventoryState::default(),
        11_000,
    );
    assert!(acts_dwell.iter().any(|a| matches!(
        a,
        MmAction::Keep {
            client_id,
            side: QuoteSide::Bid,
            ..
        } if client_id == "b_meta"
    )));

    let b_wide_drift_late = book(650.00, 10.0, 650.30, 10.0, 12_000);
    let acts_reprice = eng.evaluate(
        Some(&b_wide_drift_late),
        &[],
        &resting,
        InventoryState::default(),
        12_000,
    );
    assert!(acts_reprice.iter().any(|a| matches!(
        a,
        MmAction::Cancel {
            client_id,
            side: QuoteSide::Bid,
            reason: "reprice_out_of_band",
        } if client_id == "b_meta"
    )));
}

#[test]
fn opening_dwell_and_deadband_never_delay_adverse_or_reducing_cancels() {
    let mut cfg = base_cfg();
    cfg.min_penny_spread_ticks = 99;
    cfg.max_queue_keep_ticks = 0;
    cfg.min_entry_edge_bps = 1.0;
    cfg.lead_cancel_threshold_bps = 0.5;
    cfg.min_opening_quote_dwell_ms = 5_000;
    cfg.opening_requote_deadband_bps = 5.0;
    let mut eng = QueuePriorityMmEngine::new(cfg).unwrap();

    let bid_rest = vec![RestingQuote {
        client_id: "b1".into(),
        side: QuoteSide::Bid,
        price: 100.00,
        qty: 0.30,
        level_idx: 0,
        placed_at_ms: 10_000,
    }];

    // 1) Crossing touch cancels immediately at age=100ms.
    let b_cross = book(99.96, 10.0, 100.00, 10.0, 10_100);
    let acts_cross = eng.evaluate(
        Some(&b_cross),
        &[],
        &bid_rest,
        InventoryState::default(),
        10_100,
    );
    assert!(acts_cross.iter().any(|a| matches!(
        a,
        MmAction::Cancel { client_id, .. } if client_id == "b1"
    )));

    // 2) Adverse drop breaching min_entry_edge_bps (mid=100.005 -> edge=+0.5bp < 1.0bp) cancels immediately.
    let b_edge_loss = book(99.99, 10.0, 100.02, 10.0, 10_100);
    let acts_edge = eng.evaluate(
        Some(&b_edge_loss),
        &[],
        &bid_rest,
        InventoryState::default(),
        10_100,
    );
    assert!(acts_edge.iter().any(|a| matches!(
        a,
        MmAction::Cancel { client_id, .. } if client_id == "b1"
    )));

    // 3) External lead drop cancels immediately despite dwell/deadband.
    let b_ok = book(100.00, 10.0, 100.04, 10.0, 10_100);
    let ref_init = [ReferenceBookUpdate {
        venue_id: "arcus".into(),
        bid: 100.00,
        ask: 100.04,
        received_at_ms: 10_000,
    }];
    let _ = eng.evaluate(
        Some(&b_ok),
        &ref_init,
        &[],
        InventoryState::default(),
        10_000,
    );
    let ref_drop = [ReferenceBookUpdate {
        venue_id: "arcus".into(),
        bid: 99.90,
        ask: 99.94,
        received_at_ms: 10_100,
    }];
    let acts_lead = eng.evaluate(
        Some(&b_ok),
        &ref_drop,
        &bid_rest,
        InventoryState::default(),
        10_100,
    );
    assert!(acts_lead.iter().any(|a| matches!(
        a,
        MmAction::Cancel { client_id, side: QuoteSide::Bid, .. } if client_id == "b1"
    )));

    // 4) Reducing exit (long inventory, resting Ask) MUST reprice immediately when book moves down.
    let mut eng_exit = QueuePriorityMmEngine::new({
        let mut c = base_cfg();
        c.min_penny_spread_ticks = 99;
        c.max_queue_keep_ticks = 0;
        c.min_opening_quote_dwell_ms = 5_000;
        c.opening_requote_deadband_bps = 20.0;
        c
    })
    .unwrap();
    let ask_exit = vec![RestingQuote {
        client_id: "a_exit".into(),
        side: QuoteSide::Ask,
        price: 100.08,
        qty: 0.30,
        level_idx: 0,
        placed_at_ms: 10_000,
    }];
    let inv_long = InventoryState {
        target_qty: 0.30,
        ..Default::default()
    };
    let b_down = book(99.96, 10.0, 100.00, 10.0, 10_100);
    let acts_exit = eng_exit.evaluate(Some(&b_down), &[], &ask_exit, inv_long, 10_100);
    assert!(acts_exit.iter().any(|a| matches!(
        a,
        MmAction::Cancel {
            client_id,
            side: QuoteSide::Ask,
            reason: "reprice_out_of_band",
        } if client_id == "a_exit"
    )));
}

#[test]
fn dwell_and_deadband_config_validation_rejects_out_of_range() {
    let mut cfg = QueuePriorityMmConfig::default();
    assert_eq!(cfg.min_opening_quote_dwell_ms, 0);
    assert_eq!(cfg.opening_requote_deadband_bps, 0.0);
    assert!(cfg.validate().is_ok());

    cfg.min_opening_quote_dwell_ms = 60_001;
    assert!(cfg.validate().is_err());
    cfg.min_opening_quote_dwell_ms = 5_000;
    assert!(cfg.validate().is_ok());

    for bad in [-0.1, 50.1, f64::NAN, f64::INFINITY] {
        cfg.opening_requote_deadband_bps = bad;
        assert!(cfg.validate().is_err());
    }
    cfg.opening_requote_deadband_bps = 2.5;
    assert!(cfg.validate().is_ok());
}
