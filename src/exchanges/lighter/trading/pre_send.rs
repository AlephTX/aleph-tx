//! Pre-send durable COI identity hook for `LighterTrading`.

use super::*;

use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;

#[derive(Debug, Clone)]
pub(crate) struct SignedOrderIdentity {
    pub client_order_index: i64,
    pub tx_hash: String,
    #[cfg_attr(not(test), allow(dead_code))]
    pub normalized_size: f64,
    #[cfg_attr(not(test), allow(dead_code))]
    pub normalized_price: f64,
    pub normalized_size_dec: Decimal,
    pub normalized_price_dec: Decimal,
}

fn quantized_float_to_decimal(val: f64, scale: f64) -> Decimal {
    if val.is_finite() && scale.is_finite() && scale > 0.0 {
        let scale_round = scale.round();
        if (scale - scale_round).abs() < 1e-6 && (1.0..1e15).contains(&scale_round) {
            let units = (val * scale_round).round();
            if units.is_finite() && units.abs() < 1e15 {
                let num = Decimal::from(units as i128);
                let den = Decimal::from(scale_round as i128);
                return (num / den).normalize();
            }
        }
    }
    Decimal::from_f64_retain(val).unwrap_or(Decimal::ZERO)
}

#[derive(Debug)]
pub(crate) enum PlaceOrderPreSendError {
    PreSubmit(anyhow::Error),
    PostSign {
        err: anyhow::Error,
        identity: SignedOrderIdentity,
    },
}

/// Start independent client sequences far apart, with half the 48-bit wire range left to grow.
pub(super) fn client_order_counter_start(session: uuid::Uuid) -> i64 {
    let mask = aleph_domain::LighterClientOrderIndex::MAX >> 1;
    ((session.as_u64_pair().1 & mask) + 1) as i64
}

impl LighterTrading {
    pub(crate) fn rest_base_url(&self) -> &str {
        &self.base_url
    }

    /// Sign a single order, invoke `on_signed` synchronously before tracker
    /// reservation or HTTP dispatch so the caller can durably journal
    /// `(client_id, client_order_index, normalized_size, normalized_price)`,
    /// and always preserve the signed `identity` on post-sign errors.
    pub(crate) async fn place_order_with_pre_send_hook<F>(
        &self,
        params: OrderParams,
        on_signed: F,
    ) -> std::result::Result<OrderResult, PlaceOrderPreSendError>
    where
        F: FnOnce(&SignedOrderIdentity) -> Result<()>,
    {
        self.place_order_with_trace(params, on_signed, None).await
    }

    pub(crate) async fn place_order_with_trace<F>(
        &self,
        params: OrderParams,
        on_signed: F,
        mut trace: Option<&mut LatencyTrace>,
    ) -> std::result::Result<OrderResult, PlaceOrderPreSendError>
    where
        F: FnOnce(&SignedOrderIdentity) -> Result<()>,
    {
        let params = self
            .normalize_order(params)
            .map_err(PlaceOrderPreSendError::PreSubmit)?;
        let lane = self.lane_for_order(params.order_type);
        let _submission = lane.submission_lock.lock().await;
        self.ensure_can_place(&params, None)
            .map_err(PlaceOrderPreSendError::PreSubmit)?;
        let (nonce, tx_type, tx_info, tx_hash, client_order_index) = self
            .sign_order_on_lane(lane, &params)
            .await
            .map_err(PlaceOrderPreSendError::PreSubmit)?;
        if let Some(trace) = trace.as_deref_mut() {
            trace.set_signed(SystemClock.now_monotonic_ns());
        }
        self.ensure_can_place(&params, None)
            .map_err(PlaceOrderPreSendError::PreSubmit)?;

        let identity = SignedOrderIdentity {
            client_order_index,
            tx_hash: tx_hash.clone(),
            normalized_size: params.size,
            normalized_price: params.price,
            normalized_size_dec: quantized_float_to_decimal(params.size, self.size_multiplier),
            normalized_price_dec: quantized_float_to_decimal(params.price, self.price_multiplier),
        };
        on_signed(&identity).map_err(PlaceOrderPreSendError::PreSubmit)?;

        let tracker_side = match params.side {
            Side::Buy => TrackerSide::Buy,
            Side::Sell => TrackerSide::Sell,
        };
        if let Some(ref tracker) = self.order_tracker {
            if !tracker.start_tracking_order(
                client_order_index,
                tracker_side,
                params.price,
                params.size,
                params.reduce_only,
            ) {
                return Err(PlaceOrderPreSendError::PreSubmit(anyhow::anyhow!(
                    "Tracker refused order reservation"
                )));
            }
            if let Err(err) = self
                .ensure_can_place_with_pending(&params, None, false)
                .and_then(|()| {
                    if params.reduce_only {
                        Ok(())
                    } else {
                        self.ensure_side_exposure_within_cap(params.side)
                    }
                })
            {
                tracker.mark_failed(client_order_index);
                return Err(PlaceOrderPreSendError::PreSubmit(err));
            }
            tracker.mark_submission_uncertain(client_order_index);
        }

        tracing::info!(
            api_key_index = lane.api_key_index,
            "Signed {} order: price={} size={} type={:?} tx_hash={} coi={}",
            params.side,
            params.price,
            params.size,
            params.order_type,
            tx_hash,
            client_order_index
        );

        let mut guard = SubmissionGuard::new(self.order_tracker.as_deref());
        match lane
            .send_tx_inner(
                &self.client,
                &self.send_tx_url,
                Some(nonce),
                tx_type,
                tx_info,
                trace,
            )
            .await
        {
            Ok(_) => {
                guard.disarm();
                tracing::info!("Order submitted: tx_hash={}", tx_hash);
                Ok(OrderResult {
                    tx_hash,
                    client_order_index,
                })
            }
            Err(err) => {
                if !is_uncertain(&err) {
                    if let Some(tracker) = &self.order_tracker {
                        tracker.mark_failed(client_order_index);
                    }
                    guard.disarm();
                }
                Err(PlaceOrderPreSendError::PostSign { err, identity })
            }
        }
    }

    /// Reconcile an attached [`OrderTracker`] when a REST terminal proof +
    /// position watermark confirms final fill quantity and post-order position.
    pub(crate) fn confirm_tracker_order_terminal(
        &self,
        client_order_index: i64,
        filled_qty: Decimal,
        after_pos: Decimal,
    ) -> anyhow::Result<()> {
        if let Some(tracker) = &self.order_tracker {
            anyhow::ensure!(
                filled_qty
                    .to_f64()
                    .zip(after_pos.to_f64())
                    .is_some_and(|(qty, position)| tracker.confirm_rest_order_terminal(
                        client_order_index,
                        qty,
                        position
                    )),
                "terminal proof contradicts tracked Lighter order"
            );
        }
        Ok(())
    }
}

#[cfg(test)]
mod counter_tests {
    use super::client_order_counter_start;
    use aleph_domain::LighterClientOrderIndex;
    use uuid::Uuid;

    #[test]
    fn session_bits_choose_independent_valid_counter_starts_with_headroom() {
        for bits in [0, 1, 1 << 46, u64::MAX] {
            let start = client_order_counter_start(Uuid::from_u128(bits.into())) as u64;
            assert!(LighterClientOrderIndex::new(start).is_ok());
            assert!(LighterClientOrderIndex::MAX - start >= (1 << 47) - 1);
        }
        assert_ne!(
            client_order_counter_start(Uuid::from_u128(1)),
            client_order_counter_start(Uuid::from_u128(2))
        );
    }
}
