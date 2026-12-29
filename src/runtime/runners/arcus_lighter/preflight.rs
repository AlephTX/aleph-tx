use super::venues::{
    ArcusLighterHandles, ArcusWsOrderCache, parse_arcus_creds, parse_arcus_position,
    parse_networks, spawn_lighter_ws_bundle,
};
use super::{
    ShmBookFeed, build_http_client, evaluate_quiet_defects_preflight, load_config, read_env_map,
};
use crate::exchanges::arcus::{self, ArcusInfo, ArcusSigner, ArcusTrading};
use crate::exchanges::lighter::rest_guard::{RestWafCircuitBreaker, get_json_waf_aware};
use crate::exchanges::lighter::trading::{LighterCredentials, LighterTrading};
use crate::order_tracker::OrderTracker;
use crate::runtime::runners::common_preflight::{
    ensure_lighter_fee_tier_account, ensure_venue_flat_start, validate_arcus_market_preflight,
};
use crate::runtime::runners::entropy_lighter::venues::{
    LighterAccountsResp, parse_lighter_equity, parse_lighter_margin_used,
    resolve_lighter_market_detail, validate_lighter_core_env_and_l1_isolation,
};
use crate::runtime::runners::entropy_lighter::ws_state::EntropyLighterWsBundle;
use crate::strategy::basis_core::BasisLegConstraints;
use crate::strategy::sequential_basis::{EntropyLighterConfig, SequentialLegConstraints};
use crate::venues::{
    CapabilityAssetScope, VenueExecutionCapability, audited_execution_capabilities,
};
use aleph_domain::Clock;
use anyhow::{Context, Result, bail, ensure};
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;
use serde_json::json;
use std::path::Path;
use std::sync::Arc;

pub(crate) fn verified_arcus_lighter_capabilities()
-> Result<(VenueExecutionCapability, VenueExecutionCapability)> {
    let caps = audited_execution_capabilities();
    let arc_cap = caps
        .iter()
        .find(|c| {
            c.venue_id == "arcus"
                && c.tier == "level_0"
                && c.asset_scope == CapabilityAssetScope::Equity
        })
        .cloned()
        .context("missing audited Arcus Equity level_0 capability")?;
    let lt_cap = caps
        .iter()
        .find(|c| c.venue_id == "lighter" && c.tier == "standard")
        .cloned()
        .context("missing audited Lighter Core standard capability")?;
    Ok((arc_cap, lt_cap))
}

pub fn build_check_json(cfg: &EntropyLighterConfig) -> Result<serde_json::Value> {
    let (arc_cap, lt_cap) = verified_arcus_lighter_capabilities()?;
    let corp_guard = cfg.corporate_actions.build_static_guard(&cfg.hl_coin);
    let quiet_defects = evaluate_quiet_defects_preflight(cfg);
    Ok(json!({
        "status": "Configuration OK",
        "network": cfg.network,
        "hl_dex": cfg.hl_dex,
        "arcus_market": cfg.hl_coin,
        "lighter_market_id": cfg.lighter_market_id,
        "lighter_symbol": cfg.lighter_symbol,
        "execution_mode": cfg.execution_mode,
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
        "arcus_capability_tier": format!("{}:{}", arc_cap.venue_id, arc_cap.tier),
        "lighter_capability_tier": format!("{}:{}", lt_cap.venue_id, lt_cap.tier),
        "lighter_limits": {
            "max_creates_per_min": lt_cap.max_creates_per_min,
            "max_cancels_per_min": lt_cap.max_cancels_per_min,
            "max_rest_requests_per_min": lt_cap.max_rest_requests_per_min,
        },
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

pub fn validate_canary_live(cfg: &EntropyLighterConfig) -> Result<()> {
    crate::runtime::runners::entropy_lighter::validate_shared_canary_config(cfg)?;
    ensure!(
        !cfg.require_reference_oracle_for_entry,
        "arcus_lighter_basis has no HL reference oracle; set require_reference_oracle_for_entry = false"
    );
    Ok(())
}

pub(crate) fn build_arcus_lighter_constraints(
    arc_market: &arcus::Market,
    lt_size_decimals: u8,
    lt_price_decimals: u8,
) -> Result<SequentialLegConstraints> {
    ensure!(
        lt_size_decimals <= 12 && lt_price_decimals <= 12,
        "unsupported Lighter decimals ({lt_size_decimals}, {lt_price_decimals})"
    );
    ensure!(
        arc_market.min_order_notional >= Decimal::ZERO,
        "negative Arcus min_order_notional"
    );
    let min_ntl = arc_market
        .min_order_notional
        .to_f64()
        .context("Arcus min_order_notional overflow")?;
    let lt_step = Decimal::new(1, u32::from(lt_size_decimals));
    let mut constraints = SequentialLegConstraints::from_basis_constraints(&BasisLegConstraints {
        primary_step_size: arc_market.step_size,
        primary_min_order_size: arc_market.min_order_size,
        primary_min_order_notional_usd: min_ntl.max(10.0),
        hedge_step_size: lt_step,
        hedge_min_order_size: lt_step,
        hedge_min_order_notional_usd: 10.0,
        ..Default::default()
    })?;
    constraints.lighter_price_decimals = lt_price_decimals;
    Ok(constraints)
}

pub(crate) fn build_arcus_basis_constraints(
    arc_market: &arcus::Market,
    constraints: &SequentialLegConstraints,
) -> BasisLegConstraints {
    let mut bc = constraints.to_basis_leg_constraints();
    bc.primary_min_order_size = arc_market.min_order_size;
    bc
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PreflightMode {
    CanaryPreflight,
    CanaryLive,
    FlattenOnce,
}

impl PreflightMode {
    fn validate_lighter_tier(
        self,
        cfg: &EntropyLighterConfig,
        account_type: Option<i64>,
    ) -> Result<()> {
        if self == Self::FlattenOnce {
            if account_type != Some(0) {
                tracing::warn!(
                    account_type = ?account_type,
                    "Lighter account tier is not Standard (0) during --flatten-once; allowing protective close"
                );
            }
            return Ok(());
        }
        ensure_lighter_fee_tier_account(
            cfg.lighter_entry_fee_bps,
            cfg.lighter_exit_fee_bps,
            account_type,
        )
    }
}

pub(crate) async fn run_preflight_checks<C: Clock>(
    cfg: &EntropyLighterConfig,
    env_path: &Path,
    mode: PreflightMode,
    clock: &C,
) -> Result<(ArcusLighterHandles, serde_json::Value)> {
    let (_, _) = verified_arcus_lighter_capabilities()?;
    if mode == PreflightMode::CanaryLive {
        validate_canary_live(cfg)?;
    }
    let env_map = read_env_map(env_path)?;
    let (arc_net, lighter_domain) = parse_networks(&cfg.network)?;
    let (arc_account, arc_signing_key) = parse_arcus_creds(&env_map)?;
    let (lighter_creds, l1_isolation) =
        validate_lighter_core_env_and_l1_isolation(cfg, &env_map, arc_account.address())?;

    let http = build_http_client()?;
    let arc_info = ArcusInfo::new(arc_net)?;
    let now_ms = clock.now_unix_ms();
    let waf_breaker = RestWafCircuitBreaker::new();

    let arc_markets = arc_info.markets().await?;
    let arc_market = arc_markets
        .into_iter()
        .find(|m| m.market_display_name == cfg.hl_coin)
        .with_context(|| format!("Arcus market '{}' not found", cfg.hl_coin))?;
    validate_arcus_market_preflight(&arc_market, cfg.clip_usd, None, None)?;
    arcus::validate_tick_rules(arc_market.tick_size, &arc_market.tick_tiers)?;

    let lighter_detail = resolve_lighter_market_detail(
        &http,
        lighter_domain.rest_url(),
        cfg,
        Some(&waf_breaker),
        now_ms,
    )
    .await?;
    ensure!(
        lighter_detail
            .symbol
            .eq_ignore_ascii_case(&cfg.lighter_symbol),
        "Lighter market {} symbol '{}' != configured '{}'",
        cfg.lighter_market_id,
        lighter_detail.symbol,
        cfg.lighter_symbol
    );

    let constraints = build_arcus_lighter_constraints(
        &arc_market,
        lighter_detail.size_decimals,
        lighter_detail.price_decimals,
    )?;

    let arc_signer = ArcusSigner::new(arc_signing_key, arc_account.address(), arc_account.index())?;
    let arc_trading = ArcusTrading::new(arc_net, arc_signer)?;
    arc_trading.warm_http().await?;

    let lighter_tracker = Arc::new(OrderTracker::new());
    let lt_creds_live = LighterCredentials::from_env(|k| env_map.get(k).cloned())?;
    let mut lighter_trading = LighterTrading::with_credentials_and_precision(
        cfg.lighter_market_id,
        lt_creds_live,
        cfg.lighter_static_precision.clone(),
        Some(&waf_breaker),
    )
    .await?
    .with_nonce_high_water_dir(
        crate::runtime::runners::entropy_lighter::preflight::resolved_nonce_high_water_dir(cfg),
    )?;
    lighter_trading.validate_symbol(&cfg.lighter_symbol)?;
    lighter_trading.set_order_tracker(Arc::clone(&lighter_tracker));

    let lt_acct_url = format!(
        "{}/api/v1/account?by=index&value={}",
        lighter_domain.rest_url(),
        lighter_creds.account_index()
    );
    let (arc_open, arc_positions, arc_acct, lt_active, lt_pos_ev, lt_acct_resp) = tokio::try_join!(
        arc_info.complete_market_open_orders(&arc_account, arc_market.market_id, 1_000),
        arc_info.positions(&arc_account),
        arc_info.account(&arc_account),
        lighter_trading.get_active_orders(),
        lighter_trading.position_evidence(),
        get_json_waf_aware::<LighterAccountsResp>(
            &http,
            &lt_acct_url,
            &[("cache-control", "no-cache")],
            Some(&waf_breaker),
            now_ms,
        ),
    )?;

    let lt_entry = lt_acct_resp.account(lighter_creds.account_index())?;
    let lighter_account_type = lt_entry.account_type;
    mode.validate_lighter_tier(cfg, lighter_account_type)?;
    let lighter_equity_usd = parse_lighter_equity(&lt_entry)?;
    let lighter_margin_used_usd = parse_lighter_margin_used(&lt_entry, lighter_equity_usd);
    let arc_equity_usd = arc_acct.equity.to_string().parse::<f64>().unwrap_or(0.0);
    ensure!(
        arc_equity_usd.is_finite() && arc_equity_usd > 0.0,
        "Arcus account equity must be positive (got {arc_equity_usd})"
    );

    let inv_arc = parse_arcus_position(&arc_positions, arc_market.market_id);
    let inv_lighter = lt_pos_ev.position;
    lighter_tracker.force_sync_position(inv_lighter.to_f64().unwrap_or(0.0));
    let arc_open_target =
        super::lease_recovery::count_arcus_open_orders_for_market(&arc_open, arc_market.market_id);
    let lt_open_target = lt_active.len();
    let e_tol = super::super::entropy_lighter::live_exec::flat_tol_for_step(arc_market.step_size);
    let l_tol = super::super::entropy_lighter::live_exec::flat_tol_for_step(
        constraints.lighter_step_size(),
    );
    let flat_check =
        ensure_venue_flat_start("Arcus", &cfg.hl_coin, arc_open_target, inv_arc, e_tol).and_then(
            |()| {
                ensure_venue_flat_start(
                    "Lighter",
                    &cfg.lighter_symbol,
                    lt_open_target,
                    inv_lighter,
                    l_tol,
                )
            },
        );
    let flat_start_verified = flat_check.is_ok();
    if mode == PreflightMode::CanaryLive
        && let Err(err) = flat_check
    {
        return Err(err);
    }

    let shm_verified = if cfg.shm_book_feed.enabled {
        let mut feed =
            ShmBookFeed::open_required(cfg)?.context("missing Arcus-Lighter SHM feed")?;
        let now_shm_ms = clock.now_unix_ms();
        feed.read_books(cfg, now_shm_ms).is_some()
    } else {
        false
    };

    let (arc_ws, lt_ws) = if mode == PreflightMode::CanaryLive && cfg.ws_first_execution {
        (
            Some(ArcusWsOrderCache::spawn(
                arc_net,
                &arc_account,
                &cfg.hl_coin,
                arc_market.market_id,
            )?),
            spawn_lighter_ws_bundle(
                cfg,
                lighter_domain,
                lighter_creds.account_index(),
                &lighter_trading,
                Arc::clone(&waf_breaker),
            )?,
        )
    } else if mode == PreflightMode::FlattenOnce && cfg.ws_first_execution {
        (
            None,
            spawn_lighter_ws_bundle(
                cfg,
                lighter_domain,
                lighter_creds.account_index(),
                &lighter_trading,
                Arc::clone(&waf_breaker),
            )?,
        )
    } else {
        (
            None,
            EntropyLighterWsBundle::disabled_with_breaker(Arc::clone(&waf_breaker)),
        )
    };

    let report = json!({
        "preflight": "OK",
        "network": cfg.network,
        "arcus_market": cfg.hl_coin,
        "arcus_market_id": arc_market.market_id,
        "arcus_step_size": arc_market.step_size.to_string(),
        "arcus_tick_size": arc_market.tick_size.to_string(),
        "arcus_equity_usd": arc_equity_usd,
        "inv_arc": inv_arc.to_string(),
        "arcus_open_orders": arc_open_target,
        "lighter_market_id": cfg.lighter_market_id,
        "lighter_symbol": lighter_detail.symbol,
        "lighter_size_decimals": lighter_detail.size_decimals,
        "lighter_price_decimals": lighter_detail.price_decimals,
        "lighter_equity_usd": lighter_equity_usd,
        "lighter_margin_used_usd": lighter_margin_used_usd,
        "lighter_account_type": lighter_account_type,
        "inv_lighter": inv_lighter.to_string(),
        "lighter_open_orders": lt_open_target,
        "flat_start_verified": flat_start_verified,
        "shm_verified": shm_verified,
        "l1_isolated": l1_isolation.isolated,
        "l1_warning": l1_isolation.warning,
    });

    if mode == PreflightMode::CanaryPreflight && !flat_start_verified {
        bail!("preflight non-flat or open orders detected: {report}");
    }

    let handles = ArcusLighterHandles {
        cfg: cfg.clone(),
        arc_account,
        arc_info,
        arc_trading: Some(arc_trading),
        arc_market,
        lighter_domain,
        lighter_creds,
        lighter_trading: Some(lighter_trading),
        lighter_tracker,
        http,
        constraints,
        l1_isolation,
        arc_equity_usd,
        lighter_equity_usd,
        lighter_transaction_time: lt_pos_ev.transaction_time.unwrap_or(0),
        arc_sequence_number: arc_acct.sequence_number,
        shm_verified,
        flat_start_verified,
        arc_ws,
        lt_ws,
    };
    Ok((handles, report))
}

pub async fn run_canary_preflight<C: Clock>(
    config_path: &Path,
    env_path: &Path,
    clock: &C,
) -> Result<()> {
    let cfg = load_config(config_path)?;
    let (handles, report) =
        run_preflight_checks(&cfg, env_path, PreflightMode::CanaryPreflight, clock).await?;
    crate::daily_loss::DailyLossGuard::check_startup(
        &cfg.daily_loss_state_path,
        cfg.daily_loss_limit_pct,
        handles.arc_equity_usd + handles.lighter_equity_usd,
        crate::daily_loss::utc_day_from_ms(clock.now_unix_ms()),
    )?;
    println!("{}", serde_json::to_string_pretty(&report)?);
    Ok(())
}

#[cfg(test)]
mod account_tier_tests {
    use super::{EntropyLighterConfig, LighterAccountsResp, PreflightMode};

    fn reported_tier(value: Option<i64>) -> Option<i64> {
        let mut account = serde_json::json!({"index":7,"positions":[]});
        if let Some(tier) = value {
            account["account_type"] = tier.into();
        }
        let rows: LighterAccountsResp = serde_json::from_value(serde_json::json!({
            "code":200,"accounts":[{"index":8,"positions":[],"account_type":0},account]
        }))
        .unwrap();
        rows.account(7).unwrap().account_type
    }

    #[test]
    fn zero_fee_canaries_require_standard_tier_and_flatten_allows_any_tier() {
        let zero_fee_cfg = EntropyLighterConfig::default();
        for mode in [PreflightMode::CanaryPreflight, PreflightMode::CanaryLive] {
            assert!(
                mode.validate_lighter_tier(&zero_fee_cfg, reported_tier(Some(0)))
                    .is_ok()
            );
            assert!(
                mode.validate_lighter_tier(&zero_fee_cfg, reported_tier(Some(1)))
                    .is_err()
            );
            assert!(
                mode.validate_lighter_tier(&zero_fee_cfg, reported_tier(None))
                    .is_err()
            );
        }
        for asym_cfg in [
            EntropyLighterConfig {
                lighter_entry_fee_bps: 1.0,
                lighter_exit_fee_bps: 0.0,
                ..Default::default()
            },
            EntropyLighterConfig {
                lighter_entry_fee_bps: 0.0,
                lighter_exit_fee_bps: 1.0,
                ..Default::default()
            },
        ] {
            for mode in [PreflightMode::CanaryPreflight, PreflightMode::CanaryLive] {
                assert!(
                    mode.validate_lighter_tier(&asym_cfg, reported_tier(Some(0)))
                        .is_ok()
                );
                assert!(
                    mode.validate_lighter_tier(&asym_cfg, reported_tier(Some(1)))
                        .is_err()
                );
                assert!(
                    mode.validate_lighter_tier(&asym_cfg, reported_tier(None))
                        .is_err()
                );
            }
        }
        let paid_fee_cfg = EntropyLighterConfig {
            lighter_entry_fee_bps: 1.0,
            lighter_exit_fee_bps: 1.0,
            ..Default::default()
        };
        for mode in [PreflightMode::CanaryPreflight, PreflightMode::CanaryLive] {
            assert!(
                mode.validate_lighter_tier(&paid_fee_cfg, reported_tier(Some(1)))
                    .is_ok()
            );
            assert!(
                mode.validate_lighter_tier(&paid_fee_cfg, reported_tier(None))
                    .is_ok()
            );
        }
        let flatten = PreflightMode::FlattenOnce;
        for tier in [None, Some(0), Some(1)] {
            assert!(
                flatten
                    .validate_lighter_tier(&zero_fee_cfg, reported_tier(tier))
                    .is_ok()
            );
        }
    }
}
