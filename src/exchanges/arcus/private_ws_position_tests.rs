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
