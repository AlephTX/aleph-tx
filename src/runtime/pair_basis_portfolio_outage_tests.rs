use super::*;
use crate::daily_loss::{DailyLossGuard, utc_day_from_ms};
use crate::runtime::venue_port::adapters::SimVenuePort;
use crate::runtime::venue_port::{
    VenueAccountState, VenueKind, VenueMarketSpec, VenueOrderReq, VenueOrderResult, VenuePort,
    looks_like_transient_outage, outage_backoff_ms,
};
use crate::strategy::basis_core::NormalizedLegBook;
use crate::strategy::pair_basis::{PairBasisConfig, PairBasisCoordinator};
use anyhow::{Result, bail};
use async_trait::async_trait;
use rust_decimal::Decimal;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

const T0: u64 = 1_700_000_000_000;

fn spec(venue: VenueKind, market: &str) -> VenueMarketSpec {
    VenueMarketSpec {
        venue,
        market: market.to_owned(),
        asset_class: "equity".to_owned(),
        tier: "growth_mode".to_owned(),
        settlement_currency: Some("USDC".to_owned()),
        maker_fee_bps: 0.30,
        taker_fee_bps: 0.90,
        maker_delay_ms: 0,
        taker_delay_ms: 0,
        step_size: Decimal::new(1, 2),
        min_order_size: Decimal::new(1, 2),
        min_order_notional_usd: 10.0,
        shm_exchange_id: None,
        shm_symbol_id: None,
    }
}

fn book(ts: u64, bid: &str, ask: &str) -> NormalizedLegBook {
    NormalizedLegBook::from_l1(
        ts,
        ts,
        bid.parse().unwrap(),
        Decimal::new(50, 0),
        ask.parse().unwrap(),
        Decimal::new(50, 0),
    )
    .unwrap()
}

#[derive(Clone)]
struct ControllableOutagePort {
    inner: SimVenuePort,
    account_err: Arc<StdMutex<Option<String>>>,
    cancel_err: Arc<StdMutex<Option<String>>>,
}

impl ControllableOutagePort {
    fn new(inner: SimVenuePort) -> Self {
        Self {
            inner,
            account_err: Arc::new(StdMutex::new(None)),
            cancel_err: Arc::new(StdMutex::new(None)),
        }
    }
}

#[async_trait]
impl VenuePort for ControllableOutagePort {
    fn spec(&self) -> &VenueMarketSpec {
        self.inner.spec()
    }
    async fn fetch_book(&self, now_ms: u64) -> Result<NormalizedLegBook> {
        self.inner.fetch_book(now_ms).await
    }
    async fn fetch_account(&self, now_ms: u64) -> Result<VenueAccountState> {
        if let Some(msg) = self.account_err.lock().unwrap().clone() {
            bail!("{msg}");
        }
        self.inner.fetch_account(now_ms).await
    }
    async fn fetch_account_since(
        &self,
        now_ms: u64,
        _min_fresh_at: Instant,
    ) -> Result<VenueAccountState> {
        self.fetch_account(now_ms).await
    }
    async fn submit_order(&self, req: &VenueOrderReq) -> Result<VenueOrderResult> {
        self.inner.submit_order(req).await
    }
    async fn cancel_all(&self) -> Result<usize> {
        if let Some(msg) = self.cancel_err.lock().unwrap().clone() {
            bail!("{msg}");
        }
        self.inner.cancel_all().await
    }
    async fn cancel_all_since(&self, _now_ms: u64, _min_fresh_at: Instant) -> Result<usize> {
        self.cancel_all().await
    }
}

fn mk_arcus_xyz_slot(
    pair_id: &str,
) -> (
    PairBasisCoordinator<ControllableOutagePort, ControllableOutagePort>,
    ControllableOutagePort,
    ControllableOutagePort,
) {
    let p_spec = spec(VenueKind::Arcus, "CBRS-USD");
    let h_spec = spec(VenueKind::TradeXyz, "xyz:CBRS");
    let p_sim = SimVenuePort::new(p_spec.clone(), 100.0).unwrap();
    let h_sim = SimVenuePort::new(h_spec.clone(), 100.0).unwrap();
    p_sim.set_book(book(T0, "142.50", "142.60"));
    h_sim.set_book(book(T0, "142.50", "142.60"));
    let p = ControllableOutagePort::new(p_sim);
    let h = ControllableOutagePort::new(h_sim);
    let cfg = PairBasisConfig {
        pair_id: pair_id.to_owned(),
        primary: p_spec,
        hedge: h_spec,
        entry_bp: 10.0,
        exit_bp: 0.0,
        max_entry_bp: 80.0,
        persist_ms: 0,
        post_trade_refresh_lock: false,
        clip_usd: 20.0,
        max_notional_usd: 40.0,
        max_order_usd: 20.0,
        max_total_notional_usd: 40.0,
        max_hold_ms: 3_600_000,
        max_book_age_ms: 5_000,
        max_venue_clock_skew_ms: 5_000,
        slippage_bps: 8.0,
        orphan_unwind_slippage_bps: 25.0,
        daily_loss_limit_pct: 0.05,
        first_leg_override: None,
        dual_taker_required: true,
        cross_stablecoin_max_depeg_bps: 30.0,
        cross_stablecoin_max_fx_age_ms: 60_000,
        dry_run: false,
        shm_bbo_path: None,
        shm_depth_path: None,
        leg1_edge_bounded_min_net_bps: None,
        passive_exit_wait_ms: 0,
        passive_exit_improve_inside_spread: false,
        passive_exit_cancel_edge_floor_bps: 0.5,
        passive_exit_ioc_bypass_edge_bp: None,
        passive_exit_disable_during_us_rth: false,
        orphan_unwind_cooldown_ms: 0,
        exit_taper_start_ms: None,
        exit_taper_floor_bp: None,
        timeout_exit_min_edge_bp: None,
        spread_cost_entry_coeff: 0.0,
        toxicity_guard: Default::default(),
    };
    let coord = PairBasisCoordinator::new(cfg, p.clone(), h.clone(), 200.0, 20_000, None).unwrap();
    (coord, p, h)
}

#[test]
fn transient_outage_classifier_separates_gateway_outages_from_hard_errors() {
    for transient in [
        "HTTP status client error (429 Too Many Requests)",
        "Hyperliquid DEX account verification: account verification HTTP 502",
        "account verification HTTP 503",
        "account verification HTTP 504",
        "account verification HTTP 520",
        "account verification HTTP 522",
        "account verification HTTP 524",
        "account verification HTTP 408",
        "account verification timeout",
        "account verification connection failed",
        "error reading a body from connection",
        "connection closed before message completed",
        "http2 error: connection error received: not a result of an error",
    ] {
        assert!(looks_like_transient_outage(transient), "{transient}");
    }
    for hard in [
        "account verification HTTP 401",
        "account verification HTTP 403",
        "account verification HTTP 401 for address 0xabc429def",
        "account verification JSON decode failed",
        "cannot reconcile from non-authoritative account state",
        "unexpected open orders during IOC reconciliation",
    ] {
        assert!(!looks_like_transient_outage(hard), "{hard}");
    }
    assert_eq!(outage_backoff_ms(1), 2_000);
    assert_eq!(outage_backoff_ms(2), 4_000);
    assert_eq!(outage_backoff_ms(3), 8_000);
    assert_eq!(outage_backoff_ms(4), 15_000);
    assert_eq!(outage_backoff_ms(5), 30_000);
    assert_eq!(outage_backoff_ms(12), 30_000);
}

#[tokio::test]
async fn incident_0933z_reconcile_survives_multi_minute_429_then_502_outage_and_recovers() {
    let (mut coord, _, h) = mk_arcus_xyz_slot("arcus_xyz_cbrs");
    coord.reconcile_from_venues(T0).await.unwrap();
    let mut coords = vec![coord];
    let mut tele = telemetry::PortfolioTelemetry::from_env("outage-survive", T0);
    let mut daily_loss = DailyLossGuard::open(None, 0.05, 200.0, utc_day_from_ms(T0)).unwrap();
    let mut retry_after = vec![0_u64; 1];
    let mut sweep = reconcile::ReconcileSweepState::default();
    let mut streak = reconcile::ReconcileErrorStreak::default();
    let limits = reconcile::ReconcileFailureLimits::new(
        MAX_CONSECUTIVE_RECONCILE_FAILURES,
        MAX_CONSECUTIVE_TRANSIENT_RECONCILE_FAILURES,
    );

    let mut now = T0 + 1_000;
    let mut last = Instant::now() - Duration::from_secs(31);
    let expected_backoffs = [
        2_000_u64, 4_000, 8_000, 15_000, 30_000, 30_000, 30_000, 30_000, 30_000, 30_000, 30_000,
        30_000, 30_000,
    ];
    for (idx, expected_bo) in expected_backoffs.iter().enumerate() {
        *h.account_err.lock().unwrap() = Some(if idx == 0 {
            "HTTP status client error (429 Too Many Requests)".to_owned()
        } else {
            "Hyperliquid DEX account verification: account verification HTTP 502".to_owned()
        });
        let mut extra = 0_u64;
        reconcile::run_reconcile_if_due_with_limits(
            "outage-survive",
            &mut sweep,
            &mut coords,
            &mut tele,
            &mut daily_loss,
            &mut retry_after,
            &mut last,
            30_000,
            &mut streak,
            &mut extra,
            limits,
            || now,
            || false,
        )
        .await
        .expect("transient 429/502 outage must not hair-trigger halt before strike 14");
        assert_eq!(streak.max_total(), (idx + 1) as u32);
        assert_eq!(streak.max_hard(), 0);
        assert_eq!(
            extra,
            *expected_bo,
            "attempt {} must never regress backoff on 502 after 429",
            idx + 1
        );
        assert!(coords[0].has_pending_position_confirmation());
        now = now.saturating_add(extra + 1);
    }

    // Exchange recovers after ~300s -> pending reconcile clears streak to 0/0 cleanly.
    *h.account_err.lock().unwrap() = None;
    let mut extra = 0_u64;
    let tick = reconcile::run_reconcile_if_due_with_limits(
        "outage-survive",
        &mut sweep,
        &mut coords,
        &mut tele,
        &mut daily_loss,
        &mut retry_after,
        &mut last,
        30_000,
        &mut streak,
        &mut extra,
        limits,
        || now,
        || false,
    )
    .await
    .unwrap();
    assert!(tick.resumed_clean_completion);
    assert!(streak.is_clear());
    assert!(!coords[0].has_pending_position_confirmation());
}

#[tokio::test]
async fn hard_reconcile_errors_halt_at_strike_3_even_when_interleaved_with_502() {
    let (mut coord, _, h) = mk_arcus_xyz_slot("arcus_xyz_hard");
    coord.reconcile_from_venues(T0).await.unwrap();
    let mut coords = vec![coord];
    let mut tele = telemetry::PortfolioTelemetry::from_env("hard-halt", T0);
    let mut daily_loss = DailyLossGuard::open(None, 0.05, 200.0, utc_day_from_ms(T0)).unwrap();
    let mut retry_after = vec![0_u64; 1];
    let mut sweep = reconcile::ReconcileSweepState::default();
    let mut streak = reconcile::ReconcileErrorStreak::default();
    let limits = reconcile::ReconcileFailureLimits::new(
        MAX_CONSECUTIVE_RECONCILE_FAILURES,
        MAX_CONSECUTIVE_TRANSIENT_RECONCILE_FAILURES,
    );
    let mut now = T0 + 1_000;
    let mut last = Instant::now() - Duration::from_secs(31);

    let errors = [
        ("account verification HTTP 502", false),
        ("account verification HTTP 401", false),
        ("account verification HTTP 502", false),
        ("account verification HTTP 401", false),
        ("account verification HTTP 401", true),
    ];
    for (msg, expect_halt) in errors {
        *h.account_err.lock().unwrap() = Some(msg.to_owned());
        let mut extra = 0_u64;
        let res = reconcile::run_reconcile_if_due_with_limits(
            "hard-halt",
            &mut sweep,
            &mut coords,
            &mut tele,
            &mut daily_loss,
            &mut retry_after,
            &mut last,
            30_000,
            &mut streak,
            &mut extra,
            limits,
            || now,
            || false,
        )
        .await;
        if expect_halt {
            let err = res.unwrap_err();
            assert!(err.starts_with("reconcile_halt:"), "{err}");
            assert_eq!(streak.max_hard(), 3);
            assert_eq!(streak.max_total(), 5);
        } else {
            res.unwrap();
            now = now.saturating_add(extra.max(30_000) + 1);
        }
    }
}

#[tokio::test]
async fn staggered_hl_family_venues_do_not_double_count_single_outage_window() {
    let (mut c_xyz, _, h_xyz) = mk_arcus_xyz_slot("arcus_xyz_cbrs");
    c_xyz.reconcile_from_venues(T0).await.unwrap();

    let p_spec = spec(VenueKind::Arcus, "SNDK-USD");
    let h_spec = spec(VenueKind::Entropy, "io:SNDK");
    let p_sim = SimVenuePort::new(p_spec.clone(), 100.0).unwrap();
    let h_sim = SimVenuePort::new(h_spec.clone(), 100.0).unwrap();
    p_sim.set_book(book(T0, "92.20", "92.30"));
    h_sim.set_book(book(T0, "92.20", "92.30"));
    let p_io = ControllableOutagePort::new(p_sim);
    let h_io = ControllableOutagePort::new(h_sim);
    let mut c_io = PairBasisCoordinator::new(
        PairBasisConfig {
            pair_id: "arcus_io_sndk".to_owned(),
            primary: p_spec,
            hedge: h_spec,
            entry_bp: 10.0,
            exit_bp: 0.0,
            max_entry_bp: 80.0,
            persist_ms: 0,
            post_trade_refresh_lock: false,
            clip_usd: 20.0,
            max_notional_usd: 40.0,
            max_order_usd: 20.0,
            max_total_notional_usd: 40.0,
            max_hold_ms: 3_600_000,
            max_book_age_ms: 5_000,
            max_venue_clock_skew_ms: 5_000,
            slippage_bps: 8.0,
            orphan_unwind_slippage_bps: 25.0,
            daily_loss_limit_pct: 0.05,
            first_leg_override: None,
            dual_taker_required: true,
            cross_stablecoin_max_depeg_bps: 30.0,
            cross_stablecoin_max_fx_age_ms: 60_000,
            dry_run: false,
            shm_bbo_path: None,
            shm_depth_path: None,
            leg1_edge_bounded_min_net_bps: None,
            passive_exit_wait_ms: 0,
            passive_exit_improve_inside_spread: false,
            passive_exit_cancel_edge_floor_bps: 0.5,
            passive_exit_ioc_bypass_edge_bp: None,
            passive_exit_disable_during_us_rth: false,
            orphan_unwind_cooldown_ms: 0,
            exit_taper_start_ms: None,
            exit_taper_floor_bp: None,
            timeout_exit_min_edge_bp: None,
            spread_cost_entry_coeff: 0.0,
            toxicity_guard: Default::default(),
        },
        p_io,
        h_io.clone(),
        200.0,
        20_000,
        None,
    )
    .unwrap();
    c_io.reconcile_from_venues(T0).await.unwrap();

    let mut coords = vec![c_xyz, c_io];
    let mut tele = telemetry::PortfolioTelemetry::from_env("hl-family", T0);
    let mut daily_loss = DailyLossGuard::open(None, 0.05, 300.0, utc_day_from_ms(T0)).unwrap();
    let mut retry_after = vec![0_u64; 2];
    let mut sweep = reconcile::ReconcileSweepState::default();
    let mut streak = reconcile::ReconcileErrorStreak::default();
    let limits = reconcile::ReconcileFailureLimits::new(3, 14);
    let mut last = Instant::now() - Duration::from_secs(31);

    *h_xyz.account_err.lock().unwrap() = Some("account verification HTTP 522".to_owned());
    *h_io.account_err.lock().unwrap() = Some("account verification HTTP 524".to_owned());

    let mut extra = 0_u64;
    reconcile::run_reconcile_if_due_with_limits(
        "hl-family",
        &mut sweep,
        &mut coords,
        &mut tele,
        &mut daily_loss,
        &mut retry_after,
        &mut last,
        30_000,
        &mut streak,
        &mut extra,
        limits,
        || T0 + 1_000,
        || false,
    )
    .await
    .unwrap();
    assert_eq!(streak.max_total(), 1);
    assert_eq!(streak.max_hard(), 0);

    let step2 = reconcile::ReconcileSweepStep {
        resumed: false,
        pending_only: true,
        queried_any: true,
        completed: true,
        urgent_imbalance: false,
        first_err: Some("arcus_io_sndk:account verification HTTP 524".to_owned()),
        rate_limited: false,
        transient_outage: true,
        failed_domains: std::collections::BTreeMap::from([("hyperliquid_family", false)]),
        halted: false,
    };
    reconcile::handle_completed_reconcile_step_with_limits(
        "hl-family",
        step2,
        &coords,
        &mut tele,
        &mut daily_loss,
        &mut streak,
        &mut extra,
        T0 + 1_250,
        limits,
    )
    .unwrap();
    assert_eq!(
        streak.max_total(),
        1,
        "staggered HL-family failure inside backoff window must not burn outage budget"
    );

    let step3 = reconcile::ReconcileSweepStep {
        resumed: false,
        pending_only: true,
        queried_any: true,
        completed: true,
        urgent_imbalance: false,
        first_err: Some("arcus_xyz_cbrs:account verification HTTP 522".to_owned()),
        rate_limited: false,
        transient_outage: true,
        failed_domains: std::collections::BTreeMap::from([("hyperliquid_family", false)]),
        halted: false,
    };
    reconcile::handle_completed_reconcile_step_with_limits(
        "hl-family",
        step3,
        &coords,
        &mut tele,
        &mut daily_loss,
        &mut streak,
        &mut extra,
        T0 + 3_001,
        limits,
    )
    .unwrap();
    assert_eq!(streak.max_total(), 2);
}

#[tokio::test]
async fn sustained_outage_halt_followed_by_portfolio_shutdown_preserves_hedged_arcus_leg() {
    let (mut coord, p, h) = mk_arcus_xyz_slot("arcus_xyz_cbrs");
    p.inner.set_position(Decimal::new(-16, 2));
    h.inner.set_position(Decimal::new(16, 2));
    coord.reconcile_from_venues(T0).await.unwrap();
    let mut coords = vec![coord];

    *h.cancel_err.lock().unwrap() = Some("Hyperliquid pre-cancel listing: HTTP 502".to_owned());
    *h.account_err.lock().unwrap() =
        Some("Hyperliquid DEX account verification: account verification HTTP 502".to_owned());

    let (reports, errs) =
        reconcile::shutdown_and_verify_portfolio(&mut coords, None, || T0 + 1_000).await;
    assert_eq!(reports.len(), 1);
    assert!(
        !errs.is_empty(),
        "shutdown must remain fail-closed unverified"
    );
    assert!(
        p.inner.submitted_orders().is_empty(),
        "Arcus leg must NOT be flattened while HL is 502"
    );
    assert_eq!(p.inner.position(), Decimal::new(-16, 2));
    assert_eq!(h.inner.position(), Decimal::new(16, 2));
    assert_eq!(p.inner.position() + h.inner.position(), Decimal::ZERO);
}
