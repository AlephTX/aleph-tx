use super::*;
use rust_decimal::Decimal;
use serde::Serialize;
use serde_json::json;
use std::str::FromStr;
use std::sync::atomic::AtomicU64;

// Public, deliberately insecure SDK test fixture; never use this key for funds.
// https://github.com/hyperliquid-dex/hyperliquid-python-sdk/blob/master/tests/signing_test.py
const SDK_TEST_KEY: &str = "0x0123456789012345678901234567890123456789012345678901234567890123";
const CLOID: &str = "0x00000000000000000000000000000001";

#[test]
fn approved_agent_lookup_uses_the_ethereum_address() {
    let key = format!("{:064x}", 1);
    assert_eq!(
        HyperliquidSigner::from_private_key(&key).unwrap().address(),
        "0x7e5f4552091a69125d5dfcb7b8c2659029395bdf"
    );
}

fn decimal(value: &str) -> Decimal {
    Decimal::from_str(value).unwrap()
}
fn asset(sz_decimals: u32) -> PerpAsset {
    PerpAsset {
        name: "ETH".into(),
        sz_decimals,
        max_leverage: 20,
        is_delisted: false,
        growth_mode: None,
        deployer_fee_scale: None,
    }
}
fn order(price: &str, size: &str) -> PerpOrder {
    PerpOrder {
        is_buy: true,
        limit_price: decimal(price),
        size: decimal(size),
        reduce_only: false,
        time_in_force: TimeInForce::Gtc,
        client_order_id: None,
    }
}
fn sdk_order(with_cloid: bool) -> OrderAction {
    let mut order = order("100", "100");
    if with_cloid {
        order.client_order_id = Some(CLOID.into());
    }
    OrderAction::new(vec![OrderWire::new(1, &asset(4), &order).unwrap()]).unwrap()
}

#[test]
fn action_hash_matches_official_sdk_production_vector() {
    let mut request = order("1670.1", "0.0147");
    request.time_in_force = TimeInForce::Ioc;
    let action = OrderAction::new(vec![OrderWire::new(4, &asset(4), &request).unwrap()]).unwrap();
    assert_eq!(
        hex::encode(action_hash(&action, None, 1_677_777_606_040, None).unwrap()),
        "0fcbeda5ae3c4950a548021552a4fea2226858c4453571bf3f24ba017eac2908"
    );
}

#[test]
fn signatures_match_official_sdk_network_and_cloid_vectors() {
    let signer = HyperliquidSigner::from_private_key(SDK_TEST_KEY).unwrap();
    let vectors = [
        (
            Network::Mainnet,
            false,
            "0xd65369825a9df5d80099e513cce430311d7d26ddf477f5b3a33d2806b100d78e",
            "0x2b54116ff64054968aa237c20ca9ff68000f977c93289157748a3162b6ea940e",
            28,
        ),
        (
            Network::Testnet,
            false,
            "0x82b2ba28e76b3d761093aaded1b1cdad4960b3af30212b343fb2e6cdfa4e3d54",
            "0x6b53878fc99d26047f4d7e8c90eb98955a109f44209163f52d8dc4278cbbd9f5",
            27,
        ),
        (
            Network::Mainnet,
            true,
            "0x41ae18e8239a56cacbc5dad94d45d0b747e5da11ad564077fcac71277a946e3",
            "0x3c61f667e747404fe7eea8f90ab0e76cc12ce60270438b2058324681a00116da",
            27,
        ),
        (
            Network::Testnet,
            true,
            "0xeba0664bed2676fc4e5a743bf89e5c7501aa6d870bdb9446e122c9466c5cd16d",
            "0x7f3e74825c9114bc59086f1eebea2928c190fdfbfde144827cb02b85bbe90988",
            28,
        ),
    ];
    for (network, with_cloid, r, s, v) in vectors {
        assert_eq!(
            signer
                .sign_action(&sdk_order(with_cloid), network, 0, None, None)
                .unwrap(),
            L1Signature {
                r: r.into(),
                s: s.into(),
                v
            }
        );
    }
}

#[test]
fn signatures_match_official_sdk_vault_vectors() {
    #[derive(Serialize)]
    struct Dummy {
        r#type: &'static str,
        num: u64,
    }
    let action = Dummy {
        r#type: "dummy",
        num: 100_000_000_000,
    };
    let signer = HyperliquidSigner::from_private_key(SDK_TEST_KEY).unwrap();
    let vault = "0x1719884eb866cb12b2287399b15f7db5e7d775ea";
    let signature = signer
        .sign_action(&action, Network::Mainnet, 0, Some(vault), None)
        .unwrap();
    assert_eq!(
        signature,
        L1Signature {
            r: "0x3c548db75e479f8012acf3000ca3a6b05606bc2ec0c29c50c515066a326239".into(),
            s: "0x4d402be7396ce74fbba3795769cda45aec00dc3125a984f2a9f23177b190da2c".into(),
            v: 28
        }
    );
}

#[test]
fn expiry_nonce_reduce_only_and_vault_are_committed_to_hash() {
    let action = sdk_order(true);
    let base = action_hash(&action, None, 100, None).unwrap();
    assert_ne!(base, action_hash(&action, None, 101, None).unwrap());
    assert_ne!(base, action_hash(&action, None, 100, Some(5_100)).unwrap());
    assert_ne!(
        base,
        action_hash(
            &action,
            Some("0x0000000000000000000000000000000000000001"),
            100,
            None
        )
        .unwrap()
    );
    let mut reduce = action.clone();
    reduce.orders[0].r = true;
    assert_ne!(base, action_hash(&reduce, None, 100, None).unwrap());
    assert!(action_hash(&action, Some("0x01"), 100, None).is_err());
}

#[test]
fn invalid_signing_keys_fail_without_exposing_input() {
    let secret = "secret-not-hex";
    let error = HyperliquidSigner::from_private_key(secret).err().unwrap();
    assert!(!format!("{error:#}").contains(secret));
    assert!(HyperliquidSigner::from_private_key(&"00".repeat(32)).is_err());
}

#[test]
fn price_and_size_precision_match_exchange_rules() {
    let eth = asset(4);
    assert!(eth.validate_order(&order("1234.5", "0.0100")).is_ok());
    assert!(eth.validate_order(&order("123456", "1")).is_ok()); // Integer exception.
    assert!(eth.validate_order(&order("1234.56", "1")).is_err()); // Six significant digits.
    assert!(eth.validate_order(&order("12.345", "1")).is_err()); // Too many decimals.
    assert!(eth.validate_order(&order("100", "0.00001")).is_err());
    assert!(eth.validate_order(&order("100", "0")).is_err());
    assert!(eth.validate_order(&order("-1", "1")).is_err());
    assert!(asset(0).validate_order(&order("0.0012345", "1")).is_err()); // Six-decimal ceiling.
    assert!(asset(0).validate_order(&order("0.012345", "1")).is_ok());
}

#[test]
fn normalization_never_increases_size_or_crosses_limit() {
    for (price, expected_buy, expected_sell) in [
        ("1234.56789", "1234.5", "1234.6"),
        ("9999.999", "9999.9", "10000"),
        ("12.3456", "12.34", "12.35"),
        ("123456.1", "123456", "123457"),
    ] {
        let requested = order(price, "1.23456");
        let buy = asset(4).normalize_order(requested.clone()).unwrap();
        let sell = asset(4)
            .normalize_order(PerpOrder {
                is_buy: false,
                ..requested.clone()
            })
            .unwrap();
        assert_eq!(buy.limit_price, decimal(expected_buy));
        assert_eq!(sell.limit_price, decimal(expected_sell));
        assert!(
            buy.limit_price <= requested.limit_price && sell.limit_price >= requested.limit_price
        );
        assert_eq!(buy.size, decimal("1.2345"));
    }
    let small = asset(0)
        .normalize_order(order("0.012345678", "1.9"))
        .unwrap();
    assert_eq!(small.limit_price, decimal("0.012345"));
    assert_eq!(small.size, Decimal::ONE);
    assert!(asset(4).normalize_order(order("100", "0.00001")).is_err());
}

#[test]
fn wire_serialization_preserves_ioc_reduce_only_and_canonical_decimals() {
    let request = PerpOrder {
        reduce_only: true,
        time_in_force: TimeInForce::Ioc,
        client_order_id: Some(CLOID.into()),
        ..order("100.00", "1.2300")
    };
    let wire = OrderWire::new(120_002, &asset(4), &request).unwrap();
    assert_eq!(
        serde_json::to_value(wire).unwrap(),
        json!({"a":120002,"b":true,"p":"100","s":"1.23","r":true,"t":{"limit":{"tif":"Ioc"}},"c":CLOID})
    );
    assert!(OrderAction::new(vec![]).is_err());
    assert!(CancelAction::new(vec![]).is_err());
    for id in [
        "0x01",
        "00000000000000000000000000000001",
        "0x0000000000000000000000000000000z",
    ] {
        assert!(
            asset(4)
                .validate_order(&PerpOrder {
                    client_order_id: Some(id.into()),
                    ..request.clone()
                })
                .is_err()
        );
    }
}

fn context() -> AssetContext {
    AssetContext {
        funding: "-0.0000125".into(),
        mark_px: "100.5".into(),
        oracle_px: "100".into(),
        open_interest: "10".into(),
    }
}

#[test]
fn hip3_indices_are_resolved_from_dex_registry_and_metadata_order() {
    let dexs = vec![
        None,
        Some(PerpDex { name: "xyz".into() }),
        Some(PerpDex { name: "io".into() }),
    ];
    assert_eq!(resolve_perp_offset("", &dexs).unwrap(), 0);
    assert_eq!(resolve_perp_offset("io", &dexs).unwrap(), 120_000);
    let meta = PerpMeta {
        universe: vec![
            PerpAsset {
                name: "io:BTC".into(),
                ..asset(4)
            },
            PerpAsset {
                name: "io:ETH".into(),
                ..asset(4)
            },
        ],
        collateral_token: Some(7),
    };
    let markets = parse_markets_for_dex(meta, vec![context(), context()], "io", 120_000).unwrap();
    assert_eq!(markets[0].asset_id, 120_000);
    assert_eq!(markets[1].asset_id, 120_001);
    assert_eq!(markets[0].collateral_token, Some(7));
    assert_eq!(markets[0].hourly_funding, decimal("-0.0000125"));
    assert!(resolve_perp_offset("absent", &dexs).is_err());
    assert!(resolve_perp_offset("io", &[Some(PerpDex { name: "io".into() })]).is_err());
    assert!(
        resolve_perp_offset(
            "io",
            &[
                None,
                Some(PerpDex { name: "io".into() }),
                Some(PerpDex { name: "io".into() })
            ]
        )
        .is_err()
    );
}

#[test]
fn metadata_rejects_namespace_mismatches_unresolved_ids_and_bad_contexts() {
    let meta = PerpMeta {
        universe: vec![asset(4)],
        collateral_token: None,
    };
    assert!(parse_markets_for_dex(meta.clone(), vec![context()], "io", 120_000).is_err());
    assert!(parse_markets_for_dex(meta.clone(), vec![context()], "", 120_000).is_err());
    assert!(parse_markets_for_dex(meta.clone(), vec![context()], "io", 0).is_err());
    assert!(parse_markets(meta.clone(), vec![]).is_err());
    assert!(
        parse_markets(
            meta.clone(),
            vec![AssetContext {
                mark_px: "NaN".into(),
                ..context()
            }]
        )
        .is_err()
    );
    assert!(
        parse_markets(
            meta.clone(),
            vec![AssetContext {
                open_interest: "-1".into(),
                ..context()
            }]
        )
        .is_err()
    );
    assert_eq!(parse_markets(meta, vec![context()]).unwrap()[0].asset_id, 0);
}

#[test]
fn bbo_requires_two_valid_uncrossed_sides_and_timestamp() {
    let book: L2Book = serde_json::from_value(json!({"coin":"io:BTC","time":1234,"levels":[[{"px":"100","sz":"2","n":3}],[{"px":"101","sz":"3","n":4}]]})).unwrap();
    assert_eq!(book.best_bid_ask().unwrap().ask, decimal("101"));
    let mut bad = book.clone();
    bad.levels[1].clear();
    assert!(bad.best_bid_ask().is_err());
    let mut bad = book.clone();
    bad.levels[1][0].px = "99".into();
    assert!(bad.best_bid_ask().is_err());
    let mut bad = book;
    bad.time = 0;
    assert!(bad.best_bid_ask().is_err());
}

#[test]
fn mixed_batch_response_preserves_actual_fill_and_per_order_rejection() {
    let body = json!({"status":"ok","response":{"type":"order","data":{"statuses":[
        {"filled":{"oid":1,"totalSz":"0.25","avgPx":"100.1"}},
        {"error":"Order could not immediately match"}, {"resting":{"oid":3}}
    ]}}})
    .to_string();
    assert_eq!(
        parse_execution_response(&body, "order", 3).unwrap(),
        vec![
            ExecutionStatus::Filled {
                order_id: 1,
                total_size: decimal("0.25"),
                average_price: decimal("100.1")
            },
            ExecutionStatus::Rejected {
                reason: "Order could not immediately match".into()
            },
            ExecutionStatus::Resting { order_id: 3 }
        ]
    );
}

#[test]
fn malformed_or_incomplete_responses_require_reconciliation() {
    for body in ["gateway timeout".to_owned(),
        json!({"status":"ok","response":{"type":"order","data":{"statuses":[]}}}).to_string(),
        json!({"status":"ok","response":{"type":"order","data":{"statuses":["success"]}}}).to_string(),
        json!({"status":"ok","response":{"type":"order","data":{"statuses":[{"filled":{"oid":1,"totalSz":"NaN","avgPx":"100"}}]}}}).to_string(),
        json!({"status":"ok","response":{"type":"order","data":{"statuses":[{"filled":{"oid":1,"totalSz":"1","avgPx":"0"}}]}}}).to_string(),
    ] { assert!(matches!(parse_execution_response(&body, "order", 1), Err(SubmissionError::Uncertain(_)))); }
    assert!(matches!(
        parse_execution_response(
            r#"{"status":"err","response":"Invalid signature"}"#,
            "order",
            1
        ),
        Err(SubmissionError::Rejected(_))
    ));
    let canceled = r#"{"status":"ok","response":{"type":"cancel","data":{"statuses":["success",{"error":"not found"}]}}}"#;
    assert_eq!(
        parse_execution_response(canceled, "cancel", 2).unwrap()[0],
        ExecutionStatus::Canceled
    );
}

#[test]
fn nonce_is_monotonic_through_clock_rollback_and_concurrent_calls() {
    let counter = AtomicU64::new(0);
    assert_eq!(super::client::next_nonce(&counter, 1000).unwrap(), 1000);
    assert_eq!(super::client::next_nonce(&counter, 999).unwrap(), 1001);
    let mut results = std::thread::scope(|scope| {
        let threads: Vec<_> = (0..8)
            .map(|_| {
                scope.spawn(|| {
                    (0..100)
                        .map(|_| super::client::next_nonce(&counter, 1000).unwrap())
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        threads
            .into_iter()
            .flat_map(|thread| thread.join().unwrap())
            .collect::<Vec<_>>()
    });
    results.sort_unstable();
    assert_eq!(results, (1002..1802).collect::<Vec<_>>());
    assert!(super::client::next_nonce(&AtomicU64::new(u64::MAX), 1000).is_err());
}

#[tokio::test]
async fn live_submission_preconditions_fail_before_network_access() {
    let client = HyperliquidTrading::new(
        HyperliquidInfo::new(Network::Testnet).unwrap(),
        HyperliquidSigner::from_private_key(SDK_TEST_KEY).unwrap(),
        None,
    )
    .unwrap();
    assert!(client.submit_orders(&sdk_order(false)).await.is_err());
    let mut duplicate = sdk_order(true);
    duplicate.orders.push(duplicate.orders[0].clone());
    assert!(client.submit_orders(&duplicate).await.is_err());
    let mut empty = sdk_order(true);
    empty.orders.clear();
    assert!(client.submit_orders(&empty).await.is_err());
}

#[test]
fn validated_book_walks_ordered_depth_within_limit_and_rejects_crossed_levels() {
    let book: L2Book = serde_json::from_value(json!({
        "coin": "ANT",
        "time": 1_795_200_000_000_u64,
        "levels": [
            [
                {"px": "100.00", "sz": "0.5"},
                {"px": "99.95", "sz": "1.5"},
                {"px": "99.80", "sz": "10.0"}
            ],
            [
                {"px": "100.10", "sz": "0.2"},
                {"px": "100.18", "sz": "1.2"},
                {"px": "100.25", "sz": "5.0"}
            ]
        ]
    }))
    .unwrap();
    let v = book.validated_book().unwrap();
    assert_eq!(v.bids.len(), 3);
    assert_eq!(v.asks.len(), 3);
    assert_eq!(
        v.visible_size_within_limit(true, decimal("100.20")),
        decimal("1.4")
    );
    assert_eq!(
        v.visible_size_within_limit(false, decimal("99.95")),
        decimal("2.0")
    );
    // Out-of-order deeper level stops cleanly before bad levels.
    let mut dirty = book;
    dirty.levels[1].push(BookLevel {
        px: "100.20".into(),
        sz: "99.0".into(),
    });
    let clean = dirty.validated_book().unwrap();
    assert_eq!(clean.asks.len(), 3);
}

#[test]
fn aggregate_multi_dex_equity_deduplicates_core_and_duplicate_dex_keys() {
    let mk_state = |val: &str| AccountState {
        margin_summary: MarginSummary {
            account_value: val.into(),
            total_ntl_pos: "0".into(),
            total_margin_used: "0".into(),
        },
        asset_positions: vec![],
        withdrawable: val.into(),
        time: 1_795_200_000_000,
    };
    let core = mk_state("1000.5");
    let io_dex = mk_state("250.25");
    let xyz_dex = mk_state("125.75");
    let total = aggregate_multi_dex_equity(
        &core,
        &[
            ("", &core),
            ("Core", &core),
            ("io", &io_dex),
            ("IO", &io_dex),
            ("xyz", &xyz_dex),
        ],
    )
    .unwrap();
    assert_eq!(total, decimal("1376.50"));
}

#[test]
fn aggregate_multi_dex_margin_and_position_liquidation_px_deserialize_cleanly() {
    let core: AccountState = serde_json::from_value(serde_json::json!({
        "marginSummary": {
            "accountValue": "1000.0",
            "totalNtlPos": "500.0",
            "totalMarginUsed": "120.5"
        },
        "assetPositions": [{
            "position": {
                "coin": "ETH",
                "szi": "0.25",
                "entryPx": "2000.0",
                "unrealizedPnl": "5.0"
            }
        }],
        "withdrawable": "879.5",
        "time": 1_795_200_000_000_u64
    }))
    .unwrap();
    let xyz_dex: AccountState = serde_json::from_value(serde_json::json!({
        "marginSummary": {
            "accountValue": "300.0",
            "totalNtlPos": "200.0",
            "totalMarginUsed": "45.25"
        },
        "assetPositions": [{
            "position": {
                "coin": "xyz:ANT",
                "szi": "-10.0",
                "entryPx": "20.0",
                "unrealizedPnl": "1.0",
                "liquidationPx": "35.5"
            }
        }],
        "withdrawable": "254.75",
        "time": 1_795_200_000_100_u64
    }))
    .unwrap();

    assert_eq!(core.asset_positions[0].position.liquidation_px, None);
    assert_eq!(
        xyz_dex.asset_positions[0]
            .position
            .liquidation_px
            .as_deref(),
        Some("35.5")
    );
    let total_margin = aggregate_multi_dex_margin_used(
        &core,
        &[
            ("", &core),
            ("Core", &core),
            ("xyz", &xyz_dex),
            ("XYZ", &xyz_dex),
        ],
    )
    .unwrap();
    assert_eq!(total_margin, decimal("165.75"));
}

#[tokio::test]
async fn shared_nonce_pool_and_warm_http_and_expiry_counter_work() {
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let seen_nonces = std::sync::Arc::new(parking_lot::Mutex::new(Vec::new()));
    let nonces_srv = seen_nonces.clone();
    let server = tokio::spawn(async move {
        for _ in 0..5 {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut reader = BufReader::new(&mut sock);
            let mut path = String::new();
            let mut len = 0usize;
            let mut line = String::new();
            while reader.read_line(&mut line).await.unwrap() > 0 {
                if line.starts_with("POST ") {
                    path = line.split_whitespace().nth(1).unwrap_or("").to_owned();
                } else if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    len = v.trim().parse().unwrap_or(0);
                } else if line == "\r\n" {
                    break;
                }
                line.clear();
            }
            let mut buf = vec![0u8; len];
            reader.read_exact(&mut buf).await.unwrap();
            let body: serde_json::Value = serde_json::from_slice(&buf).unwrap();
            let resp = if path == "/info" {
                r#"{"time":1795200000000,"specialStatuses":[]}"#.to_owned()
            } else {
                nonces_srv.lock().push(body["nonce"].as_u64().unwrap());
                r#"{"status":"ok","response":{"type":"order","data":{"statuses":[{"error":"Order expiresAfter rejected"}]}}}"#.to_owned()
            };
            let reply = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                resp.len(),
                resp
            );
            sock.write_all(reply.as_bytes()).await.unwrap();
        }
    });

    let info = HyperliquidInfo::new(Network::Testnet)
        .unwrap()
        .with_test_url(format!("http://{addr}"));
    info.warm_http().await.unwrap();

    let pool = SharedNoncePool::default();
    let signer = HyperliquidSigner::from_private_key(SDK_TEST_KEY).unwrap();
    let c1 =
        HyperliquidTrading::with_shared_nonce(info.clone(), signer, None, pool.clone()).unwrap();
    let signer2 = HyperliquidSigner::from_private_key(SDK_TEST_KEY).unwrap();
    let c2 = HyperliquidTrading::with_shared_nonce(info, signer2, None, pool).unwrap();

    let o = sdk_order(true);
    let (r1, r2, r3, r4) = tokio::join!(
        c1.submit_orders(&o),
        c2.submit_orders(&o),
        c1.submit_orders(&o),
        c2.submit_orders(&o),
    );
    assert!(r1.is_ok() && r2.is_ok() && r3.is_ok() && r4.is_ok());
    server.await.unwrap();

    let mut nonces = seen_nonces.lock().clone();
    assert_eq!(nonces.len(), 4);
    nonces.sort_unstable();
    nonces.dedup();
    assert_eq!(nonces.len(), 4);
    assert_eq!(
        c1.expires_after_reject_count() + c2.expires_after_reject_count(),
        4
    );
}

#[test]
fn cloid_cancel_batch_modify_and_schedule_cancel_wire_and_parse() {
    let cancel_cloid =
        CancelByCloidAction::new(vec![CancelByCloidWire::new(120_002, CLOID).unwrap()]).unwrap();
    let encoded_cancel = rmp_serde::to_vec_named(&cancel_cloid).unwrap();
    assert!(!encoded_cancel.is_empty());
    let cancel_json = serde_json::to_value(&cancel_cloid).unwrap();
    assert_eq!(
        cancel_json,
        json!({"type":"cancelByCloid","cancels":[{"asset":120002,"cloid":CLOID}]})
    );
    assert!(CancelByCloidWire::new(120_002, "0x01").is_err());
    assert!(CancelByCloidAction::new(vec![]).is_err());

    let wire = OrderWire::new(120_002, &asset(4), &order("100.00", "1.23")).unwrap();
    let batch_mod = BatchModifyAction::new(vec![ModifyWire {
        oid: 77738308,
        order: wire.clone(),
    }])
    .unwrap();
    let mod_json = serde_json::to_value(&batch_mod).unwrap();
    assert_eq!(mod_json["type"], "batchModify");
    assert_eq!(mod_json["modifies"][0]["oid"], 77738308);
    assert!(BatchModifyAction::new(vec![]).is_err());

    // Duplicate or empty cloids inside batchModify must be rejected.
    let mut bad_empty_wire = wire.clone();
    bad_empty_wire.c = Some("".into());
    assert!(
        BatchModifyAction::new(vec![ModifyWire {
            oid: 1,
            order: bad_empty_wire,
        }])
        .is_err()
    );
    let mut dup_upper_wire = wire.clone();
    dup_upper_wire.c = Some(CLOID.to_ascii_uppercase());
    assert!(
        BatchModifyAction::new(vec![
            ModifyWire {
                oid: 1,
                order: wire
            },
            ModifyWire {
                oid: 2,
                order: dup_upper_wire,
            },
        ])
        .is_err()
    );

    let sched = ScheduleCancelAction::new(Some(1_740_000_030_000));
    assert_eq!(
        serde_json::to_value(&sched).unwrap(),
        json!({"type":"scheduleCancel","time":1_740_000_030_000_u64})
    );
    let sched_clear = ScheduleCancelAction::new(None);
    assert_eq!(
        serde_json::to_value(&sched_clear).unwrap(),
        json!({"type":"scheduleCancel"})
    );

    let mod_resp = json!({"status":"ok","response":{"type":"order","data":{"statuses":[{"resting":{"oid":99}}]}}}).to_string();
    assert_eq!(
        parse_execution_response(&mod_resp, "batchModify", 1).unwrap(),
        vec![ExecutionStatus::Resting { order_id: 99 }]
    );

    let cancel_resp =
        json!({"status":"ok","response":{"type":"cancel","data":{"statuses":["success"]}}})
            .to_string();
    assert_eq!(
        parse_execution_response(&cancel_resp, "cancelByCloid", 1).unwrap(),
        vec![ExecutionStatus::Canceled]
    );
}

#[test]
fn spot_state_and_user_fill_deserialize_cleanly() {
    let spot: SpotClearinghouseState = serde_json::from_value(json!({
        "balances": [
            {"coin":"USDC","token":0,"total":"75.50","hold":"12.00"}
        ]
    }))
    .unwrap();
    assert_eq!(spot.balances.len(), 1);
    assert_eq!(spot.balances[0].coin, "USDC");
    assert_eq!(spot.balances[0].total, "75.50");

    let fill: UserFill = serde_json::from_value(json!({
        "coin": "io:SNDK",
        "px": "75.12",
        "sz": "0.5",
        "side": "B",
        "time": 1_795_200_000_000_u64,
        "oid": 12345,
        "tid": 67890,
        "fee": "0.00108",
        "feeToken": "USDC",
        "crossed": false,
        "cloid": CLOID,
        "closedPnl": "0.0"
    }))
    .unwrap();
    assert_eq!(fill.coin, "io:SNDK");
    assert!(!fill.crossed);
    assert_eq!(fill.cloid.as_deref(), Some(CLOID));
}

#[test]
fn aggregate_multi_dex_equity_with_unified_spot_handles_unified_and_non_unified_accounts() {
    let mk_state = |val: &str| AccountState {
        margin_summary: MarginSummary {
            account_value: val.into(),
            total_ntl_pos: "0".into(),
            total_margin_used: "0".into(),
        },
        asset_positions: vec![],
        withdrawable: val.into(),
        time: 1_795_200_000_000,
    };
    let bal = |coin: &str, token, total: &str| SpotBalance {
        coin: coin.into(),
        token,
        total: total.into(),
        hold: "0.0".into(),
    };
    let spot = SpotClearinghouseState {
        balances: vec![bal("USDC", 0, "91.003849"), bal("PURR", 1, "100.0")],
    };
    let (core_zero, xyz_subset) = (mk_state("0.0"), mk_state("2.45328"));
    let calc = |xyz: &AccountState, mode: Option<&str>| {
        aggregate_multi_dex_equity_with_unified_spot(&core_zero, &[("xyz", xyz)], Some(&spot), mode)
            .unwrap()
    };
    assert_eq!(
        calc(&xyz_subset, Some("unifiedAccount")),
        decimal("91.003849")
    );
    assert_eq!(
        calc(&xyz_subset, Some("portfolioMargin")),
        decimal("91.003849")
    );
    assert_eq!(calc(&xyz_subset, Some("default")), decimal("2.45328"));
    assert_eq!(calc(&xyz_subset, None), decimal("2.45328"));
}
