//! Safe zero-crossing Hyperliquid `ALO` + `fast=true` `cancelByCloid` latency probe (`P0-a`).
//!
//! Places limit buys 15% below best bid (strictly `< bid_px`), aborts on any fill or reject,
//! immediately cancels via `CancelByCloidAction::with_fast(true)`, installs signal handlers,
//! enforces account-wide flat checks before `--set-abstraction`, and verifies clean teardown.

use super::venues::{parse_hl_market_position, parse_networks};
use super::{load_config, read_env_map};
use crate::exchanges::hyperliquid::{
    AccountState, CancelByCloidAction, CancelByCloidWire, ExecutionStatus,
    HyperliquidAbstractionMode, HyperliquidInfo, HyperliquidSigner, HyperliquidTrading,
    HyperliquidWsExecSession, OpenOrder, OrderAction, OrderWire, PerpMarket, PerpOrder,
    SharedNoncePool, TimeInForce as HlTif, cancel_hl_by_cloid_ws_or_rest_traced,
    submit_hl_orders_ws_or_rest,
};
use crate::runtime::app_harness::{ProcessLockGuard, ShutdownLatch};
use crate::runtime::panic_guard::catch_unwind_result;
use aleph_domain::{Clock, LatencyStage, LatencyTrace};
use anyhow::{Context, Result, bail, ensure};
use rust_decimal::Decimal;
use serde_json::json;
use std::collections::{BTreeMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex as AsyncMutex;

const MIN_PROBE_NOTIONAL_USD: f64 = 11.50;
const MIN_POST_SWITCH_DEX_EQUITY_USD: f64 = 15.0;
const WS_CONNECT_WAIT: Duration = Duration::from_secs(5);
const SWITCH_SETTLE_WAIT: Duration = Duration::from_millis(500);
const LATCH_POLL_STEP: Duration = Duration::from_millis(50);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HlLatencyProbeArgs {
    pub config: PathBuf,
    pub env_path: PathBuf,
    pub shots: usize,
    pub interval_ms: u64,
    pub set_abstraction: Option<HyperliquidAbstractionMode>,
    pub revert_abstraction: bool,
    pub out_path: Option<PathBuf>,
}

/// Computes `(probe_px, probe_qty)` ~15% below `bid_px` (strictly `< bid_px`),
/// quantized cleanly to venue rules and sized above Hyperliquid's $10 min notional.
pub(crate) fn compute_far_from_mid_probe_order(
    bid_px: Decimal,
    market: &PerpMarket,
) -> Result<(Decimal, Decimal)> {
    ensure!(bid_px > Decimal::ZERO, "best bid must be positive");
    let raw_far_px = bid_px * Decimal::new(85, 2);
    let tmp_ord = market.asset.normalize_order(PerpOrder {
        is_buy: true,
        limit_price: raw_far_px,
        size: Decimal::new(100, 0),
        reduce_only: false,
        time_in_force: HlTif::Alo,
        client_order_id: None,
    })?;
    let probe_px = tmp_ord.limit_price;
    ensure!(
        probe_px > Decimal::ZERO && probe_px < bid_px,
        "quantized probe price ({probe_px}) must stay strictly below bid ({bid_px})"
    );
    let step = Decimal::new(1, market.asset.sz_decimals);
    let target_notional = Decimal::try_from(MIN_PROBE_NOTIONAL_USD).context("min notional")?;
    let lots = (target_notional / probe_px / step).ceil().max(Decimal::ONE);
    let norm = market.asset.normalize_order(PerpOrder {
        is_buy: true,
        limit_price: probe_px,
        size: lots * step,
        reduce_only: false,
        time_in_force: HlTif::Alo,
        client_order_id: None,
    })?;
    market.asset.validate_order(&norm)?;
    ensure!(
        norm.limit_price < bid_px,
        "probe limit price ({}) is not strictly below bid ({bid_px})",
        norm.limit_price
    );
    ensure!(
        norm.size * norm.limit_price >= Decimal::TEN,
        "probe order notional ({}) below $10 HL minimum",
        norm.size * norm.limit_price
    );
    Ok((norm.limit_price, norm.size))
}

fn nearest_rank(sorted: &[f64], q: f64) -> Option<f64> {
    if sorted.is_empty() {
        return None;
    }
    let idx = ((q * (sorted.len() - 1) as f64).round() as usize).min(sorted.len() - 1);
    Some((sorted[idx] * 100.0).round() / 100.0)
}

pub(crate) fn summarize_latencies_ms(samples: &[f64]) -> serde_json::Value {
    let mut vals: Vec<f64> = samples
        .iter()
        .copied()
        .filter(|v| v.is_finite() && *v >= 0.0)
        .collect();
    vals.sort_by(f64::total_cmp);
    json!({
        "count": vals.len(),
        "min": nearest_rank(&vals, 0.0),
        "p50": nearest_rank(&vals, 0.50),
        "p90": nearest_rank(&vals, 0.90),
        "p95": nearest_rank(&vals, 0.95),
        "p99": nearest_rank(&vals, 0.99),
        "max": nearest_rank(&vals, 1.0),
    })
}

fn has_nonzero_perp_positions(state: &AccountState) -> bool {
    state
        .asset_positions
        .iter()
        .any(|p| p.position.szi.trim().parse::<f64>().unwrap_or(1.0).abs() > 0.0)
}

fn append_jsonl(path: Option<&PathBuf>, value: &serde_json::Value) {
    let Some(p) = path else {
        return;
    };
    if let Some(parent) = p.parent().filter(|d| !d.as_os_str().is_empty()) {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(line) = serde_json::to_string(value)
        && let Ok(mut f) = OpenOptions::new().create(true).append(true).open(p)
    {
        let _ = writeln!(f, "{line}");
    }
}

async fn sleep_with_latch(total_ms: u64, latch: &ShutdownLatch) -> bool {
    let mut remaining = total_ms;
    while remaining > 0 {
        if latch.is_triggered() {
            return true;
        }
        let chunk = remaining.min(LATCH_POLL_STEP.as_millis() as u64);
        tokio::time::sleep(Duration::from_millis(chunk)).await;
        remaining -= chunk;
    }
    latch.is_triggered()
}

async fn ensure_account_wide_flat_for_switch(
    hl_info: &HyperliquidInfo,
    hl_account: &str,
    cfg_dex: &str,
    main_state: &AccountState,
    cfg_dex_state: &AccountState,
    cfg_dex_open: &[OpenOrder],
) -> Result<()> {
    ensure!(
        !has_nonzero_perp_positions(main_state)
            && !has_nonzero_perp_positions(cfg_dex_state)
            && cfg_dex_open.is_empty(),
        "refusing --set-abstraction while core/{cfg_dex} positions or open orders exist"
    );
    let core_open = hl_info.open_orders(hl_account).await?;
    ensure!(
        core_open.is_empty(),
        "refusing --set-abstraction while {} Core open orders exist",
        core_open.len()
    );
    for dex in hl_info.perpetual_dexs().await?.into_iter().flatten() {
        if dex.name.is_empty() || dex.name == cfg_dex {
            continue;
        }
        let (sib_state, sib_open) = tokio::try_join!(
            hl_info.account_state_for_dex(hl_account, &dex.name),
            hl_info.open_orders_for_dex(hl_account, &dex.name),
        )?;
        ensure!(
            !has_nonzero_perp_positions(&sib_state) && sib_open.is_empty(),
            "refusing --set-abstraction while sibling DEX '{}' has active positions or open orders",
            dex.name
        );
    }
    Ok(())
}

async fn revert_abstraction_verified(
    hl_info: &HyperliquidInfo,
    hl_trading: &HyperliquidTrading,
    hl_account: &str,
    orig: HyperliquidAbstractionMode,
) -> Result<String> {
    hl_trading.agent_set_abstraction(orig).await?;
    tokio::time::sleep(SWITCH_SETTLE_WAIT).await;
    let post = hl_info.user_abstraction(hl_account).await?;
    let parsed = HyperliquidAbstractionMode::from_cli_str(&post).ok();
    ensure!(
        parsed == Some(orig),
        "post-revert userAbstraction mismatch: expected '{}', observed '{post}'",
        orig.api_name()
    );
    Ok(post)
}

#[allow(clippy::too_many_arguments)]
async fn cleanup_and_verify_probe(
    hl_info: &HyperliquidInfo,
    hl_trading: &HyperliquidTrading,
    ws_sess: &Arc<AsyncMutex<HyperliquidWsExecSession>>,
    hl_account: &str,
    hl_dex: &str,
    hl_coin: &str,
    asset_id: u32,
    probe_cloids: &HashSet<String>,
    baseline_coin_pos: Decimal,
) -> (Option<usize>, bool, Option<anyhow::Error>) {
    let mut errors = Vec::new();
    let mut open_orders_after = None;
    for attempt in 0..2 {
        match hl_info.open_orders_for_dex(hl_account, hl_dex).await {
            Ok(open_now) => {
                let target_open: Vec<_> = open_now.iter().filter(|o| o.coin == hl_coin).collect();
                let mine: Vec<_> = target_open
                    .iter()
                    .filter_map(|o| o.cloid.as_ref().filter(|c| probe_cloids.contains(*c)))
                    .collect();
                if mine.is_empty() {
                    open_orders_after = Some(target_open.len());
                    break;
                }
                if attempt == 1 {
                    errors.push(format!(
                        "{} probe orders remained open after cleanup on {hl_coin}",
                        mine.len()
                    ));
                    open_orders_after = Some(target_open.len());
                    break;
                }
                let wires: Vec<_> = mine
                    .iter()
                    .filter_map(|c| CancelByCloidWire::new(asset_id, c.as_str()).ok())
                    .collect();
                for chunk in wires.chunks(100) {
                    match CancelByCloidAction::new(chunk.to_vec()).map(|a| a.with_fast(true)) {
                        Ok(act) => {
                            if let Err(err) = cancel_hl_by_cloid_ws_or_rest_traced(
                                Some(ws_sess),
                                hl_trading,
                                &act,
                                None::<&aleph_domain::SystemClock>,
                            )
                            .await
                            {
                                errors.push(format!("cleanup cancelByCloid failed: {err:#}"));
                            }
                        }
                        Err(err) => errors.push(format!("cleanup cancel build failed: {err:#}")),
                    }
                }
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
            Err(err) => {
                errors.push(format!("post-probe openOrders check failed: {err:#}"));
                open_orders_after = None;
                break;
            }
        }
    }

    let mut pos_unchanged = false;
    match hl_info.account_state_for_dex(hl_account, hl_dex).await {
        Ok(post_dex) => match parse_hl_market_position(&post_dex, hl_coin) {
            Ok(pos_after) => {
                pos_unchanged = pos_after == baseline_coin_pos;
                if !pos_unchanged {
                    errors.push(format!(
                        "position changed during probe on {hl_coin}: before={baseline_coin_pos}, after={pos_after}"
                    ));
                }
            }
            Err(err) => errors.push(format!("parse post-probe position failed: {err:#}")),
        },
        Err(err) => errors.push(format!("post-probe position check failed: {err:#}")),
    }

    let cleanup_err = if errors.is_empty() {
        None
    } else {
        Some(anyhow::anyhow!("{}", errors.join("; ")))
    };
    (open_orders_after, pos_unchanged, cleanup_err)
}

pub async fn run_hl_latency_probe<C: Clock>(args: &HlLatencyProbeArgs, clock: &C) -> Result<()> {
    ensure!(
        (1..=500).contains(&args.shots),
        "--shots must be in 1..=500 (got {})",
        args.shots
    );
    ensure!(
        (50..=5_000).contains(&args.interval_ms),
        "--interval-ms must be in 50..=5000 (got {})",
        args.interval_ms
    );

    let cfg = load_config(&args.config)?;
    let lock_path = cfg.journal_path.with_extension("lock");
    let _process_lock = ProcessLockGuard::acquire(&lock_path)
        .context("refusing --hl-latency-probe while another live process holds the lock")?;
    let latch = ShutdownLatch::new();
    let _sig_guard = latch.install_signal_handlers()?;

    let env_map = read_env_map(&args.env_path)?;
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
    let (hl_net, _) = parse_networks(&cfg.network)?;

    let hl_info = HyperliquidInfo::new(hl_net)?;
    hl_info.validate_agent(&hl_signer, &hl_master).await?;
    let hl_trading = HyperliquidTrading::with_shared_nonce(
        hl_info.clone(),
        hl_signer,
        hl_vault,
        SharedNoncePool::default(),
    )?;

    let (orig_abs, main_state, dex_state, open_orders, hl_markets) = tokio::try_join!(
        hl_info.user_abstraction(&hl_account),
        hl_info.account_state(&hl_account),
        hl_info.account_state_for_dex(&hl_account, &cfg.hl_dex),
        hl_info.open_orders_for_dex(&hl_account, &cfg.hl_dex),
        hl_info.perpetual_markets(Some(&cfg.hl_dex)),
    )?;
    let orig_mode = HyperliquidAbstractionMode::from_cli_str(&orig_abs).ok();
    let baseline_coin_pos = parse_hl_market_position(&dex_state, &cfg.hl_coin)?;
    let hl_market = hl_markets
        .into_iter()
        .find(|m| m.asset.name == cfg.hl_coin)
        .with_context(|| format!("unknown HL market {}", cfg.hl_coin))?;

    let coin_open = open_orders.iter().filter(|o| o.coin == cfg.hl_coin).count();
    ensure!(
        coin_open == 0,
        "refusing --hl-latency-probe with {coin_open} existing open orders on {}",
        cfg.hl_coin
    );

    let mut switched_from: Option<HyperliquidAbstractionMode> = None;
    let mut during_abs = orig_abs.clone();
    if let Some(target) = args.set_abstraction {
        let orig = orig_mode.with_context(|| {
            format!(
                "refusing --set-abstraction: current userAbstraction '{orig_abs}' cannot be restored"
            )
        })?;
        if orig != target {
            ensure_account_wide_flat_for_switch(
                &hl_info,
                &hl_account,
                &cfg.hl_dex,
                &main_state,
                &dex_state,
                &open_orders,
            )
            .await?;
            hl_trading.agent_set_abstraction(target).await?;
            switched_from = Some(orig);
        }
    }

    let epoch = clock.now_unix_ms() / 1_000;
    let mut probe_cloids: HashSet<String> = HashSet::with_capacity(args.shots);
    let (mut alo_ms, mut alo_wire_ms, mut cancel_ms, mut cancel_wire_ms) =
        (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    let mut alo_transports: BTreeMap<&'static str, usize> = BTreeMap::new();
    let mut cancel_transports: BTreeMap<&'static str, usize> = BTreeMap::new();
    let mut unexpected_fills = 0_usize;
    let mut interrupted = false;
    let mut ws_sess: Option<Arc<AsyncMutex<HyperliquidWsExecSession>>> = None;
    let mut ws_ready = false;

    enum ProbeRunOutcome {
        Completed,
        AbortedMarginIsolated,
    }

    let run_res: Result<ProbeRunOutcome> = catch_unwind_result("hl_latency_probe", &latch, async {
        if let Some(orig) = switched_from {
            tokio::time::sleep(SWITCH_SETTLE_WAIT).await;
            let (post_abs, post_dex) = tokio::try_join!(
                hl_info.user_abstraction(&hl_account),
                hl_info.account_state_for_dex(&hl_account, &cfg.hl_dex),
            )?;
            during_abs = post_abs;
            let post_dex_eq = post_dex
                .margin_summary
                .account_value
                .parse::<f64>()
                .unwrap_or(f64::NAN);
            if !post_dex_eq.is_finite() || post_dex_eq < MIN_POST_SWITCH_DEX_EQUITY_USD {
                let revert_res =
                    revert_abstraction_verified(&hl_info, &hl_trading, &hl_account, orig).await;
                switched_from = None;
                let (reverted, post_revert_abs) = match &revert_res {
                    Ok(cur) => (true, cur.clone()),
                    Err(_) => (false, during_abs.clone()),
                };
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({
                        "mode": "hl_latency_probe",
                        "coin": cfg.hl_coin,
                        "dex": cfg.hl_dex,
                        "aborted_margin_isolated": true,
                        "reverted_abstraction": reverted,
                        "abstraction_before": orig_abs,
                        "abstraction_post_switch": during_abs,
                        "abstraction_after": post_revert_abs,
                        "post_switch_dex_account_value": post_dex_eq,
                    }))?
                );
                revert_res?;
                return Ok(ProbeRunOutcome::AbortedMarginIsolated);
            }
        }

        let ws = Arc::new(AsyncMutex::new(HyperliquidWsExecSession::spawn(hl_net)?));
        ws_ready = ws.lock().await.wait_connected(WS_CONNECT_WAIT).await;
        ws_sess = Some(Arc::clone(&ws));

        for idx in 0..args.shots {
            if latch.is_triggered() {
                interrupted = true;
                break;
            }
            let bbo = hl_info.bbo(&cfg.hl_coin).await?;
            let (probe_px, probe_qty) = compute_far_from_mid_probe_order(bbo.bid, &hl_market)?;
            let cloid = crate::execution::types::HyperliquidCloid::format(
                epoch,
                u64::try_from(idx + 1).unwrap_or(1),
            )
            .to_string();
            probe_cloids.insert(cloid.clone());

            let ord = hl_market.asset.normalize_order(PerpOrder {
                is_buy: true,
                limit_price: probe_px,
                size: probe_qty,
                reduce_only: false,
                time_in_force: HlTif::Alo,
                client_order_id: Some(cloid.clone()),
            })?;
            let wire = OrderWire::new(hl_market.asset_id, &hl_market.asset, &ord)?;
            let order_act = OrderAction::new(vec![wire])?;

            let mut trace = LatencyTrace::new();
            let t0 = clock.now_monotonic_ns().0;
            let (statuses, alo_tr) = submit_hl_orders_ws_or_rest(
                Some(&ws),
                &hl_trading,
                &order_act,
                Some(&mut trace),
                Some(clock),
            )
            .await
            .map_err(|e| anyhow::anyhow!("probe ALO shot {idx} failed: {e:?}"))?;
            let elapsed_alo = clock.now_monotonic_ns().0.saturating_sub(t0) as f64 / 1e6;
            *alo_transports.entry(alo_tr).or_default() += 1;
            alo_ms.push(elapsed_alo);
            if let Some(w_ns) = trace.stage_delta_ns(LatencyStage::WireSent, LatencyStage::VenueAck)
            {
                alo_wire_ms.push(w_ns as f64 / 1e6);
            }

            if statuses
                .iter()
                .any(|s| matches!(s, ExecutionStatus::Filled { .. }))
            {
                unexpected_fills += 1;
                bail!("probe ALO order unexpectedly filled on shot {idx}; aborting");
            }
            if let Some(reason) = statuses.iter().find_map(|s| match s {
                ExecutionStatus::Rejected { reason } => Some(reason.as_str()),
                _ => None,
            }) {
                bail!("probe ALO order rejected on shot {idx}: {reason}");
            }

            let cancel_act = CancelByCloidAction::new(vec![CancelByCloidWire::new(
                hl_market.asset_id,
                &cloid,
            )?])?
            .with_fast(true);
            let c0 = clock.now_monotonic_ns().0;
            let (cancel_st, cancel_tr, cancel_w_ns) = cancel_hl_by_cloid_ws_or_rest_traced(
                Some(&ws),
                &hl_trading,
                &cancel_act,
                Some(clock),
            )
            .await?;
            let elapsed_cancel = clock.now_monotonic_ns().0.saturating_sub(c0) as f64 / 1e6;
            *cancel_transports.entry(cancel_tr).or_default() += 1;
            if let Some(w_ns) = cancel_w_ns {
                cancel_wire_ms.push(w_ns as f64 / 1e6);
            }
            if let Some(reason) = cancel_st.iter().find_map(|s| match s {
                ExecutionStatus::Rejected { reason } => Some(reason.as_str()),
                _ => None,
            }) {
                bail!("probe cancelByCloid rejected on shot {idx}: {reason}");
            }
            cancel_ms.push(elapsed_cancel);

            append_jsonl(
                args.out_path.as_ref(),
                &json!({
                    "shot": idx,
                    "ts_ms": clock.now_unix_ms(),
                    "coin": cfg.hl_coin,
                    "abstraction": during_abs,
                    "alo_transport": alo_tr,
                    "cancel_transport": cancel_tr,
                    "bid_px": bbo.bid.to_string(),
                    "probe_px": probe_px.to_string(),
                    "probe_qty": probe_qty.to_string(),
                    "alo_ack_ms": (elapsed_alo * 100.0).round() / 100.0,
                    "cancel_fast_ack_ms": (elapsed_cancel * 100.0).round() / 100.0,
                    "cancel_wire_to_ack_ms": cancel_w_ns.map(|v| ((v as f64 / 1e6) * 100.0).round() / 100.0),
                }),
            );
            if idx + 1 < args.shots && sleep_with_latch(args.interval_ms, &latch).await {
                interrupted = true;
                break;
            }
        }
        Ok(ProbeRunOutcome::Completed)
    })
    .await;

    if matches!(run_res, Ok(ProbeRunOutcome::AbortedMarginIsolated)) {
        _sig_guard.abort();
        return Ok(());
    }

    let (open_orders_after, position_unchanged, cleanup_err) = if let Some(ref ws) = ws_sess {
        cleanup_and_verify_probe(
            &hl_info,
            &hl_trading,
            ws,
            &hl_account,
            &cfg.hl_dex,
            &cfg.hl_coin,
            hl_market.asset_id,
            &probe_cloids,
            baseline_coin_pos,
        )
        .await
    } else {
        (Some(0), true, None)
    };

    let mut after_abs = during_abs.clone();
    let mut revert_err = None;
    if should_revert_abstraction(args.revert_abstraction, run_res.is_err(), switched_from)
        && let Some(orig) = switched_from
    {
        match revert_abstraction_verified(&hl_info, &hl_trading, &hl_account, orig).await {
            Ok(cur) => after_abs = cur,
            Err(err) => {
                tracing::error!(error = %err, "failed to revert Hyperliquid abstraction mode");
                revert_err = Some(err);
            }
        }
    }
    _sig_guard.abort();

    let final_res = run_res
        .map(|_| ())
        .and_then(|()| match cleanup_err {
            Some(e) => Err(e),
            None => Ok(()),
        })
        .and_then(|()| match revert_err {
            Some(e) => Err(e),
            None => Ok(()),
        });
    let report = json!({
        "mode": "hl_latency_probe",
        "coin": cfg.hl_coin,
        "dex": cfg.hl_dex,
        "ws_ready": ws_ready,
        "interrupted": interrupted,
        "abstraction_before": orig_abs,
        "abstraction_during": during_abs,
        "abstraction_after": after_abs,
        "shots_requested": args.shots,
        "shots_completed": alo_ms.len(),
        "unexpected_fills": unexpected_fills,
        "open_orders_after": open_orders_after,
        "position_unchanged": position_unchanged,
        "alo_transports": alo_transports,
        "cancel_transports": cancel_transports,
        "alo_ack_ms": summarize_latencies_ms(&alo_ms),
        "alo_wire_to_ack_ms": summarize_latencies_ms(&alo_wire_ms),
        "cancel_fast_ack_ms": summarize_latencies_ms(&cancel_ms),
        "cancel_fast_wire_to_ack_ms": summarize_latencies_ms(&cancel_wire_ms),
        "error": final_res.as_ref().err().map(|e| format!("{e:#}")),
    });
    println!("{}", serde_json::to_string_pretty(&report)?);
    final_res
}

fn should_revert_abstraction(
    revert_flag: bool,
    run_errored: bool,
    switched_from: Option<HyperliquidAbstractionMode>,
) -> bool {
    switched_from.is_some() && (revert_flag || run_errored)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::exchanges::hyperliquid::PerpAsset;
    use std::str::FromStr;

    fn dec(s: &str) -> Decimal {
        Decimal::from_str(s).unwrap()
    }

    fn sample_market(sz_decimals: u32) -> PerpMarket {
        PerpMarket {
            asset_id: 110_002,
            asset: PerpAsset {
                name: "xyz:NVDA".to_owned(),
                sz_decimals,
                max_leverage: 20,
                is_delisted: false,
                growth_mode: Some("enabled".to_owned()),
                deployer_fee_scale: Some("0".to_owned()),
            },
            collateral_token: None,
            mark_price: dec("180.0"),
            oracle_price: dec("180.0"),
            hourly_funding: dec("0.00001"),
            open_interest: dec("1000"),
        }
    }

    #[test]
    fn probe_order_is_15pct_below_bid_and_meets_min_notional() {
        let mkt = sample_market(3);
        let bid = dec("180.45");
        let (px, qty) = compute_far_from_mid_probe_order(bid, &mkt).unwrap();
        assert!(px < bid && px > dec("140"));
        assert!(qty * px >= Decimal::TEN);
        assert!(qty * px <= dec("15"));
    }

    #[test]
    fn latency_summary_computes_sorted_percentiles() {
        let empty = summarize_latencies_ms(&[]);
        assert_eq!(empty["count"], json!(0));
        assert!(empty["p50"].is_null());

        let rep = summarize_latencies_ms(&[900.0, f64::NAN, 320.0, 500.0, 410.0, 380.0, -1.0]);
        assert_eq!(rep["count"], json!(5));
        assert_eq!(rep["min"], json!(320.0));
        assert_eq!(rep["p50"], json!(410.0));
        assert_eq!(rep["max"], json!(900.0));
    }

    #[test]
    fn post_switch_error_always_triggers_abstraction_revert_guard() {
        let orig = Some(HyperliquidAbstractionMode::Disabled);
        assert!(should_revert_abstraction(false, true, orig));
        assert!(should_revert_abstraction(true, false, orig));
        assert!(should_revert_abstraction(true, true, orig));
        assert!(!should_revert_abstraction(false, false, orig));
        assert!(!should_revert_abstraction(true, true, None));
    }
}
