use super::*;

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
