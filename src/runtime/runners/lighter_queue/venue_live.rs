use super::*;

pub struct LiveLighterQueueApi {
    trading: LighterTrading,
    ws: Option<Arc<AsyncMutex<LighterWsSession>>>,
    waf_breaker: Arc<RestWafCircuitBreaker>,
    http: reqwest::Client,
    base_url: &'static str,
    account_index: i64,
    market_id: i64,
    symbol: String,
    last_verified_position: parking_lot::Mutex<Option<f64>>,
    clock: SystemClock,
}

impl LiveLighterQueueApi {
    pub async fn connect(cfg: &LighterQueueMmConfig, creds: LighterCredentials) -> Result<Self> {
        let domain: LighterDomain = resolve_lighter_domain(&cfg.network, &cfg.lighter_domain)?;
        let base_url = domain.rest_url();
        let account_index = creds.account_index();
        let market_id = cfg.arm.market_id;
        let waf_breaker = RestWafCircuitBreaker::new();
        let static_precision = LighterMarketPrecision {
            symbol: cfg.arm.symbol.clone(),
            size_decimals: cfg.arm.size_decimals,
            price_decimals: cfg.arm.price_decimals,
        };
        let mut trading = LighterTrading::with_credentials_and_precision(
            market_id,
            creds,
            Some(static_precision),
            Some(&waf_breaker),
        )
        .await
        .context("LighterTrading initialization failed")?;
        trading = trading.with_nonce_high_water_dir(&cfg.nonce_high_water_dir)?;
        trading.set_post_only(true);
        trading.set_quote_expiry(Duration::from_secs(cfg.quote_expiry_secs));

        let ws = if cfg.use_lighter_ws {
            let session = LighterWsSession::spawn(
                domain,
                None,
                account_index,
                market_id,
                trading.ws_auth_provider(),
                Arc::clone(&waf_breaker),
            )?;
            Some(Arc::new(AsyncMutex::new(session)))
        } else {
            None
        };

        Ok(Self {
            trading,
            ws,
            waf_breaker,
            http: build_http_client()?,
            base_url,
            account_index,
            market_id,
            symbol: cfg.arm.symbol.clone(),
            last_verified_position: parking_lot::Mutex::new(None),
            clock: SystemClock,
        })
    }

    pub fn set_max_worst_case_position(&self, max_base: f64) {
        self.trading.set_max_worst_case_position(max_base);
    }

    fn record_verified_position(&self, pos: f64) {
        if pos.is_finite() {
            *self.last_verified_position.lock() = Some(pos);
        }
    }

    /// Resolve a fresh venue-verified position proof for `reduce_only` orders. Uses cached
    /// WS/REST position evidence on the fast path only when both direction and magnitude
    /// support `qty`; otherwise refreshes once via authoritative REST.
    async fn verified_position_for_reduce_only(
        &self,
        side: QuoteSide,
        qty: f64,
        now_ms: u64,
    ) -> Option<f64> {
        let min_mag = (qty - 1e-6).max(1e-9);
        let cached = *self.last_verified_position.lock();
        let agrees = cached.is_some_and(|p| match side {
            QuoteSide::Ask => p >= min_mag,
            QuoteSide::Bid => p <= -min_mag,
        });
        if agrees {
            return cached;
        }
        if !self.waf_breaker.is_tripped()
            && let Ok(snap) = fetch_account_preflight(
                &self.http,
                self.base_url,
                self.account_index,
                self.market_id,
                Some(&self.waf_breaker),
                now_ms,
            )
            .await
        {
            self.record_verified_position(snap.position_qty);
            return Some(snap.position_qty);
        }
        cached
    }
}

fn to_lighter_side(side: QuoteSide) -> LighterSide {
    match side {
        QuoteSide::Bid => LighterSide::Buy,
        QuoteSide::Ask => LighterSide::Sell,
    }
}

fn hist_filled_and_vwap(hist: &HistoricalOrder) -> (Option<f64>, Option<f64>) {
    let qty = hist
        .filled_base_amount
        .to_f64()
        .filter(|v| v.is_finite() && *v >= 0.0);
    let avg = match (qty, hist.filled_quote_amount.and_then(|q| q.to_f64())) {
        (Some(q), Some(quote)) if q > 0.0 && quote.is_finite() && quote > 0.0 => Some(quote / q),
        _ => None,
    };
    (qty, avg)
}

fn looks_like_alo_reject(msg: &str) -> bool {
    let low = msg.to_ascii_lowercase();
    low.contains("post-only")
        || low.contains("post_only")
        || low.contains("postonly")
        || low.contains("would cross")
        || low.contains("would match")
        || low.contains("immediate match")
}

fn looks_like_rate_limit(msg: &str) -> Option<u64> {
    let low = msg.to_ascii_lowercase();
    if low.contains("429") || low.contains("rate limit") || low.contains("quota") {
        Some(1_500)
    } else {
        None
    }
}

fn is_uncertain_err(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        cause
            .downcast_ref::<crate::error::TradingError>()
            .is_some_and(|te| matches!(te, crate::error::TradingError::SubmissionUncertain(_)))
            || cause
                .downcast_ref::<reqwest::Error>()
                .is_some_and(|re| re.is_timeout() || re.is_connect() || re.is_request())
    })
}

fn classify_place_err(err: PlaceOrderPreSendError) -> PlaceOutcome {
    match err {
        PlaceOrderPreSendError::PreSubmit(e) => {
            let msg = format!("{e:#}");
            if let Some(ms) = looks_like_rate_limit(&msg) {
                PlaceOutcome::RateLimited {
                    coi: None,
                    retry_after_ms: ms,
                    message: msg,
                }
            } else {
                PlaceOutcome::Rejected {
                    coi: None,
                    is_alo_reject: looks_like_alo_reject(&msg),
                    message: msg,
                }
            }
        }
        PlaceOrderPreSendError::PostSign { err: e, identity } => {
            let coi = Some(identity.client_order_index);
            let msg = format!("{e:#}");
            if is_uncertain_err(&e) {
                PlaceOutcome::Uncertain { coi, message: msg }
            } else if let Some(ms) = looks_like_rate_limit(&msg) {
                PlaceOutcome::RateLimited {
                    coi,
                    retry_after_ms: ms,
                    message: msg,
                }
            } else {
                PlaceOutcome::Rejected {
                    coi,
                    is_alo_reject: looks_like_alo_reject(&msg),
                    message: msg,
                }
            }
        }
    }
}

#[async_trait]
impl QueueVenueApi for LiveLighterQueueApi {
    fn account_index(&self) -> i64 {
        self.account_index
    }

    fn market_id(&self) -> i64 {
        self.market_id
    }

    fn is_waf_tripped(&self) -> bool {
        self.waf_breaker.is_tripped()
    }

    async fn verify_startup_contract(
        &self,
        cfg: &LighterQueueMmConfig,
        now_ms: u64,
    ) -> Result<f64> {
        let meta = fetch_contract_meta(
            &self.http,
            self.base_url,
            self.market_id,
            Some(&self.waf_breaker),
            now_ms,
        )
        .await?;
        super::super::preflight::verify_contract_meta(cfg, &meta)
    }

    async fn wait_ws_ready(&self, timeout: Duration) -> Result<bool> {
        let Some(ref ws_arc) = self.ws else {
            return Ok(true);
        };
        let mut ws = ws_arc.lock().await;
        ws.wait_until_ready(timeout).await
    }

    async fn drain_private(&self, now_ms: u64) -> PrivateDrainSnapshot {
        let Some(ref ws_arc) = self.ws else {
            return PrivateDrainSnapshot {
                entry_blocked: self.waf_breaker.is_tripped(),
                ws_ready: false,
                ..Default::default()
            };
        };
        let mut ws = ws_arc.lock().await;
        let summary = ws.drain_events(now_ms);
        let mut new_fills = Vec::with_capacity(summary.new_fills.len());
        for fill in &summary.new_fills {
            let Some(is_ask) = fill.order_is_ask_for_account(self.account_index) else {
                continue;
            };
            let side = if is_ask {
                QuoteSide::Ask
            } else {
                QuoteSide::Bid
            };
            let (Some(price), Some(size)) = (fill.price.to_f64(), fill.size.to_f64()) else {
                continue;
            };
            let fee_ppm = fill
                .fee_ppm_for_account(self.account_index)
                .unwrap_or(0)
                .max(0) as f64;
            let fee_usd = (fee_ppm / 1_000_000.0) * price * size;
            let ts_ms = if fill.timestamp > 10_000_000_000_000 {
                u64::try_from(fill.timestamp / 1_000).unwrap_or(now_ms)
            } else if fill.timestamp > 0 {
                u64::try_from(fill.timestamp).unwrap_or(now_ms)
            } else {
                now_ms
            };
            new_fills.push(QueueFillEvent {
                trade_id: fill.trade_id,
                coi: fill.client_id_for_account(self.account_index),
                side,
                price,
                size,
                fee_usd,
                timestamp_ms: ts_ms,
            });
        }
        let active_orders = ws
            .active_orders_detail()
            .into_iter()
            .filter(|o| o.market_index == self.market_id)
            .map(|o| {
                let rem = o.remaining_base_amount.parse::<f64>().unwrap_or(0.0);
                QueueActiveOrder {
                    coi: o.client_order_index,
                    order_index: o.order_index,
                    remaining_qty: rem,
                }
            })
            .collect();
        let (position, position_tx_time) = match ws.position_evidence() {
            Some(PositionEvidence {
                position,
                transaction_time,
                ..
            }) => {
                let p = position.to_f64();
                if let Some(pf) = p {
                    self.record_verified_position(pf);
                }
                (p, transaction_time)
            }
            None => (None, None),
        };
        PrivateDrainSnapshot {
            entry_blocked: summary.entry_blocked || self.waf_breaker.is_tripped(),
            stream_lost_events: summary.stream_lost_events,
            ws_ready: ws.is_ws_ready(),
            new_fills,
            active_orders,
            position,
            position_tx_time,
        }
    }

    async fn lookup_order_status(&self, coi: i64, now_ms: u64) -> Result<OrderLookupStatus> {
        let mut ws_active_has_coi = false;
        if let Some(ref ws_arc) = self.ws {
            let mut ws = ws_arc.lock().await;
            ws.drain_events_buffered(now_ms);
            if let Some(hist) = ws.terminal_historical_order(coi) {
                let (filled_qty, avg_price) = hist_filled_and_vwap(&hist);
                return Ok(OrderLookupStatus::Terminal {
                    status: hist.status,
                    filled_qty,
                    avg_price,
                });
            }
            if ws.is_ws_ready() {
                ws_active_has_coi = ws
                    .active_orders_detail()
                    .iter()
                    .any(|o| o.market_index == self.market_id && o.client_order_index == coi);
                if ws_active_has_coi {
                    return Ok(OrderLookupStatus::Live);
                }
            }
        }
        if self.waf_breaker.is_tripped() {
            return Ok(OrderLookupStatus::Unknown);
        }
        self.waf_breaker.ensure_rest_allowed()?;
        let records = match self.trading.account_orders_by_client_ids(&[coi]).await {
            Ok(r) => r,
            Err(err) => {
                self.waf_breaker.observe_error(&err, now_ms);
                return Err(err);
            }
        };
        match order_state(&records, coi, self.account_index, self.market_id)? {
            OrderState::Terminal { order, .. } => {
                let (filled_qty, avg_price) = hist_filled_and_vwap(order);
                Ok(OrderLookupStatus::Terminal {
                    status: order.status.clone(),
                    filled_qty,
                    avg_price,
                })
            }
            OrderState::Live(_) => Ok(OrderLookupStatus::Live),
            OrderState::Missing => {
                if ws_active_has_coi {
                    return Ok(OrderLookupStatus::Live);
                }
                match self.trading.get_active_orders().await {
                    Ok(active) => {
                        if active.iter().any(|o| o.client_order_index == coi) {
                            Ok(OrderLookupStatus::Live)
                        } else {
                            Ok(OrderLookupStatus::NotFoundOnVenue)
                        }
                    }
                    Err(err) => {
                        self.waf_breaker.observe_error(&err, now_ms);
                        Err(err)
                    }
                }
            }
        }
    }

    async fn active_orders_count(&self, now_ms: u64) -> Result<usize> {
        if let Some(ref ws_arc) = self.ws {
            let mut ws = ws_arc.lock().await;
            ws.drain_events_buffered(now_ms);
            if ws.is_ws_ready() {
                return Ok(ws
                    .active_orders_detail()
                    .into_iter()
                    .filter(|o| o.market_index == self.market_id)
                    .count());
            }
        }
        self.waf_breaker.ensure_rest_allowed()?;
        match self.trading.get_active_orders().await {
            Ok(orders) => Ok(orders.len()),
            Err(err) => {
                self.waf_breaker.observe_error(&err, now_ms);
                Err(err)
            }
        }
    }

    async fn position_and_equity(
        &self,
        authoritative_rest: bool,
        now_ms: u64,
    ) -> Result<VenueAccountSnap> {
        if !authoritative_rest && let Some(ref ws_arc) = self.ws {
            let mut ws = ws_arc.lock().await;
            ws.drain_events_buffered(now_ms);
            if ws.is_ws_ready()
                && let Some(ev) = ws.position_evidence()
                && let Some(pos_f) = ev.position.to_f64()
            {
                self.record_verified_position(pos_f);
                return Ok(VenueAccountSnap {
                    account_type: None,
                    position_qty: pos_f,
                    equity_usd: None,
                    available_balance_usd: None,
                    transaction_time: ev.transaction_time,
                });
            }
        }
        let snap = fetch_account_preflight(
            &self.http,
            self.base_url,
            self.account_index,
            self.market_id,
            Some(&self.waf_breaker),
            now_ms,
        )
        .await?;
        self.record_verified_position(snap.position_qty);
        Ok(VenueAccountSnap {
            account_type: snap.account_type,
            position_qty: snap.position_qty,
            equity_usd: authoritative_rest.then_some(snap.equity_usd),
            available_balance_usd: authoritative_rest.then_some(snap.available_balance_usd),
            transaction_time: snap.transaction_time,
        })
    }

    async fn latest_bbo_rest(&self, now_ms: u64) -> Result<(f64, f64)> {
        #[derive(Deserialize)]
        struct Lvl {
            price: String,
        }
        #[derive(Deserialize)]
        struct Resp {
            code: i32,
            bids: Vec<Lvl>,
            asks: Vec<Lvl>,
        }
        let _ = &self.clock;
        let url = format!(
            "{}/api/v1/orderBookOrders?market_id={}&limit=1",
            self.base_url, self.market_id
        );
        let resp: Resp = get_json_waf_aware(
            &self.http,
            &url,
            &[("cache-control", "no-cache")],
            Some(&self.waf_breaker),
            now_ms,
        )
        .await?;
        ensure!(
            resp.code == 200,
            "Lighter orderBookOrders returned code {}",
            resp.code
        );
        let bid: f64 = resp
            .bids
            .first()
            .context("Lighter missing best bid")?
            .price
            .parse()?;
        let ask: f64 = resp
            .asks
            .first()
            .context("Lighter missing best ask")?
            .price
            .parse()?;
        ensure!(
            bid.is_finite() && ask.is_finite() && bid > 0.0 && ask > bid,
            "invalid Lighter REST BBO ({bid}, {ask})"
        );
        Ok((bid, ask))
    }

    async fn place_post_only(
        &self,
        side: QuoteSide,
        price: f64,
        qty: f64,
        reduce_only: bool,
        now_ms: u64,
        on_signed: &mut (dyn FnMut(i64) -> Result<()> + Send),
    ) -> PlaceOutcome {
        let _ = &self.symbol;
        let params = OrderParams {
            side: to_lighter_side(side),
            order_type: OrderType::PostOnly,
            size: qty,
            price,
            reduce_only,
        };
        let verified_pos = if reduce_only {
            self.verified_position_for_reduce_only(side, qty, now_ms)
                .await
        } else {
            None
        };
        let res = if let Some(ref ws_arc) = self.ws {
            let mut ws = ws_arc.lock().await;
            self.trading
                .place_order_ws_preferred_with_pos(
                    params,
                    Some(&mut ws),
                    now_ms,
                    verified_pos,
                    |id| on_signed(id.client_order_index),
                )
                .await
        } else {
            self.trading
                .place_order_ws_preferred_with_pos(params, None, now_ms, verified_pos, |id| {
                    on_signed(id.client_order_index)
                })
                .await
        };
        match res {
            Ok(order) => PlaceOutcome::Accepted {
                coi: order.client_order_index,
            },
            Err(err) => classify_place_err(err),
        }
    }

    async fn place_reduce_only_ioc(
        &self,
        side: QuoteSide,
        limit_price: f64,
        qty: f64,
        now_ms: u64,
        on_signed: &mut (dyn FnMut(i64) -> Result<()> + Send),
    ) -> PlaceOutcome {
        let params = OrderParams {
            side: to_lighter_side(side),
            order_type: OrderType::Ioc,
            size: qty,
            price: limit_price,
            reduce_only: true,
        };
        let verified_pos = self
            .verified_position_for_reduce_only(side, qty, now_ms)
            .await;
        let res = if let Some(ref ws_arc) = self.ws {
            let mut ws = ws_arc.lock().await;
            self.trading
                .place_order_ws_preferred_with_pos(
                    params,
                    Some(&mut ws),
                    now_ms,
                    verified_pos,
                    |id| on_signed(id.client_order_index),
                )
                .await
        } else {
            self.trading
                .place_order_ws_preferred_with_pos(params, None, now_ms, verified_pos, |id| {
                    on_signed(id.client_order_index)
                })
                .await
        };
        match res {
            Ok(order) => PlaceOutcome::Accepted {
                coi: order.client_order_index,
            },
            Err(err) => classify_place_err(err),
        }
    }

    async fn cancel_order(&self, coi: i64, order_index: Option<i64>, now_ms: u64) -> CancelOutcome {
        let mut resolved_oi = order_index;
        if resolved_oi.is_none()
            && let Some(ref ws_arc) = self.ws
        {
            let mut ws = ws_arc.lock().await;
            ws.drain_events_buffered(now_ms);
            if let Some(hist) = ws.terminal_historical_order(coi) {
                let (filled_qty, avg_price) = hist_filled_and_vwap(&hist);
                return CancelOutcome::AlreadyTerminal {
                    status: hist.status,
                    filled_qty,
                    avg_price,
                };
            }
            resolved_oi = ws
                .active_orders_detail()
                .into_iter()
                .find(|o| o.client_order_index == coi && o.market_index == self.market_id)
                .map(|o| o.order_index);
        }
        if resolved_oi.is_none() && !self.waf_breaker.is_tripped() {
            match self.trading.get_active_orders().await {
                Ok(orders) => {
                    resolved_oi = orders
                        .into_iter()
                        .find(|o| o.client_order_index == coi)
                        .map(|o| o.order_index);
                }
                Err(err) => {
                    self.waf_breaker.observe_error(&err, now_ms);
                    return CancelOutcome::Failed {
                        message: format!("resolve order_index failed: {err:#}"),
                    };
                }
            }
        }
        let Some(oi) = resolved_oi else {
            if coi > 0
                && let Ok(OrderLookupStatus::Terminal {
                    status,
                    filled_qty,
                    avg_price,
                }) = self.lookup_order_status(coi, now_ms).await
            {
                return CancelOutcome::AlreadyTerminal {
                    status,
                    filled_qty,
                    avg_price,
                };
            }
            return CancelOutcome::Failed {
                message: format!("order_index unknown for coi={coi}"),
            };
        };

        let res = if let Some(ref ws_arc) = self.ws {
            let mut ws = ws_arc.lock().await;
            self.trading
                .cancel_order_ws_preferred(oi, Some(&mut ws), now_ms)
                .await
        } else {
            self.trading
                .cancel_order_ws_preferred(oi, None, now_ms)
                .await
        };
        match res {
            Ok(()) => CancelOutcome::Submitted,
            Err(err) => {
                let msg = format!("{err:#}");
                let low = msg.to_ascii_lowercase();
                if low.contains("not found") || low.contains("already") {
                    if coi > 0
                        && let Ok(OrderLookupStatus::Terminal {
                            status,
                            filled_qty,
                            avg_price,
                        }) = self.lookup_order_status(coi, now_ms).await
                    {
                        return CancelOutcome::AlreadyTerminal {
                            status,
                            filled_qty,
                            avg_price,
                        };
                    }
                    CancelOutcome::Failed {
                        message: format!(
                            "cancel reported not-found/already before terminal status verified: {msg}"
                        ),
                    }
                } else if let Some(ms) = looks_like_rate_limit(&msg) {
                    CancelOutcome::RateLimited {
                        retry_after_ms: ms,
                        message: msg,
                    }
                } else {
                    CancelOutcome::Failed { message: msg }
                }
            }
        }
    }

    async fn cancel_all(&self, now_ms: u64) -> Result<()> {
        // Strictly market-scoped cancellation: cancel ONLY orders belonging to `self.market_id`
        // (never account-wide `trading.cancel_all()`, which would interfere with sibling market units).
        let mut order_indices: BTreeMap<i64, i64> = BTreeMap::new();
        if let Some(ref ws_arc) = self.ws {
            let mut ws = ws_arc.lock().await;
            ws.drain_events_buffered(now_ms);
            if ws.is_ws_ready() {
                for o in ws.active_orders_detail() {
                    if o.market_index == self.market_id {
                        order_indices.insert(o.order_index, o.client_order_index);
                    }
                }
            }
        }
        if !self.waf_breaker.is_tripped() {
            match self.trading.get_active_orders().await {
                Ok(orders) => {
                    for o in orders {
                        order_indices
                            .entry(o.order_index)
                            .or_insert(o.client_order_index);
                    }
                }
                Err(err) => {
                    self.waf_breaker.observe_error(&err, now_ms);
                    if order_indices.is_empty() {
                        bail!("Lighter market-scoped cancel_all get_active_orders failed: {err:#}");
                    }
                }
            }
        }
        let mut last_err: Option<String> = None;
        for (oi, coi) in order_indices {
            match self.cancel_order(coi, Some(oi), now_ms).await {
                CancelOutcome::Submitted | CancelOutcome::AlreadyTerminal { .. } => {}
                CancelOutcome::RateLimited { message, .. } | CancelOutcome::Failed { message } => {
                    last_err = Some(message);
                }
            }
        }
        if let Some(msg) = last_err {
            bail!(
                "Lighter market {} cancel_all encountered cancel error: {msg}",
                self.market_id
            );
        }
        Ok(())
    }

    fn set_max_worst_case_position(&self, max_base: f64) {
        self.trading.set_max_worst_case_position(max_base);
    }

    fn set_reference_price_band(&self, ref_mid: Option<f64>, max_band_bps: f64) {
        if let Some(mid) = ref_mid
            && mid.is_finite()
            && mid > 0.0
        {
            self.trading.set_reference_price_band(mid, max_band_bps);
        }
    }
}
