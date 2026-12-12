use super::super::shadow::{ArcusShadowRunner, ShadowOutputs};
use super::{arcus_cfg, leg_book};
use crate::strategy::sequential_basis::{SequentialAction, SequentialLegConstraints};
use aleph_domain::{Clock, VirtualClock};

#[test]
fn received_books_use_decision_time_and_preserve_shortfall_output() {
    let cfg = arcus_cfg();
    let mut runner = ArcusShadowRunner::new(
        cfg.clone(),
        SequentialLegConstraints {
            entropy_sz_decimals: 2,
            entropy_min_order_notional_usd: 10.0,
            lighter_size_decimals: 2,
            lighter_price_decimals: 2,
            lighter_min_order_notional_usd: 10.0,
        },
        88,
        None,
    )
    .unwrap();

    let arc_book = leg_book(1_700_000_000_000, "99.95", "100.00");
    let lt_book = leg_book(1_700_000_000_000, "100.12", "100.14");
    let clock = VirtualClock::new(1_700_000_000_000);
    let start_mono = clock.now_monotonic_ns().0;
    let (early, _) = runner
        .step_received_books(&arc_book, &lt_book, &clock, start_mono)
        .unwrap();
    assert!(matches!(
        early,
        SequentialAction::Hold {
            reason: "invalid_primary_receipt_time"
        }
    ));
    assert_eq!(runner.sim_fills, 0);
    clock.advance_ms(20);
    let (act, records) = runner
        .step_received_books(&arc_book, &lt_book, &clock, start_mono)
        .unwrap();
    assert!(
        matches!(act, SequentialAction::DispatchLeg1 { .. }),
        "expected DispatchLeg1, got {act:?}"
    );
    assert_eq!(runner.sim_fills, 2);
    assert_eq!(records.len(), 1);

    let dir = std::env::temp_dir().join(format!("arcus-shadow-{}", uuid::Uuid::new_v4()));
    let shortfall = dir.join("shortfall.ndjson");
    let summary = dir.join("summary.json");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(&shortfall, "{\"previous\":true}\n").unwrap();
    std::fs::write(&summary, "a longer previous report to replace").unwrap();
    let mut outputs = ShadowOutputs::open(Some(&shortfall), Some(&summary)).unwrap();
    outputs.record(&records[0]).unwrap();
    outputs
        .write_summary(&serde_json::json!({"ticks": 1}))
        .unwrap();
    let log = std::fs::read_to_string(&shortfall).unwrap();
    assert_eq!(
        log,
        format!("{{\"previous\":true}}\n{}\n", records[0].to_log_json())
    );
    let report: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&summary).unwrap()).unwrap();
    assert_eq!(report, serde_json::json!({"ticks": 1}));
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn shadow_rejects_summary_aliases_without_truncating_evidence() {
    let dir = std::env::temp_dir().join(format!("arcus-shadow-alias-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let log = dir.join("records.ndjson");
    std::fs::write(&log, b"synthetic evidence\n").unwrap();
    let symlink = dir.join("symlink");
    std::os::unix::fs::symlink(&log, &symlink).unwrap();
    let hardlink = dir.join("hardlink");
    std::fs::hard_link(&log, &hardlink).unwrap();
    for alias in [&log, &symlink, &hardlink] {
        assert!(ShadowOutputs::open(Some(&log), Some(alias)).is_err());
        assert_eq!(std::fs::read(&log).unwrap(), b"synthetic evidence\n");
    }
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn conservative_queue_passive_never_fills_single_frame_advances_on_trades_and_handles_cif() {
    use super::super::shadow::{ShadowFillModel, ShadowTradePrint};
    use super::super::{Command, parse_command};
    use rust_decimal::Decimal;
    use std::str::FromStr;

    let dec = |s: &str| Decimal::from_str(s).unwrap();
    let make_runner = || {
        ArcusShadowRunner::new(
            arcus_cfg(),
            SequentialLegConstraints {
                entropy_sz_decimals: 2,
                entropy_min_order_notional_usd: 10.0,
                lighter_size_decimals: 2,
                lighter_price_decimals: 2,
                lighter_min_order_notional_usd: 10.0,
            },
            88,
            None,
        )
        .unwrap()
        .with_fill_model(ShadowFillModel::ConservativeQueuePassive)
    };

    // CLI parsing supports explicit fill-model selection and rejects unknown values.
    let parsed = parse_command(
        &[
            "--shadow",
            "c.toml",
            "--fill-model",
            "conservative_queue_passive",
        ]
        .map(str::to_owned),
    )
    .unwrap();
    assert!(matches!(
        parsed,
        Command::Shadow {
            fill_model: ShadowFillModel::ConservativeQueuePassive,
            ..
        }
    ));
    assert!(
        parse_command(&["--shadow", "c.toml", "--fill-model", "optimistic"].map(str::to_owned))
            .is_err()
    );

    // Scenario 1: Single frame only -> dispatches passive Leg 1, rests in queue with 0 fills.
    let t0 = 1_700_000_000_000_u64;
    let arc_book = leg_book(t0, "99.95", "100.00"); // bid_sz=5.0, ask_sz=5.0
    let lt_book = leg_book(t0, "100.12", "100.14");
    let mut r1 = make_runner();
    let (act, recs) = r1
        .step_books(&arc_book, &lt_book, t0 + 20, 20_000_000)
        .unwrap();
    let (is_buy, limit_px, qty) = match act {
        SequentialAction::DispatchLeg1 {
            is_buy,
            limit_price,
            qty,
            time_in_force,
            ..
        } => {
            assert!(time_in_force.is_post_only());
            (is_buy, limit_price, qty)
        }
        other => panic!("expected passive DispatchLeg1, got {other:?}"),
    };
    assert_eq!(
        r1.sim_fills, 0,
        "single frame must never hallucinate passive fill"
    );
    assert!(r1.has_resting_leg1());
    assert!(recs.is_empty());

    // Scenario 2: Subsequent trade progression -> first trade only depletes queue_ahead (5.0),
    // second trade overflows queue and fills resting Leg 1 + triggers Leg 2 hedge cleanly.
    let small_print = ShadowTradePrint {
        ts_ms: t0 + 50,
        is_buy_aggressor: !is_buy,
        price: limit_px,
        qty: dec("4.0"),
    };
    let recs_q1 = r1
        .on_passive_trade_print(small_print, &arc_book, &lt_book, 50_000_000)
        .unwrap();
    assert_eq!(r1.sim_fills, 0, "queue ahead not yet depleted");
    assert!(r1.has_resting_leg1());
    assert!(recs_q1.is_empty());

    let overflow_print = ShadowTradePrint {
        ts_ms: t0 + 80,
        is_buy_aggressor: !is_buy,
        price: limit_px,
        qty: dec("1.0") + qty,
    };
    let recs_q2 = r1
        .on_passive_trade_print(overflow_print, &arc_book, &lt_book, 80_000_000)
        .unwrap();
    assert_eq!(
        r1.sim_fills, 2,
        "resting Leg 1 fill must trigger Leg 2 hedge"
    );
    assert!(!r1.has_resting_leg1());
    assert_eq!(r1.cancel_in_flight_fills(), 0);
    assert_eq!(recs_q2.len(), 1);
    assert_eq!(
        r1.engine.inv_entropy() + r1.engine.inv_lighter(),
        Decimal::ZERO
    );

    // Scenario 3a: Cancel-in-flight (CIF) race — cancel requested with 300ms latency,
    // strict trade-through arrives at +100ms (< cancel_effective_ms): fill MUST be absorbed & hedged.
    let mut r_cif = make_runner();
    let _ = r_cif
        .step_books(&arc_book, &lt_book, t0 + 20, 20_000_000)
        .unwrap();
    assert!(r_cif.request_passive_cancel(t0 + 40, 300));
    assert!(
        !r_cif.request_passive_cancel(t0 + 60, 300),
        "duplicate cancel must be idempotent"
    );
    let through_px = if is_buy {
        limit_px - dec("0.01")
    } else {
        limit_px + dec("0.01")
    };
    let cif_print = ShadowTradePrint {
        ts_ms: t0 + 140, // < t0 + 340 cancel_effective_ms
        is_buy_aggressor: !is_buy,
        price: through_px,
        qty,
    };
    let recs_cif = r_cif
        .on_passive_trade_print(cif_print, &arc_book, &lt_book, 140_000_000)
        .unwrap();
    assert_eq!(r_cif.cancel_in_flight_fills(), 1);
    assert_eq!(r_cif.sim_fills, 2);
    assert!(!r_cif.has_resting_leg1());
    assert_eq!(recs_cif.len(), 1);
    assert_eq!(
        r_cif.engine.inv_entropy() + r_cif.engine.inv_lighter(),
        Decimal::ZERO
    );

    // Scenario 3b: Cancel completes cleanly at cancel_effective_ms when no fill arrives first;
    // any trade at/after cancel_effective_ms is ignored.
    let mut r_can = make_runner();
    let _ = r_can
        .step_books(&arc_book, &lt_book, t0 + 20, 20_000_000)
        .unwrap();
    assert!(r_can.request_passive_cancel(t0 + 40, 300));
    let late_print = ShadowTradePrint {
        ts_ms: t0 + 340, // == cancel_effective_ms
        is_buy_aggressor: !is_buy,
        price: through_px,
        qty,
    };
    let _ = r_can
        .on_passive_trade_print(late_print, &arc_book, &lt_book, 340_000_000)
        .unwrap();
    assert_eq!(r_can.sim_fills, 0);
    assert_eq!(r_can.cancel_in_flight_fills(), 0);
    assert!(!r_can.has_resting_leg1());
}
