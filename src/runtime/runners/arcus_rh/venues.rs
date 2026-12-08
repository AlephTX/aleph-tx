use super::wire::RhAccountEntry;
pub(crate) use super::wire::{
    ArcusAccountStatsResp, ArcusFillSnap, ArcusOrderSnap, ArcusPlaceSnap, RhAccountSnap,
    RhAccountsResp, RhMarketDetail, ensure_rh_standard_account, fetch_rh_bbo,
    fetch_rh_market_detail, parse_rh_equity,
};
use super::{
    ARCUS_LIST_PAGE_LIMIT, ARCUS_MIN_HISTORY_BOUND_US, classify_rate_limit_error,
    is_order_not_found_error, to_arcus_side,
};
use crate::exchanges::arcus::{
    self, Account as ArcusAccount, ArcusInfo, ArcusTrading, CancelLease, HistoryWindow,
    LimitOrder as ArcusLimitOrder, Market as ArcusMarket, Network as ArcusNetwork,
    Side as ArcusSide, TimeInForce as ArcusTif, private_ws::ArcusPrivateWsConfig,
};
use crate::exchanges::lighter::trading::LighterTrading;
use crate::runtime::app_harness::clock_to_monotonic_instant;
use crate::runtime::live_gateway::{LiveGatewayBackend, LiveGatewayOp};
use crate::strategy::arcus_rh_turnover::{
    CancelRpcOutcome, OrderSide, VenueBook, is_terminal_order_status,
};
use crate::transport::http_rest::RestOutcome;
use aleph_domain::{Clock, SystemClock, VenueId, VenueMarketId};
use aleph_exec::{GatewayError, ReconcileSnapshot};
use anyhow::{Context, Result, bail, ensure};
use async_trait::async_trait;
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;

#[async_trait]
pub(crate) trait CanaryVenueApi: Send + Sync {
    fn arcus_account(&self) -> &ArcusAccount;
    fn arcus_market_id(&self) -> u16;
    fn arcus_ws_url(&self) -> Option<&'static str> {
        None
    }
    async fn arcus_open_orders(&self) -> Result<Vec<ArcusOrderSnap>>;
    async fn arcus_order(&self, order_id: &str) -> Result<Option<ArcusOrderSnap>>;
    /// `GET /v1/orders` for this market, newest-first by `updatedAt`, from `from_us` (inclusive,
    /// on `updatedAt`), one page of up to `ARCUS_LIST_PAGE_MAX_ROWS` rows.
    async fn arcus_order_history(&self, from_us: u64) -> Result<Vec<ArcusOrderSnap>>;
    async fn arcus_fills(&self, window: &HistoryWindow) -> Result<Vec<ArcusFillSnap>>;
    async fn arcus_positions(&self) -> Result<f64>;
    async fn arcus_account_equity(&self) -> Result<f64>;
    async fn arcus_rate_limit(&self) -> Result<Option<arcus::RateLimitSnapshot>> {
        Ok(None)
    }
    async fn arcus_bbo(&self) -> Result<VenueBook> {
        bail!("arcus_bbo not configured in mock")
    }
    async fn arcus_place_alo(
        &self,
        side: OrderSide,
        qty: Decimal,
        price: Decimal,
        reduce_only: bool,
        client_id: &str,
    ) -> Result<ArcusPlaceSnap>;
    async fn arcus_place_ioc(
        &self,
        _side: OrderSide,
        _qty: Decimal,
        _price: Decimal,
        _reduce_only: bool,
        _client_id: &str,
    ) -> Result<ArcusPlaceSnap> {
        bail!("arcus_place_ioc not configured in mock")
    }
    async fn arcus_cancel_by_client_id(&self, client_id: &str) -> CancelRpcOutcome;
    async fn arcus_cancel_by_order_id(&self, order_id: &str) -> CancelRpcOutcome;
    async fn arcus_cancel_all(&self) -> Result<()>;
    async fn arcus_renew_cancel_lease(&self, lease: &mut CancelLease) -> Result<()>;
    async fn arcus_disarm_cancel_lease(&self) -> Result<()>;
    async fn rh_bbo(&self, _market_id: i64) -> Result<VenueBook> {
        bail!("rh_bbo not configured in mock")
    }
    async fn rh_active_orders_count(&self) -> Result<usize>;
    async fn rh_drain_ws_entry_blocked(&self, _now_ms: u64) -> bool {
        false
    }
    async fn rh_position_and_equity(&self, include_equity: bool) -> Result<RhAccountSnap>;
    async fn rh_place_ioc_hedge(
        &self,
        side: OrderSide,
        qty: f64,
        limit_price: f64,
        on_signed: &mut (dyn FnMut(i64) -> Result<()> + Send),
    ) -> Result<i64>;
    async fn rh_place_ioc_reduce_only(
        &self,
        _side: OrderSide,
        _qty: f64,
        _limit_price: f64,
        _on_signed: &mut (dyn FnMut(i64) -> Result<()> + Send),
    ) -> Result<i64> {
        bail!("rh_place_ioc_reduce_only not configured in mock")
    }
    async fn rh_terminal_order(
        &self,
        coi: i64,
        market: i64,
    ) -> Result<Option<crate::exchanges::lighter::trading::recovery::HistoricalOrder>>;
    fn rh_set_max_worst_case_position(&self, max_pos: f64);
}

struct CancelLeaseAttempt<'a> {
    lease: &'a mut CancelLease,
    confirmed: bool,
}

impl Drop for CancelLeaseAttempt<'_> {
    fn drop(&mut self) {
        if !self.confirmed {
            self.lease.invalidate();
        }
    }
}

pub(crate) struct LiveVenueApi {
    pub(crate) arc_net: ArcusNetwork,
    pub(crate) arc_account: ArcusAccount,
    pub(crate) arc_market: ArcusMarket,
    pub(crate) arc_info: ArcusInfo,
    pub(crate) arc_trading: ArcusTrading,
    pub(crate) lighter_trading: LighterTrading,
    pub(crate) lighter_ws: super::lighter_ws::ArcusLighterWs,
    pub(crate) http: reqwest::Client,
    pub(crate) rh_url: &'static str,
    pub(crate) rh_account_idx: i64,
    pub(crate) clock: SystemClock,
}

impl LiveVenueApi {
    async fn fetch_rh_account_entry(&self) -> Result<RhAccountEntry> {
        let now_ms = self.clock.now_unix_ms();
        self.lighter_ws.waf_breaker().ensure_rest_allowed()?;
        let url = format!(
            "{}/api/v1/account?by=index&value={}",
            self.rh_url, self.rh_account_idx
        );
        let resp = self.http.get(url).send().await.inspect_err(|err| {
            self.lighter_ws
                .waf_breaker()
                .observe_error(&anyhow::anyhow!("{err:#}"), now_ms);
        })?;
        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            if crate::exchanges::lighter::rest_guard::RestWafCircuitBreaker::is_waf_or_405(
                Some(status.as_u16()),
                &body,
            ) {
                self.lighter_ws.waf_breaker().trip(
                    format!("Lighter /api/v1/account HTTP {}", status.as_u16()),
                    now_ms,
                );
            }
            bail!("Lighter-RH /api/v1/account HTTP {}: {}", status, body);
        }
        let parsed: RhAccountsResp = resp.json().await?;
        ensure!(
            parsed.code == 200,
            "Lighter-RH /api/v1/account returned code {}",
            parsed.code
        );
        parsed
            .accounts
            .into_iter()
            .find(|a| a.index == self.rh_account_idx)
            .context("Lighter-RH account missing from /api/v1/account")
    }

    pub(crate) fn classify_cancel_receipt(receipt: arcus::OrderReceipt) -> CancelRpcOutcome {
        if let Some(reason) = receipt.rejection_reason {
            if reason.to_ascii_uppercase().contains("ORDER_NOT_FOUND") {
                return CancelRpcOutcome::OrderNotFound;
            }
            return CancelRpcOutcome::Uncertain { message: reason };
        }
        let status_lower = receipt.status.trim().to_ascii_lowercase();
        if receipt.http_status == 200
            && (is_terminal_order_status(&receipt.status) || status_lower == "success")
        {
            return CancelRpcOutcome::GatewayTerminal {
                status: status_lower,
            };
        }
        if matches!(receipt.http_status, 200 | 202)
            && status_lower != "rejected"
            && (receipt.http_status == 202
                || matches!(
                    status_lower.as_str(),
                    "ack" | "accepted" | "cancel_acknowledged" | "cancel_pending"
                ))
        {
            return CancelRpcOutcome::Accepted202;
        }
        CancelRpcOutcome::Uncertain {
            message: format!("http={} status={}", receipt.http_status, receipt.status),
        }
    }

    pub(crate) fn classify_cancel_error(err: anyhow::Error) -> CancelRpcOutcome {
        if let Some(retry_after_ms) = classify_rate_limit_error(&err) {
            return CancelRpcOutcome::RateLimited {
                retry_after_ms,
                message: err.to_string(),
            };
        }
        if is_order_not_found_error(&err) {
            return CancelRpcOutcome::OrderNotFound;
        }
        CancelRpcOutcome::Uncertain {
            message: err.to_string(),
        }
    }
    async fn arcus_place_with_tif(
        &self,
        tif: ArcusTif,
        side: OrderSide,
        qty: Decimal,
        price: Decimal,
        reduce_only: bool,
        client_id: &str,
    ) -> Result<ArcusPlaceSnap> {
        let receipt = self
            .arc_trading
            .place_limit(
                &self.arc_market,
                ArcusLimitOrder {
                    side: to_arcus_side(side),
                    quantity: qty,
                    price,
                    time_in_force: tif,
                    reduce_only,
                    client_id,
                },
            )
            .await?;
        Ok(ArcusPlaceSnap {
            http_status: receipt.http_status,
            status: receipt.status,
            order_id: receipt.order_id,
            rejection_reason: receipt.rejection_reason,
        })
    }
}

#[async_trait]
impl CanaryVenueApi for LiveVenueApi {
    fn arcus_account(&self) -> &ArcusAccount {
        &self.arc_account
    }

    fn arcus_market_id(&self) -> u16 {
        self.arc_market.market_id
    }

    fn arcus_ws_url(&self) -> Option<&'static str> {
        Some(ArcusPrivateWsConfig::default_ws_url(self.arc_net))
    }

    async fn arcus_open_orders(&self) -> Result<Vec<ArcusOrderSnap>> {
        let window = HistoryWindow {
            limit: Some(ARCUS_LIST_PAGE_LIMIT),
            ..HistoryWindow::default()
        };
        let orders = self
            .arc_info
            .open_orders_scoped(&self.arc_account, &window, Some(self.arc_market.market_id))
            .await?;
        Ok(orders.into_iter().map(ArcusOrderSnap::from_arcus).collect())
    }

    async fn arcus_order(&self, order_id: &str) -> Result<Option<ArcusOrderSnap>> {
        let ord = self.arc_info.order(&self.arc_account, order_id).await?;
        Ok(ord.map(ArcusOrderSnap::from_arcus))
    }

    async fn arcus_order_history(&self, from_us: u64) -> Result<Vec<ArcusOrderSnap>> {
        let window = HistoryWindow {
            from_us: Some(from_us.max(ARCUS_MIN_HISTORY_BOUND_US)),
            to_us: None,
            limit: Some(ARCUS_LIST_PAGE_LIMIT),
        };
        let orders = self
            .arc_info
            .order_history_scoped(
                &self.arc_account,
                &window,
                Some(self.arc_market.market_id),
                &[],
            )
            .await?;
        Ok(orders.into_iter().map(ArcusOrderSnap::from_arcus).collect())
    }

    async fn arcus_fills(&self, window: &HistoryWindow) -> Result<Vec<ArcusFillSnap>> {
        let fills = self
            .arc_info
            .fills_scoped(&self.arc_account, window, Some(self.arc_market.market_id))
            .await?;
        Ok(fills
            .into_iter()
            .map(|f| ArcusFillSnap {
                trade_id: f.trade_id,
                order_id: f.order_id,
                client_id: f.client_id,
                market_id: f.market_id,
                side: match f.side {
                    ArcusSide::Buy => OrderSide::Buy,
                    ArcusSide::Sell => OrderSide::Sell,
                },
                qty: f.size.to_f64().unwrap_or(f64::NAN),
                price: f.price.to_f64().unwrap_or(f64::NAN),
                fee_usd: f.fee.to_f64(),
                created_at_us: f.created_at,
            })
            .collect())
    }

    async fn arcus_positions(&self) -> Result<f64> {
        let positions = self.arc_info.positions(&self.arc_account).await?;
        Ok(positions
            .get(&self.arc_market.market_id)
            .map(|p| p.size.to_f64().unwrap_or(0.0))
            .unwrap_or(0.0))
    }

    async fn arcus_account_equity(&self) -> Result<f64> {
        let summary = self.arc_info.account(&self.arc_account).await?;
        let eq = summary
            .equity
            .to_f64()
            .context("Arcus equity non-convertible")?;
        ensure!(eq.is_finite() && eq > 0.0, "non-positive Arcus equity {eq}");
        Ok(eq)
    }

    async fn arcus_rate_limit(&self) -> Result<Option<arcus::RateLimitSnapshot>> {
        self.arc_info
            .rate_limit(
                self.arc_account.address(),
                u32::from(self.arc_account.index()),
            )
            .await
            .map(Some)
    }

    async fn arcus_bbo(&self) -> Result<VenueBook> {
        let b = self
            .arc_info
            .bbo(&self.arc_market.market_display_name)
            .await?;
        super::to_arcus_venue_book(&b, self.clock.now_unix_ms())
    }

    async fn arcus_place_alo(
        &self,
        side: OrderSide,
        qty: Decimal,
        price: Decimal,
        reduce_only: bool,
        client_id: &str,
    ) -> Result<ArcusPlaceSnap> {
        self.arcus_place_with_tif(ArcusTif::Alo, side, qty, price, reduce_only, client_id)
            .await
    }

    async fn arcus_place_ioc(
        &self,
        side: OrderSide,
        qty: Decimal,
        price: Decimal,
        reduce_only: bool,
        client_id: &str,
    ) -> Result<ArcusPlaceSnap> {
        self.arcus_place_with_tif(ArcusTif::Ioc, side, qty, price, reduce_only, client_id)
            .await
    }

    async fn arcus_cancel_by_client_id(&self, client_id: &str) -> CancelRpcOutcome {
        match self
            .arc_trading
            .cancel_by_client_id(self.arc_market.market_id, client_id)
            .await
        {
            Ok(receipt) => Self::classify_cancel_receipt(receipt),
            Err(err) => Self::classify_cancel_error(err),
        }
    }

    async fn arcus_cancel_by_order_id(&self, order_id: &str) -> CancelRpcOutcome {
        match self
            .arc_trading
            .cancel_by_order_id(self.arc_market.market_id, order_id)
            .await
        {
            Ok(receipt) => Self::classify_cancel_receipt(receipt),
            Err(err) => Self::classify_cancel_error(err),
        }
    }

    async fn arcus_cancel_all(&self) -> Result<()> {
        self.arc_trading
            .cancel_all_acknowledged(Some(self.arc_market.market_id))
            .await
    }

    async fn arcus_renew_cancel_lease(&self, lease: &mut CancelLease) -> Result<()> {
        let mut attempt = CancelLeaseAttempt {
            lease,
            confirmed: false,
        };
        ensure!(
            attempt.lease.account().address() == self.arc_account.address()
                && attempt.lease.account().index() == self.arc_account.index(),
            "Arcus lease account mismatch"
        );
        let sent_mono = clock_to_monotonic_instant(&self.clock);
        let request = attempt
            .lease
            .begin_renewal(self.clock.now_unix_ns(), sent_mono)?;
        let receipt = self
            .arc_trading
            .schedule_cancel(request.market_id(), Some(request.deadline_us()))
            .await?;
        let recv_mono = clock_to_monotonic_instant(&self.clock);
        attempt
            .lease
            .confirm_renewal(&receipt, self.clock.now_unix_ns(), recv_mono)?;
        attempt.confirmed = true;
        Ok(())
    }

    async fn arcus_disarm_cancel_lease(&self) -> Result<()> {
        let _receipt = self
            .arc_trading
            .schedule_cancel(Some(self.arc_market.market_id), None)
            .await?;
        Ok(())
    }

    async fn rh_bbo(&self, market_id: i64) -> Result<VenueBook> {
        let now_ms = self.clock.now_unix_ms();
        self.lighter_ws.waf_breaker().ensure_rest_allowed()?;
        match fetch_rh_bbo(&self.http, self.rh_url, market_id, &self.clock).await {
            Ok(book) => Ok(book),
            Err(err) => {
                self.lighter_ws.waf_breaker().observe_error(&err, now_ms);
                Err(err)
            }
        }
    }

    async fn rh_drain_ws_entry_blocked(&self, now_ms: u64) -> bool {
        self.lighter_ws.drain_and_is_entry_blocked(now_ms).await
    }

    async fn rh_active_orders_count(&self) -> Result<usize> {
        self.lighter_ws
            .active_orders_count(&self.lighter_trading, self.clock.now_unix_ms())
            .await
    }

    async fn rh_position_and_equity(&self, include_equity: bool) -> Result<RhAccountSnap> {
        let now_ms = self.clock.now_unix_ms();
        let ev = self
            .lighter_ws
            .position_evidence(&self.lighter_trading, now_ms)
            .await?;
        let (equity_usd, account_type) = if include_equity {
            let entry = self.fetch_rh_account_entry().await?;
            (Some(parse_rh_equity(&entry)?), entry.account_type)
        } else {
            (None, None)
        };
        Ok(RhAccountSnap {
            position: ev.position.to_f64().unwrap_or(0.0),
            transaction_time: ev.transaction_time,
            equity_usd,
            account_type,
        })
    }

    async fn rh_terminal_order(
        &self,
        coi: i64,
        market: i64,
    ) -> Result<Option<crate::exchanges::lighter::trading::recovery::HistoricalOrder>> {
        self.lighter_ws
            .terminal_order(
                &self.lighter_trading,
                coi,
                self.rh_account_idx,
                market,
                self.clock.now_unix_ms(),
            )
            .await
    }
    async fn rh_place_ioc_hedge(
        &self,
        side: OrderSide,
        qty: f64,
        limit_price: f64,
        on_signed: &mut (dyn FnMut(i64) -> Result<()> + Send),
    ) -> Result<i64> {
        self.lighter_ws
            .place_ioc_hedge(
                &self.lighter_trading,
                side,
                qty,
                limit_price,
                self.clock.now_unix_ms(),
                on_signed,
            )
            .await
    }

    async fn rh_place_ioc_reduce_only(
        &self,
        side: OrderSide,
        qty: f64,
        limit_price: f64,
        on_signed: &mut (dyn FnMut(i64) -> Result<()> + Send),
    ) -> Result<i64> {
        self.lighter_ws
            .place_ioc_reduce_only(
                &self.lighter_trading,
                side,
                qty,
                limit_price,
                self.clock.now_unix_ms(),
                on_signed,
            )
            .await
    }

    fn rh_set_max_worst_case_position(&self, max_pos: f64) {
        self.lighter_trading.set_max_worst_case_position(max_pos);
    }
}

pub(crate) struct NoopLiveGatewayBackend<C: Clock> {
    pub(crate) venue_id: VenueId,
    pub(crate) clock: C,
}

#[async_trait]
impl<C: Clock + 'static> LiveGatewayBackend for NoopLiveGatewayBackend<C> {
    async fn execute_http_op(&self, _op: &LiveGatewayOp, _trace: [u64; 7]) -> RestOutcome {
        RestOutcome::Rejected {
            status: 501,
            message: "direct CanaryVenueApi executors handle REST dispatch".to_owned(),
        }
    }

    async fn reconcile_open_orders(
        &self,
        market_id: VenueMarketId,
    ) -> Result<ReconcileSnapshot, GatewayError> {
        let now_ns = self.clock.now_unix_ns();
        Ok(ReconcileSnapshot {
            venue_id: self.venue_id,
            market_id,
            observed_unix_ns: now_ns,
            open_orders: Vec::new(),
            fill_watermark_unix_ns: now_ns,
        })
    }
}
