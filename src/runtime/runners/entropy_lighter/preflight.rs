use super::venues::{
    LighterAccountsResp, LiveHandles, fetch_lighter_book_waf_aware, parse_hl_market_position,
    parse_lighter_equity, parse_networks, resolve_lighter_market_detail,
    validate_lighter_core_env_and_l1_isolation,
};
use super::{ShmBookFeed, build_http_client, load_config, read_env_map};
use crate::exchanges::hyperliquid::{
    HyperliquidInfo, HyperliquidSigner, HyperliquidTrading, SharedNoncePool,
    aggregate_multi_dex_equity_with_unified_spot,
};
use crate::exchanges::lighter::trading::{LighterCredentials, LighterTrading};
use crate::execution::journal::ExecutionJournal;
use crate::order_tracker::OrderTracker;
use crate::runtime::app_harness::PreflightReport;
use crate::runtime::runners::common_preflight::ensure_lighter_fee_tier_account;
use crate::strategy::basis_core::session_regime_at;
use crate::strategy::kalman_basis::SessionRegime;
use crate::strategy::rwa_calendar::{SessionCalendarMode, resolve_session_regime};
use crate::strategy::sequential_basis::{
    EntropyLighterConfig, SequentialLegConstraints, validate_entropy_market_preflight,
    verified_venue_capabilities,
};
use aleph_domain::Clock;
use anyhow::{Context, Result, ensure};
use chrono::NaiveDate;
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;
use serde::Serialize;
use serde_json::json;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Acquire cross-route POSIX `flock` account locks for a live `entropy_lighter` session.
pub(super) fn lock_live_handles(
    handles: &LiveHandles,
) -> Result<Vec<crate::runtime::app_harness::ProcessLockGuard>> {
    crate::runtime::account_locks::lock_hl_lighter_live(
        &handles.cfg.network,
        &handles.hl_account,
        None,
        handles.lighter_domain.lock_slug(),
        handles.lighter_creds.account_index(),
        &handles.lighter_creds.all_api_key_indices(),
        i32::try_from(handles.cfg.lighter_market_id)
            .context("lighter_market_id out of i32 range")?,
    )
}

/// Resolve the persistent per-lane Lighter nonce high-water directory,
/// defaulting to the parent directory of `cfg.journal_path` (or `"state"`).
pub(in crate::runtime::runners) fn resolved_nonce_high_water_dir(
    cfg: &EntropyLighterConfig,
) -> PathBuf {
    if let Some(ref dir) = cfg.nonce_high_water_dir {
        return dir.clone();
    }
    cfg.journal_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("state"))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct QuietDefectsPreflight {
    pub session_bands_wired: bool,
    pub timezone_rth_boundary_verified: bool,
    pub notional_within_portfolio_cap: bool,
    pub roundtrip_fee_gate_active: bool,
}

fn utc_epoch_ms(year: i32, month: u32, day: u32, hour: u32, min: u32) -> Option<u64> {
    NaiveDate::from_ymd_opt(year, month, day)?
        .and_hms_opt(hour, min, 0)
        .and_then(|dt| u64::try_from(dt.and_utc().timestamp_millis()).ok())
}

pub(crate) fn verify_timezone_rth_boundaries() -> bool {
    let nominal_cases = [
        (2026, 1, 15, 14, 29, SessionRegime::PreMarket),
        (2026, 1, 15, 14, 30, SessionRegime::UsRth),
        (2026, 1, 15, 20, 59, SessionRegime::UsRth),
        (2026, 1, 15, 21, 0, SessionRegime::PostMarket),
        (2026, 7, 15, 13, 29, SessionRegime::PreMarket),
        (2026, 7, 15, 13, 30, SessionRegime::UsRth),
        (2026, 7, 15, 19, 59, SessionRegime::UsRth),
        (2026, 7, 15, 20, 0, SessionRegime::PostMarket),
        (2026, 7, 18, 15, 0, SessionRegime::OffHours),
    ];
    let nominal_ok = nominal_cases
        .into_iter()
        .all(|(y, m, d, hh, mm, expected)| {
            utc_epoch_ms(y, m, d, hh, mm).is_some_and(|ts| {
                session_regime_at(ts) == expected
                    && resolve_session_regime(ts, SessionCalendarMode::NominalUsEastern) == expected
            })
        });
    // Live RWA NyseActualHours: Juneteenth 2026-06-19 12:00 ET (16:00 UTC) -> OffHours;
    // Christmas Eve half-day 2026-12-24 13:05 ET (18:05 UTC) -> PostMarket.
    let nyse_cases = [
        (2026, 6, 19, 16, 0, SessionRegime::OffHours),
        (2026, 12, 24, 18, 5, SessionRegime::PostMarket),
    ];
    let nyse_ok = nyse_cases.into_iter().all(|(y, m, d, hh, mm, expected)| {
        utc_epoch_ms(y, m, d, hh, mm).is_some_and(|ts| {
            resolve_session_regime(ts, SessionCalendarMode::NyseActualHours) == expected
        })
    });
    nominal_ok && nyse_ok
}

pub fn evaluate_quiet_defects_preflight(cfg: &EntropyLighterConfig) -> QuietDefectsPreflight {
    let core_cfg = cfg.to_basis_core_config();
    let session_bands_wired = core_cfg.session_bands.is_some_and(|sb| {
        sb.enabled == cfg.session_bands.enabled
            && (sb.us_rth.entry_bp - cfg.session_bands.us_rth.entry_bp).abs() < 1e-12
            && (sb.us_rth.exit_bp - cfg.session_bands.us_rth.exit_bp).abs() < 1e-12
            && (sb.us_rth.max_entry_bp - cfg.session_bands.us_rth.max_entry_bp).abs() < 1e-12
            && (sb.us_rth.slippage_bps - cfg.session_bands.us_rth.slippage_bps).abs() < 1e-12
            && (sb.non_rth.entry_bp - cfg.session_bands.non_rth.entry_bp).abs() < 1e-12
            && (sb.non_rth.exit_bp - cfg.session_bands.non_rth.exit_bp).abs() < 1e-12
            && (sb.non_rth.max_entry_bp - cfg.session_bands.non_rth.max_entry_bp).abs() < 1e-12
            && (sb.non_rth.slippage_bps - cfg.session_bands.non_rth.slippage_bps).abs() < 1e-12
    });
    let timezone_rth_boundary_verified = verify_timezone_rth_boundaries();
    let notional_within_portfolio_cap = cfg.clip_usd.is_finite()
        && cfg.max_notional_usd.is_finite()
        && cfg.clip_usd <= cfg.max_notional_usd + 1e-9
        && cfg
            .portfolio_cap
            .max_gross_notional_usd
            .is_none_or(|cap| cap.is_finite() && cap > 0.0 && cfg.max_notional_usd <= cap + 1e-9);
    let roundtrip_fee_gate_active = cfg.enforce_roundtrip_fee_gate
        && cfg.fee_rebate_bps == 0.0
        && cfg.total_roundtrip_fee_bps().is_finite()
        && cfg.total_roundtrip_fee_bps() >= 0.0;

    QuietDefectsPreflight {
        session_bands_wired,
        timezone_rth_boundary_verified,
        notional_within_portfolio_cap,
        roundtrip_fee_gate_active,
    }
}

fn validate_entry_lifetime(cfg: &EntropyLighterConfig) -> Result<()> {
    ensure!(
        cfg.track02_extensions
            .is_none_or(|e| e.leg1_passive_wait_ms == 0),
        "shared Entropy × Lighter accounts have no verified cancel lease for resting entry orders; set track02_extensions.leg1_passive_wait_ms = 0 for IOC entry"
    );
    Ok(())
}

pub fn validate_canary_live(cfg: &EntropyLighterConfig) -> Result<QuietDefectsPreflight> {
    validate_entry_lifetime(cfg)?;
    validate_shared_canary_config(cfg)
}

pub(in crate::runtime::runners) fn validate_shared_canary_config(
    cfg: &EntropyLighterConfig,
) -> Result<QuietDefectsPreflight> {
    cfg.validate_canary_live()?;
    let preflight = evaluate_quiet_defects_preflight(cfg);
    ensure!(
        preflight.session_bands_wired,
        "quiet-defects preflight failed: session_bands not wired to BasisCoreConfig"
    );
    ensure!(
        preflight.timezone_rth_boundary_verified,
        "quiet-defects preflight failed: timezone RTH/DST boundary check failed"
    );
    ensure!(
        preflight.notional_within_portfolio_cap,
        "quiet-defects preflight failed: clip_usd <= max_notional_usd <= portfolio_cap.max_gross_notional_usd violated"
    );
    ensure!(
        preflight.roundtrip_fee_gate_active,
        "quiet-defects preflight failed: roundtrip fee gate is not active"
    );
    Ok(preflight)
}

pub fn build_check_json(cfg: &EntropyLighterConfig) -> Result<serde_json::Value> {
    validate_entry_lifetime(cfg)?;
    let (lighter_cap, hl_cap) = verified_venue_capabilities()?;
    let corp_guard = cfg.corporate_actions.build_static_guard(&cfg.hl_coin);
    let quiet_defects = evaluate_quiet_defects_preflight(cfg);
    Ok(json!({
        "status": "Configuration OK",
        "network": cfg.network,
        "hl_dex": cfg.hl_dex,
        "hl_coin": cfg.hl_coin,
        "lighter_market_id": cfg.lighter_market_id,
        "lighter_symbol": cfg.lighter_symbol,
        "execution_mode": cfg.execution_mode,
        "entry_order_lifetime": "venue_ioc_only",
        "first_leg": cfg.first_leg,
        "dynamic_leg_switching": cfg.dynamic_leg_switching,
        "enforce_roundtrip_fee_gate": cfg.enforce_roundtrip_fee_gate,
        "total_roundtrip_fee_bps": cfg.total_roundtrip_fee_bps(),
        "fee_rebate_bps": cfg.fee_rebate_bps,
        "dry_run": cfg.dry_run,
        "live_enabled": cfg.live_enabled,
        "clip_usd": cfg.clip_usd,
        "max_notional_usd": cfg.max_notional_usd,
        "canary_max_order_usd": cfg.canary_max_order_usd,
        "canary_max_total_notional_usd": cfg.canary_max_total_notional_usd,
        "max_worst_case_residual_notional_usd": cfg.max_worst_case_residual_notional_usd,
        "orphan_unwind": cfg.orphan_unwind,
        "session_bands": cfg.session_bands,
        "lighter_capability_tier": format!("{}:{}", lighter_cap.venue_id, lighter_cap.tier),
        "lighter_limits": {
            "max_creates_per_min": lighter_cap.max_creates_per_min,
            "max_cancels_per_min": lighter_cap.max_cancels_per_min,
            "max_rest_requests_per_min": lighter_cap.max_rest_requests_per_min,
        },
        "hl_capability_tier": format!("{}:{}", hl_cap.venue_id, hl_cap.tier),
        "require_hl_growth_mode": cfg.require_hl_growth_mode,
        "max_hl_deployer_fee_scale": cfg.max_hl_deployer_fee_scale,
        "require_isolated_lighter_address": cfg.require_isolated_lighter_address,
        "kill_switch_path": cfg.kill_switch_path,
        "shared_quota_dir": cfg.lighter_budget.shared_quota_dir,
        "portfolio_cap": cfg.portfolio_cap,
        "corporate_action_guard": corp_guard,
        "session_bands_wired": quiet_defects.session_bands_wired,
        "timezone_rth_boundary_verified": quiet_defects.timezone_rth_boundary_verified,
        "notional_within_portfolio_cap": quiet_defects.notional_within_portfolio_cap,
        "roundtrip_fee_gate_active": quiet_defects.roundtrip_fee_gate_active,
    }))
}

pub fn run_check(config_path: &Path) -> Result<()> {
    let cfg = load_config(config_path)?;
    let payload = build_check_json(&cfg)?;
    println!("{}", serde_json::to_string_pretty(&payload)?);
    Ok(())
}

/// Count open orders on `hl_coin` vs sibling coins on the same Hyperliquid DEX.
pub(crate) fn count_hl_open_orders_for_coin(
    open_orders: &[crate::exchanges::hyperliquid::OpenOrder],
    hl_coin: &str,
) -> (usize, usize) {
    let target = open_orders.iter().filter(|o| o.coin == hl_coin).count();
    let foreign = open_orders.len().saturating_sub(target);
    (target, foreign)
}

pub(crate) fn ensure_flat_start_venues(
    hl_open_count: usize,
    lt_open_count: usize,
    inv_entropy: Decimal,
    inv_lighter: Decimal,
    hl_dex: &str,
    lighter_market_id: i64,
) -> Result<()> {
    use crate::runtime::runners::common_preflight::ensure_venue_flat_start;
    ensure_venue_flat_start("Entropy", hl_dex, hl_open_count, inv_entropy, Decimal::ZERO)?;
    ensure_venue_flat_start(
        "Lighter Core",
        &lighter_market_id.to_string(),
        lt_open_count,
        inv_lighter,
        Decimal::ZERO,
    )?;
    Ok(())
}

fn validate_lighter_fee_tier(cfg: &EntropyLighterConfig, account_type: Option<i64>) -> Result<()> {
    ensure_lighter_fee_tier_account(
        cfg.lighter_entry_fee_bps,
        cfg.lighter_exit_fee_bps,
        account_type,
    )
}

pub(crate) async fn run_preflight_checks<C: Clock>(
    cfg: &EntropyLighterConfig,
    env_path: &Path,
    live: bool,
    clock: &C,
) -> Result<(LiveHandles, PreflightReport)> {
    let mut report = PreflightReport::new(
        "entropy_lighter",
        cfg.network.clone(),
        if live { "canary" } else { "preflight" },
    );
    if live {
        let _ = validate_canary_live(cfg)?;
    } else {
        validate_entry_lifetime(cfg)?;
        cfg.validate()?;
    }
    report.push("config", true, "validated");
    report.push(
        "entry_order_lifetime",
        true,
        "venue IOC only on shared accounts",
    );

    ExecutionJournal::check_clean_restart(&cfg.journal_path)?;
    report.push("journal", true, "clean restart");
    let _ = verified_venue_capabilities()?;

    let env_map = read_env_map(env_path)?;
    let hl_master = env_map
        .get("HYPERLIQUID_ACCOUNT_ADDRESS")
        .filter(|s| !s.is_empty())
        .context("missing HYPERLIQUID_ACCOUNT_ADDRESS")?
        .clone();
    let hl_account = env_map
        .get("HYPERLIQUID_VAULT_ADDRESS")
        .filter(|s| !s.trim().is_empty())
        .cloned()
        .unwrap_or_else(|| hl_master.clone());
    let hl_vault = env_map
        .get("HYPERLIQUID_VAULT_ADDRESS")
        .filter(|s| !s.trim().is_empty())
        .cloned();
    let hl_key_hex = env_map
        .get("HYPERLIQUID_AGENT_PRIVATE_KEY")
        .filter(|s| !s.is_empty())
        .context("missing HYPERLIQUID_AGENT_PRIVATE_KEY")?;
    let hl_signer = HyperliquidSigner::from_private_key(hl_key_hex)
        .map_err(|_| anyhow::anyhow!("invalid HYPERLIQUID_AGENT_PRIVATE_KEY"))?;

    let (lighter_creds, l1_isolation) =
        validate_lighter_core_env_and_l1_isolation(cfg, &env_map, &hl_account)?;
    let (hl_net, lighter_domain) = parse_networks(&cfg.network)?;

    let hl_info = HyperliquidInfo::new(hl_net)?;
    hl_info.validate_agent(&hl_signer, &hl_master).await?;
    let _ = hl_info.warm_http().await;
    let http = build_http_client()?;
    let waf_breaker = crate::exchanges::lighter::rest_guard::RestWafCircuitBreaker::new();

    let (hl_markets, lighter_detail, hl_open, core_state, dex_state, lt_acct_resp) = tokio::try_join!(
        hl_info.perpetual_markets(Some(&cfg.hl_dex)),
        resolve_lighter_market_detail(
            &http,
            lighter_domain.rest_url(),
            cfg,
            Some(&waf_breaker),
            clock.now_unix_ms()
        ),
        hl_info.open_orders_for_dex(&hl_account, &cfg.hl_dex),
        hl_info.account_state(&hl_account),
        hl_info.account_state_for_dex(&hl_account, &cfg.hl_dex),
        async {
            let url = format!(
                "{}/api/v1/account?by=index&value={}",
                lighter_domain.rest_url(),
                lighter_creds.account_index()
            );
            super::ws_state::get_json_waf_aware::<LighterAccountsResp>(
                &http,
                &url,
                Some(&waf_breaker),
                clock.now_unix_ms(),
            )
            .await
        }
    )?;

    let hl_market = hl_markets
        .into_iter()
        .find(|m| m.asset.name == cfg.hl_coin)
        .with_context(|| format!("unknown Entropy market {}", cfg.hl_coin))?;
    validate_entropy_market_preflight(&hl_market, cfg)?;

    ensure!(
        lighter_detail
            .symbol
            .eq_ignore_ascii_case(&cfg.lighter_symbol),
        "Lighter Core market {} symbol is '{}', expected '{}'",
        cfg.lighter_market_id,
        lighter_detail.symbol,
        cfg.lighter_symbol
    );
    let inv_entropy = parse_hl_market_position(&dex_state, &cfg.hl_coin)?;

    ensure!(
        lt_acct_resp.code == 200,
        "Lighter Core /api/v1/account returned code {}",
        lt_acct_resp.code
    );
    let lt_acct = lt_acct_resp.account(lighter_creds.account_index())?;
    let inv_lighter = lt_acct.market_position(cfg.lighter_market_id, &lighter_detail.symbol)?;

    let lighter_tracker = Arc::new(OrderTracker::new());
    lighter_tracker.force_sync_position(inv_lighter.to_f64().unwrap_or(0.0));
    let lt_creds_live = LighterCredentials::from_env(|k| env_map.get(k).cloned())?;
    let mut lt_client = LighterTrading::with_credentials_and_precision(
        cfg.lighter_market_id,
        lt_creds_live,
        cfg.lighter_static_precision.clone(),
        Some(&waf_breaker),
    )
    .await?
    .with_nonce_high_water_dir(resolved_nonce_high_water_dir(cfg))?;
    lt_client.validate_symbol(&cfg.lighter_symbol)?;
    lt_client.set_order_tracker(Arc::clone(&lighter_tracker));
    let lt_open = lt_client
        .get_active_orders()
        .await
        .context("Lighter Core /api/v1/accountActiveOrders preflight failed")?;

    let (hl_coin_open, hl_foreign_open) = count_hl_open_orders_for_coin(&hl_open, &cfg.hl_coin);
    if hl_foreign_open > 0 {
        tracing::info!(
            hl_dex = %cfg.hl_dex,
            hl_coin = %cfg.hl_coin,
            foreign_open_orders = hl_foreign_open,
            "ignoring open orders on sibling HL coins during symbol-scoped flat-start preflight"
        );
    }
    ensure_flat_start_venues(
        hl_coin_open,
        lt_open.len(),
        inv_entropy,
        inv_lighter,
        &cfg.hl_coin,
        cfg.lighter_market_id,
    )?;
    report.push(
        "flat_start",
        true,
        "zero HL & Lighter open orders and zero positions",
    );

    let shm_verified = if cfg.shm_book_feed.enabled {
        let mut shm = ShmBookFeed::open_required(cfg)?
            .context("shm_book_feed.enabled = true but failed to open SHM")?;
        let now_ms = clock.now_unix_ms();
        ensure!(
            shm.read_books(cfg, now_ms).is_some(),
            "shm_book_feed enabled but SHM snapshots are missing, stale, or lack feeder_receipt_ms"
        );
        true
    } else {
        false
    };
    let e_book_res = hl_info.l2_book(&cfg.hl_coin).await;
    let _ = e_book_res.context("Entropy REST l2Book preflight failed")?;
    if !shm_verified {
        let l_book_res = fetch_lighter_book_waf_aware(
            &http,
            lighter_domain.rest_url(),
            cfg.lighter_market_id,
            Some(&waf_breaker),
            clock.now_unix_ms(),
            clock,
        )
        .await;
        let _ = l_book_res.context("Lighter Core REST orderBookOrders preflight failed")?;
    }
    report.push("feeds", true, format!("shm_verified={shm_verified}"));

    let hl_user_abstraction = match hl_info.user_abstraction(&hl_account).await {
        Ok(v) => Some(v),
        Err(err) => {
            tracing::warn!(error = %err, "userAbstraction query failed; assuming non-unified HL equity");
            None
        }
    };
    match is_hl_mempool_priority_eligible(hl_user_abstraction.as_deref()) {
        Some(true) => {}
        Some(false) => {
            tracing::warn!(
                user_abstraction = ?hl_user_abstraction,
                "HL account uses non-Standard abstraction; Hyperliquid mempool prioritization only applies to Standard mode (~700-800ms expected vs ~380ms)"
            );
        }
        None => {
            tracing::warn!(
                "HL userAbstraction could not be verified; mempool priority eligibility is unknown"
            );
        }
    }
    let hl_spot_state = if matches!(
        hl_user_abstraction.as_deref(),
        Some("unifiedAccount" | "portfolioMargin")
    ) {
        Some(
            hl_info
                .spot_clearinghouse_state(&hl_account)
                .await
                .context("Hyperliquid unifiedAccount spotClearinghouseState preflight failed")?,
        )
    } else {
        None
    };
    let hl_equity = aggregate_multi_dex_equity_with_unified_spot(
        &core_state,
        &[(&cfg.hl_dex, &dex_state)],
        hl_spot_state.as_ref(),
        hl_user_abstraction.as_deref(),
    )?;
    let hl_equity_usd = hl_equity
        .to_f64()
        .filter(|v| v.is_finite() && *v > 0.0)
        .context("non-positive Entropy/HL equity")?;
    let lighter_equity_usd = parse_lighter_equity(&lt_acct)?;
    let lighter_margin_used_usd =
        super::venues::parse_lighter_margin_used(&lt_acct, lighter_equity_usd);
    validate_lighter_fee_tier(cfg, lt_acct.account_type)?;
    let lighter_account_type = lt_acct.account_type;
    let lighter_transaction_time = lt_acct.transaction_time;

    let constraints = SequentialLegConstraints::from_markets(
        &hl_market.asset,
        lighter_detail.size_decimals,
        lighter_detail.price_decimals,
    )?;
    let hl_trading = HyperliquidTrading::with_shared_nonce(
        hl_info.clone(),
        hl_signer,
        hl_vault,
        SharedNoncePool::default(),
    )?;

    let lighter_trading = if live { Some(lt_client) } else { None };
    let ws = if let Some(ref lt) = lighter_trading
        && cfg.ws_first_execution
    {
        super::ws_state::EntropyLighterWsBundle::spawn_live(
            cfg,
            hl_net,
            &hl_account,
            lighter_domain,
            lighter_creds.account_index(),
            lt,
            Arc::clone(&waf_breaker),
        )?
    } else {
        super::ws_state::EntropyLighterWsBundle::disabled_with_breaker(Arc::clone(&waf_breaker))
    };

    Ok((
        LiveHandles {
            cfg: cfg.clone(),
            hl_account,
            hl_user_abstraction,
            hl_initial_time_ms: dex_state.time,
            hl_info,
            hl_trading,
            hl_market,
            lighter_domain,
            lighter_detail,
            lighter_creds,
            lighter_trading,
            lighter_tracker,
            http,
            constraints,
            l1_isolation,
            hl_equity_usd,
            lighter_equity_usd,
            lighter_margin_used_usd,
            lighter_account_type,
            lighter_transaction_time,
            shm_verified,
            flat_start_verified: true,
            ws,
        },
        report,
    ))
}

/// Fail-closed allowlist for HL mempool prioritization: only explicit Standard modes qualify.
pub(crate) fn is_hl_mempool_priority_eligible(user_abstraction: Option<&str>) -> Option<bool> {
    user_abstraction.map(|mode| matches!(mode, "disabled" | "default" | "standard"))
}

pub async fn run_canary_preflight<C: Clock>(
    config_path: &Path,
    env_path: &Path,
    clock: &C,
) -> Result<()> {
    let cfg = load_config(config_path)?;
    let (handles, report) = run_preflight_checks(&cfg, env_path, false, clock).await?;
    crate::daily_loss::DailyLossGuard::check_startup(
        &cfg.daily_loss_state_path,
        cfg.daily_loss_limit_pct,
        handles.hl_equity_usd + handles.lighter_equity_usd,
        crate::daily_loss::utc_day_from_ms(clock.now_unix_ms()),
    )?;
    let quiet_defects = evaluate_quiet_defects_preflight(&cfg);
    println!(
        "{}",
        serde_json::to_string_pretty(&json!({
            "preflight": "OK",
            "entry_order_lifetime": "venue_ioc_only",
            "report": report.summary_line(),
            "journal_clean": true,
            "network": cfg.network,
            "user_abstraction": handles.hl_user_abstraction,
            "mempool_priority_eligible": is_hl_mempool_priority_eligible(
                handles.hl_user_abstraction.as_deref()
            ),
            "dry_run": cfg.dry_run,
            "live_enabled": cfg.live_enabled,
            "session_bands_wired": quiet_defects.session_bands_wired,
            "timezone_rth_boundary_verified": quiet_defects.timezone_rth_boundary_verified,
            "notional_within_portfolio_cap": quiet_defects.notional_within_portfolio_cap,
            "roundtrip_fee_gate_active": quiet_defects.roundtrip_fee_gate_active,
            "entropy": {
                "coin": handles.hl_market.asset.name,
                "asset_id": handles.hl_market.asset_id,
                "growth_mode": handles.hl_market.asset.growth_mode,
                "deployer_fee_scale": handles.hl_market.asset.deployer_fee_scale,
                "equity_usd": handles.hl_equity_usd,
            },
            "lighter_core": {
                "domain": format!("{:?}", handles.lighter_domain),
                "account_index": handles.lighter_creds.account_index(),
                "account_type": handles.lighter_account_type,
                "transaction_time": handles.lighter_transaction_time,
                "market_id": handles.lighter_detail.market_id,
                "symbol": handles.lighter_detail.symbol,
                "equity_usd": handles.lighter_equity_usd,
                "l1_address_isolated": handles.l1_isolation.isolated,
                "l1_isolation_warning": handles.l1_isolation.warning,
            },
            "shm_verified": handles.shm_verified,
            "feeds_verified": true,
        }))?
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn zero_fee_routes_require_reported_standard_tier() {
        for dex in ["io", "xyz"] {
            let mut cfg = super::EntropyLighterConfig {
                hl_dex: dex.into(),
                ..Default::default()
            };
            assert!(super::validate_lighter_fee_tier(&cfg, None).is_err());
            assert!(super::validate_lighter_fee_tier(&cfg, Some(1)).is_err());
            assert!(super::validate_lighter_fee_tier(&cfg, Some(0)).is_ok());
            // Asymmetric zero-fee on either leg must still require Standard tier.
            cfg.lighter_entry_fee_bps = 1.0;
            cfg.lighter_exit_fee_bps = 0.0;
            assert!(super::validate_lighter_fee_tier(&cfg, Some(1)).is_err());
            assert!(super::validate_lighter_fee_tier(&cfg, None).is_err());
            cfg.lighter_entry_fee_bps = 0.0;
            cfg.lighter_exit_fee_bps = 1.0;
            assert!(super::validate_lighter_fee_tier(&cfg, Some(1)).is_err());
            assert!(super::validate_lighter_fee_tier(&cfg, None).is_err());
            // Paid fees on both legs allow non-Standard or omitted tier.
            cfg.lighter_entry_fee_bps = 1.0;
            cfg.lighter_exit_fee_bps = 1.0;
            assert!(super::validate_lighter_fee_tier(&cfg, Some(1)).is_ok());
            assert!(super::validate_lighter_fee_tier(&cfg, None).is_ok());
        }
    }
    use super::*;
    use crate::exchanges::hyperliquid::OpenOrder;
    use aleph_domain::VirtualClock;

    fn sample_hl_open_order(coin: &str, oid: u64) -> OpenOrder {
        OpenOrder {
            coin: coin.to_string(),
            side: "B".to_string(),
            limit_px: "100.0".to_string(),
            sz: "0.1".to_string(),
            oid,
            timestamp: 1_796_000_000_000,
            cloid: None,
            original_size: None,
        }
    }

    #[test]
    fn hl_open_order_preflight_filters_by_configured_coin_only() {
        let sibling_orders = vec![
            sample_hl_open_order("xyz:META", 1),
            sample_hl_open_order("xyz:AMZN", 2),
        ];
        let (target, foreign) = count_hl_open_orders_for_coin(&sibling_orders, "xyz:NVDA");
        assert_eq!((target, foreign), (0, 2));
        assert!(
            ensure_flat_start_venues(target, 0, Decimal::ZERO, Decimal::ZERO, "xyz:NVDA", 110)
                .is_ok()
        );

        let mixed_orders = vec![
            sample_hl_open_order("xyz:META", 1),
            sample_hl_open_order("xyz:NVDA", 3),
        ];
        let (target_mixed, foreign_mixed) =
            count_hl_open_orders_for_coin(&mixed_orders, "xyz:NVDA");
        assert_eq!((target_mixed, foreign_mixed), (1, 1));
        assert!(
            ensure_flat_start_venues(
                target_mixed,
                0,
                Decimal::ZERO,
                Decimal::ZERO,
                "xyz:NVDA",
                110
            )
            .is_err()
        );
    }

    #[test]
    fn hl_mempool_priority_eligibility_uses_fail_closed_standard_allowlist() {
        assert_eq!(
            is_hl_mempool_priority_eligible(Some("unifiedAccount")),
            Some(false)
        );
        assert_eq!(
            is_hl_mempool_priority_eligible(Some("portfolioMargin")),
            Some(false)
        );
        assert_eq!(
            is_hl_mempool_priority_eligible(Some("dexAbstraction")),
            Some(false)
        );
        assert_eq!(
            is_hl_mempool_priority_eligible(Some("standard")),
            Some(true)
        );
        assert_eq!(is_hl_mempool_priority_eligible(Some("default")), Some(true));
        assert_eq!(
            is_hl_mempool_priority_eligible(Some("disabled")),
            Some(true)
        );
        assert_eq!(is_hl_mempool_priority_eligible(None), None);
    }

    #[tokio::test]
    async fn entry_lifetime_checked_before_credentials_and_preserves_protective_exits() {
        let path =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("config.entropy_lighter_basis.example.toml");
        let mut cfg = load_config(&path).unwrap();
        cfg.dry_run = false;
        cfg.live_enabled = true;
        let ext = cfg.track02_extensions.get_or_insert_with(Default::default);
        ext.leg1_passive_exit_wait_ms = 100;
        let ext_hybrid_wait = ext.hybrid_max_passive_wait_ms;
        assert_eq!(
            build_check_json(&cfg).unwrap()["entry_order_lifetime"],
            "venue_ioc_only"
        );
        validate_canary_live(&cfg).unwrap();
        use aleph_exec::{
            ExecutionIntentKind::ReduceOnlyExit,
            OmsTimeInForce::{Alo, Ioc},
        };
        assert_eq!(
            cfg.passive_order_wait(cfg.first_leg, ReduceOnlyExit, Alo),
            Some(std::time::Duration::from_millis(100))
        );
        assert_eq!(
            cfg.passive_order_wait(cfg.first_leg, ReduceOnlyExit, Ioc),
            None
        );
        assert_eq!(
            cfg.passive_order_wait(cfg.first_leg.other(), ReduceOnlyExit, Alo),
            Some(std::time::Duration::from_millis(ext_hybrid_wait))
        );

        cfg.track02_extensions
            .as_mut()
            .unwrap()
            .leg1_passive_wait_ms = 100;
        assert!(
            build_check_json(&cfg)
                .unwrap_err()
                .to_string()
                .contains("no verified cancel lease")
        );
        assert!(
            validate_canary_live(&cfg)
                .unwrap_err()
                .to_string()
                .contains("no verified cancel lease")
        );
        let error = run_preflight_checks(
            &cfg,
            Path::new("unavailable-synthetic-env"),
            false,
            &VirtualClock::new(1_700_000_000_000),
        )
        .await
        .err()
        .expect("credentials-only preflight must detect an unprotected entry");
        assert!(
            error.to_string().contains("no verified cancel lease"),
            "{error:#}"
        );
    }
}
