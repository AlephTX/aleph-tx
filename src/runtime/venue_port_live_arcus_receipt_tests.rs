//! Order identity and receipt conflict boundaries.
use super::*;

#[tokio::test]
async fn modify_cancel_blocks_receipt_recovery_and_vwap_without_reading_a_replacement() {
    let calls = Arc::new(AtomicUsize::new(0));
    let observed = calls.clone();
    let url = mock_status_exchange(move |path, _| {
        assert_eq!(path, "/v1/order/test-id");
        let first = observed.fetch_add(1, Ordering::SeqCst) == 0;
        (
            "200 OK",
            json!({
                "orderId":"test-id", "clientId":"fixture-reduction", "marketId":53,
                "side":"SELL", "status":if first {"CANCELED"} else {"FILLED"},
                "price":"10", "originalSize":"1", "remainingSize":if first {"0.5"} else {"0"},
                "cancelReason":if first {Some("MODIFY_CANCELED")} else {None},
                "updatedAt":1_800_000_000_000_000_u64
            }),
        )
    })
    .await;
    let port = live_arcus_port(&format!("0x{}", "65".repeat(20)), url);
    let req = reduction();
    let oid = Some("test-id");
    assert_eq!(
        vwap::poll_arcus_order_receipt_with_budget(
            &port,
            &req,
            "test-id",
            req.qty,
            req.limit_price,
            &[0; 3],
            Duration::from_secs(1)
        )
        .await,
        vwap::ArcusReceiptPollOutcome::Uncertain(lineage::CONFLICT)
    );
    for resolved in [false, true] {
        assert!(
            port.query_order_terminal_inner(&req.client_order_id, oid, resolved)
                .await
                .is_err()
        );
    }
    for known in [oid, None] {
        assert!(
            port.lookup_recovery(&req, known, 53, aleph_domain::JournalNs(1))
                .await
                .is_err()
        );
    }
    assert_eq!(port.resolve_fill_vwap("test-id", Decimal::ONE).await, None);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    let limited = port.checked_receipt(VenueOrderResult {
        client_order_id: req.client_order_id,
        exchange_order_id: Some("test-id".into()),
        status: VenueOrderStatus::UncertainTimeout,
        filled_qty: Decimal::ZERO,
        avg_fill_price: None,
        reason: Some("arcus_receipt_rate_limited".into()),
    });
    assert_eq!(
        limited.reason.as_deref(),
        Some("arcus_receipt_rate_limited")
    );
}

#[tokio::test]
async fn known_conflict_never_reaches_journal_or_wire() {
    let calls = Arc::new(AtomicUsize::new(0));
    let observed = calls.clone();
    let url = mock_status_exchange(move |_, _| {
        observed.fetch_add(1, Ordering::SeqCst);
        ("429 Too Many Requests", Value::Null)
    })
    .await;
    let port = live_arcus_port(&format!("0x{}", "65".repeat(20)), url);
    let req = reduction();
    port.conflicts
        .lock()
        .unwrap()
        .record("o", Some(&req.client_order_id));
    let mut called = false;
    let outcome = port
        .submit_with_journal(&req, &mut |_, _| {
            called = true;
            Ok(())
        })
        .await;
    assert!(outcome.is_err());
    assert!(!called);
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn conflict_arriving_during_journal_prevents_transmission() {
    let calls = Arc::new(AtomicUsize::new(0));
    let observed = calls.clone();
    let url = mock_status_exchange(move |_, _| {
        observed.fetch_add(1, Ordering::SeqCst);
        ("429 Too Many Requests", Value::Null)
    })
    .await;
    let port = live_arcus_port(&format!("0x{}", "67".repeat(20)), url);
    let req = reduction();
    let mut journals = 0;
    let err = port
        .submit_with_journal(&req, &mut |wire, _| {
            journals += 1;
            port.conflicts
                .lock()
                .unwrap()
                .record("o", Some(&wire.client_order_id));
            Ok(())
        })
        .await
        .unwrap_err();
    assert_eq!(err.to_string(), lineage::CONFLICT);
    assert_eq!(journals, 1);
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}
