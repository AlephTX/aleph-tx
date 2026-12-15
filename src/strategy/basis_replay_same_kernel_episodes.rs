use super::*;
use crate::strategy::sequential_basis::{SequentialAction, SequentialLeg, SequentialState};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EpisodeSide {
    BuyPrimary,
    SellPrimary,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EpisodeOutcome {
    Paired,
    UnpairedRecovery,
    Unfilled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EntryLiquidity {
    Maker,
    Taker,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PrimaryEntryFill {
    pub liquidity: EntryLiquidity,
    pub base_qty: Decimal,
    pub quote_usd: Decimal,
    pub fee_usd: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CancelWindowFill {
    pub cancel_requested_ms: u64,
    pub cancel_effective_ms: u64,
    pub venue_ms: u64,
    pub observed_ms: u64,
}

pub(super) struct OpeningFill {
    pub(super) qty: Decimal,
    pub(super) price: Decimal,
    pub(super) fee_usd: f64,
    pub(super) venue_ms: u64,
    pub(super) observed_ms: u64,
    pub(super) liquidity: EntryLiquidity,
    pub(super) primary: bool,
    pub(super) cancel_window: Option<CancelWindowFill>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReplayEpisode {
    pub decision_ms: u64,
    pub dispatch_ms: u64,
    pub side: EpisodeSide,
    pub outcome: EpisodeOutcome,
    pub terminal_ms: u64,
    pub terminal_primary_qty: Decimal,
    pub terminal_hedge_qty: Decimal,
    pub funding_evidence_complete: bool,
    pub realized_pnl_usd: f64,
    pub fees_usd: f64,
    pub realized_funding_usd: f64,
    pub gross_turnover_usd: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_fill_venue_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_fill_observed_ms: Option<u64>,
    pub cancel_window_fill_events: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_cancel_window_fill: Option<CancelWindowFill>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub comparable_primary_entry_fill: Option<PrimaryEntryFill>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "state")]
pub enum EpisodePath {
    PriorEpisodeActive { blocked_by_decision_ms: u64 },
    FlatEntryDispatched,
    FlatHold { reason: String },
    FlatNonEntryAction,
    EvaluationUnavailable,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EpisodePathSpan {
    pub first_decision_ms: u64,
    pub last_decision_ms: u64,
    pub decision_count: u64,
    #[serde(flatten)]
    pub path: EpisodePath,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EpisodeLedgerStatus {
    Reconciled,
    OverlappingOpenings,
    TerminalExposure,
    IncompleteFunding,
    ReconciliationFailed,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EpisodeLedger {
    pub status: EpisodeLedgerStatus,
    pub episodes: Vec<ReplayEpisode>,
    pub decision_path: Vec<EpisodePathSpan>,
}

#[derive(Clone, Copy)]
pub(super) struct AccountControl {
    pub(super) pnl: f64,
    pub(super) fees: f64,
    pub(super) turnover: f64,
    pub(super) paired: u64,
    pub(super) cancel_fills: u64,
}

struct ActiveEpisode {
    row: ReplayEpisode,
    before: AccountControl,
}

#[derive(Default)]
pub(super) struct EpisodeRecorder {
    active: Option<ActiveEpisode>,
    closed: Vec<ReplayEpisode>,
    decision_path: Vec<EpisodePathSpan>,
    failure: Option<EpisodeLedgerStatus>,
}

impl EpisodeRecorder {
    fn update_first_cancel_window(slot: &mut Option<CancelWindowFill>, cancel: CancelWindowFill) {
        let replace = slot.is_none_or(|prev| {
            (cancel.venue_ms, cancel.observed_ms) < (prev.venue_ms, prev.observed_ms)
        });
        if replace {
            *slot = Some(cancel);
        }
    }

    pub(super) fn observe_fill(&mut self, fill: OpeningFill) {
        let Some(active) = self.active.as_mut() else {
            return;
        };
        let row = &mut active.row;
        row.first_fill_venue_ms = Some(
            row.first_fill_venue_ms
                .map_or(fill.venue_ms, |prev| prev.min(fill.venue_ms)),
        );
        row.first_fill_observed_ms = Some(
            row.first_fill_observed_ms
                .map_or(fill.observed_ms, |prev| prev.min(fill.observed_ms)),
        );
        if let Some(cancel) = fill.cancel_window {
            row.cancel_window_fill_events += 1;
            Self::update_first_cancel_window(&mut row.first_cancel_window_fill, cancel);
        }
        if fill.primary {
            let entry = row
                .comparable_primary_entry_fill
                .get_or_insert(PrimaryEntryFill {
                    liquidity: fill.liquidity,
                    base_qty: Decimal::ZERO,
                    quote_usd: Decimal::ZERO,
                    fee_usd: 0.0,
                });
            entry.base_qty += fill.qty;
            entry.quote_usd += fill.qty * fill.price;
            entry.fee_usd += fill.fee_usd;
        }
    }

    pub(super) fn observe_cancel_window_fill(&mut self, cancel: CancelWindowFill) {
        let Some(active) = self.active.as_mut() else {
            return;
        };
        let row = &mut active.row;
        row.first_fill_venue_ms = Some(
            row.first_fill_venue_ms
                .map_or(cancel.venue_ms, |prev| prev.min(cancel.venue_ms)),
        );
        row.first_fill_observed_ms = Some(
            row.first_fill_observed_ms
                .map_or(cancel.observed_ms, |prev| prev.min(cancel.observed_ms)),
        );
        row.cancel_window_fill_events += 1;
        Self::update_first_cancel_window(&mut row.first_cancel_window_fill, cancel);
    }
}

impl same_kernel::SameKernelSession<'_> {
    pub(super) fn episode_control(&self) -> AccountControl {
        AccountControl {
            pnl: self.ledger.realized_pnl_usd,
            fees: self.ledger.fees_usd,
            turnover: self.ledger.traded_notional_usd,
            paired: self.st.entries_filled,
            cancel_fills: self.st.cancel_in_flight_toxic_fills,
        }
    }

    pub(super) fn start_episode(&mut self, at: u64, req: &SameKernelSubmitReq) {
        if (self.episodes.is_none() && self.cycles.is_none())
            || !matches!(req.kind, SameKernelOrderKind::Leg1 { is_entry: true })
        {
            return;
        }
        self.start_cycle(at, req);
        if self.episodes.is_none() {
            return;
        }
        let before = self.episode_control();
        let trace = self.episodes.as_mut().expect("recorder enabled");
        if trace.failure.is_some() {
            return;
        }
        // Average-cost accounting has no unambiguous per-intent split for an overlapping opening.
        if trace.active.is_some() || !self.inv_primary.is_zero() || !self.inv_hedge.is_zero() {
            trace.failure = Some(EpisodeLedgerStatus::OverlappingOpenings);
            return;
        }
        trace.active = Some(ActiveEpisode {
            before,
            row: ReplayEpisode {
                decision_ms: at,
                dispatch_ms: at,
                side: if req.is_buy == (req.leg == SequentialLeg::Entropy) {
                    EpisodeSide::BuyPrimary
                } else {
                    EpisodeSide::SellPrimary
                },
                outcome: EpisodeOutcome::Unfilled,
                terminal_ms: at,
                terminal_primary_qty: Decimal::ZERO,
                terminal_hedge_qty: Decimal::ZERO,
                funding_evidence_complete: false,
                realized_pnl_usd: 0.0,
                fees_usd: 0.0,
                realized_funding_usd: 0.0,
                gross_turnover_usd: 0.0,
                first_fill_venue_ms: None,
                first_fill_observed_ms: None,
                cancel_window_fill_events: 0,
                first_cancel_window_fill: None,
                comparable_primary_entry_fill: None,
            },
        });
    }

    pub(super) fn record_ioc_entry_fill(
        &mut self,
        order: &SameKernelPendingOrder,
        venue_ms: u64,
        observed_ms: u64,
        qty: Decimal,
        price: Decimal,
        fee_usd: f64,
    ) {
        self.record_episode_fill(OpeningFill {
            qty,
            price,
            fee_usd,
            venue_ms,
            observed_ms,
            liquidity: EntryLiquidity::Taker,
            primary: order.leg == SequentialLeg::Entropy,
            cancel_window: None,
        });
    }

    pub(super) fn record_episode_fill(&mut self, fill: OpeningFill) {
        self.record_cycle_fill(
            fill.venue_ms,
            fill.observed_ms,
            fill.cancel_window.is_some(),
        );
        if let Some(recorder) = &mut self.episodes {
            recorder.observe_fill(fill);
        }
    }

    pub(super) fn record_cancel_window_fill(&mut self, cancel: CancelWindowFill) {
        self.record_cycle_cancel_window_fill(cancel.venue_ms, cancel.observed_ms);
        if let Some(recorder) = &mut self.episodes {
            recorder.observe_cancel_window_fill(cancel);
        }
    }

    pub(super) fn record_pending_cancel_fill(
        &mut self,
        pc: PendingCancel,
        (venue_ms, observed_ms): (u64, u64),
        (qty, price, fee_usd): (Decimal, Decimal, f64),
        before_control: AccountControl,
    ) {
        if self.episodes.is_none() && self.cycles.is_none() {
            return;
        }
        let side = if pc.is_buy == (pc.leg == PairedLeg::Primary) {
            EpisodeSide::BuyPrimary
        } else {
            EpisodeSide::SellPrimary
        };
        self.ensure_cycle_active_for_pending_cancel(
            observed_ms,
            side,
            pc.was_entry,
            before_control,
        );
        if let Some(trace) = self.episodes.as_mut()
            && trace.failure.is_none()
            && trace.active.is_none()
        {
            trace.active = Some(ActiveEpisode {
                before: before_control,
                row: ReplayEpisode {
                    decision_ms: pc.sent_ms,
                    dispatch_ms: pc.sent_ms,
                    side,
                    outcome: EpisodeOutcome::Unfilled,
                    terminal_ms: observed_ms,
                    terminal_primary_qty: Decimal::ZERO,
                    terminal_hedge_qty: Decimal::ZERO,
                    funding_evidence_complete: false,
                    realized_pnl_usd: 0.0,
                    fees_usd: 0.0,
                    realized_funding_usd: 0.0,
                    gross_turnover_usd: 0.0,
                    first_fill_venue_ms: None,
                    first_fill_observed_ms: None,
                    cancel_window_fill_events: 0,
                    first_cancel_window_fill: None,
                    comparable_primary_entry_fill: None,
                },
            });
        }
        let cancel = CancelWindowFill {
            cancel_requested_ms: pc.sent_ms,
            cancel_effective_ms: pc.ack_ms,
            venue_ms,
            observed_ms,
        };
        if pc.was_entry {
            self.record_episode_fill(OpeningFill {
                qty,
                price,
                fee_usd,
                venue_ms,
                observed_ms,
                liquidity: EntryLiquidity::Maker,
                primary: pc.leg == PairedLeg::Primary,
                cancel_window: Some(cancel),
            });
        } else {
            self.record_cancel_window_fill(cancel);
        }
    }

    pub(super) fn record_episode_path(&mut self, at: u64, action: Option<&SequentialAction>) {
        let Some(trace) = self.episodes.as_mut().filter(|t| t.failure.is_none()) else {
            return;
        };
        let path = if let Some(active) = &trace.active {
            EpisodePath::PriorEpisodeActive {
                blocked_by_decision_ms: active.row.decision_ms,
            }
        } else {
            match action {
                Some(SequentialAction::DispatchLeg1 { is_entry: true, .. }) => {
                    EpisodePath::FlatEntryDispatched
                }
                Some(SequentialAction::Hold { reason }) => EpisodePath::FlatHold {
                    reason: (*reason).into(),
                },
                Some(_) => EpisodePath::FlatNonEntryAction,
                None => EpisodePath::EvaluationUnavailable,
            }
        };
        if let Some(previous) = trace.decision_path.last_mut()
            && previous.path == path
            && self
                .cfg
                .execution_latency
                .decision_interval_ms
                .is_some_and(|interval| {
                    previous.last_decision_ms.checked_add(interval.get()) == Some(at)
                })
        {
            previous.last_decision_ms = at;
            previous.decision_count += 1;
        } else {
            trace.decision_path.push(EpisodePathSpan {
                first_decision_ms: at,
                last_decision_ms: at,
                decision_count: 1,
                path,
            });
        }
    }

    pub(super) fn close_episode_if_flat(&mut self, at: u64) {
        if !self.inv_primary.is_zero()
            || !self.inv_hedge.is_zero()
            || !self.no_open_orders()
            || !self.pending_cancels.is_empty()
            || *self.engine.state() != SequentialState::Idle
        {
            return;
        }
        self.close_cycle_if_flat(at);
        let after = self.episode_control();
        let Some(trace) = self.episodes.as_mut() else {
            return;
        };
        let Some(ActiveEpisode { mut row, before }) = trace.active.take() else {
            return;
        };
        row.outcome = if after.paired > before.paired {
            EpisodeOutcome::Paired
        } else if row.first_fill_venue_ms.is_some() {
            EpisodeOutcome::UnpairedRecovery
        } else {
            EpisodeOutcome::Unfilled
        };
        row.terminal_ms = at;
        row.realized_pnl_usd = after.pnl - before.pnl;
        row.fees_usd = after.fees - before.fees;
        row.gross_turnover_usd = after.turnover - before.turnover;
        trace.closed.push(row);
    }

    pub(super) fn finalize_episode_ledger(
        &mut self,
        terminal_drain: Option<bool>,
    ) -> Option<EpisodeLedger> {
        let control = self.episode_control();
        let trace = self.episodes.take()?;
        let funding = self.funding_tracker.realized_funding_net_usd();
        let status = if let Some(status) = trace.failure {
            status
        } else if trace.active.is_some() || terminal_drain == Some(false) {
            EpisodeLedgerStatus::TerminalExposure
        } else if !self.funding_tracker.evidence_complete() {
            EpisodeLedgerStatus::IncompleteFunding
        } else {
            let settled = self.funding_tracker.episode_cash_by_slot.as_ref()?;
            return Some(trace.reconcile(control, settled, funding));
        };
        Some(EpisodeLedger {
            status,
            episodes: Vec::new(),
            decision_path: trace.decision_path,
        })
    }
}

impl EpisodeRecorder {
    fn reconcile(
        mut self,
        controls: AccountControl,
        settled: &std::collections::BTreeMap<(u64, bool), f64>,
        native_funding: f64,
    ) -> EpisodeLedger {
        let mut all_assigned = true;
        for (&(slot, _), &cash) in settled {
            if cash == 0.0 {
                continue;
            }
            let index = self
                .closed
                .partition_point(|episode| episode.terminal_ms < slot);
            match self.closed.get_mut(index) {
                Some(episode) if episode.first_fill_venue_ms.is_some_and(|fill| fill < slot) => {
                    episode.realized_funding_usd += cash;
                }
                _ => all_assigned = false,
            }
        }
        let close = |sum: f64, expected: f64| {
            (sum - expected).abs() <= 1e-9_f64.max(expected.abs() * 1e-12)
        };
        let passes = all_assigned
            && close(
                self.closed.iter().map(|e| e.realized_pnl_usd).sum(),
                controls.pnl,
            )
            && close(self.closed.iter().map(|e| e.fees_usd).sum(), controls.fees)
            && close(
                self.closed.iter().map(|e| e.gross_turnover_usd).sum(),
                controls.turnover,
            )
            && close(
                self.closed.iter().map(|e| e.realized_funding_usd).sum(),
                native_funding,
            )
            && self
                .closed
                .iter()
                .filter(|e| e.outcome == EpisodeOutcome::Paired)
                .count() as u64
                == controls.paired
            && self
                .closed
                .iter()
                .map(|e| e.cancel_window_fill_events)
                .sum::<u64>()
                == controls.cancel_fills;
        if !passes {
            return EpisodeLedger {
                status: EpisodeLedgerStatus::ReconciliationFailed,
                episodes: Vec::new(),
                decision_path: self.decision_path,
            };
        }
        for episode in &mut self.closed {
            episode.funding_evidence_complete = true;
        }
        EpisodeLedger {
            status: EpisodeLedgerStatus::Reconciled,
            episodes: self.closed,
            decision_path: self.decision_path,
        }
    }
}
