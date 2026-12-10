use super::*;

#[test]
fn captured_receipt_and_model_are_floors_for_books_and_prints() {
    let cfg = config();
    let source = cfg.start_ms;
    let model = ReplayOrderLatency::Constant {
        feed_ms: 40,
        entry_ms: 10,
        resp_ms: 100,
    }
    .to_model()
    .unwrap();
    for (receipt_delay, expected) in [(0, 40), (20, 40), (50, 50)] {
        let received = source + receipt_delay;
        let mut book = books(&cfg, received, "1000");
        if let MakerFirstEvent::Book { books, .. } = &mut book {
            for b in books {
                b.timestamp_ms = source;
                b.receipt_ms = Some(received);
            }
        }
        for event in [book, partial(received, source, "1.0")] {
            let mut queue = delivery::FeedDelivery::default();
            let immediate = queue.schedule(event, 0, Some(&model)).unwrap();
            assert!(queue.pop_due(source + expected - 1).is_none());
            let (at, _) = immediate
                .or_else(|| queue.pop_due(source + expected))
                .unwrap();
            assert_eq!(at, source + expected);
        }
    }
}

#[test]
fn future_book_receipt_cannot_be_hidden_by_modeled_feed_delay() {
    let mut cfg = config();
    cfg.order_latency = Some(ReplayOrderLatency::Constant {
        feed_ms: 50,
        entry_ms: 10,
        resp_ms: 10,
    });
    let mut book = books(&cfg, cfg.start_ms, "1000");
    if let MakerFirstEvent::Book { books, .. } = &mut book {
        books[0].receipt_ms = Some(cfg.start_ms + 1);
    }
    let err = run_maker_first(
        &cfg,
        [Ok(book), Ok(MakerFirstEvent::End { at_ms: cfg.end_ms })],
        &VenueRegistry::default(),
    )
    .unwrap_err();
    assert!(err.to_string().contains("book is from the future"));
}

#[test]
fn stale_or_future_print_cannot_consume_queue_or_fill_a_cancel_in_flight() {
    let mut cfg = config();
    cfg.trade_delivery_grace_ms = 10;
    let mut replay = new_replay(&cfg).unwrap();
    let mut quote = cancellation_quote(cfg.start_ms);
    quote.ahead = d("0.02");
    replay.quote = Some(quote);
    // Exchange fill precedes effective cancellation at +1000; a valid receipt arrives after it.
    let source = cfg.start_ms + 998;
    for received in [source - 1, source + 11] {
        replay
            .trade(received, source, HedgeSide::Sell, d("1000"), d("1"))
            .unwrap();
        assert_eq!(replay.quote.as_ref().unwrap().ahead, d("0.02"));
        assert_eq!(replay.report.maker_fills, 0);
    }
    assert_eq!(replay.report.late_trade_prints, 2);
    replay
        .trade(source + 10, source, HedgeSide::Sell, d("1000"), d("1"))
        .unwrap();
    assert_eq!(replay.report.maker_fills_after_cancel_request, 1);
    assert!(replay.ledger.positions[0] > Decimal::ZERO);
}

#[test]
fn response_is_measured_from_fill_and_cannot_precede_local_evidence() {
    for (response, observed_notice) in [(100, 200), (30, 170)] {
        let mut cfg = config();
        cfg.transport_ms = 10;
        cfg.fill_notice_ms = response;
        cfg.diagnose_entry_hedge = true;
        cfg.entry_side = Some(HedgeSide::Buy);
        let t = cfg.start_ms;
        let events = vec![
            MakerFirstEvent::TradeFeed {
                at_ms: t,
                leg: 0,
                online: true,
            },
            books(&cfg, t, "1000"),
            books(&cfg, t + 20, "1000"),
            partial(t + 170, t + 100, "1.1"),
            books(&cfg, t + 250, "1000"),
            MakerFirstEvent::End { at_ms: cfg.end_ms },
        ];
        let report =
            run_maker_first(&cfg, events.into_iter().map(Ok), &VenueRegistry::default()).unwrap();
        let ep = &report.entry_hedge_diagnostics.as_ref().unwrap().episodes[0];
        assert_eq!(
            (ep.opening_fill_ms, ep.opening_fill_receipt_ms),
            (t + 100, t + 170)
        );
        assert_eq!(ep.first_notice_ms, Some(t + observed_notice));
        assert_eq!(ep.first_ioc_submit_ms, Some(t + observed_notice));
        assert_eq!(ep.notice_wait_ms, Some(observed_notice - 100));
    }
}

#[test]
fn independent_streams_deliver_by_availability_and_stop_at_cutoff() {
    let cfg = config();
    let t = cfg.start_ms;
    let model = ReplayOrderLatency::Constant {
        feed_ms: 40,
        entry_ms: 1,
        resp_ms: 1,
    }
    .to_model()
    .unwrap();
    let mut records = vec![
        books(&cfg, t, "1000"),       // visible +40
        partial(t + 10, t - 35, "1"), // long measured receipt; already visible +10
        MakerFirstEvent::TradeFeed {
            at_ms: t + 15,
            leg: 0,
            online: true,
        },
        books(&cfg, t + 20, "1000"), // visible +60, past cutoff
        MakerFirstEvent::End { at_ms: t + 50 },
    ]
    .into_iter()
    .map(Ok)
    .enumerate();
    let mut queue = delivery::FeedDelivery::starting_at(t);
    let mut seen = Vec::new();
    while let Some((at, event)) = queue
        .next_visible(&mut records, t + 50, Some(&model))
        .unwrap()
    {
        seen.push((
            at - t,
            match event {
                MakerFirstEvent::Book { .. } => "book",
                MakerFirstEvent::Trade { .. } => "trade",
                MakerFirstEvent::TradeFeed { .. } => "feed",
                MakerFirstEvent::End { .. } => "end",
                _ => unreachable!(),
            },
        ));
    }
    assert_eq!(
        seen,
        vec![(10, "trade"), (15, "feed"), (40, "book"), (50, "end")]
    );
}

#[test]
fn out_of_source_order_prints_deliver_the_earliest_response_first() {
    let cfg = config();
    let t = cfg.start_ms;
    let mut replay = new_replay(&cfg).unwrap();
    replay.quote = Some(cancellation_quote(t));
    // The second print reaches us later despite an earlier venue execution.
    replay
        .trade(t + 200, t + 195, HedgeSide::Sell, d("1000"), d("0.01"))
        .unwrap();
    replay
        .trade(t + 210, t + 140, HedgeSide::Sell, d("1000"), d("0.02"))
        .unwrap();
    let notices: Vec<_> = replay
        .notices
        .iter()
        .map(|n| (n.due_ms - t, n.signed_base))
        .collect();
    assert_eq!(notices, vec![(240, d("0.02")), (295, d("0.01"))]);
}

#[test]
fn uncertain_queue_model_rejects_an_unbounded_print_without_consuming_volume() {
    let cfg = config();
    let t = cfg.start_ms;
    let mut replay = new_replay(&cfg).unwrap();
    let mut quote = cancellation_quote(t);
    quote.queue_depth = Some(Box::new(ReplayQueueDepth::new(t)));
    replay.quote = Some(quote);
    let err = replay
        .trade(t + 200, t + 1, HedgeSide::Sell, d("1000"), d("0.01"))
        .unwrap_err();
    assert!(err.to_string().contains("bounded trade delivery"));
    assert_eq!(replay.report.late_trade_prints, 1);
    assert_eq!(replay.report.maker_fills, 0);
}

#[test]
fn oracle_and_equity_session_respect_feed_delay_and_future_receipt_gates() {
    let mut cfg = config();
    cfg.pair.asset_class = AssetClass::Equity;
    cfg.pair.oracle_max_age_ms = 5_000;
    cfg.pair.equity_close_buffer_ms = 1_000;
    cfg.enforce_equity_session_gate = true;
    cfg.flat_at_funding = Some(FlatAtFunding {
        settlement_guard_ms: 2_000,
    });
    let t = cfg.start_ms;
    cfg.end_ms = t + 20_000;
    let model = ReplayOrderLatency::Constant {
        feed_ms: 50,
        entry_ms: 10,
        resp_ms: 10,
    }
    .to_model()
    .unwrap();
    cfg.order_latency = Some(ReplayOrderLatency::Constant {
        feed_ms: 50,
        entry_ms: 10,
        resp_ms: 10,
    });

    // 1. Fresher oracle/session on older carried-forward books must still wait `feed_ms`.
    let MakerFirstEvent::Book {
        books: mut stale_books,
        ..
    } = books(&cfg, t + 100, "1000")
    else {
        unreachable!()
    };
    for book in &mut stale_books {
        book.timestamp_ms = t + 20;
    }
    let fresh_session = EquitySession {
        observed_at_ms: t + 100,
        opens_at_ms: t,
        closes_at_ms: t + 50_000,
        clear_until_ms: t + 100_000,
        halted: false,
    };
    let fresh_ref = Oracle {
        price: d("1000"),
        timestamp_ms: t + 100,
        mode: OracleMode::LiveExternal,
    };
    let ev = MakerFirstEvent::Book {
        at_ms: t + 100,
        books: stale_books.clone(),
        reference: Some(fresh_ref),
        equity_session: Some(fresh_session),
        leg_oracles: None,
    };
    let mut queue = delivery::FeedDelivery::starting_at(t);
    assert!(queue.schedule(ev, 0, Some(&model)).unwrap().is_none());
    assert!(queue.pop_due(t + 149).is_none());
    assert_eq!(queue.pop_due(t + 150).unwrap().0, t + 150);

    // 2. Future reference/session timestamp (> tape at_ms) cannot be masked by feed_ms = 50.
    let MakerFirstEvent::Book {
        books: fresh_books, ..
    } = books(&cfg, t + 100, "1000")
    else {
        unreachable!()
    };
    let mut future_ref = fresh_ref;
    future_ref.timestamp_ms = t + 120;
    let ref_report = run_maker_first(
        &cfg,
        [
            Ok(MakerFirstEvent::TradeFeed {
                at_ms: t,
                leg: 0,
                online: true,
            }),
            Ok(MakerFirstEvent::Book {
                at_ms: t + 100,
                books: fresh_books.clone(),
                reference: Some(future_ref),
                equity_session: Some(fresh_session),
                leg_oracles: None,
            }),
            Ok(MakerFirstEvent::End { at_ms: cfg.end_ms }),
        ],
        &VenueRegistry::default(),
    )
    .unwrap();
    assert!(
        ref_report
            .entry_blocked
            .contains_key("equity_stale_reference")
    );
    assert_eq!(ref_report.quotes_submitted, 0);

    let mut future_session = fresh_session;
    future_session.observed_at_ms = t + 120;
    let sess_report = run_maker_first(
        &cfg,
        [
            Ok(MakerFirstEvent::TradeFeed {
                at_ms: t,
                leg: 0,
                online: true,
            }),
            Ok(MakerFirstEvent::Book {
                at_ms: t + 100,
                books: fresh_books,
                reference: Some(fresh_ref),
                equity_session: Some(future_session),
                leg_oracles: None,
            }),
            Ok(MakerFirstEvent::End { at_ms: cfg.end_ms }),
        ],
        &VenueRegistry::default(),
    )
    .unwrap();
    assert!(sess_report.rwa_session.unwrap().halted_or_uncovered_frames >= 1);
    assert!(
        sess_report
            .entry_blocked
            .contains_key("equity_halt_or_ca_boundary")
    );
    assert_eq!(sess_report.quotes_submitted, 0);
}

#[test]
fn fill_notice_due_exactly_at_end_ms_drains_without_incomplete_cutoff() {
    let mut cfg = config();
    let t = cfg.start_ms;
    cfg.transport_ms = 0;
    cfg.fill_notice_ms = 50;
    cfg.end_ms = t + 250;
    let mut replay = new_replay(&cfg).unwrap();
    // Simulate a flat-closing maker fill notice maturing at exact `end_ms` (t + 250).
    let mut quote = cancellation_quote(t + 100);
    quote.closing = true;
    replay.quote = Some(quote);
    replay.trade(t + 200, t + 200, HedgeSide::Sell, d("1000"), d("0.01")).unwrap();
    assert_eq!(replay.notices.front().unwrap().due_ms, cfg.end_ms);
    replay.advance_timers_with_tie(cfg.end_ms, cfg.end_ms, true).unwrap();
    assert!(replay.notices.is_empty());
}

#[test]
fn rejected_future_reference_and_leg_oracles_cannot_leak_into_rwa_or_kalman_state() {
    let mut cfg = config();
    cfg.pair.asset_class = AssetClass::Equity;
    cfg.pair.oracle_max_age_ms = 5_000;
    cfg.pair.equity_close_buffer_ms = 1_000;
    cfg.enforce_equity_session_gate = true;
    cfg.flat_at_funding = Some(FlatAtFunding {
        settlement_guard_ms: 2_000,
    });
    cfg.kalman_basis = Some(KalmanBasisConfig::default());
    let t = cfg.start_ms;
    cfg.end_ms = t + 20_000;
    let at = t + 100;
    let session = EquitySession {
        observed_at_ms: at,
        opens_at_ms: t,
        closes_at_ms: t + 50_000,
        clear_until_ms: t + 100_000,
        halted: false,
    };
    let valid_ref = Oracle {
        price: d("1000"),
        timestamp_ms: at,
        mode: OracleMode::LiveExternal,
    };
    let future_close = Oracle {
        price: d("1000"),
        timestamp_ms: at + 50,
        mode: OracleMode::LastClose,
    };
    let MakerFirstEvent::Book { books: b0, .. } = books(&cfg, at, "1000") else {
        unreachable!()
    };
    let rep = run_maker_first(
        &cfg,
        [
            Ok(MakerFirstEvent::TradeFeed {
                at_ms: t,
                leg: 0,
                online: true,
            }),
            Ok(MakerFirstEvent::Book {
                at_ms: at,
                books: b0,
                reference: Some(future_close),
                equity_session: Some(session),
                leg_oracles: Some([valid_ref, future_close]),
            }),
            Ok(MakerFirstEvent::End { at_ms: cfg.end_ms }),
        ],
        &VenueRegistry::default(),
    )
    .unwrap();
    let rwa = rep.rwa_session.unwrap();
    assert_eq!(rwa.off_hours_internal_or_close_frames, 0);
    assert_eq!(rwa.regular_cash_frames, 1);
    assert_eq!(
        rep.kalman_basis.unwrap().current_regime,
        Some(SessionRegime::OffHours)
    );
    assert_eq!(rep.quotes_submitted, 0);

    // Also verify valid reference + future LastClose in leg_oracles[1] is caught fail-closed
    // as `equity_stale_reference` without contaminating `off_hours_internal_or_close_frames`.
    let MakerFirstEvent::Book { books: b1, .. } = books(&cfg, at, "1000") else {
        unreachable!()
    };
    let rep_leg = run_maker_first(
        &cfg,
        [
            Ok(MakerFirstEvent::TradeFeed {
                at_ms: t,
                leg: 0,
                online: true,
            }),
            Ok(MakerFirstEvent::Book {
                at_ms: at,
                books: b1,
                reference: Some(valid_ref),
                equity_session: Some(session),
                leg_oracles: Some([valid_ref, future_close]),
            }),
            Ok(MakerFirstEvent::End { at_ms: cfg.end_ms }),
        ],
        &VenueRegistry::default(),
    )
    .unwrap();
    assert_eq!(
        rep_leg
            .rwa_session
            .unwrap()
            .off_hours_internal_or_close_frames,
        0
    );
    assert!(
        rep_leg
            .entry_blocked
            .contains_key("equity_stale_reference")
    );
    assert_eq!(rep_leg.quotes_submitted, 0);
}
