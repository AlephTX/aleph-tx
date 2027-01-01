use super::super::LiveVenuePort;
use super::*;
use serde_json::{Value, json};
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;

async fn mock_status_exchange(
    handler: impl Fn(&str, Value) -> (&'static str, Value) + Send + Sync + 'static,
) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let handler = Arc::new(handler);
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let mut reader = BufReader::new(stream);
            let mut req_line = String::new();
            if reader.read_line(&mut req_line).await.unwrap() == 0 {
                continue;
            }
            let path = req_line
                .split_whitespace()
                .nth(1)
                .unwrap_or("/")
                .split('?')
                .next()
                .unwrap_or("/");
            let mut content_len = 0usize;
            loop {
                let mut header = String::new();
                reader.read_line(&mut header).await.unwrap();
                if header.trim().is_empty() {
                    break;
                }
                if let Some((k, v)) = header.split_once(':')
                    && k.eq_ignore_ascii_case("content-length")
                {
                    content_len = v.trim().parse().unwrap_or(0);
                }
            }
            let mut body = vec![0u8; content_len];
            if content_len > 0 {
                reader.read_exact(&mut body).await.unwrap();
            }
            let data = if body.is_empty() {
                Value::Null
            } else {
                serde_json::from_slice(&body).unwrap_or(Value::Null)
            };
            let (status_line, payload) = handler(path, data);
            let reply = payload.to_string();
            let response = format!(
                "HTTP/1.1 {status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                reply.len()
            );
            reader
                .get_mut()
                .write_all(response.as_bytes())
                .await
                .unwrap();
        }
    });
    url
}

fn live_arcus_port(address: &str, url: String) -> ArcusLivePort {
    let signer = ArcusSigner::new(SigningKey::from_bytes(&[11; 32]), address, 1).unwrap();
    ArcusLivePort {
        spec: serde_json::from_value(json!({
            "venue": "arcus", "market": "TEST-USD", "maker_fee_bps": 0, "taker_fee_bps": 2.25
        }))
        .unwrap(),
        info: ArcusInfo::new(ArcusNetwork::Testnet)
            .unwrap()
            .with_test_url(url.clone()),
        trading: Some(Arc::new(
            ArcusTrading::new(ArcusNetwork::Testnet, signer)
                .unwrap()
                .with_test_url(url),
        )),
        account: ArcusAccount::new(address, 1).unwrap(),
        cache_key: (address.to_owned(), 1),
        market: serde_json::from_value(json!({
            "marketId": 53, "marketDisplayName": "TEST-USD", "status": "ONLINE",
            "type": "PERPETUAL", "baseAsset": "TEST", "quoteAsset": "USD",
            "tickSize": "0.01", "stepSize": "0.01", "minOrderSize": "0.01",
            "maxOrderSize": "10", "minOrderNotional": "1"
        }))
        .unwrap(),
        shm: None,
        max_shm_age_ms: 0,
        conflicts: Default::default(),
        passive_witness: None,
        meta: super::super::meta::VenueMetaHandle::empty("TEST-USD", "arcus"),
        last_submit_ack_rtt_ms: std::sync::atomic::AtomicU64::new(u64::MAX),
    }
}

fn fill_json(trade_id: &str, order_id: &str, side: &str, size: &str, price: &str) -> Value {
    json!({
        "tradeId": trade_id,
        "orderId": order_id,
        "clientId": "pb-vwap-1",
        "marketId": 53,
        "side": side,
        "size": size,
        "price": price,
        "fee": "0.001",
        "role": "taker",
        "createdAt": 1_800_000_000_000_000_u64
    })
}

#[tokio::test]
async fn arcus_submit_resolves_lagged_multi_fill_vwap_across_backoff() {
    let address = format!("0x{}", "a1".repeat(20));
    let fills_calls = Arc::new(AtomicUsize::new(0));
    let url = mock_status_exchange({
        let fills_calls = fills_calls.clone();
        move |path, _| match path {
            "/v1/placeOrder" => (
                "200 OK",
                json!({"status": "accepted", "orderId": "oid-lag-1", "clientId": "pb-vwap-1"}),
            ),
            "/v1/order/oid-lag-1" => (
                "200 OK",
                json!({
                    "orderId": "oid-lag-1", "clientId": "pb-vwap-1", "marketId": 53,
                    "side": "BUY", "status": "FILLED", "price": "105.00",
                    "originalSize": "0.08", "remainingSize": "0.00",
                    "updatedAt": 1_800_000_000_000_000_u64
                }),
            ),
            "/v1/fills" => {
                let n = fills_calls.fetch_add(1, Ordering::SeqCst);
                let rows = match n {
                    0 => vec![],
                    1 => vec![fill_json("t1", "oid-lag-1", "BUY", "0.05", "100.00")],
                    _ => vec![
                        fill_json("t1", "oid-lag-1", "BUY", "0.05", "100.00"),
                        fill_json("t2", "oid-lag-1", "BUY", "0.03", "104.00"),
                    ],
                };
                ("200 OK", json!({"fills": rows}))
            }
            _ => ("404 Not Found", Value::Null),
        }
    })
    .await;

    let port = LiveVenuePort::Arcus(live_arcus_port(&address, url));
    let req = VenueOrderReq {
        client_order_id: "pb-vwap-1".to_owned(),
        is_buy: true,
        qty: Decimal::new(8, 2),
        limit_price: Decimal::new(10500, 2),
        tif: OrderTimeInForce::Ioc,
        reduce_only: true,
    };
    let res = port
        .submit_with_journal(&req, &mut |_, _| Ok(()))
        .await
        .unwrap();
    assert_eq!(res.status, VenueOrderStatus::Filled);
    assert_eq!(res.filled_qty, Decimal::new(8, 2));
    // (0.05 * 100 + 0.03 * 104) / 0.08 = 8.12 / 0.08 = 101.5 (never limit price 105.00).
    assert_eq!(res.avg_fill_price, Some(Decimal::new(1015, 1)));
    assert_eq!(fills_calls.load(Ordering::SeqCst), 3);
}

#[tokio::test]
async fn arcus_query_order_terminal_recovers_after_transient_500_and_empty_fills() {
    let address = format!("0x{}", "b2".repeat(20));
    let fills_calls = Arc::new(AtomicUsize::new(0));
    let url = mock_status_exchange({
        let fills_calls = fills_calls.clone();
        move |path, _| match path {
            "/v1/order/oid-term-1" => (
                "200 OK",
                json!({
                    "orderId": "oid-term-1", "clientId": "pb-vwap-1", "marketId": 53,
                    "side": "SELL", "status": "FILLED", "price": "142.69",
                    "originalSize": "0.13", "remainingSize": "0.00",
                    "updatedAt": 1_800_000_000_000_000_u64
                }),
            ),
            "/v1/fills" => match fills_calls.fetch_add(1, Ordering::SeqCst) {
                0 => (
                    "500 Internal Server Error",
                    json!({"error": "indexer busy"}),
                ),
                1 => ("200 OK", json!({"fills": []})),
                _ => (
                    "200 OK",
                    json!({"fills": [fill_json("t9", "oid-term-1", "SELL", "0.13", "143.10")]}),
                ),
            },
            _ => ("404 Not Found", Value::Null),
        }
    })
    .await;

    let port = LiveVenuePort::Arcus(live_arcus_port(&address, url));
    let term = port
        .query_order_terminal("pb-vwap-1", Some("oid-term-1"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(term.status, VenueOrderStatus::Filled);
    assert_eq!(term.avg_fill_price, Some(Decimal::new(14310, 2)));
    assert_eq!(fills_calls.load(Ordering::SeqCst), 3);
}

#[tokio::test]
async fn arcus_vwap_stops_immediately_on_429_and_corrupt_fills_and_fails_closed_on_exhaustion() {
    let address = format!("0x{}", "c3".repeat(20));

    // Case 1: HTTP 429 must never retry.
    let rl_calls = Arc::new(AtomicUsize::new(0));
    let rl_url = mock_status_exchange({
        let rl_calls = rl_calls.clone();
        move |path, _| match path {
            "/v1/fills" => {
                rl_calls.fetch_add(1, Ordering::SeqCst);
                ("429 Too Many Requests", json!({"error": "rate_limited"}))
            }
            _ => ("404 Not Found", Value::Null),
        }
    })
    .await;
    let rl_port = live_arcus_port(&address, rl_url);
    assert_eq!(
        vwap::resolve_fill_vwap_with_backoff(
            &rl_port.info,
            &rl_port.account,
            rl_port.market.market_id,
            "oid-rl",
            Decimal::new(8, 2),
            &[0, 1, 1, 1],
            Duration::from_secs(2),
        )
        .await,
        None
    );
    assert_eq!(rl_calls.load(Ordering::SeqCst), 1);

    // Case 2: HTTP 400 client error must stop immediately without retry.
    let c400_calls = Arc::new(AtomicUsize::new(0));
    let c400_url = mock_status_exchange({
        let c400_calls = c400_calls.clone();
        move |path, _| match path {
            "/v1/fills" => {
                c400_calls.fetch_add(1, Ordering::SeqCst);
                ("400 Bad Request", json!({"error": "bad_request"}))
            }
            _ => ("404 Not Found", Value::Null),
        }
    })
    .await;
    let c400_port = live_arcus_port(&address, c400_url);
    assert_eq!(
        vwap::resolve_fill_vwap_with_backoff(
            &c400_port.info,
            &c400_port.account,
            c400_port.market.market_id,
            "oid-400",
            Decimal::new(8, 2),
            &[0, 1, 1, 1],
            Duration::from_secs(2),
        )
        .await,
        None
    );
    assert_eq!(c400_calls.load(Ordering::SeqCst), 1);

    // Case 3: HTTP 408 Request Timeout is retryable and recovers on next attempt.
    let c408_calls = Arc::new(AtomicUsize::new(0));
    let c408_url = mock_status_exchange({
        let c408_calls = c408_calls.clone();
        move |path, _| match path {
            "/v1/fills" => match c408_calls.fetch_add(1, Ordering::SeqCst) {
                0 => ("408 Request Timeout", json!({"error": "timeout"})),
                _ => (
                    "200 OK",
                    json!({"fills": [fill_json("t408", "oid-408", "BUY", "0.08", "102.25")]}),
                ),
            },
            _ => ("404 Not Found", Value::Null),
        }
    })
    .await;
    let c408_port = live_arcus_port(&address, c408_url);
    assert_eq!(
        vwap::resolve_fill_vwap_with_backoff(
            &c408_port.info,
            &c408_port.account,
            c408_port.market.market_id,
            "oid-408",
            Decimal::new(8, 2),
            &[0, 1, 1, 1],
            Duration::from_secs(2),
        )
        .await,
        Some(Decimal::new(10225, 2))
    );
    assert_eq!(c408_calls.load(Ordering::SeqCst), 2);

    // Case 4: Conflicting duplicate tradeId must stop immediately without retry.
    let bad_calls = Arc::new(AtomicUsize::new(0));
    let bad_url = mock_status_exchange({
        let bad_calls = bad_calls.clone();
        move |path, _| match path {
            "/v1/fills" => {
                bad_calls.fetch_add(1, Ordering::SeqCst);
                (
                    "200 OK",
                    json!({"fills": [
                        fill_json("dup", "oid-bad", "BUY", "0.04", "100.00"),
                        fill_json("dup", "oid-bad", "BUY", "0.04", "101.00")
                    ]}),
                )
            }
            _ => ("404 Not Found", Value::Null),
        }
    })
    .await;
    let bad_port = live_arcus_port(&address, bad_url);
    assert_eq!(
        vwap::resolve_fill_vwap_with_backoff(
            &bad_port.info,
            &bad_port.account,
            bad_port.market.market_id,
            "oid-bad",
            Decimal::new(8, 2),
            &[0, 1, 1, 1],
            Duration::from_secs(2),
        )
        .await,
        None
    );
    assert_eq!(bad_calls.load(Ordering::SeqCst), 1);

    // Case 5: Overfill (sum > expected) must stop immediately without retry.
    let over_calls = Arc::new(AtomicUsize::new(0));
    let over_url = mock_status_exchange({
        let over_calls = over_calls.clone();
        move |path, _| match path {
            "/v1/fills" => {
                over_calls.fetch_add(1, Ordering::SeqCst);
                (
                    "200 OK",
                    json!({"fills": [fill_json("o1", "oid-over", "BUY", "0.10", "100.00")]}),
                )
            }
            _ => ("404 Not Found", Value::Null),
        }
    })
    .await;
    let over_port = live_arcus_port(&address, over_url);
    assert_eq!(
        vwap::resolve_fill_vwap_with_backoff(
            &over_port.info,
            &over_port.account,
            over_port.market.market_id,
            "oid-over",
            Decimal::new(8, 2),
            &[0, 1, 1, 1],
            Duration::from_secs(2),
        )
        .await,
        None
    );
    assert_eq!(over_calls.load(Ordering::SeqCst), 1);

    // Case 6: Persistently empty fills exhausts exact backoff schedule and fails closed.
    let miss_calls = Arc::new(AtomicUsize::new(0));
    let miss_url = mock_status_exchange({
        let miss_calls = miss_calls.clone();
        move |path, _| match path {
            "/v1/fills" => {
                miss_calls.fetch_add(1, Ordering::SeqCst);
                ("200 OK", json!({"fills": []}))
            }
            _ => ("404 Not Found", Value::Null),
        }
    })
    .await;
    let miss_port = live_arcus_port(&address, miss_url);
    assert_eq!(
        vwap::resolve_fill_vwap_with_backoff(
            &miss_port.info,
            &miss_port.account,
            miss_port.market.market_id,
            "oid-miss",
            Decimal::new(8, 2),
            &[0, 1, 1, 1],
            Duration::from_secs(2),
        )
        .await,
        None
    );
    assert_eq!(miss_calls.load(Ordering::SeqCst), 4);
}

#[tokio::test]
async fn arcus_vwap_enforces_wall_clock_budget_when_fills_endpoint_stalls() {
    let address = format!("0x{}", "d4".repeat(20));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let accepted = Arc::new(AtomicUsize::new(0));
    let accepted_bg = accepted.clone();
    let server = tokio::spawn(async move {
        if let Ok((_stream, _)) = listener.accept().await {
            accepted_bg.fetch_add(1, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_secs(5)).await;
        }
    });

    let port = live_arcus_port(&address, url);
    let started = std::time::Instant::now();
    let res = vwap::resolve_fill_vwap_with_backoff(
        &port.info,
        &port.account,
        port.market.market_id,
        "oid-hang",
        Decimal::new(8, 2),
        &[0, 10, 20, 40],
        Duration::from_millis(80),
    )
    .await;
    assert_eq!(res, None);
    assert!(
        started.elapsed() < Duration::from_millis(500),
        "stalled /v1/fills must fail closed within wall-clock budget, elapsed={:?}",
        started.elapsed()
    );
    assert_eq!(accepted.load(Ordering::SeqCst), 1);
    server.abort();
}

#[tokio::test]
async fn arcus_vwap_requires_consistent_evidence_across_lagged_snapshots() {
    // Later snapshots may reorder or duplicate identical rows, but must not mutate prior prices,
    // sizes, or sides, nor silently drop an already observed tradeId to reach filled_qty.
    let address = format!("0x{}", "e5".repeat(20));
    for (case, late, expected) in [
        (
            "consistent",
            vec![
                fill_json("b", "oid-cross", "BUY", "0.03", "104.00"),
                fill_json("a", "oid-cross", "BUY", "0.05", "100.00"),
                fill_json("a", "oid-cross", "BUY", "0.05", "100.00"),
                fill_json("other", "other-order", "SELL", "0.90", "800.00"),
            ],
            Some(Decimal::new(1015, 1)),
        ),
        (
            "price_changed",
            vec![
                fill_json("a", "oid-cross", "BUY", "0.05", "200.00"),
                fill_json("b", "oid-cross", "BUY", "0.03", "104.00"),
            ],
            None,
        ),
        (
            "size_changed",
            vec![
                fill_json("a", "oid-cross", "BUY", "0.04", "100.00"),
                fill_json("b", "oid-cross", "BUY", "0.04", "104.00"),
            ],
            None,
        ),
        (
            "previous_fill_disappeared",
            vec![fill_json("c", "oid-cross", "BUY", "0.08", "104.00")],
            None,
        ),
        (
            "side_changed",
            vec![
                fill_json("a", "oid-cross", "SELL", "0.05", "100.00"),
                fill_json("b", "oid-cross", "SELL", "0.03", "104.00"),
            ],
            None,
        ),
    ] {
        let calls = Arc::new(AtomicUsize::new(0));
        let url = mock_status_exchange({
            let calls = calls.clone();
            move |path, _| match path {
                "/v1/fills" => {
                    let rows = if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                        vec![fill_json("a", "oid-cross", "BUY", "0.05", "100.00")]
                    } else {
                        late.clone()
                    };
                    ("200 OK", json!({"fills": rows}))
                }
                _ => ("404 Not Found", Value::Null),
            }
        })
        .await;
        let port = live_arcus_port(&address, url);
        let actual = vwap::resolve_fill_vwap_with_backoff(
            &port.info,
            &port.account,
            port.market.market_id,
            "oid-cross",
            Decimal::new(8, 2),
            &[0, 1, 1, 1],
            Duration::from_secs(2),
        )
        .await;
        assert_eq!(calls.load(Ordering::SeqCst), 2, "{case}");
        assert_eq!(actual, expected, "{case}");
    }
}

#[tokio::test]
async fn arcus_vwap_never_stitches_disjoint_partial_snapshots_until_one_complete_response() {
    let address = format!("0x{}", "f6".repeat(20));
    let calls = Arc::new(AtomicUsize::new(0));
    let url = mock_status_exchange({
        let calls = calls.clone();
        move |path, _| match path {
            "/v1/fills" => {
                let rows = match calls.fetch_add(1, Ordering::SeqCst) {
                    0 => vec![fill_json("a", "oid-stitch", "BUY", "0.05", "100.00")],
                    // Disjoint stale replica whose union with attempt 0 equals 0.08 must NOT stitch.
                    1 => vec![fill_json("b", "oid-stitch", "BUY", "0.03", "104.00")],
                    _ => vec![
                        fill_json("a", "oid-stitch", "BUY", "0.05", "100.00"),
                        fill_json("b", "oid-stitch", "BUY", "0.03", "104.00"),
                    ],
                };
                ("200 OK", json!({"fills": rows}))
            }
            _ => ("404 Not Found", Value::Null),
        }
    })
    .await;
    let port = live_arcus_port(&address, url);
    let actual = vwap::resolve_fill_vwap_with_backoff(
        &port.info,
        &port.account,
        port.market.market_id,
        "oid-stitch",
        Decimal::new(8, 2),
        &[0, 1, 1, 1],
        Duration::from_secs(2),
    )
    .await;
    assert_eq!(calls.load(Ordering::SeqCst), 3);
    assert_eq!(actual, Some(Decimal::new(1015, 1)));
}

#[tokio::test]
async fn s1_p0_1_receipt_poll_respects_wall_clock_budget_under_slow_responses() {
    let address = format!("0x{}", "f7".repeat(20));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(500)).await;
                let _ = stream.shutdown().await;
            });
        }
    });
    let port = live_arcus_port(&address, url);
    let req = VenueOrderReq {
        client_order_id: "cid-slow".to_owned(),
        is_buy: true,
        qty: Decimal::new(10, 2),
        limit_price: Decimal::new(100, 0),
        tif: OrderTimeInForce::Ioc,
        reduce_only: false,
    };
    let t_start = Instant::now();
    let outcome = vwap::poll_arcus_order_receipt_with_budget(
        &port,
        &req,
        "oid-slow",
        req.qty,
        req.limit_price,
        &[0, 35, 75],
        Duration::from_millis(80),
    )
    .await;
    assert_eq!(
        outcome,
        vwap::ArcusReceiptPollOutcome::Uncertain("arcus_receipt_budget_exhausted")
    );
    assert!(
        t_start.elapsed() < Duration::from_millis(350),
        "shared receipt budget must abort slow HTTP poll quickly, elapsed={:?}",
        t_start.elapsed()
    );
}

fn reduction() -> VenueOrderReq {
    VenueOrderReq {
        client_order_id: "fixture-reduction".into(),
        is_buy: false,
        qty: Decimal::ONE,
        limit_price: Decimal::TEN,
        tif: OrderTimeInForce::Ioc,
        reduce_only: true,
    }
}

async fn poll_fixture(
    url: String,
    req: &VenueOrderReq,
    backoff: &[u64],
    budget: Duration,
) -> vwap::ArcusReceiptPollOutcome {
    let port = live_arcus_port(&format!("0x{}", "65".repeat(20)), url);
    vwap::poll_arcus_order_receipt_with_budget(
        &port,
        req,
        "test-id",
        req.qty,
        req.limit_price,
        backoff,
        budget,
    )
    .await
}

#[tokio::test]
async fn reduction_counts_each_stale_connection_in_the_receipt_budget() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let calls = Arc::new(AtomicUsize::new(0));
    let observed = calls.clone();
    let task = tokio::spawn(async move {
        while let Ok((socket, _)) = listener.accept().await {
            let mut read = BufReader::new(socket);
            let mut line = String::new();
            read.read_line(&mut line).await.unwrap();
            assert!(line.starts_with("GET /v1/order/test-id?"));
            loop {
                line.clear();
                if read.read_line(&mut line).await.unwrap() == 0 || line == "\r\n" {
                    break;
                }
            }
            observed.fetch_add(1, Ordering::SeqCst);
            read.get_mut().shutdown().await.unwrap();
        }
    });
    let mut req = reduction();
    let polls = [0; vwap::ARCUS_RECEIPT_POLL_BACKOFF_MS.len()];
    for reduce in [false, true] {
        req.reduce_only = reduce;
        let result = poll_fixture(url.clone(), &req, &polls, Duration::from_secs(2)).await;
        let count = calls.swap(0, Ordering::SeqCst);
        eprintln!("loopback stale reduce_only={reduce} lookups={count}");
        assert!(matches!(
            result,
            vwap::ArcusReceiptPollOutcome::Uncertain(_)
        ));
        assert_eq!(count, if reduce { polls.len() } else { 2 * polls.len() });
    }
    task.abort();
}

#[tokio::test]
async fn reduction_needs_matching_terminal_and_stops_on_rate_limit_or_deadline() {
    let calls = Arc::new(AtomicUsize::new(0));
    let observed = calls.clone();
    let url = mock_status_exchange(move |path, _| {
        assert_eq!(path, "/v1/order/test-id");
        let i = observed.fetch_add(1, Ordering::SeqCst);
        match i {
            0 => ("404 Not Found", Value::Null),
            1 => ("429 Too Many Requests", Value::Null),
            2 => ("408 Request Timeout", Value::Null),
            _ => (
                "200 OK",
                json!({
                    "orderId":"test-id","clientId":if i==3 {"different"} else {"fixture-reduction"},
                    "marketId":53,"side":"SELL","status":"FILLED","price":"10",
                    "originalSize":"1","remainingSize":"0","updatedAt":1_800_000_000_000_000_u64
                }),
            ),
        }
    })
    .await;
    let req = reduction();
    for (deadline, expected, count) in [
        (
            Duration::ZERO,
            vwap::ArcusReceiptPollOutcome::Uncertain("arcus_receipt_budget_exhausted"),
            0,
        ),
        (
            Duration::from_secs(2),
            vwap::ArcusReceiptPollOutcome::Uncertain("arcus_receipt_rate_limited"),
            2,
        ),
        (
            Duration::from_secs(2),
            vwap::ArcusReceiptPollOutcome::Terminal(VenueOrderStatus::Filled, Decimal::ONE),
            5,
        ),
    ] {
        assert_eq!(
            poll_fixture(url.clone(), &req, &[0; 6], deadline).await,
            expected
        );
        assert_eq!(calls.load(Ordering::SeqCst), count);
    }
}

#[test]
fn live_venue_port_delegates_arcus_submit_ack_rtt_ms() {
    let port = live_arcus_port(
        "0x0000000000000000000000000000000000000001",
        "http://127.0.0.1:1".into(),
    );
    port.last_submit_ack_rtt_ms
        .store(47, std::sync::atomic::Ordering::Release);
    let live = crate::runtime::venue_port::live::LiveVenuePort::Arcus(port);
    assert_eq!(live.last_submit_ack_rtt_ms(), Some(47));
}

#[path = "venue_port_live_arcus_receipt_tests.rs"]
mod receipt;

#[path = "venue_port_live_arcus_bound_fill_tests.rs"]
mod bound_fills;
