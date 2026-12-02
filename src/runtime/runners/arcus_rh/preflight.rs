use super::venues::{
    ArcusAccountStatsResp, RhAccountsResp, ensure_rh_standard_account, fetch_rh_market_detail,
};
use super::{
    arcus_network, build_http_client, lighter_rh_base_url, read_env_map, rh_size_step,
    validate_lot_size_steps,
};
use crate::exchanges::arcus::{Account as ArcusAccount, ArcusInfo, HistoryWindow};
use crate::exchanges::lighter::trading::LighterCredentials;
use crate::execution::ExecutionJournal;
use crate::runtime::app_harness::PreflightReport;
use crate::strategy::arcus_rh_turnover::ArcusRhTurnoverConfig;
use crate::strategy::tail_risk::{AdlRiskLevel, StablecoinPegSample, VenueMarginSnapshot};
use crate::venues::{
    CapabilityAssetScope, CrossStablecoinHedgePolicy, audited_execution_capabilities,
    select_execution_topology_with_policy,
};
use anyhow::{Context, Result, bail, ensure};
use ed25519_dalek::SigningKey;
use rust_decimal::Decimal;
use serde_json::json;
use std::collections::HashMap;
use std::fs;
use std::path::Path;

pub fn load_config(path: &Path) -> Result<ArcusRhTurnoverConfig> {
    let raw =
        fs::read_to_string(path).with_context(|| format!("read config {}", path.display()))?;
    let cfg: ArcusRhTurnoverConfig =
        toml::from_str(&raw).with_context(|| format!("parse TOML {}", path.display()))?;
    cfg.validate()?;
    Ok(cfg)
}

pub fn run_check(config_path: &Path) -> Result<serde_json::Value> {
    let cfg = load_config(config_path)?;
    cfg.validate_shm_required()?;
    if let Some(ref dir) = cfg.rh_shared_quota_dir {
        ensure!(
            !dir.as_os_str().is_empty() && !dir.to_string_lossy().trim().is_empty(),
            "rh_shared_quota_dir must be non-empty when configured"
        );
    }
    let caps = audited_execution_capabilities();
    let arc_cap = caps
        .iter()
        .find(|c| {
            c.venue_id == "arcus"
                && c.tier == "level_0"
                && c.asset_scope == CapabilityAssetScope::Equity
        })
        .context("missing audited Arcus Equity level_0 capability")?;
    let rh_cap = caps
        .iter()
        .find(|c| c.venue_id == "lighter_robinhood" && c.tier == "standard")
        .context("missing audited lighter_robinhood standard capability")?;

    let allowed_pairs = if arc_cap
        .settlement_currency
        .eq_ignore_ascii_case(rh_cap.settlement_currency)
    {
        Vec::new()
    } else {
        vec![(
            arc_cap.settlement_currency.to_owned(),
            rh_cap.settlement_currency.to_owned(),
        )]
    };
    let mut policy = CrossStablecoinHedgePolicy {
        allowed_pairs,
        ..Default::default()
    };
    policy.tail_risk.depeg_reduce_only_bps = cfg.max_usdg_usdc_divergence_bps;
    policy.tail_risk.depeg_halt_bps = (cfg.max_usdg_usdc_divergence_bps * 2.0).min(75.0);
    policy.tail_risk.max_peg_age_ms = cfg.max_peg_age_ms;

    // Validate topology compatibility offline using synthetic healthy snapshots.
    let now_ms = 1_800_000_000_000_u64;
    let venues = [
        VenueMarginSnapshot {
            venue: "arcus".to_owned(),
            collateral_asset: "USDG".to_owned(),
            equity_usd: cfg.allocated_capital_usd * 0.5,
            margin_used_usd: 0.0,
            liquidation_distance_bps: None,
            adl_level: AdlRiskLevel::Low,
        },
        VenueMarginSnapshot {
            venue: "lighter_robinhood".to_owned(),
            collateral_asset: "USDG".to_owned(),
            equity_usd: cfg.allocated_capital_usd * 0.5,
            margin_used_usd: 0.0,
            liquidation_distance_bps: None,
            adl_level: AdlRiskLevel::Low,
        },
    ];
    let pegs = [
        StablecoinPegSample {
            asset: "USDC".to_owned(),
            price_usd: 1.0,
            available_at_ms: now_ms,
        },
        StablecoinPegSample {
            asset: "USDC".to_owned(),
            price_usd: 1.0,
            available_at_ms: now_ms,
        },
        StablecoinPegSample {
            asset: "USDG".to_owned(),
            price_usd: 1.0,
            available_at_ms: now_ms,
        },
        StablecoinPegSample {
            asset: "USDG".to_owned(),
            price_usd: 1.0,
            available_at_ms: now_ms,
        },
    ];
    let topo = select_execution_topology_with_policy(
        arc_cap, rh_cap, false, now_ms, &venues, &pegs, &policy,
    )?;

    Ok(json!({
        "status": "Configuration OK",
        "network": cfg.network,
        "symbol": cfg.symbol,
        "arcus_symbol": cfg.arcus_symbol,
        "lighter_rh_market_id": cfg.lighter_rh_market_id,
        "symbol_id": cfg.symbol_id,
        "dry_run": cfg.dry_run,
        "live_enabled": cfg.live_enabled,
        "shm_enabled": cfg.shm_enabled,
        "private_ws_enabled": cfg.private_ws_enabled,
        "bbo_shm_path": cfg.bbo_shm_path,
        "require_arcus_cancel_lease": cfg.require_arcus_cancel_lease,
        "cancel_lease_lifetime_secs": cfg.cancel_lease_lifetime_secs,
        "cancel_lease_refresh_after_secs": cfg.cancel_lease_refresh_after_secs,
        "cancel_lease_stop_before_expiry_secs": cfg.cancel_lease_stop_before_expiry_secs,
        "hedge_delay_ms": cfg.hedge_delay_ms,
        "live_hedge_dispatch_delay_ms": cfg.live_hedge_dispatch_delay_ms,
        "replay_hedge_delay_ms": cfg.effective_replay_hedge_delay_ms(),
        "clip_usd": cfg.clip_usd,
        "max_inventory_usd": cfg.max_inventory_usd,
        "allocated_capital_usd": cfg.allocated_capital_usd,
        "max_daily_loss_usd": cfg.max_daily_loss_usd,
        "max_net_unhedged_usd": cfg.effective_max_net_unhedged_usd(),
        "lot_size": cfg.lot_size,
        "lot_step_check": "venue size steps are verified at --canary-preflight and --canary startup",
        "entry_edge_bps": cfg.entry_edge_bps,
        "max_cost_per_million_usd": cfg.max_cost_per_million_usd,
        "max_usdg_usdc_divergence_bps": cfg.max_usdg_usdc_divergence_bps,
        "rh_shared_quota_dir": cfg.rh_shared_quota_dir,
        "forbidden_shared_l1_addresses_count": cfg.forbidden_shared_l1_addresses.len(),
        "topology": topo.topology,
    }))
}

pub(crate) fn parse_arcus_creds(
    env_map: &HashMap<String, String>,
) -> Result<(ArcusAccount, SigningKey, u8, String)> {
    let addr = env_map
        .get("ARCUS_ACCOUNT_ADDRESS")
        .filter(|s| !s.is_empty())
        .context("missing ARCUS_ACCOUNT_ADDRESS")?
        .clone();
    let idx: u8 = env_map
        .get("ARCUS_ACCOUNT_INDEX")
        .map(String::as_str)
        .unwrap_or("0")
        .parse()
        .context("invalid ARCUS_ACCOUNT_INDEX")?;
    let key_hex = env_map
        .get("ARCUS_API_PRIVATE_KEY")
        .filter(|s| !s.is_empty())
        .context("missing ARCUS_API_PRIVATE_KEY")?;
    let mut key_bytes = [0_u8; 32];
    hex::decode_to_slice(
        key_hex.strip_prefix("0x").unwrap_or(key_hex),
        &mut key_bytes,
    )
    .map_err(|_| anyhow::anyhow!("ARCUS_API_PRIVATE_KEY must be a 32-byte hex signing key"))?;
    let account = ArcusAccount::new(&addr, idx)?;
    Ok((account, SigningKey::from_bytes(&key_bytes), idx, addr))
}

pub(crate) fn validate_lighter_rh_env(
    cfg: &ArcusRhTurnoverConfig,
    env_map: &HashMap<String, String>,
) -> Result<(i64, i32)> {
    let expected_chain = match cfg.network.as_str() {
        "mainnet" => 466324_i32,
        "testnet" => 300_i32,
        other => bail!("unsupported network {other}"),
    };
    let chain_id: i32 = env_map
        .get("LIGHTER_CHAIN_ID")
        .filter(|s| !s.is_empty())
        .map(|s| s.parse())
        .transpose()?
        .unwrap_or(expected_chain);
    ensure!(
        chain_id == expected_chain,
        "LIGHTER_CHAIN_ID ({chain_id}) does not match {} Robinhood domain ({expected_chain})",
        cfg.network
    );
    let account_index: i64 = env_map
        .get("LIGHTER_ACCOUNT_INDEX")
        .filter(|s| !s.is_empty())
        .context("missing LIGHTER_ACCOUNT_INDEX")?
        .parse()?;
    ensure!(account_index > 0, "LIGHTER_ACCOUNT_INDEX must be > 0");
    let _creds = LighterCredentials::from_env(|k| env_map.get(k).cloned())?;
    Ok((account_index, chain_id))
}

/// Fail-closed isolation check ensuring Track 3 never shares an L1 EVM address with forbidden
/// addresses (e.g., Track 2's L1 wallet).
pub fn validate_l1_address_isolation(own_l1_address: &str, forbidden: &[String]) -> Result<()> {
    if forbidden.is_empty() {
        return Ok(());
    }
    let own = own_l1_address.trim();
    ensure!(
        !own.is_empty(),
        "L1 address isolation failed: own L1 address is empty while forbidden_shared_l1_addresses is non-empty"
    );
    for entry in forbidden {
        let banned = entry.trim();
        ensure!(
            !banned.is_empty(),
            "L1 address isolation failed: forbidden_shared_l1_addresses contains an empty entry"
        );
        ensure!(
            !own.eq_ignore_ascii_case(banned),
            "HOLD: Track 3 L1 address {own} matches forbidden shared L1 address {banned}"
        );
    }
    Ok(())
}

pub(crate) fn validate_env_l1_isolation(
    cfg: &ArcusRhTurnoverConfig,
    arc_addr: &str,
    env_map: &HashMap<String, String>,
) -> Result<()> {
    if cfg.forbidden_shared_l1_addresses.is_empty() {
        return Ok(());
    }
    validate_l1_address_isolation(arc_addr, &cfg.forbidden_shared_l1_addresses)?;
    let lighter_l1 = env_map
        .get("LIGHTER_L1_ADDRESS")
        .map(String::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            anyhow::anyhow!(
                "L1 address isolation failed: LIGHTER_L1_ADDRESS must be set in env when forbidden_shared_l1_addresses is non-empty"
            )
        })?;
    validate_l1_address_isolation(lighter_l1, &cfg.forbidden_shared_l1_addresses)?;
    Ok(())
}

pub async fn run_canary_preflight(config_path: &Path, env_path: &Path) -> Result<()> {
    let cfg = load_config(config_path)?;
    let mut report = PreflightReport::new("arcus_rh", &cfg.network, "canary-preflight");
    cfg.validate_shm_required()?;
    report.push("shm_required", true, "validated");
    ExecutionJournal::check_clean_restart(&cfg.journal_path)?;
    report.push("journal", true, "clean restart");
    let env_map = read_env_map(env_path)?;
    let (arc_account, _arc_key, arc_idx, arc_addr) = parse_arcus_creds(&env_map)?;
    validate_env_l1_isolation(&cfg, &arc_addr, &env_map)?;
    report.push("l1_isolation", true, "isolated");
    let (rh_account_idx, rh_chain_id) = validate_lighter_rh_env(&cfg, &env_map)?;
    report.push("credentials", true, "validated");

    let arc_net = arcus_network(&cfg.network)?;
    let rh_url = lighter_rh_base_url(&cfg.network)?;
    let arc_info = ArcusInfo::new(arc_net)?;
    let http = build_http_client()?;

    let arc_win = HistoryWindow::default();
    let (arc_markets, rh_market, arc_summary, arc_open, arc_positions, arc_stats_res, rh_acct_resp) =
        tokio::try_join!(
            arc_info.markets(),
            fetch_rh_market_detail(&http, rh_url, cfg.lighter_rh_market_id),
            arc_info.account(&arc_account),
            arc_info.open_orders(&arc_account, &arc_win),
            arc_info.positions(&arc_account),
            async {
                let url = format!("{}/v1/account/stats", arc_net.base_url());
                let resp = http
                    .get(url)
                    .query(&[
                        ("address", arc_addr.to_ascii_lowercase()),
                        ("include", "feeTier".into()),
                    ])
                    .send()
                    .await;
                Ok::<_, anyhow::Error>(match resp {
                    Ok(r) if r.status().is_success() => {
                        r.json::<ArcusAccountStatsResp>().await.ok()
                    }
                    _ => None,
                })
            },
            async {
                let url = format!("{rh_url}/api/v1/account?by=index&value={rh_account_idx}");
                let r: RhAccountsResp = http
                    .get(url)
                    .send()
                    .await?
                    .error_for_status()?
                    .json()
                    .await?;
                Ok::<_, anyhow::Error>(r)
            }
        )?;

    let arc_market = arc_markets
        .iter()
        .find(|m| {
            m.market_display_name
                .eq_ignore_ascii_case(&cfg.arcus_symbol)
        })
        .with_context(|| format!("unknown Arcus market {}", cfg.arcus_symbol))?;
    ensure!(
        arc_market.status == "ONLINE" && arc_market.contract_type == "PERPETUAL",
        "Arcus market {} is not ONLINE PERPETUAL",
        cfg.arcus_symbol
    );
    validate_lot_size_steps(
        cfg.lot_size,
        arc_market.step_size,
        rh_size_step(rh_market.size_decimals)?,
    )?;
    report.push("lot_steps", true, "aligned");
    ensure!(
        arc_open.is_empty(),
        "Arcus has {} open order(s); preflight requires clean flat book",
        arc_open.len()
    );
    let arc_pos = arc_positions
        .get(&arc_market.market_id)
        .map(|p| p.size)
        .unwrap_or(Decimal::ZERO);
    ensure!(
        arc_pos.is_zero(),
        "Arcus market {} has non-zero position ({arc_pos})",
        cfg.arcus_symbol
    );
    report.push("arcus_flat", true, "flat");

    ensure!(
        rh_acct_resp.code == 200,
        "Lighter-RH /api/v1/account returned code {}",
        rh_acct_resp.code
    );
    let rh_acct = rh_acct_resp
        .accounts
        .into_iter()
        .find(|a| a.index == rh_account_idx)
        .context("Lighter-RH account missing from /api/v1/account")?;
    ensure_rh_standard_account(rh_acct.account_type, &cfg)?;
    let rh_pos: f64 = rh_acct
        .positions
        .iter()
        .find(|p| p.market_id == cfg.lighter_rh_market_id)
        .map(|p| -> Result<f64> {
            ensure!(
                p.symbol == rh_market.symbol,
                "Lighter-RH position symbol mismatch: {} != {}",
                p.symbol,
                rh_market.symbol
            );
            let sz: f64 = p.position.parse()?;
            Ok(sz * f64::from(p.sign))
        })
        .transpose()?
        .unwrap_or(0.0);
    ensure!(
        rh_pos.abs() <= 1e-9,
        "Lighter-RH market {} ({}) has non-zero position ({rh_pos})",
        cfg.lighter_rh_market_id,
        rh_market.symbol
    );
    report.push("rh_flat", true, "standard & flat");
    tracing::info!("{}", report.summary_line());

    let signer_ready = cfg!(all(target_os = "linux", target_arch = "x86_64"));
    let fee_tier = arc_stats_res
        .as_ref()
        .and_then(|s| s.trading_fee_tier.as_ref());
    let fee_tier_level = fee_tier
        .and_then(|t| t.level.as_ref())
        .map(ToString::to_string);
    let fee_discount_ppm = fee_tier.and_then(|t| t.fee_discount_ppm);
    let arc_maker_fee_ppm = fee_tier.and_then(|t| t.maker_fee_ppm.clone());
    let arc_taker_fee_ppm = fee_tier.and_then(|t| t.taker_fee_ppm.clone());

    println!(
        "{}",
        serde_json::to_string_pretty(&json!({
            "preflight": "OK",
            "journal_clean": true,
            "network": cfg.network,
            "dry_run": cfg.dry_run,
            "live_enabled": cfg.live_enabled,
            "signer_platform_ready": signer_ready,
            "l1_address_isolated": !cfg.forbidden_shared_l1_addresses.is_empty(),
            "rh_shared_quota_dir": cfg.rh_shared_quota_dir,
            "arcus": {
                "account_index": arc_idx,
                "symbol": arc_market.market_display_name,
                "market_id": arc_market.market_id,
                "equity_usdc": arc_summary.equity.to_string(),
                "free_collateral_usdc": arc_summary.free_collateral.to_string(),
                "open_orders": arc_open.len(),
                "position": arc_pos.to_string(),
                "fee_tier_level": fee_tier_level,
                "fee_discount_ppm": fee_discount_ppm,
                "maker_fee_ppm": arc_maker_fee_ppm,
                "taker_fee_ppm": arc_taker_fee_ppm,
            },
            "lighter_robinhood": {
                "chain_id": rh_chain_id,
                "account_index": rh_account_idx,
                "account_type": rh_acct.account_type,
                "symbol": rh_market.symbol,
                "market_id": rh_market.market_id,
                "collateral_usdg": rh_acct.collateral,
                "available_balance_usdg": rh_acct.available_balance,
                "transaction_time": rh_acct.transaction_time,
                "position": rh_pos,
            },
        }))?
    );
    Ok(())
}
