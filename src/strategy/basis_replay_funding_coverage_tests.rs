#[test]
fn clockless_exposure_cannot_be_cleared_by_later_forecasts_or_terminal_flatness() {
    let mut trk = FundingTimelineTracker::new(None);
    let flat = Decimal::ZERO;
    let pos = Decimal::ONE;
    let empty = [vec![], vec![]];
    trk.on_frame_pre_action(900, None, &empty, flat, flat, 100.0, 100.0);
    assert!(trk.evidence_complete());
    trk.on_frame_post_action(900, pos, -pos);
    trk.on_frame_pre_action(
        990,
        Some(mk_clock(1000, 0.0, 0.0)),
        &empty,
        pos,
        -pos,
        100.0,
        100.0,
    );
    trk.on_frame_post_action(990, flat, flat);
    trk.on_frame_pre_action(1000, None, &empty, flat, flat, 100.0, 100.0);
    assert!(trk.finalize(0.0).is_none());
    assert!(!trk.evidence_complete());
}

#[test]
fn early_forecast_roll_cannot_erase_open_slot_and_both_settlements_restore_coverage() {
    let mut trk = FundingTimelineTracker::new(None);
    let flat = Decimal::ZERO;
    let pos = Decimal::ONE;
    let empty = [vec![], vec![]];
    trk.on_frame_pre_action(
        900,
        Some(mk_clock(1000, 0.0, 0.0)),
        &empty,
        flat,
        flat,
        1.0,
        1.0,
    );
    trk.on_frame_post_action(900, pos, -pos);
    trk.on_frame_pre_action(
        990,
        Some(mk_clock(2000, 0.0, 0.0)),
        &empty,
        pos,
        -pos,
        1.0,
        1.0,
    );
    trk.on_frame_pre_action(
        1000,
        Some(mk_clock(2000, 0.0, 0.0)),
        &empty,
        pos,
        -pos,
        1.0,
        1.0,
    );
    assert_eq!(trk.finalize(0.0).unwrap().unverified_settlement_slots, 1);
    assert!(!trk.evidence_complete());
    let both = [
        vec![mk_settled(1000, "1", "100")],
        vec![mk_settled(1000, "2", "100")],
    ];
    trk.on_frame_pre_action(1010, None, &both, pos, -pos, 1.0, 1.0);
    assert!(trk.evidence_complete());
}
