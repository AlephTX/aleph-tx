//! Shared write-ahead boundary for ordinary and emergency pair orders.

use super::SweepFences;
use crate::order_budget::rest_load::StopOrderTrace;
use crate::runtime::venue_port::{
    ARCUS_LINEAGE_CONFLICT, OrderTimeInForce, VenueKind, VenueOrderReq, VenueOrderResult,
    VenueOrderStatus, VenuePort, looks_like_rate_limit, verification_error,
};
use aleph_domain::JournalNs;
use aleph_exec::journal::ExecutionJournalRecord as Record;
use anyhow::{Result, ensure};
use rust_decimal::Decimal;

#[cfg(test)]
pub(crate) async fn submit_journaled(
    port: &dyn VenuePort,
    req: &VenueOrderReq,
    now_ms: u64,
    append: impl FnMut(Record) -> Result<()> + Send,
) -> Result<VenueOrderResult> {
    submit_observed(port, req, now_ms, false, append, None).await
}

pub(crate) async fn submit_journaled_urgent(
    port: &dyn VenuePort,
    req: &VenueOrderReq,
    now_ms: u64,
    append: impl FnMut(Record) -> Result<()> + Send,
    limits: &SweepFences,
) -> Result<VenueOrderResult> {
    // Manual recovery has no coordinator to validate a response later.
    // Use the same prepared IOC and receipt checks as passive shutdown.
    limits
        .submit_fenced_reduction(port, req, now_ms, append)
        .await
}

/// Retain the actual prepared request only for a stop-time lookup. No new wire identifiers.
pub(super) struct ShutdownEvidence<'a> {
    pub(super) trace: &'a StopOrderTrace,
    pub(super) prepared: Option<(VenueOrderReq, u32)>,
    pub(super) reported_fill: Decimal,
    pub(super) reported_average: Option<Decimal>,
    pub(super) inconsistent: bool,
    pub(super) limited: bool,
}

/// Neither tick rounding nor native preparation may make a stop more
/// aggressive, even if the resulting notional still fits the USD cap.
pub(super) fn check_shutdown_limit(buy: bool, limit: Decimal, px: Decimal) -> Result<()> {
    ensure!(
        px > Decimal::ZERO && if buy { px <= limit } else { px >= limit },
        "shutdown price exceeds protective limit"
    );
    Ok(())
}

pub(crate) fn terminal_matches(
    req: &VenueOrderReq,
    oid: Option<&str>,
    result: &VenueOrderResult,
) -> bool {
    req.qty > Decimal::ZERO
        && req.limit_price > Decimal::ZERO
        && result.client_order_id == req.client_order_id
        && oid.is_none_or(|id| Some(id) == result.exchange_order_id.as_deref())
        // Some sources only report quantity. An explicit average must be
        // possible under the prepared IOC, including on restart from disk.
        && (!req.reduce_only
            || req.tif != OrderTimeInForce::Ioc
            || result.avg_fill_price.is_none_or(|avg| {
                result.filled_qty > Decimal::ZERO
                    && check_shutdown_limit(req.is_buy, req.limit_price, avg).is_ok()
            }))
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
                && result.filled_qty >= Decimal::ZERO
                && result.filled_qty <= req.qty
        }
        _ => terminal_matches(req, oid, result),
    }
}

/// Match the exact local adapter category, never a substring of a transport
/// error. Unrelated failures and throttles do not establish a contradiction.
pub(crate) fn arcus_lineage_error(venue: VenueKind, err: &anyhow::Error) -> bool {
    venue == VenueKind::Arcus && err.root_cause().to_string() == ARCUS_LINEAGE_CONFLICT
}

pub(crate) fn arcus_lineage_reply(venue: VenueKind, cid: &str, result: &VenueOrderResult) -> bool {
    venue == VenueKind::Arcus
        && result.client_order_id == cid
        && result.reason.as_deref() == Some(ARCUS_LINEAGE_CONFLICT)
}

/// A later quantity-only history row cannot refute a contradictory fill.
/// Save a local nonterminal classification, never a synthetic venue ID.
pub(super) fn shutdown_conflict(
    wire: &VenueOrderReq,
    prior_oid: Option<&str>,
    result: &VenueOrderResult,
    prior_fill: Decimal,
    now_ms: u64,
) -> Option<Record> {
    if !wire.reduce_only
        || wire.tif != OrderTimeInForce::Ioc
        || result.client_order_id != wire.client_order_id
    {
        return None;
    }
    let adapter_conflict = matches!(
        result.reason.as_deref(),
        Some(
            "hl_contradictory_filled_status"
                | "bulk_contradictory_filled_receipt"
                | ARCUS_LINEAGE_CONFLICT
        )
    );
    // A missing ID fails the terminal match without contradicting the
    // earlier ID. Only two explicit, different IDs poison the journal.
    let changed_oid = prior_oid
        .zip(result.exchange_order_id.as_deref())
        .is_some_and(|(old, new)| !old.trim().is_empty() && !new.trim().is_empty() && old != new);
    let impossible_price = result.avg_fill_price.is_some_and(|avg| {
        result.filled_qty <= Decimal::ZERO
            || check_shutdown_limit(wire.is_buy, wire.limit_price, avg).is_err()
    });
    (adapter_conflict
        || changed_oid
        || impossible_price
        || result.filled_qty < prior_fill
        || !response_matches(wire, None, result))
    .then(|| {
        Record::pair_basis_conflict(
            &wire.client_order_id,
            result.exchange_order_id.as_deref(),
            JournalNs(now_ms.saturating_mul(1_000_000)),
        )
    })
}

/// A final ordinary IOC can return Ok(UncertainTimeout) on a real 429.
/// Preserve the venue fence before the caller turns it into a halted step.
pub(super) async fn submit_journaled_mode(
    port: &dyn VenuePort,
    req: &VenueOrderReq,
    now_ms: u64,
    urgent: bool,
    append: impl FnMut(Record) -> Result<()> + Send,
    limits: &SweepFences,
) -> Result<VenueOrderResult> {
    submit_inner(port, req, now_ms, urgent, append, None, Some(limits)).await
}

pub(super) async fn submit_observed(
    port: &dyn VenuePort,
    req: &VenueOrderReq,
    now_ms: u64,
    urgent: bool,
    append: impl FnMut(Record) -> Result<()> + Send,
    evidence: Option<&mut ShutdownEvidence<'_>>,
) -> Result<VenueOrderResult> {
    submit_inner(port, req, now_ms, urgent, append, evidence, None).await
}

async fn submit_inner(
    port: &dyn VenuePort,
    req: &VenueOrderReq,
    now_ms: u64,
    urgent: bool,
    mut append: impl FnMut(Record) -> Result<()> + Send,
    mut evidence: Option<&mut ShutdownEvidence<'_>>,
    limits: Option<&SweepFences>,
) -> Result<VenueOrderResult> {
    let mut pending = false;
    let spec = port.spec();
    let fenced = || limits.is_some_and(|f| f.blocked(spec.venue));
    ensure!(!fenced(), "order submission domain fenced");
    let watch = StopOrderTrace::new(
        None,
        false,
        limits.is_some() && spec.venue == VenueKind::Arcus,
    );
    let mut before_send = |wire: &VenueOrderReq, market_id: Option<u32>| {
        // Preparation can finish on the very poll that received a 429.
        // Stop before creating an intent or authorizing the adapter to send.
        ensure!(
            !fenced()
                && !watch.saw_arcus_limit()
                && !evidence
                    .as_ref()
                    .is_some_and(|obs| obs.trace.saw_arcus_limit()),
            "order preparation rate limited"
        );
        if let Some(obs) = evidence.as_deref_mut() {
            obs.inconsistent = true;
            ensure!(
                wire.is_buy == req.is_buy
                    && wire.qty == req.qty
                    && wire.reduce_only
                    && wire.tif == OrderTimeInForce::Ioc
                    && wire.limit_price > Decimal::ZERO,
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
    let submit = async {
        if req.tif == OrderTimeInForce::PostOnly && port.supports_passive_dms() {
            port.ensure_passive_dms_armed(now_ms).await?;
        }
        if urgent {
            port.submit_with_journal_urgent(req, &mut before_send).await
        } else {
            port.submit_with_journal(req, &mut before_send).await
        }
    };
    let mut limited = false;
    let reply = if let Some(limits) = limits {
        let venue = spec.venue;
        // No AE43 order binding here. Latch the header on the poll that read
        // it, even if the body stalls and this ordinary future is dropped.
        let mut call = std::pin::pin!(watch.scope(submit));
        let reply = std::future::poll_fn(|cx| {
            let poll = call.as_mut().poll(cx);
            if watch.saw_arcus_limit() {
                limits.latch(venue);
            }
            poll
        })
        .await;
        limited = watch.saw_arcus_limit()
            || match &reply {
                Ok(r) => r.reason.as_deref().is_some_and(looks_like_rate_limit),
                Err(err) => looks_like_rate_limit(&verification_error(err)),
            };
        if limited {
            limits.latch(venue);
        }
        reply
    } else {
        submit.await
    };
    // A lineage check can fail immediately after the durable pre-send
    // callback. Reusing the same boundary covers ordinary orders, passive
    // settlement, automatic stops and manual recovery without another lookup.
    if pending {
        let cid = &req.client_order_id;
        let conflict = match &reply {
            Err(err) => arcus_lineage_error(spec.venue, err),
            Ok(result) => arcus_lineage_reply(spec.venue, cid, result),
        };
        if conflict {
            if let Some(obs) = evidence.as_deref_mut() {
                obs.inconsistent = true;
                obs.limited = obs.trace.saw_arcus_limit()
                    || matches!(&reply, Err(e) if looks_like_rate_limit(&verification_error(e)));
            }
            let oid = reply
                .as_ref()
                .ok()
                .and_then(|r| r.exchange_order_id.as_deref());
            append(Record::pair_basis_conflict(
                cid,
                oid,
                JournalNs(now_ms.saturating_mul(1_000_000)),
            ))?;
            anyhow::bail!(ARCUS_LINEAGE_CONFLICT);
        }
    }
    let mut result = reply?;
    if let Some(obs) = evidence {
        // Capture a throttle even if the adapter also returned a mismatched
        // order, or a later journal failure obscures its original reason.
        obs.limited = obs.trace.saw_arcus_limit()
            || result.reason.as_deref().is_some_and(looks_like_rate_limit);
        if let Some((wire, _)) = obs.prepared.as_ref()
            && let Some(conflict) = shutdown_conflict(wire, None, &result, Decimal::ZERO, now_ms)
        {
            // Set both latches before I/O. A failed journal cannot authorize a lookup.
            obs.inconsistent = true;
            append(conflict)?;
            anyhow::bail!("contradictory shutdown receipt");
        }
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
        // Preserve the reported minimum for contradiction checks only.
        // A throttled acknowledgement is never a terminal or hedge authority.
        obs.reported_fill = result.filled_qty;
        obs.reported_average = result.avg_fill_price;
        limited = obs.limited;
    }
    if pending && limited {
        // A throttle cannot close an intent. Keep only the optional order ID.
        result.status = VenueOrderStatus::UncertainTimeout;
        result.filled_qty = Decimal::ZERO;
        result.avg_fill_price = None;
    }
    ensure!(
        result.client_order_id == req.client_order_id,
        "venue returned a mismatched client id"
    );
    if pending && req.tif == OrderTimeInForce::PostOnly && !response_matches(req, None, &result) {
        // Keep the exchange ID for recovery. Contradictory sizes cannot close the intent.
        result.status = VenueOrderStatus::UncertainTimeout;
        result.filled_qty = Decimal::ZERO;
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

#[cfg(test)]
#[path = "pair_basis_dispatch_reduction_tests.rs"]
mod reduction_tests;
