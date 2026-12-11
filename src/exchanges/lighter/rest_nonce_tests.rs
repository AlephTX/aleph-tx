use super::trading::LighterTrading;
use crate::exchange::{OrderParams, OrderType, Side};
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;

#[tokio::test]
async fn rest_invalid_nonce_releases_pending_digest_for_later_reuse_at_same_nonce() {
    let (trading, hits, server) =
        scripted_rest(vec![NEXT5, ("/sendTx ", Some(INVALID)), NEXT3, OK, OK, OK]).await;
    let ioc = OrderParams {
        size: 0.1,
        price: 130.0,
        side: Side::Buy,
        order_type: OrderType::Ioc,
        reduce_only: false,
    };
    // Send 0 fails at nonce 5 with 21104 InvalidNonce, releasing pending digest 5.
    let err = trading.place_order(ioc.clone()).await.unwrap_err();
    assert!(err.to_string().contains("21104"), "{err:#}");
    // Resync picks up authoritative nextNonce = 3 and advances cleanly through 3 -> 4 -> 5.
    for _ in 0..3 {
        trading.place_order(ioc.clone()).await.unwrap();
    }
    assert_eq!(hits.load(Ordering::SeqCst), 6);
    server.await.unwrap();
}

async fn scripted_rest(
    steps: Vec<(&'static str, Option<&'static str>)>,
) -> (
    LighterTrading,
    Arc<AtomicUsize>,
    tokio::task::JoinHandle<()>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let count = Arc::new(AtomicUsize::new(0));
    let observed = count.clone();
    let task = tokio::spawn(async move {
        for (path, reply) in steps {
            let (stream, _) = listener.accept().await.unwrap();
            let mut sock = BufReader::new(stream);
            let mut line = String::new();
            sock.read_line(&mut line).await.unwrap();
            assert!(line.contains(path), "unexpected request line {line}");
            let mut length = 0;
            loop {
                line.clear();
                assert!(sock.read_line(&mut line).await.unwrap() > 0);
                if line.trim().is_empty() {
                    break;
                }
                if let Some((name, value)) = line.split_once(':')
                    && name.eq_ignore_ascii_case("Content-Length")
                {
                    length = value.trim().parse().unwrap();
                }
            }
            sock.read_exact(&mut vec![0; length]).await.unwrap();
            observed.fetch_add(1, Ordering::SeqCst);
            if let Some(body) = reply {
                let response = format!(
                    "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                );
                sock.get_mut().write_all(response.as_bytes()).await.unwrap();
            } else {
                // Keep the connection open without an ACK while the caller drops its timed-out future.
                tokio::spawn(async move {
                    tokio::time::sleep(std::time::Duration::from_secs(3)).await;
                    drop(sock);
                });
            }
        }
    });
    (
        LighterTrading::mock_multi_lane_test_client(&url, 10, 7, None, None),
        count,
        task,
    )
}

const NEXT5: (&str, Option<&str>) = ("/nextNonce", Some(r#"{"code":200,"nonce":5}"#));
const NEXT3: (&str, Option<&str>) = ("/nextNonce", Some(r#"{"code":200,"nonce":3}"#));
const OK: (&str, Option<&str>) = ("/sendTx ", Some(r#"{"code":200,"tx_hash":"synthetic"}"#));
const INVALID: &str = r#"{"code":21104,"message":"invalid nonce"}"#;

#[tokio::test]
async fn prior_timeout_then_invalid_nonce_keeps_digest_across_a_lower_cursor() {
    use crate::error::TradingError;
    let (trading, hits, server) = scripted_rest(vec![
        NEXT5,
        ("/sendTx ", None),
        NEXT5,
        ("/sendTx ", Some(INVALID)),
        NEXT3,
        OK,
        OK,
        OK,
    ])
    .await;
    let never_acknowledged = tokio::time::timeout(
        std::time::Duration::from_millis(400),
        trading.cancel_order(41),
    )
    .await;
    assert!(never_acknowledged.is_err());
    assert_eq!(hits.load(Ordering::SeqCst), 2);
    let err = trading
        .cancel_order(41)
        .await
        .expect_err("the retry reply cannot resolve the timed-out original");
    assert!(matches!(
        err.downcast_ref::<TradingError>(),
        Some(TradingError::SubmissionUncertain(_))
    ));
    assert_eq!(hits.load(Ordering::SeqCst), 4);
    trading.cancel_order(11).await.unwrap(); // venue-corrected nonce 3
    trading.cancel_order(12).await.unwrap(); // nonce 4
    assert!(trading.cancel_order(99).await.is_err()); // original cancel(41) still binds nonce 5
    assert_eq!(hits.load(Ordering::SeqCst), 7);
    trading.cancel_order(41).await.unwrap();
    server.await.unwrap();
}

#[tokio::test]
async fn batch_invalid_nonce_cannot_release_either_order_on_rest_rollback() {
    use crate::error::TradingError;
    use crate::exchange::BatchOrderParams;
    for rollback in [true, false] {
        let mut steps = vec![NEXT5, ("/sendTxBatch ", Some(INVALID))];
        if rollback {
            steps.extend([NEXT3, OK, OK]);
        } else {
            steps.push(("/nextNonce", Some(r#"{"code":200,"nonce":6}"#)));
        }
        let expected_reads = steps.len();
        let (trading, hits, server) = scripted_rest(steps).await;
        let err = trading
            .place_batch(BatchOrderParams {
                bid_price: 1995.,
                ask_price: 2005.,
                bid_size: 0.01,
                ask_size: 0.01,
            })
            .await
            .unwrap_err();
        assert!(matches!(
            err.downcast_ref::<TradingError>(),
            Some(TradingError::SubmissionUncertain(_))
        ));
        if rollback {
            trading.cancel_order(11).await.unwrap();
            trading.cancel_order(12).await.unwrap();
        }
        // At nonce 5 after rollback or directly at 6, the new cancel conflicts with a submitted batch item.
        assert!(
            trading
                .cancel_order(99)
                .await
                .unwrap_err()
                .to_string()
                .contains("conflicting payload")
        );
        assert_eq!(hits.load(Ordering::SeqCst), expected_reads);
        server.await.unwrap();
    }
}
