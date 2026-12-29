//! Local HTTP responses exercise the adapter, including its actual retry policy.
use super::*;
use crate::order_budget::rest_load::{StopOrderTrace, with_test_http};
use std::os::unix::net::UnixDatagram;
use std::path::PathBuf;

struct Pipe(PathBuf, UnixDatagram);

impl Pipe {
    fn new() -> Self {
        let path = PathBuf::from(format!("/tmp/ae46-{}.sock", uuid::Uuid::new_v4()));
        let receiver = UnixDatagram::bind(&path).unwrap();
        receiver.set_nonblocking(true).unwrap();
        Self(path, receiver)
    }

    fn frame<const N: usize>(&self) -> [u8; N] {
        let mut bytes = [0u8; 64];
        assert_eq!(self.1.recv(&mut bytes).unwrap(), N);
        bytes[..N].try_into().unwrap()
    }

    fn empty(&self) {
        assert_eq!(
            self.1.recv(&mut [0u8; 64]).unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
    }
}

impl Drop for Pipe {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn check(http: &Pipe, attempt: [u8; 25], seq: u64, kind: u8, endpoint: u8, status: u16) {
    assert_eq!(&attempt[..4], b"AE41");
    assert_eq!(attempt[4..12], seq.to_be_bytes());
    assert_eq!(attempt[20], kind);
    let frame = http.frame::<32>();
    assert_eq!(&frame[..4], b"AE46");
    assert_eq!(frame[4..20], attempt[4..20]);
    let ns = |offset: usize| u64::from_be_bytes(frame[offset..offset + 8].try_into().unwrap());
    assert!(ns(12) > 0 && ns(20) >= ns(12));
    assert_eq!(frame[28..30], [kind, endpoint]);
    assert_eq!(frame[30..], status.to_be_bytes());
}

fn prepare(client: &ArcusTrading, client_id: &str) -> PreparedLimit {
    let market: Market = serde_json::from_value(json!({
        "marketId":1,"marketDisplayName":"BTC-USD","status":"ONLINE","type":"PERPETUAL",
        "baseAsset":"BTC","quoteAsset":"USD","tickSize":"0.1","stepSize":"0.001",
        "minOrderSize":"0.001","maxOrderSize":"10","minOrderNotional":"5"
    }))
    .unwrap();
    client
        .prepare_limit(
            &market,
            LimitOrder {
                side: Side::Buy,
                quantity: Decimal::new(2, 3),
                price: Decimal::new(600005, 1),
                time_in_force: TimeInForce::Ioc,
                reduce_only: true,
                client_id,
            },
        )
        .unwrap()
}

#[tokio::test]
async fn e4_http_distinguishes_placement_receipt_pool_and_body_text() {
    let (meter, events, http) = (Pipe::new(), Pipe::new(), Pipe::new());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let client = local_client(&listener);
    let server = tokio::spawn(async move {
        for (prefix, status) in [
            ("POST /v1/placeOrder?", "202 Accepted"),
            ("GET /v1/order/abc?", "429 Too Many Requests"),
            ("GET /v1/markets ", "200 OK"),
            ("GET /v1/rateLimit?", "429 Too Many Requests"),
            ("POST /v1/cancelOrder?", "429 Too Many Requests"),
            ("POST /v1/scheduleCancel?", "429 Too Many Requests"),
            ("POST /v1/placeOrder?", "429 Too Many Requests"),
        ] {
            let (socket, line, _, _) = read_request(listener.accept().await.unwrap().0).await;
            assert!(line.starts_with(prefix));
            respond(socket, status, json!({
                "clientId":"test-1","orderId":"abc","status":"ACK","message":"not evidence of HTTP 429"
            })).await;
        }
    });
    with_test_http(&meter.0, &events.0, &http.0, async {
        let receipt = client
            .submit_limit(prepare(&client, "test-1"))
            .await
            .unwrap();
        assert_eq!(receipt.http_status, 202);
        assert!(
            client
                .info
                .order_once(&client.signer.account, "abc")
                .await
                .is_err()
        );
        assert!(client.info.markets().await.is_err());
        assert!(client.info.rate_limit_once(ADDRESS, 2).await.is_err());
        assert!(client.cancel_by_client_id(1, "test-2").await.is_err());
        assert!(client.schedule_cancel(Some(1), None).await.is_err());
        let err = client
            .submit_limit(prepare(&client, "test-3"))
            .await
            .unwrap_err();
        assert!(matches!(
            err.downcast_ref::<ExecutionError>(),
            Some(ExecutionError::RateLimited { .. })
        ));
    })
    .await;
    server.await.unwrap();
    for (i, (kind, endpoint, status)) in [
        (12, 1, 202),
        (4, 2, 429),
        (4, 3, 200),
        (4, 5, 429),
        (13, 4, 429),
        (15, 4, 429),
        (12, 1, 429),
    ]
    .into_iter()
    .enumerate()
    {
        check(&http, meter.frame(), i as u64 + 1, kind, endpoint, status);
    }
    meter.empty();
    events.empty();
    http.empty();
}

#[tokio::test]
async fn e4_http_retries_and_out_of_order_heads_never_borrow_a_sequence() {
    let (meter, events, http) = (Pipe::new(), Pipe::new(), Pipe::new());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let client = local_client(&listener);
    let (seen, started) = tokio::sync::oneshot::channel();
    let (release, wait) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(async move {
        // Disconnected attempt, followed by a successful transport retry.
        drop(read_request(listener.accept().await.unwrap().0).await);
        let (socket, _, _, _) = read_request(listener.accept().await.unwrap().0).await;
        respond(socket, "404 Not Found", Value::Null).await;
        let (first, _, _, _) = read_request(listener.accept().await.unwrap().0).await;
        seen.send(()).unwrap();
        let (next, _, _, _) = read_request(listener.accept().await.unwrap().0).await;
        respond(next, "429 Too Many Requests", Value::Null).await;
        wait.await.unwrap();
        respond(first, "404 Not Found", Value::Null).await;
    });
    with_test_http(&meter.0, &events.0, &http.0, async {
        let account = &client.signer.account;
        assert!(client.info.order(account, "abc").await.unwrap().is_none());
        let (result, ()) = tokio::join!(client.info.order_once(account, "def"), async {
            started.await.unwrap();
            assert!(client.info.rate_limit_once(ADDRESS, 2).await.is_err());
            release.send(()).unwrap();
        });
        assert!(result.unwrap().is_none());
    })
    .await;
    server.await.unwrap();
    assert_eq!(meter.frame::<25>()[4..12], 1_u64.to_be_bytes());
    check(&http, meter.frame(), 2, 4, 2, 404);
    let slower = meter.frame();
    check(&http, meter.frame(), 4, 4, 5, 429);
    check(&http, slower, 3, 4, 2, 404);
    meter.empty();
    http.empty();
}

#[tokio::test]
async fn e4_http_missing_socket_never_changes_result_or_creates_an_orphan() {
    let (meter, events, http) = (Pipe::new(), Pipe::new(), Pipe::new());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let client = local_client(&listener);
    let server = tokio::spawn(async move {
        for _ in 0..2 {
            let (socket, _, _, _) = read_request(listener.accept().await.unwrap().0).await;
            respond(socket, "404 Not Found", Value::Null).await;
        }
    });
    let absent = meter.0.with_extension("absent");
    for (requests, responses) in [(&absent, &http.0), (&meter.0, &absent)] {
        let request = client.info.order_once(&client.signer.account, "abc");
        assert!(
            with_test_http(requests, &events.0, responses, request)
                .await
                .unwrap()
                .is_none()
        );
    }
    server.await.unwrap();
    assert_eq!(meter.frame::<25>()[4..12], 1_u64.to_be_bytes());
    meter.empty();
    http.empty();
}

#[tokio::test]
async fn e4_http_observes_headers_before_a_stalled_error_body() {
    let (meter, events, http) = (Pipe::new(), Pipe::new(), Pipe::new());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let client = local_client(&listener);
    let (done, stop) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(async move {
        let (mut socket, _, _, _) = read_request(listener.accept().await.unwrap().0).await;
        socket
            .write_all(b"HTTP/1.1 429 Too Many Requests\r\nContent-Length: 100\r\n\r\n")
            .await
            .unwrap();
        let _ = stop.await;
    });
    let reader = tokio::net::UnixDatagram::from_std(http.1.try_clone().unwrap()).unwrap();
    with_test_http(&meter.0, &events.0, &http.0, async {
        tokio::select! {
            _ = client.cancel_by_client_id(1, "test-4") => panic!("unexpected completed response"),
            ready = reader.readable() => ready.unwrap(),
            _ = tokio::time::sleep(std::time::Duration::from_secs(2)) => panic!("missing HTTP status"),
        }
        // Dropping the pending future cannot turn an observed 429 into a
        // speculative transport timeout or generate a second status.
        check(&http, meter.frame(), 1, 13, 4, 429);
    }).await;
    done.send(()).unwrap();
    server.await.unwrap();
    http.empty();
    meter.empty();
}

#[tokio::test]
async fn e4_http_shutdown_latches_429_without_journal_or_diagnostics_after_cancellation() {
    use std::time::Duration;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let client = local_client(&listener);
    let (release, wait) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(async move {
        let (mut socket, line, _, _) = read_request(listener.accept().await.unwrap().0).await;
        assert!(line.starts_with("POST /v1/placeOrder?"));
        socket
            .write_all(b"HTTP/1.1 429 Too Many Requests\r\nContent-Length: 100\r\n\r\n")
            .await
            .unwrap();
        let _ = wait.await;
    });
    let guard = StopOrderTrace::new(None, false, true);
    let peer = StopOrderTrace::new(None, false, true);
    assert!(!guard.saw_arcus_limit());
    {
        let call = guard.scope(client.submit_limit(prepare(&client, "stop")));
        tokio::pin!(call);
        // Poll the same task without a journal, E4 slot or socket. Once the
        // head is observed the body remains stalled until cancellation.
        tokio::select! {
            _ = &mut call => panic!("unexpected completed response"),
            _ = async { while !guard.saw_arcus_limit() {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }} => {}
            _ = tokio::time::sleep(Duration::from_secs(2)) => panic!("missing 429 latch"),
        }
        assert!(
            tokio::time::timeout(Duration::ZERO, &mut call)
                .await
                .is_err()
        );
    }
    release.send(()).unwrap();
    server.await.unwrap();
    assert!(guard.saw_arcus_limit());
    assert!(!peer.saw_arcus_limit());
}

#[tokio::test]
async fn e4_http_stop_latch_is_scoped_to_physical_status_including_receipt_get() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let client = local_client(&listener);
    let server = tokio::spawn(async move {
        for status in ["429 Too Many Requests", "500 Internal Server Error"] {
            let (socket, line, _, _) = read_request(listener.accept().await.unwrap().0).await;
            assert!(line.starts_with("GET /v1/order/"));
            respond(socket, status, json!({"reason": "HTTP 429"})).await;
        }
    });
    let receipt = StopOrderTrace::new(None, true, true);
    let other = StopOrderTrace::new(None, false, true);
    other
        .scope(async {
            assert!(
                receipt
                    .scope(client.info.order_once(&client.signer.account, "abc"))
                    .await
                    .is_err()
            );
            assert!(
                client
                    .info
                    .order_once(&client.signer.account, "def")
                    .await
                    .is_err()
            );
        })
        .await;
    server.await.unwrap();
    assert!(receipt.saw_arcus_limit());
    assert!(!other.saw_arcus_limit());
}
