use super::trading::LighterTrading;
use crate::exchange::{OrderParams, OrderType, Side};
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

#[tokio::test]
async fn rest_invalid_nonce_releases_pending_digest_for_later_reuse_at_same_nonce() {
    let http_hits = Arc::new(AtomicUsize::new(0));
    let http_hits_bg = Arc::clone(&http_hits);
    let rest_send_hits = Arc::new(AtomicUsize::new(0));
    let rest_send_hits_bg = Arc::clone(&rest_send_hits);
    let http_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let http_addr = http_listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = http_listener.accept().await {
            let mut buf = [0_u8; 4096];
            let nread = sock.read(&mut buf).await.unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..nread]);
            let body = if req.contains("/api/v1/nextNonce") {
                let hit = http_hits_bg.fetch_add(1, Ordering::SeqCst);
                if hit == 0 {
                    r#"{"code":200,"nonce":5}"#.to_owned()
                } else {
                    r#"{"code":200,"nonce":3}"#.to_owned()
                }
            } else {
                let send_idx = rest_send_hits_bg.fetch_add(1, Ordering::SeqCst);
                if send_idx == 0 {
                    // Reject initial REST submission at nonce 5 with typed 21104 InvalidNonce.
                    r#"{"code":21104,"message":"invalid nonce"}"#.to_owned()
                } else {
                    format!(r#"{{"code":200,"tx_hash":"0xrest{send_idx}"}}"#)
                }
            };
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            );
            let _ = sock.write_all(resp.as_bytes()).await;
        }
    });

    let trading = LighterTrading::mock_multi_lane_test_client(
        &format!("http://{http_addr}"),
        110,
        5,
        None,
        None,
    );
    let ioc = OrderParams {
        size: 0.1,
        price: 130.0,
        side: Side::Buy,
        order_type: OrderType::Ioc,
        reduce_only: false,
    };
    // Send 0 fails at nonce 5 with 21104 InvalidNonce, releasing pending digest 5.
    assert!(trading.place_order(ioc.clone()).await.is_err());
    // Resync picks up authoritative nextNonce = 3 and advances cleanly through 3 -> 4 -> 5.
    for _ in 0..3 {
        assert!(trading.place_order(ioc.clone()).await.is_ok());
    }
    assert_eq!(http_hits.load(Ordering::SeqCst), 2);
    assert_eq!(rest_send_hits.load(Ordering::SeqCst), 4);
}
