//! Terminal order classification and WS/REST polling helpers for [`super::HyperliquidLivePort`].

use super::super::super::{OrderTimeInForce, VenueOrderReq, VenueOrderResult};
use super::super::{classify_hl_lookup_for_request, classify_hl_order_lookup, derive_hl_cloid};
use super::HyperliquidLivePort;
use crate::exchanges::hyperliquid::{ExecutionStatus, OrderLookup as HlOrderLookup};
use anyhow::{Context, Result, ensure};

impl HyperliquidLivePort {
    pub(super) fn classify_hl_terminal(
        &self,
        client_order_id: &str,
        req: Option<&VenueOrderReq>,
        oid: Option<u64>,
        lookup: HlOrderLookup,
    ) -> Result<Option<VenueOrderResult>> {
        let Some(req) = req else {
            return classify_hl_order_lookup(client_order_id, &self.spec.market, oid, lookup);
        };
        ensure!(
            req.tif == OrderTimeInForce::PostOnly && req.client_order_id == client_order_id,
            "expected matching passive order"
        );
        // Reproduce the wire limit using the same immutable market metadata as submission.
        // The dispatch boundary forbids lot changes even when it allows price rounding.
        let normalized = self.normalize_hl_order(req)?;
        ensure!(normalized.size == req.qty, "HL passive order size changed");
        let wire = VenueOrderReq {
            limit_price: normalized.limit_price,
            ..req.clone()
        };
        classify_hl_lookup_for_request(&wire, &self.spec.market, oid, lookup)
    }

    pub(super) fn poll_hl_terminal(
        &self,
        client_order_id: &str,
        req: Option<&VenueOrderReq>,
        exchange_order_id: Option<&str>,
    ) -> Option<VenueOrderResult> {
        let ws = self.private_ws.as_ref()?;
        if !ws.is_ready() {
            return None;
        }
        let cloid = derive_hl_cloid(client_order_id);
        let oid = exchange_order_id.map(str::parse::<u64>).transpose().ok()?;
        let loc = ws.lookup_order(&cloid, oid.unwrap_or(0))?;
        let lookup = HlOrderLookup::Found(loc);
        self.classify_hl_terminal(client_order_id, req, oid, lookup)
            .ok()
            .flatten()
    }

    pub(super) async fn query_hl_terminal(
        &self,
        client_order_id: &str,
        req: Option<&VenueOrderReq>,
        exchange_order_id: Option<&str>,
    ) -> Result<Option<VenueOrderResult>> {
        if let Some(term) = self.poll_hl_terminal(client_order_id, req, exchange_order_id) {
            return Ok(Some(term));
        }
        let cloid = derive_hl_cloid(client_order_id);
        let oid = exchange_order_id
            .map(str::parse::<u64>)
            .transpose()
            .context("invalid expected Hyperliquid exchange order ID")?;
        let mut lookup = self
            .info
            .order_by_client_id(&self.account_address, &cloid)
            .await?;
        if matches!(lookup, HlOrderLookup::Unknown)
            && let Some(oid) = oid
        {
            lookup = self.info.order_by_oid(&self.account_address, oid).await?;
        }
        self.classify_hl_terminal(client_order_id, req, oid, lookup)
    }
}

/// HTTP success may contain a per-order throttle. Keep the shared write
/// fence even when another item failed or the text also mentions a cancel.
pub(super) fn require_cancel_ack(statuses: &[ExecutionStatus], expected: usize) -> Result<()> {
    ensure!(
        !statuses
            .iter()
            .any(|s| matches!(s, ExecutionStatus::Rejected { reason }
            if crate::runtime::venue_port::looks_like_rate_limit(reason))),
        "Hyperliquid cancel rate limited"
    );
    ensure!(
        statuses.len() == expected && statuses.iter().all(is_hl_cancel_already_terminal),
        "Hyperliquid cancel batch was not fully acknowledged"
    );
    Ok(())
}

fn is_hl_cancel_already_terminal(status: &ExecutionStatus) -> bool {
    match status {
        ExecutionStatus::Canceled => true,
        ExecutionStatus::Rejected { reason } => {
            let r = reason.to_ascii_lowercase();
            r.contains("already canceled")
                || r.contains("never placed")
                || r.contains("already filled")
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hl_cancel_limit_takes_priority_over_an_earlier_failed_item() {
        let statuses = ["synthetic failure", "already filled, HTTP 429"].map(|reason| {
            ExecutionStatus::Rejected {
                reason: reason.into(),
            }
        });
        let err = require_cancel_ack(&statuses, 2).unwrap_err();
        assert_eq!(err.to_string(), "Hyperliquid cancel rate limited");
        assert!(crate::runtime::venue_port::looks_like_rate_limit(
            &err.to_string()
        ));
    }

    #[test]
    fn is_hl_cancel_already_terminal_rejects_arbitrary_errors_and_non_canceled_statuses() {
        assert!(is_hl_cancel_already_terminal(&ExecutionStatus::Canceled));
        for terminal_reason in [
            "Order was never placed, already canceled, or filled.",
            "Order already filled",
            "Already Canceled",
        ] {
            assert!(
                is_hl_cancel_already_terminal(&ExecutionStatus::Rejected {
                    reason: terminal_reason.to_owned(),
                }),
                "expected terminal for {terminal_reason}"
            );
        }
        for non_terminal in [
            ExecutionStatus::Rejected {
                reason: "rate limit exceeded".to_owned(),
            },
            ExecutionStatus::Rejected {
                reason: "invalid signature".to_owned(),
            },
            ExecutionStatus::Resting { order_id: 7 },
        ] {
            assert!(
                !is_hl_cancel_already_terminal(&non_terminal),
                "must not treat {non_terminal:?} as canceled"
            );
        }
    }
}
