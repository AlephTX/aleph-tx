//! Explicit operator emergency flatten + optional auditable journal reconciliation
//! for single-process multi-symbol `Arcus <-> TradeXYZ` portfolio mode.

use super::portfolio_config::ArcusXyzPortfolioConfig;
use super::portfolio_preflight::{
    cancel_arcus_portfolio_open_orders, count_arcus_portfolio_open_orders,
};
use super::portfolio_state::{FlatRecoveryOutcome, PortfolioEquityBasis, VerifiedArcusCloseFill};
use super::risk::{account_locks, account_scopes};
use super::{parse_networks, read_env, resolve_hl_trading_account};
use crate::exchanges::arcus::{
    Account as ArcusAccount, ArcusInfo, ArcusSigner, ArcusTrading, HistoryWindow, LimitOrder,
    Market as ArcusMarket, Side as ArcusSide, TimeInForce as ArcusTif,
};
use crate::exchanges::hyperliquid::{
    CancelAction, CancelWire, HyperliquidInfo, HyperliquidSigner, HyperliquidTrading, OrderAction,
    OrderWire, PerpMarket, PerpOrder, SharedNoncePool, TimeInForce as HlTif,
};
use crate::strategy::arcus_xyz_basis::{
    ArcusLegIntent, ArcusSubmitOutcome, BasisJournal, parse_hl_market_position,
    quantize_arcus_limit_price, verify_arcus_leg_terminal,
};
use aleph_domain::{Clock, JournalNs};
use aleph_exec::{ExecutionJournalRecord, ReconciledRecovery};
use anyhow::{Context, Result, bail, ensure};
use ed25519_dalek::SigningKey;
use rust_decimal::Decimal;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs;
use std::path::Path;
use std::time::Duration;

const MIN_FLATTEN_SLIPPAGE_BPS: f64 = 30.0;
const VERIFY_POLL_ROUNDS: usize = 8;
const VERIFY_POLL_DELAY_MS: u64 = 400;

struct FlattenSlot {
    arcus_symbol: String,
    hl_coin: String,
    arc_market: ArcusMarket,
    hl_market: PerpMarket,
    slippage_bps: f64,
}

fn scan_dirty_journal_state(path: &Path) -> Result<(u16, Vec<String>)> {
    let raw = fs::read_to_string(path)
        .with_context(|| format!("read dirty journal {}", path.display()))?;
    let mut max_epoch = 0_u16;
    let mut open_epoch: Option<u16> = None;
    let mut blocking_unverified: Option<u16> = None;
    let mut unresolved: BTreeSet<String> = BTreeSet::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let rec: ExecutionJournalRecord = serde_json::from_str(trimmed)
            .with_context(|| format!("parse journal record in {}", path.display()))?;
        match rec {
            ExecutionJournalRecord::SessionStart { session_epoch, .. } => {
                max_epoch = max_epoch.max(session_epoch);
                open_epoch = Some(session_epoch);
            }
            ExecutionJournalRecord::IntentPendingCreate { client_id, .. } => {
                unresolved.insert(client_id);
            }
            ExecutionJournalRecord::IntentCancelledLocally { client_id, .. }
            | ExecutionJournalRecord::IntentTerminal { client_id, .. } => {
                unresolved.remove(&client_id);
            }
            ExecutionJournalRecord::CleanShutdown { session_epoch, .. } => {
                if open_epoch == Some(session_epoch) {
                    open_epoch = None;
                }
            }
            ExecutionJournalRecord::ShutdownUnverified { session_epoch, .. } => {
                if open_epoch == Some(session_epoch) {
                    open_epoch = None;
                }
                blocking_unverified = Some(session_epoch);
            }
            ExecutionJournalRecord::RecoveryReconciled {
                recovered_epoch,
                resolved_client_ids,
                ..
            } => {
                for cid in resolved_client_ids {
                    unresolved.remove(&cid);
                }
                if blocking_unverified == Some(recovered_epoch) {
                    blocking_unverified = None;
                }
                if open_epoch == Some(recovered_epoch) {
                    open_epoch = None;
                }
            }
            ExecutionJournalRecord::IntentAccepted202 { .. } => {}
        }
    }
    let dirty_epoch = blocking_unverified
        .or(open_epoch)
        .or((!unresolved.is_empty()).then_some(max_epoch))
        .context("journal has no dirty epoch to reconcile")?;
    Ok((dirty_epoch, unresolved.into_iter().collect()))
}

fn slippage_factor(is_buy: bool, slippage_bps: f64) -> Decimal {
    let bps = Decimal::try_from(slippage_bps.max(MIN_FLATTEN_SLIPPAGE_BPS) / 10_000.0)
        .unwrap_or(Decimal::new(3, 3));
    if is_buy {
        Decimal::ONE + bps
    } else {
        (Decimal::ONE - bps).max(Decimal::new(1, 4))
    }
}

/// Cancels open orders across all configured portfolio markets, submits reduce-only IOC orders to
/// flatten every residual Hyperliquid and Arcus position, verifies 0/0 flat across both venues,
/// and optionally appends an auditable `RecoveryReconciled` entry to a dirty journal.
pub async fn run_portfolio_flatten_once<C: Clock>(
    config_path: &Path,
    env_path: &Path,
    reconcile_journal: bool,
    clock: &C,
) -> Result<()> {
    let p_cfg = ArcusXyzPortfolioConfig::load(config_path)?;
    let base = &p_cfg.base;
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
    let hl_key_hex = env_map
        .get("HYPERLIQUID_AGENT_PRIVATE_KEY")
        .context("missing HYPERLIQUID_AGENT_PRIVATE_KEY")?;
    let hl_signer = HyperliquidSigner::from_private_key(hl_key_hex)
        .map_err(|_| anyhow::anyhow!("invalid HYPERLIQUID_AGENT_PRIVATE_KEY"))?;

    let (arc_net, hl_net) = parse_networks(&base.network)?;
    let arc_account = ArcusAccount::new(arc_addr, arc_idx)?;
    let scopes = account_scopes(&base.network, arc_addr, arc_idx, &hl_account);
    let _locks = account_locks(&scopes)?;

    let arc_info = ArcusInfo::new(arc_net)?;
    let arc_trading = ArcusTrading::new(
        arc_net,
        ArcusSigner::new(SigningKey::from_bytes(&arc_key_bytes), arc_addr, arc_idx)?,
    )?;
    let hl_info = HyperliquidInfo::new(hl_net)?;
    hl_info.validate_agent(&hl_signer, &hl_master).await?;
    let hl_trading = HyperliquidTrading::with_shared_nonce(
        hl_info.clone(),
        hl_signer,
        hl_vault,
        SharedNoncePool::default(),
    )?;

    let (arc_markets, hl_markets) = tokio::try_join!(
        arc_info.markets(),
        hl_info.perpetual_markets((!base.hl_dex.is_empty()).then_some(base.hl_dex.as_str())),
    )?;
    let mut slots = Vec::with_capacity(p_cfg.symbols.len());
    for spec in &p_cfg.symbols {
        let sc = p_cfg.symbol_config(spec);
        let arc_market = arc_markets
            .iter()
            .find(|m| m.market_display_name.eq_ignore_ascii_case(&sc.arcus_symbol))
            .cloned()
            .with_context(|| format!("unknown Arcus market {}", sc.arcus_symbol))?;
        let hl_market = hl_markets
            .iter()
            .find(|m| m.asset.name == sc.hl_coin)
            .cloned()
            .with_context(|| format!("unknown HL market {}", sc.hl_coin))?;
        slots.push(FlattenSlot {
            arcus_symbol: sc.arcus_symbol,
            hl_coin: sc.hl_coin,
            arc_market,
            hl_market,
            slippage_bps: sc
                .oneleg_recovery
                .flatten_slippage_bps
                .max(MIN_FLATTEN_SLIPPAGE_BPS),
        });
    }

    // 1. Cancel open orders across Arcus (per active market) and configured Hyperliquid coins.
    cancel_arcus_portfolio_open_orders(&arc_info, &arc_trading, &arc_account).await?;
    let hl_asset_by_coin: BTreeMap<&str, u32> = slots
        .iter()
        .map(|s| (s.hl_coin.as_str(), s.hl_market.asset_id))
        .collect();
    let hl_open = hl_info
        .open_orders_for_dex(&hl_account, &base.hl_dex)
        .await?;
    let cancel_wires: Vec<CancelWire> = hl_open
        .iter()
        .filter_map(|o| {
            hl_asset_by_coin
                .get(o.coin.as_str())
                .map(|&a| CancelWire { a, o: o.oid })
        })
        .collect();
    let hl_canceled = cancel_wires.len();
    if !cancel_wires.is_empty() {
        let action = CancelAction::new(cancel_wires)?.with_fast(true);
        hl_trading.cancel_orders(&action).await?;
    }

    // 2. Fetch live positions and submit reduce-only IOC flatten orders for any non-zero slot.
    let (arc_positions, dex_state) = tokio::try_join!(
        arc_info.positions(&arc_account),
        hl_info.account_state_for_dex(&hl_account, &base.hl_dex),
    )?;
    let mut actions: Vec<Value> = Vec::new();
    let mut submitted_arc_flattens: Vec<(u16, String, ArcusLegIntent, ArcusSubmitOutcome)> =
        Vec::new();
    for slot in &slots {
        let inv_xyz = parse_hl_market_position(&dex_state, &slot.hl_coin)?;
        if !inv_xyz.is_zero() {
            let is_buy = inv_xyz.is_sign_negative();
            let qty = inv_xyz.abs();
            let book = hl_info.l2_book(&slot.hl_coin).await?;
            let touch = if is_buy { book.bbo.ask } else { book.bbo.bid };
            ensure!(
                touch > Decimal::ZERO,
                "invalid HL touch for {}",
                slot.hl_coin
            );
            let raw_px = touch * slippage_factor(is_buy, slot.slippage_bps);
            let cloid = format!("0x{}", uuid::Uuid::new_v4().simple());
            let order = slot.hl_market.asset.normalize_order(PerpOrder {
                is_buy,
                limit_price: raw_px,
                size: qty,
                reduce_only: true,
                time_in_force: HlTif::Ioc,
                client_order_id: Some(cloid.clone()),
            })?;
            let wire = OrderWire::new(slot.hl_market.asset_id, &slot.hl_market.asset, &order)?;
            let status = hl_trading
                .submit_orders(&OrderAction::new(vec![wire])?)
                .await?;
            actions.push(json!({
                "venue": "hyperliquid",
                "coin": slot.hl_coin,
                "is_buy": is_buy,
                "qty": order.size.to_string(),
                "limit_px": order.limit_price.to_string(),
                "cloid": cloid,
                "status": format!("{status:?}"),
            }));
        }

        let inv_arc = arc_positions
            .get(&slot.arc_market.market_id)
            .map(|p| p.size)
            .unwrap_or(Decimal::ZERO);
        if !inv_arc.is_zero() {
            let is_buy = inv_arc.is_sign_negative();
            let qty = inv_arc.abs();
            let bbo = arc_info.bbo(&slot.arcus_symbol).await?;
            let touch = if is_buy {
                bbo.best_ask
                    .as_ref()
                    .map(|l| l.price)
                    .context("missing Arcus best_ask")?
            } else {
                bbo.best_bid
                    .as_ref()
                    .map(|l| l.price)
                    .context("missing Arcus best_bid")?
            };
            ensure!(
                touch > Decimal::ZERO,
                "invalid Arcus touch for {}",
                slot.arcus_symbol
            );
            let limit_px = quantize_arcus_limit_price(
                touch * slippage_factor(is_buy, slot.slippage_bps),
                &slot.arc_market,
                is_buy,
            )?;
            let sent_at_us = clock.now_unix_ms().saturating_mul(1_000);
            let side = if is_buy {
                ArcusSide::Buy
            } else {
                ArcusSide::Sell
            };
            let cid = format!("fl-{}", clock.now_unix_ms());
            let prepared = arc_trading.prepare_limit(
                &slot.arc_market,
                LimitOrder {
                    side,
                    quantity: qty,
                    price: limit_px,
                    time_in_force: ArcusTif::Ioc,
                    reduce_only: true,
                    client_id: &cid,
                },
            )?;
            let receipt = arc_trading.submit_limit(prepared).await?;
            let intent = ArcusLegIntent {
                market_id: slot.arc_market.market_id,
                client_id: cid.clone(),
                side,
                qty,
                limit_price: limit_px,
                sent_at_us,
                prev_inv_arc: inv_arc,
            };
            let submit = ArcusSubmitOutcome::GatewayAccepted {
                http_status: 202,
                order_id: receipt.order_id.clone(),
            };
            submitted_arc_flattens.push((
                slot.arc_market.market_id,
                slot.arc_market.quote_asset.clone(),
                intent,
                submit,
            ));
            actions.push(json!({
                "venue": "arcus",
                "symbol": slot.arcus_symbol,
                "is_buy": is_buy,
                "qty": qty.to_string(),
                "limit_px": limit_px.to_string(),
                "client_id": cid,
                "status": receipt.status,
                "order_id": receipt.order_id,
            }));
        }
    }

    // 3. Authoritatively verify 0/0 flat positions and 0 open orders across all slots.
    let hl_coins: HashSet<&str> = slots.iter().map(|s| s.hl_coin.as_str()).collect();
    let mut verified_flat = false;
    let mut final_residuals: Vec<Value> = Vec::new();
    let mut final_arc_eq = String::new();
    let mut final_hl_eq = String::new();
    for round in 0..VERIFY_POLL_ROUNDS {
        let (arc_pos, arc_acct, dex_st, hl_oo) = tokio::try_join!(
            arc_info.positions(&arc_account),
            arc_info.account(&arc_account),
            hl_info.account_state_for_dex(&hl_account, &base.hl_dex),
            hl_info.open_orders_for_dex(&hl_account, &base.hl_dex),
        )?;
        final_arc_eq = arc_acct.equity.to_string();
        final_hl_eq = dex_st.margin_summary.account_value.clone();
        let hl_open_n = hl_oo
            .iter()
            .filter(|o| hl_coins.contains(o.coin.as_str()))
            .count();
        let arc_mids: HashSet<u16> = slots.iter().map(|s| s.arc_market.market_id).collect();
        let arc_open_n =
            count_arcus_portfolio_open_orders(&arc_info, &arc_account, &arc_mids).await?;
        final_residuals.clear();
        for slot in &slots {
            let inv_arc = arc_pos
                .get(&slot.arc_market.market_id)
                .map(|p| p.size)
                .unwrap_or(Decimal::ZERO);
            let inv_xyz = parse_hl_market_position(&dex_st, &slot.hl_coin)?;
            if !inv_arc.is_zero() || !inv_xyz.is_zero() {
                final_residuals.push(json!({
                    "symbol": slot.arcus_symbol,
                    "hl_coin": slot.hl_coin,
                    "inv_arc": inv_arc.to_string(),
                    "inv_xyz": inv_xyz.to_string(),
                }));
            }
        }
        if final_residuals.is_empty() && hl_open_n == 0 && arc_open_n == 0 {
            verified_flat = true;
            break;
        }
        if round + 1 < VERIFY_POLL_ROUNDS {
            tokio::time::sleep(Duration::from_millis(VERIFY_POLL_DELAY_MS)).await;
        }
    }
    if !verified_flat {
        bail!(
            "portfolio flatten verification failed: remaining residuals={}",
            serde_json::to_string(&final_residuals)?
        );
    }

    let mut journal_reconciled = false;
    let mut recovery_outcome = FlatRecoveryOutcome::default();
    if reconcile_journal {
        if BasisJournal::check_clean_restart(&base.journal_path).is_err() {
            let (dirty_epoch, resolved_client_ids) = scan_dirty_journal_state(&base.journal_path)?;
            let proof = ReconciledRecovery {
                recovered_epoch: dirty_epoch,
                resolved_client_ids,
                venues: vec!["arcus".into(), "hyperliquid".into()],
                evidence: format!(
                    "portfolio_flatten_once verified all {} slots flat (0/0) with 0 open orders (arc_eq={}, hl_dex_eq={})",
                    slots.len(),
                    final_arc_eq,
                    final_hl_eq
                ),
            };
            BasisJournal::record_reconciled_recovery(
                &base.journal_path,
                &proof,
                JournalNs(clock.now_unix_ns()),
            )?;
            journal_reconciled = true;
        }
        let mut verified_arc_fills: BTreeMap<u16, VerifiedArcusCloseFill> = BTreeMap::new();
        for (mid, quote_asset, intent, submit) in &submitted_arc_flattens {
            let oid = match submit {
                ArcusSubmitOutcome::GatewayAccepted { order_id, .. }
                | ArcusSubmitOutcome::GatewayRejected { order_id, .. } => order_id.as_deref(),
                _ => None,
            };
            let win = HistoryWindow {
                from_us: Some(intent.sent_at_us.saturating_sub(5_000_000)),
                to_us: None,
                limit: Some(100),
            };
            let direct_ord = match oid {
                Some(id) => arc_info.order(&arc_account, id).await.ok().flatten(),
                None => None,
            };
            if let (Ok(open), Ok(hist), Ok(fills)) = tokio::join!(
                arc_info.complete_market_open_orders(&arc_account, *mid, 100),
                arc_info.order_history_scoped(&arc_account, &win, Some(*mid), &[]),
                arc_info.fills_scoped(&arc_account, &win, Some(*mid)),
            ) && let Ok(Some(proof)) = verify_arcus_leg_terminal(
                intent,
                submit,
                direct_ord.as_ref(),
                &open,
                &hist,
                &fills,
                Decimal::ZERO,
            ) && proof.filled_qty > Decimal::ZERO
                && proof.avg_price.is_some()
                && proof.arcus_fee_quote.is_some()
            {
                verified_arc_fills.insert(
                    *mid,
                    VerifiedArcusCloseFill {
                        side: intent.side,
                        proof,
                        quote_asset: quote_asset.clone(),
                    },
                );
            }
        }
        recovery_outcome =
            PortfolioEquityBasis::reconcile_flat_on_recovery(&p_cfg, &scopes, &verified_arc_fills)?;
    }

    let equity_basis_reconciled = !recovery_outcome.verified_fill_markets.is_empty()
        || !recovery_outcome.resynced_flat_markets.is_empty();
    println!(
        "{}",
        serde_json::to_string_pretty(&json!({
            "mode": "portfolio_flatten_once",
            "status": "VERIFIED_FLAT",
            "slots": slots.len(),
            "hl_canceled_orders": hl_canceled,
            "flatten_actions": actions,
            "arc_equity": final_arc_eq,
            "hl_dex_equity": final_hl_eq,
            "journal_reconciled": journal_reconciled,
            "equity_basis_reconciled": equity_basis_reconciled,
            "verified_fill_arcus_markets": recovery_outcome.verified_fill_markets,
            "resynced_flat_arcus_markets": recovery_outcome.resynced_flat_markets,
        }))?
    );
    Ok(())
}

/// Safe live margin/leverage maintenance for `onlyIsolated` HIP-3 markets:
/// sets isolated leverage on flat `onlyIsolated` slots and optionally adds isolated USDC margin
/// to any currently open `onlyIsolated` position without disturbing open positions or orders.
pub async fn run_portfolio_sync_leverage(
    config_path: &Path,
    env_path: &Path,
    leverage: u32,
    add_isolated_margin_usd: Option<u32>,
) -> Result<()> {
    let p_cfg = ArcusXyzPortfolioConfig::load(config_path)?;
    let base = &p_cfg.base;
    let env_map = read_env(env_path)?;
    let hl_master = env_map
        .get("HYPERLIQUID_ACCOUNT_ADDRESS")
        .context("missing HYPERLIQUID_ACCOUNT_ADDRESS")?
        .clone();
    let (hl_vault, hl_account) = resolve_hl_trading_account(
        &hl_master,
        env_map.get("HYPERLIQUID_VAULT_ADDRESS").map(String::as_str),
    );
    let hl_key_hex = env_map
        .get("HYPERLIQUID_AGENT_PRIVATE_KEY")
        .context("missing HYPERLIQUID_AGENT_PRIVATE_KEY")?;
    let hl_signer = HyperliquidSigner::from_private_key(hl_key_hex)
        .map_err(|_| anyhow::anyhow!("invalid HYPERLIQUID_AGENT_PRIVATE_KEY"))?;
    let (_, hl_net) = parse_networks(&base.network)?;
    let hl_info = HyperliquidInfo::new(hl_net)?;
    hl_info.validate_agent(&hl_signer, &hl_master).await?;
    let hl_trading = HyperliquidTrading::with_shared_nonce(
        hl_info.clone(),
        hl_signer,
        hl_vault,
        SharedNoncePool::default(),
    )?;

    let dex_opt = (!base.hl_dex.is_empty()).then_some(base.hl_dex.as_str());
    let (hl_markets, only_iso, dex_state) = tokio::try_join!(
        hl_info.perpetual_markets(dex_opt),
        hl_info.only_isolated_coins(dex_opt),
        hl_info.account_state_for_dex(&hl_account, &base.hl_dex),
    )?;

    let mut results: Vec<Value> = Vec::new();
    for spec in &p_cfg.symbols {
        let sc = p_cfg.symbol_config(spec);
        if !only_iso.contains(sc.hl_coin.as_str()) {
            continue;
        }
        let hl_market = hl_markets
            .iter()
            .find(|m| m.asset.name == sc.hl_coin)
            .with_context(|| format!("unknown HL market {}", sc.hl_coin))?;
        let inv_xyz = parse_hl_market_position(&dex_state, &sc.hl_coin)?;
        if inv_xyz.is_zero() {
            let lev = leverage.clamp(1, hl_market.asset.max_leverage);
            hl_trading
                .update_leverage(hl_market.asset_id, false, lev)
                .await?;
            results.push(json!({
                "coin": sc.hl_coin,
                "asset_id": hl_market.asset_id,
                "action": "update_leverage",
                "isolated_leverage": lev,
            }));
        } else if let Some(add_usd) = add_isolated_margin_usd {
            let ntli = i64::from(add_usd).saturating_mul(1_000_000);
            hl_trading
                .update_isolated_margin(hl_market.asset_id, ntli)
                .await?;
            results.push(json!({
                "coin": sc.hl_coin,
                "asset_id": hl_market.asset_id,
                "action": "add_isolated_margin",
                "inv_xyz": inv_xyz.to_string(),
                "added_usd": add_usd,
            }));
        } else {
            results.push(json!({
                "coin": sc.hl_coin,
                "asset_id": hl_market.asset_id,
                "action": "skipped_open_position",
                "inv_xyz": inv_xyz.to_string(),
            }));
        }
    }

    let post_state = hl_info
        .account_state_for_dex(&hl_account, &base.hl_dex)
        .await?;
    let open_after: Vec<Value> = post_state
        .asset_positions
        .iter()
        .filter(|ap| ap.position.szi != "0" && ap.position.szi != "0.0")
        .map(|ap| {
            json!({
                "coin": ap.position.coin,
                "szi": ap.position.szi,
                "liquidation_px": ap.position.liquidation_px,
            })
        })
        .collect();
    println!(
        "{}",
        serde_json::to_string_pretty(&json!({
            "mode": "portfolio_sync_leverage",
            "status": "OK",
            "results": results,
            "open_positions_after": open_after,
            "hl_dex_equity": post_state.margin_summary.account_value,
        }))?
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::strategy::arcus_xyz_basis::BasisJournalEvent;

    #[test]
    fn scan_dirty_journal_state_recovers_unverified_epoch_and_unresolved_intent() {
        let dir = std::env::temp_dir().join(format!("pf_recover_{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("journal.ndjson");
        {
            let j = BasisJournal::open_and_check_restart(path.clone()).unwrap();
            j.append(&BasisJournalEvent::SessionStart {
                network: "mainnet".into(),
                arcus_symbol: "NBIS-USD".into(),
                hl_coin: "xyz:portfolio(18)".into(),
                dry_run: false,
                journal_ms: 1_000,
            })
            .unwrap();
            j.append(&BasisJournalEvent::IntentOpen {
                intent_id: "pair-1797268801484".into(),
                kind: "entry_pair".into(),
                arcus_client_id: None,
                hl_cloid: Some("0x3e3b".into()),
                qty: Decimal::new(23, 2),
                journal_ms: 2_000,
            })
            .unwrap();
            j.append(&BasisJournalEvent::ShutdownUnverified {
                reason: "ResidualPosition { inv_arc: 0, inv_xyz: 0.23 }".into(),
                cancel_ok: true,
                open_orders_arcus: Some(0),
                open_orders_hl: Some(0),
                inv_arc: Some(Decimal::ZERO),
                inv_xyz: Some(Decimal::new(23, 2)),
                journal_ms: 3_000,
            })
            .unwrap();
        }
        assert!(BasisJournal::check_clean_restart(&path).is_err());
        let (epoch, unresolved) = scan_dirty_journal_state(&path).unwrap();
        assert_eq!(epoch, 1);
        assert_eq!(unresolved, vec!["pair-1797268801484".to_owned()]);
        let proof = ReconciledRecovery {
            recovered_epoch: epoch,
            resolved_client_ids: unresolved,
            venues: vec!["arcus".into(), "hyperliquid".into()],
            evidence: "verified flat".into(),
        };
        BasisJournal::record_reconciled_recovery(&path, &proof, JournalNs(4_000_000_000)).unwrap();
        assert!(BasisJournal::check_clean_restart(&path).is_ok());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn reconcile_flat_on_recovery_separates_verified_fills_from_resynced_flat_trackers() {
        use crate::runtime::runners::arcus_xyz::tests::example_cfg;
        use crate::strategy::arcus_xyz_basis::{ArcusLegPnlTracker, VerifiedLegTerminal};
        let dir = std::env::temp_dir().join(format!("pf_eq_recover_{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let mut p_cfg = ArcusXyzPortfolioConfig {
            portfolio_max_notional_usd: 150.0,
            base: example_cfg(),
            symbols: Vec::new(),
        };
        p_cfg.base.daily_loss_state_path = dir.join("daily_loss.json");
        p_cfg.base.allocated_capital_usd = 150.0;
        p_cfg.base.daily_loss_limit_pct = 0.033;
        fs::write(&p_cfg.base.daily_loss_state_path, "{}").unwrap();
        let scopes = ["arc_scope".to_owned(), "hl_scope".to_owned()];

        let mut t_verified = ArcusLegPnlTracker::new(Decimal::ZERO, None);
        t_verified.record_fill(true, Decimal::new(2, 1), Decimal::new(100, 0), 0.0005);
        let mut t_preflat = ArcusLegPnlTracker::new(Decimal::ZERO, None);
        t_preflat.record_fill(true, Decimal::new(2, 1), Decimal::new(100, 0), 0.0005);
        let preflat_realized_before = t_preflat.realized_pnl_usd();
        let preflat_fees_before = t_preflat.estimated_fees_usd();

        let mut trackers = BTreeMap::new();
        trackers.insert(37_u16, t_verified);
        trackers.insert(81_u16, t_preflat);
        let basis = PortfolioEquityBasis {
            scope: PortfolioEquityBasis::scope_for(&p_cfg, &scopes),
            allocated: p_cfg.base.allocated_capital_usd,
            limit_pct: p_cfg.base.daily_loss_limit_pct,
            initial_hl_equity: Decimal::new(68, 0),
            arc_trackers: trackers,
        };
        basis.persist(&p_cfg).unwrap();

        // Startup must fail closed while checkpoint retains open tracker positions.
        assert!(
            PortfolioEquityBasis::read(&p_cfg, &scopes, Decimal::new(68, 0), &[37, 81]).is_err()
        );

        // Market 37 has a real exchange-verified close fill; market 81 was already flat on venue
        // (no tool fill) and must NOT fabricate synthetic realized PnL or estimated fees!
        let mut verified = BTreeMap::new();
        verified.insert(
            37_u16,
            VerifiedArcusCloseFill {
                side: ArcusSide::Sell,
                proof: VerifiedLegTerminal {
                    filled_qty: Decimal::new(2, 1),
                    avg_price: Some(Decimal::new(102, 0)),
                    status: "FILLED".into(),
                    arcus_fee_quote: Some(Decimal::new(102, 4)),
                    terminal_at_ms: Some(1_797_280_000_000),
                    account_time_ms: Some(1_797_280_000_100),
                },
                quote_asset: "USD".into(),
            },
        );
        let out =
            PortfolioEquityBasis::reconcile_flat_on_recovery(&p_cfg, &scopes, &verified).unwrap();
        assert_eq!(out.verified_fill_markets, vec![37]);
        assert_eq!(out.resynced_flat_markets, vec![81]);

        let (reloaded, created) =
            PortfolioEquityBasis::read(&p_cfg, &scopes, Decimal::new(68, 0), &[37, 81]).unwrap();
        assert!(!created);

        let r37 = reloaded.tracker_clone(37);
        assert!(r37.position().is_zero());
        assert!(!r37.resynced());
        assert!((r37.realized_pnl_usd() - 0.4).abs() < 1e-9);
        assert!((r37.estimated_fees_usd() - 0.0202).abs() < 1e-9);

        let r81 = reloaded.tracker_clone(81);
        assert!(r81.position().is_zero());
        assert!(r81.resynced());
        assert!((r81.realized_pnl_usd() - preflat_realized_before).abs() < 1e-12);
        assert!((r81.estimated_fees_usd() - preflat_fees_before).abs() < 1e-12);

        // Wrong scope still fails closed.
        let wrong_scopes = ["other_arc".to_owned(), "hl_scope".to_owned()];
        assert!(
            PortfolioEquityBasis::reconcile_flat_on_recovery(&p_cfg, &wrong_scopes, &verified)
                .is_err()
        );
        let _ = fs::remove_dir_all(&dir);
    }
}
