use super::load_config;
use super::preflight::{PreflightMode, run_preflight_checks};
use super::venues::{fetch_fresh_books_for_shutdown, parse_arcus_position};
use crate::exchanges::arcus::{
    HistoryWindow, LimitOrder as ArcusLimitOrder, Side as ArcusSide, TimeInForce as ArcusTif,
};
use crate::runtime::app_harness::ProcessLockGuard;
use crate::runtime::runners::entropy_lighter::live_exec::flat_tol_for_step;
use crate::strategy::arcus_xyz_basis::quantize_arcus_limit_price;
use crate::strategy::sequential_basis::SequentialLeg;
use aleph_domain::Clock;
use anyhow::{Context, Result, ensure};
use rust_decimal::Decimal;
use serde_json::json;
use std::path::Path;
use std::time::Duration;

const FLATTEN_ONCE_MAX_ATTEMPTS: usize = 3;
const FLATTEN_ONCE_SETTLE_POLLS: usize = 3;
const FLATTEN_ONCE_SETTLE_STEP: Duration = Duration::from_millis(300);

pub async fn run_flatten_once<C: Clock>(
    config_path: &Path,
    env_path: &Path,
    clock: &C,
) -> Result<()> {
    let cfg = load_config(config_path)?;
    let lock_path = cfg.journal_path.with_extension("lock");
    let _process_lock = ProcessLockGuard::acquire(&lock_path)
        .context("refusing --flatten-once while another live/flatten process holds the lock")?;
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
    if cfg.ws_first_execution {
        let _ = handles
            .lt_ws
            .wait_for_lighter_ws_ready(Duration::from_secs(3), &aleph_domain::SystemClock)
            .await;
    }

    let win = HistoryWindow {
        limit: Some(500),
        ..HistoryWindow::default()
    };
    let e_tol = flat_tol_for_step(handles.constraints.entropy_step_size());
    let l_tol = flat_tol_for_step(handles.constraints.lighter_step_size());

    let query_state = || async {
        let now_ms = clock.now_unix_ms();
        let (arc_pos_map, arc_open, lt_ev, lt_open) = tokio::try_join!(
            handles.arc_info.positions(&handles.arc_account),
            handles.arc_info.open_orders_scoped(
                &handles.arc_account,
                &win,
                Some(handles.arc_market.market_id),
            ),
            handles
                .lt_ws
                .lighter_position_ws_or_rest(lt_trading, now_ms),
            handles
                .lt_ws
                .lighter_open_orders_ws_or_rest(lt_trading, now_ms),
        )?;
        let inv_arc = parse_arcus_position(&arc_pos_map, handles.arc_market.market_id);
        Ok::<_, anyhow::Error>((inv_arc, arc_open, lt_ev.position, lt_open))
    };

    let (mut cur_inv_arc, mut cur_arc_open, mut cur_inv_lt, mut cur_lt_open) =
        query_state().await?;
    let mut attempts_run = 0_usize;
    let base_slip_bps = cfg.orphan_unwind.flatten_slippage_bps.max(15.0);
    let mut shm_feed = super::ShmBookFeed::open_required(&cfg).unwrap_or(None);

    for attempt in 0..FLATTEN_ONCE_MAX_ATTEMPTS {
        if cur_inv_arc.abs() <= e_tol
            && cur_inv_lt.abs() <= l_tol
            && cur_arc_open.is_empty()
            && cur_lt_open.is_empty()
        {
            break;
        }
        attempts_run = attempt + 1;
        arc_trading
            .cancel_all_confirmed(Some(handles.arc_market.market_id))
            .await?;
        if !cur_lt_open.is_empty() {
            handles
                .lt_ws
                .cancel_lighter_orders_ws_or_rest(lt_trading, &cur_lt_open, clock.now_unix_ms())
                .await?;
        }

        let attempt_slip_bps = (base_slip_bps * (1.0 + attempt as f64)).min(75.0);
        let slip =
            Decimal::from_f64_retain(attempt_slip_bps / 10_000.0).unwrap_or(Decimal::new(15, 4));
        let need_arc = cur_inv_arc.abs() > e_tol;
        let need_lt = cur_inv_lt.abs() > l_tol;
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

        if need_arc {
            let b = arc_b_opt
                .context("missing Arcus BBO for flatten")?
                .context("Arcus BBO error")?;
            let is_buy = cur_inv_arc < Decimal::ZERO;
            let raw_px = if is_buy {
                b.ask_px * (Decimal::ONE + slip)
            } else {
                b.bid_px * (Decimal::ONE - slip)
            };
            let qty = handles
                .constraints
                .quantize_leg_qty(SequentialLeg::Entropy, cur_inv_arc.abs())?;
            if qty > Decimal::ZERO {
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
            } else {
                tracing::warn!(
                    inv = %cur_inv_arc,
                    "Arcus residual below step_size during --flatten-once; skipping zero-lot order"
                );
            }
        }

        if need_lt {
            let _ = lt_b_opt
                .context("missing Lighter BBO for flatten")?
                .context("Lighter BBO error")?;
            let qty = handles
                .constraints
                .quantize_leg_qty(SequentialLeg::Lighter, cur_inv_lt.abs())?;
            if qty > Decimal::ZERO {
                handles
                    .lt_ws
                    .flatten_lighter_residual_ioc(
                        lt_trading,
                        &handles.http,
                        handles.lighter_domain.rest_url(),
                        &cfg,
                        &handles.constraints,
                        cur_inv_lt,
                        slip,
                        &aleph_domain::SystemClock,
                    )
                    .await?;
            } else {
                tracing::warn!(
                    inv = %cur_inv_lt,
                    "Lighter residual below step_size during --flatten-once; skipping zero-lot order"
                );
            }
        }

        for _ in 0..FLATTEN_ONCE_SETTLE_POLLS {
            tokio::time::sleep(FLATTEN_ONCE_SETTLE_STEP).await;
            (cur_inv_arc, cur_arc_open, cur_inv_lt, cur_lt_open) = query_state().await?;
            if cur_inv_arc.abs() <= e_tol
                && cur_inv_lt.abs() <= l_tol
                && cur_arc_open.is_empty()
                && cur_lt_open.is_empty()
            {
                break;
            }
        }
    }

    let flat_verified = cur_inv_arc.abs() <= e_tol
        && cur_inv_lt.abs() <= l_tol
        && cur_arc_open.is_empty()
        && cur_lt_open.is_empty();
    if flat_verified
        && let Err(err) = arc_trading
            .schedule_cancel(Some(handles.arc_market.market_id), None)
            .await
    {
        tracing::warn!(error = %err, "Arcus DMS schedule_cancel disarm failed after --flatten-once");
    }

    let report = json!({
        "mode": "arcus_lighter_flatten_once",
        "attempts": attempts_run,
        "flat_verified": flat_verified,
        "inv_arcus_after": cur_inv_arc.to_string(),
        "inv_lighter_after": cur_inv_lt.to_string(),
        "arcus_open_orders_after": cur_arc_open.len(),
        "lighter_open_orders_after": cur_lt_open.len(),
    });
    println!("{}", serde_json::to_string_pretty(&report)?);
    ensure!(
        flat_verified,
        "--flatten-once did not verify flat state across Arcus & Lighter: {report}"
    );
    Ok(())
}
