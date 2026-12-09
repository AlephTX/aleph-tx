use super::load_config;
use super::preflight::{PreflightMode, run_preflight_checks};
use super::venues::{fetch_fresh_books_for_shutdown, parse_arcus_position};
use crate::exchange::{
    OrderParams as LighterOrderParams, OrderType as LighterOrderType, Side as LighterSide,
};
use crate::exchanges::arcus::{
    HistoryWindow, LimitOrder as ArcusLimitOrder, Side as ArcusSide, TimeInForce as ArcusTif,
};
use crate::runtime::runners::entropy_lighter::live_exec::flat_tol_for_step;
use crate::strategy::arcus_xyz_basis::quantize_arcus_limit_price;
use crate::strategy::sequential_basis::SequentialLeg;
use aleph_domain::Clock;
use anyhow::{Context, Result};
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;
use serde_json::json;
use std::path::Path;

pub async fn run_flatten_once<C: Clock>(
    config_path: &Path,
    env_path: &Path,
    clock: &C,
) -> Result<()> {
    let cfg = load_config(config_path)?;
    let (handles, _) =
        run_preflight_checks(&cfg, env_path, PreflightMode::FlattenOnce, clock).await?;
    let arc_trading = handles
        .arc_trading
        .as_ref()
        .context("missing ArcusTrading")?;
    let lt_trading = handles
        .lighter_trading
        .as_ref()
        .context("missing LighterTrading")?;

    arc_trading
        .cancel_all_confirmed(Some(handles.arc_market.market_id))
        .await?;
    let lt_open = lt_trading.get_active_orders().await?;
    if !lt_open.is_empty() {
        handles
            .lt_ws
            .cancel_lighter_orders_ws_or_rest(lt_trading, &lt_open, clock.now_unix_ms())
            .await?;
    }

    let (arc_pos_vec, lt_ev) = tokio::try_join!(
        handles.arc_info.positions(&handles.arc_account),
        lt_trading.position_evidence(),
    )?;
    let inv_arc = parse_arcus_position(&arc_pos_vec, handles.arc_market.market_id);
    let inv_lt = lt_ev.position;
    let e_tol = flat_tol_for_step(handles.constraints.entropy_step_size());
    let l_tol = flat_tol_for_step(handles.constraints.lighter_step_size());
    let need_arc = inv_arc.abs() > e_tol;
    let need_lt = inv_lt.abs() > l_tol;

    let mut shm_feed = super::ShmBookFeed::open_required(&cfg).unwrap_or(None);
    let (arc_b_opt, lt_b_opt) = fetch_fresh_books_for_shutdown(
        &mut shm_feed,
        &handles,
        &cfg,
        clock.now_unix_ms(),
        need_arc,
        need_lt,
        clock,
    )
    .await;

    let slip = Decimal::from_f64_retain(cfg.orphan_unwind.flatten_slippage_bps / 10_000.0)
        .unwrap_or(Decimal::ZERO);
    if need_arc {
        let b = arc_b_opt
            .context("missing Arcus BBO for flatten")?
            .context("Arcus BBO error")?;
        let is_buy = inv_arc < Decimal::ZERO;
        let raw_px = if is_buy {
            b.ask_px * (Decimal::ONE + slip)
        } else {
            b.bid_px * (Decimal::ONE - slip)
        };
        let qty = handles
            .constraints
            .quantize_leg_qty(SequentialLeg::Entropy, inv_arc.abs())?;
        let px = quantize_arcus_limit_price(raw_px, &handles.arc_market, is_buy)?;
        let cid = format!("flat-arc-{}", clock.now_unix_ms());
        let _ = arc_trading
            .place_limit(
                &handles.arc_market,
                ArcusLimitOrder {
                    side: if is_buy {
                        ArcusSide::Buy
                    } else {
                        ArcusSide::Sell
                    },
                    quantity: qty,
                    price: px,
                    time_in_force: ArcusTif::Ioc,
                    reduce_only: true,
                    client_id: &cid,
                },
            )
            .await?;
    }
    if need_lt {
        let b = lt_b_opt
            .context("missing Lighter BBO for flatten")?
            .context("Lighter BBO error")?;
        let is_buy = inv_lt < Decimal::ZERO;
        let raw_px = if is_buy {
            b.ask_px * (Decimal::ONE + slip)
        } else {
            b.bid_px * (Decimal::ONE - slip)
        };
        let qty = handles
            .constraints
            .quantize_leg_qty(SequentialLeg::Lighter, inv_lt.abs())?;
        let px = handles.constraints.quantize_lighter_price(raw_px, is_buy)?;
        let _ = lt_trading
            .place_order(LighterOrderParams {
                side: if is_buy {
                    LighterSide::Buy
                } else {
                    LighterSide::Sell
                },
                size: qty.to_f64().unwrap_or(0.0),
                price: px.to_f64().unwrap_or(0.0),
                order_type: LighterOrderType::Ioc,
                reduce_only: true,
            })
            .await?;
    }

    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    let win = HistoryWindow {
        limit: Some(500),
        ..HistoryWindow::default()
    };
    let (arc_pos_after, arc_open_after, lt_ev_after, lt_open_after) = tokio::try_join!(
        handles.arc_info.positions(&handles.arc_account),
        handles.arc_info.open_orders_scoped(
            &handles.arc_account,
            &win,
            Some(handles.arc_market.market_id),
        ),
        lt_trading.position_evidence(),
        lt_trading.get_active_orders(),
    )?;
    let final_arc = parse_arcus_position(&arc_pos_after, handles.arc_market.market_id);
    let final_lt = lt_ev_after.position;
    println!(
        "{}",
        serde_json::to_string_pretty(&json!({
            "mode": "arcus_lighter_flatten_once",
            "inv_arcus_after": final_arc.to_string(),
            "inv_lighter_after": final_lt.to_string(),
            "arcus_open_orders_after": arc_open_after.len(),
            "lighter_open_orders_after": lt_open_after.len(),
        }))?
    );
    Ok(())
}
