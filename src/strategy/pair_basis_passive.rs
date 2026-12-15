//! Exchange-agnostic Post-Only (`Alo`) passive exit pricing and resting-order supervision
//! for [`super::PairBasisCoordinator`].
//!
//! Operates strictly over [`VenuePort`] with zero exchange-specific imports so any venue pair
//! supporting `PostOnly` (e.g., `TradeXYZ <-> Entropy`, `Arcus <-> TradeXYZ`, `BULK <-> TradeXYZ`)
//! can capture spread + maker fees on normal convergence exits while fast-canceling on live
//! hedge-leg edge degradation and fail-closing if post-cancel terminal state cannot be verified.
use super::{PairBasisCoordinator, scale_book_prices};
use crate::runtime::venue_port::{
    LegRole, OrderTimeInForce, VenueOrderReq, VenueOrderResult, VenueOrderStatus, VenuePort,
};
use crate::strategy::basis_core::NormalizedLegBook;
use crate::strategy::pair_basis::ids::OrderPurpose;
use crate::strategy::track02_allocator::passive_leg1_net_edge_bps;
use anyhow::Result;
use rust_decimal::{Decimal, RoundingStrategy};
use std::time::Duration;
use tokio::time::Instant;

const PASSIVE_EDGE_TICK_MS: u64 = 20;
const PASSIVE_TERMINAL_POLL_INTERVAL_MS: u64 = 300;
const PASSIVE_REST_BOOK_POLL_INTERVAL_MS: u64 = 250;
const POST_CANCEL_POLL_BACKOFF_MS: [u64; 6] = [0, 50, 100, 200, 300, 400];

impl<P: VenuePort, H: VenuePort> PairBasisCoordinator<P, H> {
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn dispatch_passive_leg1_exit(
        &mut self,
        first_leg: LegRole,
        first_buy: bool,
        qty: Decimal,
        reduce_only: bool,
        first_book: &NormalizedLegBook,
        second_book: &NormalizedLegBook,
        primary_price_scale: Decimal,
        effective_exit_bp: f64,
        now_ms: u64,
    ) -> Result<VenueOrderResult> {
        let first_ref = if first_buy {
            first_book.ask_px
        } else {
            first_book.bid_px
        };
        let tick = match first_leg {
            LegRole::Primary => self.primary.price_tick_at(first_ref),
            LegRole::Hedge => self.hedge.price_tick_at(first_ref),
        };
        let passive_px = prepare_passive_leg1_price(PassivePriceInputs {
            first_leg,
            first_buy,
            first_book,
            second_book,
            primary_price_scale,
            tick,
            improve_inside_spread: self.cfg.passive_exit_improve_inside_spread,
            exit_bp: effective_exit_bp,
        });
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
                None,
            )
            .await?;
        let was_resting = initial.status == VenueOrderStatus::Resting;
        let wait_started = Instant::now();
        let settled = settle_resting_passive_leg1(
            &self.primary,
            &self.hedge,
            first_leg,
            initial,
            first_buy,
            qty,
            passive_px,
            reduce_only,
            primary_price_scale,
            self.cfg.passive_exit_wait_ms,
            effective_exit_bp,
            self.cfg.passive_exit_cancel_edge_floor_bps,
            now_ms,
        )
        .await?;
        if was_resting
            && !matches!(
                settled.status,
                VenueOrderStatus::UncertainTimeout | VenueOrderStatus::Resting
            )
        {
            let settled_ms = now_ms.saturating_add(
                u64::try_from(wait_started.elapsed().as_millis()).unwrap_or(u64::MAX),
            );
            self.journal_terminal(&settled, settled_ms)?;
        }
        Ok(settled)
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
    exit_bp: f64,
    cancel_edge_floor_bps: f64,
    now_ms: u64,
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
            supervise_resting_passive_leg1(
                primary,
                hedge,
                initial,
                &req,
                first_leg,
                primary_price_scale,
                wait_ms,
                exit_bp,
                cancel_edge_floor_bps,
                now_ms,
            )
            .await
        }
        LegRole::Hedge => {
            supervise_resting_passive_leg1(
                hedge,
                primary,
                initial,
                &req,
                first_leg,
                primary_price_scale,
                wait_ms,
                exit_bp,
                cancel_edge_floor_bps,
                now_ms,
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
        let factor = Decimal::ONE + edge_frac;
        if factor <= Decimal::ZERO {
            return join_px;
        }
        let econ_floor = second_touch_in_first_ccy * factor;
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
    if initial.status != VenueOrderStatus::Resting {
        return Ok(initial);
    }
    let scale = if primary_price_scale > Decimal::ZERO {
        primary_price_scale
    } else {
        Decimal::ONE
    };
    let oid = initial.exchange_order_id.as_deref();
    let threshold_bp = exit_bp - cancel_edge_floor_bps;
    let limit_common = match first_leg {
        LegRole::Primary => req.limit_price * scale,
        LegRole::Hedge => req.limit_price,
    };
    let started = Instant::now();
    let deadline = started + Duration::from_millis(wait_ms);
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
        let live_now_ms = now_ms.saturating_add(elapsed_ms);
        if let Some(term) = first_port.try_poll_order_terminal_fast(&req.client_order_id, oid)
            && term.status != VenueOrderStatus::Resting
        {
            return Ok(term);
        }
        if loop_now >= deadline {
            break;
        }

        if has_fast_book {
            let Some(book) = second_port.try_read_fast_book(live_now_ms) else {
                cancel_reason = "alo_book_stale";
                break;
            };
            if !hedge_book_allows_exit(
                book,
                first_leg,
                scale,
                req.is_buy,
                limit_common,
                threshold_bp,
            ) {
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
            terminal_poll = Some(first_port.query_order_terminal(&req.client_order_id, oid));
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
                if let Ok(Some(term)) = result && term.status != VenueOrderStatus::Resting {
                    return Ok(term);
                }
            }
            result = poll_opt(&mut book_poll) =>
            {
                book_poll = None;
                next_rest_book_poll = next_rest_book_poll
                    .max(Instant::now() + Duration::from_millis(PASSIVE_REST_BOOK_POLL_INTERVAL_MS));
                if !result.is_ok_and(|book| {
                    hedge_book_allows_exit(book, first_leg, scale, req.is_buy, limit_common, threshold_bp)
                }) {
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
        .cancel_order(&req.client_order_id, oid)
        .await
        .is_ok();
    for delay_ms in POST_CANCEL_POLL_BACKOFF_MS {
        if delay_ms > 0 {
            tokio::time::sleep(Duration::from_millis(delay_ms)).await;
        }
        if let Some(term) = first_port.try_poll_order_terminal_fast(&req.client_order_id, oid)
            && term.status != VenueOrderStatus::Resting
        {
            return Ok(term);
        }
        if let Ok(Some(term)) = first_port
            .query_order_terminal(&req.client_order_id, oid)
            .await
            && term.status != VenueOrderStatus::Resting
        {
            return Ok(term);
        }
    }

    Ok(VenueOrderResult {
        client_order_id: req.client_order_id.clone(),
        exchange_order_id: initial.exchange_order_id,
        status: VenueOrderStatus::UncertainTimeout,
        filled_qty: Decimal::ZERO,
        avg_fill_price: None,
        reason: Some(format!(
            "passive_post_cancel_unverified(reason={cancel_reason},cancel_ok={cancel_ok})"
        )),
    })
}

async fn poll_opt<F: std::future::Future + Unpin>(opt: &mut Option<F>) -> F::Output {
    match opt.as_mut() {
        Some(fut) => fut.await,
        None => std::future::pending().await,
    }
}

fn hedge_book_allows_exit(
    raw: NormalizedLegBook,
    first_leg: LegRole,
    scale: Decimal,
    first_buy: bool,
    limit_common: Decimal,
    threshold_bp: f64,
) -> bool {
    let common = match first_leg {
        LegRole::Primary => Ok(raw),
        LegRole::Hedge => scale_book_prices(&raw, scale),
    };
    common.is_ok_and(|book| {
        passive_leg1_net_edge_bps(first_buy, limit_common, &book, 0.0)
            .is_some_and(|edge| edge >= threshold_bp)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::venue_port::adapters::{SimOrderOutcome, SimVenuePort};
    use crate::runtime::venue_port::{VenueKind, VenueMarketSpec};
    use std::str::FromStr;

    fn d(s: &str) -> Decimal {
        Decimal::from_str(s).expect("decimal")
    }

    fn mk_spec(venue: VenueKind, market: &str) -> VenueMarketSpec {
        VenueMarketSpec {
            venue,
            market: market.into(),
            asset_class: "equity".into(),
            tier: "growth".into(),
            settlement_currency: Some("USDC".into()),
            maker_fee_bps: 0.30,
            taker_fee_bps: 0.90,
            maker_delay_ms: 0,
            taker_delay_ms: 0,
            step_size: d("0.01"),
            min_order_size: d("0.01"),
            min_order_notional_usd: 10.0,
            shm_exchange_id: None,
            shm_symbol_id: None,
        }
    }

    fn mk_book(ts_ms: u64, bid: &str, ask: &str) -> NormalizedLegBook {
        NormalizedLegBook {
            source_ms: ts_ms,
            receipt_ms: ts_ms,
            bid_px: d(bid),
            bid_sz: d("10"),
            ask_px: d(ask),
            ask_sz: d("10"),
            bids: vec![(d(bid), d("10"))],
            asks: vec![(d(ask), d("10"))],
        }
    }

    #[tokio::test]
    async fn passive_wait_throttles_rest_polling_and_advances_live_clock() {
        let p = SimVenuePort::new(mk_spec(VenueKind::TradeXyz, "xyz:MU"), 500.0).unwrap();
        let h = SimVenuePort::new(mk_spec(VenueKind::Entropy, "io:MU"), 500.0).unwrap();
        let t0 = 1_797_300_000_000_u64;
        h.set_book(mk_book(t0, "99.98", "100.00"));
        p.push_outcome(SimOrderOutcome::RestUntilCanceled {
            fill_on_cancel_ratio: Decimal::ZERO,
        });
        let req = VenueOrderReq {
            client_order_id: "po-throttle".into(),
            is_buy: false,
            qty: d("0.20"),
            limit_price: d("100.01"),
            tif: OrderTimeInForce::PostOnly,
            reduce_only: true,
        };
        let initial = p.submit_order(&req).await.unwrap();
        assert_eq!(initial.status, VenueOrderStatus::Resting);

        // Over a 100 ms wait without private WS, async terminal lookup must fire at most ONCE
        // during the wait loop (+1 post-cancel verification = <= 2 total), never 5+ (20 ms storm).
        let res = supervise_resting_passive_leg1(
            &p,
            &h,
            initial,
            &req,
            LegRole::Primary,
            Decimal::ONE,
            100,
            0.0,
            0.5,
            t0,
        )
        .await
        .unwrap();
        assert_eq!(res.status, VenueOrderStatus::Rejected);
        assert_eq!(p.cancel_calls(), 1);
        assert!(
            p.terminal_queries() <= 2,
            "expected <= 2 throttled terminal queries (1 wait + 1 post-cancel), got {}",
            p.terminal_queries()
        );
        assert!(
            h.book_queries() <= 1,
            "expected <= 1 throttled REST book query during 100 ms wait, got {}",
            h.book_queries()
        );
    }

    #[tokio::test]
    async fn passive_wait_cancels_fail_closed_when_fast_book_goes_stale_with_advancing_clock() {
        let p = SimVenuePort::new(mk_spec(VenueKind::TradeXyz, "xyz:MU"), 500.0).unwrap();
        let h = SimVenuePort::new(mk_spec(VenueKind::Entropy, "io:MU"), 500.0).unwrap();
        let t0 = 1_797_300_000_000_u64;
        h.set_book(mk_book(t0, "99.98", "100.00"));
        h.set_fast_book_max_age_ms(Some(35)); // SHM expires after 35 ms if receipt_ms stays at t0
        p.push_outcome(SimOrderOutcome::RestUntilCanceled {
            fill_on_cancel_ratio: Decimal::ZERO,
        });
        let req = VenueOrderReq {
            client_order_id: "po-stale".into(),
            is_buy: false,
            qty: d("0.20"),
            limit_price: d("100.01"),
            tif: OrderTimeInForce::PostOnly,
            reduce_only: true,
        };
        let initial = p.submit_order(&req).await.unwrap();

        let started = Instant::now();
        let res = supervise_resting_passive_leg1(
            &p,
            &h,
            initial,
            &req,
            LegRole::Primary,
            Decimal::ONE,
            500,
            0.0,
            0.5,
            t0,
        )
        .await
        .unwrap();
        let elapsed = started.elapsed();
        assert_eq!(res.status, VenueOrderStatus::Rejected);
        assert_eq!(p.cancel_calls(), 1);
        assert_eq!(
            h.book_queries(),
            0,
            "stale SHM must fail-closed without hammering HTTP fetch_book"
        );
        assert!(
            h.last_book_now_ms().unwrap_or(0) > t0,
            "supervision clock must advance beyond entry t0"
        );
        assert!(
            elapsed < Duration::from_millis(300),
            "stale SHM should cancel early instead of waiting full 500 ms (took {:?})",
            elapsed
        );
    }

    struct DelayedPort<'a> {
        sim: &'a SimVenuePort,
        terminal_delay: Duration,
        book_delay: Duration,
        cancel_times: std::sync::Mutex<Vec<tokio::time::Instant>>,
        fast_terminal: Option<(tokio::time::Instant, VenueOrderResult)>,
    }

    impl<'a> DelayedPort<'a> {
        fn new(sim: &'a SimVenuePort) -> Self {
            Self {
                sim,
                terminal_delay: Duration::ZERO,
                book_delay: Duration::ZERO,
                cancel_times: std::sync::Mutex::new(Vec::new()),
                fast_terminal: None,
            }
        }
    }

    #[async_trait::async_trait]
    impl VenuePort for DelayedPort<'_> {
        fn spec(&self) -> &VenueMarketSpec {
            self.sim.spec()
        }

        async fn fetch_book(&self, now_ms: u64) -> Result<NormalizedLegBook> {
            tokio::time::sleep(self.book_delay).await;
            self.sim.fetch_book(now_ms).await
        }

        async fn fetch_account(
            &self,
            now_ms: u64,
        ) -> Result<crate::runtime::venue_port::VenueAccountState> {
            self.sim.fetch_account(now_ms).await
        }

        async fn submit_order(&self, req: &VenueOrderReq) -> Result<VenueOrderResult> {
            self.sim.submit_order(req).await
        }

        async fn cancel_all(&self) -> Result<usize> {
            self.sim.cancel_all().await
        }

        fn has_fast_book_feed(&self) -> bool {
            self.sim.has_fast_book_feed()
        }

        fn try_read_fast_book(&self, now_ms: u64) -> Option<NormalizedLegBook> {
            self.sim.try_read_fast_book(now_ms)
        }

        fn has_fast_terminal_feed(&self) -> bool {
            self.fast_terminal.is_some()
        }

        fn try_poll_order_terminal_fast(
            &self,
            _client_order_id: &str,
            _exchange_order_id: Option<&str>,
        ) -> Option<VenueOrderResult> {
            self.fast_terminal
                .as_ref()
                .filter(|(at, _)| tokio::time::Instant::now() >= *at)
                .map(|(_, result)| result.clone())
        }

        async fn cancel_order(&self, cid: &str, oid: Option<&str>) -> Result<()> {
            self.cancel_times
                .lock()
                .unwrap()
                .push(tokio::time::Instant::now());
            self.sim.cancel_order(cid, oid).await
        }

        async fn query_order_terminal(
            &self,
            cid: &str,
            oid: Option<&str>,
        ) -> Result<Option<VenueOrderResult>> {
            let pending = self.cancel_times.lock().unwrap().is_empty();
            if pending {
                tokio::time::sleep(self.terminal_delay).await;
            }
            self.sim.query_order_terminal(cid, oid).await
        }
    }

    fn supervised_request() -> VenueOrderReq {
        VenueOrderReq {
            client_order_id: "synthetic-supervisor".into(),
            is_buy: false,
            qty: d("0.20"),
            limit_price: d("100.01"),
            tif: OrderTimeInForce::PostOnly,
            reduce_only: true,
        }
    }

    async fn run_delayed_supervisor(
        p: &DelayedPort<'_>,
        h: &DelayedPort<'_>,
        now_ms: u64,
        wait_ms: u64,
    ) -> VenueOrderResult {
        p.sim.push_outcome(SimOrderOutcome::RestUntilCanceled {
            fill_on_cancel_ratio: Decimal::ZERO,
        });
        let req = supervised_request();
        let initial = p.submit_order(&req).await.unwrap();
        assert_eq!(initial.status, VenueOrderStatus::Resting);
        supervise_resting_passive_leg1(
            p,
            h,
            initial,
            &req,
            LegRole::Primary,
            Decimal::ONE,
            wait_ms,
            0.0,
            0.5,
            now_ms,
        )
        .await
        .unwrap()
    }

    #[tokio::test(start_paused = true)]
    async fn passive_supervisor_slow_terminal_cannot_hide_expiring_fast_hedge_book() {
        let primary = SimVenuePort::new(mk_spec(VenueKind::TradeXyz, "xyz:MU"), 500.0).unwrap();
        let hedge = SimVenuePort::new(mk_spec(VenueKind::Entropy, "io:MU"), 500.0).unwrap();
        let now_ms = 1_797_300_000_000_u64;
        hedge.set_book(mk_book(now_ms, "99.98", "100.00"));
        hedge.set_fast_book_max_age_ms(Some(35));
        let mut p = DelayedPort::new(&primary);
        p.terminal_delay = Duration::from_millis(450);
        let h = DelayedPort::new(&hedge);
        let start = tokio::time::Instant::now();

        let result = run_delayed_supervisor(&p, &h, now_ms, 120).await;

        assert_eq!(result.status, VenueOrderStatus::Rejected);
        let cancellations = p.cancel_times.lock().unwrap();
        assert_eq!(cancellations.len(), 1);
        assert_eq!(cancellations[0] - start, Duration::from_millis(40));
        assert_eq!(primary.terminal_queries(), 1);
        assert_eq!(hedge.book_queries(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn passive_supervisor_slow_rest_book_cannot_slip_the_wait_deadline() {
        let primary = SimVenuePort::new(mk_spec(VenueKind::TradeXyz, "xyz:MU"), 500.0).unwrap();
        let hedge = SimVenuePort::new(mk_spec(VenueKind::Entropy, "io:MU"), 500.0).unwrap();
        let now_ms = 1_797_300_000_000_u64;
        hedge.set_book(mk_book(now_ms, "99.98", "100.00"));
        let p = DelayedPort::new(&primary);
        let mut h = DelayedPort::new(&hedge);
        h.book_delay = Duration::from_millis(500);
        let start = tokio::time::Instant::now();

        let result = run_delayed_supervisor(&p, &h, now_ms, 100).await;

        assert_eq!(result.status, VenueOrderStatus::Rejected);
        let cancellations = p.cancel_times.lock().unwrap();
        assert_eq!(cancellations.len(), 1);
        assert_eq!(cancellations[0] - start, Duration::from_millis(100));
        assert_eq!(hedge.book_queries(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn passive_supervisor_observes_fast_terminal_while_rest_book_is_in_flight() {
        let primary = SimVenuePort::new(mk_spec(VenueKind::TradeXyz, "xyz:MU"), 500.0).unwrap();
        let hedge = SimVenuePort::new(mk_spec(VenueKind::Entropy, "io:MU"), 500.0).unwrap();
        let now_ms = 1_797_300_000_000_u64;
        hedge.set_book(mk_book(now_ms, "99.98", "100.00"));
        let mut p = DelayedPort::new(&primary);
        let mut h = DelayedPort::new(&hedge);
        h.book_delay = Duration::from_millis(500);
        let start = tokio::time::Instant::now();
        let order = supervised_request();
        let terminal = VenueOrderResult {
            client_order_id: order.client_order_id,
            exchange_order_id: None,
            status: VenueOrderStatus::Filled,
            filled_qty: order.qty,
            avg_fill_price: Some(order.limit_price),
            reason: None,
        };
        p.fast_terminal = Some((start + Duration::from_millis(60), terminal.clone()));

        let result = run_delayed_supervisor(&p, &h, now_ms, 120).await;

        assert_eq!(result, terminal);
        assert_eq!(
            tokio::time::Instant::now() - start,
            Duration::from_millis(60)
        );
        assert!(p.cancel_times.lock().unwrap().is_empty());
        assert_eq!(primary.terminal_queries(), 0);
        assert_eq!(hedge.book_queries(), 0);
    }
}
