//! Shared execution, risk, journaling and shutdown verification for cross-venue pairs.

#[path = "venue_port_adapters.rs"]
pub mod adapters;
#[path = "venue_port_backoff.rs"]
mod backoff;
#[path = "venue_port_live.rs"]
pub mod live;

#[cfg(test)]
#[path = "venue_port_tests.rs"]
mod tests;

pub(crate) use backoff::{
    looks_like_rate_limit, looks_like_transient_outage, outage_backoff_ms, quantize_price_for_tick,
    transient_error_backoff_ms,
};

use crate::strategy::basis_core::{BasisLegConstraints, NormalizedLegBook};
use crate::venues::{
    BatchQuotaSemantics, CapabilityAssetScope, ExecutionTopology, GroupedOrdersSemantics,
    ScheduledCancelSupport, VENUE_CAPABILITY_SNAPSHOT_VERSION, VenueExecutionCapability,
    audited_execution_capabilities, select_execution_topology,
};
use aleph_domain::VenueId;
use anyhow::{Result, bail, ensure};
use async_trait::async_trait;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use std::{fmt, time::Instant};

/// Exact local classification shared by the Arcus adapter and the durable journal.
pub(crate) const ARCUS_LINEAGE_CONFLICT: &str = "arcus_order_lineage_conflict";

/// Only a fixed category or validated numeric HTTP status may cross the private
/// account boundary. Exchange errors can contain credentials, account URLs or bodies.
pub(crate) fn verification_error(err: &anyhow::Error) -> String {
    let detail = format!("{err:#}");
    let http = err.downcast_ref::<reqwest::Error>();
    if let Some(status) = http.and_then(reqwest::Error::status) {
        if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
            return "account verification rate limited (HTTP 429)".into();
        }
        return format!("account verification HTTP {}", status.as_u16());
    }
    if looks_like_rate_limit(&detail) {
        return "account verification rate limited (HTTP 429)".into();
    }
    let status = detail.split("HTTP ").skip(1).find_map(|tail| {
        let code = tail.split(|c: char| !c.is_ascii_digit()).next()?;
        code.parse::<u16>()
            .ok()
            .filter(|n| code.len() == 3 && (400..600).contains(n))
    });
    if let Some(status) = status {
        return format!("account verification HTTP {status}");
    }
    let lower = detail.to_ascii_lowercase();
    if http.is_some_and(reqwest::Error::is_timeout)
        || lower.contains("timeout")
        || lower.contains("timed out")
    {
        "account verification timeout"
    } else if http.is_some_and(reqwest::Error::is_decode)
        || err.is::<serde_json::Error>()
        || lower.contains("json")
    {
        "account verification JSON decode failed"
    } else if http.is_some_and(|e| e.is_connect() || e.is_request() || e.is_body())
        || lower.contains("connection failed")
        || lower.contains("connection reset")
        || lower.contains("connection error")
        || lower.contains("http2 error")
        || lower.contains("broken pipe")
        || lower.contains("unexpected eof")
    {
        "account verification connection failed"
    } else if lower.contains("page reached its limit") {
        "account verification page reached its limit"
    } else {
        "account verification read failed"
    }
    .into()
}

/// Neutral role inside any two-leg cross-venue strategy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LegRole {
    Primary,
    Hedge,
}

impl LegRole {
    pub const fn other(self) -> Self {
        match self {
            Self::Primary => Self::Hedge,
            Self::Hedge => Self::Primary,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Primary => "primary",
            Self::Hedge => "hedge",
        }
    }
}

/// Canonical exchange/domain identifier independent of any single venue runner.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VenueKind {
    Hyperliquid,
    TradeXyz,
    Entropy,
    Arcus,
    Bulk,
    Lighter,
    LighterRobinhood,
    Extended,
    Binance,
}

impl VenueKind {
    pub fn parse(raw: &str) -> Result<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "hyperliquid" | "hl" | "hyperliquid:core" => Ok(Self::Hyperliquid),
            "trade_xyz" | "tradexyz" | "xyz" | "hyperliquid:xyz" => Ok(Self::TradeXyz),
            "entropy" | "io" | "hyperliquid:io" => Ok(Self::Entropy),
            "arcus" => Ok(Self::Arcus),
            "bulk" => Ok(Self::Bulk),
            "lighter" | "lighter_core" => Ok(Self::Lighter),
            "lighter_robinhood" | "lighter_rh" | "lighter:robinhood" => Ok(Self::LighterRobinhood),
            "extended" => Ok(Self::Extended),
            "binance" => Ok(Self::Binance),
            other => bail!("unsupported venue kind: {other}"),
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Hyperliquid => "hyperliquid",
            Self::TradeXyz => "trade_xyz",
            Self::Entropy => "entropy",
            Self::Arcus => "arcus",
            Self::Bulk => "bulk",
            Self::Lighter => "lighter",
            Self::LighterRobinhood => "lighter_robinhood",
            Self::Extended => "extended",
            Self::Binance => "binance",
        }
    }

    pub const fn liquidity_domain(self) -> &'static str {
        match self {
            Self::Hyperliquid => "hyperliquid:core",
            Self::TradeXyz => "hyperliquid:xyz",
            Self::Entropy => "hyperliquid:io",
            Self::Arcus => "arcus",
            Self::Bulk => "bulk",
            Self::Lighter => "lighter",
            Self::LighterRobinhood => "lighter:robinhood",
            Self::Extended => "extended",
            Self::Binance => "binance",
        }
    }

    pub const fn venue_id(self) -> VenueId {
        match self {
            Self::Hyperliquid => VenueId::HYPERLIQUID,
            Self::TradeXyz => VenueId::TRADE_XYZ,
            Self::Entropy => VenueId::ENTROPY,
            Self::Arcus => VenueId::ARCUS,
            Self::Bulk => VenueId::BULK,
            Self::Lighter => VenueId::LIGHTER_CORE,
            Self::LighterRobinhood => VenueId::LIGHTER_ROBINHOOD,
            Self::Extended => VenueId::EXTENDED,
            Self::Binance => VenueId::BINANCE,
        }
    }

    pub const fn default_shm_exchange_id(self) -> u8 {
        self.venue_id().0
    }

    pub const fn default_settlement_currency(self) -> &'static str {
        match self {
            Self::Arcus | Self::LighterRobinhood => "USDG",
            Self::Binance => "USDT",
            Self::Hyperliquid
            | Self::TradeXyz
            | Self::Entropy
            | Self::Bulk
            | Self::Lighter
            | Self::Extended => "USDC",
        }
    }

    pub const fn is_hyperliquid_family(self) -> bool {
        matches!(self, Self::Hyperliquid | Self::TradeXyz | Self::Entropy)
    }

    /// True ONLY for venues whose execution rules explicitly permit full-close `reduce_only`
    /// orders below `min_order_size` (down to `step_size`) in addition to `min_order_notional_usd`.
    pub const fn supports_reduce_only_sub_min_size_full_close(self) -> bool {
        matches!(self, Self::Arcus)
    }
}

impl fmt::Display for VenueKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Venue-neutral contract, fee, latency, and SHM routing specification for one leg.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VenueMarketSpec {
    pub venue: VenueKind,
    pub market: String,
    #[serde(default = "default_asset_class")]
    pub asset_class: String,
    #[serde(default = "default_tier")]
    pub tier: String,
    #[serde(default)]
    pub settlement_currency: Option<String>,
    pub maker_fee_bps: f64,
    pub taker_fee_bps: f64,
    #[serde(default)]
    pub maker_delay_ms: u64,
    #[serde(default)]
    pub taker_delay_ms: u64,
    #[serde(default = "default_step_size")]
    pub step_size: Decimal,
    #[serde(default = "default_min_order_size")]
    pub min_order_size: Decimal,
    #[serde(default = "default_min_order_notional_usd")]
    pub min_order_notional_usd: f64,
    #[serde(default)]
    pub shm_exchange_id: Option<u8>,
    #[serde(default)]
    pub shm_symbol_id: Option<usize>,
}

fn default_asset_class() -> String {
    "equity".to_owned()
}

fn default_tier() -> String {
    "default".to_owned()
}

fn default_step_size() -> Decimal {
    Decimal::new(1, 3)
}

fn default_min_order_size() -> Decimal {
    Decimal::new(1, 3)
}

fn default_min_order_notional_usd() -> f64 {
    10.0
}

impl VenueMarketSpec {
    pub fn settlement_currency(&self) -> String {
        self.settlement_currency
            .as_deref()
            .map(|s| s.trim().to_ascii_uppercase())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| self.venue.default_settlement_currency().to_owned())
    }

    pub fn validate(&self) -> Result<()> {
        ensure!(
            !self.market.trim().is_empty(),
            "venue {} market symbol must not be empty",
            self.venue
        );
        ensure!(
            matches!(self.asset_class.as_str(), "equity" | "crypto"),
            "venue {} asset_class must be 'equity' or 'crypto', got {}",
            self.venue,
            self.asset_class
        );
        ensure!(
            self.maker_fee_bps.is_finite()
                && self.taker_fee_bps.is_finite()
                && self.maker_fee_bps >= -10.0
                && self.taker_fee_bps >= 0.0,
            "venue {} fee rates must be finite (maker >= -10 bps, taker >= 0 bps)",
            self.venue
        );
        ensure!(
            self.step_size > Decimal::ZERO
                && self.min_order_size >= self.step_size
                && self.min_order_notional_usd.is_finite()
                && self.min_order_notional_usd >= 0.0,
            "venue {} lot or notional constraints are invalid",
            self.venue
        );
        Ok(())
    }

    /// Resolve audited capability from [`crate::venues`] when available, or build an explicit
    /// capability record from this market spec for per-asset/onboarded venues (HIP-3, BULK, etc.).
    pub fn to_execution_capability(&self) -> VenueExecutionCapability {
        if let Some(found) = audited_execution_capabilities().into_iter().find(|cap| {
            cap.venue_id == self.venue.as_str()
                && cap.tier == self.tier
                && cap.asset_scope.matches(&self.asset_class)
        }) {
            return found;
        }
        let maker_dec = Decimal::from_f64_retain(self.maker_fee_bps).unwrap_or(Decimal::ZERO);
        let taker_dec = Decimal::from_f64_retain(self.taker_fee_bps).unwrap_or(Decimal::ZERO);
        let scope = if self.asset_class == "crypto" {
            CapabilityAssetScope::Crypto
        } else {
            CapabilityAssetScope::Equity
        };
        let settlement_static = match self.settlement_currency().as_str() {
            "USDG" => "USDG",
            "USDT" => "USDT",
            "USD" => "USD",
            _ => "USDC",
        };
        VenueExecutionCapability {
            snapshot_version: VENUE_CAPABILITY_SNAPSHOT_VERSION,
            venue_id: self.venue.as_str(),
            liquidity_domain: self.venue.liquidity_domain(),
            settlement_currency: settlement_static,
            tier: "configured",
            asset_scope: scope,
            maker_post_only_delay_ms: self.maker_delay_ms,
            non_post_only_limit_delay_ms: self.taker_delay_ms,
            cancel_delay_ms: self.maker_delay_ms,
            modify_delay_ms: self.maker_delay_ms,
            taker_delay_ms: self.taker_delay_ms,
            maker_fee_bps: maker_dec,
            taker_fee_bps: taker_dec,
            batch_quota_semantics: BatchQuotaSemantics::RateLimitedApi,
            grouped_orders_semantics: GroupedOrdersSemantics::Unsupported,
            scheduled_cancel_support: ScheduledCancelSupport::Unsupported,
            max_creates_per_min: None,
            max_cancels_per_min: None,
            max_rest_requests_per_min: None,
            soft_entry_cap_per_min: None,
            rate_limit_cooldown_ms: None,
            ip_bucket_capacity: None,
            ip_bucket_refill_per_sec: None,
            primary_source: "configured_market_spec",
        }
    }
}

/// Pair-level structural capability, fee, and topology audit for any two venues.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PairCapabilityAudit {
    pub primary_venue: VenueKind,
    pub hedge_venue: VenueKind,
    pub primary_settlement: String,
    pub hedge_settlement: String,
    pub same_settlement_currency: bool,
    pub requires_cross_stablecoin_peg: bool,
    pub recommended_topology: ExecutionTopology,
    pub recommended_first_leg: LegRole,
    pub roundtrip_taker_fee_bps: f64,
    pub roundtrip_maker_primary_fee_bps: f64,
    pub roundtrip_maker_hedge_fee_bps: f64,
    pub has_speed_bump_asymmetry: bool,
}

/// Audit any `(primary, hedge)` venue pair using canonical latency, domain, and settlement rules.
pub fn audit_pair_capabilities(
    primary: &VenueMarketSpec,
    hedge: &VenueMarketSpec,
    dual_taker_required: bool,
) -> Result<PairCapabilityAudit> {
    primary.validate()?;
    hedge.validate()?;
    ensure!(
        primary.venue.liquidity_domain() != hedge.venue.liquidity_domain(),
        "primary and hedge cannot share liquidity domain {}",
        primary.venue.liquidity_domain()
    );

    let primary_settlement = primary.settlement_currency();
    let hedge_settlement = hedge.settlement_currency();
    let same_settlement_currency = primary_settlement == hedge_settlement;

    let mut p_cap = primary.to_execution_capability();
    let mut h_cap = hedge.to_execution_capability();
    // Preserve explicit per-market fees/delays configured by the operator.
    p_cap.taker_delay_ms = primary.taker_delay_ms;
    p_cap.maker_post_only_delay_ms = primary.maker_delay_ms;
    p_cap.maker_fee_bps = Decimal::from_f64_retain(primary.maker_fee_bps).unwrap_or(Decimal::ZERO);
    p_cap.taker_fee_bps = Decimal::from_f64_retain(primary.taker_fee_bps).unwrap_or(Decimal::ZERO);
    h_cap.taker_delay_ms = hedge.taker_delay_ms;
    h_cap.maker_post_only_delay_ms = hedge.maker_delay_ms;
    h_cap.maker_fee_bps = Decimal::from_f64_retain(hedge.maker_fee_bps).unwrap_or(Decimal::ZERO);
    h_cap.taker_fee_bps = Decimal::from_f64_retain(hedge.taker_fee_bps).unwrap_or(Decimal::ZERO);

    // Compute latency/fee topology via canonical venues.rs selector. Cross-stablecoin pairs are
    // flagged explicitly via `requires_cross_stablecoin_peg` so the runtime enforces peg/FX gates.
    let mut p_for_topology = p_cap.clone();
    let mut h_for_topology = h_cap.clone();
    if !same_settlement_currency {
        p_for_topology.settlement_currency = "USD_NORMALIZED";
        h_for_topology.settlement_currency = "USD_NORMALIZED";
    }
    let recommended_topology =
        select_execution_topology(&p_for_topology, &h_for_topology, dual_taker_required)?;

    let recommended_first_leg = match recommended_topology {
        ExecutionTopology::MakerFirst { maker_leg: 0, .. }
        | ExecutionTopology::SlowLegFirst { first_leg: 0, .. }
        | ExecutionTopology::ConcurrentProtectedIoc => LegRole::Primary,
        ExecutionTopology::MakerFirst { .. } | ExecutionTopology::SlowLegFirst { .. } => {
            LegRole::Hedge
        }
    };

    let roundtrip_taker_fee_bps = 2.0 * (primary.taker_fee_bps + hedge.taker_fee_bps);
    let roundtrip_maker_primary_fee_bps =
        primary.maker_fee_bps + primary.taker_fee_bps + 2.0 * hedge.taker_fee_bps;
    let roundtrip_maker_hedge_fee_bps =
        hedge.maker_fee_bps + hedge.taker_fee_bps + 2.0 * primary.taker_fee_bps;
    let has_speed_bump_asymmetry = primary.taker_delay_ms != hedge.taker_delay_ms;

    Ok(PairCapabilityAudit {
        primary_venue: primary.venue,
        hedge_venue: hedge.venue,
        primary_settlement,
        hedge_settlement,
        same_settlement_currency,
        requires_cross_stablecoin_peg: !same_settlement_currency,
        recommended_topology,
        recommended_first_leg,
        roundtrip_taker_fee_bps,
        roundtrip_maker_primary_fee_bps,
        roundtrip_maker_hedge_fee_bps,
        has_speed_bump_asymmetry,
    })
}

/// Convert two neutral [`VenueMarketSpec`] records into [`BasisLegConstraints`].
pub fn pair_leg_constraints(
    primary: &VenueMarketSpec,
    hedge: &VenueMarketSpec,
) -> Result<BasisLegConstraints> {
    let constraints = BasisLegConstraints {
        primary_step_size: primary.step_size,
        primary_min_order_size: primary.min_order_size,
        primary_min_order_notional_usd: primary.min_order_notional_usd,
        primary_full_close_min_size_exempt: primary
            .venue
            .supports_reduce_only_sub_min_size_full_close(),
        hedge_step_size: hedge.step_size,
        hedge_min_order_size: hedge.min_order_size,
        hedge_min_order_notional_usd: hedge.min_order_notional_usd,
        hedge_full_close_min_size_exempt: hedge
            .venue
            .supports_reduce_only_sub_min_size_full_close(),
    };
    constraints.validate()?;
    Ok(constraints)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OrderTimeInForce {
    Ioc,
    PostOnly,
    Gtc,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VenueOrderReq {
    pub client_order_id: String,
    pub is_buy: bool,
    pub qty: Decimal,
    pub limit_price: Decimal,
    pub tif: OrderTimeInForce,
    pub reduce_only: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VenueOrderStatus {
    Filled,
    PartialFill,
    Resting,
    Rejected,
    UncertainTimeout,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VenueOrderResult {
    pub client_order_id: String,
    pub exchange_order_id: Option<String>,
    pub status: VenueOrderStatus,
    pub filled_qty: Decimal,
    pub avg_fill_price: Option<Decimal>,
    pub reason: Option<String>,
}

#[path = "venue_port_evidence.rs"]
mod evidence;
pub use evidence::{
    FencedIoc, FencedObservation, RecoveryLookup, ShutdownObservationWindow, ShutdownOrderPool,
    VenueAccountState,
};

/// Called synchronously after local validation, before a venue may transmit.
/// The arguments are the final quantized order and the numeric market ID, if available.
pub type BeforeSend<'a> = dyn FnMut(&VenueOrderReq, Option<u32>) -> Result<()> + Send + 'a;

/// Exchange-agnostic async execution & market-data port.
#[async_trait]
pub trait VenuePort: Send + Sync {
    fn spec(&self) -> &VenueMarketSpec;

    /// Authoritative live exchange contract quantity step size (e.g., Arcus `market.stepSize`
    /// `0.0000001` or Hyperliquid `10^-szDecimals`). Returning `Some(step)` prevents a coarser
    /// shared TOML default (`0.001`) from stranding finer exchange partial fills during live
    /// full-closes, graceful shutdown, or `--portfolio-flatten-once`.
    fn authoritative_step_size(&self) -> Option<Decimal> {
        None
    }

    /// Authoritative live exchange contract minimum order size (e.g., Arcus `market.minOrderSize`
    /// or Hyperliquid `10^-szDecimals`). Paired with [`Self::authoritative_step_size`] so coarse
    /// shared TOML defaults (`0.001`) never block closing finer exchange partial fills on venues
    /// without sub-`min_order_size` full-close exemptions (e.g. `io:SNDK` `1e-4`).
    fn authoritative_min_order_size(&self) -> Option<Decimal> {
        None
    }

    async fn fetch_book(&self, now_ms: u64) -> Result<NormalizedLegBook>;
    async fn fetch_account(&self, now_ms: u64) -> Result<VenueAccountState>;

    /// Live ports require a durable record of in-flight submissions.
    fn requires_shutdown_journal(&self) -> bool {
        false
    }

    /// Live Arcus ports must return fresh, identity-checked pool data or fail.
    async fn shutdown_order_pool(&self) -> Result<Option<ShutdownOrderPool>> {
        Ok(None)
    }

    /// Share one fence per round, advancing after every write. Cached ports
    /// must override this and exclude all requests started before the fence.
    async fn fetch_account_since(
        &self,
        now_ms: u64,
        min_fresh_at: Instant,
    ) -> Result<VenueAccountState> {
        ensure!(Instant::now() >= min_fresh_at, "future account fence");
        self.fetch_account(now_ms).await
    }

    /// Fresh (observation ms, quantity) for a lost receipt. Never usable as collateral.
    async fn shutdown_position(&self, ms: u64, fence: Instant) -> Result<(u64, Decimal)> {
        let a = self.fetch_account_since(ms, fence).await?;
        ensure!(
            a.is_authoritative && a.open_orders_count == 0,
            "unsafe inventory"
        );
        Ok((a.observed_at_ms, a.position_qty))
    }

    async fn submit_order(&self, req: &VenueOrderReq) -> Result<VenueOrderResult>;

    async fn submit_with_journal(
        &self,
        req: &VenueOrderReq,
        before_send: &mut BeforeSend<'_>,
    ) -> Result<VenueOrderResult> {
        before_send(req, None)?;
        self.submit_order(req).await
    }

    /// Skip blocking telemetry retries while a leg is unhedged or reductions remain.
    async fn submit_with_journal_urgent(
        &self,
        req: &VenueOrderReq,
        before_send: &mut BeforeSend<'_>,
    ) -> Result<VenueOrderResult> {
        self.submit_with_journal(req, before_send).await
    }

    fn recovery_scope(&self) -> Option<String> {
        None
    }

    async fn recovery_lookup(
        &self,
        _req: &VenueOrderReq,
        _oid: Option<&str>,
        _market_id: u32,
        _intent_ns: aleph_domain::JournalNs,
    ) -> Result<RecoveryLookup> {
        Ok(RecoveryLookup::Inconclusive)
    }

    /// Automatic stop. Paginated ports must cap requests at the reserved stop budget.
    async fn shutdown_lookup(
        &self,
        req: &VenueOrderReq,
        oid: Option<&str>,
        market_id: u32,
        intent_ns: aleph_domain::JournalNs,
    ) -> Result<RecoveryLookup> {
        self.recovery_lookup(req, oid, market_id, intent_ns).await
    }

    async fn cancel_all(&self) -> Result<usize>;

    /// Cancel only this market's orders. Ports sharing an account can use a single
    /// authoritative listing for the sweep. Verification must use a later fence.
    async fn cancel_all_since(&self, _now_ms: u64, _min_fresh_at: Instant) -> Result<usize> {
        self.cancel_all().await
    }

    /// Post-write verification on a fenced venue. Use only the ordinary sweep's
    /// bounded, authoritative order list. Never sign, cancel or fall back to a
    /// write. Only a proven empty market may yield Ok(0).
    async fn shutdown_open_orders_absent_since(
        &self,
        _now_ms: u64,
        _min_fresh_at: Instant,
    ) -> Result<usize> {
        anyhow::bail!("read-only shutdown order proof unavailable")
    }

    /// Inspect an omitted market using only two completed, exact-scope
    /// final-sweep reads. Never refresh, wait, authorize an order or certify
    /// shutdown. Require both listings to be empty for this market.
    fn shutdown_observed_position(&self, _window: ShutdownObservationWindow) -> Option<Decimal> {
        None
    }

    /// Exchange price tick at `price`, when known from live market metadata (used for strictly
    /// non-crossing inside-spread Post-Only pricing).
    fn price_tick_at(&self, _price: Decimal) -> Option<Decimal> {
        None
    }

    /// True when this port enforces a venue tick/price-grid quantizer so `quantize_limit_price`
    /// returning `None` indicates an unquantizable price (fail-closed) rather than missing metadata.
    fn has_price_quantizer(&self) -> bool {
        false
    }

    /// Conservatively quantize `price` onto this port's wire price grid (`<= price` for buys,
    /// `>= price` for sells). Returns `None` when the port has no known tick rule or quantization
    /// fails.
    fn quantize_limit_price(&self, price: Decimal, is_buy: bool) -> Option<Decimal> {
        let tick = self.price_tick_at(price)?;
        let q = quantize_price_for_tick(price, tick, is_buy);
        (q > Decimal::ZERO).then_some(q)
    }

    /// True when this port owns a local/SHM fast book feed (fail-closed in passive supervision).
    fn has_fast_book_feed(&self) -> bool {
        false
    }

    /// Non-blocking local/SHM book read at `now_ms` (`None` if missing or stale; zero HTTP).
    fn try_read_fast_book(&self, _now_ms: u64) -> Option<NormalizedLegBook> {
        None
    }

    /// Optional monotonic order-placement ACK RTT (ms), excluding post-placement receipt polling.
    fn last_submit_ack_rtt_ms(&self) -> Option<u64> {
        None
    }

    /// Zero-network opportunistic book read for non-target legs during confirmed residual rescue.
    fn try_read_local_book_nonblocking(&self, now_ms: u64) -> Option<NormalizedLegBook> {
        self.try_read_fast_book(now_ms)
    }

    /// Local snapshot only. No I/O, blocking, reconciliation or retry.
    fn observe_fenced_ioc(&self, _: &FencedIoc) -> Option<FencedObservation> {
        None
    }

    /// True when a healthy non-blocking private event stream backs [`Self::try_poll_order_terminal_fast`].
    fn has_fast_terminal_feed(&self) -> bool {
        false
    }

    /// Non-blocking check for a terminal order state already delivered via private WS/cache
    /// (zero HTTP calls). Returns `None` while still open or absent from local cache.
    fn try_poll_order_terminal_fast(
        &self,
        _client_order_id: &str,
        _exchange_order_id: Option<&str>,
    ) -> Option<VenueOrderResult> {
        None
    }

    /// Bind passive observations to the prepared lot count and side when supported.
    fn try_poll_passive_terminal_fast(
        &self,
        req: &VenueOrderReq,
        exchange_order_id: Option<&str>,
    ) -> Option<VenueOrderResult> {
        self.try_poll_order_terminal_fast(&req.client_order_id, exchange_order_id)
    }

    async fn query_passive_terminal_urgent(
        &self,
        req: &VenueOrderReq,
        exchange_order_id: Option<&str>,
    ) -> Result<Option<VenueOrderResult>> {
        self.query_order_terminal_urgent(&req.client_order_id, exchange_order_id)
            .await
    }

    /// Cancel a single resting order identified by client order ID (and optional exchange order ID).
    async fn cancel_order(
        &self,
        _client_order_id: &str,
        _exchange_order_id: Option<&str>,
    ) -> Result<()> {
        self.cancel_all().await.map(|_| ())
    }

    /// Query authoritative terminal state for a previously submitted order.
    /// Returns `Ok(None)` while the order is still open/resting or not yet visible as terminal.
    async fn query_order_terminal(
        &self,
        _client_order_id: &str,
        _exchange_order_id: Option<&str>,
    ) -> Result<Option<VenueOrderResult>> {
        Ok(None)
    }

    /// Urgent variant of [`Self::query_order_terminal`] used during active passive supervision
    /// where blocking on post-fill telemetry lookups would delay hedging or trigger redundant cancels.
    async fn query_order_terminal_urgent(
        &self,
        client_order_id: &str,
        exchange_order_id: Option<&str>,
    ) -> Result<Option<VenueOrderResult>> {
        self.query_order_terminal(client_order_id, exchange_order_id)
            .await
    }

    /// Optional post-hedge fill VWAP backfill for urgent orders whose synchronous telemetry lookup
    /// was deferred off the unhedged critical path.
    async fn resolve_order_fill_vwap(
        &self,
        _order_id: &str,
        _filled_qty: Decimal,
    ) -> Option<Decimal> {
        None
    }

    /// True when this live port supports exchange-side Dead Man's Switch protection for resting
    /// passive (`PostOnly`) orders.
    fn supports_passive_dms(&self) -> bool {
        false
    }

    /// Local lease check only. Unknown state must retain the disarm gate.
    fn passive_dms_may_be_armed(&self) -> bool {
        self.supports_passive_dms()
    }

    /// Arm or renew the account-level passive DMS lease before submitting a resting passive order.
    async fn ensure_passive_dms_armed(&self, _now_ms: u64) -> Result<()> {
        Ok(())
    }

    /// Disarm account-level passive DMS ONLY after verified clean flat shutdown.
    async fn disarm_passive_dms_after_clean_shutdown(
        &self,
        _clean_flat_verified: bool,
    ) -> Result<()> {
        Ok(())
    }

    /// Optional non-blocking single-venue funding snapshot (never performs network I/O).
    fn try_read_funding_sample(&self, _now_ms: u64) -> Option<VenueLegFundingSample> {
        None
    }

    /// Optional non-blocking reference/oracle sample with source & receipt clocks
    /// (never performs network I/O).
    fn try_read_oracle_sample(
        &self,
        _now_ms: u64,
    ) -> Option<crate::strategy::venue_guards::ReferenceOracleSample> {
        None
    }
}

/// Single-venue funding-rate and settlement-clock snapshot returned non-blockingly by [`VenuePort`].
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct VenueLegFundingSample {
    /// Signed funding rate per settlement period in bps (positive = longs pay shorts).
    pub rate_bps_per_period: f64,
    /// Settlement cadence in milliseconds (`> 0`, e.g., `3_600_000` for 1h or `28_800_000` for 8h).
    pub period_ms: u64,
    /// Next upcoming settlement timestamp in Unix milliseconds (`> 0`).
    pub next_settlement_ms: u64,
    /// Local wall receipt timestamp when this snapshot was observed (`<= now_ms`).
    pub sampled_at_ms: u64,
}
