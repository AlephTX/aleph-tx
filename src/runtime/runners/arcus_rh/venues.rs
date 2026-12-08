use super::{
    ARCUS_LIST_PAGE_LIMIT, ARCUS_MIN_HISTORY_BOUND_US, arcus_filled_qty, classify_rate_limit_error,
    is_order_not_found_error, to_arcus_side,
};
use crate::exchanges::arcus::{
    self, Account as ArcusAccount, ArcusInfo, ArcusTrading, CancelLease, HistoryWindow,
    LimitOrder as ArcusLimitOrder, Market as ArcusMarket, Network as ArcusNetwork,
    Order as ArcusOrder, Side as ArcusSide, TimeInForce as ArcusTif,
    private_ws::ArcusPrivateWsConfig,
};
use crate::exchanges::lighter::trading::LighterTrading;
use crate::runtime::app_harness::clock_to_monotonic_instant;
use crate::runtime::live_gateway::{LiveGatewayBackend, LiveGatewayOp};
use crate::strategy::arcus_rh_turnover::{
    ArcusRhTurnoverConfig, CancelRpcOutcome, OrderSide, VenueBook, VenueOrderSnapshot,
    is_terminal_order_status,
};
use crate::transport::http_rest::RestOutcome;
use aleph_domain::{Clock, SystemClock, VenueId, VenueMarketId};
use aleph_exec::{GatewayError, ReconcileSnapshot};
use anyhow::{Context, Result, bail, ensure};
use async_trait::async_trait;
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;
use serde::Deserialize;

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct RhOrderBookLevel {
    pub(crate) price: String,
    pub(crate) remaining_base_amount: String,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct RhOrderBookOrdersResp {
    pub(crate) code: i32,
    pub(crate) bids: Vec<RhOrderBookLevel>,
    pub(crate) asks: Vec<RhOrderBookLevel>,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct RhMarketDetail {
    pub(crate) market_id: i64,
    pub(crate) symbol: String,
    pub(crate) market_type: String,
    pub(crate) status: String,
    pub(crate) size_decimals: u8,
    pub(crate) price_decimals: u8,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct RhMarketDetailsResp {
    pub(crate) order_book_details: Vec<RhMarketDetail>,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct RhAccountPosition {
    pub(crate) market_id: i64,
    pub(crate) symbol: String,
    pub(crate) sign: i8,
    pub(crate) position: String,
    #[serde(default)]
    pub(crate) unrealized_pnl: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct RhAccountEntry {
    pub(crate) index: i64,
    #[serde(default)]
    pub(crate) account_type: Option<i64>,
    #[serde(default)]
    pub(crate) collateral: Option<String>,
    #[serde(default)]
    pub(crate) available_balance: Option<String>,
    #[serde(default)]
    pub(crate) total_asset_value: Option<String>,
    #[serde(default)]
    pub(crate) positions: Vec<RhAccountPosition>,
    #[serde(default)]
    pub(crate) transaction_time: u64,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct RhAccountsResp {
    pub(crate) code: i32,
    pub(crate) accounts: Vec<RhAccountEntry>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ArcusAccountStatsFeeTier {
    #[serde(default)]
    pub(crate) level: Option<serde_json::Value>,
    #[serde(default)]
    pub(crate) fee_discount_ppm: Option<u64>,
    #[serde(default)]
    pub(crate) maker_fee_ppm: Option<String>,
    #[serde(default)]
    pub(crate) taker_fee_ppm: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ArcusAccountStatsResp {
    #[serde(default)]
    pub(crate) trading_fee_tier: Option<ArcusAccountStatsFeeTier>,
}

pub(crate) async fn fetch_rh_market_detail(
    client: &reqwest::Client,
    base_url: &str,
    market_id: i64,
) -> Result<RhMarketDetail> {
    let url = format!("{base_url}/api/v1/orderBookDetails?market_id={market_id}");
    let resp: RhMarketDetailsResp = client
        .get(url)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let detail = resp
        .order_book_details
        .into_iter()
        .find(|m| m.market_id == market_id)
        .with_context(|| format!("Lighter-RH market {market_id} not found"))?;
    ensure!(
        detail.market_type == "perp" && detail.status == "active",
        "Lighter-RH market {market_id} ({}) is not an active perp (type={}, status={})",
        detail.symbol,
        detail.market_type,
        detail.status
    );
    Ok(detail)
}

pub(crate) async fn fetch_rh_bbo<C: Clock>(
    client: &reqwest::Client,
    base_url: &str,
    market_id: i64,
    clock: &C,
) -> Result<VenueBook> {
    let url = format!("{base_url}/api/v1/orderBookOrders?market_id={market_id}&limit=1");
    let resp: RhOrderBookOrdersResp = client
        .get(url)
        .header(reqwest::header::CACHE_CONTROL, "no-cache")
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    ensure!(
        resp.code == 200,
        "Lighter-RH orderBookOrders returned code {}",
        resp.code
    );
    let bid = resp.bids.first().context("Lighter-RH missing best bid")?;
    let ask = resp.asks.first().context("Lighter-RH missing best ask")?;
    let now_ms = clock.now_unix_ms();
    let book = VenueBook {
        bid_px: bid.price.parse()?,
        ask_px: ask.price.parse()?,
        bid_sz: bid.remaining_base_amount.parse()?,
        ask_sz: ask.remaining_base_amount.parse()?,
        source_ms: now_ms,
        receipt_ms: now_ms,
    };
    ensure!(book.is_valid(), "invalid Lighter-RH BBO");
    Ok(book)
}

pub(crate) fn parse_rh_equity(acct: &RhAccountEntry) -> Result<f64> {
    if let Some(tav) = acct.total_asset_value.as_deref()
        && !tav.trim().is_empty()
    {
        let parsed: f64 = tav
            .parse()
            .with_context(|| format!("invalid Lighter-RH total_asset_value '{tav}'"))?;
        if parsed.is_finite() && parsed > 0.0 {
            return Ok(parsed);
        }
    }
    let collateral: f64 = acct
        .collateral
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("0")
        .parse()
        .context("invalid Lighter-RH collateral")?;
    let upnl: f64 = acct
        .positions
        .iter()
        .filter_map(|p| p.unrealized_pnl.as_deref())
        .filter(|s| !s.trim().is_empty())
        .map(|s| s.parse::<f64>())
        .collect::<std::result::Result<Vec<_>, _>>()
        .context("invalid Lighter-RH unrealized_pnl")?
        .into_iter()
        .sum();
    let eq = collateral + upnl;
    ensure!(
        eq.is_finite() && eq > 0.0,
        "non-positive Lighter-RH equity ({eq})"
    );
    Ok(eq)
}

#[derive(Debug, Clone)]
pub(crate) struct ArcusOrderSnap {
    pub(crate) order_id: String,
    pub(crate) client_id: Option<String>,
    pub(crate) status: String,
    pub(crate) remaining_qty: f64,
    pub(crate) filled_qty: Option<f64>,
}

impl ArcusOrderSnap {
    pub(crate) fn from_arcus(ord: ArcusOrder) -> Self {
        Self {
            filled_qty: arcus_filled_qty(ord.original_size, ord.remaining_size),
            order_id: ord.order_id,
            client_id: ord.client_id,
            status: ord.status,
            remaining_qty: ord.remaining_size.to_f64().unwrap_or(0.0),
        }
    }

    pub(crate) fn to_venue_snapshot(&self) -> VenueOrderSnapshot {
        VenueOrderSnapshot {
            order_id: self.order_id.clone(),
            client_id: self.client_id.clone(),
            status: self.status.clone(),
            remaining_qty: self.remaining_qty,
            filled_qty: self.filled_qty,
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct ArcusFillSnap {
    pub(crate) trade_id: String,
    pub(crate) order_id: String,
    pub(crate) client_id: Option<String>,
    pub(crate) market_id: u16,
    pub(crate) side: OrderSide,
    pub(crate) qty: f64,
    pub(crate) price: f64,
    pub(crate) fee_usd: Option<f64>,
    pub(crate) created_at_us: u64,
}

#[derive(Debug, Clone)]
pub(crate) struct ArcusPlaceSnap {
    pub(crate) http_status: u16,
    pub(crate) status: String,
    pub(crate) order_id: Option<String>,
    pub(crate) rejection_reason: Option<String>,
}

#[derive(Debug, Clone)]
pub(crate) struct RhAccountSnap {
    pub(crate) position: f64,
    pub(crate) transaction_time: Option<u64>,
    pub(crate) equity_usd: Option<f64>,
    /// Lighter `account_type` from `/api/v1/account` (only read with equity); `0` is Standard.
    pub(crate) account_type: Option<i64>,
}

/// Lighter Standard (`account_type = 0`) is the only tier whose fees (0/0 bp) and limits
/// (60 req/min, 300 ms taker bump) match the live RH cost model and `LighterStandardBudget`.
pub(crate) fn ensure_rh_standard_account(
    account_type: Option<i64>,
    cfg: &ArcusRhTurnoverConfig,
) -> Result<()> {
    match account_type {
        Some(0) => Ok(()),
        Some(other) => bail!(
            "Lighter-RH account_type={other} is not Standard (0); rh_taker_fee_bps={} and the 60 req/min budget assume Standard",
            cfg.rh_taker_fee_bps
        ),
        None => bail!(
            "Lighter-RH account_type missing from /api/v1/account; cannot verify the Standard fee tier"
        ),
    }
}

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
    async fn arcus_place_alo(
        &self,
        side: OrderSide,
        qty: Decimal,
        price: Decimal,
        reduce_only: bool,
        client_id: &str,
    ) -> Result<ArcusPlaceSnap>;
    async fn arcus_cancel_by_client_id(&self, client_id: &str) -> CancelRpcOutcome;
    async fn arcus_cancel_by_order_id(&self, order_id: &str) -> CancelRpcOutcome;
    async fn arcus_cancel_all(&self) -> Result<()>;
    async fn arcus_renew_cancel_lease(&self, lease: &mut CancelLease) -> Result<()>;
    async fn arcus_disarm_cancel_lease(&self) -> Result<()>;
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

    async fn arcus_place_alo(
        &self,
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
                    time_in_force: ArcusTif::Alo,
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
