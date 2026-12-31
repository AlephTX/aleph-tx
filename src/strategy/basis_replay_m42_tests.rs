//! Milestone 42 verification tests covering:
//! - Pillar 42A: Single-pass zero-DOM `parse_ndjson_perp_line` and `load_json_perp_frames_with_fx`
//!   schema parity across NDJSON, JSON arrays, and `PaperScenario` envelopes (including strict
//!   `#[serde(deny_unknown_fields)]`, null/omitted/malformed/duplicate `fx_quote`, line-1 `pair`
//!   header skip, clean fill `Cow` depletion execution, and empty-settlement cursor fast path).
//! - Pillar 42C: Consolidated `basis_replay_io` primitives (`f64_close`, `opt_f64_close`,
//!   `stabilize_json_roundtrip`, `compute_canonical_json_sha256`, and canonical non-symlink
//!   `load_regular_json_file` wired into release-packet verification).

use super::m25::seq_cfg;
use super::m41::TestTempDir;
use crate::strategy::basis_replay::frame_cursor::{
    PerpFrameConvertCfg, PerpFrameCursor, perp_frame_to_basis_frame,
};
use crate::strategy::basis_replay::io::{
    compute_canonical_json_sha256, f64_close, load_regular_json_file, opt_f64_close,
    stabilize_json_roundtrip,
};
use crate::strategy::basis_replay::packet::{ReleasePacketFileOptions, audit_release_packet_files};
use crate::strategy::basis_replay::replay_fx::{
    load_json_perp_frames_with_fx, parse_ndjson_perp_line,
};
use crate::strategy::basis_replay::same_kernel::run_same_kernel_basis_replay;
use crate::strategy::basis_replay::{
    BookDepletionMode, NormalizedLegBook, run_continuous_basis_replay,
};
use crate::strategy::kalman_basis::SessionRegime;
use crate::strategy::pipeline_driver::ReplayWindowSpec;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use std::fs;

fn dec(s: &str) -> Decimal {
    s.parse().expect("valid decimal")
}

fn frame_json_obj(now_ms: u64, extra_field: Option<&str>) -> String {
    let mut obj = serde_json::json!({
        "now_ms": now_ms,
        "reference": { "price": "100", "timestamp_ms": now_ms, "mode": "live_external" },
        "equity_session": null,
        "legs": [
            {
                "book": {
                    "market": "io:NVDA",
                    "timestamp_ms": now_ms,
                    "tradable": true,
                    "bids": [{ "price": "99.99", "contracts": "10" }],
                    "asks": [{ "price": "100.01", "contracts": "10" }],
                    "available_notional": "1000"
                },
                "oracle": { "price": "100", "timestamp_ms": now_ms, "mode": "live_external" }
            },
            {
                "book": {
                    "market": "NVDA",
                    "timestamp_ms": now_ms,
                    "tradable": true,
                    "bids": [{ "price": "99.99", "contracts": "10" }],
                    "asks": [{ "price": "100.01", "contracts": "10" }],
                    "available_notional": "1000"
                },
                "oracle": { "price": "100", "timestamp_ms": now_ms, "mode": "live_external" }
            }
        ]
    });
    if let Some(extra) = extra_field {
        let map = obj.as_object_mut().unwrap();
        let extra_val: serde_json::Value = serde_json::from_str(extra).unwrap();
        for (k, v) in extra_val.as_object().unwrap() {
            map.insert(k.clone(), v.clone());
        }
    }
    obj.to_string()
}

#[test]
fn m42_a_zero_dom_perp_frame_parser_enforces_strict_schema_across_ndjson_array_and_scenario() {
    let fx_field =
        r#"{"fx_quote":{"primary_usd":0.9998,"hedge_usd":1.0002,"observed_at_ms":1000}}"#;
    let line_with_fx = frame_json_obj(1_000, Some(fx_field));
    let (p1, fx1) = parse_ndjson_perp_line(&line_with_fx).unwrap();
    assert_eq!(p1.now_ms, 1_000);
    let q = fx1.expect("fx_quote present");
    assert!(f64_close(q.primary_usd, 0.9998));
    assert!(f64_close(q.hedge_usd, 1.0002));
    assert_eq!(q.observed_at_ms, 1_000);

    // Explicit `"fx_quote": null` and omitted `"fx_quote"` both parse cleanly to `None`.
    let line_null_fx = frame_json_obj(2_000, Some(r#"{"fx_quote":null}"#));
    let (p2, fx2) = parse_ndjson_perp_line(&line_null_fx).unwrap();
    assert_eq!(p2.now_ms, 2_000);
    assert!(fx2.is_none());

    let line_no_fx = frame_json_obj(3_000, None);
    let (p3, fx3) = parse_ndjson_perp_line(&line_no_fx).unwrap();
    assert_eq!(p3.now_ms, 3_000);
    assert!(fx3.is_none());

    // Strict deny_unknown_fields, malformed fx_quote, duplicate fx_quote, and non-object inputs fail closed.
    let smuggled = frame_json_obj(4_000, Some(r#"{"unexpected_field": 123}"#));
    assert!(parse_ndjson_perp_line(&smuggled).is_err());

    let bad_fx = frame_json_obj(4_000, Some(r#"{"fx_quote": {"bad": true}}"#));
    assert!(parse_ndjson_perp_line(&bad_fx).is_err());

    let dup_fx = line_with_fx.replacen(r#""now_ms":1000"#, r#""now_ms":1000,"fx_quote":null"#, 1);
    assert!(
        parse_ndjson_perp_line(&dup_fx).is_err(),
        "duplicate fx_quote key must be rejected"
    );
    assert!(parse_ndjson_perp_line("123").is_err());
    assert!(parse_ndjson_perp_line("[]").is_err());

    // Disk loading across NDJSON (with line-1 pair header), JSON array, and PaperScenario envelope.
    let tmp = TestTempDir::new("m42_a_zero_dom");
    let ndjson_p = tmp.path().join("tape.ndjson");
    let header = r#"{"pair":{"legs":[{"funding":{"interval_ms":3600000}},{"funding":{"interval_ms":3600000}}]}}"#;
    fs::write(
        &ndjson_p,
        format!("{header}\n{line_with_fx}\n{line_no_fx}\n"),
    )
    .unwrap();
    let loaded_nd = load_json_perp_frames_with_fx(&ndjson_p).unwrap();
    assert_eq!(loaded_nd.len(), 2);
    assert!(loaded_nd[0].1.is_some());
    assert!(loaded_nd[1].1.is_none());

    let arr_p = tmp.path().join("frames.json");
    fs::write(&arr_p, format!("[{line_with_fx},{line_null_fx}]")).unwrap();
    let loaded_arr = load_json_perp_frames_with_fx(&arr_p).unwrap();
    assert_eq!(loaded_arr.len(), 2);
    assert!(loaded_arr[0].1.is_some());
    assert!(loaded_arr[1].1.is_none());

    let scenario_p = tmp.path().join("scenario.json");
    fs::write(
        &scenario_p,
        format!(r#"{{"name":"dev","frames":[{line_with_fx},{line_no_fx}]}}"#),
    )
    .unwrap();
    let loaded_sc = load_json_perp_frames_with_fx(&scenario_p).unwrap();
    assert_eq!(loaded_sc.len(), 2);
    assert_eq!(loaded_sc[0].0.now_ms, 1_000);
    assert_eq!(loaded_sc[1].0.now_ms, 3_000);

    // Invalid JSON envelopes fail closed.
    let bad_obj_p = tmp.path().join("bad_obj.json");
    fs::write(&bad_obj_p, r#"{"foo":1}"#).unwrap();
    assert!(load_json_perp_frames_with_fx(&bad_obj_p).is_err());

    let smuggled_arr_p = tmp.path().join("smuggled.json");
    fs::write(&smuggled_arr_p, format!("[{smuggled}]")).unwrap();
    assert!(load_json_perp_frames_with_fx(&smuggled_arr_p).is_err());
}

#[test]
fn m42_b_clean_fill_depletion_cow_and_cursor_settlement_fast_path_preserve_parity() {
    // 1. PerpFrameCursor fast path skips empty settlements and still delivers witnessed/settled rows.
    let (p1, _) = parse_ndjson_perp_line(&frame_json_obj(1_000, None)).unwrap();
    let mut settled_json =
        serde_json::from_str::<serde_json::Value>(&frame_json_obj(2_000, None)).unwrap();
    settled_json["legs"][0]["settled"] = serde_json::json!([{
        "at_ms": 2_000,
        "rate": "0.0001",
        "oracle_price": "100"
    }]);
    let (p2, _) = parse_ndjson_perp_line(&settled_json.to_string()).unwrap();
    let mut cursor = PerpFrameCursor::new(1_000, 3_000);
    let conv_cfg = PerpFrameConvertCfg {
        primary_leg: 0,
        primary_base_per_contract: Decimal::ONE,
        hedge_base_per_contract: Decimal::ONE,
        default_regime: SessionRegime::UsRth,
        use_dynamic_session_regime: false,
    };
    let bf1 = perp_frame_to_basis_frame(&p1, 0, &mut cursor, conv_cfg, ["USD", "USD"], None)
        .unwrap()
        .unwrap();
    assert!(bf1.leg_settlements.iter().all(Vec::is_empty));
    let bf2 = perp_frame_to_basis_frame(&p2, 1, &mut cursor, conv_cfg, ["USD", "USD"], None)
        .unwrap()
        .unwrap();
    assert_eq!(bf2.leg_settlements[0].len(), 1);
    assert_eq!(bf2.leg_settlements[0][0].at_ms, 2_000);

    // 2. Clean-book fill depletion Cow path maintains exact Legacy == SameKernel parity.
    let window = ReplayWindowSpec {
        warmup_start_ms: 1_000,
        eval_start_ms: 2_000,
        eval_end_ms: 5_000,
        drain_end_ms: 6_000,
    };
    let mut cfg = seq_cfg(window, 100.0, 200.0, 10.0, 0, 0);
    cfg.execution_latency.enable_book_depletion = true;
    cfg.execution_latency.book_depletion_mode = BookDepletionMode::LegacyExactMatch;

    let mk_b = |ms: u64, bid: &str, ask: &str| NormalizedLegBook {
        source_ms: ms,
        receipt_ms: ms,
        bid_px: dec(bid),
        bid_sz: dec("10"),
        ask_px: dec(ask),
        ask_sz: dec("10"),
        bids: vec![(dec(bid), dec("10"))],
        asks: vec![(dec(ask), dec("10"))],
    };
    let frames = vec![
        crate::strategy::basis_replay::BasisReplayFrame {
            now_ms: 1_000,
            primary: mk_b(1_000, "99.99", "100.01"),
            hedge: mk_b(1_000, "99.99", "100.01"),
            reference_oracle_px: Some(dec("100")),
            regime: SessionRegime::UsRth,
            primary_lease_ok: true,
            adl_shock: None,
            funding_clock: None,
            hedge_rtt_ms: None,
            realized_vol_bps_per_sqrt_s: None,
            leg_settlements: Default::default(),
            fx_quote: None,
        },
        crate::strategy::basis_replay::BasisReplayFrame {
            now_ms: 2_500,
            primary: mk_b(2_500, "99.70", "99.72"),
            hedge: mk_b(2_500, "99.99", "100.01"),
            reference_oracle_px: Some(dec("100")),
            regime: SessionRegime::UsRth,
            primary_lease_ok: true,
            adl_shock: None,
            funding_clock: None,
            hedge_rtt_ms: None,
            realized_vol_bps_per_sqrt_s: None,
            leg_settlements: Default::default(),
            fx_quote: None,
        },
        crate::strategy::basis_replay::BasisReplayFrame {
            now_ms: 3_500,
            // Sell the primary against the hedge ask at ~4 bp. This clears
            // the 2 bp exit hurdle while staying below the 5 bp reverse entry.
            primary: mk_b(3_500, "100.05", "100.07"),
            hedge: mk_b(3_500, "99.99", "100.01"),
            reference_oracle_px: Some(dec("100")),
            regime: SessionRegime::UsRth,
            primary_lease_ok: true,
            adl_shock: None,
            funding_clock: None,
            hedge_rtt_ms: None,
            realized_vol_bps_per_sqrt_s: None,
            leg_settlements: Default::default(),
            fx_quote: None,
        },
        crate::strategy::basis_replay::BasisReplayFrame {
            now_ms: 5_500,
            primary: mk_b(5_500, "99.99", "100.01"),
            hedge: mk_b(5_500, "99.99", "100.01"),
            reference_oracle_px: Some(dec("100")),
            regime: SessionRegime::UsRth,
            primary_lease_ok: true,
            adl_shock: None,
            funding_clock: None,
            hedge_rtt_ms: None,
            realized_vol_bps_per_sqrt_s: None,
            leg_settlements: Default::default(),
            fx_quote: None,
        },
    ];
    let rep_leg = run_continuous_basis_replay(&cfg, &frames).unwrap();
    let rep_sk = run_same_kernel_basis_replay(&cfg, &frames).unwrap();
    assert_eq!(rep_leg.entries_filled, 1);
    assert_eq!(rep_leg.exits_filled, 1);
    assert_eq!(rep_leg.entries_filled, rep_sk.entries_filled);
    assert_eq!(rep_leg.exits_filled, rep_sk.exits_filled);
    assert!(f64_close(rep_leg.net_cash_usd, rep_sk.net_cash_usd));
}

#[test]
fn m42_c_shared_io_f64_close_roundtrip_digest_and_canonical_packet_symlink_guards() {
    assert!(f64_close(-0.0, 0.0));
    assert!(f64_close(1_000.0, 1_000.0 + 1e-7));
    assert!(!f64_close(1.0, 1.0 + 1e-6));
    assert!(!f64_close(f64::NAN, f64::NAN));
    assert!(!f64_close(f64::INFINITY, f64::INFINITY));
    assert!(opt_f64_close(None, None));
    assert!(!opt_f64_close(Some(1.0), None));
    assert!(opt_f64_close(Some(42.0), Some(42.0 + 1e-11)));

    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    struct SampleArtifact {
        metric: f64,
        digest: String,
    }
    let mut art = SampleArtifact {
        metric: 0.1_f64 + 0.2_f64,
        digest: "stale".to_owned(),
    };
    stabilize_json_roundtrip(&mut art, "sample").unwrap();
    let d1 = compute_canonical_json_sha256(&art, |c| c.digest.clear(), "sample").unwrap();
    art.digest = "different_embedded_digest".to_owned();
    let d2 = compute_canonical_json_sha256(&art, |c| c.digest.clear(), "sample").unwrap();
    assert_eq!(d1, d2);
    assert_eq!(d1.len(), 64);

    let tmp = TestTempDir::new("m42_c_io");
    let raw_p = tmp.path().join("sample.json");
    fs::write(&raw_p, serde_json::to_string(&art).unwrap()).unwrap();
    let loaded: SampleArtifact = load_regular_json_file(&raw_p, "sample").unwrap();
    assert_eq!(loaded, art);

    #[cfg(unix)]
    {
        let link = tmp.path().join("bundle_link.json");
        std::os::unix::fs::symlink(&raw_p, &link).unwrap();
        let err = audit_release_packet_files(&ReleasePacketFileOptions {
            bundle_json: Some(&link),
            comparison_json: None,
            ledger_json: None,
            expected_bundle_sha256: None,
            expected_comparison_sha256: None,
            expected_ledger_sha256: None,
            require_all_three: false,
        })
        .unwrap_err();
        assert!(
            err.to_string().contains("symlink"),
            "release packet loader must reject symlink via shared io::load_regular_json_file, got: {err}"
        );
    }
}
