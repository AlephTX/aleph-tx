use super::cli::spawn_shutdown_bridge;
use super::fills::{FillsCursorState, FillsSyncCtx, PrivateWsRecoveryState, WsEventCtx};
use super::live_ops::{CanaryLoopOptions, conservative_books_ref_px, perform_clean_shutdown};
use super::live_tick::{
    TickContext, dispatch_step_actions_with_ref_px, maintain_cancel_lease,
    refresh_valuation_and_daily_loss, sync_ws_and_rest_fills,
};
use super::preflight::{
    load_config, parse_arcus_creds, validate_env_l1_isolation, validate_l1_address_isolation,
    validate_lighter_rh_env,
};
use super::reconcile::handle_private_ws_event;
use super::venues::{CanaryVenueApi, LiveVenueApi, ensure_rh_standard_account};
use super::{
    arcus_network, build_cancel_lease_policy, build_http_client, build_rh_budget,
    lighter_hedge_base_url, read_env_map, read_shm_books_raw, strip_arcus_own_resting_book,
    validate_lot_multiple,
};
use crate::daily_loss::{DailyLossGuard, utc_day_from_ms};
use crate::exchanges::arcus::{
    ArcusInfo, ArcusSigner, ArcusTrading, CancelLease, Market as ArcusMarket,
    private_ws::{ArcusPrivateWs, ArcusPrivateWsConfig, PrivateWsEvent},
};
use crate::exchanges::lighter::trading::{LighterCredentials, LighterDomain, LighterTrading};
use crate::execution::{ExecutionJournal, JournalNs, PreTradeRiskPipeline};
use crate::order_budget::{
    ARCUS_IP_WEIGHT_ACCOUNT, ARCUS_IP_WEIGHT_OPEN_ORDERS_BASE, ARCUS_IP_WEIGHT_POSITIONS,
    ARCUS_IP_WEIGHT_RATE_LIMIT, ArcusColdStartPacerConfig, ArcusThreePoolBudget, IpReadBucketGuard,
    LighterStandardBudget, arcus_open_orders_post_flight_weight,
};
use crate::runtime::app_harness::{
    ProcessLockGuard, ShutdownLatch, lock_current_memory, pin_current_thread_core,
};
use crate::runtime::live_dispatch::default_live_exposure_ledger;
use crate::runtime::live_gateway::{DirectLegGatewayBackend, LiveVenueGateway};
use crate::runtime::panic_guard::{LiveLoopPanic, LivePanicHookGuard, catch_unwind_result};
use crate::runtime::runners::common_preflight::{
    ensure_arcus_usd_quote, validate_arcus_market_preflight,
};
use crate::runtime::runners::entropy_lighter::latency_summary::emit_latency_histogram_summary;
use crate::shm_reader::{NUM_SYMBOLS, ShmReader};
use crate::strategy::arcus_rh_turnover::{
    ArcusMakerOms, ArcusRhTurnoverConfig, ArcusRhTurnoverEngine, journal_ns_from_ms,
    turnover_session_start_record, turnover_shutdown_audit,
};
use aleph_domain::{Clock, SystemClock, VenueId};
use aleph_exec::ExposureReservationLedger;
use anyhow::{Context, Result, bail, ensure};
use futures::FutureExt;
use std::collections::HashMap;
use std::future::Future;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

pub(crate) struct LiveCanaryRuntime<C: Clock + 'static> {
    pub(crate) gateway: LiveVenueGateway<C>,
    pub(crate) arcus_budget: ArcusThreePoolBudget,
    pub(crate) rh_budget: LighterStandardBudget,
    pub(crate) engine: ArcusRhTurnoverEngine,
    pub(crate) oms: ArcusMakerOms,
    pub(crate) daily_loss: DailyLossGuard,
    pub(crate) cursor: FillsCursorState,
    pub(crate) ws_state: PrivateWsRecoveryState,
    pub(crate) pretrade: PreTradeRiskPipeline,
    pub(crate) exposure_ledger: Arc<ExposureReservationLedger>,
    pub(crate) active_reservations: HashMap<u64, aleph_exec::DispatchedOrder>,
    pub(crate) lease: CancelLease,
    pub(crate) prev_rh_pos: f64,
    pub(crate) prev_rh_tx_time: Option<u64>,
    pub(crate) rh_unverified_zero_fill_pending: bool,
    pub(crate) rh_zero_fill_recheck_at_ms: Option<u64>,
    pub(crate) observed_dual_eq: f64,
    pub(crate) pnl_at_last_refresh: f64,
    pub(crate) last_cost_breaker_eval_ms: u64,
    pub(crate) last_valuation_ms: u64,
    pub(crate) quotes_submitted_total: u64,
    pub(crate) quotes_blocked_rh_ws: u64,
    pub(crate) quotes_blocked_other: u64,
    pub(crate) last_rh_ws_blocked: bool,
    pub(crate) last_block_warn_ms: u64,
}

pub(crate) async fn init_live_runtime<C: Clock + 'static>(
    cfg: &ArcusRhTurnoverConfig,
    journal: &mut ExecutionJournal,
    api: &dyn CanaryVenueApi,
    clock: &C,
) -> Result<LiveCanaryRuntime<C>> {
    let mut arcus_budget = ArcusThreePoolBudget::new(
        u32::from(api.arcus_account().index()),
        0.0,
        ArcusColdStartPacerConfig::default(),
    )?;
    arcus_budget.ip_read = IpReadBucketGuard::new(1_500, 25, 10_000, 1)?;
    let mut rh_budget = build_rh_budget(cfg)?;
    let session_epoch = journal.session_epoch();

    let (arc_open, inv_arc, arc_start_eq, arc_rl_opt, rh_open_len, rh_start_snap) = tokio::try_join!(
        api.arcus_open_orders(),
        api.arcus_positions(),
        api.arcus_account_equity(),
        api.arcus_rate_limit(),
        api.rh_active_orders_count(),
        api.rh_position_and_equity(true),
    )?;
    let startup_ms = clock.now_unix_ms();
    let _ = arcus_budget.ip_read.try_acquire(
        startup_ms,
        ARCUS_IP_WEIGHT_OPEN_ORDERS_BASE + ARCUS_IP_WEIGHT_POSITIONS + ARCUS_IP_WEIGHT_ACCOUNT,
    );
    arcus_budget.ip_read.consume_post_flight(
        startup_ms,
        arcus_open_orders_post_flight_weight(arc_open.len()),
    );
    if let Some(ref rl_snap) = arc_rl_opt {
        let _ = arcus_budget
            .ip_read
            .try_acquire(startup_ms, ARCUS_IP_WEIGHT_RATE_LIMIT);
        arcus_budget.sync_rate_limit_snapshot_at(
            u32::from(api.arcus_account().index()),
            rl_snap,
            startup_ms,
        )?;
    }
    rh_budget.record_dispatch(startup_ms, 3);

    ensure!(
        arc_open.is_empty() && rh_open_len == 0,
        "refusing live canary startup with open orders (arcus={}, rh={})",
        arc_open.len(),
        rh_open_len
    );
    let inv_rh = rh_start_snap.position;
    ensure!(
        inv_arc.abs() <= 1e-9 && inv_rh.abs() <= 1e-9,
        "refusing live canary startup with non-flat position (arcus={inv_arc}, rh={inv_rh})"
    );
    ensure_rh_standard_account(rh_start_snap.account_type, cfg)?;
    let rh_start_eq = rh_start_snap
        .equity_usd
        .context("missing starting Lighter-RH equity")?;
    let session_start_eq = arc_start_eq + rh_start_eq;
    ensure!(
        session_start_eq.is_finite() && session_start_eq > 0.0,
        "invalid unified starting equity ({session_start_eq})"
    );

    let today = utc_day_from_ms(startup_ms);
    let mut daily_loss = DailyLossGuard::open(
        Some(cfg.daily_loss_state_path.clone()),
        cfg.daily_loss_limit_pct,
        session_start_eq,
        today,
    )?;
    daily_loss.check(session_start_eq, today)?;

    let mut lease = CancelLease::new(
        api.arcus_account().clone(),
        Some(api.arcus_market_id()),
        build_cancel_lease_policy(cfg),
    )?;
    let mut engine = ArcusRhTurnoverEngine::new_live(cfg.clone())?;
    engine.reconcile_positions(clock.now_unix_ms(), inv_arc, inv_rh)?;

    let max_skew_us = cfg.max_venue_clock_skew_ms.max(2_000) * 1_000;
    let last_fill_ts_us = clock.now_unix_ms().saturating_sub(max_skew_us / 1_000) * 1_000;
    let gateway = if let Some((trading, market)) = api.arcus_gateway_components() {
        let mut markets = std::collections::BTreeMap::new();
        markets.insert(market.market_id, market);
        let ws_url = cfg
            .ws_first_execution
            .then(|| api.arcus_ws_url().map(str::to_owned))
            .flatten();
        crate::runtime::arcus_gateway::build_arcus_live_gateway(
            clock.clone(),
            trading,
            markets,
            ws_url,
        )?
    } else {
        LiveVenueGateway::http_only(
            VenueId::ARCUS,
            clock.clone(),
            Arc::new(DirectLegGatewayBackend),
        )?
    };

    let pretrade = PreTradeRiskPipeline::new(cfg.max_inventory_usd)?;
    // A missing lease receipt leaves a venue-side mutation unresolved on restart.
    journal.append(&turnover_session_start_record(
        cfg,
        session_epoch,
        clock.now_unix_ms(),
    )?)?;

    if cfg.require_arcus_cancel_lease {
        api.arcus_renew_cancel_lease(&mut lease).await?;
        arcus_budget.record_schedule_cancel();
    }

    let now_init_ms = clock.now_unix_ms();
    Ok(LiveCanaryRuntime {
        gateway,
        arcus_budget,
        rh_budget,
        engine,
        oms: ArcusMakerOms::new(),
        daily_loss,
        cursor: FillsCursorState {
            last_fill_ts_us,
            ..Default::default()
        },
        ws_state: PrivateWsRecoveryState::new(last_fill_ts_us),
        pretrade,
        exposure_ledger: default_live_exposure_ledger(),
        active_reservations: HashMap::new(),
        lease,
        prev_rh_pos: inv_rh,
        prev_rh_tx_time: rh_start_snap.transaction_time,
        rh_unverified_zero_fill_pending: false,
        rh_zero_fill_recheck_at_ms: None,
        observed_dual_eq: session_start_eq,
        pnl_at_last_refresh: 0.0,
        last_cost_breaker_eval_ms: now_init_ms,
        last_valuation_ms: now_init_ms,
        quotes_submitted_total: 0,
        quotes_blocked_rh_ws: 0,
        quotes_blocked_other: 0,
        last_rh_ws_blocked: false,
        last_block_warn_ms: 0,
    })
}

#[derive(Debug)]
struct StartupRejection(anyhow::Error);

impl std::fmt::Display for StartupRejection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(&self.0, f)
    }
}

impl std::error::Error for StartupRejection {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.0.source()
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_canary_live_inner_with_depth<C: Clock + 'static>(
    cfg: &ArcusRhTurnoverConfig,
    journal: &mut ExecutionJournal,
    api: &dyn CanaryVenueApi,
    shm_reader: &mut ShmReader,
    depth_reader: Option<&aleph_shm::ShmDepthReader>,
    shutdown: impl Future<Output = &'static str>,
    opts: CanaryLoopOptions,
    clock: &C,
) -> Result<()> {
    let mut rt = async {
        validate_l1_address_isolation(
            api.arcus_account().address(),
            &cfg.forbidden_shared_l1_addresses,
        )?;
        let _ = u32::try_from(cfg.lighter_rh_market_id)
            .context("lighter_rh_market_id does not fit the journal market_id")?;
        init_live_runtime(cfg, journal, api, clock).await
    }
    .await
    .map_err(|err| anyhow::Error::new(StartupRejection(err)))?;
    let session_epoch = journal.session_epoch();
    let rh_journal_market_id = u32::try_from(cfg.lighter_rh_market_id)
        .context("lighter_rh_market_id does not fit the journal market_id")?;
    let max_skew_us = cfg.max_venue_clock_skew_ms.max(2_000) * 1_000;
    tokio::pin!(shutdown);

    let mut ws_handle: Option<ArcusPrivateWs> = None;
    let mut ws_rx: Option<tokio::sync::mpsc::Receiver<PrivateWsEvent>> = None;
    if cfg.private_ws_enabled
        && opts.private_ws_enabled
        && let Some(ws_url) = opts
            .private_ws_url_override
            .clone()
            .or_else(|| api.arcus_ws_url().map(str::to_owned))
    {
        let mut ws_cfg = ArcusPrivateWsConfig::new(
            ws_url,
            api.arcus_account().address(),
            api.arcus_account().index(),
        )
        .map_err(|err| anyhow::Error::new(StartupRejection(err)))?;
        ws_cfg.market = Some(cfg.arcus_symbol.clone());
        ws_cfg.fills_snapshot = true;
        ws_cfg.n_fills = Some(500);
        let (handle, rx) = ArcusPrivateWs::spawn(ws_cfg)
            .map_err(|err| anyhow::Error::new(StartupRejection(err)))?;
        ws_handle = Some(handle);
        ws_rx = Some(rx);
    }
    rt.ws_state.ws_configured = ws_rx.is_some();

    let mut tick_count = 0_u64;
    let mut drain_started_ms: Option<u64> = None;
    let mut last_heartbeat_ms: u64 = 0;
    let mut outer_daily_loss_err: Option<anyhow::Error> = None;
    let started_mono_ns = clock.now_monotonic_ns().0;

    let loop_result: Result<()> = async {
        let mut tctx = TickContext {
            cfg,
            api,
            journal,
            opts: &opts,
            clock,
            session_epoch,
            rh_journal_market_id,
            max_skew_us,
            started_mono_ns,
        };
        loop {
            if let Some(sig) = shutdown.as_mut().now_or_never() {
                if sig == "live_loop_panic" {
                    return Err(anyhow::Error::new(LiveLoopPanic {
                        runner: "arcus_rh_turnover",
                        payload: "background thread panic intercepted by LivePanicHookGuard"
                            .to_owned(),
                    }));
                }
                let mut sctx = FillsSyncCtx {
                    api: tctx.api,
                    ip_bucket: &mut rt.arcus_budget.ip_read,
                    engine: &mut rt.engine,
                    oms: &mut rt.oms,
                    journal: tctx.journal,
                    cursor: &mut rt.cursor,
                };
                let res = perform_clean_shutdown(&mut sctx, tctx.cfg, tctx.clock, sig).await;
                rt.arcus_budget.record_cancel_all();
                if tctx.cfg.require_arcus_cancel_lease {
                    rt.arcus_budget.record_schedule_cancel();
                }
                return res;
            }
            if tctx.opts.max_ticks.is_some_and(|max| tick_count >= max) {
                let mut sctx = FillsSyncCtx {
                    api: tctx.api,
                    ip_bucket: &mut rt.arcus_budget.ip_read,
                    engine: &mut rt.engine,
                    oms: &mut rt.oms,
                    journal: tctx.journal,
                    cursor: &mut rt.cursor,
                };
                let res =
                    perform_clean_shutdown(&mut sctx, tctx.cfg, tctx.clock, "max_ticks").await;
                rt.arcus_budget.record_cancel_all();
                if tctx.cfg.require_arcus_cancel_lease {
                    rt.arcus_budget.record_schedule_cancel();
                }
                return res;
            }
            tick_count = tick_count.saturating_add(1);

            maintain_cancel_lease(&mut rt, &mut tctx).await?;
            sync_ws_and_rest_fills(&mut rt, &mut tctx, ws_rx.as_mut()).await?;

            let now_ms = tctx.clock.now_unix_ms();
            let (raw_arc_book, rh_book) = read_shm_books_raw(shm_reader, tctx.cfg, now_ms);
            let arc_book = strip_arcus_own_resting_book(
                &rt.oms,
                raw_arc_book,
                depth_reader,
                tctx.cfg.symbol_id,
                tctx.cfg.arcus_exchange_id,
                tctx.cfg.tick_size,
            );
            if rh_book.is_valid() {
                tctx.api.rh_set_max_worst_case_position(
                    tctx.cfg.max_inventory_usd / rh_book.mid().max(1e-6),
                );
            }

            refresh_valuation_and_daily_loss(&mut rt, &mut tctx, now_ms, &mut outer_daily_loss_err)
                .await?;

            let step = rt.engine.on_book(now_ms, arc_book, rh_book)?;
            let ref_px = conservative_books_ref_px(&arc_book, &rh_book);
            dispatch_step_actions_with_ref_px(
                &mut rt,
                &mut tctx,
                step,
                now_ms,
                outer_daily_loss_err.is_some(),
                ref_px,
            )
            .await?;

            if now_ms.saturating_sub(last_heartbeat_ms) >= 60_000 {
                last_heartbeat_ms = now_ms;
                let m = rt.engine.metrics();
                tracing::info!(
                    arcus_symbol = %tctx.cfg.arcus_symbol,
                    lighter_domain = %tctx.cfg.lighter_domain,
                    arc_pos = m.arc_confirmed_pos,
                    rh_pos = m.rh_confirmed_pos,
                    dual_eq = rt.observed_dual_eq,
                    arc_bid = arc_book.bid_px,
                    arc_ask = arc_book.ask_px,
                    rh_bid = rh_book.bid_px,
                    rh_ask = rh_book.ask_px,
                    ws_healthy = rt.ws_state.healthy,
                    rh_ws_blocked = rt.last_rh_ws_blocked,
                    quotes_submitted = rt.quotes_submitted_total,
                    quotes_blocked_rh_ws = rt.quotes_blocked_rh_ws,
                    quotes_blocked_other = rt.quotes_blocked_other,
                    filled_vol_usd = m.arcus_volume_usd,
                    cost_per_m = m.cost_per_m_combined_usd,
                    halted = m.halted,
                    "live canary heartbeat"
                );
                emit_latency_histogram_summary(
                    "arcus_rh_turnover",
                    &tctx.cfg.arcus_symbol,
                    "heartbeat",
                    rt.gateway.latency_histogram(),
                );
            }

            if rt.engine.halt_permits_hedge_drain() {
                drain_started_ms.get_or_insert(now_ms);
            }
            let draining_hedge = drain_started_ms.is_some_and(|since| {
                rt.engine.halt_permits_hedge_drain()
                    && rt.engine.pending_hedge_net_qty().abs() > 1e-12
                    && now_ms.saturating_sub(since)
                        <= tctx.cfg.live_hedge_dispatch_delay_ms.saturating_add(1_000)
            });
            if rt.engine.is_halted() && !draining_hedge {
                if let Some(err) = outer_daily_loss_err.take() {
                    return Err(err);
                }
                bail!("halted live canary: {:?}", rt.engine.halt_reason());
            }

            if let Some(rx) = ws_rx.as_mut() {
                tokio::select! {
                    biased;
                    ev_opt = rx.recv() => {
                        match ev_opt {
                            Some(ev) => {
                                let ev_now_ms = tctx.clock.now_unix_ms();
                                let mut wctx = WsEventCtx {
                                    api: tctx.api,
                                    arcus_budget: &mut rt.arcus_budget,
                                    engine: &mut rt.engine,
                                    oms: &mut rt.oms,
                                    journal: tctx.journal,
                                    cursor: &mut rt.cursor,
                                    ws_state: &mut rt.ws_state,
                                };
                                handle_private_ws_event(
                                    &mut wctx,
                                    ev,
                                    ev_now_ms,
                                    tctx.max_skew_us,
                                    tctx.clock,
                                )
                                .await?;
                            }
                            None => {
                                rt.ws_state.mark_stream_interrupted(rt.cursor.last_fill_ts_us);
                                ws_rx = None;
                            }
                        }
                    }
                    _ = tokio::time::sleep(Duration::from_millis(tctx.cfg.poll_interval_ms)) => {}
                }
            } else {
                tokio::time::sleep(Duration::from_millis(tctx.cfg.poll_interval_ms)).await;
            }
        }
    }
    .await;

    if let Some(ws) = ws_handle.take() {
        ws.shutdown().await;
    }
    for (seq, mut disp) in rt.active_reservations.drain() {
        if rt.oms.get(seq).is_some() || journal.is_unresolved(&disp.client_id) {
            let _ = disp.disarm_guard();
        } else {
            let _ = disp.release_terminal("arcus_rh_shutdown");
        }
    }
    emit_latency_histogram_summary(
        "arcus_rh_turnover",
        &cfg.arcus_symbol,
        "shutdown",
        rt.gateway.latency_histogram(),
    );
    rt.gateway.shutdown().await;
    loop_result
}

pub(crate) async fn run_canary_live_with_api<C: Clock + 'static>(
    cfg: &ArcusRhTurnoverConfig,
    confirm_live_canary: bool,
    api: &dyn CanaryVenueApi,
    shutdown: impl Future<Output = &'static str>,
    opts: CanaryLoopOptions,
    clock: &C,
) -> Result<()> {
    cfg.validate_live_canary(confirm_live_canary)?;
    validate_l1_address_isolation(
        api.arcus_account().address(),
        &cfg.forbidden_shared_l1_addresses,
    )?;
    let mut journal = ExecutionJournal::open_and_check_restart(&cfg.journal_path)?;
    let mut lock_path = cfg.daily_loss_state_path.as_os_str().to_owned();
    lock_path.push(".lock");
    let _guard_lock = ProcessLockGuard::acquire(Path::new(&lock_path))?;

    let mut shm_reader = ShmReader::open(&cfg.bbo_shm_path, NUM_SYMBOLS)
        .with_context(|| format!("live canary requires BBO SHM at {}", cfg.bbo_shm_path))?;
    let depth_reader =
        super::super::shadow::depth::open_optional_depth_reader(&cfg.bbo_shm_path, NUM_SYMBOLS);

    let res = catch_unwind_result(
        "arcus_rh_turnover",
        &ShutdownLatch::new(),
        run_canary_live_inner_with_depth(
            cfg,
            &mut journal,
            api,
            &mut shm_reader,
            depth_reader.as_ref(),
            shutdown,
            opts,
            clock,
        ),
    )
    .await;
    if let Err(ref err) = res
        && err.downcast_ref::<StartupRejection>().is_none()
    {
        let audit = super::emergency::emergency_fail_safe_on_error(cfg, api, clock).await;
        let journal_ns = journal_ns_from_ms(clock.now_unix_ms()).unwrap_or(JournalNs(0));
        let _ = journal.write_shutdown_unverified_with_positions(
            err.to_string(),
            Some(turnover_shutdown_audit(
                audit.open_orders_arcus,
                audit.open_orders_rh,
                audit.arc_pos,
                audit.rh_pos,
            )),
            journal_ns,
        );
    }
    res
}

async fn build_live_venue_api(
    cfg: &ArcusRhTurnoverConfig,
    env_path: &Path,
) -> Result<(LiveVenueApi, SystemClock)> {
    let env_map = read_env_map(env_path)?;
    let (arc_account, arc_key, arc_idx, arc_addr) = parse_arcus_creds(&env_map)?;
    validate_env_l1_isolation(cfg, &arc_addr, &env_map)?;
    let (rh_account_idx, _rh_chain) = validate_lighter_rh_env(cfg, &env_map)?;
    let lighter_creds = LighterCredentials::from_env(|k| env_map.get(k).cloned())?;
    let lighter_key_indices = lighter_creds.all_api_key_indices();
    let expected_domain = if cfg.lighter_domain == "core" {
        LighterDomain::CoreMainnet
    } else {
        LighterDomain::RobinhoodMainnet
    };
    ensure!(
        lighter_creds.domain()? == expected_domain || cfg.network == "testnet",
        "Lighter credentials domain does not match lighter_domain '{}'",
        cfg.lighter_domain
    );

    let ws_domain = super::lighter_ws::ArcusLighterWs::resolve_lighter_domain(
        &cfg.network,
        &cfg.lighter_domain,
    )?;
    let _account_locks = crate::runtime::account_locks::lock_arcus_lighter_live(
        &cfg.network,
        arc_account.address(),
        arc_account.index(),
        ws_domain.lock_slug(),
        rh_account_idx,
        &lighter_key_indices,
        i32::try_from(cfg.lighter_rh_market_id).context("lighter_rh_market_id out of i32 range")?,
    )?;

    let arc_net = arcus_network(&cfg.network)?;
    let rh_url = lighter_hedge_base_url(&cfg.network, &cfg.lighter_domain)?;
    let http = build_http_client()?;
    let arc_info = ArcusInfo::new(arc_net)?;
    let arc_trading = Arc::new(ArcusTrading::new(
        arc_net,
        ArcusSigner::new(arc_key, &arc_addr, arc_idx)?,
    )?);
    let _ = arc_trading.warm_http().await;

    let waf_breaker = crate::exchanges::lighter::rest_guard::RestWafCircuitBreaker::new();
    let lighter_trading = LighterTrading::with_credentials_and_precision(
        cfg.lighter_rh_market_id,
        lighter_creds,
        cfg.lighter_static_precision.clone(),
        Some(&waf_breaker),
    )
    .await?
    .with_nonce_high_water_dir(cfg.resolved_nonce_high_water_dir())?;
    lighter_trading.validate_symbol(&cfg.symbol)?;
    lighter_trading
        .validate_precision(cfg.tick_size, cfg.lot_size)
        .context("lot_size/tick_size not representable on Lighter-RH")?;
    let lighter_ws = super::lighter_ws::ArcusLighterWs::spawn_for_live(
        ws_domain,
        rh_account_idx,
        cfg.lighter_rh_market_id,
        &lighter_trading,
        cfg.ws_first_execution,
        waf_breaker,
    )?;

    let arc_markets = arc_info.markets().await?;
    let arc_market: ArcusMarket = arc_markets
        .into_iter()
        .find(|m| {
            m.market_display_name
                .eq_ignore_ascii_case(&cfg.arcus_symbol)
        })
        .with_context(|| format!("unknown Arcus market {}", cfg.arcus_symbol))?;
    validate_arcus_market_preflight(
        &arc_market,
        cfg.clip_usd,
        Some(cfg.min_order_size),
        Some(cfg.min_notional_usd),
    )?;
    ensure_arcus_usd_quote(&arc_market)?;
    validate_lot_multiple(cfg.lot_size, arc_market.step_size, "Arcus stepSize")?;

    let clock = SystemClock;
    Ok((
        LiveVenueApi {
            _account_locks,
            arc_net,
            arc_account,
            arc_market,
            arc_info,
            arc_trading,
            lighter_trading,
            lighter_ws,
            http,
            rh_url,
            rh_account_idx,
            clock,
        },
        clock,
    ))
}

pub async fn run_flatten_once(
    config_path: &Path,
    env_path: &Path,
    confirm_live_canary: bool,
) -> Result<()> {
    let cfg = load_config(config_path)?;
    cfg.validate_live_canary(confirm_live_canary)?;
    let journal_lock_path = cfg.journal_path.with_extension("lock");
    let _process_lock = ProcessLockGuard::acquire(&journal_lock_path)?;
    let mut dl_lock_path = cfg.daily_loss_state_path.as_os_str().to_owned();
    dl_lock_path.push(".lock");
    let _dl_lock = ProcessLockGuard::acquire(Path::new(&dl_lock_path))?;

    let (api, clock) = build_live_venue_api(&cfg, env_path).await?;
    if cfg.ws_first_execution {
        for _ in 0..100 {
            if !api.rh_drain_ws_entry_blocked(clock.now_unix_ms()).await {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
    let audit = super::emergency::flatten_both_legs_once(&cfg, &api, &clock, 200, 200).await?;
    let _ = api.arcus_disarm_cancel_lease().await;
    println!(
        "{}",
        serde_json::to_string_pretty(&serde_json::json!({
            "mode": "flatten_once",
            "symbol": cfg.symbol,
            "arcus_symbol": cfg.arcus_symbol,
            "arc_pos": audit.arc_pos,
            "rh_pos": audit.rh_pos,
            "open_orders_arcus": audit.open_orders_arcus,
            "open_orders_rh": audit.open_orders_rh,
            "flattened_qty": audit.flattened_qty,
        }))?
    );
    Ok(())
}

pub async fn run_canary_live(
    config_path: &Path,
    env_path: &Path,
    confirm_live_canary: bool,
) -> Result<()> {
    let cfg = load_config(config_path)?;
    cfg.validate_live_canary(confirm_live_canary)?;
    let journal_lock_path = cfg.journal_path.with_extension("lock");
    let _process_lock = ProcessLockGuard::acquire(&journal_lock_path)?;
    let pin_core = std::env::var("ALEPH_PIN_CORE")
        .ok()
        .and_then(|v| v.parse::<usize>().ok());
    if let Err(err) = pin_current_thread_core(pin_core) {
        tracing::warn!(error = %err, "core affinity pinning skipped in live runner");
    }
    if let Err(err) = lock_current_memory() {
        tracing::warn!(error = %err, "mlockall(MCL_CURRENT) skipped in live runner");
    }

    let (api, clock) = build_live_venue_api(&cfg, env_path).await?;
    let (latch, os_shutdown) = spawn_shutdown_bridge()?;
    let (panic_tx, mut panic_rx) = tokio::sync::watch::channel(false);
    let _panic_guard = LivePanicHookGuard::install("arcus_rh_turnover", latch).with_watch(panic_tx);
    let shutdown = async move {
        tokio::pin!(os_shutdown);
        tokio::select! {
            biased;
            res = panic_rx.wait_for(|tripped| *tripped) => {
                if res.is_ok() {
                    "live_loop_panic"
                } else {
                    os_shutdown.await
                }
            }
            sig = &mut os_shutdown => sig,
        }
    };
    run_canary_live_with_api(
        &cfg,
        confirm_live_canary,
        &api,
        shutdown,
        CanaryLoopOptions::default(),
        &clock,
    )
    .await
}
