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
    let mut cfg = config();
    cfg.funding_guard_ms = 200;
    let slot = T;
    cfg.witnessed_settlements[1] = vec![WitnessedSettlement {
        at_ms: slot,
        exchange_time_ms: slot + 14,
        rate: Decimal::ZERO,
        long_cash_low_per_base: Decimal::ZERO,
        long_cash_high_per_base: Decimal::ZERO,
    }];
    let rows = [
        lighter(slot - 100, slot - 101, 10, 0, true),
        hl("hyperliquid", slot - 100),
        hl("hyperliquid", slot),
        hl("hyperliquid", slot + 100),
        footer(slot + 200),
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
    assert_eq!(emitted, [(slot + 100, slot + 14)]);
}
