//! Offline `--check`, shared startup contract/margin verification, and read-only
//! authenticated `--canary-preflight` for `lighter_queue_mm`.

use super::config::LighterQueueMmConfig;
use super::venue::{LighterContractMeta, fetch_account_with_evidence, fetch_contract_meta};
use super::{build_http_client, read_env_map, resolve_lighter_domain};
use crate::daily_loss::{DailyLossGuard, utc_day_from_ms};
use crate::exchanges::lighter::trading::{LighterCredentials, LighterTrading};
use crate::execution::ExecutionJournal;
use crate::runtime::app_harness::PreflightReport;
use crate::runtime::runners::common_preflight::{
    ensure_lighter_standard_account, ensure_venue_flat_start, validate_l1_address_isolation,
};
use crate::runtime::runners::shadow::{ShmSlotDecode, decode_shm_slot, read_shm_slots};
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

pub(crate) fn canonical_symbol_matches(config_sym: &str, venue_sym: &str) -> bool {
    let c = config_sym.trim().to_ascii_uppercase();
    let v = venue_sym.trim().to_ascii_uppercase();
    if c.is_empty() || v.is_empty() {
        return false;
    }
    v == c || v == format!("{c}-USD") || v == format!("{c}-PERP") || v == format!("{c}USD")
}

pub(super) fn meta_pre_close(cfg: &LighterQueueMmConfig, now_ms: u64) -> bool {
    use crate::strategy::rwa_calendar::{
        DEFAULT_MULTI_DAY_GAP_MS, DEFAULT_RWA_FLATTEN_LEAD_MS, is_in_rwa_pre_close_flatten_window,
        is_rwa_equity_symbol,
    };
    cfg.lighter_domain == "robinhood"
        && is_rwa_equity_symbol(&cfg.arm.symbol)
        && is_in_rwa_pre_close_flatten_window(
            now_ms,
            DEFAULT_RWA_FLATTEN_LEAD_MS,
            DEFAULT_MULTI_DAY_GAP_MS,
        )
}

/// Return `true` when configured session gating or the NYSE RTH open guard blocks new opening
/// quotes at `now_ms` (reduce-only exits remain active; OMS pulls resting/pending opening quotes).
pub(super) fn session_blocks_entries(cfg: &LighterQueueMmConfig, now_ms: u64) -> bool {
    use crate::strategy::rwa_calendar::{
        SessionCalendarMode, classify_track03_utc_session, is_in_nyse_rth_open_guard,
    };
    if is_in_nyse_rth_open_guard(
        now_ms,
        cfg.pre_rth_open_cancel_lead_ms,
        cfg.rth_open_blackout_ms,
    ) {
        return true;
    }
    if let Some(ref allowed) = cfg.allowed_utc_sessions {
        let mode = cfg
            .session_calendar_mode
            .unwrap_or(SessionCalendarMode::NyseActualHours);
        let sess = classify_track03_utc_session(now_ms, Some(mode));
        if !allowed.contains(&sess) {
            return true;
        }
    }
    false
}

/// Validate live Lighter `orderBookDetails` metadata against the configured arm and return the
/// live initial margin fraction in bps. Shared by both `--canary-preflight` and live startup.
pub(crate) fn verify_contract_meta(
    cfg: &LighterQueueMmConfig,
    meta: &LighterContractMeta,
) -> Result<f64> {
    if let Some(ref shield) = cfg.arm.lead_cancel_shield {
        ensure!(
            !shield.require_sweep_surge,
            "arm '{}' lead_cancel_shield.require_sweep_surge is unsupported by lighter_queue_mm (Lighter public trades are target-venue only, never a lead-venue sweep feed)",
            cfg.arm.symbol
        );
    }
    ensure!(
        canonical_symbol_matches(&cfg.arm.symbol, &meta.symbol),
        "Lighter market_id={} symbol mismatch: live='{}', config='{}'",
        cfg.arm.market_id,
        meta.symbol,
        cfg.arm.symbol
    );
    ensure!(
        meta.price_decimals == cfg.arm.price_decimals
            && meta.size_decimals == cfg.arm.size_decimals,
        "Lighter market {} ({}) precision mismatch: live price_dec={} size_dec={}, config price_dec={} size_dec={}",
        cfg.arm.market_id,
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
    let imf_bps = meta.default_initial_margin_fraction.unwrap_or(5_000) as f64;
    ensure!(
        imf_bps.is_finite() && (1.0..=10_000.0).contains(&imf_bps),
        "invalid live default_initial_margin_fraction ({imf_bps} bps)"
    );
    Ok(imf_bps)
}

/// Enforce worst-case initial margin fit against `min(available_balance_usd, allocated_capital_usd)`.
pub(crate) fn verify_margin_fit(
    cfg: &LighterQueueMmConfig,
    available_balance_usd: f64,
    imf_bps: f64,
) -> Result<(f64, f64)> {
    ensure!(
        available_balance_usd.is_finite() && available_balance_usd > 0.0,
        "invalid or non-positive available_balance_usd ({available_balance_usd})"
    );
    let worst_case_im_usd = cfg.arm.strategy.max_position_notional_usd * (imf_bps / 10_000.0);
    let effective_capital_usd = available_balance_usd.min(cfg.allocated_capital_usd);
    let allowed_im_usd = effective_capital_usd * cfg.max_total_im_fraction;
    ensure!(
        worst_case_im_usd <= allowed_im_usd + 1e-9,
        "worst-case IM (${worst_case_im_usd:.2} = max_pos ${:.2} * imf {:.1}%) exceeds {:.0}% of min(available=${available_balance_usd:.2}, allocated=${:.2}) -> cap ${allowed_im_usd:.2}",
        cfg.arm.strategy.max_position_notional_usd,
        imf_bps / 100.0,
        cfg.max_total_im_fraction * 100.0,
        cfg.allocated_capital_usd
    );
    Ok((worst_case_im_usd, allowed_im_usd))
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
        "quote_expiry_secs": cfg.quote_expiry_secs,
        "use_lighter_ws": cfg.use_lighter_ws,
        "use_public_trade_stream": cfg.use_public_trade_stream,
    }))
}

pub(super) fn verify_account_time(
    cfg: &LighterQueueMmConfig,
    time_ms: Option<u64>,
    now_ms: u64,
) -> Result<()> {
    let tx_ms =
        time_ms.context("missing or unsupported REST transaction_time for WS reconciliation")?;
    ensure!(
        tx_ms <= now_ms.saturating_add(cfg.max_venue_clock_skew_ms),
        "Lighter account transaction_time exceeds max_venue_clock_skew_ms"
    );
    Ok(())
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
    ensure!(
        !meta_pre_close(&cfg, now_ms),
        "META multi-day pre-close window"
    );
    let http = build_http_client()?;

    let mut report = PreflightReport::new("lighter_queue_mm", &cfg.network, "canary_preflight");

    // 1. Live contract metadata check (symbol, active perp, decimals, min base/quote, IM fraction)
    let meta = fetch_contract_meta(&http, base_url, market_id, None, now_ms).await?;
    let imf_bps = verify_contract_meta(&cfg, &meta)?;
    report.push(
        "contract_meta",
        true,
        format!(
            "{} mkt={} active perp (px_dec={}, sz_dec={}, imf={imf_bps:.0}bps)",
            meta.symbol, market_id, meta.price_decimals, meta.size_decimals
        ),
    );

    // 2. Account fee tier (Standard 0/0), flat position, and worst-case initial margin fit
    let (acct, position) = fetch_account_with_evidence(
        &http,
        base_url,
        account_index,
        market_id,
        Some(&cfg.arm.symbol),
        None,
        now_ms,
    )
    .await?;
    ensure_lighter_standard_account(acct.account_type)?;
    if cfg.use_lighter_ws {
        verify_account_time(
            &cfg,
            position
                .transaction_time
                .and_then(crate::exchanges::lighter::position::transaction_time_ms),
            clock.now_unix_ms(),
        )?;
    }
    let pos_dec = position.position;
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
            pos_dec, acct.equity_usd, acct.available_balance_usd
        ),
    );

    let (worst_case_im_usd, allowed_im_usd) =
        verify_margin_fit(&cfg, acct.available_balance_usd, imf_bps)?;
    report.push(
        "initial_margin_fit",
        true,
        format!(
            "worst_case_im=${worst_case_im_usd:.2} <= cap=${allowed_im_usd:.2} (avail=${:.2}, alloc=${:.2})",
            acct.available_balance_usd, cfg.allocated_capital_usd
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

    // 4. SHM feed liveness, freshness, and forward clock-skew check
    let shm_info = if cfg.shm_path.exists() {
        let path_str = cfg.shm_path.to_str().context("non-UTF8 shm_path")?;
        let mut reader = ShmReader::open(path_str, NUM_SYMBOLS)?;
        let slots = read_shm_slots(
            &mut reader,
            cfg.arm.symbol_id,
            std::iter::once(cfg.arm.target_exchange_id)
                .chain(cfg.arm.ref_exchange_ids.iter().copied()),
        );
        let check_now = clock.now_unix_ms();
        let tgt = match decode_shm_slot(&slots, cfg.arm.target_exchange_id, cfg.arm.symbol_id) {
            ShmSlotDecode::Valid(t) => t,
            ShmSlotDecode::Empty | ShmSlotDecode::InvalidOrCrossed => {
                bail!(
                    "SHM target book (exch={}, sid={}) is empty or invalid",
                    cfg.arm.target_exchange_id,
                    cfg.arm.symbol_id
                );
            }
        };
        let tgt_rx_ms = tgt.feeder_receipt_ms.unwrap_or(tgt.recv_ms);
        ensure!(
            tgt_rx_ms <= check_now.saturating_add(cfg.max_venue_clock_skew_ms),
            "SHM target book receipt timestamp {} (source_ms={}) exceeds now {} by more than max_venue_clock_skew_ms={}",
            tgt_rx_ms,
            tgt.recv_ms,
            check_now,
            cfg.max_venue_clock_skew_ms
        );
        let age_ms = check_now.saturating_sub(tgt_rx_ms);
        ensure!(
            age_ms <= cfg.arm.strategy.max_book_age_ms,
            "SHM target book is stale ({age_ms}ms > max_book_age_ms={}ms; feeder_receipt_ms={:?}, source_ms={})",
            cfg.arm.strategy.max_book_age_ms,
            tgt.feeder_receipt_ms,
            tgt.recv_ms
        );
        let fresh_refs = cfg
            .arm
            .ref_exchange_ids
            .iter()
            .filter(|&&ex| {
                matches!(
                    decode_shm_slot(&slots, ex, cfg.arm.symbol_id),
                    ShmSlotDecode::Valid(r)
                        if r.feeder_receipt_ms.unwrap_or(r.recv_ms)
                            <= check_now.saturating_add(cfg.max_venue_clock_skew_ms)
                )
            })
            .count();
        report.push(
            "shm_feed",
            true,
            format!(
                "target bid={:.4} ask={:.4} age={age_ms}ms, active_refs={fresh_refs}/{}",
                tgt.bid,
                tgt.ask,
                cfg.arm.ref_exchange_ids.len()
            ),
        );
        json!({
            "present": true,
            "target_bid": tgt.bid,
            "target_ask": tgt.ask,
            "age_ms": age_ms,
            "feeder_receipt_ms": tgt.feeder_receipt_ms,
            "source_ms": tgt.recv_ms,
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

#[cfg(test)]
mod shm_isolation_tests {
    use super::super::live::read_shm_tick_into_oms;
    use super::super::oms::{LighterQueueOms, TargetBookPoll};
    use super::super::tests::sample_config;
    use super::*;
    use crate::config::{EXCH_ARCUS, EXCH_LIGHTER, EXCH_LIGHTER_ROBINHOOD, EXCH_TRADEXYZ};
    use crate::shm_reader::{NUM_EXCHANGES, SHM_MAGIC_V12, ShmBboMessage};
    use std::time::{Duration, Instant};

    #[test]
    fn read_shm_tick_into_oms_ignores_unrelated_stuck_exchange_seqlocks() {
        let dir = std::env::temp_dir().join(format!("lqm_shm_iso_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut cfg = sample_config(&dir);
        cfg.arm.ref_exchange_ids = vec![EXCH_LIGHTER];
        let path = dir.join("bbo.shm");
        let (sid, now_ms, hdr) = (cfg.arm.symbol_id, 1_797_548_355_000_u64, NUM_SYMBOLS * 8);
        let slot_sz = std::mem::size_of::<ShmBboMessage>();
        let mut buf = vec![0_u8; hdr + NUM_SYMBOLS * NUM_EXCHANGES * slot_sz];
        buf[hdr + 48..hdr + 64].copy_from_slice(&SHM_MAGIC_V12);
        for (exch, bid, ask) in [
            (EXCH_LIGHTER, 500.0, 500.2),
            (EXCH_LIGHTER_ROBINHOOD, 500.05, 500.15),
        ] {
            let msg = ShmBboMessage {
                seqlock: 2,
                msg_type: 1,
                exchange_id: exch,
                symbol_id: sid,
                timestamp_ns: now_ms * 1_000_000,
                bid_price: bid,
                bid_size: 5.0,
                ask_price: ask,
                ask_size: 5.0,
                _reserved: [0; 16],
            };
            let off = hdr + (usize::from(sid) * NUM_EXCHANGES + usize::from(exch)) * slot_sz;
            // SAFETY: `ShmBboMessage` is a `#[repr(C)]` plain struct of size `slot_sz`.
            let raw = unsafe {
                std::slice::from_raw_parts((&msg as *const ShmBboMessage).cast::<u8>(), slot_sz)
            };
            buf[off..off + slot_sz].copy_from_slice(raw);
        }
        for stuck in [
            0_usize,
            1,
            usize::from(EXCH_ARCUS),
            usize::from(EXCH_TRADEXYZ),
        ] {
            let off = hdr + (usize::from(sid) * NUM_EXCHANGES + stuck) * slot_sz;
            buf[off..off + 4].copy_from_slice(&1_u32.to_le_bytes());
        }
        std::fs::write(&path, &buf).unwrap();

        let mut oms = LighterQueueOms::new(
            cfg.arm.clone(),
            cfg.max_price_band_bps,
            cfg.max_venue_clock_skew_ms,
            cfg.defense,
        )
        .unwrap();
        let mut reader = ShmReader::open(path.to_str().unwrap(), NUM_SYMBOLS).unwrap();
        let mut last_depth = 0_u64;
        let t0 = Instant::now();
        let (tgt, _) =
            read_shm_tick_into_oms(&mut reader, None, &cfg, &mut oms, &mut last_depth, now_ms);
        assert_eq!(reader.exhausted_spins(), 0);
        assert!(t0.elapsed() < Duration::from_millis(20));
        assert!(matches!(tgt, TargetBookPoll::Valid(_)));

        let tgt_off = hdr
            + (usize::from(sid) * NUM_EXCHANGES + usize::from(EXCH_LIGHTER_ROBINHOOD)) * slot_sz;
        buf[tgt_off..tgt_off + 4].copy_from_slice(&1_u32.to_le_bytes());
        std::fs::write(&path, &buf).unwrap();
        let mut reader2 = ShmReader::open(path.to_str().unwrap(), NUM_SYMBOLS).unwrap();
        let (tgt2, _) =
            read_shm_tick_into_oms(&mut reader2, None, &cfg, &mut oms, &mut last_depth, now_ms);
        assert!(matches!(tgt2, TargetBookPoll::Empty));
        assert_eq!(reader2.exhausted_spins(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_shm_tick_prefers_abi_v2_feeder_receipt_ms_over_stale_venue_ts() {
        let dir = std::env::temp_dir().join(format!("lqm_shm_rx_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut cfg = sample_config(&dir);
        cfg.arm.ref_exchange_ids = vec![EXCH_LIGHTER];
        let path = dir.join("bbo.shm");
        let (sid, now_ms, hdr) = (cfg.arm.symbol_id, 1_797_548_355_000_u64, NUM_SYMBOLS * 8);
        let venue_ms = now_ms - 12_000;
        let receipt_ms = now_ms - 15;
        let slot_sz = std::mem::size_of::<ShmBboMessage>();
        let mut buf = vec![0_u8; hdr + NUM_SYMBOLS * NUM_EXCHANGES * slot_sz];
        buf[hdr + 48..hdr + 64].copy_from_slice(&SHM_MAGIC_V12);
        for (exch, bid, ask) in [
            (EXCH_LIGHTER, 500.0, 500.2),
            (EXCH_LIGHTER_ROBINHOOD, 500.05, 500.15),
        ] {
            let mut msg = ShmBboMessage {
                seqlock: 2,
                msg_type: 1,
                exchange_id: exch,
                symbol_id: sid,
                timestamp_ns: venue_ms * 1_000_000,
                bid_price: bid,
                bid_size: 5.0,
                ask_price: ask,
                ask_size: 5.0,
                _reserved: [0; 16],
            };
            msg.set_feeder_receipt_ns(receipt_ms * 1_000_000);
            let off = hdr + (usize::from(sid) * NUM_EXCHANGES + usize::from(exch)) * slot_sz;
            // SAFETY: `ShmBboMessage` is a `#[repr(C)]` plain struct of size `slot_sz`.
            let raw = unsafe {
                std::slice::from_raw_parts((&msg as *const ShmBboMessage).cast::<u8>(), slot_sz)
            };
            buf[off..off + slot_sz].copy_from_slice(raw);
        }
        std::fs::write(&path, &buf).unwrap();

        let mut oms = LighterQueueOms::new(
            cfg.arm.clone(),
            cfg.max_price_band_bps,
            cfg.max_venue_clock_skew_ms,
            cfg.defense,
        )
        .unwrap();
        let mut reader = ShmReader::open(path.to_str().unwrap(), NUM_SYMBOLS).unwrap();
        let mut last_depth = 0_u64;
        let (tgt, _) =
            read_shm_tick_into_oms(&mut reader, None, &cfg, &mut oms, &mut last_depth, now_ms);
        match tgt {
            TargetBookPoll::Valid(upd) => {
                assert_eq!(upd.received_at_ms, receipt_ms);
                assert_eq!(upd.source_ms, Some(venue_ms));
            }
            other => panic!("expected Valid update, got {other:?}"),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
