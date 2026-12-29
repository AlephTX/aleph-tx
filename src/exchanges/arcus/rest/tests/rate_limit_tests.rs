use super::*;

#[test]
fn signed_pool_usage_never_budgets_bonus_points() {
    for (used, left) in [(i64::MIN, 12), (-5, 12), (0, 12), (12, 0), (i64::MAX, 0)] {
        let pool: crate::exchanges::arcus::RateLimitPool =
            serde_json::from_value(json!({"used":used,"cap":12})).unwrap();
        assert_eq!(pool.used, used);
        assert_eq!(pool.remaining(), left);
    }
    for invalid in [json!(u64::MAX), json!(-0.1), json!("-1")] {
        assert!(
            serde_json::from_value::<crate::exchanges::arcus::RateLimitPool>(
                json!({"used":invalid,"cap":12})
            )
            .is_err()
        );
    }
}

#[test]
fn pool_usage_respects_signed_wire_bounds_and_negative_credit_timer() {
    use crate::exchanges::arcus::RateLimitPool;
    for (used, cap, delay, valid) in [
        (-1, 0, 1, false),
        (-1, 12, 1, false),
        (-1, 12, 0, true),
        (0, u64::MAX, 0, false),
        (12, 12, u64::MAX, false),
        (12, 12, 10_000, true),
        (13, 12, 0, true),
    ] {
        assert_eq!(
            RateLimitPool {
                used,
                cap,
                next_available_ms: Some(delay)
            }
            .consistent(),
            valid
        );
    }
}

fn pool_response(address: &str, index: u32) -> Value {
    json!({
        "address": address,
        "accountIndex": index,
        "order": {"used": 12, "cap": 12, "nextAvailableMs": 60_u64},
        "cancel": {"used": 1, "cap": 20}
    })
}

#[tokio::test]
async fn rate_limit_once_requires_success_and_both_account_identifiers() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let info = ArcusInfo::new(Network::Testnet)
        .unwrap()
        .with_test_url(format!("http://{}", listener.local_addr().unwrap()));
    let server = tokio::spawn(async move {
        for (status, address, index) in [
            ("200 OK", ADDRESS, 2),
            ("200 OK", ADDRESS, 0),
            ("200 OK", "0x2222222222222222222222222222222222222222", 2),
            ("429 Too Many Requests", ADDRESS, 2),
            ("302 Found", ADDRESS, 2),
        ] {
            let (socket, _) = listener.accept().await.unwrap();
            let (socket, line, _, _) = read_request(socket).await;
            assert_eq!(
                line,
                format!("GET /v1/rateLimit?address={ADDRESS}&accountIndex=2 HTTP/1.1\r\n")
            );
            respond(socket, status, pool_response(address, index)).await;
        }
    });
    let snapshot = info.rate_limit_once(ADDRESS, 2).await.unwrap();
    assert_eq!(snapshot.order.remaining(), 0);
    assert_eq!(snapshot.order.next_available_ms, Some(60));
    assert_eq!(snapshot.cancel.remaining(), 19);
    for reason in [
        "accountIndex mismatch",
        "address mismatch",
        "429",
        "unexpected",
    ] {
        let err = info.rate_limit_once(ADDRESS, 2).await.unwrap_err();
        assert!(err.to_string().contains(reason));
    }
    server.await.unwrap();
}

#[tokio::test]
async fn rate_limit_once_does_not_retry_disconnect_while_normal_get_recovers() {
    for once in [true, false] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let info = ArcusInfo::new(Network::Testnet)
            .unwrap()
            .with_test_url(format!("http://{}", listener.local_addr().unwrap()));
        let (done, finished) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let (socket, line, _, _) = read_request(socket).await;
            assert!(line.starts_with("GET /v1/rateLimit?"));
            drop(socket);
            // Count an actual retry until the request returns, without relying
            // on a fixed quiet interval after the forced pre-response EOF.
            tokio::select! {
                connection = listener.accept() => {
                    let (socket, _, _, _) = read_request(connection.unwrap().0).await;
                    respond(socket, "200 OK", pool_response(ADDRESS, 2)).await;
                    2
                }
                _ = finished => 1,
            }
        });
        let result = if once {
            info.rate_limit_once(ADDRESS, 2).await
        } else {
            info.rate_limit(ADDRESS, 2).await
        };
        let _ = done.send(());
        assert_eq!(server.await.unwrap(), if once { 1 } else { 2 });
        assert_eq!(result.is_err(), once);
    }
}

#[tokio::test]
async fn rate_limit_validates_account_index_and_parses_pools() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let trading = local_client(&listener);
    let server = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let (socket, line, _, _) = read_request(socket).await;
        assert_eq!(
            line,
            format!("GET /v1/rateLimit?address={ADDRESS}&accountIndex=2 HTTP/1.1\r\n")
        );
        respond(
            socket,
            "200 OK",
            json!({
                "address": ADDRESS,
                "accountIndex": 2,
                "order": { "used": 120, "cap": 20000, "nextAvailableMs": 0 },
                "cancel": { "used": 45, "cap": 40000, "nextAvailableMs": null }
            }),
        )
        .await;

        // Silent fallback to accountIndex 0 must be rejected!
        let (socket, _) = listener.accept().await.unwrap();
        let (socket, _, _, _) = read_request(socket).await;
        respond(
            socket,
            "200 OK",
            json!({
                "address": ADDRESS,
                "accountIndex": 0,
                "order": { "used": 0, "cap": 20000, "nextAvailableMs": 0 },
                "cancel": { "used": 0, "cap": 40000, "nextAvailableMs": 0 }
            }),
        )
        .await;
    });

    let snap = trading.info.rate_limit(ADDRESS, 2).await.unwrap();
    assert_eq!(snap.account_index, 2);
    assert_eq!(snap.order.used, 120);
    assert_eq!(snap.order.cap, 20000);
    assert_eq!(snap.order.remaining(), 19880);
    assert_eq!(snap.cancel.used, 45);
    assert_eq!(snap.cancel.next_available_ms, None);

    assert!(trading.info.rate_limit(ADDRESS, 2).await.is_err());
    server.await.unwrap();
}

#[tokio::test]
async fn submit_parses_nested_errors_float_retry_after_and_cancel_vs_place_404() {
    use crate::exchanges::arcus::{LimitOrder, Market, Side, TimeInForce};

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let trading = local_client(&listener);
    let server = tokio::spawn(async move {
        // 1. Nested 429 error object with top-level `"clientIds": null` and stringified float retryAfterMs.
        let (socket, _) = listener.accept().await.unwrap();
        let (socket, _, _, _) = read_request(socket).await;
        respond(
            socket,
            "429 Too Many Requests",
            json!({
                "clientIds": null,
                "error": {
                    "reason": "pool_burst",
                    "retryAfterMs": "1500.2",
                    "clientIds": ["c-1", "c-2"],
                    "message": "nested rate limit"
                }
            }),
        )
        .await;

        // 2. Nested error.type == "Transmission" on 503.
        let (socket, _) = listener.accept().await.unwrap();
        let (socket, _, _, _) = read_request(socket).await;
        respond(
            socket,
            "503 Service Unavailable",
            json!({
                "error": {
                    "type": "Transmission",
                    "message": "nested transmission failure"
                }
            }),
        )
        .await;

        // 3. HTTP 404 on /v1/cancelOrder -> ExecutionError::Rejected { status: NOT_FOUND }.
        let (socket, _) = listener.accept().await.unwrap();
        let (socket, _, _, _) = read_request(socket).await;
        respond(
            socket,
            "404 Not Found",
            json!({
                "error": {
                    "message": "ORDER_NOT_FOUND"
                }
            }),
        )
        .await;

        // 4. HTTP 404 on /v1/placeOrder -> stays fail-closed as ExecutionError::Uncertain.
        let (socket, _) = listener.accept().await.unwrap();
        let (socket, _, _, _) = read_request(socket).await;
        respond(
            socket,
            "404 Not Found",
            json!({"error": "gateway route missing"}),
        )
        .await;

        // 5. Non-JSON HTML proxy 404 on /v1/cancelOrder -> stays fail-closed as Uncertain.
        let (mut socket, _) = listener.accept().await.unwrap();
        let (s, _, _, _) = read_request(socket).await;
        socket = s;
        let body = "<html>404 Not Found</html>";
        let raw = format!(
            "HTTP/1.1 404 Not Found\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        socket.write_all(raw.as_bytes()).await.unwrap();
    });

    let err_429 = trading.cancel_by_client_id(1, "c-1").await.unwrap_err();
    match err_429.downcast_ref::<ExecutionError>().unwrap() {
        ExecutionError::RateLimited {
            reason,
            retry_after_ms,
            client_ids,
            message,
            ..
        } => {
            assert_eq!(reason, "pool_burst");
            assert_eq!(*retry_after_ms, Some(1501));
            assert_eq!(client_ids, &vec!["c-1".to_owned(), "c-2".to_owned()]);
            assert_eq!(message, "nested rate limit");
        }
        other => panic!("expected RateLimited, got {other:?}"),
    }

    let err_tx = trading.cancel_by_client_id(1, "c-2").await.unwrap_err();
    match err_tx.downcast_ref::<ExecutionError>().unwrap() {
        ExecutionError::TransmissionFailed { message, .. } => {
            assert_eq!(message, "nested transmission failure");
        }
        other => panic!("expected TransmissionFailed, got {other:?}"),
    }

    let err_cancel_404 = trading.cancel_by_client_id(1, "c-3").await.unwrap_err();
    match err_cancel_404.downcast_ref::<ExecutionError>().unwrap() {
        ExecutionError::Rejected {
            status, message, ..
        } => {
            assert_eq!(*status, StatusCode::NOT_FOUND);
            assert_eq!(message, "ORDER_NOT_FOUND");
        }
        other => panic!("expected Rejected(404) on cancelOrder, got {other:?}"),
    }

    let market: Market = serde_json::from_value(json!({
        "marketId": 1, "marketDisplayName": "BTC-USD", "status": "ONLINE",
        "type": "PERPETUAL", "baseAsset": "BTC", "quoteAsset": "USD",
        "tickSize": "0.1", "stepSize": "0.001", "minOrderSize": "0.001",
        "maxOrderSize": "10", "minOrderNotional": "5"
    }))
    .unwrap();
    let err_place_404 = trading
        .place_limit(
            &market,
            LimitOrder {
                side: Side::Buy,
                quantity: Decimal::new(1, 2),
                price: Decimal::new(600000, 1),
                time_in_force: TimeInForce::Ioc,
                reduce_only: false,
                client_id: "c-4",
            },
        )
        .await
        .unwrap_err();
    assert!(
        matches!(
            err_place_404.downcast_ref::<ExecutionError>(),
            Some(ExecutionError::Uncertain { .. })
        ),
        "placeOrder HTTP 404 must stay fail-closed Uncertain, got {err_place_404:?}"
    );

    let err_proxy_404 = trading.cancel_by_client_id(1, "c-5").await.unwrap_err();
    assert!(
        matches!(
            err_proxy_404.downcast_ref::<ExecutionError>(),
            Some(ExecutionError::Uncertain { .. })
        ),
        "non-JSON proxy 404 on cancelOrder must stay fail-closed Uncertain, got {err_proxy_404:?}"
    );
    server.await.unwrap();
}
