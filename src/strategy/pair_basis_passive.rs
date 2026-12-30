//! Exchange-agnostic Post-Only (`Alo`) passive exit pricing and resting-order supervision
//! for [`super::PairBasisCoordinator`].
//!
//! Operates strictly over [`VenuePort`] with zero exchange-specific imports so any venue pair
//! supporting `PostOnly` (e.g., `TradeXYZ <-> Entropy`, `Arcus <-> TradeXYZ`, `BULK <-> TradeXYZ`)
//! can capture spread + maker fees on normal convergence exits while fast-canceling on live
//! hedge-leg edge degradation and fail-closing if post-cancel terminal state cannot be verified.
use super::PairBasisCoordinator;
pub(super) use super::exec::entry::hedge_book_allows_exit;
#[path = "pair_basis_passive_nonblocking.rs"]
pub mod nonblocking;
use crate::runtime::venue_port::{
    LegRole, OrderTimeInForce, VenueOrderReq, VenueOrderResult, VenueOrderStatus, VenuePort,
};
use crate::strategy::basis_core::NormalizedLegBook;
use crate::strategy::pair_basis::ids::OrderPurpose;
use anyhow::Result;
use rust_decimal::{Decimal, RoundingStrategy};
use std::time::Duration;
use tokio::time::Instant;

const PASSIVE_EDGE_TICK_MS: u64 = 20;
const PASSIVE_TERMINAL_POLL_INTERVAL_MS: u64 = 300;
const PASSIVE_REST_BOOK_POLL_INTERVAL_MS: u64 = 250;
const POST_CANCEL_POLL_BACKOFF_MS: [u64; 6] = [0, 50, 100, 200, 300, 400];

pub(super) type SupervisedSecondBook =
    (NormalizedLegBook, super::exec::metrics::LegQuoteOrder, u64);

pub(super) struct PassivePreDispatch<'a> {
    pub(super) plan: super::exec::entry::ExitDispatchPlan,
    pub(super) raw_primary: &'a NormalizedLegBook,
    pub(super) eval_primary: &'a NormalizedLegBook,
    pub(super) hedge: &'a NormalizedLegBook,
    pub(super) fx_scales: super::FxScaleTriple,
}

impl<P: VenuePort, H: VenuePort> PairBasisCoordinator<P, H> {
    /// Single-pair and portfolio loops supply a deadline. Never drop the write future
    /// or skip terminal confirmation when the account checkpoint becomes due.
    pub(crate) fn set_passive_reconcile_at(&mut self, at: Option<Instant>) {
        self.passive_reconcile_at = at;
    }

    pub(crate) fn finish_passive_checkpoint(&mut self) -> Option<std::time::Instant> {
        self.passive_reconcile_at = None;
        self.truncated_passive_end.take().map(Instant::into_std)
    }

    pub(super) fn passive_leg1_wire_price(
        &self,
        first_leg: LegRole,
        first_buy: bool,
        first_book: &NormalizedLegBook,
        second_book: &NormalizedLegBook,
        primary_price_scale: Decimal,
        effective_exit_bp: f64,
    ) -> Option<Decimal> {
        let first_ref = if first_buy {
            first_book.ask_px
        } else {
            first_book.bid_px
        };
        let tick = match first_leg {
            LegRole::Primary => self.primary.price_tick_at(first_ref),
            LegRole::Hedge => self.hedge.price_tick_at(first_ref),
        };
        let raw = prepare_passive_leg1_price(PassivePriceInputs {
            first_leg,
            first_buy,
            first_book,
            second_book,
            primary_price_scale,
            tick,
            improve_inside_spread: self.cfg.passive_exit_improve_inside_spread,
            exit_bp: effective_exit_bp,
        });
        self.quantize_leg_limit_price(first_leg, raw, first_buy)
    }

    pub(super) fn venue_oracle_inputs(
        &self,
        now_ms: u64,
        primary_price_scale: Decimal,
        primary_fx_untrusted: bool,
        eval_primary: &NormalizedLegBook,
        hedge_book: &NormalizedLegBook,
    ) -> super::market_meta::ResolvedPairOracles {
        super::market_meta::resolve_pair_oracle_inputs(
            self.primary.try_read_oracle_sample(now_ms),
            self.hedge.try_read_oracle_sample(now_ms),
            primary_price_scale,
            primary_fx_untrusted,
            eval_primary,
            hedge_book,
            now_ms,
            self.cfg.max_venue_clock_skew_ms,
            &self.cfg.market_meta,
        )
    }

    pub(super) fn venue_funding_sample(
        &self,
        now_ms: u64,
    ) -> Option<crate::strategy::basis_core::FundingClockSample> {
        super::market_meta::join_leg_funding_samples(
            self.primary.try_read_funding_sample(now_ms),
            self.hedge.try_read_funding_sample(now_ms),
            now_ms,
            self.cfg.market_meta.max_funding_sample_age_ms,
            self.cfg.market_meta.funding_settlement_sync_tol_ms,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn dispatch_passive_leg1_exit(
        &mut self,
        first_leg: LegRole,
        first_buy: bool,
        qty: Decimal,
        passive_px: Decimal,
        reduce_only: bool,
        effective_exit_bp: f64,
        now_ms: u64,
        sample_now: &impl Fn() -> u64,
        mut live_fx_sample: Option<&mut super::exec::entry::Sample<'_>>,
        pre_dispatch: Option<PassivePreDispatch<'_>>,
        out_primary_price_scale: &mut Decimal,
        out_decision_fx: &mut Option<super::FxQuote>,
    ) -> Result<(VenueOrderResult, Option<SupervisedSecondBook>, u64)> {
        let mut exit_guard = pre_dispatch.map(|pd| super::exec::entry::ExitGuard {
            decision_now_ms: now_ms,
            sample: live_fx_sample.as_deref_mut(),
            raw_primary: pd.raw_primary,
            primary: pd.eval_primary,
            hedge: pd.hedge,
            decision_fx_scales: pd.fx_scales,
            plan: pd.plan,
            out_primary_price_scale: &mut *out_primary_price_scale,
            out_decision_fx: &mut *out_decision_fx,
        });
        let gate = match exit_guard.as_mut() {
            Some(g) => super::exec::entry::DispatchGate::VoluntaryExit(g),
            None => super::exec::entry::DispatchGate::None,
        };
        let initial = self
            .dispatch_leg(
                first_leg,
                OrderPurpose::PassiveExit,
                first_buy,
                qty,
                passive_px,
                OrderTimeInForce::PostOnly,
                reduce_only,
                now_ms,
                gate,
            )
            .await?;
        let primary_price_scale = *out_primary_price_scale;
        let was_resting = initial.status == VenueOrderStatus::Resting;
        let had_order_id = initial.exchange_order_id.is_some();
        let wait_started = Instant::now();
        let second_leg = first_leg.other();
        let primary = &self.primary;
        let hedge = &self.hedge;
        let audit = self.audit().clone();
        let cfg = &self.cfg;
        let core = &mut self.core;
        let book_order = &mut self.book_order;
        let mut last_supervised: Option<SupervisedSecondBook> = None;
        let mut on_second_book = |obs_ms: u64, book: NormalizedLegBook| {
            let order = super::exec::metrics::observe_supervised_leg_book(
                core, book_order, second_leg, obs_ms, &book,
            );
            last_supervised = Some((book, order, obs_ms));
        };
        let primary_is_buy = (first_leg == LegRole::Primary) == first_buy;
        let mut check_live_fx = |obs_ms: u64| -> Option<Decimal> {
            if !audit.requires_cross_stablecoin_peg {
                return Some(*out_primary_price_scale);
            }
            let Some(sample_fn) = live_fx_sample.as_deref_mut() else {
                return Some(*out_primary_price_scale);
            };
            let live = sample_fn(&audit);
            let fx_now = live.now_ms.max(obs_ms);
            match cfg.resolve_fx(true, live.fx, fx_now) {
                Ok(fx) if !fx.parity_fallback => {
                    let sided = fx.for_primary_side(primary_is_buy);
                    *out_primary_price_scale = sided;
                    *out_decision_fx = live.fx;
                    Some(sided)
                }
                _ => {
                    *out_decision_fx = None;
                    None
                }
            }
        };
        let settled = settle_resting_passive_leg1(
            primary,
            hedge,
            first_leg,
            initial,
            first_buy,
            qty,
            passive_px,
            reduce_only,
            primary_price_scale,
            self.cfg.passive_exit_wait_ms,
            self.passive_reconcile_at
                .map(|due| (due, &mut self.truncated_passive_end)),
            effective_exit_bp,
            self.cfg.passive_exit_cancel_edge_floor_bps,
            now_ms,
            sample_now,
            &mut on_second_book,
            audit
                .requires_cross_stablecoin_peg
                .then_some(&mut check_live_fx as &mut (dyn FnMut(u64) -> Option<Decimal> + Send)),
        )
        .await?;
        // Model the displaced account observation, including the measured
        // cancel/terminal tail. A slow settlement that already spans the
        // original wait needs no additional delay.
        if let (Some(end), Some(due)) = (&mut self.truncated_passive_end, self.passive_reconcile_at)
        {
            let settled_at = Instant::now();
            if settled_at < *end {
                *end += settled_at.saturating_duration_since(due.max(wait_started));
            }
        }
        let wait_elapsed_ms = u64::try_from(wait_started.elapsed().as_millis()).unwrap_or(u64::MAX);
        let mut passive_end_ms = sample_now().max(now_ms.saturating_add(wait_elapsed_ms));
        if let Some((_, _, obs_ms)) = last_supervised {
            passive_end_ms = passive_end_ms.max(obs_ms);
        }
        if audit.requires_cross_stablecoin_peg && was_resting && settled.filled_qty > Decimal::ZERO
        {
            let _ = check_live_fx(passive_end_ms);
        }
        // If the first order ID arrived while supervising, retain it for recovery
        // even without a terminal. result_record writes an unresolved acceptance.
        let terminal = !matches!(
            settled.status,
            VenueOrderStatus::UncertainTimeout | VenueOrderStatus::Resting
        );
        if was_resting && (terminal || (!had_order_id && settled.exchange_order_id.is_some())) {
            self.journal_terminal(&settled, passive_end_ms)?;
        }
        Ok((settled, last_supervised, passive_end_ms))
    }
}

/// Inputs for [`prepare_passive_leg1_price`].
pub(crate) struct PassivePriceInputs<'a> {
    pub(crate) first_leg: LegRole,
    pub(crate) first_buy: bool,
    pub(crate) first_book: &'a NormalizedLegBook,
    pub(crate) second_book: &'a NormalizedLegBook,
    pub(crate) primary_price_scale: Decimal,
    pub(crate) tick: Option<Decimal>,
    pub(crate) improve_inside_spread: bool,
    pub(crate) exit_bp: f64,
}

#[must_use]
pub(crate) fn prepare_passive_leg1_price(inp: PassivePriceInputs<'_>) -> Decimal {
    let scale = if inp.primary_price_scale > Decimal::ZERO {
        inp.primary_price_scale
    } else {
        Decimal::ONE
    };
    let sec_touch_raw = if inp.first_buy {
        inp.second_book.bid_px
    } else {
        inp.second_book.ask_px
    };
    let sec_touch_in_first = match inp.first_leg {
        LegRole::Primary => sec_touch_raw / scale,
        LegRole::Hedge => sec_touch_raw * scale,
    };
    compute_passive_post_only_price(
        inp.first_buy,
        inp.first_book,
        sec_touch_in_first,
        inp.tick,
        inp.improve_inside_spread,
        inp.exit_bp,
    )
}

/// Dispatch the resting supervision helper across `(Primary, Hedge)` generic ports.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn settle_resting_passive_leg1<P: VenuePort, H: VenuePort>(
    primary: &P,
    hedge: &H,
    first_leg: LegRole,
    initial: VenueOrderResult,
    first_buy: bool,
    qty: Decimal,
    passive_px: Decimal,
    reduce_only: bool,
    primary_price_scale: Decimal,
    wait_ms: u64,
    reconcile_at: Option<(Instant, &mut Option<Instant>)>,
    exit_bp: f64,
    cancel_edge_floor_bps: f64,
    now_ms: u64,
    sample_now: &impl Fn() -> u64,
    on_second_book: &mut impl FnMut(u64, NormalizedLegBook),
    live_fx: Option<&mut (dyn FnMut(u64) -> Option<Decimal> + Send)>,
) -> Result<VenueOrderResult> {
    if initial.status != VenueOrderStatus::Resting {
        return Ok(initial);
    }
    let req = VenueOrderReq {
        client_order_id: initial.client_order_id.clone(),
        is_buy: first_buy,
        qty,
        limit_price: passive_px,
        tif: OrderTimeInForce::PostOnly,
        reduce_only,
    };
    match first_leg {
        LegRole::Primary => {
            supervise_resting_passive_leg1_observed(
                primary,
                hedge,
                initial,
                &req,
                first_leg,
                primary_price_scale,
                wait_ms,
                reconcile_at,
                exit_bp,
                cancel_edge_floor_bps,
                now_ms,
                sample_now,
                on_second_book,
                live_fx,
            )
            .await
        }
        LegRole::Hedge => {
            supervise_resting_passive_leg1_observed(
                hedge,
                primary,
                initial,
                &req,
                first_leg,
                primary_price_scale,
                wait_ms,
                reconcile_at,
                exit_bp,
                cancel_edge_floor_bps,
                now_ms,
                sample_now,
                on_second_book,
                live_fx,
            )
            .await
        }
    }
}

/// Compute a strictly non-crossing passive Post-Only quote price in Leg-1's native currency.
///
/// When `improve_inside_spread` is enabled and `tick` is known, steps inside wide spreads up to
/// `1 tick` shy of the opposite Leg-1 touch while preserving `target_edge_bp` against Leg-2's
/// touch (expressed in Leg-1's native currency).
#[must_use]
pub(crate) fn compute_passive_post_only_price(
    is_buy: bool,
    first_book: &NormalizedLegBook,
    second_touch_in_first_ccy: Decimal,
    tick: Option<Decimal>,
    improve_inside_spread: bool,
    target_edge_bp: f64,
) -> Decimal {
    let join_px = if is_buy {
        first_book.bid_px
    } else {
        first_book.ask_px
    };
    if !improve_inside_spread
        || first_book.bid_px <= Decimal::ZERO
        || first_book.ask_px <= first_book.bid_px
        || second_touch_in_first_ccy <= Decimal::ZERO
        || !target_edge_bp.is_finite()
    {
        return join_px;
    }
    let Some(tick) = tick.filter(|t| *t > Decimal::ZERO) else {
        return join_px;
    };
    let Some(edge_frac) = Decimal::from_f64_retain(target_edge_bp / 10_000.0) else {
        return join_px;
    };

    if is_buy {
        let max_non_cross = first_book.ask_px - tick;
        if max_non_cross <= first_book.bid_px {
            return join_px;
        }
        let denom = Decimal::ONE + edge_frac;
        if denom <= Decimal::ZERO {
            return join_px;
        }
        let econ_cap = second_touch_in_first_ccy / denom;
        let raw = max_non_cross.min(econ_cap).max(first_book.bid_px);
        let units = (raw / tick).round_dp_with_strategy(0, RoundingStrategy::ToNegativeInfinity);
        let q = (units * tick).normalize();
        if q >= first_book.bid_px && q < first_book.ask_px {
            q
        } else {
            join_px
        }
    } else {
        let min_non_cross = first_book.bid_px + tick;
        if min_non_cross >= first_book.ask_px {
            return join_px;
        }
        let denom = Decimal::ONE - edge_frac;
        if denom <= Decimal::ZERO {
            return join_px;
        }
        let econ_floor = second_touch_in_first_ccy / denom;
        let raw = min_non_cross.max(econ_floor).min(first_book.ask_px);
        let units = (raw / tick).round_dp_with_strategy(0, RoundingStrategy::ToPositiveInfinity);
        let q = (units * tick).normalize();
        if q <= first_book.ask_px && q > first_book.bid_px {
            q
        } else {
            join_px
        }
    }
}

/// Supervise a resting `PostOnly` Leg-1 exit order until it fills passively, gets fast-canceled
/// on hedge-leg edge degradation, or reaches `wait_ms`, then authoritatively verify terminal state.
#[allow(clippy::too_many_arguments)]
#[cfg(test)]
pub(crate) async fn supervise_resting_passive_leg1<F: VenuePort, S: VenuePort>(
    first_port: &F,
    second_port: &S,
    initial: VenueOrderResult,
    req: &VenueOrderReq,
    first_leg: LegRole,
    primary_price_scale: Decimal,
    wait_ms: u64,
    exit_bp: f64,
    cancel_edge_floor_bps: f64,
    now_ms: u64,
) -> Result<VenueOrderResult> {
    let mut noop = |_: u64, _: NormalizedLegBook| {};
    supervise_resting_passive_leg1_observed(
        first_port,
        second_port,
        initial,
        req,
        first_leg,
        primary_price_scale,
        wait_ms,
        None,
        exit_bp,
        cancel_edge_floor_bps,
        now_ms,
        &|| now_ms,
        &mut noop,
        None,
    )
    .await
}

/// Both lookup paths classify quantities against exchange-reported original size.
/// Also bind each update to our order and never roll back an observed partial fill.
fn observe_passive_receipt(
    req: &VenueOrderReq,
    progress: &mut VenueOrderResult,
    update: VenueOrderResult,
) -> Option<VenueOrderResult> {
    let oid = progress.exchange_order_id.as_deref();
    if !super::dispatch::response_matches(req, oid, &update)
        || update.filled_qty < progress.filled_qty
    {
        return Some(VenueOrderResult {
            status: VenueOrderStatus::UncertainTimeout,
            reason: Some("passive_contradictory_receipt".into()),
            ..progress.clone()
        });
    }
    if update.status == VenueOrderStatus::Resting {
        *progress = update;
        None
    } else {
        Some(update)
    }
}

#[allow(clippy::too_many_arguments)]
async fn supervise_resting_passive_leg1_observed<F: VenuePort, S: VenuePort>(
    first_port: &F,
    second_port: &S,
    mut initial: VenueOrderResult,
    req: &VenueOrderReq,
    first_leg: LegRole,
    primary_price_scale: Decimal,
    wait_ms: u64,
    reconcile_at: Option<(Instant, &mut Option<Instant>)>,
    exit_bp: f64,
    cancel_edge_floor_bps: f64,
    now_ms: u64,
    sample_now: &impl Fn() -> u64,
    on_second_book: &mut impl FnMut(u64, NormalizedLegBook),
    mut live_fx: Option<&mut (dyn FnMut(u64) -> Option<Decimal> + Send)>,
) -> Result<VenueOrderResult> {
    if initial.status != VenueOrderStatus::Resting {
        return Ok(initial);
    }
    let mut scale = if primary_price_scale > Decimal::ZERO {
        primary_price_scale
    } else {
        Decimal::ONE
    };
    let threshold_bp = exit_bp - cancel_edge_floor_bps;
    let mut limit_common = match first_leg {
        LegRole::Primary => req.limit_price.checked_mul(scale).unwrap_or(Decimal::ZERO),
        LegRole::Hedge => req.limit_price,
    };
    let started = Instant::now();
    let configured = started + Duration::from_millis(wait_ms);
    let deadline = reconcile_at
        .as_ref()
        .map_or(configured, |(due, _)| (*due).min(configured));
    let mut next_terminal_poll = if first_port.has_fast_terminal_feed() {
        started + Duration::from_millis(PASSIVE_TERMINAL_POLL_INTERVAL_MS)
    } else {
        started
    };
    let mut next_rest_book_poll = started;
    let mut cancel_reason = "alo_wait_expired";
    let has_fast_book = second_port.has_fast_book_feed();
    let mut terminal_poll = None;
    let mut book_poll = None;

    loop {
        let loop_now = Instant::now();
        let elapsed_ms = u64::try_from(loop_now.saturating_duration_since(started).as_millis())
            .unwrap_or(u64::MAX);
        let live_now_ms = sample_now().max(now_ms.saturating_add(elapsed_ms));
        if let Some(update) =
            first_port.try_poll_passive_terminal_fast(req, initial.exchange_order_id.as_deref())
            && let Some(term) = observe_passive_receipt(req, &mut initial, update)
        {
            return Ok(term);
        }
        if loop_now >= deadline {
            if deadline < configured {
                if let Some((_, end)) = reconcile_at {
                    *end = Some(configured);
                }
                cancel_reason = "alo_reconcile_due";
                tracing::info!(wait_ms, elapsed_ms, "pair_basis_passive_reconcile_due");
            }
            break;
        }
        if let Some(check_fx) = live_fx.as_deref_mut() {
            let Some(live_scale) = check_fx(live_now_ms) else {
                cancel_reason = "alo_fx_untrusted";
                break;
            };
            scale = live_scale;
            limit_common = match first_leg {
                LegRole::Primary => {
                    let Some(scaled_limit) = req.limit_price.checked_mul(scale) else {
                        cancel_reason = "alo_fx_untrusted";
                        break;
                    };
                    scaled_limit
                }
                LegRole::Hedge => req.limit_price,
            };
        }

        if has_fast_book {
            let book_now_ms = sample_now().max(live_now_ms);
            let Some(book) = second_port.try_read_fast_book(book_now_ms) else {
                cancel_reason = "alo_book_stale";
                break;
            };
            let obs_ms = sample_now().max(book_now_ms);
            let remaining_qty = (req.qty - initial.filled_qty).max(Decimal::ZERO);
            let allow = hedge_book_allows_exit(
                &book,
                first_leg,
                scale,
                req.is_buy,
                limit_common,
                remaining_qty,
                threshold_bp,
            );
            on_second_book(obs_ms, book);
            if !allow {
                cancel_reason = "alo_edge_below_floor";
                break;
            }
        } else if book_poll.is_none() && loop_now >= next_rest_book_poll {
            next_rest_book_poll =
                loop_now + Duration::from_millis(PASSIVE_REST_BOOK_POLL_INTERVAL_MS);
            book_poll = Some(second_port.fetch_book(live_now_ms));
        }

        if terminal_poll.is_none() && loop_now >= next_terminal_poll {
            next_terminal_poll =
                loop_now + Duration::from_millis(PASSIVE_TERMINAL_POLL_INTERVAL_MS);
            // Own only this poll's ID. A fast update may supply a previously absent
            // ID while the REST query is still in flight.
            let oid = initial.exchange_order_id.clone();
            terminal_poll = Some(Box::pin(async move {
                first_port
                    .query_passive_terminal_urgent(req, oid.as_deref())
                    .await
            }));
        }
        // These read futures stay in flight between ticks. A slow response cannot
        // delay the fast-feed checks or move the configured cancel deadline.
        let next_tick = (loop_now + Duration::from_millis(PASSIVE_EDGE_TICK_MS)).min(deadline);
        tokio::select! {
            result = poll_opt(&mut terminal_poll) =>
            {
                terminal_poll = None;
                next_terminal_poll = next_terminal_poll
                    .max(Instant::now() + Duration::from_millis(PASSIVE_TERMINAL_POLL_INTERVAL_MS));
                if let Ok(Some(update)) = result
                    && let Some(term) = observe_passive_receipt(req, &mut initial, update)
                {
                    return Ok(term);
                }
            }
            result = poll_opt(&mut book_poll) =>
            {
                book_poll = None;
                next_rest_book_poll = next_rest_book_poll
                    .max(Instant::now() + Duration::from_millis(PASSIVE_REST_BOOK_POLL_INTERVAL_MS));
                let allow = match result {
                    Ok(book) => {
                        let post_elapsed = u64::try_from(
                            Instant::now().saturating_duration_since(started).as_millis(),
                        )
                        .unwrap_or(u64::MAX);
                        let obs_ms = sample_now().max(now_ms.saturating_add(post_elapsed));
                        if let Some(check_fx) = live_fx.as_deref_mut() {
                            let Some(live_scale) = check_fx(obs_ms) else {
                                on_second_book(obs_ms, book);
                                cancel_reason = "alo_fx_untrusted";
                                break;
                            };
                            scale = live_scale;
                            limit_common = match first_leg {
                                LegRole::Primary => {
                                    let Some(scaled_limit) = req.limit_price.checked_mul(scale)
                                    else {
                                        on_second_book(obs_ms, book);
                                        cancel_reason = "alo_fx_untrusted";
                                        break;
                                    };
                                    scaled_limit
                                }
                                LegRole::Hedge => req.limit_price,
                            };
                        }
                        let remaining_qty = (req.qty - initial.filled_qty).max(Decimal::ZERO);
                        let allow = hedge_book_allows_exit(
                            &book,
                            first_leg,
                            scale,
                            req.is_buy,
                            limit_common,
                            remaining_qty,
                            threshold_bp,
                        );
                        on_second_book(obs_ms, book);
                        allow
                    }
                    Err(_) => false,
                };
                if !allow {
                    cancel_reason = "alo_edge_below_floor";
                    break;
                }
            }
            _ = tokio::time::sleep_until(next_tick) => {}
        }
    }
    drop(terminal_poll);
    drop(book_poll);

    let cancel_ok = first_port
        .cancel_order(&req.client_order_id, initial.exchange_order_id.as_deref())
        .await
        .is_ok();
    for delay_ms in POST_CANCEL_POLL_BACKOFF_MS {
        if delay_ms > 0 {
            tokio::time::sleep(Duration::from_millis(delay_ms)).await;
        }
        if let Some(update) =
            first_port.try_poll_passive_terminal_fast(req, initial.exchange_order_id.as_deref())
            && let Some(term) = observe_passive_receipt(req, &mut initial, update)
        {
            return Ok(term);
        }
        if let Ok(Some(update)) = first_port
            .query_passive_terminal_urgent(req, initial.exchange_order_id.as_deref())
            .await
            && let Some(term) = observe_passive_receipt(req, &mut initial, update)
        {
            return Ok(term);
        }
    }

    Ok(VenueOrderResult {
        status: VenueOrderStatus::UncertainTimeout,
        reason: Some(format!(
            "passive_post_cancel_unverified(reason={cancel_reason},cancel_ok={cancel_ok})"
        )),
        ..initial
    })
}

async fn poll_opt<F: std::future::Future + Unpin>(opt: &mut Option<F>) -> F::Output {
    match opt.as_mut() {
        Some(fut) => fut.await,
        None => std::future::pending().await,
    }
}

#[cfg(test)]
#[path = "pair_basis_passive_tests.rs"]
mod tests;
