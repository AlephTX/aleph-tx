use super::*;

#[tokio::test]
async fn stale_open_snapshot_does_not_reissue_a_confirmed_or_rate_limited_cancel() {
    for (first_reply, expected_requests) in [
        (json!("success"), 1),
        (json!({"error": "Too many cumulative requests sent"}), 1),
        (json!({"error": "Order not found"}), 2),
    ] {
        let cloid = crate::execution::types::HyperliquidCloid::format(1, 91).to_string();
        let open = json!([{
            "coin": EntropyLighterConfig::default().hl_coin, "side": "A", "limitPx": "130.00",
            "sz": "0.15", "oid": 91, "timestamp": 10_000, "cloid": cloid, "origSz": "0.15"
        }]);
        let sends = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&sends);
        let (url, server) = spawn_mock_json(move |ep, body| {
            let req: serde_json::Value = serde_json::from_str(body).unwrap();
            let response = match (ep, req["type"].as_str()) {
                ("/info", Some("orderStatus")) => json!({"status": "unknownOid"}).to_string(),
                ("/info", Some("openOrders" | "frontendOpenOrders")) => open.to_string(),
                ("/info", Some("clearinghouseState")) => {
                    hl_state(&EntropyLighterConfig::default().hl_coin, Some("0.15"), 10_000)
                }
                ("/exchange", _) => {
                    assert_eq!(req["action"]["type"], "cancelByCloid");
                    let status = if count.fetch_add(1, Ordering::Relaxed) == 0 {
                        first_reply.clone()
                    } else {
                        json!("success")
                    };
                    json!({"status": "ok", "response": {"type": "cancel", "data": {"statuses": [status]}}}).to_string()
                }
                _ => panic!("unexpected mock endpoint"),
            };
            (200, "OK", response)
        }).await;

        let mut harness = TestHarness::new("cancel_receipts", url, "http://127.0.0.1:9");
        let outcome = harness.run_reconcile(&cloid, "lost ack", None, 4).await;
        assert!(matches!(outcome, Err(LegDispatchError::Uncertain { .. })));
        assert_eq!(sends.load(Ordering::Relaxed), expected_requests);
        server.abort();
        let _ = std::fs::remove_file(&harness.jpath);
    }
}
