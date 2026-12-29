use super::*;
use crate::strategy::track03_shield::Track03CapacityConfig;

fn base_specs(n: usize) -> Vec<Track03OpportunityArmSpec> {
    (0..n)
        .map(|_| Track03OpportunityArmSpec {
            max_book_age_ms: 5_000,
            maker_fee_bps: 0.0,
        })
        .collect()
}

fn cfg_topk(k: usize, dwell_ms: u64, hysteresis: f64) -> Track03CapacityConfig {
    Track03CapacityConfig {
        max_active_opening_arms: Some(k),
        arm_rotation_dwell_ms: dwell_ms,
        arm_rotation_hysteresis_ratio: hysteresis,
        opportunity_ewma_halflife_ms: 15_000,
        opportunity_vol_floor_bps: 0.25,
        ..Track03CapacityConfig::default()
    }
}

#[test]
fn disabled_when_max_active_is_none() {
    let cfg = Track03CapacityConfig::default();
    assert!(
        Track03OpportunityScheduler::from_capacity_config(Some(&cfg), &base_specs(4)).is_none()
    );
    assert!(Track03OpportunityScheduler::from_capacity_config(None, &base_specs(4)).is_none());
}

#[test]
fn selects_top_k_by_spread_to_vol_and_respects_dwell_and_hysteresis() {
    let cfg = cfg_topk(1, 30_000, 0.20);
    let mut sched =
        Track03OpportunityScheduler::from_capacity_config(Some(&cfg), &base_specs(3)).unwrap();

    // t=1_000: Arm 0 has 6 bp spread ($100.00 / $100.06) and becomes active immediately.
    sched.observe_arm_tick(0, 1_000, 100.00, 100.06, true);
    assert!(sched.is_active(0));
    assert!(!sched.is_active(1));
    assert_eq!(sched.rotations(), 1);

    // t=2_000: Arm 1 has 10 bp spread ($100.00 / $100.10), stronger than Arm 0,
    // but Arm 0 is still inside its 30s dwell window -> NO premature thrashing!
    sched.observe_arm_tick(1, 2_000, 100.00, 100.10, true);
    assert!(sched.is_active(0));
    assert!(!sched.is_active(1));
    assert_eq!(sched.rotations(), 1);

    // Keep both arms fresh through t=31_000 without changing spreads.
    // Arm 1 (10 bp) beats Arm 0 (6 bp) by +66.7% > 20% hysteresis once dwell expires.
    for t in (4_000..=30_000).step_by(2_000) {
        sched.observe_arm_tick(0, t, 100.00, 100.06, true);
        sched.observe_arm_tick(1, t, 100.00, 100.10, true);
    }
    assert!(sched.is_active(0)); // 30_000 - 1_000 = 29_000 < 30_000

    sched.observe_arm_tick(1, 31_000, 100.00, 100.10, true);
    assert!(!sched.is_active(0));
    assert!(sched.is_active(1));
    assert_eq!(sched.rotations(), 2);

    // Arm 2 has 11 bp spread (+10% over Arm 1's 10 bp), which is BELOW the 20% hysteresis
    // threshold -> even after dwell expires at t=62_000, Arm 1 keeps its slot!
    for t in (33_000..=63_000).step_by(2_000) {
        sched.observe_arm_tick(1, t, 100.00, 100.10, true);
        sched.observe_arm_tick(2, t, 100.00, 100.11, true);
    }
    assert!(sched.is_active(1));
    assert!(!sched.is_active(2));
    assert_eq!(sched.rotations(), 2);
}

#[test]
fn high_volatility_penalizes_arm_in_tick_rate_invariant_manner() {
    let cfg = cfg_topk(1, 5_000, 0.15);
    let mut sched =
        Track03OpportunityScheduler::from_capacity_config(Some(&cfg), &base_specs(2)).unwrap();

    // Arm 0 has 8 bp spread ($100.00/$100.08) and initially wins at t=0.
    // Arm 1 has slightly narrower 7 bp spread ($200.00/$200.14) and stays calm.
    sched.observe_arm_tick(0, 1_000, 100.00, 100.08, true);
    sched.observe_arm_tick(1, 1_000, 200.00, 200.14, true);
    assert!(sched.is_active(0));

    // Arm 0 starts whipping +-10 bp every 500ms while Arm 1 stays flat.
    let mut t = 1_500;
    for step in 0..16 {
        let shift = if step % 2 == 0 { 0.10 } else { -0.10 };
        sched.observe_arm_tick(0, t, 100.00 + shift, 100.08 + shift, true);
        sched.observe_arm_tick(1, t, 200.00, 200.14, true);
        t += 500;
    }
    assert!(
        sched.arm_score(1, t) > sched.arm_score(0, t) * 2.0,
        "calm arm should strongly outscore whipping arm: calm={}, whip={}",
        sched.arm_score(1, t),
        sched.arm_score(0, t)
    );
    assert!(sched.is_active(1));
    assert!(!sched.is_active(0));
}

#[test]
fn stale_or_ineligible_incumbent_rotates_out_immediately_before_dwell() {
    let cfg = cfg_topk(1, 120_000, 0.50);
    let mut sched =
        Track03OpportunityScheduler::from_capacity_config(Some(&cfg), &base_specs(2)).unwrap();

    sched.observe_arm_tick(0, 1_000, 100.00, 100.10, true);
    sched.observe_arm_tick(1, 1_000, 100.00, 100.05, true);
    assert!(sched.is_active(0));

    // Arm 0 goes stale (> 5_000ms without ticks) while Arm 1 ticks at t=7_000 ->
    // Arm 0 is pruned immediately despite 120s dwell and Arm 1 takes over.
    sched.observe_arm_tick(1, 7_000, 100.00, 100.05, true);
    assert!(!sched.is_active(0));
    assert!(sched.is_active(1));

    // Arm 1 becomes ineligible (e.g. defense lockout) while Arm 0 refreshes ->
    // Arm 1 drops immediately and Arm 0 takes over.
    sched.observe_arm_tick(0, 8_000, 100.00, 100.08, true);
    sched.observe_arm_tick(1, 8_000, 100.00, 100.05, false);
    assert!(sched.is_active(0));
    assert!(!sched.is_active(1));
}

#[test]
fn variance_estimator_is_tick_rate_invariant_for_identical_quadratic_variation() {
    // Compare 1 tick/sec with +2 bp steps vs 4 ticks/sec with +1 bp steps (same QV = 4 bps^2/s).
    let cfg = cfg_topk(2, 60_000, 0.10);
    let mut sched =
        Track03OpportunityScheduler::from_capacity_config(Some(&cfg), &base_specs(2)).unwrap();
    let mut mid_slow = 100.0_f64;
    let mut mid_fast = 100.0_f64;
    sched.observe_arm_tick(0, 0, mid_slow - 0.04, mid_slow + 0.04, true);
    sched.observe_arm_tick(1, 0, mid_fast - 0.04, mid_fast + 0.04, true);

    for sec in 1..=30 {
        for q in 1..=4 {
            let t_ms = (sec - 1) * 1_000 + q * 250;
            let sign = if (sec * 4 + q) % 2 == 0 { 1.0 } else { -1.0 };
            mid_fast *= 1.0 + sign * 1e-4; // 1 bp per 250ms => 4 * 1^2 = 4 bps^2/s
            sched.observe_arm_tick(1, t_ms, mid_fast - 0.04, mid_fast + 0.04, true);
        }
        let sign = if sec % 2 == 0 { 1.0 } else { -1.0 };
        mid_slow *= 1.0 + sign * 2e-4; // 2 bp per 1s => 2^2 = 4 bps^2/s
        sched.observe_arm_tick(0, sec * 1_000, mid_slow - 0.04, mid_slow + 0.04, true);
    }
    let s_slow = sched.arm_score(0, 30_000);
    let s_fast = sched.arm_score(1, 30_000);
    let rel_diff = (s_slow - s_fast).abs() / s_slow.max(s_fast);
    assert!(
        rel_diff < 0.05,
        "tick-rate invariance violated: slow={s_slow:.4}, fast={s_fast:.4}, rel_diff={rel_diff:.4}"
    );
}

#[test]
fn config_validation_rejects_invalid_opportunity_scheduler_params() {
    use crate::strategy::track03_shield::validate_track03_capacity_config;
    assert!(
        validate_track03_capacity_config(&Track03CapacityConfig {
            max_active_opening_arms: Some(0),
            ..Track03CapacityConfig::default()
        })
        .is_err()
    );
    assert!(
        validate_track03_capacity_config(&Track03CapacityConfig {
            arm_rotation_hysteresis_ratio: -0.05,
            ..Track03CapacityConfig::default()
        })
        .is_err()
    );
    assert!(
        validate_track03_capacity_config(&Track03CapacityConfig {
            opportunity_vol_floor_bps: 0.0,
            ..Track03CapacityConfig::default()
        })
        .is_err()
    );
    assert!(
        validate_track03_capacity_config(&Track03CapacityConfig {
            opportunity_ewma_halflife_ms: 100,
            ..Track03CapacityConfig::default()
        })
        .is_err()
    );
    assert!(
        validate_track03_capacity_config(&Track03CapacityConfig {
            opportunity_fairness_gain: -0.5,
            ..Track03CapacityConfig::default()
        })
        .is_err()
    );
    assert!(
        validate_track03_capacity_config(&Track03CapacityConfig {
            opportunity_fairness_halflife_ms: 1_000,
            ..Track03CapacityConfig::default()
        })
        .is_err()
    );
    assert!(validate_track03_capacity_config(&cfg_topk(2, 60_000, 0.15)).is_ok());
}

#[test]
fn fairness_dampener_rotates_dominant_arm_after_sustained_active_share_excess() {
    let mut cfg = cfg_topk(1, 5_000, 0.10);
    cfg.opportunity_fairness_gain = 3.0;
    cfg.opportunity_fairness_halflife_ms = 60_000;
    let mut sched =
        Track03OpportunityScheduler::from_capacity_config(Some(&cfg), &base_specs(2)).unwrap();

    // Arm 0 has 8 bp spread, Arm 1 has 6 bp spread (both flat). At t=0 both start at target share 0.5,
    // so Arm 0 takes the active slot cleanly.
    sched.observe_arm_tick(0, 1_000, 100.00, 100.08, true);
    sched.observe_arm_tick(1, 1_000, 100.00, 100.06, true);
    assert!(sched.is_active(0));
    assert!(!sched.is_active(1));

    // Advance 90s with identical spreads: Arm 0's active share climbs well above 0.5 ->
    // 8 / (1 + 3 * excess) drops below 6 / 1.10 -> Arm 1 rotates in without needing PnL lookahead.
    let mut arm1_activated = false;
    for t in (3_000..=120_000).step_by(2_000) {
        sched.observe_arm_tick(0, t, 100.00, 100.08, true);
        sched.observe_arm_tick(1, t, 100.00, 100.06, true);
        if sched.is_active(1) {
            arm1_activated = true;
            break;
        }
    }
    assert!(
        arm1_activated,
        "fairness dampener should allow calm challenger to rotate in once incumbent dominates share"
    );
    assert!(sched.rotations() >= 2);
}

#[test]
fn track03_session_topk_scheduler_gates_openings_but_never_blocks_reduce_only_exits() {
    use crate::strategy::queue_priority_mm::QueuePriorityMmConfig;
    use crate::strategy::track_shadow::{
        Track03ArmShadowConfig, Track03ShadowConfig, Track03ShadowSession, Track03Touch,
        Track03TradePrintInput,
    };

    let make_arm = |symbol_id: u16, symbol: &str| Track03ArmShadowConfig {
        symbol: symbol.to_string(),
        symbol_id,
        target_exchange_id: 2,
        ref_exchange_ids: vec![],
        maker_activation_delay_ms: Some(0),
        cancel_delay_ms: 0,
        queue_ahead_fraction: 0.0,
        strategy: QueuePriorityMmConfig {
            tick_size: 0.01,
            lot_size: 0.01,
            min_notional_usd: 10.0,
            quote_notional_usd: 200.0,
            max_position_notional_usd: 400.0,
            min_entry_edge_bps: 0.30,
            min_penny_spread_ticks: 4,
            max_book_age_ms: 5_000,
            ..QueuePriorityMmConfig::default()
        },
        ..Track03ArmShadowConfig::default()
    };

    let cfg = Track03ShadowConfig {
        capital_usd: 1_000.0,
        allowlisted_symbols: vec!["ARM0".into(), "ARM1".into()],
        arms: vec![make_arm(1, "ARM0"), make_arm(2, "ARM1")],
        capacity: Some(Track03CapacityConfig {
            max_active_opening_arms: Some(1),
            arm_rotation_dwell_ms: 5_000,
            arm_rotation_hysteresis_ratio: 0.15,
            opportunity_ewma_halflife_ms: 5_000,
            opportunity_vol_floor_bps: 0.25,
            retire_inactive_opening_quotes: false,
            ..Track03CapacityConfig::default()
        }),
        ..Track03ShadowConfig::default()
    };
    let mut sess = Track03ShadowSession::new(cfg, 20_500).unwrap();

    // t=1_000: Arm 0 (10 bp spread) takes the single active slot; Arm 1 (6 bp) is blocked.
    let o0 = sess
        .on_target_bbo(
            1,
            1_000,
            Track03Touch {
                bid: 99.95,
                ask: 100.05,
                bid_sz: 50.0,
                ask_sz: 50.0,
                recv_ms: 1_000,
            },
            20_500,
        )
        .unwrap()
        .unwrap();
    assert_eq!(o0.placed, 2);

    let o1 = sess
        .on_target_bbo(
            2,
            1_000,
            Track03Touch {
                bid: 99.97,
                ask: 100.03,
                bid_sz: 50.0,
                ask_sz: 50.0,
                recv_ms: 1_000,
            },
            20_500,
        )
        .unwrap()
        .unwrap();
    assert_eq!(o1.placed, 0);

    // Fill Arm 0's resting bid so Arm 0 holds a long position (+2.0).
    assert!(
        sess.on_trade_print(Track03TradePrintInput {
            symbol_id: 1,
            recv_ms: 1_050,
            now_ms: 1_050,
            utc_day: 20_500,
            price: 99.94,
            size: 2.0,
            is_buy_aggressor: false,
        })
        .unwrap()
    );

    // Now make Arm 1 much wider (16 bp) and past dwell (t=7_000) while Arm 0 narrows (6 bp).
    // Arm 1 rotates into the single active slot; Arm 0 becomes INACTIVE.
    for t in [3_000_u64, 5_000, 7_000] {
        let _ = sess
            .on_target_bbo(
                1,
                t,
                Track03Touch {
                    bid: 99.97,
                    ask: 100.03,
                    bid_sz: 50.0,
                    ask_sz: 50.0,
                    recv_ms: t,
                },
                20_500,
            )
            .unwrap();
        let _ = sess
            .on_target_bbo(
                2,
                t,
                Track03Touch {
                    bid: 99.92,
                    ask: 100.08,
                    bid_sz: 50.0,
                    ask_sz: 50.0,
                    recv_ms: t,
                },
                20_500,
            )
            .unwrap();
    }

    // Arm 0 is now INACTIVE, yet its reduce-only ASK exit on the existing long position MUST
    // still be placed and fillable! Tick Arm 0 at a new price so its resting exit reprices/places.
    let _ = sess
        .on_target_bbo(
            1,
            7_500,
            Track03Touch {
                bid: 100.10,
                ask: 100.16,
                bid_sz: 50.0,
                ask_sz: 50.0,
                recv_ms: 7_500,
            },
            20_500,
        )
        .unwrap();
    // Sweep above Arm 0's ask (100.16) to verify the reduce-only exit actually rested and filled!
    assert!(
        sess.on_trade_print(Track03TradePrintInput {
            symbol_id: 1,
            recv_ms: 7_550,
            now_ms: 7_550,
            utc_day: 20_500,
            price: 100.20,
            size: 2.0,
            is_buy_aggressor: true,
        })
        .unwrap(),
        "inactive arm with open long position MUST still rest and fill its reduce-only exit"
    );

    let rep = sess.report();
    assert!(rep.capacity.opportunity_scheduler_blocked_entries > 0);
    assert!(rep.capacity.opportunity_scheduler_rotations >= 2);
    assert_eq!(rep.arms[0].maker_fills, 2); // 1 opening bid fill + 1 reduce-only ask exit fill!
    assert!(rep.arms[1].orders_placed > 0); // Arm 1 placed openings after rotating in!
}
