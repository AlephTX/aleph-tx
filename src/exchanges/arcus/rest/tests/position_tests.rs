use super::*;

#[tokio::test]
async fn position_pages_require_unique_matching_market_ids() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let trading = local_client(&listener);
    let server = tokio::spawn(async move {
        let long = r#"{"marketId":7,"marketDisplayName":"SYNTH-A","side":"LONG","size":"2"}"#;
        let short = r#"{"marketId":9,"marketDisplayName":"SYNTH-B","side":"SHORT","size":"-1"}"#;
        for rows in [
            String::new(),
            format!(r#""7":{long},"9":{short}"#),
            format!(r#""9":{long}"#),
            format!(r#""7":{long},"7":{long}"#),
        ] {
            let (socket, _) = listener.accept().await.unwrap();
            let (mut socket, line, _, _) = read_request(socket).await;
            assert!(line.starts_with("GET /v1/positions?"));
            respond_raw(
                &mut socket,
                "200 OK",
                &format!(r#"{{"positions":{{{rows}}}}}"#),
            )
            .await;
        }
    });
    let account = &trading.signer.account;
    assert!(trading.info.positions(account).await.unwrap().is_empty());
    let positions = trading.info.positions(account).await.unwrap();
    assert_eq!(positions[&7].size, Decimal::from(2));
    assert_eq!(positions[&9].size, Decimal::from(-1));
    assert!(trading.info.positions(account).await.is_err());
    assert!(trading.info.positions(account).await.is_err());
    server.await.unwrap();
}
