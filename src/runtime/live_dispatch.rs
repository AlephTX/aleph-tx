//! Shared consuming-typestate dispatch and fixed-point/basis-point conversion helpers
//! for [`crate::runtime::live_gateway::LiveVenueGateway`] and live trading runners.

use crate::runtime::live_gateway::LiveVenueGateway;
use aleph_domain::{
    Bps, Clock, LatencyTrace, MonotonicNs, PriceTicks, SizeLots, VenueId, VenueMarketId,
};
use aleph_exec::{
    CancelledOrRejected, DispatchedOrder, DraftIntent, ExecutionIntentKind,
    ExposureReservationLedger, JournaledIntent, OmsSide, OmsTimeInForce, PreTradeRiskPipeline,
    RiskBlockReason, RiskReservedIntent,
};
use anyhow::{Result, bail, ensure};
use rust_decimal::prelude::{FromPrimitive, ToPrimitive};
use rust_decimal::{Decimal, RoundingStrategy};
use std::future::Future;
use std::sync::Arc;

/// Convert discrete [`PriceTicks`] and `tick_size` into an exact [`Decimal`] limit price.
pub fn price_ticks_to_decimal(ticks: PriceTicks, tick_size: Decimal) -> Result<Decimal> {
    ensure!(
        tick_size > Decimal::ZERO,
        "tick_size must be > 0 (got {tick_size})"
    );
    ensure!(
        ticks.is_positive(),
        "price_ticks must be > 0 (got {})",
        ticks.get()
    );
    Decimal::from(ticks.get())
        .checked_mul(tick_size)
        .ok_or_else(|| anyhow::anyhow!("price_ticks * tick_size overflow"))
}

/// Convert a positive [`Decimal`] price into [`PriceTicks`] at `tick_size` granularity.
pub fn decimal_to_price_ticks(
    price: Decimal,
    tick_size: Decimal,
    round_up: bool,
) -> Result<PriceTicks> {
    ensure!(
        tick_size > Decimal::ZERO,
        "tick_size must be > 0 (got {tick_size})"
    );
    ensure!(price > Decimal::ZERO, "price must be > 0 (got {price})");
    let ratio = price
        .checked_div(tick_size)
        .ok_or_else(|| anyhow::anyhow!("price / tick_size overflow"))?;
    let rounded = if ratio.fract().is_zero() {
        ratio
    } else if round_up {
        ratio.round_dp_with_strategy(0, RoundingStrategy::ToPositiveInfinity)
    } else {
        ratio.round_dp_with_strategy(0, RoundingStrategy::ToNegativeInfinity)
    };
    let ticks = rounded
        .to_i64()
        .ok_or_else(|| anyhow::anyhow!("price ticks out of i64 range ({rounded})"))?;
    ensure!(ticks > 0, "quantized price_ticks must be > 0 (got {ticks})");
    Ok(PriceTicks::new(ticks))
}

/// Convert discrete [`SizeLots`] and `lot_size` into an exact [`Decimal`] base quantity.
pub fn size_lots_to_decimal(lots: SizeLots, lot_size: Decimal) -> Result<Decimal> {
    ensure!(
        lot_size > Decimal::ZERO,
        "lot_size must be > 0 (got {lot_size})"
    );
    ensure!(!lots.is_zero(), "size_lots must be > 0");
    Decimal::from(lots.get())
        .checked_mul(lot_size)
        .ok_or_else(|| anyhow::anyhow!("size_lots * lot_size overflow"))
}

/// Convert a positive [`Decimal`] base quantity into floored [`SizeLots`] at `lot_size` granularity.
pub fn decimal_to_size_lots(qty: Decimal, lot_size: Decimal) -> Result<SizeLots> {
    ensure!(
        lot_size > Decimal::ZERO,
        "lot_size must be > 0 (got {lot_size})"
    );
    ensure!(qty > Decimal::ZERO, "qty must be > 0 (got {qty})");
    let ratio = qty
        .checked_div(lot_size)
        .ok_or_else(|| anyhow::anyhow!("qty / lot_size overflow"))?;
    let floored = if ratio.fract().is_zero() {
        ratio
    } else {
        ratio.round_dp_with_strategy(0, RoundingStrategy::ToZero)
    };
    let lots = floored
        .to_u64()
        .ok_or_else(|| anyhow::anyhow!("size lots out of u64 range ({floored})"))?;
    ensure!(lots > 0, "quantized size_lots must be > 0");
    Ok(SizeLots::new(lots))
}

/// Apply a signed [`Bps`] offset (`price * (1 + bps / 10_000)`) in exact [`Decimal`] arithmetic.
pub fn apply_bps_to_decimal(price: Decimal, bps: Bps) -> Result<Decimal> {
    ensure!(price > Decimal::ZERO, "price must be > 0 (got {price})");
    ensure!(bps.is_finite(), "bps must be finite");
    let bps_dec = Decimal::from_f64(bps.get())
        .ok_or_else(|| anyhow::anyhow!("bps not representable as Decimal: {}", bps.get()))?;
    let frac = bps_dec / Decimal::from(10_000);
    let mult = Decimal::ONE
        .checked_add(frac)
        .ok_or_else(|| anyhow::anyhow!("bps multiplier overflow"))?;
    ensure!(mult > Decimal::ZERO, "bps multiplier must remain > 0");
    price
        .checked_mul(mult)
        .ok_or_else(|| anyhow::anyhow!("price * bps multiplier overflow"))
}

/// Compute signed basis-point difference `(price - reference) / reference * 10_000`.
#[must_use]
pub fn bps_between_prices(price: Decimal, reference: Decimal) -> Option<Bps> {
    if reference <= Decimal::ZERO || price <= Decimal::ZERO {
        return None;
    }
    let ratio = ((price - reference) / reference).to_f64()?;
    Bps::from_ratio(ratio)
}

/// [`Clock`] adapter offsetting monotonic timestamps relative to a process start baseline
/// so [`DraftIntent::reserve_risk`] shares the runner's monotonic timeline without clock regression.
#[derive(Clone)]
pub struct RelativeMonotonicClock<'a, C: Clock> {
    inner: &'a C,
    started_mono_ns: u64,
}

impl<'a, C: Clock> RelativeMonotonicClock<'a, C> {
    #[must_use]
    pub fn new(inner: &'a C, started_mono_ns: u64) -> Self {
        Self {
            inner,
            started_mono_ns,
        }
    }
}

impl<C: Clock> Clock for RelativeMonotonicClock<'_, C> {
    fn now_unix_ns(&self) -> u64 {
        self.inner.now_unix_ns()
    }

    fn now_monotonic_ns(&self) -> MonotonicNs {
        MonotonicNs(
            self.inner
                .now_monotonic_ns()
                .0
                .saturating_sub(self.started_mono_ns),
        )
    }
}

/// Hard fat-finger ceiling (`500 bps` = 5%) enforced on typed live-dispatch slippage bounds.
pub const MAX_DISPATCH_SLIPPAGE_BPS: f64 = 500.0;

/// Compute conservative projected USD exposure `(existing_abs_base + add_abs_base) * max(order_px, ref_px)`.
///
/// Fails closed to [`f64::INFINITY`] on negative inputs, `Decimal` overflow, non-positive
/// reference valuation when base exposure is non-zero, or non-finite `f64` conversion so
/// [`PreTradeRiskPipeline`] blocks malformed or fat-fingered valuation inputs.
#[must_use]
pub fn conservative_projected_exposure_usd(
    existing_abs_base: Decimal,
    add_abs_base: Decimal,
    order_px: Decimal,
    ref_px: Decimal,
) -> f64 {
    if existing_abs_base < Decimal::ZERO
        || add_abs_base < Decimal::ZERO
        || order_px < Decimal::ZERO
        || ref_px < Decimal::ZERO
    {
        return f64::INFINITY;
    }
    let Some(total_base) = existing_abs_base.checked_add(add_abs_base) else {
        return f64::INFINITY;
    };
    if total_base > Decimal::ZERO && ref_px <= Decimal::ZERO {
        return f64::INFINITY;
    }
    let val_px = order_px.max(ref_px);
    if total_base > Decimal::ZERO && val_px <= Decimal::ZERO {
        return f64::INFINITY;
    }
    let Some(notional_dec) = total_base.checked_mul(val_px) else {
        return f64::INFINITY;
    };
    match notional_dec.to_f64() {
        Some(v) if v.is_finite() && v >= 0.0 => v,
        _ => f64::INFINITY,
    }
}

/// Compute conservative projected USD exposure `total_abs_base * max(order_px, ref_px)` in `f64`,
/// failing closed to [`f64::INFINITY`] on any non-finite, negative, or non-positive valuation
/// with positive base exposure.
#[must_use]
pub fn conservative_projected_exposure_f64(total_abs_base: f64, order_px: f64, ref_px: f64) -> f64 {
    if !total_abs_base.is_finite()
        || total_abs_base < 0.0
        || !order_px.is_finite()
        || order_px < 0.0
        || !ref_px.is_finite()
        || ref_px < 0.0
    {
        return f64::INFINITY;
    }
    if total_abs_base > 0.0 && ref_px <= 0.0 {
        return f64::INFINITY;
    }
    let val_px = order_px.max(ref_px);
    if total_abs_base > 0.0 && val_px <= 0.0 {
        return f64::INFINITY;
    }
    let prod = total_abs_base * val_px;
    if prod.is_finite() && prod >= 0.0 {
        prod
    } else {
        f64::INFINITY
    }
}

/// Inputs required to construct a typed [`DraftIntent`] and acquire a [`RiskReservedIntent`].
pub struct TypestateDraftParams {
    pub client_id: String,
    pub venue_id: VenueId,
    pub market_id: VenueMarketId,
    pub side: OmsSide,
    pub time_in_force: OmsTimeInForce,
    pub reduce_only: bool,
    pub price_ticks: PriceTicks,
    pub lots: SizeLots,
    pub tick_size: Decimal,
    pub lot_size: Decimal,
    pub slippage_bps: Bps,
    pub intent_kind: ExecutionIntentKind,
    pub projected_exposure_usd: f64,
    pub daily_loss_breached: bool,
    pub dms_valid: bool,
    pub rate_budget_allowed: bool,
    pub trace: LatencyTrace,
}

/// Build [`DraftIntent`] from typed [`PriceTicks`]/[`SizeLots`]/[`Bps`] and reserve risk + exposure.
pub fn build_and_reserve_intent<C: Clock>(
    params: TypestateDraftParams,
    risk: &mut PreTradeRiskPipeline,
    ledger: &Arc<ExposureReservationLedger>,
    clock: &C,
) -> Result<RiskReservedIntent, (CancelledOrRejected, RiskBlockReason)> {
    let price = match price_ticks_to_decimal(params.price_ticks, params.tick_size) {
        Ok(p) => p,
        Err(err) => {
            return Err((
                CancelledOrRejected {
                    client_id: params.client_id,
                    reason: format!("invalid_price_ticks:{err}"),
                    released_lots: SizeLots::ZERO,
                },
                RiskBlockReason::ExposureCapExceeded,
            ));
        }
    };
    let qty = match size_lots_to_decimal(params.lots, params.lot_size) {
        Ok(q) => q,
        Err(err) => {
            return Err((
                CancelledOrRejected {
                    client_id: params.client_id,
                    reason: format!("invalid_size_lots:{err}"),
                    released_lots: SizeLots::ZERO,
                },
                RiskBlockReason::ExposureCapExceeded,
            ));
        }
    };
    if !params.slippage_bps.is_finite()
        || params.slippage_bps.get() < 0.0
        || params.slippage_bps.get() > MAX_DISPATCH_SLIPPAGE_BPS
    {
        return Err((
            CancelledOrRejected {
                client_id: params.client_id,
                reason: format!("invalid_slippage_bps:{}", params.slippage_bps.get()),
                released_lots: SizeLots::ZERO,
            },
            RiskBlockReason::ExposureCapExceeded,
        ));
    }
    DraftIntent {
        client_id: params.client_id,
        venue_id: params.venue_id,
        market_id: params.market_id,
        side: params.side,
        time_in_force: params.time_in_force,
        reduce_only: params.reduce_only,
        price,
        qty,
        lots: params.lots,
        intent_kind: params.intent_kind,
        projected_exposure_usd: params.projected_exposure_usd,
        trace: params.trace,
    }
    .reserve_risk(
        risk,
        ledger,
        params.daily_loss_breached,
        params.dms_valid,
        params.rate_budget_allowed,
        clock,
    )
}

/// Dispatch a consuming [`JournaledIntent`] through an async venue submit future and return
/// the armed [`DispatchedOrder`] alongside the raw transport outcome without auto-releasing the
/// ledger guard on error, allowing callers to retain reservations across uncertain responses.
pub async fn dispatch_journaled_with_transport_outcome_async<C, T, E, Fut>(
    intent: JournaledIntent,
    gateway: Option<&LiveVenueGateway<C>>,
    trace: &mut LatencyTrace,
    clock: &C,
    submit_fut: Fut,
) -> (DispatchedOrder, std::result::Result<T, E>)
where
    C: Clock + 'static,
    Fut: Future<Output = std::result::Result<T, E>>,
{
    let res = submit_fut.await;
    if res.is_ok() {
        trace.set_venue_ack(clock.now_monotonic_ns());
        if let Some(gw) = gateway {
            gw.record_stage_trace(trace);
        }
    }
    (intent.into_dispatched(clock.now_monotonic_ns()), res)
}

/// Dispatch a consuming [`JournaledIntent`] through an async venue submit future, recording stage
/// latency on `gateway` and guaranteeing RAII [`ReleaseGuard`] rollback via [`CancelledOrRejected`]
/// on any transport failure, rejection, or cancellation.
pub async fn dispatch_journaled_with_transport_async<C, T, E, Fut>(
    intent: JournaledIntent,
    gateway: Option<&LiveVenueGateway<C>>,
    trace: &mut LatencyTrace,
    clock: &C,
    submit_fut: Fut,
) -> Result<(DispatchedOrder, T), (CancelledOrRejected, E)>
where
    C: Clock + 'static,
    E: std::fmt::Display,
    Fut: Future<Output = std::result::Result<T, E>>,
{
    let res = submit_fut.await;
    if res.is_ok() {
        trace.set_venue_ack(clock.now_monotonic_ns());
        if let Some(gw) = gateway {
            gw.record_stage_trace(trace);
        }
    }
    match res {
        Ok(val) => Ok((intent.into_dispatched(clock.now_monotonic_ns()), val)),
        Err(err) => {
            let cancelled = intent.rollback(format!("transport_dispatch_failed:{err}"));
            Err((cancelled, err))
        }
    }
}

/// Ensure a live-dispatch `Bps` slippage bound is finite and valid, defaulting to `0.0 bps`.
#[must_use]
pub fn sanitize_slippage_bps(bps: f64) -> Bps {
    Bps::try_new(bps).unwrap_or(Bps::ZERO)
}

/// Default exposure ledger capacity in discrete lots (`100_000_000` lots) when exact notional
/// caps are enforced by [`PreTradeRiskPipeline`] and [`ExposureReservationLedger`] tracks lot balance.
pub fn default_live_exposure_ledger() -> Arc<ExposureReservationLedger> {
    Arc::new(ExposureReservationLedger::new(SizeLots::new(
        1_000_000_000_000_000_000,
    )))
}

/// Helper returning `anyhow::Error` from a `(CancelledOrRejected, anyhow::Error)` failure.
pub fn rollback_to_anyhow<E: Into<anyhow::Error>>(
    res: Result<(DispatchedOrder, impl Sized), (CancelledOrRejected, E)>,
) -> Result<DispatchedOrder> {
    match res {
        Ok((dispatched, _)) => Ok(dispatched),
        Err((cancelled, err)) => {
            let _ = cancelled;
            bail!(err.into())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aleph_domain::VirtualClock;

    #[test]
    fn newtype_decimal_and_bps_conversions_are_exact() {
        let tick = Decimal::new(1, 2); // 0.01
        let lot = Decimal::new(1, 3); // 0.001

        let ticks = decimal_to_price_ticks(Decimal::new(10_025, 2), tick, false).unwrap();
        assert_eq!(ticks, PriceTicks::new(10_025));
        assert_eq!(
            price_ticks_to_decimal(ticks, tick).unwrap(),
            Decimal::new(10_025, 2)
        );

        let lots = decimal_to_size_lots(Decimal::new(1_250, 3), lot).unwrap();
        assert_eq!(lots, SizeLots::new(1_250));
        assert_eq!(
            size_lots_to_decimal(lots, lot).unwrap(),
            Decimal::new(1_250, 3)
        );

        // Rounding bounds: buy rounds down, sell/protective buy rounds up.
        assert_eq!(
            decimal_to_price_ticks(Decimal::new(10_001, 3), tick, false).unwrap(),
            PriceTicks::new(1_000)
        );
        assert_eq!(
            decimal_to_price_ticks(Decimal::new(10_001, 3), tick, true).unwrap(),
            PriceTicks::new(1_001)
        );

        let slip = Bps::try_new(25.0).unwrap(); // +25 bps = +0.25%
        let adjusted = apply_bps_to_decimal(Decimal::new(10_000, 2), slip).unwrap();
        assert_eq!(adjusted, Decimal::new(10_025, 2));

        let measured = bps_between_prices(adjusted, Decimal::new(10_000, 2)).unwrap();
        assert!((measured.get() - 25.0).abs() < 1e-12);
    }

    #[tokio::test]
    async fn dispatch_journaled_with_transport_releases_exposure_on_error_and_drop() {
        let clock = VirtualClock::new(1_800_000_000_000);
        let ledger = Arc::new(ExposureReservationLedger::new(SizeLots::new(500)));
        let mut risk = PreTradeRiskPipeline::new(10_000.0).unwrap();
        let dir =
            std::env::temp_dir().join(format!("aleph_dispatch_test_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let jpath = dir.join("j.ndjson");
        let mut journal = aleph_exec::ExecutionJournal::open_and_check_restart(&jpath).unwrap();
        journal
            .write_session_start("arcus", "test", "NVDA-USD", aleph_domain::JournalNs(1))
            .unwrap();

        let reserved = build_and_reserve_intent(
            TypestateDraftParams {
                client_id: "cid-err".into(),
                venue_id: VenueId::ARCUS,
                market_id: VenueMarketId(1),
                side: OmsSide::Buy,
                time_in_force: OmsTimeInForce::Alo,
                reduce_only: false,
                price_ticks: PriceTicks::new(10_000),
                lots: SizeLots::new(40),
                tick_size: Decimal::new(1, 2),
                lot_size: Decimal::new(1, 2),
                slippage_bps: Bps::ZERO,
                intent_kind: ExecutionIntentKind::RiskIncreasingEntry,
                projected_exposure_usd: 40.0,
                daily_loss_breached: false,
                dms_valid: true,
                rate_budget_allowed: true,
                trace: LatencyTrace::new(),
            },
            &mut risk,
            &ledger,
            &clock,
        )
        .unwrap();
        assert_eq!(ledger.reserved_lots(), SizeLots::new(40));

        let journaled = reserved
            .journal_with_kind(
                &mut journal,
                "arcus",
                aleph_domain::JournalNs(2),
                Some("test"),
            )
            .unwrap();

        let mut trace = LatencyTrace::new();
        let err = dispatch_journaled_with_transport_async(
            journaled,
            None::<&LiveVenueGateway<VirtualClock>>,
            &mut trace,
            &clock,
            async { Err::<(), anyhow::Error>(anyhow::anyhow!("venue rejected")) },
        )
        .await
        .unwrap_err();
        assert_eq!(err.0.released_lots, SizeLots::new(40));
        assert_eq!(ledger.reserved_lots(), SizeLots::ZERO);

        // Also test future cancellation / timeout mid-flight: RAII Drop releases reserved lots!
        let reserved2 = build_and_reserve_intent(
            TypestateDraftParams {
                client_id: "cid-timeout".into(),
                venue_id: VenueId::ARCUS,
                market_id: VenueMarketId(1),
                side: OmsSide::Sell,
                time_in_force: OmsTimeInForce::Ioc,
                reduce_only: true,
                price_ticks: PriceTicks::new(10_000),
                lots: SizeLots::new(25),
                tick_size: Decimal::new(1, 2),
                lot_size: Decimal::new(1, 2),
                slippage_bps: Bps::ZERO,
                intent_kind: ExecutionIntentKind::ReduceOnlyExit,
                projected_exposure_usd: 25.0,
                daily_loss_breached: false,
                dms_valid: true,
                rate_budget_allowed: true,
                trace: LatencyTrace::new(),
            },
            &mut risk,
            &ledger,
            &clock,
        )
        .unwrap();
        assert_eq!(ledger.reserved_lots(), SizeLots::new(25));
        let journaled2 = reserved2
            .journal_with_kind(
                &mut journal,
                "arcus",
                aleph_domain::JournalNs(3),
                Some("test"),
            )
            .unwrap();
        let mut trace2 = LatencyTrace::new();
        let timed_out = tokio::time::timeout(
            std::time::Duration::from_millis(5),
            dispatch_journaled_with_transport_async(
                journaled2,
                None::<&LiveVenueGateway<VirtualClock>>,
                &mut trace2,
                &clock,
                async {
                    tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                    Ok::<(), anyhow::Error>(())
                },
            ),
        )
        .await;
        assert!(timed_out.is_err());
        assert_eq!(ledger.reserved_lots(), SizeLots::ZERO);

        // Uncertain outcome dispatch keeps reservation armed on Err until caller explicitly releases.
        let reserved3 = build_and_reserve_intent(
            TypestateDraftParams {
                client_id: "cid-uncertain".into(),
                venue_id: VenueId::ARCUS,
                market_id: VenueMarketId(1),
                side: OmsSide::Buy,
                time_in_force: OmsTimeInForce::Alo,
                reduce_only: false,
                price_ticks: PriceTicks::new(10_000),
                lots: SizeLots::new(40),
                tick_size: Decimal::new(1, 2),
                lot_size: Decimal::new(1, 2),
                slippage_bps: Bps::ZERO,
                intent_kind: ExecutionIntentKind::RiskIncreasingEntry,
                projected_exposure_usd: 40.0,
                daily_loss_breached: false,
                dms_valid: true,
                rate_budget_allowed: true,
                trace: LatencyTrace::new(),
            },
            &mut risk,
            &ledger,
            &clock,
        )
        .unwrap();
        let journaled3 = reserved3
            .journal_with_kind(
                &mut journal,
                "arcus",
                aleph_domain::JournalNs(4),
                Some("test"),
            )
            .unwrap();
        let mut trace3 = LatencyTrace::new();
        let (disp_uncertain, outcome) = dispatch_journaled_with_transport_outcome_async(
            journaled3,
            None::<&LiveVenueGateway<VirtualClock>>,
            &mut trace3,
            &clock,
            async { Err::<(), anyhow::Error>(anyhow::anyhow!("timeout ambiguous")) },
        )
        .await;
        assert!(outcome.is_err());
        assert_eq!(ledger.reserved_lots(), SizeLots::new(40));
        let _ = disp_uncertain.release_terminal("reconciled_terminal");
        assert_eq!(ledger.reserved_lots(), SizeLots::ZERO);

        drop(journal);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn default_live_exposure_ledger_supports_scale_7_and_scale_12_reservations() {
        let ledger = default_live_exposure_ledger();
        assert!(ledger.max_lots().get() >= 1_000_000_000_000_000_000);
        let mut risk = PreTradeRiskPipeline::new(10_000.0).unwrap();
        let vclock = VirtualClock::new(1_000);
        let rel = RelativeMonotonicClock::new(&vclock, 1_000);
        for (idx, (qty, step)) in [
            (Decimal::new(250, 1), Decimal::new(1, 7)),
            (Decimal::new(304, 4), Decimal::new(1, 12)),
        ]
        .into_iter()
        .enumerate()
        {
            let _reserved = build_and_reserve_intent(
                TypestateDraftParams {
                    client_id: format!("s{idx}"),
                    venue_id: VenueId::ARCUS,
                    market_id: VenueMarketId(16),
                    side: OmsSide::Buy,
                    time_in_force: OmsTimeInForce::Ioc,
                    reduce_only: false,
                    price_ticks: PriceTicks::new(10_000),
                    lots: decimal_to_size_lots(qty, step).unwrap(),
                    tick_size: Decimal::new(1, 2),
                    lot_size: step,
                    slippage_bps: Bps::ZERO,
                    intent_kind: ExecutionIntentKind::RiskIncreasingEntry,
                    projected_exposure_usd: 20.0,
                    daily_loss_breached: false,
                    dms_valid: true,
                    rate_budget_allowed: true,
                    trace: LatencyTrace::new(),
                },
                &mut risk,
                &ledger,
                &rel,
            )
            .unwrap();
        }
    }

    #[test]
    fn build_and_reserve_intent_rejects_invalid_or_excessive_slippage_bps() {
        let ledger = default_live_exposure_ledger();
        let mut risk = PreTradeRiskPipeline::new(10_000.0).unwrap();
        let vclock = VirtualClock::new(1_000);
        let rel = RelativeMonotonicClock::new(&vclock, 1_000);
        for bad_bps in [
            Bps(f64::NAN),
            Bps(-1.0),
            Bps(MAX_DISPATCH_SLIPPAGE_BPS + 0.1),
        ] {
            let err = build_and_reserve_intent(
                TypestateDraftParams {
                    client_id: "bad-slip".into(),
                    venue_id: VenueId::ARCUS,
                    market_id: VenueMarketId(16),
                    side: OmsSide::Buy,
                    time_in_force: OmsTimeInForce::Ioc,
                    reduce_only: false,
                    price_ticks: PriceTicks::new(10_000),
                    lots: SizeLots::new(10),
                    tick_size: Decimal::new(1, 2),
                    lot_size: Decimal::new(1, 2),
                    slippage_bps: bad_bps,
                    intent_kind: ExecutionIntentKind::RiskIncreasingEntry,
                    projected_exposure_usd: 20.0,
                    daily_loss_breached: false,
                    dms_valid: true,
                    rate_budget_allowed: true,
                    trace: LatencyTrace::new(),
                },
                &mut risk,
                &ledger,
                &rel,
            )
            .unwrap_err();
            assert!(err.0.reason.starts_with("invalid_slippage_bps:"));
            assert_eq!(ledger.reserved_lots(), SizeLots::ZERO);
        }
    }

    #[test]
    fn conservative_projected_exposure_values_at_ref_px_and_fails_closed_on_overflow() {
        // Fat-finger low limit price ($1) with $100 reference price must value at $100.
        let exp = conservative_projected_exposure_usd(
            Decimal::ONE,
            Decimal::ONE,
            Decimal::ONE,
            Decimal::from(100),
        );
        assert!((exp - 200.0).abs() < 1e-9);

        // Limit price higher than ref_px uses limit price.
        let exp_hi = conservative_projected_exposure_usd(
            Decimal::ZERO,
            Decimal::from(2),
            Decimal::from(150),
            Decimal::from(100),
        );
        assert!((exp_hi - 300.0).abs() < 1e-9);

        // Overflow, negative inputs, and zero valuation with non-zero size fail closed to +inf.
        assert!(
            conservative_projected_exposure_usd(
                Decimal::MAX,
                Decimal::ONE,
                Decimal::from(100),
                Decimal::from(100),
            )
            .is_infinite()
        );
        assert!(
            conservative_projected_exposure_usd(
                Decimal::MAX,
                Decimal::ZERO,
                Decimal::from(2),
                Decimal::from(2),
            )
            .is_infinite()
        );
        assert!(
            conservative_projected_exposure_usd(
                Decimal::ZERO,
                Decimal::ONE,
                Decimal::ZERO,
                Decimal::ZERO,
            )
            .is_infinite()
        );
        assert!(
            conservative_projected_exposure_usd(
                Decimal::ZERO,
                Decimal::from(10),
                Decimal::ONE,
                Decimal::ZERO,
            )
            .is_infinite()
        );
        assert!(
            conservative_projected_exposure_usd(
                Decimal::ZERO,
                Decimal::ONE,
                Decimal::from(10),
                Decimal::from(-1),
            )
            .is_infinite()
        );

        // f64 counterpart: values at max(order_px, ref_px) and fails closed on NaN/inf/negative/zero ref_px.
        assert!((conservative_projected_exposure_f64(2.0, 1.0, 100.0) - 200.0).abs() < 1e-9);
        assert!(conservative_projected_exposure_f64(1.0, 100.0, f64::NAN).is_infinite());
        assert!(conservative_projected_exposure_f64(1.0, 100.0, f64::INFINITY).is_infinite());
        assert!(conservative_projected_exposure_f64(1.0, 100.0, -5.0).is_infinite());
        assert!(conservative_projected_exposure_f64(1.0, 0.0, 0.0).is_infinite());
        assert!(conservative_projected_exposure_f64(10.0, 1.0, 0.0).is_infinite());
        assert!(conservative_projected_exposure_f64(f64::MAX, 2.0, 2.0).is_infinite());
    }
}
