use super::cli::{Command, parse_command};
use super::config::{LighterQueueArmConfig, LighterQueueMmConfig};
use super::live::{TickSource, run_canary_live_with_api};
use super::oms::{LighterQueueOms, OmsCommand, SideSlot, TargetBookPoll};
use super::preflight::{run_check, verify_contract_meta, verify_margin_fit};
use super::venue::{
    CancelOutcome, LighterContractMeta, OrderLookupStatus, PlaceOutcome, PrivateDrainSnapshot,
    QueueActiveOrder, QueueFillEvent, QueueVenueApi, VenueAccountSnap,
};
use crate::config::{EXCH_ARCUS, EXCH_LIGHTER, EXCH_LIGHTER_ROBINHOOD, EXCH_TRADEXYZ};
use crate::execution::ExecutionJournal;
use crate::runtime::app_harness::ShutdownLatch;
use crate::strategy::queue_priority_mm::{
    HedgeMode, QueuePriorityMmConfig, QuoteSide, VenueBookUpdate,
};
use crate::strategy::track03_shield::LeadVenueCancelShieldConfig;
use aleph_domain::{Clock, MonotonicNs};
use anyhow::Result;
use async_trait::async_trait;
use parking_lot::Mutex;
use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::time::Duration;

pub(super) fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "aleph_lqm_test_{name}_{}_{}",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    let _ = std::fs::create_dir_all(&dir);
    dir
}

pub(super) fn sample_config(dir: &std::path::Path) -> LighterQueueMmConfig {
    let mut strat = QueuePriorityMmConfig {
        tick_size: 0.01,
        lot_size: 0.0001,
        quote_notional_usd: 30.0,
        max_position_notional_usd: 60.0,
        ladder_levels: 1,
        min_penny_spread_ticks: 4,
        min_entry_edge_bps: 0.30,
        lead_cancel_threshold_bps: 1.10,
        lead_cancel_spread_mult: 1.8,
        require_validated_lead_ref: false,
        max_ref_spread_to_target_ratio: 3.0,
        basis_ewma_tau_ms: 120_000.0,
        inventory_skew_bps_per_full_limit: 2.0,
        max_queue_keep_ticks: 3,
        sweep_min_notional_usd: 1_000_000_000.0,
        alo_reject_cooldown_ms: 600,
        alo_reject_stepback_streak: 2,
        markout_shield_horizon_ms: 5_000,
        markout_shield_adverse_threshold_bps: 0.40,
        markout_shield_cooldown_ms: 5_000,
        markout_shield_size_scale: 0.5,
        submit_rtt_ms: 230.0,
        alo_flight_guard_sigma_bps: 0.35,
        alo_flight_guard_obi_threshold: Some(0.55),
        as_inventory_skew_gamma: 2.0,
        vol_spread_mult: 0.5,
        directional_markout_skew_mult: 1.0,
        quiet_regime_min_spread_to_vol: 0.80,
        quiet_regime_max_entry_vol_bps: Some(1.2),
        microprice_alpha_weight: 0.25,
        self_fill_stepback_bps: 1.0,
        self_fill_decay_ms: 5_000,
        speed_bump_cancel_ms: 330.0,
        latency_vol_spread_mult: 1.25,
        cross_venue_fair_weight: 0.75,
        cross_venue_fair_cap_bps: 4.0,
        toxicity_pause_ewma_bps: 0.60,
        toxicity_pause_ms: 60_000,
        toxicity_min_fills: 4,
        max_book_age_ms: 5_000,
        max_session_loss_usd: 2.50,
        max_inventory_hold_ms: 600_000,
        require_fresh_reference: false,
        obi_ewma_tau_ms: 100.0,
        obi_entry_veto_threshold: Some(0.45),
        hedge_mode: HedgeMode::PassiveInventoryCycle,
        ..QueuePriorityMmConfig::default()
    };
    strat.passive_timeout_unwind.enabled = true;
    strat.passive_timeout_unwind.skew_bps = 4.0;
    strat.passive_timeout_unwind.escalate_after_ms = 1_800_000;
    strat.passive_timeout_unwind.max_adverse_excursion_bps = 40.0;
    strat.passive_timeout_unwind.penny_ticks = 2;
    LighterQueueMmConfig {
        network: "mainnet".to_owned(),
        lighter_domain: "robinhood".to_owned(),
        dry_run: true,
        live_enabled: false,
        shm_path: dir.join("aleph-matrix"),
        use_shm_depth: false,
        poll_interval_ms: 2,
        allocated_capital_usd: 50.0,
        daily_loss_limit_pct: 0.06,
        max_total_im_fraction: 0.85,
        max_venue_clock_skew_ms: 1_500,
        rest_reconcile_interval_ms: 5_000,
        quote_expiry_secs: 600,
        use_lighter_ws: true,
        use_public_trade_stream: false,
        public_trades_ws_url: None,
        max_tx_per_min: 36,
        max_price_band_bps: 100.0,
        shared_quota_dir: None,
        journal_path: dir.join("journal.ndjson"),
        daily_loss_state_path: dir.join("daily_loss.json"),
        nonce_high_water_dir: dir.join("nonces"),
        telemetry_path: Some(dir.join("telemetry.jsonl")),
        forbidden_shared_l1_addresses: Vec::new(),
        defense: None,
        allowed_utc_sessions: None,
        session_calendar_mode: None,
        pre_rth_open_cancel_lead_ms: 0,
        rth_open_blackout_ms: 0,
        arm: LighterQueueArmConfig {
            symbol: "META".to_owned(),
            symbol_id: 1009,
            market_id: 13,
            target_exchange_id: EXCH_LIGHTER_ROBINHOOD,
            ref_exchange_ids: vec![EXCH_LIGHTER, EXCH_ARCUS, EXCH_TRADEXYZ],
            price_decimals: 2,
            size_decimals: 4,
            min_base_amount: 0.02,
            min_quote_amount: 10.0,
            ioc_slippage_bps: 15.0,
            lead_cancel_shield: Some(LeadVenueCancelShieldConfig {
                adverse_move_bps: 0.90,
                min_ref_mid: 1.0,
                require_exceed_target_half_spread: true,
                half_spread_mult: 0.85,
                require_sweep_surge: false,
                anchor_window_ms: 250,
                require_lead_book_collapse: true,
                lead_l1_collapse_ratio: 0.40,
                ..LeadVenueCancelShieldConfig::default()
            }),
            strategy: strat,
        },
    }
}

#[derive(Clone)]
struct ManualClock(std::sync::Arc<AtomicU64>, Option<tokio::time::Instant>);

impl ManualClock {
    fn new(start_ms: u64) -> Self {
        Self(std::sync::Arc::new(AtomicU64::new(start_ms)), None)
    }
    fn advance(&self, dt_ms: u64) {
        self.0.fetch_add(dt_ms, Ordering::SeqCst);
    }
}

impl Clock for ManualClock {
    fn now_unix_ms(&self) -> u64 {
        self.0.load(Ordering::SeqCst) + self.1.map_or(0, |t| t.elapsed().as_millis() as u64)
    }
    fn now_unix_ns(&self) -> u64 {
        self.0.load(Ordering::SeqCst).saturating_mul(1_000_000)
    }
    fn now_monotonic_ns(&self) -> MonotonicNs {
        MonotonicNs(self.0.load(Ordering::SeqCst).saturating_mul(1_000_000))
    }
}

struct MockOrder {
    coi: i64,
    order_index: i64,
    side: QuoteSide,
    price: f64,
    qty: f64,
    reduce_only: bool,
}

struct MockState {
    account_type: Option<i64>,
    equity_usd: f64,
    available_balance_usd: f64,
    imf_bps: f64,
    position: f64,
    bbo: (f64, f64),
    entry_blocked: bool,
    reject_next_as_alo: bool,
    fail_next_cancel: bool,
    cancel_error: Option<anyhow::Error>,
    ioc_outcome: Option<PlaceOutcome>,
    fail_flatten: bool,
    uncertain_flatten_ioc: bool,
    order_counts: VecDeque<Result<usize>>,
    positions: VecDeque<Result<f64>>,
    order_reads: usize,
    position_reads: usize,
    missing_cancel_receipt: Option<(i64, ManualClock)>,
    lookup_delay_ms: u64,
    lookup_script: VecDeque<Result<OrderLookupStatus>>,
    ioc_fill: bool,
    first_ioc_receipt: Option<f64>,
    ioc_drains: VecDeque<PrivateDrainSnapshot>,
    lose_ioc_receipt: Option<ManualClock>,
    ws_cold: bool,
    missing_account_time: bool,
    drain_after_reads: Option<((usize, usize), PrivateDrainSnapshot)>,
    cancel_all_calls: usize,
    last_ref_band_mid: Option<f64>,
    orders: HashMap<i64, MockOrder>,
    terminals: HashMap<i64, (String, Option<f64>, Option<f64>)>,
    pending_fills: Vec<QueueFillEvent>,
    next_trade_id: i64,
    places: usize,
    cancels: usize,
    iocs: usize,
}

struct MockVenueApi {
    state: Mutex<MockState>,
    next_coi: AtomicI64,
}

pub(super) fn scripted_lookups(lookups: Vec<Result<OrderLookupStatus>>) -> impl QueueVenueApi {
    let api = MockVenueApi::new(50.0, (690.0, 690.2));
    api.state.lock().lookup_script = lookups.into();
    api
}

impl MockVenueApi {
    fn new(equity_usd: f64, bbo: (f64, f64)) -> Self {
        Self {
            state: Mutex::new(MockState {
                account_type: Some(0),
                equity_usd,
                available_balance_usd: equity_usd,
                imf_bps: 5_000.0,
                position: 0.0,
                bbo,
                entry_blocked: false,
                reject_next_as_alo: false,
                fail_next_cancel: false,
                cancel_error: None,
                ioc_outcome: None,
                fail_flatten: false,
                uncertain_flatten_ioc: false,
                order_counts: VecDeque::new(),
                positions: VecDeque::new(),
                order_reads: 0,
                position_reads: 0,
                missing_cancel_receipt: None,
                lookup_delay_ms: 4000,
                lookup_script: VecDeque::new(),
                ioc_fill: false,
                first_ioc_receipt: None,
                ioc_drains: VecDeque::new(),
                lose_ioc_receipt: None,
                ws_cold: false,
                missing_account_time: false,
                drain_after_reads: None,
                cancel_all_calls: 0,
                last_ref_band_mid: None,
                orders: HashMap::new(),
                terminals: HashMap::new(),
                pending_fills: Vec::new(),
                next_trade_id: 100,
                places: 0,
                cancels: 0,
                iocs: 0,
            }),
            next_coi: AtomicI64::new(1_000),
        }
    }

    fn simulate_passive_fill(&self, side: QuoteSide, now_ms: u64) -> Option<i64> {
        let mut st = self.state.lock();
        let coi = st.orders.values().find(|o| o.side == side).map(|o| o.coi)?;
        let ord = st.orders.remove(&coi)?;
        st.terminals
            .insert(coi, ("filled".to_owned(), Some(ord.qty), Some(ord.price)));
        st.position += match ord.side {
            QuoteSide::Bid => ord.qty,
            QuoteSide::Ask => -ord.qty,
        };
        st.next_trade_id += 1;
        let tid = st.next_trade_id;
        st.pending_fills.push(QueueFillEvent {
            trade_id: tid,
            coi: Some(coi),
            side: ord.side,
            price: ord.price,
            size: ord.qty,
            fee_usd: 0.0,
            timestamp_ms: now_ms,
        });
        Some(coi)
    }

    fn simulate_partial_fills(
        &self,
        side: QuoteSide,
        slices: &[(f64, f64)],
        now_ms: u64,
    ) -> Option<i64> {
        let mut st = self.state.lock();
        let coi = st.orders.values().find(|o| o.side == side).map(|o| o.coi)?;
        let ord = st.orders.remove(&coi)?;
        let mut cum_qty = 0.0;
        let mut cum_notional = 0.0;
        for (idx, &(sz, px)) in slices.iter().enumerate() {
            cum_qty += sz;
            cum_notional += sz * px;
            st.position += match ord.side {
                QuoteSide::Bid => sz,
                QuoteSide::Ask => -sz,
            };
            st.next_trade_id += 1;
            let tid = st.next_trade_id;
            st.pending_fills.push(QueueFillEvent {
                trade_id: tid,
                coi: Some(coi),
                side: ord.side,
                price: px,
                size: sz,
                fee_usd: 0.0,
                timestamp_ms: now_ms + idx as u64,
            });
        }
        let vwap = (cum_qty > 0.0).then_some(cum_notional / cum_qty);
        st.terminals
            .insert(coi, ("filled".to_owned(), Some(cum_qty), vwap));
        Some(coi)
    }
}

#[async_trait]
impl QueueVenueApi for MockVenueApi {
    fn account_index(&self) -> i64 {
        42
    }
    fn market_id(&self) -> i64 {
        13
    }
    fn is_waf_tripped(&self) -> bool {
        false
    }
    async fn verify_startup_contract(
        &self,
        _cfg: &LighterQueueMmConfig,
        _now_ms: u64,
    ) -> Result<f64> {
        Ok(self.state.lock().imf_bps)
    }
    async fn wait_ws_ready(&self, _timeout: Duration) -> Result<bool> {
        Ok(true)
    }
    async fn drain_private(&self, _now_ms: u64) -> PrivateDrainSnapshot {
        let mut st = self.state.lock();
        if st.iocs == 1
            && let Some(mut snap) = st.ioc_drains.pop_front()
        {
            for fill in &mut snap.new_fills {
                fill.coi
                    .get_or_insert(self.next_coi.load(Ordering::SeqCst) - 1);
            }
            return snap;
        }
        let reads = (st.order_reads, st.position_reads);
        if let Some((_, snap)) = st.drain_after_reads.take_if(|(at, _)| *at == reads) {
            return snap;
        }
        let new_fills = std::mem::take(&mut st.pending_fills);
        let active_orders = st
            .orders
            .values()
            .map(|o| QueueActiveOrder {
                coi: o.coi,
                order_index: o.order_index,
                remaining_qty: o.qty,
            })
            .collect();
        PrivateDrainSnapshot {
            entry_blocked: st.entry_blocked,
            stream_lost_events: 0,
            ws_ready: !st.ws_cold,
            new_fills,
            active_orders,
            position: (!st.ws_cold && st.first_ioc_receipt.is_none()).then_some(st.position),
            position_tx_time: None,
        }
    }
    async fn lookup_order_status(&self, coi: i64, _now_ms: u64) -> Result<OrderLookupStatus> {
        let mut st = self.state.lock();
        if let Some(status) = st.lookup_script.pop_front() {
            return status;
        }
        if let Some((_, clock)) = st.missing_cancel_receipt.take_if(|(id, _)| *id == coi) {
            // Simulate a lost receipt and a slow lookup. Only the next lookup
            // occurs after the retry window. Absence still has no terminal meaning.
            assert!(st.terminals.remove(&coi).is_some());
            clock.advance(st.lookup_delay_ms);
        }
        if st.orders.contains_key(&coi) {
            return Ok(OrderLookupStatus::Live);
        }
        if let Some((status, filled_qty, avg_price)) = st.terminals.get(&coi).cloned() {
            return Ok(OrderLookupStatus::Terminal {
                status,
                filled_qty,
                avg_price,
            });
        }
        Ok(OrderLookupStatus::NotFoundOnVenue)
    }
    async fn final_active_orders_count(&self, now_ms: u64) -> Result<usize> {
        self.active_orders_count(now_ms).await
    }
    async fn active_orders_count(&self, _now_ms: u64) -> Result<usize> {
        let mut st = self.state.lock();
        st.order_reads += 1;
        st.order_counts
            .pop_front()
            .unwrap_or_else(|| Ok(st.orders.len()))
    }
    fn confirms_flat_position(&self, last: &PrivateDrainSnapshot, dust: f64) -> bool {
        // A cold private stream has no position of its own. Model the adapter's REST cache.
        last.position
            .unwrap_or_else(|| self.state.lock().position)
            .abs()
            <= dust
    }
    async fn position_and_equity(
        &self,
        authoritative_rest: bool,
        now_ms: u64,
    ) -> Result<VenueAccountSnap> {
        let mut st = self.state.lock();
        st.position_reads += 1;
        let position_qty = st.positions.pop_front().unwrap_or(Ok(st.position))?;
        Ok(VenueAccountSnap {
            account_type: st.account_type,
            position_qty,
            equity_usd: authoritative_rest.then_some(st.equity_usd),
            available_balance_usd: authoritative_rest.then_some(st.available_balance_usd),
            transaction_time: (!st.missing_account_time).then_some(now_ms),
        })
    }
    async fn latest_bbo_rest(&self, _now_ms: u64) -> Result<(f64, f64)> {
        Ok(self.state.lock().bbo)
    }
    async fn place_post_only(
        &self,
        side: QuoteSide,
        price: f64,
        qty: f64,
        reduce_only: bool,
        _now_ms: u64,
        on_signed: &mut (dyn FnMut(i64) -> Result<()> + Send),
    ) -> PlaceOutcome {
        let coi = self.next_coi.fetch_add(1, Ordering::SeqCst);
        if let Err(e) = on_signed(coi) {
            return PlaceOutcome::Rejected {
                coi: None,
                is_alo_reject: false,
                message: format!("{e:#}"),
            };
        }
        let mut st = self.state.lock();
        st.places += 1;
        if st.reject_next_as_alo {
            st.reject_next_as_alo = false;
            return PlaceOutcome::Rejected {
                coi: Some(coi),
                is_alo_reject: true,
                message: "post-only order would cross book".to_owned(),
            };
        }
        st.orders.insert(
            coi,
            MockOrder {
                coi,
                order_index: coi + 10_000,
                side,
                price,
                qty,
                reduce_only,
            },
        );
        PlaceOutcome::Accepted { coi }
    }
    async fn place_reduce_only_ioc(
        &self,
        side: QuoteSide,
        limit_price: f64,
        qty: f64,
        _now_ms: u64,
        on_signed: &mut (dyn FnMut(i64) -> Result<()> + Send),
    ) -> PlaceOutcome {
        let coi = self.next_coi.fetch_add(1, Ordering::SeqCst);
        if let Err(e) = on_signed(coi) {
            return PlaceOutcome::Rejected {
                coi: None,
                is_alo_reject: false,
                message: format!("{e:#}"),
            };
        }
        let mut st = self.state.lock();
        st.iocs += 1;
        if let Some(outcome) = st.ioc_outcome.take() {
            return outcome;
        }
        if st.uncertain_flatten_ioc {
            return PlaceOutcome::Uncertain {
                coi: Some(coi),
                message: "simulated uncertain flatten IOC".to_owned(),
            };
        }
        if st.fail_flatten {
            return PlaceOutcome::Rejected {
                coi: Some(coi),
                is_alo_reject: false,
                message: "simulated flatten failure".to_owned(),
            };
        }
        let qty = if st.iocs == 1 {
            st.first_ioc_receipt.unwrap_or(qty)
        } else {
            qty
        };
        if let Some(clock) = st.lose_ioc_receipt.take() {
            st.missing_cancel_receipt = Some((coi, clock));
        }
        let delta = match side {
            QuoteSide::Bid => qty,
            QuoteSide::Ask => -qty,
        };
        st.position += delta;
        if st.ioc_fill {
            st.pending_fills.push(QueueFillEvent {
                trade_id: 20001,
                coi: Some(coi),
                side,
                price: limit_price,
                size: qty,
                fee_usd: 0.0,
                timestamp_ms: _now_ms,
            });
        }
        if st.position.abs() < 1e-6 {
            st.position = 0.0;
        }
        st.terminals
            .insert(coi, ("filled".to_owned(), Some(qty), Some(limit_price)));
        PlaceOutcome::Accepted { coi }
    }
    async fn cancel_order(
        &self,
        coi: i64,
        _order_index: Option<i64>,
        _now_ms: u64,
    ) -> CancelOutcome {
        let mut st = self.state.lock();
        st.cancels += 1;
        if st.fail_next_cancel {
            st.fail_next_cancel = false;
            return CancelOutcome::Failed {
                message: "simulated transient cancel error".to_owned(),
            };
        }
        if st.orders.remove(&coi).is_some() {
            st.terminals
                .insert(coi, ("canceled".to_owned(), Some(0.0), None));
            CancelOutcome::Submitted
        } else if let Some((status, filled_qty, avg_price)) = st.terminals.get(&coi).cloned() {
            CancelOutcome::AlreadyTerminal {
                status,
                filled_qty,
                avg_price,
            }
        } else {
            CancelOutcome::Failed {
                message: "order not found".to_owned(),
            }
        }
    }
    async fn cancel_all(&self, _now_ms: u64) -> Result<()> {
        let mut st = self.state.lock();
        st.cancel_all_calls += 1;
        if let Some(err) = st.cancel_error.take() {
            return Err(err);
        }
        let keys: Vec<i64> = st.orders.keys().copied().collect();
        for k in keys {
            st.orders.remove(&k);
            st.terminals
                .insert(k, ("canceled".to_owned(), Some(0.0), None));
        }
        Ok(())
    }
    fn set_max_worst_case_position(&self, _max_base: f64) {}
    fn set_reference_price_band(&self, ref_mid: Option<f64>, _max_band_bps: f64) {
        if let Some(m) = ref_mid {
            self.state.lock().last_ref_band_mid = Some(m);
        }
    }
}

type ScriptedStep = (u64, f64, f64, Option<Box<dyn FnOnce() + Send>>);

struct ScriptedTicks {
    clock: ManualClock,
    steps: VecDeque<ScriptedStep>,
}

impl TickSource for ScriptedTicks {
    fn poll_tick(
        &mut self,
        _cfg: &LighterQueueMmConfig,
        oms: &mut LighterQueueOms,
        now_ms: u64,
    ) -> (TargetBookPoll, Vec<OmsCommand>) {
        if let Some((dt, bid, ask, hook)) = self.steps.pop_front() {
            self.clock.advance(dt);
            let t = self.clock.now_unix_ms();
            if let Some(f) = hook {
                f();
            }
            let _ = oms.on_reference_bbo(EXCH_ARCUS, bid, 5.0, ask, 5.0, t, t);
            return (
                TargetBookPoll::Valid(VenueBookUpdate {
                    bids: vec![(bid, 2.0)],
                    asks: vec![(ask, 2.0)],
                    received_at_ms: t,
                    source_ms: Some(t),
                }),
                Vec::new(),
            );
        }
        self.clock.advance(50);
        (
            TargetBookPoll::Valid(VenueBookUpdate {
                bids: vec![(690.00, 2.0)],
                asks: vec![(690.20, 2.0)],
                received_at_ms: now_ms,
                source_ms: Some(now_ms),
            }),
            Vec::new(),
        )
    }
}

#[test]
fn cli_and_config_validation_fail_closed() {
    let dir = temp_dir("cfg");
    let cfg = sample_config(&dir);
    assert!(cfg.validate().is_ok());
    assert!(cfg.require_live_authorized(true).is_err());

    let mut bad = cfg.clone();
    bad.arm.target_exchange_id = EXCH_LIGHTER; // mismatch with robinhood
    assert!(bad.validate().is_err());

    let mut bad_ladder = cfg.clone();
    bad_ladder.arm.strategy.ladder_levels = 2;
    assert!(bad_ladder.validate().is_err());

    let mut bad_quote = cfg.clone();
    bad_quote.arm.strategy.quote_notional_usd = 5.0; // below min_quote_amount 10.0
    assert!(bad_quote.validate().is_err());

    // Example profile checked cleanly offline.
    let example = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("examples/lighter_queue_mm_meta_canary.toml");
    let check_out = run_check(&example).expect("example config must pass --check");
    assert_eq!(check_out["status"], "ok");
    assert_eq!(check_out["dry_run"], true);
    assert_eq!(check_out["live_enabled"], false);

    let parsed = parse_command(&[
        "--canary".into(),
        "a.toml".into(),
        "--env".into(),
        "e.env".into(),
        "--confirm-live-canary".into(),
        "--duration-secs".into(),
        "120".into(),
    ])
    .expect("parse --canary");
    assert_eq!(
        parsed,
        Command::CanaryLive {
            config: PathBuf::from("a.toml"),
            env_path: PathBuf::from("e.env"),
            confirm_live_canary: true,
            duration_secs: Some(120),
        }
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn oms_fill_precedence_idempotency_and_lead_shield_cancel() {
    let dir = temp_dir("oms");
    let cfg = sample_config(&dir);
    let mut oms = LighterQueueOms::new(
        cfg.arm.clone(),
        cfg.max_price_band_bps,
        cfg.max_venue_clock_skew_ms,
        None,
    )
    .expect("init oms");
    let t0 = 1_800_000_000_000_u64;
    let book = VenueBookUpdate {
        bids: vec![(690.00, 2.0)],
        asks: vec![(690.20, 2.0)],
        received_at_ms: t0,
        source_ms: Some(t0),
    };
    let _ = oms.evaluate_tick(TargetBookPoll::Valid(book), t0, false, 0.0, false, false);

    // PlacePending -> Resting -> CancelPending -> Fill takes strict precedence!
    oms.record_place_pending(QuoteSide::Bid, 1001, 690.01, 0.0434, false, false, t0)
        .expect("place pending");
    oms.on_order_resting(1001, Some(9001));
    assert!(matches!(
        oms.bid_slot(),
        SideSlot::Resting { coi: 1001, .. }
    ));

    // LeadVenueCancelShield: establish anchor then drop reference mid + collapse L1 bid size.
    let _ = oms.on_reference_bbo(EXCH_ARCUS, 690.10, 10.0, 690.20, 10.0, t0 + 10, t0 + 10);
    let shield_cmds = oms.on_reference_bbo(EXCH_ARCUS, 689.80, 2.0, 689.90, 10.0, t0 + 50, t0 + 50);
    assert!(
        shield_cmds.iter().any(|c| matches!(
            c,
            OmsCommand::CancelOrder {
                coi: 1001,
                side: QuoteSide::Bid,
                ..
            }
        )),
        "expected lead shield to cancel resting bid on adverse drop + L1 collapse"
    );

    // Cancel sent -> fill arrives during CancelPending -> fill wins and deduplicates!
    oms.record_cancel_pending(1001, t0 + 55);
    assert!(
        oms.on_fill(
            777,
            Some(1001),
            QuoteSide::Bid,
            690.01,
            0.0434,
            0.0,
            t0 + 60
        )
        .applied
    );
    assert!(
        !oms.on_fill(
            777,
            Some(1001),
            QuoteSide::Bid,
            690.01,
            0.0434,
            0.0,
            t0 + 61
        )
        .applied
    );
    assert!(oms.bid_slot().is_empty());
    assert!((oms.position_qty() - 0.0434).abs() < 1e-9);

    // Closing sell fill realizes profit cleanly.
    assert!(
        oms.on_fill(778, None, QuoteSide::Ask, 690.19, 0.0434, 0.0, t0 + 200)
            .applied
    );
    assert!(oms.position_qty().abs() < 1e-9);
    assert!(oms.realized_pnl_usd() > 0.007);
    let _ = std::fs::remove_dir_all(&dir);
}

#[path = "tests_oms_regressions.rs"]
mod oms_regressions;

#[path = "tests_live.rs"]
mod live_tests;

#[path = "tests_recovery.rs"]
mod recovery_tests;
