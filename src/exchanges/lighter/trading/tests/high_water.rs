//! Durable nonce high-water and post-acknowledgement failure regression tests.

use super::*;

#[tokio::test]
async fn nonce_watchdog_persists_high_water_across_restarts() {
    let temp_dir = TestTempDir::new("aleph-tx-nonce-hw");
    let send_calls = Arc::new(AtomicUsize::new(0));
    let send_calls_srv = Arc::clone(&send_calls);
    let server_maker_nonce = Arc::new(AtomicI64::new(50));
    let server_maker_nonce_srv = Arc::clone(&server_maker_nonce);

    let (url, server) = spawn_watchdog_test_server(move |path, _body| {
        if path.starts_with("/api/v1/nextNonce") {
            let nonce = if path.contains("api_key_index=8") {
                200
            } else {
                server_maker_nonce_srv.load(Ordering::Acquire)
            };
            (200, serde_json::json!({"nonce": nonce}).to_string())
        } else if path == "/api/v1/sendTx" {
            let n = send_calls_srv.fetch_add(1, Ordering::AcqRel);
            (
                200,
                serde_json::json!({"code": 200, "tx_hash": format!("tx-{n}")}).to_string(),
            )
        } else if path == "/api/v1/sendTxBatch" {
            let n = send_calls_srv.fetch_add(1, Ordering::AcqRel);
            (
                200,
                serde_json::json!({
                    "code": 200,
                    "tx_hash": [format!("b-{n}-0"), format!("b-{n}-1")]
                })
                .to_string(),
            )
        } else {
            panic!("unexpected path {path}");
        }
    })
    .await;

    let order = OrderParams {
        size: 0.01,
        price: 2000.0,
        side: Side::Buy,
        order_type: OrderType::PostOnly,
        reduce_only: false,
    };

    // Session 1 commits nonce 50 (single), 51..=52 (batch), and 200 (cancel lane).
    {
        let trading1 = LighterTrading::mock_multi_lane_test_client(&url, 10, 7, Some(8), None)
            .with_nonce_high_water_dir(&temp_dir.0)
            .unwrap();
        trading1.place_order(order.clone()).await.unwrap();
        trading1
            .place_batch(BatchOrderParams {
                bid_price: 1995.0,
                ask_price: 2005.0,
                bid_size: 0.01,
                ask_size: 0.01,
            })
            .await
            .unwrap();
        trading1.cancel_order(901).await.unwrap();
    }

    let maker_hw_file = temp_dir
        .0
        .join("lighter_nonce_hw_chain_304_acct_10_key_7.json");
    let cancel_hw_file = temp_dir
        .0
        .join("lighter_nonce_hw_chain_304_acct_10_key_8.json");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&maker_hw_file)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        assert_eq!(
            std::fs::metadata(&cancel_hw_file)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
    }
    let maker_disk: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&maker_hw_file).unwrap()).unwrap();
    assert_eq!(maker_disk["chain_id"], 304);
    assert_eq!(maker_disk["api_key_index"], 7);
    assert_eq!(maker_disk["highest_committed_nonce"], 52);
    let cancel_disk: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&cancel_hw_file).unwrap()).unwrap();
    assert_eq!(cancel_disk["chain_id"], 304);
    assert_eq!(cancel_disk["api_key_index"], 8);
    assert_eq!(cancel_disk["highest_committed_nonce"], 200);

    // No leftover temporary staging files after atomic rename.
    for entry in std::fs::read_dir(&temp_dir.0).unwrap() {
        let name = entry.unwrap().file_name().to_string_lossy().into_owned();
        assert!(!name.contains(".tmp."), "leftover temp file {name}");
    }

    // Session 2 (restart): loads persisted high-water = 52; rejects stale server nonce 52.
    let trading2 = LighterTrading::mock_multi_lane_test_client(&url, 10, 7, Some(8), None)
        .with_nonce_high_water_dir(&temp_dir.0)
        .unwrap();
    assert_eq!(
        trading2
            .maker_lane
            .lock_watchdog()
            .unwrap()
            .highest_committed_nonce(),
        Some(52)
    );
    server_maker_nonce.store(52, Ordering::Release);
    let calls_before = send_calls.load(Ordering::Acquire);
    let err = trading2.place_order(order.clone()).await.unwrap_err();
    assert!(
        err.to_string().contains("regressed or already-committed"),
        "{err}"
    );
    assert_eq!(send_calls.load(Ordering::Acquire), calls_before);

    // Server advances to 53 -> Session 2 commits and updates persisted file to 53.
    server_maker_nonce.store(53, Ordering::Release);
    trading2.place_order(order).await.unwrap();
    let maker_disk2: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&maker_hw_file).unwrap()).unwrap();
    assert_eq!(maker_disk2["chain_id"], 304);
    assert_eq!(maker_disk2["highest_committed_nonce"], 53);

    // Corrupt / mismatched / unknown-field / negative / unwritable high-water state fails closed.
    let mut corrupt_wd = NonceReuseWatchdog::new("maker", 7);
    let corrupt_path = temp_dir.0.join("corrupt.json");
    std::fs::write(&corrupt_path, "{bad json").unwrap();
    assert!(corrupt_wd.attach_high_water_path(corrupt_path).is_err());

    let mismatch_path = temp_dir.0.join("mismatch.json");
    std::fs::write(
        &mismatch_path,
        serde_json::json!({
            "chain_id": 304,
            "api_key_index": 99,
            "highest_committed_nonce": 1
        })
        .to_string(),
    )
    .unwrap();
    assert!(corrupt_wd.attach_high_water_path(mismatch_path).is_err());

    let chain_mismatch_path = temp_dir.0.join("chain_mismatch.json");
    std::fs::write(
        &chain_mismatch_path,
        serde_json::json!({
            "chain_id": 300,
            "api_key_index": 7,
            "highest_committed_nonce": 1
        })
        .to_string(),
    )
    .unwrap();
    assert!(
        corrupt_wd
            .attach_high_water_path(chain_mismatch_path)
            .is_err()
    );

    let legacy_missing_chain_path = temp_dir.0.join("legacy_missing_chain.json");
    std::fs::write(
        &legacy_missing_chain_path,
        serde_json::json!({
            "api_key_index": 7,
            "highest_committed_nonce": 1
        })
        .to_string(),
    )
    .unwrap();
    assert!(
        corrupt_wd
            .attach_high_water_path(legacy_missing_chain_path)
            .is_err()
    );

    let unknown_field_path = temp_dir.0.join("unknown_field.json");
    std::fs::write(
        &unknown_field_path,
        serde_json::json!({
            "chain_id": 304,
            "api_key_index": 7,
            "highest_committed_nonce": 1,
            "extra": true
        })
        .to_string(),
    )
    .unwrap();
    assert!(
        corrupt_wd
            .attach_high_water_path(unknown_field_path)
            .is_err()
    );

    let negative_path = temp_dir.0.join("negative.json");
    std::fs::write(
        &negative_path,
        serde_json::json!({
            "chain_id": 304,
            "api_key_index": 7,
            "highest_committed_nonce": -1
        })
        .to_string(),
    )
    .unwrap();
    assert!(corrupt_wd.attach_high_water_path(negative_path).is_err());

    let regular_file = temp_dir.0.join("not_a_dir");
    std::fs::write(&regular_file, b"occupied").unwrap();
    assert!(
        corrupt_wd
            .attach_high_water_path(regular_file.join("hw.json"))
            .is_err()
    );

    server.abort();
}

#[test]
fn ws_confirmed_order_persistence_failure_remains_uncertain() {
    let temp_dir = TestTempDir::new("ws-confirmed-order");
    let trading =
        LighterTrading::mock_multi_lane_test_client("http://127.0.0.1:9", 10, 7, None, None);
    let lane = &trading.maker_lane;
    let blocked_parent = temp_dir.0.join("blocked_parent");
    lane.lock_watchdog()
        .unwrap()
        .attach_high_water_path(blocked_parent.join("hw.json"))
        .unwrap();
    std::fs::write(&blocked_parent, b"blocker").unwrap();
    let d = test_intent_digest(7, 1, 100, 200);
    lane.guard_before_sign(1, d).unwrap();

    let err = lane.commit_confirmed_ws_order(1).unwrap_err();
    assert!(is_uncertain(&err), "confirmed order misclassified: {err}");
    assert_eq!(
        lane.lock_watchdog().unwrap().highest_committed_nonce(),
        Some(1)
    );
}
