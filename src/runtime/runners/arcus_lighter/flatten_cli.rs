use super::load_config;
use super::preflight::{PreflightMode, run_preflight_checks};
use super::venues::{ArcusLighterHandles, fetch_fresh_books_for_shutdown, parse_arcus_position};
use crate::exchanges::arcus::{
    ArcusTrading, LimitOrder as ArcusLimitOrder, Side as ArcusSide, TimeInForce as ArcusTif,
};
use crate::exchanges::lighter::trading::LighterTrading;
use crate::runtime::app_harness::ProcessLockGuard;
use crate::runtime::runners::entropy_lighter::live_exec::flat_tol_for_step;
use crate::strategy::arcus_xyz_basis::quantize_arcus_limit_price;
use crate::strategy::basis_core::NormalizedLegBook;
use crate::strategy::sequential_basis::{EntropyLighterConfig, SequentialLeg};
use aleph_domain::Clock;
use anyhow::{Context, Result, ensure};
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;
use serde_json::json;
use std::future::Future;
use std::path::Path;
use std::time::Duration;

const FLATTEN_ONCE_MAX_ATTEMPTS: usize = 3;
const FLATTEN_ONCE_SETTLE_POLLS: usize = 3;
const FLATTEN_ONCE_SETTLE_STEP: Duration = Duration::from_millis(300);

pub(crate) trait ArcusFlattenOps {
    fn query_state(&self) -> impl Future<Output = Result<(Decimal, usize)>>;
    fn cancel_all(&self) -> impl Future<Output = Result<()>>;
    fn fetch_book(&mut self, now_ms: u64) -> impl Future<Output = Result<NormalizedLegBook>>;
    fn place_ioc(
        &self,
        is_buy: bool,
        qty: Decimal,
        px: Decimal,
        cid: &str,
    ) -> impl Future<Output = Result<()>>;
    fn disarm_dms(&self) -> impl Future<Output = Result<()>>;
}

struct LiveArcusFlattenOps<'a, C: Clock> {
    handles: &'a ArcusLighterHandles,
    arc_trading: &'a ArcusTrading,
    cfg: &'a EntropyLighterConfig,
    shm_feed: &'a mut Option<super::ShmBookFeed>,
    clock: &'a C,
}

impl<C: Clock> ArcusFlattenOps for LiveArcusFlattenOps<'_, C> {
    async fn query_state(&self) -> Result<(Decimal, usize)> {
        let (arc_pos_map, arc_open) = tokio::try_join!(
            self.handles.arc_info.positions(&self.handles.arc_account),
            self.handles.arc_info.complete_market_open_orders(
                &self.handles.arc_account,
                self.handles.arc_market.market_id,
                500,
            ),
        )?;
        let inv_arc = parse_arcus_position(&arc_pos_map, self.handles.arc_market.market_id);
        let open_count = super::lease_recovery::count_arcus_open_orders_for_market(
            &arc_open,
            self.handles.arc_market.market_id,
        );
        Ok((inv_arc, open_count))
    }

    async fn cancel_all(&self) -> Result<()> {
        self.arc_trading
            .cancel_all_acknowledged(Some(self.handles.arc_market.market_id))
            .await
    }

    async fn fetch_book(&mut self, now_ms: u64) -> Result<NormalizedLegBook> {
        let (arc_b_opt, _) = fetch_fresh_books_for_shutdown(
            self.shm_feed,
            self.handles,
            self.cfg,
            now_ms,
            true,
            false,
            self.clock,
        )
        .await;
        arc_b_opt
            .context("missing Arcus BBO for flatten")?
            .context("Arcus BBO error")
    }

    async fn place_ioc(&self, is_buy: bool, qty: Decimal, px: Decimal, cid: &str) -> Result<()> {
        let _ = self
            .arc_trading
            .place_limit(
                &self.handles.arc_market,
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
                    client_id: cid,
                },
            )
            .await?;
        Ok(())
    }

    async fn disarm_dms(&self) -> Result<()> {
        self.arc_trading
            .schedule_cancel(Some(self.handles.arc_market.market_id), None)
            .await
            .map(|_| ())
    }
}

async fn query_flatten_state<C: Clock, A: ArcusFlattenOps>(
    arc_ops: &A,
    handles: &ArcusLighterHandles,
    lt_trading: &LighterTrading,
    clock: &C,
) -> Result<(
    Decimal,
    usize,
    Decimal,
    Vec<crate::exchanges::lighter::trading::OrderDetail>,
)> {
    let now_ms = clock.now_unix_ms();
    let ((inv_arc, arc_open_cnt), lt_ev, lt_open) = tokio::try_join!(
        arc_ops.query_state(),
        handles
            .lt_ws
            .lighter_position_ws_or_rest(lt_trading, now_ms),
        handles
            .lt_ws
            .lighter_open_orders_ws_or_rest(lt_trading, now_ms),
    )?;
    handles
        .lighter_tracker
        .force_sync_position(lt_ev.position.to_f64().unwrap_or(0.0));
    Ok((inv_arc, arc_open_cnt, lt_ev.position, lt_open))
}

pub(crate) async fn run_flatten_with_ops<C: Clock, A: ArcusFlattenOps>(
    cfg: &EntropyLighterConfig,
    handles: &ArcusLighterHandles,
    lt_trading: &LighterTrading,
    lighter_base_url: &str,
    arc_ops: &mut A,
    clock: &C,
) -> Result<(serde_json::Value, bool)> {
    let e_tol = flat_tol_for_step(handles.constraints.entropy_step_size());
    let l_tol = flat_tol_for_step(handles.constraints.lighter_step_size());

    let (mut cur_inv_arc, mut cur_arc_open, mut cur_inv_lt, mut cur_lt_open) =
        query_flatten_state(arc_ops, handles, lt_trading, clock).await?;
    let mut attempts_run = 0_usize;
    let base_slip_bps = cfg.orphan_unwind.flatten_slippage_bps.max(15.0);

    for attempt in 0..FLATTEN_ONCE_MAX_ATTEMPTS {
        if cur_inv_arc.abs() <= e_tol
            && cur_inv_lt.abs() <= l_tol
            && cur_arc_open == 0
            && cur_lt_open.is_empty()
        {
            break;
        }
        attempts_run = attempt + 1;
        arc_ops.cancel_all().await?;
        if !cur_lt_open.is_empty() {
            handles
                .lt_ws
                .cancel_lighter_orders_ws_or_rest(lt_trading, &cur_lt_open, clock.now_unix_ms())
                .await?;
        }

        let attempt_slip_bps = (base_slip_bps * (1.0 + attempt as f64)).min(75.0);
        let slip =
            Decimal::from_f64_retain(attempt_slip_bps / 10_000.0).unwrap_or(Decimal::new(15, 4));
        if cur_inv_arc.abs() > e_tol {
            let b = arc_ops.fetch_book(clock.now_unix_ms()).await?;
            let is_buy = cur_inv_arc < Decimal::ZERO;
            let raw_px = if is_buy {
                b.ask_px * (Decimal::ONE + slip)
            } else {
                b.bid_px * (Decimal::ONE - slip)
            };
            let qty = handles
                .constraints
                .quantize_leg_qty(SequentialLeg::Entropy, cur_inv_arc.abs())?;
            if qty >= handles.arc_market.min_order_size {
                let px = quantize_arcus_limit_price(raw_px, &handles.arc_market, is_buy)?;
                let cid = format!("flat-arc-{}", clock.now_unix_ms());
                arc_ops.place_ioc(is_buy, qty, px, &cid).await?;
            } else if qty > Decimal::ZERO {
                tracing::warn!(
                    inv = %cur_inv_arc,
                    qty = %qty,
                    min_order_size = %handles.arc_market.min_order_size,
                    "Arcus residual below min_order_size during --flatten-once; skipping unplaceable order"
                );
            } else {
                tracing::warn!(
                    inv = %cur_inv_arc,
                    "Arcus residual below step_size during --flatten-once; skipping zero-lot order"
                );
            }
        }

        if cur_inv_lt.abs() > l_tol {
            let qty = handles
                .constraints
                .quantize_leg_qty(SequentialLeg::Lighter, cur_inv_lt.abs())?;
            if qty > Decimal::ZERO {
                handles
                    .lt_ws
                    .flatten_lighter_residual_ioc(
                        lt_trading,
                        &handles.http,
                        lighter_base_url,
                        cfg,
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
            (cur_inv_arc, cur_arc_open, cur_inv_lt, cur_lt_open) =
                query_flatten_state(arc_ops, handles, lt_trading, clock).await?;
            if cur_inv_arc.abs() <= e_tol
                && cur_inv_lt.abs() <= l_tol
                && cur_arc_open == 0
                && cur_lt_open.is_empty()
            {
                break;
            }
        }
    }

    let flat_verified = cur_inv_arc.abs() <= e_tol
        && cur_inv_lt.abs() <= l_tol
        && cur_arc_open == 0
        && cur_lt_open.is_empty();
    if flat_verified && let Err(err) = arc_ops.disarm_dms().await {
        tracing::warn!(error = %err, "Arcus DMS schedule_cancel disarm failed after --flatten-once");
    }

    let report = json!({
        "mode": "arcus_lighter_flatten_once",
        "attempts": attempts_run,
        "flat_verified": flat_verified,
        "inv_arcus_after": cur_inv_arc.to_string(),
        "inv_lighter_after": cur_inv_lt.to_string(),
        "arcus_open_orders_after": cur_arc_open,
        "lighter_open_orders_after": cur_lt_open.len(),
    });
    Ok((report, flat_verified))
}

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
    let _host_locks = crate::runtime::account_locks::lock_arcus_lighter_live(
        &cfg.network,
        handles.arc_account.address(),
        handles.arc_account.index(),
        handles.lighter_domain.lock_slug(),
        handles.lighter_creds.account_index(),
        &handles.lighter_creds.all_api_key_indices(),
        i32::try_from(cfg.lighter_market_id).context("lighter_market_id out of i32 range")?,
    )?;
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

    let mut shm_feed = super::ShmBookFeed::open_required(&cfg).unwrap_or(None);
    let mut arc_ops = LiveArcusFlattenOps {
        handles: &handles,
        arc_trading,
        cfg: &cfg,
        shm_feed: &mut shm_feed,
        clock,
    };
    let (report, flat_verified) = run_flatten_with_ops(
        &cfg,
        &handles,
        lt_trading,
        handles.lighter_domain.rest_url(),
        &mut arc_ops,
        clock,
    )
    .await?;
    println!("{}", serde_json::to_string_pretty(&report)?);
    ensure!(
        flat_verified,
        "--flatten-once did not verify flat state across Arcus & Lighter: {report}"
    );
    Ok(())
}
