//! Safe zero-crossing Hyperliquid `ALO` + `fast=true` `cancelByCloid` latency probe (`P0-a`).
//!
//! Places limit buys 15% below best bid (strictly `< bid_px`), aborts on any fill,
//! immediately cancels via `CancelByCloidAction::with_fast(true)`, and guards
//! `--set-abstraction` with flat-account + post-switch margin checks.

use super::venues::parse_networks;
use super::{load_config, read_env_map};
use crate::exchanges::hyperliquid::{
    CancelByCloidAction, CancelByCloidWire, ExecutionStatus, HyperliquidAbstractionMode,
    HyperliquidInfo, HyperliquidSigner, HyperliquidTrading, HyperliquidWsExecSession, OrderAction,
    OrderWire, PerpMarket, PerpOrder, SharedNoncePool, TimeInForce as HlTif,
    cancel_hl_by_cloid_ws_or_rest, submit_hl_orders_ws_or_rest,
};
use crate::runtime::app_harness::ProcessLockGuard;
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

fn has_nonzero_perp_positions(state: &crate::exchanges::hyperliquid::AccountState) -> bool {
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
        ensure!(
            !has_nonzero_perp_positions(&main_state)
                && !has_nonzero_perp_positions(&dex_state)
                && open_orders.is_empty(),
            "refusing --set-abstraction while main/dex positions or open orders exist"
        );
        if orig_mode != Some(target) {
            hl_trading.agent_set_abstraction(target).await?;
            switched_from = orig_mode;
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
                let mut reverted = false;
                if let Some(orig) = switched_from
                    && hl_trading.agent_set_abstraction(orig).await.is_ok()
                {
                    reverted = true;
                }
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
                        "post_switch_dex_account_value": post_dex_eq,
                    }))?
                );
                return Ok(());
            }
        }
    }

    let ws_sess = Arc::new(AsyncMutex::new(HyperliquidWsExecSession::spawn(hl_net)?));
    let ws_ready = {
        let mut guard = ws_sess.lock().await;
        guard.wait_connected(WS_CONNECT_WAIT).await
    };

    let epoch = clock.now_unix_ms() / 1_000;
    let mut probe_cloids: HashSet<String> = HashSet::with_capacity(args.shots);
    let mut alo_ms = Vec::with_capacity(args.shots);
    let mut alo_wire_ms = Vec::with_capacity(args.shots);
    let mut cancel_ms = Vec::with_capacity(args.shots);
    let mut alo_transports: BTreeMap<&'static str, usize> = BTreeMap::new();
    let mut unexpected_fills = 0_usize;

    let run_res: Result<()> = async {
        for idx in 0..args.shots {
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
            let (statuses, transport) = submit_hl_orders_ws_or_rest(
                Some(&ws_sess),
                &hl_trading,
                &order_act,
                Some(&mut trace),
                Some(clock),
            )
            .await
            .map_err(|e| anyhow::anyhow!("probe ALO shot {idx} failed: {e:?}"))?;
            let elapsed_alo = clock.now_monotonic_ns().0.saturating_sub(t0) as f64 / 1e6;
            *alo_transports.entry(transport).or_default() += 1;
            alo_ms.push(elapsed_alo);
            if let Some(w_ns) = trace.stage_delta_ns(LatencyStage::WireSent, LatencyStage::VenueAck)
            {
                alo_wire_ms.push(w_ns as f64 / 1e6);
            }

            let filled_unexpectedly = statuses
                .iter()
                .any(|s| matches!(s, ExecutionStatus::Filled { .. }));
            if filled_unexpectedly {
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
            let cancel_st =
                cancel_hl_by_cloid_ws_or_rest(Some(&ws_sess), &hl_trading, &cancel_act).await?;
            let elapsed_cancel = clock.now_monotonic_ns().0.saturating_sub(c0) as f64 / 1e6;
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
                    "transport": transport,
                    "bid_px": bbo.bid.to_string(),
                    "probe_px": probe_px.to_string(),
                    "probe_qty": probe_qty.to_string(),
                    "alo_ack_ms": (elapsed_alo * 100.0).round() / 100.0,
                    "cancel_fast_ack_ms": (elapsed_cancel * 100.0).round() / 100.0,
                }),
            );
            if idx + 1 < args.shots {
                tokio::time::sleep(Duration::from_millis(args.interval_ms)).await;
            }
        }
        Ok(())
    }
    .await;

    // Guaranteed cleanup: cancel any leftover probe-owned orders and optionally revert abstraction.
    let mut remaining_after = 0_usize;
    if let Ok(open_now) = hl_info.open_orders_for_dex(&hl_account, &cfg.hl_dex).await {
        let mine: Vec<_> = open_now
            .iter()
            .filter(|o| o.coin == cfg.hl_coin)
            .filter_map(|o| o.cloid.as_ref().filter(|c| probe_cloids.contains(*c)))
            .collect();
        if !mine.is_empty() {
            let wires: Vec<_> = mine
                .iter()
                .filter_map(|c| CancelByCloidWire::new(hl_market.asset_id, c.as_str()).ok())
                .collect();
            for chunk in wires.chunks(100) {
                if let Ok(act) = CancelByCloidAction::new(chunk.to_vec()).map(|a| a.with_fast(true))
                {
                    let _ = cancel_hl_by_cloid_ws_or_rest(Some(&ws_sess), &hl_trading, &act).await;
                }
            }
            if let Ok(recheck) = hl_info.open_orders_for_dex(&hl_account, &cfg.hl_dex).await {
                remaining_after = recheck.iter().filter(|o| o.coin == cfg.hl_coin).count();
            }
        } else {
            remaining_after = open_now.iter().filter(|o| o.coin == cfg.hl_coin).count();
        }
    }

    let mut after_abs = during_abs.clone();
    let mut revert_err: Option<anyhow::Error> = None;
    if args.revert_abstraction
        && let Some(orig) = switched_from
    {
        match hl_trading.agent_set_abstraction(orig).await {
            Ok(()) => {
                tokio::time::sleep(SWITCH_SETTLE_WAIT).await;
                if let Ok(cur) = hl_info.user_abstraction(&hl_account).await {
                    after_abs = cur;
                }
            }
            Err(err) => {
                tracing::error!(error = %err, "failed to revert Hyperliquid abstraction mode");
                revert_err = Some(err.context("failed to revert Hyperliquid abstraction mode"));
            }
        }
    }

    let final_res = match (run_res, revert_err) {
        (Err(e), _) => Err(e),
        (Ok(()), Some(re)) => Err(re),
        (Ok(()), None) => Ok(()),
    };
    let report = json!({
        "mode": "hl_latency_probe",
        "coin": cfg.hl_coin,
        "dex": cfg.hl_dex,
        "ws_ready": ws_ready,
        "abstraction_before": orig_abs,
        "abstraction_during": during_abs,
        "abstraction_after": after_abs,
        "shots_requested": args.shots,
        "shots_completed": alo_ms.len(),
        "unexpected_fills": unexpected_fills,
        "open_orders_after": remaining_after,
        "alo_transports": alo_transports,
        "alo_ack_ms": summarize_latencies_ms(&alo_ms),
        "alo_wire_to_ack_ms": summarize_latencies_ms(&alo_wire_ms),
        "cancel_fast_ack_ms": summarize_latencies_ms(&cancel_ms),
        "error": final_res.as_ref().err().map(|e| format!("{e:#}")),
    });
    println!("{}", serde_json::to_string_pretty(&report)?);
    final_res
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
}
