//! Execution & fail-closed shutdown coordinator for [`super::PairBasisConfig`].

use super::{FxQuote, PairBasisConfig, PairBasisMetrics, PairStepOutcome};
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

fn scale_book_prices(book: &NormalizedLegBook, mult: Decimal) -> Result<NormalizedLegBook> {
    ensure!(mult > Decimal::ZERO, "FX scale factor must be positive");
    let scale_levels = |levels: &[(Decimal, Decimal)]| -> Vec<(Decimal, Decimal)> {
        levels.iter().map(|&(px, sz)| (px * mult, sz)).collect()
    };
    Ok(NormalizedLegBook {
        source_ms: book.source_ms,
        receipt_ms: book.receipt_ms,
        bid_px: book.bid_px * mult,
        bid_sz: book.bid_sz,
        ask_px: book.ask_px * mult,
        ask_sz: book.ask_sz,
        bids: scale_levels(&book.bids),
        asks: scale_levels(&book.asks),
    })
}

fn protective_unwind_price(
    book: &NormalizedLegBook,
    is_buy: bool,
    slip_bps: f64,
) -> Result<Decimal> {
    let touch = if is_buy { book.ask_px } else { book.bid_px };
    let slip = Decimal::from_f64_retain(slip_bps / 10_000.0).context("invalid unwind slippage")?;
    let mult = if is_buy {
        Decimal::ONE + slip
    } else {
        Decimal::ONE - slip
    };
    let px = touch * mult;
    ensure!(px > Decimal::ZERO, "computed unwind price must be positive");
    Ok(px)
}

/// Exchange-agnostic paired-venue basis coordinator.
pub struct PairBasisCoordinator<P: VenuePort, H: VenuePort> {
    cfg: PairBasisConfig,
    audit: PairCapabilityAudit,
    core: BasisCoreEngine,
    daily_loss: DailyLossGuard,
    journal: Option<ExecutionJournal>,
    primary: P,
    hedge: H,
    dust_qty: Decimal,
    seq_counter: u64,
    halted: bool,
    last_mid_px: f64,
    metrics: PairBasisMetrics,
}

impl<P: VenuePort, H: VenuePort> PairBasisCoordinator<P, H> {
    pub fn new(
        cfg: PairBasisConfig,
        primary: P,
        hedge: H,
        initial_equity_usd: f64,
        today_utc_day: i32,
        journal: Option<ExecutionJournal>,
    ) -> Result<Self> {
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
        journal.append(&ExecutionJournalRecord::IntentPendingCreate {
            client_id: req.client_order_id.clone(),
            venue: venue.to_owned(),
            market_id: 0,
            side: if req.is_buy { "buy" } else { "sell" }.to_owned(),
            qty: req.qty.to_string(),
            price: req.limit_price.to_string(),
            journal_ns: JournalNs(now_ms.saturating_mul(1_000_000)),
            kind: Some(
                if req.reduce_only {
                    "reduce_only"
                } else {
                    "basis"
                }
                .to_owned(),
            ),
        })
    }

    fn journal_terminal(&mut self, result: &VenueOrderResult, now_ms: u64) -> Result<()> {
        let Some(journal) = &mut self.journal else {
            return Ok(());
        };
        let status = match result.status {
            VenueOrderStatus::Filled => "filled",
            VenueOrderStatus::PartialFill => "partial_fill",
            VenueOrderStatus::Rejected => "rejected",
            VenueOrderStatus::UncertainTimeout => return Ok(()),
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

    async fn dispatch_leg(
        &mut self,
        leg: LegRole,
        is_buy: bool,
        qty: Decimal,
        limit_price: Decimal,
        reduce_only: bool,
        now_ms: u64,
    ) -> Result<VenueOrderResult> {
        let client_order_id = self.next_client_id(leg);
        let req = VenueOrderReq {
            client_order_id,
            is_buy,
            qty,
            limit_price,
            tif: OrderTimeInForce::Ioc,
            reduce_only,
        };
        // Journal-before-wire: refuse dispatch if durable write fails.
        self.journal_pending(leg, &req, now_ms)?;
        let res = match leg {
            LegRole::Primary => self.primary.submit_order(&req).await?,
            LegRole::Hedge => self.hedge.submit_order(&req).await?,
        };
        if res.status != VenueOrderStatus::UncertainTimeout {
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

        let mut fx_entry_blocked_reason: Option<String> = None;
        let mut primary_price_scale = Decimal::ONE;
        let eval_primary = if self.audit.requires_cross_stablecoin_peg {
            match fx_quote {
                None => {
                    fx_entry_blocked_reason = Some("missing_cross_stablecoin_fx_quote".to_owned());
                    raw_primary.clone()
                }
                Some(fx) => {
                    let age_ms = now_ms.saturating_sub(fx.observed_at_ms);
                    if fx.observed_at_ms > now_ms {
                        fx_entry_blocked_reason = Some("future_cross_stablecoin_fx".to_owned());
                        raw_primary.clone()
                    } else if age_ms > self.cfg.cross_stablecoin_max_fx_age_ms {
                        fx_entry_blocked_reason =
                            Some(format!("stale_cross_stablecoin_fx:{age_ms}ms"));
                        raw_primary.clone()
                    } else if fx.max_depeg_bps() > self.cfg.cross_stablecoin_max_depeg_bps {
                        fx_entry_blocked_reason = Some(format!(
                            "cross_stablecoin_depeg:{:.2}bp",
                            fx.max_depeg_bps()
                        ));
                        raw_primary.clone()
                    } else if let Some(ratio) = fx.ratio_primary_to_hedge() {
                        primary_price_scale =
                            Decimal::from_f64_retain(ratio).context("invalid FX scale factor")?;
                        scale_book_prices(&raw_primary, primary_price_scale)?
                    } else {
                        fx_entry_blocked_reason = Some("invalid_cross_stablecoin_fx".to_owned());
                        raw_primary.clone()
                    }
                }
            }
        } else {
            raw_primary.clone()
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
                    .execute_paired_ioc(
                        "enter",
                        direction_primary_buy,
                        qty,
                        primary_limit_px / primary_price_scale,
                        hedge_limit_px,
                        false,
                        &raw_primary,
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
                ..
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
                    .execute_paired_ioc(
                        "exit",
                        direction_primary_buy,
                        qty,
                        primary_limit_px / primary_price_scale,
                        hedge_limit_px,
                        true,
                        &raw_primary,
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
            .dispatch_leg(leg, is_buy, qty, limit_price, true, now_ms)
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
    async fn execute_paired_ioc(
        &mut self,
        kind: &'static str,
        direction_primary_buy: bool,
        qty: Decimal,
        primary_limit_px: Decimal,
        hedge_limit_px: Decimal,
        reduce_only: bool,
        primary_book: &NormalizedLegBook,
        hedge_book: &NormalizedLegBook,
        now_ms: u64,
    ) -> Result<PairStepOutcome> {
        let first_leg = self.resolved_first_leg();
        let second_leg = first_leg.other();
        let (first_buy, first_px, second_buy, second_px, second_step, first_book) = match first_leg
        {
            LegRole::Primary => (
                direction_primary_buy,
                primary_limit_px,
                !direction_primary_buy,
                hedge_limit_px,
                self.cfg.hedge.step_size,
                primary_book,
            ),
            LegRole::Hedge => (
                !direction_primary_buy,
                hedge_limit_px,
                direction_primary_buy,
                primary_limit_px,
                self.cfg.primary.step_size,
                hedge_book,
            ),
        };

        let leg1 = self
            .dispatch_leg(first_leg, first_buy, qty, first_px, reduce_only, now_ms)
            .await?;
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
            self.clear_in_flight_no_fill(now_ms);
            return Ok(PairStepOutcome::Hold {
                reason: format!("leg1_{}_zero_fill", first_leg.as_str()),
            });
        }

        let hedge_qty = quantize_step_qty(leg1.filled_qty, second_step).unwrap_or(Decimal::ZERO);
        let mut second_filled = Decimal::ZERO;
        if hedge_qty > Decimal::ZERO {
            let leg2 = self
                .dispatch_leg(
                    second_leg,
                    second_buy,
                    hedge_qty,
                    second_px,
                    reduce_only,
                    now_ms,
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
        }

        let mut residual = (leg1.filled_qty - second_filled).max(Decimal::ZERO);
        let mut orphan_unwound = Decimal::ZERO;
        if residual > self.dust_qty {
            let unwind_px = protective_unwind_price(
                first_book,
                !first_buy,
                self.cfg.orphan_unwind_slippage_bps,
            )?;
            let unwind = self
                .dispatch_leg(first_leg, !first_buy, residual, unwind_px, true, now_ms)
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
        }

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
            now_ms,
        );

        Ok(PairStepOutcome::PairedExecuted {
            kind,
            first_leg,
            first_filled: leg1.filled_qty,
            second_filled,
            orphan_unwound,
            residual,
        })
    }

    /// Strict fail-closed shutdown verification across ANY two venues.
    ///
    /// Never reuses cached zero state: requires FRESH authoritative account queries from BOTH
    /// venues proving zero open orders, zero position, and zero unresolved journal intents.
    pub async fn verify_clean_shutdown(&mut self, now_ms: u64) -> Result<()> {
        // In dry-run mode zero live orders are ever placed, so skip write-side cancel_all
        // (allowing read-only credentials) while STILL enforcing fresh authoritative account checks.
        let (c1, c2) = if self.cfg.dry_run {
            (Ok(0), Ok(0))
        } else {
            tokio::join!(self.primary.cancel_all(), self.hedge.cancel_all())
        };
        let (a1, a2) = tokio::join!(
            self.primary.fetch_account(now_ms),
            self.hedge.fetch_account(now_ms)
        );

        let mut failures: Vec<String> = Vec::new();
        if let Err(err) = c1 {
            failures.push(format!("primary_cancel_failed:{err}"));
        }
        if let Err(err) = c2 {
            failures.push(format!("hedge_cancel_failed:{err}"));
        }
        for (label, acct_res) in [("primary", a1), ("hedge", a2)] {
            match acct_res {
                Err(err) => failures.push(format!("{label}_account_query_failed:{err}")),
                Ok(st) => {
                    if !st.is_authoritative {
                        failures.push(format!("{label}_account_non_authoritative"));
                    }
                    if st.open_orders_count > 0 {
                        failures.push(format!("{label}_open_orders:{}", st.open_orders_count));
                    }
                    if st.position_qty.abs() > self.dust_qty {
                        failures.push(format!("{label}_residual_position:{}", st.position_qty));
                    }
                }
            }
        }
        let unresolved = self
            .journal
            .as_ref()
            .map(ExecutionJournal::unresolved_count)
            .unwrap_or(0);
        if unresolved > 0 {
            failures.push(format!("unresolved_journal_intents:{unresolved}"));
        }

        let journal_ns = JournalNs(now_ms.saturating_mul(1_000_000));
        if !failures.is_empty() {
            let reason = failures.join("; ");
            if let Some(journal) = &mut self.journal {
                let epoch = journal.session_epoch();
                let _ = journal.append(&ExecutionJournalRecord::ShutdownUnverified {
                    session_epoch: epoch,
                    reason: reason.clone(),
                    unresolved_count: unresolved,
                    journal_ns,
                    positions: None,
                });
            }
            bail!("shutdown_unverified: {reason}");
        }

        if let Some(journal) = &mut self.journal {
            let epoch = journal.session_epoch();
            journal.append(&ExecutionJournalRecord::CleanShutdown {
                session_epoch: epoch,
                journal_ns,
            })?;
        }
        Ok(())
    }
}
