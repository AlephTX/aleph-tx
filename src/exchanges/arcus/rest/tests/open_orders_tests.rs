use super::*;

#[tokio::test]
async fn arcus_get_proof_rejects_contradictory_open_order_counts() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let trading = local_client(&listener);
    let server = tokio::spawn(async move {
        let row = json!({
            "orderId":"synthetic", "marketId":7, "side":"BUY", "status":"open",
            "price":"100", "originalSize":"1", "remainingSize":"1", "updatedAt":1
        });
        for page in [
            json!({"orders":[], "total":0}),
            json!({"orders":[], "total":1}),
            json!({"orders":[row], "total":2}),
            json!({"orders":[row], "total":0}),
            json!({"orders":[row], "total":2}),
        ] {
            let (socket, _) = listener.accept().await.unwrap();
            let (socket, _, _, _) = read_request(socket).await;
            respond(socket, "200 OK", page).await;
        }
    });
    let info = &trading.info;
    let account = &trading.signer.account;
    assert!(
        info.complete_market_open_orders(account, 7, 2)
            .await
            .unwrap()
            .is_empty()
    );
    let empty_allowed = info
        .complete_market_open_orders(account, 7, 2)
        .await
        .is_ok();
    let mut window = HistoryWindow {
        limit: Some(2),
        ..HistoryWindow::default()
    };
    let incomplete_allowed = info
        .open_orders_scoped(account, &window, None)
        .await
        .is_ok();
    let inconsistent_allowed = info
        .open_orders_scoped(account, &window, None)
        .await
        .is_ok();
    // A full, explicitly bounded page can be consumed as a page, never as
    // proof of absence. The complete-market API independently rejects it.
    window.limit = Some(1);
    assert_eq!(
        info.open_orders_scoped(account, &window, None)
            .await
            .unwrap()
            .len(),
        1
    );
    server.await.unwrap();
    assert_eq!(
        [empty_allowed, incomplete_allowed, inconsistent_allowed],
        [false; 3]
    );
}

#[tokio::test]
async fn open_order_absence_requires_a_complete_market_page() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let trading = local_client(&listener);
    let server = tokio::spawn(async move {
        let row = |market| {
            json!({
                "orderId":"synthetic-order", "marketId":market, "side":"BUY",
                "status":"open", "price":"100", "originalSize":"1", "remainingSize":"1", "updatedAt":1800000000000000_u64
            })
        };
        for rows in [
            json!([]),
            json!([row(7)]),
            json!([row(8)]),
            json!([row(7), row(7)]),
        ] {
            let (socket, _) = listener.accept().await.unwrap();
            let (socket, line, _, _) = read_request(socket).await;
            assert_eq!(
                line,
                format!(
                    "GET /v1/openOrders?address={ADDRESS}&accountIndex=2&limit=2&market=7 HTTP/1.1\r\n"
                )
            );
            respond(socket, "200 OK", json!({"orders": rows})).await;
        }
    });
    let account = Account::new(ADDRESS, 2).unwrap();
    assert!(
        trading
            .info
            .complete_market_open_orders(&account, 7, 2)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        trading
            .info
            .complete_market_open_orders(&account, 7, 2)
            .await
            .unwrap()
            .len(),
        1
    );
    assert!(
        trading
            .info
            .complete_market_open_orders(&account, 7, 2)
            .await
            .unwrap_err()
            .to_string()
            .contains("foreign market")
    );
    assert!(
        trading
            .info
            .complete_market_open_orders(&account, 7, 2)
            .await
            .unwrap_err()
            .to_string()
            .contains("limit")
    );
    server.await.unwrap();
}
