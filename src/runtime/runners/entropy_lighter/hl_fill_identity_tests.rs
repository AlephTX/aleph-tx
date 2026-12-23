use super::*;

#[tokio::test]
async fn hl_partial_ioc_late_open_reconnect_and_cloid_collision() {
    use crate::exchanges::hyperliquid::{LocatedOrder, OpenOrder};
    use HyperliquidPrivateWsEvent as Event;
    let (tx, rx) = mpsc::channel(1);
    let ws = SharedHlPrivateWs::from_rx_for_test(rx, "io:NVDA");
    let fill = sample_fill(901, 5, "0xabcd", "0.4", "130", "0.01");
    let update = |epoch, oid, status: &str, ts| Event::OrderUpdate {
        connection_epoch: epoch,
        is_snapshot: false,
        orders: vec![LocatedOrder {
            order: OpenOrder {
                coin: fill.coin.clone(),
                side: fill.side.clone(),
                limit_px: fill.px.clone(),
                sz: if status == "open" { "1" } else { "0.6" }.into(),
                oid,
                timestamp: 1_700_000_000_000,
                cloid: Some("0xABCD".into()),
                original_size: Some("1".into()),
            },
            status: status.into(),
            status_timestamp: ts,
        }],
    };
    let deliver = async |event| {
        let observed = ws.notified();
        tokio::pin!(observed);
        observed.as_mut().enable();
        tx.send(event).await.unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(1), observed)
            .await
            .unwrap();
    };
    deliver(Event::Ready {
        connection_epoch: 1,
    })
    .await;
    deliver(Event::UserFills {
        connection_epoch: 1,
        is_snapshot: false,
        fills: vec![fill.clone()],
    })
    .await;
    // Fill stream may lead the order status stream.
    assert!(ws.fills_for("0xabcd", 902).is_empty());
    assert!(ws.fills_for("other", 901).is_empty());
    assert_eq!(ws.fills_for("0xabcd", 0).len(), 1);
    deliver(update(1, 901, "canceled", 100)).await;
    deliver(update(1, 901, "open", 101)).await;
    deliver(Event::StreamLost {
        connection_epoch: 1,
        reason: "synthetic gap".into(),
    })
    .await;
    assert!(!ws.is_ready());
    deliver(Event::Reconnected {
        connection_epoch: 2,
    })
    .await;
    deliver(Event::UserFills {
        connection_epoch: 2,
        is_snapshot: true,
        fills: vec![fill.clone()],
    })
    .await;
    let terminal = ws.lookup_order("0xabcd", 901).unwrap();
    assert_eq!(terminal.status, "canceled");
    assert_eq!(terminal.order.sz, "0.6");
    assert_eq!(ws.fills_for("0xabcd", 901).len(), 1);
    assert_eq!(
        ws.latest_fill_time_ms("0xabcd", Some(901), true, dec("0.4")),
        Some(fill.time)
    );
    // A known venue order id cannot borrow another order's terminal record.
    assert!(ws.lookup_order("0xabcd", 902).is_none());
    deliver(update(2, 902, "open", 102)).await;
    assert!(ws.lookup_order("0xabcd", 0).is_none());
    assert!(ws.lookup_order("0xabcd", 902).is_none());
    assert!(ws.fills_for("0xabcd", 902).is_empty());
    assert_eq!(
        ws.latest_fill_time_ms("0xabcd", None, true, dec("0.4")),
        None
    );
}

#[tokio::test]
async fn hl_cache_mixed_case_fills_and_cloid_none_binding_preservation() {
    use crate::exchanges::hyperliquid::{LocatedOrder, OpenOrder};
    use HyperliquidPrivateWsEvent as Event;
    let (tx, rx) = mpsc::channel(1);
    let ws = SharedHlPrivateWs::from_rx_for_test(rx, "io:NVDA");
    let deliver = async |event| {
        let observed = ws.notified();
        tokio::pin!(observed);
        observed.as_mut().enable();
        tx.send(event).await.unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(1), observed)
            .await
            .unwrap();
    };
    let order_event = |oid, cloid: Option<&str>, status: &str, ts| Event::OrderUpdate {
        connection_epoch: 1,
        is_snapshot: false,
        orders: vec![LocatedOrder {
            order: OpenOrder {
                coin: "io:NVDA".into(),
                side: "B".into(),
                limit_px: "130".into(),
                sz: "0.4".into(),
                oid,
                timestamp: 1_700_000_000_000,
                cloid: cloid.map(str::to_owned),
                original_size: Some("0.4".into()),
            },
            status: status.into(),
            status_timestamp: ts,
        }],
    };
    deliver(Event::Ready {
        connection_epoch: 1,
    })
    .await;
    // Mixed-case fill vs query must resolve consistently.
    let fill = sample_fill(901, 11, "0xabcd", "0.4", "130", "0.01");
    deliver(Event::UserFills {
        connection_epoch: 1,
        is_snapshot: false,
        fills: vec![fill.clone()],
    })
    .await;
    assert_eq!(ws.fills_for("0xABCD", 901).len(), 1);
    assert_eq!(ws.fills_for("0xABCD", 0).len(), 1);
    assert_eq!(
        ws.latest_fill_time_ms("0xABCD", Some(901), true, dec("0.4")),
        Some(fill.time)
    );
    assert_eq!(
        ws.latest_fill_time_ms("0xABCD", None, true, dec("0.4")),
        Some(fill.time)
    );
    // A newer OrderUpdate omitting cloid must NOT erase oid -> cloid binding.
    deliver(order_event(901, Some("0xABCD"), "open", 100)).await;
    deliver(order_event(901, None, "filled", 200)).await;
    assert!(ws.lookup_order("0xWRONG", 901).is_none());
    assert!(ws.fills_for("0xWRONG", 901).is_empty());
    assert_eq!(
        ws.lookup_order("0xabcd", 901).map(|o| o.status),
        Some("filled".into())
    );
    // Reusing the same cloid across distinct oids in different cases must fail closed.
    let collision_fill = sample_fill(902, 12, "0xABCD", "0.4", "130", "0.01");
    deliver(Event::UserFills {
        connection_epoch: 1,
        is_snapshot: false,
        fills: vec![collision_fill],
    })
    .await;
    assert!(ws.fills_for("0xabcd", 901).is_empty());
    assert!(ws.fills_for("0xABCD", 902).is_empty());
    assert_eq!(
        ws.latest_fill_time_ms("0xabcd", Some(901), true, dec("0.4")),
        None
    );
    // Conflicting non-None cloids on the same oid must fail closed for all queries.
    deliver(order_event(905, Some("0x1111"), "open", 300)).await;
    deliver(order_event(905, Some("0x2222"), "filled", 400)).await;
    assert!(ws.lookup_order("0x1111", 905).is_none());
    assert!(ws.lookup_order("0x2222", 905).is_none());
    assert!(ws.lookup_order("0x3333", 905).is_none());
    // Terminal order arriving with cloid: None followed by late open with cloid: Some
    // must backfill the oid -> cloid binding and preserve the terminal status.
    deliver(order_event(906, None, "filled", 500)).await;
    deliver(order_event(906, Some("0xFACE"), "open", 450)).await;
    assert!(ws.lookup_order("0xWRONG", 906).is_none());
    assert_eq!(
        ws.lookup_order("0xface", 906).map(|o| o.status),
        Some("filled".into())
    );
    assert_eq!(
        ws.lookup_order("0xFACE", 0).map(|o| o.status),
        Some("filled".into())
    );
}

#[tokio::test]
async fn shutdown_lighter_fills_require_exact_account_side_order_and_batch() {
    use crate::exchanges::lighter::private_ws::LighterWsFill;

    let make_fill = |tid: i64, coi: i64, tx_hash: Option<&str>| LighterWsFill {
        trade_id: tid,
        tx_hash: tx_hash.map(str::to_owned),
        trade_type: None,
        market_id: 37,
        size: dec("0.5"),
        price: dec("100"),
        usd_amount: None,
        ask_id: 1,
        bid_id: 1000 + coi,
        ask_account_id: Some(9),
        bid_account_id: Some(8),
        ask_client_id: Some(1),
        bid_client_id: Some(coi),
        is_maker_ask: true,
        block_height: None,
        timestamp: 1_700_000_005_000,
        taker_fee: Some(100),
        maker_fee: None,
        transaction_time: Some(1_700_000_005_000),
    };

    let dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
    let sink = open_test_telemetry(&dir);

    let s1 = ShutdownSettledLighterFill {
        client_id: "c-hash".to_owned(),
        coi: 701,
        is_buy: true,
        filled_qty: dec("0.5"),
    };
    record_shutdown_lighter_ws_fills(&sink, &s1, &[make_fill(71, 701, Some("tx-shutdown-1"))]);

    let s2 = ShutdownSettledLighterFill {
        client_id: "c-coi".to_owned(),
        coi: 702,
        is_buy: true,
        filled_qty: dec("0.5"),
    };
    record_shutdown_lighter_ws_fills(&sink, &s2, &[make_fill(72, 702, None)]);

    // One resting order can match multiple transaction hashes.
    let s3 = ShutdownSettledLighterFill {
        client_id: "c-bad".to_owned(),
        coi: 703,
        is_buy: true,
        filled_qty: dec("1.0"),
    };
    let first = make_fill(73, 703, Some("tx-1"));
    let mut second = make_fill(74, 703, Some("tx-2"));
    second.transaction_time = None;
    let mut foreign = first.clone();
    foreign.bid_account_id = Some(22);
    assert!(!record_shutdown_lighter_ws_fills(
        &sink,
        &s3,
        &[foreign, second.clone()]
    ));
    let mut wrong_order = first.clone();
    wrong_order.bid_id += 1;
    assert!(!record_shutdown_lighter_ws_fills(
        &sink,
        &s3,
        &[wrong_order, second.clone()]
    ));
    let mut role_conflict = first.clone();
    role_conflict.is_maker_ask = !role_conflict.is_maker_ask;
    assert!(!record_shutdown_lighter_ws_fills(
        &sink,
        &s3,
        &[first.clone(), role_conflict, second.clone()]
    ));
    assert!(record_shutdown_lighter_ws_fills(
        &sink,
        &s3,
        &[first, second]
    ));

    sink.stopped().await;
    let rows = read_basis_fills(&dir);
    assert_eq!(rows.len(), 4);
    assert_eq!(rows[0]["evidence_source"], "lighter_ws_fills");
    assert_eq!(rows[0]["order_id"], "1701");
    assert_eq!(rows[0]["fee_source"], "rate_derived");
    assert_eq!(rows[1]["order_id"], "1702");
    assert!(
        rows[2..]
            .iter()
            .all(|r| r["order_id"] == "1703" && r["order_id_source"] == "venue_order_index")
    );
    assert!(
        rows[2..]
            .iter()
            .all(|r| r["exchange_ts_ms"] == 1_700_000_005_000_u64)
    );
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn private_ws_preserves_distinct_order_legs_and_refuses_conflicting_duplicates() {
    let dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
    let sink = open_test_telemetry(&dir);
    let (tx, rx) = mpsc::channel(1);
    let ws = SharedHlPrivateWs::from_rx_for_test(rx, "io:NVDA");
    let first = sample_fill(901, 5, "buy", "1", "130", "0.01");
    let mut sell = sample_fill(902, 5, "sell", "1", "130", "0.03");
    sell.side = "A".into();
    let disputed = sample_fill(903, 9, "disputed", "1", "130", "0.01");
    let mut conflicting = disputed.clone();
    conflicting.fee = "0.02".into();
    let observed = ws.notified();
    tokio::pin!(observed);
    observed.as_mut().enable();
    tx.send(HyperliquidPrivateWsEvent::UserFills {
        connection_epoch: 1,
        is_snapshot: false,
        fills: vec![first.clone(), first, sell, disputed, conflicting],
    })
    .await
    .unwrap();
    observed.await;
    assert!(record_or_enqueue_hl_fills(
        &sink,
        Some(&ws),
        "io:NVDA",
        901,
        "buy",
        true,
        Decimal::ONE,
        1000
    ));
    assert!(record_or_enqueue_hl_fills(
        &sink,
        Some(&ws),
        "io:NVDA",
        902,
        "sell",
        false,
        Decimal::ONE,
        1000
    ));
    assert!(!record_or_enqueue_hl_fills(
        &sink,
        Some(&ws),
        "io:NVDA",
        903,
        "disputed",
        true,
        Decimal::ONE,
        1000
    ));
    assert_eq!(sink.pending_hl_fill_count(), 1);
    sink.stopped().await;
    let rows = read_basis_fills(&dir);
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["trade_id"], rows[1]["trade_id"]);
    assert_ne!(rows[0]["order_id"], rows[1]["order_id"]);
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn rest_pagination_recovers_owned_split_order_across_a_full_boundary() {
    let dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
    let sink = open_test_telemetry(&dir);
    let wire = |oid: u64, tid: u64, time: u64, size: &str| {
        serde_json::json!({
            "coin":"io:NVDA","oid":oid,"tid":tid,"time":time,"sz":size,"px":"120",
            "side":"B","fee":"0.03","feeToken":"USDC"
        })
    };
    let mut page: Vec<_> = (0..499).map(|i| wire(888, i, 10_000 + i, "1")).collect();
    let first = wire(901, 79, 11_000, "0.4");
    page.push(first.clone());
    let (url, hits) = spawn_sequenced_user_fills_server(
        vec![
            serde_json::to_string(&page).unwrap(),
            serde_json::json!([first, wire(901, 80, 11_001, "0.6")]).to_string(),
        ],
        Duration::ZERO,
    )
    .await;
    let info = HyperliquidInfo::new(HlNetwork::Mainnet)
        .unwrap()
        .with_test_url(url);
    assert!(!record_or_enqueue_hl_fills(
        &sink,
        None,
        "io:NVDA",
        901,
        "local",
        true,
        Decimal::ONE,
        20_000
    ));
    let pending = sink.pending_hl_fills_snapshot();
    let scoped = fetch_pending_hl_fills(
        &info,
        "0xabcdef0123456789abcdef0123456789abcdef01",
        10_000,
        &pending,
    )
    .await
    .unwrap();
    assert_eq!(hits.load(Ordering::SeqCst), 2);
    assert_eq!(scoped.len(), 3);
    assert_eq!(
        apply_rest_fills_to_pending(&sink, None, &scoped, &pending),
        1
    );
    sink.stopped().await;
    let rows = read_basis_fills(&dir);
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["order_id"], "901");
    assert_eq!(rows[1]["trade_id"], "80");
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn late_lighter_fill_after_rest_terminal_preserves_normal_ws_delivery_and_retries() {
    use crate::exchanges::lighter::{
        private_ws::LighterPrivateWsEvent, trading::LighterDomain, ws_session::LighterWsSession,
    };
    let dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
    let sink = open_test_telemetry(&dir);
    let (private_tx, private_rx) = mpsc::channel(4);
    let (_exec_tx, exec_rx) = mpsc::channel(4);
    let ws = Arc::new(tokio::sync::Mutex::new(LighterWsSession::from_parts(
        LighterDomain::CoreMainnet,
        8,
        37,
        None,
        private_rx,
        None,
        exec_rx,
        Arc::default(),
    )));
    let settled =
        |coi| record_or_enqueue_lighter_fill(&sink, "hedge", coi, true, Decimal::ONE, &[], 10_000);
    settled(701);
    let fill = serde_json::from_value(serde_json::json!({
        "trade_id":70,"market_id":37,"size":"1","price":"120","ask_id":9,"bid_id":800,
        "ask_account_id":9,"bid_account_id":8,"ask_client_id":1,"bid_client_id":701,
        "is_maker_ask":true,"timestamp":1700000000000_u64
    }))
    .unwrap();
    private_tx
        .send(LighterPrivateWsEvent::Fills {
            domain: LighterDomain::CoreMainnet,
            channel: "account_all_trades/8".into(),
            is_snapshot: false,
            fills: vec![fill],
            high_water_block_height: None,
            transaction_time: None,
        })
        .await
        .unwrap();
    let guard = ws.lock().await;
    flush_one_lighter_fill(&sink, Some(&ws), 10_000, false); // busy consumer lock
    drop(guard);
    flush_one_lighter_fill(&sink, Some(&ws), 10_250, false); // no consumer has drained yet
    assert_eq!(sink.pending_lighter.lock().len(), 1);
    assert_eq!(ws.lock().await.drain_events(10_251).new_fills.len(), 1);
    flush_one_lighter_fill(&sink, Some(&ws), 10_500, false);
    assert_eq!(sink.pending_lighter.lock().len(), 0);
    settled(702);
    drain_pending_lighter_fills(&sink, None, 10_501).await;
    sink.stopped().await;
    let rows = read_basis_fills(&dir);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["order_id"], "800");
    let file = std::fs::read_dir(&dir)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let raw = std::fs::read_to_string(file).unwrap();
    let stopped: serde_json::Value = serde_json::from_str(raw.lines().last().unwrap()).unwrap();
    assert_eq!(stopped["lighter_fill_gaps"]["pending_orders"], 1);
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn real_hl_frames_invalidate_conflicts_before_markout_and_recover_from_rest() {
    use crate::exchanges::hyperliquid::private_ws::{
        HyperliquidPrivateChannel, HyperliquidPrivateWs, HyperliquidPrivateWsConfig,
    };
    use futures::{SinkExt, StreamExt};
    use serde_json::{Value, json};
    use tokio_tungstenite::{accept_async, tungstenite::Message};

    let account = "0xabcdef0123456789abcdef0123456789abcdef01";
    let original = json!({"coin":"io:NVDA","oid":901,"tid":7,"time":1700000000000_u64,"side":"B","sz":"1.0","px":"120.00","fee":"-0.010","feeToken":"USDC","closedPnl":"0.0","cloid":"first"});
    let mut sell = original.clone();
    sell["oid"] = json!(902);
    sell["side"] = json!("A");
    sell["cloid"] = json!("self-sell");
    let mut equal = original.clone();
    equal["sz"] = json!("1.000");
    equal["px"] = json!("1.2e2");
    equal["fee"] = json!("-0.01");
    equal["closedPnl"] = json!("0.000");
    let mut bad = original.clone();
    bad["fee"] = json!("0.10");
    bad["time"] = json!(1700000099999_u64);
    let mut same_frame = original.clone();
    same_frame["oid"] = json!(903);
    same_frame["cloid"] = json!("same-frame");
    let mut bad_same_frame = same_frame.clone();
    bad_same_frame["coin"] = json!("xyz:NVDA");
    let raw = |snapshot: bool, fills: Vec<Value>| {
        json!({"channel":"userFills","data":{"user":account,"isSnapshot":snapshot,"fills":fills}})
            .to_string()
    };

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut config = HyperliquidPrivateWsConfig::new(
        format!("ws://{}", listener.local_addr().unwrap()),
        account,
    )
    .unwrap();
    config = config.with_coin_prefix("io:").unwrap();
    config.channels = vec![HyperliquidPrivateChannel::UserFills];
    config.auto_reconnect = false;
    let frames = [
        raw(false, vec![original.clone(), sell]),
        raw(true, vec![equal]),
        raw(true, vec![bad.clone(), same_frame, bad_same_frame]),
        raw(true, vec![bad]),
    ];
    let server = tokio::spawn(async move {
        let mut ws = accept_async(listener.accept().await.unwrap().0)
            .await
            .unwrap();
        let request = ws.next().await.unwrap().unwrap().into_text().unwrap();
        let sub: Value = serde_json::from_str(&request).unwrap();
        ws.send(Message::Text(
            json!({"channel":"subscriptionResponse","data":sub})
                .to_string()
                .into(),
        ))
        .await
        .unwrap();
        for frame in frames {
            ws.send(Message::Text(frame.into())).await.unwrap();
        }
        while let Some(Ok(frame)) = ws.next().await {
            if frame.is_close() {
                break;
            }
        }
    });
    let (client, mut rx) = HyperliquidPrivateWs::spawn(config).unwrap();
    let next = async |rx: &mut mpsc::Receiver<HyperliquidPrivateWsEvent>| {
        tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .unwrap()
            .unwrap()
    };
    assert!(matches!(
        next(&mut rx).await,
        HyperliquidPrivateWsEvent::Ready { .. }
    ));
    let (cache_tx, cache_rx) = mpsc::channel(8);
    let ws = SharedHlPrivateWs::from_rx_for_test(cache_rx, "io:NVDA");
    let apply = async |event| {
        let updated = ws.notified();
        tokio::pin!(updated);
        updated.as_mut().enable();
        cache_tx.send(event).await.unwrap();
        tokio::time::timeout(Duration::from_secs(2), updated)
            .await
            .unwrap();
    };
    let fresh = next(&mut rx).await;
    assert!(matches!(&fresh,HyperliquidPrivateWsEvent::UserFills{fills,..} if fills.len()==2));
    apply(fresh).await;
    assert_eq!(
        ws.latest_fill_time_ms("first", Some(901), true, Decimal::ONE),
        Some(1700000000000)
    );
    assert_eq!(ws.fills_for("self-sell", 902).len(), 1);

    let equal_snapshot = next(&mut rx).await;
    assert!(
        matches!(&equal_snapshot,HyperliquidPrivateWsEvent::UserFills{is_snapshot:true,fills,..} if fills.is_empty())
    );
    apply(equal_snapshot).await;
    let warning = next(&mut rx).await;
    assert!(
        matches!(&warning,HyperliquidPrivateWsEvent::FillConflicts{order_ids} if order_ids==&[901,903])
    );
    apply(warning).await;
    for _ in 0..2 {
        // Conflicting and repeated snapshots keep their envelope, without executions.
        let snapshot = next(&mut rx).await;
        assert!(
            matches!(&snapshot,HyperliquidPrivateWsEvent::UserFills{is_snapshot:true,fills,..} if fills.is_empty())
        );
        apply(snapshot).await;
    }
    assert!(ws.fills_for("first", 901).is_empty());
    assert_eq!(
        ws.latest_fill_time_ms("first", None, true, Decimal::ONE),
        None
    );
    assert_eq!(
        ws.latest_fill_time_ms("first", Some(901), true, Decimal::ONE),
        None
    );
    assert_eq!(
        ws.latest_fill_time_ms("same-frame", Some(903), true, Decimal::ONE),
        None
    );
    assert_eq!(
        ws.latest_fill_time_ms("self-sell", Some(902), false, Decimal::ONE),
        Some(1700000000000)
    );

    let dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
    let sink = open_test_telemetry(&dir);
    assert!(!record_or_enqueue_hl_fills(
        &sink,
        Some(&ws),
        "io:NVDA",
        901,
        "first",
        true,
        Decimal::ONE,
        1000
    ));
    let (url, hits) = spawn_user_fills_mock_server(json!([original]).to_string()).await;
    let info = HyperliquidInfo::new(HlNetwork::Mainnet)
        .unwrap()
        .with_test_url(url);
    drain_pending_hl_fills_inner(
        &sink,
        Some(&ws),
        &info,
        account,
        1001,
        Duration::ZERO,
        Duration::from_secs(1),
        &mut AsyncHlRestFillPoller::default(),
    )
    .await;
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    assert_eq!(sink.pending_hl_fill_count(), 0);
    sink.stopped().await;
    let rows = read_basis_fills(&dir);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["fee_amount"], "-0.01");
    assert_eq!(rows[0]["exchange_ts_ms"], 1700000000000_u64);
    client.shutdown().await;
    server.await.unwrap();
    std::fs::remove_dir_all(dir).unwrap();
}
