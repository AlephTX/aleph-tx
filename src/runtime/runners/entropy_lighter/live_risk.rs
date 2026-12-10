//! Synced cross-venue daily-loss guard (`LBUG-030`) and live tail-risk
//! supervisor wiring (`LBUG-031`) for the `entropy_lighter_basis` runner.

use super::venues::{
    LiveHandles, LiveRefreshSnapshot, fetch_live_refresh_snapshot_with_lighter_url,
};
use crate::daily_loss::DailyLossGuard;
use crate::exchanges::hyperliquid::{AccountState as HlAccountState, PerpMarket as HlPerpMarket};
use crate::exchanges::lighter::trading::LighterTrading;
use crate::strategy::sequential_basis::{EntropyLighterConfig, SequentialBasisEngine};
use crate::strategy::tail_risk::{
    AdlRiskLevel, TailRiskAction, TailRiskAssessment, VenueMarginSnapshot, evaluate_tail_risk,
};
use anyhow::{Result, bail};

pub(crate) const LIGHTER_EQUITY_EMERGENCY_CONFIRM_NS: u64 = 15_000_000_000;

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct SyncedEquityCheckResult {
    pub(crate) hl_eq: f64,
    pub(crate) lt_eq: f64,
    pub(crate) lt_margin_used: Option<f64>,
    pub(crate) lt_equity_synced: bool,
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn refresh_market_and_funding(
    handles: &LiveHandles,
    cfg: &EntropyLighterConfig,
    engine: &mut SequentialBasisEngine,
    cached_hl_market: &mut HlPerpMarket,
    cached_lt_funding_bps: &mut Option<f64>,
    last_lt_funding_ok_ms: &mut u64,
    last_market_meta_mono_ns: &mut u64,
    last_funding_fetch_mono_ns: &mut u64,
    market_meta_refresh_ns: u64,
    funding_refresh_ns: u64,
    max_funding_stale_ms: u64,
    now_ms: u64,
    now_mono_ns: u64,
) {
    if now_mono_ns.saturating_sub(*last_market_meta_mono_ns) >= market_meta_refresh_ns {
        *last_market_meta_mono_ns = now_mono_ns;
        match handles.hl_info.perpetual_markets(Some(&cfg.hl_dex)).await {
            Ok(hl_mkts) => {
                let maybe_mkt = hl_mkts.into_iter().find(|m| m.asset.name == cfg.hl_coin);
                if let Some(ref m) = maybe_mkt {
                    *cached_hl_market = m.clone();
                }
                engine.update_entropy_market_policy(maybe_mkt.as_ref());
            }
            Err(err) => {
                tracing::warn!(error = %err, "periodic HL perpetual_markets refresh failed; keeping cached policy");
            }
        }
    }
    if !handles.ws.waf_breaker.is_tripped()
        && now_mono_ns.saturating_sub(*last_funding_fetch_mono_ns) >= funding_refresh_ns
    {
        *last_funding_fetch_mono_ns = now_mono_ns;
        if let Some(rate_bps) =
            super::ws_state::fetch_lighter_funding_waf_aware(handles, now_ms).await
        {
            *cached_lt_funding_bps = Some(rate_bps);
            *last_lt_funding_ok_ms = now_ms;
        } else if now_ms.saturating_sub(*last_lt_funding_ok_ms) > max_funding_stale_ms {
            *cached_lt_funding_bps = None;
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn evaluate_synced_daily_loss_with_url(
    handles: &LiveHandles,
    lighter_trading: &LighterTrading,
    lighter_base_url: &str,
    cfg: &EntropyLighterConfig,
    snap: &LiveRefreshSnapshot,
    daily_loss: &mut DailyLossGuard,
    today: i32,
    now_ms: u64,
    now_mono_ns: u64,
    last_lt_equity_rest_mono_ns: &mut u64,
    last_lt_eq: f64,
    last_lt_margin_used: Option<f64>,
    last_synced_hl_eq: f64,
) -> Result<SyncedEquityCheckResult> {
    anyhow::ensure!(
        snap.hl_equity_usd.is_finite()
            && last_lt_eq.is_finite()
            && (!snap.lt_equity_fresh || snap.lt_equity_usd.is_finite()),
        "refusing daily loss check with non-finite equity snapshot"
    );
    if snap.lt_equity_fresh {
        daily_loss.check(snap.hl_equity_usd + snap.lt_equity_usd, today)?;
        return Ok(SyncedEquityCheckResult {
            hl_eq: snap.hl_equity_usd,
            lt_eq: snap.lt_equity_usd,
            lt_margin_used: snap.lt_margin_used_usd.or(last_lt_margin_used),
            lt_equity_synced: true,
        });
    }

    let provisional_eq = snap.hl_equity_usd + last_lt_eq;
    if !daily_loss.would_breach(provisional_eq, today) {
        return Ok(SyncedEquityCheckResult {
            hl_eq: snap.hl_equity_usd,
            lt_eq: last_lt_eq,
            lt_margin_used: last_lt_margin_used,
            lt_equity_synced: false,
        });
    }

    if !handles.ws.waf_breaker.is_tripped()
        && now_mono_ns.saturating_sub(*last_lt_equity_rest_mono_ns)
            >= LIGHTER_EQUITY_EMERGENCY_CONFIRM_NS
    {
        *last_lt_equity_rest_mono_ns = now_mono_ns;
        if let Ok(confirm) = fetch_live_refresh_snapshot_with_lighter_url(
            handles,
            lighter_trading,
            lighter_base_url,
            now_ms,
            last_lt_eq,
            true,
        )
        .await
            && confirm.lt_equity_fresh
            && confirm.hl_equity_usd.is_finite()
            && confirm.lt_equity_usd.is_finite()
        {
            daily_loss.check(confirm.hl_equity_usd + confirm.lt_equity_usd, today)?;
            return Ok(SyncedEquityCheckResult {
                hl_eq: confirm.hl_equity_usd,
                lt_eq: confirm.lt_equity_usd,
                lt_margin_used: confirm.lt_margin_used_usd.or(last_lt_margin_used),
                lt_equity_synced: true,
            });
        }
    }

    let budget_usd = daily_loss.start_equity() * cfg.daily_loss_limit_pct;
    if snap.hl_equity_usd <= 0.0 {
        daily_loss.check(snap.hl_equity_usd, today)?;
    } else if (last_synced_hl_eq - snap.hl_equity_usd) > cfg.max_notional_usd + budget_usd {
        daily_loss.check(provisional_eq, today)?;
    } else {
        tracing::warn!(
            provisional_eq,
            hl_eq = snap.hl_equity_usd,
            last_lt_eq,
            "provisional HL drop crossed daily loss band without synced Lighter equity confirmation; waiting for synced tick"
        );
    }

    Ok(SyncedEquityCheckResult {
        hl_eq: snap.hl_equity_usd,
        lt_eq: last_lt_eq,
        lt_margin_used: last_lt_margin_used,
        lt_equity_synced: false,
    })
}

pub(crate) fn compute_hl_liquidation_distance_bps(
    dex_state: &HlAccountState,
    hl_coin: &str,
    ref_px: f64,
) -> Option<f64> {
    if !ref_px.is_finite() || ref_px <= 0.0 {
        return None;
    }
    let mut min_bps: Option<f64> = None;
    for entry in &dex_state.asset_positions {
        if entry.position.coin != hl_coin {
            continue;
        }
        let Ok(szi) = entry.position.szi.parse::<f64>() else {
            continue;
        };
        if !szi.is_finite() || szi.abs() <= 1e-12 {
            continue;
        }
        let Some(liq_px) = entry
            .position
            .liquidation_px
            .as_deref()
            .and_then(|s| s.parse::<f64>().ok())
            .filter(|v| v.is_finite() && *v > 0.0)
        else {
            continue;
        };
        let dist_bps = if (szi > 0.0 && ref_px <= liq_px) || (szi < 0.0 && ref_px >= liq_px) {
            0.0
        } else {
            ((ref_px - liq_px).abs() / ref_px) * 10_000.0
        };
        min_bps = Some(min_bps.map_or(dist_bps, |cur| cur.min(dist_bps)));
    }
    min_bps
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn evaluate_live_tail_risk(
    cfg: &EntropyLighterConfig,
    now_ms: u64,
    dex_state: &HlAccountState,
    hl_eq: f64,
    lt_eq: f64,
    lt_margin_used: Option<f64>,
    ref_px: f64,
    include_lighter_venue: bool,
) -> Result<TailRiskAssessment> {
    let hl_margin_used = dex_state
        .margin_summary
        .total_margin_used
        .parse::<f64>()
        .ok()
        .filter(|v| v.is_finite() && *v >= 0.0)
        .unwrap_or(0.0);
    let mut venues = vec![VenueMarginSnapshot {
        venue: format!("entropy:{}", cfg.hl_dex),
        collateral_asset: "USDC".to_owned(),
        equity_usd: hl_eq,
        margin_used_usd: hl_margin_used,
        liquidation_distance_bps: compute_hl_liquidation_distance_bps(
            dex_state,
            &cfg.hl_coin,
            ref_px,
        ),
        adl_level: AdlRiskLevel::Low,
    }];
    if include_lighter_venue && lt_eq.is_finite() && lt_eq > 0.0 {
        venues.push(VenueMarginSnapshot {
            venue: "lighter:core".to_owned(),
            collateral_asset: "USDC".to_owned(),
            equity_usd: lt_eq,
            margin_used_usd: lt_margin_used.unwrap_or(0.0).max(0.0),
            liquidation_distance_bps: None,
            adl_level: AdlRiskLevel::Low,
        });
    }
    evaluate_tail_risk(now_ms, &venues, &[], &cfg.tail_risk)
}

pub(crate) fn apply_tail_risk_assessment(assessment: &TailRiskAssessment) -> Result<bool> {
    match assessment.action {
        TailRiskAction::Normal => Ok(true),
        TailRiskAction::ReduceOnly => {
            tracing::warn!(
                reasons = ?assessment.reasons,
                max_margin_util = assessment.max_margin_util,
                min_liq_buffer_bps = ?assessment.min_liq_buffer_bps,
                equity_imbalance_ratio = assessment.equity_imbalance_ratio,
                "tail_risk supervisor entered ReduceOnly; pausing new entries"
            );
            Ok(false)
        }
        TailRiskAction::HaltAndFlatten => {
            bail!(
                "tail_risk supervisor triggered HaltAndFlatten: {:?}",
                assessment.reasons
            );
        }
    }
}

pub(crate) struct PeriodicRiskState {
    pub(crate) last_hl_eq: f64,
    pub(crate) last_lt_eq: f64,
    pub(crate) last_synced_hl_eq: f64,
    pub(crate) last_lt_margin_used: Option<f64>,
    pub(crate) last_lt_equity_rest_mono_ns: u64,
    pub(crate) synced_cross_venue_reduce_only: bool,
    pub(crate) tail_risk_entry_ok: bool,
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn evaluate_periodic_risk_with_url(
    handles: &LiveHandles,
    lighter_trading: &LighterTrading,
    lighter_base_url: &str,
    cfg: &EntropyLighterConfig,
    snap: &LiveRefreshSnapshot,
    daily_loss: &mut DailyLossGuard,
    today: i32,
    now_ms: u64,
    now_mono_ns: u64,
    oracle_px: f64,
    state: &mut PeriodicRiskState,
) -> Result<()> {
    let synced = evaluate_synced_daily_loss_with_url(
        handles,
        lighter_trading,
        lighter_base_url,
        cfg,
        snap,
        daily_loss,
        today,
        now_ms,
        now_mono_ns,
        &mut state.last_lt_equity_rest_mono_ns,
        state.last_lt_eq,
        state.last_lt_margin_used,
        state.last_synced_hl_eq,
    )
    .await?;
    state.last_hl_eq = synced.hl_eq;
    state.last_lt_eq = synced.lt_eq;
    state.last_lt_margin_used = synced.lt_margin_used;
    if synced.lt_equity_synced {
        state.last_synced_hl_eq = synced.hl_eq;
    }
    let tail_assessment = evaluate_live_tail_risk(
        cfg,
        now_ms,
        &snap.dex_state,
        synced.hl_eq,
        synced.lt_eq,
        synced.lt_margin_used,
        oracle_px,
        synced.lt_equity_synced,
    )?;
    if synced.lt_equity_synced {
        let synced_imbalance_breach = !tail_assessment.equity_imbalance_ratio.is_finite()
            || tail_assessment.equity_imbalance_ratio
                >= cfg.tail_risk.max_venue_equity_imbalance_ratio;
        let synced_lighter_margin_breach = !synced.lt_eq.is_finite()
            || synced.lt_eq <= 0.0
            || synced.lt_margin_used.is_some_and(|m| {
                !m.is_finite()
                    || (m.max(0.0) / synced.lt_eq) >= cfg.tail_risk.reduce_only_margin_util
            });
        state.synced_cross_venue_reduce_only =
            synced_imbalance_breach || synced_lighter_margin_breach;
    }
    let tick_entry_ok = apply_tail_risk_assessment(&tail_assessment)?;
    state.tail_risk_entry_ok = tick_entry_ok && !state.synced_cross_venue_reduce_only;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn evaluate_periodic_risk(
    handles: &LiveHandles,
    lighter_trading: &LighterTrading,
    cfg: &EntropyLighterConfig,
    snap: &LiveRefreshSnapshot,
    daily_loss: &mut DailyLossGuard,
    today: i32,
    now_ms: u64,
    now_mono_ns: u64,
    oracle_px: f64,
    state: &mut PeriodicRiskState,
) -> Result<()> {
    evaluate_periodic_risk_with_url(
        handles,
        lighter_trading,
        handles.lighter_domain.rest_url(),
        cfg,
        snap,
        daily_loss,
        today,
        now_ms,
        now_mono_ns,
        oracle_px,
        state,
    )
    .await
}
