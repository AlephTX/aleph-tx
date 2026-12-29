use super::live::strip_target_book_for_oms;
use super::oms::{LighterQueueOms, OmsCommand, TargetBookPoll};
use super::preflight::{meta_pre_close, session_blocks_entries};
use super::tests::sample_config;
use crate::runtime::own_order_book::OwnOrderBookState;
use crate::strategy::defense_fsm::{DefenseFsmConfig, DefenseState};
use crate::strategy::queue_priority_mm::{QuoteSide, VenueBookUpdate};
use crate::strategy::rwa_calendar::{SessionCalendarMode, et_date_minute_to_utc_ms};
use crate::strategy::track_shadow::UtcSession;
use crate::strategy::track03_shield::LeadVenueCancelShieldConfig;
use aleph_exec::OmsSide;
use chrono::NaiveDate;
use rust_decimal::Decimal;

#[test]
fn pre_close_applies_to_all_robinhood_rwa_equities_not_just_meta() {
    const WINDOW: u64 = 1_795_795_200_000;
    let mut cfg = sample_config(&std::env::temp_dir());
    cfg.lighter_domain = "robinhood".to_owned();
    for sym in ["META", "NVDA", "MU", "AAPL", "TSLA", "SPY"] {
        cfg.arm.symbol = sym.to_owned();
        assert!(meta_pre_close(&cfg, WINDOW), "{sym} must enforce pre-close");
    }
    for sym in ["BTC", "ETH", "OTHER"] {
        cfg.arm.symbol = sym.to_owned();
        assert!(
            !meta_pre_close(&cfg, WINDOW),
            "{sym} must not trigger RWA equity pre-close"
        );
    }
}

#[test]
fn config_rejects_require_sweep_surge_without_public_trade_feed() {
    let mut cfg = sample_config(&std::env::temp_dir());
    let shield = LeadVenueCancelShieldConfig {
        require_sweep_surge: true,
        ..Default::default()
    };
    cfg.arm.lead_cancel_shield = Some(shield);
    let err = cfg.validate().unwrap_err().to_string();
    assert!(err.contains("require_sweep_surge"), "unexpected err: {err}");
}

#[test]
fn own_strippable_quotes_and_book_strip_exclude_place_pending_and_fail_closed() {
    let cfg = sample_config(&std::env::temp_dir());
    let mut oms = LighterQueueOms::new(
        cfg.arm.clone(),
        cfg.max_price_band_bps,
        cfg.max_venue_clock_skew_ms,
        None,
    )
    .expect("init oms");
    let t0 = 1_800_000_000_000_u64;

    // PlacePending order must NOT be stripped from public book.
    oms.record_place_pending(QuoteSide::Bid, 101, 690.00, 1.0, false, false, t0)
        .expect("record place pending");
    assert_eq!(oms.own_strippable_quotes().1, 0);

    // Once acknowledged as Resting, it IS strippable and promotes L2 cleanly.
    oms.on_order_resting(101, Some(901));
    let (quotes, len) = oms.own_strippable_quotes();
    assert_eq!(len, 1);
    assert_eq!(quotes[0].side, OmsSide::Buy);
    assert_eq!(quotes[0].state, OwnOrderBookState::Resting);
    assert_eq!(quotes[0].price, Decimal::new(69000, 2));

    let l2_book = VenueBookUpdate {
        bids: vec![(690.00, 1.0), (689.90, 5.0)],
        asks: vec![(690.20, 3.0)],
        received_at_ms: t0 + 10,
        source_ms: Some(t0 + 10),
    };
    match strip_target_book_for_oms(l2_book, &oms) {
        TargetBookPoll::Valid(stripped) => {
            assert_eq!(stripped.bids, vec![(689.90, 5.0)]);
            assert_eq!(stripped.asks, vec![(690.20, 3.0)]);
        }
        other => panic!("expected stripped valid book promoting L2, got {other:?}"),
    }

    // If our resting quote is the SOLE liquidity on L1, stripping must fail closed.
    let lone_l1 = VenueBookUpdate {
        bids: vec![(690.00, 1.0)],
        asks: vec![(690.20, 3.0)],
        received_at_ms: t0 + 12,
        source_ms: Some(t0 + 12),
    };
    assert!(matches!(
        strip_target_book_for_oms(lone_l1, &oms),
        TargetBookPoll::InvalidOrCrossed
    ));
}

#[test]
fn feed_gap_ms_tracks_distinct_target_updates_and_engine_evaluates_before_defense() {
    let mut cfg = sample_config(&std::env::temp_dir());
    cfg.arm.strategy.max_book_age_ms = 5_000;
    let defense = DefenseFsmConfig {
        caution_feed_staleness_ms: 10_000,
        reduce_only_feed_staleness_ms: 20_000,
        halt_feed_staleness_ms: 60_000,
        caution_feed_gap_ms: 500,
        reduce_only_feed_gap_ms: 1_500,
        halt_feed_gap_ms: 10_000,
        caution_oracle_divergence_bps: 5.0,
        reduce_only_oracle_divergence_bps: 15.0,
        ..DefenseFsmConfig::default()
    };
    let mut oms = LighterQueueOms::new(
        cfg.arm.clone(),
        cfg.max_price_band_bps,
        cfg.max_venue_clock_skew_ms,
        Some(defense),
    )
    .expect("init oms");

    let t0 = 1_800_000_000_000_u64;
    let frozen_book = VenueBookUpdate {
        bids: vec![(690.00, 2.0)],
        asks: vec![(690.20, 2.0)],
        received_at_ms: t0,
        source_ms: Some(t0),
    };
    let _ = oms.evaluate_tick(
        TargetBookPoll::Valid(frozen_book.clone()),
        t0,
        false,
        0.0,
        false,
        false,
    );
    assert_eq!(oms.defense_state(), DefenseState::Normal);

    // Tick every 2ms (heartbeat) with the SAME frozen received_at_ms up to +1600ms:
    // true distinct-book gap is 1600ms >= reduce_only_feed_gap_ms (1500ms)!
    for dt in (200..=1_600).step_by(200) {
        let _ = oms.evaluate_tick(
            TargetBookPoll::Valid(frozen_book.clone()),
            t0 + dt,
            false,
            0.0,
            false,
            false,
        );
    }
    assert_eq!(
        oms.defense_state(),
        DefenseState::ReduceOnly,
        "frozen target book must trigger feed_gap_ms ReduceOnly even under fast heartbeats"
    );

    // Fresh OMS: verify engine updates lead_gap_bps BEFORE DefenseFsm evaluates on the SAME tick!
    let mut oms2 = LighterQueueOms::new(
        cfg.arm.clone(),
        cfg.max_price_band_bps,
        cfg.max_venue_clock_skew_ms,
        Some(defense),
    )
    .expect("init oms2");
    let ref_exch = cfg.arm.ref_exchange_ids[0];
    let _ = oms2.on_reference_bbo(ref_exch, 690.00, 5.0, 690.20, 5.0, t0, t0);
    let _ = oms2.evaluate_tick(
        TargetBookPoll::Valid(frozen_book),
        t0,
        false,
        0.0,
        false,
        false,
    );
    assert_eq!(oms2.defense_state(), DefenseState::Normal);

    // Reference jumps +25 bps on the next tick; DefenseFsm must escalate on THIS exact tick.
    let _ = oms2.on_reference_bbo(ref_exch, 691.80, 5.0, 692.00, 5.0, t0 + 100, t0 + 100);
    let next_book = VenueBookUpdate {
        bids: vec![(690.00, 2.0)],
        asks: vec![(690.20, 2.0)],
        received_at_ms: t0 + 100,
        source_ms: Some(t0 + 100),
    };
    let _ = oms2.evaluate_tick(
        TargetBookPoll::Valid(next_book),
        t0 + 100,
        false,
        0.0,
        false,
        false,
    );
    assert_eq!(
        oms2.defense_state(),
        DefenseState::ReduceOnly,
        "same-tick engine telemetry must escalate DefenseFsm without 1-tick lag"
    );
}

#[test]
fn session_guard_and_rth_open_lead_block_entries_and_pull_resting_quotes() {
    let et_ms = |y: i32, m: u32, d: u32, hh: u32, mm: u32| {
        et_date_minute_to_utc_ms(NaiveDate::from_ymd_opt(y, m, d).unwrap(), hh * 60 + mm).unwrap()
    };
    let mut cfg = sample_config(&std::env::temp_dir());
    cfg.allowed_utc_sessions = Some(vec![
        UtcSession::OvernightAsia,
        UtcSession::UsExtended,
        UtcSession::Weekend,
    ]);
    cfg.session_calendar_mode = Some(SessionCalendarMode::NyseActualHours);
    cfg.pre_rth_open_cancel_lead_ms = 5_000;
    cfg.rth_open_blackout_ms = 0;
    cfg.validate().expect("valid session guard config");

    // Reject empty allowed_utc_sessions and excessive lead/blackout windows.
    let mut bad = cfg.clone();
    bad.allowed_utc_sessions = Some(Vec::new());
    assert!(bad.validate().is_err());
    bad.allowed_utc_sessions = None;
    bad.pre_rth_open_cancel_lead_ms = 3_600_001;
    assert!(bad.validate().is_err());

    // Tue 2026-12-29 (EST): 09:30 ET = 14:30 UTC, 16:00 ET = 21:00 UTC.
    let open_est = et_ms(2026, 12, 29, 9, 30);
    let close_est = et_ms(2026, 12, 29, 16, 0);
    assert!(!session_blocks_entries(&cfg, open_est - 5_001)); // 09:29:54.999 ET allowed
    assert!(session_blocks_entries(&cfg, open_est - 5_000)); // 09:29:55.000 ET pre-open lead!
    assert!(session_blocks_entries(&cfg, open_est)); // 09:30:00.000 ET UsRth!
    assert!(session_blocks_entries(&cfg, close_est - 1_800_000)); // 15:30 ET (20:30 UTC) STILL blocked!
    assert!(!session_blocks_entries(&cfg, close_est)); // 16:00 ET UsExtended resumed!

    // Christmas Day holiday 2026-12-25 09:31 ET: NyseActualHours classifies as UsExtended -> allowed!
    let xmas_0931 = et_ms(2026, 12, 25, 9, 31);
    assert!(!session_blocks_entries(&cfg, xmas_0931));

    // Verify OMS pulls active resting opening quote when session_blocks_entries flips true.
    let mut oms = LighterQueueOms::new(
        cfg.arm.clone(),
        cfg.max_price_band_bps,
        cfg.max_venue_clock_skew_ms,
        None,
    )
    .expect("init oms");
    let t_pre = open_est - 6_000;
    oms.record_place_pending(QuoteSide::Bid, 1001, 690.00, 0.05, false, false, t_pre)
        .expect("record place pending");
    oms.on_order_resting(1001, Some(5001));
    let book = VenueBookUpdate {
        bids: vec![(690.00, 5.0)],
        asks: vec![(690.20, 5.0)],
        received_at_ms: open_est - 5_000,
        source_ms: Some(open_est - 5_000),
    };
    let cmds = oms.evaluate_tick(
        TargetBookPoll::Valid(book),
        open_est - 5_000,
        session_blocks_entries(&cfg, open_est - 5_000),
        0.0,
        false,
        false,
    );
    assert!(
        cmds.iter().any(|c| matches!(
            c,
            OmsCommand::CancelOrder {
                coi: 1001,
                side: QuoteSide::Bid,
                reason: "external_entry_blocked",
                ..
            }
        )),
        "pre-open lead must immediately cancel active resting opening quote: {cmds:?}"
    );
    assert!(
        !cmds.iter().any(|c| matches!(
            c,
            OmsCommand::PlaceAlo {
                reduce_only: false,
                ..
            }
        )),
        "opening placements must be blocked during pre-open lead"
    );
}
