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

    /// Submit one Lighter order over WebSocket `jsonapi/sendtx` when healthy,
    /// falling back to WAF-checked REST only when WS is absent/unavailable.
    pub(crate) async fn place_order_ws_preferred<F>(
        &self,
        params: OrderParams,
        ws: Option<&mut crate::exchanges::lighter::ws_session::LighterWsSession>,
        now_ms: u64,
        on_signed: F,
    ) -> std::result::Result<OrderResult, PlaceOrderPreSendError>
    where
        F: FnOnce(&SignedOrderIdentity) -> Result<()>,
    {
        self.place_order_ws_preferred_inner(params, ws, now_ms, None, on_signed, None)
            .await
    }

    /// Submit one Lighter order over WebSocket `jsonapi/sendtx` with an explicit venue-verified
    /// position proof (required for `reduce_only` orders when no `OrderTracker` is attached).
    pub(crate) async fn place_order_ws_preferred_with_pos<F>(
        &self,
        params: OrderParams,
        ws: Option<&mut crate::exchanges::lighter::ws_session::LighterWsSession>,
        now_ms: u64,
        verified_position: Option<f64>,
        on_signed: F,
    ) -> std::result::Result<OrderResult, PlaceOrderPreSendError>
    where
        F: FnOnce(&SignedOrderIdentity) -> Result<()>,
    {
        self.place_order_ws_preferred_inner(params, ws, now_ms, verified_position, on_signed, None)
            .await
    }

    pub(crate) async fn place_order_ws_preferred_traced<F>(
        &self,
        params: OrderParams,
        ws: Option<&mut crate::exchanges::lighter::ws_session::LighterWsSession>,
        now_ms: u64,
        on_signed: F,
        trace: Option<&mut LatencyTrace>,
    ) -> std::result::Result<OrderResult, PlaceOrderPreSendError>
    where
        F: FnOnce(&SignedOrderIdentity) -> Result<()>,
    {
        self.place_order_ws_preferred_inner(params, ws, now_ms, None, on_signed, trace)
            .await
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
        if let Err(err) = self.ensure_can_place(&params, None) {
            lane.release_unconsumed_nonce(nonce);
            return Err(PlaceOrderPreSendError::PreSubmit(err));
        }

        let identity = SignedOrderIdentity {
            client_order_index,
            tx_hash: tx_hash.clone(),
            normalized_size: params.size,
            normalized_price: params.price,
            normalized_size_dec: quantized_float_to_decimal(params.size, self.size_multiplier),
            normalized_price_dec: quantized_float_to_decimal(params.price, self.price_multiplier),
        };
        if let Err(err) = on_signed(&identity) {
            lane.release_unconsumed_nonce(nonce);
            return Err(PlaceOrderPreSendError::PreSubmit(err));
        }

        self.reserve_signed_order_tracker(lane, nonce, &params, None, client_order_index)
            .map_err(PlaceOrderPreSendError::PreSubmit)?;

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

    /// Reserve the order in `order_tracker` and enforce post-reservation limits; releases
    /// `nonce` on pre-send failure so the lane is never permanently wedged.
    pub(super) fn reserve_signed_order_tracker(
        &self,
        lane: &SigningLane,
        nonce: i64,
        params: &OrderParams,
        verified_position: Option<f64>,
        client_order_index: i64,
    ) -> Result<()> {
        let Some(ref tracker) = self.order_tracker else {
            return Ok(());
        };
        let tracker_side = match params.side {
            Side::Buy => TrackerSide::Buy,
            Side::Sell => TrackerSide::Sell,
        };
        if !tracker.start_tracking_order(
            client_order_index,
            tracker_side,
            params.price,
            params.size,
            params.reduce_only,
        ) {
            lane.release_unconsumed_nonce(nonce);
            anyhow::bail!("Tracker refused order reservation");
        }
        if let Err(err) = self
            .ensure_can_place_with_pending(params, verified_position, false)
            .and_then(|()| {
                if params.reduce_only {
                    Ok(())
                } else {
                    self.ensure_side_exposure_within_cap(params.side)
                }
            })
        {
            tracker.mark_failed(client_order_index);
            lane.release_unconsumed_nonce(nonce);
            return Err(err);
        }
        tracker.mark_submission_uncertain(client_order_index);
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

#[cfg(test)]
pub(crate) mod pre_send_nonce_tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

    pub(crate) async fn spawn_mock_lt(
        on_next_nonce: impl Fn() + Send + Sync + 'static,
    ) -> (
        String,
        Arc<AtomicUsize>,
        Arc<AtomicUsize>,
        tokio::task::JoinHandle<()>,
    ) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let nonce_calls = Arc::new(AtomicUsize::new(0));
        let send_calls = Arc::new(AtomicUsize::new(0));
        let nc = Arc::clone(&nonce_calls);
        let sc = Arc::clone(&send_calls);
        let hook = Arc::new(on_next_nonce);
        let task = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let mut reader = BufReader::new(stream);
                let mut req_line = String::new();
                if reader.read_line(&mut req_line).await.unwrap_or(0) == 0 {
                    continue;
                }
                let mut content_len = 0usize;
                loop {
                    let mut hdr = String::new();
                    reader.read_line(&mut hdr).await.unwrap();
                    if hdr.trim().is_empty() {
                        break;
                    }
                    if let Some(v) = hdr.to_ascii_lowercase().strip_prefix("content-length:") {
                        content_len = v.trim().parse().unwrap_or(0);
                    }
                }
                let mut body = vec![0u8; content_len];
                if content_len > 0 {
                    reader.read_exact(&mut body).await.unwrap();
                }
                let path = req_line
                    .split_whitespace()
                    .nth(1)
                    .unwrap_or("/")
                    .split('?')
                    .next()
                    .unwrap_or("/");
                let resp = if path == "/api/v1/nextNonce" {
                    let n = 50 + nc.fetch_add(1, Ordering::AcqRel);
                    hook();
                    serde_json::json!({"nonce": n}).to_string()
                } else if path == "/api/v1/sendTx" {
                    let s = sc.fetch_add(1, Ordering::AcqRel);
                    serde_json::json!({"code": 200, "tx_hash": format!("0xok{s}")}).to_string()
                } else {
                    panic!("unexpected path: {path}");
                };
                let mut stream = reader.into_inner();
                stream
                    .write_all(
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            resp.len(),
                            resp
                        )
                        .as_bytes(),
                    )
                    .await
                    .unwrap();
            }
        });
        (url, nonce_calls, send_calls, task)
    }

    fn post_only(price: f64, size: f64) -> OrderParams {
        OrderParams {
            size,
            price,
            side: Side::Buy,
            order_type: OrderType::PostOnly,
            reduce_only: false,
        }
    }

    #[tokio::test]
    async fn post_sign_pre_submit_failures_release_nonce_for_subsequent_orders() {
        let tracker = Arc::new(OrderTracker::new());
        let trip_band_on_nonce = Arc::new(AtomicBool::new(false));
        let band_flag = Arc::clone(&trip_band_on_nonce);
        let trading_slot: Arc<std::sync::Mutex<Option<Arc<LighterTrading>>>> =
            Arc::new(std::sync::Mutex::new(None));
        let slot_srv = Arc::clone(&trading_slot);

        let (url, _, send_calls, srv) = spawn_mock_lt(move || {
            if band_flag.swap(false, Ordering::AcqRel)
                && let Some(t) = slot_srv.lock().unwrap().as_ref()
            {
                // Tight band makes price=2000.0 fail post-sign ensure_can_place.
                t.set_reference_price_band(1000.0, 1.0);
            }
        })
        .await;

        let mut inner = LighterTrading::mock_multi_lane_test_client(&url, 10, 7, None, None);
        inner.set_order_tracker(Arc::clone(&tracker));
        let trading = Arc::new(inner);
        *trading_slot.lock().unwrap() = Some(Arc::clone(&trading));

        // 1. Post-sign ensure_can_place failure releases nonce 50.
        trip_band_on_nonce.store(true, Ordering::Release);
        let err1 = trading
            .place_order_with_pre_send_hook(post_only(2000.0, 0.01), |_| Ok(()))
            .await
            .unwrap_err();
        assert!(matches!(err1, PlaceOrderPreSendError::PreSubmit(_)));
        assert_eq!(trading.maker_lane.lock_watchdog().unwrap().pending_len(), 0);
        assert_eq!(send_calls.load(Ordering::Acquire), 0);

        trading.set_reference_price_band(2000.0, 5_000.0);
        let res1 = trading
            .place_order_with_pre_send_hook(post_only(2001.0, 0.01), |_| Ok(()))
            .await
            .unwrap();
        tracker.mark_failed(res1.client_order_index);
        assert_eq!(send_calls.load(Ordering::Acquire), 1);

        // 2. on_signed failure releases nonce 51.
        let err2 = trading
            .place_order_with_pre_send_hook(post_only(2002.0, 0.01), |_| {
                anyhow::bail!("journal write failed")
            })
            .await
            .unwrap_err();
        assert!(matches!(err2, PlaceOrderPreSendError::PreSubmit(_)));
        assert_eq!(trading.maker_lane.lock_watchdog().unwrap().pending_len(), 0);
        let res2 = trading
            .place_order_with_pre_send_hook(post_only(2003.0, 0.01), |_| Ok(()))
            .await
            .unwrap();
        tracker.mark_failed(res2.client_order_index);
        assert_eq!(send_calls.load(Ordering::Acquire), 2);

        // 3. Tracker start_tracking_order refusal releases nonce 52.
        let dup_tracker = Arc::clone(&tracker);
        let err3 = trading
            .place_order_with_pre_send_hook(post_only(2004.0, 0.01), move |id| {
                assert!(dup_tracker.start_tracking_order(
                    id.client_order_index,
                    TrackerSide::Buy,
                    2004.0,
                    0.01,
                    false,
                ));
                Ok(())
            })
            .await
            .unwrap_err();
        assert!(matches!(err3, PlaceOrderPreSendError::PreSubmit(_)));
        assert_eq!(trading.maker_lane.lock_watchdog().unwrap().pending_len(), 0);
        let res3 = trading
            .place_order_with_pre_send_hook(post_only(2005.0, 0.01), |_| Ok(()))
            .await
            .unwrap();
        tracker.mark_failed(res3.client_order_index);
        assert_eq!(send_calls.load(Ordering::Acquire), 3);

        // 4. Side exposure cap failure releases nonce 53 in both pre_send and place_order.
        trading.set_max_worst_case_position(0.005);
        let err4 = trading
            .place_order_with_pre_send_hook(post_only(2006.0, 0.01), |_| Ok(()))
            .await
            .unwrap_err();
        assert!(matches!(err4, PlaceOrderPreSendError::PreSubmit(_)));
        assert_eq!(trading.maker_lane.lock_watchdog().unwrap().pending_len(), 0);

        assert!(trading.place_order(post_only(2007.0, 0.01)).await.is_err());
        assert_eq!(trading.maker_lane.lock_watchdog().unwrap().pending_len(), 0);

        trading.set_max_worst_case_position(1.0);
        trading.place_order(post_only(2008.0, 0.01)).await.unwrap();
        assert_eq!(send_calls.load(Ordering::Acquire), 4);
        assert_eq!(
            trading
                .maker_lane
                .lock_watchdog()
                .unwrap()
                .released_unconsumed_count(),
            5
        );

        srv.abort();
    }

    #[tokio::test]
    async fn ws_preferred_with_pos_enforces_reduce_only_proof_without_tracker() {
        let (url, _, send_calls, srv) = spawn_mock_lt(|| {}).await;
        let trading = LighterTrading::mock_multi_lane_test_client(&url, 10, 7, None, None);
        let buy_ro_ioc = OrderParams {
            size: 0.0433,
            price: 692.0,
            side: Side::Buy,
            order_type: OrderType::Ioc,
            reduce_only: true,
        };

        // 1. Missing verified_position without OrderTracker must fail closed before signing.
        let err_none = trading
            .place_order_ws_preferred_with_pos(buy_ro_ioc.clone(), None, 1_000, None, |_| Ok(()))
            .await
            .unwrap_err();
        assert!(matches!(err_none, PlaceOrderPreSendError::PreSubmit(_)));
        assert_eq!(send_calls.load(Ordering::Acquire), 0);

        // 2. Wrong-direction verified_position (+0.0433 long vs Buy reduce-only) must fail closed.
        let err_dir = trading
            .place_order_ws_preferred_with_pos(
                buy_ro_ioc.clone(),
                None,
                1_005,
                Some(0.0433),
                |_| Ok(()),
            )
            .await
            .unwrap_err();
        assert!(matches!(err_dir, PlaceOrderPreSendError::PreSubmit(_)));
        assert_eq!(send_calls.load(Ordering::Acquire), 0);

        // 3. Matching short verified_position (-0.0433) succeeds for both reduce-only IOC and PostOnly.
        let ok_ioc = trading
            .place_order_ws_preferred_with_pos(buy_ro_ioc, None, 1_010, Some(-0.0433), |_| Ok(()))
            .await
            .expect("reduce-only IOC with valid short verified_position must succeed");
        assert!(ok_ioc.client_order_index > 0);
        let buy_ro_alo = OrderParams {
            size: 0.0433,
            price: 691.0,
            side: Side::Buy,
            order_type: OrderType::PostOnly,
            reduce_only: true,
        };
        let ok_alo = trading
            .place_order_ws_preferred_with_pos(buy_ro_alo, None, 1_020, Some(-0.0433), |_| Ok(()))
            .await
            .expect("reduce-only PostOnly with valid short verified_position must succeed");
        assert!(ok_alo.client_order_index > 0);
        assert_eq!(send_calls.load(Ordering::Acquire), 2);
        srv.abort();
    }
}
