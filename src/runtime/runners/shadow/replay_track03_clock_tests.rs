use super::*;
use crate::strategy::queue_priority_mm::QueuePriorityMmConfig;
use crate::strategy::track_shadow::{Track03ArmShadowConfig, Track03ShadowReport};
use serde_json::{Value, json};

const START: u64 = 1_795_564_800_000;

fn bbo(offset: u64, valid: bool) -> Value {
    let (bid, ask, size) = if valid {
        (100.0, 100.2, 5.0)
    } else {
        (0.0, 0.0, 0.0)
    };
    json!({
        "kind": "track3_bbo", "symbol_id": 1006, "now_ms": START + offset,
        "recv_ms": START + offset, "bid": bid, "ask": ask, "bid_sz": size, "ask_sz": size
    })
}

fn print(aligned_ms: Option<u64>, size: f64) -> Value {
    let mut row = json!({
        "kind": "track3_print", "symbol_id": 1006, "now_ms": START + 550,
        "recv_ms": START + 545, "price": 99.95, "size": size, "is_buy_aggressor": false
    });
    if let Some(aligned_ms) = aligned_ms {
        row["venue_clock"] =
            json!({"source_ms": START + aligned_ms + 120, "collector_minus_venue_ms": -120});
    }
    row
}

fn parse(rows: &[Value]) -> Result<Vec<ReplayEvent>> {
    let tape = rows
        .iter()
        .map(Value::to_string)
        .collect::<Vec<_>>()
        .join("\n");
    parse_replay_events(tape.as_bytes())
}

fn replay(rows: &[Value], activation_delay_ms: u64) -> Track03ShadowReport {
    let cfg = Track03ShadowConfig {
        allowlisted_symbols: vec!["AAPL".to_string()],
        arms: vec![Track03ArmShadowConfig {
            symbol: "AAPL".to_string(),
            symbol_id: 1006,
            target_exchange_id: 2,
            ref_exchange_ids: vec![7],
            queue_ahead_fraction: 0.0,
            cancel_delay_ms: 200,
            maker_activation_delay_ms: Some(activation_delay_ms),
            strategy: QueuePriorityMmConfig {
                tick_size: 0.01,
                lot_size: 0.01,
                min_notional_usd: 10.0,
                ladder_levels: 1,
                min_penny_spread_ticks: 99,
                min_entry_edge_bps: 0.1,
                quote_notional_usd: 200.0,
                max_position_notional_usd: 400.0,
                max_book_age_ms: 400,
                require_fresh_reference: false,
                ..QueuePriorityMmConfig::default()
            },
            ..Track03ArmShadowConfig::default()
        }],
        ..Track03ShadowConfig::default()
    };
    let tape = rows
        .iter()
        .map(Value::to_string)
        .collect::<Vec<_>>()
        .join("\n");
    let ShadowOutput::Track03(streamed) = replay_track03(
        cfg.clone(),
        Box::new(replay_events(tape.as_bytes())),
        utc_day_from_ms(START),
    )
    .unwrap() else {
        unreachable!()
    };
    let mut session = Track03ShadowSession::new(cfg, utc_day_from_ms(START)).unwrap();
    for event in parse(rows).unwrap() {
        dispatch_track03_event(&mut session, event).unwrap();
    }
    let buffered = session.report();
    assert_eq!(streamed, buffered);
    streamed
}

#[test]
fn streaming_defers_bad_tail_but_persistent_output_validates_before_dispatch() {
    let path = std::env::temp_dir().join(format!("shadow-{}.jsonl", uuid::Uuid::new_v4()));
    fs::write(&path, format!("\n{}\n\n{{", bbo(0, true))).unwrap();
    let clock = aleph_domain::SystemClock;
    let (day, mut stream) = open_replay(&path, false, &clock).unwrap();
    assert_eq!(day, utc_day_from_ms(START));
    assert_eq!(stream.next().unwrap().unwrap().dispatch_ms(), START);
    let late = stream.next().unwrap().unwrap_err();
    let early = open_replay(&path, true, &clock).err().unwrap();
    fs::remove_file(&path).unwrap();
    for err in [early, late] {
        assert!(format!("{err:#}").contains("parse event at line 4"));
    }
}

#[test]
fn delayed_print_matches_pre_cancel_venue_interval_and_conserves_volume() {
    for retire_before_receipt in [false, true] {
        let mut rows = vec![bbo(0, true), bbo(200, true), bbo(300, false)];
        if retire_before_receipt {
            rows.push(bbo(505, false));
        } else {
            let mut before_cancel = rows.clone();
            let mut received_in_flight = print(Some(299), 0.75);
            received_in_flight["recv_ms"] = json!(START + 490);
            before_cancel.push(received_in_flight);
            let report = replay(&before_cancel, 0);
            assert_eq!(report.maker_fills, 1);
            assert_eq!(report.cancel_in_flight_toxic_fills, 0);
        }
        let mut past_cancel = rows.clone();
        let mut legacy = rows.clone();
        past_cancel.push(print(Some(500), 20.0));
        legacy.push(print(None, 20.0));
        assert_eq!(replay(&past_cancel, 0), replay(&legacy, 0));
        assert_eq!(replay(&legacy, 0).maker_fills, 0);

        rows.extend([print(Some(450), 0.50), print(Some(450), 0.25)]);
        let report = replay(&rows, 0);
        assert_eq!(report.maker_fills, 2);
        assert_eq!(report.cancel_in_flight_toxic_fills, 2);
        assert_eq!(report.cancels, 2);
        assert_eq!(report.taker_volume_usd, 0.0);
        assert!((report.arms[0].position_qty - 0.75).abs() < 1e-12);
        assert!((report.maker_volume_usd - 75.0).abs() < 0.1);
        assert!((report.capacity.peak_portfolio_position_gross_usd - 75.075).abs() < 1e-9);
        assert_eq!(
            report.capacity.unverified_maker_volume_usd,
            report.maker_volume_usd
        );
    }
}

#[test]
fn late_pre_activation_print_cannot_consume_order_or_turnover() {
    let mut rows = vec![bbo(0, true), bbo(200, true), print(Some(50), 20.0)];
    let before = replay(&rows, 100);
    assert_eq!(before.maker_fills, 0);
    assert_eq!(before.maker_volume_usd, 0.0);
    assert_eq!(before.arms[0].position_qty, 0.0);

    rows.push(print(Some(100), 0.75));
    // Venue time is older than the freshness cutoff. Actual receipt is current.
    let at_activation = replay(&rows, 100);
    assert_eq!(at_activation.maker_fills, 1);
    assert!((at_activation.arms[0].position_qty - 0.75).abs() < 1e-12);
}

#[test]
fn rejects_invalid_dual_clock_rows_with_line_number() {
    let legacy = parse(&[print(None, 1.0)]).unwrap();
    assert!(
        serde_json::to_value(&legacy[0])
            .unwrap()
            .get("venue_clock")
            .is_none()
    );
    let base = print(Some(450), 1.0);
    let mut no_receipt = base.clone();
    no_receipt.as_object_mut().unwrap().remove("recv_ms");
    let mut zero_receipt = base.clone();
    zero_receipt["recv_ms"] = json!(0);
    let mut missing_offset = base.clone();
    missing_offset["venue_clock"] = json!({"source_ms": START + 1});
    let mut invalid = vec![
        no_receipt,
        zero_receipt,
        missing_offset,
        print(Some(546), 1.0),
    ];
    for (key, value) in [
        ("recv_ms", json!(START + 551)),
        (
            "venue_clock",
            json!({"source_ms": 0, "collector_minus_venue_ms": 1}),
        ),
        (
            "venue_clock",
            json!({"source_ms": 1, "collector_minus_venue_ms": -2}),
        ),
        (
            "venue_clock",
            json!({"source_ms": u64::MAX, "collector_minus_venue_ms": 1}),
        ),
    ] {
        let mut row = base.clone();
        row[key] = value;
        invalid.push(row);
    }
    for row in invalid {
        let error = parse(&[bbo(0, true), row]).unwrap_err();
        assert!(error.to_string().contains("line 2"), "{error:#}");
    }
}
