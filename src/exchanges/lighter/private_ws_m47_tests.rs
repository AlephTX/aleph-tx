use super::*;
use crate::exchanges::ws_json_fast::{parse_bool, parse_i64};
use serde_json::{Value, json};

fn sample_order_json(idx: i64, owner: i64) -> Value {
    json!({
        "order_index": idx,
        "client_order_index": idx + 10,
        "order_id": "",
        "market_index": 15,
        "owner_account_index": owner,
        "initial_base_amount": "2.5",
        "price": "101.25",
        "remaining_base_amount": "1.5",
        "filled_base_amount": "1.0",
        "is_ask": false,
        "status": "open",
        "nonce": 7,
        "api_key_index": 0,
        "transaction_time": 1_700_000_001_000_u64
    })
}

fn sample_trade_json(tid: i64) -> Value {
    json!({
        "trade_id": tid,
        "market_id": 15,
        "size": "0.75",
        "price": "101.50",
        "ask_id": 1001,
        "bid_id": 1002,
        "ask_account_id": 42,
        "bid_account_id": 99,
        "is_maker_ask": true,
        "timestamp": 1_700_000_001_500_i64,
        "transaction_time": 1_700_000_001_500_u64
    })
}

fn sample_pos_json(mkt: i64) -> Value {
    json!({
        "market_id": mkt,
        "symbol": "ETH",
        "sign": 1,
        "position": "3.25",
        "avg_entry_price": "3200.5",
        "transaction_time": 1_700_000_002_000_u64
    })
}

#[test]
fn zero_dom_classifier_covers_keepalives_channels_errors_and_depth_limit() {
    assert_eq!(
        classify_lighter_private_frame(r#"{"type":"ping"}"#),
        LighterPrivateFastClass::SendPong
    );
    for frame in [
        r#"{"type":"connected"}"#,
        r#"{"type":"pong"}"#,
        r#"{"type":"heartbeat"}"#,
        r#"{"type":"pong","error":null}"#,
    ] {
        assert_eq!(
            classify_lighter_private_frame(frame),
            LighterPrivateFastClass::Keepalive
        );
    }
    for stateful in [
        r#"{"type":"error","code":-42}"#,
        r#"{"type":"custom","error":{"code":429,"message":"slow down"}}"#,
        r#"{"type":"subscribed/account_all_orders","channel":"account_all_orders/42"}"#,
        r#"{"type":"update/account_all_orders","channel":"account_all_orders:42"}"#,
        r#"{"type":"subscribed/account_market","channel":"account_market:15:42"}"#,
        r#"{"type":"update/account_all_positions","channel":"account_all_positions/42"}"#,
        r#"{"type":"update/account_all_trades","channel":"account_all_trades:42"}"#,
    ] {
        assert_eq!(
            classify_lighter_private_frame(stateful),
            LighterPrivateFastClass::Stateful
        );
    }
    assert_eq!(
        classify_lighter_private_frame(r#"{"type":"update/order_book","channel":"order_book:15"}"#),
        LighterPrivateFastClass::UnknownOrUnsubscribed
    );
    assert_eq!(
        classify_lighter_private_frame("[]"),
        LighterPrivateFastClass::NonObject
    );
    assert_eq!(
        classify_lighter_private_frame("{bad"),
        LighterPrivateFastClass::Malformed
    );
    let deep = format!(
        "{{\"type\":\"pong\",\"x\":{}{}}}",
        "[".repeat(128),
        "]".repeat(128)
    );
    assert_eq!(
        classify_lighter_private_frame(&deep),
        LighterPrivateFastClass::Malformed
    );
}

#[test]
fn zero_dom_orders_trades_and_positions_match_value_parsers_across_all_shapes() {
    let order = sample_order_json(55, 42);
    for shape in [
        Value::Null,
        json!([order]),
        order.clone(),
        json!({"15": [order]}),
    ] {
        let raw = shape.to_string();
        let via_raw = parse::parse_orders_raw(Some(&raw), 42).unwrap();
        let via_val = parse_orders_field(Some(&shape), 42).unwrap();
        assert_eq!(via_raw, via_val);
    }
    // Foreign account and malformed shape must fail closed in both raw and Value parsers.
    let foreign = sample_order_json(56, 99);
    let foreign_raw = foreign.to_string();
    assert!(parse::parse_orders_raw(Some(&foreign_raw), 42).is_err());
    assert!(parse_orders_field(Some(&foreign), 42).is_err());
    assert!(parse::parse_orders_raw(Some("123"), 42).is_err());
    assert!(parse_orders_field(Some(&json!(123)), 42).is_err());

    let trade = sample_trade_json(701);
    for shape in [
        Value::Null,
        json!([trade]),
        trade.clone(),
        json!({"15": [trade]}),
    ] {
        let raw = shape.to_string();
        let via_raw = parse::parse_trades_raw(Some(&raw)).unwrap();
        let via_val = parse_trades_field(Some(&shape)).unwrap();
        assert_eq!(via_raw, via_val);
    }
    assert!(parse::parse_trades_raw(Some("true")).is_err());

    let pos = sample_pos_json(15);
    for shape in [Value::Null, json!([pos]), pos.clone(), json!({"15": pos})] {
        let raw = shape.to_string();
        let via_raw = parse::parse_positions_raw(&raw).unwrap();
        let via_val = parse_positions_value(&shape).unwrap();
        assert_eq!(via_raw, via_val);
    }
    assert!(parse::parse_positions_raw("42").is_err());
    assert!(parse_positions_value(&json!(42)).is_err());
}

#[test]
fn fast_json_i64_and_bool_match_serde_json_value_edge_cases() {
    for raw in [
        "0",
        "-0",
        "-42",
        "42",
        "9223372036854775807",
        "-9223372036854775808",
        "9223372036854775808",
        "1.0",
        "1e2",
        "\"42\"",
        "null",
    ] {
        let val: Value = serde_json::from_str(raw).unwrap();
        assert_eq!(
            parse_i64(raw),
            val.as_i64(),
            "i64 parity mismatch for {raw}"
        );
        assert_eq!(
            parse_bool(raw),
            val.as_bool(),
            "bool parity mismatch for {raw}"
        );
    }
    assert_eq!(parse_bool(" true "), Some(true));
    assert_eq!(parse_bool("false\n"), Some(false));

    // Top-level `"code": null` must mask nested `error.code`, matching Value `.get("code").or_else(...)`.
    let env_masked = parse::scan_lighter_private_envelope(
        r#"{"type":"error","code":null,"error":{"code":429}}"#,
    )
    .unwrap()
    .unwrap();
    assert_eq!(env_masked.error_code(), None);
    let env_nested =
        parse::scan_lighter_private_envelope(r#"{"type":"error","error":{"code":-32000}}"#)
            .unwrap()
            .unwrap();
    assert_eq!(env_nested.error_code(), Some(-32000));
}
