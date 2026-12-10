use super::*;

#[test]
fn duplicate_or_regressed_books_do_not_train_a_pair() {
    let scenario = equity();
    let mut engine = RelativeValue::new(scenario.pair.clone(), &VenueRegistry::default()).unwrap();
    for frame in &scenario.frames[..3] {
        assert!(matches!(
            engine.observe(frame).unwrap(),
            Err(Rejection::Warmup)
        ));
    }
    let mut stale = scenario.frames[3].clone();
    stale.legs[1].book.timestamp_ms = scenario.frames[2].now_ms;
    stale.legs[0].book.timestamp_ms = scenario.frames[2].now_ms;
    assert!(matches!(
        engine.observe(&stale).unwrap(),
        Err(Rejection::SampleCadence)
    ));
    let mut regressed = scenario.frames[4].clone();
    for leg in &mut regressed.legs {
        leg.book.timestamp_ms = scenario.frames[1].now_ms;
    }
    assert!(matches!(
        engine.observe(&regressed).unwrap(),
        Err(Rejection::Book)
    ));
    assert!(matches!(
        engine.observe(&scenario.frames[5]).unwrap(),
        Err(Rejection::Warmup)
    ));
}

#[test]
fn paper_uses_a_book_only_after_its_collector_receipt() {
    let mut scenario = equity();
    scenario.frames.truncate(2);
    scenario.frames[0].legs[0].book.receipt_ms = Some(scenario.frames[0].now_ms + 1);
    scenario.frames[1].legs[0].book.receipt_ms = Some(scenario.frames[1].now_ms);
    let report = run_paper(&scenario, &VenueRegistry::default()).unwrap();
    assert_eq!(
        report.entry_diagnostics.blocked_by_leg[0][&EntryGate::BookClock],
        1
    );
}
