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
