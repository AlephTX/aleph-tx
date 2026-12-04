use super::*;
use serde_json::{Value, json};

const T: u64 = 1_800_000_000_000;

fn config() -> CaptureConfig {
    let mut config: CaptureConfig =
        serde_json::from_str(include_str!("../../examples/eth_capture.json")).unwrap();
    config.sample_ms = 100;
    config
}

fn row(source: &str, at: u64, payload: Value) -> Value {
    json!({"source":source,"event":"message","received_at_ms":at,"available_at_ms":at,"payload":payload})
}

fn footer(at: u64) -> Value {
    json!({"source":"collector","event":"end","received_at_ms":at,"available_at_ms":at})
}

fn lighter(at: u64, source_at: u64, nonce: u64, previous: u64, snapshot: bool) -> Value {
    row(
        "lighter",
        at,
        json!({
            "type": if snapshot { "subscribed/order_book" } else { "update/order_book" },
            "channel":"order_book:0",
            "order_book":{"nonce":nonce,"begin_nonce":previous,"last_updated_at":source_at*1000,
                "bids":[{"price":"1999.9","size":"4"}],"asks":[{"price":"2000.1","size":"5"}]}
        }),
    )
}

fn hl(source: &str, at: u64) -> Value {
    row(
        source,
        at,
        json!({"channel":"l2Book","data":{
            "coin":"ETH","time":at-1,"levels":[[{"px":"1999.9","sz":"4"}],[{"px":"2000.1","sz":"5"}]]
        }}),
    )
}

fn text(rows: &[Value]) -> String {
    rows.iter().map(|row| format!("{row}\n")).collect()
}

fn replay(config: &CaptureConfig, rows: &[Value]) -> (Coverage, Vec<Value>) {
    let mut out = Vec::new();
    let coverage = compile(
        config,
        text(rows).as_bytes(),
        &mut out,
        &VenueRegistry::default(),
    )
    .unwrap();
    let frames = String::from_utf8(out)
        .unwrap()
        .lines()
        .skip(1)
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    (coverage, frames)
}

#[test]
fn arcus_rest_context_accepts_request_clock_only_for_matching_public_context() {
    let mut market_ctx = row(
        "arcus",
        T + 10,
        json!({
            "channel":"funding_and_ctx","type":"message","id":"ETH-USD",
            "contents":{"ctxKind":"market_ctx","marketDisplayName":"ETH-USD","markPrice":"2000"}
        }),
    );
    market_ctx["market"] = json!("ETH-USD");
    market_ctx["request_sent_at_ms"] = json!(T + 8);
    let mut history = market_ctx.clone();
    history["payload"]["contents"] = json!({
        "ctxKind":"hourly_funding_history","market":"ETH-USD","fundingRates":[]
    });
    let rows_with = |context| {
        [
            lighter(T, T - 1, 10, 0, true),
            hl("hyperliquid", T),
            context,
            footer(T + 50),
        ]
    };
    for valid in [market_ctx.clone(), history.clone()] {
        let (coverage, _) = replay(&config(), &rows_with(valid));
        assert_eq!(coverage.source_messages.get("arcus"), Some(&1));
        assert_eq!(coverage.leg_book_updates, [1, 1]);
    }

    let mut wrong_channel = market_ctx.clone();
    wrong_channel["payload"]["channel"] = json!("l2Orderbook");
    let mut wrong_market = market_ctx.clone();
    wrong_market["market"] = json!("BTC-USD");
    let mut wrong_context_market = history.clone();
    wrong_context_market["payload"]["contents"]["market"] = json!("BTC-USD");
    let mut unknown_context = market_ctx.clone();
    unknown_context["payload"]["contents"]["ctxKind"] = json!("unknown");
    let mut zero_request = market_ctx.clone();
    zero_request["request_sent_at_ms"] = json!(0);
    let mut late_request = market_ctx;
    late_request["request_sent_at_ms"] = json!(T + 11);
    for (invalid, reason) in [
        (wrong_channel, "request clock unsupported for record"),
        (wrong_market, "request clock unsupported for record"),
        (wrong_context_market, "request clock unsupported for record"),
        (unknown_context, "request clock unsupported for record"),
        (zero_request, "request time is zero"),
        (late_request, "request time follows receipt"),
    ] {
        let input = text(&rows_with(invalid));
        let error = compile(
            &config(),
            input.as_bytes(),
            Vec::new(),
            &VenueRegistry::default(),
        )
        .unwrap_err();
        assert_eq!(error.root_cause().to_string(), reason);
    }
}

#[test]
fn nonce_gaps_require_snapshot_but_clock_rejections_preserve_continuity() {
    let rows = [
        lighter(T, T - 1, 10, 0, true),
        hl("hyperliquid", T),
        lighter(T + 100, T + 120, 11, 10, false),
        lighter(T + 200, T + 199, 12, 11, false),
        lighter(T + 300, T + 299, 14, 13, false),
        lighter(T + 400, T + 399, 15, 14, false),
        lighter(T + 500, T + 499, 16, 0, true),
        footer(T + 600),
    ];
    let (coverage, frames) = replay(&config(), &rows);
    assert_eq!(coverage.lighter_nonce_gaps, [1, 0]);
    assert_eq!(coverage.clock_rejections, [1, 0]);
    assert_eq!(coverage.max_rejected_clock_lead_ms, [20, 0]);
    assert_eq!(coverage.leg_book_updates, [3, 1]);
    let tradeable: Vec<_> = frames
        .iter()
        .map(|f| f["legs"][0]["book"]["tradable"].as_bool().unwrap())
        .collect();
    assert_eq!(tradeable, [true, false, true, false, false, true]);
}

#[test]
fn l2_deletions_and_receipt_time_bounds_preserve_exact_levels() {
    let mut config = config();
    config.legs[0].source_clock_ahead_bound_ms = 50;
    let mut initial = lighter(T, T + 20, 10, 0, true);
    initial["payload"]["order_book"]["bids"]
        .as_array_mut()
        .unwrap()
        .push(json!({
            "price":"1999.85","size":"1.2345"
        }));
    let mut delta = lighter(T + 100, T + 120, 11, 10, false);
    delta["payload"]["order_book"]["bids"][0]["size"] = json!("0");
    let (coverage, frames) = replay(&config, &[initial, delta, footer(T + 200)]);
    assert_eq!(coverage.clock_rejections, [0, 0]);
    assert_eq!(frames[0]["legs"][0]["book"]["timestamp_ms"], T - 30);
    assert_eq!(frames[1]["legs"][0]["book"]["timestamp_ms"], T + 70);
    assert_eq!(frames[1]["legs"][0]["book"]["bids"][0]["price"], "1999.85");
    assert_eq!(
        frames[1]["legs"][0]["book"]["bids"][0]["contracts"],
        "1.2345"
    );
}

#[test]
fn lighter_clock_uses_only_available_connection_evidence() {
    let mut config = config();
    config.legs[0].lighter_clock = Some(LighterClockPolicy {
        max_rtt_ms: 50,
        valid_for_ms: 250,
        drift_margin_ms: 2,
    });
    let mut before = lighter(T, T + 5, 10, 0, true);
    before["payload"]["timestamp"] = json!(T + 10);
    let mut ack = lighter(T + 100, T + 110, 11, 0, true);
    ack["payload"]["timestamp"] = json!(T + 120);
    ack["request_sent_at_ms"] = json!(T + 80);
    let mut update = lighter(T + 200, T + 215, 12, 11, false);
    update["payload"]["timestamp"] = json!(T + 220);
    let mut expired = lighter(T + 400, T + 415, 13, 12, false);
    expired["payload"]["timestamp"] = json!(T + 420);
    let refresh = json!({"source":"lighter","event":"clock_refresh","received_at_ms":T+500,"available_at_ms":T+500});
    let mut reconnected = lighter(T + 600, T + 599, 20, 0, true);
    reconnected["payload"]["timestamp"] = json!(T + 600);
    let (coverage, frames) = replay(
        &config,
        &[
            before,
            ack,
            update,
            expired,
            refresh,
            reconnected,
            footer(T + 700),
        ],
    );
    let times: Vec<_> = frames
        .iter()
        .map(|frame| &frame["legs"][0]["book"]["timestamp_ms"])
        .collect();
    assert_eq!(
        times,
        [
            &json!(0),
            &json!(T + 67),
            &json!(T + 172),
            &json!(0),
            &json!(0),
            &json!(0)
        ]
    );
    assert_eq!(coverage.clock_unavailable, [3, 0]);
    assert_eq!(coverage.clock_rejections, [0, 0]);
    assert_eq!(coverage.lighter_clock_refreshes, 1);
    assert!(coverage.disconnects.is_empty());
    assert_eq!(coverage.lighter_clock[0].unwrap().probes, 0);
}

#[test]
fn disjoint_subscription_clock_intervals_invalidate_the_connection() {
    let policy = LighterClockPolicy {
        max_rtt_ms: 50,
        valid_for_ms: 1_000,
        drift_margin_ms: 2,
    };
    let mut audit = LighterClockAudit::default();
    audit.observe(policy, T, T + 20, T + 30);
    assert_eq!(audit.correction(policy, T + 20), Some(33));
    audit.observe(policy, T + 100, T + 105, T + 113);
    assert_eq!(audit.correction(policy, T + 105), Some(16));
    audit.observe(policy, T + 200, T + 210, T + 240);
    assert!(audit.conflicting);
    assert_eq!(audit.correction(policy, T + 210), None);
}

#[test]
fn equity_minutes_use_completed_regular_session_bars_after_publication_delay() {
    let mut config: CaptureConfig =
        serde_json::from_str(include_str!("../../examples/nvda_capture.json")).unwrap();
    config.sample_ms = 100;
    config.paper_entries = true;
    config.pair.equity_minute_reference_max_age_ms = Some(61_000);
    config.reference = ReferenceFeed::EquityMinuteBars {
        underlying_id: "NASDAQ:NVDA".into(),
        publication_delay_ms: 1_000,
        bars: [T, T + 60_000, T + 120_000]
            .into_iter()
            .map(|ends_at_ms| EquityMinuteBar {
                ends_at_ms,
                close: Decimal::from(200),
            })
            .collect(),
    };
    let session = EquitySession {
        observed_at_ms: T,
        opens_at_ms: T,
        closes_at_ms: T + 180_000,
        clear_until_ms: T + 180_000,
        halted: false,
    };
    config.equity_sessions = vec![
        session,
        EquitySession {
            observed_at_ms: T + 121_000,
            halted: true,
            ..session
        },
    ];
    let mut rows: Vec<_> = [1_000, 60_900, 61_000, 121_000]
        .into_iter()
        .map(|delta| row("coinbase", T + delta, json!({})))
        .collect();
    rows.push(footer(T + 121_100));
    let (coverage, frames) = replay(&config, &rows);
    assert_eq!(frames[1]["reference"]["timestamp_ms"], T);
    assert_eq!(frames[2]["reference"]["timestamp_ms"], T + 60_000);
    assert_eq!(frames[2]["reference"]["mode"], "equity_minute_close");
    assert_eq!(frames[3]["equity_session"]["halted"], true);
    assert_eq!(coverage.fresh_reference_frames, 2);
    assert_eq!(coverage.equity_session_frames, 3);
}

#[test]
fn observed_equity_bars_wait_for_the_recorded_receipt() {
    let mut config: CaptureConfig =
        serde_json::from_str(include_str!("../../examples/nvda_capture.json")).unwrap();
    config.pair.equity_minute_reference_max_age_ms = Some(180_000);
    config.reference = ReferenceFeed::ObservedEquityMinuteBars {
        underlying_id: "NASDAQ:NVDA".into(),
        bars: vec![ObservedEquityMinuteBar {
            ends_at_ms: T + 60_000,
            available_at_ms: T + 67_000,
            close: Decimal::from(200),
        }],
    };
    let rows = [
        row("coinbase", T + 66_900, json!({})),
        row("coinbase", T + 67_000, json!({})),
        footer(T + 67_100),
    ];
    config.sample_ms = 100;
    let (_, frames) = replay(&config, &rows);
    assert_eq!(frames[0]["reference"]["timestamp_ms"], 0);
    assert_eq!(frames[1]["reference"]["timestamp_ms"], T + 60_000);
    assert_eq!(frames[1]["reference"]["mode"], "equity_minute_close");
}

#[test]
fn receipt_order_and_context_policy_prevent_reference_lookahead() {
    let mut config = config();
    config.reference = ReferenceFeed::External {
        observations: vec![ReferenceObservation {
            available_at_ms: T + 100,
            oracle: Oracle {
                price: Decimal::from(2000),
                timestamp_ms: T - 10,
                mode: OracleMode::LiveExternal,
            },
        }],
    };
    config.legs[1].accept_receipt_time_for_oracle = false;
    let context = row(
        "hyperliquid",
        T,
        json!({"channel":"activeAssetCtx","data":{
            "coin":"ETH","ctx":{"oraclePx":"2000","funding":"0.0000125"}
        }}),
    );
    let (_, frames) = replay(
        &config,
        &[
            context,
            hl("hyperliquid", T),
            hl("hyperliquid", T + 100),
            footer(T + 200),
        ],
    );
    assert_eq!(frames[0]["reference"]["timestamp_ms"], 0);
    assert_eq!(frames[1]["reference"]["timestamp_ms"], T - 10);
    assert_eq!(frames[1]["legs"][1]["oracle"]["mode"], "internal");
    assert_eq!(frames[1]["legs"][1]["oracle"]["timestamp_ms"], 0);
}

#[test]
fn forecast_expires_at_the_payment_and_never_reads_settlement_as_prediction() {
    let mut config = config();
    config.legs[0].funding = Some(FundingRule {
        raw_rate_scale: "0.01".parse().unwrap(),
        uncertainty_bps: Decimal::ONE,
    });
    config.settlements[0].push(FundingSettlement {
        at_ms: T,
        rate: "0.00003".parse().unwrap(),
        oracle_price: Decimal::from(2000),
    });
    let stats = row(
        "lighter",
        T - 200,
        json!({"type":"update/market_stats","channel":"market_stats:0","timestamp":T-201,
        "market_stats":{"market_id":0,"symbol":"ETH","index_price":"2000","mark_price":"1999.5","current_funding_rate":"0.001","funding_rate":"0.40","funding_timestamp":T-3_600_000+1}
        }),
    );
    let stale_republication = row(
        "lighter",
        T + 100,
        json!({"type":"update/market_stats","channel":"market_stats:0","timestamp":T+99,
            "market_stats":{"market_id":0,"symbol":"ETH","index_price":"2000","mark_price":"1999.5","current_funding_rate":"0.001","funding_timestamp":T-3_600_000+1}
        }),
    );
    let (coverage, frames) = replay(
        &config,
        &[
            stats,
            hl("hyperliquid", T),
            stale_republication,
            footer(T + 200),
        ],
    );
    assert_eq!(frames[0]["legs"][0]["forecast"]["payments"][0]["at_ms"], T);
    assert_eq!(
        frames[0]["legs"][0]["forecast"]["payments"][0]["rate"],
        "0.00001"
    );
    assert_eq!(
        frames[0]["legs"][0]["forecast"]["payments"][0]["oracle_price"],
        "1999.5"
    );
    assert!(
        frames[0]["legs"][0]["settled"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert!(frames[1]["legs"][0]["forecast"].is_null());
    assert!(frames[2]["legs"][0]["forecast"].is_null());
    assert_eq!(frames[1]["legs"][0]["settled"][0]["rate"], "0.00003");
    assert_eq!(coverage.settlement_records_written, [1, 0]);
}

fn arcus_bulk_config() -> CaptureConfig {
    let mut config = config();
    for (terms, venue) in config.pair.legs.iter_mut().zip(["arcus", "bulk"]) {
        terms.venue = venue.into();
        terms.market = "ETH-USD".into();
    }
    for leg in &mut config.legs {
        leg.lighter_market_id = None;
        leg.external_oracle = false;
        leg.accept_receipt_time_for_oracle = false;
        leg.funding = None;
    }
    config
}

#[test]
fn extended_uses_absolute_level_sizes_and_invalidates_a_sequence_gap() {
    let mut cfg = config();
    cfg.pair.legs[1].venue = "extended".into();
    cfg.pair.legs[1].market = "ETH-USD".into();
    cfg.legs[1].external_oracle = false;
    cfg.legs[1].accept_receipt_time_for_oracle = false;
    cfg.legs[1].funding = None;
    let extended = |at, seq, kind, size| {
        let levels = if kind == "SNAPSHOT" {
            json!({
                "m":"ETH-USD","b":[{"p":"1999.9","q":size},{"p":"1999.8","q":"2"}],
                "a":[{"p":"2000.1","q":"3"}]
            })
        } else {
            json!({
                "m":"ETH-USD","b":[{"p":"1999.9","q":"-9","c":size},{"p":"1999.8","q":"9","c":"2"}],
                "a":[{"p":"2000.1","q":"9","c":"3"}]
            })
        };
        row(
            "extended",
            at,
            json!({
                "ts":at,"type":kind,"seq":seq,
                "data": levels
            }),
        )
    };
    let (coverage, frames) = replay(
        &cfg,
        &[
            extended(T, 1, "SNAPSHOT", "4"),
            extended(T + 100, 2, "DELTA", "0"),
            extended(T + 200, 4, "DELTA", "7"),
            extended(T + 300, 5, "DELTA", "7"),
            extended(T + 400, 1, "SNAPSHOT", "6"),
            footer(T + 401),
        ],
    );
    assert_eq!(coverage.extended_sequence_gaps, [0, 1]);
    assert_eq!(coverage.leg_book_updates, [0, 3]);
    assert_eq!(frames[0]["legs"][1]["book"]["bids"][0]["contracts"], "4");
    assert_eq!(frames[1]["legs"][1]["book"]["bids"][0]["price"], "1999.8");
    assert_eq!(frames[2]["legs"][1]["book"]["timestamp_ms"], 0);
    assert_eq!(frames[4]["legs"][1]["book"]["bids"][0]["contracts"], "6");
}

#[test]
fn extended_index_uses_source_time_and_requires_reconnect_after_gap() {
    let mut cfg = config();
    cfg.pair.legs[1].venue = "extended".into();
    cfg.pair.legs[1].market = "ETH-USD".into();
    cfg.legs[1].accept_receipt_time_for_oracle = false;
    let index = |at, calculated, seq| {
        let mut record = row(
            "extended_index",
            at,
            json!({
                "type":"IP", "data":{"m":"ETH-USD","p":"1999.8123","ts":calculated},
                "ts":at-1, "seq":seq
            }),
        );
        record["market"] = json!("ETH-USD");
        record
    };
    let disconnect = json!({"source":"extended_index","event":"disconnect","market":"ETH-USD",
                            "received_at_ms":T+400,"available_at_ms":T+400});
    let (coverage, frames) = replay(
        &cfg,
        &[
            index(T, T - 25, 7),
            index(T + 100, T + 75, 8),
            index(T + 200, T + 175, 10),
            index(T + 300, T + 275, 11),
            disconnect,
            index(T + 500, T + 475, 1),
            footer(T + 501),
        ],
    );
    assert_eq!(coverage.extended_index_sequence_gaps, [0, 2]);
    assert_eq!(coverage.disconnects["extended_index"], 1);
    let oracle = |i: usize| &frames[i]["legs"][1]["oracle"];
    assert_eq!(oracle(0)["mode"], "live_external");
    assert_eq!(oracle(0)["price"], "1999.8123");
    assert_eq!(oracle(1)["timestamp_ms"], T + 75);
    for i in 2..=4 {
        assert_eq!(oracle(i)["timestamp_ms"], 0);
    }
    assert_eq!(oracle(5)["timestamp_ms"], T + 475);
}

#[test]
fn arcus_and_bulk_snapshots_bind_market_and_use_source_and_context_times() {
    let mut config = arcus_bulk_config();
    config.legs[0].archived_contexts = vec![ArchivedMarketContext {
        market: "ETH-USD".into(),
        available_at_ms: T + 200,
        oracle: Oracle {
            price: Decimal::from(2000),
            timestamp_ms: T + 50,
            mode: OracleMode::LiveExternal,
        },
        forecast: None,
    }];
    let arcus = |at: u64, time: u64| {
        row(
            "arcus_snapshot",
            at,
            json!({"market":"ETH-USD","data":{"timestamp":time*1000+123,
                "bids":[["1999.9","4.5"]],"asks":[["2000.1","5.25"]]}}),
        )
    };
    let bulk = |at: u64, time: u64, symbol: &str| {
        row(
            "bulk_snapshot",
            at,
            json!({"market":"ETH-USD","data":{"symbol":symbol,"updateType":"snapshot",
                "timestamp":time*1_000_000+712_345,
                "levels":[[{"px":1999.8,"sz":4.25}],[{"px":2000.2,"sz":5.5}]]}}),
        )
    };
    let rows = [
        arcus(T, T - 3),
        bulk(T, T - 2, "ETH-USD"),
        bulk(T + 100, T + 99, "BTC-USD"),
        bulk(T + 200, T - 2, "ETH-USD"),
        bulk(T + 300, T + 299, "ETH-USD"),
        arcus(T + 400, T + 420),
        footer(T + 500),
    ];
    let (coverage, frames) = replay(&config, &rows);
    assert_eq!(coverage.leg_snapshot_updates, [1, 2]);
    assert_eq!(coverage.rejected_publications, [0, 1]);
    assert_eq!(coverage.clock_rejections, [1, 0]);
    assert_eq!(frames[0]["legs"][0]["book"]["timestamp_ms"], T - 3);
    assert_eq!(frames[0]["legs"][1]["book"]["timestamp_ms"], T - 2);
    assert_eq!(frames[0]["legs"][1]["book"]["bids"][0]["price"], "1999.8");
    assert_eq!(frames[1]["legs"][0]["oracle"]["timestamp_ms"], 0);
    assert_eq!(frames[2]["legs"][0]["oracle"]["timestamp_ms"], T + 50);
    assert_eq!(frames[2]["legs"][1]["book"]["timestamp_ms"], 0);
    assert_eq!(frames[3]["legs"][1]["book"]["timestamp_ms"], T + 299);
    assert_eq!(frames[4]["legs"][0]["book"]["timestamp_ms"], 0);
}

#[test]
fn arcus_and_bulk_websocket_books_preserve_identity_clock_and_transport() {
    let mut config = arcus_bulk_config();
    config.legs[1].book_mode = Some(BookMode::Websocket);
    let arcus_book = |time: u64| json!({"timestamp":time*1000+123,"bids":[["1999.9","4.5"]],"asks":[["2000.1","5.25"]]});
    let arcus = |at, time, kind: &str| {
        row(
            "arcus",
            at,
            json!({"type":kind,"channel":"l2Orderbook","id":"ETH-USD","contents":arcus_book(time)}),
        )
    };
    let bulk_book = |time: u64, symbol: &str| {
        json!({"symbol":symbol,"updateType":"snapshot","timestamp":time,
            "levels":[[{"px":1999.8,"sz":4.25}],[{"px":2000.2,"sz":5.5}]]})
    };
    let bulk = |at, time, symbol: &str| {
        row(
            "bulk",
            at,
            json!({"type":"l2Snapshot","topic":"l2snapshot.ETH-USD.20","data":{"book":bulk_book(time, symbol)}}),
        )
    };
    let disconnect = |source: &str, at| json!({"source":source,"event":"disconnect","received_at_ms":at,"available_at_ms":at});
    let mut invalid_snapshot = bulk(T + 300, T + 299, "ETH-USD");
    invalid_snapshot["payload"]["data"]["book"]["updateType"] = "delta".into();
    let rows = [
        arcus(T, T - 3, "subscribed"),
        bulk(T, T - 2, "ETH-USD"),
        row(
            "arcus_snapshot",
            T + 100,
            json!({"market":"ETH-USD","data":arcus_book(T+99)}),
        ),
        disconnect("arcus", T + 200),
        bulk(T + 200, T + 198, "BTC-USD"),
        row(
            "bulk_snapshot",
            T + 200,
            json!({"market":"ETH-USD","data":bulk_book(T+199,"ETH-USD")}),
        ),
        arcus(T + 300, T + 98, "channel_data"),
        invalid_snapshot,
        disconnect("arcus_snapshot", T + 400),
        arcus(T + 500, T + 499, "channel_data"),
        bulk(T + 500, T + 498, "ETH-USD"),
        bulk(T + 600, T + 620, "ETH-USD"),
        footer(T + 700),
    ];
    let (coverage, frames) = replay(&config, &rows);
    let time =
        |frame: usize, leg: usize| frames[frame]["legs"][leg]["book"]["timestamp_ms"].as_u64();
    assert_eq!(coverage.leg_book_updates, [3, 2]);
    assert_eq!(coverage.leg_snapshot_updates, [1, 0]);
    assert_eq!(coverage.rejected_publications, [0, 1]);
    assert_eq!(coverage.clock_rejections, [0, 1]);
    assert_eq!(time(0, 0), Some(T - 3));
    assert_eq!(time(0, 1), Some(T - 2));
    assert_eq!(time(2, 0), Some(T + 99)); // WS disconnect kept the REST book.
    assert_eq!(time(2, 1), Some(T - 2)); // Ignored REST and another market.
    assert_eq!(time(3, 0), Some(T + 99)); // Late WS book could not roll back.
    assert_eq!(time(3, 1), Some(0)); // A delta in a snapshot envelope is invalid.
    assert_eq!(time(4, 0), Some(0));
    assert_eq!(time(5, 0), Some(T + 499));
    assert_eq!(time(5, 1), Some(T + 498));
    assert_eq!(time(6, 1), Some(0)); // Future source time.
}

#[test]
fn snapshot_selection_does_not_mix_transports_or_drop_the_rest_book_on_ws_gap() {
    let mut config = config();
    config.legs[1].use_hyperliquid_snapshots = true;
    let rows = [
        hl("hyperliquid", T),
        hl("hyperliquid_snapshot", T + 100),
        json!({"source":"hyperliquid","event":"disconnect","received_at_ms":T+200,"available_at_ms":T+200}),
        footer(T + 300),
    ];
    let (coverage, frames) = replay(&config, &rows);
    assert_eq!(coverage.leg_book_updates, [0, 1]);
    assert_eq!(frames[0]["legs"][1]["book"]["tradable"], false);
    assert_eq!(frames[2]["legs"][1]["book"]["timestamp_ms"], T + 99);
}

#[test]
fn freshest_book_keeps_source_time_monotonic_across_transport_failures() {
    let mut config = config();
    config.legs[1].hyperliquid_book_mode = Some(HyperliquidBookMode::Freshest);
    let snapshot = "hyperliquid_snapshot";
    let ws = "hyperliquid";
    let stale = |source, at, time| {
        let mut event = hl(source, at);
        event["payload"]["data"]["time"] = json!(time);
        event
    };
    let disconnect = |source, at| json!({"source":source,"event":"disconnect","received_at_ms":at,"available_at_ms":at});
    let rows = [
        lighter(T, T - 1, 10, 0, true),
        hl(ws, T),
        stale(snapshot, T + 100, T - 1),
        hl(snapshot, T + 200),
        disconnect(ws, T + 300),
        stale(ws, T + 400, T + 100),
        disconnect(snapshot, T + 500),
        stale(ws, T + 600, T + 199),
        stale(ws, T + 700, T + 650),
        stale(snapshot, T + 800, T + 900),
        footer(T + 900),
    ];
    let (coverage, frames) = replay(&config, &rows);
    let times: Vec<_> = frames
        .iter()
        .map(|f| f["legs"][1]["book"]["timestamp_ms"].as_u64().unwrap())
        .collect();
    assert_eq!(
        times,
        [
            T - 1,
            T - 1,
            T + 199,
            T + 199,
            T + 199,
            0,
            0,
            T + 650,
            T + 650
        ]
    );
    assert_eq!(coverage.leg_book_updates, [1, 3]);
    assert_eq!(coverage.leg_snapshot_updates, [0, 1]);
    assert_eq!(coverage.leg_fresh_book_frames, [9, 7]);
    assert_eq!(coverage.clock_rejections, [0, 1]);
    assert_eq!(coverage.book_age_at_availability_ms[1].observations, 3);
    assert_eq!(
        coverage.book_age_at_availability_ms[1].p50_upper_ms,
        Some(1)
    );
    assert_eq!(
        coverage.book_age_at_availability_ms[1].p95_upper_ms,
        Some(50)
    );
    assert_eq!(coverage.fresh_book_skew_ms.observations, 7);
    assert_eq!(coverage.fresh_book_skew_ms.p50_upper_ms, Some(200));
}

#[test]
fn rejects_truncated_input_and_equity_entries_without_the_underlying_feed() {
    let input = text(&[hl("hyperliquid", T)]);
    let err = compile(
        &config(),
        input.as_bytes(),
        Vec::new(),
        &VenueRegistry::default(),
    )
    .unwrap_err();
    assert!(err.to_string().contains("capture incomplete"));
    let mut config: CaptureConfig =
        serde_json::from_str(include_str!("../../examples/nvda_capture.json")).unwrap();
    config.paper_entries = true;
    let input = text(&[hl("hyperliquid", T), footer(T + 100)]);
    let err = compile(
        &config,
        input.as_bytes(),
        Vec::new(),
        &VenueRegistry::default(),
    )
    .unwrap_err();
    assert!(err.to_string().contains("external reference and session"));
}

#[test]
fn lighter_domains_do_not_share_market_ids_or_disconnects() {
    let mut cfg = config();
    cfg.pair.legs[0].venue = "lighter_robinhood".into();
    let mut rh = lighter(T + 100, T + 99, 10, 0, true);
    rh["source"] = json!("lighter_robinhood");
    let rows = [
        lighter(T, T - 1, 10, 0, true),
        hl("hyperliquid", T),
        rh,
        json!({"source":"lighter","event":"disconnect","received_at_ms":T+200,"available_at_ms":T+200}),
        footer(T + 300),
    ];
    let (coverage, frames) = replay(&cfg, &rows);
    assert_eq!(coverage.leg_book_updates, [1, 1]);
    assert!(!frames[0]["legs"][0]["book"]["tradable"].as_bool().unwrap());
    assert!(
        frames.last().unwrap()["legs"][0]["book"]["tradable"]
            .as_bool()
            .unwrap()
    );
    let registry = VenueRegistry::default();
    assert_ne!(
        registry.get("lighter").unwrap().liquidity_domain,
        registry.get("lighter_robinhood").unwrap().liquidity_domain
    );
    assert!(matches!(
        registry.get("lighter_robinhood").unwrap().order_support,
        crate::venues::OrderSupport::ExistingGateway
    ));
}

#[test]
fn hyperliquid_public_evidence_compiles_without_becoming_a_funding_payment() {
    let rows = [
        lighter(T, T - 1, 10, 0, true),
        hl("hyperliquid", T),
        json!({"source":"hyperliquid_trades","event":"connected","market":"ETH","received_at_ms":T,"available_at_ms":T}),
        json!({"source":"hyperliquid_trades","event":"subscribed","market":"ETH","received_at_ms":T,"available_at_ms":T,
            "payload":{"type":"trades","coin":"ETH"}}),
        row(
            "hyperliquid_trades",
            T + 100,
            json!({"channel":"trades","data":[{"coin":"ETH","time":T,"tid":1}]}),
        ),
        json!({"source":"hyperliquid_funding","event":"message","market":"ETH","received_at_ms":T+200,
            "available_at_ms":T+200,"request_sent_at_ms":T+180,"payload":{"data":[{"coin":"ETH","time":T,"fundingRate":"0.0001"}]}}),
        json!({"source":"hyperliquid_trades","event":"disconnect","market":"ETH","received_at_ms":T+300,"available_at_ms":T+300}),
        json!({"source":"arcus_trades","event":"connected","market":"NVDA-USD","received_at_ms":T+310,"available_at_ms":T+310}),
        json!({"source":"arcus_trades","event":"subscribed","market":"NVDA-USD","received_at_ms":T+320,"available_at_ms":T+320,
            "payload":{"channel":"trades","id":"NVDA-USD"}}),
        row(
            "arcus_trades",
            T + 330,
            json!({"channel":"trades","id":"NVDA-USD","contents":[{"marketDisplayName":"NVDA-USD","marketId":28,"side":"BUY","price":"160.26","size":"0.05","tradeId":"1","timestamp":T*1000}]}),
        ),
        json!({"source":"arcus_trades","event":"disconnect","market":"NVDA-USD","received_at_ms":T+350,"available_at_ms":T+350}),
        footer(T + 400),
    ];
    let (coverage, frames) = replay(&config(), &rows);
    assert_eq!(coverage.source_messages["hyperliquid_funding"], 1);
    assert_eq!(coverage.source_messages["hyperliquid_trades"], 1);
    assert_eq!(coverage.disconnects["hyperliquid_trades"], 1);
    assert_eq!(coverage.source_messages["arcus_trades"], 1);
    assert_eq!(coverage.disconnects["arcus_trades"], 1);
    assert_eq!(coverage.settlement_records_written, [0, 0]);
    assert!(
        frames.last().unwrap()["legs"][1]["book"]["tradable"]
            .as_bool()
            .unwrap()
    );
}

#[test]
fn precise_binance_archive_does_not_reprice_local_books() {
    let base = vec![
        lighter(T, T - 1, 10, 0, true),
        hl("hyperliquid", T),
        footer(T + 200),
    ];
    let (_, expected) = replay(&config(), &base);
    let mut extra = base[..2].to_vec();
    extra.push(
        json!({"source":"binance","event":"connected","market":"ETHUSDT",
        "received_at_ms":T,"available_at_ms":T,"capture_timing":{"run_id":"synthetic"}}),
    );
    extra.push(row(
        "binance",
        T,
        json!({"e":"bookTicker","s":"ETHUSDT","b":"1","a":"2"}),
    ));
    extra.push(footer(T + 200));
    let (coverage, actual) = replay(&config(), &extra);
    assert_eq!(expected, actual);
    assert_eq!(coverage.source_messages["binance"], 1);
}

#[test]
fn independent_book_compilation_does_not_authorize_cross_currency_pairs() {
    let mut c = config();
    c.pair.legs[1].quote = "USDG".into();
    c.pair.legs[1].settlement = "USDG".into();
    assert!(c.validate(&VenueRegistry::default()).is_err());
    c.independent_books = true;
    c.validate(&VenueRegistry::default()).unwrap();
    assert!(RelativeValue::new(c.pair.clone(), &VenueRegistry::default()).is_err());
    let mut output = Vec::new();
    compile(
        &c,
        text(&[
            lighter(T, T - 1, 10, 0, true),
            hl("hyperliquid", T),
            footer(T + 200),
        ])
        .as_bytes(),
        &mut output,
        &VenueRegistry::default(),
    )
    .unwrap();
    let header: Value =
        serde_json::from_slice(output.split(|&c| c == b'\n').next().unwrap()).unwrap();
    assert_eq!(header["independent_books"], true);
    assert_eq!(header["pair"]["legs"][1]["settlement"], "USDG");
    c.paper_entries = true;
    assert!(c.validate(&VenueRegistry::default()).is_err());
}

#[test]
fn rolling_segment_markers_preserve_stateful_lighter_delta_books() {
    let continuous = vec![
        lighter(T, T - 1, 10, 0, true),
        hl("hyperliquid", T),
        lighter(T + 100, T + 99, 11, 10, false),
        hl("hyperliquid", T + 100),
        footer(T + 200),
    ];
    let (_, expected_frames) = replay(&config(), &continuous);

    let segmented = vec![
        json!({"source":"collector","event":"segment_start","received_at_ms":T,"available_at_ms":T,"payload":{"segment_index":0}}),
        lighter(T, T - 1, 10, 0, true),
        hl("hyperliquid", T),
        json!({"source":"collector","event":"segment_end","received_at_ms":T+50,"available_at_ms":T+50,"payload":{"segment_index":0,"continued":true}}),
        json!({"source":"collector","event":"segment_start","received_at_ms":T+50,"available_at_ms":T+50,"payload":{"segment_index":1,"prev_segment":"flywheel.seg0000.ndjson.gz"}}),
        lighter(T + 100, T + 99, 11, 10, false),
        hl("hyperliquid", T + 100),
        json!({"source":"collector","event":"segment_end","received_at_ms":T+200,"available_at_ms":T+200,"payload":{"segment_index":1,"continued":false}}),
        footer(T + 200),
    ];
    let (seg_cov, seg_frames) = replay(&config(), &segmented);
    assert_eq!(expected_frames, seg_frames);
    assert_eq!(seg_cov.leg_book_updates, [2, 2]);

    // Timestamp regression across segment boundaries is rejected.
    let regressed = vec![
        json!({"source":"collector","event":"segment_start","received_at_ms":T,"available_at_ms":T,"payload":{"segment_index":0}}),
        lighter(T, T - 1, 10, 0, true),
        hl("hyperliquid", T),
        json!({"source":"collector","event":"segment_end","received_at_ms":T+80,"available_at_ms":T+80,"payload":{"segment_index":0,"continued":true}}),
        json!({"source":"collector","event":"segment_start","received_at_ms":T+70,"available_at_ms":T+70,"payload":{"segment_index":1,"prev_segment":"flywheel.seg0000.ndjson.gz"}}),
        footer(T + 200),
    ];
    let mut out = Vec::new();
    assert!(
        compile(
            &config(),
            text(&regressed).as_bytes(),
            &mut out,
            &VenueRegistry::default()
        )
        .is_err()
    );
}

#[test]
fn precise_times_ceiling_rounds_availability_and_rejects_clock_tampering() {
    let run_id = "0123456789abcdef0123456789abcdef";
    let mut r1 = lighter(T, T - 1, 10, 0, true);
    r1["capture_timing"] = json!({
        "run_id": run_id,
        "sequence": 1,
        "connection_epoch": 1,
        "receipt_wall_ns": T * 1_000_000 + 200_000,
        "receipt_monotonic_ns": 10_000_000,
        "available_wall_ns": T * 1_000_000 + 250_000,
        "available_monotonic_ns": 10_050_000,
    });
    let mut r2 = hl("hyperliquid", T);
    r2["capture_timing"] = json!({
        "run_id": run_id,
        "sequence": 2,
        "connection_epoch": 1,
        "receipt_wall_ns": T * 1_000_000 + 300_000,
        "receipt_monotonic_ns": 10_150_000,
        "available_wall_ns": T * 1_000_000 + 350_000,
        "available_monotonic_ns": 10_200_000,
    });
    let mut end = footer(T + 200);
    end["capture_timing"] = json!({
        "run_id": run_id,
        "sequence": 3,
        "connection_epoch": 0,
        "receipt_wall_ns": (T + 200) * 1_000_000,
        "receipt_monotonic_ns": 209_800_000,
        "available_wall_ns": (T + 200) * 1_000_000,
        "available_monotonic_ns": 209_850_000,
    });
    let mut out = Vec::new();
    let cov = compile_with_options(
        &config(),
        true,
        text(&[r1.clone(), r2.clone(), end.clone()]).as_bytes(),
        &mut out,
        &VenueRegistry::default(),
    )
    .unwrap();
    assert_eq!(cov.availability_rule, Some("ceil_available_wall_ns_to_ms"));
    assert_eq!(cov.capture_run_id.as_deref(), Some(run_id));
    assert_eq!(cov.precise_records, Some(3));
    // T*1e6 + 250_000 ns ceiling-rounds to T + 1 ms!
    assert_eq!(cov.first_frame_ms, Some(T + 1));

    // Sequence skip must fail closed.
    let mut bad_seq = r2;
    bad_seq["capture_timing"]["sequence"] = json!(4);
    let mut bad_out = Vec::new();
    assert!(
        compile_with_options(
            &config(),
            true,
            text(&[r1, bad_seq, end]).as_bytes(),
            &mut bad_out,
            &VenueRegistry::default(),
        )
        .is_err()
    );
}
