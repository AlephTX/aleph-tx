use aleph_tx::exchanges::arcus::{
    SignedRequest as ArcusSignedRequest,
    ws_codec::{
        ArcusWsCodec, ArcusWsResponseClass, ArcusWsSignedPost,
        classify_ws_response as classify_arcus_ws_response,
        classify_ws_value as classify_arcus_ws_value, reject_effect as arcus_reject_effect,
    },
};
use aleph_tx::exchanges::hyperliquid::{
    CancelAction, CancelWire, HyperliquidSigner, HyperliquidWsCodec, HyperliquidWsOp, Network,
    OrderAction, OrderWire, PerpAsset, PerpOrder, ScheduleCancelAction, TimeInForce,
    classify_ws_response as classify_hl_ws_response,
};
#[cfg(feature = "venue-lighter")]
use aleph_tx::exchanges::lighter::ws_codec::{
    LighterWsCodec, LighterWsOp, LighterWsResponseClass, classify_lighter_ws_response,
    classify_lighter_ws_value, lighter_reject_effect,
};
use aleph_tx::transport::ws_exec::{PostOutcome, WsPostCodec, WsRpcReply};
use rust_decimal::Decimal;
use serde_json::json;
use std::str::FromStr;

// Deterministic SplitMix64 PRNG so every CI run executes identical fuzz mutations.
struct SeededRng(u64);

impl SeededRng {
    fn new(seed: u64) -> Self {
        Self(seed)
    }

    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn next_usize(&mut self, bound: usize) -> usize {
        if bound == 0 {
            0
        } else {
            (self.next_u64() as usize) % bound
        }
    }

    fn mutate_bytes(&mut self, seed_str: &str) -> Vec<u8> {
        let mut buf = seed_str.as_bytes().to_vec();
        if buf.is_empty() {
            buf.push(b'{');
            return buf;
        }
        let ops = 1 + self.next_usize(6);
        for _ in 0..ops {
            match self.next_usize(5) {
                0 => {
                    // Truncate
                    let cut = self.next_usize(buf.len() + 1);
                    buf.truncate(cut);
                }
                1 => {
                    // Flip bits at random offset
                    if !buf.is_empty() {
                        let idx = self.next_usize(buf.len());
                        buf[idx] ^= (self.next_u64() & 0xFF) as u8;
                    }
                }
                2 => {
                    // Insert structural JSON / control byte
                    const TOKENS: &[u8] = b"{}[]:,\"\\0-9nulltruefalse\x00\x7f\n";
                    let pos = self.next_usize(buf.len() + 1);
                    let byte = TOKENS[self.next_usize(TOKENS.len())];
                    buf.insert(pos, byte);
                }
                3 => {
                    // Delete slice
                    if buf.len() > 2 {
                        let a = self.next_usize(buf.len());
                        let b = a + self.next_usize(buf.len() - a).min(16);
                        buf.drain(a..b);
                    }
                }
                _ => {
                    // Splice a chunk
                    if buf.len() >= 4 {
                        let start = self.next_usize(buf.len());
                        let end = (start + 1 + self.next_usize(12)).min(buf.len());
                        let chunk = buf[start..end].to_vec();
                        let pos = self.next_usize(buf.len() + 1);
                        buf.splice(pos..pos, chunk);
                    }
                }
            }
            if buf.len() > 4096 {
                buf.truncate(4096);
            }
        }
        buf
    }

    fn random_json_value(&mut self, depth: u8) -> serde_json::Value {
        if depth >= 3 {
            return match self.next_usize(6) {
                0 => serde_json::Value::Null,
                1 => serde_json::Value::Bool(self.next_u64() & 1 == 0),
                2 => json!(self.next_u64()),
                3 => json!(-(self.next_u64() as i64)),
                4 => json!(format!("tok_{}", self.next_u64() & 0xFFFF)),
                _ => json!("200"),
            };
        }
        const KEYS: &[&str] = &[
            "type",
            "channel",
            "method",
            "id",
            "status",
            "httpStatus",
            "code",
            "data",
            "result",
            "response",
            "payload",
            "error",
            "errorType",
            "rejectionReason",
            "message",
            "retryAfterMs",
            "retry_after_ms",
            "retry_after",
            "reason",
            "orderId",
            "clientId",
            "tx_hash",
            "tx_hashes",
            "statuses",
            "openOrders",
        ];
        match self.next_usize(4) {
            0 => {
                let mut map = serde_json::Map::new();
                let count = 1 + self.next_usize(6);
                for _ in 0..count {
                    let key = KEYS[self.next_usize(KEYS.len())].to_owned();
                    let val = self.random_json_value(depth + 1);
                    map.insert(key, val);
                }
                serde_json::Value::Object(map)
            }
            1 => {
                let count = self.next_usize(5);
                let arr = (0..count)
                    .map(|_| self.random_json_value(depth + 1))
                    .collect();
                serde_json::Value::Array(arr)
            }
            _ => self.random_json_value(3),
        }
    }
}

fn ref_classify_arcus(raw: &str) -> ArcusWsResponseClass {
    match serde_json::from_str::<serde_json::Value>(raw) {
        Ok(val) => classify_arcus_ws_value(&val),
        Err(_) => ArcusWsResponseClass::Uncertain {
            id: None,
            status: None,
            message: "malformed JSON WS frame".to_owned(),
        },
    }
}

#[cfg(feature = "venue-lighter")]
fn ref_classify_lighter(raw: &str) -> LighterWsResponseClass {
    match serde_json::from_str::<serde_json::Value>(raw) {
        Ok(val) => classify_lighter_ws_value(&val),
        Err(_) => LighterWsResponseClass::Uncertain {
            id: None,
            status: None,
            message: "malformed JSON WS frame".to_owned(),
        },
    }
}

#[test]
fn fuzz_arcus_ws_codec_seeded() {
    let deep_127 = format!(
        r#"{{"type":"channel_data","x":{}{}}}"#,
        "[".repeat(126),
        "]".repeat(126)
    );
    let deep_128 = format!(
        r#"{{"type":"channel_data","x":{}{}}}"#,
        "[".repeat(127),
        "]".repeat(127)
    );
    let seeds = [
        r#"{"type":"connected"}"#,
        r#"{"type":"subscribed","channel":"orders"}"#,
        r#"{"type":"degraded","channel":"l2Orderbook","id":"NVDA-USD"}"#,
        r#"{"id":"BTC-USD","channel":"bbo"}"#,
        r#"{"type":"channel_data","type":"error","id":9,"message":"dup key wins"}"#,
        r#"{"type":"error","type":"channel_data","id":9}"#,
        r#"{"typ\u0065":"chann\u0065l_data","contents":{"a":1}}"#,
        r#"{"type":"channel_data","bad":"\uD800"}"#,
        r#"{"type":"channel_data","bad":1e400}"#,
        r#"{"type":"channel_data","bad":[1,2,]}"#,
        r#"{"type":null,"id":"BTC-USD","status":500}"#,
        r#"{"type":123,"id":"BTC-USD","error":"ignored-because-string-id"}"#,
        r#"{"type":"","id":"BTC-USD"}"#,
        r#"{"type":"error","id":"BTC-USD","message":"must-stay-error"}"#,
        &deep_127,
        &deep_128,
        r#"{"method":"placeOrder","id":1,"status":202,"result":{"orderId":"o1","clientId":"c1"}}"#,
        r#"{"method":"modifyOrder","id":2,"status":200,"result":{"orderId":"o2","status":"OPEN"}}"#,
        r#"{"method":"modifyOrder","id":3,"status":200,"result":{"rejectionReason":"POST_ONLY_WOULD_CROSS"}}"#,
        r#"{"id":4,"status":429,"error":{"type":"RateLimitedError","errorType":"RateLimit","retryAfterMs":1500,"reason":"order_rate_limit","message":"slow down"}}"#,
        r#"{"id":5,"status":500,"error":{"errorType":"Transmission","message":"OrderTransmissionFailed"}}"#,
        r#"{"id":6,"status":404,"error":{"code":"ORDER_NOT_FOUND","message":"gone"}}"#,
        r#"{"type":"get","method":"orders","id":7,"status":200,"result":{"openOrders":[]}}"#,
        r#"{"id":null,"status":"REJECTED","code":"INVALID_SIGNATURE"}"#,
        r#"{}"#,
        r#"[]"#,
        r#"null"#,
        r#""string-only""#,
    ];

    let codec = ArcusWsCodec;

    // 1. Seed corpus and prefix truncations (exact differential parity with DOM classifier)
    for seed in seeds {
        assert_eq!(
            classify_arcus_ws_response(seed),
            ref_classify_arcus(seed),
            "arcus seed parity mismatch: {seed}"
        );
        let _ = codec.classify_response(seed);
        for end in 0..=seed.len() {
            if seed.is_char_boundary(end) {
                let prefix = &seed[..end];
                assert_eq!(
                    classify_arcus_ws_response(prefix),
                    ref_classify_arcus(prefix),
                    "arcus prefix parity mismatch: {prefix}"
                );
                let _ = codec.classify_response(prefix);
            }
        }
    }

    // 2. Malformed non-JSON must always yield Uncertain, never Accepted202 / Confirmed200 / NonRpcFrame
    assert!(matches!(
        classify_arcus_ws_response("{bad json"),
        ArcusWsResponseClass::Uncertain { id: None, .. }
    ));
    assert!(matches!(
        codec.classify_response("{bad json"),
        WsRpcReply::Outcome {
            id: None,
            outcome: PostOutcome::Uncertain { .. }
        }
    ));

    // 3. Seeded byte mutations + random JSON structures (exact differential parity)
    let mut rng = SeededRng::new(0xA1E9_A2C5_0001);
    for i in 0..2_000 {
        let seed = seeds[i % seeds.len()];
        let mutated = rng.mutate_bytes(seed);
        let raw = String::from_utf8_lossy(&mutated);
        assert_eq!(
            classify_arcus_ws_response(&raw),
            ref_classify_arcus(&raw),
            "arcus mutated parity mismatch iter={i}"
        );
        let _ = codec.classify_response(&raw);

        let rand_val = rng.random_json_value(0);
        let rand_str = rand_val.to_string();
        assert_eq!(
            classify_arcus_ws_response(&rand_str),
            ref_classify_arcus(&rand_str),
            "arcus random parity mismatch iter={i} raw={rand_str}"
        );
        let _ = codec.classify_response(&rand_str);
        let _ = arcus_reject_effect(
            if i % 2 == 0 {
                "modifyOrder"
            } else {
                "placeOrder"
            },
            Some((rng.next_u64() % 600) as u16),
            Some("POST_ONLY_WOULD_CROSS"),
        );
    }

    // 4. Signed envelope encoding guard (id=0 error, id>=1 ok)
    let signed = ArcusWsSignedPost::from_signed_request(ArcusSignedRequest {
        path: "/v1/placeOrder",
        body: json!({"clientId": "c-1", "reduceOnly": false}),
        api_key: "synthetic-key".to_owned(),
        timestamp_ns: 1_700_000_000_000_000_000,
        signature: "synthetic-sig".to_owned(),
    })
    .expect("valid signed request");
    assert!(codec.encode_post(0, &signed).is_err());
    assert!(codec.encode_post(1, &signed).is_ok());
}

#[test]
fn fuzz_hyperliquid_ws_codec_seeded() {
    const SYNTH_KEY: &str = "0x0123456789012345678901234567890123456789012345678901234567890123";
    const CLOID_A: &str = "0x00000000000000000000000000000001";

    let signer = HyperliquidSigner::from_private_key(SYNTH_KEY).expect("valid synthetic key");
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
            client_order_id: Some(CLOID_A.to_owned()),
        },
    )
    .expect("order wire");
    let order_op = HyperliquidWsOp::sign_order(
        &signer,
        Network::Mainnet,
        &OrderAction::new(vec![wire]).unwrap(),
        1_700_000_000_001,
        None,
        None,
    )
    .expect("signed order");
    let cancel_op = HyperliquidWsOp::sign_cancel(
        &signer,
        Network::Mainnet,
        &CancelAction::new(vec![CancelWire { a: 0, o: 42 }]).expect("cancel action"),
        1_700_000_000_002,
        None,
        None,
    )
    .expect("signed cancel");
    let sched_op = HyperliquidWsOp::sign_schedule_cancel(
        &signer,
        Network::Mainnet,
        &ScheduleCancelAction::new(None),
        1_700_000_000_003,
        None,
        None,
    )
    .expect("signed schedule cancel");

    let seeds = [
        r#"{"channel":"l2Book","data":{"coin":"BTC","time":1700000000000}}"#,
        r#"{"channel":"pong"}"#,
        r#"{"channel":"error","data":"429 Too Many Requests"}"#,
        r#"{"channel":"post","data":{"id":1,"response":{"type":"action","payload":{"status":"ok","response":{"type":"order","data":{"statuses":[{"resting":{"oid":101}}]}}}}}}"#,
        r#"{"channel":"post","data":{"id":2,"response":{"type":"action","payload":{"status":"ok","response":{"type":"order","data":{"statuses":[{"filled":{"oid":102,"totalSz":"0.01","avgPx":"95000"}}]}}}}}}"#,
        r#"{"channel":"post","data":{"id":3,"response":{"type":"action","payload":{"status":"ok","response":{"type":"order","data":{"statuses":[{"error":"Post only order would have immediately matched"}]}}}}}}"#,
        r#"{"channel":"post","data":{"id":4,"response":{"type":"action","payload":{"status":"err","response":"Invalid nonce"}}}}"#,
        r#"{"channel":"post","data":{"id":5,"response":{"type":"error","payload":"429 rate limit exceeded"}}}"#,
        r#"{"channel":"post","data":{"id":6,"response":{"type":"action","payload":{"errorType":"Transmission","message":"OrderTransmissionFailed"}}}}"#,
        r#"{"channel":"post","data":{"id":7,"response":{"type":"unknown","payload":null}}}"#,
        r#"{"channel":"post","data":{"id":8}}"#,
        r#"{}"#,
    ];

    let codec = HyperliquidWsCodec::new();
    for seed in seeds {
        let _ = classify_hl_ws_response(seed);
        let _ = codec.classify_response(seed);
        for end in 0..=seed.len() {
            if seed.is_char_boundary(end) {
                let prefix = &seed[..end];
                let _ = classify_hl_ws_response(prefix);
                let _ = codec.classify_response(prefix);
            }
        }
    }

    assert!(matches!(
        classify_hl_ws_response("{invalid"),
        WsRpcReply::Outcome {
            id: None,
            outcome: PostOutcome::Uncertain { .. }
        }
    ));

    let mut rng = SeededRng::new(0xA1E9_BEEF_0002);
    let ops = [&order_op, &cancel_op, &sched_op];
    for i in 0..2_000 {
        let id = (i as u64 % 1_100) + 1;
        let op = ops[i % ops.len()];
        let _ = codec.encode_post(id, op);

        let seed = seeds[i % seeds.len()];
        let mutated = rng.mutate_bytes(seed);
        let raw = String::from_utf8_lossy(&mutated);
        let _ = classify_hl_ws_response(&raw);
        let _ = codec.classify_response(&raw);

        let mut rand_val = rng.random_json_value(0);
        if let Some(obj) = rand_val.as_object_mut()
            && i % 3 == 0
        {
            obj.insert("channel".to_owned(), json!("post"));
            obj.insert(
                "data".to_owned(),
                json!({
                    "id": id,
                    "response": {
                        "type": if i % 2 == 0 { "action" } else { "error" },
                        "payload": rng.random_json_value(1),
                    }
                }),
            );
        }
        let rand_str = rand_val.to_string();
        let _ = classify_hl_ws_response(&rand_str);
        let _ = codec.classify_response(&rand_str);
    }
}

#[cfg(feature = "venue-lighter")]
#[test]
fn fuzz_lighter_ws_codec_seeded() {
    let single_op = LighterWsOp::send_tx(
        14,
        json!({"AccountIndex": 1, "ClientOrderIndex": 42, "Nonce": 7}),
        Some(42),
        false,
    )
    .expect("valid single tx");
    let batch_op = LighterWsOp::send_tx_batch(
        vec![14, 15],
        vec![
            json!({"AccountIndex": 1, "ClientOrderIndex": 43, "Nonce": 8}),
            json!({"AccountIndex": 1, "ClientOrderIndex": 44, "Nonce": 9}),
        ],
        true,
    )
    .expect("valid batch tx");

    let deep_127 = format!(
        r#"{{"type":"update/order_book:0","x":{}{}}}"#,
        "[".repeat(126),
        "]".repeat(126)
    );
    let deep_128 = format!(
        r#"{{"type":"update/order_book:0","x":{}{}}}"#,
        "[".repeat(127),
        "]".repeat(127)
    );
    let seeds = [
        r#"{"type":"connected"}"#,
        r#"{"type":"subscribed/order_book:0","channel":"order_book:0"}"#,
        r#"{"type":"update/order_book:0","channel":"order_book:0"}"#,
        r#"{"type":"pong"}"#,
        r#"{"type":"update/order_book:0","type":"error","id":"8","message":"dup key wins"}"#,
        r#"{"type":"error","type":"update/order_book:0","id":"8"}"#,
        r#"{"typ\u0065":"update\/trade:11","trades":[]}"#,
        r#"{"type":"update/order_book:0","bad":"\uD800"}"#,
        r#"{"type":"update/order_book:0","bad":1e400}"#,
        r#"{"type":"update/order_book:0","bad":[1,2,]}"#,
        &deep_127,
        &deep_128,
        r#"{"type":"jsonapi/sendtx","id":"1","code":200,"tx_hash":"0xabc"}"#,
        r#"{"type":"jsonapi/sendtxbatch","id":"2","code":200,"tx_hashes":["0x1","0x2"]}"#,
        r#"{"id":"3","error":{"code":23000,"message":"too many requests","retryAfterMs":2500}}"#,
        r#"{"id":"4","status":429,"error":{"errorType":"RateLimit","retry_after":3}}"#,
        r#"{"type":"jsonapi/sendtxbatch","id":"5","error":{"code":21514,"message":"batch too large"}}"#,
        r#"{"type":"jsonapi/sendtx","id":"6","error":{"code":21104,"message":"invalid nonce"}}"#,
        r#"{"error":{"code":21711,"message":"id-less error"}}"#,
        r#"{"id":"7","status":503,"message":"upstream unavailable"}"#,
        r#"{}"#,
        r#"[]"#,
        r#"null"#,
        r#""string-only""#,
    ];

    let codec = LighterWsCodec::new();
    for seed in seeds {
        assert_eq!(
            classify_lighter_ws_response(seed),
            ref_classify_lighter(seed),
            "lighter seed parity mismatch: {seed}"
        );
        let _ = codec.classify_response(seed);
        for end in 0..=seed.len() {
            if seed.is_char_boundary(end) {
                let prefix = &seed[..end];
                assert_eq!(
                    classify_lighter_ws_response(prefix),
                    ref_classify_lighter(prefix),
                    "lighter prefix parity mismatch: {prefix}"
                );
                let _ = codec.classify_response(prefix);
            }
        }
    }

    assert!(matches!(
        classify_lighter_ws_response("not-json"),
        LighterWsResponseClass::Uncertain { id: None, .. }
    ));

    let mut rng = SeededRng::new(0xA1E9_CAFE_0003);
    for i in 0..2_000 {
        let id = (i as u64 % 1_100) + 1;
        let op = if i % 2 == 0 { &single_op } else { &batch_op };
        let _ = codec.encode_post(id, op);

        let seed = seeds[i % seeds.len()];
        let mutated = rng.mutate_bytes(seed);
        let raw = String::from_utf8_lossy(&mutated);
        assert_eq!(
            classify_lighter_ws_response(&raw),
            ref_classify_lighter(&raw),
            "lighter mutated parity mismatch iter={i}"
        );
        let _ = codec.classify_response(&raw);

        let rand_val = rng.random_json_value(0);
        let rand_str = rand_val.to_string();
        assert_eq!(
            classify_lighter_ws_response(&rand_str),
            ref_classify_lighter(&rand_str),
            "lighter random parity mismatch iter={i} raw={rand_str}"
        );
        let _ = codec.classify_response(&rand_str);
        let _ = lighter_reject_effect(Some((rng.next_u64() % 30_000) as i32), i % 2 == 1);
    }
}
