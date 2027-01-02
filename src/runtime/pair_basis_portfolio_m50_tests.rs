use super::*;
use crate::daily_loss::utc_day_from_ms;
use crate::runtime::pair_basis_portfolio::{startup, telemetry};
use crate::runtime::venue_port::VenueKind;
use crate::runtime::venue_port::adapters::SimVenuePort;
use crate::runtime::venue_port::looks_like_rate_limit;
use crate::strategy::pair_basis::OrderIdentityScope;
use crate::strategy::pair_basis::test_support::{dec, test_book, test_cfg, test_spec};
use aleph_domain::JournalNs;
use aleph_exec::journal::ExecutionJournal;
use std::time::Instant;

const T0: u64 = 1_798_500_000_000;

#[tokio::test]
async fn m50_non_outage_slot_error_does_not_fence_shutdown_while_outage_does() {
    let mut tele = telemetry::PortfolioTelemetry::from_env("m50-fence", T0);
    // 1. Single-slot non-outage error (e.g. `arcus_order_lineage_conflict`):
    //    local retry cooldown IS armed, shutdown fence MUST NOT be armed!
    tele.record_venue_error("arcus", false, false, T0 + 1);
    assert!(tele.venue_in_cooldown("arcus", T0 + 50));
    assert!(!tele.venue_shutdown_fenced(VenueKind::Arcus, T0 + 50));
    // 2. Non-429 HTTP 502/503/timeout outage (`outage=true, rate_limited=false`):
    //    local outage backoff IS armed, shutdown fence STILL MUST NOT be armed (Carbon P1-2)!
    tele.record_venue_error("arcus", true, false, T0 + 10);
    assert!(tele.venue_in_cooldown("arcus", T0 + 50));
    assert!(!tele.venue_shutdown_fenced(VenueKind::Arcus, T0 + 50));

    let temp = std::env::temp_dir().join(format!("m50-fence-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir(&temp).unwrap();
    let mk_slot = |id: &str, m_arc: &str, m_xyz: &str| {
        let p_spec = test_spec(VenueKind::Arcus, m_arc);
        let h_spec = test_spec(VenueKind::TradeXyz, m_xyz);
        let p = SimVenuePort::new(p_spec.clone(), 500.0).unwrap();
        let h = SimVenuePort::new(h_spec.clone(), 500.0).unwrap();
        p.set_book(test_book(T0 + 100, "99.95", "100.05"));
        h.set_book(test_book(T0 + 100, "99.95", "100.05"));
        let mut cfg = test_cfg(id, p_spec, h_spec);
        cfg.dry_run = false;
        cfg.max_order_usd = 40.0;
        let path = temp.join(format!("{id}.journal.jsonl"));
        let mut journal = ExecutionJournal::open_and_check_restart(&path).unwrap();
        journal
            .write_session_start("pair_basis", "test", id, JournalNs(T0 * 1_000_000))
            .unwrap();
        let coord = PairBasisCoordinator::new_for_portfolio(
            cfg,
            p.clone(),
            h.clone(),
            1_000.0,
            utc_day_from_ms(T0),
            Some(journal),
            OrderIdentityScope::portfolio("m50-fence"),
        )
        .unwrap();
        (coord, p, h)
    };
    let (mut c0, _p0, _h0) = mk_slot("arc_xyz_wdc", "WDC-USD", "xyz:WDC");
    let (mut c1, p1, h1) = mk_slot("arc_xyz_rklb", "RKLB-USD", "xyz:RKLB");
    // Slot 1 has a reconciled paired position; Slot 0 had the non-outage error.
    p1.set_position(dec("0.20"));
    h1.set_position(dec("-0.20"));
    c0.reconcile_from_venues(T0 + 50).await.unwrap();
    c1.reconcile_from_venues(T0 + 50).await.unwrap();

    let mut coords = vec![c0, c1];
    let (reports, failures) = shutdown_and_verify_portfolio_since(
        &mut coords,
        None,
        || T0 + 100,
        Instant::now(),
        Some(&tele),
    )
    .await;
    drop(coords);
    let _ = std::fs::remove_dir_all(&temp);
    assert!(
        failures.is_empty(),
        "non-outage single-slot error must not fence sibling Arcus shutdown: {failures:?}"
    );
    assert_eq!(reports.len(), 2);
    assert!(reports.iter().all(|r| r.clean_shutdown_verified));
    assert_eq!(p1.position(), dec("0"));
    assert_eq!(h1.position(), dec("0"));

    // Contrast: a real 429/rate-limit (`rate_limited = true`) MUST arm `venue_shutdown_fenced`.
    tele.record_venue_error("arcus", true, true, T0 + 500);
    assert!(tele.venue_shutdown_fenced(VenueKind::Arcus, T0 + 600));
    assert!(!tele.venue_shutdown_fenced(VenueKind::TradeXyz, T0 + 600));
}

#[test]
fn m50_looks_like_rate_limit_covers_too_many_and_waf_405_without_false_positives() {
    for msg in [
        "HTTP 429 Too Many Requests",
        "Arcus status client error (429): slow down",
        "too many requests from IP",
        "Too Many concurrent calls",
        "Lighter WAF HTTP 405 Not Allowed",
        "status client error (405 Method Not Allowed)",
    ] {
        assert!(
            looks_like_rate_limit(msg),
            "expected rate-limit match for {msg}"
        );
    }
    for msg in [
        "arcus_order_lineage_conflict",
        "HTTP 503 Service Unavailable",
        "insufficient margin",
        "order_id=405999 rejected",
    ] {
        assert!(
            !looks_like_rate_limit(msg),
            "unexpected rate-limit match for {msg}"
        );
    }
}

#[test]
fn m50_slippage_aware_clip_quantization_catches_boundary_clips() {
    let mut spec = test_spec(VenueKind::TradeXyz, "xyz:TEST");
    spec.step_size = dec("0.1");
    spec.min_order_size = dec("0.1");
    spec.min_order_notional_usd = 10.0;
    // $10.05 @ $100 with 0 bp slip -> q = 0.1 -> $10.00 (OK); with 8 bp slip -> ref=100.08 -> q=0 (FAIL)!
    assert!(
        startup::check_slot_clip_quantization_with_slippage(10.05, 100.0, 100.0, 0.0, &spec, &spec)
            .is_none()
    );
    assert!(
        startup::check_slot_clip_quantization_with_slippage(10.05, 100.0, 100.0, 8.0, &spec, &spec)
            .is_some()
    );
}
