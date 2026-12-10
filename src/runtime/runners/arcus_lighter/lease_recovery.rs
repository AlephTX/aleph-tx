use super::venues::{
    ArcusLighterHandles, ArcusLighterRefreshSnapshot, fetch_live_refresh_snapshot,
};
use crate::daily_loss::DailyLossGuard;
use crate::exchanges::arcus::{
    Account as ArcusAccount, ArcusTrading, CancelLease, CancelLeasePolicy, HistoryWindow,
    Order as ArcusOrder,
};
use crate::exchanges::lighter::trading::LighterTrading;
use crate::order_budget::looks_like_rate_limit_error;
use crate::order_tracker::OrderTracker;
use crate::runtime::runners::entropy_lighter::live_exec::flat_tol_for_step;
use crate::runtime::runners::entropy_lighter::owned_positions::OwnedPositions;
use crate::runtime::runners::entropy_lighter::reconcile_watermark::{
    RefreshDecision, VenuePositionWatermarkGuard,
};
use crate::strategy::sequential_basis::{
    EntropyLighterConfig, SequentialBasisEngine, SequentialLeg,
};
use aleph_domain::Clock;
use anyhow::{Result, anyhow, bail};
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;
use std::future::Future;
use std::pin::Pin;
use std::time::{Duration, Instant};

pub(crate) const LEASE_RECOVERY_BACKOFF_NS: u64 = 5_000_000_000;
pub(crate) const MAX_CONSECUTIVE_LEASE_RECOVERY_ERRORS: u32 = 5;
const LEASE_OPEN_ORDERS_VERIFY_POLLS: usize = 5;
const LEASE_OPEN_ORDERS_VERIFY_STEP: Duration = Duration::from_millis(200);

/// Client-side `market_id` filter matching [`super::preflight`], guarding against
/// any server returning sibling-market orders alongside `open_orders_scoped`.
pub(crate) fn count_arcus_open_orders_for_market(
    open_orders: &[ArcusOrder],
    market_id: u16,
) -> usize {
    open_orders
        .iter()
        .filter(|o| o.market_id == market_id)
        .count()
}

pub(crate) struct LeaseRecoveryState {
    consec_errors: u32,
    last_err_mono_ns: Option<u64>,
}

impl LeaseRecoveryState {
    pub(crate) fn new() -> Self {
        Self {
            consec_errors: 0,
            last_err_mono_ns: None,
        }
    }

    pub(crate) fn should_attempt(&self, mono_now: u64) -> bool {
        self.last_err_mono_ns
            .is_none_or(|t| mono_now.saturating_sub(t) >= LEASE_RECOVERY_BACKOFF_NS)
    }

    pub(crate) fn record_success(&mut self) {
        self.consec_errors = 0;
        self.last_err_mono_ns = None;
    }

    /// Returns `true` when consecutive recovery failures reach the bail threshold.
    pub(crate) fn record_failure(&mut self, mono_now: u64) -> bool {
        self.consec_errors = self.consec_errors.saturating_add(1);
        self.last_err_mono_ns = Some(mono_now);
        self.consec_errors >= MAX_CONSECUTIVE_LEASE_RECOVERY_ERRORS
    }

    pub(crate) fn consec_errors(&self) -> u32 {
        self.consec_errors
    }

    pub(crate) fn commit_recovered(
        &mut self,
        lease: &mut CancelLease,
        sync: &mut LeaseSyncState<'_>,
        fresh: CancelLease,
    ) {
        *lease = fresh;
        self.record_success();
        *sync.refresh_entry_ok = true;
        *sync.last_refresh_err_mono_ns = None;
        *sync.consec_refresh_errs = 0;
        tracing::info!("Arcus cancel lease recovered and re-armed");
    }

    pub(crate) async fn maintain(
        &mut self,
        lease: &mut CancelLease,
        ctx: &mut super::live_exec::LiveExecCtx<'_>,
        arc_trading: &ArcusTrading,
        sync: &mut LeaseSyncState<'_>,
        mono_now: u64,
    ) -> Result<()> {
        if lease.needs_renewal(Instant::now())
            && let Err(err) = arc_trading.renew_cancel_lease(lease).await
        {
            let msg = format!("{err:#}");
            if looks_like_rate_limit_error(&msg) {
                let _ = ctx.engine.budget_mut().record_rate_limit(
                    SequentialLeg::Entropy,
                    ctx.clock.now_unix_ms(),
                    None,
                );
                self.last_err_mono_ns = Some(mono_now);
            }
            tracing::warn!(error = %err, "Arcus cancel lease renewal failed; triggering recovery");
        }
        if lease.requires_reconciliation(Instant::now()) && self.should_attempt(mono_now) {
            let now_ms = ctx.clock.now_unix_ms();
            match recover_arcus_cancel_lease(
                ctx,
                arc_trading,
                now_ms,
                sync.last_arc_seq,
                sync.last_arc_eq,
                *sync.last_lt_eq,
            )
            .await
            {
                LeaseRecoveryOutcome::Recovered { lease: fresh, snap } => {
                    super::live_exec::check_synced_daily_loss(
                        ctx,
                        sync.cfg,
                        snap.arc_equity_usd,
                        snap.lt_equity_usd,
                        snap.lt_equity_fresh,
                        sync.daily_loss,
                        sync.last_lt_eq,
                        sync.last_synced_arc_eq,
                        sync.last_lt_confirm_mono_ns,
                        now_ms,
                        mono_now,
                    )
                    .await?;
                    self.commit_recovered(lease, sync, *fresh);
                }
                LeaseRecoveryOutcome::RetryableError(err) => {
                    if looks_like_rate_limit_error(&format!("{err:#}")) {
                        let _ = ctx.engine.budget_mut().record_rate_limit(
                            SequentialLeg::Entropy,
                            ctx.clock.now_unix_ms(),
                            None,
                        );
                    }
                    tracing::warn!(error = %err, "Arcus cancel lease recovery failed; backing off");
                    if self.record_failure(mono_now) {
                        bail!(
                            "Arcus cancel lease recovery failed {} consecutive times: {err:#}",
                            self.consec_errors()
                        );
                    }
                }
                LeaseRecoveryOutcome::Fatal(err) => return Err(err),
            }
        }
        Ok(())
    }
}

pub(crate) struct LeaseSyncState<'a> {
    pub(crate) cfg: &'a EntropyLighterConfig,
    pub(crate) daily_loss: &'a mut DailyLossGuard,
    pub(crate) refresh_entry_ok: &'a mut bool,
    pub(crate) last_refresh_err_mono_ns: &'a mut Option<u64>,
    pub(crate) consec_refresh_errs: &'a mut u32,
    pub(crate) last_arc_seq: &'a mut u64,
    pub(crate) last_arc_eq: &'a mut f64,
    pub(crate) last_lt_eq: &'a mut f64,
    pub(crate) last_synced_arc_eq: &'a mut f64,
    pub(crate) last_lt_confirm_mono_ns: &'a mut u64,
}

pub(crate) enum LeaseRecoveryOutcome {
    Recovered {
        lease: Box<CancelLease>,
        snap: ArcusLighterRefreshSnapshot,
    },
    RetryableError(anyhow::Error),
    Fatal(anyhow::Error),
}

pub(crate) trait ArcusLeaseRecoveryOps: Send + Sync {
    fn cancel_all_market(&self) -> Pin<Box<dyn Future<Output = Result<()>> + Send + '_>>;
    fn open_orders_market(
        &self,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<ArcusOrder>>> + Send + '_>>;
    fn fetch_refresh_snapshot(
        &self,
        now_ms: u64,
        last_lt_eq: f64,
    ) -> Pin<Box<dyn Future<Output = Result<ArcusLighterRefreshSnapshot>> + Send + '_>>;
    fn renew_cancel_lease<'a>(
        &'a self,
        lease: &'a mut CancelLease,
    ) -> Pin<Box<dyn Future<Output = Result<()>> + Send + 'a>>;
}

pub(crate) struct LiveArcusLeaseRecoveryOps<'a> {
    handles: &'a ArcusLighterHandles,
    lighter_trading: &'a LighterTrading,
    arc_trading: &'a ArcusTrading,
}

impl ArcusLeaseRecoveryOps for LiveArcusLeaseRecoveryOps<'_> {
    fn cancel_all_market(&self) -> Pin<Box<dyn Future<Output = Result<()>> + Send + '_>> {
        Box::pin(async move {
            self.arc_trading
                .cancel_all_acknowledged(Some(self.handles.arc_market.market_id))
                .await?;
            Ok(())
        })
    }

    fn open_orders_market(
        &self,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<ArcusOrder>>> + Send + '_>> {
        Box::pin(async move {
            let win = HistoryWindow {
                limit: Some(500),
                ..HistoryWindow::default()
            };
            self.handles
                .arc_info
                .open_orders_scoped(
                    &self.handles.arc_account,
                    &win,
                    Some(self.handles.arc_market.market_id),
                )
                .await
        })
    }

    fn fetch_refresh_snapshot(
        &self,
        now_ms: u64,
        last_lt_eq: f64,
    ) -> Pin<Box<dyn Future<Output = Result<ArcusLighterRefreshSnapshot>> + Send + '_>> {
        Box::pin(async move {
            fetch_live_refresh_snapshot(
                self.handles,
                self.lighter_trading,
                now_ms,
                last_lt_eq,
                false,
            )
            .await
        })
    }

    fn renew_cancel_lease<'a>(
        &'a self,
        lease: &'a mut CancelLease,
    ) -> Pin<Box<dyn Future<Output = Result<()>> + Send + 'a>> {
        Box::pin(async move { self.arc_trading.renew_cancel_lease(lease).await })
    }
}

pub(crate) struct LeaseRecoveryRuntime<'a> {
    pub(crate) account: &'a ArcusAccount,
    pub(crate) market_id: u16,
    pub(crate) e_step: Decimal,
    pub(crate) l_step: Decimal,
    pub(crate) engine: &'a mut SequentialBasisEngine,
    pub(crate) owned: &'a OwnedPositions,
    pub(crate) watermark_guard: &'a mut VenuePositionWatermarkGuard,
    pub(crate) lighter_tracker: &'a OrderTracker,
    pub(crate) active_reservations_empty: bool,
    pub(crate) now_ms: u64,
    pub(crate) last_arc_seq: &'a mut u64,
    pub(crate) last_arc_eq: &'a mut f64,
    pub(crate) last_lt_eq: f64,
}

pub(crate) async fn recover_arcus_cancel_lease(
    ctx: &mut super::live_exec::LiveExecCtx<'_>,
    arc_trading: &ArcusTrading,
    now_ms: u64,
    last_arc_seq: &mut u64,
    last_arc_eq: &mut f64,
    last_lt_eq: f64,
) -> LeaseRecoveryOutcome {
    let ops = LiveArcusLeaseRecoveryOps {
        handles: ctx.handles,
        lighter_trading: ctx.lighter_trading,
        arc_trading,
    };
    let active_reservations_empty = ctx.active_reservations.is_empty();
    let rt = LeaseRecoveryRuntime {
        account: &ctx.handles.arc_account,
        market_id: ctx.handles.arc_market.market_id,
        e_step: ctx.handles.constraints.entropy_step_size(),
        l_step: ctx.handles.constraints.lighter_step_size(),
        engine: ctx.engine,
        owned: &ctx.owned,
        watermark_guard: ctx.watermark_guard,
        lighter_tracker: &ctx.handles.lighter_tracker,
        active_reservations_empty,
        now_ms,
        last_arc_seq,
        last_arc_eq,
        last_lt_eq,
    };
    recover_arcus_cancel_lease_with_ops(&ops, rt, LEASE_OPEN_ORDERS_VERIFY_STEP).await
}

pub(crate) async fn recover_arcus_cancel_lease_with_ops(
    ops: &dyn ArcusLeaseRecoveryOps,
    rt: LeaseRecoveryRuntime<'_>,
    poll_step: Duration,
) -> LeaseRecoveryOutcome {
    if !rt.active_reservations_empty {
        return LeaseRecoveryOutcome::Fatal(anyhow!(
            "cannot recover Arcus cancel lease while exposure reservations remain active"
        ));
    }
    if let Err(err) = ops.cancel_all_market().await {
        return LeaseRecoveryOutcome::RetryableError(
            err.context("Arcus cancel_all_acknowledged failed during CancelLease recovery"),
        );
    }

    let mut cleared = false;
    let mut last_open_count = 0_usize;
    for attempt in 0..LEASE_OPEN_ORDERS_VERIFY_POLLS {
        match ops.open_orders_market().await {
            Ok(open) => {
                let cnt = count_arcus_open_orders_for_market(&open, rt.market_id);
                last_open_count = cnt;
                if cnt == 0 {
                    cleared = true;
                    break;
                }
            }
            Err(err) if attempt + 1 >= LEASE_OPEN_ORDERS_VERIFY_POLLS => {
                return LeaseRecoveryOutcome::RetryableError(
                    err.context("Arcus open_orders_scoped failed during CancelLease recovery"),
                );
            }
            Err(_) => {}
        }
        if attempt + 1 < LEASE_OPEN_ORDERS_VERIFY_POLLS {
            tokio::time::sleep(poll_step).await;
        }
    }
    if !cleared {
        return LeaseRecoveryOutcome::RetryableError(anyhow!(
            "Arcus still has {last_open_count} open order(s) on market {} after {LEASE_OPEN_ORDERS_VERIFY_POLLS} verification polls",
            rt.market_id
        ));
    }

    let snap = match ops.fetch_refresh_snapshot(rt.now_ms, rt.last_lt_eq).await {
        Ok(s) => s,
        Err(err) => {
            return LeaseRecoveryOutcome::RetryableError(
                err.context("position snapshot fetch failed during CancelLease recovery"),
            );
        }
    };
    if snap.arc_sequence_number < *rt.last_arc_seq {
        return LeaseRecoveryOutcome::RetryableError(anyhow!(
            "regressed Arcus account sequence during CancelLease recovery ({} < {})",
            snap.arc_sequence_number,
            *rt.last_arc_seq
        ));
    }
    match rt.watermark_guard.accept_refresh_with_positions(
        rt.now_ms,
        Some(snap.inv_arc),
        snap.lt_pos.transaction_time,
        false,
    ) {
        RefreshDecision::Accept { .. } => {}
        rejected => {
            return LeaseRecoveryOutcome::RetryableError(anyhow!(
                "stale/unverified position snapshot during CancelLease recovery: {rejected:?}"
            ));
        }
    }

    let e_tol = flat_tol_for_step(rt.e_step);
    let l_tol = flat_tol_for_step(rt.l_step);
    if !rt
        .owned
        .matches_account(snap.inv_arc, snap.lt_pos.position, e_tol, l_tol)
    {
        return LeaseRecoveryOutcome::Fatal(anyhow!(
            "venue net position differs from confirmed owned inventory during CancelLease recovery (arcus={}, lighter={})",
            snap.inv_arc,
            snap.lt_pos.position
        ));
    }

    *rt.last_arc_seq = snap.arc_sequence_number;
    *rt.last_arc_eq = snap.arc_equity_usd;
    rt.lighter_tracker
        .force_sync_position(snap.lt_pos.position.to_f64().unwrap_or(0.0));
    rt.engine.reconcile_positions(
        snap.inv_arc,
        snap.lt_pos.position,
        rt.now_ms,
        rt.now_ms,
        rt.now_ms,
    );

    let mut fresh = match CancelLease::new(
        rt.account.clone(),
        Some(rt.market_id),
        CancelLeasePolicy::from_secs(120, 30, 20),
    ) {
        Ok(l) => l,
        Err(err) => return LeaseRecoveryOutcome::Fatal(err),
    };
    if let Err(err) = ops.renew_cancel_lease(&mut fresh).await {
        return LeaseRecoveryOutcome::RetryableError(
            err.context("fresh CancelLease renewal failed during recovery"),
        );
    }
    LeaseRecoveryOutcome::Recovered {
        lease: Box::new(fresh),
        snap,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::exchanges::arcus::{ScheduledCancelReceipt, Side as ArcusSide};
    use crate::exchanges::lighter::trading::PositionEvidence;
    use crate::runtime::runners::arcus_lighter::preflight::build_arcus_lighter_constraints;
    use crate::strategy::sequential_basis::{EntropyLighterConfig, SequentialLeg};
    use std::str::FromStr;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Instant;

    fn dec(s: &str) -> Decimal {
        Decimal::from_str(s).unwrap()
    }

    fn test_order(order_id: &str, market_id: u16) -> ArcusOrder {
        ArcusOrder {
            order_id: order_id.to_owned(),
            client_id: Some("c1".to_owned()),
            market_id,
            side: ArcusSide::Buy,
            status: "OPEN".to_owned(),
            price: dec("100.0"),
            original_size: dec("0.2"),
            remaining_size: dec("0.2"),
            created_at: None,
            updated_at: 1_700_000_000_000_000,
        }
    }

    struct FakeLeaseOps {
        cancel_calls: AtomicUsize,
        open_calls: AtomicUsize,
        sibling_market_orders_only: bool,
        inv_arc: Decimal,
        inv_lt: Decimal,
        fail_renew: bool,
    }

    impl ArcusLeaseRecoveryOps for FakeLeaseOps {
        fn cancel_all_market(&self) -> Pin<Box<dyn Future<Output = Result<()>> + Send + '_>> {
            Box::pin(async move {
                self.cancel_calls.fetch_add(1, Ordering::AcqRel);
                Ok(())
            })
        }

        fn open_orders_market(
            &self,
        ) -> Pin<Box<dyn Future<Output = Result<Vec<ArcusOrder>>> + Send + '_>> {
            Box::pin(async move {
                self.open_calls.fetch_add(1, Ordering::AcqRel);
                if self.sibling_market_orders_only {
                    Ok(vec![test_order("sib-1", 99)])
                } else {
                    Ok(Vec::new())
                }
            })
        }

        fn fetch_refresh_snapshot(
            &self,
            _now_ms: u64,
            last_lt_eq: f64,
        ) -> Pin<Box<dyn Future<Output = Result<ArcusLighterRefreshSnapshot>> + Send + '_>>
        {
            Box::pin(async move {
                Ok(ArcusLighterRefreshSnapshot {
                    inv_arc: self.inv_arc,
                    arc_equity_usd: 99.5,
                    arc_sequence_number: 42,
                    lt_pos: PositionEvidence {
                        account_index: 1,
                        market_id: 164,
                        position: self.inv_lt,
                        transaction_time: Some(1_700_000_001_000_000),
                        requested_at: Instant::now(),
                        received_at: Instant::now(),
                    },
                    lt_equity_usd: last_lt_eq,
                    lt_equity_fresh: false,
                })
            })
        }

        fn renew_cancel_lease<'a>(
            &'a self,
            lease: &'a mut CancelLease,
        ) -> Pin<Box<dyn Future<Output = Result<()>> + Send + 'a>> {
            Box::pin(async move {
                if self.fail_renew {
                    lease.invalidate();
                    anyhow::bail!("simulated 503 renewal failure");
                }
                let wall_ns = 1_700_000_000_000_000_000_u64;
                let now = Instant::now();
                let req = lease.begin_renewal(wall_ns, now)?;
                let receipt: ScheduledCancelReceipt = serde_json::from_value(serde_json::json!({
                    "address": lease.account().address(),
                    "accountIndex": lease.account().index(),
                    "marketId": req.market_id(),
                    "time": req.deadline_us(),
                    "status": "scheduled"
                }))?;
                lease.confirm_renewal(&receipt, wall_ns, now)
            })
        }
    }

    fn test_engine() -> SequentialBasisEngine {
        let mut cfg = EntropyLighterConfig {
            hl_dex: "arcus".to_owned(),
            hl_coin: "MU-USD".to_owned(),
            lighter_market_id: 164,
            lighter_symbol: "MU".to_owned(),
            entry_bp: 3.0,
            exit_bp: 0.0,
            entropy_maker_fee_bps: Some(0.0),
            entropy_entry_fee_bps: 1.12,
            entropy_exit_fee_bps: 1.12,
            ..EntropyLighterConfig::default()
        };
        static QUOTA_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let qseq = QUOTA_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        cfg.lighter_budget.shared_quota_dir = Some(std::env::temp_dir().join(format!(
            "alephtx_arcus_lease_test_quota_{}_{qseq}",
            std::process::id()
        )));
        let mkt = serde_json::from_value(serde_json::json!({
            "marketId": 88,
            "marketDisplayName": "MU-USD",
            "status": "ONLINE",
            "type": "PERPETUAL",
            "baseAsset": "MU",
            "quoteAsset": "USD",
            "tickSize": "0.01",
            "stepSize": "0.01",
            "minOrderSize": "0.01",
            "maxOrderSize": "1000",
            "minOrderNotional": "10",
            "tickTiers": []
        }))
        .unwrap();
        let c = build_arcus_lighter_constraints(&mkt, 3, 2).unwrap();
        SequentialBasisEngine::new(cfg, c, 88, 1).unwrap()
    }

    #[tokio::test]
    async fn faulted_cancel_lease_recovers_with_matching_owned_inventory_and_ignores_sibling_orders()
     {
        let acct = ArcusAccount::new("0x1111111111111111111111111111111111111111", 0).unwrap();
        let mut old_lease = CancelLease::new(
            acct.clone(),
            Some(88),
            CancelLeasePolicy::from_secs(120, 30, 20),
        )
        .unwrap();
        old_lease.invalidate();
        assert!(old_lease.is_faulted());
        assert!(old_lease.requires_reconciliation(Instant::now()));

        let mut owned = OwnedPositions::default();
        owned.record(SequentialLeg::Entropy, true, dec("0.05"));
        owned.record(SequentialLeg::Lighter, false, dec("0.05"));

        let mut engine = test_engine();
        let mut wg = VenuePositionWatermarkGuard::seeded(1_700_000_000_000, 0)
            .with_entropy_lot_size(dec("0.01"));
        let tracker = OrderTracker::new();
        let mut seq = 10_u64;
        let mut eq = 100.0_f64;

        let ops = FakeLeaseOps {
            cancel_calls: AtomicUsize::new(0),
            open_calls: AtomicUsize::new(0),
            sibling_market_orders_only: true,
            inv_arc: dec("0.05"),
            inv_lt: dec("-0.05"),
            fail_renew: false,
        };
        let res = recover_arcus_cancel_lease_with_ops(
            &ops,
            LeaseRecoveryRuntime {
                account: &acct,
                market_id: 88,
                e_step: dec("0.01"),
                l_step: dec("0.001"),
                engine: &mut engine,
                owned: &owned,
                watermark_guard: &mut wg,
                lighter_tracker: &tracker,
                active_reservations_empty: true,
                now_ms: 1_700_000_002_000,
                last_arc_seq: &mut seq,
                last_arc_eq: &mut eq,
                last_lt_eq: 50.0,
            },
            Duration::from_millis(1),
        )
        .await;

        let (fresh, snap) = match res {
            LeaseRecoveryOutcome::Recovered { lease, snap } => (*lease, snap),
            LeaseRecoveryOutcome::RetryableError(e) | LeaseRecoveryOutcome::Fatal(e) => {
                panic!("expected clean recovery, got error: {e:#}");
            }
        };
        assert!((snap.arc_equity_usd - 99.5).abs() < 1e-9);
        assert_eq!(snap.arc_sequence_number, 42);
        assert!(!fresh.is_faulted());
        assert!(!fresh.requires_reconciliation(Instant::now()));
        assert!(fresh.allows_new_exposure(Instant::now()));
        assert_eq!(ops.cancel_calls.load(Ordering::Acquire), 1);
        assert_eq!(ops.open_calls.load(Ordering::Acquire), 1);
        assert_eq!(seq, 42);
        assert_eq!(engine.inv_entropy(), dec("0.05"));
        assert_eq!(engine.inv_lighter(), dec("-0.05"));
    }

    #[tokio::test]
    async fn lease_recovery_fails_closed_on_unowned_drift_or_active_reservations() {
        let acct = ArcusAccount::new("0x1111111111111111111111111111111111111111", 0).unwrap();
        let owned = OwnedPositions::default();
        let mut engine = test_engine();
        let mut wg = VenuePositionWatermarkGuard::seeded(1_700_000_000_000, 0)
            .with_entropy_lot_size(dec("0.01"));
        let tracker = OrderTracker::new();
        let mut seq = 10_u64;
        let mut eq = 100.0_f64;

        let ops = FakeLeaseOps {
            cancel_calls: AtomicUsize::new(0),
            open_calls: AtomicUsize::new(0),
            sibling_market_orders_only: false,
            inv_arc: dec("0.10"),
            inv_lt: dec("0"),
            fail_renew: false,
        };
        let drift = recover_arcus_cancel_lease_with_ops(
            &ops,
            LeaseRecoveryRuntime {
                account: &acct,
                market_id: 88,
                e_step: dec("0.01"),
                l_step: dec("0.001"),
                engine: &mut engine,
                owned: &owned,
                watermark_guard: &mut wg,
                lighter_tracker: &tracker,
                active_reservations_empty: true,
                now_ms: 1_700_000_002_000,
                last_arc_seq: &mut seq,
                last_arc_eq: &mut eq,
                last_lt_eq: 50.0,
            },
            Duration::from_millis(1),
        )
        .await;
        assert!(matches!(drift, LeaseRecoveryOutcome::Fatal(_)));

        let active_res = recover_arcus_cancel_lease_with_ops(
            &ops,
            LeaseRecoveryRuntime {
                account: &acct,
                market_id: 88,
                e_step: dec("0.01"),
                l_step: dec("0.001"),
                engine: &mut engine,
                owned: &owned,
                watermark_guard: &mut wg,
                lighter_tracker: &tracker,
                active_reservations_empty: false,
                now_ms: 1_700_000_002_000,
                last_arc_seq: &mut seq,
                last_arc_eq: &mut eq,
                last_lt_eq: 50.0,
            },
            Duration::from_millis(1),
        )
        .await;
        assert!(matches!(active_res, LeaseRecoveryOutcome::Fatal(_)));
    }

    #[test]
    fn lease_recovery_state_enforces_backoff_and_consecutive_failure_cap() {
        let mut st = LeaseRecoveryState::new();
        assert!(st.should_attempt(1_000_000_000));
        for i in 1..MAX_CONSECUTIVE_LEASE_RECOVERY_ERRORS {
            let t = u64::from(i) * LEASE_RECOVERY_BACKOFF_NS;
            assert!(!st.record_failure(t));
            assert!(!st.should_attempt(t + LEASE_RECOVERY_BACKOFF_NS - 1));
            assert!(st.should_attempt(t + LEASE_RECOVERY_BACKOFF_NS));
        }
        assert!(st.record_failure(100 * LEASE_RECOVERY_BACKOFF_NS));
        st.record_success();
        assert_eq!(st.consec_errors(), 0);
        assert!(st.should_attempt(100 * LEASE_RECOVERY_BACKOFF_NS + 1));
    }

    #[test]
    fn count_arcus_open_orders_for_market_filters_sibling_markets() {
        let orders = vec![
            test_order("o1", 88),
            test_order("o2", 15),
            test_order("o3", 88),
        ];
        assert_eq!(count_arcus_open_orders_for_market(&orders, 88), 2);
        assert_eq!(count_arcus_open_orders_for_market(&orders, 16), 0);
    }

    #[test]
    fn commit_recovered_clears_refresh_backoff_and_rearms_lease() {
        let acct = ArcusAccount::new("0x1111111111111111111111111111111111111111", 0).unwrap();
        let policy = CancelLeasePolicy::from_secs(120, 30, 20);
        let mut lease = CancelLease::new(acct.clone(), Some(88), policy).unwrap();
        lease.invalidate();
        let fresh = CancelLease::new(acct, Some(88), policy).unwrap();
        let (cfg, day) = (
            EntropyLighterConfig::default(),
            crate::daily_loss::utc_day_now(),
        );
        let mut dl = DailyLossGuard::open(None, cfg.daily_loss_limit_pct, 150.0, day).unwrap();
        let mut recovery = LeaseRecoveryState::new();
        assert!(!recovery.record_failure(1_000));
        let (mut ok, mut err_t, mut errs, mut seq, mut a_eq, mut l_eq, mut s_eq, mut c_ns) = (
            false,
            Some(500),
            3_u32,
            10_u64,
            100.0_f64,
            50.0_f64,
            100.0_f64,
            0_u64,
        );
        let mut sync = LeaseSyncState {
            cfg: &cfg,
            daily_loss: &mut dl,
            refresh_entry_ok: &mut ok,
            last_refresh_err_mono_ns: &mut err_t,
            consec_refresh_errs: &mut errs,
            last_arc_seq: &mut seq,
            last_arc_eq: &mut a_eq,
            last_lt_eq: &mut l_eq,
            last_synced_arc_eq: &mut s_eq,
            last_lt_confirm_mono_ns: &mut c_ns,
        };
        // Breached daily loss must fail closed before commit_recovered re-arms the lease.
        assert!(sync.daily_loss.check(120.0, day).is_err());
        assert!(lease.is_faulted() && !*sync.refresh_entry_ok);
        assert_eq!(*sync.last_refresh_err_mono_ns, Some(500));

        *sync.daily_loss =
            DailyLossGuard::open(None, cfg.daily_loss_limit_pct, 150.0, day).unwrap();
        sync.daily_loss.check(149.5, day).unwrap();
        recovery.commit_recovered(&mut lease, &mut sync, fresh);
        assert!(!lease.is_faulted() && ok);
        assert_eq!((err_t, errs, recovery.consec_errors()), (None, 0, 0));
    }
}
