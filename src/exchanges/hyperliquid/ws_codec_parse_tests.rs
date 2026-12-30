use super::super::{ActionKind, HyperliquidWsCodec, HyperliquidWsOp, RequestShape};
use super::*;
use crate::exchanges::hyperliquid::model::{
    Network, OrderAction, OrderWire, PerpAsset, PerpOrder, TimeInForce,
};
use crate::exchanges::hyperliquid::signing::HyperliquidSigner;
use crate::transport::ws_exec::WsPostCodec;
use rust_decimal::Decimal;
use serde_json::{Value, json};
use std::str::FromStr;

/// Independent reference DOM classifier mirroring the pre-refactor `serde_json::Value` logic.
fn reference_classify(
    raw: &str,
    shape: Option<RequestShape>,
) -> (WsRpcReply, Option<(u64, Value)>) {
    let Ok(val) = serde_json::from_str::<Value>(raw) else {
        return (
            WsRpcReply::Outcome {
                id: None,
                outcome: PostOutcome::Uncertain {
                    status: None,
                    message: "malformed JSON WS frame".to_owned(),
                },
            },
            None,
        );
    };
    let data = val.get("data");
    let id = data.and_then(|d| d.get("id")).and_then(|v| v.as_u64());
    match val.get("channel").and_then(|v| v.as_str()) {
        Some("post") => {}
        Some("error") => {
            let message = data
                .and_then(extract_message)
                .unwrap_or_else(|| "Hyperliquid WS error frame".to_owned());
            return (
                WsRpcReply::Outcome {
                    id,
                    outcome: PostOutcome::Uncertain {
                        status: leading_http_status(&message),
                        message,
                    },
                },
                None,
            );
        }
        _ => return (WsRpcReply::NonRpcFrame, None),
    }
    let shape = id.and(shape);
    let Some(response) = data.and_then(|d| d.get("response")) else {
        return (
            WsRpcReply::Outcome {
                id,
                outcome: PostOutcome::Uncertain {
                    status: None,
                    message: "Hyperliquid post reply without data.response".to_owned(),
                },
            },
            None,
        );
    };
    let payload = response.get("payload").unwrap_or(&Value::Null);
    let (outcome, captured) = match response.get("type").and_then(|v| v.as_str()) {
        Some("action") => {
            let cap = id.and_then(|i| response.get("payload").cloned().map(|p| (i, p)));
            (classify_action_payload_value(payload, shape), cap)
        }
        Some("error") => (classify_error_payload(payload), None),
        other => (
            PostOutcome::Uncertain {
                status: None,
                message: format!("unexpected Hyperliquid post response type {other:?}"),
            },
            None,
        ),
    };
    (WsRpcReply::Outcome { id, outcome }, captured)
}

#[test]
fn single_pass_matches_reference_dom_across_2000_seeded_frames_and_edge_cases() {
    let shapes = [
        None,
        Some(RequestShape::new(ActionKind::Order, 1)),
        Some(RequestShape::new(ActionKind::Order, 2)),
        Some(RequestShape::new(ActionKind::Cancel, 1)),
        Some(RequestShape::new(ActionKind::Modify, 1)),
        Some(RequestShape::new(ActionKind::ScheduleCancel, 1)),
    ];
    let big_int = format!("1{}", "0".repeat(309));
    let nested_arr_127 = format!("{}{}", "[".repeat(127), "]".repeat(127));
    let nested_arr_128 = format!("{}{}", "[".repeat(128), "]".repeat(128));
    let nested_arr_129 = format!("{}{}", "[".repeat(129), "]".repeat(129));
    let nested_obj_127 = format!("{}1{}", "{\"a\":".repeat(127), "}".repeat(127));
    let nested_obj_128 = format!("{}1{}", "{\"a\":".repeat(128), "}".repeat(128));
    let nested_obj_129 = format!("{}1{}", "{\"a\":".repeat(129), "}".repeat(129));
    let alt_127 = format!("{}[1]{}", "[{\"a\":".repeat(63), "}]".repeat(63));
    let alt_128 = format!("{}1{}", "[{\"a\":".repeat(64), "}]".repeat(64));
    let string_with_braces = format!(
        r#"{{"channel":"post","data":{{"id":11,"response":{{"type":"action","payload":{{"status":"ok","note":"{} \\\" 1e400","response":{{"data":{{"statuses":[{{"resting":{{"oid":55}}}}]}}}}}}}}}}}}"#,
        "{".repeat(200)
    );
    let carbon_c1 = r#"{"channel":"post","data":{"id":7,"response":{"type":"action","payload":{"status":"ok","x":1e400,"response":{"type":"order","data":{"statuses":[{"filled":{"oid":42,"totalSz":"0.1","avgPx":"100.5"}}]}}}}} }"#;
    let carbon_c2 = r#"{"channel":"post","data":{"id":7,"response":{"type":"action","payload":{"status":"ok","errorType":"Transmission","message":"OrderTransmissionFailed","x":1e400}}}}"#;
    let carbon_c3 = r#"{"channel":"post","data":{"id":7,"response":{"type":"action","payload":{"status":"err","response":"429 Too Many Requests","x":1e400}}}}"#;
    let carbon_c4 = r#"{"channel":"post","data":{"id":7,"response":{"type":"error","payload":{"httpStatus":429,"message":"429 Too Many Requests","x":1e400}}}}"#;
    let big_int_frame = format!(
        r#"{{"channel":"post","data":{{"id":7,"response":{{"type":"action","payload":{{"status":"ok","x":{big_int},"response":{{"data":{{"statuses":[{{"resting":{{"oid":1}}}}]}}}}}}}}}}}}"#
    );
    let deep_post_frame = format!(
        r#"{{"channel":"post","data":{{"id":7,"response":{{"type":"action","payload":{{"status":"ok","x":{nested_arr_128},"response":{{"data":{{"statuses":[{{"resting":{{"oid":1}}}}]}}}}}}}}}}}}"#
    );

    let edges: Vec<&str> = vec![
        r#"{}"#,
        r#"[]"#,
        r#"null"#,
        r#"42"#,
        r#""str""#,
        r#"1e400"#,
        r#"-1e400"#,
        r#"1e-400"#,
        r#"0e400"#,
        r#"1e-99999999999999999999"#,
        r#"[1e400]"#,
        r#"{"channel":"pong","x":1e400}"#,
        r#"{"channel":"pong","s":"\uD800"}"#,
        r#"{"channel":"pong","s":"\uDC00"}"#,
        r#"{"channel":"pong","s":"\uD800\u0041"}"#,
        r#"{"channel":"pong","s":"\uD83D\uDE00"}"#,
        "{\"channel\":\"pong\",\"s\":\"raw\nnewline\"}",
        r#"{malformed"#,
        r#"{"channel":"pong"} extra"#,
        r#"{"channel":"post","data":{"id":1,"response":{"type":"action","payload":{"status":"ok","code":"OTHER","response":{"data":{"statuses":[{"resting":{"oid":5}}]}}}}}}"#,
        r#"{"channel":"post","data":{"id":2,"response":{"type":"action","payload":{"status":"ok","errorType":"Transmission","message":"OrderTransmissionFailed"}}}}"#,
        r#"{"channel":"post","data":{"id":3,"response":{"type":"action","payload":{"status":"ok","response":{"data":{"statuses":[{"filled":{"oid":9}},{"error":"bad \"quote\""}]}}}}}}"#,
        r#"{"channel":"post","data":{"id":4,"response":{"type":"action","payload":{"status":"ok","response":{"data":{"statuses":[123]}}}}}}"#,
        r#"{"channel":"post","data":{"id":5,"response":{"type":"action","payload":null}}}"#,
        r#"{"channel":"post","data":{"id":6,"response":{"type":"action"}}}"#,
        r#"{"channel":"post","data":{"id":-1,"response":{"type":"action","payload":{"status":"ok"}}}}"#,
        r#"{"channel":"post","data":{"id":7,"response":null}}"#,
        r#"{"channel":"error","data":{"id":8,"message":"429 Too Many Requests"}}"#,
        r#"{"channel":"error","data":"503 upstream"}"#,
        r#"{"channel":"pong","channel":"post","data":{"id":1,"id":9,"response":{"type":"action","payload":{"status":"ok","response":{"data":{"statuses":["success"]}}}}}}"#,
        &nested_arr_127,
        &nested_arr_128,
        &nested_arr_129,
        &nested_obj_127,
        &nested_obj_128,
        &nested_obj_129,
        &alt_127,
        &alt_128,
        &string_with_braces,
        carbon_c1,
        carbon_c2,
        carbon_c3,
        carbon_c4,
        &big_int_frame,
        &deep_post_frame,
    ];

    for raw in edges {
        for &shape in &shapes {
            let obs = classify_frame_observed(raw, |_| shape);
            let (ref_reply, ref_cap) = reference_classify(raw, shape);
            assert_eq!(
                obs.reply, ref_reply,
                "reply mismatch for {raw} shape={shape:?}"
            );
            let obs_cap = obs
                .action_payload
                .map(|(i, s)| (i, serde_json::from_str::<Value>(s).unwrap()));
            assert_eq!(obs_cap, ref_cap, "payload mismatch for {raw}");
        }
    }

    let mut seed: u64 = 0x517C_C1B7_2722_0A95;
    let mut next = || {
        seed = seed.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = seed;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    };
    let status_items = [
        json!("success"),
        json!({"resting": {"oid": 101}}),
        json!({"filled": {"oid": 202, "totalSz": "0.1", "avgPx": "100.0"}}),
        json!({"error": "Post only would cross"}),
        json!({"error": "429 Too Many Requests"}),
        json!({"resting": {"oid": 1}, "error": "err wins", "filled": {"oid": 2}}),
        json!({"resting": {"oid": 3}, "filled": {"oid": 4}}),
        json!({"unknown": true}),
        json!(null),
    ];
    for i in 0..2_000usize {
        let shape = shapes[i % shapes.len()];
        let id_val = match next() % 5 {
            0 => json!(1 + (next() % 500)),
            1 => json!(0),
            2 => json!(-5),
            3 => json!("99"),
            _ => Value::Null,
        };
        let chan = match next() % 4 {
            0 | 1 => "post",
            2 => "error",
            _ => "l2Book",
        };
        let rtype = match next() % 3 {
            0 => "action",
            1 => "error",
            _ => "other",
        };
        let n_items = (next() % 4) as usize;
        let items: Vec<Value> = (0..n_items)
            .map(|_| status_items[(next() as usize) % status_items.len()].clone())
            .collect();
        let payload = match next() % 6 {
            0 => {
                json!({"status": "ok", "response": {"type": "order", "data": {"statuses": items}}})
            }
            1 => json!({"status": "ok", "response": {"type": "default"}}),
            2 => json!({"status": "err", "response": "429 Too Many Requests"}),
            3 => json!({"status": "err", "response": "Invalid nonce"}),
            4 => {
                json!({"errorType": "Transmission", "status": "ok", "message": "OrderTransmissionFailed"})
            }
            _ => json!("400 Bad Request"),
        };
        let frame = json!({
            "channel": chan,
            "data": {"id": id_val, "response": {"type": rtype, "payload": payload}}
        })
        .to_string();
        let obs = classify_frame_observed(&frame, |_| shape);
        let (ref_reply, ref_cap) = reference_classify(&frame, shape);
        assert_eq!(obs.reply, ref_reply, "iter={i} frame={frame}");
        let obs_cap = obs
            .action_payload
            .map(|(id, s)| (id, serde_json::from_str::<Value>(s).unwrap()));
        assert_eq!(obs_cap, ref_cap, "iter={i} cap mismatch frame={frame}");
    }
}

#[test]
fn overflow_or_deep_frame_preserves_tracked_shape_and_captures_no_payload() {
    const SYNTH_KEY: &str = "0x0123456789012345678901234567890123456789012345678901234567890123";
    let signer = HyperliquidSigner::from_private_key(SYNTH_KEY).unwrap();
    let asset = PerpAsset {
        name: "BTC".to_owned(),
        sz_decimals: 5,
        max_leverage: 20,
        is_delisted: false,
        growth_mode: None,
        deployer_fee_scale: None,
    };
    let wire = OrderWire::new(
        0,
        &asset,
        &PerpOrder {
            is_buy: true,
            limit_price: Decimal::from_str("95000").unwrap(),
            size: Decimal::from_str("0.01").unwrap(),
            reduce_only: false,
            time_in_force: TimeInForce::Alo,
            client_order_id: None,
        },
    )
    .unwrap();
    let op = HyperliquidWsOp::sign_order(
        &signer,
        Network::Mainnet,
        &OrderAction::new(vec![wire]).unwrap(),
        1_700_000_000_001,
        None,
        None,
    )
    .unwrap();

    let codec = HyperliquidWsCodec::new();
    codec.encode_post(7, &op).unwrap();

    let bad_overflow = r#"{"channel":"post","data":{"id":7,"response":{"type":"action","payload":{"status":"ok","x":1e400,"response":{"type":"order","data":{"statuses":[{"filled":{"oid":42}}]}}}}}}"#;
    let obs_bad = codec.classify_observed(bad_overflow);
    assert_eq!(obs_bad.action_payload, None);
    assert!(matches!(
        obs_bad.reply,
        WsRpcReply::Outcome {
            id: None,
            outcome: PostOutcome::Uncertain { ref message, .. }
        } if message == "malformed JSON WS frame"
    ));

    // Shape for id=7 must STILL be intact so a valid reply (e.g. missing statuses for Order)
    // is still judged against Order(1) instead of falling back to untyped Confirmed200!
    let valid_without_statuses = r#"{"channel":"post","data":{"id":7,"response":{"type":"action","payload":{"status":"ok","response":{"type":"default"}}}}}"#;
    let obs_after = codec.classify_observed(valid_without_statuses);
    assert!(matches!(
        obs_after.reply,
        WsRpcReply::Outcome {
            id: Some(7),
            outcome: PostOutcome::Uncertain {
                status: Some(200),
                ..
            }
        }
    ));
}
