//! Preflight, check, and fail-closed shutdown for single-process multi-symbol
//! `Arcus <-> TradeXYZ` portfolio mode.

use super::live_shutdown::{
    finish_shutdown_verification, is_graceful_signal, poll_shutdown_open_orders_settled,
};
use super::portfolio_config::ArcusXyzPortfolioConfig;
use super::portfolio_state::fetch_portfolio_account_batch;
use super::preflight::{
    LiveHandles, ensure_account_time, ensure_preflight_tail_risk, validate_flat_start,
};
use super::risk::{account_locks, account_scopes};
use super::venues::ARCUS_DMS_TRACK_ID;
use super::{parse_networks, read_env, resolve_hl_trading_account};
use crate::exchanges::arcus::{
    Account as ArcusAccount, ArcusInfo, ArcusSigner, ArcusTrading, Market as ArcusMarket,
};
use crate::exchanges::hyperliquid::{
    CancelAction, CancelWire, HyperliquidInfo, HyperliquidSigner, HyperliquidTrading,
    HyperliquidWsExecSession, PerpMarket, SharedNoncePool, aggregate_multi_dex_equity,
    aggregate_multi_dex_margin_used,
};
use crate::execution::CancelLeaseSupervisor;
use crate::runtime::app_harness::{PreflightReport, disarm_arcus_dms_lease};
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
use std::collections::{BTreeMap, HashSet};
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
    for slot in &resolved {
        let arc_open = arc_info
            .complete_market_open_orders(&arc_account, slot.arc_market.market_id, 1000)
            .await?;
        ensure!(
            arc_open.is_empty(),
            "refusing portfolio startup with {} open Arcus orders on {}",
            arc_open.len(),
            slot.cfg.arcus_symbol
        );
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
        hl_private_ws: None,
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
    let cancel_res = handles.arc_trading.cancel_all_acknowledged(None).await;
    let hl_coins: HashSet<&str> = slot_ids.iter().map(|(_, c, _)| c.as_str()).collect();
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
            let hl_open = handles
                .hl_info
                .open_orders_for_dex(&handles.hl_account, &p_cfg.base.hl_dex)
                .await?;
            let hl_n = hl_open
                .iter()
                .filter(|o| hl_coins.contains(o.coin.as_str()))
                .count();
            let mut arc_n = 0_usize;
            for (arc_mid, _, _) in slot_ids {
                let open = handles
                    .arc_info
                    .complete_market_open_orders(&handles.arc_account, *arc_mid, 1000)
                    .await?;
                arc_n += open.len();
            }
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
