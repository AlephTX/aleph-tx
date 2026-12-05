use super::*;
use crate::strategy::basis_replay::basis_frames_from_perp_frames;
use crate::strategy::kalman_basis::SessionRegime;

fn stamp(mut row: Value, sequence: u64, (received, available): (u64, u64)) -> Value {
    let origin = (T - 1_000) * 1_000_000;
    row["received_at_ms"] = json!(received);
    row["available_at_ms"] = json!(available);
    row["capture_timing"] = json!({
        "run_id": "0123456789abcdef0123456789abcdef",
        "sequence": sequence,
        "connection_epoch": u64::from(row["source"] != "collector"),
        "receipt_wall_ns": received * 1_000_000,
        "receipt_monotonic_ns": received * 1_000_000 - origin,
        "available_wall_ns": available * 1_000_000,
        "available_monotonic_ns": available * 1_000_000 - origin,
    });
    row
}

fn raw_rows() -> [Value; 4] {
    [
        stamp(lighter(T, T - 2, 10, 0, true), 1, (T, T + 1)),
        stamp(hl("hyperliquid", T + 2), 2, (T + 2, T + 3)),
        // This update misses the T+10 decision tick by 1 ms. Its receipt is
        // earlier than the tick because the collector published it later.
        stamp(lighter(T + 8, T + 6, 11, 10, false), 3, (T + 8, T + 11)),
        stamp(footer(T + 31), 4, (T + 31, T + 31)),
    ]
}

#[test]
fn precise_grid_compiles_original_receipts_without_looking_past_the_tick() {
    let mut cfg = config();
    cfg.precise_times = true;
    cfg.arrival_grid = Some(ArrivalGrid {
        start_ms: T + 10,
        end_ms: T + 30,
    });
    let (coverage, frames) = replay(&cfg, &raw_rows());
    assert_eq!(coverage.frames, 3);
    let frames: Vec<Frame> = frames
        .into_iter()
        .map(|f| serde_json::from_value(f).unwrap())
        .collect();
    let paired = basis_frames_from_perp_frames(
        &frames,
        0,
        Decimal::ONE,
        Decimal::ONE,
        SessionRegime::OffHours,
    )
    .unwrap();
    assert_eq!(
        paired
            .iter()
            .map(|frame| (
                frame.now_ms,
                frame.primary.source_ms,
                frame.primary.receipt_ms
            ))
            .collect::<Vec<_>>(),
        vec![
            (T + 10, T - 2, T),
            (T + 20, T + 6, T + 8),
            (T + 30, T + 6, T + 8)
        ]
    );
    assert_eq!(paired[0].hedge.source_ms, T + 1);
    assert_eq!(paired[0].hedge.receipt_ms, T + 2);
}

#[test]
fn default_tape_omits_receipt_and_places_legacy_books_on_the_source_clock() {
    let (coverage, frames) = replay(&config(), &raw_rows());
    assert_eq!(coverage.frames, 2);
    assert!(
        frames
            .iter()
            .all(|frame| frame["legs"][0]["book"].get("receipt_ms").is_none())
    );
    let frames: Vec<Frame> = frames
        .into_iter()
        .map(|f| serde_json::from_value(f).unwrap())
        .collect();
    let paired = basis_frames_from_perp_frames(
        &frames,
        0,
        Decimal::ONE,
        Decimal::ONE,
        SessionRegime::OffHours,
    )
    .unwrap();
    assert_eq!(paired[0].primary.receipt_ms, paired[0].primary.source_ms);
}

#[test]
fn precise_grid_cannot_extend_past_the_verified_capture_footer() {
    let mut cfg = config();
    cfg.precise_times = true;
    cfg.arrival_grid = Some(ArrivalGrid {
        start_ms: T + 10,
        end_ms: T + 40,
    });
    let error = compile(
        &cfg,
        text(&raw_rows()).as_bytes(),
        Vec::new(),
        &VenueRegistry::default(),
    )
    .unwrap_err();
    assert_eq!(error.to_string(), "capture ends before arrival grid");
}

#[test]
fn replay_rejects_books_claiming_unobservable_receipts() {
    let mut cfg = config();
    cfg.precise_times = true;
    cfg.arrival_grid = Some(ArrivalGrid {
        start_ms: T + 10,
        end_ms: T + 30,
    });
    let (_, frames) = replay(&cfg, &raw_rows());
    let mut frames: Vec<Frame> = frames
        .into_iter()
        .map(|f| serde_json::from_value(f).unwrap())
        .collect();
    frames[0].legs[0].book.receipt_ms = Some(T + 11);
    frames[1].legs[0].book.receipt_ms = Some(T + 5);
    let paired = basis_frames_from_perp_frames(
        &frames,
        0,
        Decimal::ONE,
        Decimal::ONE,
        SessionRegime::OffHours,
    )
    .unwrap();
    assert_eq!(paired.len(), 1);
    assert_eq!(paired[0].now_ms, T + 30);
}
