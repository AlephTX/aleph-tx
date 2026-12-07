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
