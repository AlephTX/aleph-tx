use super::*;

fn mk_book(bid: i64, ask: i64, scale: u32, ts_ms: u64) -> NormalizedLegBook {
    let bid_px = Decimal::new(bid, scale);
    let ask_px = Decimal::new(ask, scale);
    NormalizedLegBook {
        source_ms: ts_ms,
        receipt_ms: ts_ms,
        bid_px,
        bid_sz: Decimal::new(1, 0),
        ask_px,
        ask_sz: Decimal::new(1, 0),
        bids: vec![(bid_px, Decimal::new(1, 0))],
        asks: vec![(ask_px, Decimal::new(1, 0))],
    }
}

fn test_seed(client_id: &str, fill_ms: u64, fill_px_c: i64) -> FillMarkoutSeed<'_> {
    FillMarkoutSeed {
        hl_coin: "xyz:NVDA",
        lighter_market_id: 110,
        client_id,
        leg: SequentialLeg::Entropy,
        is_buy: true,
        reduce_only: false,
        fill_ms,
        fill_ms_source: "local",
        fill_px: Decimal::new(fill_px_c, 2),
        decision_mid_e: Some(Decimal::new(10_000, 2)),
        decision_mid_l: Some(Decimal::new(10_000, 2)),
    }
}

#[test]
fn markout_telemetry_path_preserves_multi_symbol_stems() {
    assert_eq!(
        markout_telemetry_path(Some(&PathBuf::from("/var/lib/is_telemetry.ndjson"))),
        Some(PathBuf::from("/var/lib/markout_telemetry.ndjson"))
    );
    assert_eq!(
        markout_telemetry_path(Some(&PathBuf::from("state/xyz_nvda_is.ndjson"))),
        Some(PathBuf::from("state/xyz_nvda_markout.ndjson"))
    );
    assert_eq!(
        markout_telemetry_path(Some(&PathBuf::from("state/xyz_meta_is.ndjson"))),
        Some(PathBuf::from("state/xyz_meta_markout.ndjson"))
    );
    assert_eq!(
        markout_telemetry_path(Some(&PathBuf::from("state/custom.jsonl"))),
        Some(PathBuf::from("state/custom_markout.jsonl"))
    );
    assert_eq!(markout_telemetry_path(None), None);
}

#[test]
fn markout_tracker_captures_horizons_and_writes_stem_ndjson() {
    let dir = std::env::temp_dir().join(format!("aleph-el-mk-{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&dir).unwrap();
    let is_path = dir.join("xyz_nvda_is.ndjson");
    let mk_path = markout_telemetry_path(Some(&is_path)).unwrap();
    assert_eq!(mk_path, dir.join("xyz_nvda_markout.ndjson"));

    let mut tracker = PostFillMarkoutTracker::new();
    let mut s = test_seed("0x0001", 10_000, 10_000);
    s.reduce_only = true;
    s.decision_mid_e = Some(Decimal::new(9_995, 2));
    tracker.record_fill(s, Some(&mk_path));
    assert_eq!(tracker.pending_len(), 1);

    // Stale SHM (receipt_ms < fill_ms + 250) must NOT pollute +250ms bucket.
    tracker.poll_and_emit(
        10_260,
        &mk_book(10_050, 10_052, 2, 10_100),
        Some(&mk_book(10_050, 10_052, 2, 10_100)),
        Some(&mk_path),
    );
    assert_eq!(tracker.pending_len(), 1);

    // +250ms fresh receipt: HL mid 100.10 (+10 bps), LT mid 100.05 (+5 bps)
    tracker.poll_and_emit(
        10_260,
        &mk_book(10_009, 10_011, 2, 10_250),
        Some(&mk_book(10_004, 10_006, 2, 10_255)),
        Some(&mk_path),
    );
    tracker.poll_and_emit(
        10_520,
        &mk_book(9_989, 9_991, 2, 10_520),
        Some(&mk_book(9_999, 10_001, 2, 10_520)),
        Some(&mk_path),
    );
    tracker.poll_and_emit(
        11_010,
        &mk_book(10_019, 10_021, 2, 11_010),
        Some(&mk_book(10_019, 10_021, 2, 11_010)),
        Some(&mk_path),
    );
    assert_eq!(tracker.pending_len(), 0);

    let raw = fs::read_to_string(&mk_path).unwrap();
    let val: serde_json::Value = serde_json::from_str(raw.trim()).unwrap();
    assert_eq!(val["hl_coin"], "xyz:NVDA");
    assert_eq!(val["lighter_market_id"], 110);
    assert_eq!(val["client_id"], "0x0001");
    assert_eq!(val["expired_incomplete"], false);
    assert!((val["hl_markout_250ms_bps"].as_f64().unwrap() - 10.0).abs() < 1e-6);
    assert!((val["hl_markout_500ms_bps"].as_f64().unwrap() + 10.0).abs() < 1e-6);
    assert!((val["hl_markout_1000ms_bps"].as_f64().unwrap() - 20.0).abs() < 1e-6);
    assert!((val["slip_vs_decision_mid_bps"].as_f64().unwrap() - 5.00250125).abs() < 1e-4);
    assert_eq!(val["hl_sample_ages_ms"][0], 250);
    assert_eq!(val["lt_sample_ages_ms"][0], 255);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn markout_tracker_stale_expiry_eviction_and_shutdown_flush_emit_incomplete() {
    let dir = std::env::temp_dir().join(format!("aleph-el-mk-{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&dir).unwrap();
    let mk_path = dir.join("markout_telemetry.ndjson");
    let mut tracker = PostFillMarkoutTracker::new();

    for idx in 0..(MAX_PENDING_MARKOUTS + 2) {
        let cid = format!("cid-{idx}");
        let mut s = test_seed(&cid, 1_000, 9_990);
        (s.is_buy, s.reduce_only) = (false, true);
        tracker.record_fill(s, Some(&mk_path));
    }
    assert_eq!(tracker.pending_len(), MAX_PENDING_MARKOUTS);

    // Frozen SHM books (receipt_ms=1050 < 1250) past MARKOUT_EXPIRY_MS flush incomplete.
    tracker.poll_and_emit(
        6_000,
        &mk_book(9_979, 9_981, 2, 1_050),
        Some(&mk_book(9_979, 9_981, 2, 1_050)),
        Some(&mk_path),
    );
    assert_eq!(tracker.pending_len(), 0);

    // Overshoot guard: a single jump to fill_ms+1500 fills only +1000ms, never +250/+500ms,
    // and shutdown flush_all emits the remaining pending entry as incomplete.
    let mut s = test_seed("cid-late", 10_000, 50_000);
    (s.hl_coin, s.lighter_market_id, s.leg) = ("xyz:META", 117, SequentialLeg::Lighter);
    (s.decision_mid_e, s.decision_mid_l) =
        (Some(Decimal::new(50_000, 2)), Some(Decimal::new(50_000, 2)));
    tracker.record_fill(s, Some(&mk_path));
    tracker.poll_and_emit(
        11_500,
        &mk_book(50_009, 50_011, 2, 11_500),
        Some(&mk_book(50_009, 50_011, 2, 11_500)),
        Some(&mk_path),
    );
    assert_eq!(tracker.pending_len(), 1);
    tracker.flush_all(Some(&mk_path));
    assert_eq!(tracker.pending_len(), 0);

    let lines: Vec<serde_json::Value> = fs::read_to_string(&mk_path)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(lines.len(), MAX_PENDING_MARKOUTS + 3);
    assert_eq!(lines[0]["client_id"], "cid-0");
    assert_eq!(lines[0]["expired_incomplete"], true);
    let frozen = &lines[2];
    assert_eq!(frozen["expired_incomplete"], true);
    assert!(frozen["hl_markout_250ms_bps"].is_null());
    assert!(frozen["hl_markout_1000ms_bps"].is_null());
    let late = lines.last().unwrap();
    assert_eq!(late["hl_coin"], "xyz:META");
    assert_eq!(late["expired_incomplete"], true);
    assert!(late["hl_markout_250ms_bps"].is_null());
    assert!(late["hl_markout_500ms_bps"].is_null());
    assert!((late["hl_markout_1000ms_bps"].as_f64().unwrap() - 2.0).abs() < 1e-6);
    assert_eq!(late["unsamplable_frozen"], false);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn markout_retries_invalid_mid_within_window_and_flags_frozen_expiry() {
    let dir = std::env::temp_dir().join(format!("aleph-el-mk-retry-{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&dir).unwrap();
    let mk_path = dir.join("markout.ndjson");
    let mut tracker = PostFillMarkoutTracker::new();

    tracker.record_fill(test_seed("cid-retry", 1_000, 10_000), Some(&mk_path));
    // First in-window sample has zero mid -> must NOT lock hl_done[0] = true.
    tracker.poll_and_emit(
        1_250,
        &mk_book(0, 0, 2, 1_250),
        Some(&mk_book(10_004, 10_006, 2, 1_250)),
        Some(&mk_path),
    );
    // Subsequent valid sample still inside +250ms overshoot window recovers +250ms markout.
    tracker.poll_and_emit(
        1_300,
        &mk_book(10_009, 10_011, 2, 1_300),
        Some(&mk_book(10_004, 10_006, 2, 1_300)),
        Some(&mk_path),
    );
    tracker.poll_and_emit(
        1_500,
        &mk_book(10_019, 10_021, 2, 1_500),
        Some(&mk_book(10_019, 10_021, 2, 1_500)),
        Some(&mk_path),
    );
    tracker.poll_and_emit(
        2_000,
        &mk_book(10_029, 10_031, 2, 2_000),
        Some(&mk_book(10_029, 10_031, 2, 2_000)),
        Some(&mk_path),
    );
    assert_eq!(tracker.pending_len(), 0);

    // Frozen receipt_ms across polls past expiry sets unsamplable_frozen = true.
    tracker.record_fill(test_seed("cid-frozen", 10_000, 10_000), Some(&mk_path));
    for now_ms in [10_250, 12_000, 15_500] {
        tracker.poll_and_emit(
            now_ms,
            &mk_book(10_000, 10_002, 2, 10_050),
            Some(&mk_book(10_000, 10_002, 2, 10_050)),
            Some(&mk_path),
        );
    }
    assert_eq!(tracker.pending_len(), 0);

    let lines: Vec<serde_json::Value> = fs::read_to_string(&mk_path)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(lines.len(), 2);
    assert_eq!(lines[0]["client_id"], "cid-retry");
    assert_eq!(lines[0]["expired_incomplete"], false);
    assert_eq!(lines[0]["unsamplable_frozen"], false);
    assert!((lines[0]["hl_markout_250ms_bps"].as_f64().unwrap() - 10.0).abs() < 1e-6);
    assert_eq!(lines[0]["hl_sample_ages_ms"][0], 300);

    assert_eq!(lines[1]["client_id"], "cid-frozen");
    assert_eq!(lines[1]["expired_incomplete"], true);
    assert_eq!(lines[1]["unsamplable_frozen"], true);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn resolve_fill_ms_requires_precise_nonfuture_venue_ms_and_tracks_hit_rate() {
    let local_ms = 1_795_900_005_000_u64;
    assert_eq!(resolve_fill_ms(local_ms, None), (local_ms, "local"));
    assert_eq!(
        resolve_fill_ms(local_ms, Some((1_795_900_004, "s"))),
        (local_ms, "local")
    );
    assert_eq!(
        resolve_fill_ms(local_ms, Some((1_795_900_004_123_456, "us"))),
        (local_ms, "local")
    );
    assert_eq!(
        resolve_fill_ms(local_ms, Some((local_ms - 60_000, "stale"))),
        (local_ms, "local")
    );

    assert_eq!(
        resolve_fill_ms(local_ms, Some((local_ms + 1, "future"))),
        (local_ms, "local")
    );
    assert_eq!(
        resolve_fill_ms(local_ms, Some((local_ms, "confirmed"))),
        (local_ms, "confirmed")
    );
    let mut tracker = PostFillMarkoutTracker::new();
    let (cfg, book) = (
        EntropyLighterConfig::default(),
        mk_book(10_000, 10_002, 2, local_ms),
    );
    tracker.record_if_filled_with_venue(
        &cfg,
        "cid-venue",
        SequentialLeg::Entropy,
        true,
        false,
        local_ms,
        Some((local_ms - 150, "hl_ws_user_fill")),
        Decimal::ONE,
        Decimal::new(10_000, 2),
        &book,
        &book,
        None,
    );
    tracker.record_if_filled(
        &cfg,
        "cid-local",
        SequentialLeg::Lighter,
        false,
        true,
        local_ms,
        Decimal::ONE,
        Decimal::new(10_000, 2),
        &book,
        &book,
        None,
    );
    assert_eq!(tracker.fill_ms_hit_stats(), (1, 1));
}

#[test]
fn post_fill_quotes_must_occupy_the_observed_horizon_on_both_clocks() {
    let mut tracker = PostFillMarkoutTracker::new();
    tracker.record_fill(test_seed("clock-scopes", 1_000, 10_000), None);
    let mut delayed = mk_book(9_000, 9_002, 2, 1_250);
    delayed.source_ms = 999;
    let future = mk_book(11_000, 11_002, 2, 1_260);
    tracker.poll_and_emit(1_250, &delayed, Some(&future), None);
    assert!(tracker.pending[0].rec.hl_markout_250ms_bps.is_none());
    assert!(tracker.pending[0].rec.lt_markout_250ms_bps.is_none());

    let mut skewed = mk_book(11_000, 11_002, 2, 1_261);
    skewed.source_ms = 1_275;
    let valid = mk_book(10_009, 10_011, 2, 1_270);
    tracker.poll_and_emit(1_280, &skewed, Some(&valid), None);
    assert!(tracker.pending[0].rec.hl_markout_250ms_bps.is_none());
    assert_eq!(tracker.pending[0].rec.lt_sample_ages_ms[0], Some(270));

    tracker.poll_and_emit(1_290, &valid, Some(&valid), None);
    assert_eq!(tracker.pending[0].rec.hl_sample_ages_ms[0], Some(270));
    let old = mk_book(10_100, 10_102, 2, 1_550);
    tracker.poll_and_emit(2_001, &old, Some(&old), None);
    assert!(tracker.pending[0].rec.hl_markout_500ms_bps.is_none());
}

#[test]
fn invalid_bbo_on_one_leg_never_spends_its_sampling_window() {
    let mut tracker = PostFillMarkoutTracker::new();
    tracker.record_fill(test_seed("quality", 5_000, 10_000), None);
    let valid = mk_book(10_004, 10_006, 2, 5_250);
    let mut empty_side = valid.clone();
    empty_side.ask_sz = Decimal::ZERO;
    for invalid in [
        mk_book(0, 10_001, 2, 5_250),
        mk_book(10_001, 10_001, 2, 5_250),
        mk_book(10_002, 10_001, 2, 5_250),
        empty_side,
    ] {
        tracker.poll_and_emit(5_250, &invalid, Some(&valid), None);
        assert!(tracker.pending[0].rec.hl_markout_250ms_bps.is_none());
        assert_eq!(tracker.pending[0].rec.lt_sample_ages_ms[0], Some(250));
    }
    let recovered = mk_book(10_009, 10_011, 2, 5_275);
    tracker.poll_and_emit(5_276, &recovered, Some(&valid), None);
    assert_eq!(tracker.pending[0].rec.hl_sample_ages_ms[0], Some(275));
    assert_eq!(tracker.pending[0].rec.hl_markout_250ms_bps, Some(10.0));
    assert_eq!(tracker.pending[0].rec.lt_sample_ages_ms[0], Some(250));
}

#[test]
fn late_registration_cannot_use_rolled_back_quotes_or_untimed_lighter_books() {
    let mut tracker = PostFillMarkoutTracker::new();
    let pre_registration = mk_book(10_009, 10_011, 2, 1_280);
    tracker.poll_and_emit(1_281, &pre_registration, None, None);
    tracker.record_fill(test_seed("late-decode", 1_000, 10_000), None);
    let mut rolled_back = mk_book(12_000, 12_100, 2, 1_300);
    rolled_back.source_ms = 1_270;
    tracker.poll_and_emit(1_302, &rolled_back, None, None);
    assert!(tracker.pending[0].rec.hl_markout_250ms_bps.is_none());
    assert!(tracker.pending[0].rec.lt_markout_250ms_bps.is_none());
    let good = mk_book(10_009, 10_011, 2, 1_315);
    tracker.poll_and_emit(1_320, &good, Some(&good), None);
    assert_eq!(tracker.pending[0].rec.hl_sample_ages_ms[0], Some(315));
    assert_eq!(tracker.pending[0].rec.lt_sample_ages_ms[0], Some(315));
}

#[test]
fn invalid_decision_mark_keeps_the_fill_and_independent_post_fill_samples() {
    let mut tracker = PostFillMarkoutTracker::new();
    let bid_only = mk_book(10_000, 0, 2, 900);
    let good = mk_book(10_009, 10_011, 2, 1_250);
    tracker.record_if_filled(
        &EntropyLighterConfig::default(),
        "invalid-decision",
        SequentialLeg::Entropy,
        true,
        false,
        1_000,
        Decimal::ONE,
        Decimal::from(100),
        &bid_only,
        &mk_book(10_000, 10_002, 2, 900),
        None,
    );
    tracker.poll_and_emit(1_255, &good, None, None);
    let json = serde_json::to_value(&tracker.pending[0].rec).unwrap();
    assert!(json["decision_mid_e"].is_null());
    assert!(json["decision_mid_l"].is_string());
    assert!(json["slip_vs_decision_mid_bps"].is_null());
    assert!(json["hl_drift_from_decision_bps"][0].is_null());
    assert_eq!(json["hl_markout_250ms_bps"], 10.0);
    assert!(json["lt_markout_250ms_bps"].is_null());

    let mut large = good;
    large.bid_px = Decimal::MAX - Decimal::from(2);
    large.ask_px = Decimal::MAX;
    assert_eq!(book_mid(&large), Some(Decimal::MAX - Decimal::ONE));
    assert_eq!(
        signed_markout_bps(true, Decimal::new(1, 28), Decimal::MAX),
        None
    );
}

#[test]
fn advancing_receipts_do_not_hide_a_frozen_exchange_quote_at_expiry() {
    let path = std::env::temp_dir().join(format!("aleph-markout-{}.jsonl", uuid::Uuid::new_v4()));
    let mut tracker = PostFillMarkoutTracker::new();
    tracker.record_fill(test_seed("frozen-source", 1_000, 10_000), Some(&path));
    for now in [1_250, 1_500, 2_000, 6_000] {
        let mut stale = mk_book(10_009, 10_011, 2, now);
        stale.source_ms = 1_100;
        tracker.poll_and_emit(now, &stale, None, Some(&path));
    }
    let row: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    fs::remove_file(&path).unwrap();
    assert_eq!(row["unsamplable_frozen"], true);
    assert_eq!(row["expired_incomplete"], true);
    assert!(row["hl_markout_250ms_bps"].is_null());
}
