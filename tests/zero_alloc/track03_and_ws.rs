//! Permanent zero-allocation hot-path gates covering:
//! - Gate #8: Full Track 03 live maker stack (`LeadVenueCancelShield` + `RefWindowAnchor` +
//!   `DirectionalSweepTracker` + `Track03CapacityTracker` + `LagrangianTurnoverController` +
//!   `Track03OpportunityScheduler`).
//! - Gate #9: All three live exchange WebSocket streaming classifiers (Arcus, Lighter,
//!   Hyperliquid) + live zero-DOM `LighterPublicTradeParser::parse_frame_into`.

use super::ScopedThreadAllocCounter;
use aleph_tx::exchanges::arcus::ws_codec::{
    ArcusWsResponseClass, classify_ws_response as classify_arcus_ws_response,
};
use aleph_tx::exchanges::hyperliquid::HyperliquidWsCodec;
use aleph_tx::exchanges::lighter::public_trades_ws::{
    LighterPublicTrade, LighterPublicTradeParser, ParsedTradeFrameMeta,
};
use aleph_tx::exchanges::lighter::ws_codec::{
    LighterWsResponseClass, classify_lighter_ws_response,
};
use aleph_tx::order_budget::{BatchQuotaMode, OrderBudgetConfig};
use aleph_tx::strategy::track03_shield::{
    ArmWindowObservation, DirectionalSweepTracker, LagrangianControllerConfig,
    LagrangianTurnoverController, LeadVenueCancelShield, LeadVenueCancelShieldConfig,
    RefWindowAnchor, Track03CapacityConfig, Track03CapacityTracker, Track03EntryAdmission,
    Track03OpportunityArmSpec, Track03OpportunityScheduler,
};
use aleph_tx::transport::ws_exec::{WsPostCodec, WsRpcReply};
use std::hint::black_box;
use std::io::{Cursor, Write};

#[test]
fn track03_shield_capacity_lagrangian_opportunity_zero_alloc_hotpath() {
    let shield_cfg = LeadVenueCancelShieldConfig {
        adverse_move_bps: 1.5,
        require_sweep_surge: true,
        sweep_burst_window_ms: 250,
        min_sweep_burst_notional_usd: 500.0,
        min_sweep_burst_prints: 1,
        anchor_window_ms: 250,
        require_lead_book_collapse: true,
        lead_l1_collapse_ratio: 0.40,
        ..LeadVenueCancelShieldConfig::default()
    };
    let shield = LeadVenueCancelShield::new(shield_cfg);
    let mut anchor = RefWindowAnchor::new();
    let mut lead_sweeps = DirectionalSweepTracker::new();
    let mut target_sweeps = DirectionalSweepTracker::new();

    let cap_cfg = Track03CapacityConfig {
        declared_start_ms: Some(1_000),
        block_entries_before_declared_start: true,
        order_budget: Some(OrderBudgetConfig {
            window_ms: 60_000,
            max_weight_per_window: 1_000,
            entry_soft_cap_pct: 90,
            ..OrderBudgetConfig::default()
        }),
        batch_quota_mode: BatchQuotaMode::PerTransaction,
        portfolio_max_gross_notional_usd: Some(2_000.0),
        portfolio_max_net_notional_usd: Some(1_200.0),
        reserve_cancel_headroom: true,
        max_creates_per_window: Some(500),
        max_cancels_per_window: Some(500),
        max_active_opening_arms: Some(2),
        arm_rotation_dwell_ms: 5_000,
        arm_rotation_hysteresis_ratio: 0.10,
        opportunity_fairness_gain: 1.0,
        retire_inactive_opening_quotes: true,
        ..Track03CapacityConfig::default()
    };
    let mut capacity = Track03CapacityTracker::new(Some(&cap_cfg)).expect("capacity tracker");
    let mut lagrangian = LagrangianTurnoverController::new(LagrangianControllerConfig {
        max_symbol_turnover_share: Some(0.45),
        max_symbol_pnl_share: Some(0.50),
        enable_losing_arm_drag_guard: true,
        ..LagrangianControllerConfig::default()
    });
    let specs = [
        Track03OpportunityArmSpec {
            max_book_age_ms: 5_000,
            maker_fee_bps: 0.0,
        },
        Track03OpportunityArmSpec {
            max_book_age_ms: 5_000,
            maker_fee_bps: 0.0,
        },
        Track03OpportunityArmSpec {
            max_book_age_ms: 5_000,
            maker_fee_bps: 0.0,
        },
        Track03OpportunityArmSpec {
            max_book_age_ms: 5_000,
            maker_fee_bps: 0.0,
        },
    ];
    let mut scheduler = Track03OpportunityScheduler::from_capacity_config(Some(&cap_cfg), &specs)
        .expect("opportunity scheduler");

    // Warm up >60s sliding windows (1_300 * 50ms = 65s) so VecDeque rings reach steady capacity.
    let base_ms = 10_000_u64;
    for step in 0_u64..1_300 {
        let now_ms = base_ms + step * 50;
        let _ = anchor.observe(now_ms, 100.0, 100.02, 10.0, 10.0, &shield.cfg());
        lead_sweeps.record(now_ms, step % 2 == 0, 800.0);
        target_sweeps.record(now_ms, step % 2 == 1, 600.0);
        if step % 10 == 0 {
            let _ = capacity.admit_entry_order_split(
                now_ms,
                200.0,
                Some(50.0),
                100.0,
                0,
                0,
                1,
                0,
                1,
                false,
            );
            capacity.record_tick_dispatches(now_ms, 1, 1, 0);
        }
        for arm in 0..specs.len() {
            let spread = 0.02 + ((arm as f64) * 0.01);
            scheduler.observe_arm_tick(arm, now_ms, 100.0, 100.0 + spread, true);
        }
    }

    let steady_base_ms = base_ms + 1_300 * 50;
    let mut bid_triggers = 0_u64;
    let mut ask_triggers = 0_u64;
    let mut admitted_entries = 0_u64;
    let rotations_before = scheduler.rotations();

    let counter = ScopedThreadAllocCounter::enter();
    for step in 1_u64..=10_000 {
        let now_ms = steady_base_ms + step * 50;
        let wave = match step % 8 {
            0 | 1 => 0.0,
            2 => -0.05, // -5 bps drop within 250ms anchor window -> bid shield
            3 | 4 => 0.0,
            5 => 0.05, // +5 bps jump within 250ms anchor window -> ask shield
            _ => 0.0,
        };
        let (bid_sz, ask_sz) = match step % 8 {
            2 => (2.0, 10.0),
            5 => (10.0, 2.0),
            _ => (10.0, 10.0),
        };
        let ref_bid = 100.0 + wave;
        let ref_ask = 100.02 + wave;
        let obs = anchor.observe(now_ms, ref_bid, ref_ask, bid_sz, ask_sz, &shield.cfg());
        lead_sweeps.record(now_ms, step % 8 == 5, 1_200.0);
        target_sweeps.record(now_ms, step % 8 == 5, 900.0);
        let (drop_bid, rise_ask) = shield.evaluate_anchor_action(
            &mut anchor,
            &lead_sweeps,
            &target_sweeps,
            (99.99, 100.03),
            now_ms,
            obs,
        );
        bid_triggers += u64::from(drop_bid);
        ask_triggers += u64::from(rise_ask);

        let adm = if step % 10 == 0 {
            let adm = capacity.admit_entry_order_split(
                now_ms,
                200.0,
                Some(50.0),
                100.0,
                0,
                0,
                1,
                0,
                1,
                false,
            );
            if adm == Track03EntryAdmission::Allowed {
                admitted_entries += 1;
            }
            capacity.record_tick_dispatches(now_ms, 1, u32::from(drop_bid || rise_ask), 0);
            adm
        } else {
            Track03EntryAdmission::Allowed
        };
        capacity.observe_signed_net(if step % 2 == 0 { 120.0 } else { -80.0 });
        capacity.observe_exposure(180.0, 320.0);

        lagrangian.observe_arm_window_ewma(ArmWindowObservation {
            dt_ms: 50,
            inst_rate_per_min: 11_000.0 + ((step % 5) as f64) * 500.0,
            realized_loss_usd: 5.0,
            arm_turnover_usd: 4_000.0,
            port_turnover_usd: 10_000.0,
            arm_pnl_usd: 12.0,
            port_pos_pnl_usd: 30.0,
            port_total_pnl_usd: 25.0,
            max_arm_pnl_usd: 12.0,
        });

        let hot_arm = ((step / 200) as usize) % specs.len();
        for arm in 0..specs.len() {
            let spread = if arm == hot_arm { 0.09 } else { 0.015 };
            scheduler.observe_arm_tick(arm, now_ms, 100.0, 100.0 + spread, true);
        }

        black_box((
            drop_bid,
            rise_ask,
            adm,
            lagrangian.spread_adjustment_bps(),
            lagrangian.quote_size_scale(),
            scheduler.is_active(hot_arm),
        ));
    }
    let allocs = counter.allocs();
    drop(counter);

    assert!(
        bid_triggers > 0 && ask_triggers > 0,
        "expected active bid & ask shield triggers"
    );
    assert!(admitted_entries > 0, "expected admitted entries");
    assert!(
        scheduler.rotations() > rotations_before,
        "expected opportunity arm rotations"
    );
    assert_eq!(
        allocs, 0,
        "expected 0 heap allocations in 10,000 Track 03 shield/capacity/lagrangian/opportunity ticks, got {allocs}"
    );
}

#[test]
fn live_ws_codecs_streaming_and_public_trades_zero_alloc_hotpath() {
    const ARCUS_CHANNEL_DATA: &str = r#"{"type":"channel_data","channel":"l2Orderbook","id":"NVDA-USD","sequence":918273,"contents":{"bids":[["135.40","120.5"],["135.39","240.0"],["135.38","510.25"]],"asks":[["135.41","95.0"],["135.42","310.75"],["135.43","420.0"]],"ts":1767225600123}}"#;
    const ARCUS_PUBLIC_BBO: &str = r#"{"id":"NVDA-USD","channel":"bbo","bid":"135.40","bidSize":"120.5","ask":"135.41","askSize":"95.0","ts":1767225600124}"#;
    const LIGHTER_ORDER_BOOK: &str = r#"{"type":"update/order_book:11","channel":"order_book:11","offset":44120,"order_book":{"bids":[{"price":"135.40","size":"12.5"},{"price":"135.39","size":"25.0"}],"asks":[{"price":"135.41","size":"10.0"},{"price":"135.42","size":"18.25"}]}}"#;
    const HL_L2_BOOK: &str = r#"{"channel":"l2Book","data":{"coin":"NVDA","time":1767225600125,"levels":[[{"px":"135.40","sz":"80.0","n":3},{"px":"135.39","sz":"140.0","n":5}],[{"px":"135.41","sz":"75.0","n":2},{"px":"135.42","sz":"190.0","n":6}]]}}"#;

    let hl_codec = HyperliquidWsCodec::new();
    let mut parser = LighterPublicTradeParser::new([11, 13], 256).expect("public trade parser");
    let mut prints_buf: Vec<LighterPublicTrade> = Vec::with_capacity(16);

    // Complete initial snapshots for both channels and fill the 256-slot dedup ring during warmup
    // so steady-state ticks exercise live ring evictions & inserts without resizing.
    let meta11 = parser
        .parse_frame_into(
            r#"{"type":"subscribed/trade","channel":"trade:11","trades":[]}"#,
            1_800_000_000_000,
            &mut prints_buf,
        )
        .expect("snap 11");
    assert_eq!(
        meta11,
        ParsedTradeFrameMeta::Processed {
            became_ready: false,
            skipped_invalid: 0,
            duplicates: 0,
        }
    );
    let meta13 = parser
        .parse_frame_into(
            r#"{"type":"subscribed/trade","channel":"trade/13","trades":[]}"#,
            1_800_000_000_000,
            &mut prints_buf,
        )
        .expect("snap 13");
    assert_eq!(
        meta13,
        ParsedTradeFrameMeta::Processed {
            became_ready: true,
            skipped_invalid: 0,
            duplicates: 0,
        }
    );
    assert!(parser.is_ready());

    let mut frame_buf = [0_u8; 512];
    for warm_id in 1_i64..=300 {
        let mut cur = Cursor::new(&mut frame_buf[..]);
        write!(
            cur,
            r#"{{"type":"update/trade","channel":"trade:11","trades":[{{"trade_id":{warm_id},"market_id":11,"timestamp":1800000000000,"price":"135.41","size":"1.25","is_maker_ask":true}}]}}"#
        )
        .expect("write warmup frame");
        let n = cur.position() as usize;
        let raw = std::str::from_utf8(&frame_buf[..n]).expect("utf8");
        let _ = parser
            .parse_frame_into(raw, 1_800_000_000_001, &mut prints_buf)
            .expect("warmup trade frame");
    }

    let mut total_prints = 0_u64;
    let (mut a_arcus_1, mut a_arcus_2, mut a_lighter, mut a_hl, mut a_pub_trade) =
        (0_usize, 0_usize, 0_usize, 0_usize, 0_usize);
    let counter = ScopedThreadAllocCounter::enter();
    for step in 0_u64..10_000 {
        let b0 = counter.allocs();
        let c_arcus_1 = classify_arcus_ws_response(ARCUS_CHANNEL_DATA);
        assert_eq!(c_arcus_1, ArcusWsResponseClass::NotRpcResponse);
        let b1 = counter.allocs();
        a_arcus_1 += b1 - b0;

        let c_arcus_2 = classify_arcus_ws_response(ARCUS_PUBLIC_BBO);
        assert_eq!(c_arcus_2, ArcusWsResponseClass::NotRpcResponse);
        let b2 = counter.allocs();
        a_arcus_2 += b2 - b1;

        let c_lighter = classify_lighter_ws_response(LIGHTER_ORDER_BOOK);
        assert_eq!(c_lighter, LighterWsResponseClass::NotRpcResponse);
        let b3 = counter.allocs();
        a_lighter += b3 - b2;

        let c_hl = hl_codec.classify_response(HL_L2_BOOK);
        assert_eq!(c_hl, WsRpcReply::NonRpcFrame);
        let b4 = counter.allocs();
        a_hl += b4 - b3;

        let tid1 = 10_000 + (step as i64) * 2;
        let tid2 = tid1 + 1;
        let ts = 1_800_000_001_000_i64 + (step as i64);
        let mut cur = Cursor::new(&mut frame_buf[..]);
        write!(
            cur,
            r#"{{"type":"update/trade","channel":"trade:11","trades":[{{"trade_id":{tid1},"market_id":11,"timestamp":{ts},"price":"135.41","size":"1.50","is_maker_ask":true}},{{"trade_id":"{tid2}","market_id":11,"timestamp":{ts},"price":135.40,"size":0.75,"is_maker_ask":false}}]}}"#
        )
        .expect("write stack trade frame");
        let n = cur.position() as usize;
        let raw = std::str::from_utf8(&frame_buf[..n]).expect("utf8");
        let b5 = counter.allocs();
        let meta = parser
            .parse_frame_into(raw, ts as u64 + 2, &mut prints_buf)
            .expect("steady trade frame");
        let b6 = counter.allocs();
        a_pub_trade += b6 - b5;
        assert_eq!(
            meta,
            ParsedTradeFrameMeta::Processed {
                became_ready: false,
                skipped_invalid: 0,
                duplicates: 0,
            }
        );
        total_prints += prints_buf.len() as u64;
        black_box((c_arcus_1, c_arcus_2, c_lighter, c_hl, prints_buf.len()));
    }
    let allocs = counter.allocs();
    drop(counter);

    assert_eq!(total_prints, 20_000);
    assert_eq!(
        allocs, 0,
        "expected 0 heap allocations across 50,000 live WS parses, got {allocs} (arcus_ch={a_arcus_1}, arcus_bbo={a_arcus_2}, lighter={a_lighter}, hl={a_hl}, pub_trade={a_pub_trade})"
    );
}
