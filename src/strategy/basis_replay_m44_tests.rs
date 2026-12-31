//! Milestone 44 verification tests covering:
//! - Pillar 44A: Zero-DOM streaming `PairHeaderProbe` parity across NDJSON line-1 headers,
//!   `.json` scenario envelopes, `.json` frame arrays (byte-0 exit), malformed/non-string
//!   subfields, duplicate keys, `"pair"` + `"legs"` frame guard, and `pipeline_tape` funding
//!   interval extraction & zero-interval rejection.
//! - Pillar 44B: O(N) `quantile_in_place` exact bit parity vs full-sort reference across
//!   bootstrap CI90 `(0.05, 0.95)` and PBO median `0.5` distributions.
//! - Pillar 44C: Consolidated `basis-portfolio-verify-risk-caps` CLI parser & TOCTOU-free
//!   `load_regular_json_file` loader (duplicate flags, empty paths, cross-flag prerequisites,
//!   unknown flags, sealed holdout rejection, and symlink rejection).

use super::m41::TestTempDir;
use crate::strategy::basis_replay::replay_fx::{
    parse_json_pair_header_file, parse_ndjson_pair_header_line, parse_pair_header_line,
};
use crate::strategy::basis_replay::run_portfolio_verify_risk_caps_cli_args;
use crate::strategy::basis_replay::same_kernel_helpers::extract_tape_settlement_currencies;
use crate::strategy::pipeline_tape::load_perp_tape_from_path;
use crate::strategy::slow_band::quantile_in_place;
use std::fs;

fn svec(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| (*s).to_owned()).collect()
}

fn ref_quantile_sorted(values: &[f64], q: f64) -> f64 {
    if values.is_empty() {
        return 0.0;
    }
    if values.len() == 1 {
        return values[0];
    }
    let mut sorted = values.to_vec();
    sorted.sort_by(f64::total_cmp);
    let pos = q.clamp(0.0, 1.0) * ((sorted.len() - 1) as f64);
    let lo = pos.floor() as usize;
    let hi = (lo + 1).min(sorted.len() - 1);
    let frac = pos - (lo as f64);
    sorted[lo] * (1.0 - frac) + sorted[hi] * frac
}

fn minimal_perp_frame_line(now_ms: u64) -> String {
    serde_json::json!({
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
    })
    .to_string()
}

#[test]
fn m44_a_zero_dom_pair_header_probe_matches_value_semantics_across_edge_inputs() {
    // 1. Standard 2-leg header with explicit settlement, venue fallback, and funding intervals.
    let hdr = parse_ndjson_pair_header_line(
        r#"{"pair":{"legs":[{"settlement":"USDH","venue":"entropy","funding":{"interval_ms":3600000}},{"settlement":"UNKNOWN","venue":"arcus","funding":{"interval_ms":28800000}}]},"extra":{"nested":[1,2,3]}}"#,
    )
    .expect("valid ndjson header");
    assert_eq!(
        hdr.settlement_currencies(),
        Some(["USDH".to_owned(), "USDG".to_owned()])
    );
    assert_eq!(hdr.funding_intervals_ms(), Some([3_600_000, 28_800_000]));

    // 2. Lenient malformed subfields inside `"pair"` still skip as NDJSON header without error.
    for raw in [
        r#"{"pair":null}"#,
        r#"{"pair":"not_an_object"}"#,
        r#"{"pair":42}"#,
        r#"{"pair":[1,2]}"#,
        r#"{"pair":{"legs":"bad"}}"#,
        r#"{"pair":{"legs":[{}]}}"#,
        r#"{"pair":{"legs":[{},{},{}]}}"#,
    ] {
        let p = parse_ndjson_pair_header_line(raw).expect(raw);
        assert!(p.is_ndjson_header());
        assert_eq!(p.settlement_currencies(), None);
        assert_eq!(p.funding_intervals_ms(), None);
    }

    let partial = parse_ndjson_pair_header_line(
        r#"{"pair":{"legs":[{"settlement":123,"venue":"arcus","funding":{"interval_ms":-5}},{"settlement":"  USDC  ","venue":99,"funding":"bad"}]}}"#,
    )
    .expect("malformed subfields stay lenient");
    assert_eq!(
        partial.settlement_currencies(),
        Some(["USDG".to_owned(), "USDC".to_owned()])
    );
    assert_eq!(partial.funding_intervals_ms(), None);

    // 3. Duplicate keys follow last-wins semantics (matching serde_json::Value map insertion).
    let dup = parse_ndjson_pair_header_line(
        r#"{"pair":{"legs":[{"settlement":"USDT"},{"settlement":"USDT"}]},"pair":{"legs":[{"settlement":"USDC","funding":{"interval_ms":1000,"interval_ms":3600000}},{"venue":"lighter","funding":{"interval_ms":3600000}}]}}"#,
    )
    .expect("duplicate keys");
    assert_eq!(
        dup.settlement_currencies(),
        Some(["USDC".to_owned(), "USDC".to_owned()])
    );
    assert_eq!(dup.funding_intervals_ms(), Some([3_600_000, 3_600_000]));

    // 4. Objects with top-level `"legs"` are NOT NDJSON pair headers; non-objects return None.
    assert!(parse_ndjson_pair_header_line(r#"{"pair":{},"legs":[]}"#).is_none());
    let both = parse_pair_header_line(r#"{"pair":{},"legs":[]}"#).expect("both keys");
    assert!(both.has_pair && both.has_legs && !both.is_ndjson_header());
    for bad in ["[]", "[{}]", "123", "\"str\"", "null", "{invalid"] {
        assert!(
            parse_pair_header_line(bad).is_none(),
            "expected None for {bad}"
        );
    }

    // 5. File-level streaming checks: `.json` scenario, `.json` array (byte-0 reject), `.ndjson`.
    let tmp = TestTempDir::new("m44_a_pair_header");
    let frame = minimal_perp_frame_line(1_000);

    let scenario_p = tmp.path().join("scenario.json");
    fs::write(
        &scenario_p,
        format!(
            r#"{{"pair":{{"legs":[{{"settlement":"USDH"}},{{"venue":"arcus"}}]}},"frames":[{frame},{frame}]}}"#
        ),
    )
    .unwrap();
    assert_eq!(
        extract_tape_settlement_currencies(&scenario_p),
        ["USDH".to_owned(), "USDG".to_owned()]
    );
    assert!(parse_json_pair_header_file(&scenario_p).is_some());

    let array_p = tmp.path().join("frames.json");
    fs::write(&array_p, format!("[{frame}]")).unwrap();
    assert!(parse_json_pair_header_file(&array_p).is_none());
    assert_eq!(
        extract_tape_settlement_currencies(&array_p),
        ["UNKNOWN".to_owned(), "UNKNOWN".to_owned()]
    );

    let ndjson_p = tmp.path().join("tape.ndjson");
    let hdr_line = r#"{"pair":{"legs":[{"settlement":"USDC","funding":{"interval_ms":3600000}},{"venue":"arcus","funding":{"interval_ms":3600000}}]}}"#;
    fs::write(&ndjson_p, format!("\n\n{hdr_line}\n{frame}\n")).unwrap();
    assert_eq!(
        extract_tape_settlement_currencies(&ndjson_p),
        ["USDC".to_owned(), "USDG".to_owned()]
    );
    let loaded = load_perp_tape_from_path(&ndjson_p).unwrap();
    assert_eq!(loaded.funding_intervals_ms, Some([3_600_000, 3_600_000]));
    assert_eq!(loaded.frames.len(), 1);

    // Zero funding interval in pair header still fails closed in pipeline_tape.
    let zero_int_p = tmp.path().join("zero_interval.ndjson");
    fs::write(
        &zero_int_p,
        format!(
            "{}\n{frame}\n",
            r#"{"pair":{"legs":[{"funding":{"interval_ms":0}},{"funding":{"interval_ms":3600000}}]}}"#
        ),
    )
    .unwrap();
    assert!(
        load_perp_tape_from_path(&zero_int_p)
            .unwrap_err()
            .to_string()
            .contains("interval_ms must be > 0")
    );
}

#[test]
fn m44_b_o_n_bootstrap_and_pbo_quantiles_match_sorted_reference() {
    for n in [1_usize, 2, 3, 10, 99, 100, 1_000, 2_000] {
        let mut raw = Vec::with_capacity(n);
        let mut x: u64 = 0x9E37_79B9_7F4A_7C15 ^ (n as u64);
        for _ in 0..n {
            x = x
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let bucket = ((x >> 48) % 257) as i64 - 128;
            // Include non-zero fractional values and frequent ties.
            raw.push((bucket as f64) * 0.125 + 0.0625);
        }
        let mut work = raw.clone();
        for q in [0.05_f64, 0.95_f64, 0.5_f64] {
            let got = quantile_in_place(&mut work, q);
            let want = ref_quantile_sorted(&raw, q);
            assert_eq!(
                got.to_bits(),
                want.to_bits(),
                "O(N) quantile diverged from sorted reference at n={n}, q={q}: got={got}, want={want}"
            );
        }
    }
}

#[test]
fn m44_c_consolidated_verify_risk_caps_cli_and_canonical_patch_loader() {
    // 1. Duplicate flags across mixed `--flag=val` and `--flag val` forms fail closed.
    assert!(
        run_portfolio_verify_risk_caps_cli_args(&svec(&[
            "--expected-patch-sha256=abc",
            "--expected-patch-sha256",
            "def",
            "patch.json"
        ]))
        .unwrap_err()
        .to_string()
        .contains("duplicate --expected-patch-sha256")
    );
    assert!(
        run_portfolio_verify_risk_caps_cli_args(&svec(&[
            "--verify-dossier=a.json",
            "--verify-dossier",
            "b.json",
            "patch.json"
        ]))
        .unwrap_err()
        .to_string()
        .contains("duplicate --verify-dossier")
    );
    assert!(
        run_portfolio_verify_risk_caps_cli_args(&svec(&[
            "--preview-manifest=a.json",
            "--preview-manifest=b.json",
            "patch.json"
        ]))
        .unwrap_err()
        .to_string()
        .contains("duplicate --preview-manifest")
    );

    // 2. Empty paths, unknown flags, extra positional args, and cross-flag prerequisites fail closed.
    for args in [
        vec!["--verify-dossier=", "patch.json"],
        vec!["--verify-spec-inputs", "   ", "patch.json"],
        vec!["--preview-manifest=", "patch.json"],
        vec!["--markdown-out", "  ", "patch.json"],
    ] {
        assert!(
            run_portfolio_verify_risk_caps_cli_args(&svec(&args))
                .unwrap_err()
                .to_string()
                .contains("cannot be empty")
        );
    }
    assert!(
        run_portfolio_verify_risk_caps_cli_args(&svec(&["--bogus", "patch.json"]))
            .unwrap_err()
            .to_string()
            .contains("unknown")
    );
    assert!(
        run_portfolio_verify_risk_caps_cli_args(&svec(&["a.json", "b.json"]))
            .unwrap_err()
            .to_string()
            .contains("unexpected extra positional")
    );
    assert!(
        run_portfolio_verify_risk_caps_cli_args(&svec(&[
            "--verify-spec-inputs=spec.json",
            "patch.json"
        ]))
        .unwrap_err()
        .to_string()
        .contains("--verify-spec-inputs requires --verify-dossier")
    );
    assert!(
        run_portfolio_verify_risk_caps_cli_args(&svec(&[
            "--use-conservative-envelope",
            "patch.json"
        ]))
        .unwrap_err()
        .to_string()
        .contains("--use-conservative-envelope requires --preview-manifest")
    );

    // 3. Sealed holdout path and symlinked patch fail closed via consolidated loader.
    assert!(
        run_portfolio_verify_risk_caps_cli_args(&svec(&[
            "--markdown-out",
            "/tmp/out.md",
            "w41_sealed_patch.json"
        ]))
        .unwrap_err()
        .to_string()
        .to_lowercase()
        .contains("sealed")
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        let tmp = TestTempDir::new("m44_c_symlink");
        let real = tmp.path().join("real_patch.json");
        let link = tmp.path().join("link_patch.json");
        fs::write(&real, "{}").unwrap();
        symlink(&real, &link).unwrap();
        let err = run_portfolio_verify_risk_caps_cli_args(&svec(&[link.to_str().unwrap()]))
            .unwrap_err()
            .to_string()
            .to_lowercase();
        assert!(
            err.contains("symlink"),
            "expected symlink rejection, got: {err}"
        );
    }
}
