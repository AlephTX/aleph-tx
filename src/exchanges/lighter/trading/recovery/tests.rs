use super::*;

#[test]
fn recovery_requires_consistent_terminal_fill_amounts_when_quote_is_reported() {
    for (base, quote, expected) in [
        ("0", None, Some(0)),
        ("0", Some("0.00"), Some(0)),
        ("0", Some("9"), None),
        ("0", Some("-9"), None),
        ("0.02", Some("-9"), None),
        ("0.02", Some("0"), None),
        ("0.02", Some("9"), Some(30)),
        ("0.02", None, Some(30)),
    ] {
        let mut order = serde_json::json!({
            "client_order_index": 123, "market_index": 4095, "owner_account_index": 7,
            "status": "canceled-ioc", "filled_base_amount": base, "transaction_time": 30,
        });
        if let Some(quote) = quote {
            order["filled_quote_amount"] = quote.into();
        }
        let rows = order_history(&serde_json::json!({"code": 200, "orders": [order]})).unwrap();
        let result = terminal_fill_time(&rows, &[123], 7, 4095);
        match expected {
            Some(time) => assert_eq!(result.unwrap(), Some(time)),
            None => assert_eq!(
                result
                    .unwrap_err()
                    .downcast::<OrderContradiction>()
                    .unwrap(),
                OrderContradiction::InconsistentFillAmounts,
                "base={base} quote={quote:?}"
            ),
        }
    }
}

#[test]
fn recovery_requires_terminal_orders_for_the_exact_account_and_market() {
    let mut order = HistoricalOrder {
        client_order_index: 123,
        market_index: 4095,
        owner_account_index: 7,
        status: "open".into(),
        filled_base_amount: Decimal::new(2, 2),
        filled_quote_amount: None,
        transaction_time: 30,
    };
    assert_eq!(terminal_fill_time(&[], &[123], 7, 4095).unwrap(), None);
    let s = std::slice::from_ref(&order);
    assert_eq!(terminal_fill_time(s, &[123], 7, 4095).unwrap(), None);
    order.status = "canceled-ioc".into();
    let s = std::slice::from_ref(&order);
    assert_eq!(terminal_fill_time(s, &[123], 7, 4095).unwrap(), Some(30));
    assert!(terminal_fill_time(s, &[123], 7, 4096).is_err());
    assert!(terminal_fill_time(s, &[123], 8, 4095).is_err());
    order.transaction_time = 0;
    assert!(terminal_fill_time(&[order], &[123], 7, 4095).is_err());
}

/// Loopback Lighter for the real recover_flat loop: no open orders, one
/// terminal maker order (client id 123) filled at watermark 30, and a
/// scripted sequence of account responses. Returns the account request
/// count when the client gives up or succeeds.
async fn write_http_json(socket: &mut tokio::io::BufReader<tokio::net::TcpStream>, body: &str) {
    use tokio::io::AsyncWriteExt;
    let len = body.len();
    let hdr = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {len}\r\nConnection: close\r\n\r\n"
    );
    let stream = socket.get_mut();
    stream.write_all(hdr.as_bytes()).await.unwrap();
    stream.write_all(body.as_bytes()).await.unwrap();
}

async fn recovery_venue(
    accounts: Vec<serde_json::Value>,
) -> (
    String,
    Arc<std::sync::atomic::AtomicUsize>,
    tokio::task::JoinHandle<()>,
) {
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncBufReadExt, BufReader};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let served = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&served);
    let server = tokio::spawn(async move {
        loop {
            let (socket, _) = listener.accept().await.unwrap();
            let mut socket = BufReader::new(socket);
            let mut request = String::new();
            socket.read_line(&mut request).await.unwrap();
            let mut authorized = false;
            loop {
                let mut header = String::new();
                socket.read_line(&mut header).await.unwrap();
                if header.trim().is_empty() {
                    break;
                }
                authorized |= header.eq_ignore_ascii_case("authorization: fixture-read-auth\r\n");
            }
            let path = request.split_whitespace().nth(1).unwrap().to_owned();
            let response = match path.split('?').next().unwrap() {
                "/api/v1/accountActiveOrders" => {
                    assert!(authorized && path.contains("account_index=0&market_id=0"));
                    json!({"code":200,"orders":[]})
                }
                "/api/v1/accountOrders" => {
                    assert!(authorized && path.contains("client_order_indexes=123"));
                    json!({"code":200,"orders":[{"client_order_index":123,"market_index":0,
                        "owner_account_index":0,"status":"canceled","filled_base_amount":"0.02",
                        "transaction_time":30}]})
                }
                "/api/v1/account" => {
                    let index = count.fetch_add(1, Ordering::AcqRel);
                    accounts[index.min(accounts.len() - 1)].clone()
                }
                other => panic!("recovery must not sign or send: {other}"),
            }
            .to_string();
            write_http_json(&mut socket, &response).await;
        }
    });
    (url, served, server)
}

fn account(time: Option<u64>, size: &str) -> serde_json::Value {
    let mut account = serde_json::json!({"index":0,"positions":[{"market_id":0,
        "symbol":"ETH","sign":1,"position":size,"avg_entry_price":"2000",
        "unrealized_pnl":"0","liquidation_price":"0"}]});
    if let Some(time) = time {
        account["transaction_time"] = time.into();
    }
    serde_json::json!({"code":200,"accounts":[account]})
}

async fn recover(accounts: Vec<serde_json::Value>) -> (Result<()>, usize, bool) {
    let (url, served, server) = recovery_venue(accounts).await;
    let mut trading = LighterTrading::offline_test_client(&url);
    trading.test_auth_token = Some("fixture-read-auth");
    let tracker = Arc::new(OrderTracker::new());
    assert!(tracker.start_tracking(123, TrackerSide::Buy, 2000.0, 0.02));
    assert!(tracker.confirm_recovered_flat(tracker.reconciliation_epoch(), &BTreeSet::from([123])));
    use crate::types::{OrderFilledV2Params as Fill, ShmPrivateEventV2};
    tracker
        .apply_event(&ShmPrivateEventV2::order_filled_with(Fill {
            exchange_id: 2,
            symbol_id: 1002,
            exchange_order_id: 1,
            client_order_id: 123,
            order_index: 1,
            fill_price: 2000.0,
            fill_size: 0.02,
            trade_id: 1,
            ..Fill::default()
        }))
        .unwrap();
    assert!(tracker.has_late_fills());
    trading.set_order_tracker(Arc::clone(&tracker));
    let result = trading.recover_flat().await;
    server.abort();
    (
        result,
        served.load(std::sync::atomic::Ordering::Acquire),
        tracker.needs_reconciliation(),
    )
}

#[tokio::test]
async fn terminal_fill_time_refreshes_expired_auth_token_between_chunks() {
    use tokio::io::{AsyncBufReadExt, BufReader};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let url = format!("http://{addr}");
    let trading = Arc::new(LighterTrading::mock_multi_lane_test_client(
        &url, 1801, 7, None, None,
    ));
    let now_wall = LighterTrading::unix_now_secs().unwrap();
    *trading.auth_token_cache.lock() = AuthTokenCacheState {
        generation: 0,
        entry: Some(CachedAuthToken {
            token: Zeroizing::new("stale-chunk1-token".to_owned()),
            refresh_after: Instant::now() + Duration::from_secs(540),
            deadline_secs: now_wall + AUTH_TOKEN_TTL_SECS,
        }),
    };

    let seen_auths: Arc<SyncMutex<Vec<String>>> = Arc::new(SyncMutex::new(Vec::new()));
    let seen_auths_srv = Arc::clone(&seen_auths);
    let trading_srv = Arc::clone(&trading);
    let server = tokio::spawn(async move {
        for call_idx in 0..2 {
            let (socket, _) = listener.accept().await.unwrap();
            let mut reader = BufReader::new(socket);
            let mut request = String::new();
            reader.read_line(&mut request).await.unwrap();
            let path = request.split_whitespace().nth(1).unwrap().to_owned();
            loop {
                let mut header = String::new();
                reader.read_line(&mut header).await.unwrap();
                if header.trim().is_empty() {
                    break;
                }
                if let Some(val) = header
                    .strip_prefix("authorization:")
                    .or_else(|| header.strip_prefix("Authorization:"))
                {
                    seen_auths_srv.lock().push(val.trim().to_owned());
                }
            }
            if call_idx == 0 {
                // Simulate wall-clock passing the signed deadline margin before chunk 2,
                // while leaving monotonic `refresh_after` unelapsed.
                if let Some(entry) = trading_srv.auth_token_cache.lock().entry.as_mut() {
                    entry.deadline_secs = 0;
                }
            }
            let ids_query = path
                .split("client_order_indexes=")
                .nth(1)
                .unwrap()
                .split('&')
                .next()
                .unwrap();
            let orders_json: Vec<_> = ids_query
                .split("%2C")
                .flat_map(|seg| seg.split(','))
                .map(|id| {
                    serde_json::json!({
                        "client_order_index": id.parse::<i64>().unwrap(),
                        "market_index": 0,
                        "owner_account_index": 1801,
                        "status": "canceled",
                        "filled_base_amount": "0",
                        "transaction_time": 0
                    })
                })
                .collect();
            let body = serde_json::json!({ "code": 200, "orders": orders_json }).to_string();
            write_http_json(&mut reader, &body).await;
        }
    });

    let order_ids: BTreeSet<i64> = (1..=21).collect();
    let wm = trading.terminal_fill_time(&order_ids).await.unwrap();
    assert_eq!(wm, Some(0));
    server.await.unwrap();

    let headers = seen_auths.lock().clone();
    assert_eq!(headers.len(), 2);
    assert_eq!(headers[0], "stale-chunk1-token");
    assert!(headers[1].ends_with(":1801:7:mock"), "got {}", headers[1]);
    assert_ne!(headers[1], headers[0]);
}

/// The real recovery loop, without signing: a flat account older than
/// the fill watermark, or one without a watermark, cannot end recovery;
/// it keeps polling until a covering snapshot arrives. Real clock: the
/// HTTP client timeout must not fire on a paused one (~6 s total).
#[tokio::test]
async fn recovery_waits_for_an_account_watermark_covering_the_fill() {
    let (result, requests, unreconciled) = recover(vec![
        account(Some(20), "0"),
        account(None, "0"),
        account(Some(29), "0"),
        account(Some(30), "0"),
    ])
    .await;
    result.unwrap();
    assert_eq!(requests, 4, "succeeded before the covering snapshot");
    assert!(!unreconciled);
    // Never covered: recovery gives up after its 10 rounds and the
    // tracker still requires reconciliation.
    let (result, requests, unreconciled) =
        recover(vec![account(Some(20), "0"), account(None, "0")]).await;
    assert!(format!("{:#}", result.unwrap_err()).contains("could not prove zero position"),);
    assert_eq!(requests, 10);
    assert!(unreconciled);
    // Ambiguous account evidence fails outright, never as flat.
    let duplicate = serde_json::json!({"code":200,"accounts":[
        account(Some(40), "0")["accounts"][0].clone(),
        account(Some(40), "0")["accounts"][0].clone(),
    ]});
    let (result, requests, unreconciled) = recover(vec![duplicate]).await;
    assert!(format!("{:#}", result.unwrap_err()).contains("more than once"));
    assert_eq!(requests, 1);
    assert!(unreconciled);
}

#[tokio::test]
async fn reconcile_non_flat_confirms_nonzero_position_without_flattening() {
    let (url, served, server) =
        recovery_venue(vec![account(Some(20), "0.25"), account(Some(30), "0.25")]).await;
    let mut trading = LighterTrading::offline_test_client(&url);
    trading.test_auth_token = Some("fixture-read-auth");
    let tracker = Arc::new(OrderTracker::new());
    assert!(tracker.start_tracking(123, TrackerSide::Buy, 2000.0, 0.25));
    tracker.require_reconciliation();
    trading.set_order_tracker(Arc::clone(&tracker));

    let pos = trading.reconcile_non_flat().await.unwrap();
    server.abort();
    assert!((pos - 0.25).abs() < 1e-9);
    assert!(!tracker.needs_reconciliation());
    assert!((tracker.confirmed_position() - 0.25).abs() < 1e-9);
    assert_eq!(served.load(std::sync::atomic::Ordering::Acquire), 2);
}

#[cfg(all(feature = "venue-lighter", target_os = "linux", target_arch = "x86_64"))]
#[tokio::test]
async fn signed_maker_partial_fill_can_be_canceled_and_closed_without_the_feeder() {
    use serde_json::{Value, json};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
    use tokio::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let post_close_snapshots = Arc::new(AtomicUsize::new(0));
    let snapshots = Arc::clone(&post_close_snapshots);
    let server = tokio::spawn(async move {
        let (mut maker, mut close) = (None, None);
        let mut canceled = false;
        loop {
            let (socket, _) = listener.accept().await.unwrap();
            let mut socket = BufReader::new(socket);
            let mut request = String::new();
            socket.read_line(&mut request).await.unwrap();
            let path = request.split_whitespace().nth(1).unwrap();
            let mut length = 0;
            loop {
                let mut header = String::new();
                socket.read_line(&mut header).await.unwrap();
                if header.trim().is_empty() {
                    break;
                }
                if let Some((name, value)) = header.split_once(':')
                    && name.eq_ignore_ascii_case("Content-Length")
                {
                    length = value.trim().parse().unwrap();
                }
            }
            let mut body = vec![0; length];
            socket.read_exact(&mut body).await.unwrap();
            let body = String::from_utf8(body).unwrap();
            let response = match path.split('?').next().unwrap() {
                "/api/v1/orderBookDetails" => {
                    assert!(path.ends_with("?market_id=4095"));
                    json!({"order_book_details":[{"symbol":"ETH","market_type":"perp",
                        "status":"active","market_id":4095,"size_decimals":4,"price_decimals":2}]})
                }
                "/api/v1/nextNonce" => json!({"nonce":7}),
                "/api/v1/sendTx" => {
                    let tx = body.lines().find(|line| line.starts_with('{')).unwrap();
                    let tx: Value = serde_json::from_str(tx).unwrap();
                    assert_eq!(tx["MarketIndex"], 4095);
                    let id = tx["ClientOrderIndex"].as_i64().unwrap();
                    if maker.is_none() {
                        assert_eq!(tx["TimeInForce"], 2);
                        assert_eq!(tx["ReduceOnly"], 0);
                        assert_eq!(tx["Nonce"], 7);
                        maker = Some(id);
                    } else {
                        assert!(canceled && close.is_none());
                        assert_eq!(tx["TimeInForce"], 0);
                        assert_eq!(tx["ReduceOnly"], 1);
                        assert_eq!(tx["IsAsk"], 1);
                        assert_eq!(tx["BaseAmount"], 200);
                        assert_eq!(tx["Nonce"], 9);
                        close = Some(id);
                    }
                    json!({"code":200,"tx_hash":"fixture-order-hash"})
                }
                "/api/v1/sendTxBatch" => {
                    assert!(maker.is_some() && !canceled);
                    assert!(body.contains(r#"\"MarketIndex\":4095"#));
                    assert!(body.contains(r#"\"Nonce\":8"#));
                    canceled = true;
                    json!({"code":200,"tx_hash":["fixture-cancel-hash"]})
                }
                "/api/v1/accountActiveOrders" => {
                    let orders = if !canceled && let Some(id) = maker {
                        vec![json!({"order_index":281474976710677_i64,"client_order_index":id,
                            "order_id":"fixture-order","market_index":4095,"owner_account_index":1801,
                            "initial_base_amount":"0.03","price":"2000.00","nonce":7,
                            "remaining_base_amount":"0.01","is_ask":false,"base_size":300,"base_price":200000,
                            "filled_base_amount":"0.02","filled_quote_amount":"40.00","side":"buy","type":"limit",
                            "time_in_force":"post-only","reduce_only":false,"trigger_price":"0",
                            "order_expiry":0,"status":"open","trigger_status":"n/a","block_height":1,
                            "timestamp":10,"created_at":10,"updated_at":20})]
                    } else {
                        vec![]
                    };
                    json!({"code":200,"orders":orders})
                }
                "/api/v1/accountOrders" => {
                    assert!(canceled);
                    let mut orders = vec![json!({"client_order_index":maker.unwrap(),"market_index":4095,
                        "owner_account_index":1801,"status":"canceled","filled_base_amount":"0.02","transaction_time":20})];
                    if let Some(id) = close {
                        orders.push(json!({"client_order_index":id,"market_index":4095,
                            "owner_account_index":1801,"status":"filled","filled_base_amount":"0.02","transaction_time":30}));
                    }
                    json!({"code":200,"orders":orders})
                }
                "/api/v1/account" => {
                    let (size, time) = if close.is_none() {
                        ("0.02", 20)
                    } else if snapshots.fetch_add(1, Ordering::AcqRel) == 0 {
                        ("0", 20) // An apparently flat but stale account snapshot.
                    } else {
                        ("0", 30)
                    };
                    json!({"code":200,"accounts":[{"index":1801,"transaction_time":time,"positions":[{
                        "market_id":4095,"symbol":"ETH","sign":1,"position":size,
                        "avg_entry_price":"2000","unrealized_pnl":"0","liquidation_price":"0"
                    }]}]})
                }
                "/api/v1/orderBookOrders" => json!({"code":200,
                    "bids":[{"price":"2000","remaining_base_amount":"0.1"}],"asks":[]}),
                other => panic!("unexpected Lighter recovery endpoint {other}"),
            }.to_string();
            write_http_json(&mut socket, &response).await;
        }
    });
    let credentials = LighterCredentials::from_env(|key| match key {
        "LIGHTER_PRIVATE_KEY" => Some("01".repeat(40)),
        "LIGHTER_BASE_URL" => Some(url.clone()),
        "LIGHTER_CHAIN_ID" => Some("300".into()),
        "LIGHTER_ACCOUNT_INDEX" => Some("1801".into()),
        "LIGHTER_API_KEY_INDEX" => Some("7".into()),
        _ => None,
    })
    .unwrap();
    let mut trading = LighterTrading::with_credentials(4095, credentials)
        .await
        .unwrap();
    trading.set_order_tracker(Arc::new(OrderTracker::new()));
    trading
        .place_order(OrderParams {
            size: 0.03,
            price: 2000.0,
            side: Side::Buy,
            order_type: OrderType::PostOnly,
            reduce_only: false,
        })
        .await
        .unwrap();
    trading.recover_flat().await.unwrap();
    assert_eq!(post_close_snapshots.load(Ordering::Acquire), 2);
    server.abort();
    assert!(server.await.unwrap_err().is_cancelled());
}
