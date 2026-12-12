use super::*;

fn mk_journaled_intent(
    cid: &str,
    lots: u64,
    ledger: &Arc<aleph_exec::ExposureReservationLedger>,
    journal: &mut ExecutionJournal,
    risk: &mut PreTradeRiskPipeline,
    clock: &VirtualClock,
) -> JournaledIntent {
    let lot_size = Decimal::new(1, 2);
    let draft = DraftIntent {
        client_id: cid.into(),
        venue_id: VenueId::ARCUS,
        market_id: VenueMarketId(15),
        side: OmsSide::Buy,
        time_in_force: OmsTimeInForce::Alo,
        reduce_only: false,
        price: Decimal::new(12_500, 2),
        qty: Decimal::from(lots) * lot_size,
        lots: SizeLots::new(lots),
        intent_kind: ExecutionIntentKind::RiskIncreasingEntry,
        projected_exposure_usd: 125.0,
        trace: LatencyTrace::new(),
    };
    let reserved = draft
        .reserve_risk(risk, ledger, false, true, true, clock)
        .unwrap();
    reserved
        .journal_with_kind(journal, "arcus", JournalNs(2), Some("alo"))
        .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn confirmed_reject_rolls_back_while_uncertain_and_malformed_2xx_retain_exposure() {
    let clock = VirtualClock::new(1_800_000_000_000);
    let backend = Arc::new(MockBackend::new(vec![
        // 1. Confirmed pre-send transport failure -> safe rollback.
        RestOutcome::TransmissionFailed {
            message: "OrderTransmissionFailed".into(),
        },
        // 2. Confirmed 400 reject -> safe rollback.
        RestOutcome::Rejected {
            status: 400,
            message: "post_only_would_cross".into(),
        },
        // 3. Timeout / Uncertain -> MUST retain reserved exposure.
        RestOutcome::Uncertain {
            status: None,
            message: "read_timeout".into(),
        },
        // 4. Malformed 200 (non-JSON) -> MUST NOT fabricate order_id, MUST retain reserved exposure.
        RestOutcome::Confirmed200 {
            body: "<html>proxy ok</html>".into(),
        },
        // 5. Malformed 200 (blank order_id) -> MUST NOT fabricate order_id, MUST retain reserved exposure.
        RestOutcome::Confirmed200 {
            body: json!({ "order_id": "   ", "fills": [] }).to_string(),
        },
        // 6. Ambiguous HTTP 502 reject -> RejectEffect::Unknown, MUST retain reserved exposure.
        RestOutcome::Rejected {
            status: 502,
            message: "bad_gateway".into(),
        },
    ]));
    let mut gw = LiveVenueGateway::http_only(VenueId::ARCUS, clock.clone(), backend).unwrap();

    let dir = std::env::temp_dir().join(format!("aleph_lgw_uncert_{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let jpath = dir.join("j.ndjson");
    let mut journal = ExecutionJournal::open_and_check_restart(&jpath).unwrap();
    journal
        .write_session_start("arcus", "test", "NVDA-USD", JournalNs(1))
        .unwrap();

    let ledger = default_live_exposure_ledger();
    let mut risk = PreTradeRiskPipeline::new(50_000.0).unwrap();
    let tick = Decimal::new(1, 2);
    let lot = Decimal::new(1, 2);

    // (a) Confirmed TransmissionFailed rolls back exposure cleanly.
    let j_tx = mk_journaled_intent("cid-txfail", 12, &ledger, &mut journal, &mut risk, &clock);
    let (res_tx, err_tx) = gw
        .submit_journaled_intent_async(
            j_tx,
            PriceTicks::new(12_500),
            tick,
            lot,
            OmsTimeInForce::Gtt,
            true,
        )
        .await
        .unwrap_err();
    assert!(matches!(
        err_tx,
        GatewayError::Rejected {
            effect: RejectEffect::OriginalSurvives,
            ..
        }
    ));
    assert_eq!(res_tx.released_lots, SizeLots::new(12));
    assert_eq!(ledger.reserved_lots(), SizeLots::ZERO);

    // (b) Confirmed HTTP 400 rolls back exposure cleanly.
    let j_400 = mk_journaled_intent("cid-400", 14, &ledger, &mut journal, &mut risk, &clock);
    let (res_400, err_400) = gw
        .submit_journaled_intent_async(
            j_400,
            PriceTicks::new(12_500),
            tick,
            lot,
            OmsTimeInForce::Gtt,
            true,
        )
        .await
        .unwrap_err();
    assert!(matches!(
        err_400,
        GatewayError::Rejected {
            effect: RejectEffect::OriginalSurvives,
            ..
        }
    ));
    assert_eq!(res_400.released_lots, SizeLots::new(14));
    assert_eq!(ledger.reserved_lots(), SizeLots::ZERO);

    // (c) Timeout / Uncertain retains reserved exposure for reconciliation.
    let j_tmo = mk_journaled_intent("cid-tmo", 10, &ledger, &mut journal, &mut risk, &clock);
    let (res_tmo, err_tmo) = gw
        .submit_journaled_intent_async(
            j_tmo,
            PriceTicks::new(12_500),
            tick,
            lot,
            OmsTimeInForce::Gtt,
            true,
        )
        .await
        .unwrap_err();
    assert_eq!(err_tmo, GatewayError::UncertainTimeout);
    assert_eq!(res_tmo.released_lots, SizeLots::ZERO);
    assert_eq!(ledger.reserved_lots(), SizeLots::new(10));

    // (d) Malformed 200 HTML body returns UncertainTimeout, inserts 0 open orders, retains exposure.
    let j_html = mk_journaled_intent("cid-html200", 11, &ledger, &mut journal, &mut risk, &clock);
    let (res_html, err_html) = gw
        .submit_journaled_intent_async(
            j_html,
            PriceTicks::new(12_500),
            tick,
            lot,
            OmsTimeInForce::Gtt,
            true,
        )
        .await
        .unwrap_err();
    assert_eq!(err_html, GatewayError::UncertainTimeout);
    assert_eq!(res_html.released_lots, SizeLots::ZERO);
    assert_eq!(gw.open_order_count(), 0);
    assert_eq!(ledger.reserved_lots(), SizeLots::new(21));

    // (e) Blank order_id in 200 JSON returns UncertainTimeout and retains exposure.
    let j_blank = mk_journaled_intent("cid-blank-oid", 9, &ledger, &mut journal, &mut risk, &clock);
    let (res_blank, err_blank) = gw
        .submit_journaled_intent_async(
            j_blank,
            PriceTicks::new(12_500),
            tick,
            lot,
            OmsTimeInForce::Gtt,
            true,
        )
        .await
        .unwrap_err();
    assert_eq!(err_blank, GatewayError::UncertainTimeout);
    assert_eq!(res_blank.released_lots, SizeLots::ZERO);
    assert_eq!(gw.open_order_count(), 0);
    assert_eq!(ledger.reserved_lots(), SizeLots::new(30));

    // (f) HTTP 502 maps to RejectEffect::Unknown and retains exposure.
    let j_502 = mk_journaled_intent("cid-502", 7, &ledger, &mut journal, &mut risk, &clock);
    let (res_502, err_502) = gw
        .submit_journaled_intent_async(
            j_502,
            PriceTicks::new(12_500),
            tick,
            lot,
            OmsTimeInForce::Gtt,
            true,
        )
        .await
        .unwrap_err();
    assert!(matches!(
        err_502,
        GatewayError::Rejected {
            effect: RejectEffect::Unknown,
            ..
        }
    ));
    assert_eq!(res_502.released_lots, SizeLots::ZERO);
    assert_eq!(ledger.reserved_lots(), SizeLots::new(37));

    gw.shutdown().await;
    drop(journal);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn malformed_2xx_cancel_returns_uncertain_without_evicting_open_order() {
    let clock = VirtualClock::new(1_800_000_000_000);
    let backend = Arc::new(MockBackend::new(vec![
        RestOutcome::Confirmed200 {
            body: json!({ "order_id": "oid-live-1", "fills": [] }).to_string(),
        },
        RestOutcome::Confirmed200 {
            body: "not-valid-cancel-json".into(),
        },
    ]));
    let mut gw = LiveVenueGateway::http_only(VenueId::ARCUS, clock, backend).unwrap();

    let ack = gw
        .submit_quote_async(&sample_req("cid-live-1", OmsSide::Buy))
        .await
        .unwrap();
    assert_eq!(ack.order_id, "oid-live-1");
    assert_eq!(gw.open_order_count(), 1);

    let err = gw
        .cancel_order_async(VenueMarketId(15), "cid-live-1", Some("oid-live-1"))
        .await
        .unwrap_err();
    assert_eq!(err, GatewayError::UncertainTimeout);
    assert_eq!(
        gw.open_order_count(),
        1,
        "malformed cancel 2xx must NOT drop the resting order before reconciliation"
    );
    gw.shutdown().await;
}

struct HangingSubmitBackend {
    started: Arc<tokio::sync::Notify>,
}

#[async_trait]
impl LiveGatewayBackend for HangingSubmitBackend {
    async fn execute_http_op(&self, _op: &LiveGatewayOp, _trace: [u64; 7]) -> RestOutcome {
        self.started.notify_one();
        std::future::pending::<RestOutcome>().await
    }

    async fn reconcile_open_orders(
        &self,
        _market_id: VenueMarketId,
    ) -> Result<ReconcileSnapshot, GatewayError> {
        Err(GatewayError::UncertainTimeout)
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dropping_in_flight_submit_future_and_ambiguous_408_425_499_retain_exposure() {
    let clock = VirtualClock::new(1_800_000_000_000);
    let dir = std::env::temp_dir().join(format!("aleph_lgw_cancel_{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let jpath = dir.join("j.ndjson");
    let mut journal = ExecutionJournal::open_and_check_restart(&jpath).unwrap();
    journal
        .write_session_start("arcus", "test", "NVDA-USD", JournalNs(1))
        .unwrap();

    let ledger = default_live_exposure_ledger();
    let mut risk = PreTradeRiskPipeline::new(50_000.0).unwrap();
    let tick = Decimal::new(1, 2);
    let lot = Decimal::new(1, 2);

    // 1. Mid-`.await` cancellation MUST NOT drop armed ReleaseGuard and release exposure.
    let started = Arc::new(tokio::sync::Notify::new());
    let hang_backend = Arc::new(HangingSubmitBackend {
        started: Arc::clone(&started),
    });
    let mut hang_gw =
        LiveVenueGateway::http_only(VenueId::ARCUS, clock.clone(), hang_backend).unwrap();
    let j_hang = mk_journaled_intent(
        "cid-drop-mid-await",
        15,
        &ledger,
        &mut journal,
        &mut risk,
        &clock,
    );
    assert_eq!(ledger.reserved_lots(), SizeLots::new(15));
    {
        let fut = hang_gw.submit_journaled_intent_async(
            j_hang,
            PriceTicks::new(12_500),
            tick,
            lot,
            OmsTimeInForce::Gtt,
            true,
        );
        tokio::select! {
            _ = fut => panic!("hanging backend should never complete"),
            _ = started.notified() => {}
        }
    }
    assert_eq!(
        ledger.reserved_lots(),
        SizeLots::new(15),
        "dropping submit_journaled_intent_async mid-await must keep reserved exposure pinned"
    );
    hang_gw.shutdown().await;

    // 2. HTTP 408 / 425 / 499 map to RejectEffect::Unknown and retain reserved exposure.
    let ambig_backend = Arc::new(MockBackend::new(vec![
        RestOutcome::Rejected {
            status: 408,
            message: "request_timeout".into(),
        },
        RestOutcome::Rejected {
            status: 425,
            message: "too_early".into(),
        },
        RestOutcome::Rejected {
            status: 499,
            message: "client_closed_request".into(),
        },
    ]));
    let mut ambig_gw =
        LiveVenueGateway::http_only(VenueId::ARCUS, clock.clone(), ambig_backend).unwrap();
    let mut expected_reserved = 15_u64;
    for (idx, status) in [408_u16, 425, 499].into_iter().enumerate() {
        let j = mk_journaled_intent(
            &format!("cid-ambig-{status}-{idx}"),
            5,
            &ledger,
            &mut journal,
            &mut risk,
            &clock,
        );
        expected_reserved += 5;
        let (res, err) = ambig_gw
            .submit_journaled_intent_async(
                j,
                PriceTicks::new(12_500),
                tick,
                lot,
                OmsTimeInForce::Gtt,
                true,
            )
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            GatewayError::Rejected {
                effect: RejectEffect::Unknown,
                ..
            }
        ));
        assert_eq!(res.released_lots, SizeLots::ZERO);
        assert_eq!(ledger.reserved_lots(), SizeLots::new(expected_reserved));
    }
    ambig_gw.shutdown().await;
    drop(journal);
    let _ = std::fs::remove_dir_all(&dir);
}
