use crate::order_budget::SharedPortfolioGrossLedger;
use crate::runtime::live_gateway::{LiveGatewayBackend, LiveGatewayOp};
use crate::strategy::sequential_basis::{EntropyLighterConfig, SequentialBasisEngine};
use crate::transport::http_rest::RestOutcome;
use aleph_domain::{Clock, SystemClock, VenueId, VenueMarketId};
use aleph_exec::{GatewayError, ReconcileSnapshot};
use anyhow::Result;
use async_trait::async_trait;
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;

pub(in crate::runtime::runners) struct NoopLiveGatewayBackend {
    pub(in crate::runtime::runners) venue_id: VenueId,
    pub(in crate::runtime::runners) clock: SystemClock,
}

#[async_trait]
impl LiveGatewayBackend for NoopLiveGatewayBackend {
    async fn execute_http_op(&self, _op: &LiveGatewayOp, _trace: [u64; 7]) -> RestOutcome {
        RestOutcome::Rejected {
            status: 501,
            message: "direct leg executors handle REST dispatch".to_owned(),
        }
    }

    async fn reconcile_open_orders(
        &self,
        market_id: VenueMarketId,
    ) -> Result<ReconcileSnapshot, GatewayError> {
        let now_ns = self.clock.now_unix_ns();
        Ok(ReconcileSnapshot {
            venue_id: self.venue_id,
            market_id,
            observed_unix_ns: now_ns,
            open_orders: Vec::new(),
            fill_watermark_unix_ns: now_ns,
        })
    }
}

pub(in crate::runtime::runners) fn portfolio_slot_id(cfg: &EntropyLighterConfig) -> String {
    format!("{}:{}", cfg.hl_coin, cfg.lighter_market_id)
}

pub(crate) fn compute_slot_gross_components(
    engine: &SequentialBasisEngine,
    ref_px: f64,
) -> Option<(f64, f64)> {
    let filled_qty = (engine.inv_entropy().abs() + engine.inv_lighter().abs())
        .to_f64()
        .unwrap_or(f64::NAN);
    let reserved_qty = engine
        .oms()
        .total_reserved_qty(None, None)
        .max(Decimal::ZERO)
        .to_f64()
        .unwrap_or(f64::NAN);
    if !filled_qty.is_finite() || !reserved_qty.is_finite() {
        tracing::error!(
            filled_qty,
            reserved_qty,
            "non-finite slot quantities when computing portfolio gross components; preserving prior ledger slot"
        );
        return None;
    }
    if (filled_qty > 0.0 || reserved_qty > 0.0) && (!ref_px.is_finite() || ref_px <= 0.0) {
        tracing::error!(
            ref_px,
            filled_qty,
            reserved_qty,
            "invalid ref_px while holding filled or reserved exposure; refusing to overwrite portfolio ledger slot with zero"
        );
        return None;
    }
    if filled_qty == 0.0 && reserved_qty == 0.0 {
        return Some((0.0, 0.0));
    }
    let filled_gross_usd = filled_qty * ref_px;
    let in_flight_gross_usd = reserved_qty * ref_px;
    if !filled_gross_usd.is_finite() || !in_flight_gross_usd.is_finite() {
        tracing::error!(
            ref_px,
            filled_qty,
            reserved_qty,
            filled_gross_usd,
            in_flight_gross_usd,
            "non-finite portfolio gross notional; preserving prior ledger slot"
        );
        return None;
    }
    Some((filled_gross_usd, in_flight_gross_usd))
}

pub(in crate::runtime::runners) fn sync_portfolio_ledger(
    portfolio: Option<&(SharedPortfolioGrossLedger, String, f64)>,
    engine: &SequentialBasisEngine,
    ref_px: f64,
    now_ms: u64,
) {
    let Some((ledger, slot_id, _)) = portfolio else {
        return;
    };
    let Some((filled_gross_usd, in_flight_gross_usd)) =
        compute_slot_gross_components(engine, ref_px)
    else {
        return;
    };
    if let Err(err) = ledger.sync_slot_gross(slot_id, filled_gross_usd, in_flight_gross_usd, now_ms)
    {
        tracing::warn!(error = %err, slot_id, "failed to sync shared portfolio gross ledger");
    }
}

pub(in crate::runtime::runners) fn check_and_reserve_portfolio_entry(
    portfolio: &(SharedPortfolioGrossLedger, String, f64),
    engine: &SequentialBasisEngine,
    qty: Decimal,
    limit_price: Decimal,
    oracle_price: Decimal,
    now_ms: u64,
) -> Result<Option<&'static str>> {
    let (ledger, slot_id, cap_usd) = portfolio;
    let ref_px = limit_price
        .to_f64()
        .filter(|v| v.is_finite() && *v > 0.0)
        .unwrap_or_else(|| oracle_price.to_f64().unwrap_or(f64::NAN));
    if !ref_px.is_finite() || ref_px <= 0.0 {
        tracing::error!(
            slot_id = slot_id.as_str(),
            ref_px,
            limit_price = %limit_price,
            oracle_price = %oracle_price,
            "invalid ref_px at portfolio cap reservation; blocking entry fail-closed"
        );
        return Ok(Some("portfolio_cap_invalid_ref_px"));
    }

    let filled_qty = (engine.inv_entropy().abs() + engine.inv_lighter().abs())
        .to_f64()
        .unwrap_or(f64::NAN);
    let prior_reserved_qty = (engine.oms().total_reserved_qty(None, None) - qty)
        .max(Decimal::ZERO)
        .to_f64()
        .unwrap_or(f64::NAN);
    let candidate_qty = qty.max(Decimal::ZERO).to_f64().unwrap_or(f64::NAN);
    if !filled_qty.is_finite() || !prior_reserved_qty.is_finite() || !candidate_qty.is_finite() {
        tracing::error!(
            slot_id = slot_id.as_str(),
            filled_qty,
            prior_reserved_qty,
            candidate_qty,
            "non-finite quantities at portfolio cap reservation; blocking entry fail-closed"
        );
        return Ok(Some("portfolio_cap_invalid_ref_px"));
    }

    let current_filled_gross_usd = filled_qty * ref_px;
    let add_gross_usd = (prior_reserved_qty + 2.0 * candidate_qty) * ref_px;
    if !current_filled_gross_usd.is_finite() || !add_gross_usd.is_finite() {
        tracing::error!(
            slot_id = slot_id.as_str(),
            ref_px,
            current_filled_gross_usd,
            add_gross_usd,
            "non-finite portfolio cap reservation notionals; blocking entry fail-closed"
        );
        return Ok(Some("portfolio_cap_invalid_ref_px"));
    }

    if !ledger
        .try_reserve_entry(
            slot_id,
            current_filled_gross_usd,
            add_gross_usd,
            *cap_usd,
            now_ms,
        )?
        .is_allowed()
    {
        return Ok(Some("portfolio_cap_blocked"));
    }

    Ok(None)
}

pub(in crate::runtime::runners) fn init_verified_portfolio_slot(
    ledger: &SharedPortfolioGrossLedger,
    slot_id: &str,
    flat_start_verified: bool,
    now_ms: u64,
) -> Result<()> {
    anyhow::ensure!(
        flat_start_verified,
        "refusing to reset SharedPortfolioGrossLedger slot '{slot_id}' without verified flat venues"
    );
    ledger.sync_slot_gross(slot_id, 0.0, 0.0, now_ms)?;
    Ok(())
}

pub(in crate::runtime::runners) fn open_verified_portfolio_ledger(
    cfg: &EntropyLighterConfig,
    flat_start_verified: bool,
    now_ms: u64,
) -> Result<Option<(SharedPortfolioGrossLedger, String, f64)>> {
    match (
        &cfg.portfolio_cap.ledger_path,
        cfg.portfolio_cap.max_gross_notional_usd,
    ) {
        (Some(path), Some(cap_usd)) => {
            let ledger = SharedPortfolioGrossLedger::open(path)?;
            let slot_id = portfolio_slot_id(cfg);
            init_verified_portfolio_slot(&ledger, &slot_id, flat_start_verified, now_ms)?;
            Ok(Some((ledger, slot_id, cap_usd)))
        }
        _ => Ok(None),
    }
}

/// Fetch Lighter hourly funding rate (bps) once, observing any HTTP 405 / WAF error.
pub(crate) async fn fetch_lighter_funding_waf_aware(
    handles: &super::venues::LiveHandles,
    now_ms: u64,
) -> Option<f64> {
    if handles.ws.waf_breaker.is_tripped() {
        return None;
    }
    match super::venues::fetch_lighter_hourly_funding_bps(
        &handles.http,
        handles.lighter_domain.rest_url(),
        handles.cfg.lighter_market_id,
        Some(&handles.ws.waf_breaker),
        now_ms,
    )
    .await
    {
        Ok(rate) => rate,
        Err(err) => {
            handles.ws.waf_breaker.observe_error(&err, now_ms);
            None
        }
    }
}
