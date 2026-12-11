use super::*;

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
fn ledger_witness_first_appears_at_exchange_time() {
    assert_witness_release(None, 100);
}

#[test]
fn publication_witness_waits_until_the_captured_response_is_available() {
    assert_witness_release(Some(T + 120), 200);
}

fn assert_witness_release(available_at_ms: Option<u64>, expected_release_lag: u64) {
    let mut cfg = config();
    cfg.funding_guard_ms = 200;
    cfg.require_witness_availability = available_at_ms.is_some();
    let slot = T;
    cfg.witnessed_settlements[1] = vec![WitnessedSettlement {
        at_ms: slot,
        exchange_time_ms: slot + 14,
        available_at_ms,
        rate: Decimal::ZERO,
        long_cash_low_per_base: Decimal::ZERO,
        long_cash_high_per_base: Decimal::ZERO,
    }];
    let rows = [
        lighter(slot - 100, slot - 101, 10, 0, true),
        hl("hyperliquid", slot - 100),
        hl("hyperliquid", slot),
        hl("hyperliquid", slot + 100),
        hl("hyperliquid", slot + 200),
        footer(slot + 300),
    ];
    let (cov, frames) = replay(&cfg, &rows);
    assert_eq!(cov.witnessed_settlement_records_written, [0, 1]);
    let frames = frames
        .into_iter()
        .map(serde_json::from_value)
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    let paired = crate::strategy::basis_replay::basis_frames_from_perp_frames(
        &frames,
        0,
        Decimal::ONE,
        Decimal::ONE,
        crate::strategy::kalman_basis::SessionRegime::OffHours,
    )
    .unwrap();
    let emitted: Vec<_> = paired
        .iter()
        .flat_map(|frame| {
            frame.leg_settlements[1]
                .iter()
                .map(|payment| (frame.now_ms, payment.witness.unwrap().exchange_time_ms))
        })
        .collect();
    assert_eq!(emitted, [(slot + expected_release_lag, slot + 14)]);
}

#[test]
fn lighter_forecast_accepts_post_settlement_message_when_correction_shifts_observed_below_slot() {
    let mut cfg = config();
    cfg.legs[0].funding = Some(FundingRule {
        raw_rate_scale: Decimal::new(1, 2),
        uncertainty_bps: Decimal::ZERO,
    });
    cfg.legs[0].source_clock_ahead_bound_ms = 150;
    let slot = T;
    let rows = [
        lighter(slot - 200, slot - 100, 10, 0, true),
        hl("hyperliquid", slot - 200),
        // Lighter server settles slot H and publishes at raw_time = H + 10 with correction = 150,
        // yielding observed = H - 140 < H, arriving at collector time H - 110.
        row(
            "lighter",
            slot - 110,
            json!({
                "type": "update/market_stats",
                "channel": "market_stats:0",
                "market_stats": {
                    "market_id": 0, "symbol": "ETH",
                    "index_price": "2000.0", "mark_price": "2000.0",
                    "current_funding_rate": "0.01", "funding_timestamp": slot
                },
                "timestamp": slot + 10
            }),
        ),
        hl("hyperliquid", slot - 100),
        hl("hyperliquid", slot),
        hl("hyperliquid", slot + 100),
        footer(slot + 200),
    ];
    let (_cov, frames) = replay(&cfg, &rows);
    let before = frames
        .iter()
        .find(|f| f["now_ms"].as_u64() == Some(slot - 100))
        .unwrap();
    assert!(before["legs"][0]["forecast"].is_null());
    for at in [slot, slot + 100] {
        let frame = frames
            .iter()
            .find(|f| f["now_ms"].as_u64() == Some(at))
            .unwrap();
        let fc = &frame["legs"][0]["forecast"];
        assert_eq!(fc["observed_at_ms"].as_u64(), Some(slot - 140));
        assert_eq!(fc["payments"][0]["at_ms"].as_u64(), Some(slot + 3_600_000));
    }

    // Future-dated funding_timestamp (> raw_time) remains rejected even after now reaches that slot.
    let bad_slot = slot + 3_600_000;
    let bad_rows = [
        lighter(bad_slot - 100, bad_slot - 101, 10, 0, true),
        hl("hyperliquid", bad_slot - 100),
        row(
            "lighter",
            bad_slot - 50,
            json!({
                "type": "update/market_stats",
                "channel": "market_stats:0",
                "market_stats": {
                    "market_id": 0, "symbol": "ETH",
                    "index_price": "2000.0", "mark_price": "2000.0",
                    "current_funding_rate": "0.01", "funding_timestamp": bad_slot
                },
                "timestamp": bad_slot - 10
            }),
        ),
        hl("hyperliquid", bad_slot),
        footer(bad_slot + 100),
    ];
    let (_cov2, bad_frames) = replay(&cfg, &bad_rows);
    let at_bad = bad_frames
        .iter()
        .find(|f| f["now_ms"].as_u64() == Some(bad_slot))
        .unwrap();
    assert!(at_bad["legs"][0]["forecast"].is_null());
}

#[test]
fn precise_arcus_funding_uses_one_worker_epoch_for_all_markets() {
    let publication = |at, market: &str| {
        let mut r = row(
            "arcus_funding",
            at,
            json!({
                "channel": "funding_and_ctx", "type": "message", "id": market,
                "contents": {"ctxKind":"market_ctx","marketDisplayName":market,"markPrice":"100","available_at_ms":at}
            }),
        );
        r["market"] = json!(market);
        r["request_sent_at_ms"] = json!(at - 1);
        r
    };
    let mut rows = [
        lighter(T, T - 1, 10, 0, true),
        hl("hyperliquid", T),
        publication(T + 1, "ALPHA-USD"),
        json!({"source":"arcus_funding","event":"disconnect","received_at_ms":T+2,"available_at_ms":T+2}),
        publication(T + 3, "BETA-USD"),
        publication(T + 4, "ALPHA-USD"),
        footer(T + 5),
    ];
    for (seq, (record, epoch)) in rows.iter_mut().zip([1, 1, 1, 1, 2, 2, 0]).enumerate() {
        let at = record["received_at_ms"].as_u64().unwrap();
        let mono = (at - T + 1) * 1_000_000;
        record["capture_timing"] = json!({
            "run_id": "1234567890abcdef1234567890abcdef", "sequence": seq+1, "connection_epoch": epoch,
            "receipt_wall_ns":at*1_000_000,"available_wall_ns":at*1_000_000,
            "receipt_monotonic_ns":mono,"available_monotonic_ns":mono
        });
    }
    let compile_rows = |rs: &[Value]| {
        compile_with_options(
            &config(),
            true,
            text(rs).as_bytes(),
            &mut Vec::new(),
            &VenueRegistry::default(),
        )
    };
    assert_eq!(compile_rows(&rows).unwrap().precise_records, Some(7));
    let mut disconnected = rows.clone();
    disconnected[4]["capture_timing"]["connection_epoch"] = json!(1);
    assert!(
        format!("{:#}", compile_rows(&disconnected).unwrap_err())
            .contains("epoch or clock continuity")
    );
    rows[5]["capture_timing"]["connection_epoch"] = json!(1);
    assert!(
        format!("{:#}", compile_rows(&rows).unwrap_err()).contains("epoch or clock continuity")
    );
}

#[test]
fn precise_multiplexed_workers_enforce_post_disconnect_epoch_while_per_market_stays_isolated() {
    let timed = |rows: &mut [Value], epochs: &[u64]| {
        for (seq, (record, &epoch)) in rows.iter_mut().zip(epochs).enumerate() {
            let at = record["received_at_ms"].as_u64().unwrap();
            let mono = (at - T + 1) * 1_000_000;
            record["capture_timing"] = json!({
                "run_id": "1234567890abcdef1234567890abcdef",
                "sequence": seq + 1,
                "connection_epoch": epoch,
                "receipt_wall_ns": at * 1_000_000,
                "available_wall_ns": at * 1_000_000,
                "receipt_monotonic_ns": mono,
                "available_monotonic_ns": mono,
            });
        }
    };
    let compile_rows = |rs: &[Value]| {
        compile_with_options(
            &config(),
            true,
            text(rs).as_bytes(),
            &mut Vec::new(),
            &VenueRegistry::default(),
        )
    };

    for (source, extra) in [
        (
            "hyperliquid_funding",
            json!({
                "market": "ETH",
                "request_sent_at_ms": T + 2,
                "payload": {"query": {"coin": "ETH", "startTime": T - 1000, "endTime": T + 2}, "data": []}
            }),
        ),
        (
            "hyperliquid",
            json!({
                "market": "ETH",
                "payload": {
                    "channel": "bbo",
                    "data": {"coin": "ETH", "time": T + 3, "bbo": [{"px": "1999", "sz": "1"}, {"px": "2001", "sz": "1"}]}
                }
            }),
        ),
        (
            "arcus_trades",
            json!({
                "market": "ALPHA-USD",
                "payload": {"channel": "trades", "id": "ALPHA-USD", "contents": []}
            }),
        ),
    ] {
        let mut msg = row(source, T + 3, extra["payload"].clone());
        msg["market"] = extra["market"].clone();
        if let Some(sent) = extra.get("request_sent_at_ms") {
            msg["request_sent_at_ms"] = sent.clone();
        }
        let mut rows = vec![
            lighter(T, T - 1, 10, 0, true),
            hl("hyperliquid", T),
            json!({"source": source, "event": "disconnect", "received_at_ms": T + 1, "available_at_ms": T + 1}),
            msg,
            footer(T + 4),
        ];
        let mut stale = rows.clone();
        timed(&mut stale, &[1, 1, 1, 1, 0]);
        assert!(
            format!("{:#}", compile_rows(&stale).unwrap_err())
                .contains("epoch or clock continuity"),
            "{source} allowed stale epoch=1 after disconnect"
        );
        timed(&mut rows, &[1, 1, 1, 2, 0]);
        assert_eq!(compile_rows(&rows).unwrap().precise_records, Some(5));
    }

    // Per-market binance disconnects are isolated by market.
    let mut binance_rows = vec![
        lighter(T, T - 1, 10, 0, true),
        hl("hyperliquid", T),
        json!({"source": "binance", "event": "disconnect", "market": "BTCUSDT", "received_at_ms": T + 1, "available_at_ms": T + 1}),
        row(
            "binance",
            T + 2,
            json!({"stream": "ethusdt@bookTicker", "data": {"u": 1, "s": "ETHUSDT", "b": "2000", "B": "1", "a": "2001", "A": "1"}}),
        ),
        footer(T + 3),
    ];
    binance_rows[3]["market"] = json!("ETHUSDT");
    timed(&mut binance_rows, &[1, 1, 1, 1, 0]);
    assert_eq!(
        compile_rows(&binance_rows).unwrap().precise_records,
        Some(5)
    );
}
