//! Gate #10: Track 02 hot-path sizing/hedge/carry-exit + three-venue live private WS
//! zero-DOM fast-path classification zero-allocation regression test.

use super::ScopedThreadAllocCounter;
use aleph_tx::exchanges::arcus::private_ws::{ArcusPrivateFastClass, classify_arcus_private_frame};
use aleph_tx::exchanges::hyperliquid::private_ws::{
    HyperliquidPrivateChannel, HyperliquidPrivateFastClass, HyperliquidPrivateWsConfig,
    classify_hyperliquid_private_frame,
};
use aleph_tx::exchanges::lighter::private_ws::{
    LighterPrivateFastClass, classify_lighter_private_frame,
};
use aleph_tx::strategy::basis_core::FundingClockSample;
use aleph_tx::strategy::track02_allocator::{
    DepthLevel, FundingCarryExitConfig, FundingCarryExitDecision, HybridHedgePlanner,
    L2DepthClipConfig, L2DepthClipSizer, Track02ExtensionsConfig, cap_paired_clip_notional,
    compute_pair_daily_carry_bps, evaluate_track02_carry_exit_from_clock,
};
use std::hint::black_box;

#[test]
fn zero_alloc_track02_and_three_venue_private_ws_hotpath() {
    // ── Part A: Track 02 hot-path depth clip sizer, hybrid hedge planner, and carry exit ──
    let clip_cfg = L2DepthClipConfig {
        max_slippage_bps: 4.5,
        depth_utilization_fraction: 0.25,
        hard_max_clip_usd: 25_000.0,
    };
    let sizer = L2DepthClipSizer::new(clip_cfg);
    let planner = HybridHedgePlanner::default();
    let ext = Track02ExtensionsConfig {
        l2_depth_clip: Some(clip_cfg),
        hybrid_hedge: Some(planner),
        hybrid_max_passive_wait_ms: 4_000,
        funding_carry_exit: Some(FundingCarryExitConfig {
            min_carry_bps_per_day: 6.0,
            convergence_complete_bps: 1.5,
            adverse_carry_flatten_bps_per_day: -12.0,
            max_hold_hours: 18.0,
            hold_until_convergence_complete: true,
        }),
        funding_periods_per_day: 24.0,
        funding_period_ms: Some(3_600_000),
        ..Track02ExtensionsConfig::default()
    };

    let leg1_levels = [
        DepthLevel {
            price: 100.00,
            base_size: 40.0,
        },
        DepthLevel {
            price: 100.02,
            base_size: 65.0,
        },
        DepthLevel {
            price: 100.04,
            base_size: 90.0,
        },
        DepthLevel {
            price: 100.09,
            base_size: 200.0,
        },
    ];
    let leg2_levels = [
        DepthLevel {
            price: 100.05,
            base_size: 35.0,
        },
        DepthLevel {
            price: 100.07,
            base_size: 75.0,
        },
        DepthLevel {
            price: 100.09,
            base_size: 110.0,
        },
        DepthLevel {
            price: 100.18,
            base_size: 300.0,
        },
    ];

    // ── Part B: Three-venue live private WS zero-DOM fast-path frames ──
    const SYNTH_USER: &str = "0x11111111111111111111111111111111111111ab";
    let hl_cfg = HyperliquidPrivateWsConfig::new("ws://127.0.0.1:9", SYNTH_USER)
        .expect("valid synthetic Hyperliquid config");

    const ARCUS_FRAMES: [&str; 5] = [
        r#"{"type":"pong","ts":1700000001000}"#,
        r#"{"type":"heartbeat","sequenceNumber":91234}"#,
        r#"{"type":"connected","connectionId":"conn-771"}"#,
        r#"{"type":"degraded","channel":"orders","reason":"rehydrating","retryAfterMs":1000}"#,
        r#"{"type":"channel_data","channel":"aux_notice","contents":{"nested":[{"k":"v"},1,2]}}"#,
    ];
    const HL_FRAMES: [&str; 4] = [
        r#"{"channel":"pong"}"#,
        r#"{"channel":"subscriptionResponse","data":{"method":"subscribe","subscription":{"type":"orderUpdates","user":"0x11111111111111111111111111111111111111ab"}}}"#,
        r#"{"channel":"subscriptionResponse","data":{"method":"subscribe","subscription":{"type":"userFills","user":"0x11111111111111111111111111111111111111AB"}}}"#,
        r#"{"channel":"allMids","data":{"mids":{"BTC":"95000.5","ETH":"3400.1"}}}"#,
    ];
    const LIGHTER_FRAMES: [&str; 5] = [
        r#"{"type":"ping"}"#,
        r#"{"type":"pong"}"#,
        r#"{"type":"heartbeat","timestamp":1700000002000}"#,
        r#"{"type":"connected","session_id":"s-9"}"#,
        r#"{"type":"update/market_stats","channel":"market_stats:11","stats":{"oi":"12345.67"}}"#,
    ];

    let mut hold_count = 0_u64;
    let mut unwind_count = 0_u64;
    let mut flatten_count = 0_u64;
    let (mut a_t02, mut a_arcus, mut a_hl, mut a_lighter) = (0_usize, 0_usize, 0_usize, 0_usize);

    let counter = ScopedThreadAllocCounter::enter();
    for step in 0_u64..10_000 {
        let b0 = counter.allocs();
        let desired = 1_500.0 + ((step % 15) as f64) * 500.0;
        let single_cap = sizer.cap_clip_notional(desired, &leg1_levels);
        let paired_cap = cap_paired_clip_notional(clip_cfg, desired, &leg1_levels, &leg2_levels);
        assert!(paired_cap > 0.0 && paired_cap <= single_cap);

        let split = planner.plan(
            0.5 + ((step % 12) as f64) * 0.6,
            1.5 + ((step % 5) as f64) * 0.8,
            (step % 5) * 1_000,
            4_000,
        );
        assert!(split.passive_post_only_base >= 0.0 && split.urgent_ioc_base >= 0.0);

        let clock = match step % 3 {
            0 => FundingClockSample {
                next_settlement_ms: 1_800_003_600_000,
                primary_funding_bps_per_period: 0.10,
                hedge_funding_bps_per_period: 0.55,
                primary_daily_carry_bps: None,
                hedge_daily_carry_bps: None,
                carry_rates_synchronous: true,
            },
            1 => FundingClockSample {
                next_settlement_ms: 1_800_003_600_000,
                primary_funding_bps_per_period: 0.20,
                hedge_funding_bps_per_period: 0.25,
                primary_daily_carry_bps: Some(2.0),
                hedge_daily_carry_bps: Some(4.0),
                carry_rates_synchronous: true,
            },
            _ => FundingClockSample {
                next_settlement_ms: 1_800_003_600_000,
                primary_funding_bps_per_period: 0.80,
                hedge_funding_bps_per_period: -0.10,
                primary_daily_carry_bps: None,
                hedge_daily_carry_bps: None,
                carry_rates_synchronous: true,
            },
        };
        let carry_day = compute_pair_daily_carry_bps(&ext, Some(clock), true);
        let decision = evaluate_track02_carry_exit_from_clock(
            &ext,
            Some(clock),
            true,
            if step % 3 == 1 { 0.8 } else { 3.5 },
            (step % 10) * 600_000,
        )
        .expect("synchronous clock produces carry decision");
        match decision {
            FundingCarryExitDecision::HoldForCarry => hold_count += 1,
            FundingCarryExitDecision::PassiveUnwind => unwind_count += 1,
            FundingCarryExitDecision::UrgentFlatten => flatten_count += 1,
        }
        black_box((paired_cap, split, carry_day, decision));
        let b1 = counter.allocs();
        a_t02 += b1 - b0;

        let arcus_idx = (step as usize) % ARCUS_FRAMES.len();
        let arcus_cls = classify_arcus_private_frame(ARCUS_FRAMES[arcus_idx]);
        let expected_arcus = match arcus_idx {
            0..=2 => ArcusPrivateFastClass::Keepalive,
            3 => ArcusPrivateFastClass::Degraded,
            _ => ArcusPrivateFastClass::UnknownChannel,
        };
        assert_eq!(arcus_cls, expected_arcus);
        let b2 = counter.allocs();
        a_arcus += b2 - b1;

        let hl_idx = (step as usize) % HL_FRAMES.len();
        let hl_cls = classify_hyperliquid_private_frame(HL_FRAMES[hl_idx], &hl_cfg);
        let expected_hl = match hl_idx {
            1 => HyperliquidPrivateFastClass::SubscriptionAck(
                HyperliquidPrivateChannel::OrderUpdates,
            ),
            2 => HyperliquidPrivateFastClass::SubscriptionAck(HyperliquidPrivateChannel::UserFills),
            _ => HyperliquidPrivateFastClass::Keepalive,
        };
        assert_eq!(hl_cls, expected_hl);
        let b3 = counter.allocs();
        a_hl += b3 - b2;

        let lighter_idx = (step as usize) % LIGHTER_FRAMES.len();
        let lighter_cls = classify_lighter_private_frame(LIGHTER_FRAMES[lighter_idx]);
        let expected_lighter = match lighter_idx {
            0 => LighterPrivateFastClass::SendPong,
            1..=3 => LighterPrivateFastClass::Keepalive,
            _ => LighterPrivateFastClass::UnknownOrUnsubscribed,
        };
        assert_eq!(lighter_cls, expected_lighter);
        let b4 = counter.allocs();
        a_lighter += b4 - b3;
        black_box((arcus_cls, hl_cls, lighter_cls));
    }
    let allocs = counter.allocs();
    drop(counter);

    assert!(hold_count > 0 && unwind_count > 0 && flatten_count > 0);
    assert_eq!(
        allocs, 0,
        "expected 0 heap allocations across 10,000 Track 02 ticks + 30,000 private WS frames, got {allocs} (t02={a_t02}, arcus={a_arcus}, hl={a_hl}, lighter={a_lighter})"
    );
}
