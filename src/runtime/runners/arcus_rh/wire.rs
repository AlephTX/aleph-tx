use super::arcus_filled_qty;
use crate::exchanges::arcus::Order as ArcusOrder;
use crate::strategy::arcus_rh_turnover::{
    ArcusRhTurnoverConfig, OrderSide, VenueBook, VenueOrderSnapshot, is_open_order_status,
};
use aleph_domain::Clock;
use anyhow::{Context, Result, bail, ensure};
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

pub(crate) use crate::exchanges::lighter::account::{
    AccountSummaries as RhAccountsResp, AccountSummary as RhAccountEntry,
};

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
    waf_breaker: Option<&crate::exchanges::lighter::rest_guard::RestWafCircuitBreaker>,
    now_ms: u64,
) -> Result<RhMarketDetail> {
    let url = format!("{base_url}/api/v1/orderBookDetails?market_id={market_id}");
    let resp: RhMarketDetailsResp = crate::exchanges::lighter::rest_guard::get_json_waf_aware(
        client,
        &url,
        &[],
        waf_breaker,
        now_ms,
    )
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
    waf_breaker: Option<&crate::exchanges::lighter::rest_guard::RestWafCircuitBreaker>,
    now_ms: u64,
    clock: &C,
) -> Result<VenueBook> {
    let url = format!("{base_url}/api/v1/orderBookOrders?market_id={market_id}&limit=1");
    let resp: RhOrderBookOrdersResp = crate::exchanges::lighter::rest_guard::get_json_waf_aware(
        client,
        &url,
        &[("cache-control", "no-cache")],
        waf_breaker,
        now_ms,
    )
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
    if let Some(equity) = acct.reported_equity()? {
        return Ok(equity);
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

pub(super) fn checked_order_fill(
    order_id: &str,
    status: &str,
    original: Decimal,
    remaining: Decimal,
) -> Option<f64> {
    if order_id.trim().is_empty()
        || (is_open_order_status(status) && remaining.is_zero())
        || (status.eq_ignore_ascii_case("PARTIALLY_FILLED") && original == remaining)
    {
        return None;
    }
    arcus_filled_qty(original, remaining)
}

impl ArcusOrderSnap {
    pub(crate) fn from_market(ord: ArcusOrder, market_id: u16) -> Result<Self> {
        ensure!(
            ord.market_id == market_id,
            "Arcus order response contains a foreign market"
        );
        ensure!(
            checked_order_fill(
                &ord.order_id,
                &ord.status,
                ord.original_size,
                ord.remaining_size
            )
            .is_some(),
            "Arcus order response contains an empty order ID or inconsistent order sizes"
        );
        Ok(Self::from_arcus(ord))
    }

    pub(crate) fn from_lookup(ord: ArcusOrder, market_id: u16, requested: &str) -> Result<Self> {
        ensure!(
            ord.order_id == requested,
            "Arcus order detail returned a different order ID"
        );
        Self::from_market(ord, market_id)
    }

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
    pub(crate) role: String,
    pub(crate) qty: Decimal,
    pub(crate) price: Decimal,
    pub(crate) fee_usd: Option<Decimal>,
    pub(crate) created_at_us: u64,
}

impl From<crate::exchanges::arcus::Fill> for ArcusFillSnap {
    fn from(f: crate::exchanges::arcus::Fill) -> Self {
        use crate::exchanges::arcus::Side;
        Self {
            trade_id: f.trade_id,
            order_id: f.order_id,
            client_id: f.client_id.filter(|id| !id.is_empty()),
            market_id: f.market_id,
            side: match f.side {
                Side::Buy => OrderSide::Buy,
                Side::Sell => OrderSide::Sell,
            },
            role: f.role,
            qty: f.size,
            price: f.price,
            fee_usd: Some(f.fee),
            created_at_us: f.created_at,
        }
    }
}

impl From<crate::exchanges::arcus::private_ws::ArcusWsFill> for ArcusFillSnap {
    fn from(f: crate::exchanges::arcus::private_ws::ArcusWsFill) -> Self {
        use crate::exchanges::arcus::private_ws::PrivateOrderSide;
        Self {
            trade_id: f.trade_id,
            order_id: f.order_id,
            client_id: f.client_id.filter(|id| !id.is_empty()),
            market_id: f.market_id,
            side: match f.side {
                PrivateOrderSide::Buy => OrderSide::Buy,
                PrivateOrderSide::Sell => OrderSide::Sell,
            },
            role: f.role,
            qty: f.size,
            price: f.price,
            fee_usd: Some(f.fee),
            created_at_us: f.created_at,
        }
    }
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
    pub(crate) account_type: Option<i64>,
}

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
