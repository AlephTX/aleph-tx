//! Preflight, check, and fail-closed shutdown for single-process multi-symbol
//! `Arcus <-> TradeXYZ` portfolio mode.

use super::budget::record_multi_bucket_rate_limit;
use super::live_shutdown::{
    finish_shutdown_verification, is_graceful_signal, poll_shutdown_open_orders_settled,
};
use super::portfolio_config::ArcusXyzPortfolioConfig;
use super::portfolio_state::{
    PortfolioAccountBatch, PortfolioSlot, SharedPortfolioState, fetch_portfolio_account_batch,
};
use super::preflight::{
    LiveHandles, ensure_account_time, ensure_preflight_tail_risk, maybe_spawn_hl_private_ws,
    validate_flat_start,
};
use super::risk::{PersistentHaltGate, account_locks, account_scopes};
use super::venues::{ARCUS_DMS_TRACK_ID, BudgetVenue, tag_venue_err, venue_from_error};
use super::{parse_networks, read_env, resolve_hl_trading_account, utc_day_from_clock};
use crate::exchanges::arcus::{
    Account as ArcusAccount, ArcusInfo, ArcusSigner, ArcusTrading, HistoryWindow,
    Market as ArcusMarket,
};
use crate::exchanges::hyperliquid::{
    CancelAction, CancelWire, HyperliquidInfo, HyperliquidSigner, HyperliquidTrading,
    HyperliquidWsExecSession, PerpMarket, SharedNoncePool, aggregate_multi_dex_equity,
    aggregate_multi_dex_margin_used,
};
use crate::execution::{CancelLeaseSupervisor, DmsTrackStatus};
use crate::order_budget::looks_like_rate_limit_error;
use crate::runtime::app_harness::{
    PreflightReport, clock_to_monotonic_instant, disarm_arcus_dms_lease, renew_arcus_dms_lease,
};
use crate::runtime::runners::common_preflight::validate_arcus_market_preflight;
use crate::strategy::arcus_xyz_basis::{
    ArcusLegPnlTracker, ArcusXyzBasisConfig, BasisJournal, BasisJournalEvent, ShutdownDisposition,
    arcus_margin_snapshot, classify_shutdown, evaluate_arcus_xyz_topology_check,
    hl_margin_snapshot, parse_hl_market_position, validate_hl_market_preflight,
};
use crate::venues::{CapabilityAssetScope, audited_execution_capabilities};
use aleph_domain::{Clock, SystemClock};
use anyhow::{Context, Result, bail, ensure};
use ed25519_dalek::SigningKey;
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::sync::Mutex as AsyncMutex;

pub(super) struct ResolvedSlot {
    pub(super) cfg: ArcusXyzBasisConfig,
    pub(super) arc_market: ArcusMarket,
    pub(super) hl_market: PerpMarket,
}

/// Offline config check for multi-symbol portfolio profile.
pub fn run_portfolio_check<C: Clock>(config_path: &Path, clock: &C) -> Result<()> {
    let p_cfg = ArcusXyzPortfolioConfig::load(config_path)?;
    let caps = audited_execution_capabilities();
    let arc_cap = caps
        .iter()
        .find(|c| {
            c.venue_id == "arcus"
                && c.tier == "level_0"
                && c.asset_scope == CapabilityAssetScope::Equity
        })
        .context("missing audited Arcus Equity level_0 capability")?;
    let hl_cap = caps
        .iter()
        .find(|c| c.venue_id == "hyperliquid" && c.tier == "base")
        .context("missing audited Hyperliquid base capability")?;
    let now_ms = clock.now_unix_ms();
    let topo =
        evaluate_arcus_xyz_topology_check(arc_cap, hl_cap, true, now_ms, &p_cfg.base.tail_risk)?;
    let symbols: Vec<_> = p_cfg
        .symbols
        .iter()
        .map(|s| {
            let sc = p_cfg.symbol_config(s);
            json!({
                "arcus_symbol": sc.arcus_symbol,
                "hl_coin": sc.hl_coin,
                "shm_symbol_id": sc.shm_book_feed.symbol_id,
                "entry_bp": sc.entry_bp,
                "exit_bp": sc.exit_bp,
                "clip_usd": sc.clip_usd,
                "max_notional_usd": sc.max_notional_usd,
                "roundtrip_fee_bps": sc.total_roundtrip_fee_bps(),
                "edge_bounded_min_net_bps": sc.oneleg_recovery.leg1_edge_bounded_min_net_bps,
            })
        })
        .collect();
    println!(
        "{}",
        serde_json::to_string_pretty(&json!({
            "mode": "portfolio_check",
            "status": "OK",
            "network": p_cfg.base.network,
            "hl_dex": p_cfg.base.hl_dex,
            "portfolio_max_notional_usd": p_cfg.portfolio_max_notional_usd,
            "symbol_count": p_cfg.symbols.len(),
            "symbols": symbols,
            "topology": topo.topology,
        }))?
    );
    Ok(())
}

pub(super) async fn load_portfolio_and_preflight<C: Clock>(
    p_cfg: &ArcusXyzPortfolioConfig,
    env_path: &Path,
    live: bool,
    clock: &C,
) -> Result<(LiveHandles, Vec<ResolvedSlot>)> {
    let base = &p_cfg.base;
    let mut report = PreflightReport::new(
        "arcus_xyz_portfolio",
        base.network.clone(),
        if live {
            "portfolio_canary"
        } else {
            "portfolio_preflight"
        },
    );
    BasisJournal::check_clean_restart(&base.journal_path)?;
    report.push("journal_restart", true, "clean");
    let env_map = read_env(env_path)?;

    let arc_addr = env_map
        .get("ARCUS_ACCOUNT_ADDRESS")
        .context("missing ARCUS_ACCOUNT_ADDRESS")?;
    let arc_idx: u8 = env_map
        .get("ARCUS_ACCOUNT_INDEX")
        .map(String::as_str)
        .unwrap_or("0")
        .parse()
        .context("invalid ARCUS_ACCOUNT_INDEX")?;
    let arc_key_hex = env_map
        .get("ARCUS_API_PRIVATE_KEY")
        .context("missing ARCUS_API_PRIVATE_KEY")?;
    let mut arc_key_bytes = [0_u8; 32];
    hex::decode_to_slice(
        arc_key_hex.strip_prefix("0x").unwrap_or(arc_key_hex),
        &mut arc_key_bytes,
    )
    .map_err(|_| anyhow::anyhow!("ARCUS_API_PRIVATE_KEY must be a 32-byte hex signing key"))?;

    let hl_master = env_map
        .get("HYPERLIQUID_ACCOUNT_ADDRESS")
        .context("missing HYPERLIQUID_ACCOUNT_ADDRESS")?
        .clone();
    let (hl_vault, hl_account) = resolve_hl_trading_account(
        &hl_master,
        env_map.get("HYPERLIQUID_VAULT_ADDRESS").map(String::as_str),
    );
    let hl_using_vault = hl_vault.is_some();
    let hl_key_hex = env_map
        .get("HYPERLIQUID_AGENT_PRIVATE_KEY")
        .context("missing HYPERLIQUID_AGENT_PRIVATE_KEY")?;
    let hl_signer = HyperliquidSigner::from_private_key(hl_key_hex)
        .map_err(|_| anyhow::anyhow!("invalid HYPERLIQUID_AGENT_PRIVATE_KEY"))?;
    report.push("credentials", true, "arcus + hl credentials loaded");

    let (arc_net, hl_net) = parse_networks(&base.network)?;
    let arc_account = ArcusAccount::new(arc_addr, arc_idx)?;
    let scopes = account_scopes(&base.network, arc_addr, arc_idx, &hl_account);
    let locks = if live {
        account_locks(&scopes)?
    } else {
        Vec::new()
    };
    report.push(
        "account_locks",
        true,
        if live { "acquired" } else { "skipped_readonly" },
    );

    let arc_info = ArcusInfo::new(arc_net)?;
    let arc_trading = ArcusTrading::new(
        arc_net,
        ArcusSigner::new(SigningKey::from_bytes(&arc_key_bytes), arc_addr, arc_idx)?,
    )?;
    let _ = arc_trading.warm_http().await;
    let hl_info = HyperliquidInfo::new(hl_net)?;
    hl_info.validate_agent(&hl_signer, &hl_master).await?;
    let _ = hl_info.warm_http().await;
    let hl_trading = HyperliquidTrading::with_shared_nonce(
        hl_info.clone(),
        hl_signer,
        hl_vault,
        SharedNoncePool::default(),
    )?;
    let hl_ws_exec = if live {
        match HyperliquidWsExecSession::spawn(hl_net) {
            Ok(mut ws) => {
                let connected = ws.wait_connected(Duration::from_secs(3)).await;
                tracing::info!(
                    connected,
                    ws_url = ws.ws_url(),
                    "arcus_xyz_portfolio HL WS execution session initialized"
                );
                Some(Arc::new(AsyncMutex::new(ws)))
            }
            Err(err) => {
                tracing::warn!(error = %err, "portfolio HL WS spawn failed; continuing via REST");
                None
            }
        }
    } else {
        None
    };

    let (arc_markets, hl_markets) = tokio::try_join!(
        arc_info.markets(),
        hl_info.perpetual_markets((!base.hl_dex.is_empty()).then_some(base.hl_dex.as_str())),
    )?;
    let mut resolved = Vec::with_capacity(p_cfg.symbols.len());
    for spec in &p_cfg.symbols {
        let sc = p_cfg.symbol_config(spec);
        let arc_market = arc_markets
            .iter()
            .find(|m| m.market_display_name.eq_ignore_ascii_case(&sc.arcus_symbol))
            .cloned()
            .with_context(|| format!("unknown Arcus market {}", sc.arcus_symbol))?;
        validate_arcus_market_preflight(&arc_market, sc.clip_usd, None, None)?;
        ArcusLegPnlTracker::require_usd_quote(&arc_market.quote_asset)?;
        let hl_market = hl_markets
            .iter()
            .find(|m| m.asset.name == sc.hl_coin)
            .cloned()
            .with_context(|| format!("unknown HL market {}", sc.hl_coin))?;
        validate_hl_market_preflight(&hl_market, &sc)?;
        resolved.push(ResolvedSlot {
            cfg: sc,
            arc_market,
            hl_market,
        });
    }
    report.push(
        "markets",
        true,
        format!("{} symbol pairs verified", resolved.len()),
    );

    // Ensure `onlyIsolated` HIP-3 markets (e.g. NBIS/AMD/HOOD/CRWV) never sit at default 10x isolated
    // leverage, where a ~4% equity move can trigger liquidation despite ample free USDC collateral.
    if live {
        let dex_opt = (!base.hl_dex.is_empty()).then_some(base.hl_dex.as_str());
        if let Ok(only_iso) = hl_info.only_isolated_coins(dex_opt).await {
            for slot in &resolved {
                if only_iso.contains(slot.cfg.hl_coin.as_str()) {
                    let target_lev = (base.leverage.ceil() as u32)
                        .max(2)
                        .min(slot.hl_market.asset.max_leverage);
                    match hl_trading
                        .update_leverage(slot.hl_market.asset_id, false, target_lev)
                        .await
                    {
                        Ok(()) => tracing::info!(
                            coin = %slot.cfg.hl_coin,
                            asset_id = slot.hl_market.asset_id,
                            isolated_leverage = target_lev,
                            "portfolio_isolated_leverage_configured"
                        ),
                        Err(err) => tracing::warn!(
                            coin = %slot.cfg.hl_coin,
                            asset_id = slot.hl_market.asset_id,
                            isolated_leverage = target_lev,
                            error = %err,
                            "portfolio_isolated_leverage_update_warn"
                        ),
                    }
                }
            }
        }
    }

    let (hl_open, arc_positions, arc_summary, core_state, dex_state) = tokio::try_join!(
        hl_info.open_orders_for_dex(&hl_account, &base.hl_dex),
        arc_info.positions(&arc_account),
        arc_info.account(&arc_account),
        hl_info.account_state(&hl_account),
        hl_info.account_state_for_dex(&hl_account, &base.hl_dex),
    )?;
    let hl_coins: HashSet<&str> = resolved.iter().map(|s| s.cfg.hl_coin.as_str()).collect();
    let hl_target_open = hl_open
        .iter()
        .filter(|o| hl_coins.contains(o.coin.as_str()))
        .count();
    ensure!(
        hl_target_open == 0,
        "refusing portfolio startup with {hl_target_open} open HL orders on configured coins"
    );
    let arc_mids: HashSet<u16> = resolved.iter().map(|s| s.arc_market.market_id).collect();
    let arc_target_open =
        count_arcus_portfolio_open_orders(&arc_info, &arc_account, &arc_mids).await?;
    ensure!(
        arc_target_open == 0,
        "refusing portfolio startup with {arc_target_open} open Arcus orders on configured markets"
    );
    for slot in &resolved {
        let inv_arc = arc_positions
            .get(&slot.arc_market.market_id)
            .map(|p| p.size)
            .unwrap_or(Decimal::ZERO);
        let inv_xyz = parse_hl_market_position(&dex_state, &slot.cfg.hl_coin)?;
        validate_flat_start(inv_arc, inv_xyz).with_context(|| {
            format!(
                "non-flat startup on {}/{}",
                slot.cfg.arcus_symbol, slot.cfg.hl_coin
            )
        })?;
    }
    report.push(
        "flat_start",
        true,
        "all portfolio slots flat with 0 open orders",
    );
    ensure_account_time(base, clock.now_unix_ms(), core_state.time, dex_state.time)?;
    report.push("account_time", true, "fresh");
    tracing::info!("{}", report.summary_line());

    let hl_equity = aggregate_multi_dex_equity(&core_state, &[(&base.hl_dex, &dex_state)])?;
    let arc_used = (arc_summary.equity - arc_summary.free_collateral).max(Decimal::ZERO);
    let hl_used = aggregate_multi_dex_margin_used(&core_state, &[(&base.hl_dex, &dex_state)])?;
    let hl_private_ws = maybe_spawn_hl_private_ws(live, hl_net, &hl_account, base, "*").await;
    let first = resolved.first().context("portfolio requires >= 1 slot")?;
    let handles = LiveHandles {
        preflight_margins: [
            arcus_margin_snapshot(
                arc_summary.equity.to_f64().context("Arcus equity")?,
                arc_used.to_f64().context("Arcus margin")?,
                None,
            ),
            hl_margin_snapshot(
                hl_equity.to_f64().context("HL equity")?,
                hl_used.to_f64().context("HL margin")?,
                None,
            ),
        ],
        scopes,
        _account_locks: locks,
        arc_account,
        arc_account_index: arc_idx,
        arc_info,
        arc_trading,
        arc_market: first.arc_market.clone(),
        hl_account,
        hl_using_vault,
        hl_info,
        hl_trading,
        hl_ws_exec,
        hl_private_ws,
        hl_market: first.hl_market.clone(),
        inv_arc: Decimal::ZERO,
        inv_xyz: Decimal::ZERO,
        hl_equity,
        arc_equity: arc_summary.equity,
    };
    Ok((handles, resolved))
}

/// Live read-only preflight across all portfolio slots.
pub async fn run_portfolio_preflight<C: Clock>(
    config_path: &Path,
    env_path: &Path,
    clock: &C,
) -> Result<()> {
    let p_cfg = ArcusXyzPortfolioConfig::load(config_path)?;
    p_cfg.validate_canary_caps()?;
    let (handles, resolved) = load_portfolio_and_preflight(&p_cfg, env_path, false, clock).await?;
    let peg_snapshot = super::pegs::probe_once(
        p_cfg.base.live_peg_sources_enabled,
        p_cfg.base.tail_risk.max_future_skew_ms,
        clock,
    )
    .await?;
    let now_ms = clock.now_unix_ms();
    let risk = peg_snapshot.assess(now_ms, &handles.preflight_margins, &p_cfg.base.tail_risk)?;
    ensure_preflight_tail_risk(&risk)?;
    let syms: Vec<String> = resolved
        .iter()
        .map(|s| format!("{}/{}", s.cfg.arcus_symbol, s.cfg.hl_coin))
        .collect();
    println!(
        "{}",
        serde_json::to_string_pretty(&json!({
            "mode": "portfolio_preflight",
            "preflight": "OK",
            "network": p_cfg.base.network,
            "symbols": syms,
            "arc_equity": handles.arc_equity.to_string(),
            "hl_equity": handles.hl_equity.to_string(),
            "tail_risk_action": format!("{:?}", risk.action),
        }))?
    );
    Ok(())
}

/// Fail-closed single-request count of Arcus open orders across all configured portfolio markets.
///
/// Replaces O(N) per-market `/v1/openOrders?market=...` polling loops (which burst-429 at 27+
/// symbols) with one account-wide `/v1/openOrders?limit=1000` request while failing closed if the
/// response page reaches its 1000-row cap.
pub(super) async fn count_arcus_portfolio_open_orders(
    arc_info: &ArcusInfo,
    arc_account: &ArcusAccount,
    market_ids: &HashSet<u16>,
) -> Result<usize> {
    let open = arc_info
        .open_orders(
            arc_account,
            &HistoryWindow {
                limit: Some(1_000),
                ..HistoryWindow::default()
            },
        )
        .await
        .context("query Arcus open orders across portfolio")?;
    ensure!(
        open.len() < 1_000,
        "Arcus open orders page reached limit (1000); order absence is unverified"
    );
    Ok(open
        .iter()
        .filter(|o| market_ids.contains(&o.market_id))
        .count())
}

/// Fail-closed Arcus open-order cancellation for multi-symbol portfolio operations.
///
/// Queries `/v1/openOrders` first and cancels strictly per market that actually holds open orders,
/// avoiding Arcus's account-wide (`marketId = None`) fan-out `429 reason=account_partial` while
/// remaining strictly fail-closed on query errors or page truncation.
pub(super) async fn cancel_arcus_portfolio_open_orders(
    arc_info: &ArcusInfo,
    arc_trading: &ArcusTrading,
    arc_account: &ArcusAccount,
) -> Result<()> {
    let open = arc_info
        .open_orders(
            arc_account,
            &HistoryWindow {
                limit: Some(1_000),
                ..HistoryWindow::default()
            },
        )
        .await
        .context("query Arcus open orders before cancel")?;
    ensure!(
        open.len() < 1_000,
        "Arcus open orders page reached limit (1000); cannot safely enumerate markets to cancel"
    );
    if open.is_empty() {
        return Ok(());
    }
    let markets: BTreeSet<u16> = open.iter().map(|o| o.market_id).collect();
    for market_id in markets {
        arc_trading
            .cancel_all_acknowledged(Some(market_id))
            .await
            .with_context(|| format!("cancel Arcus open orders for market {market_id}"))?;
    }
    Ok(())
}

/// Fail-closed multi-symbol shutdown: cancels all Arcus markets and configured HL coins,
/// verifies all portfolio slots have 0 open orders and 0 positions, then disarms account-wide DMS.
#[allow(clippy::too_many_arguments)]
pub(super) async fn handle_portfolio_shutdown(
    sig: &str,
    p_cfg: &ArcusXyzPortfolioConfig,
    handles: &LiveHandles,
    slot_ids: &[(u16, String, u32)],
    journal: &BasisJournal,
    exposure_ledger: &Arc<aleph_exec::ExposureReservationLedger>,
    dms_supervisor: &mut CancelLeaseSupervisor,
    shutdown_done: &AtomicBool,
    clock: &SystemClock,
) -> Result<()> {
    shutdown_done.store(true, Ordering::Release);
    let cancel_res = cancel_arcus_portfolio_open_orders(
        &handles.arc_info,
        &handles.arc_trading,
        &handles.arc_account,
    )
    .await;
    let hl_coins: HashSet<&str> = slot_ids.iter().map(|(_, c, _)| c.as_str()).collect();
    let arc_mids: HashSet<u16> = slot_ids.iter().map(|(m, _, _)| *m).collect();
    let hl_asset_by_coin: BTreeMap<&str, u32> =
        slot_ids.iter().map(|(_, c, a)| (c.as_str(), *a)).collect();
    if let Ok(hl_open) = handles
        .hl_info
        .open_orders_for_dex(&handles.hl_account, &p_cfg.base.hl_dex)
        .await
    {
        let wires: Vec<CancelWire> = hl_open
            .iter()
            .filter_map(|o| {
                hl_asset_by_coin
                    .get(o.coin.as_str())
                    .map(|&a| CancelWire { a, o: o.oid })
            })
            .collect();
        if !wires.is_empty()
            && let Ok(action) = CancelAction::new(wires).map(|a| a.with_fast(true))
        {
            let _ = handles.hl_trading.cancel_orders(&action).await;
        }
    }
    let open_orders_res =
        poll_shutdown_open_orders_settled(10, Duration::from_millis(250), |_| async {
            let (hl_open, arc_n) = tokio::try_join!(
                handles
                    .hl_info
                    .open_orders_for_dex(&handles.hl_account, &p_cfg.base.hl_dex),
                count_arcus_portfolio_open_orders(
                    &handles.arc_info,
                    &handles.arc_account,
                    &arc_mids
                ),
            )?;
            let hl_n = hl_open
                .iter()
                .filter(|o| hl_coins.contains(o.coin.as_str()))
                .count();
            Ok((arc_n, hl_n))
        })
        .await;
    let rec_res = fetch_portfolio_account_batch(handles, &p_cfg.base.hl_dex, clock)
        .await
        .and_then(|batch| {
            let mut sum_arc = Decimal::ZERO;
            let mut sum_xyz = Decimal::ZERO;
            for (arc_mid, hl_coin, _) in slot_ids {
                let s = batch.snapshot_for(*arc_mid, hl_coin)?;
                sum_arc += s.inv_arc.abs();
                sum_xyz += s.inv_xyz.abs();
            }
            Ok((sum_arc, sum_xyz))
        });
    let allow_dms_disarm = is_graceful_signal(sig);
    let disp = finish_shutdown_verification(
        classify_shutdown(cancel_res.is_ok(), open_orders_res, rec_res),
        journal.unresolved_count(),
        exposure_ledger.reserved_lots().0,
        allow_dms_disarm,
        async {
            if p_cfg.base.require_arcus_cancel_lease {
                disarm_arcus_dms_lease(
                    &handles.arc_trading,
                    dms_supervisor,
                    ARCUS_DMS_TRACK_ID,
                    None,
                )
                .await?;
            }
            Ok(())
        },
    )
    .await;
    let now_ms = clock.now_unix_ms();
    match disp {
        ShutdownDisposition::Clean => {
            journal.append(&BasisJournalEvent::CleanShutdown { journal_ms: now_ms })?;
            println!(
                "{}",
                json!({
                    "mode": "portfolio_shutdown",
                    "signal": sig,
                    "shutdown_outcome": "clean",
                    "terminal_flat": true,
                })
            );
            Ok(())
        }
        other => {
            let reason = format!("{other:?}");
            journal.append(&BasisJournalEvent::ShutdownUnverified {
                reason: reason.clone(),
                cancel_ok: cancel_res.is_ok(),
                open_orders_arcus: None,
                open_orders_hl: None,
                inv_arc: None,
                inv_xyz: None,
                journal_ms: now_ms,
            })?;
            bail!("portfolio shutdown unverified ({reason}) after {sig}")
        }
    }
}

const PORTFOLIO_LEASE_RECOVERY_BASE_MS: u64 = 3_000;
const PORTFOLIO_LEASE_RECOVERY_MAX_MS: u64 = 15_000;

/// Maintains the account-wide Arcus DMS cancel lease for multi-symbol portfolio mode, including
/// fail-closed reconciliation & auto-recovery whenever a transient `/v1/scheduleCancel` error
/// invalidates the lease (so open positions continue evaluating `ExitPairIoc` uninterrupted while
/// entries automatically resume once Arcus is verified clean).
pub(super) async fn maintain_portfolio_cancel_lease<C: Clock>(
    p_cfg: &ArcusXyzPortfolioConfig,
    handles: &LiveHandles,
    slots: &[PortfolioSlot],
    shared: &mut SharedPortfolioState,
    mids: &mut BTreeMap<u16, Decimal>,
    clock: &C,
) -> Result<Option<PortfolioAccountBatch>> {
    if !p_cfg.base.require_arcus_cancel_lease {
        return Ok(None);
    }
    let now_inst = clock_to_monotonic_instant(clock);
    let today = utc_day_from_clock(clock);
    if shared
        .dms_supervisor
        .needs_renewal(ARCUS_DMS_TRACK_ID, now_inst)
    {
        match renew_arcus_dms_lease(
            &handles.arc_trading,
            &mut shared.dms_supervisor,
            ARCUS_DMS_TRACK_ID,
            None,
            clock,
            today,
        )
        .await
        {
            Ok(()) => {
                shared.consecutive_lease_errors = 0;
                shared.last_lease_recovery_mono_ns = None;
                shared.arcus_order_rate_limited = false;
                let _ = shared.order_budget.record_success("arcus");
            }
            Err(err) => {
                let err_msg = format!("{err:#}");
                if looks_like_rate_limit_error(&err_msg) {
                    shared.arcus_order_rate_limited = true;
                    let rl_ms = clock.now_unix_ms();
                    if record_multi_bucket_rate_limit(
                        BudgetVenue::Arcus,
                        "portfolio_cancel_lease_renew",
                        rl_ms,
                        &mut shared.order_budget,
                    ) {
                        let _ = shared.halt_gate.record_halt(
                            rl_ms as i64,
                            PersistentHaltGate::classify_error(&err_msg),
                        );
                        bail!("portfolio Arcus cancel_lease_renew rate limit halted");
                    }
                }
                tracing::warn!(
                    error = %err,
                    "portfolio DMS lease renewal failed; entering fail-closed recovery"
                );
            }
        }
    }
    let check_inst = clock_to_monotonic_instant(clock);
    let check_day = utc_day_from_clock(clock);
    match shared
        .dms_supervisor
        .status(ARCUS_DMS_TRACK_ID, check_inst, check_day)
    {
        Some(DmsTrackStatus::DailyFireLimitReached) => {
            let _ = shared.halt_gate.record_sticky_breach(
                clock.now_unix_ms() as i64,
                "portfolio_dms_daily_fire_limit_reached",
            );
            bail!("portfolio DMS daily fire limit reached");
        }
        Some(DmsTrackStatus::RequiresReconciliation) => {
            let now_mono = clock.now_monotonic_ns().0;
            let shift = shared.consecutive_lease_errors.saturating_sub(1).min(3);
            let backoff_ms = PORTFOLIO_LEASE_RECOVERY_BASE_MS
                .saturating_mul(1_u64 << shift)
                .min(PORTFOLIO_LEASE_RECOVERY_MAX_MS);
            if shared.last_lease_recovery_mono_ns.is_some_and(|prev| {
                now_mono.saturating_sub(prev) < backoff_ms.saturating_mul(1_000_000)
            }) {
                return Ok(None);
            }
            shared.last_lease_recovery_mono_ns = Some(now_mono);
            match recover_portfolio_cancel_lease(p_cfg, handles, slots, shared, mids, clock).await {
                Ok(batch) => {
                    shared.consecutive_lease_errors = 0;
                    shared.last_lease_recovery_mono_ns = None;
                    shared.arcus_order_rate_limited = false;
                    let _ = shared.order_budget.record_success("arcus");
                    tracing::info!("portfolio_cancel_lease_recovered");
                    Ok(Some(batch))
                }
                Err(err) => {
                    let msg = format!("{err:#}");
                    if looks_like_rate_limit_error(&msg)
                        && let Some(venue) = venue_from_error(&err)
                    {
                        let _ = record_multi_bucket_rate_limit(
                            venue,
                            "portfolio_cancel_lease_recovery",
                            clock.now_unix_ms(),
                            &mut shared.order_budget,
                        );
                    }
                    shared.consecutive_lease_errors =
                        shared.consecutive_lease_errors.saturating_add(1);
                    tracing::warn!(
                        error = %err,
                        consecutive = shared.consecutive_lease_errors,
                        next_retry_ms = PORTFOLIO_LEASE_RECOVERY_BASE_MS
                            .saturating_mul(1_u64 << shared.consecutive_lease_errors.saturating_sub(1).min(3))
                            .min(PORTFOLIO_LEASE_RECOVERY_MAX_MS),
                        "portfolio DMS lease recovery failed"
                    );
                    if shared.daily_loss.risk_scale() <= 0.0 {
                        return Err(err);
                    }
                    Ok(None)
                }
            }
        }
        _ => Ok(None),
    }
}

async fn recover_portfolio_cancel_lease<C: Clock>(
    p_cfg: &ArcusXyzPortfolioConfig,
    handles: &LiveHandles,
    slots: &[PortfolioSlot],
    shared: &mut SharedPortfolioState,
    mids: &mut BTreeMap<u16, Decimal>,
    clock: &C,
) -> Result<PortfolioAccountBatch> {
    cancel_arcus_portfolio_open_orders(
        &handles.arc_info,
        &handles.arc_trading,
        &handles.arc_account,
    )
    .await
    .map_err(|e| tag_venue_err(BudgetVenue::Arcus, e))
    .context("cancel Arcus open orders during portfolio lease recovery")?;
    let arc_open = handles
        .arc_info
        .open_orders(
            &handles.arc_account,
            &HistoryWindow {
                limit: Some(1_000),
                ..HistoryWindow::default()
            },
        )
        .await
        .map_err(|e| tag_venue_err(BudgetVenue::Arcus, e))
        .context("verify Arcus open orders cleared during portfolio lease recovery")?;
    ensure!(
        arc_open.is_empty(),
        "Arcus still has {} open order(s) during portfolio CancelLease recovery",
        arc_open.len()
    );
    let batch = fetch_portfolio_account_batch(handles, &p_cfg.base.hl_dex, clock).await?;
    for slot in slots {
        let snap = batch.snapshot_for(slot.arc_market.market_id, &slot.cfg.hl_coin)?;
        ensure!(
            snap.inv_arc == slot.engine.inv_arc() && snap.inv_xyz == slot.engine.inv_xyz(),
            "portfolio lease recovery position mismatch on {}: arc {}/{} xyz {}/{}",
            slot.cfg.arcus_symbol,
            snap.inv_arc,
            slot.engine.inv_arc(),
            snap.inv_xyz,
            slot.engine.inv_xyz()
        );
        if !mids.contains_key(&slot.arc_market.market_id)
            && let Some(last) = &slot.last_arc_snap
        {
            mids.insert(
                slot.arc_market.market_id,
                (last.bid_px + last.ask_px) / Decimal::TWO,
            );
        }
    }
    let (eq, _, _) = shared.basis.total_equity(batch.hl_equity, mids)?;
    shared.session_eq = eq;
    let today = utc_day_from_clock(clock);
    shared.daily_loss.check(eq, today)?;
    shared.dms_supervisor.mark_reconciled(ARCUS_DMS_TRACK_ID)?;
    renew_arcus_dms_lease(
        &handles.arc_trading,
        &mut shared.dms_supervisor,
        ARCUS_DMS_TRACK_ID,
        None,
        clock,
        today,
    )
    .await
    .map_err(|e| tag_venue_err(BudgetVenue::Arcus, e))?;
    Ok(batch)
}
