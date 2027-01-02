//! Live exchange-backed [`VenuePort`] implementations for Arcus, Hyperliquid/TradeXYZ/Entropy,
//! and BULK behind a unified [`LiveVenuePort`] enum.

#[path = "venue_port_live_arcus.rs"]
mod arcus;
#[cfg(feature = "venue-bulk")]
#[path = "venue_port_live_bulk.rs"]
mod bulk;
#[path = "venue_port_live_classify.rs"]
mod classify;
#[path = "venue_port_live_dms.rs"]
mod dms;
#[path = "venue_port_live_hl.rs"]
mod hl;
#[cfg(feature = "venue-lighter")]
#[path = "venue_port_live_lighter.rs"]
mod lighter;
#[path = "venue_port_live_meta.rs"]
pub(crate) mod meta;
#[path = "venue_port_live_verification.rs"]
mod verification;

pub use arcus::ArcusLivePort;
#[cfg(feature = "venue-bulk")]
pub use bulk::BulkLivePort;
#[cfg(test)]
#[cfg(feature = "venue-bulk")]
pub(crate) use bulk::classify_bulk_order_receipt;
pub(crate) use classify::{
    classify_arcus_order_lookup, classify_hl_exec_status_for_tif, classify_hl_lookup_for_request,
    classify_hl_order_lookup, compute_arcus_order_vwap, is_arcus_order_open,
    parse_hl_market_position, terminal_arcus_order_fill,
};
#[cfg(test)]
pub(crate) use classify::{classify_hl_exec_status, classify_hl_order_lookup_with_fill_px_policy};
pub use hl::{
    HlLeverageCheckCanceled, HyperliquidLivePort, validate_hl_entry_leverage,
    validate_hl_entry_leverage_cancelable,
};
pub(crate) use hl::{validate_hl_live_growth_mode, validate_hl_multi_dex_collateral};
#[cfg(feature = "venue-lighter")]
pub use lighter::LighterLivePort;

use super::adapters::ShmBookPort;
use super::{
    VenueAccountState, VenueKind, VenueMarketSpec, VenueOrderReq, VenueOrderResult, VenuePort,
};
use crate::exchanges::hyperliquid::validate_hex;
use crate::strategy::basis_core::NormalizedLegBook;
use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use rust_decimal::{Decimal, RoundingStrategy};
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, path::Path, time::Instant};
pub(crate) use verification::fetch_book_paced_with_clock;
use verification::{SHARED_REST_BOOK_GUARD, TtlAccountCache, VerificationReads};

/// Only a confirmed rate limit short-circuits the other read-only requests
/// for the same snapshot. Preserve ordinary failures until all peers reply,
/// so a fast 500 cannot hide a sibling 429, even if a third read stalls.
async fn watch_quota<T>(read: impl Future<Output = Result<T>>) -> Result<Result<T>> {
    let result = read.await;
    if let Err(err) = &result {
        let category = super::verification_error(err);
        if super::looks_like_rate_limit(&category) {
            bail!("{category}");
        }
    }
    Ok(result)
}

#[tokio::test(start_paused = true)]
async fn account_quota_error_survives_other_failures_and_stalls() {
    use std::future::{pending, ready};
    let failure = || ready(Err::<(), _>(anyhow::anyhow!("HTTP 500")));
    let limited = || async {
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        Err::<(), _>(anyhow::anyhow!("HTTP 429 omit-private-details"))
    };
    let mixed = tokio::time::timeout(std::time::Duration::from_secs(1), async {
        tokio::try_join!(
            watch_quota(failure()),
            watch_quota(pending::<Result<()>>()),
            watch_quota(limited())
        )
    })
    .await
    .unwrap();
    let message = mixed.unwrap_err().to_string();
    assert!(super::looks_like_rate_limit(&message) && !message.contains("omit-private-details"));
    let (one, two) = tokio::try_join!(watch_quota(failure()), watch_quota(ready(Ok(2)))).unwrap();
    assert!(one.is_err());
    assert_eq!(two.unwrap(), 2);
}

/// Parse one or more `KEY=VALUE` `.env` files into a merged map without printing secret values.
pub fn load_env_files(paths: &[String]) -> Result<BTreeMap<String, String>> {
    let mut map = BTreeMap::new();
    for path in paths {
        let content = std::fs::read_to_string(Path::new(path))
            .with_context(|| format!("reading env file {path}"))?;
        for raw_line in content.lines() {
            let line = raw_line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let stripped = line.strip_prefix("export ").unwrap_or(line);
            if let Some((k, v)) = stripped.split_once('=') {
                let key = k.trim();
                let val = v.trim().trim_matches('"').trim_matches('\'');
                if !key.is_empty() {
                    map.insert(key.to_owned(), val.to_owned());
                }
            }
        }
    }
    Ok(map)
}

pub(crate) fn env_val<'a>(env: &'a BTreeMap<String, String>, keys: &[&str]) -> Option<&'a str> {
    for key in keys {
        if let Some(v) = env.get(*key).map(String::as_str)
            && !v.trim().is_empty()
        {
            return Some(v.trim());
        }
    }
    None
}

#[cfg(any(test, feature = "venue-bulk", feature = "venue-lighter"))]
pub(crate) use super::quantize_price_for_tick;

pub(crate) fn quantize_qty_for_step(qty: Decimal, step: Decimal) -> Decimal {
    if step <= Decimal::ZERO {
        return qty;
    }
    let Some(units) = qty
        .checked_div(step)
        .map(|v| v.round_dp_with_strategy(0, RoundingStrategy::ToZero))
    else {
        return Decimal::ZERO;
    };
    units
        .checked_mul(step)
        .map(|v| v.normalize())
        .unwrap_or(Decimal::ZERO)
}

/// Tighten static TOML sizing bounds to live exchange metadata without ever loosening stricter caps.
pub(crate) fn hydrate_spec_sizing(
    spec: &mut VenueMarketSpec,
    venue_step: Decimal,
    venue_min_order_size: Option<Decimal>,
) {
    if venue_step > Decimal::ZERO {
        spec.step_size = spec.step_size.max(venue_step);
    }
    if let Some(min_sz) = venue_min_order_size
        && min_sz > Decimal::ZERO
    {
        spec.min_order_size = spec.min_order_size.max(min_sz);
    }
    spec.min_order_size = spec.min_order_size.max(spec.step_size);
}

pub(crate) fn derive_hl_cloid(client_order_id: &str) -> String {
    if validate_hex(client_order_id, 16).is_ok() {
        return client_order_id.to_ascii_lowercase();
    }
    let digest = Sha256::digest(client_order_id.as_bytes());
    format!("0x{}", hex::encode(&digest[..16]))
}

/// Unified enum dispatching any live venue adapter behind [`VenuePort`].
pub enum LiveVenuePort {
    Arcus(ArcusLivePort),
    Hyperliquid(HyperliquidLivePort),
    #[cfg(feature = "venue-bulk")]
    Bulk(BulkLivePort),
    #[cfg(feature = "venue-lighter")]
    Lighter(Box<LighterLivePort>),
}

impl LiveVenuePort {
    pub fn has_signer(&self) -> bool {
        match self {
            Self::Arcus(p) => p.has_signer(),
            Self::Hyperliquid(p) => p.has_signer(),
            #[cfg(feature = "venue-bulk")]
            Self::Bulk(p) => p.has_signer(),
            #[cfg(feature = "venue-lighter")]
            Self::Lighter(p) => p.has_signer(),
        }
    }

    pub fn hl_user_abstraction(&self) -> Option<&str> {
        match self {
            Self::Hyperliquid(p) => p.user_abstraction(),
            Self::Arcus(_) => None,
            #[cfg(feature = "venue-bulk")]
            Self::Bulk(_) => None,
            #[cfg(feature = "venue-lighter")]
            Self::Lighter(_) => None,
        }
    }

    pub fn hl_account_address(&self) -> Option<&str> {
        match self {
            Self::Hyperliquid(p) => Some(p.account_address()),
            Self::Arcus(_) => None,
            #[cfg(feature = "venue-bulk")]
            Self::Bulk(_) => None,
            #[cfg(feature = "venue-lighter")]
            Self::Lighter(_) => None,
        }
    }

    pub fn hl_growth_mode(&self) -> Option<&str> {
        match self {
            Self::Hyperliquid(p) => p.growth_mode(),
            Self::Arcus(_) => None,
            #[cfg(feature = "venue-bulk")]
            Self::Bulk(_) => None,
            #[cfg(feature = "venue-lighter")]
            Self::Lighter(_) => None,
        }
    }
}

/// Validate Hyperliquid HIP-3 `growthMode` fee tier and multi-DEX `userAbstraction` collateral
/// isolation across a set of live ports (shared by all preflight and live canary entrypoints).
pub fn validate_live_ports_hl_safety(ports: &[(&VenueMarketSpec, &LiveVenuePort)]) -> Result<()> {
    let mut multi_dex_entries = Vec::with_capacity(ports.len());
    for &(spec, port) in ports {
        if matches!(
            spec.venue,
            VenueKind::Hyperliquid | VenueKind::TradeXyz | VenueKind::Entropy
        ) {
            validate_hl_live_growth_mode(&spec.tier, &spec.market, port.hl_growth_mode())?;
        }
        multi_dex_entries.push((
            spec.venue,
            port.hl_account_address(),
            port.hl_user_abstraction(),
        ));
    }
    validate_hl_multi_dex_collateral(&multi_dex_entries)
}

#[async_trait]
impl VenuePort for LiveVenuePort {
    fn requires_shutdown_journal(&self) -> bool {
        true
    }

    async fn shutdown_order_pool(&self) -> Result<Option<super::ShutdownOrderPool>> {
        match self {
            Self::Arcus(port) => port.shutdown_order_pool().await,
            Self::Hyperliquid(_) => Ok(None),
            #[cfg(feature = "venue-bulk")]
            Self::Bulk(_) => Ok(None),
            #[cfg(feature = "venue-lighter")]
            Self::Lighter(_) => Ok(None),
        }
    }

    fn recovery_scope(&self) -> Option<String> {
        Some(crate::runtime::pair_basis_locks::live_scope(self))
    }

    async fn recovery_lookup(
        &self,
        req: &VenueOrderReq,
        oid: Option<&str>,
        market_id: u32,
        intent_ns: aleph_domain::JournalNs,
    ) -> Result<super::RecoveryLookup> {
        match self {
            Self::Arcus(p) => p.lookup_recovery(req, oid, market_id, intent_ns).await,
            Self::Hyperliquid(p) => p.lookup_recovery(req, oid, market_id).await,
            #[cfg(feature = "venue-bulk")]
            Self::Bulk(p) => p.lookup_recovery(req, oid).await,
            #[cfg(feature = "venue-lighter")]
            Self::Lighter(_) => Ok(super::RecoveryLookup::Unsupported),
        }
    }

    async fn shutdown_lookup(
        &self,
        req: &VenueOrderReq,
        oid: Option<&str>,
        market_id: u32,
        intent_ns: aleph_domain::JournalNs,
    ) -> Result<super::RecoveryLookup> {
        match self {
            Self::Arcus(p) => {
                p.lookup_with_budget(req, oid, market_id, intent_ns, true)
                    .await
            }
            _ => self.recovery_lookup(req, oid, market_id, intent_ns).await,
        }
    }

    fn spec(&self) -> &VenueMarketSpec {
        match self {
            Self::Arcus(p) => p.spec(),
            Self::Hyperliquid(p) => p.spec(),
            #[cfg(feature = "venue-bulk")]
            Self::Bulk(p) => p.spec(),
            #[cfg(feature = "venue-lighter")]
            Self::Lighter(p) => p.spec(),
        }
    }

    fn authoritative_step_size(&self) -> Option<Decimal> {
        match self {
            Self::Arcus(p) => p.authoritative_step_size(),
            Self::Hyperliquid(p) => p.authoritative_step_size(),
            #[cfg(feature = "venue-bulk")]
            Self::Bulk(p) => p.authoritative_step_size(),
            #[cfg(feature = "venue-lighter")]
            Self::Lighter(p) => p.authoritative_step_size(),
        }
    }

    fn authoritative_min_order_size(&self) -> Option<Decimal> {
        match self {
            Self::Arcus(p) => p.authoritative_min_order_size(),
            Self::Hyperliquid(p) => p.authoritative_min_order_size(),
            #[cfg(feature = "venue-bulk")]
            Self::Bulk(p) => p.authoritative_min_order_size(),
            #[cfg(feature = "venue-lighter")]
            Self::Lighter(p) => p.authoritative_min_order_size(),
        }
    }

    async fn fetch_book(&self, now_ms: u64) -> Result<NormalizedLegBook> {
        match self {
            Self::Arcus(p) => p.fetch_book(now_ms).await,
            Self::Hyperliquid(p) => p.fetch_book(now_ms).await,
            #[cfg(feature = "venue-bulk")]
            Self::Bulk(p) => p.fetch_book(now_ms).await,
            #[cfg(feature = "venue-lighter")]
            Self::Lighter(p) => p.fetch_book(now_ms).await,
        }
    }

    async fn fetch_account(&self, now_ms: u64) -> Result<VenueAccountState> {
        match self {
            Self::Arcus(p) => p.fetch_account(now_ms).await,
            Self::Hyperliquid(p) => p.fetch_account(now_ms).await,
            #[cfg(feature = "venue-bulk")]
            Self::Bulk(p) => p.fetch_account(now_ms).await,
            #[cfg(feature = "venue-lighter")]
            Self::Lighter(p) => p.fetch_account(now_ms).await,
        }
    }

    async fn fetch_account_since(
        &self,
        now_ms: u64,
        min_fresh_at: Instant,
    ) -> Result<VenueAccountState> {
        match self {
            Self::Arcus(p) => p.fetch_account_since(now_ms, min_fresh_at).await,
            Self::Hyperliquid(p) => p.fetch_account_since(now_ms, min_fresh_at).await,
            #[cfg(feature = "venue-bulk")]
            Self::Bulk(p) => p.fetch_account_since(now_ms, min_fresh_at).await,
            #[cfg(feature = "venue-lighter")]
            Self::Lighter(p) => p.fetch_account_since(now_ms, min_fresh_at).await,
        }
    }

    async fn shutdown_position(&self, ms: u64, fence: Instant) -> Result<(u64, Decimal)> {
        match self {
            Self::Arcus(p) => p.shutdown_position(ms, fence).await,
            Self::Hyperliquid(p) => p.shutdown_position(ms, fence).await,
            #[cfg(feature = "venue-bulk")]
            Self::Bulk(p) => p.shutdown_position(ms, fence).await,
            #[cfg(feature = "venue-lighter")]
            Self::Lighter(p) => p.shutdown_position(ms, fence).await,
        }
    }

    async fn submit_with_journal(
        &self,
        req: &VenueOrderReq,
        before_send: &mut super::BeforeSend<'_>,
    ) -> Result<VenueOrderResult> {
        match self {
            Self::Arcus(p) => p.submit_with_journal(req, before_send).await,
            Self::Hyperliquid(p) => p.submit_with_journal(req, before_send).await,
            #[cfg(feature = "venue-bulk")]
            Self::Bulk(p) => p.submit_with_journal(req, before_send).await,
            #[cfg(feature = "venue-lighter")]
            Self::Lighter(p) => p.submit_with_journal(req, before_send).await,
        }
    }

    async fn submit_with_journal_urgent(
        &self,
        req: &VenueOrderReq,
        before_send: &mut super::BeforeSend<'_>,
    ) -> Result<VenueOrderResult> {
        match self {
            Self::Arcus(p) => p.submit_with_journal_urgent(req, before_send).await,
            Self::Hyperliquid(p) => p.submit_with_journal_urgent(req, before_send).await,
            #[cfg(feature = "venue-bulk")]
            Self::Bulk(p) => p.submit_with_journal_urgent(req, before_send).await,
            #[cfg(feature = "venue-lighter")]
            Self::Lighter(p) => p.submit_with_journal_urgent(req, before_send).await,
        }
    }

    async fn submit_order(&self, req: &VenueOrderReq) -> Result<VenueOrderResult> {
        match self {
            Self::Arcus(p) => p.submit_order(req).await,
            Self::Hyperliquid(p) => p.submit_order(req).await,
            #[cfg(feature = "venue-bulk")]
            Self::Bulk(p) => p.submit_order(req).await,
            #[cfg(feature = "venue-lighter")]
            Self::Lighter(p) => p.submit_order(req).await,
        }
    }

    async fn cancel_all(&self) -> Result<usize> {
        match self {
            Self::Arcus(p) => p.cancel_all().await,
            Self::Hyperliquid(p) => p.cancel_all().await,
            #[cfg(feature = "venue-bulk")]
            Self::Bulk(p) => p.cancel_all().await,
            #[cfg(feature = "venue-lighter")]
            Self::Lighter(p) => p.cancel_all().await,
        }
    }

    async fn cancel_all_since(&self, now_ms: u64, min_fresh_at: Instant) -> Result<usize> {
        match self {
            Self::Arcus(p) => p.cancel_all_since(now_ms, min_fresh_at).await,
            Self::Hyperliquid(p) => p.cancel_all_since(now_ms, min_fresh_at).await,
            #[cfg(feature = "venue-bulk")]
            Self::Bulk(p) => p.cancel_all_since(now_ms, min_fresh_at).await,
            #[cfg(feature = "venue-lighter")]
            Self::Lighter(p) => p.cancel_all_since(now_ms, min_fresh_at).await,
        }
    }

    async fn shutdown_open_orders_absent_since(
        &self,
        now_ms: u64,
        min_fresh_at: Instant,
    ) -> Result<usize> {
        match self {
            Self::Arcus(p) => {
                p.shutdown_open_orders_absent_since(now_ms, min_fresh_at)
                    .await
            }
            Self::Hyperliquid(p) => {
                p.shutdown_open_orders_absent_since(now_ms, min_fresh_at)
                    .await
            }
            #[cfg(feature = "venue-bulk")]
            Self::Bulk(p) => {
                p.shutdown_open_orders_absent_since(now_ms, min_fresh_at)
                    .await
            }
            #[cfg(feature = "venue-lighter")]
            Self::Lighter(p) => {
                p.shutdown_open_orders_absent_since(now_ms, min_fresh_at)
                    .await
            }
        }
    }

    fn shutdown_observed_position(
        &self,
        window: super::ShutdownObservationWindow,
    ) -> Option<Decimal> {
        match self {
            Self::Arcus(p) => p.shutdown_observed_position(window),
            _ => None,
        }
    }

    fn price_tick_at(&self, price: Decimal) -> Option<Decimal> {
        match self {
            Self::Arcus(p) => p.price_tick_at(price),
            Self::Hyperliquid(p) => p.price_tick_at(price),
            #[cfg(feature = "venue-bulk")]
            Self::Bulk(p) => p.price_tick_at(price),
            #[cfg(feature = "venue-lighter")]
            Self::Lighter(p) => p.price_tick_at(price),
        }
    }

    fn has_price_quantizer(&self) -> bool {
        match self {
            #[cfg(feature = "venue-bulk")]
            Self::Bulk(p) => p.has_price_quantizer(),
            #[cfg(feature = "venue-lighter")]
            Self::Lighter(p) => p.has_price_quantizer(),
            Self::Arcus(_) | Self::Hyperliquid(_) => true,
        }
    }
    fn quantize_limit_price(&self, price: Decimal, is_buy: bool) -> Option<Decimal> {
        match self {
            Self::Arcus(p) => p.quantize_limit_price(price, is_buy),
            Self::Hyperliquid(p) => p.quantize_limit_price(price, is_buy),
            #[cfg(feature = "venue-bulk")]
            Self::Bulk(p) => p.quantize_limit_price(price, is_buy),
            #[cfg(feature = "venue-lighter")]
            Self::Lighter(p) => p.quantize_limit_price(price, is_buy),
        }
    }

    fn has_fast_book_feed(&self) -> bool {
        match self {
            Self::Arcus(p) => p.has_fast_book_feed(),
            Self::Hyperliquid(p) => p.has_fast_book_feed(),
            #[cfg(feature = "venue-bulk")]
            Self::Bulk(p) => p.has_fast_book_feed(),
            #[cfg(feature = "venue-lighter")]
            Self::Lighter(p) => p.has_fast_book_feed(),
        }
    }

    fn try_read_fast_book(&self, now_ms: u64) -> Option<NormalizedLegBook> {
        match self {
            Self::Arcus(p) => p.try_read_fast_book(now_ms),
            Self::Hyperliquid(p) => p.try_read_fast_book(now_ms),
            #[cfg(feature = "venue-bulk")]
            Self::Bulk(p) => p.try_read_fast_book(now_ms),
            #[cfg(feature = "venue-lighter")]
            Self::Lighter(p) => p.try_read_fast_book(now_ms),
        }
    }

    fn has_fast_terminal_feed(&self) -> bool {
        match self {
            Self::Arcus(p) => p.has_fast_terminal_feed(),
            Self::Hyperliquid(p) => p.has_fast_terminal_feed(),
            #[cfg(feature = "venue-bulk")]
            Self::Bulk(p) => p.has_fast_terminal_feed(),
            #[cfg(feature = "venue-lighter")]
            Self::Lighter(p) => p.has_fast_terminal_feed(),
        }
    }

    fn observe_fenced_ioc(&self, query: &super::FencedIoc) -> Option<super::FencedObservation> {
        match self {
            Self::Arcus(port) => port.observe_fenced_ioc(query),
            _ => None,
        }
    }

    fn try_poll_order_terminal_fast(
        &self,
        client_order_id: &str,
        exchange_order_id: Option<&str>,
    ) -> Option<VenueOrderResult> {
        match self {
            Self::Arcus(p) => p.try_poll_order_terminal_fast(client_order_id, exchange_order_id),
            Self::Hyperliquid(p) => {
                p.try_poll_order_terminal_fast(client_order_id, exchange_order_id)
            }
            #[cfg(feature = "venue-bulk")]
            Self::Bulk(p) => p.try_poll_order_terminal_fast(client_order_id, exchange_order_id),
            #[cfg(feature = "venue-lighter")]
            Self::Lighter(p) => p.try_poll_order_terminal_fast(client_order_id, exchange_order_id),
        }
    }

    fn try_poll_passive_terminal_fast(
        &self,
        req: &VenueOrderReq,
        oid: Option<&str>,
    ) -> Option<VenueOrderResult> {
        match self {
            Self::Arcus(p) => p.try_poll_passive_terminal_fast(req, oid),
            Self::Hyperliquid(p) => p.try_poll_passive_terminal_fast(req, oid),
            #[cfg(feature = "venue-bulk")]
            Self::Bulk(p) => p.try_poll_passive_terminal_fast(req, oid),
            #[cfg(feature = "venue-lighter")]
            Self::Lighter(p) => p.try_poll_passive_terminal_fast(req, oid),
        }
    }

    async fn query_passive_terminal_urgent(
        &self,
        req: &VenueOrderReq,
        oid: Option<&str>,
    ) -> Result<Option<VenueOrderResult>> {
        match self {
            Self::Arcus(p) => p.query_passive_terminal_urgent(req, oid).await,
            Self::Hyperliquid(p) => p.query_passive_terminal_urgent(req, oid).await,
            #[cfg(feature = "venue-bulk")]
            Self::Bulk(p) => p.query_passive_terminal_urgent(req, oid).await,
            #[cfg(feature = "venue-lighter")]
            Self::Lighter(p) => p.query_passive_terminal_urgent(req, oid).await,
        }
    }

    async fn cancel_order(
        &self,
        client_order_id: &str,
        exchange_order_id: Option<&str>,
    ) -> Result<()> {
        match self {
            Self::Arcus(p) => p.cancel_order(client_order_id, exchange_order_id).await,
            Self::Hyperliquid(p) => p.cancel_order(client_order_id, exchange_order_id).await,
            #[cfg(feature = "venue-bulk")]
            Self::Bulk(p) => p.cancel_order(client_order_id, exchange_order_id).await,
            #[cfg(feature = "venue-lighter")]
            Self::Lighter(p) => p.cancel_order(client_order_id, exchange_order_id).await,
        }
    }

    async fn query_order_terminal(
        &self,
        client_order_id: &str,
        exchange_order_id: Option<&str>,
    ) -> Result<Option<VenueOrderResult>> {
        match self {
            Self::Arcus(p) => {
                p.query_order_terminal(client_order_id, exchange_order_id)
                    .await
            }
            Self::Hyperliquid(p) => {
                p.query_order_terminal(client_order_id, exchange_order_id)
                    .await
            }
            #[cfg(feature = "venue-bulk")]
            Self::Bulk(p) => {
                p.query_order_terminal(client_order_id, exchange_order_id)
                    .await
            }
            #[cfg(feature = "venue-lighter")]
            Self::Lighter(p) => {
                p.query_order_terminal(client_order_id, exchange_order_id)
                    .await
            }
        }
    }

    async fn query_order_terminal_urgent(
        &self,
        client_order_id: &str,
        exchange_order_id: Option<&str>,
    ) -> Result<Option<VenueOrderResult>> {
        match self {
            Self::Arcus(p) => {
                p.query_order_terminal_urgent(client_order_id, exchange_order_id)
                    .await
            }
            Self::Hyperliquid(p) => {
                p.query_order_terminal_urgent(client_order_id, exchange_order_id)
                    .await
            }
            #[cfg(feature = "venue-bulk")]
            Self::Bulk(p) => {
                p.query_order_terminal_urgent(client_order_id, exchange_order_id)
                    .await
            }
            #[cfg(feature = "venue-lighter")]
            Self::Lighter(p) => {
                p.query_order_terminal_urgent(client_order_id, exchange_order_id)
                    .await
            }
        }
    }

    async fn resolve_order_fill_vwap(
        &self,
        order_id: &str,
        filled_qty: Decimal,
    ) -> Option<Decimal> {
        match self {
            Self::Arcus(p) => p.resolve_order_fill_vwap(order_id, filled_qty).await,
            Self::Hyperliquid(p) => p.resolve_order_fill_vwap(order_id, filled_qty).await,
            #[cfg(feature = "venue-bulk")]
            Self::Bulk(p) => p.resolve_order_fill_vwap(order_id, filled_qty).await,
            #[cfg(feature = "venue-lighter")]
            Self::Lighter(p) => p.resolve_order_fill_vwap(order_id, filled_qty).await,
        }
    }

    fn supports_passive_dms(&self) -> bool {
        match self {
            Self::Arcus(p) => p.supports_passive_dms(),
            Self::Hyperliquid(p) => p.supports_passive_dms(),
            #[cfg(feature = "venue-bulk")]
            Self::Bulk(p) => p.supports_passive_dms(),
            #[cfg(feature = "venue-lighter")]
            Self::Lighter(p) => p.supports_passive_dms(),
        }
    }

    fn passive_dms_may_be_armed(&self) -> bool {
        match self {
            Self::Arcus(p) => p.passive_dms_may_be_armed(),
            Self::Hyperliquid(p) => p.passive_dms_may_be_armed(),
            #[cfg(feature = "venue-bulk")]
            Self::Bulk(p) => p.passive_dms_may_be_armed(),
            #[cfg(feature = "venue-lighter")]
            Self::Lighter(p) => p.passive_dms_may_be_armed(),
        }
    }

    async fn ensure_passive_dms_armed(&self, now_ms: u64) -> Result<()> {
        match self {
            Self::Arcus(p) => p.ensure_passive_dms_armed(now_ms).await,
            Self::Hyperliquid(p) => p.ensure_passive_dms_armed(now_ms).await,
            #[cfg(feature = "venue-bulk")]
            Self::Bulk(p) => p.ensure_passive_dms_armed(now_ms).await,
            #[cfg(feature = "venue-lighter")]
            Self::Lighter(p) => p.ensure_passive_dms_armed(now_ms).await,
        }
    }

    async fn disarm_passive_dms_after_clean_shutdown(
        &self,
        clean_flat_verified: bool,
    ) -> Result<()> {
        match self {
            Self::Arcus(p) => {
                p.disarm_passive_dms_after_clean_shutdown(clean_flat_verified)
                    .await
            }
            Self::Hyperliquid(p) => {
                p.disarm_passive_dms_after_clean_shutdown(clean_flat_verified)
                    .await
            }
            #[cfg(feature = "venue-bulk")]
            Self::Bulk(p) => {
                p.disarm_passive_dms_after_clean_shutdown(clean_flat_verified)
                    .await
            }
            #[cfg(feature = "venue-lighter")]
            Self::Lighter(p) => {
                p.disarm_passive_dms_after_clean_shutdown(clean_flat_verified)
                    .await
            }
        }
    }

    fn try_read_funding_sample(&self, now_ms: u64) -> Option<super::VenueLegFundingSample> {
        match self {
            Self::Arcus(p) => p.try_read_funding_sample(now_ms),
            Self::Hyperliquid(p) => p.try_read_funding_sample(now_ms),
            #[cfg(feature = "venue-bulk")]
            Self::Bulk(p) => p.try_read_funding_sample(now_ms),
            #[cfg(feature = "venue-lighter")]
            Self::Lighter(p) => p.try_read_funding_sample(now_ms),
        }
    }

    fn try_read_oracle_sample(
        &self,
        now_ms: u64,
    ) -> Option<crate::strategy::venue_guards::ReferenceOracleSample> {
        match self {
            Self::Arcus(p) => p.try_read_oracle_sample(now_ms),
            Self::Hyperliquid(p) => p.try_read_oracle_sample(now_ms),
            #[cfg(feature = "venue-bulk")]
            Self::Bulk(p) => p.try_read_oracle_sample(now_ms),
            #[cfg(feature = "venue-lighter")]
            Self::Lighter(p) => p.try_read_oracle_sample(now_ms),
        }
    }

    fn last_submit_ack_rtt_ms(&self) -> Option<u64> {
        match self {
            Self::Arcus(p) => p.last_submit_ack_rtt_ms(),
            Self::Hyperliquid(p) => p.last_submit_ack_rtt_ms(),
            #[cfg(feature = "venue-bulk")]
            Self::Bulk(p) => p.last_submit_ack_rtt_ms(),
            #[cfg(feature = "venue-lighter")]
            Self::Lighter(p) => p.last_submit_ack_rtt_ms(),
        }
    }
}

/// Construct the appropriate live [`LiveVenuePort`] for any supported [`VenueKind`].
pub async fn connect_live_port(
    spec: VenueMarketSpec,
    env: &BTreeMap<String, String>,
    shm: Option<ShmBookPort>,
    max_shm_age_ms: u64,
    require_signer: bool,
) -> Result<LiveVenuePort> {
    match spec.venue {
        VenueKind::Arcus => Ok(LiveVenuePort::Arcus(
            ArcusLivePort::connect(spec, env, shm, max_shm_age_ms, require_signer).await?,
        )),
        VenueKind::Hyperliquid | VenueKind::TradeXyz | VenueKind::Entropy => {
            Ok(LiveVenuePort::Hyperliquid(
                HyperliquidLivePort::connect(spec, env, shm, max_shm_age_ms, require_signer)
                    .await?,
            ))
        }
        #[cfg(feature = "venue-bulk")]
        VenueKind::Bulk => Ok(LiveVenuePort::Bulk(
            BulkLivePort::connect(spec, env, shm, max_shm_age_ms, require_signer).await?,
        )),
        #[cfg(not(feature = "venue-bulk"))]
        VenueKind::Bulk => bail!(
            "BULK live VenuePort support is disabled in this build (rebuild with --features venue-bulk)"
        ),
        #[cfg(feature = "venue-lighter")]
        VenueKind::Lighter => Ok(LiveVenuePort::Lighter(Box::new(
            LighterLivePort::connect(spec, env, shm, max_shm_age_ms, require_signer).await?,
        ))),
        #[cfg(not(feature = "venue-lighter"))]
        VenueKind::Lighter => bail!(
            "Lighter live VenuePort support is disabled in this build (rebuild with --features venue-lighter)"
        ),
        other => bail!("live VenuePort adapter not yet wired for venue {other}"),
    }
}

#[cfg(test)]
#[path = "venue_port_live_prelaunch_tests.rs"]
mod prelaunch_hardening_tests;
