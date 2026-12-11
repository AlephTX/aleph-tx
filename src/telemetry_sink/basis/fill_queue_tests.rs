use super::*;
use crate::exchanges::hyperliquid::UserFill;
use std::sync::Arc;
use std::sync::mpsc::{TryRecvError, sync_channel};

#[test]
fn verified_fill_batch_is_admitted_or_retried_as_one_unit() {
    let dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
    let cfg = EntropyLighterConfig {
        hl_dex: "io".into(),
        ..Default::default()
    };
    let mut telemetry = BasisTelemetry::open_with_primary_account_id(
        &dir,
        &cfg,
        12,
        Some("0xabcdef0123456789abcdef0123456789abcdef01"),
        8,
        100.0,
    )
    .unwrap();
    let (tx, rx) = sync_channel(1);
    telemetry.sink.tx = tx;
    telemetry.sink.fill_slots = Arc::new(tokio::sync::Semaphore::new(2));
    let fills: Vec<UserFill> = [1_u64, 2]
        .into_iter()
        .map(|tid| {
            serde_json::from_value(serde_json::json!({
                "coin":"io:TEST","px":"2","sz":"0.5","side":"B","time":1700000001000_u64,
                "oid":12,"tid":tid,"fee":"0.05","feeToken":"USDC"
            }))
            .unwrap()
        })
        .collect();
    let submit =
        || telemetry.verified_hl_fills("io:TEST", 12, "client", true, Decimal::ONE, &fills);

    let slot = Arc::clone(&telemetry.sink.fill_slots)
        .try_acquire_owned()
        .unwrap();
    assert!(!submit());
    assert!(matches!(rx.try_recv(), Err(TryRecvError::Empty)));
    drop(slot);
    telemetry.sink.snapshot(Default::default());
    assert!(!submit());
    assert!(matches!(rx.try_recv(), Ok(Record::Snapshot(_))));
    assert!(submit());
    assert!(matches!(rx.try_recv(), Ok(Record::BasisFills {fills,..}) if fills.len() == 2));
    drop(rx);
    assert!(!submit());
    assert_eq!(telemetry.sink.dropped(), 6);
    assert_eq!(telemetry.sink.fill_slots.available_permits(), 2);
    drop(telemetry);
    std::fs::remove_dir_all(dir).unwrap();
}
