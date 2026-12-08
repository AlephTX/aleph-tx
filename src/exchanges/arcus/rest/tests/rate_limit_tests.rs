use super::*;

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
