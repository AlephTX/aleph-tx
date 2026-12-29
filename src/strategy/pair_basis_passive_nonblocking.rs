//! Non-blocking, tick-driven passive Leg-1 exit state machine for 38-slot portfolios.
//!
//! Eliminates head-of-line `tokio::time::sleep` stalls across multi-slot portfolios so an
//! unplanned single-leg residual on any sibling slot is always serviced inside the `200 ms`
//! ADL SLA even while another slot holds a `2.5–3.5 s` resting `PostOnly` exit order.

use super::observe_passive_receipt;
use crate::runtime::venue_port::{
    LegRole, VenueOrderReq, VenueOrderResult, VenueOrderStatus, VenuePort,
};
use crate::strategy::basis_core::NormalizedLegBook;
use crate::strategy::pair_basis::exec::paired_finish::PairedFinishCtx;
use crate::strategy::pair_basis::{PairBasisCoordinator, PairStepOutcome};
use aleph_domain::Clock;
use anyhow::Result;
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;
use std::time::{Duration, Instant};

const NONBLOCKING_FAST_POLL_MS: u64 = 20;
const NONBLOCKING_WS_POLL_MS: u64 = 150;
const CANCEL_SETTLE_GRACE_MS: u64 = 2_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PassiveExitPhase {
    Resting,
    Canceling { cancel_deadline: Instant },
}

#[derive(Debug, Clone)]
pub struct ActivePassiveExit {
    pub req: VenueOrderReq,
    pub progress: VenueOrderResult,
    pub first_leg: LegRole,
    pub primary_price_scale: Decimal,
    pub exit_bp: f64,
    pub cancel_edge_floor_bps: f64,
    pub started_at: Instant,
    pub deadline: Instant,
    pub next_poll_at: Instant,
    pub phase: PassiveExitPhase,
    pub cancel_reason: Option<&'static str>,
}

#[derive(Debug, Clone)]
pub enum PassiveStepResult {
    StillActive { next_wake_at: Instant },
    Settled(VenueOrderResult),
}

impl ActivePassiveExit {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        req: VenueOrderReq,
        initial: VenueOrderResult,
        first_leg: LegRole,
        primary_price_scale: Decimal,
        wait_ms: u64,
        exit_bp: f64,
        cancel_edge_floor_bps: f64,
        now_mono: Instant,
        has_fast_terminal: bool,
    ) -> Self {
        let poll_ms = if has_fast_terminal {
            NONBLOCKING_WS_POLL_MS
        } else {
            NONBLOCKING_FAST_POLL_MS
        };
        Self {
            req,
            progress: initial,
            first_leg,
            primary_price_scale: if primary_price_scale > Decimal::ZERO {
                primary_price_scale
            } else {
                Decimal::ONE
            },
            exit_bp,
            cancel_edge_floor_bps,
            started_at: now_mono,
            deadline: now_mono + Duration::from_millis(wait_ms),
            next_poll_at: now_mono + Duration::from_millis(poll_ms),
            phase: PassiveExitPhase::Resting,
            cancel_reason: None,
        }
    }

    pub fn next_wake_at(&self) -> Instant {
        match self.phase {
            PassiveExitPhase::Resting => self.deadline.min(self.next_poll_at),
            PassiveExitPhase::Canceling { cancel_deadline } => {
                cancel_deadline.min(self.next_poll_at)
            }
        }
    }
}

/// Coordinator-owned in-flight non-blocking passive Leg-1 exit awaiting terminal settlement.
pub(in crate::strategy::pair_basis) struct PendingPassiveExit {
    pub(in crate::strategy::pair_basis) active: ActivePassiveExit,
    pub(in crate::strategy::pair_basis) finish_ctx: PairedFinishCtx,
    pub(in crate::strategy::pair_basis) start_mono_ns: u64,
    pub(in crate::strategy::pair_basis) had_initial_order_id: bool,
}

impl<P: VenuePort, H: VenuePort> PairBasisCoordinator<P, H> {
    pub fn has_active_passive_exit(&self) -> bool {
        self.active_passive_exit.is_some()
    }

    pub fn next_passive_wake_at(&self) -> Option<Instant> {
        self.active_passive_exit
            .as_ref()
            .map(|p| p.active.next_wake_at())
    }

    pub(crate) fn clear_active_passive_exit_for_shutdown(&mut self) {
        self.active_passive_exit = None;
    }

    pub(crate) async fn step_active_passive_exit(
        &mut self,
        clock: &impl Clock,
    ) -> Result<PairStepOutcome> {
        let Some(mut pending) = self.active_passive_exit.take() else {
            return Ok(PairStepOutcome::Hold {
                reason: "no_active_passive_exit".to_owned(),
            });
        };
        let elapsed_ms = clock
            .now_monotonic_ns()
            .0
            .saturating_sub(pending.start_mono_ns)
            / 1_000_000;
        let now_ms = clock
            .now_unix_ms()
            .max(pending.finish_ctx.now_ms.saturating_add(elapsed_ms));
        let now_mono = Instant::now();
        let step = match pending.active.first_leg {
            LegRole::Primary => {
                poll_passive_exit_once(
                    &mut pending.active,
                    &self.primary,
                    &self.hedge,
                    now_ms,
                    now_mono,
                )
                .await
            }
            LegRole::Hedge => {
                poll_passive_exit_once(
                    &mut pending.active,
                    &self.hedge,
                    &self.primary,
                    now_ms,
                    now_mono,
                )
                .await
            }
        };
        match step {
            Ok(PassiveStepResult::StillActive { .. }) => {
                self.active_passive_exit = Some(pending);
                Ok(PairStepOutcome::Hold {
                    reason: "passive_exit_resting".to_owned(),
                })
            }
            Ok(PassiveStepResult::Settled(leg1)) => {
                let waited_ms = u64::try_from(pending.active.started_at.elapsed().as_millis())
                    .unwrap_or(u64::MAX);
                let passive_end_ms =
                    now_ms.max(pending.finish_ctx.now_ms.saturating_add(waited_ms));
                let terminal = !matches!(
                    leg1.status,
                    VenueOrderStatus::UncertainTimeout | VenueOrderStatus::Resting
                );
                if terminal || (!pending.had_initial_order_id && leg1.exchange_order_id.is_some()) {
                    self.journal_terminal(&leg1, passive_end_ms)?;
                }
                let start_mono = pending.start_mono_ns;
                let base_ms = pending.finish_ctx.now_ms;
                let sample_now = || {
                    let e = clock.now_monotonic_ns().0.saturating_sub(start_mono) / 1_000_000;
                    clock
                        .now_unix_ms()
                        .max(base_ms.saturating_add(e))
                        .max(passive_end_ms)
                };
                self.finish_paired_after_leg1(pending.finish_ctx, Ok(leg1), None, &sample_now)
                    .await
            }
            Err(err) => {
                let start_mono = pending.start_mono_ns;
                let base_ms = pending.finish_ctx.now_ms;
                let sample_now = || {
                    let e = clock.now_monotonic_ns().0.saturating_sub(start_mono) / 1_000_000;
                    clock.now_unix_ms().max(base_ms.saturating_add(e))
                };
                self.finish_paired_after_leg1(pending.finish_ctx, Err(err), None, &sample_now)
                    .await
            }
        }
    }
}

fn implied_passive_exit_edge_bp(
    first_leg: LegRole,
    first_is_buy: bool,
    limit_common: Decimal,
    second_book: &NormalizedLegBook,
    primary_price_scale: Decimal,
) -> Option<f64> {
    let second_px_raw = if first_is_buy {
        second_book.bid_px
    } else {
        second_book.ask_px
    };
    let second_common = match first_leg {
        LegRole::Primary => second_px_raw,
        LegRole::Hedge => second_px_raw * primary_price_scale,
    };
    if limit_common <= Decimal::ZERO || second_common <= Decimal::ZERO {
        return None;
    }
    let diff = if first_is_buy {
        second_common - limit_common
    } else {
        limit_common - second_common
    };
    let mid = (limit_common + second_common) / Decimal::TWO;
    if mid <= Decimal::ZERO {
        return None;
    }
    ((diff / mid) * Decimal::from(10_000)).to_f64()
}

/// Execute ONE strictly non-blocking supervision step (zero `tokio::time::sleep`).
pub async fn poll_passive_exit_once<F: VenuePort, S: VenuePort>(
    state: &mut ActivePassiveExit,
    first_port: &F,
    second_port: &S,
    now_ms: u64,
    now_mono: Instant,
) -> Result<PassiveStepResult> {
    if state.progress.status != VenueOrderStatus::Resting {
        return Ok(PassiveStepResult::Settled(state.progress.clone()));
    }
    if let Some(update) = first_port
        .try_poll_passive_terminal_fast(&state.req, state.progress.exchange_order_id.as_deref())
        && let Some(term) = observe_passive_receipt(&state.req, &mut state.progress, update)
    {
        return Ok(PassiveStepResult::Settled(term));
    }

    let poll_interval = Duration::from_millis(if first_port.has_fast_terminal_feed() {
        NONBLOCKING_WS_POLL_MS
    } else {
        NONBLOCKING_FAST_POLL_MS
    });

    match state.phase {
        PassiveExitPhase::Resting => {
            let mut cancel_trigger: Option<&'static str> = None;
            if now_mono >= state.deadline {
                cancel_trigger = Some("alo_wait_expired");
            } else if let Some(sec_book) = second_port.try_read_fast_book(now_ms) {
                let limit_common = match state.first_leg {
                    LegRole::Primary => state.req.limit_price * state.primary_price_scale,
                    LegRole::Hedge => state.req.limit_price,
                };
                if let Some(edge_bp) = implied_passive_exit_edge_bp(
                    state.first_leg,
                    state.req.is_buy,
                    limit_common,
                    &sec_book,
                    state.primary_price_scale,
                ) && edge_bp < state.exit_bp - state.cancel_edge_floor_bps
                {
                    cancel_trigger = Some("hedge_edge_degraded");
                }
            }

            if let Some(reason) = cancel_trigger {
                state.cancel_reason = Some(reason);
                let _ = first_port
                    .cancel_order(
                        &state.req.client_order_id,
                        state.progress.exchange_order_id.as_deref(),
                    )
                    .await;
                state.phase = PassiveExitPhase::Canceling {
                    cancel_deadline: now_mono + Duration::from_millis(CANCEL_SETTLE_GRACE_MS),
                };
                state.next_poll_at = now_mono + Duration::from_millis(NONBLOCKING_FAST_POLL_MS);
                if let Ok(Some(update)) = first_port
                    .query_passive_terminal_urgent(
                        &state.req,
                        state.progress.exchange_order_id.as_deref(),
                    )
                    .await
                    && let Some(term) =
                        observe_passive_receipt(&state.req, &mut state.progress, update)
                {
                    return Ok(PassiveStepResult::Settled(term));
                }
                return Ok(PassiveStepResult::StillActive {
                    next_wake_at: state.next_wake_at(),
                });
            }

            if now_mono >= state.next_poll_at {
                state.next_poll_at = now_mono + poll_interval;
                if let Ok(Some(update)) = first_port
                    .query_passive_terminal_urgent(
                        &state.req,
                        state.progress.exchange_order_id.as_deref(),
                    )
                    .await
                    && let Some(term) =
                        observe_passive_receipt(&state.req, &mut state.progress, update)
                {
                    return Ok(PassiveStepResult::Settled(term));
                }
            }

            Ok(PassiveStepResult::StillActive {
                next_wake_at: state.next_wake_at(),
            })
        }
        PassiveExitPhase::Canceling { cancel_deadline } => {
            if let Ok(Some(update)) = first_port
                .query_passive_terminal_urgent(
                    &state.req,
                    state.progress.exchange_order_id.as_deref(),
                )
                .await
                && let Some(term) = observe_passive_receipt(&state.req, &mut state.progress, update)
            {
                return Ok(PassiveStepResult::Settled(term));
            }
            if now_mono >= cancel_deadline {
                return Ok(PassiveStepResult::Settled(VenueOrderResult {
                    status: VenueOrderStatus::UncertainTimeout,
                    reason: Some(
                        state
                            .cancel_reason
                            .unwrap_or("passive_cancel_settle_timeout")
                            .to_owned(),
                    ),
                    ..state.progress.clone()
                }));
            }
            state.next_poll_at = now_mono + Duration::from_millis(NONBLOCKING_FAST_POLL_MS);
            Ok(PassiveStepResult::StillActive {
                next_wake_at: state.next_wake_at(),
            })
        }
    }
}

/// 4-tier priority ranking for multi-slot portfolios with active non-blocking passive exits:
/// Tier 3 (Unplanned Residual) > Tier 2 (Active Passive Exit) > Tier 1 (Balanced Open) > Tier 0 (Flat Entry).
#[derive(Debug, Default)]
pub struct PassiveExitScheduler {
    slots: Vec<Option<ActivePassiveExit>>,
}

impl PassiveExitScheduler {
    pub fn new(slot_count: usize) -> Self {
        Self {
            slots: vec![None; slot_count],
        }
    }

    pub fn set(&mut self, idx: usize, state: ActivePassiveExit) {
        if idx < self.slots.len() {
            self.slots[idx] = Some(state);
        }
    }

    pub fn get_mut(&mut self, idx: usize) -> Option<&mut ActivePassiveExit> {
        self.slots.get_mut(idx)?.as_mut()
    }

    pub fn clear(&mut self, idx: usize) {
        if let Some(slot) = self.slots.get_mut(idx) {
            *slot = None;
        }
    }

    pub fn is_active(&self, idx: usize) -> bool {
        self.slots.get(idx).is_some_and(Option::is_some)
    }

    pub fn next_wake_at(&self) -> Option<Instant> {
        self.slots
            .iter()
            .filter_map(|s| s.as_ref().map(ActivePassiveExit::next_wake_at))
            .min()
    }

    /// Order slot indices using 4-tier priority so unplanned residuals ALWAYS preempt active
    /// passive exits, which in turn preempt balanced open slots and flat entries.
    pub fn prioritize_indices(
        &self,
        residual_since: &[Option<u64>],
        has_open: &[bool],
        flat_edges_bp: &[f64],
    ) -> Vec<usize> {
        let n = self.slots.len();
        let mut keys: Vec<(u8, u64, f64, usize)> = Vec::with_capacity(n);
        for idx in 0..n {
            if let Some(since) = residual_since.get(idx).copied().flatten() {
                keys.push((3, since, f64::INFINITY, idx));
            } else if self.is_active(idx) {
                keys.push((2, u64::MAX, f64::INFINITY, idx));
            } else if has_open.get(idx).copied().unwrap_or(false) {
                keys.push((1, u64::MAX, f64::INFINITY, idx));
            } else {
                let edge = flat_edges_bp.get(idx).copied().unwrap_or(f64::NEG_INFINITY);
                keys.push((0, u64::MAX, edge, idx));
            }
        }
        keys.sort_by(|a, b| {
            b.0.cmp(&a.0)
                .then_with(|| a.1.cmp(&b.1))
                .then_with(|| b.2.total_cmp(&a.2))
                .then_with(|| a.3.cmp(&b.3))
        });
        keys.into_iter().map(|(_, _, _, idx)| idx).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::venue_port::adapters::SimVenuePort;
    use crate::runtime::venue_port::{OrderTimeInForce, VenueKind, VenueMarketSpec};

    fn mk_spec(venue: VenueKind, market: &str) -> VenueMarketSpec {
        serde_json::from_value(serde_json::json!({
            "venue": venue.as_str(),
            "market": market,
            "maker_fee_bps": 0.3,
            "taker_fee_bps": 1.0
        }))
        .unwrap()
    }

    #[tokio::test]
    async fn nonblocking_38_slot_passive_exit_never_starves_sibling_unplanned_residual() {
        let p = SimVenuePort::new(mk_spec(VenueKind::TradeXyz, "xyz:NVDA"), 500.0).unwrap();
        let h = SimVenuePort::new(mk_spec(VenueKind::Entropy, "io:NVDA"), 500.0).unwrap();
        let t0 = Instant::now();
        let req = VenueOrderReq {
            client_order_id: "nb-exit-0".to_owned(),
            is_buy: false,
            qty: Decimal::ONE,
            limit_price: Decimal::from(100),
            tif: OrderTimeInForce::PostOnly,
            reduce_only: true,
        };
        let initial = VenueOrderResult {
            client_order_id: req.client_order_id.clone(),
            exchange_order_id: Some("ex-1".to_owned()),
            status: VenueOrderStatus::Resting,
            filled_qty: Decimal::ZERO,
            avg_fill_price: None,
            reason: None,
        };

        let mut sched = PassiveExitScheduler::new(38);
        sched.set(
            0,
            ActivePassiveExit::new(
                req,
                initial,
                LegRole::Primary,
                Decimal::ONE,
                2_500,
                10.0,
                2.0,
                t0,
                false,
            ),
        );

        // Single poll on Slot 0 must return StillActive immediately (zero blocking sleep).
        let wall = Instant::now();
        let step = poll_passive_exit_once(
            sched.get_mut(0).unwrap(),
            &p,
            &h,
            1_700_000_000_000,
            t0 + Duration::from_millis(10),
        )
        .await
        .unwrap();
        assert!(matches!(step, PassiveStepResult::StillActive { .. }));
        assert!(
            wall.elapsed() < Duration::from_millis(50),
            "non-blocking passive poll must not block on wait_ms"
        );

        // Slot 17 develops an unplanned residual -> Tier 3 MUST preempt Slot 0 (Tier 2).
        let mut residuals = vec![None; 38];
        residuals[17] = Some(1_700_000_000_040);
        let mut has_open = vec![false; 38];
        has_open[0] = true;
        has_open[5] = true;
        let edges = vec![1.0; 38];
        let order = sched.prioritize_indices(&residuals, &has_open, &edges);
        assert_eq!(order[0], 17, "unplanned residual must run first (Tier 3)");
        assert_eq!(order[1], 0, "active passive exit must run second (Tier 2)");
        assert_eq!(order[2], 5, "balanced open slot must run third (Tier 1)");

        // Once Slot 0 reaches 2.5s deadline, non-blocking step transitions to Canceling cleanly.
        let expired = poll_passive_exit_once(
            sched.get_mut(0).unwrap(),
            &p,
            &h,
            1_700_000_002_600,
            t0 + Duration::from_millis(2_600),
        )
        .await
        .unwrap();
        assert!(matches!(
            expired,
            PassiveStepResult::StillActive { .. } | PassiveStepResult::Settled(_)
        ));
        assert!(matches!(
            sched.get_mut(0).unwrap().phase,
            PassiveExitPhase::Canceling { .. }
        ));
    }

    #[tokio::test]
    async fn live_coordinator_nonblocking_passive_exit_yields_preempts_and_hedges_on_fill() {
        use crate::runtime::pair_basis_portfolio::prioritize_slot_indices;
        use crate::runtime::venue_port::adapters::SimOrderOutcome;
        use crate::strategy::pair_basis::{FxQuote, PairBasisConfig, test_support};
        use aleph_domain::VirtualClock;

        const T0: u64 = 1_760_000_000_000;
        let mk_slot = |pair_id: &str, sym: &str, nb: bool| {
            let mut a = test_support::test_spec(VenueKind::Arcus, &format!("{sym}-USD"));
            a.maker_fee_bps = 0.0;
            a.taker_fee_bps = 2.25;
            a.min_order_notional_usd = 10.0;
            let mut b = test_support::test_spec(VenueKind::TradeXyz, &format!("xyz:{sym}"));
            b.maker_fee_bps = 0.30;
            b.taker_fee_bps = 0.90;
            b.min_order_notional_usd = 10.0;
            let mut cfg: PairBasisConfig = test_support::test_cfg(pair_id, a.clone(), b.clone());
            cfg.first_leg_override = Some(LegRole::Primary);
            cfg.max_order_usd = 50.0;
            cfg.max_notional_usd = 60.0;
            cfg.max_total_notional_usd = 60.0;
            cfg.passive_exit_wait_ms = 2_500;
            cfg.non_blocking_passive_supervision = nb;
            let p = SimVenuePort::new(a, 500.0).unwrap();
            let h = SimVenuePort::new(b, 500.0).unwrap();
            let c = PairBasisCoordinator::new(cfg, p.clone(), h.clone(), 1_000.0, 20_370, None)
                .unwrap();
            (c, p, h)
        };

        let (mut c_passive, p0, h0) = mk_slot("nb_nvda", "NVDA", true);
        let (mut c_residual, p1, h1) = mk_slot("nb_aapl", "AAPL", true);
        let (mut c_open, p2, h2) = mk_slot("nb_msft", "MSFT", true);
        let (c_flat, _, _) = mk_slot("nb_amzn", "AMZN", true);

        // Slot 0: balanced open position ready for passive exit (sell Primary, buy Hedge).
        p0.set_position(Decimal::new(2, 1));
        h0.set_position(Decimal::new(-2, 1));
        c_passive.reconcile_from_venues(T0).await.unwrap();
        p0.set_fast_terminal_push(true);
        p0.push_outcome(SimOrderOutcome::RestThenFill { after_polls: 0 });
        h0.push_outcome(SimOrderOutcome::FillFull);
        p0.set_book(test_support::test_book_sz(
            T0 + 100,
            "100.10",
            "50",
            "100.14",
            "50",
        ));
        h0.set_book(test_support::test_book_sz(
            T0 + 100,
            "100.00",
            "50",
            "100.02",
            "50",
        ));

        // Slot 1: confirmed unplanned residual -> Tier 3.
        p1.set_position(Decimal::new(2, 1));
        h1.set_position(Decimal::ZERO);
        c_residual.reconcile_from_venues(T0).await.unwrap();

        // Slot 2: balanced open position without active passive exit -> Tier 1.
        p2.set_position(Decimal::new(2, 1));
        h2.set_position(Decimal::new(-2, 1));
        c_open.reconcile_from_venues(T0).await.unwrap();

        let fx = |_: &str, _: &str, ts: u64| Some(FxQuote::new(1.0, 1.0, ts));

        // Tick 1: Slot 0 dispatches PostOnly Leg 1 and yields immediately (< 50ms) without sleeping.
        let t_wall = Instant::now();
        let out1 = c_passive
            .step_live(&VirtualClock::new(T0 + 150), fx, |_| None)
            .await
            .unwrap();
        assert!(
            t_wall.elapsed() < Duration::from_millis(50),
            "non-blocking passive exit must yield without blocking on wait_ms"
        );
        assert_eq!(
            out1,
            PairStepOutcome::Hold {
                reason: "passive_exit_resting".to_owned()
            }
        );
        assert!(c_passive.has_active_passive_exit());
        assert!(c_passive.next_passive_wake_at().is_some());
        assert_eq!(p0.submitted_orders()[0].tif, OrderTimeInForce::PostOnly);

        // Portfolio 4-tier priority: Residual (1) > ActivePassiveExit (0) > Open (2) > Flat (3).
        let coords = [c_passive, c_residual, c_open, c_flat];
        let mut fx_mut = fx;
        let order = prioritize_slot_indices(&coords, T0 + 160, &mut fx_mut);
        assert_eq!(order, vec![1, 0, 2, 3]);

        // Tick 2: Slot 0 observes fast terminal fill on resting PostOnly, hedges Leg 2, goes flat!
        let [mut c_passive, _, _, _] = coords;
        let out2 = c_passive
            .step_live(&VirtualClock::new(T0 + 200), fx, |_| None)
            .await
            .unwrap();
        assert!(
            matches!(
                out2,
                PairStepOutcome::PairedExecuted {
                    kind: "exit",
                    first_leg_passive: true,
                    ..
                }
            ),
            "expected settled passive exit -> paired hedge, got {out2:?}"
        );
        assert!(!c_passive.has_active_passive_exit());
        assert!(c_passive.next_passive_wake_at().is_none());
        assert_eq!(c_passive.metrics().passive_exit_fills, 1);
        assert_eq!(p0.position(), Decimal::ZERO);
        assert_eq!(h0.position(), Decimal::ZERO);
    }
}
