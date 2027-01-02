//! Placement and bounded receipt handling for the live Arcus port.
use super::*;

fn local_rejection(req: &VenueOrderReq, reason: &'static str) -> VenueOrderResult {
    VenueOrderResult {
        client_order_id: req.client_order_id.clone(),
        exchange_order_id: None,
        status: VenueOrderStatus::Rejected,
        filled_qty: Decimal::ZERO,
        avg_fill_price: None,
        reason: Some(reason.to_owned()),
    }
}

fn uncertain(req: &VenueOrderReq, oid: Option<String>, reason: &'static str) -> VenueOrderResult {
    VenueOrderResult {
        client_order_id: req.client_order_id.clone(),
        exchange_order_id: oid,
        status: VenueOrderStatus::UncertainTimeout,
        filled_qty: Decimal::ZERO,
        avg_fill_price: None,
        reason: Some(reason.to_owned()),
    }
}

impl ArcusLivePort {
    pub(super) async fn submit_with_journal_inner(
        &self,
        req: &VenueOrderReq,
        before_send: &mut super::super::super::BeforeSend<'_>,
        urgent: bool,
    ) -> Result<VenueOrderResult> {
        let trading = self
            .trading
            .as_ref()
            .context("ArcusLivePort is read-only (no ARCUS_API_PRIVATE_KEY configured)")?;
        ensure!(
            self.lineage_clear(None, Some(&req.client_order_id)),
            super::lineage::CONFLICT
        );
        let Ok(px) = quantize_price_for_ticks(
            req.limit_price,
            self.market.tick_size,
            &self.market.tick_tiers,
            req.is_buy,
        ) else {
            return Ok(local_rejection(req, "arcus_local_price_quantize_failed"));
        };
        let qty = quantize_qty_for_step(req.qty, self.market.step_size);
        if qty <= Decimal::ZERO {
            return Ok(local_rejection(req, "quantized_qty_zero"));
        }
        let tif = match req.tif {
            OrderTimeInForce::Ioc => ArcusTif::Ioc,
            OrderTimeInForce::PostOnly => ArcusTif::Alo,
            OrderTimeInForce::Gtc => ArcusTif::Gtt,
        };
        let order = ArcusLimitOrder {
            side: if req.is_buy {
                ArcusSide::Buy
            } else {
                ArcusSide::Sell
            },
            quantity: qty,
            price: px,
            time_in_force: tif,
            reduce_only: req.reduce_only,
            client_id: &req.client_order_id,
        };
        invalidate_arcus_account_cache(&self.cache_key).await;
        // A local signing failure cannot have reached the engine. Never infer
        // non-delivery from the text of an error after submit_limit begins.
        let prepared = match trading.prepare_limit(&self.market, order) {
            Ok(p) => p,
            Err(_) => {
                tracing::warn!("arcus local prepare_limit rejected");
                return Ok(local_rejection(req, "arcus_local_prepare_failed"));
            }
        };
        let wire = VenueOrderReq {
            qty,
            limit_price: px,
            ..req.clone()
        };
        ensure!(
            self.local_lineage_clear(None, Some(&wire.client_order_id))
                && self
                    .passive_witness
                    .as_ref()
                    .is_none_or(|w| w.allows_submission(self.market.market_id, &wire)),
            super::lineage::CONFLICT
        );
        before_send(&wire, Some(u32::from(self.market.market_id)))?;
        let submitted_at = Instant::now();
        // Journaling may block. Recheck without holding the WS lock across the
        // callback. A conflict during the callback leaves the journal unresolved.
        ensure!(
            self.local_lineage_clear(None, Some(&wire.client_order_id))
                && self
                    .passive_witness
                    .as_ref()
                    .is_none_or(|w| w.record_submission(
                        self.market.market_id,
                        &wire,
                        submitted_at
                    )),
            super::lineage::CONFLICT
        );
        self.last_submit_ack_rtt_ms
            .store(u64::MAX, std::sync::atomic::Ordering::Release);
        let submit_started = std::time::Instant::now();
        let place_res = trading.submit_limit(prepared).await;
        if place_res.is_ok() {
            let elapsed = submit_started.elapsed();
            let raw_ms = elapsed.as_millis().min(u64::MAX as u128 - 1) as u64;
            let ack_ms = if elapsed.as_nanos() > 0 {
                raw_ms.max(1)
            } else {
                0
            };
            self.last_submit_ack_rtt_ms
                .store(ack_ms, std::sync::atomic::Ordering::Release);
        }
        invalidate_arcus_account_cache(&self.cache_key).await;
        match place_res {
            Ok(receipt) => {
                if let Some(oid) = receipt.order_id.as_deref() {
                    if let Some(w) = &self.passive_witness
                        && !w.bind_receipt(self.market.market_id, &req.client_order_id, oid)
                    {
                        return Ok(uncertain(req, receipt.order_id, super::lineage::CONFLICT));
                    }
                    if let Some(res) = self
                        .try_wait_passive_submit_receipt(req, oid, qty, px, submitted_at, urgent)
                        .await
                    {
                        return Ok(self.checked_receipt(res));
                    }
                    match vwap::poll_arcus_order_receipt_with_budget(
                        self,
                        req,
                        oid,
                        qty,
                        px,
                        &vwap::ARCUS_RECEIPT_POLL_BACKOFF_MS,
                        vwap::ARCUS_RECEIPT_POLL_TOTAL_BUDGET,
                    )
                    .await
                    {
                        vwap::ArcusReceiptPollOutcome::Terminal(status, filled) => {
                            // Only poll `/v1/fills` synchronously once the position is already
                            // fully hedged (non-urgent complete fill); urgent or partial fills
                            // return immediately so hedging / orphan unwind / ADL never stalls.
                            let avg_fill_price = if !urgent && status == VenueOrderStatus::Filled {
                                self.resolve_bound_fill_vwap(
                                    oid,
                                    filled,
                                    Some(vwap::FillBinding::submitted(&wire)),
                                )
                                .await
                            } else {
                                None
                            };
                            return Ok(self.checked_receipt(VenueOrderResult {
                                client_order_id: req.client_order_id.clone(),
                                exchange_order_id: Some(oid.to_owned()),
                                status,
                                filled_qty: filled,
                                avg_fill_price,
                                reason: receipt
                                    .rejection_reason
                                    .map(|_| "arcus_rejected".to_owned()),
                            }));
                        }
                        vwap::ArcusReceiptPollOutcome::Resting => {
                            return Ok(self.checked_receipt(VenueOrderResult {
                                client_order_id: req.client_order_id.clone(),
                                exchange_order_id: Some(oid.to_owned()),
                                status: VenueOrderStatus::Resting,
                                filled_qty: Decimal::ZERO,
                                avg_fill_price: None,
                                reason: None,
                            }));
                        }
                        vwap::ArcusReceiptPollOutcome::Uncertain(reason) => {
                            return Ok(uncertain(req, receipt.order_id, reason));
                        }
                    }
                }
                Ok(uncertain(req, None, "arcus_receipt_requires_reconcile"))
            }
            Err(err) => Ok(classify_arcus_submit_err(&req.client_order_id, err)),
        }
    }
}

#[cfg(test)]
#[path = "venue_port_live_arcus_m50_tests.rs"]
mod m50_tests;
