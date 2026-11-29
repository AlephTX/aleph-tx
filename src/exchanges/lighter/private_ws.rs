//! Rust-side authenticated WebSocket subscriber for Lighter private streams
//! supporting both **Lighter Core** and **Lighter Robinhood** identically.
//!
//! Subscribes to:
//! - `account_all_orders/{account_index}`
//! - `account_all_trades/{account_index}` (fills for every market; default)
//! - `account_all_positions/{account_index}`
//! - `account_market/{market_id}/{account_index}` (optional, per market)
//!
//! using per-subscription auth tokens:
//! `{"type":"subscribe","channel":"...","auth":"..."}`
//!
//! Safety invariants:
//! - Keeps `feeder/shm/` completely untouched.
//! - Rejects foreign account data and unsubscribed/foreign channels fail-closed.
//! - Deduplicates trade IDs with bounded memory and tracks watermarks (`nonce` per
//!   API key, per-market fill and position `transaction_time`, `block_height`) so
//!   regression/disconnect emits [`LighterPrivateWsEvent::StreamLost`] with
//!   [`LighterRestFallbackHint`] for fallback to [`super::trading::LighterTrading`]
//!   REST (`get_active_orders`, `position_evidence`, trades backfill, `sendTx`).
//! - A position watermark advances only from frames that carry positions
//!   (`account_all_positions`, or `account_market` with a non-null `position` for the
//!   channel's market), so [`LighterWatermarkTracker::covers_fill_watermark`] never
//!   lets order or trade times stand in for position evidence.
//! - Every connection is closed and re-authenticated before its auth token expires
//!   (token format `{expiry_unix}:{account_index}:{api_key_index}:{random_hex}`,
//!   docs: "maximum expiry of 8 hours ... Refresh tokens before they expire").
//! - A connection with no inbound frame for the stale timeout (default 3x the ping
//!   interval) is treated as half-open and lost.
//! - The worker stops when the event receiver is dropped.
//! - Never logs or exposes raw `auth` tokens or authenticated payloads.

use super::trading::LighterDomain;
use super::valid_market_id;
use super::ws_codec::{lighter_ws_url, resolve_lighter_ws_url};
use crate::transport::ReconnectBackoff;
use anyhow::{Context, Result, bail, ensure};
use async_trait::async_trait;
use futures::{SinkExt, StreamExt};
use k256::elliptic_curve::zeroize::Zeroizing;
use rust_decimal::Decimal;
use serde::{Deserialize, Deserializer, Serialize};
use std::{
    collections::{BTreeMap, HashMap, HashSet, VecDeque},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};
use tokio::{
    sync::mpsc,
    task::JoinHandle,
    time::{Instant, MissedTickBehavior},
};
use tokio_tungstenite::{connect_async_with_config, tungstenite::Message};

const MAX_SEEN_TRADE_IDS: usize = 8_192;
/// Upper bound on connection age. The effective age is further capped by the auth
/// token's remaining lifetime (see [`connection_age_for_token`]).
const DEFAULT_MAX_CONNECTION_AGE: Duration = Duration::from_secs(82_800);
const DEFAULT_SUBSCRIPTION_TIMEOUT: Duration = Duration::from_secs(15);
const DEFAULT_PING_INTERVAL: Duration = Duration::from_secs(15);
/// Default stale timeout as a multiple of the ping interval. Every WS ping is answered
/// by a pong, so three silent intervals mean the connection is half-open.
const DEFAULT_STALE_PING_MULTIPLIER: u32 = 3;
/// Documented maximum auth token expiry ("maximum expiry of 8 hours").
pub const LIGHTER_AUTH_TOKEN_MAX_LIFETIME: Duration = Duration::from_secs(8 * 3_600);
/// Roll the connection this long before the token's signed expiry. Matches the
/// `trading.rs` token cache refresh buffer, so the next mint returns a fresh token.
pub const LIGHTER_AUTH_TOKEN_REFRESH_BUFFER: Duration = Duration::from_secs(60);
/// Assumed lifetime when a token's expiry cannot be parsed: the `trading.rs` 600 s TTL
/// minus the refresh buffer.
pub const LIGHTER_AUTH_TOKEN_FALLBACK_LIFETIME: Duration = Duration::from_secs(540);
/// A token with less usable lifetime than this is refused instead of connecting.
const MIN_USABLE_TOKEN_LIFETIME: Duration = Duration::from_secs(5);

/// Signed expiry (UNIX seconds) from a Lighter auth token
/// (`{expiry_unix}:{account_index}:{api_key_index}:{random_hex}`).
pub fn lighter_auth_token_expiry_unix(token: &str) -> Option<i64> {
    let mut parts = token.trim().split(':');
    let expiry = parts.next()?.parse::<i64>().ok()?;
    // Require the documented 4-part shape so an arbitrary numeric prefix is not trusted.
    (parts.count() == 3 && expiry > 0).then_some(expiry)
}

/// Effective connection age for a token minted at `now_unix_secs`.
///
/// Invariant: a subscription never outlives its auth token. The age is
/// `min(max_connection_age, 8 h, expiry - now - refresh_buffer)`; an unparseable token
/// uses [`LIGHTER_AUTH_TOKEN_FALLBACK_LIFETIME`]. Errors when less than a few seconds of
/// usable lifetime remain.
pub fn connection_age_for_token(
    token: &str,
    now_unix_secs: i64,
    max_connection_age: Duration,
) -> Result<Duration> {
    let token_age = match lighter_auth_token_expiry_unix(token) {
        Some(expiry) => {
            let remaining = expiry
                .saturating_sub(now_unix_secs)
                .saturating_sub(LIGHTER_AUTH_TOKEN_REFRESH_BUFFER.as_secs() as i64);
            Duration::from_secs(u64::try_from(remaining).unwrap_or(0))
        }
        None => LIGHTER_AUTH_TOKEN_FALLBACK_LIFETIME,
    };
    let age = token_age
        .min(LIGHTER_AUTH_TOKEN_MAX_LIFETIME)
        .min(max_connection_age);
    ensure!(
        age >= MIN_USABLE_TOKEN_LIFETIME,
        "Lighter auth token expires too soon for a private WS connection"
    );
    Ok(age)
}

fn unix_now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
}

/// Asynchronous auth-token provider for Lighter private WS subscriptions.
#[async_trait]
pub trait LighterAuthProvider: Send + Sync {
    async fn create_auth_token(&self) -> Result<Zeroizing<String>>;
}

/// Static synthetic/pre-minted auth token provider (primarily for offline tests).
#[derive(Clone)]
pub struct StaticLighterAuth {
    token: Zeroizing<String>,
}

impl StaticLighterAuth {
    pub fn new(token: impl Into<String>) -> Result<Self> {
        let token = token.into();
        ensure!(
            !token.trim().is_empty(),
            "Lighter auth token must not be empty"
        );
        Ok(Self {
            token: Zeroizing::new(token),
        })
    }
}

impl std::fmt::Debug for StaticLighterAuth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StaticLighterAuth")
            .field("token", &"<redacted>")
            .finish()
    }
}

#[async_trait]
impl LighterAuthProvider for StaticLighterAuth {
    async fn create_auth_token(&self) -> Result<Zeroizing<String>> {
        Ok(self.token.clone())
    }
}

/// Supported Lighter private WebSocket channels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LighterPrivateChannel {
    AccountAllOrders {
        account_index: i64,
    },
    AccountMarket {
        market_id: i64,
        account_index: i64,
    },
    AccountAllPositions {
        account_index: i64,
    },
    /// Account fills across all markets (`trades: {"{MARKET_INDEX}": [Trade]}`).
    AccountAllTrades {
        account_index: i64,
    },
}

impl LighterPrivateChannel {
    /// Canonical subscription channel string (`/`-delimited).
    pub fn channel_name(self) -> String {
        match self {
            Self::AccountAllOrders { account_index } => {
                format!("account_all_orders/{account_index}")
            }
            Self::AccountMarket {
                market_id,
                account_index,
            } => format!("account_market/{market_id}/{account_index}"),
            Self::AccountAllPositions { account_index } => {
                format!("account_all_positions/{account_index}")
            }
            Self::AccountAllTrades { account_index } => {
                format!("account_all_trades/{account_index}")
            }
        }
    }

    /// Whether this channel delivers fills (`trades`).
    pub const fn carries_fills(self) -> bool {
        matches!(
            self,
            Self::AccountMarket { .. } | Self::AccountAllTrades { .. }
        )
    }

    /// Validate channel parameters against Lighter bounds.
    pub fn validate(self, expected_account_index: i64) -> Result<()> {
        ensure!(
            expected_account_index >= 0,
            "Lighter account_index must be >= 0"
        );
        match self {
            Self::AccountAllOrders { account_index }
            | Self::AccountAllPositions { account_index }
            | Self::AccountAllTrades { account_index } => {
                ensure!(
                    account_index == expected_account_index,
                    "Lighter channel account_index {account_index} != configured {expected_account_index}"
                );
            }
            Self::AccountMarket {
                market_id,
                account_index,
            } => {
                ensure!(
                    account_index == expected_account_index,
                    "Lighter channel account_index {account_index} != configured {expected_account_index}"
                );
                ensure!(
                    valid_market_id(market_id),
                    "Invalid Lighter market_id {market_id}"
                );
            }
        }
        Ok(())
    }

    pub fn subscribed_type(self) -> &'static str {
        match self {
            Self::AccountAllOrders { .. } => "subscribed/account_all_orders",
            Self::AccountMarket { .. } => "subscribed/account_market",
            Self::AccountAllPositions { .. } => "subscribed/account_all_positions",
            Self::AccountAllTrades { .. } => "subscribed/account_all_trades",
        }
    }
}

fn normalize_channel(raw: &str) -> String {
    raw.trim().replace(':', "/")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ChannelKind {
    AllOrders,
    Market,
    AllPositions,
    AllTrades,
}

impl ChannelKind {
    fn parse(msg_type: &str, normalized_channel: &str) -> Option<(Self, bool)> {
        let (is_snapshot, kind_str) = msg_type
            .strip_prefix("subscribed/")
            .map(|rest| (true, rest))
            .or_else(|| msg_type.strip_prefix("update/").map(|rest| (false, rest)))?;

        let kind = match kind_str {
            "account_all_orders" => Self::AllOrders,
            "account_market" => Self::Market,
            "account_all_positions" => Self::AllPositions,
            "account_all_trades" => Self::AllTrades,
            _ => return None,
        };

        let prefix = match kind {
            Self::AllOrders => "account_all_orders/",
            Self::Market => "account_market/",
            Self::AllPositions => "account_all_positions/",
            Self::AllTrades => "account_all_trades/",
        };
        if !normalized_channel.starts_with(prefix) {
            return None;
        }
        Some((kind, is_snapshot))
    }
}

/// Decimal from a JSON float via its shortest round-trip text (`0.1` -> `0.1`), not the
/// binary expansion `Decimal::try_from(f64)` yields (`0.1000000000000000055...`). The
/// float itself may already have lost digits in parsing, so venues should send decimal
/// strings; string inputs are parsed exactly.
fn decimal_from_f64(f: f64) -> std::result::Result<Decimal, String> {
    if !f.is_finite() {
        return Err(format!("non-finite Lighter WS decimal {f}"));
    }
    f.to_string()
        .parse::<Decimal>()
        .map_err(|err| format!("invalid Lighter WS decimal: {err}"))
}

fn deserialize_decimal_flexible<'de, D>(deserializer: D) -> std::result::Result<Decimal, D::Error>
where
    D: Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum NumOrStr {
        Str(String),
        Float(f64),
        Int(i64),
        Uint(u64),
    }
    match NumOrStr::deserialize(deserializer)? {
        NumOrStr::Str(s) => s
            .trim()
            .parse::<Decimal>()
            .map_err(serde::de::Error::custom),
        NumOrStr::Float(f) => decimal_from_f64(f).map_err(serde::de::Error::custom),
        NumOrStr::Int(i) => Ok(Decimal::from(i)),
        NumOrStr::Uint(u) => Ok(Decimal::from(u)),
    }
}

fn deserialize_opt_decimal_flexible<'de, D>(
    deserializer: D,
) -> std::result::Result<Option<Decimal>, D::Error>
where
    D: Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum OptNumOrStr {
        Null,
        Str(String),
        Float(f64),
        Int(i64),
        Uint(u64),
    }
    match Option::<OptNumOrStr>::deserialize(deserializer)? {
        None | Some(OptNumOrStr::Null) => Ok(None),
        Some(OptNumOrStr::Str(s)) => {
            if s.trim().is_empty() {
                Ok(None)
            } else {
                s.trim()
                    .parse::<Decimal>()
                    .map(Some)
                    .map_err(serde::de::Error::custom)
            }
        }
        Some(OptNumOrStr::Float(f)) => decimal_from_f64(f)
            .map(Some)
            .map_err(serde::de::Error::custom),
        Some(OptNumOrStr::Int(i)) => Ok(Some(Decimal::from(i))),
        Some(OptNumOrStr::Uint(u)) => Ok(Some(Decimal::from(u))),
    }
}

fn deserialize_string_or_int<'de, D>(deserializer: D) -> std::result::Result<String, D::Error>
where
    D: Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum StrOrInt {
        Str(String),
        Int(i64),
        Uint(u64),
    }
    match StrOrInt::deserialize(deserializer)? {
        StrOrInt::Str(s) => Ok(s),
        StrOrInt::Int(i) => Ok(i.to_string()),
        StrOrInt::Uint(u) => Ok(u.to_string()),
    }
}

/// Typed Lighter private WS order update/snapshot entry.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct LighterWsOrder {
    pub order_index: i64,
    #[serde(default)]
    pub client_order_index: i64,
    #[serde(default, deserialize_with = "deserialize_string_or_int")]
    pub order_id: String,
    pub market_index: i64,
    #[serde(default)]
    pub owner_account_index: Option<i64>,
    #[serde(deserialize_with = "deserialize_decimal_flexible")]
    pub initial_base_amount: Decimal,
    #[serde(deserialize_with = "deserialize_decimal_flexible")]
    pub price: Decimal,
    #[serde(deserialize_with = "deserialize_decimal_flexible")]
    pub remaining_base_amount: Decimal,
    #[serde(default, deserialize_with = "deserialize_opt_decimal_flexible")]
    pub filled_base_amount: Option<Decimal>,
    #[serde(default, deserialize_with = "deserialize_opt_decimal_flexible")]
    pub filled_quote_amount: Option<Decimal>,
    pub is_ask: bool,
    #[serde(default)]
    pub side: Option<String>,
    #[serde(default, rename = "type")]
    pub order_type: Option<String>,
    #[serde(default)]
    pub time_in_force: Option<String>,
    #[serde(default)]
    pub reduce_only: Option<bool>,
    pub status: String,
    #[serde(default)]
    pub nonce: Option<i64>,
    /// API key that signed the order; nonces are sequenced per API key.
    #[serde(default)]
    pub api_key_index: Option<i64>,
    #[serde(default)]
    pub timestamp: Option<u64>,
    #[serde(default)]
    pub created_at: Option<u64>,
    #[serde(default)]
    pub updated_at: Option<u64>,
    #[serde(default)]
    pub transaction_time: Option<u64>,
}

/// Typed Lighter private WS fill (`trades` item in `account_market`).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct LighterWsFill {
    pub trade_id: i64,
    #[serde(default)]
    pub tx_hash: Option<String>,
    #[serde(default, rename = "type")]
    pub trade_type: Option<String>,
    pub market_id: i64,
    #[serde(deserialize_with = "deserialize_decimal_flexible")]
    pub size: Decimal,
    #[serde(deserialize_with = "deserialize_decimal_flexible")]
    pub price: Decimal,
    #[serde(default, deserialize_with = "deserialize_opt_decimal_flexible")]
    pub usd_amount: Option<Decimal>,
    pub ask_id: i64,
    pub bid_id: i64,
    #[serde(default)]
    pub ask_account_id: Option<i64>,
    #[serde(default)]
    pub bid_account_id: Option<i64>,
    #[serde(default)]
    pub ask_client_id: Option<i64>,
    #[serde(default)]
    pub bid_client_id: Option<i64>,
    pub is_maker_ask: bool,
    #[serde(default)]
    pub block_height: Option<i64>,
    #[serde(default)]
    pub timestamp: i64,
    #[serde(default)]
    pub taker_fee: Option<i64>,
    #[serde(default)]
    pub maker_fee: Option<i64>,
    /// Account `transaction_time` of the trade (same units as order and position
    /// `transaction_time`); None when absent or 0.
    #[serde(default)]
    pub transaction_time: Option<u64>,
}

impl LighterWsFill {
    /// Identify whether this fill's ask or bid leg belongs to `account_index` when account IDs are present.
    pub fn order_is_ask_for_account(&self, account_index: i64) -> Option<bool> {
        let ask_ours = self.ask_account_id == Some(account_index);
        let bid_ours = self.bid_account_id == Some(account_index);
        match (ask_ours, bid_ours) {
            (true, false) => Some(true),
            (false, true) => Some(false),
            _ => None,
        }
    }

    /// Return the fee rate in PPM (`maker_fee` or `taker_fee`) for `account_index` when unambiguous.
    pub fn fee_ppm_for_account(&self, account_index: i64) -> Option<i64> {
        let order_is_ask = self.order_is_ask_for_account(account_index)?;
        if order_is_ask == self.is_maker_ask {
            self.maker_fee
        } else {
            self.taker_fee
        }
    }
}

/// Typed Lighter private WS position snapshot/update.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LighterWsPosition {
    pub market_id: i64,
    pub symbol: String,
    pub sign: i8,
    pub size: Decimal,
    pub signed_position: Decimal,
    pub avg_entry_price: Option<Decimal>,
    pub position_value: Option<Decimal>,
    pub unrealized_pnl: Option<Decimal>,
    pub realized_pnl: Option<Decimal>,
    pub liquidation_price: Option<Decimal>,
    pub transaction_time: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct LighterWsPositionWire {
    pub market_id: i64,
    #[serde(default)]
    pub symbol: String,
    #[serde(default)]
    pub sign: Option<i8>,
    #[serde(deserialize_with = "deserialize_decimal_flexible")]
    pub position: Decimal,
    #[serde(default, deserialize_with = "deserialize_opt_decimal_flexible")]
    pub avg_entry_price: Option<Decimal>,
    #[serde(default, deserialize_with = "deserialize_opt_decimal_flexible")]
    pub position_value: Option<Decimal>,
    #[serde(default, deserialize_with = "deserialize_opt_decimal_flexible")]
    pub unrealized_pnl: Option<Decimal>,
    #[serde(default, deserialize_with = "deserialize_opt_decimal_flexible")]
    pub realized_pnl: Option<Decimal>,
    #[serde(default, deserialize_with = "deserialize_opt_decimal_flexible")]
    pub liquidation_price: Option<Decimal>,
    #[serde(default)]
    pub transaction_time: Option<u64>,
}

impl LighterWsPositionWire {
    fn into_position(self) -> Result<LighterWsPosition> {
        let (sign, size, signed_position) = match self.sign {
            Some(s) => {
                ensure!(
                    self.position >= Decimal::ZERO
                        && (matches!(s, -1 | 1) || (s == 0 && self.position.is_zero())),
                    "invalid Lighter WS position sign={s} size={}",
                    self.position
                );
                (s, self.position, self.position * Decimal::from(s))
            }
            None => {
                let s = if self.position > Decimal::ZERO {
                    1
                } else if self.position < Decimal::ZERO {
                    -1
                } else {
                    0
                };
                (s, self.position.abs(), self.position)
            }
        };
        Ok(LighterWsPosition {
            market_id: self.market_id,
            symbol: self.symbol,
            sign,
            size,
            signed_position,
            avg_entry_price: self.avg_entry_price,
            position_value: self.position_value,
            unrealized_pnl: self.unrealized_pnl,
            realized_pnl: self.realized_pnl,
            liquidation_price: self.liquidation_price,
            transaction_time: self.transaction_time.filter(|&t| t > 0),
        })
    }
}

/// Guidance emitted on [`LighterPrivateWsEvent::StreamLost`] so upper layers fall back
/// deterministically to [`super::trading::LighterTrading`] HTTP REST methods.
///
/// Every `requires_*` flag is always true: a lost stream may have dropped order, fill
/// and position updates, so all three must be reconciled from REST before risk is
/// released. Watermarks are per market and never mix channels.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LighterRestFallbackHint {
    pub domain: LighterDomain,
    pub account_index: i64,
    pub requires_get_active_orders: bool,
    pub requires_position_evidence: bool,
    /// Fills may have been missed: backfill account trades from
    /// [`Self::trades_backfill_from_transaction_time`].
    pub requires_trades_backfill: bool,
    pub use_http_send_tx: bool,
    /// Lowest per-market fill watermark seen on this stream. Fills strictly after it on
    /// any tracked market may be missing. `None` means no fill was observed, so the
    /// caller must backfill from its own durable fill watermark. A market absent from
    /// [`Self::fill_watermarks`] is also covered only by the caller's own watermark.
    pub trades_backfill_from_transaction_time: Option<u64>,
    /// Highest fill `transaction_time` seen per `market_id`.
    pub fill_watermarks: BTreeMap<i64, u64>,
    /// Position watermark per `market_id`, from position-carrying frames only.
    pub position_watermarks: BTreeMap<i64, u64>,
    /// `transaction_time` of the latest `account_all_positions` snapshot, which covers
    /// every market of the account (a market it omits has no position).
    pub all_markets_position_watermark: Option<u64>,
    /// Highest order nonce seen per `api_key_index`. Nonces are sequenced per API key,
    /// so they are never merged; orders without `api_key_index` are not counted.
    pub high_water_nonces: BTreeMap<i64, i64>,
    pub high_water_block_height: Option<i64>,
}

/// Events emitted by [`LighterPrivateWs`] over a bounded `mpsc` channel.
///
/// Each `transaction_time` is the frame's own account `transaction_time` (for
/// `account_all_trades`, which has no envelope time, the highest trade
/// `transaction_time` in the frame), never a stream-wide high-water mark.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LighterPrivateWsEvent {
    /// Readiness: every configured channel on this connection (first connection included)
    /// answered its subscription with a `subscribed/{channel}` snapshot. Data events of the
    /// same epoch, those snapshots included, may precede it. A channel that never acks
    /// loses the connection after `subscription_timeout`, so readiness is never assumed.
    /// After it, a consumer on the REST fallback reconciles once (orders, positions and
    /// trades from the last durable watermark) before trusting the stream.
    Connected {
        domain: LighterDomain,
        connection_epoch: u64,
    },
    Orders {
        domain: LighterDomain,
        channel: String,
        is_snapshot: bool,
        orders: Vec<LighterWsOrder>,
        transaction_time: Option<u64>,
    },
    /// `is_snapshot: true` marks fills from a `subscribed/*` snapshot (trade history).
    /// Dedup is in memory only, so after a process restart a snapshot repeats fills the
    /// consumer may already hold: dedup by `trade_id` against the durable journal.
    Fills {
        domain: LighterDomain,
        channel: String,
        is_snapshot: bool,
        fills: Vec<LighterWsFill>,
        high_water_block_height: Option<i64>,
        transaction_time: Option<u64>,
    },
    Positions {
        domain: LighterDomain,
        channel: String,
        is_snapshot: bool,
        positions: Vec<LighterWsPosition>,
        transaction_time: Option<u64>,
    },
    StreamLost {
        domain: LighterDomain,
        connection_epoch: u64,
        reason: String,
        fallback_hint: LighterRestFallbackHint,
    },
}

/// Watermark, nonce, and bounded trade-dedup tracker for a Lighter private WS stream.
///
/// Position and fill watermarks are keyed by `(account_index, market_id)`. A position
/// watermark advances only from frames that carry positions, so order and trade times
/// can never make a position look fresher than the venue reported it.
#[derive(Debug, Default)]
pub struct LighterWatermarkTracker {
    high_water_nonces: BTreeMap<i64, i64>,
    high_water_block_height: Option<i64>,
    /// Last nonce per `(api_key_index, order_index)`. Nonces are sequenced per API key, so
    /// a modify or cancel signed by another key is never compared with this key's nonce.
    order_nonces: HashMap<(i64, i64), i64>,
    channel_tx_times: HashMap<String, u64>,
    position_tx_times: HashMap<(i64, i64), u64>,
    all_markets_position_tx_times: HashMap<i64, u64>,
    fill_tx_times: HashMap<(i64, i64), u64>,
    seen_trade_ids: HashSet<i64>,
    seen_trade_order: VecDeque<i64>,
}

fn advance_watermark(slot: &mut u64, t: u64) {
    *slot = (*slot).max(t);
}

impl LighterWatermarkTracker {
    /// Forget per-connection sequencing state. Watermarks persist: evidence delivered on
    /// an earlier connection stays valid as of its own `transaction_time`.
    pub fn reset_for_connection(&mut self) {
        self.channel_tx_times.clear();
        self.order_nonces.clear();
    }

    /// Highest order nonce seen for `api_key_index`.
    pub fn high_water_nonce(&self, api_key_index: i64) -> Option<i64> {
        self.high_water_nonces.get(&api_key_index).copied()
    }

    pub fn high_water_block_height(&self) -> Option<i64> {
        self.high_water_block_height
    }

    /// Position watermark for `(account_index, market_id)`: the newer of the latest
    /// position-carrying frame for that market and the latest all-markets snapshot.
    pub fn position_transaction_time(&self, account_index: i64, market_id: i64) -> Option<u64> {
        let market = self
            .position_tx_times
            .get(&(account_index, market_id))
            .copied();
        let all = self
            .all_markets_position_tx_times
            .get(&account_index)
            .copied();
        market.max(all)
    }

    /// Highest fill `transaction_time` seen for `(account_index, market_id)`.
    pub fn fill_transaction_time(&self, account_index: i64, market_id: i64) -> Option<u64> {
        self.fill_tx_times.get(&(account_index, market_id)).copied()
    }

    /// Matches [`super::trading::PositionEvidence::covers`]: `0` needs no fills;
    /// otherwise the stream must have delivered a position for this account and market
    /// whose `transaction_time >= fill_watermark`. Order and trade frames never count.
    pub fn covers_fill_watermark(
        &self,
        account_index: i64,
        market_id: i64,
        fill_watermark: u64,
    ) -> bool {
        super::trading::watermark_covers(
            self.position_transaction_time(account_index, market_id),
            fill_watermark,
        )
    }

    /// Per-channel `transaction_time` regression check (updates only; a snapshot may
    /// restart the sequence). Does not advance any position or fill watermark.
    pub fn observe_transaction_time(
        &mut self,
        channel: &str,
        tx_time: Option<u64>,
        is_snapshot: bool,
    ) -> Result<()> {
        let Some(t) = tx_time.filter(|&v| v > 0) else {
            return Ok(());
        };
        if !is_snapshot
            && let Some(&prev) = self.channel_tx_times.get(channel)
            && t < prev
        {
            bail!("Lighter transaction_time regression on {channel}: {t} < {prev}");
        }
        self.channel_tx_times.insert(channel.to_owned(), t);
        Ok(())
    }

    /// Record position evidence for one market from a position-carrying frame.
    pub fn observe_market_position(&mut self, account_index: i64, market_id: i64, tx_time: u64) {
        if tx_time > 0 {
            advance_watermark(
                self.position_tx_times
                    .entry((account_index, market_id))
                    .or_default(),
                tx_time,
            );
        }
    }

    /// Record an `account_all_positions` snapshot, which covers every market of the
    /// account (as REST `PositionEvidence` does for an unlisted market).
    pub fn observe_all_positions_snapshot(&mut self, account_index: i64, tx_time: u64) {
        if tx_time > 0 {
            advance_watermark(
                self.all_markets_position_tx_times
                    .entry(account_index)
                    .or_default(),
                tx_time,
            );
        }
    }

    /// Per-order nonce regression check, keyed by `(api_key_index, order_index)` because
    /// nonces are sequenced per API key. An order without `api_key_index` cannot be
    /// compared safely (a cross-key modify would look like a regression) and is skipped.
    pub fn observe_orders(&mut self, orders: &[LighterWsOrder], is_snapshot: bool) -> Result<()> {
        for order in orders {
            let (Some(nonce), Some(key)) = (order.nonce, order.api_key_index) else {
                continue;
            };
            let slot_key = (key, order.order_index);
            if !is_snapshot
                && let Some(&prev) = self.order_nonces.get(&slot_key)
                && nonce < prev
            {
                bail!(
                    "Lighter order nonce regression for api_key_index={key} order_index={}: \
                     {nonce} < {prev}",
                    order.order_index
                );
            }
            self.order_nonces.insert(slot_key, nonce);
            let slot = self.high_water_nonces.entry(key).or_insert(nonce);
            *slot = (*slot).max(nonce);
        }
        Ok(())
    }

    /// Filter out already-seen `trade_id`s (recording snapshot and live IDs without
    /// double-emitting) and advance the per-market fill watermark from each trade's
    /// `transaction_time`, or `frame_tx_time` when the trade omits it.
    ///
    /// Fails closed, before changing any state, when a trade has `trade_id <= 0`: such a
    /// fill cannot be deduplicated or journaled, and dropping it would hide an execution.
    ///
    /// Deduplication is in memory and bounded ([`MAX_SEEN_TRADE_IDS`]); a restarted process
    /// sees the subscription snapshot's trade history again. Consumers must dedup by
    /// `trade_id` against their durable journal.
    pub fn observe_fills(
        &mut self,
        account_index: i64,
        fills: Vec<LighterWsFill>,
        frame_tx_time: Option<u64>,
    ) -> Result<Vec<LighterWsFill>> {
        if let Some(bad) = fills.iter().find(|f| f.trade_id <= 0) {
            bail!(
                "Lighter fill with invalid trade_id {} on market {}; cannot dedup or journal it",
                bad.trade_id,
                bad.market_id
            );
        }
        let mut accepted = Vec::with_capacity(fills.len());
        for fill in fills {
            if let Some(bh) = fill.block_height {
                self.high_water_block_height =
                    Some(self.high_water_block_height.map_or(bh, |h| h.max(bh)));
            }
            if let Some(t) = fill.transaction_time.or(frame_tx_time).filter(|&t| t > 0) {
                advance_watermark(
                    self.fill_tx_times
                        .entry((account_index, fill.market_id))
                        .or_default(),
                    t,
                );
            }
            if !self.record_trade_id(fill.trade_id) {
                continue;
            }
            accepted.push(fill);
        }
        Ok(accepted)
    }

    fn record_trade_id(&mut self, trade_id: i64) -> bool {
        if self.seen_trade_ids.contains(&trade_id) {
            return false;
        }
        if self.seen_trade_order.len() >= MAX_SEEN_TRADE_IDS
            && let Some(evicted) = self.seen_trade_order.pop_front()
        {
            self.seen_trade_ids.remove(&evicted);
        }
        self.seen_trade_ids.insert(trade_id);
        self.seen_trade_order.push_back(trade_id);
        true
    }

    fn fallback_hint(&self, domain: LighterDomain, account_index: i64) -> LighterRestFallbackHint {
        let per_market = |map: &HashMap<(i64, i64), u64>| -> BTreeMap<i64, u64> {
            map.iter()
                .filter(|((acct, _), _)| *acct == account_index)
                .map(|((_, market), t)| (*market, *t))
                .collect()
        };
        let fill_watermarks = per_market(&self.fill_tx_times);
        LighterRestFallbackHint {
            domain,
            account_index,
            requires_get_active_orders: true,
            requires_position_evidence: true,
            requires_trades_backfill: true,
            use_http_send_tx: true,
            trades_backfill_from_transaction_time: fill_watermarks.values().min().copied(),
            fill_watermarks,
            position_watermarks: per_market(&self.position_tx_times),
            all_markets_position_watermark: self
                .all_markets_position_tx_times
                .get(&account_index)
                .copied(),
            high_water_nonces: self.high_water_nonces.clone(),
            high_water_block_height: self.high_water_block_height,
        }
    }
}

/// Configuration for [`LighterPrivateWs`].
#[derive(Clone)]
pub struct LighterPrivateWsConfig {
    pub domain: LighterDomain,
    pub endpoint_url: String,
    pub account_index: i64,
    /// Must include a fills channel ([`LighterPrivateChannel::carries_fills`]).
    pub channels: Vec<LighterPrivateChannel>,
    pub auth_provider: Arc<dyn LighterAuthProvider>,
    /// Upper bound on connection age. Each connection is also closed before its auth
    /// token expires ([`connection_age_for_token`]), then reconnects with a new token.
    pub max_connection_age: Duration,
    pub subscription_timeout: Duration,
    /// WS ping cadence. The docs require a client frame at least every 2 minutes.
    pub ping_interval: Duration,
    /// Inbound silence after which the connection is treated as half-open and lost.
    /// `None` uses 3x `ping_interval`; detection cannot be disabled.
    pub stale_timeout: Option<Duration>,
    /// Backoff applied after every failed connect, auth, subscribe, or lost connection.
    pub reconnect_backoff: ReconnectBackoff,
    pub event_channel_capacity: usize,
    pub command_channel_capacity: usize,
    pub auto_reconnect: bool,
}

impl std::fmt::Debug for LighterPrivateWsConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LighterPrivateWsConfig")
            .field("domain", &self.domain)
            .field("endpoint_url", &self.endpoint_url)
            .field("account_index", &self.account_index)
            .field("channels", &self.channels)
            .field("auth_provider", &"<redacted>")
            .field("auto_reconnect", &self.auto_reconnect)
            .finish()
    }
}

fn ensure_fills_channel(channels: &[LighterPrivateChannel]) -> Result<()> {
    ensure!(
        channels.iter().any(|ch| ch.carries_fills()),
        "Lighter private WS channels must include account_all_trades or account_market: \
         without fills, position evidence cannot be checked against a fill watermark"
    );
    Ok(())
}

impl LighterPrivateWsConfig {
    /// Build a config for `domain` (`CoreMainnet`, `RobinhoodMainnet`, or `CoreTestnet`)
    /// with default channels `account_all_orders`, `account_all_trades` (fills for every
    /// market) and `account_all_positions`, on the documented endpoint for `domain`.
    pub fn new(
        domain: LighterDomain,
        account_index: i64,
        auth_provider: Arc<dyn LighterAuthProvider>,
    ) -> Result<Self> {
        ensure!(account_index >= 0, "Lighter account_index must be >= 0");
        let channels = vec![
            LighterPrivateChannel::AccountAllOrders { account_index },
            LighterPrivateChannel::AccountAllTrades { account_index },
            LighterPrivateChannel::AccountAllPositions { account_index },
        ];
        Ok(Self {
            domain,
            endpoint_url: lighter_ws_url(domain).to_owned(),
            account_index,
            channels,
            auth_provider,
            max_connection_age: DEFAULT_MAX_CONNECTION_AGE,
            subscription_timeout: DEFAULT_SUBSCRIPTION_TIMEOUT,
            ping_interval: DEFAULT_PING_INTERVAL,
            stale_timeout: None,
            reconnect_backoff: ReconnectBackoff::new(),
            event_channel_capacity: 1024,
            command_channel_capacity: 64,
            auto_reconnect: true,
        })
    }

    /// [`Self::new`] plus `account_market` for `market_id` (per-market orders, fills and
    /// position). Fills delivered on both channels are deduplicated by `trade_id`.
    pub fn for_market(
        domain: LighterDomain,
        account_index: i64,
        market_id: i64,
        auth_provider: Arc<dyn LighterAuthProvider>,
    ) -> Result<Self> {
        let mut cfg = Self::new(domain, account_index, auth_provider)?;
        let mkt_ch = LighterPrivateChannel::AccountMarket {
            market_id,
            account_index,
        };
        mkt_ch.validate(account_index)?;
        cfg.channels.push(mkt_ch);
        Ok(cfg)
    }

    /// Override the WS endpoint URL (e.g. for local mock server testing).
    pub fn with_endpoint_url(mut self, explicit_url: &str) -> Result<Self> {
        self.endpoint_url = resolve_lighter_ws_url(self.domain, Some(explicit_url))?;
        Ok(self)
    }

    /// Replace the channel set. It must include a fills channel.
    pub fn with_channels(mut self, channels: Vec<LighterPrivateChannel>) -> Result<Self> {
        ensure!(!channels.is_empty(), "at least one channel required");
        for ch in &channels {
            ch.validate(self.account_index)?;
        }
        ensure_fills_channel(&channels)?;
        self.channels = channels;
        Ok(self)
    }

    /// Stale (half-open) timeout in effect: `stale_timeout` or 3x `ping_interval`.
    pub fn effective_stale_timeout(&self) -> Duration {
        self.stale_timeout.unwrap_or_else(|| {
            self.ping_interval
                .saturating_mul(DEFAULT_STALE_PING_MULTIPLIER)
        })
    }
}

#[derive(Debug, Default)]
pub struct LighterPrivateWsMetrics {
    pub connection_epoch: AtomicU64,
    pub stream_lost_count: AtomicU64,
    pub orders_events: AtomicU64,
    pub fills_events: AtomicU64,
    pub positions_events: AtomicU64,
}

#[derive(Debug)]
enum PrivateWsCmd {
    Shutdown,
}

/// Handle to a running [`LighterPrivateWs`] subscriber task.
pub struct LighterPrivateWs {
    cmd_tx: mpsc::Sender<PrivateWsCmd>,
    metrics: Arc<LighterPrivateWsMetrics>,
    worker: Option<JoinHandle<()>>,
}

impl LighterPrivateWs {
    pub fn spawn(
        cfg: LighterPrivateWsConfig,
    ) -> Result<(Self, mpsc::Receiver<LighterPrivateWsEvent>)> {
        ensure!(!cfg.channels.is_empty(), "at least one channel required");
        for ch in &cfg.channels {
            ch.validate(cfg.account_index)?;
        }
        ensure!(
            !cfg.max_connection_age.is_zero(),
            "max_connection_age must be > 0"
        );
        ensure!(
            !cfg.subscription_timeout.is_zero(),
            "subscription_timeout must be > 0"
        );
        ensure_fills_channel(&cfg.channels)?;
        ensure!(!cfg.ping_interval.is_zero(), "ping_interval must be > 0");
        ensure!(
            cfg.effective_stale_timeout() > cfg.ping_interval,
            "stale_timeout must exceed ping_interval so pongs can keep the connection alive"
        );

        let (cmd_tx, cmd_rx) = mpsc::channel(cfg.command_channel_capacity.max(1));
        let (event_tx, event_rx) = mpsc::channel(cfg.event_channel_capacity.max(1));
        let metrics = Arc::new(LighterPrivateWsMetrics::default());
        let metrics_clone = Arc::clone(&metrics);
        let worker = tokio::spawn(run_private_ws_loop(cfg, cmd_rx, event_tx, metrics_clone));
        Ok((
            Self {
                cmd_tx,
                metrics,
                worker: Some(worker),
            },
            event_rx,
        ))
    }

    pub fn metrics(&self) -> &LighterPrivateWsMetrics {
        &self.metrics
    }

    pub async fn shutdown(mut self) {
        let _ = self.cmd_tx.send(PrivateWsCmd::Shutdown).await;
        if let Some(worker) = self.worker.take() {
            let _ = worker.await;
        }
    }
}

impl Drop for LighterPrivateWs {
    fn drop(&mut self) {
        if let Some(worker) = self.worker.take() {
            let _ = self.cmd_tx.try_send(PrivateWsCmd::Shutdown);
            drop(worker);
        }
    }
}

#[derive(Serialize)]
struct LighterSubscribeFrame<'a> {
    #[serde(rename = "type")]
    msg_type: &'static str,
    channel: &'a str,
    auth: &'a str,
}

/// Build an authenticated Lighter WS subscribe frame (`{"type":"subscribe","channel":"...","auth":"..."}`).
pub fn encode_lighter_subscribe(
    channel: LighterPrivateChannel,
    auth_token: &str,
) -> Result<String> {
    ensure!(
        !auth_token.trim().is_empty(),
        "Lighter subscribe auth token must not be empty"
    );
    let ch = channel.channel_name();
    serde_json::to_string(&LighterSubscribeFrame {
        msg_type: "subscribe",
        channel: &ch,
        auth: auth_token,
    })
    .context("failed to encode Lighter subscribe frame")
}

struct SubscriptionGuard {
    expected: HashMap<String, bool>,
    pending: usize,
}

impl SubscriptionGuard {
    fn new(channels: &[LighterPrivateChannel]) -> Self {
        let mut expected = HashMap::with_capacity(channels.len());
        for ch in channels {
            expected.insert(ch.channel_name(), false);
        }
        let pending = expected.len();
        Self { expected, pending }
    }

    fn observe_ack(&mut self, normalized_channel: &str) {
        if let Some(confirmed) = self.expected.get_mut(normalized_channel)
            && !*confirmed
        {
            *confirmed = true;
            self.pending = self.pending.saturating_sub(1);
        }
    }

    fn accepts_channel(&self, normalized_channel: &str) -> bool {
        self.expected.contains_key(normalized_channel)
    }

    fn all_confirmed(&self) -> bool {
        self.pending == 0
    }
}

/// Send an event; `false` once the receiver is dropped, which stops the worker.
async fn emit(
    event_tx: &mpsc::Sender<LighterPrivateWsEvent>,
    event: LighterPrivateWsEvent,
) -> bool {
    event_tx.send(event).await.is_ok()
}

async fn emit_stream_lost(
    event_tx: &mpsc::Sender<LighterPrivateWsEvent>,
    metrics: &LighterPrivateWsMetrics,
    cfg: &LighterPrivateWsConfig,
    tracker: &LighterWatermarkTracker,
    epoch: u64,
    reason: String,
) -> bool {
    metrics.stream_lost_count.fetch_add(1, Ordering::Relaxed);
    emit(
        event_tx,
        LighterPrivateWsEvent::StreamLost {
            domain: cfg.domain,
            connection_epoch: epoch,
            reason,
            fallback_hint: tracker.fallback_hint(cfg.domain, cfg.account_index),
        },
    )
    .await
}

/// Wait `delay` unless shutdown is requested or the event receiver is dropped first.
/// Returns `true` when the worker must stop.
async fn wait_or_shutdown(
    cmd_rx: &mut mpsc::Receiver<PrivateWsCmd>,
    event_tx: &mpsc::Sender<LighterPrivateWsEvent>,
    delay: Duration,
) -> bool {
    tokio::select! {
        _ = tokio::time::sleep(delay) => false,
        // `Shutdown` is the only command; a closed command channel also means shutdown.
        _ = cmd_rx.recv() => true,
        _ = event_tx.closed() => true,
    }
}

enum ConnectionEnd {
    Shutdown,
    Lost {
        reason: String,
        /// Time since every subscription was acknowledged; zero if never ready.
        healthy_for: Duration,
    },
}

/// Bound on a graceful close so a half-open peer cannot stall shutdown or reconnect.
const CLOSE_TIMEOUT: Duration = Duration::from_secs(1);

/// Close without waiting longer than [`CLOSE_TIMEOUT`] on a peer that may never answer.
async fn close_quietly<S>(ws: &mut tokio_tungstenite::WebSocketStream<S>)
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let _ = tokio::time::timeout(CLOSE_TIMEOUT, ws.close(None)).await;
}

impl ConnectionEnd {
    fn setup_failed(reason: String) -> Self {
        Self::Lost {
            reason,
            healthy_for: Duration::ZERO,
        }
    }
}

async fn run_private_ws_loop(
    cfg: LighterPrivateWsConfig,
    mut cmd_rx: mpsc::Receiver<PrivateWsCmd>,
    event_tx: mpsc::Sender<LighterPrivateWsEvent>,
    metrics: Arc<LighterPrivateWsMetrics>,
) {
    let mut tracker = LighterWatermarkTracker::default();
    let mut backoff = cfg.reconnect_backoff.clone();
    let mut epoch: u64 = 0;

    loop {
        match cmd_rx.try_recv() {
            Ok(PrivateWsCmd::Shutdown) | Err(mpsc::error::TryRecvError::Disconnected) => break,
            Err(mpsc::error::TryRecvError::Empty) => {}
        }
        if event_tx.is_closed() {
            break;
        }

        epoch += 1;
        metrics.connection_epoch.store(epoch, Ordering::Relaxed);
        tracker.reset_for_connection();

        let end = run_connection(&cfg, &mut cmd_rx, &event_tx, &metrics, &mut tracker, epoch).await;
        let ConnectionEnd::Lost {
            reason,
            healthy_for,
        } = end
        else {
            break;
        };
        if healthy_for >= backoff.stable_after() {
            backoff.reset();
        }
        if !emit_stream_lost(&event_tx, &metrics, &cfg, &tracker, epoch, reason).await {
            break;
        }
        if !cfg.auto_reconnect {
            break;
        }
        // Every failure path (connect, auth mint, subscribe, lost stream) backs off and
        // observes shutdown while waiting.
        if wait_or_shutdown(&mut cmd_rx, &event_tx, backoff.next_delay()).await {
            break;
        }
    }
}

/// Run one connection: connect, authenticate, subscribe, then read until it is lost.
async fn run_connection(
    cfg: &LighterPrivateWsConfig,
    cmd_rx: &mut mpsc::Receiver<PrivateWsCmd>,
    event_tx: &mpsc::Sender<LighterPrivateWsEvent>,
    metrics: &LighterPrivateWsMetrics,
    tracker: &mut LighterWatermarkTracker,
    epoch: u64,
) -> ConnectionEnd {
    let connect = tokio::select! {
        res = connect_async_with_config(&cfg.endpoint_url, None, true) => res,
        // `Shutdown` is the only command; a closed command channel also means shutdown.
        _ = cmd_rx.recv() => return ConnectionEnd::Shutdown,
        _ = event_tx.closed() => return ConnectionEnd::Shutdown,
    };
    let mut ws = match connect {
        Ok((ws, _)) => ws,
        Err(err) => return ConnectionEnd::setup_failed(format!("WS connect failed: {err}")),
    };

    let auth_token = tokio::select! {
        res = cfg.auth_provider.create_auth_token() => res,
        _ = cmd_rx.recv() => {
            close_quietly(&mut ws).await;
            return ConnectionEnd::Shutdown;
        }
        _ = event_tx.closed() => {
            close_quietly(&mut ws).await;
            return ConnectionEnd::Shutdown;
        }
    };
    let auth_token = match auth_token {
        Ok(tok) => tok,
        Err(err) => {
            close_quietly(&mut ws).await;
            return ConnectionEnd::setup_failed(format!("Lighter auth token mint failed: {err}"));
        }
    };
    // The subscriptions are authorized by this token, so the connection must roll
    // before the token expires. The error never includes the token itself.
    let connection_age = match connection_age_for_token(
        auth_token.as_str(),
        unix_now_secs(),
        cfg.max_connection_age,
    ) {
        Ok(age) => age,
        Err(err) => {
            close_quietly(&mut ws).await;
            return ConnectionEnd::setup_failed(err.to_string());
        }
    };

    let mut sub_err: Option<String> = None;
    for &ch in &cfg.channels {
        match encode_lighter_subscribe(ch, auth_token.as_str()) {
            Ok(frame) => {
                if let Err(err) = ws.send(Message::Text(frame.into())).await {
                    sub_err = Some(format!(
                        "subscribe send failed for {}: {err}",
                        ch.channel_name()
                    ));
                    break;
                }
            }
            Err(err) => {
                sub_err = Some(format!("subscribe serialization failed: {err}"));
                break;
            }
        }
    }
    drop(auth_token);
    if let Some(reason) = sub_err {
        close_quietly(&mut ws).await;
        return ConnectionEnd::setup_failed(reason);
    }

    // Readiness (`Connected`) is emitted only once every channel has acked with its
    // `subscribed/*` snapshot; `healthy_for` counts from that moment.
    let mut ready_at: Option<Instant> = None;
    let lost = |reason: String, ready_at: Option<Instant>| ConnectionEnd::Lost {
        reason,
        healthy_for: ready_at.map_or(Duration::ZERO, |t| t.elapsed()),
    };

    let mut sub_guard = SubscriptionGuard::new(&cfg.channels);
    let sub_deadline = tokio::time::sleep(cfg.subscription_timeout);
    tokio::pin!(sub_deadline);

    let roll_sleep = tokio::time::sleep(connection_age);
    tokio::pin!(roll_sleep);

    // Half-open detection: any inbound frame (data, ping, or the pong answering our
    // ping) proves the peer is alive. Silence for the stale timeout loses the stream.
    let stale_timeout = cfg.effective_stale_timeout();
    let stale_sleep = tokio::time::sleep(stale_timeout);
    tokio::pin!(stale_sleep);

    let mut ping_interval = tokio::time::interval_at(
        Instant::now() + cfg.ping_interval,
        cfg.ping_interval.max(Duration::from_millis(5)),
    );
    ping_interval.set_missed_tick_behavior(MissedTickBehavior::Delay);

    loop {
        tokio::select! {
            // Shutdown, receiver loss and every timer are polled before the socket, so a
            // steady stream of inbound frames cannot starve them.
            biased;

            _ = cmd_rx.recv() => {
                close_quietly(&mut ws).await;
                return ConnectionEnd::Shutdown;
            }

            _ = event_tx.closed() => {
                close_quietly(&mut ws).await;
                return ConnectionEnd::Shutdown;
            }

            _ = &mut sub_deadline, if ready_at.is_none() => {
                close_quietly(&mut ws).await;
                return lost("Lighter private WS subscription ack timeout".to_owned(), ready_at);
            }

            _ = &mut roll_sleep => {
                close_quietly(&mut ws).await;
                return lost("max_connection_age or auth token expiry rollover".to_owned(), ready_at);
            }

            _ = &mut stale_sleep => {
                close_quietly(&mut ws).await;
                return lost(format!(
                    "Lighter private WS stale timeout: no inbound frame for {} ms (half-open)",
                    stale_timeout.as_millis()
                ), ready_at);
            }

            _ = ping_interval.tick() => {
                if let Err(err) = ws.send(Message::Ping(Vec::new().into())).await {
                    return lost(format!("ping send failed: {err}"), ready_at);
                }
            }

            msg_opt = ws.next() => {
                if matches!(msg_opt, Some(Ok(_))) {
                    stale_sleep.as_mut().reset(Instant::now() + stale_timeout);
                }
                let text = match msg_opt {
                    Some(Ok(Message::Text(text))) => Some(text.as_str().to_owned()),
                    Some(Ok(Message::Binary(bytes))) => std::str::from_utf8(&bytes).ok().map(str::to_owned),
                    Some(Ok(Message::Ping(payload))) => {
                        if let Err(err) = ws.send(Message::Pong(payload)).await {
                            return lost(format!("pong write failed: {err}"), ready_at);
                        }
                        None
                    }
                    Some(Ok(Message::Pong(_) | Message::Frame(_))) => None,
                    Some(Ok(Message::Close(frame))) => {
                        return lost(format!(
                            "remote close: {}",
                            frame.map(|f| f.reason.to_string()).unwrap_or_else(|| "no reason".to_owned())
                        ), ready_at);
                    }
                    None => return lost("unexpected private WS EOF".to_owned(), ready_at),
                    Some(Err(err)) => return lost(format!("private WS read error: {err}"), ready_at),
                };
                let Some(text) = text else { continue };
                match handle_private_frame(&text, cfg, &mut sub_guard, tracker, event_tx, metrics).await {
                    Ok(FrameControl::Continue) => {}
                    Ok(FrameControl::SendPong) => {
                        if let Err(err) = ws.send(Message::Text(r#"{"type":"pong"}"#.into())).await {
                            return lost(format!("app pong send failed: {err}"), ready_at);
                        }
                    }
                    Ok(FrameControl::StreamLost(reason)) => {
                        close_quietly(&mut ws).await;
                        return lost(reason, ready_at);
                    }
                    Ok(FrameControl::ReceiverClosed) => {
                        close_quietly(&mut ws).await;
                        return ConnectionEnd::Shutdown;
                    }
                    Err(err) => {
                        close_quietly(&mut ws).await;
                        return lost(format!("private frame parse error: {err}"), ready_at);
                    }
                }
                if ready_at.is_none() && sub_guard.all_confirmed() {
                    ready_at = Some(Instant::now());
                    if !emit(
                        event_tx,
                        LighterPrivateWsEvent::Connected {
                            domain: cfg.domain,
                            connection_epoch: epoch,
                        },
                    )
                    .await
                    {
                        close_quietly(&mut ws).await;
                        return ConnectionEnd::Shutdown;
                    }
                }
            }
        }
    }
}

enum FrameControl {
    Continue,
    SendPong,
    StreamLost(String),
    ReceiverClosed,
}

/// `market_id` of a normalized `account_market/{market_id}/{account_index}` channel.
fn account_market_id(normalized_channel: &str) -> Option<i64> {
    normalized_channel
        .strip_prefix("account_market/")?
        .split('/')
        .next()?
        .parse()
        .ok()
}

fn ensure_fills_account(fills: &[LighterWsFill], expected_account_index: i64) -> Result<()> {
    for fill in fills {
        if fill.ask_account_id.is_some() || fill.bid_account_id.is_some() {
            ensure!(
                fill.order_is_ask_for_account(expected_account_index)
                    .is_some()
                    || (fill.ask_account_id == Some(expected_account_index)
                        && fill.bid_account_id == Some(expected_account_index)),
                "Lighter trade {} does not belong to configured account {expected_account_index}",
                fill.trade_id
            );
        }
    }
    Ok(())
}

async fn handle_private_frame(
    raw: &str,
    cfg: &LighterPrivateWsConfig,
    sub_guard: &mut SubscriptionGuard,
    tracker: &mut LighterWatermarkTracker,
    event_tx: &mpsc::Sender<LighterPrivateWsEvent>,
    metrics: &LighterPrivateWsMetrics,
) -> Result<FrameControl> {
    let val: serde_json::Value =
        serde_json::from_str(raw).context("invalid JSON in Lighter private WS frame")?;
    let msg_type = val.get("type").and_then(|v| v.as_str()).unwrap_or("");

    if msg_type == "ping" {
        return Ok(FrameControl::SendPong);
    }
    if matches!(msg_type, "connected" | "pong" | "heartbeat") {
        return Ok(FrameControl::Continue);
    }

    // Never include raw frame contents in error messages (servers may echo auth payloads).
    let has_non_null_error = val.get("error").is_some_and(|v| !v.is_null());
    if msg_type == "error" || has_non_null_error {
        let code = val
            .get("code")
            .or_else(|| val.get("error").and_then(|e| e.get("code")))
            .and_then(|v| v.as_i64());
        return Ok(FrameControl::StreamLost(format!(
            "Lighter private WS server error (code={code:?})"
        )));
    }

    let Some(raw_channel) = val.get("channel").and_then(|v| v.as_str()) else {
        return Ok(FrameControl::Continue);
    };
    let normalized_channel = normalize_channel(raw_channel);

    let Some((kind, is_snapshot)) = ChannelKind::parse(msg_type, &normalized_channel) else {
        return Ok(FrameControl::Continue);
    };
    if !sub_guard.accepts_channel(&normalized_channel) {
        return Ok(FrameControl::Continue);
    }
    if is_snapshot {
        sub_guard.observe_ack(&normalized_channel);
    }

    // Validate account identity if present on envelope.
    if let Some(acct) = val.get("account").and_then(|v| v.as_i64()) {
        ensure!(
            acct == cfg.account_index,
            "Lighter private WS account mismatch: expected {}, got {acct}",
            cfg.account_index
        );
    }

    // The frame's own account `transaction_time`; never a stream-wide high-water mark.
    let tx_time = val
        .get("transaction_time")
        .and_then(|v| v.as_u64())
        .filter(|&t| t > 0);
    if let Err(err) = tracker.observe_transaction_time(&normalized_channel, tx_time, is_snapshot) {
        return Ok(FrameControl::StreamLost(err.to_string()));
    }

    let account = cfg.account_index;
    let mut events = Vec::with_capacity(3);
    match kind {
        ChannelKind::AllOrders | ChannelKind::Market => {
            let orders = parse_orders_field(val.get("orders"), account)?;
            if let Err(err) = tracker.observe_orders(&orders, is_snapshot) {
                return Ok(FrameControl::StreamLost(err.to_string()));
            }
            if !orders.is_empty() || is_snapshot {
                // `account_all_orders` has no envelope time; fall back to the orders' own.
                let orders_time = tx_time.or_else(|| {
                    orders
                        .iter()
                        .filter_map(|o| o.transaction_time.filter(|&t| t > 0))
                        .max()
                });
                metrics.orders_events.fetch_add(1, Ordering::Relaxed);
                events.push(LighterPrivateWsEvent::Orders {
                    domain: cfg.domain,
                    channel: normalized_channel.clone(),
                    is_snapshot,
                    orders,
                    transaction_time: orders_time,
                });
            }
        }
        ChannelKind::AllPositions | ChannelKind::AllTrades => {}
    }

    if matches!(kind, ChannelKind::Market | ChannelKind::AllTrades) {
        let raw_fills = parse_trades_field(val.get("trades"))?;
        ensure_fills_account(&raw_fills, account)?;
        let fills_time = tx_time.or_else(|| {
            raw_fills
                .iter()
                .filter_map(|f| f.transaction_time.filter(|&t| t > 0))
                .max()
        });
        let fills = match tracker.observe_fills(account, raw_fills, tx_time) {
            Ok(fills) => fills,
            Err(err) => return Ok(FrameControl::StreamLost(err.to_string())),
        };
        if !fills.is_empty() {
            metrics.fills_events.fetch_add(1, Ordering::Relaxed);
            events.push(LighterPrivateWsEvent::Fills {
                domain: cfg.domain,
                channel: normalized_channel.clone(),
                is_snapshot,
                fills,
                high_water_block_height: tracker.high_water_block_height(),
                transaction_time: fills_time,
            });
        }
    }

    match kind {
        ChannelKind::Market => {
            // Lighter sometimes sends `"position": null` between real updates; ignore null
            // so the caller never overwrites a known position with 0, and do not treat
            // it as position evidence.
            if let Some(pos_val) = val.get("position").filter(|v| !v.is_null()) {
                let positions = parse_positions_value(pos_val)?;
                let channel_market = account_market_id(&normalized_channel);
                for pos in &positions {
                    ensure!(
                        Some(pos.market_id) == channel_market,
                        "Lighter account_market position for market {} on channel {normalized_channel}",
                        pos.market_id
                    );
                    if let Some(t) = tx_time.or(pos.transaction_time) {
                        tracker.observe_market_position(account, pos.market_id, t);
                    }
                }
                if !positions.is_empty() {
                    metrics.positions_events.fetch_add(1, Ordering::Relaxed);
                    events.push(LighterPrivateWsEvent::Positions {
                        domain: cfg.domain,
                        channel: normalized_channel.clone(),
                        is_snapshot,
                        positions,
                        transaction_time: tx_time,
                    });
                }
            }
        }
        ChannelKind::AllPositions => {
            let positions = match val.get("positions") {
                Some(v) if !v.is_null() => parse_positions_value(v)?,
                _ => Vec::new(),
            };
            if is_snapshot {
                // A snapshot lists every open position, so it is evidence for all markets.
                if let Some(t) = tx_time {
                    tracker.observe_all_positions_snapshot(account, t);
                }
            }
            for pos in &positions {
                if let Some(t) = tx_time.or(pos.transaction_time) {
                    tracker.observe_market_position(account, pos.market_id, t);
                }
            }
            if !positions.is_empty() || is_snapshot {
                metrics.positions_events.fetch_add(1, Ordering::Relaxed);
                events.push(LighterPrivateWsEvent::Positions {
                    domain: cfg.domain,
                    channel: normalized_channel.clone(),
                    is_snapshot,
                    positions,
                    transaction_time: tx_time,
                });
            }
        }
        ChannelKind::AllOrders | ChannelKind::AllTrades => {}
    }

    for event in events {
        if !emit(event_tx, event).await {
            return Ok(FrameControl::ReceiverClosed);
        }
    }
    Ok(FrameControl::Continue)
}

fn validate_orders_account(orders: &[LighterWsOrder], expected_account_index: i64) -> Result<()> {
    for order in orders {
        if let Some(owner) = order.owner_account_index {
            ensure!(
                owner == expected_account_index,
                "Lighter order owner_account_index {owner} != configured {expected_account_index}"
            );
        }
    }
    Ok(())
}

/// Parse Lighter `orders` field supporting flat array (`[...]`), market-keyed map
/// (`{"0": [...], "15": [...]}`), or single object (`{...}`).
pub fn parse_orders_field(
    val: Option<&serde_json::Value>,
    expected_account_index: i64,
) -> Result<Vec<LighterWsOrder>> {
    let Some(v) = val.filter(|v| !v.is_null()) else {
        return Ok(Vec::new());
    };
    let mut orders = if v.is_array() {
        serde_json::from_value::<Vec<LighterWsOrder>>(v.clone())
            .context("invalid Lighter WS orders array")?
    } else if let Some(obj) = v.as_object() {
        if obj.contains_key("order_index") {
            vec![
                serde_json::from_value::<LighterWsOrder>(v.clone())
                    .context("invalid Lighter WS single order object")?,
            ]
        } else {
            let map: BTreeMap<String, Vec<LighterWsOrder>> =
                serde_json::from_value(v.clone()).context("invalid Lighter WS orders map")?;
            map.into_values().flatten().collect()
        }
    } else {
        bail!("unexpected Lighter WS orders payload shape");
    };
    for order in &mut orders {
        if order.order_id.is_empty() {
            order.order_id = order.order_index.to_string();
        }
    }
    validate_orders_account(&orders, expected_account_index)?;
    Ok(orders)
}

/// Parse Lighter `trades` (array, single object, or market-keyed map) into typed
/// [`LighterWsFill`] structs.
pub fn parse_trades_field(val: Option<&serde_json::Value>) -> Result<Vec<LighterWsFill>> {
    let Some(v) = val.filter(|v| !v.is_null()) else {
        return Ok(Vec::new());
    };
    if v.is_array() {
        serde_json::from_value::<Vec<LighterWsFill>>(v.clone())
            .context("invalid Lighter WS trades array")
    } else if v
        .as_object()
        .is_some_and(|obj| !obj.contains_key("trade_id"))
    {
        // `account_all_trades`: `{"{MARKET_INDEX}": [Trade]}`.
        let map: BTreeMap<String, Vec<LighterWsFill>> =
            serde_json::from_value(v.clone()).context("invalid Lighter WS trades map")?;
        Ok(map.into_values().flatten().collect())
    } else {
        Ok(vec![
            serde_json::from_value::<LighterWsFill>(v.clone())
                .context("invalid Lighter WS single trade object")?,
        ])
    }
}

/// Parse Lighter `position` / `positions` payload supporting single object, array,
/// or market-keyed map (`{"0": {...}, "15": {...}}`).
pub fn parse_positions_value(val: &serde_json::Value) -> Result<Vec<LighterWsPosition>> {
    if val.is_null() {
        return Ok(Vec::new());
    }
    if val.is_array() {
        let items: Vec<LighterWsPositionWire> =
            serde_json::from_value(val.clone()).context("invalid Lighter WS positions array")?;
        return items
            .into_iter()
            .map(LighterWsPositionWire::into_position)
            .collect();
    }
    if let Some(obj) = val.as_object() {
        if obj.contains_key("market_id") {
            let single: LighterWsPositionWire = serde_json::from_value(val.clone())
                .context("invalid Lighter WS single position")?;
            return Ok(vec![single.into_position()?]);
        }
        let map: BTreeMap<String, LighterWsPositionWire> =
            serde_json::from_value(val.clone()).context("invalid Lighter WS positions map")?;
        return map
            .into_values()
            .map(LighterWsPositionWire::into_position)
            .collect();
    }
    bail!("unexpected Lighter WS positions payload shape")
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::{SinkExt, StreamExt};
    use serde_json::{Value, json};
    use std::{future::Future, net::SocketAddr, sync::Arc};
    use tokio::{
        net::{TcpListener, TcpStream},
        task::JoinHandle,
    };
    use tokio_tungstenite::{WebSocketStream, accept_async, tungstenite::Message};

    struct TestPrivateServer {
        addr: SocketAddr,
        task: JoinHandle<()>,
    }

    impl TestPrivateServer {
        async fn start<F, Fut>(handler: F) -> Self
        where
            F: Fn(usize, WebSocketStream<TcpStream>) -> Fut + Send + Sync + 'static,
            Fut: Future<Output = ()> + Send + 'static,
        {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let handler = Arc::new(handler);
            let task = tokio::spawn(async move {
                let mut conn_idx = 0usize;
                while let Ok((stream, _)) = listener.accept().await {
                    let _ = stream.set_nodelay(true);
                    let idx = conn_idx;
                    conn_idx += 1;
                    let h = Arc::clone(&handler);
                    tokio::spawn(async move {
                        if let Ok(ws) = accept_async(stream).await {
                            h(idx, ws).await;
                        }
                    });
                }
            });
            Self { addr, task }
        }

        fn ws_url(&self) -> String {
            format!("ws://{}", self.addr)
        }
    }

    impl Drop for TestPrivateServer {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    async fn recv_json(ws: &mut WebSocketStream<TcpStream>) -> Option<Value> {
        while let Some(Ok(msg)) = ws.next().await {
            match msg {
                Message::Text(txt) => return serde_json::from_str(txt.as_str()).ok(),
                Message::Ping(p) => {
                    let _ = ws.send(Message::Pong(p)).await;
                }
                Message::Close(_) => return None,
                _ => {}
            }
        }
        None
    }

    fn synthetic_test_auth_token(expiry_secs: i64) -> String {
        format!("{expiry_secs}:42:0:synthetic_test_token")
    }

    #[tokio::test]
    async fn core_and_robinhood_auth_subscriptions_parse_orders_fills_positions_and_disconnect_fallback()
     {
        for domain in [LighterDomain::CoreMainnet, LighterDomain::RobinhoodMainnet] {
            let token_expiry = unix_now_secs() + 3600;
            let synthetic_token = synthetic_test_auth_token(token_expiry);
            let server = TestPrivateServer::start(move |_idx, mut ws| async move {
                let _ = ws
                    .send(Message::Text(r#"{"type":"connected"}"#.into()))
                    .await;

                // Expect 4 authenticated subscriptions (fills channel included by default).
                let mut subs = Vec::new();
                for _ in 0..4 {
                    let sub = recv_json(&mut ws).await.unwrap();
                    assert_eq!(sub["type"], "subscribe");
                    assert_eq!(sub["auth"], synthetic_test_auth_token(token_expiry));
                    subs.push(sub["channel"].as_str().unwrap().to_owned());
                }
                assert!(subs.contains(&"account_all_orders/42".to_owned()));
                assert!(subs.contains(&"account_all_positions/42".to_owned()));
                assert!(subs.contains(&"account_market/10/42".to_owned()));
                assert!(subs.contains(&"account_all_trades/42".to_owned()));

                // Respond with app ping to ensure pong handling works.
                let _ = ws.send(Message::Text(r#"{"type":"ping"}"#.into())).await;
                let pong = recv_json(&mut ws).await.unwrap();
                assert_eq!(pong["type"], "pong");

                // Subscribed acks (colons in channel name, matching live Lighter WS).
                let _ = ws
                    .send(Message::Text(
                        json!({
                            "type": "subscribed/account_all_orders",
                            "channel": "account_all_orders:42",
                            "transaction_time": 1000,
                            "orders": {
                                "10": [{
                                    "order_index": 5001,
                                    "client_order_index": 90001,
                                    "order_id": "5001",
                                    "market_index": 10,
                                    "owner_account_index": 42,
                                    "initial_base_amount": "1.50",
                                    "price": "200.50",
                                    "remaining_base_amount": "1.50",
                                    "is_ask": false,
                                    "status": "open",
                                    "nonce": 11,
                                    "api_key_index": 3
                                }]
                            }
                        })
                        .to_string()
                        .into(),
                    ))
                    .await;

                let _ = ws
                    .send(Message::Text(
                        json!({
                            "type": "subscribed/account_all_positions",
                            "channel": "account_all_positions:42",
                            "transaction_time": 1005,
                            "positions": {
                                "10": {
                                    "market_id": 10,
                                    "symbol": "AAPL",
                                    "sign": 1,
                                    "position": "2.25",
                                    "avg_entry_price": "199.00",
                                    "unrealized_pnl": "3.375"
                                }
                            }
                        })
                        .to_string()
                        .into(),
                    ))
                    .await;

                let _ = ws
                    .send(Message::Text(
                        json!({
                            "type": "subscribed/account_all_trades",
                            "channel": "account_all_trades:42",
                            "trades": {},
                            "total_volume": 0
                        })
                        .to_string()
                        .into(),
                    ))
                    .await;

                let _ = ws
                    .send(Message::Text(
                        json!({
                            "type": "subscribed/account_market",
                            "channel": "account_market:10:42",
                            "account": 42,
                            "orders": [],
                            "trades": [],
                            "position": null
                        })
                        .to_string()
                        .into(),
                    ))
                    .await;

                // Live fill update on account_market + duplicate trade_id that must be deduped.
                let trade = json!({
                    "trade_id": 777,
                    "market_id": 10,
                    "size": "0.50",
                    "price": "200.50",
                    "ask_id": 888,
                    "bid_id": 5001,
                    "ask_account_id": 99,
                    "bid_account_id": 42,
                    "is_maker_ask": true,
                    "block_height": 400,
                    "timestamp": 1795900001,
                    "maker_fee": 0,
                    "taker_fee": 280
                });
                let _ = ws
                    .send(Message::Text(
                        json!({
                            "type": "update/account_market",
                            "channel": "account_market:10:42",
                            "transaction_time": 1010,
                            "orders": [],
                            "trades": [trade.clone(), trade],
                            "position": {
                                "market_id": 10,
                                "symbol": "AAPL",
                                "sign": -1,
                                "position": "0.75"
                            }
                        })
                        .to_string()
                        .into(),
                    ))
                    .await;

                // Drop connection abruptly to test StreamLost + HTTP fallback hint.
                close_quietly(&mut ws).await;
            })
            .await;

            let auth = Arc::new(StaticLighterAuth::new(synthetic_token).unwrap());
            let mut cfg = LighterPrivateWsConfig::for_market(domain, 42, 10, auth)
                .unwrap()
                .with_endpoint_url(&server.ws_url())
                .unwrap();
            cfg.auto_reconnect = false;

            let (client, mut rx) = LighterPrivateWs::spawn(cfg).unwrap();

            let mut saw_connected = false;
            let mut saw_orders = false;
            let mut saw_fills = false;
            let mut saw_positions_snap = false;
            let mut saw_positions_delta = false;
            let mut saw_stream_lost = false;

            while let Some(ev) = rx.recv().await {
                match ev {
                    LighterPrivateWsEvent::Connected {
                        domain: d,
                        connection_epoch,
                    } => {
                        assert_eq!(d, domain);
                        assert_eq!(connection_epoch, 1);
                        assert!(!saw_connected, "unexpected duplicate Connected event");
                        // Readiness follows the four `subscribed/*` snapshots.
                        assert!(
                            saw_orders && saw_positions_snap,
                            "Connected before all acks"
                        );
                        assert!(!saw_fills, "Connected after the live update");
                        saw_connected = true;
                    }
                    LighterPrivateWsEvent::Orders {
                        domain: d,
                        is_snapshot: true,
                        orders,
                        transaction_time,
                        ..
                    } if d == domain && !orders.is_empty() => {
                        assert_eq!(orders[0].order_index, 5001);
                        assert_eq!(orders[0].client_order_index, 90001);
                        assert_eq!(transaction_time, Some(1000));
                        saw_orders = true;
                    }
                    LighterPrivateWsEvent::Orders { .. } => {}
                    LighterPrivateWsEvent::Fills {
                        is_snapshot: true, ..
                    } => {}
                    LighterPrivateWsEvent::Fills {
                        domain: d,
                        is_snapshot: false,
                        fills,
                        high_water_block_height,
                        transaction_time,
                        ..
                    } => {
                        assert_eq!(d, domain);
                        assert_eq!(fills.len(), 1, "duplicate trade_id 777 must be deduped");
                        assert_eq!(fills[0].trade_id, 777);
                        assert_eq!(fills[0].order_is_ask_for_account(42), Some(false));
                        assert_eq!(fills[0].fee_ppm_for_account(42), Some(280));
                        assert_eq!(high_water_block_height, Some(400));
                        assert_eq!(transaction_time, Some(1010));
                        saw_fills = true;
                    }
                    LighterPrivateWsEvent::Positions {
                        domain: d,
                        is_snapshot,
                        positions,
                        ..
                    } => {
                        assert_eq!(d, domain);
                        assert_eq!(positions.len(), 1);
                        if is_snapshot {
                            assert_eq!(positions[0].signed_position, Decimal::new(225, 2));
                            saw_positions_snap = true;
                        } else {
                            assert_eq!(positions[0].signed_position, Decimal::new(-75, 2));
                            saw_positions_delta = true;
                        }
                    }
                    LighterPrivateWsEvent::StreamLost {
                        domain: d,
                        connection_epoch,
                        fallback_hint,
                        ..
                    } => {
                        assert_eq!(d, domain);
                        assert_eq!(connection_epoch, 1);
                        assert_eq!(fallback_hint.domain, domain);
                        assert_eq!(fallback_hint.account_index, 42);
                        assert!(fallback_hint.requires_get_active_orders);
                        assert!(fallback_hint.requires_position_evidence);
                        assert!(fallback_hint.requires_trades_backfill);
                        assert!(fallback_hint.use_http_send_tx);
                        assert_eq!(
                            fallback_hint.trades_backfill_from_transaction_time,
                            Some(1010)
                        );
                        assert_eq!(fallback_hint.fill_watermarks, BTreeMap::from([(10, 1010)]));
                        assert_eq!(
                            fallback_hint.position_watermarks,
                            BTreeMap::from([(10, 1010)])
                        );
                        assert_eq!(fallback_hint.all_markets_position_watermark, Some(1005));
                        assert_eq!(fallback_hint.high_water_nonces, BTreeMap::from([(3, 11)]));
                        assert_eq!(fallback_hint.high_water_block_height, Some(400));
                        saw_stream_lost = true;
                        break;
                    }
                }
            }

            assert!(
                saw_connected
                    && saw_orders
                    && saw_fills
                    && saw_positions_snap
                    && saw_positions_delta
                    && saw_stream_lost
            );
            client.shutdown().await;
        }
    }

    #[tokio::test]
    async fn nonce_regression_and_foreign_account_fail_closed_with_stream_lost() {
        let mut tracker = LighterWatermarkTracker::default();
        let o1: LighterWsOrder = serde_json::from_value(json!({
            "order_index": 100,
            "client_order_index": 5,
            "market_index": 10,
            "initial_base_amount": "1",
            "price": "100",
            "remaining_base_amount": "1",
            "is_ask": false,
            "status": "open",
            "nonce": 20,
            "api_key_index": 3
        }))
        .unwrap();
        tracker.observe_orders(&[o1], false).unwrap();

        let o_regressed: LighterWsOrder = serde_json::from_value(json!({
            "order_index": 100,
            "client_order_index": 5,
            "market_index": 10,
            "initial_base_amount": "1",
            "price": "100",
            "remaining_base_amount": "1",
            "is_ask": false,
            "status": "open",
            "nonce": 19,
            "api_key_index": 3
        }))
        .unwrap();
        assert!(tracker.observe_orders(&[o_regressed], false).is_err());

        // Foreign account in order payload fails closed.
        let auth = Arc::new(StaticLighterAuth::new("tok").unwrap());
        let cfg = LighterPrivateWsConfig::new(LighterDomain::RobinhoodMainnet, 42, auth).unwrap();
        let mut sub_guard = SubscriptionGuard::new(&cfg.channels);
        let (tx, _rx) = mpsc::channel(8);
        let metrics = LighterPrivateWsMetrics::default();
        let foreign_frame = json!({
            "type": "subscribed/account_all_orders",
            "channel": "account_all_orders:42",
            "orders": {
                "10": [{
                    "order_index": 1,
                    "client_order_index": 2,
                    "market_index": 10,
                    "owner_account_index": 999,
                    "initial_base_amount": "1",
                    "price": "100",
                    "remaining_base_amount": "1",
                    "is_ask": false,
                    "status": "open"
                }]
            }
        })
        .to_string();
        assert!(
            handle_private_frame(
                &foreign_frame,
                &cfg,
                &mut sub_guard,
                &mut tracker,
                &tx,
                &metrics
            )
            .await
            .is_err()
        );
    }

    #[tokio::test]
    async fn server_error_or_missing_sub_ack_emits_stream_lost() {
        let server = TestPrivateServer::start(|_idx, mut ws| async move {
            let _sub = recv_json(&mut ws).await.unwrap();
            let _ = ws
                .send(Message::Text(r#"{"type":"error","code":401}"#.into()))
                .await;
        })
        .await;

        let auth = Arc::new(StaticLighterAuth::new("bad-token").unwrap());
        let mut cfg = LighterPrivateWsConfig::new(LighterDomain::CoreMainnet, 7, auth)
            .unwrap()
            .with_endpoint_url(&server.ws_url())
            .unwrap();
        cfg.auto_reconnect = false;

        let (client, mut rx) = LighterPrivateWs::spawn(cfg).unwrap();
        // No ack ever arrived, so readiness (`Connected`) is never signalled.
        match rx.recv().await.unwrap() {
            LighterPrivateWsEvent::StreamLost { reason, .. } => {
                assert!(reason.contains("401"), "unexpected reason: {reason}");
            }
            other => panic!("expected StreamLost, got {other:?}"),
        }
        client.shutdown().await;
    }

    fn test_cfg(account_index: i64) -> LighterPrivateWsConfig {
        let auth = Arc::new(StaticLighterAuth::new("tok").unwrap());
        LighterPrivateWsConfig::for_market(LighterDomain::CoreMainnet, account_index, 10, auth)
            .unwrap()
    }

    async fn feed(
        frame: Value,
        cfg: &LighterPrivateWsConfig,
        guard: &mut SubscriptionGuard,
        tracker: &mut LighterWatermarkTracker,
        tx: &mpsc::Sender<LighterPrivateWsEvent>,
    ) {
        let metrics = LighterPrivateWsMetrics::default();
        let ctl = handle_private_frame(&frame.to_string(), cfg, guard, tracker, tx, &metrics)
            .await
            .unwrap();
        assert!(matches!(ctl, FrameControl::Continue));
    }

    fn doc_order(order_index: i64, nonce: i64, api_key_index: i64, tx_time: u64) -> Value {
        json!({
            "order_index": order_index,
            "client_order_index": order_index + 1,
            "order_id": order_index.to_string(),
            "market_index": 10,
            "owner_account_index": 42,
            "initial_base_amount": "1",
            "price": "100",
            "remaining_base_amount": "1",
            "is_ask": false,
            "status": "open",
            "nonce": nonce,
            "api_key_index": api_key_index,
            "transaction_time": tx_time
        })
    }

    /// Review repro: order `transaction_time` 1000 and a position snapshot at 900 must
    /// not make the position cover a fill watermark of 1000.
    #[tokio::test]
    async fn position_watermark_ignores_order_and_trade_times_per_market() {
        let cfg = test_cfg(42);
        let mut guard = SubscriptionGuard::new(&cfg.channels);
        let mut tracker = LighterWatermarkTracker::default();
        let (tx, mut rx) = mpsc::channel(16);

        feed(
            json!({
                "type": "update/account_all_orders",
                "channel": "account_all_orders:42",
                "orders": {"10": [doc_order(1, 5, 0, 1000)]}
            }),
            &cfg,
            &mut guard,
            &mut tracker,
            &tx,
        )
        .await;
        feed(
            json!({
                "type": "subscribed/account_all_positions",
                "channel": "account_all_positions:42",
                "transaction_time": 900,
                "positions": {"10": {"market_id": 10, "symbol": "X", "sign": 1, "position": "1"}}
            }),
            &cfg,
            &mut guard,
            &mut tracker,
            &tx,
        )
        .await;
        assert!(
            !tracker.covers_fill_watermark(42, 10, 1000),
            "1000/900 repro"
        );
        assert!(tracker.covers_fill_watermark(42, 10, 900));
        assert!(tracker.covers_fill_watermark(42, 10, 0));
        assert!(!tracker.covers_fill_watermark(7, 10, 900), "other account");

        // A trade at 1200 on market 10 advances fills only, never positions.
        let trade = json!({
            "trade_id": 9, "market_id": 10, "size": "0.1", "price": "100",
            "ask_id": 1, "bid_id": 2, "ask_account_id": 42, "bid_account_id": 99,
            "is_maker_ask": true, "transaction_time": 1200
        });
        feed(
            json!({
                "type": "update/account_all_trades",
                "channel": "account_all_trades:42",
                "trades": {"10": [trade]}
            }),
            &cfg,
            &mut guard,
            &mut tracker,
            &tx,
        )
        .await;
        assert_eq!(tracker.fill_transaction_time(42, 10), Some(1200));
        assert!(!tracker.covers_fill_watermark(42, 10, 1000));

        // account_market with `"position": null` is not position evidence.
        feed(
            json!({
                "type": "update/account_market",
                "channel": "account_market:10:42",
                "account": 42,
                "transaction_time": 1300,
                "orders": [], "trades": [], "position": null
            }),
            &cfg,
            &mut guard,
            &mut tracker,
            &tx,
        )
        .await;
        assert!(!tracker.covers_fill_watermark(42, 10, 1200));

        // A position on market 10 at 1300 covers market 10 only.
        feed(
            json!({
                "type": "update/account_market",
                "channel": "account_market:10:42",
                "account": 42,
                "transaction_time": 1300,
                "orders": [], "trades": [],
                "position": {"market_id": 10, "symbol": "X", "sign": 1, "position": "1"}
            }),
            &cfg,
            &mut guard,
            &mut tracker,
            &tx,
        )
        .await;
        assert!(tracker.covers_fill_watermark(42, 10, 1200));
        assert!(
            !tracker.covers_fill_watermark(42, 11, 1200),
            "market 11 stays at 900"
        );
        assert!(tracker.covers_fill_watermark(42, 11, 900));

        // Events carry their own frame time, not a global high-water mark.
        drop(tx);
        let mut times = Vec::new();
        while let Some(ev) = rx.recv().await {
            match ev {
                LighterPrivateWsEvent::Orders {
                    transaction_time, ..
                } => times.push(("orders", transaction_time)),
                LighterPrivateWsEvent::Positions {
                    transaction_time, ..
                } => times.push(("positions", transaction_time)),
                LighterPrivateWsEvent::Fills {
                    transaction_time, ..
                } => times.push(("fills", transaction_time)),
                _ => {}
            }
        }
        assert_eq!(
            times,
            vec![
                ("orders", Some(1000)),
                ("positions", Some(900)),
                ("fills", Some(1200)),
                ("positions", Some(1300)),
            ]
        );
    }

    #[tokio::test]
    async fn account_market_position_for_another_market_fails_closed() {
        let cfg = test_cfg(42);
        let mut guard = SubscriptionGuard::new(&cfg.channels);
        let mut tracker = LighterWatermarkTracker::default();
        let (tx, _rx) = mpsc::channel(4);
        let metrics = LighterPrivateWsMetrics::default();
        let frame = json!({
            "type": "update/account_market",
            "channel": "account_market:10:42",
            "transaction_time": 2000,
            "position": {"market_id": 11, "symbol": "Y", "sign": 1, "position": "1"}
        })
        .to_string();
        assert!(
            handle_private_frame(&frame, &cfg, &mut guard, &mut tracker, &tx, &metrics)
                .await
                .is_err()
        );
        assert!(!tracker.covers_fill_watermark(42, 11, 1));
    }

    #[test]
    fn nonce_high_water_is_kept_per_api_key() {
        let mut tracker = LighterWatermarkTracker::default();
        let orders: Vec<LighterWsOrder> = [doc_order(1, 500, 2, 1), doc_order(2, 7, 3, 1)]
            .into_iter()
            .map(|v| serde_json::from_value(v).unwrap())
            .collect();
        tracker.observe_orders(&orders, false).unwrap();
        assert_eq!(tracker.high_water_nonce(2), Some(500));
        assert_eq!(tracker.high_water_nonce(3), Some(7));
        assert_eq!(tracker.high_water_nonce(4), None);
        let hint = tracker.fallback_hint(LighterDomain::CoreMainnet, 42);
        assert_eq!(hint.high_water_nonces, BTreeMap::from([(2, 500), (3, 7)]));
    }

    #[test]
    fn default_channels_include_fills_and_hint_requires_trades_backfill() {
        let auth = Arc::new(StaticLighterAuth::new("tok").unwrap());
        let cfg = LighterPrivateWsConfig::new(LighterDomain::RobinhoodMainnet, 42, auth).unwrap();
        assert!(
            cfg.channels
                .contains(&LighterPrivateChannel::AccountAllTrades { account_index: 42 })
        );
        assert_eq!(cfg.effective_stale_timeout(), Duration::from_secs(45));
        assert!(
            cfg.clone()
                .with_channels(vec![LighterPrivateChannel::AccountAllOrders {
                    account_index: 42
                }])
                .is_err(),
            "a channel set without fills must be refused"
        );
        let mut no_fills = cfg.clone();
        no_fills.channels = vec![LighterPrivateChannel::AccountAllPositions { account_index: 42 }];
        assert!(LighterPrivateWs::spawn(no_fills).is_err());

        let mut tracker = LighterWatermarkTracker::default();
        let hint = tracker.fallback_hint(LighterDomain::RobinhoodMainnet, 42);
        assert!(hint.requires_trades_backfill);
        assert_eq!(hint.trades_backfill_from_transaction_time, None);

        let fill = |id: i64, market: i64, t: u64| -> LighterWsFill {
            serde_json::from_value(json!({
                "trade_id": id, "market_id": market, "size": "1", "price": "1",
                "ask_id": 1, "bid_id": 2, "is_maker_ask": false, "transaction_time": t
            }))
            .unwrap()
        };
        tracker
            .observe_fills(42, vec![fill(1, 10, 1500), fill(2, 11, 1100)], None)
            .unwrap();
        let hint = tracker.fallback_hint(LighterDomain::RobinhoodMainnet, 42);
        assert_eq!(hint.trades_backfill_from_transaction_time, Some(1100));
        assert_eq!(
            hint.fill_watermarks,
            BTreeMap::from([(10, 1500), (11, 1100)])
        );
    }

    #[test]
    fn float_decimals_use_shortest_text_not_binary_expansion() {
        let order: LighterWsOrder = serde_json::from_value(json!({
            "order_index": 1, "market_index": 10,
            "initial_base_amount": 0.1, "price": 200.3, "remaining_base_amount": "0.1",
            "filled_base_amount": 0.7, "is_ask": false, "status": "open"
        }))
        .unwrap();
        assert_eq!(order.initial_base_amount, Decimal::new(1, 1));
        assert_eq!(order.price, Decimal::new(2003, 1));
        assert_eq!(order.filled_base_amount, Some(Decimal::new(7, 1)));
    }

    #[test]
    fn connection_age_is_capped_by_auth_token_lifetime() {
        let now = 1_795_900_000;
        let max = DEFAULT_MAX_CONNECTION_AGE;
        // 600 s token (trading.rs TTL): roll 60 s before expiry.
        let tok = format!("{}:42:3:abcdef", now + 600);
        assert_eq!(
            connection_age_for_token(&tok, now, max).unwrap(),
            Duration::from_secs(540)
        );
        // Documented maximum of 8 h caps even a longer claimed expiry.
        let long = format!("{}:42:3:abcdef", now + 30 * 3_600);
        assert_eq!(
            connection_age_for_token(&long, now, max).unwrap(),
            LIGHTER_AUTH_TOKEN_MAX_LIFETIME
        );
        // Configured age still applies when shorter.
        assert_eq!(
            connection_age_for_token(&tok, now, Duration::from_secs(30)).unwrap(),
            Duration::from_secs(30)
        );
        // Unparseable token: conservative fallback.
        assert_eq!(
            connection_age_for_token("opaque", now, max).unwrap(),
            LIGHTER_AUTH_TOKEN_FALLBACK_LIFETIME
        );
        // Expired or nearly expired token is refused.
        let expired = format!("{}:42:3:abcdef", now + 30);
        assert!(connection_age_for_token(&expired, now, max).is_err());
    }

    #[tokio::test]
    async fn expired_auth_token_is_refused_before_subscribing() {
        let subscribed = Arc::new(AtomicU64::new(0));
        let seen = Arc::clone(&subscribed);
        let server = TestPrivateServer::start(move |_idx, mut ws| {
            let seen = Arc::clone(&seen);
            async move {
                if recv_json(&mut ws).await.is_some() {
                    seen.fetch_add(1, Ordering::SeqCst);
                }
            }
        })
        .await;
        let token = format!("{}:42:0:deadbeef", unix_now_secs() + 10);
        let auth = Arc::new(StaticLighterAuth::new(token).unwrap());
        let mut cfg = LighterPrivateWsConfig::new(LighterDomain::CoreMainnet, 42, auth)
            .unwrap()
            .with_endpoint_url(&server.ws_url())
            .unwrap();
        cfg.auto_reconnect = false;
        let (client, mut rx) = LighterPrivateWs::spawn(cfg).unwrap();
        match rx.recv().await.unwrap() {
            LighterPrivateWsEvent::StreamLost { reason, .. } => {
                assert!(reason.contains("expires too soon"), "{reason}");
                assert!(!reason.contains("deadbeef"), "token must not leak");
            }
            other => panic!("expected StreamLost, got {other:?}"),
        }
        client.shutdown().await;
        assert_eq!(subscribed.load(Ordering::SeqCst), 0);
    }

    /// Server acks every subscription, then stops reading (so pings get no pong).
    async fn ack_then_go_silent(mut ws: WebSocketStream<TcpStream>, n: usize) {
        for _ in 0..n {
            let sub = recv_json(&mut ws).await.unwrap();
            let ch = sub["channel"].as_str().unwrap().replace('/', ":");
            let kind = ch.split(':').next().unwrap().to_owned();
            let _ = ws
                .send(Message::Text(
                    json!({"type": format!("subscribed/{kind}"), "channel": ch})
                        .to_string()
                        .into(),
                ))
                .await;
        }
        tokio::time::sleep(Duration::from_secs(30)).await;
        drop(ws);
    }

    #[tokio::test]
    async fn half_open_connection_is_lost_after_default_stale_timeout() {
        let server = TestPrivateServer::start(|_idx, ws| ack_then_go_silent(ws, 3)).await;
        let auth = Arc::new(StaticLighterAuth::new("opaque-test-token").unwrap());
        let mut cfg = LighterPrivateWsConfig::new(LighterDomain::CoreMainnet, 42, auth)
            .unwrap()
            .with_endpoint_url(&server.ws_url())
            .unwrap();
        cfg.auto_reconnect = false;
        cfg.ping_interval = Duration::from_millis(50);
        assert_eq!(cfg.stale_timeout, None);
        let (client, mut rx) = LighterPrivateWs::spawn(cfg).unwrap();
        let started = Instant::now();
        let lost = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let LighterPrivateWsEvent::StreamLost { reason, .. } = rx.recv().await.unwrap() {
                    return reason;
                }
            }
        })
        .await
        .expect("half-open stream must be detected");
        assert!(lost.contains("stale timeout"), "{lost}");
        assert!(started.elapsed() >= Duration::from_millis(150));
        client.shutdown().await;
    }

    struct FailingAuth(Arc<AtomicU64>);

    #[async_trait]
    impl LighterAuthProvider for FailingAuth {
        async fn create_auth_token(&self) -> Result<Zeroizing<String>> {
            self.0.fetch_add(1, Ordering::SeqCst);
            bail!("synthetic mint failure")
        }
    }

    #[tokio::test]
    async fn auth_failure_backs_off_and_shutdown_interrupts_the_wait() {
        let server = TestPrivateServer::start(|_idx, mut ws| async move {
            let _ = recv_json(&mut ws).await;
        })
        .await;
        let mints = Arc::new(AtomicU64::new(0));
        let mut cfg = LighterPrivateWsConfig::new(
            LighterDomain::CoreMainnet,
            42,
            Arc::new(FailingAuth(Arc::clone(&mints))),
        )
        .unwrap()
        .with_endpoint_url(&server.ws_url())
        .unwrap();
        cfg.reconnect_backoff = ReconnectBackoff::with_limits(
            Duration::from_secs(20),
            Duration::from_secs(40),
            Duration::from_secs(60),
        );
        let (client, mut rx) = LighterPrivateWs::spawn(cfg).unwrap();
        match rx.recv().await.unwrap() {
            LighterPrivateWsEvent::StreamLost { reason, .. } => {
                assert!(reason.contains("auth token mint failed"), "{reason}");
            }
            other => panic!("expected StreamLost, got {other:?}"),
        }
        // The worker now waits >= 10 s of backoff; shutdown must not wait for it.
        tokio::time::timeout(Duration::from_secs(2), client.shutdown())
            .await
            .expect("shutdown must interrupt the auth-failure backoff");
        assert_eq!(mints.load(Ordering::SeqCst), 1, "no immediate retry");
    }

    #[tokio::test]
    async fn dropped_event_receiver_stops_the_worker() {
        let server = TestPrivateServer::start(|_idx, ws| ack_then_go_silent(ws, 3)).await;
        let auth = Arc::new(StaticLighterAuth::new("opaque-test-token").unwrap());
        let cfg = LighterPrivateWsConfig::new(LighterDomain::CoreMainnet, 42, auth)
            .unwrap()
            .with_endpoint_url(&server.ws_url())
            .unwrap();
        let (mut client, mut rx) = LighterPrivateWs::spawn(cfg).unwrap();
        // Snapshot data events precede readiness.
        while !matches!(
            rx.recv().await.unwrap(),
            LighterPrivateWsEvent::Connected { .. }
        ) {}
        drop(rx);
        let worker = client.worker.take().unwrap();
        tokio::time::timeout(Duration::from_secs(2), worker)
            .await
            .expect("worker must stop once the event receiver is dropped")
            .unwrap();
    }

    /// Review repro: nonces are per API key, so a cancel of order 100 signed by key 4 with
    /// a lower nonce than key 3's earlier modify is not a regression.
    #[test]
    fn order_nonce_regression_is_checked_per_api_key_and_skipped_without_a_key() {
        let order = |nonce: i64, key: Option<i64>| -> LighterWsOrder {
            let mut v = doc_order(100, nonce, 0, 1);
            match key {
                Some(k) => v["api_key_index"] = json!(k),
                None => {
                    v.as_object_mut().unwrap().remove("api_key_index");
                }
            }
            serde_json::from_value(v).unwrap()
        };
        let mut tracker = LighterWatermarkTracker::default();
        tracker
            .observe_orders(&[order(900, Some(3))], false)
            .unwrap();
        tracker
            .observe_orders(&[order(15, Some(4))], false)
            .expect("another API key's lower nonce is not a regression");
        tracker
            .observe_orders(&[order(1, None)], false)
            .expect("an order without api_key_index is not compared");
        assert!(
            tracker
                .observe_orders(&[order(899, Some(3))], false)
                .is_err()
        );
        assert!(
            tracker
                .observe_orders(&[order(14, Some(4))], false)
                .is_err()
        );
        tracker.observe_orders(&[order(1, Some(3))], true).unwrap();
        assert_eq!(tracker.high_water_nonce(3), Some(900));
        assert_eq!(tracker.high_water_nonce(4), Some(15));
    }

    /// A fill without a usable `trade_id` cannot be deduplicated or journaled, so the
    /// stream fails closed instead of dropping it.
    #[tokio::test]
    async fn fill_with_non_positive_trade_id_loses_the_stream() {
        let cfg = test_cfg(42);
        let mut guard = SubscriptionGuard::new(&cfg.channels);
        let mut tracker = LighterWatermarkTracker::default();
        let (tx, mut rx) = mpsc::channel(4);
        let metrics = LighterPrivateWsMetrics::default();
        for bad_id in [0, -5] {
            let frame = json!({
                "type": "update/account_all_trades",
                "channel": "account_all_trades:42",
                "trades": {"10": [
                    {"trade_id": 7, "market_id": 10, "size": "1", "price": "1",
                     "ask_id": 1, "bid_id": 2, "ask_account_id": 42, "bid_account_id": 9,
                     "is_maker_ask": true, "transaction_time": 50},
                    {"trade_id": bad_id, "market_id": 10, "size": "1", "price": "1",
                     "ask_id": 1, "bid_id": 2, "ask_account_id": 42, "bid_account_id": 9,
                     "is_maker_ask": true, "transaction_time": 60}
                ]}
            })
            .to_string();
            match handle_private_frame(&frame, &cfg, &mut guard, &mut tracker, &tx, &metrics)
                .await
                .unwrap()
            {
                FrameControl::StreamLost(reason) => {
                    assert!(reason.contains("invalid trade_id"), "{reason}");
                }
                _ => panic!("expected StreamLost for trade_id {bad_id}"),
            }
        }
        // Nothing from the refused frames was emitted or recorded.
        assert!(rx.try_recv().is_err());
        assert_eq!(tracker.fill_transaction_time(42, 10), None);
        assert!(
            tracker.record_trade_id(7),
            "good fill in a refused frame is not consumed"
        );
    }

    /// Server that answers subscriptions as listed in `acks` (by channel kind), sends a live
    /// update, then holds the socket open.
    async fn ack_subset(
        mut ws: WebSocketStream<TcpStream>,
        n: usize,
        acks: &'static [&'static str],
    ) {
        let mut chans = Vec::new();
        for _ in 0..n {
            let sub = recv_json(&mut ws).await.unwrap();
            chans.push(sub["channel"].as_str().unwrap().replace('/', ":"));
        }
        // A live update before any ack must not make the stream ready.
        let _ = ws
            .send(Message::Text(
                json!({"type": "update/account_all_orders", "channel": "account_all_orders:42",
                       "orders": {"10": [doc_order(1, 5, 0, 1000)]}})
                .to_string()
                .into(),
            ))
            .await;
        for ch in &chans {
            let kind = ch.split(':').next().unwrap().to_owned();
            if acks.contains(&kind.as_str()) {
                let _ = ws
                    .send(Message::Text(
                        json!({"type": format!("subscribed/{kind}"), "channel": ch})
                            .to_string()
                            .into(),
                    ))
                    .await;
            }
        }
        while let Some(Ok(_)) = ws.next().await {}
    }

    #[tokio::test]
    async fn first_connection_signals_readiness_only_after_every_subscription_ack() {
        let server = TestPrivateServer::start(|_idx, ws| {
            ack_subset(
                ws,
                3,
                &[
                    "account_all_orders",
                    "account_all_trades",
                    "account_all_positions",
                ],
            )
        })
        .await;
        let auth = Arc::new(StaticLighterAuth::new("opaque-test-token").unwrap());
        let mut cfg = LighterPrivateWsConfig::new(LighterDomain::CoreMainnet, 42, auth)
            .unwrap()
            .with_endpoint_url(&server.ws_url())
            .unwrap();
        cfg.auto_reconnect = false;
        let (client, mut rx) = LighterPrivateWs::spawn(cfg).unwrap();
        let mut before = Vec::new();
        let epoch = loop {
            match tokio::time::timeout(Duration::from_secs(5), rx.recv())
                .await
                .unwrap()
                .unwrap()
            {
                LighterPrivateWsEvent::Connected {
                    connection_epoch, ..
                } => break connection_epoch,
                LighterPrivateWsEvent::StreamLost { reason, .. } => panic!("lost: {reason}"),
                other => before.push(other),
            }
        };
        assert_eq!(epoch, 1);
        // The live update and the orders/positions snapshots all preceded readiness.
        assert!(before.iter().any(|e| matches!(
            e,
            LighterPrivateWsEvent::Orders {
                is_snapshot: false,
                ..
            }
        )));
        assert!(before.iter().any(|e| matches!(
            e,
            LighterPrivateWsEvent::Positions {
                is_snapshot: true,
                ..
            }
        )));
        client.shutdown().await;
    }

    /// A channel that never acks must not block forever: the connection is lost after
    /// `subscription_timeout` without signalling readiness. Paused time, no wall clock.
    #[tokio::test(start_paused = true)]
    async fn missing_ack_never_signals_readiness_and_times_out() {
        let server = TestPrivateServer::start(|_idx, ws| {
            ack_subset(ws, 3, &["account_all_orders", "account_all_positions"])
        })
        .await;
        let auth = Arc::new(StaticLighterAuth::new("opaque-test-token").unwrap());
        let mut cfg = LighterPrivateWsConfig::new(LighterDomain::CoreMainnet, 42, auth)
            .unwrap()
            .with_endpoint_url(&server.ws_url())
            .unwrap();
        cfg.auto_reconnect = false;
        cfg.subscription_timeout = Duration::from_secs(15);
        cfg.ping_interval = Duration::from_secs(60);
        let (client, mut rx) = LighterPrivateWs::spawn(cfg).unwrap();
        loop {
            match rx.recv().await.unwrap() {
                LighterPrivateWsEvent::Connected { .. } => {
                    panic!("readiness signalled without the account_all_trades ack")
                }
                LighterPrivateWsEvent::StreamLost {
                    reason,
                    connection_epoch,
                    ..
                } => {
                    assert_eq!(connection_epoch, 1);
                    assert!(reason.contains("subscription ack timeout"), "{reason}");
                    break;
                }
                _ => {}
            }
        }
        client.shutdown().await;
    }

    /// Review repro (nit): with `biased` polling of the socket first, a peer that floods
    /// frames starved shutdown. Shutdown is now polled first.
    #[tokio::test]
    async fn shutdown_is_not_starved_by_a_frame_flood() {
        let server = TestPrivateServer::start(|_idx, mut ws| async move {
            for _ in 0..3 {
                let _ = recv_json(&mut ws).await;
            }
            loop {
                if ws
                    .send(Message::Text(r#"{"type":"heartbeat"}"#.into()))
                    .await
                    .is_err()
                {
                    break;
                }
            }
        })
        .await;
        let auth = Arc::new(StaticLighterAuth::new("opaque-test-token").unwrap());
        let mut cfg = LighterPrivateWsConfig::new(LighterDomain::CoreMainnet, 42, auth)
            .unwrap()
            .with_endpoint_url(&server.ws_url())
            .unwrap();
        cfg.auto_reconnect = false;
        let (client, _rx) = LighterPrivateWs::spawn(cfg).unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        tokio::time::timeout(Duration::from_secs(3), client.shutdown())
            .await
            .expect("shutdown starved by inbound frames");
    }

    /// A half-open peer that never answers the close handshake cannot stall shutdown
    /// beyond [`CLOSE_TIMEOUT`].
    #[tokio::test(start_paused = true)]
    async fn close_is_bounded_on_a_peer_that_never_answers() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let ws = accept_async(stream).await.unwrap();
            // Hold the socket without reading, so the close frame is never answered.
            tokio::time::sleep(Duration::from_secs(3_600)).await;
            drop(ws);
        });
        let (mut ws, _) = connect_async_with_config(format!("ws://{addr}"), None, true)
            .await
            .unwrap();
        let started = Instant::now();
        close_quietly(&mut ws).await;
        assert!(started.elapsed() <= CLOSE_TIMEOUT + Duration::from_millis(10));
        srv.abort();
    }
}
