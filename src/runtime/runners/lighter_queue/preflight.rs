//! Offline `--check` and read-only authenticated `--canary-preflight` for `lighter_queue_mm`.

use super::config::LighterQueueMmConfig;
use super::venue::{fetch_account_preflight, fetch_contract_meta};
use super::{build_http_client, read_env_map, resolve_lighter_domain};
use crate::daily_loss::{DailyLossGuard, utc_day_from_ms};
use crate::exchanges::lighter::trading::{LighterCredentials, LighterTrading};
use crate::execution::ExecutionJournal;
use crate::runtime::app_harness::PreflightReport;
use crate::runtime::runners::common_preflight::{
    ensure_lighter_standard_account, ensure_venue_flat_start, validate_l1_address_isolation,
};
use crate::shm_reader::{NUM_SYMBOLS, ShmReader};
use aleph_domain::{Clock, SystemClock};
use anyhow::{Context, Result, bail, ensure};
use rust_decimal::Decimal;
use serde_json::json;
use std::collections::HashMap;
use std::fs;
use std::path::Path;

pub fn load_config(path: &Path) -> Result<LighterQueueMmConfig> {
    let raw =
        fs::read_to_string(path).with_context(|| format!("read config {}", path.display()))?;
    let cfg: LighterQueueMmConfig =
        toml::from_str(&raw).with_context(|| format!("parse TOML {}", path.display()))?;
    cfg.validate()?;
    Ok(cfg)
}

pub fn parse_lighter_creds_from_env_map(
    cfg: &LighterQueueMmConfig,
    env: &HashMap<String, String>,
) -> Result<LighterCredentials> {
    let expected = resolve_lighter_domain(&cfg.network, &cfg.lighter_domain)?;
    if !cfg.forbidden_shared_l1_addresses.is_empty() {
        let own = env
            .get("LIGHTER_L1_ADDRESS")
            .map(String::as_str)
            .unwrap_or("");
        validate_l1_address_isolation(own, &cfg.forbidden_shared_l1_addresses)?;
    }
    let creds = LighterCredentials::from_env(|key| env.get(key).cloned())
        .context("parse Lighter credentials from env file")?;
    let creds_domain = creds.domain()?;
    ensure!(
        creds_domain == expected,
        "env Lighter domain {:?} does not match config '{}/{}' ({expected:?})",
        creds_domain,
        cfg.network,
        cfg.lighter_domain
    );
    Ok(creds)
}

pub fn run_check(config_path: &Path) -> Result<serde_json::Value> {
    let cfg = load_config(config_path)?;
    let domain = resolve_lighter_domain(&cfg.network, &cfg.lighter_domain)?;
    Ok(json!({
        "status": "ok",
        "runner": "lighter_queue_mm",
        "network": cfg.network,
        "lighter_domain": cfg.lighter_domain,
        "chain_id": domain.chain_id(),
        "dry_run": cfg.dry_run,
        "live_enabled": cfg.live_enabled,
        "symbol": cfg.arm.symbol,
        "symbol_id": cfg.arm.symbol_id,
        "market_id": cfg.arm.market_id,
        "target_exchange_id": cfg.arm.target_exchange_id,
        "ref_exchange_ids": cfg.arm.ref_exchange_ids,
        "quote_notional_usd": cfg.arm.strategy.quote_notional_usd,
        "max_position_notional_usd": cfg.arm.strategy.max_position_notional_usd,
        "max_session_loss_usd": cfg.arm.strategy.max_session_loss_usd,
        "daily_loss_limit_pct": cfg.daily_loss_limit_pct,
        "max_tx_per_min": cfg.max_tx_per_min,
        "use_lighter_ws": cfg.use_lighter_ws,
    }))
}

/// Read-only authenticated preflight (ZERO orders, ZERO cancels, ZERO state file mutations).
pub async fn run_canary_preflight(
    config_path: &Path,
    env_path: &Path,
) -> Result<serde_json::Value> {
    let cfg = load_config(config_path)?;
    let env = read_env_map(env_path)?;
    let creds = parse_lighter_creds_from_env_map(&cfg, &env)?;
    let domain = creds.domain()?;
    let base_url = domain.rest_url();
    let account_index = creds.account_index();
    let market_id = cfg.arm.market_id;
    let clock = SystemClock;
    let now_ms = clock.now_unix_ms();
    let http = build_http_client()?;

    let mut report = PreflightReport::new("lighter_queue_mm", &cfg.network, "canary_preflight");

    // 1. Live contract metadata check (active perp, exact decimals, min base/quote, IM fraction)
    let meta = fetch_contract_meta(&http, base_url, market_id, None, now_ms).await?;
    ensure!(
        meta.price_decimals == cfg.arm.price_decimals
            && meta.size_decimals == cfg.arm.size_decimals,
        "Lighter market {} ({}) precision mismatch: live price_dec={} size_dec={}, config price_dec={} size_dec={}",
        market_id,
        meta.symbol,
        meta.price_decimals,
        meta.size_decimals,
        cfg.arm.price_decimals,
        cfg.arm.size_decimals
    );
    let live_min_base: f64 = meta
        .min_base_amount
        .as_deref()
        .and_then(|s| s.parse().ok())
        .unwrap_or(cfg.arm.min_base_amount);
    let live_min_quote: f64 = meta
        .min_quote_amount
        .as_deref()
        .and_then(|s| s.parse().ok())
        .unwrap_or(cfg.arm.min_quote_amount);
    ensure!(
        cfg.arm.min_base_amount + 1e-12 >= live_min_base,
        "config min_base_amount ({}) < live exchange min_base_amount ({live_min_base})",
        cfg.arm.min_base_amount
    );
    ensure!(
        cfg.arm.min_quote_amount + 1e-9 >= live_min_quote,
        "config min_quote_amount ({}) < live exchange min_quote_amount ({live_min_quote})",
        cfg.arm.min_quote_amount
    );
    ensure!(
        cfg.arm.strategy.quote_notional_usd + 1e-9 >= live_min_quote,
        "quote_notional_usd ({}) < live min_quote_amount ({live_min_quote})",
        cfg.arm.strategy.quote_notional_usd
    );
    if let Some(last_px) = meta.last_trade_price
        && last_px.is_finite()
        && last_px > 0.0
    {
        let est_qty = cfg.arm.strategy.quote_notional_usd / last_px;
        ensure!(
            est_qty >= live_min_base,
            "quote_notional_usd ({}) / last_px ({last_px}) = {est_qty:.6} < live min_base_amount ({live_min_base})",
            cfg.arm.strategy.quote_notional_usd
        );
    }
    report.push(
        "contract_meta",
        true,
        format!(
            "{} mkt={} active perp (px_dec={}, sz_dec={}, min_base={live_min_base}, min_quote={live_min_quote}, imf={:?})",
            meta.symbol,
            market_id,
            meta.price_decimals,
            meta.size_decimals,
            meta.default_initial_margin_fraction
        ),
    );

    // 2. Account fee tier (Standard 0/0), flat position, and worst-case initial margin fit
    let acct =
        fetch_account_preflight(&http, base_url, account_index, market_id, None, now_ms).await?;
    ensure_lighter_standard_account(acct.account_type)?;
    let pos_dec =
        Decimal::from_f64_retain(acct.position_qty).context("non-finite Lighter position")?;
    let dust_dec =
        Decimal::from_f64_retain(cfg.arm.dust_tolerance()).context("non-finite dust tolerance")?;
    let trading = LighterTrading::with_credentials_and_precision(
        market_id,
        creds,
        Some(
            crate::exchanges::lighter::rest_guard::LighterMarketPrecision {
                symbol: cfg.arm.symbol.clone(),
                size_decimals: cfg.arm.size_decimals,
                price_decimals: cfg.arm.price_decimals,
            },
        ),
        None,
    )
    .await
    .context("initialize LighterTrading for authenticated read-only preflight")?;
    let open_orders = trading.get_active_orders().await?;
    ensure_venue_flat_start(
        &cfg.lighter_domain,
        &cfg.arm.symbol,
        open_orders.len(),
        pos_dec,
        dust_dec,
    )?;
    report.push(
        "account_flat_and_tier",
        true,
        format!(
            "account={account_index} Standard(0) flat pos={} open_orders=0 equity=${:.4} avail=${:.4}",
            acct.position_qty, acct.equity_usd, acct.available_balance_usd
        ),
    );

    let imf_bps = meta.default_initial_margin_fraction.unwrap_or(5_000) as f64;
    let worst_case_im_usd = cfg.arm.strategy.max_position_notional_usd * (imf_bps / 10_000.0);
    let allowed_im_usd = acct.available_balance_usd * cfg.max_total_im_fraction;
    ensure!(
        worst_case_im_usd <= allowed_im_usd,
        "worst-case IM (${worst_case_im_usd:.2} = max_pos ${:.2} * imf {:.1}%) exceeds {:.0}% of available_balance (${:.2} -> cap ${allowed_im_usd:.2})",
        cfg.arm.strategy.max_position_notional_usd,
        imf_bps / 100.0,
        cfg.max_total_im_fraction * 100.0,
        acct.available_balance_usd
    );
    report.push(
        "initial_margin_fit",
        true,
        format!(
            "worst_case_im=${worst_case_im_usd:.2} <= cap=${allowed_im_usd:.2} (avail=${:.2})",
            acct.available_balance_usd
        ),
    );

    // 3. Journal & DailyLossGuard read-only verification
    let restart = ExecutionJournal::check_clean_restart(&cfg.journal_path)?;
    report.push(
        "execution_journal",
        true,
        format!(
            "clean (next_epoch={}, records={})",
            restart.next_session_epoch, restart.total_records
        ),
    );
    let today = utc_day_from_ms(now_ms);
    DailyLossGuard::check_startup(
        &cfg.daily_loss_state_path,
        cfg.daily_loss_limit_pct,
        acct.equity_usd,
        today,
    )?;
    report.push(
        "daily_loss_budget",
        true,
        format!(
            "within UTC daily budget ({:.1}% limit on equity=${:.4})",
            cfg.daily_loss_limit_pct * 100.0,
            acct.equity_usd
        ),
    );

    // 4. Optional SHM feed availability check (non-fatal if feeder not running on offline host,
    //    strict if shm_path exists)
    let shm_info = if cfg.shm_path.exists() {
        let path_str = cfg.shm_path.to_str().context("non-UTF8 shm_path")?;
        let mut reader = ShmReader::open(path_str, NUM_SYMBOLS)?;
        let slots = reader.read_all_exchanges(cfg.arm.symbol_id);
        let tgt = &slots[usize::from(cfg.arm.target_exchange_id)].1;
        let tgt_ok = tgt.bid_price > 0.0 && tgt.ask_price > tgt.bid_price;
        let fresh_refs = cfg
            .arm
            .ref_exchange_ids
            .iter()
            .filter(|&&ex| {
                let s = &slots[usize::from(ex)].1;
                s.bid_price > 0.0 && s.ask_price > s.bid_price
            })
            .count();
        ensure!(
            tgt_ok,
            "SHM target book (exch={}, sid={}) is empty or invalid",
            cfg.arm.target_exchange_id,
            cfg.arm.symbol_id
        );
        report.push(
            "shm_feed",
            true,
            format!(
                "target bid={:.4} ask={:.4}, active_refs={fresh_refs}/{}",
                tgt.bid_price,
                tgt.ask_price,
                cfg.arm.ref_exchange_ids.len()
            ),
        );
        json!({
            "present": true,
            "target_bid": tgt.bid_price,
            "target_ask": tgt.ask_price,
            "active_refs": fresh_refs,
        })
    } else {
        report.push("shm_feed", false, "shm_path absent on host".to_owned());
        bail!("shm_path {} does not exist", cfg.shm_path.display());
    };

    Ok(json!({
        "status": "ready",
        "summary": report.summary_line(),
        "account_index": account_index,
        "domain": cfg.lighter_domain,
        "chain_id": domain.chain_id(),
        "symbol": cfg.arm.symbol,
        "market_id": market_id,
        "equity_usd": acct.equity_usd,
        "available_balance_usd": acct.available_balance_usd,
        "worst_case_im_usd": worst_case_im_usd,
        "allowed_im_usd": allowed_im_usd,
        "shm": shm_info,
    }))
}
