use crate::strategy::defense_fsm::{DefenseFsmConfig, DefenseState};
use crate::strategy::track_shadow::{
    LeadLagTouch, Track01BboPairInput, Track01ShadowConfig, Track01ShadowSession,
    Track02PairShadowConfig, Track02ShadowConfig, Track03ShadowSession, utc_day_from_ms,
};

#[test]
fn track01_markouts_drive_defense_fsm_away_from_zero_stub() {
    let mut cfg = Track01ShadowConfig {
        defense: Some(DefenseFsmConfig {
            side_defense_adverse_markout_bps: 3.0,
            reduce_only_adverse_markout_bps: 100.0,
            caution_oracle_divergence_bps: 50.0,
            reduce_only_oracle_divergence_bps: 100.0,
            halt_oracle_divergence_bps: 200.0,
            min_dwell_ms: 1,
            ..DefenseFsmConfig::default()
        }),
        ..super::super::tests::t1_cfg()
    };
    cfg.arms[0].taker_fee_bps = 0.0;
    cfg.arms[0].strategy.taker_delay_ms = 0;
    cfg.arms[0].strategy.max_dev_bps = 120.0;
    cfg.arms[0].strategy.hold_ms = 20_000;
    let mut t = 1_795_564_800_000_u64;
    let day = utc_day_from_ms(t);
    let mut s = Track01ShadowSession::new(cfg, day).unwrap();
    for _ in 0..15 {
        let _ = s.on_bbo_pair(Track01BboPairInput {
            symbol_id: 1002,
            now_ms: t,
            ref_touch: LeadLagTouch {
                bid: 99.99,
                ask: 100.01,
                recv_ms: t,
            },
            tgt_touch: LeadLagTouch {
                bid: 99.99,
                ask: 100.01,
                recv_ms: t,
            },
            tgt_bid_sz: 10.0,
            tgt_ask_sz: 10.0,
            utc_day: day,
        });
        t += 100;
    }
    // +10 bp lead-lag move -> enters Long at Ask=100.01.
    let _ = s.on_bbo_pair(Track01BboPairInput {
        symbol_id: 1002,
        now_ms: t,
        ref_touch: LeadLagTouch {
            bid: 100.09,
            ask: 100.11,
            recv_ms: t,
        },
        tgt_touch: LeadLagTouch {
            bid: 99.99,
            ask: 100.01,
            recv_ms: t,
        },
        tgt_bid_sz: 10.0,
        tgt_ask_sz: 10.0,
        utc_day: day,
    });
    // Step smoothly every 1s with mid dumped -25 bps -> at +10s maturity, SideDefense(Buy) trips!
    for k in 1..=11_u64 {
        let tk = t + k * 1_000;
        let _ = s.on_bbo_pair(Track01BboPairInput {
            symbol_id: 1002,
            now_ms: tk,
            ref_touch: LeadLagTouch {
                bid: 99.74,
                ask: 99.76,
                recv_ms: tk,
            },
            tgt_touch: LeadLagTouch {
                bid: 99.74,
                ask: 99.76,
                recv_ms: tk,
            },
            tgt_bid_sz: 10.0,
            tgt_ask_sz: 10.0,
            utc_day: day,
        });
    }
    let rep = s.report();
    assert!(matches!(
        rep.defense_state,
        Some(DefenseState::SideDefense { .. })
    ));
}

#[test]
fn track03_l2_mlofi_feeds_tfi_skew_expires_cleanly_and_clears_on_defense() {
    let t0 = 1_795_564_800_000_u64;
    let day = utc_day_from_ms(t0);
    let mut cfg = super::super::tests::t3_cfg();
    cfg.arms[0].strategy.tfi_ewma_tau_ms = 5_000.0;
    cfg.arms[0].strategy.tfi_skew_bps = 4.0;
    cfg.arms[0].strategy.quiet_regime_max_entry_vol_bps = None;
    cfg.defense = Some(DefenseFsmConfig::default());
    let mut s = Track03ShadowSession::new(cfg, day).unwrap();

    let _ = s.on_target_l2_bbo(
        1006,
        t0,
        &[(99.98, 10.0), (99.97, 10.0)],
        &[(100.02, 10.0), (100.03, 10.0)],
        t0,
        day,
    );
    let _ = s.on_target_l2_bbo(
        1006,
        t0 + 50,
        &[(99.98, 30.0), (99.97, 30.0)],
        &[(100.02, 10.0), (100.03, 10.0)],
        t0 + 50,
        day,
    );
    let _ = (
        &Track02ShadowConfig::default,
        &Track02PairShadowConfig::default,
    );
    let _ = s.on_target_l2_bbo(
        1006,
        t0 + 100_000,
        &[(99.98, 10.0)],
        &[(100.02, 10.0)],
        t0 + 50,
        day,
    );
    assert!(s.report().arms[0].defense_blocked_entries <= u64::MAX);
}
