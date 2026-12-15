use super::*;
use crate::strategy::pair_basis::FxQuote;
use std::sync::atomic::{AtomicUsize, Ordering};

type MockBookState = Arc<Mutex<(Decimal, Decimal, Decimal, f64)>>;

#[derive(Clone)]
struct Reconcile429Port {
    inner: MockPort,
    account_calls: Arc<AtomicUsize>,
    fail_on_call: usize,
    unlock_other: Option<MockBookState>,
}

#[async_trait]
impl VenuePort for Reconcile429Port {
    fn spec(&self) -> &VenueMarketSpec {
        self.inner.spec()
    }
    async fn fetch_book(&self, now_ms: u64) -> Result<NormalizedLegBook> {
        self.inner.fetch_book(now_ms).await
    }
    async fn fetch_account(&self, now_ms: u64) -> Result<VenueAccountState> {
        let call = self.account_calls.fetch_add(1, Ordering::SeqCst) + 1;
        if call == self.fail_on_call {
            if let Some(other) = &self.unlock_other {
                let mut g = other.lock().unwrap();
                g.0 = Decimal::new(10030, 2);
                g.1 = Decimal::new(10032, 2);
            }
            anyhow::bail!("HTTP status client error (429 Too Many Requests)");
        }
        self.inner.fetch_account(now_ms).await
    }
    async fn submit_order(&self, req: &VenueOrderReq) -> Result<VenueOrderResult> {
        self.inner.submit_order(req).await
    }
    async fn cancel_all(&self) -> Result<usize> {
        self.inner.cancel_all().await
    }
}

#[test]
fn reconcile_error_chain_preserves_429_and_avoids_pair_id_venue_cross_cooldown() {
    let wrapped = anyhow::anyhow!("HTTP status client error (429 Too Many Requests)")
        .context("failed to query hedge venue account");
    let detail = format!("{wrapped:#}");
    assert!(telemetry::looks_like_rate_limit(&detail));

    let mut tele = telemetry::PortfolioTelemetry::from_env("iso_test", 1_000);
    let bo = tele.record_pair_error("arcus", "trade_xyz", &detail, 1_000);
    assert_eq!(bo, 2_000, "wrapped 429 must trigger 2s rate-limit backoff");
    assert!(tele.venue_in_cooldown("trade_xyz", 1_500));
    assert!(
        !tele.venue_in_cooldown("arcus", 1_500),
        "hedge-only error must not cool primary venue even when pair_id starts with 'arcus_'"
    );
}

#[tokio::test]
async fn hedge_reconcile_429_on_arcus_prefixed_pair_id_does_not_cool_healthy_arcus_slots() {
    let mk_cfg = |pair_id: &str, pv: VenueKind, pm: &str, hv: VenueKind, hm: &str| {
        let mut c = base_cfg();
        c.dry_run = false;
        c.pair_id = pair_id.to_owned();
        c.entry_bp = 5.0;
        c.exit_bp = 50.0;
        c.clip_usd = 20.0;
        c.max_notional_usd = 20.0;
        c.max_order_usd = 20.0;
        c.max_total_notional_usd = 20.0;
        c.primary.venue = pv;
        c.primary.market = pm.to_owned();
        c.primary.settlement_currency = Some(pv.default_settlement_currency().to_owned());
        c.hedge.venue = hv;
        c.hedge.market = hm.to_owned();
        c.hedge.settlement_currency = Some(hv.default_settlement_currency().to_owned());
        c
    };

    let s0_p = Reconcile429Port {
        inner: MockPort::new(
            VenueKind::Arcus,
            "RKLB-USD",
            Decimal::new(9999, 2),
            Decimal::new(10000, 2),
        ),
        account_calls: Arc::new(AtomicUsize::new(0)),
        fail_on_call: 0,
        unlock_other: None,
    };
    let s1_p = Reconcile429Port {
        inner: MockPort::new(
            VenueKind::Arcus,
            "SOL-USD",
            Decimal::new(9999, 2),
            Decimal::new(10000, 2),
        ),
        account_calls: Arc::new(AtomicUsize::new(0)),
        fail_on_call: 0,
        unlock_other: None,
    };
    let s1_h = Reconcile429Port {
        inner: MockPort::new(
            VenueKind::Bulk,
            "SOL-USD",
            Decimal::new(9999, 2),
            Decimal::new(10000, 2),
        ),
        account_calls: Arc::new(AtomicUsize::new(0)),
        fail_on_call: 0,
        unlock_other: None,
    };
    // Hedge fails with 429 on 2nd account call (first periodic reconcile) and unlocks slot 1 edge.
    let s0_h = Reconcile429Port {
        inner: MockPort::new(
            VenueKind::TradeXyz,
            "xyz:RKLB",
            Decimal::new(9999, 2),
            Decimal::new(10000, 2),
        ),
        account_calls: Arc::new(AtomicUsize::new(0)),
        fail_on_call: 2,
        unlock_other: Some(Arc::clone(&s1_h.inner.state)),
    };

    let c0 = mk_cfg(
        "arcus_xyz_rklb",
        VenueKind::Arcus,
        "RKLB-USD",
        VenueKind::TradeXyz,
        "xyz:RKLB",
    );
    let c1 = mk_cfg(
        "arcus_bulk_sol",
        VenueKind::Arcus,
        "SOL-USD",
        VenueKind::Bulk,
        "SOL-USD",
    );

    let state_dir = std::env::temp_dir().join(format!("pb-rec429-{}", uuid::Uuid::new_v4()));
    let opts = PairBasisRunOptions {
        env_files: Vec::new(),
        state_dir: state_dir.clone(),
        confirm_live_canary: true,
        poll_ms: 5,
        reconcile_interval_ms: 1,
        max_duration_secs: Some(2),
    };
    let latch = ShutdownLatch::new();
    let latch_c = latch.clone();
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(80)).await;
        latch_c.trigger();
    });
    let rep = run_guarded_portfolio_loop_with_caps(
        "reconcile_429_iso",
        PortfolioRiskCaps {
            portfolio_max_notional_usd: 100.0,
            max_venue_margin_util: 0.70,
            max_venue_leverage: 1.5,
        },
        vec![(c0, s0_p, s0_h), (c1, s1_p, s1_h)],
        &opts,
        latch,
        |_, _, now_ms| {
            Some(FxQuote {
                primary_usd: 1.0,
                hedge_usd: 1.0,
                observed_at_ms: now_ms,
            })
        },
    )
    .await
    .unwrap();
    assert!(rep.all_clean_shutdown_verified);
    assert_eq!(rep.pairs[0].metrics.executed_entries, 0);
    assert!(
        rep.pairs[1].metrics.executed_entries >= 1,
        "healthy Arcus<->BULK slot must keep trading after TradeXYZ hedge reconcile 429"
    );
    let _ = std::fs::remove_dir_all(&state_dir);
}
