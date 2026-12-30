use super::*;
use crate::strategy::track02_allocator::{DepthLevel, passive_leg1_net_edge_bps};

impl EntropyLighterConfig {
    pub(crate) fn passive_order_wait(
        &self,
        leg: SequentialLeg,
        intent: ExecutionIntentKind,
        tif: OmsTimeInForce,
    ) -> Option<std::time::Duration> {
        (tif == OmsTimeInForce::Alo).then(|| {
            let ms =
                self.track02_extensions
                    .map_or(0, |ext| match (leg == self.first_leg, intent) {
                        (true, ExecutionIntentKind::RiskIncreasingEntry) => {
                            ext.leg1_passive_wait_ms
                        }
                        (true, ExecutionIntentKind::ReduceOnlyExit) => {
                            ext.leg1_passive_exit_wait_ms
                        }
                        _ => ext.hybrid_max_passive_wait_ms,
                    });
            std::time::Duration::from_millis(ms)
        })
    }

    pub(crate) fn passive_leg1_roundtrip_fee_bps(&self) -> f64 {
        let p_entry = if self
            .track02_extensions
            .is_some_and(|ext| ext.leg1_passive_wait_ms > 0)
        {
            self.entropy_maker_fee_bps
                .unwrap_or(self.entropy_entry_fee_bps)
        } else {
            self.entropy_entry_fee_bps
        };
        let p_exit = if self.track02_extensions.is_some_and(|e| {
            e.leg1_passive_exit_wait_ms > 0 && e.leg1_early_passive_exit_bp.is_none()
        }) {
            self.entropy_maker_fee_bps
                .unwrap_or(self.entropy_exit_fee_bps)
        } else {
            self.entropy_exit_fee_bps
        };
        p_entry + p_exit + self.lighter_entry_fee_bps + self.lighter_exit_fee_bps
    }
}

/// Portfolio-level entry admission predicate: `(candidate_usd, raw_edge_bp, req_edge_bp, vwap_raw_bp)`.
pub(crate) type PortfolioEntryAllowFn<'a> = &'a (dyn Fn(f64, f64, f64, Option<f64>) -> bool + 'a);

/// Optional portfolio-level admission and shared-budget gate evaluated before Leg 1 dispatch.
#[derive(Clone, Copy)]
pub(crate) struct SequentialEntryGate<'a> {
    pub(crate) external_budget_ok: bool,
    pub(crate) portfolio_entry_allow: Option<PortfolioEntryAllowFn<'a>>,
}

impl Default for SequentialEntryGate<'_> {
    fn default() -> Self {
        Self {
            external_budget_ok: true,
            portfolio_entry_allow: None,
        }
    }
}

impl SequentialBasisEngine {
    pub(super) fn prepare_sequential_leg1_with_gate(
        &mut self,
        plan: SequentialLeg1Plan<'_>,
        raw_edge_bp: f64,
        req_edge_bp: f64,
        gate: SequentialEntryGate<'_>,
    ) -> SequentialAction {
        let SequentialLeg1Plan {
            now_ms,
            mono_ns,
            entropy_book,
            lighter_book,
            daily_loss,
            is_entry,
            is_exit,
            allow_passive_exit,
            direction_entropy_buy,
            qty,
            entropy_limit_px,
            lighter_limit_px,
            expected_edge_bps,
        } = plan;
        let _ = is_exit;
        let first_leg = self.config.first_leg;
        let first_leg_is_buy = match first_leg {
            SequentialLeg::Entropy => direction_entropy_buy,
            SequentialLeg::Lighter => !direction_entropy_buy,
        };
        let (raw_leg1_px, raw_leg2_px) = match first_leg {
            SequentialLeg::Entropy => (entropy_limit_px, lighter_limit_px),
            SequentialLeg::Lighter => (lighter_limit_px, entropy_limit_px),
        };
        let passive_exit = is_exit
            && allow_passive_exit
            && self
                .config
                .track02_extensions
                .is_some_and(|e| e.leg1_passive_exit_wait_ms > 0);
        let is_early_passive = is_exit
            && allow_passive_exit
            && self.config.track02_extensions.is_some_and(|e| {
                e.leg1_early_passive_exit_bp.is_some() && e.leg1_passive_exit_wait_ms > 0
            });
        if passive_exit && !is_early_passive && now_ms < self.passive_exit_cooldown_until_ms {
            self.reconcile_core_idle_after_skip();
            return SequentialAction::Hold {
                reason: "passive_exit_cooldown",
            };
        }
        // Track 02 passive entry/exit: rest Leg 1 as ALO at the same-side touch instead of crossing.
        let time_in_force = if passive_exit
            || (is_entry
                && self
                    .config
                    .track02_extensions
                    .is_some_and(|e| e.leg1_passive_wait_ms > 0))
        {
            OmsTimeInForce::Alo
        } else {
            OmsTimeInForce::Ioc
        };
        let raw_leg1_px = if time_in_force.is_post_only() {
            let b1 = Self::book_for(first_leg, entropy_book, lighter_book);
            if first_leg_is_buy {
                b1.bid_px
            } else {
                b1.ask_px
            }
        } else {
            raw_leg1_px
        };
        let leg1_px = match self.quantize_leg_limit_price(first_leg, raw_leg1_px, first_leg_is_buy)
        {
            Ok(p) => p,
            Err(_) => {
                self.reconcile_core_idle_after_skip();
                return SequentialAction::Hold {
                    reason: "invalid_leg1_limit_px",
                };
            }
        };
        let leg2_px = match self.quantize_leg_limit_price(
            first_leg.other(),
            raw_leg2_px,
            !first_leg_is_buy,
        ) {
            Ok(p) => p,
            Err(_) => {
                self.reconcile_core_idle_after_skip();
                return SequentialAction::Hold {
                    reason: "invalid_leg2_limit_px",
                };
            }
        };

        let mut q = match self.constraints.quantize_shared(qty) {
            Ok(q) if q > Decimal::ZERO => q,
            _ => {
                self.reconcile_core_idle_after_skip();
                return SequentialAction::Hold {
                    reason: "qty_below_shared_step",
                };
            }
        };

        if is_entry
            && let Some(depth_cfg) = self.config.track02_extensions.and_then(|e| e.l2_depth_clip)
        {
            let to_dl = |lvls: &[(Decimal, Decimal)]| -> Vec<DepthLevel> {
                lvls.iter()
                    .filter_map(|(p, s)| {
                        Some(DepthLevel {
                            price: p.to_f64()?,
                            base_size: s.to_f64()?,
                        })
                    })
                    .collect()
            };
            let e_lvls = to_dl(if direction_entropy_buy {
                &entropy_book.asks
            } else {
                &entropy_book.bids
            });
            let l_lvls = to_dl(if !direction_entropy_buy {
                &lighter_book.asks
            } else {
                &lighter_book.bids
            });
            let ref_px = leg1_px.max(leg2_px).to_f64().unwrap_or(0.0);
            let desired_usd = q.to_f64().unwrap_or(0.0) * ref_px;
            let capped_usd = cap_paired_clip_notional(depth_cfg, desired_usd, &e_lvls, &l_lvls);
            if capped_usd + 1e-9 < desired_usd && ref_px > 0.0 {
                self.counters.track02_depth_clipped_entries += 1;
                let capped_dec =
                    Decimal::from_f64_retain(capped_usd / ref_px).unwrap_or(Decimal::ZERO);
                q = if capped_dec > Decimal::ZERO {
                    self.constraints
                        .quantize_shared(capped_dec)
                        .unwrap_or(Decimal::ZERO)
                } else {
                    Decimal::ZERO
                };
                if q <= Decimal::ZERO {
                    self.reconcile_core_idle_after_skip();
                    return SequentialAction::Hold {
                        reason: "l2_depth_clip_capped_zero",
                    };
                }
            }
        }

        if is_entry {
            if !self.check_residual_reserve_gate(
                q,
                leg1_px.max(leg2_px),
                entropy_book,
                lighter_book,
            ) {
                self.counters.residual_reserve_blocked_entries += 1;
                self.reconcile_core_idle_after_skip();
                return SequentialAction::Hold {
                    reason: "residual_reserve_cap_exceeded",
                };
            }

            if let Some(allow_fn) = gate.portfolio_entry_allow {
                let cand_px = leg1_px.max(leg2_px).to_f64().unwrap_or(0.0);
                let candidate_usd = q.to_f64().unwrap_or(f64::MAX) * cand_px;
                let vwap_raw = crate::strategy::basis_core::exit_sizing::l2::pair_crossing_vwap_edge_bps_checked(
                    entropy_book, lighter_book, direction_entropy_buy, entropy_limit_px, lighter_limit_px, q,
                );
                if !allow_fn(candidate_usd, raw_edge_bp, req_edge_bp, vwap_raw) {
                    self.reconcile_core_idle_after_skip();
                    return SequentialAction::Hold {
                        reason: "portfolio_notional_blocked",
                    };
                }
            }

            let e_mid = (entropy_book.bid_px + entropy_book.ask_px) * Decimal::new(5, 1);
            let l_mid = (lighter_book.bid_px + lighter_book.ask_px) * Decimal::new(5, 1);
            let cur_exp = self
                .inv_entropy
                .abs()
                .max(self.inv_lighter.abs())
                .to_f64()
                .unwrap_or(f64::MAX)
                * e_mid.max(l_mid).to_f64().unwrap_or(0.0);
            let add_exp =
                q.to_f64().unwrap_or(f64::MAX) * leg1_px.max(leg2_px).to_f64().unwrap_or(0.0);

            let partner_ok = self
                .admit_budget_for(
                    first_leg.other(),
                    now_ms,
                    OrderIntentClass::RiskIncreasingEntry,
                    LighterTxType::CreateOrder,
                )
                .is_allowed();
            let precheck_verdict = self.evaluate_risk_gate(
                ExecutionIntentKind::RiskIncreasingEntry,
                mono_ns,
                cur_exp + add_exp,
                daily_loss,
                gate.external_budget_ok && partner_ok,
            );
            let (_intent_id, client_id) = self.next_intent_and_client_id(first_leg);
            let oms_free = self.oms.get_by_client_id(&client_id).is_none();
            let budget_ok = if precheck_verdict.is_allowed() && oms_free {
                self.try_admit_and_record_leg_tx(
                    first_leg,
                    now_ms,
                    OrderIntentClass::RiskIncreasingEntry,
                    LighterTxType::CreateOrder,
                )
                .is_allowed()
            } else {
                false
            };
            let verdict = if precheck_verdict.is_allowed() && oms_free && !budget_ok {
                RiskVerdict::Blocked(
                    crate::execution::risk_pipeline::RiskBlockReason::RateBudgetBlocked,
                )
            } else {
                precheck_verdict
            };
            if !verdict.is_allowed() {
                if matches!(
                    verdict,
                    RiskVerdict::Blocked(
                        crate::execution::risk_pipeline::RiskBlockReason::RateBudgetBlocked
                    )
                ) {
                    self.counters.rate_limit_blocked_entries += 1;
                } else {
                    self.counters.pretrade_risk_blocked_entries += 1;
                }
                self.reconcile_core_idle_after_skip();
                return SequentialAction::Hold {
                    reason: match verdict {
                        RiskVerdict::Blocked(
                            crate::execution::risk_pipeline::RiskBlockReason::RateBudgetBlocked,
                        ) => "rate_budget_blocked",
                        _ => "pretrade_risk_blocked",
                    },
                };
            }
            if !oms_free {
                self.reconcile_core_idle_after_skip();
                return SequentialAction::Hold {
                    reason: "oms_submit_create_failed",
                };
            }
        } else {
            let _ = self.evaluate_risk_gate(
                ExecutionIntentKind::ReduceOnlyExit,
                mono_ns,
                0.0,
                daily_loss,
                true,
            );
        }

        let (intent_id, client_id) = self.next_intent_and_client_id(first_leg);
        let oms_side = if first_leg_is_buy {
            OmsSide::Buy
        } else {
            OmsSide::Sell
        };
        let mut trace = LatencyTrace::new();
        trace.set_source(SourceNs(
            Self::book_for(first_leg, entropy_book, lighter_book)
                .source_ms
                .saturating_mul(1_000_000),
        ));
        trace.set_strategy_decision(mono_ns);

        if self
            .oms
            .submit_create(OmsCreateRequest {
                client_id: client_id.clone(),
                venue_id: self.venue_id_for(first_leg),
                market_id: self.market_id_for(first_leg),
                side: oms_side,
                time_in_force,
                reduce_only: is_exit,
                price: leg1_px,
                qty: q,
                trace,
            })
            .is_err()
        {
            self.reconcile_core_idle_after_skip();
            return SequentialAction::Hold {
                reason: "oms_submit_create_failed",
            };
        }

        if is_exit {
            let _ = self.try_admit_and_record_leg_tx(
                first_leg,
                now_ms,
                OrderIntentClass::ReduceOnlyExit,
                LighterTxType::CreateOrder,
            );
        }

        let book1 = Self::book_for(first_leg, entropy_book, lighter_book);
        let book2 = Self::book_for(first_leg.other(), entropy_book, lighter_book);
        let decision_leg1_px = if first_leg_is_buy {
            book1.ask_px
        } else {
            book1.bid_px
        };
        let decision_leg2_px = if !first_leg_is_buy {
            book2.ask_px
        } else {
            book2.bid_px
        };

        self.state = SequentialState::Leg1InFlight(Leg1Pending {
            intent_id: intent_id.clone(),
            leg: first_leg,
            client_id: client_id.clone(),
            is_entry,
            is_exit,
            direction_entropy_buy,
            first_leg_is_buy,
            requested_qty: q,
            limit_price: leg1_px,
            paired_leg2_limit_px: leg2_px,
            decision_leg1_px,
            decision_leg2_px,
            expected_edge_bps,
            dispatched_at_ms: now_ms,
            time_in_force,
        });

        self.counters.leg1_dispatched += 1;
        if is_entry {
            self.counters.entries_emitted += 1;
        } else {
            self.counters.exits_emitted += 1;
        }

        SequentialAction::DispatchLeg1 {
            intent_id,
            leg: first_leg,
            client_id,
            is_buy: first_leg_is_buy,
            qty: q,
            limit_price: leg1_px,
            is_entry,
            is_exit,
            reduce_only: is_exit,
            time_in_force,
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn try_track02_urgent_carry_flatten(
        &mut self,
        now_ms: u64,
        mono_ns: MonotonicNs,
        entropy_book: &NormalizedLegBook,
        lighter_book: &NormalizedLegBook,
        daily_loss: &DailyLossGuard,
        funding_clock: Option<crate::strategy::basis_core::FundingClockSample>,
        rem_bps: f64,
    ) -> Option<SequentialAction> {
        let ext = self.config.track02_extensions?;
        let dust = self
            .constraints
            .entropy_step_size()
            .min(self.constraints.lighter_step_size())
            * Decimal::new(5, 1);
        if self.inv_entropy.abs() <= dust
            || self.inv_lighter.abs() <= dust
            || (self.inv_entropy + self.inv_lighter).abs() > dust
        {
            return None;
        }
        let held_ms = now_ms.saturating_sub(self.position_opened_ms.unwrap_or(now_ms));
        if !matches!(
            evaluate_track02_carry_exit_from_clock(
                &ext,
                funding_clock,
                self.inv_entropy >= Decimal::ZERO,
                rem_bps,
                held_ms,
            ),
            Some(FundingCarryExitDecision::UrgentFlatten)
        ) {
            return None;
        }
        let close_qty = crate::strategy::basis_core::quantize_shared_step_qty(
            self.inv_entropy.abs().min(self.inv_lighter.abs()),
            self.constraints.entropy_step_size(),
            self.constraints.lighter_step_size(),
        )
        .ok()
        .filter(|q| *q > Decimal::ZERO)?;
        self.counters.track02_carry_urgent_flattens += 1;
        let direction_entropy_buy = self.inv_entropy < Decimal::ZERO;
        let slip =
            Decimal::from_f64_retain(self.config.orphan_unwind.flatten_slippage_bps / 10_000.0)
                .unwrap_or(Decimal::ZERO);
        let p_px = if direction_entropy_buy {
            entropy_book.ask_px * (Decimal::ONE + slip)
        } else {
            entropy_book.bid_px * (Decimal::ONE - slip)
        };
        let l_px = if !direction_entropy_buy {
            lighter_book.ask_px * (Decimal::ONE + slip)
        } else {
            lighter_book.bid_px * (Decimal::ONE - slip)
        };
        Some(self.prepare_sequential_leg1_with_gate(
            SequentialLeg1Plan {
                now_ms,
                mono_ns,
                entropy_book,
                lighter_book,
                daily_loss,
                is_entry: false,
                is_exit: true,
                allow_passive_exit: false,
                direction_entropy_buy,
                qty: close_qty,
                entropy_limit_px: p_px,
                lighter_limit_px: l_px,
                expected_edge_bps: 0.0,
            },
            0.0,
            0.0,
            SequentialEntryGate::default(),
        ))
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn handle_basis_hold_action(
        &mut self,
        now_ms: u64,
        mono_ns: MonotonicNs,
        entropy_book: &NormalizedLegBook,
        lighter_book: &NormalizedLegBook,
        daily_loss: &DailyLossGuard,
        open_block_reason: Option<&'static str>,
        reason: &'static str,
    ) -> SequentialAction {
        if reason == "primary_lease_required"
            && let Some(blk) = open_block_reason
        {
            return SequentialAction::Hold { reason: blk };
        }
        if self.config.session_bands.enabled {
            if reason == "below_entry_threshold" {
                self.counters.session_band_blocked_entries += 1;
                return SequentialAction::Hold {
                    reason: "session_band_below_entry_threshold",
                };
            }
            if reason == "leung_li_structural_cap" {
                self.counters.session_band_blocked_entries += 1;
                return SequentialAction::Hold {
                    reason: "session_band_above_max_entry",
                };
            }
        }
        if let Some(act) = self.try_track02_early_passive_exit(
            now_ms,
            mono_ns,
            entropy_book,
            lighter_book,
            daily_loss,
            reason,
        ) {
            return act;
        }
        SequentialAction::Hold { reason }
    }

    pub(super) fn record_passive_exit_cooldown(&mut self, now_ms: u64) {
        let cd_ms = if self
            .config
            .track02_extensions
            .and_then(|e| e.leg1_early_passive_exit_bp)
            .is_some()
        {
            3_000
        } else {
            1_000
        };
        self.passive_exit_cooldown_until_ms = now_ms.saturating_add(cd_ms);
    }

    pub(super) fn try_track02_early_passive_exit(
        &mut self,
        now_ms: u64,
        mono_ns: MonotonicNs,
        entropy_book: &NormalizedLegBook,
        lighter_book: &NormalizedLegBook,
        daily_loss: &DailyLossGuard,
        hold_reason: &str,
    ) -> Option<SequentialAction> {
        if matches!(
            hold_reason,
            "awaiting_post_trade_refresh"
                | "primary_stale"
                | "hedge_stale"
                | "primary_not_tradable"
                | "hedge_not_tradable"
                | "venue_clock_skew"
                | "invalid_prices"
                | "primary_px_overflow"
                | "hedge_px_overflow"
                | "residual_blocked"
                | "thin_exit_book"
                | "exit_below_venue_min"
        ) {
            return None;
        }
        let ext = self.config.track02_extensions?;
        let early_bp = ext.leg1_early_passive_exit_bp?;
        if ext.leg1_passive_exit_wait_ms == 0
            || self.config.first_leg != SequentialLeg::Entropy
            || !self.entry_admission_enabled
            || self.is_position_timed_out(now_ms)
            || now_ms < self.passive_exit_cooldown_until_ms
            || entropy_book.source_ms == 0
            || entropy_book.receipt_ms == 0
            || lighter_book.source_ms == 0
            || lighter_book.receipt_ms == 0
            || entropy_book.bid_px <= Decimal::ZERO
            || entropy_book.ask_px <= entropy_book.bid_px
            || entropy_book.bid_sz <= Decimal::ZERO
            || entropy_book.ask_sz <= Decimal::ZERO
            || lighter_book.bid_px <= Decimal::ZERO
            || lighter_book.ask_px <= lighter_book.bid_px
            || lighter_book.bid_sz <= Decimal::ZERO
            || lighter_book.ask_sz <= Decimal::ZERO
            || now_ms.saturating_sub(entropy_book.receipt_ms) > self.config.max_entropy_book_age_ms
            || now_ms.saturating_sub(lighter_book.receipt_ms) > self.config.max_lighter_book_age_ms
        {
            return None;
        }
        let dust = self
            .constraints
            .entropy_step_size()
            .min(self.constraints.lighter_step_size())
            * Decimal::new(5, 1);
        if self.inv_entropy.abs() <= dust
            || self.inv_lighter.abs() <= dust
            || (self.inv_entropy + self.inv_lighter).abs() > dust
        {
            return None;
        }
        let direction_entropy_buy = self.inv_entropy < Decimal::ZERO;
        let passive_px = if direction_entropy_buy {
            entropy_book.bid_px
        } else {
            entropy_book.ask_px
        };
        let fee_bps = self
            .config
            .entropy_maker_fee_bps
            .unwrap_or(self.config.entropy_entry_fee_bps)
            + self.config.lighter_exit_fee_bps;
        let edge =
            passive_leg1_net_edge_bps(direction_entropy_buy, passive_px, lighter_book, fee_bps)?;
        if edge < early_bp {
            return None;
        }
        let slip =
            Decimal::from_f64_retain(self.config.slippage_bps / 10_000.0).unwrap_or(Decimal::ZERO);
        let h_touch = if !direction_entropy_buy {
            lighter_book.ask_px
        } else {
            lighter_book.bid_px
        };
        let l_px = if !direction_entropy_buy {
            h_touch * (Decimal::ONE + slip)
        } else {
            h_touch * (Decimal::ONE - slip)
        };
        let h_vis = lighter_book.visible_size_within_limit(!direction_entropy_buy, l_px);
        let cap_px = passive_px.max(l_px).to_f64().unwrap_or(0.0);
        if cap_px <= 0.0 {
            return None;
        }
        let max_ord_qty = if self.config.canary_max_order_usd > 0.0 {
            Decimal::from_f64_retain(self.config.canary_max_order_usd / cap_px)
                .unwrap_or(Decimal::ZERO)
        } else {
            self.inv_entropy.abs()
        };
        let raw_close = self
            .inv_entropy
            .abs()
            .min(self.inv_lighter.abs())
            .min(h_vis)
            .min(max_ord_qty);
        let close_qty = crate::strategy::basis_core::quantize_shared_step_qty(
            raw_close,
            self.constraints.entropy_step_size(),
            self.constraints.lighter_step_size(),
        )
        .ok()
        .filter(|q| *q > dust)?;
        let min_ntl = self
            .constraints
            .entropy_min_order_notional_usd
            .max(self.constraints.lighter_min_order_notional_usd);
        if close_qty.to_f64().unwrap_or(0.0) * cap_px < min_ntl {
            return None;
        }
        Some(self.prepare_sequential_leg1_with_gate(
            SequentialLeg1Plan {
                now_ms,
                mono_ns,
                entropy_book,
                lighter_book,
                daily_loss,
                is_entry: false,
                is_exit: true,
                allow_passive_exit: true,
                direction_entropy_buy,
                qty: close_qty,
                entropy_limit_px: passive_px,
                lighter_limit_px: l_px,
                expected_edge_bps: edge,
            },
            edge,
            early_bp,
            SequentialEntryGate::default(),
        ))
    }

    pub(super) fn plan_track02_hybrid_orphan_slice(
        &mut self,
        leg: SequentialLeg,
        h_book: &NormalizedLegBook,
        hedge_is_buy: bool,
        orphan_qty: Decimal,
        hedge_limit_px: Decimal,
        elapsed_ms: u64,
    ) -> (Decimal, Decimal, OmsTimeInForce, Decimal, Option<Decimal>) {
        let Some(ext) = self.config.track02_extensions else {
            return (
                orphan_qty,
                hedge_limit_px,
                OmsTimeInForce::Ioc,
                Decimal::ZERO,
                None,
            );
        };
        let Some(planner) = ext.hybrid_hedge else {
            return (
                orphan_qty,
                hedge_limit_px,
                OmsTimeInForce::Ioc,
                Decimal::ZERO,
                None,
            );
        };
        let sp_bps = ((h_book.ask_px - h_book.bid_px) / h_book.bid_px * Decimal::new(10_000, 0))
            .to_f64()
            .unwrap_or(0.0);
        let split = planner.plan(
            orphan_qty.to_f64().unwrap_or(0.0),
            sp_bps,
            elapsed_ms,
            ext.hybrid_max_passive_wait_ms.max(1),
        );
        self.counters.track02_hybrid_hedge_plans += 1;
        if split.passive_post_only_base <= 1e-12 {
            return (
                orphan_qty,
                hedge_limit_px,
                OmsTimeInForce::Ioc,
                Decimal::ZERO,
                None,
            );
        }
        let urgent_raw = format!("{:.12}", split.urgent_ioc_base.max(0.0))
            .parse::<Decimal>()
            .unwrap_or(Decimal::ZERO)
            .min(orphan_qty);
        let urgent_q = self
            .constraints
            .quantize_leg_qty(leg, urgent_raw)
            .unwrap_or(Decimal::ZERO);
        let passive_raw = (orphan_qty - urgent_q).max(Decimal::ZERO);
        let passive_q = self
            .constraints
            .quantize_leg_qty(leg, passive_raw)
            .unwrap_or(Decimal::ZERO);
        let passive_px = if hedge_is_buy {
            h_book.bid_px
        } else {
            h_book.ask_px
        };
        let passive_px_opt = (passive_q > Decimal::ZERO).then_some(passive_px);
        if urgent_q > Decimal::ZERO {
            (
                urgent_q,
                hedge_limit_px,
                OmsTimeInForce::Ioc,
                passive_q,
                passive_px_opt,
            )
        } else if passive_q > Decimal::ZERO {
            (
                passive_q,
                passive_px,
                OmsTimeInForce::Alo,
                passive_q,
                passive_px_opt,
            )
        } else {
            (
                orphan_qty,
                hedge_limit_px,
                OmsTimeInForce::Ioc,
                Decimal::ZERO,
                None,
            )
        }
    }
}
