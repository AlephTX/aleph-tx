//! Synthetic protocol boundaries for public prints consumed by TFI and shadow fills.
use super::*;
use serde_json::{Value, json};

const BLOCK_MS: u64 = 1_800_000_000_000;

fn row(id: i64) -> Value {
    json!({
        "trade_id": id, "market_id": 11, "timestamp": BLOCK_MS,
        "transaction_time": BLOCK_MS * 1000 + 100,
        "price": "100.5", "size": "2", "is_maker_ask": true
    })
}

fn parse(
    parser: &mut LighterPublicTradeParser,
    out: &mut Vec<LighterPublicTrade>,
    snapshot: bool,
    rows: Value,
) -> std::result::Result<ParsedTradeFrameMeta, FrameProtocolError> {
    let kind = if snapshot {
        "subscribed/trade"
    } else {
        "update/trade"
    };
    let frame = json!({"type": kind, "channel":"trade:11", "trades": rows});
    parser.parse_frame_into(&frame.to_string(), BLOCK_MS + 1, out)
}

#[test]
fn malformed_trade_snapshots_cannot_unlock_ready_or_seed_any_ids() {
    let mut parser = LighterPublicTradeParser::new([11], 2).unwrap();
    let mut out = vec![];
    for bad in [
        r#"{"type":"subscribed/trade","channel":"trade:11"}"#,
        r#"{"type":"subscribed/trade","channel":"trade:+11","trades":[]}"#,
        r#"{"type":"subscribed/trade","channel":"trade:11","trades":[[7,11]]}"#,
        r#"{"type":"subscribed/trade","channel":"trade:11","trades":[{"trade_id":" 7","market_id":11}]}"#,
        r#"{"type":"subscribed/trade","channel":"trade:11","trades":[{"trade_id":7,"market_id":11},{"trade_id":8,"market_id":12}]}"#,
    ] {
        assert!(parser.parse_frame_into(bad, BLOCK_MS, &mut out).is_err());
        assert!(!parser.is_ready());
    }
    assert!(parse(&mut parser, &mut out, true, json!([row(7), row(8), row(9)])).is_err());
    assert!(!parser.is_ready());
    parse(&mut parser, &mut out, true, json!([])).unwrap();
    let positional = json!([7, 11, BLOCK_MS, 100.5, 2, true]);
    assert!(parse(&mut parser, &mut out, false, json!([row(8), positional])).is_err());
    assert!(out.is_empty());
    parse(&mut parser, &mut out, false, json!([row(7), row(8)])).unwrap();
    assert_eq!(out.len(), 2);
}

#[test]
fn live_identity_conflict_rejects_siblings_and_preserves_the_previous_fifo() {
    let mut parser = LighterPublicTradeParser::new([11], 3).unwrap();
    let mut out = vec![];
    parse(&mut parser, &mut out, true, json!([])).unwrap();
    parse(&mut parser, &mut out, false, json!([row(1)])).unwrap();
    for (field, value) in [
        ("price", json!(101)),
        ("size", json!("1")),
        ("is_maker_ask", json!(false)),
        ("timestamp", json!(BLOCK_MS - 1)),
        ("transaction_time", json!(BLOCK_MS * 1000 + 101)),
    ] {
        let mut conflict = row(1);
        conflict["trade_id"] = json!("1");
        conflict[field] = value;
        assert!(parse(&mut parser, &mut out, false, json!([row(2), conflict])).is_err());
        assert!(out.is_empty());
        conflict["trade_id"] = json!(2);
        assert!(parse(&mut parser, &mut out, false, json!([row(2), conflict])).is_err());
        assert!(out.is_empty());
    }
    parse(&mut parser, &mut out, false, json!([row(2), row(1)])).unwrap();
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].trade_id, 2);
}

#[test]
fn replay_inside_fifo_rollover_does_not_double_count_or_reorder_prints() {
    let mut parser = LighterPublicTradeParser::new([11], 2).unwrap();
    let mut out = vec![];
    parse(&mut parser, &mut out, true, json!([row(7)])).unwrap();
    parse(&mut parser, &mut out, false, json!([row(8), row(9)])).unwrap();
    let mut duplicate = row(10);
    duplicate["trade_id"] = json!("10");
    duplicate["price"] = json!(100.5);
    let meta = parse(
        &mut parser,
        &mut out,
        false,
        json!([row(11), row(8), row(10), duplicate, row(7)]),
    )
    .unwrap();
    assert_eq!(
        meta,
        ParsedTradeFrameMeta::Processed {
            became_ready: false,
            skipped_invalid: 0,
            duplicates: 3
        }
    );
    assert_eq!(out.iter().map(|p| p.trade_id).collect::<Vec<_>>(), [11, 10]);
    assert!(
        parse(
            &mut parser,
            &mut out,
            false,
            json!([row(12), row(13), row(14)])
        )
        .is_err()
    );
    assert!(out.is_empty());
    parse(&mut parser, &mut out, false, json!([row(12), row(11)])).unwrap();
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].trade_id, 12);
}

#[test]
fn missing_or_inconsistent_block_time_never_turns_into_a_fresh_print() {
    let mut parser = LighterPublicTradeParser::new([11], 8).unwrap();
    let mut out = vec![];
    parse(&mut parser, &mut out, true, json!([])).unwrap();
    let mut early = row(1);
    early["transaction_time"] = json!(BLOCK_MS * 1000 - 1);
    let mut absent = row(2);
    absent["timestamp"] = Value::Null;
    let mut nanos = row(3);
    nanos["transaction_time"] = json!(BLOCK_MS * 1_000_000);
    let mut legacy = row(4);
    legacy["transaction_time"] = json!(0);
    let meta = parse(
        &mut parser,
        &mut out,
        false,
        json!([early, absent, nanos, legacy]),
    )
    .unwrap();
    assert_eq!(
        meta,
        ParsedTradeFrameMeta::Processed {
            became_ready: false,
            skipped_invalid: 3,
            duplicates: 0
        }
    );
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].trade_id, 4);
    assert_eq!(out[0].exchange_ts_ms, Some(BLOCK_MS));
    assert_eq!(out[0].received_at_ms, BLOCK_MS + 1);
    parse(
        &mut parser,
        &mut out,
        false,
        json!([row(1), row(2), row(3)]),
    )
    .unwrap();
    assert_eq!(out.len(), 3);
}

#[test]
fn public_trade_text_and_numeric_identity_must_agree_before_dedup() {
    // A floating-point comparison cannot distinguish the last bit here.
    let id = (1_i64 << 53) + 1;
    let mut parser = LighterPublicTradeParser::new([11], 8).unwrap();
    let mut out = vec![];
    let mut bad = row(id);
    bad["trade_id_str"] = json!((id - 1).to_string());
    assert!(parse(&mut parser, &mut out, true, json!([bad])).is_err());
    assert!(!parser.is_ready());
    parse(&mut parser, &mut out, true, json!([])).unwrap();
    for value in [json!((id - 1).to_string()), json!("01"), json!(null)] {
        bad["trade_id_str"] = value;
        assert!(parse(&mut parser, &mut out, false, json!([row(1), bad])).is_err());
        assert!(out.is_empty());
    }
    let mut good = row(id);
    good["trade_id_str"] = json!(id.to_string());
    parse(&mut parser, &mut out, false, json!([row(1), good])).unwrap();
    assert_eq!(out.iter().map(|p| p.trade_id).collect::<Vec<_>>(), [1, id]);
}
