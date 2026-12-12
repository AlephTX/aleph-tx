//! Exchange execution & private-state adapter for `lighter_queue_mm`.
//!
//! Exposes a clean async `QueueVenueApi` trait so the full live loop and shutdown recovery can
//! be deterministically tested offline with an in-memory mock exchange.

use super::config::LighterQueueMmConfig;
use super::{build_http_client, resolve_lighter_domain};
use crate::exchange::{OrderParams, OrderType, Side as LighterSide};
use crate::exchanges::lighter::account::AccountSummaries;
use crate::exchanges::lighter::rest_guard::{
    LighterMarketPrecision, RestWafCircuitBreaker, get_json_waf_aware,
};
use crate::exchanges::lighter::trading::pre_send::PlaceOrderPreSendError;
use crate::exchanges::lighter::trading::recovery::{HistoricalOrder, OrderState, order_state};
use crate::exchanges::lighter::trading::{
    LighterCredentials, LighterDomain, LighterTrading, PositionEvidence,
};
use crate::exchanges::lighter::ws_session::LighterWsSession;
use crate::strategy::queue_priority_mm::QuoteSide;
use aleph_domain::SystemClock;
use anyhow::{Context, Result, bail, ensure};
use async_trait::async_trait;
use rust_decimal::prelude::ToPrimitive;
use serde::Deserialize;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::Mutex as AsyncMutex;

/// Full Lighter `orderBookDetails` record including margin and minimum order constraints.
#[derive(Debug, Clone, Deserialize)]
pub struct LighterContractMeta {
    pub market_id: i64,
    pub symbol: String,
    pub market_type: String,
    pub status: String,
    pub size_decimals: u8,
    pub price_decimals: u8,
    #[serde(default)]
    pub min_base_amount: Option<String>,
    #[serde(default)]
    pub min_quote_amount: Option<String>,
    #[serde(default)]
    pub default_initial_margin_fraction: Option<i64>,
    #[serde(default)]
    pub maintenance_margin_fraction: Option<i64>,
    #[serde(default)]
    pub last_trade_price: Option<f64>,
}

#[derive(Debug, Deserialize)]
struct OrderBookDetailsResp {
    order_book_details: Vec<LighterContractMeta>,
}

#[derive(Debug, Clone)]
pub struct AccountPreflightSnap {
    pub account_type: Option<i64>,
    pub collateral_usd: f64,
    pub available_balance_usd: f64,
    pub equity_usd: f64,
    pub position_qty: f64,
    pub transaction_time: Option<u64>,
}

#[derive(Debug, Clone)]
pub struct QueueFillEvent {
    pub trade_id: i64,
    pub coi: Option<i64>,
    pub side: QuoteSide,
    pub price: f64,
    pub size: f64,
    pub fee_usd: f64,
    pub timestamp_ms: u64,
}

#[derive(Debug, Clone)]
pub struct QueueActiveOrder {
    pub coi: i64,
    pub order_index: i64,
    pub remaining_qty: f64,
}

#[derive(Debug, Clone, Default)]
pub struct PrivateDrainSnapshot {
    pub entry_blocked: bool,
    pub stream_lost_events: usize,
    pub ws_ready: bool,
    pub new_fills: Vec<QueueFillEvent>,
    pub active_orders: Vec<QueueActiveOrder>,
    pub position: Option<f64>,
    pub position_tx_time: Option<u64>,
}

/// Authoritative venue lookup result for order/IOC reconciliation.
#[derive(Debug, Clone, PartialEq)]
pub enum OrderLookupStatus {
    Live,
    Terminal {
        status: String,
        filled_qty: Option<f64>,
        avg_price: Option<f64>,
    },
    NotFoundOnVenue,
    Unknown,
}

#[derive(Debug, Clone)]
pub enum PlaceOutcome {
    Accepted {
        coi: i64,
    },
    Rejected {
        coi: Option<i64>,
        is_alo_reject: bool,
        message: String,
    },
    RateLimited {
        coi: Option<i64>,
        retry_after_ms: u64,
        message: String,
    },
    Uncertain {
        coi: Option<i64>,
        message: String,
    },
}

#[derive(Debug, Clone)]
pub enum CancelOutcome {
    Submitted,
    AlreadyTerminal {
        status: String,
        filled_qty: Option<f64>,
        avg_price: Option<f64>,
    },
    RateLimited {
        retry_after_ms: u64,
        message: String,
    },
    Failed {
        message: String,
    },
}

#[derive(Debug, Clone)]
pub struct VenueAccountSnap {
    pub account_type: Option<i64>,
    pub position_qty: f64,
    pub equity_usd: Option<f64>,
    pub available_balance_usd: Option<f64>,
    pub transaction_time: Option<u64>,
}

#[async_trait]
pub trait QueueVenueApi: Send + Sync {
    fn account_index(&self) -> i64;
    fn market_id(&self) -> i64;
    fn is_waf_tripped(&self) -> bool;

    /// Verify live contract metadata (symbol, decimals, min base/quote, active perp) and return
    /// live initial margin fraction in bps.
    async fn verify_startup_contract(&self, cfg: &LighterQueueMmConfig, now_ms: u64)
    -> Result<f64>;
    async fn wait_ws_ready(&self, timeout: Duration) -> Result<bool>;
    async fn drain_private(&self, now_ms: u64) -> PrivateDrainSnapshot;
    async fn lookup_order_status(&self, coi: i64, now_ms: u64) -> Result<OrderLookupStatus>;
    async fn active_orders_count(&self, now_ms: u64) -> Result<usize>;
    /// Fresh, market-scoped count after the last cancel/flatten. A cached zero is insufficient.
    async fn final_active_orders_count(&self, _now_ms: u64) -> Result<usize> {
        bail!("authoritative final order count unavailable")
    }
    /// The final private drain can invalidate a successful REST read.
    fn confirms_flat_position(&self, last: &PrivateDrainSnapshot, dust: f64) -> bool {
        last.position.is_some_and(|p| p.abs() <= dust)
    }
    async fn position_and_equity(
        &self,
        authoritative_rest: bool,
        now_ms: u64,
    ) -> Result<VenueAccountSnap>;
    async fn latest_bbo_rest(&self, now_ms: u64) -> Result<(f64, f64)>;

    #[allow(clippy::too_many_arguments)]
    async fn place_post_only(
        &self,
        side: QuoteSide,
        price: f64,
        qty: f64,
        reduce_only: bool,
        now_ms: u64,
        on_signed: &mut (dyn FnMut(i64) -> Result<()> + Send),
    ) -> PlaceOutcome;

    async fn place_reduce_only_ioc(
        &self,
        side: QuoteSide,
        limit_price: f64,
        qty: f64,
        now_ms: u64,
        on_signed: &mut (dyn FnMut(i64) -> Result<()> + Send),
    ) -> PlaceOutcome;

    async fn cancel_order(&self, coi: i64, order_index: Option<i64>, now_ms: u64) -> CancelOutcome;
    async fn cancel_all(&self, now_ms: u64) -> Result<()>;
    fn set_max_worst_case_position(&self, max_base: f64);
    fn set_reference_price_band(&self, ref_mid: Option<f64>, max_band_bps: f64);
}

pub async fn fetch_contract_meta(
    http: &reqwest::Client,
    base_url: &str,
    market_id: i64,
    waf_breaker: Option<&RestWafCircuitBreaker>,
    now_ms: u64,
) -> Result<LighterContractMeta> {
    let url = format!("{base_url}/api/v1/orderBookDetails?market_id={market_id}");
    let resp: OrderBookDetailsResp =
        get_json_waf_aware(http, &url, &[], waf_breaker, now_ms).await?;
    let meta = resp
        .order_book_details
        .into_iter()
        .find(|m| m.market_id == market_id)
        .with_context(|| format!("Lighter market_id={market_id} not found in orderBookDetails"))?;
    ensure!(
        meta.market_type == "perp" && meta.status == "active",
        "Lighter market_id={market_id} ({}) is not an active perp (type={}, status={})",
        meta.symbol,
        meta.market_type,
        meta.status
    );
    Ok(meta)
}

pub async fn fetch_account_preflight(
    http: &reqwest::Client,
    base_url: &str,
    account_index: i64,
    market_id: i64,
    waf_breaker: Option<&RestWafCircuitBreaker>,
    now_ms: u64,
) -> Result<AccountPreflightSnap> {
    let (snap, _) = fetch_account_with_evidence(
        http,
        base_url,
        account_index,
        market_id,
        None,
        waf_breaker,
        now_ms,
    )
    .await?;
    Ok(snap)
}

pub(super) async fn fetch_account_with_evidence(
    http: &reqwest::Client,
    base_url: &str,
    account_index: i64,
    market_id: i64,
    symbol: Option<&str>,
    waf_breaker: Option<&RestWafCircuitBreaker>,
    now_ms: u64,
) -> Result<(AccountPreflightSnap, PositionEvidence)> {
    let url = format!("{base_url}/api/v1/account?by=index&value={account_index}");
    let requested_at = Instant::now();
    let resp: AccountSummaries = get_json_waf_aware(http, &url, &[], waf_breaker, now_ms).await?;
    let acct = resp
        .account(account_index)
        .with_context(|| format!("Lighter account {account_index} not found"))?;
    let collateral_usd = acct
        .collateral
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("0")
        .parse::<f64>()
        .context("invalid Lighter collateral")?;
    let available_balance_usd = acct
        .available_balance
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .map(|s| s.parse::<f64>())
        .transpose()
        .context("invalid Lighter available_balance")?
        .unwrap_or(collateral_usd);
    let equity_usd = acct.reported_equity()?.unwrap_or(collateral_usd);
    let market_symbol = acct
        .positions
        .iter()
        .find(|p| p.market_id == market_id)
        .map_or(symbol.unwrap_or_default(), |p| p.symbol.as_str());
    ensure!(
        symbol.is_none_or(|expected| super::preflight::canonical_symbol_matches(
            expected,
            market_symbol
        )),
        "Lighter account market symbol mismatch"
    );
    let position = acct.market_position(market_id, market_symbol)?;
    let transaction_time = (acct.transaction_time > 0).then_some(acct.transaction_time);
    Ok((
        AccountPreflightSnap {
            account_type: acct.account_type,
            collateral_usd,
            available_balance_usd,
            equity_usd,
            position_qty: position
                .to_f64()
                .context("Lighter position does not fit f64")?,
            transaction_time,
        },
        PositionEvidence {
            account_index,
            market_id,
            position,
            transaction_time,
            requested_at,
            received_at: Instant::now(),
        },
    ))
}

// The two supported epoch precisions are also used by LighterWsSession.
// Compare watermarks at their native precision. Only clock-skew checks use ms.
fn transaction_time_divisor(raw: u64) -> Option<u64> {
    match raw {
        1_000_000_000_000..10_000_000_000_000 => Some(1),
        1_000_000_000_000_000..10_000_000_000_000_000 => Some(1_000),
        _ => None,
    }
}

pub(super) fn transaction_time_ms(raw: u64) -> Option<u64> {
    Some(raw / transaction_time_divisor(raw)?)
}

#[derive(Default)]
struct PositionCache {
    current: Option<PositionEvidence>,
    from_ws: bool,
    // Keep the venue watermark even when a local proof expires or a stream is lost.
    watermark: u64,
    // A fresh REST read cannot prove it covers an incomparable WS watermark.
    time_conflict: bool,
    ws_after: Option<Instant>,
}

impl PositionCache {
    fn observe_ws(
        &mut self,
        ws: &LighterWsSession,
        gap: bool,
        now: Instant,
        max_age: Duration,
    ) -> Option<PositionEvidence> {
        let frame = ws.position_evidence();
        for time in [
            ws.fill_transaction_time(),
            ws.position_transaction_time(),
            frame.and_then(|ev| ev.transaction_time),
        ]
        .into_iter()
        .flatten()
        {
            if !self.accepts_time(Some(time)) {
                return None;
            }
            self.watermark = self.watermark.max(time);
        }
        // Even a partial snapshot can contradict REST. It cannot certify a
        // position until the private session is ready and past the last gap.
        if let (Some(rest), Some(ev)) = (self.current, frame)
            && !self.from_ws
            && rest.position != ev.position
            && (ev.transaction_time.is_none() || ev.transaction_time == rest.transaction_time)
        {
            self.current = None;
            self.ws_after = Some(now);
            return None;
        }
        let gap = gap || ws.has_pending_position_gap();
        if gap || !ws.is_ws_ready() {
            self.ws_after = Some(now);
            if gap || self.from_ws {
                self.current = None;
            }
            return None;
        }
        let ev = frame?;
        if self.ws_after.is_some_and(|limit| ev.received_at <= limit) {
            return None;
        }
        self.record(ev, true, now, max_age)
    }

    fn accepts_time(&mut self, time: Option<u64>) -> bool {
        if let Some(time) = time {
            let unit = transaction_time_divisor(time);
            if unit.is_none()
                || (self.watermark != 0 && transaction_time_divisor(self.watermark) != unit)
            {
                self.time_conflict = true;
                self.current = None;
            }
        }
        !self.time_conflict
    }

    fn record(
        &mut self,
        ev: PositionEvidence,
        from_ws: bool,
        now: Instant,
        max_age: Duration,
    ) -> Option<PositionEvidence> {
        if !self.accepts_time(ev.transaction_time) {
            return None;
        }
        if let Some(old) = self.current {
            if ev.requested_at < old.requested_at {
                return None;
            }
            // A delayed private frame is neither a new position nor a reason to
            // discard an independently verified REST read that still covers all fills.
            if from_ws
                && !self.from_ws
                && ev.account_index == old.account_index
                && ev.market_id == old.market_id
                && matches!((ev.transaction_time, old.transaction_time), (Some(frame), Some(rest)) if frame < rest)
                && self.fresh(now, max_age).is_some()
            {
                return None;
            }
            // Re-draining the same WS frame must never refresh its age or replace REST.
            if from_ws && ev.transaction_time == old.transaction_time && ev.position == old.position
            {
                return self.fresh(now, max_age).filter(|_| self.from_ws);
            }
            if ev.transaction_time.is_some()
                && ev.transaction_time == old.transaction_time
                && ev.position != old.position
            {
                self.current = None;
                self.ws_after = Some(now);
                return None;
            }
        }
        if ev.age(now) > max_age
            || !ev.covers(self.watermark)
            || (from_ws && ev.transaction_time.is_none())
        {
            self.current = None;
            return None;
        }
        // REST can omit transaction_time only before we have a watermark to cover.
        self.watermark = ev.transaction_time.unwrap_or_default();
        self.current = Some(ev);
        self.from_ws = from_ws;
        Some(ev)
    }

    fn fresh(&self, now: Instant, max_age: Duration) -> Option<PositionEvidence> {
        self.current
            .filter(|ev| ev.covers(self.watermark) && ev.age(now) <= max_age)
    }
}

#[path = "venue_live.rs"]
mod live_api;
pub use live_api::LiveLighterQueueApi;
