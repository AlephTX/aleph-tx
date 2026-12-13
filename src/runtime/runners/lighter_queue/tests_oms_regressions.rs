use super::*;
use crate::exchanges::lighter::private_ws::{LighterPrivateWsEvent, LighterWsFill};
use crate::exchanges::lighter::rest_guard::RestWafCircuitBreaker;
use crate::exchanges::lighter::trading::LighterDomain;
use crate::exchanges::lighter::ws_session::LighterWsSession;
use crate::strategy::defense_fsm::{DefenseFsmConfig, DefenseState};
use rust_decimal::Decimal;
use tokio::sync::mpsc;

fn reduction_tick(oms: &mut LighterQueueOms, now_ms: u64) -> Vec<OmsCommand> {
    oms.evaluate_tick(
        TargetBookPoll::Valid(VenueBookUpdate {
            bids: vec![(690.00, 2.0)],
            asks: vec![(690.20, 2.0)],
            received_at_ms: now_ms,
            source_ms: Some(now_ms),
        }),
        now_ms,
        false,
        0.0,
        false,
        false,
    )
}

#[test]
fn timeout_ioc_waits_for_same_side_maker_terminal() {
    let dir = temp_dir("maker_to_ioc");
    let mut cfg = sample_config(&dir);
    cfg.arm.strategy.max_inventory_hold_ms = 100;
    cfg.arm.strategy.passive_timeout_unwind.enabled = false;
    let t = 1_800_000_000_000;
    for (entry, exit) in [
        (QuoteSide::Bid, QuoteSide::Ask),
        (QuoteSide::Ask, QuoteSide::Bid),
    ] {
        let mut oms = LighterQueueOms::new(cfg.arm.clone(), 100.0, 1_500, None).expect("init");
        reduction_tick(&mut oms, t);
        assert!(
            oms.on_fill(900, None, entry, 690.10, 0.04, 0.0, t + 10)
                .applied
        );
        oms.record_place_pending(exit, 20, 690.10, 0.04, true, false, t + 20)
            .expect("maker");
        let pending = reduction_tick(&mut oms, t + 115);
        assert!(
            pending
                .iter()
                .any(|c| matches!(c, OmsCommand::CancelOrder { coi: 20, .. }))
        );
        assert!(
            !pending
                .iter()
                .any(|c| matches!(c, OmsCommand::PlaceReduceOnlyIoc { .. }))
        );
        oms.on_order_resting(20, Some(30));
        let cmds = reduction_tick(&mut oms, t + 120);
        assert!(
            cmds.iter()
                .any(|c| matches!(c, OmsCommand::CancelOrder { coi: 20, .. }))
        );
        assert!(
            !cmds
                .iter()
                .any(|c| matches!(c, OmsCommand::PlaceReduceOnlyIoc { .. })),
            "{cmds:?}"
        );
        oms.record_cancel_pending(20, t + 120);
        assert!(
            oms.on_fill(901, Some(20), exit, 690.10, 0.01, 0.0, t + 150)
                .applied
        );
        assert!(
            !reduction_tick(&mut oms, t + 180)
                .iter()
                .any(|c| matches!(c, OmsCommand::PlaceReduceOnlyIoc { .. }))
        );
        oms.revert_cancel_pending_to_active(20, Some(30), t + 500);
        assert!(
            !reduction_tick(&mut oms, t + 210)
                .iter()
                .any(|c| matches!(c, OmsCommand::PlaceReduceOnlyIoc { .. }))
        );
        oms.on_order_terminal(20, "canceled", t + 220);
        assert!(reduction_tick(&mut oms, t + 230).iter().any(|c| matches!(c, OmsCommand::PlaceReduceOnlyIoc {side, qty, ..} if *side == exit && (*qty - 0.03).abs() < 1e-9)));
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn inflight_ioc_blocks_passive_reduction_until_terminal() {
    let dir = temp_dir("ioc_to_maker");
    let cfg = sample_config(&dir);
    let t = 1_800_000_000_000;
    let mut oms = LighterQueueOms::new(cfg.arm, 100.0, 1_500, None).expect("init");
    reduction_tick(&mut oms, t);
    oms.on_fill(900, None, QuoteSide::Bid, 690.10, 0.04, 0.0, t + 10);
    oms.record_inflight_ioc(30, QuoteSide::Ask, 0.04, true, t + 20);
    let cmds = reduction_tick(&mut oms, t + 30);
    assert!(
        !cmds.iter().any(|c| matches!(
            c,
            OmsCommand::PlaceAlo {
                side: QuoteSide::Ask,
                ..
            }
        )),
        "{cmds:?}"
    );
    oms.on_order_terminal(30, "expired", t + 40);
    assert!(reduction_tick(&mut oms, t + 50).iter().any(|c| matches!(
        c,
        OmsCommand::PlaceAlo {
            side: QuoteSide::Ask,
            reduce_only: true,
            ..
        }
    )));
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn flatten_once_allows_both_exit_directions_and_retries_definite_rejects() {
    let dir = temp_dir("flatten_once_controls");
    let cfg = sample_config(&dir);
    let clock = ManualClock::new(1_800_000_000_000);
    for (position, rejected, attempts) in [(0.04, false, 1), (-0.04, false, 1), (0.04, true, 3)] {
        let api = MockVenueApi::new(50.0, (690.00, 690.20));
        api.state.lock().position = position;
        api.state.lock().fail_flatten = rejected;
        let result = super::super::live::flatten_once_with_api(&cfg, &api, &clock, false).await;
        assert_eq!(api.state.lock().iocs, attempts);
        assert_eq!(result.is_err(), rejected);
        if !rejected {
            assert_eq!(api.state.lock().position, 0.0);
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn flatten_once_requires_drained_orders_before_ioc() {
    let dir = temp_dir("flatten_once_drain");
    let cfg = sample_config(&dir);
    let clock = ManualClock::new(1_800_000_000_000);
    let api = MockVenueApi::new(50.0, (690.00, 690.20));
    api.state.lock().position = 0.04;
    api.state.lock().order_counts = (0..10).map(|_| Ok(1)).collect();
    let result = super::super::live::flatten_once_with_api(&cfg, &api, &clock, false).await;
    assert_eq!(api.state.lock().iocs, 0);
    assert!(result.is_err());
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn flatten_once_rechecks_orders_after_early_empty_read() {
    let dir = temp_dir("flatten_once_drain_change");
    let cfg = sample_config(&dir);
    let clock = ManualClock::new(1_800_000_000_000);
    let api = MockVenueApi::new(50.0, (690.00, 690.20));
    api.state.lock().position = 0.04;
    api.state.lock().order_counts = VecDeque::from([Ok(0), Ok(1)]);
    let result = super::super::live::flatten_once_with_api(&cfg, &api, &clock, false).await;
    assert!(result.is_err());
    assert_eq!(api.state.lock().iocs, 0);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn flatten_once_does_not_repeat_uncertain_ioc() {
    let dir = temp_dir("flatten_once_pending");
    let cfg = sample_config(&dir);
    let clock = ManualClock::new(1_800_000_000_000);
    let api = MockVenueApi::new(50.0, (690.00, 690.20));
    api.state.lock().position = -0.04;
    api.state.lock().uncertain_flatten_ioc = true;
    let result = super::super::live::flatten_once_with_api(&cfg, &api, &clock, false).await;
    assert_eq!(api.state.lock().iocs, 1);
    assert!(result.is_err());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn invalid_or_empty_target_book_pulls_quotes_and_shields_place_pending() {
    let dir = temp_dir("p0_2_p0_4");
    let mut cfg = sample_config(&dir);
    cfg.defense = Some(DefenseFsmConfig {
        caution_feed_staleness_ms: 5_000,
        reduce_only_feed_staleness_ms: 10_000,
        halt_feed_staleness_ms: 120_000,
        ..DefenseFsmConfig::default()
    });
    let mut oms = LighterQueueOms::new(
        cfg.arm.clone(),
        cfg.max_price_band_bps,
        cfg.max_venue_clock_skew_ms,
        cfg.defense,
    )
    .expect("init oms");
    let t0 = 1_800_000_000_000_u64;

    // P1-5: Tick 1 Empty must NOT instantaneously halt daemon with 60_000ms staleness!
    let cmds_empty_init = oms.evaluate_tick(TargetBookPoll::Empty, t0, false, 0.0, false, false);
    assert!(cmds_empty_init.is_empty());
    assert!(!oms.is_halted());
    assert_eq!(oms.defense_state(), DefenseState::Normal);

    let book = VenueBookUpdate {
        bids: vec![(690.00, 2.0)],
        asks: vec![(690.20, 2.0)],
        received_at_ms: t0 + 10,
        source_ms: Some(t0 + 10),
    };
    let _ = oms.evaluate_tick(
        TargetBookPoll::Valid(book),
        t0 + 10,
        false,
        0.0,
        false,
        false,
    );

    // P0-4: PlacePending bid MUST be shielded by LeadVenueCancelShield before WS resting ack!
    oms.record_place_pending(QuoteSide::Bid, 2001, 690.01, 0.0434, false, false, t0 + 10)
        .expect("record place pending");
    let _ = oms.on_reference_bbo(EXCH_ARCUS, 690.10, 10.0, 690.20, 10.0, t0 + 20, t0 + 20);
    let shield_cmds = oms.on_reference_bbo(EXCH_ARCUS, 689.80, 2.0, 689.90, 10.0, t0 + 40, t0 + 40);
    assert!(
        shield_cmds.iter().any(|c| matches!(
            c,
            OmsCommand::CancelOrder {
                coi: 2001,
                order_index: None,
                side: QuoteSide::Bid,
                ..
            }
        )),
        "PlacePending opening bid must be cancelled immediately by LeadVenueCancelShield"
    );

    // P0-2: TargetBookPoll::Empty must NOT fall back to cached last_target_book and must pull active orders!
    let empty_cmds = oms.evaluate_tick(TargetBookPoll::Empty, t0 + 60, false, 0.0, false, false);
    assert!(
        empty_cmds.iter().any(|c| matches!(
            c,
            OmsCommand::CancelOrder {
                coi: 2001,
                reason: "stale_target_book",
                ..
            }
        )),
        "Empty SHM slot must cancel active orders instead of quoting off stale cache"
    );

    // P0-2: TargetBookPoll::InvalidOrCrossed must clear last_target_book and cancel active orders!
    let crossed_cmds = oms.evaluate_tick(
        TargetBookPoll::InvalidOrCrossed,
        t0 + 70,
        false,
        0.0,
        false,
        false,
    );
    assert!(oms.last_target_bbo().is_none());
    assert!(crossed_cmds.iter().any(|c| matches!(
        c,
        OmsCommand::CancelOrder {
            coi: 2001,
            reason: "invalid_target_book",
            ..
        }
    )));

    // P1-3: Forward clock skew > max_venue_clock_skew_ms fails closed as invalid_target_book!
    let skewed = VenueBookUpdate {
        bids: vec![(690.00, 2.0)],
        asks: vec![(690.20, 2.0)],
        received_at_ms: t0 + 5_000, // +4920ms ahead of now_ms=t0+80 > 1500ms skew limit!
        source_ms: Some(t0 + 5_000),
    };
    let skew_cmds = oms.evaluate_tick(
        TargetBookPoll::Valid(skewed),
        t0 + 80,
        false,
        0.0,
        false,
        false,
    );
    assert!(oms.last_target_bbo().is_none());
    assert!(skew_cmds.iter().any(|c| matches!(
        c,
        OmsCommand::CancelOrder {
            coi: 2001,
            reason: "invalid_target_book",
            ..
        }
    )));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn config_contract_symbol_margin_and_sub_min_reduce_only_invariants() {
    let dir = temp_dir("p1_3_p1_5_p0_4");
    let mut cfg = sample_config(&dir);
    cfg.dry_run = false;
    cfg.live_enabled = true;

    // P0-4: use_lighter_ws = false MUST be refused for live trading.
    cfg.use_lighter_ws = false;
    assert!(cfg.require_live_authorized(true).is_err());
    cfg.use_lighter_ws = true;
    assert!(cfg.require_live_authorized(true).is_ok());

    // P1-3: quote_expiry_secs < 300 MUST fail validation (Lighter pinned signer min is 300s).
    let mut bad_exp = cfg.clone();
    bad_exp.quote_expiry_secs = 120;
    assert!(bad_exp.validate().is_err());

    // P1-3: verify_contract_meta rejects mismatched symbol even when decimals match!
    let wrong_sym = LighterContractMeta {
        market_id: 13,
        symbol: "MSFT".to_owned(),
        market_type: "perp".to_owned(),
        status: "active".to_owned(),
        size_decimals: 4,
        price_decimals: 2,
        min_base_amount: Some("0.02".to_owned()),
        min_quote_amount: Some("10.0".to_owned()),
        default_initial_margin_fraction: Some(5_000),
        maintenance_margin_fraction: Some(2_500),
        last_trade_price: Some(690.0),
    };
    assert!(verify_contract_meta(&cfg, &wrong_sym).is_err());
    let mut right_sym = wrong_sym;
    right_sym.symbol = "META".to_owned();
    let imf = verify_contract_meta(&cfg, &right_sym).expect("matching META contract");
    assert_eq!(imf, 5_000.0);

    // P1-3: verify_margin_fit enforces min(available_balance, allocated_capital) * max_total_im_fraction.
    assert!(verify_margin_fit(&cfg, 50.0, imf).is_ok());
    assert!(verify_margin_fit(&cfg, 30.0, imf).is_err()); // 30*0.85=25.5 < 30.0 IM
    let mut tight_alloc = cfg.clone();
    tight_alloc.allocated_capital_usd = 30.0;
    assert!(verify_margin_fit(&tight_alloc, 500.0, imf).is_err()); // allocated_capital caps IM!

    // P1-5 updated from live META telemetry: Lighter rejects sub-min_base/min_quote reduce_only ALO
    // with "invalid order base or quote amount"; sub-min residuals must NOT emit PlaceAlo.
    let mut oms = LighterQueueOms::new(
        cfg.arm.clone(),
        cfg.max_price_band_bps,
        cfg.max_venue_clock_skew_ms,
        None,
    )
    .expect("init oms");
    let t0 = 1_800_000_000_000_u64;
    let book = VenueBookUpdate {
        bids: vec![(690.00, 2.0)],
        asks: vec![(690.20, 2.0)],
        received_at_ms: t0,
        source_ms: Some(t0),
    };
    let _ = oms.evaluate_tick(
        TargetBookPoll::Valid(book.clone()),
        t0,
        false,
        0.0,
        false,
        false,
    );
    let _ = oms.on_fill(900, None, QuoteSide::Bid, 690.01, 0.0100, 0.0, t0 + 10);
    let cmds_sub_min = oms.evaluate_tick(
        TargetBookPoll::Valid(VenueBookUpdate {
            received_at_ms: t0 + 15,
            source_ms: Some(t0 + 15),
            ..book.clone()
        }),
        t0 + 15,
        false,
        0.0,
        false,
        false,
    );
    assert!(
        !cmds_sub_min.iter().any(|c| matches!(
            c,
            OmsCommand::PlaceAlo {
                reduce_only: true,
                ..
            }
        )),
        "must not emit sub-min_base reduce_only ALO for 0.0100 META residual: {cmds_sub_min:?}"
    );
    // Once cumulative long reaches >= min_base (0.0400) & >= min_quote ($10), reduce_only Ask ALO IS emitted.
    let _ = oms.on_fill(901, None, QuoteSide::Bid, 690.01, 0.0300, 0.0, t0 + 18);
    let cmds = oms.evaluate_tick(
        TargetBookPoll::Valid(VenueBookUpdate {
            received_at_ms: t0 + 20,
            source_ms: Some(t0 + 20),
            ..book.clone()
        }),
        t0 + 20,
        false,
        0.0,
        false,
        false,
    );
    assert!(
        cmds.iter().any(|c| matches!(
            c,
            OmsCommand::PlaceAlo {
                side: QuoteSide::Ask,
                qty,
                reduce_only: true,
                ..
            } if (*qty - 0.0400).abs() < 1e-9
        )),
        "expected reduce_only Ask ALO for 0.0400 META position, got: {cmds:?}"
    );

    // PreSubmit (coi=None) reduce_only reject backs off 250ms, not 5000ms; post-sign (coi=Some) backs off 5000ms.
    oms.on_place_rejected(QuoteSide::Ask, None, false, true, t0 + 30);
    let blocked_100 = oms.evaluate_tick(
        TargetBookPoll::Valid(VenueBookUpdate {
            received_at_ms: t0 + 130,
            source_ms: Some(t0 + 130),
            ..book.clone()
        }),
        t0 + 130,
        false,
        0.0,
        false,
        false,
    );
    assert!(!blocked_100.iter().any(|c| matches!(
        c,
        OmsCommand::PlaceAlo {
            reduce_only: true,
            ..
        }
    )));
    let unblocked_300 = oms.evaluate_tick(
        TargetBookPoll::Valid(VenueBookUpdate {
            received_at_ms: t0 + 300,
            source_ms: Some(t0 + 300),
            ..book.clone()
        }),
        t0 + 300,
        false,
        0.0,
        false,
        false,
    );
    assert!(unblocked_300.iter().any(|c| matches!(
        c,
        OmsCommand::PlaceAlo {
            reduce_only: true,
            ..
        }
    )));
    oms.on_place_rejected(QuoteSide::Ask, Some(9001), false, true, t0 + 310);
    let blocked_post_sign = oms.evaluate_tick(
        TargetBookPoll::Valid(VenueBookUpdate {
            received_at_ms: t0 + 1_000,
            source_ms: Some(t0 + 1_000),
            ..book
        }),
        t0 + 1_000,
        false,
        0.0,
        false,
        false,
    );
    assert!(!blocked_post_sign.iter().any(|c| matches!(
        c,
        OmsCommand::PlaceAlo {
            reduce_only: true,
            ..
        }
    )));

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn ws_session_drain_events_buffered_preserves_fills_and_stream_loss() {
    // P0-1: calling drain_events_buffered() in helper methods or submit_tx must NEVER discard fills!
    let (priv_tx, priv_rx) = mpsc::channel(16);
    let (_exec_tx, exec_rx) = mpsc::channel(16);
    let mut session = LighterWsSession::from_parts(
        LighterDomain::RobinhoodMainnet,
        42,
        13,
        None,
        priv_rx,
        None,
        exec_rx,
        RestWafCircuitBreaker::new(),
    );
    priv_tx
        .send(LighterPrivateWsEvent::Fills {
            domain: LighterDomain::RobinhoodMainnet,
            channel: "account_market:13:42".to_owned(),
            is_snapshot: false,
            high_water_block_height: Some(1_000),
            transaction_time: Some(1_800_000_000_000),
            fills: vec![LighterWsFill {
                trade_id: 555_001,
                tx_hash: Some("0xtest".to_owned()),
                trade_type: Some("trade".to_owned()),
                market_id: 13,
                price: Decimal::new(69001, 2),
                size: Decimal::new(434, 4),
                usd_amount: None,
                ask_id: 10,
                bid_id: 20,
                ask_client_id: Some(999),
                bid_client_id: Some(1001),
                ask_account_id: Some(99),
                bid_account_id: Some(42),
                is_maker_ask: false,
                block_height: Some(1_000),
                maker_fee: Some(0),
                taker_fee: Some(0),
                timestamp: 1_800_000_000_000,
                transaction_time: Some(1_800_000_000_000),
            }],
        })
        .await
        .unwrap();

    // Helper path refreshes internal WS state via drain_events_buffered()...
    session.drain_events_buffered(1_800_000_000_010);

    // ...and the next drain_events() STILL receives 100% of queued fills!
    let summary = session.drain_events(1_800_000_000_020);
    assert_eq!(summary.new_fills.len(), 1);
    assert_eq!(summary.new_fills[0].trade_id, 555_001);
}

#[test]
fn pre_session_snapshot_fills_are_ignored_and_defense_markout_decays_out_of_reduce_only() {
    let dir = temp_dir("snapshot_and_markout_decay");
    let mut cfg = sample_config(&dir);
    cfg.defense = Some(DefenseFsmConfig {
        side_defense_adverse_markout_bps: 0.8,
        reduce_only_adverse_markout_bps: 1.8,
        caution_feed_staleness_ms: 5_000,
        reduce_only_feed_staleness_ms: 10_000,
        halt_feed_staleness_ms: 600_000,
        min_dwell_ms: 5_000,
        ..DefenseFsmConfig::default()
    });
    let mut oms = LighterQueueOms::new(
        cfg.arm.clone(),
        cfg.max_price_band_bps,
        cfg.max_venue_clock_skew_ms,
        cfg.defense,
    )
    .expect("init oms");
    let t0 = 1_800_000_000_000_u64;
    oms.set_session_start_ms(t0);
    oms.seed_historical_trade_ids([400_001]);

    // 1. Seeded startup snapshot fill AND delayed older pre-session fill (foreign COI, ts < t0 - skew) ignored!
    assert!(
        !oms.on_fill(
            400_001,
            Some(9999),
            QuoteSide::Ask,
            690.00,
            0.0433,
            0.0,
            t0 - 500
        )
        .applied
    );
    assert!(
        !oms.on_fill(
            400_002,
            Some(9998),
            QuoteSide::Ask,
            680.00,
            0.0433,
            0.0,
            t0 - 10_000
        )
        .applied
    );
    assert_eq!(oms.counters.fills, 0);
    assert_eq!(oms.position_qty(), 0.0);
    assert_eq!(oms.realized_pnl_usd(), 0.0);

    // 2. Live toxic fill triggers DefenseFsm escalation, then decays back to Normal after quiet cooldown!
    let make_book = |ts: u64, bid: f64, ask: f64| {
        TargetBookPoll::Valid(VenueBookUpdate {
            bids: vec![(bid, 2.0)],
            asks: vec![(ask, 2.0)],
            received_at_ms: ts,
            source_ms: Some(ts),
        })
    };
    let _ = oms.evaluate_tick(make_book(t0, 690.00, 690.20), t0, false, 0.0, false, false);
    assert!(
        oms.on_fill(400_010, None, QuoteSide::Ask, 690.10, 0.0433, 0.0, t0 + 10)
            .applied
    );
    // Advance in 250ms ticks (keeping feed_gap_ms < 500ms) while price spikes +$2 (+29 bps adverse
    // against short!) so 5s markout matures deeply negative and escalates DefenseFsm to ReduceOnly.
    for step in 1..=26_u64 {
        let ts = t0 + step * 250;
        let _ = oms.evaluate_tick(make_book(ts, 692.00, 692.20), ts, false, 0.0, false, false);
    }
    assert_eq!(
        oms.defense_state(),
        DefenseState::ReduceOnly,
        "severe adverse live markout must escalate DefenseFsm to ReduceOnly"
    );

    // Advance steadily with 250ms fresh ticks over 200s -> decayed markout recovers smoothly back to Normal!
    for step in 27..=850_u64 {
        let ts = t0 + step * 250;
        let _ = oms.evaluate_tick(make_book(ts, 692.00, 692.20), ts, false, 0.0, false, false);
    }
    assert_eq!(
        oms.defense_state(),
        DefenseState::Normal,
        "decayed markout must recover DefenseFsm back to Normal instead of permanently deadlocking"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn reduce_only_alo_sweeps_sub_min_tail_to_flat() {
    let dir = temp_dir("sub_min_tail_sweep");
    let cfg = sample_config(&dir);
    let mut oms = LighterQueueOms::new(
        cfg.arm.clone(),
        cfg.max_price_band_bps,
        cfg.max_venue_clock_skew_ms,
        None,
    )
    .expect("init oms");
    let t0 = 1_800_000_000_000_u64;
    let mk = |ts: u64| {
        TargetBookPoll::Valid(VenueBookUpdate {
            bids: vec![(690.00, 2.0)],
            asks: vec![(690.20, 2.0)],
            received_at_ms: ts,
            source_ms: Some(ts),
        })
    };
    let _ = oms.evaluate_tick(mk(t0), t0, false, 0.0, false, false);
    assert!(
        oms.on_fill(500_001, None, QuoteSide::Bid, 690.01, 0.0556, 0.0, t0 + 10)
            .applied
    );
    let cmds_sweep = oms.evaluate_tick(mk(t0 + 20), t0 + 20, false, 0.0, false, false);
    assert!(
        cmds_sweep.iter().any(|c| matches!(
            c,
            OmsCommand::PlaceAlo {
                side: QuoteSide::Ask,
                qty,
                reduce_only: true,
                ..
            } if (*qty - 0.0556).abs() < 1e-9
        )),
        "expected 0.0556 full sweep reduce_only ALO instead of leaving 0.0122 tail: {cmds_sweep:?}"
    );

    // When remainder (0.0434) satisfies min_base & min_quote, keep standard single clip 0.0434.
    assert!(
        oms.on_fill(500_002, None, QuoteSide::Bid, 690.01, 0.0312, 0.0, t0 + 30)
            .applied
    );
    let cmds_std = oms.evaluate_tick(mk(t0 + 40), t0 + 40, false, 0.0, false, false);
    assert!(
        cmds_std.iter().any(|c| matches!(
            c,
            OmsCommand::PlaceAlo {
                side: QuoteSide::Ask,
                qty,
                reduce_only: true,
                ..
            } if (*qty - 0.0434).abs() < 1e-9
        )),
        "expected standard clip 0.0434 when remainder >= min_base & min_quote: {cmds_std:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn sub_min_residual_escalates_to_reduce_only_ioc_after_hold_timeout() {
    let dir = temp_dir("sub_min_ioc_timeout");
    let mut cfg = sample_config(&dir);
    cfg.arm.strategy.max_inventory_hold_ms = 5_000;
    let mut oms = LighterQueueOms::new(
        cfg.arm.clone(),
        cfg.max_price_band_bps,
        cfg.max_venue_clock_skew_ms,
        None,
    )
    .expect("init oms");
    let t0 = 1_800_000_000_000_u64;
    let mk = |ts: u64| {
        TargetBookPoll::Valid(VenueBookUpdate {
            bids: vec![(690.00, 2.0)],
            asks: vec![(690.20, 2.0)],
            received_at_ms: ts,
            source_ms: Some(ts),
        })
    };
    let _ = oms.evaluate_tick(mk(t0), t0, false, 0.0, false, false);
    assert!(
        oms.on_fill(500_010, None, QuoteSide::Bid, 690.01, 0.0122, 0.0, t0 + 10)
            .applied
    );
    let before_timeout = oms.evaluate_tick(mk(t0 + 1_000), t0 + 1_000, false, 0.0, false, false);
    assert!(!before_timeout.iter().any(|c| matches!(
        c,
        OmsCommand::PlaceAlo {
            reduce_only: true,
            ..
        } | OmsCommand::PlaceReduceOnlyIoc { .. }
    )));
    let after_timeout = oms.evaluate_tick(mk(t0 + 5_020), t0 + 5_020, false, 0.0, false, false);
    assert!(
        after_timeout.iter().any(|c| matches!(
            c,
            OmsCommand::PlaceReduceOnlyIoc {
                side: QuoteSide::Ask,
                qty,
                reason: "sub_min_residual_timeout",
                ..
            } if (*qty - 0.0122).abs() < 1e-9
        )),
        "expected sub_min_residual_timeout ReduceOnlyIoc after hold timeout: {after_timeout:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn crossing_min_quote_preserves_two_sided_ioc_exclusion() {
    let dir = temp_dir("sub_min_cross");
    let t = 1_800_000_000_000;
    let tick = |oms: &mut LighterQueueOms, dt, mid: f64| {
        let poll = TargetBookPoll::Valid(VenueBookUpdate {
            bids: vec![(mid - 0.20, 2.0)],
            asks: vec![(mid + 0.20, 2.0)],
            received_at_ms: t + dt,
            source_ms: Some(t + dt),
        });
        oms.evaluate_tick(poll, t + dt, false, 0.0, false, false)
    };
    for entry in [QuoteSide::Bid, QuoteSide::Ask] {
        let mut cfg = sample_config(&dir);
        cfg.arm.strategy.max_inventory_hold_ms = 100;
        cfg.arm.strategy.passive_timeout_unwind.escalate_after_ms = 20;
        let mut start = |min| {
            cfg.arm.strategy.min_notional_usd = min;
            let mut oms = LighterQueueOms::new(cfg.arm.clone(), 100.0, 1_500, None).unwrap();
            tick(&mut oms, 0, 499.99);
            let fill = oms.on_fill(900, None, entry, 499.99, 0.02, 0.0, t + 10);
            assert!(fill.applied);
            oms
        };
        let mut oms = start(10.0);
        oms.record_place_pending(entry, 20, 499.99, 0.04, false, false, t + 90)
            .unwrap();
        assert!(matches!(
            tick(&mut oms, 110, 499.99).as_slice(),
            [OmsCommand::CancelOrder { .. }]
        ));
        oms.record_cancel_pending(20, t + 111);
        assert!(tick(&mut oms, 130, 500.01).is_empty());
        oms.revert_cancel_pending_to_active(20, Some(30), t + 200);
        assert!(tick(&mut oms, 199, 500.01).is_empty());
        assert!(matches!(
            tick(&mut oms, 200, 500.01).as_slice(),
            [OmsCommand::CancelOrder { .. }]
        ));
        oms.on_order_terminal(20, "canceled", t + 201);
        assert!(matches!(
            tick(&mut oms, 202, 500.01).as_slice(),
            [OmsCommand::PlaceReduceOnlyIoc { .. }]
        ));

        let mut oms = start(11.0);
        assert!(matches!(
            tick(&mut oms, 110, 499.99).as_slice(),
            [OmsCommand::PlaceReduceOnlyIoc { .. }]
        ));
        oms.record_inflight_ioc(31, entry.opposite(), 0.02, true, t + 111);
        assert!(tick(&mut oms, 130, 500.01).is_empty());
        oms.on_order_terminal(31, "canceled", t + 140);
        assert!(tick(&mut oms, 150, 500.01).is_empty());
    }
    let _ = std::fs::remove_dir_all(dir);
}
