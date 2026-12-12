use super::*;

fn healthy_snap(sampled_mono_ns: u64, offset_ms: f64) -> HostClockSnapshot {
    HostClockSnapshot {
        offset_ms,
        root_dispersion_ms: 0.4,
        stratum: 3,
        leap_status: "Normal".to_owned(),
        sampled_mono_ns,
    }
}

#[test]
fn healthy_and_skew_bounds_gate_entries_and_dms_but_exempt_exits_hedges_cancels() {
    let cfg = HostClockConfig {
        max_skew_ms: 25.0,
        snapshot_ttl: Duration::from_secs(10),
        ..HostClockConfig::default()
    };
    let mut guard = HostClockGuard::new(
        cfg,
        MockHostClockProbe::with_snapshot(healthy_snap(1_000_000_000, 12.5)),
    )
    .unwrap();
    assert_eq!(guard.verdict(1_000_000_000), HostClockVerdict::StaleProbe);
    assert_eq!(guard.refresh_now(1_000_000_000), HostClockVerdict::Healthy);

    for intent in [
        ExecutionIntentKind::RiskIncreasingEntry,
        ExecutionIntentKind::ScheduleCancel,
        ExecutionIntentKind::ReduceOnlyExit,
        ExecutionIntentKind::EmergencyHedge,
        ExecutionIntentKind::Cancel,
        ExecutionIntentKind::CancelAll,
    ] {
        assert!(guard.allows_intent(intent, 2_000_000_000).is_ok());
    }

    // Positive and negative skew breaches, NaN, and +/-inf all block entries & DMS.
    for bad_offset in [25.1, -25.1, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        guard.record_snapshot(healthy_snap(2_000_000_000, bad_offset));
        assert_eq!(guard.verdict(2_500_000_000), HostClockVerdict::SkewExceeded);
        for blocked in [
            ExecutionIntentKind::RiskIncreasingEntry,
            ExecutionIntentKind::ScheduleCancel,
        ] {
            let err = guard.allows_intent(blocked, 2_500_000_000).unwrap_err();
            assert_eq!(err.verdict, HostClockVerdict::SkewExceeded);
        }
        for exempt in [
            ExecutionIntentKind::ReduceOnlyExit,
            ExecutionIntentKind::EmergencyHedge,
            ExecutionIntentKind::Cancel,
            ExecutionIntentKind::CancelAll,
        ] {
            assert!(guard.allows_intent(exempt, 2_500_000_000).is_ok());
        }
    }
}

#[test]
fn unsynced_stratum_and_stale_probe_fail_closed() {
    let cfg = HostClockConfig {
        max_skew_ms: 50.0,
        snapshot_ttl: Duration::from_secs(5),
        ..HostClockConfig::default()
    };
    let mut guard = HostClockGuard::new(
        cfg,
        MockHostClockProbe::with_snapshot(healthy_snap(1_000_000_000, 1.0)),
    )
    .unwrap();

    for bad_stratum in [0_u8, 16_u8] {
        let mut snap = healthy_snap(1_000_000_000, 0.2);
        snap.stratum = bad_stratum;
        guard.record_snapshot(snap);
        assert_eq!(guard.verdict(1_500_000_000), HostClockVerdict::Unsynced);
        assert!(
            guard
                .allows_intent(ExecutionIntentKind::RiskIncreasingEntry, 1_500_000_000)
                .is_err()
        );
    }

    let mut unsynced_leap = healthy_snap(1_000_000_000, 0.1);
    unsynced_leap.leap_status = "Not synchronised".to_owned();
    guard.record_snapshot(unsynced_leap);
    assert_eq!(guard.verdict(1_500_000_000), HostClockVerdict::Unsynced);

    // Stale TTL expiry and monotonic rollback both fail closed.
    guard.record_snapshot(healthy_snap(10_000_000_000, 0.5));
    assert_eq!(guard.verdict(15_000_000_000), HostClockVerdict::Healthy);
    assert_eq!(guard.verdict(15_000_000_001), HostClockVerdict::StaleProbe);
    assert_eq!(guard.verdict(9_000_000_000), HostClockVerdict::Unsynced);
}

#[test]
fn chronyc_tracking_csv_parsing_handles_valid_and_malformed_lines() {
    let sample = "A9FEA97B,169.254.169.123,3,1733971200.123456,-0.001250000,0.000100,0.000200,12.345,0.010,0.120,0.000400,0.000850,64.0,Normal\n";
    let snap = parse_chronyc_tracking_csv(sample, 42_000).unwrap();
    assert_eq!(snap.stratum, 3);
    assert!((snap.offset_ms - (-1.25)).abs() < 1e-9);
    assert!((snap.root_dispersion_ms - 0.85).abs() < 1e-9);
    assert_eq!(snap.leap_status, "Normal");
    assert_eq!(snap.sampled_mono_ns, 42_000);

    for bad in [
        "",
        "only,three,cols",
        "A,B,not_u8,0,0,0,0,0,0,0,0,0,0,Normal",
        "A,B,3,0,NaN,0,0,0,0,0,0,0.1,0,Normal",
        "A,B,3,0,0.001,0,0,0,0,0,0,-0.1,0,Normal",
        "A,B,3,0,0.001,0,0,0,0,0,0,0.1,0,   ",
    ] {
        assert!(
            parse_chronyc_tracking_csv(bad, 1).is_err(),
            "accepted: {bad}"
        );
    }
}

#[test]
fn missing_chronyc_respects_fail_closed_vs_warn_if_unavailable_and_caches_refresh() {
    let missing_probe = ChronyHostClockProbe::with_program(
        "nonexistent_chronyc_binary_alephtx_test",
        Duration::from_millis(50),
    );
    let mut strict =
        HostClockGuard::new(HostClockConfig::default(), missing_probe.clone()).unwrap();
    assert_eq!(strict.refresh_now(1_000), HostClockVerdict::ProbeFailed);
    assert!(
        strict
            .allows_intent(ExecutionIntentKind::RiskIncreasingEntry, 1_000)
            .is_err()
    );
    assert!(
        strict
            .allows_intent(ExecutionIntentKind::ReduceOnlyExit, 1_000)
            .is_ok()
    );

    let warn_cfg = HostClockConfig {
        policy: HostClockPolicy::WarnIfUnavailable,
        ..HostClockConfig::default()
    };
    let mut dev_guard = HostClockGuard::new(warn_cfg, missing_probe).unwrap();
    assert_eq!(dev_guard.refresh_now(1_000), HostClockVerdict::ProbeFailed);
    assert!(
        dev_guard
            .allows_intent(ExecutionIntentKind::RiskIncreasingEntry, 1_000)
            .is_ok()
    );

    // Non-unavailable failure still fails closed even under WarnIfUnavailable.
    let mut failed_guard = HostClockGuard::new(
        warn_cfg,
        MockHostClockProbe::with_error(HostClockProbeError::ParseError("corrupt".into())),
    )
    .unwrap();
    failed_guard.refresh_now(1_000);
    assert!(
        failed_guard
            .allows_intent(ExecutionIntentKind::RiskIncreasingEntry, 1_000)
            .is_err()
    );

    // refresh_if_due caches within interval without re-probing on hot path.
    let mock = MockHostClockProbe::with_snapshot(healthy_snap(0, 1.0));
    let mut cached = HostClockGuard::new(HostClockConfig::default(), mock).unwrap();
    assert_eq!(
        cached.refresh_if_due(1_000_000_000, Duration::from_secs(5)),
        HostClockVerdict::Healthy
    );
    assert_eq!(
        cached.refresh_if_due(3_000_000_000, Duration::from_secs(5)),
        HostClockVerdict::Healthy
    );
    assert_eq!(cached.probe.call_count(), 1);
    assert_eq!(
        cached.refresh_if_due(6_000_000_000, Duration::from_secs(5)),
        HostClockVerdict::Healthy
    );
    assert_eq!(cached.probe.call_count(), 2);

    // Unknown/corrupt leap_status fails closed via allowlist; Insert/Delete second remain synced.
    for valid_leap in ["Normal", "Insert second", "Delete second"] {
        let mut ok_snap = healthy_snap(6_000_000_000, 0.5);
        ok_snap.leap_status = valid_leap.to_owned();
        cached.record_snapshot(ok_snap);
        assert_eq!(cached.verdict(6_500_000_000), HostClockVerdict::Healthy);
    }
    for bad_leap in ["Unknown", "Unsynchronised", "corrupt", ""] {
        let mut bad_snap = healthy_snap(6_000_000_000, 0.5);
        bad_snap.leap_status = bad_leap.to_owned();
        cached.record_snapshot(bad_snap);
        assert_eq!(cached.verdict(6_500_000_000), HostClockVerdict::Unsynced);
    }

    // WarnIfUnavailable MUST NOT fail open once a prior snapshot or failure has been observed.
    let mut degraded = HostClockGuard::new(
        warn_cfg,
        MockHostClockProbe::with_snapshot(healthy_snap(1_000, 500.0)),
    )
    .unwrap();
    assert_eq!(degraded.refresh_now(1_000), HostClockVerdict::SkewExceeded);
    assert!(
        degraded
            .allows_intent(ExecutionIntentKind::RiskIncreasingEntry, 1_000)
            .is_err()
    );
    degraded
        .probe
        .set_result(Err(HostClockProbeError::Unavailable("vanished".into())));
    assert_eq!(degraded.refresh_now(2_000), HostClockVerdict::ProbeFailed);
    assert!(
        degraded
            .allows_intent(ExecutionIntentKind::RiskIncreasingEntry, 2_000)
            .is_err(),
        "WarnIfUnavailable must stay fail-closed after a prior probe observation"
    );
}

#[test]
fn venue_clock_skew_guard_parses_http_date_enforces_worst_case_skew_and_exempts_exits() {
    let ts_ms = parse_http_date_unix_ms("Sat, 12 Dec 2026 06:50:00 GMT").unwrap();
    assert_eq!(ts_ms, 1_797_058_200_000);
    assert!(parse_http_date_unix_ms("").is_err());
    assert!(parse_http_date_unix_ms("not-a-date").is_err());
    assert!(parse_http_date_unix_ms("Sat, 12 Dec 2026 06:50:00 +0800").is_err());

    let cfg = VenueClockSkewConfig {
        max_skew_ms: 5_000,
        max_probe_rtt_ms: 2_000,
        snapshot_ttl: Duration::from_secs(30),
    };
    let mut guard = VenueClockSkewGuard::new(cfg).unwrap();
    assert_eq!(guard.verdict(1_000), HostClockVerdict::StaleProbe);
    assert!(
        guard
            .allows_intent(ExecutionIntentKind::RiskIncreasingEntry, 1_000)
            .is_err()
    );
    assert!(
        guard
            .allows_intent(ExecutionIntentKind::CancelAll, 1_000)
            .is_ok()
    );

    // Healthy sample: raw skew 1200ms + ceil(301/2)=151ms = 1351ms <= 5000ms.
    let ok_sample = VenueClockSample {
        venue_unix_ms: ts_ms,
        local_midpoint_unix_ms: ts_ms + 1_200,
        rtt_ms: 301,
        sampled_mono_ns: 10_000_000_000,
    };
    assert_eq!(ok_sample.worst_case_skew_ms(), 1_351);
    assert_eq!(guard.record_sample(ok_sample), HostClockVerdict::Healthy);
    assert!(
        guard
            .allows_intent(ExecutionIntentKind::RiskIncreasingEntry, 20_000_000_000)
            .is_ok()
    );
    // Stale past 30s TTL fails closed.
    assert_eq!(guard.verdict(40_000_000_001), HostClockVerdict::StaleProbe);
    // Monotonic regression fails closed.
    assert_eq!(guard.verdict(9_999_999_999), HostClockVerdict::Unsynced);

    // Excess RTT (> 2000ms) fails closed even if midpoint matches exactly.
    assert_eq!(
        guard.record_sample(VenueClockSample {
            venue_unix_ms: ts_ms,
            local_midpoint_unix_ms: ts_ms,
            rtt_ms: 2_500,
            sampled_mono_ns: 50_000_000_000,
        }),
        HostClockVerdict::ProbeFailed
    );

    // Half-RTT pushing raw skew across 5000ms boundary fails closed for entries, exempts exits.
    assert_eq!(
        guard.record_sample(VenueClockSample {
            venue_unix_ms: ts_ms,
            local_midpoint_unix_ms: ts_ms + 4_900,
            rtt_ms: 400,
            sampled_mono_ns: 60_000_000_000,
        }),
        HostClockVerdict::SkewExceeded
    );
    assert!(
        guard
            .allows_intent(ExecutionIntentKind::RiskIncreasingEntry, 60_000_000_000)
            .is_err()
    );
    assert!(
        guard
            .allows_intent(ExecutionIntentKind::ReduceOnlyExit, 60_000_000_000)
            .is_ok()
    );
}
