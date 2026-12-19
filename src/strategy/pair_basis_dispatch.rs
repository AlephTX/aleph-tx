//! Shared write-ahead boundary for ordinary and emergency pair orders.

use crate::runtime::venue_port::{
    OrderTimeInForce, VenueOrderReq, VenueOrderResult, VenueOrderStatus, VenuePort,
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

pub(crate) async fn submit_journaled_mode(
    port: &dyn VenuePort,
    req: &VenueOrderReq,
    now_ms: u64,
    urgent: bool,
    mut append: impl FnMut(Record) -> Result<()> + Send,
) -> Result<VenueOrderResult> {
    let mut pending = false;
    let spec = port.spec();
    let mut before_send = |wire: &VenueOrderReq, market_id: Option<u32>| {
        ensure!(
            !pending && wire.client_order_id == req.client_order_id,
            "unexpected prepared order identity"
        );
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
        pending = true;
        Ok(())
    };
    let result = if urgent {
        port.submit_with_journal_urgent(req, &mut before_send)
            .await?
    } else {
        port.submit_with_journal(req, &mut before_send).await?
    };
    ensure!(
        result.client_order_id == req.client_order_id,
        "venue returned a mismatched client id"
    );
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
