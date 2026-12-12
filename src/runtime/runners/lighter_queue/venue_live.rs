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
        trading.set_supervised_quote_expiry();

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
            clock: SystemClock,
        })
    }

    pub fn set_max_worst_case_position(&self, max_base: f64) {
        self.trading.set_max_worst_case_position(max_base);
    }
}

fn to_lighter_side(side: QuoteSide) -> LighterSide {
    match side {
        QuoteSide::Bid => LighterSide::Buy,
        QuoteSide::Ask => LighterSide::Sell,
    }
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
            }) => (position.to_f64(), transaction_time),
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

    async fn terminal_order_status(&self, coi: i64, now_ms: u64) -> Result<Option<String>> {
        if let Some(ref ws_arc) = self.ws {
            let mut ws = ws_arc.lock().await;
            let _ = ws.drain_events(now_ms);
            if let Some(hist) = ws.terminal_historical_order(coi) {
                return Ok(Some(hist.status));
            }
            if ws.is_ws_ready() {
                return Ok(None);
            }
        }
        self.waf_breaker.ensure_rest_allowed()?;
        let records = match self.trading.account_orders_by_client_ids(&[coi]).await {
            Ok(r) => r,
            Err(err) => {
                self.waf_breaker.observe_error(&err, now_ms);
                return Err(err);
            }
        };
        Ok(
            match order_state(&records, coi, self.account_index, self.market_id)? {
                OrderState::Terminal {
                    order: HistoricalOrder { status, .. },
                    ..
                } => Some(status.clone()),
                _ => None,
            },
        )
    }

    async fn active_orders_count(&self, now_ms: u64) -> Result<usize> {
        if let Some(ref ws_arc) = self.ws {
            let mut ws = ws_arc.lock().await;
            let _ = ws.drain_events(now_ms);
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
        include_equity: bool,
        now_ms: u64,
    ) -> Result<VenueAccountSnap> {
        if !include_equity && let Some(ref ws_arc) = self.ws {
            let mut ws = ws_arc.lock().await;
            let _ = ws.drain_events(now_ms);
            if ws.is_ws_ready()
                && let Some(ev) = ws.position_evidence()
                && let Some(pos_f) = ev.position.to_f64()
            {
                return Ok(VenueAccountSnap {
                    account_type: None,
                    position_qty: pos_f,
                    equity_usd: None,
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
        Ok(VenueAccountSnap {
            account_type: snap.account_type,
            position_qty: snap.position_qty,
            equity_usd: include_equity.then_some(snap.equity_usd),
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
        let res = if let Some(ref ws_arc) = self.ws {
            let mut ws = ws_arc.lock().await;
            self.trading
                .place_order_ws_preferred(params, Some(&mut ws), now_ms, |id| {
                    on_signed(id.client_order_index)
                })
                .await
        } else {
            self.trading
                .place_order_ws_preferred(params, None, now_ms, |id| {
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
        let res = if let Some(ref ws_arc) = self.ws {
            let mut ws = ws_arc.lock().await;
            self.trading
                .place_order_ws_preferred(params, Some(&mut ws), now_ms, |id| {
                    on_signed(id.client_order_index)
                })
                .await
        } else {
            self.trading
                .place_order_ws_preferred(params, None, now_ms, |id| {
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
        // Resolve missing order_index from live WS active orders before falling back to REST.
        let mut resolved_oi = order_index;
        if resolved_oi.is_none()
            && let Some(ref ws_arc) = self.ws
        {
            let mut ws = ws_arc.lock().await;
            let _ = ws.drain_events(now_ms);
            if let Some(hist) = ws.terminal_historical_order(coi) {
                return CancelOutcome::AlreadyTerminal {
                    status: hist.status,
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
            if let Ok(Some(st)) = self.terminal_order_status(coi, now_ms).await {
                return CancelOutcome::AlreadyTerminal { status: st };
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
                    CancelOutcome::AlreadyTerminal {
                        status: "canceled".to_owned(),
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
        let active: Vec<i64> = if let Some(ref ws_arc) = self.ws {
            let mut ws = ws_arc.lock().await;
            let _ = ws.drain_events(now_ms);
            if ws.is_ws_ready() {
                ws.active_orders_detail()
                    .into_iter()
                    .filter(|o| o.market_index == self.market_id)
                    .map(|o| o.order_index)
                    .collect()
            } else {
                Vec::new()
            }
        } else {
            Vec::new()
        };
        for oi in active {
            let _ = self.cancel_order(0, Some(oi), now_ms).await;
        }
        if !self.waf_breaker.is_tripped()
            && let Err(err) = self.trading.cancel_all().await
        {
            self.waf_breaker.observe_error(&err, now_ms);
            bail!("Lighter cancel_all failed: {err:#}");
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
