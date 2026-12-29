//! Explicit operator `--flatten-once` CLI implementation for `entropy_lighter`.

use super::live_exec::flat_tol_for_step;
use super::venues::{
    parse_hl_market_position, parse_networks, validate_lighter_core_env_and_l1_isolation,
};
use super::{build_http_client, load_config, read_env_map};
use crate::exchanges::hyperliquid::{
    CancelAction, CancelWire, ExecutionStatus, HyperliquidInfo, HyperliquidSigner,
    HyperliquidTrading, OrderAction, OrderWire, PerpOrder, SharedNoncePool, TimeInForce as HlTif,
};
use crate::exchanges::lighter::trading::{LighterCredentials, LighterTrading};
use crate::strategy::sequential_basis::SequentialLegConstraints;
use aleph_domain::{Clock, SystemClock};
use anyhow::{Context, Result};
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;
use std::path::Path;

const FLATTEN_ONCE_MAX_ATTEMPTS: usize = 3;
const FLATTEN_ONCE_SETTLE_POLLS: usize = 4;
const FLATTEN_ONCE_SETTLE_STEP: std::time::Duration = std::time::Duration::from_millis(400);

/// Cancels open orders and flattens any residual paired/unpaired position on `cfg.hl_coin` and
/// `cfg.lighter_market_id` via reduce-only IOCs, printing a redacted JSON summary.
pub async fn run_flatten_once(
    config_path: &Path,
    env_path: &Path,
    clock: &SystemClock,
) -> Result<()> {
    let cfg = load_config(config_path)?;
    let lock_path = cfg.journal_path.with_extension("lock");
    let _process_lock = crate::runtime::app_harness::ProcessLockGuard::acquire(&lock_path)?;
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
    let _host_locks = crate::runtime::account_locks::lock_hl_lighter_live(
        &cfg.network,
        &hl_account,
        Some(&hl_signer.address()),
        lighter_domain.lock_slug(),
        lighter_creds.account_index(),
        &lighter_creds.all_api_key_indices(),
        i32::try_from(cfg.lighter_market_id).context("lighter_market_id out of i32 range")?,
    )?;

    let hl_info = HyperliquidInfo::new(hl_net)?;
    hl_info.validate_agent(&hl_signer, &hl_master).await?;
    let http = build_http_client()?;
    let waf_breaker = crate::exchanges::lighter::rest_guard::RestWafCircuitBreaker::new();
    let lt_creds_live = LighterCredentials::from_env(|k| env_map.get(k).cloned())?;
    let mut lt_client = LighterTrading::with_credentials_and_precision(
        cfg.lighter_market_id,
        lt_creds_live,
        cfg.lighter_static_precision.clone(),
        Some(&waf_breaker),
    )
    .await?
    .with_nonce_high_water_dir(super::preflight::resolved_nonce_high_water_dir(&cfg))?;
    lt_client.validate_symbol(&cfg.lighter_symbol)?;
    let lighter_tracker = std::sync::Arc::new(crate::order_tracker::OrderTracker::new());
    let ws = super::ws_state::EntropyLighterWsBundle::spawn_live(
        &cfg,
        hl_net,
        &hl_account,
        lighter_domain,
        lighter_creds.account_index(),
        &lt_client,
        waf_breaker,
    )?;
    let _ = ws
        .wait_for_lighter_ws_ready(std::time::Duration::from_secs(5), clock)
        .await;

    let (hl_markets, lighter_detail, hl_open, dex_state, lt_pos_ev, lt_open) = tokio::try_join!(
        hl_info.perpetual_markets(Some(&cfg.hl_dex)),
        super::venues::resolve_lighter_market_detail(
            &http,
            lighter_domain.rest_url(),
            &cfg,
            Some(&ws.waf_breaker),
            clock.now_unix_ms()
        ),
        hl_info.open_orders_for_dex(&hl_account, &cfg.hl_dex),
        hl_info.account_state_for_dex(&hl_account, &cfg.hl_dex),
        ws.lighter_position_ws_or_rest(&lt_client, clock.now_unix_ms()),
        ws.lighter_open_orders_ws_or_rest(&lt_client, clock.now_unix_ms()),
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
    let before_inv_lt = lt_pos_ev.position;
    let lighter_tracker_ref = std::sync::Arc::clone(&lighter_tracker);
    lighter_tracker_ref.force_sync_position(before_inv_lt.to_f64().unwrap_or(0.0));
    lt_client.set_order_tracker(lighter_tracker);

    let hl_trading = HyperliquidTrading::with_shared_nonce(
        hl_info.clone(),
        hl_signer,
        hl_vault,
        SharedNoncePool::default(),
    )?;
    let e_tol = flat_tol_for_step(constraints.entropy_step_size());
    let l_tol = flat_tol_for_step(constraints.lighter_step_size());
    let base_slip_bps = cfg.orphan_unwind.flatten_slippage_bps.max(15.0);
    let mut cur_inv_hl = before_inv_hl;
    let mut cur_inv_lt = before_inv_lt;
    let mut cur_hl_open: Vec<_> = hl_open
        .into_iter()
        .filter(|o| o.coin == cfg.hl_coin)
        .collect();
    let mut cur_lt_open = lt_open;
    let mut attempts_run = 0usize;

    for attempt in 0..FLATTEN_ONCE_MAX_ATTEMPTS {
        if cur_inv_hl.abs() <= e_tol
            && cur_inv_lt.abs() <= l_tol
            && cur_hl_open.is_empty()
            && cur_lt_open.is_empty()
        {
            break;
        }
        attempts_run = attempt + 1;
        let hl_cancels: Vec<_> = cur_hl_open
            .iter()
            .map(|o| CancelWire {
                a: hl_market.asset_id,
                o: o.oid,
            })
            .collect();
        for chunk in hl_cancels.chunks(100) {
            // Keep fast=false here: flatten_cli cancels arbitrary external orders (potentially trigger orders).
            let _ = hl_trading
                .cancel_orders(&CancelAction::new(chunk.to_vec())?)
                .await?;
        }
        ws.cancel_lighter_orders_ws_or_rest(&lt_client, &cur_lt_open, clock.now_unix_ms())
            .await?;

        let attempt_slip_bps = (base_slip_bps * (1.0 + attempt as f64)).min(75.0);
        let slip =
            Decimal::from_f64_retain(attempt_slip_bps / 10_000.0).unwrap_or(Decimal::new(15, 4));
        if cur_inv_hl.abs() > e_tol {
            let book = hl_info.l2_book(&cfg.hl_coin).await?;
            let is_buy = cur_inv_hl < Decimal::ZERO;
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
                size: cur_inv_hl.abs(),
                reduce_only: true,
                time_in_force: HlTif::Ioc,
                client_order_id: Some(cid),
            })?;
            let wire = OrderWire::new(hl_market.asset_id, &hl_market.asset, &ord)?;
            let statuses = hl_trading
                .submit_orders(&OrderAction::new(vec![wire])?)
                .await?;
            for st in &statuses {
                if !matches!(st, ExecutionStatus::Filled { .. }) {
                    tracing::warn!(
                        attempt = attempts_run,
                        coin = %cfg.hl_coin,
                        status = ?st,
                        "HL reduce-only IOC did not fill immediately during --flatten-once"
                    );
                }
            }
        }
        if cur_inv_lt.abs() > l_tol {
            ws.flatten_lighter_residual_ioc(
                &lt_client,
                &http,
                lighter_domain.rest_url(),
                &cfg,
                &constraints,
                cur_inv_lt,
                slip,
                clock,
            )
            .await?;
        }

        for _ in 0..FLATTEN_ONCE_SETTLE_POLLS {
            tokio::time::sleep(FLATTEN_ONCE_SETTLE_STEP).await;
            let now_after = clock.now_unix_ms();
            let (after_dex, after_hl_open, after_lt_pos, after_lt_open) = tokio::try_join!(
                hl_info.account_state_for_dex(&hl_account, &cfg.hl_dex),
                hl_info.open_orders_for_dex(&hl_account, &cfg.hl_dex),
                ws.lighter_position_ws_or_rest(&lt_client, now_after),
                ws.lighter_open_orders_ws_or_rest(&lt_client, now_after),
            )?;
            cur_inv_hl = parse_hl_market_position(&after_dex, &cfg.hl_coin)?;
            cur_inv_lt = after_lt_pos.position;
            lighter_tracker_ref.force_sync_position(cur_inv_lt.to_f64().unwrap_or(0.0));
            cur_hl_open = after_hl_open
                .into_iter()
                .filter(|o| o.coin == cfg.hl_coin)
                .collect();
            cur_lt_open = after_lt_open;
            if cur_inv_hl.abs() <= e_tol
                && cur_inv_lt.abs() <= l_tol
                && cur_hl_open.is_empty()
                && cur_lt_open.is_empty()
            {
                break;
            }
        }
    }

    let hl_open_orders = cur_hl_open.len();
    let lt_open_orders = cur_lt_open.len();
    let flat_verified = cur_inv_hl.abs() <= e_tol
        && cur_inv_lt.abs() <= l_tol
        && hl_open_orders == 0
        && lt_open_orders == 0;
    println!(
        "{}",
        serde_json::to_string_pretty(&serde_json::json!({
            "before_inv_hl": before_inv_hl.to_string(),
            "before_inv_lt": before_inv_lt.to_string(),
            "after_inv_hl": cur_inv_hl.to_string(),
            "after_inv_lt": cur_inv_lt.to_string(),
            "hl_open_orders": hl_open_orders,
            "lt_open_orders": lt_open_orders,
            "attempts": attempts_run,
            "flat_verified": flat_verified,
        }))?
    );
    anyhow::ensure!(flat_verified, "venues not yet flat after --flatten-once");
    Ok(())
}
