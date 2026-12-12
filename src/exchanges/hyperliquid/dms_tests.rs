use super::*;
use parking_lot::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

struct MockHlScheduleClient {
    calls: Mutex<Vec<Option<u64>>>,
    fail_next: AtomicBool,
}

impl MockHlScheduleClient {
    fn new() -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
            fail_next: AtomicBool::new(false),
        }
    }

    fn calls(&self) -> Vec<Option<u64>> {
        self.calls.lock().clone()
    }
}

#[async_trait]
impl HlScheduleCancelClient for MockHlScheduleClient {
    async fn schedule_cancel(&self, time_ms: Option<u64>) -> Result<()> {
        self.calls.lock().push(time_ms);
        if self.fail_next.swap(false, Ordering::AcqRel) {
            bail!("synthetic scheduleCancel RPC failure");
        }
        Ok(())
    }
}

#[test]
fn lead_time_floor_rejects_below_5000ms_and_clamps_safely() {
    assert!(validate_hl_lead_time_ms(0).is_err());
    assert!(validate_hl_lead_time_ms(4_999).is_err());
    assert_eq!(validate_hl_lead_time_ms(5_000).unwrap(), 5_000);
    assert_eq!(clamp_hl_lead_time_ms(1_500), MIN_HL_SCHEDULE_CANCEL_LEAD_MS);
    assert_eq!(clamp_hl_lead_time_ms(30_000), 30_000);

    let bad_cfg = HlCancelLeaseConfig {
        track_id: "hl-bad".into(),
        account_index: 0,
        policy: CancelLeasePolicy {
            lifetime: Duration::from_millis(4_000),
            refresh_after: Duration::from_millis(1_000),
            stop_before_expiry: Duration::from_millis(1_000),
            max_clock_step: Duration::from_millis(250),
        },
        max_daily_fires: HL_MAX_FIRES_PER_UTC_DAY,
    };
    assert!(HlCancelLeaseSupervisor::new(bad_cfg, 20_500).is_err());

    let too_many_fires = HlCancelLeaseConfig {
        max_daily_fires: HL_MAX_FIRES_PER_UTC_DAY + 1,
        ..HlCancelLeaseConfig::high_safety("hl-cap", 0)
    };
    assert!(HlCancelLeaseSupervisor::new(too_many_fires, 20_500).is_err());
}

#[tokio::test]
async fn arm_renew_rpc_failure_and_strict_clean_flat_disarm_guard() {
    let client = MockHlScheduleClient::new();
    let day = 20_500;
    let t0 = Instant::now();
    let wall0 = 1_770_000_000_000_u64;

    let mut sup =
        HlCancelLeaseSupervisor::new(HlCancelLeaseConfig::high_safety("hl-main", 0), day).unwrap();
    assert!(!sup.allows_new_exposure(t0, day));

    let d1 = sup.arm_or_renew(&client, wall0, t0, day).await.unwrap();
    assert_eq!(d1, wall0 + 30_000);
    assert!(sup.allows_new_exposure(t0 + Duration::from_secs(1), day));

    // Renewal advances deadline monotonically.
    let t1 = t0 + Duration::from_secs(10);
    let d2 = sup
        .arm_or_renew(&client, wall0 + 10_000, t1, day)
        .await
        .unwrap();
    assert_eq!(d2, wall0 + 40_000);

    // Stronger invariant: MUST refuse to call schedule_cancel(None) when !clean_flat_verified.
    let before_calls = client.calls().len();
    assert!(
        sup.disarm_after_clean_shutdown(&client, false)
            .await
            .is_err()
    );
    assert_eq!(
        client.calls().len(),
        before_calls,
        "exchange-side scheduleCancel(None) must NOT be called when !clean_flat_verified"
    );
    assert_eq!(sup.status(t1, day), DmsTrackStatus::Armed);

    // Verified clean flat shutdown calls schedule_cancel(None) and cleanly disarms.
    sup.disarm_after_clean_shutdown(&client, true)
        .await
        .unwrap();
    assert_eq!(client.calls().last().copied(), Some(None));
    assert_eq!(sup.status(t1, day), DmsTrackStatus::CleanlyDisarmed);
    assert!(!sup.allows_new_exposure(t1, day));

    // RPC failure during renewal fails closed until reconciled.
    let mut sup2 =
        HlCancelLeaseSupervisor::new(HlCancelLeaseConfig::high_safety("hl-err", 1), day).unwrap();
    client.fail_next.store(true, Ordering::Release);
    assert!(sup2.arm_or_renew(&client, wall0, t0, day).await.is_err());
    assert_eq!(sup2.status(t0, day), DmsTrackStatus::RequiresReconciliation);
    assert!(!sup2.allows_new_exposure(t0, day));
}

#[tokio::test]
async fn daily_fire_limit_enforces_10_per_utc_day_and_rolls_over() {
    let client = MockHlScheduleClient::new();
    let day = 20_500;
    let t0 = Instant::now();
    let wall0 = 1_770_000_000_000_u64;

    let mut sup =
        HlCancelLeaseSupervisor::new(HlCancelLeaseConfig::high_safety("hl-fire", 0), day).unwrap();
    for fire_idx in 1..=HL_MAX_FIRES_PER_UTC_DAY {
        assert_eq!(sup.record_dms_fire(day).unwrap(), fire_idx);
        assert_eq!(
            sup.remaining_daily_fires(day),
            HL_MAX_FIRES_PER_UTC_DAY - fire_idx
        );
    }
    assert_eq!(sup.status(t0, day), DmsTrackStatus::DailyFireLimitReached);
    sup.mark_reconciled().unwrap();

    // Exhausted on the same UTC day: renewal MUST fail closed without hitting the venue.
    assert!(sup.arm_or_renew(&client, wall0, t0, day).await.is_err());
    assert!(client.calls().is_empty());

    // Next UTC day (00:00 UTC rollover): counter resets and renewal succeeds after reconciliation.
    let next_day = day + 1;
    sup.mark_reconciled().unwrap();
    assert_eq!(
        sup.remaining_daily_fires(next_day),
        HL_MAX_FIRES_PER_UTC_DAY
    );
    let d_next = sup
        .arm_or_renew(
            &client,
            wall0 + 86_400_000,
            t0 + Duration::from_secs(60),
            next_day,
        )
        .await
        .unwrap();
    assert_eq!(d_next, wall0 + 86_400_000 + 30_000);
    assert!(sup.allows_new_exposure(t0 + Duration::from_secs(61), next_day));
}

#[tokio::test]
async fn clock_rollback_fails_closed_immediately() {
    let client = MockHlScheduleClient::new();
    let day = 20_500;
    let t0 = Instant::now();
    let t1 = t0 + Duration::from_secs(10);
    let wall0 = 1_770_000_000_000_u64;

    let mut sup =
        HlCancelLeaseSupervisor::new(HlCancelLeaseConfig::high_safety("hl-clk", 0), day).unwrap();
    sup.arm_or_renew(&client, wall0 + 10_000, t1, day)
        .await
        .unwrap();
    assert!(!sup.allows_new_exposure(t0, day));
    assert!(sup.allows_new_exposure(t1 + Duration::from_millis(50), day));

    // Wall-clock rollback fails closed and invalidates the lease.
    assert!(
        sup.arm_or_renew(&client, wall0 + 5_000, t1 + Duration::from_secs(1), day)
            .await
            .is_err()
    );
    assert_eq!(sup.status(t1, day), DmsTrackStatus::RequiresReconciliation);
    assert!(!sup.allows_new_exposure(t1 + Duration::from_secs(1), day));

    // Monotonic rollback / RTT clock step also fails closed.
    sup.mark_reconciled().unwrap();
    assert!(
        sup.arm_or_renew_with_clock(
            &client,
            wall0 + 20_000,
            t1 + Duration::from_secs(2),
            day,
            || Ok((
                wall0 + 22_000, // +2000ms wall step vs 10ms mono RTT > 250ms max_clock_step
                t1 + Duration::from_secs(2) + Duration::from_millis(10),
            )),
        )
        .await
        .is_err()
    );
    assert_eq!(
        sup.status(t1 + Duration::from_secs(3), day),
        DmsTrackStatus::RequiresReconciliation
    );
}

#[tokio::test]
async fn in_flight_prior_lease_expiry_race_and_failed_disarm_invalidate_track() {
    let client = MockHlScheduleClient::new();
    let day = 20_500;
    let t0 = Instant::now();
    let wall0 = 1_770_000_000_000_u64;

    let mut sup =
        HlCancelLeaseSupervisor::new(HlCancelLeaseConfig::high_safety("hl-race", 0), day).unwrap();
    // Arm lease #1 with deadline = wall0 + 30_000ms.
    let d1 = sup.arm_or_renew(&client, wall0, t0, day).await.unwrap();
    assert_eq!(d1, wall0 + 30_000);
    assert!(sup.allows_new_exposure(t0 + Duration::from_secs(1), day));

    // Renewal #2 starts at T0 + 24_000ms, stalls 7_000ms in transit, and confirms at T0 + 31_000ms
    // (past d1 = wall0 + 30_000ms): prior lease may have already fired -> MUST fail closed.
    let sent_t = t0 + Duration::from_secs(24);
    let confirm_t = t0 + Duration::from_secs(31);
    let err = sup
        .arm_or_renew_with_clock(&client, wall0 + 24_000, sent_t, day, || {
            Ok((wall0 + 31_000, confirm_t))
        })
        .await
        .unwrap_err();
    assert!(
        err.to_string()
            .contains("may have fired during renewal RTT"),
        "unexpected error: {err}"
    );
    assert_eq!(
        sup.status(confirm_t, day),
        DmsTrackStatus::RequiresReconciliation
    );
    assert!(!sup.allows_new_exposure(confirm_t, day));

    // Reconcile, re-arm, then fail disarm RPC -> MUST invalidate track (allows_new_exposure=false).
    sup.mark_reconciled().unwrap();
    let t_rearm = confirm_t + Duration::from_secs(1);
    sup.arm_or_renew(&client, wall0 + 32_000, t_rearm, day)
        .await
        .unwrap();
    assert!(sup.allows_new_exposure(t_rearm + Duration::from_millis(50), day));

    client.fail_next.store(true, Ordering::Release);
    assert!(
        sup.disarm_after_clean_shutdown(&client, true)
            .await
            .is_err()
    );
    assert_eq!(
        sup.status(t_rearm + Duration::from_millis(50), day),
        DmsTrackStatus::RequiresReconciliation
    );
    assert!(!sup.allows_new_exposure(t_rearm + Duration::from_millis(50), day));

    // Overflow on wall_ms also invalidates the track cleanly.
    sup.mark_reconciled().unwrap();
    let t_ovf = t_rearm + Duration::from_secs(2);
    sup.arm_or_renew(&client, wall0 + 40_000, t_ovf, day)
        .await
        .unwrap();
    assert!(
        sup.arm_or_renew(&client, u64::MAX, t_ovf + Duration::from_secs(1), day)
            .await
            .is_err()
    );
    assert!(!sup.allows_new_exposure(t_ovf + Duration::from_secs(1), day));
}
