//! HFT risk-aware emergency fail-safe and explicit `--flatten-once` remediation for
//! `arcus_rh_turnover`.
//!
//! 3-case policy on unexpected runtime exits:
//!   - **Case A (Verified unhedged delta)**: both open order counts are `0`, both legs' positions
//!     are known, and `|arc_pos + rh_pos| > tol` -> neutralize ONLY the excess via reduce-only IOC.
//!   - **Case B (Already Delta-neutral)**: `|arc_pos + rh_pos| <= tol` -> do NOT break a hedged pair.
//!   - **Case C (Ambiguous / unreadable state)**: open orders remain or a venue read fails -> send
//!     ZERO orders, rely on cancel-all + CancelLease, and fail closed.

use super::venues::CanaryVenueApi;
use super::{quantize_rh_hedge_params, read_shm_book_raw};
use crate::shm_reader::{NUM_SYMBOLS, ShmReader};
use crate::strategy::arcus_rh_turnover::{ArcusRhTurnoverConfig, OrderSide, VenueBook};
use aleph_domain::Clock;
use anyhow::{Result, bail, ensure};
use rust_decimal::prelude::ToPrimitive;
use std::time::Duration;

const EMERGENCY_CANCEL_POLLS: usize = 5;
const EMERGENCY_CANCEL_POLL_MS: u64 = 200;
const EMERGENCY_FLATTEN_ATTEMPTS: usize = 2;
const FLATTEN_ONCE_ATTEMPTS: usize = 3;
const POST_IOC_POLLS: usize = 5;
const POST_IOC_SETTLE_STEP_MS: u64 = 200;
const EMERGENCY_MIN_SLIPPAGE_BPS: f64 = 50.0;
const EMERGENCY_MAX_SLIPPAGE_BPS: f64 = 150.0;

#[derive(Debug, Clone, Default)]
pub(crate) struct EmergencyAudit {
    pub(crate) open_orders_arcus: Option<usize>,
    pub(crate) open_orders_rh: Option<usize>,
    pub(crate) arc_pos: Option<f64>,
    pub(crate) rh_pos: Option<f64>,
    pub(crate) flattened_qty: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FlattenVenue {
    Arcus,
    LighterRh,
}

#[derive(Debug, Clone, Copy)]
struct FlattenLegPlan {
    venue: FlattenVenue,
    side: OrderSide,
    qty: f64,
}

fn emergency_slippage_bps(cfg: &ArcusRhTurnoverConfig) -> f64 {
    (cfg.hedge_slippage_bps * 4.0).clamp(EMERGENCY_MIN_SLIPPAGE_BPS, EMERGENCY_MAX_SLIPPAGE_BPS)
}

fn aggressive_ioc_price(book: &VenueBook, side: OrderSide, slip_bps: f64) -> f64 {
    let frac = slip_bps / 10_000.0;
    match side {
        OrderSide::Buy => book.ask_px * (1.0 + frac),
        OrderSide::Sell => (book.bid_px * (1.0 - frac)).max(f64::MIN_POSITIVE),
    }
}

fn plan_unhedged_excess(arc_pos: f64, rh_pos: f64, pos_tol: f64) -> Option<FlattenLegPlan> {
    let net = arc_pos + rh_pos;
    if net.abs() <= pos_tol {
        return None;
    }
    if net > pos_tol {
        if arc_pos > pos_tol {
            Some(FlattenLegPlan {
                venue: FlattenVenue::Arcus,
                side: OrderSide::Sell,
                qty: net.min(arc_pos),
            })
        } else if rh_pos > pos_tol {
            Some(FlattenLegPlan {
                venue: FlattenVenue::LighterRh,
                side: OrderSide::Sell,
                qty: net.min(rh_pos),
            })
        } else {
            None
        }
    } else if arc_pos < -pos_tol {
        Some(FlattenLegPlan {
            venue: FlattenVenue::Arcus,
            side: OrderSide::Buy,
            qty: (-net).min(-arc_pos),
        })
    } else if rh_pos < -pos_tol {
        Some(FlattenLegPlan {
            venue: FlattenVenue::LighterRh,
            side: OrderSide::Buy,
            qty: (-net).min(-rh_pos),
        })
    } else {
        None
    }
}

async fn cancel_and_poll_arcus_open_orders(
    api: &dyn CanaryVenueApi,
    wait_ms: u64,
) -> Option<usize> {
    let _ = api.arcus_cancel_all().await;
    let mut last = None;
    for attempt in 0..EMERGENCY_CANCEL_POLLS {
        if attempt > 0 && wait_ms > 0 {
            tokio::time::sleep(Duration::from_millis(wait_ms)).await;
        }
        match api.arcus_open_orders().await {
            Ok(v) => {
                let len = v.len();
                last = Some(len);
                if len == 0 {
                    break;
                }
            }
            Err(_) => {
                last = None;
            }
        }
    }
    last
}

async fn snapshot_positions_and_orders(
    api: &dyn CanaryVenueApi,
    arc_open_override: Option<usize>,
) -> EmergencyAudit {
    let open_orders_arcus = match arc_open_override {
        Some(n) => Some(n),
        None => api.arcus_open_orders().await.ok().map(|v| v.len()),
    };
    let open_orders_rh = api.rh_active_orders_count().await.ok();
    let arc_pos = api.arcus_positions().await.ok();
    let rh_pos = api
        .rh_position_and_equity(false)
        .await
        .ok()
        .map(|s| s.position);
    EmergencyAudit {
        open_orders_arcus,
        open_orders_rh,
        arc_pos,
        rh_pos,
        flattened_qty: 0.0,
    }
}

async fn poll_after_ioc(
    api: &dyn CanaryVenueApi,
    venue: FlattenVenue,
    prev_pos: f64,
    pos_tol: f64,
    step_ms: u64,
) -> EmergencyAudit {
    let polls = if step_ms == 0 { 1 } else { POST_IOC_POLLS };
    let mut audit = EmergencyAudit::default();
    for attempt in 0..polls {
        if attempt > 0 {
            tokio::time::sleep(Duration::from_millis(step_ms)).await;
        }
        audit = snapshot_positions_and_orders(api, None).await;
        let observed = match venue {
            FlattenVenue::Arcus => audit.arc_pos,
            FlattenVenue::LighterRh => audit.rh_pos,
        };
        if observed.is_some_and(|p| p.abs() <= pos_tol || (p - prev_pos).abs() > pos_tol) {
            break;
        }
    }
    audit
}

async fn resolve_emergency_bbo<C: Clock>(
    cfg: &ArcusRhTurnoverConfig,
    api: &dyn CanaryVenueApi,
    venue: FlattenVenue,
    clock: &C,
) -> Result<VenueBook> {
    let now_ms = clock.now_unix_ms();
    if cfg.shm_enabled
        && let Ok(mut reader) = ShmReader::open(&cfg.bbo_shm_path, NUM_SYMBOLS)
    {
        let exch_id = match venue {
            FlattenVenue::Arcus => cfg.arcus_exchange_id,
            FlattenVenue::LighterRh => cfg.lighter_rh_exchange_id,
        };
        let shm_b = read_shm_book_raw(&mut reader, cfg.symbol_id, exch_id, now_ms);
        if shm_b.is_valid() && now_ms.saturating_sub(shm_b.source_ms) <= cfg.max_book_age_ms {
            return Ok(shm_b);
        }
    }
    match venue {
        FlattenVenue::Arcus => api.arcus_bbo().await,
        FlattenVenue::LighterRh => api.rh_bbo(cfg.lighter_rh_market_id).await,
    }
}

async fn submit_reduce_only_ioc<C: Clock>(
    cfg: &ArcusRhTurnoverConfig,
    api: &dyn CanaryVenueApi,
    plan: FlattenLegPlan,
    slip_bps: f64,
    attempt_idx: usize,
    clock: &C,
) -> Result<f64> {
    let book = resolve_emergency_bbo(cfg, api, plan.venue, clock).await?;
    ensure!(book.is_valid(), "emergency flatten received invalid BBO");
    let raw_px = aggressive_ioc_price(&book, plan.side, slip_bps);
    let (qty_dec, px_dec) =
        quantize_rh_hedge_params(plan.qty, raw_px, cfg.lot_size, cfg.tick_size, plan.side)?;
    let qty_f64 = qty_dec.to_f64().unwrap_or(0.0);
    let px_f64 = px_dec.to_f64().unwrap_or(0.0);
    if qty_f64 + 1e-12 < cfg.min_order_size || qty_f64 * book.mid() + 1e-9 < cfg.min_notional_usd {
        bail!(
            "emergency flatten slice below exchange minimums (qty={qty_f64}, notional={:.4})",
            qty_f64 * book.mid()
        );
    }

    match plan.venue {
        FlattenVenue::Arcus => {
            let cid = format!("ef-{}-{attempt_idx}", clock.now_unix_ms());
            let snap = api
                .arcus_place_ioc(plan.side, qty_dec, px_dec, true, &cid)
                .await?;
            ensure!(
                snap.http_status < 400 && !snap.status.eq_ignore_ascii_case("REJECTED"),
                "Arcus reduce-only IOC rejected: status={} reason={:?}",
                snap.status,
                snap.rejection_reason
            );
        }
        FlattenVenue::LighterRh => {
            let mut no_hook = |_coi: i64| Ok(());
            let _coi = api
                .rh_place_ioc_reduce_only(plan.side, qty_f64, px_f64, &mut no_hook)
                .await?;
        }
    }
    Ok(qty_f64)
}

/// Risk-aware HFT fail-safe executed when `run_canary_live_with_api` exits with `Err`.
///
/// Cancels all Arcus resting orders first, verifies clean order/position visibility across both
/// venues, preserves an already Delta-neutral pair, and auto-flattens ONLY a verified net unhedged
/// delta using reduce-only IOC.
pub(crate) async fn emergency_fail_safe_on_error<C: Clock>(
    cfg: &ArcusRhTurnoverConfig,
    api: &dyn CanaryVenueApi,
    clock: &C,
) -> EmergencyAudit {
    emergency_fail_safe_with_delays(
        cfg,
        api,
        clock,
        EMERGENCY_CANCEL_POLL_MS,
        POST_IOC_SETTLE_STEP_MS,
    )
    .await
}

pub(crate) async fn emergency_fail_safe_with_delays<C: Clock>(
    cfg: &ArcusRhTurnoverConfig,
    api: &dyn CanaryVenueApi,
    clock: &C,
    cancel_poll_ms: u64,
    settle_step_ms: u64,
) -> EmergencyAudit {
    let arc_open = cancel_and_poll_arcus_open_orders(api, cancel_poll_ms).await;
    let mut audit = snapshot_positions_and_orders(api, arc_open).await;
    if audit.open_orders_arcus != Some(0) || audit.open_orders_rh != Some(0) {
        tracing::error!(
            ?audit.open_orders_arcus,
            ?audit.open_orders_rh,
            "emergency fail-safe skipping auto-flatten: open orders still present or unreadable"
        );
        return audit;
    }
    let (Some(arc), Some(rh)) = (audit.arc_pos, audit.rh_pos) else {
        tracing::error!(
            ?audit.arc_pos,
            ?audit.rh_pos,
            "emergency fail-safe skipping auto-flatten: venue position unreadable"
        );
        return audit;
    };
    let pos_tol = (cfg.lot_size * 0.25).max(1e-9);
    if (arc + rh).abs() <= pos_tol {
        tracing::info!(
            arc_pos = arc,
            rh_pos = rh,
            "emergency fail-safe preserving already Delta-neutral positions"
        );
        return audit;
    }

    let slip_bps = emergency_slippage_bps(cfg);
    let mut total_submitted = 0.0;
    for attempt in 0..EMERGENCY_FLATTEN_ATTEMPTS {
        let (Some(cur_arc), Some(cur_rh)) = (audit.arc_pos, audit.rh_pos) else {
            break;
        };
        let Some(plan) = plan_unhedged_excess(cur_arc, cur_rh, pos_tol) else {
            break;
        };
        let prev_leg = match plan.venue {
            FlattenVenue::Arcus => cur_arc,
            FlattenVenue::LighterRh => cur_rh,
        };
        tracing::warn!(
            attempt,
            venue = ?plan.venue,
            side = ?plan.side,
            qty = plan.qty,
            cur_arc,
            cur_rh,
            "emergency fail-safe flattening verified unhedged delta via reduce-only IOC"
        );
        match submit_reduce_only_ioc(cfg, api, plan, slip_bps, attempt, clock).await {
            Ok(submitted) => {
                total_submitted += submitted;
                audit = poll_after_ioc(api, plan.venue, prev_leg, pos_tol, settle_step_ms).await;
            }
            Err(err) => {
                tracing::error!(error = %err, "emergency fail-safe flatten attempt failed");
                break;
            }
        }
    }
    audit.flattened_qty = total_submitted;
    audit
}

/// Explicitly flatten any residual Arcus and Lighter-RH positions via reduce-only IOCs and verify
/// both legs reach flat (`|pos| <= pos_tol`) before returning `Ok`.
pub(crate) async fn flatten_both_legs_once<C: Clock>(
    cfg: &ArcusRhTurnoverConfig,
    api: &dyn CanaryVenueApi,
    clock: &C,
    cancel_poll_ms: u64,
    settle_step_ms: u64,
) -> Result<EmergencyAudit> {
    let arc_open = cancel_and_poll_arcus_open_orders(api, cancel_poll_ms).await;
    ensure!(
        arc_open == Some(0),
        "Arcus still has open orders after cancel_all ({arc_open:?})"
    );
    let mut audit = snapshot_positions_and_orders(api, arc_open).await;
    ensure!(
        audit.open_orders_rh == Some(0),
        "Lighter-RH still has active orders ({:?})",
        audit.open_orders_rh
    );
    let pos_tol = (cfg.lot_size * 0.25).max(1e-9);
    let slip_bps = emergency_slippage_bps(cfg);
    let mut total_submitted = 0.0;

    for venue in [FlattenVenue::Arcus, FlattenVenue::LighterRh] {
        for attempt in 0..FLATTEN_ONCE_ATTEMPTS {
            let pos = match venue {
                FlattenVenue::Arcus => audit.arc_pos.ok_or_else(|| {
                    anyhow::anyhow!("Arcus position unreadable during --flatten-once")
                })?,
                FlattenVenue::LighterRh => audit.rh_pos.ok_or_else(|| {
                    anyhow::anyhow!("Lighter-RH position unreadable during --flatten-once")
                })?,
            };
            if pos.abs() <= pos_tol {
                break;
            }
            let side = if pos > 0.0 {
                OrderSide::Sell
            } else {
                OrderSide::Buy
            };
            let plan = FlattenLegPlan {
                venue,
                side,
                qty: pos.abs(),
            };
            let submitted =
                submit_reduce_only_ioc(cfg, api, plan, slip_bps, attempt, clock).await?;
            total_submitted += submitted;
            audit = poll_after_ioc(api, venue, pos, pos_tol, settle_step_ms).await;
        }
    }

    let final_arc = audit.arc_pos.unwrap_or(f64::NAN);
    let final_rh = audit.rh_pos.unwrap_or(f64::NAN);
    ensure!(
        final_arc.is_finite()
            && final_rh.is_finite()
            && final_arc.abs() <= pos_tol
            && final_rh.abs() <= pos_tol,
        "residual positions remain after --flatten-once (arc_pos={final_arc}, rh_pos={final_rh})"
    );
    audit.flattened_qty = total_submitted;
    Ok(audit)
}
