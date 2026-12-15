//! Execution & fail-closed shutdown coordinator for [`super::PairBasisConfig`].

#[path = "pair_basis_shutdown.rs"]
mod shutdown;

use super::{
    FxQuote, PairBasisConfig, PairBasisMetrics, PairLimitContext, PairStepOutcome,
    protective_unwind_price, scale_book_prices,
};
use crate::daily_loss::{DailyLossGuard, utc_day_from_ms};
use crate::runtime::venue_port::{
    LegRole, OrderTimeInForce, PairCapabilityAudit, VenueAccountState, VenueOrderReq,
    VenueOrderResult, VenueOrderStatus, VenuePort,
};
use crate::strategy::basis_core::{
    BasisCoreAction, BasisCoreBooksInput, BasisCoreEngine, NormalizedLegBook, quantize_step_qty,
};
use crate::strategy::kalman_basis::SessionRegime;
use aleph_domain::JournalNs;
use aleph_exec::journal::{ExecutionJournal, ExecutionJournalRecord};
use anyhow::{Context, Result, bail, ensure};
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;

/// Exchange-agnostic paired-venue basis coordinator.
pub struct PairBasisCoordinator<P: VenuePort, H: VenuePort> {
    pub(super) cfg: PairBasisConfig,
    audit: PairCapabilityAudit,
    core: BasisCoreEngine,
    daily_loss: DailyLossGuard,
    journal: Option<ExecutionJournal>,
    pub(super) primary: P,
    pub(super) hedge: H,
    dust_qty: Decimal,
    seq_counter: u64,
    halted: bool,
    entry_cooldown_until_ms: u64,
    last_mid_px: f64,
    metrics: PairBasisMetrics,
}

impl<P: VenuePort, H: VenuePort> PairBasisCoordinator<P, H> {
    pub fn new(
        mut cfg: PairBasisConfig,
        primary: P,
        hedge: H,
        initial_equity_usd: f64,
        today_utc_day: i32,
        journal: Option<ExecutionJournal>,
    ) -> Result<Self> {
        // Sync live exchange sizing metadata from connected VenuePorts so coarse TOML defaults
        // can never generate cross-venue precision-mismatch stubs.
        for (dst, src) in [
            (&mut cfg.primary, primary.spec()),
            (&mut cfg.hedge, hedge.spec()),
        ] {
            if src.step_size > Decimal::ZERO {
                dst.step_size = dst.step_size.max(src.step_size);
            }
            if src.min_order_size > Decimal::ZERO {
                dst.min_order_size = dst.min_order_size.max(src.min_order_size);
            }
            dst.min_order_size = dst.min_order_size.max(dst.step_size);
            if src.min_order_notional_usd.is_finite() && src.min_order_notional_usd > 0.0 {
                dst.min_order_notional_usd =
                    dst.min_order_notional_usd.max(src.min_order_notional_usd);
            }
        }
        let audit = cfg.validate()?;
        let core_cfg = cfg.to_basis_core_config();
        let constraints = cfg.to_leg_constraints()?;
        let dust_qty = constraints
            .primary_step_size
            .min(constraints.hedge_step_size)
            * Decimal::new(5, 1);
        let core = BasisCoreEngine::new(core_cfg, constraints)?;
        let daily_loss = DailyLossGuard::open(
            None,
            cfg.daily_loss_limit_pct,
            initial_equity_usd,
            today_utc_day,
        )?;
        Ok(Self {
            cfg,
            audit,
            core,
            daily_loss,
            journal,
            primary,
            hedge,
            dust_qty,
            seq_counter: 0,
            halted: false,
            entry_cooldown_until_ms: 0,
            last_mid_px: 0.0,
            metrics: PairBasisMetrics::default(),
        })
    }

    pub fn config(&self) -> &PairBasisConfig {
        &self.cfg
    }

    pub fn audit(&self) -> &PairCapabilityAudit {
        &self.audit
    }

    pub fn resolved_first_leg(&self) -> LegRole {
        self.cfg
            .first_leg_override
            .unwrap_or(self.audit.recommended_first_leg)
    }

    pub fn metrics(&self) -> &PairBasisMetrics {
        &self.metrics
    }

    pub fn is_halted(&self) -> bool {
        self.halted
    }

    pub fn primary_port(&self) -> &P {
        &self.primary
    }

    pub fn hedge_port(&self) -> &H {
        &self.hedge
    }

    pub fn core(&self) -> &BasisCoreEngine {
        &self.core
    }

    /// Current gross open notional (USD) on this pair estimated at the latest observed hedge mid.
    pub fn open_notional_usd(&self) -> f64 {
        let max_qty = self
            .core
            .inv_primary()
            .abs()
            .max(self.core.inv_hedge().abs())
            .to_f64()
            .unwrap_or(0.0);
        if max_qty > 0.0 && self.last_mid_px.is_finite() && self.last_mid_px > 0.0 {
            max_qty * self.last_mid_px
        } else {
            0.0
        }
    }

    pub async fn reconcile_from_venues(
        &mut self,
        now_ms: u64,
    ) -> Result<(VenueAccountState, VenueAccountState)> {
        let (p_res, h_res) = tokio::join!(
            self.primary.fetch_account(now_ms),
            self.hedge.fetch_account(now_ms)
        );
        let p_acct = p_res.context("failed to query primary venue account")?;
        let h_acct = h_res.context("failed to query hedge venue account")?;
        ensure!(
            p_acct.is_authoritative && h_acct.is_authoritative,
            "cannot reconcile from non-authoritative account state"
        );
        if p_acct.open_orders_count != 0 || h_acct.open_orders_count != 0 {
            self.halted = true;
            bail!(
                "unexpected open orders during IOC reconciliation: primary={}, hedge={}",
                p_acct.open_orders_count,
                h_acct.open_orders_count
            );
        }
        self.core
            .reconcile_positions(p_acct.position_qty, h_acct.position_qty, 0, 0, now_ms);
        let total_eq = p_acct.equity_usd + h_acct.equity_usd;
        if let Err(err) = self.daily_loss.check(total_eq, utc_day_from_ms(now_ms)) {
            self.halted = true;
            return Err(err);
        }
        Ok((p_acct, h_acct))
    }

    fn next_client_id(&mut self, leg: LegRole) -> String {
        self.seq_counter = self.seq_counter.saturating_add(1);
        let epoch = self
            .journal
            .as_ref()
            .map(ExecutionJournal::session_epoch)
            .unwrap_or(1);
        format!("pb-{epoch:04x}-{}-{:08x}", leg.as_str(), self.seq_counter)
    }

    fn journal_pending(&mut self, leg: LegRole, req: &VenueOrderReq, now_ms: u64) -> Result<()> {
        let Some(journal) = &mut self.journal else {
            return Ok(());
        };
        let venue = match leg {
            LegRole::Primary => self.cfg.primary.venue.as_str(),
            LegRole::Hedge => self.cfg.hedge.venue.as_str(),
        };
        let kind = if req.reduce_only {
            "reduce_only"
        } else {
            "basis"
        };
        journal.append(&ExecutionJournalRecord::IntentPendingCreate {
            client_id: req.client_order_id.clone(),
            venue: venue.to_owned(),
            market_id: 0,
            side: if req.is_buy { "buy" } else { "sell" }.to_owned(),
            qty: req.qty.to_string(),
            price: req.limit_price.to_string(),
            journal_ns: JournalNs(now_ms.saturating_mul(1_000_000)),
            kind: Some(kind.to_owned()),
        })
    }

    pub(super) fn journal_terminal(
        &mut self,
        result: &VenueOrderResult,
        now_ms: u64,
    ) -> Result<()> {
        let Some(journal) = &mut self.journal else {
            return Ok(());
        };
        let status = match result.status {
            VenueOrderStatus::Filled => "filled",
            VenueOrderStatus::PartialFill => "partial_fill",
            VenueOrderStatus::Rejected => "rejected",
            VenueOrderStatus::Resting | VenueOrderStatus::UncertainTimeout => return Ok(()),
        };
        journal.append(&ExecutionJournalRecord::IntentTerminal {
            client_id: result.client_order_id.clone(),
            order_id: result.exchange_order_id.clone(),
            status: status.to_owned(),
            filled_qty: result.filled_qty.to_string(),
            avg_price: result.avg_fill_price.map(|p| p.to_string()),
            journal_ns: JournalNs(now_ms.saturating_mul(1_000_000)),
            positions: None,
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn dispatch_leg(
        &mut self,
        leg: LegRole,
        is_buy: bool,
        qty: Decimal,
        limit_price: Decimal,
        tif: OrderTimeInForce,
        reduce_only: bool,
        now_ms: u64,
    ) -> Result<VenueOrderResult> {
        let client_order_id = self.next_client_id(leg);
        let req = VenueOrderReq {
            client_order_id,
            is_buy,
            qty,
            limit_price,
            tif,
            reduce_only,
        };
        // Journal-before-wire: refuse dispatch if durable write fails.
        self.journal_pending(leg, &req, now_ms)?;
        let res = match leg {
            LegRole::Primary => self.primary.submit_order(&req).await?,
            LegRole::Hedge => self.hedge.submit_order(&req).await?,
        };
        if !matches!(
            res.status,
            VenueOrderStatus::UncertainTimeout | VenueOrderStatus::Resting
        ) {
            self.journal_terminal(&res, now_ms)?;
        }
        Ok(res)
    }

    /// Execute one decision tick using fresh books from both exchange-agnostic ports.
    pub async fn step(
        &mut self,
        now_ms: u64,
        fx_quote: Option<FxQuote>,
        regime: SessionRegime,
    ) -> Result<PairStepOutcome> {
        self.step_with_entry_gate(now_ms, fx_quote, regime, true)
            .await
    }

    /// Execute one decision tick while optionally blocking new entries (e.g. shared portfolio
    /// notional cap) without leaking `in_flight` or impeding exits/emergency reduces.
    pub async fn step_with_entry_gate(
        &mut self,
        now_ms: u64,
        fx_quote: Option<FxQuote>,
        regime: SessionRegime,
        allow_new_entry: bool,
    ) -> Result<PairStepOutcome> {
        self.metrics.ticks += 1;
        if self.halted {
            return Ok(PairStepOutcome::HaltedRisk {
                reason: "coordinator_halted".to_owned(),
            });
        }

        let (p_book_res, h_book_res) = tokio::join!(
            self.primary.fetch_book(now_ms),
            self.hedge.fetch_book(now_ms)
        );
        let raw_primary = match p_book_res {
            Ok(book) => book,
            Err(err) => {
                self.metrics.book_errors += 1;
                return Ok(PairStepOutcome::Hold {
                    reason: format!("primary_book_error:{err}"),
                });
            }
        };
        let hedge_book = match h_book_res {
            Ok(book) => book,
            Err(err) => {
                self.metrics.book_errors += 1;
                return Ok(PairStepOutcome::Hold {
                    reason: format!("hedge_book_error:{err}"),
                });
            }
        };

        let (primary_price_scale, fx_entry_blocked_reason) = self.cfg.resolve_fx_scale(
            self.audit.requires_cross_stablecoin_peg,
            fx_quote,
            now_ms,
        )?;
        let eval_primary = if primary_price_scale == Decimal::ONE {
            raw_primary.clone()
        } else {
            scale_book_prices(&raw_primary, primary_price_scale)?
        };

        if let (Some(p_bid), Some(p_ask), Some(h_bid), Some(h_ask)) = (
            eval_primary.bid_px.to_f64(),
            eval_primary.ask_px.to_f64(),
            hedge_book.bid_px.to_f64(),
            hedge_book.ask_px.to_f64(),
        ) && p_ask > 0.0
            && h_ask > 0.0
        {
            let first_valid_book = self.last_mid_px <= 0.0;
            self.last_mid_px = 0.5 * (h_bid + h_ask);
            let long_p_short_h = ((h_bid - p_ask) / p_ask) * 10_000.0;
            let short_p_long_h = ((p_bid - h_ask) / h_ask) * 10_000.0;
            if first_valid_book || long_p_short_h > self.metrics.best_long_primary_edge_bp {
                self.metrics.best_long_primary_edge_bp = long_p_short_h;
            }
            if first_valid_book || short_p_long_h > self.metrics.best_short_primary_edge_bp {
                self.metrics.best_short_primary_edge_bp = short_p_long_h;
            }
        }

        let action = self.core.on_books(BasisCoreBooksInput {
            now_ms,
            primary: &eval_primary,
            hedge: &hedge_book,
            daily_loss: &self.daily_loss,
            primary_lease_ok: true,
            reference_oracle_px: None,
            regime,
        });

        match action {
            BasisCoreAction::Hold { reason } => Ok(PairStepOutcome::Hold {
                reason: reason.to_owned(),
            }),
            BasisCoreAction::HaltAndFlatten { reason, .. } => {
                self.halted = true;
                Ok(PairStepOutcome::HaltedRisk { reason })
            }
            BasisCoreAction::EmergencyReducePrimary {
                is_buy,
                qty,
                limit_price,
                ..
            } => {
                self.execute_single_reduce(
                    LegRole::Primary,
                    is_buy,
                    qty,
                    limit_price / primary_price_scale,
                    raw_primary.receipt_ms,
                    hedge_book.receipt_ms,
                    now_ms,
                )
                .await
            }
            BasisCoreAction::EmergencyReduceHedge {
                is_buy,
                qty,
                limit_price,
                ..
            } => {
                self.execute_single_reduce(
                    LegRole::Hedge,
                    is_buy,
                    qty,
                    limit_price,
                    raw_primary.receipt_ms,
                    hedge_book.receipt_ms,
                    now_ms,
                )
                .await
            }
            BasisCoreAction::EnterPairIoc {
                direction_primary_buy,
                qty,
                primary_limit_px,
                hedge_limit_px,
                raw_edge_bp,
                req_edge_bp,
                ..
            } => {
                if !allow_new_entry {
                    self.clear_in_flight_no_fill(now_ms);
                    return Ok(PairStepOutcome::Hold {
                        reason: "portfolio_notional_cap".to_owned(),
                    });
                }
                if now_ms < self.entry_cooldown_until_ms {
                    self.clear_in_flight_no_fill(now_ms);
                    self.metrics.cooldown_blocks += 1;
                    return Ok(PairStepOutcome::Hold {
                        reason: "orphan_unwind_cooldown".to_owned(),
                    });
                }
                if let Some(block) = fx_entry_blocked_reason {
                    self.clear_in_flight_no_fill(now_ms);
                    self.metrics.fx_blocks += 1;
                    return Ok(PairStepOutcome::Hold { reason: block });
                }
                self.metrics.signals_enter += 1;
                if self.cfg.dry_run {
                    self.clear_in_flight_no_fill(now_ms);
                    return Ok(PairStepOutcome::ShadowSignal {
                        action_kind: "enter_pair_ioc",
                        raw_edge_bp: Some(raw_edge_bp),
                        req_edge_bp: Some(req_edge_bp),
                        qty: Some(qty),
                    });
                }
                let out = self
                    .execute_paired_order(
                        "enter",
                        direction_primary_buy,
                        qty,
                        primary_limit_px / primary_price_scale,
                        hedge_limit_px,
                        false,
                        false,
                        primary_price_scale,
                        &raw_primary,
                        &eval_primary,
                        &hedge_book,
                        now_ms,
                    )
                    .await?;
                if matches!(out, PairStepOutcome::PairedExecuted { .. }) {
                    self.metrics.executed_entries += 1;
                }
                Ok(out)
            }
            BasisCoreAction::ExitPairIoc {
                direction_primary_buy,
                qty,
                primary_limit_px,
                hedge_limit_px,
                timed_out,
            } => {
                self.metrics.signals_exit += 1;
                if self.cfg.dry_run {
                    self.clear_in_flight_no_fill(now_ms);
                    return Ok(PairStepOutcome::ShadowSignal {
                        action_kind: "exit_pair_ioc",
                        raw_edge_bp: None,
                        req_edge_bp: None,
                        qty: Some(qty),
                    });
                }
                let out = self
                    .execute_paired_order(
                        "exit",
                        direction_primary_buy,
                        qty,
                        primary_limit_px / primary_price_scale,
                        hedge_limit_px,
                        true,
                        timed_out,
                        primary_price_scale,
                        &raw_primary,
                        &eval_primary,
                        &hedge_book,
                        now_ms,
                    )
                    .await?;
                if matches!(out, PairStepOutcome::PairedExecuted { .. }) {
                    self.metrics.executed_exits += 1;
                }
                Ok(out)
            }
        }
    }

    fn clear_in_flight_no_fill(&mut self, now_ms: u64) {
        self.core
            .reconcile_positions(self.core.inv_primary(), self.core.inv_hedge(), 0, 0, now_ms);
    }

    #[allow(clippy::too_many_arguments)]
    async fn execute_single_reduce(
        &mut self,
        leg: LegRole,
        is_buy: bool,
        qty: Decimal,
        limit_price: Decimal,
        primary_rx_ms: u64,
        hedge_rx_ms: u64,
        now_ms: u64,
    ) -> Result<PairStepOutcome> {
        if self.cfg.dry_run {
            self.clear_in_flight_no_fill(now_ms);
            return Ok(PairStepOutcome::ShadowSignal {
                action_kind: match leg {
                    LegRole::Primary => "emergency_reduce_primary",
                    LegRole::Hedge => "emergency_reduce_hedge",
                },
                raw_edge_bp: None,
                req_edge_bp: None,
                qty: Some(qty),
            });
        }
        let res = self
            .dispatch_leg(
                leg,
                is_buy,
                qty,
                limit_price,
                OrderTimeInForce::Ioc,
                true,
                now_ms,
            )
            .await?;
        if res.status == VenueOrderStatus::UncertainTimeout {
            self.halted = true;
            self.metrics.uncertain_halts += 1;
            return Ok(PairStepOutcome::HaltedUncertain {
                client_order_id: res.client_order_id,
                leg,
                reason: res.reason.unwrap_or_else(|| "uncertain_timeout".to_owned()),
            });
        }
        let delta = if is_buy {
            res.filled_qty
        } else {
            -res.filled_qty
        };
        let (p_inv, h_inv) = match leg {
            LegRole::Primary => (self.core.inv_primary() + delta, self.core.inv_hedge()),
            LegRole::Hedge => (self.core.inv_primary(), self.core.inv_hedge() + delta),
        };
        self.core
            .reconcile_positions(p_inv, h_inv, primary_rx_ms, hedge_rx_ms, now_ms);
        Ok(PairStepOutcome::SingleLegReduced {
            leg,
            filled: res.filled_qty,
        })
    }

    #[allow(clippy::too_many_arguments)]
    async fn execute_paired_order(
        &mut self,
        kind: &'static str,
        direction_primary_buy: bool,
        qty: Decimal,
        primary_native_limit: Decimal,
        hedge_native_limit: Decimal,
        reduce_only: bool,
        timed_out: bool,
        primary_price_scale: Decimal,
        primary_book: &NormalizedLegBook,
        eval_primary: &NormalizedLegBook,
        hedge_book: &NormalizedLegBook,
        now_ms: u64,
    ) -> Result<PairStepOutcome> {
        let first_leg = self.resolved_first_leg();
        let second_leg = first_leg.other();
        let (primary_limit_px, hedge_limit_px) = self.cfg.bound_pair_limits(PairLimitContext {
            first_leg,
            direction_primary_buy,
            reduce_only,
            timed_out,
            eval_primary,
            hedge_book,
            primary_price_scale,
            primary_native_limit,
            hedge_native_limit,
        });
        let (first_buy, first_px, second_buy, second_px, second_step, first_book, second_book) =
            match first_leg {
                LegRole::Primary => (
                    direction_primary_buy,
                    primary_limit_px,
                    !direction_primary_buy,
                    hedge_limit_px,
                    self.cfg.hedge.step_size,
                    primary_book,
                    hedge_book,
                ),
                LegRole::Hedge => (
                    !direction_primary_buy,
                    hedge_limit_px,
                    direction_primary_buy,
                    primary_limit_px,
                    self.cfg.primary.step_size,
                    hedge_book,
                    primary_book,
                ),
            };
        let passive_eligible = reduce_only && !timed_out && self.cfg.passive_exit_wait_ms > 0;
        let use_passive_first_leg = shutdown::should_use_passive_leg1_exit(
            &self.cfg,
            first_leg,
            first_buy,
            reduce_only,
            timed_out,
            eval_primary,
            hedge_book,
        );
        if passive_eligible && !use_passive_first_leg {
            self.metrics.passive_exit_ioc_bypasses += 1;
        }

        let exec_started = std::time::Instant::now();
        let leg1 = if use_passive_first_leg {
            self.dispatch_passive_leg1_exit(
                first_leg,
                first_buy,
                qty,
                reduce_only,
                first_book,
                second_book,
                primary_price_scale,
                now_ms,
            )
            .await?
        } else {
            self.dispatch_leg(
                first_leg,
                first_buy,
                qty,
                first_px,
                OrderTimeInForce::Ioc,
                reduce_only,
                now_ms,
            )
            .await?
        };
        let post_leg1_ms = now_ms
            .saturating_add(u64::try_from(exec_started.elapsed().as_millis()).unwrap_or(u64::MAX));
        if leg1.status == VenueOrderStatus::UncertainTimeout {
            self.halted = true;
            self.metrics.uncertain_halts += 1;
            return Ok(PairStepOutcome::HaltedUncertain {
                client_order_id: leg1.client_order_id,
                leg: first_leg,
                reason: leg1.reason.unwrap_or_else(|| "leg1_uncertain".to_owned()),
            });
        }
        if leg1.filled_qty <= Decimal::ZERO {
            self.clear_in_flight_no_fill(post_leg1_ms);
            return Ok(PairStepOutcome::Hold {
                reason: format!("leg1_{}_zero_fill", first_leg.as_str()),
            });
        }

        let hedge_qty = quantize_step_qty(leg1.filled_qty, second_step).unwrap_or(Decimal::ZERO);
        let mut second_filled = Decimal::ZERO;
        let mut second_avg_px = None;
        if hedge_qty > Decimal::ZERO {
            let leg2 = self
                .dispatch_leg(
                    second_leg,
                    second_buy,
                    hedge_qty,
                    second_px,
                    OrderTimeInForce::Ioc,
                    reduce_only,
                    post_leg1_ms,
                )
                .await?;
            if leg2.status == VenueOrderStatus::UncertainTimeout {
                self.halted = true;
                self.metrics.uncertain_halts += 1;
                return Ok(PairStepOutcome::HaltedUncertain {
                    client_order_id: leg2.client_order_id,
                    leg: second_leg,
                    reason: leg2.reason.unwrap_or_else(|| "leg2_uncertain".to_owned()),
                });
            }
            second_filled = leg2.filled_qty;
            second_avg_px = leg2.avg_fill_price;
        }

        let mut residual = (leg1.filled_qty - second_filled).max(Decimal::ZERO);
        let mut orphan_unwound = Decimal::ZERO;
        if residual > self.dust_qty {
            let unwind_ms = now_ms.saturating_add(
                u64::try_from(exec_started.elapsed().as_millis()).unwrap_or(u64::MAX),
            );
            let live_first_book = self
                .fetch_fresh_leg_book_for_unwind(first_leg, unwind_ms)
                .await;
            let unwind_book = live_first_book.as_ref().unwrap_or(first_book);
            let unwind_px = protective_unwind_price(
                unwind_book,
                !first_buy,
                self.cfg.orphan_unwind_slippage_bps,
            )?;
            let unwind = self
                .dispatch_leg(
                    first_leg,
                    !first_buy,
                    residual,
                    unwind_px,
                    OrderTimeInForce::Ioc,
                    true,
                    unwind_ms,
                )
                .await?;
            if unwind.status == VenueOrderStatus::UncertainTimeout {
                self.halted = true;
                self.metrics.uncertain_halts += 1;
                return Ok(PairStepOutcome::HaltedUncertain {
                    client_order_id: unwind.client_order_id,
                    leg: first_leg,
                    reason: unwind
                        .reason
                        .unwrap_or_else(|| "unwind_uncertain".to_owned()),
                });
            }
            orphan_unwound = unwind.filled_qty;
            residual = (residual - orphan_unwound).max(Decimal::ZERO);
            self.metrics.orphan_unwinds += 1;
            if !reduce_only && self.cfg.orphan_unwind_cooldown_ms > 0 {
                self.entry_cooldown_until_ms = self
                    .entry_cooldown_until_ms
                    .max(unwind_ms.saturating_add(self.cfg.orphan_unwind_cooldown_ms));
            }
        }

        let exec_ms = u64::try_from(exec_started.elapsed().as_millis()).unwrap_or(u64::MAX);
        let done_ms = now_ms.saturating_add(exec_ms);
        let realized_edge_bps = shutdown::compute_realized_pair_edge_bps(
            first_leg,
            first_buy,
            leg1.avg_fill_price,
            second_avg_px,
            primary_price_scale,
        );
        let net_first = leg1.filled_qty - orphan_unwound;
        let first_signed = if first_buy { net_first } else { -net_first };
        let second_signed = if second_buy {
            second_filled
        } else {
            -second_filled
        };
        let (dp, dh) = match first_leg {
            LegRole::Primary => (first_signed, second_signed),
            LegRole::Hedge => (second_signed, first_signed),
        };
        self.core.reconcile_positions(
            self.core.inv_primary() + dp,
            self.core.inv_hedge() + dh,
            primary_book.receipt_ms,
            hedge_book.receipt_ms,
            done_ms,
        );

        Ok(PairStepOutcome::PairedExecuted {
            kind,
            first_leg,
            first_filled: leg1.filled_qty,
            second_filled,
            orphan_unwound,
            residual,
            first_avg_px: leg1.avg_fill_price,
            second_avg_px,
            realized_edge_bps,
            exec_ms,
        })
    }
}
