//! Zero-guesswork flat-to-flat inventory cycle ledger for same-kernel basis replays.
//!
//! Complements [`super::same_kernel_episodes::EpisodeLedger`]: when overlapping openings prevent
//! unambiguous per-intent average-cost attribution, a flat-to-flat cycle aggregates every fill,
//! fee, turnover, and funding obligation between consecutive strictly flat `(0, 0)` states.

use super::same_kernel_episodes::{AccountControl, EpisodeSide};
use super::*;
use crate::strategy::sequential_basis::SequentialLeg;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CycleLedgerStatus {
    /// Terminal flat, all trade-cash controls match, and in-window funding reconciled.
    Reconciled,
    /// Terminal flat and all trade-cash controls match; funding settles post-drain externally.
    ReconciledExFunding,
    /// Non-zero inventory or open orders remained at replay end.
    TerminalExposure,
    /// Control-sum or funding-slot mapping failed reconciliation.
    ReconciliationFailed,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InventoryCycle {
    pub cycle_index: u64,
    pub open_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_fill_venue_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_fill_observed_ms: Option<u64>,
    pub close_ms: u64,
    pub side: EpisodeSide,
    pub opening_count: u64,
    pub entries_filled: u64,
    pub peak_gross_notional_usd: f64,
    pub realized_pnl_usd: f64,
    pub fees_usd: f64,
    pub realized_funding_usd: f64,
    pub gross_turnover_usd: f64,
    pub cancel_window_fill_events: u64,
    pub funding_evidence_complete: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CycleLedger {
    pub status: CycleLedgerStatus,
    pub cycles: Vec<InventoryCycle>,
    pub max_cycle_drawdown_usd: f64,
}

struct ActiveCycle {
    row: InventoryCycle,
    before: AccountControl,
}

#[derive(Default)]
pub(super) struct CycleRecorder {
    active: Option<ActiveCycle>,
    closed: Vec<InventoryCycle>,
    failure: Option<CycleLedgerStatus>,
}

impl CycleRecorder {
    fn observe_fill(&mut self, venue_ms: u64, observed_ms: u64, is_cancel_window: bool) {
        let Some(active) = self.active.as_mut() else {
            return;
        };
        active.row.first_fill_venue_ms.get_or_insert(venue_ms);
        active.row.first_fill_observed_ms.get_or_insert(observed_ms);
        if is_cancel_window {
            active.row.cancel_window_fill_events += 1;
        }
    }

    fn observe_notional(&mut self, gross_notional_usd: f64) {
        if let Some(active) = self.active.as_mut() {
            active.row.peak_gross_notional_usd =
                active.row.peak_gross_notional_usd.max(gross_notional_usd);
        }
    }

    fn max_drawdown(cycles: &[InventoryCycle]) -> f64 {
        let mut cum = 0.0_f64;
        let mut peak = 0.0_f64;
        let mut max_dd = 0.0_f64;
        for c in cycles {
            cum += c.realized_pnl_usd - c.fees_usd + c.realized_funding_usd;
            peak = peak.max(cum);
            max_dd = max_dd.max(peak - cum);
        }
        max_dd
    }

    fn reconcile(
        mut self,
        controls: AccountControl,
        funding_complete: bool,
        settled: Option<&std::collections::BTreeMap<(u64, bool), f64>>,
        native_funding: f64,
    ) -> CycleLedger {
        let close = |sum: f64, expected: f64| {
            (sum - expected).abs() <= 1e-9_f64.max(expected.abs() * 1e-12)
        };
        let trade_controls_ok =
            close(
                self.closed.iter().map(|c| c.realized_pnl_usd).sum(),
                controls.pnl,
            ) && close(self.closed.iter().map(|c| c.fees_usd).sum(), controls.fees)
                && close(
                    self.closed.iter().map(|c| c.gross_turnover_usd).sum(),
                    controls.turnover,
                )
                && self.closed.iter().map(|c| c.entries_filled).sum::<u64>() == controls.paired
                && self
                    .closed
                    .iter()
                    .map(|c| c.cancel_window_fill_events)
                    .sum::<u64>()
                    == controls.cancel_fills;
        if !trade_controls_ok {
            return CycleLedger {
                status: CycleLedgerStatus::ReconciliationFailed,
                cycles: Vec::new(),
                max_cycle_drawdown_usd: 0.0,
            };
        }
        if !funding_complete {
            let max_dd = Self::max_drawdown(&self.closed);
            return CycleLedger {
                status: CycleLedgerStatus::ReconciledExFunding,
                cycles: self.closed,
                max_cycle_drawdown_usd: max_dd,
            };
        }
        let Some(settled) = settled else {
            return CycleLedger {
                status: CycleLedgerStatus::ReconciliationFailed,
                cycles: Vec::new(),
                max_cycle_drawdown_usd: 0.0,
            };
        };
        let mut all_assigned = true;
        for (&(slot, _), &cash) in settled {
            if cash == 0.0 {
                continue;
            }
            let index = self.closed.partition_point(|c| c.close_ms < slot);
            match self.closed.get_mut(index) {
                Some(cycle) if cycle.first_fill_venue_ms.is_some_and(|fill| fill < slot) => {
                    cycle.realized_funding_usd += cash;
                }
                _ => all_assigned = false,
            }
        }
        if !all_assigned
            || !close(
                self.closed.iter().map(|c| c.realized_funding_usd).sum(),
                native_funding,
            )
        {
            return CycleLedger {
                status: CycleLedgerStatus::ReconciliationFailed,
                cycles: Vec::new(),
                max_cycle_drawdown_usd: 0.0,
            };
        }
        for cycle in &mut self.closed {
            cycle.funding_evidence_complete = true;
        }
        let max_dd = Self::max_drawdown(&self.closed);
        CycleLedger {
            status: CycleLedgerStatus::Reconciled,
            cycles: self.closed,
            max_cycle_drawdown_usd: max_dd,
        }
    }
}

impl same_kernel::SameKernelSession<'_> {
    pub(super) fn start_cycle(&mut self, at: u64, req: &SameKernelSubmitReq) {
        if self.cycles.is_none() {
            return;
        }
        let before = self.episode_control();
        let rec = self.cycles.as_mut().expect("cycle recorder enabled");
        if rec.failure.is_some() {
            return;
        }
        if let Some(active) = rec.active.as_mut() {
            active.row.opening_count += 1;
            return;
        }
        if !self.inv_primary.is_zero() || !self.inv_hedge.is_zero() {
            rec.failure = Some(CycleLedgerStatus::ReconciliationFailed);
            return;
        }
        rec.active = Some(ActiveCycle {
            before,
            row: InventoryCycle {
                cycle_index: rec.closed.len() as u64,
                open_ms: at,
                first_fill_venue_ms: None,
                first_fill_observed_ms: None,
                close_ms: at,
                side: if req.is_buy == (req.leg == SequentialLeg::Entropy) {
                    EpisodeSide::BuyPrimary
                } else {
                    EpisodeSide::SellPrimary
                },
                opening_count: 1,
                entries_filled: 0,
                peak_gross_notional_usd: 0.0,
                realized_pnl_usd: 0.0,
                fees_usd: 0.0,
                realized_funding_usd: 0.0,
                gross_turnover_usd: 0.0,
                cancel_window_fill_events: 0,
                funding_evidence_complete: false,
            },
        });
    }

    pub(super) fn record_cycle_fill(
        &mut self,
        venue_ms: u64,
        observed_ms: u64,
        is_cancel_window: bool,
    ) {
        if let Some(rec) = &mut self.cycles {
            rec.observe_fill(venue_ms, observed_ms, is_cancel_window);
        }
    }

    pub(super) fn observe_cycle_notional(&mut self, gross_notional_usd: f64) {
        if let Some(rec) = &mut self.cycles {
            rec.observe_notional(gross_notional_usd);
        }
    }

    pub(super) fn close_cycle_if_flat(&mut self, at: u64) {
        let after = self.episode_control();
        let Some(rec) = self.cycles.as_mut() else {
            return;
        };
        let Some(ActiveCycle { mut row, before }) = rec.active.take() else {
            return;
        };
        let realized_pnl = after.pnl - before.pnl;
        let fees = after.fees - before.fees;
        let turnover = after.turnover - before.turnover;
        let entries_filled = after.paired - before.paired;
        let has_activity = row.first_fill_venue_ms.is_some()
            || turnover > 0.0
            || fees > 0.0
            || realized_pnl != 0.0
            || entries_filled > 0
            || after.cancel_fills > before.cancel_fills;
        if !has_activity {
            return;
        }
        row.cycle_index = rec.closed.len() as u64;
        row.close_ms = at;
        row.entries_filled = entries_filled;
        row.realized_pnl_usd = realized_pnl;
        row.fees_usd = fees;
        row.gross_turnover_usd = turnover;
        rec.closed.push(row);
    }

    pub(super) fn finalize_cycle_ledger(
        &mut self,
        terminal_drain: Option<bool>,
    ) -> Option<CycleLedger> {
        let control = self.episode_control();
        let rec = self.cycles.take()?;
        let funding = self.funding_tracker.realized_funding_net_usd();
        let status = if let Some(status) = rec.failure {
            status
        } else if rec.active.is_some() || terminal_drain == Some(false) {
            CycleLedgerStatus::TerminalExposure
        } else {
            return Some(rec.reconcile(
                control,
                self.funding_tracker.evidence_complete(),
                self.funding_tracker.episode_cash_by_slot.as_ref(),
                funding,
            ));
        };
        Some(CycleLedger {
            status,
            cycles: Vec::new(),
            max_cycle_drawdown_usd: 0.0,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::strategy::basis_replay::causality_tests::{base_same_kernel_cfg, mk_frame};
    use crate::strategy::basis_replay::same_kernel_episodes::EpisodeLedgerStatus;

    #[test]
    fn overlapping_openings_reconcile_cleanly_as_one_flat_to_flat_cycle() {
        let mut cfg = base_same_kernel_cfg(1_000, 1_100);
        cfg.window.drain_end_ms = 1_200;
        cfg.execution_latency.decision_interval_ms = std::num::NonZeroU64::new(100);
        cfg.execution_latency.episode_ledger = true;
        cfg.execution_latency.cycle_ledger = true;
        cfg.execution_latency.drain_flatten_positions = true;
        let mut frames = vec![
            mk_frame(1_000, "99.99", "100.00", "100.20", "100.21"),
            mk_frame(1_100, "99.99", "100.00", "100.20", "100.21"),
            mk_frame(1_200, "100.05", "100.06", "100.05", "100.06"),
        ];
        for f in &mut frames {
            f.funding_clock = Some(FundingClockSample {
                next_settlement_ms: 2_000,
                ..Default::default()
            });
        }
        let rep = run_same_kernel_basis_replay(&cfg, &frames).unwrap();
        assert_eq!(rep.entries_filled, 2);
        assert_eq!(rep.terminal_drain_verified, Some(true));
        // Per-intent episode ledger still refuses to guess overlapping openings.
        let ep = rep.episode_ledger.as_ref().unwrap();
        assert_eq!(ep.status, EpisodeLedgerStatus::OverlappingOpenings);
        assert!(ep.episodes.is_empty());
        // Flat-to-flat cycle ledger reconciles 100% of overlapping openings cleanly.
        let cl = rep.cycle_ledger.as_ref().unwrap();
        assert_eq!(cl.status, CycleLedgerStatus::Reconciled);
        assert_eq!(cl.cycles.len(), 1);
        let c = &cl.cycles[0];
        assert_eq!(c.opening_count, 2);
        assert_eq!(c.entries_filled, 2);
        assert_eq!(c.first_fill_venue_ms, Some(1_000));
        assert_eq!(c.close_ms, 1_200);
        assert!((c.realized_pnl_usd - rep.realized_pnl_usd).abs() < 1e-12);
        assert!((c.fees_usd - rep.fees_usd).abs() < 1e-12);
        assert!((c.gross_turnover_usd - rep.traded_notional_usd).abs() < 1e-12);
    }

    #[test]
    fn post_drain_unverified_funding_preserves_ex_funding_cycles_and_terminal_exposure_fails_closed()
     {
        // Case 1: unverified funding slot -> ReconciledExFunding retains exact trade-cash cycles.
        let mut cfg = base_same_kernel_cfg(1_000, 2_000);
        cfg.window.drain_end_ms = 2_100;
        cfg.execution_latency.episode_ledger = true;
        cfg.execution_latency.cycle_ledger = true;
        cfg.execution_latency.drain_flatten_positions = true;
        let mut f1 = mk_frame(1_000, "99.99", "100.00", "100.20", "100.21");
        f1.funding_clock = Some(FundingClockSample {
            next_settlement_ms: 1_500,
            primary_funding_bps_per_period: 1.0,
            hedge_funding_bps_per_period: 2.0,
            ..Default::default()
        });
        let mut f2 = mk_frame(1_500, "99.99", "100.00", "100.20", "100.21");
        f2.funding_clock = Some(FundingClockSample {
            next_settlement_ms: 3_000,
            primary_funding_bps_per_period: 1.0,
            hedge_funding_bps_per_period: 2.0,
            ..Default::default()
        });
        let mut f3 = mk_frame(2_100, "100.05", "100.06", "100.05", "100.06");
        f3.funding_clock = f2.funding_clock;
        let rep = run_same_kernel_basis_replay(&cfg, &[f1, f2, f3]).unwrap();
        let cl = rep.cycle_ledger.as_ref().unwrap();
        assert_eq!(cl.status, CycleLedgerStatus::ReconciledExFunding);
        assert_eq!(cl.cycles.len(), 1);
        assert!(!cl.cycles[0].funding_evidence_complete);
        assert!((cl.cycles[0].realized_pnl_usd - rep.realized_pnl_usd).abs() < 1e-12);

        // Case 2: unclosed terminal exposure -> TerminalExposure with empty cycles.
        let mut cfg_open = base_same_kernel_cfg(1_000, 2_000);
        cfg_open.execution_latency.episode_ledger = true;
        cfg_open.execution_latency.cycle_ledger = true;
        let rep_open = run_same_kernel_basis_replay(
            &cfg_open,
            &[mk_frame(1_000, "99.99", "100.00", "100.20", "100.21")],
        )
        .unwrap();
        let cl_open = rep_open.cycle_ledger.as_ref().unwrap();
        assert_eq!(cl_open.status, CycleLedgerStatus::TerminalExposure);
        assert!(cl_open.cycles.is_empty());
    }
}
