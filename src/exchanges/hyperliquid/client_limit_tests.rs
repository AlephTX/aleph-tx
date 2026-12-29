use super::*;

#[tokio::test]
async fn shutdown_hl_order_and_cancel_latch_429_without_waiting_for_body() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio::time::timeout;
    for kind in ["order", "cancel"] {
        let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", server.local_addr().unwrap());
        let info = HyperliquidInfo::new(Network::Testnet)
            .unwrap()
            .with_test_url(url);
        let client = HyperliquidTrading::unsigned_for_test(info);
        let action = json!({"type":kind});
        let prepared = client.prepare(&action, kind, 1, None).await.unwrap();
        let stalled = async {
            let (mut stream, _) = server.accept().await.unwrap();
            let mut data = [0; 2048];
            assert!(stream.read(&mut data).await.unwrap() > 0);
            stream
                .write_all(b"HTTP/1.1 429 Too Many Requests\r\nContent-Length: 100\r\n\r\n")
                .await
                .unwrap();
            // A retry or a wait for the body must fail the test.
            let _ = server.accept().await.unwrap();
            panic!("unexpected retry");
        };
        let err = timeout(Duration::from_secs(2), async {
            tokio::select! {
                _ = stalled => unreachable!(),
                result = prepared.send() => result.unwrap_err(),
            }
        })
        .await
        .expect("must return on headers");
        assert!(matches!(err.downcast_ref::<SubmissionError>(),
            Some(SubmissionError::Uncertain(detail)) if detail.contains("HTTP 429")));
    }
}
