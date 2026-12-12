use super::*;

#[test]
fn bounded_sample_stats_exact_within_capacity_and_filters_non_finite() {
    let mut stats = BoundedSampleStats::new(16);
    for v in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        stats.record(v);
    }
    assert_eq!(stats.count(), 0);
    assert_eq!(stats.retained_len(), 0);
    assert_eq!(stats.clone().into_percentiles(), (None, None, None));

    for v in [
        10.0,
        2.0,
        -0.0,
        4.0,
        8.0,
        6.0,
        f64::NAN,
        12.0,
        14.0,
        16.0,
        18.0,
    ] {
        stats.record(v);
    }
    assert_eq!(stats.count(), 10);
    assert_eq!(stats.retained_len(), 10);
    assert!(stats.retained_capacity() <= 16);
    let (p50, p95, max) = stats.into_percentiles();
    // Sorted: [0.0, 2.0, 4.0, 6.0, 8.0, 10.0, 12.0, 14.0, 16.0, 18.0]
    // idx50 = (10*50 - 1)/100 = 4 -> 8.0, idx95 = (10*95 - 1)/100 = 9 -> 18.0
    assert_eq!(p50, Some(8.0));
    assert_eq!(p95, Some(18.0));
    assert_eq!(max, Some(18.0));
}

#[test]
fn bounded_sample_stats_strictly_caps_memory_over_long_stream_and_preserves_exact_max() {
    let cap = 256;
    let total = 50_000_u64;
    let mut stats = BoundedSampleStats::new(cap);
    for i in 0..total {
        // Uniform-ish values in [0, 100) plus a single extreme late spike.
        let val = if i == total - 7 {
            9_876.5
        } else {
            (i % 100) as f64
        };
        stats.record(val);
        assert!(
            stats.retained_len() <= cap,
            "retained len exceeded cap at step {i}"
        );
        assert!(
            stats.retained_capacity() <= cap,
            "retained capacity {} exceeded cap {cap} at step {i}",
            stats.retained_capacity()
        );
    }
    assert_eq!(stats.count(), total);
    let (p50, p95, max) = stats.into_percentiles();
    let p50 = p50.expect("p50 present");
    let p95 = p95.expect("p95 present");
    let max = max.expect("max present");
    // Exact spike must never be lost to reservoir eviction.
    assert!((max - 9_876.5).abs() < 1e-9, "exact max lost: {max}");
    assert!(p50 <= p95 && p95 <= max);
    // Reservoir quantiles over 50k draws of uniform [0..99] stay close to 49.5 / 94.5.
    assert!(
        (35.0..=65.0).contains(&p50),
        "p50={p50} drifted outside expected uniform band"
    );
    assert!(
        (82.0..=99.0).contains(&p95),
        "p95={p95} drifted outside expected uniform band"
    );
}

#[test]
fn bounded_sample_stats_handles_non_power_of_two_and_zero_capacity_safely() {
    let mut tiny = BoundedSampleStats::new(0);
    assert_eq!(tiny.capacity(), 1);
    tiny.record(3.5);
    tiny.record(1.2);
    tiny.record(9.9);
    assert_eq!(tiny.retained_len(), 1);
    assert_eq!(tiny.retained_capacity(), 1);
    let (_, _, max) = tiny.into_percentiles();
    assert_eq!(max, Some(9.9));

    let mut odd = BoundedSampleStats::new(100);
    for i in 0..500 {
        odd.record(i as f64);
    }
    assert_eq!(odd.retained_len(), 100);
    assert_eq!(odd.retained_capacity(), 100);
}

#[test]
fn shadow_diagnostics_separates_shm_and_rest_counts_and_latencies() {
    let mut diag = ShadowDiagnostics::with_capacity(64);
    // 300 fast SHM polls (~0.02 ms)
    for i in 0..300 {
        diag.record_poll_source(true);
        diag.record_fetch_ok(
            true,
            0.01 + (i % 5) as f64 * 0.005,
            1.0,
            2.0,
            Some(3.5),
            Some(4.2),
        );
        diag.record_hold("below_entry_threshold");
    }
    // 20 slower REST polls (~50 ms) + 2 REST errors
    for i in 0..20 {
        diag.record_poll_source(false);
        diag.record_fetch_ok(
            false,
            45.0 + (i % 10) as f64,
            15.0,
            25.0,
            Some(4.0),
            Some(11.5),
        );
    }
    for _ in 0..2 {
        diag.record_poll_source(false);
        diag.record_fetch_err();
    }

    assert_eq!(diag.polls, 322);
    assert_eq!(diag.shm_polls, 300);
    assert_eq!(diag.rest_polls, 22);
    assert_eq!(diag.fetch_errs, 2);
    assert!(diag.shm_fetch_rtt_ms.retained_len() <= 64);
    assert!(diag.fetch_rtt_ms.retained_len() <= 64);

    let summary = diag.into_summary_json("io:NVDA", 110, 0, json!({}), false);
    assert_eq!(summary["polls"], 322);
    assert_eq!(summary["shm_polls"], 300);
    assert_eq!(summary["rest_polls"], 22);
    assert_eq!(summary["fetch_errors"], 2);
    assert_eq!(summary["sample_cap"], 64);
    assert_eq!(summary["shm_fetch_rtt_ms"]["count"], 300);
    assert_eq!(summary["rest_fetch_rtt_ms"]["count"], 20);
    let shm_p95 = summary["shm_fetch_rtt_ms"]["p95"].as_f64().unwrap();
    let rest_p50 = summary["rest_fetch_rtt_ms"]["p50"].as_f64().unwrap();
    assert!(shm_p95 < 1.0, "SHM p95 must stay sub-ms, got {shm_p95}");
    assert!(
        rest_p50 >= 45.0,
        "REST p50 must reflect REST RTT without SHM dilution, got {rest_p50}"
    );
    assert_eq!(summary["hold_reasons"]["below_entry_threshold"], 300);
    assert!((summary["max_abs_basis_bps"].as_f64().unwrap() - 11.5).abs() < 1e-9);
}
