//! Pre-send durable COI identity hook for `LighterTrading`.

use super::*;

#[derive(Debug, Clone)]
pub(crate) struct SignedOrderIdentity {
    pub client_order_index: i64,
    pub tx_hash: String,
    pub normalized_size: f64,
    pub normalized_price: f64,
}

#[derive(Debug)]
pub(crate) enum PlaceOrderPreSendError {
    PreSubmit(anyhow::Error),
    PostSign {
        err: anyhow::Error,
        identity: SignedOrderIdentity,
    },
}

impl LighterTrading {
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
        self.ensure_can_place(&params, None)
            .map_err(PlaceOrderPreSendError::PreSubmit)?;

        let identity = SignedOrderIdentity {
            client_order_index,
            tx_hash: tx_hash.clone(),
            normalized_size: params.size,
            normalized_price: params.price,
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
            .send_tx_with_nonce(&self.client, &self.send_tx_url, nonce, tx_type, tx_info)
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
}
