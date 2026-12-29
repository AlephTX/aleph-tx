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

pub(super) fn is_hl_cancel_already_terminal(status: &ExecutionStatus) -> bool {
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
