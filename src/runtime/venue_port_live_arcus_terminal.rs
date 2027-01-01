//! Fast-terminal passive WS and REST order/fill lookup helpers for [`super::ArcusLivePort`].

use super::super::super::{OrderTimeInForce, VenueOrderReq, VenueOrderResult, VenueOrderStatus};
use super::super::classify::arcus_private_error;
use super::super::{classify_arcus_order_lookup, env_val, quantize_qty_for_step};
use super::passive_ws::{ArcusPassiveWsWitness, PassiveOrderQuery, PassiveTerminalOutcome};
use super::{ArcusAccountCacheKey, ArcusLivePort};
use crate::exchanges::arcus::{
    Network as ArcusNetwork, Side as ArcusSide, private_ws::ArcusPrivateWsConfig,
    quantize_price_for_ticks,
};
use anyhow::{Context, Result, ensure};
use rust_decimal::Decimal;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex as StdMutex, OnceLock};
use std::time::{Duration, Instant};

const PASSIVE_SUBMIT_WAIT: Duration = Duration::from_millis(80);

static SHARED_ARCUS_PASSIVE_WS: OnceLock<
    StdMutex<BTreeMap<ArcusAccountCacheKey, Arc<ArcusPassiveWsWitness>>>,
> = OnceLock::new();

pub(super) fn maybe_spawn_passive_witness(
    env: &BTreeMap<String, String>,
    addr: &str,
    idx: u8,
    require_signer: bool,
) -> Option<Arc<ArcusPassiveWsWitness>> {
    if !require_signer {
        return None;
    }
    let enabled = env_val(env, &["ALEPH_ARCUS_PASSIVE_WS_WITNESS"])
        .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));
    if !enabled {
        return None;
    }
    let key = (addr.trim().to_ascii_lowercase(), idx);
    let cache = SHARED_ARCUS_PASSIVE_WS.get_or_init(|| StdMutex::new(BTreeMap::new()));
    let mut g = cache.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(existing) = g.get(&key) {
        return Some(Arc::clone(existing));
    }
    let url = ArcusPrivateWsConfig::default_ws_url(ArcusNetwork::Mainnet);
    match ArcusPassiveWsWitness::spawn_with_url(url, addr, idx) {
        Ok(witness) => {
            let shared = Arc::new(witness);
            g.insert(key, Arc::clone(&shared));
            tracing::info!(
                account_index = idx,
                "Arcus strictly-passive private WS order/fill witness initialized"
            );
            Some(shared)
        }
        Err(err) => {
            tracing::warn!(
                error = %err,
                "Arcus passive private WS witness spawn failed; continuing with REST receipt polling"
            );
            None
        }
    }
}

impl ArcusLivePort {
    /// Attach an explicit strictly-passive Arcus Private WS witness (opt-in; zero REST calls).
    pub fn with_passive_witness(mut self, witness: Arc<ArcusPassiveWsWitness>) -> Self {
        self.passive_witness = Some(witness);
        self
    }

    /// True when a strictly-passive Arcus Private WS witness is attached to this port.
    pub fn has_passive_witness(&self) -> bool {
        self.passive_witness.is_some()
    }

    /// Zero-HTTP passive lookup for an order's verified terminal state and exact fill VWAP.
    pub fn lookup_passive_terminal(&self, q: PassiveOrderQuery<'_>) -> PassiveTerminalOutcome {
        let Some(witness) = &self.passive_witness else {
            return PassiveTerminalOutcome::Discontinuous("arcus_passive_ws_unconfigured");
        };
        if !self.lineage_clear(q.expected_order_id, Some(&q.req.client_order_id)) {
            return PassiveTerminalOutcome::Discontinuous(super::lineage::CONFLICT);
        }
        let outcome = witness.lookup_order(self.account.address(), self.account.index(), q);
        if let PassiveTerminalOutcome::Terminal(term) = &outcome
            && !self.confirm_result(&term.result)
        {
            return PassiveTerminalOutcome::Discontinuous(super::lineage::CONFLICT);
        }
        outcome
    }

    pub(super) fn has_fast_terminal_feed_inner(&self) -> bool {
        self.passive_witness
            .as_ref()
            .is_some_and(|w| w.is_continuous())
    }

    fn normalize_passive_wire(&self, req: &VenueOrderReq) -> Result<(Decimal, Decimal)> {
        ensure!(
            req.tif == OrderTimeInForce::PostOnly,
            "expected matching Arcus passive order"
        );
        let px = quantize_price_for_ticks(
            req.limit_price,
            self.market.tick_size,
            &self.market.tick_tiers,
            req.is_buy,
        )?;
        let qty = quantize_qty_for_step(req.qty, self.market.step_size);
        ensure!(
            qty > Decimal::ZERO && qty == req.qty,
            "Arcus passive order size changed"
        );
        Ok((qty, px))
    }

    pub(super) fn poll_arcus_passive_terminal_fast(
        &self,
        req: &VenueOrderReq,
        exchange_order_id: Option<&str>,
    ) -> Option<VenueOrderResult> {
        let witness = self.passive_witness.as_ref()?;
        if !witness.is_continuous() {
            return None;
        }
        let (qty, price) = self.normalize_passive_wire(req).ok()?;
        let submitted_at =
            witness.recorded_submission(self.market.market_id, &req.client_order_id)?;
        let q = PassiveOrderQuery {
            req,
            expected_order_id: exchange_order_id,
            market_id: self.market.market_id,
            qty,
            price,
            submitted_at,
            require_complete_fills: false,
        };
        match self.lookup_passive_terminal(q) {
            PassiveTerminalOutcome::Terminal(w) => Some(w.result),
            PassiveTerminalOutcome::Resting { .. }
            | PassiveTerminalOutcome::NotReady
            | PassiveTerminalOutcome::Discontinuous(_) => None,
        }
    }

    pub(super) fn poll_arcus_order_terminal_fast(
        &self,
        client_order_id: &str,
        exchange_order_id: Option<&str>,
        require_complete_fills: bool,
    ) -> Option<VenueOrderResult> {
        let witness = self.passive_witness.as_ref()?;
        if !witness.is_continuous() {
            return None;
        }
        if !self.lineage_clear(exchange_order_id, Some(client_order_id)) {
            return None;
        }
        match witness.lookup_recorded_order_fast(
            self.account.address(),
            self.account.index(),
            self.market.market_id,
            client_order_id,
            exchange_order_id,
            require_complete_fills,
        ) {
            PassiveTerminalOutcome::Terminal(w) => {
                self.confirm_result(&w.result).then_some(w.result)
            }
            PassiveTerminalOutcome::Resting { .. }
            | PassiveTerminalOutcome::NotReady
            | PassiveTerminalOutcome::Discontinuous(_) => None,
        }
    }

    pub(super) fn resolve_fill_vwap_fast(
        &self,
        order_id: &str,
        filled_qty: Decimal,
    ) -> Option<Decimal> {
        let witness = self.passive_witness.as_ref()?;
        witness.lookup_recorded_fill_vwap(
            self.account.address(),
            self.account.index(),
            self.market.market_id,
            order_id,
            filled_qty,
        )
    }

    pub(super) async fn query_arcus_passive_terminal_urgent(
        &self,
        req: &VenueOrderReq,
        exchange_order_id: Option<&str>,
    ) -> Result<Option<VenueOrderResult>> {
        ensure!(
            self.lineage_clear(exchange_order_id, Some(&req.client_order_id)),
            super::lineage::CONFLICT
        );
        if let Some(term) = self.poll_arcus_passive_terminal_fast(req, exchange_order_id) {
            return Ok(Some(term));
        }
        let (qty, px) = self.normalize_passive_wire(req)?;
        let oid = exchange_order_id
            .filter(|s| !s.trim().is_empty())
            .context("Arcus passive order terminal lookup requires exchange order ID")?;
        let Some(ord) = self
            .info
            .order(&self.account, oid)
            .await
            .map_err(arcus_private_error)?
        else {
            return Ok(None);
        };
        ensure!(
            self.observe_order(&ord, &req.client_order_id),
            super::lineage::CONFLICT
        );
        let expected_side = if req.is_buy {
            ArcusSide::Buy
        } else {
            ArcusSide::Sell
        };
        ensure!(
            ord.market_id == self.market.market_id
                && ord.client_id.as_deref() == Some(req.client_order_id.as_str())
                && ord.side == expected_side
                && ord.original_size == qty
                && ord.price == px,
            "Arcus passive order lookup mismatch"
        );
        self.verified_terminal(classify_arcus_order_lookup(
            &ord,
            &req.client_order_id,
            Some(oid),
            self.market.market_id,
        )?)
    }

    pub(super) async fn query_order_terminal_inner(
        &self,
        client_order_id: &str,
        exchange_order_id: Option<&str>,
        resolve_vwap: bool,
    ) -> Result<Option<VenueOrderResult>> {
        ensure!(
            self.lineage_clear(exchange_order_id, Some(client_order_id)),
            super::lineage::CONFLICT
        );
        let mut limit = None;
        let mut candidate =
            self.poll_arcus_order_terminal_fast(client_order_id, exchange_order_id, false);
        if candidate.is_none() {
            let oid = exchange_order_id
                .filter(|s| !s.trim().is_empty())
                .context("Arcus order terminal lookup requires exchange order ID")?;
            let Some(ord) = self
                .info
                .order(&self.account, oid)
                .await
                .map_err(arcus_private_error)?
            else {
                return Ok(None);
            };
            ensure!(
                self.observe_order(&ord, client_order_id),
                super::lineage::CONFLICT
            );
            limit = Some((ord.side, ord.price));
            candidate = self.verified_terminal(classify_arcus_order_lookup(
                &ord,
                client_order_id,
                Some(oid),
                self.market.market_id,
            )?)?;
        }
        if resolve_vwap
            && let Some(term) = &mut candidate
            && term.filled_qty > Decimal::ZERO
            && term.avg_fill_price.is_none()
            && let Some(oid) = term.exchange_order_id.as_deref()
        {
            let wire = self
                .passive_witness
                .as_ref()
                .and_then(|w| w.bound_wire(self.market.market_id, client_order_id, oid));
            let binding = wire.as_ref().map_or_else(
                || super::vwap::FillBinding::recovered(client_order_id, limit),
                super::vwap::FillBinding::submitted,
            );
            term.avg_fill_price = self
                .resolve_bound_fill_vwap(oid, term.filled_qty, Some(binding))
                .await;
            return self.verified_terminal(candidate);
        }
        Ok(candidate)
    }

    pub(super) async fn try_wait_passive_submit_receipt(
        &self,
        req: &VenueOrderReq,
        oid: &str,
        qty: Decimal,
        px: Decimal,
        submitted_at: Instant,
        urgent: bool,
    ) -> Option<VenueOrderResult> {
        let witness = self.passive_witness.as_ref()?;
        let q = PassiveOrderQuery {
            req,
            expected_order_id: Some(oid),
            market_id: self.market.market_id,
            qty,
            price: px,
            submitted_at,
            require_complete_fills: !urgent,
        };
        match witness
            .wait_for_outcome(
                self.account.address(),
                self.account.index(),
                q,
                PASSIVE_SUBMIT_WAIT,
            )
            .await
        {
            PassiveTerminalOutcome::Terminal(w) => Some(w.result),
            PassiveTerminalOutcome::Resting {
                exchange_order_id, ..
            } if req.tif == OrderTimeInForce::PostOnly => Some(VenueOrderResult {
                client_order_id: req.client_order_id.clone(),
                exchange_order_id: Some(exchange_order_id),
                status: VenueOrderStatus::Resting,
                filled_qty: Decimal::ZERO,
                avg_fill_price: None,
                reason: None,
            }),
            PassiveTerminalOutcome::Resting { .. }
            | PassiveTerminalOutcome::NotReady
            | PassiveTerminalOutcome::Discontinuous(_) => None,
        }
    }
}

#[cfg(test)]
#[path = "venue_port_live_arcus_terminal_tests.rs"]
mod tests;
