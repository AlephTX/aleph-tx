use super::*;

#[tokio::test]
async fn evidence_overflow_keeps_cancels_available_and_validates_market_recovery() {
    struct SnapshotBackend {
        outcomes: MockBackend,
        snapshots: Mutex<VecDeque<ReconcileSnapshot>>,
    }
    #[async_trait]
    impl LiveGatewayBackend for SnapshotBackend {
        async fn execute_http_op(&self, op: &LiveGatewayOp, trace: [u64; 7]) -> RestOutcome {
            self.outcomes.execute_http_op(op, trace).await
        }
        async fn reconcile_open_orders(
            &self,
            _: VenueMarketId,
        ) -> Result<ReconcileSnapshot, GatewayError> {
            self.snapshots
                .lock()
                .pop_front()
                .ok_or(GatewayError::UncertainTimeout)
        }
    }
    let clock = VirtualClock::from_ns(100, 1_000);
    let market = VenueMarketId(15);
    let other = VenueMarketId(16);
    let req = sample_req("new-quote", OmsSide::Buy);
    let resting = SimRestingOrder {
        client_id: "observed".into(),
        order_id: "resting".into(),
        market_id: market,
        side: OmsSide::Buy,
        price: req.price,
        original_qty: req.qty,
        filled_qty: Decimal::ZERO,
    };
    let good = ReconcileSnapshot {
        venue_id: VenueId::ARCUS,
        market_id: market,
        open_orders: vec![resting.clone()],
        observed_unix_ns: clock.now_unix_ns(),
        fill_watermark_unix_ns: clock.now_unix_ns(),
    };
    let mut snapshots = vec![
        ReconcileSnapshot {
            venue_id: VenueId::LIGHTER_CORE,
            ..good.clone()
        },
        ReconcileSnapshot {
            market_id: other,
            ..good.clone()
        },
        ReconcileSnapshot {
            open_orders: vec![SimRestingOrder {
                market_id: other,
                ..resting.clone()
            }],
            ..good.clone()
        },
        ReconcileSnapshot {
            observed_unix_ns: 0,
            fill_watermark_unix_ns: 0,
            ..good.clone()
        },
        ReconcileSnapshot {
            observed_unix_ns: 999,
            fill_watermark_unix_ns: 999,
            ..good.clone()
        },
        ReconcileSnapshot {
            observed_unix_ns: 1_001,
            ..good.clone()
        },
        ReconcileSnapshot {
            fill_watermark_unix_ns: 950,
            ..good.clone()
        },
        ReconcileSnapshot {
            fill_watermark_unix_ns: 1_001,
            ..good.clone()
        },
    ];
    let invalid = snapshots.len();
    snapshots.push(ReconcileSnapshot {
        open_orders: vec![],
        ..good.clone()
    });
    snapshots.push(good);
    let quote_ok = RestOutcome::Confirmed200 {
        body: json!({"order_id":"fresh","fills":[]}).to_string(),
    };
    let backend = Arc::new(SnapshotBackend {
        snapshots: Mutex::new(snapshots.into()),
        outcomes: MockBackend::new(vec![
            RestOutcome::Confirmed200 {
                body: json!({"order_id":"cancelled","venue_filled_qty":"0"}).to_string(),
            },
            quote_ok.clone(),
            quote_ok.clone(),
            quote_ok,
        ]),
    });
    let mut gw = LiveVenueGateway::http_only(VenueId::ARCUS, clock, backend).unwrap();
    gw.evidence_capacity = 1;
    gw.market_fill_watermarks.insert(market, 975);
    gw.open_orders.insert(
        "possibly-filled".into(),
        SimRestingOrder {
            client_id: "possibly-filled".into(),
            ..resting
        },
    );
    for tag in ["15/1/observed", "15/2/later"] {
        gw.remember(DualExecEvent::WsPostSent {
            written_at: std::time::Instant::now(),
            connection_epoch: 1,
            id: 1,
            client_id: Some(tag.into()),
            lane: PriorityLane::Lane1Normal,
            trace: [0; 7],
        });
    }
    assert!(gw.overflowed_markets.contains_key(&market));
    gw.cancel_order_async(market, "protective-cancel", Some("cancelled"))
        .await
        .unwrap();
    gw.submit_quote_async(&OrderSubmitRequest {
        reduce_only: true,
        client_id: "close".into(),
        ..req.clone()
    })
    .await
    .unwrap();
    for _ in 0..invalid {
        assert!(gw.submit_quote_async(&req).await.is_err());
        assert!(gw.overflowed_markets.contains_key(&market));
        assert!(gw.open_orders.contains_key("possibly-filled"));
    }
    assert_eq!(gw.submit_quote_async(&req).await.unwrap().order_id, "fresh");
    assert!(!gw.overflowed_markets.contains_key(&market));
    assert!(gw.open_orders.contains_key("possibly-filled"));
    assert!(!gw.open_orders.contains_key("observed"));
    gw.overflowed_markets.insert(market, 1000);
    assert_eq!(gw.submit_quote_async(&req).await.unwrap().order_id, "fresh");
    assert!(gw.open_orders.contains_key("observed"));
    assert!(gw.open_orders.contains_key("possibly-filled"));
    assert!(!gw.overflowed_markets.contains_key(&market));
    // The real direct-executor adapter has no private snapshot. It must fail even
    // when the local cache already contains orders from this market.
    gw.backend = Arc::new(DirectLegGatewayBackend);
    gw.overflowed_markets.insert(market, 1000);
    assert!(gw.reconcile_open_orders_async(market).await.is_err());
    assert!(gw.overflowed_markets.contains_key(&market));
}

#[tokio::test]
async fn delayed_http_notifications_only_retain_an_actual_deferred_request_once() {
    let mut gw = LiveVenueGateway::http_only(
        VenueId::ARCUS,
        SystemClock,
        Arc::new(MockBackend::new(vec![])),
    )
    .unwrap();
    gw.evidence_capacity = 1;
    let event = |tag: String| DualExecEvent::HttpOutcome {
        client_id: Some(tag),
        trace: [0; 7],
        outcome: RestOutcome::Confirmed200 { body: "{}".into() },
    };
    let deferred = "15/1/deferred";
    gw.deferred_tags.insert(deferred.into());
    for _ in 0..3 {
        gw.remember(event(deferred.into()));
    }
    for n in 2..25 {
        gw.remember(event(format!("15/{n}/already-returned")));
    }
    let retained = gw.take_reconciliation_events();
    assert_eq!(retained.len(), 1);
    assert!(
        matches!(&retained[0],DualExecEvent::HttpOutcome {client_id:Some(t),..} if t == deferred)
    );
    assert!(gw.overflowed_markets.is_empty());
}

#[tokio::test]
async fn synchronous_tagged_http_preserves_full_channel_for_async_results() {
    let clock = VirtualClock::new(1_800_000_000_000);
    let ok = RestOutcome::Confirmed200 { body: "{}".into() };
    let backend = Arc::new(MockBackend::new(vec![
        ok.clone(),
        ok.clone(),
        RestOutcome::RateLimited429 {
            reason: RateLimitReason::Ip,
            retry_after_ms: 50,
            message: "slow down".into(),
        },
        ok,
    ]));
    let mut cfg = DualExecConfig::new(TransportMode::HttpOnly);
    cfg.event_channel_capacity = 1;
    let mut gw = LiveVenueGateway::new(VenueId::ARCUS, clock.clone(), cfg, None, backend).unwrap();
    let transport = gw.transport.as_ref().unwrap();
    let op = |cid| LiveGatewayOp::SubmitQuote(sample_req(cid, OmsSide::Buy));
    transport.try_submit(op("async"), [0; 7]).unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        while gw.event_rx.is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    for cid in ["ok", "ip-limit", "blocked"] {
        let result = tokio::time::timeout(
            Duration::from_millis(250),
            transport.submit_tagged(op(cid), [0; 7], Some(format!("15/1/{cid}"))),
        )
        .await
        .expect("a synchronous result must not wait for the consumer of its duplicate")
        .unwrap();
        assert!(matches!(
            (cid, result),
            (
                "ok",
                DualDispatchOutcome::ExecutedHttp(RestOutcome::Confirmed200 { .. })
            ) | (
                "ip-limit",
                DualDispatchOutcome::ExecutedHttp(RestOutcome::RateLimited429 { .. })
            ) | ("blocked", DualDispatchOutcome::BlockedByIpCooldown { .. })
        ));
    }
    let cancel = LiveGatewayOp::CancelOrder {
        market_id: VenueMarketId(15),
        client_id: "deferred".into(),
        order_id: None,
    };
    assert!(matches!(
        transport
            .submit_tagged(cancel, [0; 7], Some("15/2/deferred".into()))
            .await
            .unwrap(),
        DualDispatchOutcome::DeferredByIpCooldown { .. }
    ));
    clock.advance_ms(60);
    assert!(
        matches!(gw.event_rx.recv().await, Some(DualExecEvent::HttpOutcome {client_id:Some(cid),..}) if cid=="async")
    );
    let result = tokio::time::timeout(Duration::from_secs(2), gw.event_rx.recv())
        .await
        .unwrap();
    assert!(
        matches!(result,Some(DualExecEvent::HttpOutcome {client_id:Some(tag),..}) if tag == "15/2/deferred")
    );
    assert!(gw.event_rx.is_empty());
}

#[tokio::test]
async fn upstream_transport_overflow_forces_reconcile_and_shutdown_with_deferred_full_channel_completes()
 {
    struct CountingReconcileBackend {
        outcomes: MockBackend,
        reconciles: std::sync::atomic::AtomicUsize,
        clock: VirtualClock,
    }
    #[async_trait]
    impl LiveGatewayBackend for CountingReconcileBackend {
        async fn execute_http_op(&self, op: &LiveGatewayOp, trace: [u64; 7]) -> RestOutcome {
            self.outcomes.execute_http_op(op, trace).await
        }
        async fn reconcile_open_orders(
            &self,
            market_id: VenueMarketId,
        ) -> Result<ReconcileSnapshot, GatewayError> {
            self.reconciles.fetch_add(1, Ordering::Relaxed);
            Ok(ReconcileSnapshot {
                venue_id: VenueId::ARCUS,
                market_id,
                observed_unix_ns: self.clock.now_unix_ns(),
                open_orders: vec![],
                fill_watermark_unix_ns: self.clock.now_unix_ns(),
            })
        }
    }

    let clock = VirtualClock::new(1_800_000_000_000);
    let backend = Arc::new(CountingReconcileBackend {
        outcomes: MockBackend::new(vec![
            RestOutcome::Confirmed200 {
                body: json!({
                    "order_id": "o1",
                    "fills": [{
                        "trade_id": "t1",
                        "fill_qty": "1",
                        "fill_price": "100",
                        "fee": "0",
                        // H4: venue clock 50ms ahead of local VirtualClock
                        "timestamp_ns": 1_800_000_000_050_000_000_u64
                    }]
                })
                .to_string(),
            },
            RestOutcome::Confirmed200 {
                body: json!({"order_id": "o2", "fills": []}).to_string(),
            },
            RestOutcome::RateLimited429 {
                reason: RateLimitReason::Ip,
                retry_after_ms: 5_000,
                message: "ip".into(),
            },
            RestOutcome::Confirmed200 {
                body: json!({"order_id": "async-ok", "fills": []}).to_string(),
            },
        ]),
        reconciles: std::sync::atomic::AtomicUsize::new(0),
        clock: clock.clone(),
    });
    let mut cfg = DualExecConfig::new(TransportMode::HttpOnly);
    cfg.event_channel_capacity = 1;
    let mut gw = LiveVenueGateway::new(
        VenueId::ARCUS,
        clock.clone(),
        cfg,
        None,
        Arc::clone(&backend) as Arc<dyn LiveGatewayBackend>,
    )
    .unwrap();
    // H4: first submit receives a +50ms ahead venue fill timestamp.
    gw.submit_quote_async(&sample_req("q1", OmsSide::Buy))
        .await
        .unwrap();
    // H1: latch upstream DualExecMetrics::event_overflow and verify next risk-increasing submit reconciles.
    gw.transport
        .as_ref()
        .unwrap()
        .metrics()
        .event_overflow
        .store(true, Ordering::Release);
    clock.advance_ms(1);
    gw.submit_quote_async(&sample_req("q2", OmsSide::Buy))
        .await
        .unwrap();
    assert_eq!(backend.reconciles.load(Ordering::Relaxed), 1);

    // Fill capacity-1 channel, trigger long IP 429 cooldown + deferred cancel, then shutdown.
    let err = gw
        .submit_quote_async(&sample_req("q3-429", OmsSide::Buy))
        .await
        .unwrap_err();
    assert!(matches!(err, GatewayError::RateLimited { .. }));
    let cancel_err = gw
        .cancel_order_async(VenueMarketId(15), "c-deferred", None)
        .await
        .unwrap_err();
    assert!(matches!(cancel_err, GatewayError::RateLimited { .. }));
    gw.transport
        .as_ref()
        .unwrap()
        .try_submit(
            LiveGatewayOp::SubmitQuote(sample_req("fill-ch", OmsSide::Buy)),
            [0; 7],
        )
        .ok();
    // P1-1: shutdown during an active 60s IP cooldown with deferred cancel + full channel
    // must abort the cooldown sleep immediately rather than waiting 60s.
    let elapsed = std::time::Instant::now();
    tokio::time::timeout(Duration::from_millis(500), gw.shutdown())
        .await
        .expect("gateway shutdown must interrupt IP cooldown promptly without deadlocking");
    assert!(elapsed.elapsed() < Duration::from_millis(500));
}

#[tokio::test]
async fn post_outcome_has_venue_ack_and_deferred_cancel_tag_clearance() {
    assert!(
        !PostOutcome::TransmissionFailed {
            message: "err".into()
        }
        .has_venue_ack()
    );
    assert!(
        !PostOutcome::Uncertain {
            status: Some(502),
            message: "bad".into()
        }
        .has_venue_ack()
    );
    assert!(
        !PostOutcome::Rejected {
            status: Some(500),
            code: None,
            message: "srv".into(),
            effect: RejectEffect::Unknown,
        }
        .has_venue_ack()
    );
    assert!(
        PostOutcome::Confirmed200 {
            order_id: None,
            client_id: None,
            status: "ok".into(),
        }
        .has_venue_ack()
    );

    // H3: when a deferred tagged cancel clears via CancelledLocally carrying its cancel tag,
    // deferred_tags removes that cancel tag and delivers the cancellation event once.
    let mut gw = LiveVenueGateway::http_only(
        VenueId::ARCUS,
        SystemClock,
        Arc::new(MockBackend::new(vec![])),
    )
    .unwrap();
    let cancel_tag = "15/9/cid-cancel";
    gw.deferred_tags.insert(cancel_tag.into());
    gw.remember(DualExecEvent::CancelledLocally {
        client_id: cancel_tag.into(),
        trace: [0; 7],
    });
    assert!(!gw.deferred_tags.contains(cancel_tag));
    let events = gw.take_reconciliation_events();
    assert!(matches!(
        events.front(),
        Some(DualExecEvent::CancelledLocally { client_id, .. }) if client_id == cancel_tag
    ));
}

#[tokio::test]
async fn worker_abort_reopens_each_reconciled_market_even_with_a_sticky_overflow() {
    let clock = VirtualClock::new(1_800_000_000_000);
    let (driver, _conns) = crate::transport::ws_exec::test_support::fake_driver();
    let ws = WsExecutionTransport::spawn_with_driver(
        WsExecutionConfig::new("ws://fake"),
        TestLiveWsCodec,
        driver,
    )
    .unwrap();
    let metrics = ws.0.submitter().metrics_arc();
    let mut gw = LiveVenueGateway::new(
        VenueId::ARCUS,
        clock.clone(),
        DualExecConfig::new(TransportMode::WsPreferred),
        Some(ws),
        Arc::new(MockBackend::new(vec![])),
    )
    .unwrap();

    let snapshot = |market_id| ReconcileSnapshot {
        venue_id: VenueId::ARCUS,
        market_id,
        open_orders: vec![],
        observed_unix_ns: clock.now_unix_ns(),
        fill_watermark_unix_ns: clock.now_unix_ns(),
    };
    let markets = [VenueMarketId(15), VenueMarketId(16)];
    metrics.event_overflow.store(true, Ordering::Release);
    metrics.events_dropped.store(1, Ordering::Release);
    gw.sync_transport_overflow();
    let prior = snapshot(markets[0]);
    for market in markets {
        gw.apply_snapshot(market, &snapshot(market)).unwrap();
        assert_eq!(gw.market_overflow_gap(market), None);
    }
    clock.advance_ms(1);
    metrics.worker_aborted.store(true, Ordering::Release);
    gw.sync_transport_overflow();
    assert!(gw.apply_snapshot(markets[0], &prior).is_err());
    for market in markets {
        assert_eq!(gw.market_overflow_gap(market), Some(clock.now_unix_ns()));
        gw.apply_snapshot(market, &snapshot(market)).unwrap();
        gw.sync_transport_overflow();
        assert_eq!(gw.market_overflow_gap(market), None);
    }
    assert_eq!(metrics.events_dropped.load(Ordering::Acquire), 1);
    gw.shutdown().await;
}
