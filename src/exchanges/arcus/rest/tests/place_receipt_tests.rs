use super::*;

#[test]
fn reduce_only_place_and_modify_allow_step_aligned_residual_below_min_order_size() {
    use crate::exchanges::arcus::{
        ArcusSigner, LimitOrder, Market, ModifyOrder, ModifyTarget, Side,
    };
    let signer = ArcusSigner::new(SigningKey::from_bytes(&KEY), ADDRESS, 0).unwrap();
    let market: Market = serde_json::from_value(json!({
        "marketId": 29, "marketDisplayName": "TSLA-USD", "status": "ONLINE",
        "type": "PERPETUAL", "baseAsset": "TSLA", "quoteAsset": "USD",
        "tickSize": "0.01", "stepSize": "0.0000001",
        "minOrderSize": "0.01", "maxOrderSize": "100000", "minOrderNotional": "5"
    }))
    .unwrap();
    let ts = 1_800_000_000_000_000_000_u64;
    let dust_place = |reduce_only| LimitOrder {
        side: Side::Buy,
        quantity: Decimal::new(6, 3),
        price: Decimal::new(37457, 2),
        time_in_force: TimeInForce::Ioc,
        reduce_only,
        client_id: "tsla-dust-close",
    };
    assert!(signer.place_limit(&market, dust_place(false), ts).is_err());
    let signed = signer.place_limit(&market, dust_place(true), ts).unwrap();
    assert_eq!(signed.body["quantity"], "0.006");
    assert_eq!(signed.body["reduceOnly"], true);
    // Max order size remains strictly enforced even on reduce_only.
    assert!(
        signer
            .place_limit(
                &market,
                LimitOrder {
                    quantity: Decimal::from(100_001),
                    ..dust_place(true)
                },
                ts
            )
            .is_err()
    );
    let dust_mod = |reduce_only| ModifyOrder {
        target: ModifyTarget::ClientId("tsla-dust-mod"),
        side: Side::Buy,
        quantity: Decimal::new(6, 3),
        price: Decimal::new(37457, 2),
        time_in_force: TimeInForce::Alo,
        reduce_only,
        good_til_time_us: Some(1_803_456_000_000_000),
    };
    assert!(signer.modify_limit(&market, dust_mod(false), ts).is_err());
    assert!(signer.modify_limit(&market, dust_mod(true), ts).is_ok());
}

#[tokio::test]
async fn place_ack_is_correlated_and_order_is_read_separately() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let trading = local_client(&listener);
    let server = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let (socket, line, headers, body) = read_request(socket).await;
        assert_eq!(
            line,
            format!("POST /v1/placeOrder?address={ADDRESS} HTTP/1.1\r\n")
        );
        let body: Value = serde_json::from_slice(&body).unwrap();
        let timestamp: u64 = headers["x-timestamp"].parse().unwrap();
        assert_eq!(body["timestamp"], timestamp);
        assert_eq!(body["accountIndex"], 2);
        assert_eq!(body["clientId"], "Mixed-Case");
        assert_eq!(body["quantity"], "0.002");
        assert_eq!(body["price"], "60000.5");
        let expiry = body["goodTilTime"]
            .as_str()
            .unwrap()
            .parse::<u64>()
            .unwrap()
            * 1_000;
        let payload = format!(
            r#"{{"ad":"{ADDRESS}","ai":2,"c":"Mixed-Case","ct":{timestamp},"g":{expiry},"m":1,"op":1,"p":600005,"q":2,"r":0,"s":0,"t":3,"v":1}}"#,
        );
        let public = SigningKey::from_bytes(&KEY).verifying_key();
        assert_eq!(headers["x-api-key"], hex::encode(public.to_bytes()));
        let signature =
            Signature::from_slice(&hex::decode(&headers["x-signature"]).unwrap()).unwrap();
        public.verify(payload.as_bytes(), &signature).unwrap();
        respond(
            socket,
            "202 Accepted",
            json!({"orderId":"ab12","clientId":"Mixed-Case","status":"ACK"}),
        )
        .await;

        let (socket, _) = listener.accept().await.unwrap();
        let (socket, line, headers, _) = read_request(socket).await;
        assert_eq!(
            line,
            format!("GET /v1/order/ab12?address={ADDRESS}&accountIndex=2 HTTP/1.1\r\n")
        );
        assert!(!headers.contains_key("x-signature"));
        respond(
            socket,
            "200 OK",
            json!({"orderId":"ab12","clientId":"Mixed-Case","marketId":1,
            "side":"BUY","status":"FILLED","price":"60000.5","originalSize":"0.002",
            "remainingSize":"0","updatedAt":1800000000000000_u64}),
        )
        .await;
    });
    let market = serde_json::from_value(
        json!({"marketId":1,"marketDisplayName":"BTC-USD","status":"ONLINE",
        "type":"PERPETUAL","baseAsset":"BTC","quoteAsset":"USD","tickSize":"0.1","stepSize":"0.001",
        "minOrderSize":"0.001","maxOrderSize":"10","minOrderNotional":"5"}),
    )
    .unwrap();
    let prepare = || {
        trading
            .prepare_limit(
                &market,
                LimitOrder {
                    side: Side::Buy,
                    quantity: Decimal::new(2, 3),
                    price: Decimal::new(600005, 1),
                    time_in_force: TimeInForce::Alo,
                    reduce_only: false,
                    client_id: "Mixed-Case",
                },
            )
            .unwrap()
    };
    let mut trace = aleph_domain::LatencyTrace::new();
    let receipt = trading
        .submit_limit_traced(prepare(), &mut trace)
        .await
        .unwrap();
    assert_eq!(trace.get(aleph_domain::LatencyStage::WireSent), 0);
    assert!(trace.get(aleph_domain::LatencyStage::VenueAck) > 0);
    assert_eq!(receipt.http_status, 202);
    assert_eq!(receipt.status, "ACK");
    let order = trading
        .info
        .order(
            &trading.signer.account,
            receipt.order_id.as_deref().unwrap(),
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(order.status, "FILLED");
    assert_eq!(order.remaining_size, Decimal::ZERO);
    server.await.unwrap();
    let mut trace = aleph_domain::LatencyTrace::new();
    assert!(
        trading
            .submit_limit_traced(prepare(), &mut trace)
            .await
            .is_err()
    );
    assert_eq!(trace.get(aleph_domain::LatencyStage::WireSent), 0);
    assert_eq!(trace.get(aleph_domain::LatencyStage::VenueAck), 0);
}
