use super::*;

fn risk_config() -> MakerFirstConfig {
    let mut c = posture_config(TurnoverPosture::Neutral);
    c.pair.limit_buffer_bps = 0.0;
    c.latency_reserve_bps = d("0.5");
    c.pair.mode = PaperMode::Turnover {
        max_turnover_quote: d("100000"), max_fees_quote: d("100"),
        max_realized_loss_quote: Some(d("100")),
        incentive: Some(IncentiveTurnover { eligible_leg: 0,
            eligible_from_ms: c.start_ms, eligible_until_ms: c.end_ms,
            max_cost_bps: d("5") }),
    };
    c.turnover_feedback = Some(TurnoverFeedback { alpha: Decimal::ZERO,
        min_reserve_bps: d("0.25"), max_reserve_bps: d("0.25"),
        overhead_bps: Decimal::ZERO, max_quote_distance_bps: Decimal::ZERO,
        fixed_overhead_usd_per_day: None });
    c.basis_risk_reserve = Some(BasisRiskReserve { lookback_ms: 1000, sample_ms: 100,
        max_gap_ms: 250, min_reserve_bps: d("0.5"), range_multiplier: d("0.5"), max_reserve_bps: d("10") });
    c
}

fn set(r: &mut Replay<'_>, at: u64) {
    if let MakerFirstEvent::Book { books, .. } = books(r.config, at, "999.8") {
        r.set_books(books, at).unwrap();
    }
}

#[test]
fn warmup_blocks_new_risk_and_resting_quote_cancels_with_original_delay() {
    let c = risk_config();
    c.preflight(&VenueRegistry::default()).unwrap();
    let t = c.start_ms;
    let mut r = new_replay(&c).unwrap();
    r.feed_online = true;
    set(&mut r, t);
    r.quote(t).unwrap();
    assert!(r.quote.is_none());
    assert_eq!(r.report.entry_blocked.get("basis_risk_warmup_or_gap"), Some(&1));
    for at in (t + 100..=t + 1000).step_by(100) { set(&mut r, at); }
    r.quote(t + 1000).unwrap();
    assert!(r.quote.is_some());
    set(&mut r, t + 1100);
    r.advance_quote(t + 1100, true);
    assert!(r.quote.as_ref().unwrap().activated_ms.is_some());
    // A discontinuity invalidates the risk history. The quote remains exposed
    // until the existing cancel boundary; it is never erased by the filter.
    r.basis_risk.reset();
    r.advance_quote(t + 1101, true);
    let q = r.quote.as_ref().unwrap();
    assert_eq!(q.cancelled_ms, Some(t + 1101 + c.transport_ms + c.maker_cancel_delay_ms));
    assert!(q.left > Decimal::ZERO);
    assert_eq!(r.report.quote_cancels, 1);
}

#[test]
fn opening_cost_gate_tightens_but_paired_close_ignores_missing_risk_history() {
    let c = risk_config();
    let mut r = new_replay(&c).unwrap();
    r.feed_online = true;
    let t = c.start_ms;
    for at in (t..=t + 1000).step_by(100) { set(&mut r, at); }
    let b = r.pair_books(t + 1000).unwrap();
    let opening = r.candidate(b, HedgeSide::Buy, false, &b[0].bids[0]).unwrap().unwrap();
    let budget = c.pair.mode.remaining_budget(Decimal::ZERO, Decimal::ZERO, Decimal::ZERO);
    assert!(r.turnover_rank(&opening, budget, &mut None, t + 1000).is_ok());
    r.basis_risk.observe(c.basis_risk_reserve.unwrap(), c.latency_reserve_bps,
        t + 1100, Some((d("100"), [t + 1100; 2])));
    assert_eq!(r.turnover_rank(&opening, budget, &mut None, t + 1100), Err("turnover_cost"));
    r.ledger.positions = [d("0.1"), d("-0.1")];
    let b = r.pair_books(t + 1100).unwrap();
    let closing = r.candidate(b, HedgeSide::Sell, true, &b[0].asks[0]).unwrap().unwrap();
    assert!(closing.turnover.is_none());
    r.basis_risk.reset();
    assert!(r.turnover_rank(&closing, budget, &mut None, t + 1100).is_ok());
}

#[test]
fn reserve_cannot_lower_original_floor_or_enable_unrelated_strategy() {
    let mut c = risk_config();
    c.basis_risk_reserve.as_mut().unwrap().max_reserve_bps = d("0.1");
    assert!(c.preflight(&VenueRegistry::default()).is_err());
    c.basis_risk_reserve.as_mut().unwrap().max_reserve_bps = d("2");
    c.turnover_feedback = None;
    assert!(c.preflight(&VenueRegistry::default()).is_err());
}

#[test]
fn queue_sensitivity_models_and_intp_order_latency_parity() {
    let lvl = |price: &str, contracts: &str| Level {
        price: d(price),
        contracts: d(contracts),
    };
    let mk_books = |cfg: &MakerFirstConfig, at: u64, bid_sz: &str| MakerFirstEvent::Book {
        at_ms: at,
        books: [0, 1].map(|i| Book {
            market: cfg.pair.legs[i].market.clone(),
            timestamp_ms: at,
            receipt_ms: None,
            tradable: true,
            bids: vec![lvl("999.8", if i == 0 { bid_sz } else { "1.0" })],
            asks: vec![lvl("1000.2", "1.0")],
            bounds: None,
            available_notional: Decimal::from(500),
        }),
        reference: None,
        equity_session: None,
        leg_oracles: None,
    };
    let run_queue = |model: QueueSensitivityModel| {
        let mut cfg = passive_config(HedgeSide::Buy);
        cfg.pair.strategy = Strategy::BasisReversion;
        cfg.pair.legs[0].venue = "arcus".into();
        cfg.pair.legs[0].taker_fee_bps = Decimal::ZERO;
        cfg.pair.legs[1].taker_fee_bps = Decimal::ZERO;
        cfg.pair.limit_buffer_bps = 0.0;
        cfg.latency_reserve_bps = Decimal::ZERO;
        cfg.quote_lifetime_ms = 2_000;
        cfg.trade_delivery_grace_ms = 80;
        cfg.end_ms = cfg.start_ms + 30_000;
        cfg.queue_model = Some(ProbabilisticQueueConfig {
            initial_ahead_fraction: d("0.2"),
            cancel_progress_power: 1.0,
            model: Some(model),
        });
        let t = cfg.start_ms;
        let events = vec![
            MakerFirstEvent::TradeFeed {
                at_ms: t,
                leg: 0,
                online: true,
            },
            mk_books(&cfg, t, "1.00"),
            mk_books(&cfg, t + 100, "1.00"),
            mk_books(&cfg, t + 110, "1.00"),
            mk_books(&cfg, t + 200, "0.60"),
            mk_books(&cfg, t + 300, "0.60"),
            MakerFirstEvent::TradeFeed {
                at_ms: t + 400,
                leg: 0,
                online: false,
            },
            MakerFirstEvent::End { at_ms: cfg.end_ms },
        ];
        let rep = run_maker_first(&cfg, events.into_iter().map(Ok), &VenueRegistry::default())
            .unwrap();
        rep.queue_model.unwrap()
    };

    let ra = run_queue(QueueSensitivityModel::RiskAverse);
    let p3 = run_queue(QueueSensitivityModel::PowerProb { exponent: 3.0 });
    let p1 = run_queue(QueueSensitivityModel::PowerProb { exponent: 1.0 });
    let lp = run_queue(QueueSensitivityModel::LogProb);
    assert_eq!(ra.model, "risk_averse");
    assert_eq!(p3.model, "power_prob");
    assert_eq!(lp.model, "log_prob");
    assert_eq!(ra.cancel_depleted_ahead_base, Decimal::ZERO);
    assert!(p3.cancel_depleted_ahead_base > Decimal::ZERO);
    assert!(p3.cancel_depleted_ahead_base < p1.cancel_depleted_ahead_base);
    assert!(ra.cancel_depleted_ahead_base <= p3.cancel_depleted_ahead_base);
    assert!(p3.cancel_depleted_ahead_base <= p1.cancel_depleted_ahead_base);
    assert!(
        lp.cancel_depleted_ahead_base > Decimal::ZERO
            && lp.cancel_depleted_ahead_base <= d("0.40")
    );

    // ConstantLatency opt-in hook must match baseline transport_ms / fill_notice_ms byte-for-byte.
    let mk_latency_cfg = |order_latency: Option<ReplayOrderLatency>| {
        let mut cfg = config();
        cfg.entry_side = Some(HedgeSide::Buy);
        cfg.transport_ms = 25;
        cfg.fill_notice_ms = 50;
        cfg.taker_delay_ms = [30, 30];
        cfg.end_ms = cfg.start_ms + 15_000;
        cfg.diagnose_entry_hedge = true;
        cfg.order_latency = order_latency;
        cfg
    };
    let base = mk_latency_cfg(None);
    let t0 = base.start_ms;
    let latency_events = |cfg: &MakerFirstConfig| {
        vec![
            MakerFirstEvent::TradeFeed {
                at_ms: t0,
                leg: 0,
                online: true,
            },
            mk_books(cfg, t0, "1.00"),
            mk_books(cfg, t0 + 25, "1.00"),
            mk_books(cfg, t0 + 60, "1.00"),
            MakerFirstEvent::Trade {
                at_ms: t0 + 100,
                source_ms: t0 + 100,
                leg: 0,
                aggressor: HedgeSide::Sell,
                price: d("999.8"),
                contracts: d("1.1"),
            },
            mk_books(cfg, t0 + 150, "1.00"),
            mk_books(cfg, t0 + 180, "1.00"),
            mk_books(cfg, t0 + 250, "1.00"),
            mk_books(cfg, t0 + 300, "1.00"),
            MakerFirstEvent::End { at_ms: cfg.end_ms },
        ]
    };
    let base_rep = run_maker_first(
        &base,
        latency_events(&base).into_iter().map(Ok),
        &VenueRegistry::default(),
    )
    .unwrap();

    let const_cfg = mk_latency_cfg(Some(ReplayOrderLatency::Constant {
        feed_ms: 0,
        entry_ms: 25,
        resp_ms: 50,
    }));
    let const_rep = run_maker_first(
        &const_cfg,
        latency_events(&const_cfg).into_iter().map(Ok),
        &VenueRegistry::default(),
    )
    .unwrap();
    assert_eq!(
        serde_json::to_value(&base_rep).unwrap(),
        serde_json::to_value(&const_rep).unwrap()
    );

    // IntpOrderLatency separates feed arrival delay, entry delay, and response delay.
    let intp_cfg = mk_latency_cfg(Some(ReplayOrderLatency::Intp {
        base_feed_ms: 10,
        samples: vec![
            EmpiricalLatencySample::from_triplet_ms(t0, t0 + 40, t0 + 100).unwrap(),
            EmpiricalLatencySample::from_triplet_ms(t0 + 1_000, t0 + 1_080, t0 + 1_200).unwrap(),
        ],
    }));
    let r1 = run_maker_first(
        &intp_cfg,
        latency_events(&intp_cfg).into_iter().map(Ok),
        &VenueRegistry::default(),
    )
    .unwrap();
    let r2 = run_maker_first(
        &intp_cfg,
        latency_events(&intp_cfg).into_iter().map(Ok),
        &VenueRegistry::default(),
    )
    .unwrap();
    assert_eq!(
        serde_json::to_value(&r1).unwrap(),
        serde_json::to_value(&r2).unwrap()
    );
    // Feed delay shifted initial book delivery from t0 to t0+10, so order activates at t0+10+40=t0+50.
    assert_eq!(r1.book_frames, base_rep.book_frames);
    let ep = &r1.entry_hedge_diagnostics.as_ref().unwrap().episodes[0];
    // Fill at t0+100 with interpolated resp delay (~64ms at t0+100) triggers notice later than 50ms.
    assert!(ep.notice_wait_ms.unwrap() > 50);
}
