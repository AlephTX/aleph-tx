//! Unified shutdown/exit cleanup shared by signal, kill-switch, halt, and error paths.

use super::live_exec::{
    LiveExecCtx, flat_tol_for_step, flatten_residual_positions_live, sync_portfolio_ledger,
};
use super::reconcile::settle_shutdown_reservations_from_evidence_with_px;
use super::venues::{
    LighterAccountsResp, fetch_lighter_book, fetch_lighter_market_detail,
    fetch_live_books_with_lighter_url, parse_hl_market_position, parse_networks,
    validate_lighter_core_env_and_l1_isolation,
};
use super::{
    FlattenOutcome, ShmBookFeed, build_http_client, can_write_clean_shutdown, load_config,
    read_env_map,
};
use crate::exchange::{
    BatchAction, OrderParams as LighterOrderParams, OrderType as LighterOrderType,
    Side as LighterSide,
};
use crate::exchanges::hyperliquid::{
    CancelAction, CancelByCloidAction, CancelByCloidWire, CancelWire, HyperliquidInfo,
    HyperliquidSigner, HyperliquidTrading, OrderAction, OrderWire, PerpMarket as HlPerpMarket,
    PerpOrder, SharedNoncePool, TimeInForce as HlTif,
};
use crate::exchanges::lighter::trading::{LighterCredentials, LighterTrading};
use crate::execution::journal::ExecutionJournalRecord;
use crate::execution::types::JournalNs;
use crate::order_budget::SharedPortfolioGrossLedger;
use crate::runtime::live_dispatch::{
    decimal_to_price_ticks, decimal_to_size_lots, price_ticks_to_decimal, size_lots_to_decimal,
};
use crate::strategy::sequential_basis::{
    EntropyLighterConfig, SequentialLeg, SequentialLegConstraints,
};
use aleph_domain::{Clock, SystemClock};
use anyhow::{Context, Result};
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};

fn owned_hl_order(ctx: &LiveExecCtx<'_>, coin: &str, cloid: Option<&str>) -> bool {
    coin == ctx.handles.hl_market.asset.name
        && cloid.is_some_and(|id| {
            ctx.journal.is_unresolved(id)
                || ctx
                    .active_reservations
                    .get(id)
                    .is_some_and(|res| res.meta.leg == SequentialLeg::Entropy)
        })
}

/// Lighter COIs this process owns: reserved legs plus orders registered before local dispatch.
/// The tracker covers an order signed and journaled before its reservation recorded the COI.
pub(crate) fn owned_lighter_cois(
    reserved: impl IntoIterator<Item = i64>,
    tracked: BTreeSet<i64>,
) -> BTreeSet<i64> {
    let mut cois = tracked;
    cois.extend(reserved);
    cois.retain(|coi| *coi > 0);
    cois
}

/// Use exact local order identities. Both venue accounts can contain orders from other runners.
pub(crate) async fn cancel_owned_venue_orders(ctx: &LiveExecCtx<'_>) -> usize {
    let handles = ctx.handles;
    let mut cancel_errors = 0usize;
    let asset_id = handles.hl_market.asset_id;
    let mut cloids: BTreeSet<&str> = ctx
        .journal
        .unresolved_client_ids()
        .filter(|id| crate::execution::types::HyperliquidCloid::parse(id).is_ok())
        .collect();
    cloids.extend(
        ctx.active_reservations
            .iter()
            .filter(|(_, order)| order.meta.leg == SequentialLeg::Entropy)
            .map(|(id, _)| id.as_str()),
    );

    let mut cloid_wires = Vec::with_capacity(cloids.len());
    for cid in cloids {
        match CancelByCloidWire::new(asset_id, cid) {
            Ok(wire) => cloid_wires.push(wire),
            Err(err) => {
                tracing::error!(error = %err, "invalid local CLOID during shutdown");
                cancel_errors += 1;
            }
        }
    }
    for chunk in cloid_wires.chunks(100) {
        match CancelByCloidAction::new(chunk.to_vec()) {
            Ok(act) => {
                if let Err(err) = handles.hl_trading.cancel_by_cloid(&act).await {
                    tracing::error!(error = %err, "shutdown HL cancelByCloid failed");
                    cancel_errors += 1;
                }
            }
            Err(err) => {
                tracing::error!(error = %err, "failed to build HL CancelByCloidAction");
                cancel_errors += 1;
            }
        }
    }
    let owned_cois = owned_lighter_cois(
        ctx.active_reservations
            .values()
            .filter(|res| res.meta.leg == SequentialLeg::Lighter)
            .filter_map(|res| res.meta.lighter_coi),
        ctx.handles.lighter_tracker.locally_tracked_recovery_cois(),
    );
    match ctx.lighter_trading.get_active_orders().await {
        Ok(orders) => {
            let owned: Vec<_> = orders
                .into_iter()
                .filter(|o| o.client_order_index > 0 && owned_cois.contains(&o.client_order_index))
                .map(|o| o.order_index)
                .collect();
            for chunk in owned.chunks(50) {
                let actions = chunk.iter().copied().map(BatchAction::Cancel).collect();
                if let Err(err) = ctx.lighter_trading.execute_batch(actions).await {
                    tracing::error!(error = %err, "failed to cancel owned Lighter orders");
                    cancel_errors += 1;
                }
            }
        }
        Err(err) => {
            tracing::error!(error = %err, "failed to enumerate Lighter orders on shutdown");
            cancel_errors += 1;
        }
    }
    cancel_errors
}

#[cfg(test)]
pub(crate) fn verify_shutdown_venue_state(
    hl_open_res: Result<usize>,
    lt_open_res: Result<usize>,
    hl_pos_res: Result<Decimal>,
    lt_pos_res: Result<Decimal>,
    outcome: &mut FlattenOutcome,
) -> Option<(Decimal, Decimal)> {
    let default_tol = Decimal::new(1, 4);
    verify_shutdown_venue_state_with_tol(
        hl_open_res,
        lt_open_res,
        hl_pos_res,
        lt_pos_res,
        default_tol,
        default_tol,
        outcome,
    )
}

pub(crate) fn verify_shutdown_venue_state_with_tol(
    hl_open_res: Result<usize>,
    lt_open_res: Result<usize>,
    hl_pos_res: Result<Decimal>,
    lt_pos_res: Result<Decimal>,
    hl_tol: Decimal,
    lt_tol: Decimal,
    outcome: &mut FlattenOutcome,
) -> Option<(Decimal, Decimal)> {
    match hl_open_res {
        Ok(n) => outcome.unresolved_venue_open_orders += n,
        Err(err) => {
            tracing::error!(error = %err, "failed to verify Hyperliquid open orders on shutdown");
            outcome.venue_verify_errors += 1;
        }
    }
    match lt_open_res {
        Ok(n) => outcome.unresolved_venue_open_orders += n,
        Err(err) => {
            tracing::error!(error = %err, "failed to verify Lighter active orders on shutdown");
            outcome.venue_verify_errors += 1;
        }
    }
    match (hl_pos_res, lt_pos_res) {
        (Ok(inv_e), Ok(inv_l)) => {
            if inv_e.abs() > hl_tol
                || inv_l.abs() > lt_tol
                || outcome.unresolved_venue_open_orders > 0
            {
                outcome.residual_non_flat = true;
            }
            Some((inv_e, inv_l))
        }
        (hl_err, lt_err) => {
            if let Err(err) = hl_err {
                tracing::error!(error = %err, "failed to verify Hyperliquid position on shutdown");
            }
            if let Err(err) = lt_err {
                tracing::error!(error = %err, "failed to verify Lighter position on shutdown");
            }
            outcome.venue_verify_errors += 1;
            outcome.residual_non_flat = true;
            None
        }
    }
}

pub(crate) async fn verify_and_settle_shutdown_venues(
    ctx: &mut LiveExecCtx<'_>,
    cfg: &EntropyLighterConfig,
    outcome: &mut FlattenOutcome,
    now_ms: u64,
) -> u64 {
    let (hl_open_res, lt_open_res) = tokio::join!(
        ctx.handles
            .hl_info
            .open_orders_for_dex(&ctx.handles.hl_account, &cfg.hl_dex),
        ctx.lighter_trading.get_active_orders(),
    );

    let owned_hl_open = hl_open_res.as_ref().map(|orders| {
        let mut owned = 0usize;
        let mut foreign = 0usize;
        for ord in orders {
            if owned_hl_order(ctx, &ord.coin, ord.cloid.as_deref()) {
                owned += 1;
            } else {
                foreign += 1;
            }
        }
        if foreign > 0 {
            tracing::warn!(
                foreign,
                hl_coin = %cfg.hl_coin,
                "foreign HL open orders observed on shared account during shutdown; leaving untouched"
            );
        }
        owned
    });

    let mut hl_lookups = HashMap::new();
    let mut lt_cois = BTreeSet::new();
    for (cid, res) in ctx.active_reservations.iter() {
        match res.meta.leg {
            SequentialLeg::Entropy => {
                match ctx
                    .handles
                    .hl_info
                    .order_by_client_id(&ctx.handles.hl_account, cid)
                    .await
                {
                    Ok(lookup) => {
                        hl_lookups.insert(cid.clone(), lookup);
                    }
                    Err(err) => {
                        tracing::error!(error = %err, client_id = cid, "shutdown HL order_by_client_id failed; retaining reservation");
                    }
                }
            }
            SequentialLeg::Lighter => {
                if let Some(coi) = res.meta.lighter_coi.filter(|&id| id > 0) {
                    lt_cois.insert(coi);
                }
            }
        }
    }
    let lt_history = if lt_cois.is_empty() {
        Some(Vec::new())
    } else {
        let cois: Vec<i64> = lt_cois.into_iter().collect();
        match ctx
            .lighter_trading
            .account_orders_by_client_ids(&cois)
            .await
        {
            Ok(records) => Some(records),
            Err(err) => {
                tracing::error!(error = %err, "shutdown Lighter accountOrders lookup failed; retaining Lighter reservations");
                None
            }
        }
    };

    let (dex_state_res, lt_pos_ev_res) = tokio::join!(
        ctx.handles
            .hl_info
            .account_state_for_dex(&ctx.handles.hl_account, &cfg.hl_dex),
        ctx.lighter_trading.position_evidence(),
    );
    if !ctx.active_reservations.is_empty() {
        let pos_audit = ctx.engine.position_audit();
        let journal = &mut *ctx.journal;
        let owned = &mut ctx.owned;
        let clock = ctx.clock;
        let lighter_trading = ctx.lighter_trading;
        let wm_guard = &mut *ctx.watermark_guard;
        let hl_state_time = dex_state_res.as_ref().ok().map(|s| s.time).unwrap_or(0);
        let lt_pos_ok = lt_pos_ev_res.as_ref().ok();
        let _ = settle_shutdown_reservations_from_evidence_with_px(
            ctx.active_reservations,
            &cfg.hl_coin,
            hl_open_res.as_deref().ok(),
            dex_state_res.as_ref().ok(),
            &hl_lookups,
            lt_open_res.as_deref().ok(),
            lt_pos_ok,
            lt_history.as_deref(),
            |meta, filled, avg_px, status| {
                let order_id = match meta.leg {
                    SequentialLeg::Entropy => {
                        if hl_state_time > 0 {
                            wm_guard.advance_entropy_verified(hl_state_time);
                        }
                        meta.hl_oid.map(|id| id.to_string())
                    }
                    SequentialLeg::Lighter => {
                        if let (Some(coi), Some(pos_ev)) =
                            (meta.lighter_coi.filter(|&id| id > 0), lt_pos_ok)
                        {
                            lighter_trading.confirm_tracker_order_terminal(
                                coi,
                                filled,
                                pos_ev.position,
                            )?;
                            if let Some(t) = pos_ev.transaction_time {
                                wm_guard.advance_lighter(t);
                            }
                        }
                        meta.lighter_coi.map(|id| id.to_string())
                    }
                };
                journal.append(&ExecutionJournalRecord::IntentTerminal {
                    client_id: meta.client_id.clone(),
                    order_id,
                    status: format!("shutdown_reconciled:{status}"),
                    filled_qty: filled.to_string(),
                    avg_price: avg_px.map(|p| p.to_string()),
                    journal_ns: JournalNs(clock.now_unix_ns()),
                    positions: Some(pos_audit.clone()),
                })?;
                owned.record(meta.leg, meta.is_buy, filled);
                Ok(())
            },
        );
    }

    let hl_pos_res = dex_state_res
        .as_ref()
        .map_err(|err| anyhow::anyhow!("{err:#}"))
        .and_then(|st| parse_hl_market_position(st, &cfg.hl_coin));
    let lt_pos_res = lt_pos_ev_res
        .as_ref()
        .map(|p| p.position)
        .map_err(|err| anyhow::anyhow!("{err:#}"));
    let verify_ms = ctx.clock.now_unix_ms().max(now_ms);
    let e_tol = flat_tol_for_step(ctx.handles.constraints.entropy_step_size());
    let l_tol = flat_tol_for_step(ctx.handles.constraints.lighter_step_size());
    if let Some((inv_e, inv_l)) = verify_shutdown_venue_state_with_tol(
        owned_hl_open.map_err(|e| anyhow::anyhow!("{e:#}")),
        lt_open_res
            .as_ref()
            .map(|v| v.len())
            .map_err(|e| anyhow::anyhow!("{e:#}")),
        hl_pos_res,
        lt_pos_res,
        e_tol,
        l_tol,
        outcome,
    ) {
        let raw_hl_time_ms = dex_state_res.as_ref().ok().map(|s| s.time).unwrap_or(0);
        let lt_tx_time = lt_pos_ev_res.as_ref().ok().and_then(|p| p.transaction_time);
        match ctx.watermark_guard.accept_refresh_with_positions(
            raw_hl_time_ms,
            Some(inv_e),
            lt_tx_time,
            !ctx.active_reservations.is_empty(),
        ) {
            super::reconcile_watermark::RefreshDecision::Accept { .. } => {
                ctx.engine
                    .reconcile_positions(inv_e, inv_l, verify_ms, verify_ms, verify_ms);
            }
            rejected => {
                tracing::error!(
                    ?rejected,
                    hl_time = raw_hl_time_ms,
                    lt_tx_time = ?lt_tx_time,
                    "shutdown venue snapshot rejected by watermark guard; preserving confirmed exposure and withholding clean_shutdown"
                );
                outcome.venue_verify_errors += 1;
                outcome.residual_non_flat = true;
            }
        }
    }
    verify_ms
}

pub(crate) enum LiveLoopExit {
    SignalShutdown,
    KillSwitch(PathBuf),
    AbnormalError(anyhow::Error),
}

pub(crate) async fn shutdown_flatten_if_needed(
    shm_feed: &mut Option<ShmBookFeed>,
    ctx: &mut LiveExecCtx<'_>,
    cfg: &EntropyLighterConfig,
    portfolio: Option<&(SharedPortfolioGrossLedger, String, f64)>,
    cached_hl_market: &HlPerpMarket,
    now_ms: u64,
) -> FlattenOutcome {
    let e_tol = flat_tol_for_step(ctx.handles.constraints.entropy_step_size());
    let l_tol = flat_tol_for_step(ctx.handles.constraints.lighter_step_size());
    let mut outcome = FlattenOutcome {
        cancel_errors: cancel_owned_venue_orders(ctx).await,
        ..FlattenOutcome::default()
    };
    let mut verify_ms = verify_and_settle_shutdown_venues(ctx, cfg, &mut outcome, now_ms).await;
    for _ in 0..2 {
        let reducible_e = ctx
            .owned
            .reducible(SequentialLeg::Entropy, ctx.engine.inv_entropy());
        let reducible_l = ctx
            .owned
            .reducible(SequentialLeg::Lighter, ctx.engine.inv_lighter());
        if outcome.venue_verify_errors != 0
            || outcome.cancel_errors != 0
            || outcome.flatten_errors != 0
            || outcome.unresolved_venue_open_orders != 0
            || !ctx.active_reservations.is_empty()
            || ctx.journal.unresolved_count() != 0
            || (reducible_e.abs() <= e_tol && reducible_l.abs() <= l_tol)
        {
            break;
        }
        match fetch_live_books_with_lighter_url(
            shm_feed,
            ctx.handles,
            ctx.lighter_trading.rest_base_url(),
            cfg,
            verify_ms,
            ctx.clock,
        )
        .await
        {
            Ok((eb, lb)) => {
                flatten_residual_positions_live(ctx, cfg, &eb, &lb, verify_ms, &mut outcome).await;
                outcome.residual_non_flat = false;
                verify_ms =
                    verify_and_settle_shutdown_venues(ctx, cfg, &mut outcome, verify_ms).await;
            }
            Err(err) => {
                tracing::error!(error = %err, "book fetch failed during verified shutdown flatten");
                outcome.flatten_errors += 1;
            }
        }
    }
    if ctx.owned.net(SequentialLeg::Entropy).abs() > e_tol
        || ctx.owned.net(SequentialLeg::Lighter).abs() > l_tol
    {
        outcome.residual_non_flat = true;
    }

    if outcome.cancel_errors == 0
        && outcome.flatten_errors == 0
        && outcome.venue_verify_errors == 0
        && outcome.unresolved_venue_open_orders == 0
        && !outcome.residual_non_flat
        && ctx.active_reservations.is_empty()
        && ctx.journal.unresolved_count() == 0
    {
        let ref_px = cached_hl_market.oracle_price.to_f64().unwrap_or(0.0);
        sync_portfolio_ledger(portfolio, ctx.engine, ref_px, verify_ms);
    }
    outcome
}

/// Unified live shutdown/exit handler shared identically by signal shutdown,
/// kill-switch activation, HaltAndFlatten, lost acks, and loop errors.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn finalize_live_shutdown(
    shm_feed: &mut Option<ShmBookFeed>,
    ctx: &mut LiveExecCtx<'_>,
    cfg: &EntropyLighterConfig,
    portfolio: Option<&(SharedPortfolioGrossLedger, String, f64)>,
    cached_hl_market: &HlPerpMarket,
    session_epoch: u16,
    exit_reason: LiveLoopExit,
) -> Result<()> {
    let outcome = shutdown_flatten_if_needed(
        shm_feed,
        ctx,
        cfg,
        portfolio,
        cached_hl_market,
        ctx.clock.now_unix_ms(),
    )
    .await;
    let remaining_unresolved = (ctx.engine.oms().active_order_count()
        + ctx.active_reservations.len())
    .max(ctx.journal.unresolved_count());
    let clean_flat_verified = can_write_clean_shutdown(
        ctx.engine.inv_entropy(),
        ctx.engine.inv_lighter(),
        remaining_unresolved,
        Some(&outcome),
    );
    match exit_reason {
        LiveLoopExit::SignalShutdown if clean_flat_verified => {
            ctx.journal.append(&ExecutionJournalRecord::CleanShutdown {
                session_epoch,
                journal_ns: JournalNs(ctx.clock.now_unix_ns()),
            })?;
            eprintln!(
                "{}",
                serde_json::json!({"mode": "canary", "event": "clean_shutdown"})
            );
            Ok(())
        }
        LiveLoopExit::SignalShutdown => {
            let reason = format!(
                "shutdown with unverified residual inventory or incomplete flatten: {outcome:?}"
            );
            let _ = ctx
                .journal
                .append(&ExecutionJournalRecord::ShutdownUnverified {
                    session_epoch,
                    reason: reason.clone(),
                    unresolved_count: remaining_unresolved,
                    journal_ns: JournalNs(ctx.clock.now_unix_ns()),
                    positions: Some(ctx.engine.position_audit()),
                });
            anyhow::bail!("{reason}")
        }
        LiveLoopExit::KillSwitch(ks_path) => {
            let reason = format!(
                "kill switch file detected (clean_flat_verified={clean_flat_verified}): {}",
                ks_path.display()
            );
            let _ = ctx
                .journal
                .append(&ExecutionJournalRecord::ShutdownUnverified {
                    session_epoch,
                    reason: reason.clone(),
                    unresolved_count: remaining_unresolved,
                    journal_ns: JournalNs(ctx.clock.now_unix_ns()),
                    positions: Some(ctx.engine.position_audit()),
                });
            eprintln!(
                "{}",
                serde_json::json!({
                    "mode": "canary",
                    "event": "kill_switch_triggered",
                    "path": ks_path.display().to_string(),
                    "clean_flat_verified": clean_flat_verified,
                    "cancel_errors": outcome.cancel_errors,
                    "flatten_errors": outcome.flatten_errors,
                    "residual_non_flat": outcome.residual_non_flat,
                })
            );
            anyhow::bail!("{reason}")
        }
        LiveLoopExit::AbnormalError(err) => {
            let _ = ctx
                .journal
                .append(&ExecutionJournalRecord::ShutdownUnverified {
                    session_epoch,
                    reason: err.to_string(),
                    unresolved_count: remaining_unresolved,
                    journal_ns: JournalNs(ctx.clock.now_unix_ns()),
                    positions: Some(ctx.engine.position_audit()),
                });
            Err(err)
        }
    }
}

/// Cancels open orders and flattens any residual paired/unpaired position on `cfg.hl_coin` and
/// `cfg.lighter_market_id` via reduce-only IOCs, printing a redacted JSON summary.
pub async fn run_flatten_once(
    config_path: &Path,
    env_path: &Path,
    clock: &SystemClock,
) -> Result<()> {
    let cfg = load_config(config_path)?;
    let env_map = read_env_map(env_path)?;
    let hl_master = env_map
        .get("HYPERLIQUID_ACCOUNT_ADDRESS")
        .filter(|s| !s.is_empty())
        .context("missing HYPERLIQUID_ACCOUNT_ADDRESS")?
        .clone();
    let hl_vault = env_map
        .get("HYPERLIQUID_VAULT_ADDRESS")
        .filter(|s| !s.trim().is_empty())
        .cloned();
    let hl_account = hl_vault.clone().unwrap_or_else(|| hl_master.clone());
    let hl_key_hex = env_map
        .get("HYPERLIQUID_AGENT_PRIVATE_KEY")
        .filter(|s| !s.is_empty())
        .context("missing HYPERLIQUID_AGENT_PRIVATE_KEY")?;
    let hl_signer = HyperliquidSigner::from_private_key(hl_key_hex)
        .map_err(|_| anyhow::anyhow!("invalid HYPERLIQUID_AGENT_PRIVATE_KEY"))?;
    let (lighter_creds, _) =
        validate_lighter_core_env_and_l1_isolation(&cfg, &env_map, &hl_account)?;
    let (hl_net, lighter_domain) = parse_networks(&cfg.network)?;

    let hl_info = HyperliquidInfo::new(hl_net)?;
    hl_info.validate_agent(&hl_signer, &hl_master).await?;
    let http = build_http_client()?;
    let lt_creds_live = LighterCredentials::from_env(|k| env_map.get(k).cloned())?;
    let mut lt_client =
        LighterTrading::with_credentials(cfg.lighter_market_id, lt_creds_live).await?;
    lt_client.validate_symbol(&cfg.lighter_symbol)?;
    let lighter_tracker = std::sync::Arc::new(crate::order_tracker::OrderTracker::new());

    let (hl_markets, lighter_detail, hl_open, dex_state, lt_acct_resp, lt_open) = tokio::try_join!(
        hl_info.perpetual_markets(Some(&cfg.hl_dex)),
        fetch_lighter_market_detail(&http, lighter_domain.rest_url(), cfg.lighter_market_id),
        hl_info.open_orders_for_dex(&hl_account, &cfg.hl_dex),
        hl_info.account_state_for_dex(&hl_account, &cfg.hl_dex),
        async {
            let url = format!(
                "{}/api/v1/account?by=index&value={}",
                lighter_domain.rest_url(),
                lighter_creds.account_index()
            );
            let resp: LighterAccountsResp = http
                .get(url)
                .send()
                .await?
                .error_for_status()?
                .json()
                .await?;
            Ok::<_, anyhow::Error>(resp)
        },
        lt_client.get_active_orders(),
    )?;
    anyhow::ensure!(
        lighter_detail
            .symbol
            .eq_ignore_ascii_case(&cfg.lighter_symbol),
        "Lighter Core market {} symbol mismatch",
        cfg.lighter_market_id
    );
    let hl_market = hl_markets
        .into_iter()
        .find(|m| m.asset.name == cfg.hl_coin)
        .with_context(|| format!("unknown Entropy market {}", cfg.hl_coin))?;
    let constraints = SequentialLegConstraints::from_markets(
        &hl_market.asset,
        lighter_detail.size_decimals,
        lighter_detail.price_decimals,
    )?;

    let before_inv_hl = parse_hl_market_position(&dex_state, &cfg.hl_coin)?;
    let lt_acct = lt_acct_resp
        .accounts
        .into_iter()
        .find(|a| a.index == lighter_creds.account_index())
        .context("Lighter Core account missing from /api/v1/account")?;
    let before_inv_lt: Decimal = lt_acct
        .positions
        .iter()
        .find(|p| p.market_id == cfg.lighter_market_id)
        .map(|p| -> Result<Decimal> { Ok(p.position.parse::<Decimal>()? * Decimal::from(p.sign)) })
        .transpose()?
        .unwrap_or(Decimal::ZERO);
    lighter_tracker.force_sync_position(before_inv_lt.to_f64().unwrap_or(0.0));
    lt_client.set_order_tracker(lighter_tracker);

    let hl_trading = HyperliquidTrading::with_shared_nonce(
        hl_info.clone(),
        hl_signer,
        hl_vault,
        SharedNoncePool::default(),
    )?;
    let hl_cancels: Vec<_> = hl_open
        .iter()
        .filter(|o| o.coin == cfg.hl_coin)
        .map(|o| CancelWire {
            a: hl_market.asset_id,
            o: o.oid,
        })
        .collect();
    for chunk in hl_cancels.chunks(100) {
        let _ = hl_trading
            .cancel_orders(&CancelAction::new(chunk.to_vec())?)
            .await?;
    }
    let lt_cancels: Vec<_> = lt_open
        .iter()
        .map(|o| BatchAction::Cancel(o.order_index))
        .collect();
    for chunk in lt_cancels.chunks(50) {
        let _ = lt_client.execute_batch(chunk.to_vec()).await?;
    }

    let e_tol = flat_tol_for_step(constraints.entropy_step_size());
    let l_tol = flat_tol_for_step(constraints.lighter_step_size());
    let slip = Decimal::from_f64_retain(cfg.orphan_unwind.flatten_slippage_bps / 10_000.0)
        .unwrap_or(Decimal::new(15, 4));
    if before_inv_hl.abs() > e_tol {
        let book = hl_info.l2_book(&cfg.hl_coin).await?;
        let is_buy = before_inv_hl < Decimal::ZERO;
        let raw_px = if is_buy {
            book.bbo.ask * (Decimal::ONE + slip)
        } else {
            book.bbo.bid * (Decimal::ONE - slip)
        };
        let cid = crate::execution::types::HyperliquidCloid::format(9999, clock.now_unix_ms())
            .to_string();
        let ord = hl_market.asset.normalize_order(PerpOrder {
            is_buy,
            limit_price: raw_px,
            size: before_inv_hl.abs(),
            reduce_only: true,
            time_in_force: HlTif::Ioc,
            client_order_id: Some(cid),
        })?;
        let wire = OrderWire::new(hl_market.asset_id, &hl_market.asset, &ord)?;
        let _ = hl_trading
            .submit_orders(&OrderAction::new(vec![wire])?)
            .await?;
    }
    if before_inv_lt.abs() > l_tol {
        let lb = fetch_lighter_book(
            &http,
            lighter_domain.rest_url(),
            cfg.lighter_market_id,
            clock,
        )
        .await?;
        let is_buy = before_inv_lt < Decimal::ZERO;
        let raw_px = if is_buy {
            lb.ask_px * (Decimal::ONE + slip)
        } else {
            lb.bid_px * (Decimal::ONE - slip)
        };
        let px_ticks = decimal_to_price_ticks(raw_px, constraints.lighter_tick_size(), !is_buy)?;
        let lots = decimal_to_size_lots(before_inv_lt.abs(), constraints.lighter_step_size())?;
        let norm_px = price_ticks_to_decimal(px_ticks, constraints.lighter_tick_size())?;
        let norm_qty = size_lots_to_decimal(lots, constraints.lighter_step_size())?;
        let _ = lt_client
            .place_order(LighterOrderParams {
                side: if is_buy {
                    LighterSide::Buy
                } else {
                    LighterSide::Sell
                },
                size: norm_qty.to_f64().context("Lighter qty overflow")?,
                price: norm_px.to_f64().context("Lighter price overflow")?,
                order_type: LighterOrderType::Ioc,
                reduce_only: true,
            })
            .await?;
    }

    tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
    let (after_dex, after_hl_open, after_lt_pos, after_lt_open) = tokio::try_join!(
        hl_info.account_state_for_dex(&hl_account, &cfg.hl_dex),
        hl_info.open_orders_for_dex(&hl_account, &cfg.hl_dex),
        lt_client.position_evidence(),
        lt_client.get_active_orders(),
    )?;
    let after_inv_hl = parse_hl_market_position(&after_dex, &cfg.hl_coin)?;
    let after_inv_lt = after_lt_pos.position;
    let hl_open_orders = after_hl_open
        .iter()
        .filter(|o| o.coin == cfg.hl_coin)
        .count();
    let lt_open_orders = after_lt_open.len();
    let flat_verified = after_inv_hl.abs() <= e_tol
        && after_inv_lt.abs() <= l_tol
        && hl_open_orders == 0
        && lt_open_orders == 0;
    println!(
        "{}",
        serde_json::to_string_pretty(&serde_json::json!({
            "before_inv_hl": before_inv_hl.to_string(),
            "before_inv_lt": before_inv_lt.to_string(),
            "after_inv_hl": after_inv_hl.to_string(),
            "after_inv_lt": after_inv_lt.to_string(),
            "hl_open_orders": hl_open_orders,
            "lt_open_orders": lt_open_orders,
            "flat_verified": flat_verified,
        }))?
    );
    anyhow::ensure!(flat_verified, "venues not yet flat after --flatten-once");
    Ok(())
}
