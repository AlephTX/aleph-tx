//! Fill attribution for bounded hedge retries and orphan reductions.
use super::*;

#[derive(Clone, Debug, Default, PartialEq)]
struct FillTotal {
    qty: Decimal,
    notional: Decimal,
    missing_price: bool,
}

impl FillTotal {
    fn add(&mut self, qty: Decimal, px: Decimal) {
        if qty > Decimal::ZERO {
            self.qty += qty;
            self.notional += qty * px;
            self.missing_price |= px <= Decimal::ZERO;
        }
    }

    fn vwap(&self) -> Decimal {
        if self.missing_price || self.qty.is_zero() {
            Decimal::ZERO
        } else {
            self.notional / self.qty
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct OrphanAttribution {
    first_leg: SequentialLeg,
    first_buy: bool,
    first_qty: Decimal,
    hedge: FillTotal,
    unwind: FillTotal,
}

impl OrphanAttribution {
    pub(super) fn new(
        first_leg: SequentialLeg,
        first_buy: bool,
        first_qty: Decimal,
        hedge_qty: Decimal,
        hedge_px: Decimal,
    ) -> Self {
        let mut hedge = FillTotal::default();
        hedge.add(hedge_qty, hedge_px);
        Self {
            first_leg,
            first_buy,
            first_qty,
            hedge,
            unwind: FillTotal::default(),
        }
    }

    fn record(&mut self, leg: SequentialLeg, qty: Decimal, px: Decimal) {
        if leg == self.first_leg {
            self.unwind.add(qty, px);
        } else {
            self.hedge.add(qty, px);
        }
    }
}

fn resolve_orphan_unwind_fill_px(
    avg_fill_px: Decimal,
    active_unwind_limit_px: Option<Decimal>,
) -> Decimal {
    if avg_fill_px > Decimal::ZERO {
        avg_fill_px
    } else {
        active_unwind_limit_px.unwrap_or(Decimal::ZERO)
    }
}

impl SequentialBasisEngine {
    /// Confirm an orphan protective unwind / bounded hedge fill or terminal.
    pub fn on_orphan_unwind_terminal(
        &mut self,
        inp: SequentialLegTerminalInput<'_>,
    ) -> Result<SequentialAction> {
        let mut pending = match &self.state {
            SequentialState::OrphanUnwindActive(p) => p.clone(),
            other => bail!("on_orphan_unwind_terminal called in unexpected state {other:?}"),
        };
        ensure!(
            pending.active_unwind_client_id.as_deref() == Some(inp.client_id),
            "Orphan unwind client_id mismatch: got {}, expected {:?}",
            inp.client_id,
            pending.active_unwind_client_id
        );
        let leg = pending
            .active_unwind_leg
            .context("missing active_unwind_leg")?;
        let is_flatten_first_leg = leg == pending.orphan_leg;
        let unwind_is_buy = !pending.orphan_is_buy;

        let _mono = self.next_mono(inp.mono_ns);
        let px = resolve_orphan_unwind_fill_px(inp.avg_fill_px, pending.active_unwind_limit_px);
        let _ = inp.status_label;
        self.settle_oms_order_terminal(OmsTerminalSettleInput {
            leg,
            client_id: inp.client_id,
            trade_id: format!("uw-{}-{}", pending.intent_id, inp.client_id),
            venue_order_id: inp.venue_order_id,
            is_buy: unwind_is_buy,
            filled_qty: inp.filled_qty,
            fill_px: px,
            fee_usd: inp.fee_usd,
            mono_ns: self.last_monotonic_ns,
        });
        if inp.filled_qty > Decimal::ZERO {
            let sign = if unwind_is_buy {
                Decimal::ONE
            } else {
                -Decimal::ONE
            };
            match leg {
                SequentialLeg::Entropy => self.inv_entropy += sign * inp.filled_qty,
                SequentialLeg::Lighter => self.inv_lighter += sign * inp.filled_qty,
            }
        }

        pending
            .attribution
            .record(leg, inp.filled_qty, inp.avg_fill_px);
        pending.orphan_qty = (pending.orphan_qty - inp.filled_qty).max(Decimal::ZERO);
        pending.leg1_fee_usd += inp.fee_usd.max(0.0);
        pending.active_unwind_client_id = None;
        pending.active_unwind_leg = None;
        pending.active_unwind_limit_px = None;

        let step_tol = self
            .constraints
            .entropy_step_size()
            .min(self.constraints.lighter_step_size())
            * Decimal::new(5, 1);

        if pending.orphan_qty <= step_tol {
            let outcome = if is_flatten_first_leg {
                ShortfallOutcome::OrphanUnwound
            } else {
                ShortfallOutcome::RecoveredWithinBound
            };
            self.push_shortfall_and_idle(
                ShortfallComputeInput {
                    intent_id: pending.intent_id,
                    ts_ms: inp.now_ms,
                    first_leg: pending.attribution.first_leg,
                    direction_entropy_buy: pending.direction_entropy_buy,
                    first_leg_is_buy: pending.attribution.first_buy,
                    target_qty: pending.attribution.first_qty,
                    filled_leg1_qty: pending.attribution.first_qty,
                    filled_leg2_qty: pending.attribution.hedge.qty,
                    unwind_qty: pending.attribution.unwind.qty,
                    decision_leg1_px: pending.decision_leg1_px,
                    arrival_leg1_px: if pending.leg1_passive
                        && pending.leg1_limit_px > Decimal::ZERO
                    {
                        pending.leg1_limit_px
                    } else {
                        pending.decision_leg1_px
                    },
                    fill_leg1_px: pending.leg1_avg_px,
                    decision_leg2_px: pending.decision_leg2_px,
                    fill_leg2_px: pending.attribution.hedge.vwap(),
                    unwind_px: pending.attribution.unwind.vwap(),
                    expected_edge_bps: pending.expected_edge_bps,
                    explicit_fees_usd: pending.leg1_fee_usd,
                    funding_net_bps: 0.0,
                    outcome,
                },
                inp.entropy_book,
                inp.lighter_book,
                inp.now_ms,
            );
            return Ok(SequentialAction::Hold {
                reason: "orphan_resolved",
            });
        }

        self.state = SequentialState::OrphanUnwindActive(pending);
        Ok(self.evaluate_active_orphan_unwind(
            inp.now_ms,
            MonotonicNs(self.last_monotonic_ns),
            inp.entropy_book,
            inp.lighter_book,
            inp.daily_loss,
        ))
    }
}

impl SequentialOrphanUnwindConfig {
    /// Converts replay [`crate::strategy::basis_replay::OrphanUnwindConfig`] latency bounds into
    /// a validated sequential orphan-unwind configuration (`max_hold_ms == 0` maps to `5_000` ms).
    pub fn from_replay_params(
        unwind_delay_ms: u64,
        max_hold_ms: u64,
        flatten_slippage_bps: f64,
        max_retries: u32,
    ) -> Self {
        let unwind_delay_ms = unwind_delay_ms.clamp(1, 4_999);
        let raw_window_ms = if max_hold_ms == 0 {
            5_000
        } else {
            max_hold_ms.clamp(1, 5_000) as i64
        };
        Self {
            enabled: true,
            unwind_delay_ms,
            max_recovery_window_ms: raw_window_ms.max((unwind_delay_ms as i64) + 1),
            flatten_slippage_bps,
            max_retries: max_retries.max(1),
            ..Self::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daily_loss::DailyLossGuard;

    fn l1(ms: u64, bid: &str, ask: &str) -> NormalizedLegBook {
        let five = Decimal::new(5, 0);
        NormalizedLegBook::from_l1(
            ms,
            ms,
            bid.parse().unwrap(),
            five,
            ask.parse().unwrap(),
            five,
        )
        .unwrap()
    }

    fn terminal<'a>(
        ms: u64,
        cid: &'a str,
        filled: Decimal,
        px: Decimal,
        books: (&'a NormalizedLegBook, &'a NormalizedLegBook),
        guard: &'a DailyLossGuard,
    ) -> SequentialLegTerminalInput<'a> {
        SequentialLegTerminalInput {
            now_ms: ms,
            mono_ns: ms * 1_000,
            client_id: cid,
            venue_order_id: Some("v"),
            filled_qty: filled,
            avg_fill_px: px,
            fee_usd: 0.0,
            status_label: if filled.is_zero() { "missed" } else { "filled" },
            entropy_book: books.0,
            lighter_book: books.1,
            daily_loss: guard,
        }
    }

    /// Entry Leg 1 fills, the hedge misses, and the orphan is evaluated 120 ms later.
    fn orphan_after_leg2_miss(
        passive: bool,
        leg1_avg_px: Decimal,
        recovery_books: (&NormalizedLegBook, &NormalizedLegBook),
    ) -> (SequentialBasisEngine, DailyLossGuard, SequentialAction) {
        let mut cfg = EntropyLighterConfig {
            persist_ms: 0,
            require_reference_oracle_for_entry: false,
            session_bands: SessionBandsConfig {
                enabled: false,
                ..SessionBandsConfig::default()
            },
            entropy_maker_fee_bps: Some(0.30),
            slippage_bps: 2.0,
            ..EntropyLighterConfig::default()
        };
        cfg.orphan_unwind.max_recovery_window_ms = 500;
        if passive {
            cfg.track02_extensions = Some(
                crate::strategy::track02_allocator::Track02ExtensionsConfig {
                    leg1_passive_wait_ms: 500,
                    ..Default::default()
                },
            );
        }
        let mut engine =
            SequentialBasisEngine::new(cfg, SequentialLegConstraints::default(), 120_001, 1)
                .unwrap();
        let guard = DailyLossGuard::open(None, 0.05, 1_000.0, 100).unwrap();
        let (e, l) = (l1(1_000, "99.99", "100.00"), l1(1_000, "100.20", "100.21"));
        let input = |ms, e, l| SequentialBooksInput {
            now_ms: ms,
            mono_ns: ms * 1_000,
            entropy_book: e,
            lighter_book: l,
            daily_loss: &guard,
            reference_oracle_px: None,
        };
        let (cid1, qty, tif) =
            match engine.on_books_with_context(input(1_000, &e, &l), Default::default()) {
                SequentialAction::DispatchLeg1 {
                    client_id,
                    qty,
                    time_in_force,
                    ..
                } => (client_id, qty, time_in_force),
                other => panic!("expected DispatchLeg1, got {other:?}"),
            };
        assert_eq!(tif.is_post_only(), passive);
        let cid2 = match engine
            .on_leg1_terminal(terminal(1_010, &cid1, qty, leg1_avg_px, (&e, &l), &guard))
            .unwrap()
        {
            SequentialAction::DispatchLeg2 { client_id, .. } => client_id,
            other => panic!("expected DispatchLeg2, got {other:?}"),
        };
        let waiting = engine
            .on_leg2_terminal(terminal(
                1_015,
                &cid2,
                Decimal::ZERO,
                Decimal::ZERO,
                (&e, &l),
                &guard,
            ))
            .unwrap();
        assert_eq!(
            waiting,
            SequentialAction::Hold {
                reason: "orphan_unwind_delay_waiting"
            }
        );
        let followup = engine.on_books_with_context(
            input(1_130, recovery_books.0, recovery_books.1),
            Default::default(),
        );
        (engine, guard, followup)
    }

    fn is_abort(act: &SequentialAction) -> bool {
        matches!(
            act,
            SequentialAction::DispatchOrphanUnwind {
                is_abort_flatten: true,
                ..
            }
        )
    }

    #[test]
    fn passive_leg1_orphan_hedges_within_bound_even_without_a_reported_fill_price() {
        let limit: Decimal = "99.99".parse().unwrap();
        let recovery_books = (&l1(1_130, "99.98", "99.99"), &l1(1_130, "99.975", "99.985"));
        for px in [limit, Decimal::ZERO] {
            let (_, _, act) = orphan_after_leg2_miss(true, px, recovery_books);
            assert!(
                matches!(
                    &act,
                    SequentialAction::DispatchOrphanUnwind {
                        leg: SequentialLeg::Lighter,
                        is_abort_flatten: false,
                        ..
                    }
                ),
                "avg_px {px}: -1.5 bp gross - 1.2 bp passive fees is inside the 3 bp bound, got {act:?}"
            );
        }
        // The same hedge touch exceeds the bound at the 1.8 bp taker round trip.
        let (_, _, taker) = orphan_after_leg2_miss(false, limit, recovery_books);
        assert!(is_abort(&taker));
    }

    #[test]
    fn unknown_ioc_vwap_respects_the_signed_bound_without_marking_price_verified() {
        let hedge = l1(1_130, "100.20", "100.21");
        for (primary, expect_reduce, outcome) in [
            (
                l1(1_130, "99.99", "100.00"),
                false,
                ShortfallOutcome::RecoveredWithinBound,
            ),
            (
                l1(1_130, "98.00", "98.01"),
                true,
                ShortfallOutcome::OrphanUnwound,
            ),
        ] {
            let books = (&primary, &hedge);
            let (mut engine, guard, action) = orphan_after_leg2_miss(false, Decimal::ZERO, books);
            let SequentialAction::DispatchOrphanUnwind {
                client_id,
                qty,
                limit_price,
                leg,
                reduce_only,
                is_abort_flatten,
                ..
            } = action
            else {
                panic!("expected protective followup, got {action:?}");
            };
            assert_eq!(reduce_only, expect_reduce);
            assert_eq!(is_abort_flatten, expect_reduce);
            assert_eq!(
                leg,
                if expect_reduce {
                    SequentialLeg::Entropy
                } else {
                    SequentialLeg::Lighter
                }
            );
            engine
                .on_orphan_unwind_terminal(terminal(
                    1_140,
                    &client_id,
                    qty,
                    limit_price,
                    books,
                    &guard,
                ))
                .unwrap();
            let record = engine.is_records().last().unwrap();
            assert_eq!(record.outcome, outcome);
            assert_eq!(record.fill_leg1_px, Decimal::ZERO);
            assert!(record.fill_price_unknown);
        }
    }

    #[test]
    fn retries_weight_every_fill_and_missing_component_keeps_vwap_unknown() {
        let q = |n| Decimal::new(n, 1);
        let mut fills =
            OrphanAttribution::new(SequentialLeg::Entropy, true, q(10), q(4), 100.into());
        fills.record(SequentialLeg::Lighter, q(2), 103.into());
        fills.record(SequentialLeg::Lighter, q(2), 101.into());
        assert_eq!((fills.hedge.qty, fills.hedge.vwap()), (q(8), 101.into()));
        fills.record(SequentialLeg::Entropy, q(1), Decimal::ZERO);
        fills.record(SequentialLeg::Entropy, q(1), 99.into());
        assert_eq!(
            (fills.unwind.qty, fills.unwind.vwap()),
            (q(2), Decimal::ZERO)
        );
    }

    #[test]
    fn orphan_ioc_leg1_fill_preserves_decision_arrival_price_and_leg1_slippage() {
        let primary = l1(1_130, "99.99", "100.00");
        let hedge = l1(1_130, "100.20", "100.21");
        let books = (&primary, &hedge);
        let (mut engine, guard, action) =
            orphan_after_leg2_miss(false, "100.02".parse().unwrap(), books);
        let SequentialAction::DispatchOrphanUnwind {
            client_id,
            qty,
            limit_price,
            ..
        } = action
        else {
            panic!("expected DispatchOrphanUnwind, got {action:?}");
        };
        engine
            .on_orphan_unwind_terminal(terminal(1_140, &client_id, qty, limit_price, books, &guard))
            .unwrap();
        let record = engine.is_records().last().unwrap();
        assert_eq!(
            record.decision_leg1_px,
            "100.00".parse::<Decimal>().unwrap()
        );
        assert_eq!(record.arrival_leg1_px, "100.00".parse::<Decimal>().unwrap());
        assert_eq!(record.fill_leg1_px, "100.02".parse::<Decimal>().unwrap());
        assert_eq!(record.signal_to_arrival_bps, 0.0);
        assert!((record.leg1_slip_bps - 2.0).abs() < 1e-6);
    }

    #[test]
    fn ioc_and_passive_paired_leg1_fills_attribute_slippage_and_arrival_accurately() {
        let d = |s: &str| s.parse::<Decimal>().unwrap();
        let mut cfg = EntropyLighterConfig {
            persist_ms: 0,
            require_reference_oracle_for_entry: false,
            session_bands: SessionBandsConfig {
                enabled: false,
                ..SessionBandsConfig::default()
            },
            entropy_maker_fee_bps: Some(0.30),
            slippage_bps: 8.0,
            ..EntropyLighterConfig::default()
        };
        cfg.track02_extensions = Some(
            crate::strategy::track02_allocator::Track02ExtensionsConfig {
                leg1_passive_wait_ms: 2_500,
                ..Default::default()
            },
        );
        let mut engine =
            SequentialBasisEngine::new(cfg, SequentialLegConstraints::default(), 120_001, 1)
                .unwrap();
        let guard = DailyLossGuard::open(None, 0.05, 1_000.0, 100).unwrap();

        let (e_en, l_en) = (l1(1_000, "99.99", "100.00"), l1(1_000, "100.20", "100.21"));
        let (en_cid1, en_qty, en_lim, en_tif) = match engine.on_books_with_context(
            SequentialBooksInput {
                now_ms: 1_000,
                mono_ns: 1_000_000,
                entropy_book: &e_en,
                lighter_book: &l_en,
                daily_loss: &guard,
                reference_oracle_px: None,
            },
            BasisMarketContext::default(),
        ) {
            SequentialAction::DispatchLeg1 {
                client_id,
                qty,
                limit_price,
                time_in_force,
                ..
            } => (client_id, qty, limit_price, time_in_force),
            other => panic!("expected ALO DispatchLeg1, got {other:?}"),
        };
        assert!(en_tif.is_post_only() && en_lim == d("99.99"));
        let en_cid2 = match engine
            .on_leg1_terminal(terminal(
                1_050,
                &en_cid1,
                en_qty,
                d("99.99"),
                (&e_en, &l_en),
                &guard,
            ))
            .unwrap()
        {
            SequentialAction::DispatchLeg2 { client_id, .. } => client_id,
            other => panic!("expected entry DispatchLeg2, got {other:?}"),
        };
        let _ = engine
            .on_leg2_terminal(terminal(
                1_080,
                &en_cid2,
                en_qty,
                d("100.20"),
                (&e_en, &l_en),
                &guard,
            ))
            .unwrap();
        let recs_en = engine.drain_is_records();
        assert_eq!(recs_en.len(), 1);
        assert_eq!(
            (recs_en[0].decision_leg1_px, recs_en[0].arrival_leg1_px),
            (d("100.00"), d("99.99"))
        );
        assert!((recs_en[0].signal_to_arrival_bps + 1.0).abs() < 1e-6);
        assert_eq!(recs_en[0].leg1_slip_bps, 0.0);

        let (e_ex, l_ex) = (l1(2_000, "100.12", "100.14"), l1(2_000, "100.05", "100.07"));
        let (ex_cid1, ex_qty, ex_tif) = match engine.on_books_with_context(
            SequentialBooksInput {
                now_ms: 2_000,
                mono_ns: 2_000_000,
                entropy_book: &e_ex,
                lighter_book: &l_ex,
                daily_loss: &guard,
                reference_oracle_px: None,
            },
            BasisMarketContext::default(),
        ) {
            SequentialAction::DispatchLeg1 {
                client_id,
                qty,
                time_in_force,
                is_exit: true,
                ..
            } => (client_id, qty, time_in_force),
            other => panic!("expected Exit IOC DispatchLeg1, got {other:?}"),
        };
        assert_eq!(ex_tif, OmsTimeInForce::Ioc);
        let ex_cid2 = match engine
            .on_leg1_terminal(terminal(
                2_830,
                &ex_cid1,
                ex_qty,
                d("100.07"),
                (&e_ex, &l_ex),
                &guard,
            ))
            .unwrap()
        {
            SequentialAction::DispatchLeg2 { client_id, .. } => client_id,
            other => panic!("expected exit DispatchLeg2, got {other:?}"),
        };
        let _ = engine
            .on_leg2_terminal(terminal(
                2_855,
                &ex_cid2,
                ex_qty,
                d("100.07"),
                (&e_ex, &l_ex),
                &guard,
            ))
            .unwrap();
        let recs_ex = engine.drain_is_records();
        assert_eq!(recs_ex.len(), 1);
        assert_eq!(
            (
                recs_ex[0].decision_leg1_px,
                recs_ex[0].arrival_leg1_px,
                recs_ex[0].fill_leg1_px
            ),
            (d("100.12"), d("100.12"), d("100.07"))
        );
        assert_eq!(recs_ex[0].signal_to_arrival_bps, 0.0);
        let expected_slip = ((100.12 - 100.07) / 100.12) * 10_000.0;
        assert!((recs_ex[0].leg1_slip_bps - expected_slip).abs() < 1e-6);
    }

    #[test]
    fn orphan_unwind_terminal_fallback_uses_active_unwind_limit_px_not_leg1_avg() {
        let leg1_avg: Decimal = "100.00".parse().unwrap();
        let (e_bad, l_bad) = (l1(1_130, "99.96", "99.97"), l1(1_130, "100.15", "100.16"));
        let (mut engine, guard, act) = orphan_after_leg2_miss(false, leg1_avg, (&e_bad, &l_bad));
        let (cid_uw, qty, limit_price) = match act {
            SequentialAction::DispatchOrphanUnwind {
                client_id,
                qty,
                limit_price,
                ..
            } => (client_id, qty, limit_price),
            other => panic!("expected DispatchOrphanUnwind, got {other:?}"),
        };
        assert_ne!(limit_price, leg1_avg);
        assert_eq!(
            resolve_orphan_unwind_fill_px(Decimal::ZERO, Some(limit_price)),
            limit_price
        );
        assert_eq!(
            resolve_orphan_unwind_fill_px("100.05".parse().unwrap(), Some(limit_price)),
            "100.05".parse::<Decimal>().unwrap()
        );
        let mut uw_term = terminal(1_140, &cid_uw, qty, Decimal::ZERO, (&e_bad, &l_bad), &guard);
        uw_term.venue_order_id = Some("uw-1");
        let res = engine.on_orphan_unwind_terminal(uw_term).unwrap();
        assert_eq!(
            res,
            SequentialAction::Hold {
                reason: "orphan_resolved"
            }
        );
        let order = engine
            .oms()
            .get_by_client_id(&cid_uw)
            .expect("settled unwind in OMS");
        assert_eq!(order.filled_qty, qty);
        assert_eq!(order.price, limit_price);
        assert_ne!(order.price, leg1_avg);
    }

    #[test]
    fn orphan_unwind_config_requires_recovery_window_exceeding_delay() {
        let def = super::SequentialOrphanUnwindConfig::default();
        assert_eq!(def.unwind_delay_ms, 100);
        assert_eq!(def.max_recovery_window_ms, 1_000);
        def.validate()
            .expect("default orphan_unwind config must be valid");

        let equal = super::SequentialOrphanUnwindConfig {
            max_recovery_window_ms: def.unwind_delay_ms as i64,
            ..def
        };
        assert!(equal.validate().is_err());

        let inverted = super::SequentialOrphanUnwindConfig {
            max_recovery_window_ms: 50,
            ..def
        };
        assert!(inverted.validate().is_err());

        let unlimited = super::SequentialOrphanUnwindConfig::from_replay_params(100, 0, 15.0, 3);
        assert_eq!(unlimited.max_recovery_window_ms, 5_000);
        unlimited
            .validate()
            .expect("unlimited replay mapping must be valid");

        let saturated =
            super::SequentialOrphanUnwindConfig::from_replay_params(5_000, 5_000, 15.0, 3);
        assert_eq!(saturated.unwind_delay_ms, 4_999);
        assert_eq!(saturated.max_recovery_window_ms, 5_000);
        saturated
            .validate()
            .expect("saturated replay mapping must be valid");
    }
}
