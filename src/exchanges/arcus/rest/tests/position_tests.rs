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

#[tokio::test]
async fn read_only_get_retries_once_on_abrupt_pooled_connection_close_and_recovers() {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let trading = local_client(&listener);
    let hits = Arc::new(AtomicUsize::new(0));
    let server_hits = Arc::clone(&hits);
    let server = tokio::spawn(async move {
        // Attempt 1: abrupt EOF before any response (simulates upstream H2 GOAWAY/pool close).
        let (socket, _) = listener.accept().await.unwrap();
        let (socket, line, _, _) = read_request(socket).await;
        assert!(line.starts_with("GET /v1/positions?"));
        server_hits.fetch_add(1, Ordering::SeqCst);
        drop(socket);

        // Attempt 2: fresh connection succeeds cleanly.
        let (socket, _) = listener.accept().await.unwrap();
        let (mut socket, line, _, _) = read_request(socket).await;
        assert!(line.starts_with("GET /v1/positions?"));
        server_hits.fetch_add(1, Ordering::SeqCst);
        respond_raw(&mut socket, "200 OK", r#"{"positions":{}}"#).await;
    });

    let positions = trading
        .info
        .positions(&trading.signer.account)
        .await
        .unwrap();
    assert!(positions.is_empty());
    assert_eq!(hits.load(Ordering::SeqCst), 2);
    server.await.unwrap();
}

#[tokio::test]
async fn read_only_get_never_retries_http_429_502_or_404() {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let trading = local_client(&listener);
    let hits = Arc::new(AtomicUsize::new(0));
    let server_hits = Arc::clone(&hits);
    let server = tokio::spawn(async move {
        for status in ["429 Too Many Requests", "502 Bad Gateway", "404 Not Found"] {
            let (socket, _) = listener.accept().await.unwrap();
            let (mut socket, _, _, _) = read_request(socket).await;
            server_hits.fetch_add(1, Ordering::SeqCst);
            respond_raw(&mut socket, status, r#"{"error":"status"}"#).await;
        }
    });

    let account = &trading.signer.account;
    assert!(trading.info.positions(account).await.is_err());
    assert!(trading.info.positions(account).await.is_err());
    assert!(
        trading
            .info
            .order(account, "ord-404")
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(hits.load(Ordering::SeqCst), 3);
    server.await.unwrap();
}
