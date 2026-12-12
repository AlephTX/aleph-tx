#[path = "shadow_passive.rs"]
mod shadow_passive;

use shadow_passive::RestingPassiveLeg1;
pub use shadow_passive::{ShadowFillModel, ShadowTradePrint};

use super::preflight::{build_arcus_basis_constraints, build_arcus_lighter_constraints};
use super::venues::{arcus_bbo_to_normalized, parse_networks};
use super::{ShmBookFeed, check_kill_switch, load_config};
use crate::daily_loss::{DailyLossGuard, utc_day_now};
use crate::exchanges::arcus::ArcusInfo;
use crate::exchanges::lighter::rest_guard::RestWafCircuitBreaker;
use crate::runtime::app_harness::{ShutdownLatch, lock_current_memory, pin_current_thread_core};
use crate::runtime::runners::entropy_lighter::live_exec::estimate_leg_fee_usd;
use crate::runtime::runners::entropy_lighter::venues::{
    fetch_lighter_book_waf_aware, resolve_lighter_market_detail,
};
use crate::strategy::basis_core::{BasisLegConstraints, BasisMarketContext, NormalizedLegBook};
use crate::strategy::sequential_basis::{
    EntropyLighterConfig, ImplementationShortfallRecord, SequentialAction, SequentialBasisEngine,
    SequentialBooksInput, SequentialLeg, SequentialLegConstraints, SequentialLegTerminalInput,
};
use aleph_domain::Clock;
use anyhow::{Context, Result, ensure};
use rust_decimal::Decimal;
use serde_json::json;
use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

/// Offline / SHM shadow runner exercising `SequentialBasisEngine` + `DailyLossGuard` for Arcus-Lighter.
pub struct ArcusShadowRunner {
    pub(crate) cfg: EntropyLighterConfig,
    pub(crate) engine: SequentialBasisEngine,
    pub(crate) daily_loss: DailyLossGuard,
    pub(crate) sim_fills: u64,
    fill_model: ShadowFillModel,
    passive_cancel_latency_ms: u64,
    resting_leg1: Option<RestingPassiveLeg1>,
    cancel_in_flight_fills: u64,
}

impl ArcusShadowRunner {
    pub fn new(
        cfg: EntropyLighterConfig,
        constraints: SequentialLegConstraints,
        arcus_market_id: u32,
        daily_loss_path: Option<PathBuf>,
    ) -> Result<Self> {
        let basis_constraints = constraints.to_basis_leg_constraints();
        Self::with_basis_constraints(
            cfg,
            constraints,
            basis_constraints,
            arcus_market_id,
            daily_loss_path,
        )
    }

    pub fn with_basis_constraints(
        cfg: EntropyLighterConfig,
        constraints: SequentialLegConstraints,
        basis_constraints: BasisLegConstraints,
        arcus_market_id: u32,
        daily_loss_path: Option<PathBuf>,
    ) -> Result<Self> {
        let engine = SequentialBasisEngine::with_basis_constraints(
            cfg.clone(),
            constraints,
            basis_constraints,
            arcus_market_id,
            1,
        )?;
        let daily_loss = DailyLossGuard::open(
            daily_loss_path,
            cfg.daily_loss_limit_pct,
            cfg.allocated_capital_usd,
            utc_day_now(),
        )?;
        Ok(Self {
            cfg,
            engine,
            daily_loss,
            sim_fills: 0,
            fill_model: ShadowFillModel::WiringDiagnostic,
            passive_cancel_latency_ms: 0,
            resting_leg1: None,
            cancel_in_flight_fills: 0,
        })
    }

    pub fn with_fill_model(mut self, fill_model: ShadowFillModel) -> Self {
        self.fill_model = fill_model;
        self
    }

    pub fn with_passive_cancel_latency_ms(mut self, cancel_latency_ms: u64) -> Self {
        self.passive_cancel_latency_ms = cancel_latency_ms;
        self
    }

    pub const fn fill_model(&self) -> ShadowFillModel {
        self.fill_model
    }

    pub fn has_resting_leg1(&self) -> bool {
        self.resting_leg1.is_some()
    }

    pub const fn cancel_in_flight_fills(&self) -> u64 {
        self.cancel_in_flight_fills
    }

    /// Request cancellation of an active resting passive Leg 1 with explicit in-flight latency.
    ///
    /// Idempotent while a cancel is already pending so repeated calls never extend `cancel_effective_ms`.
    pub fn request_passive_cancel(&mut self, now_ms: u64, cancel_latency_ms: u64) -> bool {
        let Some(resting) = self.resting_leg1.as_mut() else {
            return false;
        };
        if resting.cancel_effective_ms.is_some() || now_ms < resting.posted_ms {
            return false;
        }
        resting.cancel_effective_ms = Some(now_ms.saturating_add(cancel_latency_ms));
        true
    }

    fn sim_fill_qty(
        tif: aleph_exec::OmsTimeInForce,
        is_buy: bool,
        qty: Decimal,
        limit_px: Decimal,
        book: &NormalizedLegBook,
    ) -> Decimal {
        let touch = if is_buy { book.ask_px } else { book.bid_px };
        let touch_sz = if is_buy { book.ask_sz } else { book.bid_sz };
        if tif.is_post_only() || (is_buy && limit_px >= touch) || (!is_buy && limit_px <= touch) {
            qty.min(touch_sz)
        } else {
            Decimal::ZERO
        }
    }

    fn drive_orphan_unwind(
        &mut self,
        mut follow: SequentialAction,
        mut step_ts: u64,
        mut step_mono: u64,
        arcus_book: &NormalizedLegBook,
        lighter_book: &NormalizedLegBook,
    ) -> Result<()> {
        for _ in 0..=self.cfg.orphan_unwind.max_retries + 1 {
            let SequentialAction::DispatchOrphanUnwind {
                leg: uw_leg,
                client_id: uw_cid,
                is_buy: uw_buy,
                qty: uw_qty,
                limit_price: uw_px,
                reduce_only: uw_ro,
                time_in_force: uw_tif,
                ..
            } = follow
            else {
                break;
            };
            let book_uw = match uw_leg {
                SequentialLeg::Entropy => arcus_book,
                SequentialLeg::Lighter => lighter_book,
            };
            let touch_uw = if uw_buy {
                book_uw.ask_px
            } else {
                book_uw.bid_px
            };
            let fill_uw = Self::sim_fill_qty(uw_tif, uw_buy, uw_qty, uw_px, book_uw);
            let status_uw = if fill_uw > Decimal::ZERO {
                self.sim_fills += 1;
                "filled"
            } else {
                "rejected"
            };
            step_ts += self.cfg.orphan_unwind.unwind_delay_ms.max(5);
            step_mono += 5_000_000;
            follow = self
                .engine
                .on_orphan_unwind_terminal(SequentialLegTerminalInput {
                    now_ms: step_ts,
                    mono_ns: step_mono,
                    client_id: &uw_cid,
                    venue_order_id: Some("sim-uw"),
                    filled_qty: fill_uw,
                    avg_fill_px: touch_uw,
                    fee_usd: estimate_leg_fee_usd(
                        &self.cfg, uw_leg, uw_ro, uw_tif, fill_uw, touch_uw,
                    ),
                    status_label: status_uw,
                    entropy_book: arcus_book,
                    lighter_book,
                    daily_loss: &self.daily_loss,
                })?;
        }
        Ok(())
    }

    fn settle_leg1_terminal_and_hedge(
        &mut self,
        leg: SequentialLeg,
        client_id: &str,
        reduce_only: bool,
        time_in_force: aleph_exec::OmsTimeInForce,
        fill_qty: Decimal,
        fill_px: Decimal,
        status: &str,
        mut step_ts: u64,
        mut step_mono: u64,
        arcus_book: &NormalizedLegBook,
        lighter_book: &NormalizedLegBook,
    ) -> Result<()> {
        if fill_qty > Decimal::ZERO {
            self.sim_fills += 1;
        }
        let follow = self.engine.on_leg1_terminal(SequentialLegTerminalInput {
            now_ms: step_ts,
            mono_ns: step_mono,
            client_id,
            venue_order_id: Some("sim-l1"),
            filled_qty: fill_qty,
            avg_fill_px: fill_px,
            fee_usd: estimate_leg_fee_usd(
                &self.cfg,
                leg,
                reduce_only,
                time_in_force,
                fill_qty,
                fill_px,
            ),
            status_label: status,
            entropy_book: arcus_book,
            lighter_book,
            daily_loss: &self.daily_loss,
        })?;
        match follow {
            SequentialAction::DispatchLeg2 {
                leg: leg2,
                client_id: cid2,
                is_buy: buy2,
                qty: qty2,
                limit_price: px2,
                reduce_only: ro2,
                ..
            } => {
                let tif2 = aleph_exec::OmsTimeInForce::Ioc;
                let book2 = match leg2 {
                    SequentialLeg::Entropy => arcus_book,
                    SequentialLeg::Lighter => lighter_book,
                };
                let touch2 = if buy2 { book2.ask_px } else { book2.bid_px };
                let fill2 = Self::sim_fill_qty(tif2, buy2, qty2, px2, book2);
                let status2 = if fill2 > Decimal::ZERO {
                    self.sim_fills += 1;
                    "filled"
                } else {
                    "rejected"
                };
                step_ts += 5;
                step_mono += 5_000_000;
                let after_leg2 = self.engine.on_leg2_terminal(SequentialLegTerminalInput {
                    now_ms: step_ts,
                    mono_ns: step_mono,
                    client_id: &cid2,
                    venue_order_id: Some("sim-l2"),
                    filled_qty: fill2,
                    avg_fill_px: touch2,
                    fee_usd: estimate_leg_fee_usd(&self.cfg, leg2, ro2, tif2, fill2, touch2),
                    status_label: status2,
                    entropy_book: arcus_book,
                    lighter_book,
                    daily_loss: &self.daily_loss,
                })?;
                self.drive_orphan_unwind(after_leg2, step_ts, step_mono, arcus_book, lighter_book)?;
            }
            other @ SequentialAction::DispatchOrphanUnwind { .. } => {
                self.drive_orphan_unwind(other, step_ts, step_mono, arcus_book, lighter_book)?;
            }
            _ => {}
        }
        Ok(())
    }

    fn finalize_resting_leg1(
        &mut self,
        resting: RestingPassiveLeg1,
        now_ms: u64,
        monotonic_ns: u64,
        arcus_book: &NormalizedLegBook,
        lighter_book: &NormalizedLegBook,
    ) -> Result<()> {
        let status = if resting.filled_qty > Decimal::ZERO {
            "filled"
        } else {
            "canceled"
        };
        let settle_ts = now_ms.max(resting.posted_ms.saturating_add(1));
        self.settle_leg1_terminal_and_hedge(
            resting.leg,
            &resting.client_id,
            resting.reduce_only,
            resting.time_in_force,
            resting.filled_qty,
            resting.limit_price,
            status,
            settle_ts,
            monotonic_ns,
            arcus_book,
            lighter_book,
        )
    }

    /// Advance a resting passive Leg 1 order against a subsequent public trade print.
    ///
    /// Trades arriving while a cancel is in flight (`ts_ms < cancel_effective_ms`) are
    /// absorbed (never dropped), increment `cancel_in_flight_fills`, and hedge via Leg 2.
    pub fn on_passive_trade_print(
        &mut self,
        trade: ShadowTradePrint,
        arcus_book: &NormalizedLegBook,
        lighter_book: &NormalizedLegBook,
        monotonic_ns: u64,
    ) -> Result<Vec<ImplementationShortfallRecord>> {
        ensure!(
            trade.price > Decimal::ZERO && trade.qty > Decimal::ZERO,
            "shadow trade print price and qty must be positive"
        );
        let Some(mut resting) = self.resting_leg1.take() else {
            return Ok(Vec::new());
        };
        if trade.ts_ms < resting.posted_ms {
            self.resting_leg1 = Some(resting);
            return Ok(Vec::new());
        }
        if resting
            .cancel_effective_ms
            .is_some_and(|cancel_at| trade.ts_ms >= cancel_at)
        {
            self.finalize_resting_leg1(
                resting,
                trade.ts_ms,
                monotonic_ns,
                arcus_book,
                lighter_book,
            )?;
            return Ok(self.engine.drain_is_records());
        }

        let (fill_delta, was_cif) = resting.apply_trade_print(trade);
        if fill_delta > Decimal::ZERO && was_cif {
            self.cancel_in_flight_fills = self.cancel_in_flight_fills.saturating_add(1);
        }

        if resting.remaining == Decimal::ZERO {
            self.finalize_resting_leg1(
                resting,
                trade.ts_ms,
                monotonic_ns,
                arcus_book,
                lighter_book,
            )?;
        } else {
            self.resting_leg1 = Some(resting);
        }
        Ok(self.engine.drain_is_records())
    }

    pub fn step_books(
        &mut self,
        arcus_book: &NormalizedLegBook,
        lighter_book: &NormalizedLegBook,
        now_ms: u64,
        monotonic_ns: u64,
    ) -> Result<(SequentialAction, Vec<ImplementationShortfallRecord>)> {
        let mut step_ts = now_ms;
        let mut step_mono = monotonic_ns;

        if let Some(mut resting) = self.resting_leg1.take() {
            if step_ts < resting.posted_ms {
                self.resting_leg1 = Some(resting);
                return Ok((
                    SequentialAction::Hold {
                        reason: "shadow_passive_clock_regressed",
                    },
                    self.engine.drain_is_records(),
                ));
            }
            if resting
                .cancel_effective_ms
                .is_some_and(|cancel_at| step_ts >= cancel_at)
            {
                self.finalize_resting_leg1(resting, step_ts, step_mono, arcus_book, lighter_book)?;
                return Ok((
                    SequentialAction::Hold {
                        reason: "shadow_passive_leg1_cancel_completed",
                    },
                    self.engine.drain_is_records(),
                ));
            }
            let book = match resting.leg {
                SequentialLeg::Entropy => arcus_book,
                SequentialLeg::Lighter => lighter_book,
            };
            let strict_book_through = step_ts > resting.posted_ms
                && ((resting.is_buy && book.ask_px < resting.limit_price)
                    || (!resting.is_buy && book.bid_px > resting.limit_price));
            if strict_book_through {
                if resting
                    .cancel_effective_ms
                    .is_some_and(|cancel_at| step_ts < cancel_at)
                {
                    self.cancel_in_flight_fills = self.cancel_in_flight_fills.saturating_add(1);
                }
                resting.filled_qty += resting.remaining;
                resting.remaining = Decimal::ZERO;
                self.finalize_resting_leg1(resting, step_ts, step_mono, arcus_book, lighter_book)?;
                return Ok((
                    SequentialAction::Hold {
                        reason: "shadow_passive_leg1_book_through_filled",
                    },
                    self.engine.drain_is_records(),
                ));
            }
            if step_ts >= resting.wait_deadline_ms && resting.cancel_effective_ms.is_none() {
                if self.passive_cancel_latency_ms == 0 {
                    self.finalize_resting_leg1(
                        resting,
                        step_ts,
                        step_mono,
                        arcus_book,
                        lighter_book,
                    )?;
                    return Ok((
                        SequentialAction::Hold {
                            reason: "shadow_passive_leg1_timed_out",
                        },
                        self.engine.drain_is_records(),
                    ));
                }
                resting.cancel_effective_ms =
                    Some(step_ts.saturating_add(self.passive_cancel_latency_ms));
            }
            self.resting_leg1 = Some(resting);
            return Ok((
                SequentialAction::Hold {
                    reason: "shadow_passive_leg1_resting",
                },
                self.engine.drain_is_records(),
            ));
        }

        let action = self.engine.on_books_with_context(
            SequentialBooksInput {
                now_ms: step_ts,
                mono_ns: step_mono,
                entropy_book: arcus_book,
                lighter_book,
                daily_loss: &self.daily_loss,
                reference_oracle_px: None,
            },
            BasisMarketContext::default(),
        );
        if let SequentialAction::DispatchLeg1 {
            leg,
            client_id,
            is_buy,
            qty,
            limit_price,
            reduce_only,
            time_in_force,
            ..
        } = action.clone()
        {
            let book = match leg {
                SequentialLeg::Entropy => arcus_book,
                SequentialLeg::Lighter => lighter_book,
            };
            if self.fill_model == ShadowFillModel::ConservativeQueuePassive
                && time_in_force.is_post_only()
            {
                if RestingPassiveLeg1::crosses_book(is_buy, limit_price, book) {
                    step_ts += 5;
                    step_mono += 5_000_000;
                    self.settle_leg1_terminal_and_hedge(
                        leg,
                        &client_id,
                        reduce_only,
                        time_in_force,
                        Decimal::ZERO,
                        limit_price,
                        "rejected",
                        step_ts,
                        step_mono,
                        arcus_book,
                        lighter_book,
                    )?;
                } else {
                    let queue_ahead =
                        RestingPassiveLeg1::initial_queue_ahead(is_buy, limit_price, book);
                    let wait_ms = self
                        .cfg
                        .track02_extensions
                        .map_or(2_500, |e| e.leg1_passive_wait_ms.max(1));
                    self.resting_leg1 = Some(RestingPassiveLeg1 {
                        leg,
                        client_id,
                        is_buy,
                        remaining: qty,
                        filled_qty: Decimal::ZERO,
                        limit_price,
                        reduce_only,
                        time_in_force,
                        posted_ms: step_ts,
                        wait_deadline_ms: step_ts.saturating_add(wait_ms),
                        queue_ahead,
                        cancel_effective_ms: None,
                    });
                }
                return Ok((action, self.engine.drain_is_records()));
            }

            let touch = if is_buy { book.ask_px } else { book.bid_px };
            let fill_px = if time_in_force.is_post_only() {
                limit_price
            } else {
                touch
            };
            let fill_qty = Self::sim_fill_qty(time_in_force, is_buy, qty, limit_price, book);
            let status = if fill_qty > Decimal::ZERO {
                "filled"
            } else {
                "canceled"
            };
            step_ts += 5;
            step_mono += 5_000_000;
            self.settle_leg1_terminal_and_hedge(
                leg,
                &client_id,
                reduce_only,
                time_in_force,
                fill_qty,
                fill_px,
                status,
                step_ts,
                step_mono,
                arcus_book,
                lighter_book,
            )?;
        }
        Ok((action, self.engine.drain_is_records()))
    }

    pub(super) fn step_received_books<C: Clock>(
        &mut self,
        arcus_book: &NormalizedLegBook,
        lighter_book: &NormalizedLegBook,
        clock: &C,
        start_mono_ns: u64,
    ) -> Result<(SequentialAction, Vec<ImplementationShortfallRecord>)> {
        self.step_books(
            arcus_book,
            lighter_book,
            clock.now_unix_ms(),
            clock.now_monotonic_ns().0.saturating_sub(start_mono_ns),
        )
    }
}

pub(super) struct ShadowOutputs {
    shortfall: Option<File>,
    summary: Option<File>,
}

impl ShadowOutputs {
    pub(super) fn open(shortfall_path: Option<&Path>, summary_path: Option<&Path>) -> Result<Self> {
        fn open_file(path: &Path, append: bool) -> Result<File> {
            if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
                fs::create_dir_all(parent)?;
            }
            Ok(OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(false)
                .append(append)
                .open(path)?)
        }
        let shortfall = shortfall_path.map(|p| open_file(p, true)).transpose()?;
        let summary = summary_path.map(|p| open_file(p, false)).transpose()?;
        if let (Some(records), Some(report)) = (&shortfall, &summary) {
            let records = records.metadata()?;
            let report = report.metadata()?;
            ensure!(
                (records.dev(), records.ino()) != (report.dev(), report.ino()),
                "--telemetry-out and is_telemetry_path must name distinct files"
            );
        }
        Ok(Self { shortfall, summary })
    }

    pub(super) fn record(&mut self, record: &ImplementationShortfallRecord) -> Result<()> {
        if let Some(file) = self.shortfall.as_mut() {
            let mut line = record.to_log_json();
            line.push('\n');
            file.write_all(line.as_bytes())?;
        }
        Ok(())
    }

    pub(super) fn write_summary(&mut self, summary: &serde_json::Value) -> Result<()> {
        if let Some(mut file) = self.summary.take() {
            let bytes = serde_json::to_vec_pretty(summary)?;
            file.write_all(&bytes)?;
            file.set_len(bytes.len() as u64)?;
        }
        Ok(())
    }
}

pub async fn run_shadow<C: Clock>(
    config_path: &Path,
    duration_secs: u64,
    env: Option<&Path>,
    telemetry_out: Option<&Path>,
    clock: &C,
) -> Result<()> {
    run_shadow_with_fill_model(
        config_path,
        duration_secs,
        env,
        telemetry_out,
        ShadowFillModel::WiringDiagnostic,
        clock,
    )
    .await
}

pub async fn run_shadow_with_fill_model<C: Clock>(
    config_path: &Path,
    duration_secs: u64,
    _env: Option<&Path>,
    telemetry_out: Option<&Path>,
    fill_model: ShadowFillModel,
    clock: &C,
) -> Result<()> {
    let cfg = load_config(config_path)?;
    let mut outputs = ShadowOutputs::open(cfg.is_telemetry_path.as_deref(), telemetry_out)?;
    if let Err(err) = pin_current_thread_core(None) {
        tracing::warn!(error = %err, "core affinity pinning skipped in shadow mode");
    }
    if let Err(err) = lock_current_memory() {
        tracing::warn!(error = %err, "mlockall(MCL_CURRENT) skipped in shadow mode");
    }
    let latch = ShutdownLatch::new();
    let _sig_task = latch.install_signal_handlers()?;
    let (arc_net, lighter_domain) = parse_networks(&cfg.network)?;
    let http = super::build_http_client()?;
    let arc_info = ArcusInfo::new(arc_net)?;
    let waf_breaker = Arc::new(RestWafCircuitBreaker::new());

    let now_ms = clock.now_unix_ms();
    let (arc_markets, lt_detail) = tokio::try_join!(
        arc_info.markets(),
        resolve_lighter_market_detail(
            &http,
            lighter_domain.rest_url(),
            &cfg,
            Some(&waf_breaker),
            now_ms,
        ),
    )?;
    let arc_market = arc_markets
        .into_iter()
        .find(|m| m.market_display_name == cfg.hl_coin)
        .with_context(|| format!("Arcus market '{}' not found", cfg.hl_coin))?;
    let constraints = build_arcus_lighter_constraints(
        &arc_market,
        lt_detail.size_decimals,
        lt_detail.price_decimals,
    )?;
    let basis_constraints = build_arcus_basis_constraints(&arc_market, &constraints);

    let mut runner = ArcusShadowRunner::with_basis_constraints(
        cfg.clone(),
        constraints,
        basis_constraints,
        u32::from(arc_market.market_id),
        None,
    )?
    .with_fill_model(fill_model);
    let mut shm_feed = ShmBookFeed::open_required(&cfg)?;
    let start_ms = clock.now_unix_ms();
    let start_mono = clock.now_monotonic_ns().0;
    let max_ticks = if duration_secs > 0 {
        ((duration_secs * 1_000) / cfg.poll_interval_ms).max(1)
    } else {
        10
    };
    let mut ticks = 0_u64;
    let mut hold_reasons: BTreeMap<&'static str, u64> = BTreeMap::new();

    while !latch.is_triggered() {
        if check_kill_switch(cfg.kill_switch_path.as_deref()).is_some() {
            break;
        }
        let step_ms = clock.now_unix_ms();
        if duration_secs > 0 && step_ms.saturating_sub(start_ms) >= duration_secs * 1_000 {
            break;
        }
        let books_opt = if let Some(ref mut feed) = shm_feed {
            feed.read_books(&cfg, step_ms)
        } else {
            let (ab, lb) = tokio::try_join!(
                async {
                    let b = arc_info.bbo(&cfg.hl_coin).await?;
                    arcus_bbo_to_normalized(&b, clock.now_unix_ms())
                },
                fetch_lighter_book_waf_aware(
                    &http,
                    lighter_domain.rest_url(),
                    cfg.lighter_market_id,
                    Some(&waf_breaker),
                    step_ms,
                    clock,
                ),
            )?;
            Some((ab, lb))
        };
        if let Some((eb, lb)) = books_opt {
            let (act, emitted) = runner.step_received_books(&eb, &lb, clock, start_mono)?;
            for rec in &emitted {
                outputs.record(rec)?;
            }
            if let SequentialAction::Hold { reason } = act {
                *hold_reasons.entry(reason).or_insert(0) += 1;
            }
        } else {
            *hold_reasons.entry("shm_stale_or_empty").or_insert(0) += 1;
        }
        ticks += 1;
        if duration_secs == 0 && ticks >= max_ticks {
            break;
        }
        tokio::time::sleep(Duration::from_millis(cfg.poll_interval_ms)).await;
    }

    ensure!(ticks > 0, "shadow loop ran zero ticks");
    let summary = json!({
        "mode": "arcus_lighter_shadow",
        "fill_model": runner.fill_model().as_str(),
        "fill_model_contract": runner.fill_model().contract_label(),
        "arcus_market": cfg.hl_coin,
        "lighter_symbol": cfg.lighter_symbol,
        "shm_enabled": cfg.shm_book_feed.enabled,
        "ticks": ticks,
        "sim_fills": runner.sim_fills,
        "resting_leg1_active": runner.has_resting_leg1(),
        "cancel_in_flight_fills": runner.cancel_in_flight_fills(),
        "inv_arcus": runner.engine.inv_entropy().to_string(),
        "inv_lighter": runner.engine.inv_lighter().to_string(),
        "hold_reasons": hold_reasons,
    });
    outputs.write_summary(&summary)?;
    println!("{}", serde_json::to_string_pretty(&summary)?);
    Ok(())
}
