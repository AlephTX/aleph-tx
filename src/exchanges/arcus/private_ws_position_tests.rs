use super::*;
use serde_json::json;

#[test]
fn positions_parses_valid_multi_market_and_empty_maps() {
    let multi = json!({
        "positions": {
            "7": {
                "marketId": 7,
                "marketDisplayName": "BTC-USD",
                "side": "LONG",
                "size": "2.5",
                "sequenceNumber": 10
            },
            "15": {
                "marketId": 15,
                "marketDisplayName": "NVDA-USD",
                "side": "SHORT",
                "size": "-1.25",
                "sequenceNumber": 14
            }
        }
    });
    let (positions, seq) = parse_positions(&multi).unwrap();
    assert_eq!(positions.len(), 2);
    assert_eq!(positions[0].market_id, 7);
    assert_eq!(positions[0].size, Decimal::new(25, 1));
    assert_eq!(positions[1].market_id, 15);
    assert_eq!(positions[1].size, Decimal::new(-125, 2));
    assert_eq!(seq, Some(14));

    let empty = json!({ "positions": {}, "sequenceNumber": 20 });
    let (empty_pos, empty_seq) = parse_positions(&empty).unwrap();
    assert!(empty_pos.is_empty());
    assert_eq!(empty_seq, Some(20));
}

#[test]
fn positions_preserves_single_object_and_array_delta_shapes() {
    let single_wrapped = json!({
        "positions": {
            "marketId": 15,
            "marketDisplayName": "NVDA-USD",
            "side": "LONG",
            "size": "3.0",
            "sequenceNumber": 41
        }
    });
    let (single, seq) = parse_positions(&single_wrapped).unwrap();
    assert_eq!(single.len(), 1);
    assert_eq!(single[0].market_id, 15);
    assert_eq!(single[0].size, Decimal::from(3));
    assert_eq!(seq, Some(41));

    let arr_val = json!({
        "positions": [
            {
                "marketId": 15,
                "marketDisplayName": "NVDA-USD",
                "side": "SHORT",
                "size": "-0.5",
                "sequenceNumber": 56
            },
            {
                "marketId": 7,
                "marketDisplayName": "BTC-USD",
                "side": "LONG",
                "size": "0.1",
                "sequenceNumber": 58
            }
        ]
    });
    let (pos_arr, arr_seq) = parse_positions(&arr_val).unwrap();
    assert_eq!(pos_arr.len(), 2);
    assert_eq!(pos_arr[0].size, Decimal::new(-5, 1));
    assert_eq!(pos_arr[1].market_id, 7);
    assert_eq!(arr_seq, Some(58));
}

#[test]
fn positions_rejects_mismatched_outer_key_vs_inner_market_id() {
    let mismatch = json!({
        "positions": {
            "15": {
                "marketId": 16,
                "marketDisplayName": "NVDA-USD",
                "side": "LONG",
                "size": "1.0"
            }
        }
    });
    let err = parse_positions(&mismatch).unwrap_err();
    assert!(
        err.to_string().contains("mismatch"),
        "expected marketId mismatch error, got: {err}"
    );
}

#[test]
fn positions_rejects_non_numeric_malformed_and_alias_duplicate_outer_keys() {
    for bad_key in ["abc", "", " 15", "15 ", "+15", "015", "-1", "70000", "15a"] {
        let payload = json!({
            "positions": {
                bad_key: {
                    "marketId": 15,
                    "marketDisplayName": "NVDA-USD",
                    "side": "LONG",
                    "size": "1.0"
                }
            }
        });
        assert!(
            parse_positions(&payload).is_err(),
            "expected malformed key {bad_key:?} to be rejected"
        );
    }

    // Two distinct string encodings pointing to the same numeric marketId must fail closed.
    let dup_alias = json!({
        "positions": {
            "15": {
                "marketId": 15,
                "marketDisplayName": "NVDA-USD",
                "side": "LONG",
                "size": "1.0"
            },
            "015": {
                "marketId": 15,
                "marketDisplayName": "NVDA-USD",
                "side": "SHORT",
                "size": "-1.0"
            }
        }
    });
    assert!(parse_positions(&dup_alias).is_err());
}

#[test]
fn raw_json_duplicate_keys_array_duplicates_and_stray_single_keys_fail_closed() {
    // 1. Raw JSON duplicate outer "15" keys MUST fail BEFORE serde_json::Value collapses them.
    let raw_dup = r#"{
        "positions": {
            "15": {"marketId": 15, "side": "LONG", "size": "5.0"},
            "15": {"marketId": 15, "side": "LONG", "size": "0.0"}
        }
    }"#;
    let err = parse_positions_from_str(raw_dup).unwrap_err();
    assert!(
        format!("{err:#}").contains("duplicate JSON key '15'"),
        "expected duplicate key rejection, got: {err:#}"
    );

    // 2. Duplicate marketId within an array payload fails closed.
    let dup_arr = json!({
        "positions": [
            {"marketId": 15, "side": "LONG", "size": "5.0"},
            {"marketId": 15, "side": "LONG", "size": "0.0"}
        ]
    });
    assert!(parse_positions(&dup_arr).is_err());

    // 3. Single-object position frame with stray numeric sibling key fails closed.
    let mixed_single = json!({
        "positions": {
            "marketId": 15,
            "side": "LONG",
            "size": "1.0",
            "16": {"marketId": 16, "side": "SHORT", "size": "-2.0"}
        }
    });
    assert!(parse_positions(&mixed_single).is_err());
}

#[tokio::test]
async fn live_ws_frame_handler_rejects_raw_duplicate_positions_key() {
    let raw_frame = r#"{
        "type": "channel_data",
        "channel": "positions",
        "contents": {
            "isSnapshot": true,
            "lastSequenceId": 10,
            "positions": {
                "15": {"marketId": 15, "side": "LONG", "size": "5.0"},
                "15": {"marketId": 15, "side": "LONG", "size": "0.0"}
            }
        }
    }"#;
    let cfg = ArcusPrivateWsConfig::new(
        "wss://api.test/ws",
        "0x1111111111111111111111111111111111111111",
        0,
    )
    .unwrap();
    let mut seq = AccountSequenceTracker::default();
    let mut conn = ConnState::default();
    let (tx, _rx) = mpsc::channel(8);
    let err = match handle_private_frame(raw_frame, &cfg, &mut seq, &mut conn, &tx).await {
        Ok(_) => panic!("handle_private_frame must fail closed on raw duplicate keys"),
        Err(err) => err,
    };
    assert!(
        format!("{err:#}").contains("duplicate JSON key '15'"),
        "handle_private_frame must fail closed on raw duplicate keys, got: {err:#}"
    );
}

#[tokio::test]
async fn live_ws_frame_handler_rejects_mismatched_market_id_key_fail_closed() {
    let payload = json!({
        "type": "channel_data",
        "channel": "positions",
        "id": "0x1111111111111111111111111111111111111111",
        "accountIndex": 0,
        "contents": {
            "isSnapshot": true,
            "lastSequenceId": 101,
            "positions": {
                "15": {
                    "marketId": 99,
                    "marketDisplayName": "NVDA-USD",
                    "side": "LONG",
                    "size": "1.0"
                }
            }
        }
    });
    let cfg = ArcusPrivateWsConfig::new(
        "wss://api.test/ws",
        "0x1111111111111111111111111111111111111111",
        0,
    )
    .unwrap();
    let mut seq = AccountSequenceTracker::default();
    let mut conn = ConnState::default();
    let (tx, _rx) = mpsc::channel(8);
    let err = match handle_private_frame(&payload.to_string(), &cfg, &mut seq, &mut conn, &tx).await
    {
        Ok(_) => panic!("mismatched outer key in WS positions frame must fail closed"),
        Err(err) => err,
    };
    assert!(
        format!("{err:#}").contains("mismatch"),
        "expected marketId mismatch error, got: {err:#}"
    );
}
