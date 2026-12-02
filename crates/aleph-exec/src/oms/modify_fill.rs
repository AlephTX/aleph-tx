//! Modify, cancel, reject, fill-coverage, and fill handling for `UnifiedOms`.

use super::types::{
    HedgeDemand, OmsError, OmsEventOutcome, OmsFill, OmsOrder, OmsOrderIdRef, OmsOrderState,
    OmsRejectedRequest, OmsSide, PendingCancelDetails, PendingModifyDetails, TradeKey,
};
use super::{UnifiedOms, fills_exceed, outcome_from_order};
use aleph_domain::RejectEffect;
use rust_decimal::Decimal;

impl UnifiedOms {
    fn restore_pre_modify(order: &mut OmsOrder, details: &PendingModifyDetails) {
        order.price = details.old_price;
        order.original_qty = details.old_original_qty;
        order.remaining_qty = (order.original_qty - order.filled_qty).max(Decimal::ZERO);
    }

    fn pre_cancel_state(order: &OmsOrder) -> OmsOrderState {
        if order.pending_modify.is_some() {
            OmsOrderState::PendingModify
        } else if order.filled_qty > Decimal::ZERO {
            OmsOrderState::PartiallyFilled
        } else if order.exchange_open_seen {
            OmsOrderState::Open
        } else if order.gateway_ack_seen || order.order_id.is_some() {
            OmsOrderState::GatewayAccepted202
        } else {
            OmsOrderState::PendingCreate
        }
    }

    pub fn request_modify(
        &mut self,
        id: OmsOrderIdRef<'_>,
        new_price: Decimal,
        new_total_qty: Decimal,
        best_bid: Option<Decimal>,
        best_ask: Option<Decimal>,
    ) -> Result<OmsEventOutcome, OmsError> {
        if new_price <= Decimal::ZERO || new_total_qty <= Decimal::ZERO {
            return Err(OmsError::InvalidOrder(
                "modify price and qty must be positive",
            ));
        }
        let cid = self.resolve(id)?;
        let prev = self.reserved_of(&cid);
        let order = self.orders.get_mut(&cid).expect("resolved client_id");
        if !matches!(
            order.state,
            OmsOrderState::Open | OmsOrderState::PartiallyFilled
        ) {
            return Err(OmsError::ModifyForbiddenInState(order.state));
        }
        if new_total_qty <= order.filled_qty {
            return Err(OmsError::ModifyQtyAlreadyFilled {
                new_total_qty,
                filled_qty: order.filled_qty,
            });
        }
        if order.time_in_force.is_post_only() {
            let crosses = match order.side {
                OmsSide::Buy => best_ask.is_some_and(|ask| new_price >= ask),
                OmsSide::Sell => best_bid.is_some_and(|bid| new_price <= bid),
            };
            if crosses {
                return Err(OmsError::AloModifyWouldCross { price: new_price });
            }
        }

        let old_rem = order.remaining_qty;
        let new_rem = new_total_qty - order.filled_qty;
        order.reserved_qty = old_rem.max(new_rem);
        order.pending_modify = Some(PendingModifyDetails {
            old_price: order.price,
            old_original_qty: order.original_qty,
            old_remaining_qty: old_rem,
            new_price,
            new_total_qty,
            new_remaining_qty: new_rem,
            modify_canceled_seen: false,
            gateway_ack_seen: false,
        });
        order.state = OmsOrderState::PendingModify;
        let out = outcome_from_order(order, false, false, None);
        self.settle(&cid, prev);
        Ok(out)
    }

    pub fn on_modify_canceled(
        &mut self,
        id: OmsOrderIdRef<'_>,
    ) -> Result<OmsEventOutcome, OmsError> {
        let cid = self.resolve(id)?;
        let prev = self.reserved_of(&cid);
        let order = self.orders.get_mut(&cid).expect("resolved client_id");
        if order.state != OmsOrderState::PendingModify
            && !(order.state == OmsOrderState::PendingCancel && order.pending_modify.is_some())
        {
            return Err(OmsError::InvalidTransition {
                state: order.state,
                action: "on_modify_canceled",
            });
        }
        if let Some(ref mut pm) = order.pending_modify {
            pm.modify_canceled_seen = true;
            Self::refresh_modify_reserve(order);
        }
        let out = outcome_from_order(order, false, false, None);
        self.settle(&cid, prev);
        Ok(out)
    }

    fn refresh_modify_reserve(order: &mut OmsOrder) {
        if let Some(pm) = order.pending_modify.as_mut() {
            let old_rem = (pm.old_original_qty - order.filled_qty).max(Decimal::ZERO);
            let new_rem = (pm.new_total_qty - order.filled_qty).max(Decimal::ZERO);
            pm.old_remaining_qty = old_rem;
            pm.new_remaining_qty = new_rem;
            order.remaining_qty = old_rem;
            order.reserved_qty = old_rem.max(new_rem);
        }
    }

    pub fn on_modify_superseded_by_cancel(
        &mut self,
        id: OmsOrderIdRef<'_>,
    ) -> Result<OmsEventOutcome, OmsError> {
        let cid = self.resolve(id)?;
        let prev = self.reserved_of(&cid);
        let order = self.orders.get_mut(&cid).expect("resolved client_id");
        if order.state.is_terminal() {
            return Ok(outcome_from_order(order, false, false, None));
        }
        if !matches!(
            order.state,
            OmsOrderState::PendingModify | OmsOrderState::PendingCancel
        ) {
            return Err(OmsError::InvalidTransition {
                state: order.state,
                action: "on_modify_superseded_by_cancel",
            });
        }
        if order.pending_cancel.is_none() {
            order.pending_cancel = Some(PendingCancelDetails {
                was_pre_open: !order.exchange_open_seen,
                order_not_found_seen: false,
                recancel_on_open: false,
            });
        }
        order.state = OmsOrderState::PendingCancel;
        Self::refresh_modify_reserve(order);
        let out = outcome_from_order(order, false, false, None);
        self.settle(&cid, prev);
        Ok(out)
    }

    pub fn request_cancel(&mut self, id: OmsOrderIdRef<'_>) -> Result<OmsEventOutcome, OmsError> {
        let cid = self.resolve(id)?;
        let order = self.orders.get_mut(&cid).expect("resolved client_id");
        if order.state.is_terminal() {
            return Err(OmsError::InvalidTransition {
                state: order.state,
                action: "request_cancel",
            });
        }
        if order.state == OmsOrderState::PendingCancel {
            return Ok(outcome_from_order(order, false, false, None));
        }
        let was_pre_open = !order.exchange_open_seen;
        order.pending_cancel = Some(PendingCancelDetails {
            was_pre_open,
            order_not_found_seen: false,
            recancel_on_open: false,
        });
        order.state = OmsOrderState::PendingCancel;
        Ok(outcome_from_order(order, false, false, None))
    }

    pub fn on_cancel_order_not_found(
        &mut self,
        id: OmsOrderIdRef<'_>,
    ) -> Result<OmsEventOutcome, OmsError> {
        let cid = self.resolve(id)?;
        let order = self.orders.get_mut(&cid).expect("resolved client_id");
        if order.state != OmsOrderState::PendingCancel {
            return Err(OmsError::InvalidTransition {
                state: order.state,
                action: "on_cancel_order_not_found",
            });
        }
        let mut recancel_required = false;
        let pc = order.pending_cancel.get_or_insert(PendingCancelDetails {
            was_pre_open: !order.exchange_open_seen,
            order_not_found_seen: false,
            recancel_on_open: false,
        });
        pc.order_not_found_seen = true;
        if pc.was_pre_open {
            if order.exchange_open_seen {
                recancel_required = true;
            } else {
                pc.recancel_on_open = true;
            }
        }
        Ok(outcome_from_order(order, recancel_required, false, None))
    }

    pub fn on_exchange_canceled(
        &mut self,
        id: OmsOrderIdRef<'_>,
        cancel_reason: Option<&str>,
        venue_filled_qty: Option<Decimal>,
    ) -> Result<OmsEventOutcome, OmsError> {
        Self::validate_venue_filled(venue_filled_qty)?;
        let cid = self.resolve(id)?;
        let order_snap = self.orders.get(&cid).expect("resolved client_id");
        if cancel_reason == Some("MODIFY_CANCELED") {
            if order_snap.state == OmsOrderState::PendingModify
                || (order_snap.state == OmsOrderState::PendingCancel
                    && order_snap.pending_modify.is_some())
            {
                return self.on_modify_canceled(OmsOrderIdRef::ClientId(&cid));
            }
            let mut out = outcome_from_order(order_snap, false, false, None);
            out.reconcile_required = order_snap.state.is_active();
            return Ok(out);
        }
        if cancel_reason == Some("MODIFY_SUPERSEDED_BY_CANCEL") {
            return self.on_modify_superseded_by_cancel(OmsOrderIdRef::ClientId(&cid));
        }
        self.venue_terminal(&cid, OmsOrderState::Canceled, venue_filled_qty, None)
    }

    pub fn on_exchange_rejected(
        &mut self,
        id: OmsOrderIdRef<'_>,
        request: OmsRejectedRequest,
        effect: RejectEffect,
        reason: impl Into<String>,
        venue_filled_qty: Option<Decimal>,
    ) -> Result<OmsEventOutcome, OmsError> {
        Self::validate_venue_filled(venue_filled_qty)?;
        let cid = self.resolve(id)?;
        let reason = reason.into();
        let snap = self.orders.get(&cid).expect("resolved client_id");
        if snap.state.is_terminal() {
            return self.venue_terminal(&cid, snap.state, venue_filled_qty, None);
        }
        let unchanged_reconcile = |order: &OmsOrder| {
            let mut out = outcome_from_order(order, false, false, None);
            out.reconcile_required = true;
            Ok(out)
        };
        match request {
            OmsRejectedRequest::Place => {
                let venue_evidence = snap.exchange_open_seen || snap.filled_qty > Decimal::ZERO;
                if effect == RejectEffect::Unknown || venue_evidence {
                    return unchanged_reconcile(snap);
                }
                let filled = venue_filled_qty.or(Some(Decimal::ZERO));
                self.venue_terminal(&cid, OmsOrderState::Rejected, filled, Some(reason))
            }
            OmsRejectedRequest::Modify => {
                if snap.pending_modify.is_none() {
                    return unchanged_reconcile(snap);
                }
                if reason == "MODIFY_SUPERSEDED_BY_CANCEL" {
                    return self.on_modify_superseded_by_cancel(OmsOrderIdRef::ClientId(&cid));
                }
                let prev = self.reserved_of(&cid);
                match effect {
                    RejectEffect::OriginalRemoved => self.venue_terminal(
                        &cid,
                        OmsOrderState::Rejected,
                        venue_filled_qty,
                        Some(reason),
                    ),
                    RejectEffect::OriginalSurvives => {
                        let order = self.orders.get_mut(&cid).expect("resolved client_id");
                        let details = order.pending_modify.take().expect("checked above");
                        Self::restore_pre_modify(order, &details);
                        if order.state == OmsOrderState::PendingCancel {
                            order.reserved_qty = order.remaining_qty;
                        } else {
                            Self::rest_at_current_size(order);
                        }
                        order.rejection_reason = Some(reason);
                        let out = outcome_from_order(order, false, false, None);
                        self.settle(&cid, prev);
                        Ok(out)
                    }
                    RejectEffect::Unknown => {
                        let order = self.orders.get_mut(&cid).expect("resolved client_id");
                        Self::refresh_modify_reserve(order);
                        order.rejection_reason = Some(reason);
                        let mut out = outcome_from_order(order, false, false, None);
                        out.reconcile_required = true;
                        self.settle(&cid, prev);
                        Ok(out)
                    }
                }
            }
            OmsRejectedRequest::Cancel => {
                if snap.state != OmsOrderState::PendingCancel {
                    return unchanged_reconcile(snap);
                }
                let prev = self.reserved_of(&cid);
                match effect {
                    RejectEffect::OriginalRemoved => self.venue_terminal(
                        &cid,
                        OmsOrderState::Canceled,
                        venue_filled_qty,
                        Some(reason),
                    ),
                    RejectEffect::OriginalSurvives => {
                        let order = self.orders.get_mut(&cid).expect("resolved client_id");
                        order.pending_cancel = None;
                        order.state = Self::pre_cancel_state(order);
                        if order.pending_modify.is_some() {
                            Self::refresh_modify_reserve(order);
                        } else {
                            order.remaining_qty =
                                (order.original_qty - order.filled_qty).max(Decimal::ZERO);
                            order.reserved_qty = order.remaining_qty;
                        }
                        order.rejection_reason = Some(reason);
                        let out = outcome_from_order(order, false, false, None);
                        self.settle(&cid, prev);
                        Ok(out)
                    }
                    RejectEffect::Unknown => unchanged_reconcile(snap),
                }
            }
        }
    }

    pub fn on_reconciled_absent(
        &mut self,
        id: OmsOrderIdRef<'_>,
        venue_filled_qty: Decimal,
    ) -> Result<OmsEventOutcome, OmsError> {
        Self::validate_venue_filled(Some(venue_filled_qty))?;
        let cid = self.resolve(id)?;
        let order = self.orders.get(&cid).expect("resolved client_id");
        let state = if order.state.is_terminal() {
            order.state
        } else if venue_filled_qty >= Self::max_fillable(order) {
            OmsOrderState::Filled
        } else {
            OmsOrderState::Canceled
        };
        self.venue_terminal(&cid, state, Some(venue_filled_qty), None)
    }

    pub fn confirm_fill_coverage(
        &mut self,
        id: OmsOrderIdRef<'_>,
        venue_filled_qty: Decimal,
    ) -> Result<OmsEventOutcome, OmsError> {
        Self::validate_venue_filled(Some(venue_filled_qty))?;
        let cid = self.resolve(id)?;
        let order = self.orders.get(&cid).expect("resolved client_id");
        if order.state.is_active() {
            return Err(OmsError::InvalidTransition {
                state: order.state,
                action: "confirm_fill_coverage",
            });
        }
        let state = order.state;
        self.venue_terminal(&cid, state, Some(venue_filled_qty), None)
    }

    fn validate_venue_filled(venue_filled_qty: Option<Decimal>) -> Result<(), OmsError> {
        if venue_filled_qty.is_some_and(|q| q < Decimal::ZERO) {
            return Err(OmsError::InvalidOrder(
                "venue filled qty must be non-negative",
            ));
        }
        Ok(())
    }

    fn venue_terminal(
        &mut self,
        cid: &str,
        state: OmsOrderState,
        venue_filled_qty: Option<Decimal>,
        reason: Option<String>,
    ) -> Result<OmsEventOutcome, OmsError> {
        let prev = self.reserved_of(cid);
        let order = self.orders.get_mut(cid).expect("resolved client_id");
        let reconcile = if order.state.is_terminal() {
            let filled = order.filled_qty;
            match (order.pending_fill_coverage.as_mut(), venue_filled_qty) {
                (Some(cov), Some(venue)) => {
                    let merged = cov.venue_filled_qty.map_or(venue, |v| v.max(venue));
                    cov.venue_filled_qty = Some(merged);
                    cov.max_fillable_qty = cov.max_fillable_qty.max(merged);
                    Self::apply_fill_coverage(order)
                }
                (Some(_), None) => false,
                (None, venue) => venue.is_some_and(|v| fills_exceed(v, filled)),
            }
        } else {
            if let Some(reason) = reason {
                order.rejection_reason = Some(reason);
            }
            Self::enter_venue_terminal(order, state, venue_filled_qty)
        };
        let mut out = outcome_from_order(order, false, false, None);
        out.reconcile_required = reconcile;
        self.settle(cid, prev);
        Ok(out)
    }

    pub fn on_fill(&mut self, fill: OmsFill) -> Result<OmsEventOutcome, OmsError> {
        if fill.trade_id.is_empty() || fill.fill_qty <= Decimal::ZERO {
            return Err(OmsError::InvalidOrder(
                "fill trade_id must be non-empty and fill_qty must be positive",
            ));
        }
        let key: TradeKey = (fill.venue_id, fill.market_id, fill.trade_id.clone());

        let resolved_cid = fill
            .client_id
            .as_deref()
            .filter(|cid| self.orders.contains_key(*cid))
            .map(str::to_owned)
            .or_else(|| {
                fill.order_id.as_deref().and_then(|oid| {
                    self.order_id_to_client_id
                        .get(&(fill.venue_id, oid.to_owned()))
                        .cloned()
                })
            });

        if self.seen_trades.contains(&key) {
            let (state, reserved_qty, order_id, coverage_pending) = resolved_cid
                .as_deref()
                .and_then(|c| self.orders.get(c))
                .map_or((None, Decimal::ZERO, fill.order_id.clone(), false), |o| {
                    (
                        Some(o.state),
                        o.reserved_qty,
                        o.order_id.clone().or(fill.order_id.clone()),
                        o.pending_fill_coverage.is_some(),
                    )
                });
            return Ok(OmsEventOutcome {
                client_id: resolved_cid,
                order_id,
                state,
                reserved_qty,
                recancel_required: false,
                duplicate_fill: true,
                hedge_demand: None,
                reconcile_required: false,
                overfill_qty: None,
                fill_coverage_pending: coverage_pending,
            });
        }

        let Some(cid) = resolved_cid else {
            self.seen_trades.insert(key);
            let hedge_demand = HedgeDemand {
                trade_id: fill.trade_id.clone(),
                client_id: fill.client_id.clone(),
                order_id: fill.order_id.clone(),
                venue_id: fill.venue_id,
                market_id: fill.market_id,
                hedge_side: fill.side.opposite(),
                qty: fill.fill_qty,
                fill_price: fill.fill_price,
            };
            return Ok(OmsEventOutcome {
                client_id: fill.client_id,
                order_id: fill.order_id,
                state: None,
                reserved_qty: Decimal::ZERO,
                recancel_required: false,
                duplicate_fill: false,
                hedge_demand: Some(hedge_demand),
                reconcile_required: false,
                overfill_qty: None,
                fill_coverage_pending: false,
            });
        };

        let prev = self.reserved_of(&cid);
        let order = self.orders.get_mut(&cid).expect("resolved client_id");
        if order.venue_id != fill.venue_id
            || order.market_id != fill.market_id
            || order.side != fill.side
        {
            return Err(OmsError::FillIdentityMismatch {
                trade_id: fill.trade_id,
                client_id: cid,
                fill_venue: fill.venue_id,
                fill_market: fill.market_id,
                fill_side: fill.side,
                order_venue: order.venue_id,
                order_market: order.market_id,
                order_side: order.side,
            });
        }
        Self::check_order_id_free(
            &self.order_id_to_client_id,
            order.venue_id,
            &cid,
            fill.order_id.as_deref(),
        )?;
        self.seen_trades.insert(key);
        Self::bind_order_id(
            order,
            &mut self.order_id_to_client_id,
            fill.order_id.as_deref(),
        );

        let hedge_demand = HedgeDemand {
            trade_id: fill.trade_id.clone(),
            client_id: Some(order.client_id.clone()),
            order_id: order.order_id.clone().or(fill.order_id.clone()),
            venue_id: order.venue_id,
            market_id: order.market_id,
            hedge_side: order.side.opposite(),
            qty: fill.fill_qty,
            fill_price: fill.fill_price,
        };

        let max_fillable = Self::max_fillable(order);
        order.filled_qty += fill.fill_qty;
        let overfill = order.filled_qty - max_fillable;
        let overfill_qty = (overfill > Decimal::ZERO).then_some(overfill);
        let mut reconcile = overfill_qty.is_some();

        match order.state {
            OmsOrderState::PendingCreate
            | OmsOrderState::GatewayAccepted202
            | OmsOrderState::Open
            | OmsOrderState::PartiallyFilled => {
                order.remaining_qty = (order.original_qty - order.filled_qty).max(Decimal::ZERO);
                order.reserved_qty = order.remaining_qty;
                order.state = if order.remaining_qty == Decimal::ZERO {
                    OmsOrderState::Filled
                } else {
                    OmsOrderState::PartiallyFilled
                };
            }
            OmsOrderState::PendingModify => {
                if Self::apply_fill_with_pending_modify(order) {
                    order.state = OmsOrderState::Filled;
                }
            }
            OmsOrderState::PendingCancel if order.pending_modify.is_some() => {
                if Self::apply_fill_with_pending_modify(order) {
                    order.pending_cancel = None;
                    order.state = OmsOrderState::Filled;
                }
            }
            OmsOrderState::PendingCancel => {
                order.remaining_qty = (order.original_qty - order.filled_qty).max(Decimal::ZERO);
                order.reserved_qty = order.remaining_qty;
                if order.remaining_qty == Decimal::ZERO {
                    order.pending_cancel = None;
                    order.state = OmsOrderState::Filled;
                }
            }
            OmsOrderState::CancelledLocally
            | OmsOrderState::Filled
            | OmsOrderState::Canceled
            | OmsOrderState::Rejected => {
                if order.pending_fill_coverage.is_some() {
                    reconcile |= Self::apply_fill_coverage(order);
                } else {
                    reconcile = true;
                }
            }
        }

        let mut out = outcome_from_order(order, false, false, Some(hedge_demand));
        out.overfill_qty = overfill_qty;
        out.reconcile_required = reconcile;
        self.settle(&cid, prev);
        Ok(out)
    }

    fn apply_fill_with_pending_modify(order: &mut OmsOrder) -> bool {
        if order.pending_modify.is_none() {
            return false;
        }
        Self::refresh_modify_reserve(order);
        if order.reserved_qty == Decimal::ZERO {
            order.pending_modify = None;
            true
        } else {
            false
        }
    }
}
