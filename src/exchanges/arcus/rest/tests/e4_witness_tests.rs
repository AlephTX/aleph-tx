//! Real reqwest transports over loopback, with independent Unix datagrams.
use super::*;
use crate::order_budget::rest_load::{StopOrderTrace, with_test_http, with_test_witness};
use std::os::unix::net::UnixDatagram;
use std::path::PathBuf;

struct Pipe(PathBuf, UnixDatagram);

impl Pipe {
    fn new() -> Self {
        let path = PathBuf::from(format!("/tmp/ae47-{}.sock", uuid::Uuid::new_v4()));
        let socket = UnixDatagram::bind(&path).unwrap();
        socket.set_nonblocking(true).unwrap();
        Self(path, socket)
    }

    fn frame<const N: usize>(&self) -> [u8; N] {
        let mut buf = [0; 64];
        assert_eq!(self.1.recv(&mut buf).unwrap(), N);
        buf[..N].try_into().unwrap()
    }

    fn empty(&self) {
        assert_eq!(
            self.1.recv(&mut [0; 64]).unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
    }
}

impl Drop for Pipe {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn order(client: &ArcusTrading, reduce_only: bool) -> PreparedLimit {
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
                reduce_only,
                client_id: "test-1",
            },
        )
        .unwrap()
}

#[tokio::test]
async fn e4_witness_same_instant_and_only_proven_placement_and_receipt() {
    let [meter, events, http, witness] = std::array::from_fn(|_| Pipe::new());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let client = local_client(&listener);
    let server = tokio::spawn(async move {
        for status in [
            "202 Accepted",
            "404 Not Found",
            "404 Not Found",
            "429 Too Many Requests",
            "429 Too Many Requests",
            "404 Not Found",
            "429 Too Many Requests",
        ] {
            let (socket, _, _, _) = read_request(listener.accept().await.unwrap().0).await;
            respond(
                socket,
                status,
                json!({"clientId":"test-1","orderId":"x%2Fy","status":"ACK"}),
            )
            .await;
        }
    });
    with_test_http(
        &meter.0,
        &events.0,
        &http.0,
        with_test_witness(&witness.0, async {
            let trace = StopOrderTrace::new(Some(15), true, true);
            let account = &client.signer.account;
            trace
                .scope(async {
                    trace.arm();
                    client.submit_limit(order(&client, true)).await.unwrap();
                    client.info.order_once(account, "x/y").await.unwrap();
                    client
                        .info
                        .order_once(&Account::new(ADDRESS, 0).unwrap(), "x%2Fy")
                        .await
                        .unwrap();
                    assert!(client.info.order_once(account, "x%2Fy").await.is_err());
                    assert!(client.info.rate_limit(ADDRESS, 2).await.is_err());
                })
                .await;
            client.info.order_once(account, "x%2Fy").await.unwrap();
            let unarmed = StopOrderTrace::new(Some(16), false, true);
            assert!(
                unarmed
                    .scope(client.submit_limit(order(&client, true)))
                    .await
                    .is_err()
            );
        }),
    )
    .await;
    server.await.unwrap();
    let phase = events.frame::<48>();
    assert_eq!(&phase[..4], b"AE43");
    assert_eq!(&phase[28..32], &[12, 15, 1, 1]);
    for (i, (route, scope, status)) in [
        ([12, 2, 1], 1, 202u16),
        ([4, 1, 2], 0, 404),
        ([4, 1, 2], 0, 404),
        ([4, 1, 2], 2, 429),
        ([4, 1, 5], 0, 429),
        ([4, 1, 2], 0, 404),
        ([12, 2, 1], 0, 429),
    ]
    .into_iter()
    .enumerate()
    {
        let attempt = meter.frame::<25>();
        let header = http.frame::<32>();
        let frame = witness.frame::<44>();
        assert_eq!(&frame[..4], b"AE47");
        assert_eq!(frame[4..12], (i as u64 + 1).to_be_bytes());
        assert_eq!(frame[4..20], attempt[4..20]);
        assert_eq!(frame[4..28], header[4..28]);
        if i == 0 {
            assert_eq!(frame[4..20], phase[4..20]);
        }
        assert_eq!(frame[28..36], u64::from(scope != 0).to_be_bytes());
        assert_eq!(frame[36..39], route);
        assert_eq!(
            frame[39..42],
            if scope == 0 {
                [0, 255, 255]
            } else {
                [scope, 15, 1]
            }
        );
        assert_eq!(frame[42..], status.to_be_bytes());
    }
    for pipe in [&meter, &events, &http, &witness] {
        pipe.empty();
    }
}

#[tokio::test]
async fn e4_witness_missing_event_or_invalid_receipt_cannot_bind_lookup() {
    for (missing_event, reduce_only) in [(true, true), (false, true), (false, false)] {
        let [meter, events, http, witness] = std::array::from_fn(|_| Pipe::new());
        if missing_event {
            std::fs::remove_file(&events.0).unwrap();
        }
        std::fs::remove_file(&http.0).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = local_client(&listener);
        let server = tokio::spawn(async move {
            let (socket, _, _, _) = read_request(listener.accept().await.unwrap().0).await;
            respond(
                socket,
                "202 Accepted",
                json!({"clientId":"wrong","orderId":"abc","status":"ACK"}),
            )
            .await;
            let (socket, _, _, _) = read_request(listener.accept().await.unwrap().0).await;
            respond(socket, "429 Too Many Requests", Value::Null).await;
        });
        with_test_http(
            &meter.0,
            &events.0,
            &http.0,
            with_test_witness(&witness.0, async {
                let trace = StopOrderTrace::new(Some(1), false, true);
                trace
                    .scope(async {
                        trace.arm();
                        assert!(
                            client
                                .submit_limit(order(&client, reduce_only))
                                .await
                                .is_err()
                        );
                        assert!(
                            client
                                .info
                                .order_once(&client.signer.account, "abc")
                                .await
                                .is_err()
                        );
                    })
                    .await;
            }),
        )
        .await;
        server.await.unwrap();
        let bound = !missing_event && reduce_only;
        let post = witness.frame::<44>();
        assert_eq!(post[39..42], if bound { [1, 1, 0] } else { [0, 255, 255] });
        let get = witness.frame::<44>();
        assert_eq!(get[28..36], [0; 8]);
        assert_eq!(get[36..42], [4, 1, 2, 0, 255, 255]);
        assert_eq!(get[42..], 429u16.to_be_bytes());
        http.empty();
        witness.empty();
    }
}

#[tokio::test]
async fn e4_witness_classifies_executed_request_even_if_declared_route_was_wrong() {
    let [meter, events, http, witness] = std::array::from_fn(|_| Pipe::new());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let client = local_client(&listener);
    let server = tokio::spawn(async move {
        let (socket, line, _, _) = read_request(listener.accept().await.unwrap().0).await;
        assert!(line.starts_with("GET /v1/markets "));
        respond(socket, "429 Too Many Requests", Value::Null).await;
    });
    with_test_http(
        &meter.0,
        &events.0,
        &http.0,
        with_test_witness(&witness.0, async {
            let mut token = ArcusHttp::post(false, "/v1/placeOrder");
            let actual = client
                .info
                .client
                .get(format!("{}/v1/markets", client.info.base_url));
            let response = token.send(actual, || true).await.unwrap();
            assert!(token.received(&response).is_none());
        }),
    )
    .await;
    server.await.unwrap();
    let primary = http.frame::<32>();
    let other = witness.frame::<44>();
    assert_eq!(primary[4..28], other[4..28]);
    assert_eq!(primary[28..30], [12, 1]);
    assert_eq!(other[36..42], [12, 1, 3, 0, 255, 255]);
    assert_eq!(other[42..], 429u16.to_be_bytes());
}

#[tokio::test]
async fn e4_witness_recovery_requires_an_eligible_parent_and_exact_receipt() {
    use crate::order_budget::rest_load::ReceiptGap;
    for (gap, known, oid, account_matches, expected) in [
        (ReceiptGap::Unknown, true, "order-a", true, true),
        (ReceiptGap::Deadline, false, "order-a", true, false),
        (ReceiptGap::Unknown, true, "order-b", true, false),
        (ReceiptGap::Unknown, true, "order-a", false, false),
        (ReceiptGap::Limited, true, "order-a", true, false),
    ] {
        let [meter, events, http, witness] = std::array::from_fn(|_| Pipe::new());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = local_client(&listener);
        let server = tokio::spawn(async move {
            let (socket, _, _, _) = read_request(listener.accept().await.unwrap().0).await;
            respond(
                socket,
                "202 Accepted",
                json!({
                    "clientId":"test-1", "orderId":"order-a", "status":"ACK"
                }),
            )
            .await;
            let (socket, _, _, _) = read_request(listener.accept().await.unwrap().0).await;
            respond(socket, "200 OK", json!({
                "orderId":oid, "marketId":1, "side":"BUY", "status":"FILLED", "updatedAt":1000,
                "price":"60000", "originalSize":"0.002", "remainingSize":"0", "clientId":"test-1"
            })).await;
        });
        with_test_http(
            &meter.0,
            &events.0,
            &http.0,
            with_test_witness(&witness.0, async {
                let trace = StopOrderTrace::new(Some(15), false, true);
                trace
                    .scope(async {
                        trace.arm();
                        client.submit_limit(order(&client, true)).await.unwrap();
                    })
                    .await;
                trace.gap(gap);
                // Inject a GET directly in the test, even for an ineligible
                // parent. No unrelated request should gain a stop association.
                let wrong = Account::new(ADDRESS, 0).unwrap();
                let account = if account_matches {
                    &client.signer.account
                } else {
                    &wrong
                };
                let lookup = trace.recovery_latch(known);
                assert!(
                    lookup
                        .scope(client.info.order_once(account, oid))
                        .await
                        .unwrap()
                        .is_some()
                );
                if expected || matches!(gap, ReceiptGap::Limited) {
                    trace.terminal(Decimal::ONE, Decimal::ONE, true);
                }
            }),
        )
        .await;
        server.await.unwrap();
        let parent = witness.frame::<44>();
        let get = witness.frame::<44>();
        assert_eq!(parent[39..42], [1, 15, 0]);
        assert_eq!(get[36..39], [4, 1, 2]);
        assert_eq!(get[42..], 200u16.to_be_bytes());
        assert_eq!(events.frame::<48>()[31], 1);
        let missing = events.frame::<48>();
        assert_eq!(missing[31], gap as u8);
        if expected {
            assert_eq!(get[28..36], parent[4..12]);
            assert_eq!(get[39..42], [2, 15, 0]);
            let terminal = events.frame::<48>();
            assert_eq!(terminal[31], 6);
            assert_eq!(terminal[4..20], parent[4..20]);
            assert!(missing[20..28] <= get[12..20] && get[20..28] <= terminal[20..28]);
        } else {
            assert_eq!(get[28..36], 0u64.to_be_bytes());
            assert_eq!(get[39..42], [0, 255, 255]);
        }
        events.empty();
    }
}
