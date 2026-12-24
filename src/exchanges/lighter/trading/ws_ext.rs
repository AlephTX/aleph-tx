//! WS-first execution, monotonic nonce resync, WAF 405 circuit breaker, and
//! static market-precision constructors for [`LighterTrading`].

use super::pre_send::{PlaceOrderPreSendError, SignedOrderIdentity};
use super::{
    LighterCredentials, LighterTrading, MarketDetail, NonceReuseWatchdog, SigningLane,
    SubmissionGuard, cancel_order_intent_digest, is_invalid_nonce_rejection, is_uncertain,
};
use crate::exchanges::lighter::private_ws::LighterAuthProvider;
use crate::exchanges::lighter::ws_session::{
    LaneNonceState, LighterMarketPrecision, LighterWsSession, LighterWsTxOutcome,
    RestWafCircuitBreaker,
};
use anyhow::{Context, Result, bail, ensure};
use async_trait::async_trait;
use k256::elliptic_curve::zeroize::Zeroizing;
use reqwest::Client;
use rust_decimal::Decimal;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

fn is_invalid_nonce_ws(code: Option<i32>, msg: &str) -> bool {
    code == Some(21104)
        || msg.contains("21104")
        || msg.to_ascii_lowercase().contains("invalid nonce")
}

#[derive(serde::Deserialize)]
struct OrderBookDetailsPayload {
    order_book_details: Vec<MarketDetail>,
}

/// Selects which per-key lane on [`LighterTrading`] a transaction uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LighterLaneKind {
    Maker,
    Cancel,
    Taker,
}

#[derive(Clone)]
struct TradingSignerAuth {
    signer: Arc<crate::exchanges::lighter::ffi::LighterSigner>,
}

impl std::fmt::Debug for TradingSignerAuth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TradingSignerAuth")
            .field("signer", &"<redacted>")
            .finish()
    }
}

#[async_trait]
impl LighterAuthProvider for TradingSignerAuth {
    async fn create_auth_token(&self) -> Result<Zeroizing<String>> {
        let now_secs = LighterTrading::unix_now_secs()?;
        let deadline = now_secs
            .checked_add(super::AUTH_TOKEN_TTL_SECS)
            .context("Lighter auth token expiry overflow")?;
        let token = self
            .signer
            .create_auth_token(deadline)
            .map_err(|e| anyhow::anyhow!("Lighter WS auth token signing failed: {e}"))?;
        Ok(Zeroizing::new(token))
    }
}

fn quantized_dec(val: f64, scale: f64) -> Decimal {
    if val.is_finite() && scale.is_finite() && scale > 0.0 {
        let round_scale = scale.round();
        if (scale - round_scale).abs() < 1e-6 && (1.0..1e15).contains(&round_scale) {
            let units = (val * round_scale).round();
            if units.is_finite() && units.abs() < 1e15 {
                let num = Decimal::from(units as i128);
                let den = Decimal::from(round_scale as i128);
                return (num / den).normalize();
            }
        }
    }
    Decimal::from_f64_retain(val).unwrap_or(Decimal::ZERO)
}

async fn fetch_market_details_waf_aware(
    client: &Client,
    base_url: &str,
    market_id: i64,
    waf_breaker: Option<&RestWafCircuitBreaker>,
    now_ms: u64,
) -> Result<MarketDetail> {
    if let Some(breaker) = waf_breaker {
        breaker.ensure_rest_allowed()?;
    }
    let url = format!("{base_url}/api/v1/orderBookDetails?market_id={market_id}");
    let mut last_err: Option<anyhow::Error> = None;
    for attempt in 1..=3 {
        let resp = match client.get(&url).send().await {
            Ok(r) => r,
            Err(err) => {
                last_err = Some(err.into());
                if attempt < 3 {
                    tokio::time::sleep(Duration::from_millis(200 * attempt)).await;
                }
                continue;
            }
        };
        let status = resp.status();
        let has_waf_header = resp.headers().contains_key("x-amzn-waf-action");
        let body = resp.text().await.unwrap_or_default();
        if has_waf_header || RestWafCircuitBreaker::is_waf_or_405(Some(status.as_u16()), &body) {
            let reason = if has_waf_header {
                format!(
                    "Lighter orderBookDetails blocked by awswaf challenge (x-amzn-waf-action) HTTP {} (zero retries)",
                    status
                )
            } else {
                format!(
                    "Lighter orderBookDetails blocked by HTTP {} / WAF (zero retries)",
                    status
                )
            };
            if let Some(breaker) = waf_breaker {
                breaker.trip(&reason, now_ms);
            }
            bail!("{reason}");
        }
        if !status.is_success() {
            last_err = Some(anyhow::anyhow!("orderBookDetails HTTP {status}"));
            if attempt < 3 {
                tokio::time::sleep(Duration::from_millis(200 * attempt)).await;
            }
            continue;
        }
        let parsed: OrderBookDetailsPayload = serde_json::from_str(&body)
            .with_context(|| format!("invalid orderBookDetails JSON HTTP {status}"))?;
        let market = parsed
            .order_book_details
            .into_iter()
            .find(|m| m.market_id == market_id)
            .with_context(|| format!("Market {market_id} not found in orderBookDetails"))?;
        ensure!(
            market.market_type == "perp" && market.status == "active",
            "Lighter market {market_id} is not an active perpetual"
        );
        ensure!(
            market.size_decimals <= 12 && market.price_decimals <= 12,
            "Unsupported market precision"
        );
        return Ok(market);
    }
    Err(last_err.unwrap_or_else(|| anyhow::anyhow!("orderBookDetails failed")))
}

impl SigningLane {
    async fn finish_ws_rejection(
        &self,
        nonce: i64,
        code: Option<i32>,
        message: &str,
        ws: &LighterWsSession,
    ) {
        let invalid_nonce = is_invalid_nonce_ws(code, message);
        match self.lock_watchdog() {
            Ok(mut watchdog) => {
                if invalid_nonce {
                    let seen = NonceReuseWatchdog::ws_candidate_floor(
                        nonce,
                        ws.high_water_nonce(self.api_key_index),
                    );
                    watchdog.note_invalid_nonce(nonce, Some(seen));
                }
            }
            Err(err) => {
                tracing::error!(%err, "Lighter rejected nonce could not be released");
                return;
            }
        }
        if !invalid_nonce {
            *self.nonce_init.lock().await = true;
        }
    }
}

pub(super) fn build_lighter_http_client() -> Result<Client> {
    Ok(Client::builder()
        .no_proxy()
        .pool_max_idle_per_host(10)
        .pool_idle_timeout(Duration::from_secs(90))
        .tcp_keepalive(Duration::from_secs(60))
        .connect_timeout(Duration::from_secs(5))
        .timeout(Duration::from_secs(15))
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .user_agent("AlephTX/5.0")
        .build()?)
}

impl LighterTrading {
    /// Initialize [`LighterTrading`] with optional static market precision and
    /// an optional shared [`RestWafCircuitBreaker`]. When `static_precision` is
    /// `Some`, validates bounds and initializes offline with zero REST calls.
    pub async fn with_credentials_and_precision(
        market_id: impl Into<i64>,
        credentials: LighterCredentials,
        static_precision: Option<LighterMarketPrecision>,
        waf_breaker: Option<&RestWafCircuitBreaker>,
    ) -> Result<Self> {
        let market_id = market_id.into();
        ensure!(
            crate::exchanges::lighter::valid_market_id(market_id),
            "Invalid Lighter market ID"
        );
        if let Some(ref prec) = static_precision {
            prec.validate(None)?;
        }

        let LighterCredentials {
            base_url,
            chain_id,
            account_index,
            maker_key,
            cancel_key,
            taker_key,
        } = credentials;

        let quota = Arc::new(super::QuotaTracker::new());
        let init_lane = |key: super::ApiKeyCredentials,
                         lane_name: &'static str,
                         role: &str|
         -> Result<SigningLane> {
            let signer = Arc::new(
                super::super::ffi::LighterSigner::new(
                    &base_url,
                    &key.private_key,
                    chain_id,
                    key.api_key_index,
                    account_index,
                )
                .map_err(|e| anyhow::anyhow!("{role} signer init failed: {e}"))?,
            );
            Ok(SigningLane::new(
                lane_name,
                signer,
                chain_id,
                key.api_key_index,
                Arc::clone(&quota),
            ))
        };

        let maker_lane = init_lane(maker_key, "maker", "Maker")?;
        let cancel_lane = cancel_key
            .map(|k| init_lane(k, "cancel", "Cancel"))
            .transpose()?;
        let taker_lane = taker_key
            .map(|k| init_lane(k, "taker", "Taker"))
            .transpose()?;

        let client = build_lighter_http_client()?;

        let now_ms = u64::try_from(
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis(),
        )
        .unwrap_or(0);

        let (market_symbol, size_decimals, price_decimals) = if let Some(prec) = static_precision {
            (prec.symbol, prec.size_decimals, prec.price_decimals)
        } else {
            let d =
                fetch_market_details_waf_aware(&client, &base_url, market_id, waf_breaker, now_ms)
                    .await?;
            (d.symbol, d.size_decimals, d.price_decimals)
        };

        let counter_start = super::pre_send::client_order_counter_start(uuid::Uuid::new_v4());
        Ok(Self {
            maker_lane,
            cancel_lane,
            taker_lane,
            client,
            base_url: base_url.clone(),
            send_tx_url: format!("{base_url}/api/v1/sendTx"),
            send_tx_batch_url: format!("{base_url}/api/v1/sendTxBatch"),
            chain_id,
            account_index,
            market_id,
            market_symbol,
            size_multiplier: 10f64.powi(i32::from(size_decimals)),
            price_multiplier: 10f64.powi(i32::from(price_decimals)),
            client_order_counter: AtomicI64::new(counter_start),
            order_tracker: None,
            max_worst_case_position_bits: AtomicU64::new(super::UNSET_POSITION_CAP_BITS),
            ref_mid_bits: AtomicU64::new(super::UNSET_POSITION_CAP_BITS),
            max_price_band_bps_bits: AtomicU64::new(super::UNSET_POSITION_CAP_BITS),
            quota,
            limit_order_type: crate::exchange::OrderType::Limit,
            quote_expiry: None,
            auth_token_cache: parking_lot::Mutex::new(super::AuthTokenCacheState::default()),
            #[cfg(test)]
            test_auth_token: None,
        })
    }

    /// Return a [`LighterAuthProvider`] backed by the maker lane signer.
    pub fn ws_auth_provider(&self) -> Arc<dyn LighterAuthProvider> {
        Arc::new(TradingSignerAuth {
            signer: Arc::clone(&self.maker_lane.signer),
        })
    }

    pub fn api_key_index_for_lane(&self, lane: LighterLaneKind) -> i64 {
        match lane {
            LighterLaneKind::Maker => self.maker_lane.api_key_index,
            LighterLaneKind::Cancel => self.cancel_lane().api_key_index,
            LighterLaneKind::Taker => self
                .taker_lane
                .as_ref()
                .map_or(self.maker_lane.api_key_index, |l| l.api_key_index),
        }
    }

    fn resolve_lane(&self, lane: LighterLaneKind) -> &SigningLane {
        match lane {
            LighterLaneKind::Maker => &self.maker_lane,
            LighterLaneKind::Cancel => self.cancel_lane(),
            LighterLaneKind::Taker => self.taker_lane.as_ref().unwrap_or(&self.maker_lane),
        }
    }

    /// Fetch or recover monotonic nonce for `lane`, honoring `Reconciling`
    /// locks and [`RestWafCircuitBreaker`].
    pub async fn sync_lane_nonce_from_ws_or_rest(
        &self,
        lane_kind: LighterLaneKind,
        ws: Option<&mut LighterWsSession>,
        now_ms: u64,
    ) -> Result<i64> {
        self.sync_lane_nonce_inner(lane_kind, ws, None, now_ms)
            .await
            .map(|(n, _)| n)
    }

    async fn fetch_rest_nonce(
        &self,
        lane: &SigningLane,
        ws: Option<&LighterWsSession>,
        now_ms: u64,
    ) -> Result<i64> {
        if let Some(ws_session) = ws {
            ws_session.waf_breaker().ensure_rest_allowed()?;
        }
        lane.fetch_nonce(&self.client, &self.base_url, self.account_index)
            .await
            .inspect_err(|err| {
                if let Some(ws_session) = ws {
                    ws_session.waf_breaker().observe_error(err, now_ms);
                }
            })
    }

    async fn sync_lane_nonce_inner(
        &self,
        lane_kind: LighterLaneKind,
        mut ws: Option<&mut LighterWsSession>,
        idempotent_digest: Option<[u8; 32]>,
        now_ms: u64,
    ) -> Result<(i64, bool)> {
        let lane = self.resolve_lane(lane_kind);
        let api_key = lane.api_key_index;

        if let Some(ws_session) = ws.as_deref_mut()
            && let LaneNonceState::Reconciling {
                ambiguous_nonce, ..
            } = ws_session.lane_state(api_key)
        {
            if let Some(next_nonce) = ws_session
                .high_water_nonce(api_key)
                .and_then(|hw| hw.checked_add(1))
                && next_nonce > ambiguous_nonce
                && lane.lock_watchdog()?.validate_ws_nonce(next_nonce).is_ok()
            {
                lane.nonce.store(next_nonce, Ordering::Release);
                *lane.nonce_init.lock().await = true;
                ws_session.try_clear_reconciling(api_key, next_nonce)?;
                return Ok((next_nonce, false));
            }

            let server_nonce = self
                .fetch_rest_nonce(lane, Some(ws_session), now_ms)
                .await?;
            if server_nonce > ambiguous_nonce {
                lane.lock_watchdog()?.accept_rest_nonce(server_nonce)?;
                lane.nonce.store(server_nonce, Ordering::Release);
                *lane.nonce_init.lock().await = true;
                ws_session.try_clear_reconciling(api_key, server_nonce)?;
                return Ok((server_nonce, false));
            }
            if server_nonce == ambiguous_nonce
                && idempotent_digest.is_some_and(|d| {
                    lane.matches_pending_digest(server_nonce, d)
                        .unwrap_or(false)
                })
            {
                lane.lock_watchdog()?.accept_rest_nonce(server_nonce)?;
                return Ok((server_nonce, true));
            }
            bail!(
                "server nonce {server_nonce} did not advance past ambiguous_nonce {ambiguous_nonce}; keeping lane {api_key} Reconciling"
            );
        }

        let mut init_guard = lane.nonce_init.lock().await;
        if *init_guard {
            return Ok((lane.nonce.load(Ordering::SeqCst), false));
        }

        if let Some(ws_session) = ws.as_deref()
            && let Some(candidate) = ws_session
                .high_water_nonce(api_key)
                .and_then(|hw| hw.checked_add(1))
        {
            match lane.lock_watchdog()?.validate_ws_nonce(candidate) {
                Ok(()) => {
                    lane.nonce.store(candidate, Ordering::Release);
                    *init_guard = true;
                    return Ok((candidate, false));
                }
                Err(err) => {
                    tracing::warn!(
                        api_key,
                        candidate_nonce = candidate,
                        error = %err,
                        "WS high-water nonce rejected by watchdog; falling back to REST nextNonce"
                    );
                }
            }
        }

        let server_nonce = self.fetch_rest_nonce(lane, ws.as_deref(), now_ms).await?;
        lane.lock_watchdog()?.accept_rest_nonce(server_nonce)?;
        lane.nonce.store(server_nonce, Ordering::Release);
        *init_guard = true;
        Ok((server_nonce, false))
    }

    fn observe_rest_fallback_error(
        &self,
        lane: &SigningLane,
        nonce: i64,
        err: &anyhow::Error,
        ws: Option<&mut LighterWsSession>,
        now_ms: u64,
    ) {
        let Some(ws_session) = ws else {
            return;
        };
        ws_session.waf_breaker().observe_error(err, now_ms);
        if let Ok(mut watchdog) = lane.lock_watchdog() {
            let ws_hw = ws_session.high_water_nonce(lane.api_key_index);
            watchdog.attach_ws_candidate_floor(nonce, ws_hw);
        }
        if is_uncertain(err) {
            ws_session.mark_lane_ambiguous(lane.api_key_index, nonce, now_ms);
        }
    }

    #[cfg(test)]
    pub(crate) fn mark_lane_committed_for_test(&self, kind: LighterLaneKind, nonce: i64) {
        self.resolve_lane(kind)
            .lock_watchdog()
            .unwrap()
            .mark_committed(nonce)
            .unwrap();
    }

    /// Core WS-preferred order submission with optional venue-verified position proof for
    /// reduce-only orders and optional latency trace.
    pub(super) async fn place_order_ws_preferred_inner<
        F: FnOnce(&SignedOrderIdentity) -> Result<()>,
    >(
        &self,
        params: crate::exchange::OrderParams,
        mut ws: Option<&mut LighterWsSession>,
        now_ms: u64,
        verified_position: Option<f64>,
        on_signed: F,
        mut trace: Option<&mut aleph_domain::LatencyTrace>,
    ) -> std::result::Result<crate::exchange::OrderResult, PlaceOrderPreSendError> {
        let params = self
            .normalize_order(params)
            .map_err(PlaceOrderPreSendError::PreSubmit)?;
        let lane_kind = match params.order_type {
            crate::exchange::OrderType::Ioc | crate::exchange::OrderType::Market => {
                LighterLaneKind::Taker
            }
            crate::exchange::OrderType::Limit | crate::exchange::OrderType::PostOnly => {
                LighterLaneKind::Maker
            }
        };
        let lane = self.resolve_lane(lane_kind);
        let _submission = lane.submission_lock.lock().await;

        if let Some(ws_ref) = ws.as_deref()
            && !params.reduce_only
            && matches!(
                ws_ref.lane_state(lane.api_key_index),
                LaneNonceState::Reconciling { .. }
            )
        {
            return Err(PlaceOrderPreSendError::PreSubmit(anyhow::anyhow!(
                "Lighter lane {} is Reconciling; blocking new entry",
                lane.api_key_index
            )));
        }

        self.ensure_can_place(&params, verified_position)
            .map_err(PlaceOrderPreSendError::PreSubmit)?;

        let nonce = self
            .sync_lane_nonce_from_ws_or_rest(lane_kind, ws.as_deref_mut(), now_ms)
            .await
            .map_err(PlaceOrderPreSendError::PreSubmit)?;
        let ws_ready_for_send = ws
            .as_deref()
            .is_some_and(|w| w.can_submit_via_ws() && (w.is_ws_ready() || params.reduce_only));
        if !ws_ready_for_send && let Some(ws_ref) = ws.as_deref() {
            ws_ref
                .waf_breaker()
                .ensure_rest_allowed()
                .map_err(PlaceOrderPreSendError::PreSubmit)?;
        }

        let (tx_type, tx_info, tx_hash, client_order_index) = self
            .sign_order_with_nonce_on_lane(lane, &params, nonce)
            .await
            .map_err(PlaceOrderPreSendError::PreSubmit)?;

        if let Some(t) = trace.as_deref_mut() {
            use aleph_domain::{Clock, SystemClock};
            t.set_signed(SystemClock.now_monotonic_ns());
        }
        if let Err(err) = self.ensure_can_place(&params, verified_position) {
            lane.release_unconsumed_nonce(nonce);
            return Err(PlaceOrderPreSendError::PreSubmit(err));
        }

        let identity = SignedOrderIdentity {
            client_order_index,
            tx_hash: tx_hash.clone(),
            normalized_size: params.size,
            normalized_price: params.price,
            normalized_size_dec: quantized_dec(params.size, self.size_multiplier),
            normalized_price_dec: quantized_dec(params.price, self.price_multiplier),
        };
        if let Err(err) = on_signed(&identity) {
            lane.release_unconsumed_nonce(nonce);
            return Err(PlaceOrderPreSendError::PreSubmit(err));
        }

        self.reserve_signed_order_tracker(
            lane,
            nonce,
            &params,
            verified_position,
            client_order_index,
        )
        .map_err(PlaceOrderPreSendError::PreSubmit)?;

        let mut guard = SubmissionGuard::new(self.order_tracker.as_deref());
        if ws_ready_for_send && let Some(ws_session) = ws.as_deref_mut() {
            *lane.nonce_init.lock().await = false;
            let previous_send = lane
                .begin_single_send(Some(nonce))
                .map_err(PlaceOrderPreSendError::PreSubmit)?;
            let reply = ws_session
                .submit_single_tx_traced(
                    lane.api_key_index,
                    nonce,
                    tx_type,
                    tx_info,
                    false,
                    Some(client_order_index),
                    now_ms,
                    trace,
                )
                .await;
            match lane.single_ws_reply(nonce, previous_send, reply, ws_session, now_ms) {
                Ok(LighterWsTxOutcome::Confirmed { .. }) => {
                    guard.disarm();
                    lane.increment_nonce();
                    lane.lock_watchdog()
                        .and_then(|mut wd| wd.mark_committed(nonce))
                        .map_err(|err| PlaceOrderPreSendError::PostSign {
                            err,
                            identity: identity.clone(),
                        })?;
                    *lane.nonce_init.lock().await = true;
                    return Ok(crate::exchange::OrderResult {
                        tx_hash,
                        client_order_index,
                    });
                }
                Ok(LighterWsTxOutcome::DefinitiveRejectedUnconsumed { code, message }) => {
                    lane.finish_ws_rejection(nonce, code, &message, ws_session)
                        .await;
                    if let Some(ref tracker) = self.order_tracker {
                        tracker.mark_failed(client_order_index);
                    }
                    guard.disarm();
                    return Err(PlaceOrderPreSendError::PostSign {
                        err: anyhow::anyhow!("Lighter WS rejected order: {message}"),
                        identity,
                    });
                }
                Ok(LighterWsTxOutcome::RateLimited {
                    retry_after_ms,
                    message,
                }) => {
                    *lane.nonce_init.lock().await = true;
                    if let Some(ref tracker) = self.order_tracker {
                        tracker.mark_failed(client_order_index);
                    }
                    guard.disarm();
                    return Err(PlaceOrderPreSendError::PostSign {
                        err: anyhow::anyhow!(
                            "Lighter WS 429 rate limited (retry_after_ms={retry_after_ms}): {message}"
                        ),
                        identity,
                    });
                }
                Ok(LighterWsTxOutcome::Ambiguous { reason }) => {
                    return Err(PlaceOrderPreSendError::PostSign {
                        err: crate::error::TradingError::SubmissionUncertain(reason).into(),
                        identity,
                    });
                }
                Err(err) => {
                    ws_session.mark_lane_ambiguous(lane.api_key_index, nonce, now_ms);
                    return Err(PlaceOrderPreSendError::PostSign { err, identity });
                }
            }
        }

        if let Some(ws_ref) = ws.as_deref()
            && let Err(err) = ws_ref.waf_breaker().ensure_rest_allowed()
        {
            guard.disarm();
            lane.release_unconsumed_nonce(nonce);
            if let Some(ref tracker) = self.order_tracker {
                tracker.mark_failed(client_order_index);
            }
            return Err(PlaceOrderPreSendError::PreSubmit(err));
        }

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
                Ok(crate::exchange::OrderResult {
                    tx_hash,
                    client_order_index,
                })
            }
            Err(err) => {
                self.observe_rest_fallback_error(lane, nonce, &err, ws, now_ms);
                if !is_uncertain(&err) {
                    if let Some(ref tracker) = self.order_tracker {
                        tracker.mark_failed(client_order_index);
                    }
                    guard.disarm();
                }
                Err(PlaceOrderPreSendError::PostSign { err, identity })
            }
        }
    }

    /// Cancel an order via WS `jsonapi/sendtx` when available, with WAF-gated REST fallback.
    pub async fn cancel_order_ws_preferred(
        &self,
        order_index: i64,
        mut ws: Option<&mut LighterWsSession>,
        now_ms: u64,
    ) -> Result<()> {
        let lane = self.cancel_lane();
        let _submission = lane.submission_lock.lock().await;
        let digest = cancel_order_intent_digest(lane.api_key_index, self.market_id, order_index);
        let (nonce, reconciling_rest_retry) = self
            .sync_lane_nonce_inner(
                LighterLaneKind::Cancel,
                ws.as_deref_mut(),
                Some(digest),
                now_ms,
            )
            .await?;
        let will_use_ws = !reconciling_rest_retry
            && ws
                .as_deref()
                .is_some_and(LighterWsSession::can_submit_via_ws);
        if !will_use_ws && let Some(ws_ref) = ws.as_deref() {
            ws_ref.waf_breaker().ensure_rest_allowed()?;
        }
        lane.guard_before_sign(nonce, digest)?;
        let signed = lane
            .signer
            .sign_cancel_order(self.market_id, order_index, nonce)
            .map_err(|e| {
                lane.release_unconsumed_nonce(nonce);
                anyhow::anyhow!("Sign cancel failed: {e}")
            })?;

        if will_use_ws && let Some(ws_session) = ws.as_deref_mut() {
            *lane.nonce_init.lock().await = false;
            let previous_send = lane.begin_single_send(Some(nonce))?;
            let reply = ws_session
                .submit_single_tx(
                    lane.api_key_index,
                    nonce,
                    signed.tx_type,
                    signed.tx_info,
                    true,
                    None,
                    now_ms,
                )
                .await;
            match lane.single_ws_reply(nonce, previous_send, reply, ws_session, now_ms) {
                Ok(LighterWsTxOutcome::Confirmed { .. }) => {
                    lane.increment_nonce();
                    lane.lock_watchdog()?.mark_committed(nonce)?;
                    *lane.nonce_init.lock().await = true;
                    return Ok(());
                }
                Ok(LighterWsTxOutcome::DefinitiveRejectedUnconsumed { code, message }) => {
                    lane.finish_ws_rejection(nonce, code, &message, ws_session)
                        .await;
                    bail!("Lighter WS cancel rejected: {message}");
                }
                Ok(LighterWsTxOutcome::RateLimited { message, .. }) => {
                    *lane.nonce_init.lock().await = true;
                    bail!("Lighter WS cancel rate limited: {message}");
                }
                Ok(LighterWsTxOutcome::Ambiguous { reason }) => {
                    return Err(crate::error::TradingError::SubmissionUncertain(reason).into());
                }
                Err(err) => {
                    *lane.nonce_init.lock().await = true;
                    return Err(err);
                }
            }
        }

        match lane
            .send_tx_with_nonce(
                &self.client,
                &self.send_tx_url,
                nonce,
                signed.tx_type,
                signed.tx_info,
            )
            .await
        {
            Ok(_) => {
                if reconciling_rest_retry
                    && let Some(ws_session) = ws.as_deref_mut()
                    && let Some(next_nonce) = nonce.checked_add(1)
                {
                    let _ = ws_session.try_clear_reconciling(lane.api_key_index, next_nonce);
                }
                Ok(())
            }
            Err(err) => {
                self.observe_rest_fallback_error(lane, nonce, &err, ws, now_ms);
                if is_invalid_nonce_rejection(&err) {
                    tracing::warn!(
                        api_key = lane.api_key_index,
                        "Lighter cancel hit InvalidNonce"
                    );
                }
                Err(err)
            }
        }
    }
}
