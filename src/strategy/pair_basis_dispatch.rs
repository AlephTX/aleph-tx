//! Shared write-ahead boundary for ordinary and emergency pair orders.

use crate::order_budget::rest_load::StopOrderTrace;
use crate::runtime::venue_port::{
    OrderTimeInForce, VenueOrderReq, VenueOrderResult, VenueOrderStatus, VenuePort,
    looks_like_rate_limit,
};
use aleph_domain::JournalNs;
use aleph_exec::journal::ExecutionJournalRecord as Record;
use anyhow::{Result, ensure};

#[cfg(test)]
pub(crate) async fn submit_journaled(
    port: &dyn VenuePort,
    req: &VenueOrderReq,
    now_ms: u64,
    append: impl FnMut(Record) -> Result<()> + Send,
) -> Result<VenueOrderResult> {
    submit_journaled_mode(port, req, now_ms, false, append).await
}

pub(crate) async fn submit_journaled_urgent(
    port: &dyn VenuePort,
    req: &VenueOrderReq,
    now_ms: u64,
    append: impl FnMut(Record) -> Result<()> + Send,
) -> Result<VenueOrderResult> {
    submit_journaled_mode(port, req, now_ms, true, append).await
}

/// Retain the actual prepared request only for a stop-time lookup. No new wire identifiers.
pub(super) struct ShutdownEvidence<'a> {
    pub(super) trace: &'a StopOrderTrace,
    pub(super) prepared: Option<(VenueOrderReq, u32)>,
    pub(super) inconsistent: bool,
    pub(super) limited: bool,
}

pub(crate) fn terminal_matches(
    req: &VenueOrderReq,
    oid: Option<&str>,
    result: &VenueOrderResult,
) -> bool {
    use rust_decimal::Decimal;
    req.qty > Decimal::ZERO
        && req.limit_price > Decimal::ZERO
        && result.client_order_id == req.client_order_id
        && oid.is_none_or(|id| Some(id) == result.exchange_order_id.as_deref())
        && match result.status {
            VenueOrderStatus::Filled => result.filled_qty == req.qty,
            VenueOrderStatus::PartialFill => {
                result.filled_qty > Decimal::ZERO && result.filled_qty < req.qty
            }
            VenueOrderStatus::Rejected => result.filled_qty.is_zero(),
            _ => false,
        }
}

pub(super) fn response_matches(
    req: &VenueOrderReq,
    oid: Option<&str>,
    result: &VenueOrderResult,
) -> bool {
    match result.status {
        VenueOrderStatus::UncertainTimeout | VenueOrderStatus::Resting => {
            result.client_order_id == req.client_order_id
                && oid.is_none_or(|id| Some(id) == result.exchange_order_id.as_deref())
                && result.filled_qty >= rust_decimal::Decimal::ZERO
                && result.filled_qty <= req.qty
        }
        _ => terminal_matches(req, oid, result),
    }
}

pub(crate) async fn submit_journaled_mode(
    port: &dyn VenuePort,
    req: &VenueOrderReq,
    now_ms: u64,
    urgent: bool,
    append: impl FnMut(Record) -> Result<()> + Send,
) -> Result<VenueOrderResult> {
    submit_observed(port, req, now_ms, urgent, append, None).await
}

pub(super) async fn submit_observed(
    port: &dyn VenuePort,
    req: &VenueOrderReq,
    now_ms: u64,
    urgent: bool,
    mut append: impl FnMut(Record) -> Result<()> + Send,
    mut evidence: Option<&mut ShutdownEvidence<'_>>,
) -> Result<VenueOrderResult> {
    let mut pending = false;
    let spec = port.spec();
    let mut before_send = |wire: &VenueOrderReq, market_id: Option<u32>| {
        if let Some(obs) = evidence.as_deref_mut() {
            obs.inconsistent = true;
            ensure!(
                wire.is_buy == req.is_buy
                    && wire.qty == req.qty
                    && wire.reduce_only
                    && wire.tif == OrderTimeInForce::Ioc
                    && wire.limit_price > rust_decimal::Decimal::ZERO,
                "inconsistent shutdown wire order"
            );
        }
        ensure!(
            !pending && wire.client_order_id == req.client_order_id,
            "unexpected prepared order identity"
        );
        // Passive supervision keeps the pre-checked lot quantity for later lookups.
        // Do not transmit if native preparation changed the order it would supervise.
        if req.tif == OrderTimeInForce::PostOnly {
            ensure!(
                wire.tif == req.tif
                    && wire.is_buy == req.is_buy
                    && wire.reduce_only == req.reduce_only
                    && wire.qty == req.qty,
                "inconsistent passive wire order"
            );
        }
        let tif = match wire.tif {
            OrderTimeInForce::Ioc => "ioc",
            OrderTimeInForce::PostOnly => "post_only",
            OrderTimeInForce::Gtc => "gtc",
        };
        let kind = if wire.reduce_only {
            "reduce_only"
        } else {
            "basis"
        };
        append(Record::IntentPendingCreate {
            client_id: wire.client_order_id.clone(),
            venue: spec.venue.as_str().to_owned(),
            market_id: market_id.unwrap_or_default(),
            side: if wire.is_buy { "buy" } else { "sell" }.to_owned(),
            qty: wire.qty.to_string(),
            price: wire.limit_price.to_string(),
            journal_ns: JournalNs(now_ms.saturating_mul(1_000_000)),
            kind: Some(format!(
                "{kind}:{tif}:{}:{}",
                port.recovery_scope().as_deref().unwrap_or("-"),
                spec.market
            )),
        })?;
        if let Some(obs) = evidence.as_deref_mut() {
            obs.prepared = Some((wire.clone(), market_id.unwrap_or_default()));
            obs.inconsistent = false;
        }
        pending = true;
        Ok(())
    };
    if req.tif == OrderTimeInForce::PostOnly && port.supports_passive_dms() {
        port.ensure_passive_dms_armed(now_ms).await?;
    }
    let mut result = if urgent {
        port.submit_with_journal_urgent(req, &mut before_send)
            .await?
    } else {
        port.submit_with_journal(req, &mut before_send).await?
    };
    if let Some(obs) = evidence {
        // Capture a throttle even if the adapter also returned a mismatched
        // order, or a later journal failure obscures its original reason.
        obs.limited = obs.trace.saw_arcus_limit()
            || result.reason.as_deref().is_some_and(looks_like_rate_limit);
        let valid = !obs.inconsistent
            && result.client_order_id == req.client_order_id
            && match obs.prepared.as_ref() {
                Some((wire, _)) => response_matches(wire, None, &result),
                None => {
                    result.status == VenueOrderStatus::Rejected
                        && result.exchange_order_id.is_none()
                        && result.filled_qty.is_zero()
                }
            };
        obs.inconsistent = !valid;
        ensure!(valid, "inconsistent shutdown order response");
        if pending && obs.limited {
            // The header and adapter disagree about finality. Only retain an
            // optional order ID for reconciliation. Do this before result_record
            // could close the durable intent as filled, partial, or rejected.
            result.status = VenueOrderStatus::UncertainTimeout;
            result.filled_qty = rust_decimal::Decimal::ZERO;
            result.avg_fill_price = None;
        }
    }
    ensure!(
        result.client_order_id == req.client_order_id,
        "venue returned a mismatched client id"
    );
    if pending && req.tif == OrderTimeInForce::PostOnly && !response_matches(req, None, &result) {
        // Keep the exchange ID for recovery. Contradictory sizes cannot close the intent.
        result.status = VenueOrderStatus::UncertainTimeout;
        result.filled_qty = rust_decimal::Decimal::ZERO;
        result.avg_fill_price = None;
        result.reason = Some("passive_contradictory_receipt".into());
    }
    if !pending {
        ensure!(
            result.status == VenueOrderStatus::Rejected
                && result.exchange_order_id.is_none()
                && result.filled_qty.is_zero(),
            "untracked venue submission"
        );
    } else if let Some(record) = result_record(&result, now_ms) {
        append(record)?;
    }
    Ok(result)
}

pub(super) fn result_record(result: &VenueOrderResult, now_ms: u64) -> Option<Record> {
    let journal_ns = JournalNs(now_ms.saturating_mul(1_000_000));
    let status = match result.status {
        VenueOrderStatus::Filled => "filled",
        VenueOrderStatus::PartialFill => "partial_fill",
        VenueOrderStatus::Rejected => "rejected",
        VenueOrderStatus::Resting | VenueOrderStatus::UncertainTimeout => {
            // A nonterminal acknowledgement may be the only durable source of the OID.
            return result
                .exchange_order_id
                .as_ref()
                .map(|oid| Record::IntentAccepted202 {
                    client_id: result.client_order_id.clone(),
                    order_id: Some(oid.clone()),
                    journal_ns,
                    http_status: None,
                    status: Some(
                        if result.status == VenueOrderStatus::Resting {
                            "resting"
                        } else {
                            "uncertain"
                        }
                        .to_owned(),
                    ),
                });
        }
    };
    Some(Record::IntentTerminal {
        client_id: result.client_order_id.clone(),
        order_id: result.exchange_order_id.clone(),
        status: status.to_owned(),
        filled_qty: result.filled_qty.to_string(),
        avg_price: result.avg_fill_price.map(|p| p.to_string()),
        journal_ns,
        positions: None,
    })
}
