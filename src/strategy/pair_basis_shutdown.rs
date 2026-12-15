//! Graceful journaled shutdown flatten and strict fail-closed shutdown verification for
//! [`PairBasisCoordinator`].

use super::PairBasisCoordinator;
use crate::runtime::venue_port::{
    LegRole, OrderTimeInForce, VenueOrderReq, VenueOrderResult, VenueOrderStatus, VenuePort,
};
use crate::strategy::basis_core::{NormalizedLegBook, quantize_step_qty};
use crate::strategy::pair_basis::{PairBasisConfig, protective_unwind_price};
use crate::strategy::track02_allocator::passive_leg1_net_edge_bps;
use aleph_domain::JournalNs;
use aleph_exec::journal::{ExecutionJournal, ExecutionJournalRecord};
use anyhow::{Result, bail, ensure};
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;

/// Compute FX-adjusted realized gross edge (bps) strictly from exchange-reported average fill
/// prices on both legs; returns `None` whenever either leg lacks an authoritative fill price.
pub(super) fn compute_realized_pair_edge_bps(
    first_leg: LegRole,
    first_buy: bool,
    first_avg_px: Option<Decimal>,
    second_avg_px: Option<Decimal>,
    primary_price_scale: Decimal,
) -> Option<f64> {
    let p1 = first_avg_px?.to_f64()?;
    let p2 = second_avg_px?.to_f64()?;
    let scale = primary_price_scale.to_f64()?;
    if !(p1.is_finite()
        && p2.is_finite()
        && scale.is_finite()
        && p1 > 0.0
        && p2 > 0.0
        && scale > 0.0)
    {
        return None;
    }
    let (e1, e2) = match first_leg {
        LegRole::Primary => (p1 * scale, p2),
        LegRole::Hedge => (p1, p2 * scale),
    };
    let edge = if first_buy {
        ((e2 - e1) / e1) * 10_000.0
    } else {
        ((e1 - e2) / e2) * 10_000.0
    };
    edge.is_finite().then_some(edge)
}

/// Estimate 2-leg execution fees (`est_cycle_fee_bps`, `est_fee_usd`) distinguishing passive
/// `PostOnly` Leg-1 fills (`maker_fee_bps`) from IOC taker fills (`taker_fee_bps`), plus any
/// taker orphan-unwind leg.
pub(super) fn estimate_cycle_fees(
    cfg: &PairBasisConfig,
    first_leg: LegRole,
    first_leg_passive: bool,
    qtys: (Decimal, Decimal, Decimal),
    pxs: (Option<Decimal>, Option<Decimal>, f64),
) -> (f64, f64) {
    let (first_spec, second_spec) = match first_leg {
        LegRole::Primary => (&cfg.primary, &cfg.hedge),
        LegRole::Hedge => (&cfg.hedge, &cfg.primary),
    };
    let l1_bps = if first_leg_passive {
        first_spec.maker_fee_bps
    } else {
        first_spec.taker_fee_bps
    };
    let l2_bps = second_spec.taker_fee_bps;
    let cycle_bps = l1_bps + l2_bps;
    let fallback = if pxs.2.is_finite() && pxs.2 > 0.0 {
        pxs.2
    } else {
        0.0
    };
    let p1 = pxs
        .0
        .and_then(|d| d.to_f64())
        .filter(|v| *v > 0.0)
        .unwrap_or(fallback);
    let p2 = pxs
        .1
        .and_then(|d| d.to_f64())
        .filter(|v| *v > 0.0)
        .unwrap_or(fallback);
    let q1 = qtys.0.abs().to_f64().unwrap_or(0.0);
    let q2 = qtys.1.abs().to_f64().unwrap_or(0.0);
    let qu = qtys.2.abs().to_f64().unwrap_or(0.0);
    let fee_usd =
        (q1 * p1 * l1_bps + q2 * p2 * l2_bps + qu * p1 * first_spec.taker_fee_bps) / 10_000.0;
    (
        if cycle_bps.is_finite() {
            cycle_bps
        } else {
            0.0
        },
        if fee_usd.is_finite() { fee_usd } else { 0.0 },
    )
}

/// Decide whether a paired order should rest a passive `PostOnly` Leg-1 exit quote instead of
/// crossing immediately via IOC.
///
/// Always returns `false` for entries, timed-out exits, or when `passive_exit_wait_ms == 0`.
/// When `passive_exit_ioc_bypass_edge_bp` is configured and the live FX-normalized crossing exit
/// edge is `>= threshold`, returns `false` so deep convergence exits immediately take IOC to bank
/// realized cash profit and recycle capital instead of idling passively on the book.
#[must_use]
pub(super) fn should_use_passive_leg1_exit(
    cfg: &PairBasisConfig,
    first_leg: LegRole,
    first_buy: bool,
    reduce_only: bool,
    timed_out: bool,
    eval_primary: &NormalizedLegBook,
    hedge_book: &NormalizedLegBook,
) -> bool {
    if !reduce_only || timed_out || cfg.passive_exit_wait_ms == 0 {
        return false;
    }
    let Some(bypass_bp) = cfg
        .passive_exit_ioc_bypass_edge_bp
        .filter(|v| v.is_finite())
    else {
        return true;
    };
    let (first_eval, second_eval) = match first_leg {
        LegRole::Primary => (eval_primary, hedge_book),
        LegRole::Hedge => (hedge_book, eval_primary),
    };
    let crossing_px = if first_buy {
        first_eval.ask_px
    } else {
        first_eval.bid_px
    };
    let ioc_edge_bp = passive_leg1_net_edge_bps(first_buy, crossing_px, second_eval, 0.0);
    !ioc_edge_bp.is_some_and(|edge| edge.is_finite() && edge >= bypass_bp)
}

const MIN_SHUTDOWN_FLATTEN_SLIPPAGE_BPS: f64 = 30.0;

impl<P: VenuePort, H: VenuePort> PairBasisCoordinator<P, H> {
    pub(super) fn journal_pending(
        &mut self,
        leg: LegRole,
        req: &VenueOrderReq,
        now_ms: u64,
    ) -> Result<()> {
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

    pub(in super::super) fn journal_terminal(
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

    /// Read the freshest available live book for `leg` right before pricing an orphan unwind so
    /// post-ALO or post-Leg-2 unwinds never price behind a moved market using pre-Leg-1 snapshots.
    pub(super) async fn fetch_fresh_leg_book_for_unwind(
        &self,
        leg: LegRole,
        now_ms: u64,
    ) -> Option<NormalizedLegBook> {
        let fast = match leg {
            LegRole::Primary => self.primary.try_read_fast_book(now_ms),
            LegRole::Hedge => self.hedge.try_read_fast_book(now_ms),
        };
        if fast.is_some() {
            return fast;
        }
        match leg {
            LegRole::Primary => self.primary.fetch_book(now_ms).await.ok(),
            LegRole::Hedge => self.hedge.fetch_book(now_ms).await.ok(),
        }
    }
    /// Gracefully flatten open non-halted live legs using ONE journaled `reduce_only` IOC order
    /// per leg before [`Self::verify_clean_shutdown`].
    ///
    /// Never fires orders in `dry_run`, never auto-flattens an already-halted uncertain slot
    /// (operator must run explicit `--portfolio-flatten-once`), and never double-submits on
    /// `UncertainTimeout`.
    pub async fn flatten_for_shutdown(&mut self, now_ms: u64) -> Result<()> {
        if self.cfg.dry_run
            || self.halted
            || (self.core.inv_primary().abs() <= self.dust_qty
                && self.core.inv_hedge().abs() <= self.dust_qty)
        {
            return Ok(());
        }
        let (c1, c2) = tokio::join!(self.primary.cancel_all(), self.hedge.cancel_all());
        c1?;
        c2?;
        let (p_acct, h_acct) = tokio::try_join!(
            self.primary.fetch_account(now_ms),
            self.hedge.fetch_account(now_ms)
        )?;
        ensure!(
            p_acct.is_authoritative && h_acct.is_authoritative,
            "non-authoritative venue account during shutdown flatten"
        );
        let slip = self
            .cfg
            .orphan_unwind_slippage_bps
            .max(MIN_SHUTDOWN_FLATTEN_SLIPPAGE_BPS);
        let mut p_inv = p_acct.position_qty;
        let mut h_inv = h_acct.position_qty;
        for (leg, pos, step) in [
            (LegRole::Primary, p_inv, self.cfg.primary.step_size),
            (LegRole::Hedge, h_inv, self.cfg.hedge.step_size),
        ] {
            if pos.abs() <= self.dust_qty {
                continue;
            }
            let book = match leg {
                LegRole::Primary => self.primary.fetch_book(now_ms).await?,
                LegRole::Hedge => self.hedge.fetch_book(now_ms).await?,
            };
            let is_buy = pos < Decimal::ZERO;
            let qty = quantize_step_qty(pos.abs(), step)?;
            if qty <= Decimal::ZERO {
                continue;
            }
            let limit_px = protective_unwind_price(&book, is_buy, slip)?;
            let res = self
                .dispatch_leg(
                    leg,
                    is_buy,
                    qty,
                    limit_px,
                    OrderTimeInForce::Ioc,
                    true,
                    now_ms,
                )
                .await?;
            if res.status == VenueOrderStatus::UncertainTimeout {
                self.halted = true;
                self.metrics.uncertain_halts += 1;
                break;
            }
            let delta = if is_buy {
                res.filled_qty
            } else {
                -res.filled_qty
            };
            match leg {
                LegRole::Primary => p_inv += delta,
                LegRole::Hedge => h_inv += delta,
            }
        }
        self.core.reconcile_positions(p_inv, h_inv, 0, 0, now_ms);
        Ok(())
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

#[cfg(test)]
mod tests {
    use super::PairBasisCoordinator;
    use crate::runtime::venue_port::adapters::{SimOrderOutcome, SimVenuePort};
    use crate::runtime::venue_port::{VenueKind, VenueMarketSpec};
    use crate::strategy::basis_core::NormalizedLegBook;
    use crate::strategy::kalman_basis::SessionRegime;
    use crate::strategy::pair_basis::{PairBasisConfig, PairStepOutcome};
    use rust_decimal::Decimal;

    fn spec(venue: VenueKind, market: &str) -> VenueMarketSpec {
        VenueMarketSpec {
            venue,
            market: market.to_owned(),
            asset_class: "equity".to_owned(),
            tier: "growth_mode".to_owned(),
            settlement_currency: Some("USDC".to_owned()),
            maker_fee_bps: 0.30,
            taker_fee_bps: 0.90,
            maker_delay_ms: 0,
            taker_delay_ms: 0,
            step_size: Decimal::new(1, 2),
            min_order_size: Decimal::new(1, 2),
            min_order_notional_usd: 10.0,
            shm_exchange_id: None,
            shm_symbol_id: None,
        }
    }

    fn book(ts: u64, bid: &str, ask: &str) -> NormalizedLegBook {
        NormalizedLegBook::from_l1(
            ts,
            ts,
            bid.parse().unwrap(),
            Decimal::new(50, 0),
            ask.parse().unwrap(),
            Decimal::new(50, 0),
        )
        .unwrap()
    }

    fn mk_test_cfg(
        pair_id: &str,
        primary: VenueMarketSpec,
        hedge: VenueMarketSpec,
        dry_run: bool,
    ) -> PairBasisConfig {
        PairBasisConfig {
            pair_id: pair_id.to_owned(),
            primary,
            hedge,
            entry_bp: 10.0,
            exit_bp: 0.0,
            max_entry_bp: 80.0,
            persist_ms: 0,
            post_trade_refresh_lock: false,
            clip_usd: 20.0,
            max_notional_usd: 40.0,
            max_order_usd: 20.0,
            max_total_notional_usd: 40.0,
            max_hold_ms: 3_600_000,
            max_book_age_ms: 5_000,
            max_venue_clock_skew_ms: 5_000,
            slippage_bps: 8.0,
            orphan_unwind_slippage_bps: 25.0,
            daily_loss_limit_pct: 0.05,
            first_leg_override: None,
            dual_taker_required: true,
            cross_stablecoin_max_depeg_bps: 30.0,
            cross_stablecoin_max_fx_age_ms: 60_000,
            dry_run,
            shm_bbo_path: None,
            shm_depth_path: None,
            leg1_edge_bounded_min_net_bps: None,
            passive_exit_wait_ms: 0,
            passive_exit_improve_inside_spread: false,
            passive_exit_cancel_edge_floor_bps: 0.5,
            passive_exit_ioc_bypass_edge_bp: None,
            orphan_unwind_cooldown_ms: 0,
            exit_taper_start_ms: None,
            exit_taper_floor_bp: None,
            spread_cost_entry_coeff: 0.0,
            toxicity_guard: Default::default(),
        }
    }

    #[tokio::test]
    async fn orphan_unwind_reprices_from_live_book_and_arms_entry_cooldown_while_exempting_exits() {
        let primary = spec(VenueKind::TradeXyz, "xyz:WDC");
        let hedge = spec(VenueKind::Entropy, "io:WDC");
        let mut cfg = mk_test_cfg("wdc_cooldown", primary.clone(), hedge.clone(), false);
        cfg.orphan_unwind_cooldown_ms = 30_000;
        let p = SimVenuePort::new(primary, 100.0).unwrap();
        let h = SimVenuePort::new(hedge, 100.0).unwrap();
        let t0 = 1_700_000_000_000_u64;
        p.set_book(book(t0, "99.98", "100.00"));
        h.set_book(book(t0, "100.20", "100.22"));

        // Leg-1 fills on primary, Leg-2 rejects -> triggers orphan unwind + 30s entry cooldown.
        p.push_outcome(SimOrderOutcome::FillRatio(Decimal::ONE));
        h.push_outcome(SimOrderOutcome::Reject("hedge_ioc_miss".to_owned()));
        p.push_outcome(SimOrderOutcome::FillRatio(Decimal::ONE));

        let mut coord =
            PairBasisCoordinator::new(cfg, p.clone(), h.clone(), 200.0, 20_000, None).unwrap();
        let out = coord.step(t0, None, SessionRegime::UsRth).await.unwrap();
        assert!(matches!(
            out,
            PairStepOutcome::PairedExecuted {
                orphan_unwound,
                ..
            } if orphan_unwound > Decimal::ZERO
        ));
        assert_eq!(coord.metrics().orphan_unwinds, 1);

        // 5 seconds later: repeat entry on the same toxic symbol MUST be blocked by cooldown!
        let t1 = t0 + 5_000;
        p.set_book(book(t1, "99.98", "100.00"));
        h.set_book(book(t1, "100.20", "100.22"));
        let blocked = coord.step(t1, None, SessionRegime::UsRth).await.unwrap();
        assert_eq!(
            blocked,
            PairStepOutcome::Hold {
                reason: "orphan_unwind_cooldown".to_owned(),
            }
        );
        assert_eq!(coord.metrics().cooldown_blocks, 1);

        // During cooldown, exits MUST remain 100% exempt: seed an open position & verify exit fires!
        coord
            .core
            .reconcile_positions(Decimal::new(2, 1), Decimal::new(-2, 1), t1, t1, t1);
        let t2 = t0 + 6_000;
        p.set_book(book(t2, "100.05", "100.06"));
        h.set_book(book(t2, "100.00", "100.01"));
        p.push_outcome(SimOrderOutcome::FillRatio(Decimal::ONE));
        h.push_outcome(SimOrderOutcome::FillRatio(Decimal::ONE));
        let exited = coord.step(t2, None, SessionRegime::UsRth).await.unwrap();
        assert!(matches!(
            exited,
            PairStepOutcome::PairedExecuted { kind: "exit", .. }
        ));

        // After 30s cooldown expires, entries resume cleanly.
        let t3 = t0 + 35_000;
        p.set_book(book(t3, "99.98", "100.00"));
        h.set_book(book(t3, "100.20", "100.22"));
        p.push_outcome(SimOrderOutcome::FillRatio(Decimal::ONE));
        h.push_outcome(SimOrderOutcome::FillRatio(Decimal::ONE));
        let resumed = coord.step(t3, None, SessionRegime::UsRth).await.unwrap();
        assert!(matches!(
            resumed,
            PairStepOutcome::PairedExecuted { kind: "enter", .. }
        ));
    }

    #[test]
    fn coordinator_syncs_live_port_step_size_tighter_than_toml() {
        let mut toml_p = spec(VenueKind::Arcus, "RKLB-USD");
        let mut toml_h = spec(VenueKind::TradeXyz, "xyz:RKLB");
        toml_p.step_size = Decimal::new(1, 3);
        toml_h.step_size = Decimal::new(1, 3);
        let mut live_h = toml_h.clone();
        live_h.step_size = Decimal::new(1, 2); // HL sz_decimals=2 -> 0.01 step
        live_h.min_order_size = Decimal::new(1, 2);
        let cfg = mk_test_cfg("rklb_sync", toml_p.clone(), toml_h, true);
        let p = SimVenuePort::new(toml_p, 100.0).unwrap();
        let h = SimVenuePort::new(live_h, 100.0).unwrap();
        let coord = PairBasisCoordinator::new(cfg, p, h, 200.0, 20_000, None).unwrap();
        assert_eq!(coord.config().hedge.step_size, Decimal::new(1, 2));
        assert_eq!(coord.config().hedge.min_order_size, Decimal::new(1, 2));
    }

    #[test]
    fn realized_pair_edge_applies_fx_scale_and_returns_none_when_price_missing() {
        use super::{LegRole, compute_realized_pair_edge_bps};
        // Bought primary at 100.00, sold hedge at 100.10 (scale=1.0) -> +10.0 bp
        let bp = compute_realized_pair_edge_bps(
            LegRole::Primary,
            true,
            Some(Decimal::from(100)),
            Some(Decimal::new(10010, 2)),
            Decimal::ONE,
        )
        .unwrap();
        assert!((bp - 10.0).abs() < 1e-9);

        // Cross-stablecoin: Hedge first (sold hedge at 100.20 USDC), bought primary at 100.00 USDG
        // with scale=1.001 (1 USDG = 1.001 USDC -> primary cost = 100.10 USDC) -> ~+9.99 bp.
        let fx_bp = compute_realized_pair_edge_bps(
            LegRole::Hedge,
            false,
            Some(Decimal::new(10020, 2)),
            Some(Decimal::from(100)),
            Decimal::new(1001, 3),
        )
        .unwrap();
        assert!((fx_bp - ((100.20 - 100.10) / 100.10 * 10_000.0)).abs() < 1e-9);

        // Missing leg fill price -> None (never fabricated).
        assert!(
            compute_realized_pair_edge_bps(
                LegRole::Primary,
                true,
                Some(Decimal::from(100)),
                None,
                Decimal::ONE,
            )
            .is_none()
        );
    }

    #[tokio::test]
    async fn passive_exit_bypasses_alo_into_ioc_on_deep_convergence_and_rests_on_marginal() {
        use super::{LegRole, OrderTimeInForce, should_use_passive_leg1_exit};
        let primary = spec(VenueKind::TradeXyz, "xyz:MU");
        let hedge = spec(VenueKind::Entropy, "io:MU");
        let mut cfg = mk_test_cfg("mu_bypass", primary.clone(), hedge.clone(), false);
        cfg.entry_bp = 6.0;
        cfg.leg1_edge_bounded_min_net_bps = Some(1.0);
        cfg.passive_exit_wait_ms = 500;
        cfg.passive_exit_improve_inside_spread = true;
        cfg.passive_exit_ioc_bypass_edge_bp = Some(2.5);
        cfg.orphan_unwind_cooldown_ms = 30_000;
        let t0 = 1_700_000_000_000_u64;
        // Pure helper check: Hedge first leg closing Long Primary / Short Hedge (first_buy = true):
        // hedge ask = 100.00, eval_primary bid = 100.035 -> +3.5 bp >= 2.5 bp -> IOC bypass (false).
        let deep_p = book(t0, "100.035", "100.045");
        let deep_h = book(t0, "99.99", "100.00");
        assert!(!should_use_passive_leg1_exit(
            &cfg,
            LegRole::Hedge,
            true,
            true,
            false,
            &deep_p,
            &deep_h,
        ));
        // Marginal crossing exit (+0.5 bp < 2.5 bp) -> rests PostOnly (true).
        let marginal_p = book(t0, "100.005", "100.015");
        assert!(should_use_passive_leg1_exit(
            &cfg,
            LegRole::Hedge,
            true,
            true,
            false,
            &marginal_p,
            &deep_h,
        ));
        // Validation rejects non-finite bypass threshold.
        cfg.passive_exit_ioc_bypass_edge_bp = Some(f64::NAN);
        assert!(cfg.validate().is_err());
        cfg.passive_exit_ioc_bypass_edge_bp = Some(2.5);

        // End-to-end coordinator check: seed Long Primary / Short Hedge (+0.2 / -0.2), deep +4 bp
        // exit (sell primary @ 100.04, buy hedge @ 100.00) must bypass PostOnly -> immediate IOC!
        let p = SimVenuePort::new(primary, 100.0).unwrap();
        let h = SimVenuePort::new(hedge, 100.0).unwrap();
        let mut coord =
            PairBasisCoordinator::new(cfg, p.clone(), h.clone(), 200.0, 20_000, None).unwrap();
        coord
            .core
            .reconcile_positions(Decimal::new(2, 1), Decimal::new(-2, 1), t0, t0, t0);
        p.set_book(book(t0 + 100, "100.04", "100.05"));
        h.set_book(book(t0 + 100, "99.99", "100.00"));
        p.push_outcome(SimOrderOutcome::FillRatio(Decimal::ONE));
        h.push_outcome(SimOrderOutcome::FillRatio(Decimal::ONE));
        let exited = coord
            .step(t0 + 100, None, SessionRegime::UsRth)
            .await
            .unwrap();
        assert!(matches!(
            exited,
            PairStepOutcome::PairedExecuted {
                kind: "exit",
                first_leg_passive: false,
                est_cycle_fee_bps,
                est_fee_usd,
                ..
            } if (est_cycle_fee_bps - 1.80).abs() < 1e-9 && est_fee_usd > 0.0
        ));
        assert_eq!(coord.metrics().passive_exit_ioc_bypasses, 1);
        assert_eq!(coord.metrics().passive_exit_fills, 0);
        let p_orders = p.submitted_orders();
        assert_eq!(p_orders.len(), 1);
        assert_eq!(p_orders[0].tif, OrderTimeInForce::Ioc);

        // Seed again and trigger marginal +0.5 bp exit (sell primary @ 100.005, buy hedge @ 100.00):
        // must rest PostOnly (not bypassed) and charge maker (0.30) + taker (0.90) = 1.20 bp fee!
        coord.core.reconcile_positions(
            Decimal::new(2, 1),
            Decimal::new(-2, 1),
            t0 + 200,
            t0 + 200,
            t0 + 200,
        );
        p.set_book(book(t0 + 300, "100.005", "100.025"));
        h.set_book(book(t0 + 300, "99.99", "100.00"));
        p.push_outcome(SimOrderOutcome::FillRatio(Decimal::ONE));
        h.push_outcome(SimOrderOutcome::FillRatio(Decimal::ONE));
        let passive_exited = coord
            .step(t0 + 300, None, SessionRegime::UsRth)
            .await
            .unwrap();
        assert!(matches!(
            passive_exited,
            PairStepOutcome::PairedExecuted {
                kind: "exit",
                first_leg_passive: true,
                est_cycle_fee_bps,
                ..
            } if (est_cycle_fee_bps - 1.20).abs() < 1e-9
        ));
        assert_eq!(coord.metrics().passive_exit_ioc_bypasses, 1);
        assert_eq!(coord.metrics().passive_exit_fills, 1);
        assert!(coord.metrics().total_est_fees_usd > 0.0);
        let p_orders = p.submitted_orders();
        assert_eq!(p_orders.len(), 2);
        assert_eq!(p_orders[1].tif, OrderTimeInForce::PostOnly);
    }

    #[tokio::test]
    async fn dispatch_leg_wraps_submit_error_with_leg_role_and_venue_id() {
        let primary = spec(VenueKind::Arcus, "RKLB-USD");
        let hedge = spec(VenueKind::TradeXyz, "xyz:RKLB");
        let mut cfg = mk_test_cfg("rklb_err_ctx", primary.clone(), hedge.clone(), false);
        cfg.first_leg_override = Some(super::LegRole::Primary);
        let p = SimVenuePort::new(primary, 100.0).unwrap();
        let h = SimVenuePort::new(hedge, 100.0).unwrap();
        let t0 = 1_700_000_000_000_u64;
        p.set_book(book(t0, "99.98", "100.00"));
        h.set_book(book(t0, "100.20", "100.22"));
        p.push_outcome(SimOrderOutcome::SubmitError(
            "HTTP 429 Too Many Requests".to_owned(),
        ));
        let mut coord = PairBasisCoordinator::new(cfg, p, h, 200.0, 20_000, None).unwrap();
        let fx = crate::strategy::pair_basis::FxQuote {
            primary_usd: 1.0,
            hedge_usd: 1.0,
            observed_at_ms: t0,
        };
        let err = coord
            .step(t0, Some(fx), SessionRegime::UsRth)
            .await
            .unwrap_err();
        let msg = format!("{err:#}");
        assert!(
            msg.contains("primary venue (arcus) submit_order failed"),
            "{msg}"
        );
        assert!(msg.contains("HTTP 429"), "{msg}");
    }

    #[tokio::test]
    async fn hold_time_exit_taper_relaxes_trigger_and_passive_exit_then_resets_when_flat() {
        use super::OrderTimeInForce;
        let primary = spec(VenueKind::TradeXyz, "xyz:RKLB");
        let hedge = spec(VenueKind::Entropy, "io:RKLB");
        let mut cfg = mk_test_cfg("rklb_taper", primary.clone(), hedge.clone(), false);
        cfg.max_hold_ms = 4_000_000;
        cfg.max_order_usd = 40.0;
        cfg.exit_bp = 0.0;
        cfg.exit_taper_start_ms = Some(1_000_000);
        cfg.exit_taper_floor_bp = Some(-3.0);
        cfg.passive_exit_wait_ms = 200;
        cfg.passive_exit_improve_inside_spread = true;
        cfg.passive_exit_ioc_bypass_edge_bp = Some(1.0);
        cfg.leg1_edge_bounded_min_net_bps = Some(1.0);

        // Validation guards: partial config, start >= max_hold, and floor > exit_bp must fail.
        assert!(cfg.validate().is_ok());
        assert!((cfg.effective_exit_bp(500_000) - 0.0).abs() < 1e-9);
        assert!((cfg.effective_exit_bp(2_500_000) - (-1.5)).abs() < 1e-9);
        assert!((cfg.effective_exit_bp(4_000_000) - (-3.0)).abs() < 1e-9);
        let mut bad = cfg.clone();
        bad.exit_taper_floor_bp = None;
        assert!(bad.validate().is_err());
        bad.exit_taper_floor_bp = Some(0.5);
        assert!(bad.validate().is_err());
        bad.exit_taper_floor_bp = Some(-3.0);
        bad.exit_taper_start_ms = Some(4_000_000);
        assert!(bad.validate().is_err());

        // Seed Long Primary / Short Hedge at t0. At -1.0 bp close edge:
        // - Early (t0 + 500s < start_ms): effective_exit_bp == 0.0 -> MUST HOLD.
        // - Mid-hold (t0 + 2500s): effective_exit_bp == -1.5 bp -> triggers passive PostOnly exit!
        let p = SimVenuePort::new(primary, 100.0).unwrap();
        let h = SimVenuePort::new(hedge, 100.0).unwrap();
        let mut coord =
            PairBasisCoordinator::new(cfg, p.clone(), h.clone(), 200.0, 20_000, None).unwrap();
        let t0 = 1_700_000_000_000_u64;
        coord
            .core
            .reconcile_positions(Decimal::new(2, 1), Decimal::new(-2, 1), t0, t0, t0);

        // Close edge = (p_bid / h_ask - 1) * 1e4 = (99.99 / 100.00 - 1) * 1e4 = -1.0 bp.
        let t_early = t0 + 500_000;
        p.set_book(book(t_early, "99.99", "100.01"));
        h.set_book(book(t_early, "99.99", "100.00"));
        let early = coord
            .step(t_early, None, SessionRegime::UsRth)
            .await
            .unwrap();
        assert!(matches!(early, PairStepOutcome::Hold { .. }), "{early:?}");

        let t_taper = t0 + 2_500_000;
        p.set_book(book(t_taper, "99.99", "100.01"));
        h.set_book(book(t_taper, "99.99", "100.00"));
        p.push_outcome(SimOrderOutcome::FillRatio(Decimal::ONE));
        h.push_outcome(SimOrderOutcome::FillRatio(Decimal::ONE));
        let exited = coord
            .step(t_taper, None, SessionRegime::UsRth)
            .await
            .unwrap();
        assert!(
            matches!(
                exited,
                PairStepOutcome::PairedExecuted {
                    kind: "exit",
                    first_leg_passive: true,
                    ..
                }
            ),
            "{exited:?}"
        );
        assert_eq!(p.submitted_orders()[0].tif, OrderTimeInForce::PostOnly);
        // Once flat, effective_exit_bp resets cleanly back to base exit_bp (0.0).
        assert!((coord.effective_exit_bp(t_taper + 1_000) - 0.0).abs() < 1e-9);
    }
}
