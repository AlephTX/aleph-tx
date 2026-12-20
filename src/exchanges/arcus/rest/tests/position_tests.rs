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

/// Minimal HTTP/2 cleartext peer. The first stream succeeds. The second
/// reaches the same pooled connection before GOAWAY closes it.
mod recycle {
    use super::*;
    use std::time::Duration;

    async fn headers(socket: &mut TcpStream) -> u32 {
        // Consume SETTINGS/WINDOW_UPDATE and their acknowledgements. Never
        // decode or print the private request headers.
        loop {
            let mut length = [0; 4];
            socket.read_exact(&mut length[1..]).await.unwrap();
            let len = u32::from_be_bytes(length) as usize;
            let kind = socket.read_u8().await.unwrap();
            let flags = socket.read_u8().await.unwrap();
            let stream = socket.read_u32().await.unwrap();
            assert!(len <= 16_384);
            socket.read_exact(&mut vec![0; len]).await.unwrap();
            if kind == 4 && flags & 1 == 0 {
                socket
                    .write_all(&[0, 0, 0, 4, 1, 0, 0, 0, 0])
                    .await
                    .unwrap();
            } else if kind == 1 {
                return stream;
            }
        }
    }

    async fn respond_first(listener: &TcpListener) -> TcpStream {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut preface = [0; 24];
        socket.read_exact(&mut preface).await.unwrap();
        assert_eq!(&preface, b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n");
        socket
            .write_all(&[0, 0, 0, 4, 0, 0, 0, 0, 0])
            .await
            .unwrap();
        assert_eq!(headers(&mut socket).await, 1);
        // END_HEADERS with HPACK static :status 200, then DATA + END_STREAM.
        socket
            .write_all(&[0, 0, 1, 1, 4, 0, 0, 0, 1, 0x88])
            .await
            .unwrap();
        let payload = br#"{"positions":{}}"#;
        socket
            .write_all(&[0, 0, payload.len() as u8, 0, 1, 0, 0, 0, 1])
            .await
            .unwrap();
        socket.write_all(payload).await.unwrap();
        socket
    }

    #[tokio::test]
    async fn arcus_read_rebuilds_only_on_pooled_h2_goaway_no_error() {
        // NO_ERROR, PROTOCOL_ERROR and ENHANCE_YOUR_CALM.
        for code in [0_u8, 1, 11] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let mut trading = local_client(&listener);
            trading.info.client = reqwest::Client::builder()
                .no_proxy()
                .http2_prior_knowledge()
                .retry(reqwest::retry::never())
                .timeout(Duration::from_secs(3))
                .build()
                .unwrap();
            let server = tokio::spawn(async move {
                let mut first = respond_first(&listener).await;
                assert_eq!(headers(&mut first).await, 3);
                // GOAWAY, last accepted stream 1.
                first
                    .write_all(&[0, 0, 8, 7, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, code])
                    .await
                    .unwrap();
                if code == 0 {
                    let _second = respond_first(&listener).await;
                }
            });
            let info = &trading.info;
            let account = &trading.signer.account;
            assert!(info.positions(account).await.unwrap().is_empty());
            let mut builds = 0;
            let response = info
                .send_read_only_get(|| {
                    builds += 1;
                    info.account_get("/v1/positions", account)
                })
                .await;
            if code != 0 {
                assert!(response.is_err());
                assert_eq!(builds, 1);
                server.await.unwrap();
                continue;
            }
            assert_eq!(builds, 2);
            assert_eq!(
                response.unwrap().json::<Value>().await.unwrap(),
                json!({"positions":{}})
            );
            server.await.unwrap();
        }
    }
}

#[tokio::test]
async fn read_only_get_stops_after_second_close_or_first_invalid_response() {
    for (kind, expected) in [
        ("eof", 2),
        ("truncated", 1),
        ("bad_json", 1),
        ("timeout", 1),
    ] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut trading = local_client(&listener);
        if kind == "timeout" {
            trading.info.client = reqwest::Client::builder()
                .no_proxy()
                .timeout(std::time::Duration::from_millis(250))
                .retry(reqwest::retry::never())
                .build()
                .unwrap();
        }
        let server = tokio::spawn(async move {
            for _ in 0..expected {
                let (socket, _) = listener.accept().await.unwrap();
                let (mut socket, line, _, _) = read_request(socket).await;
                assert!(line.starts_with("GET /v1/positions?"));
                match kind {
                    "truncated" => socket
                        .write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Length: 40\r\nConnection: close\r\n\r\n{",
                        )
                        .await
                        .unwrap(),
                    "bad_json" => respond_raw(&mut socket, "200 OK", "invalid").await,
                    "timeout" => tokio::time::sleep(std::time::Duration::from_millis(400)).await,
                    _ => {}
                }
            }
        });
        let info = &trading.info;
        let mut builds = 0;
        let res = info
            .send_read_only_get(|| {
                builds += 1;
                info.account_get("/v1/positions", &trading.signer.account)
            })
            .await;
        match kind {
            "timeout" => assert!(
                res.unwrap_err()
                    .downcast_ref::<reqwest::Error>()
                    .is_some_and(reqwest::Error::is_timeout)
            ),
            "eof" => assert!(res.is_err()),
            _ => assert!(res.unwrap().json::<Value>().await.is_err()),
        }
        assert_eq!(builds, expected, "{kind}");
        server.await.unwrap();
    }
}

#[tokio::test]
async fn signed_post_lost_receipt_is_uncertain_and_not_replayed() {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let trading = local_client(&listener);
    let hits = Arc::new(AtomicUsize::new(0));
    let count = hits.clone();
    let server = tokio::spawn(async move {
        loop {
            let (socket, _) = listener.accept().await.unwrap();
            let (socket, line, _, _) = read_request(socket).await;
            assert!(line.starts_with("POST "));
            count.fetch_add(1, Ordering::SeqCst);
            drop(socket);
        }
    });
    let error = trading
        .cancel_by_client_id(1, "lost-receipt")
        .await
        .unwrap_err();
    assert!(matches!(
        error.downcast_ref::<ExecutionError>(),
        Some(ExecutionError::Uncertain { .. })
    ));
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    server.abort();
}
