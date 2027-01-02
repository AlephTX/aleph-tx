//! Non-blocking shared live funding-rate and reference-oracle cache for live [`VenuePort`]s.
//!
//! Guarantees zero network I/O and zero blocking inside synchronous `try_read_*` hot paths:
//! each `(venue_scope, base_url)` shares ONE deduplicated background refresher task that swaps an
//! immutable `Arc<BTreeMap<String, CachedLegMeta>>` snapshot. Hot-path readers only call
//! `StdMutex::try_lock()` to clone the tiny `Copy` entry for their market, failing closed to `None`
//! if unpopulated, contended, corrupted, or future-skewed beyond `MAX_CLOCK_RACE_CLAMP_MS`.

use super::super::VenueLegFundingSample;
use crate::exchanges::arcus::{ArcusInfo, Market as ArcusMarket};
use crate::exchanges::hyperliquid::{HlAssetContextMeta, HyperliquidInfo, PerpMarket as HlMarket};
use crate::strategy::venue_guards::ReferenceOracleSample;
use aleph_domain::{Clock, SystemClock};
#[cfg(feature = "venue-lighter")]
use anyhow::{Context, Result, ensure};
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;
#[cfg(feature = "venue-lighter")]
use serde::Deserialize;
use std::collections::{BTreeMap, HashSet};
use std::str::FromStr;
use std::sync::{Arc, Mutex as StdMutex, OnceLock};
use std::time::Duration;

pub(crate) const HOUR_MS: u64 = 3_600_000;
const META_POLL_INTERVAL: Duration = Duration::from_secs(15);
const TOP_OF_HOUR_POLL_LEAD_MS: u64 = 250;
const SETTLEMENT_ROLLOVER_GRACE_MS: u64 = 2_000;
const META_BACKOFF_BASE_MS: u64 = 15_000;
const META_BACKOFF_CAP_MS: u64 = 120_000;
const HL_META_POLL_WEIGHT: u32 = 20;
const HL_META_POLL_BUDGET_CAP: u32 = 900;
const MAX_CLOCK_RACE_CLAMP_MS: u64 = 1_000;
const MAX_ABS_FUNDING_BPS_PER_PERIOD: f64 = 500.0;
const EPOCH_MS_MIN: i64 = 1_000_000_000_000;
const EPOCH_MS_MAX: i64 = 10_000_000_000_000;
const EPOCH_US_MIN: i64 = 1_000_000_000_000_000;
const EPOCH_US_MAX: i64 = 10_000_000_000_000_000;

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct CachedLegMeta {
    pub(crate) funding: Option<VenueLegFundingSample>,
    pub(crate) oracle_px: Option<Decimal>,
    pub(crate) oracle_source_ms: u64,
    pub(crate) oracle_receipt_ms: u64,
}

#[derive(Clone)]
struct MetaSnapshot {
    observed_at_ms: u64,
    entries: Arc<BTreeMap<String, CachedLegMeta>>,
}

#[derive(Clone)]
pub(crate) struct VenueMetaStore {
    inner: Arc<StdMutex<MetaSnapshot>>,
}

impl VenueMetaStore {
    pub(crate) fn new() -> Self {
        Self {
            inner: Arc::new(StdMutex::new(MetaSnapshot {
                observed_at_ms: 0,
                entries: Arc::new(BTreeMap::new()),
            })),
        }
    }

    /// Replace snapshot only when `observed_at_ms` is strictly newer than the last stored update,
    /// preventing a 60s-cached startup `markets()` read from overwriting a fresher poller snapshot
    /// or re-stamping stale prices with a newer wall clock.
    pub(crate) fn replace_if_newer(
        &self,
        next: BTreeMap<String, CachedLegMeta>,
        observed_at_ms: u64,
    ) -> bool {
        if observed_at_ms == 0 {
            return false;
        }
        if let Ok(mut g) = self.inner.lock()
            && observed_at_ms > g.observed_at_ms
        {
            g.observed_at_ms = observed_at_ms;
            g.entries = Arc::new(next);
            return true;
        }
        false
    }

    pub(crate) fn try_read_raw(&self, market_key: &str) -> Option<CachedLegMeta> {
        let snap = self.inner.try_lock().ok().map(|g| Arc::clone(&g.entries))?;
        snap.get(market_key).copied()
    }

    pub(crate) fn try_read_funding(
        &self,
        market_key: &str,
        now_ms: u64,
    ) -> Option<VenueLegFundingSample> {
        if now_ms == 0 {
            return None;
        }
        let mut f = self.try_read_raw(market_key)?.funding?;
        f.sampled_at_ms = clamp_receipt_race(f.sampled_at_ms, now_ms)?;
        if !(f.rate_bps_per_period.is_finite()
            && f.rate_bps_per_period.abs() <= MAX_ABS_FUNDING_BPS_PER_PERIOD
            && f.period_ms > 0
            && f.next_settlement_ms > 0)
        {
            return None;
        }
        // Bridge the brief top-of-hour refresh window (<= 2s while the HH:00:00.250 poll completes)
        // by advancing `next_settlement_ms` by one period; fail closed to `None` beyond 2s.
        if f.next_settlement_ms < now_ms {
            let overdue_ms = now_ms.saturating_sub(f.next_settlement_ms);
            if overdue_ms > SETTLEMENT_ROLLOVER_GRACE_MS {
                return None;
            }
            f.next_settlement_ms = f.next_settlement_ms.checked_add(f.period_ms)?;
            if f.next_settlement_ms < now_ms {
                return None;
            }
        }
        Some(f)
    }

    pub(crate) fn try_read_oracle(
        &self,
        market_key: &str,
        source_id: &str,
        now_ms: u64,
    ) -> Option<ReferenceOracleSample> {
        if now_ms == 0 || source_id.trim().is_empty() {
            return None;
        }
        let raw = self.try_read_raw(market_key)?;
        let price = raw.oracle_px.filter(|&p| p > Decimal::ZERO)?;
        let receipt_ms = clamp_receipt_race(raw.oracle_receipt_ms, now_ms)?;
        let source_ms = if raw.oracle_source_ms == raw.oracle_receipt_ms {
            receipt_ms
        } else {
            raw.oracle_source_ms
        };
        if source_ms == 0 {
            return None;
        }
        Some(ReferenceOracleSample {
            source_id: source_id.to_owned(),
            price,
            source_ms,
            receipt_ms,
        })
    }
}

/// Handle held by each live [`VenuePort`] for O(1) non-blocking meta lookups.
#[derive(Clone)]
pub(crate) struct VenueMetaHandle {
    store: VenueMetaStore,
    market_key: String,
    oracle_source_id: String,
}

impl VenueMetaHandle {
    pub(crate) fn new(
        store: VenueMetaStore,
        market_key: impl Into<String>,
        oracle_source_id: impl Into<String>,
    ) -> Self {
        Self {
            store,
            market_key: market_key.into(),
            oracle_source_id: oracle_source_id.into(),
        }
    }

    #[cfg(test)]
    pub(crate) fn empty(market_key: &str, oracle_source_id: &str) -> Self {
        Self::new(VenueMetaStore::new(), market_key, oracle_source_id)
    }

    #[cfg(test)]
    pub(crate) fn store(&self) -> &VenueMetaStore {
        &self.store
    }

    pub(crate) fn try_read_funding(&self, now_ms: u64) -> Option<VenueLegFundingSample> {
        self.store.try_read_funding(&self.market_key, now_ms)
    }

    pub(crate) fn try_read_oracle(&self, now_ms: u64) -> Option<ReferenceOracleSample> {
        self.store
            .try_read_oracle(&self.market_key, &self.oracle_source_id, now_ms)
    }
}

/// Clamp tiny background-thread-vs-tick race (`receipt_ms` up to `1s` ahead of `now_ms`), while
/// failing closed to `None` on zero timestamps or genuine future clock jumps (`> 1s`).
fn clamp_receipt_race(receipt_ms: u64, now_ms: u64) -> Option<u64> {
    if receipt_ms == 0 || now_ms == 0 {
        return None;
    }
    if receipt_ms <= now_ms {
        Some(receipt_ms)
    } else if receipt_ms.saturating_sub(now_ms) <= MAX_CLOCK_RACE_CLAMP_MS {
        Some(now_ms)
    } else {
        None
    }
}

pub(crate) fn next_top_of_hour_ms(now_ms: u64) -> Option<u64> {
    if now_ms == 0 {
        return None;
    }
    (now_ms / HOUR_MS).checked_add(1)?.checked_mul(HOUR_MS)
}

/// Schedule the next background poll delay: honors exponential backoff on errors/429s, and when
/// healthy aligns wakes shortly after `HH:00:00.250` so hourly funding never drops across rollover.
pub(crate) fn next_poll_delay(now_ms: u64, backoff_ms: u64) -> Duration {
    if backoff_ms > 0 {
        return Duration::from_millis(backoff_ms);
    }
    let base_ms = META_POLL_INTERVAL.as_millis() as u64;
    if let Some(next_hour_ms) = next_top_of_hour_ms(now_ms) {
        let target_ms = next_hour_ms.saturating_add(TOP_OF_HOUR_POLL_LEAD_MS);
        let until_hour_ms = target_ms.saturating_sub(now_ms);
        if until_hour_ms > 0 && until_hour_ms < base_ms {
            return Duration::from_millis(until_hour_ms);
        }
    }
    META_POLL_INTERVAL
}

fn next_backoff_ms(prev_ms: u64) -> u64 {
    if prev_ms == 0 {
        META_BACKOFF_BASE_MS
    } else {
        prev_ms.saturating_mul(2).min(META_BACKOFF_CAP_MS)
    }
}

fn is_rate_limit_err(err: &anyhow::Error) -> bool {
    let category = super::super::verification_error(err);
    super::super::looks_like_rate_limit(&category)
}

fn parse_strict_positive_decimal(raw: Option<&str>) -> Option<Decimal> {
    let s = raw?.trim();
    if s.is_empty() {
        return None;
    }
    Decimal::from_str(s).ok().filter(|&d| d > Decimal::ZERO)
}

fn parse_strict_rate_bps(raw: Option<&str>) -> Option<f64> {
    let s = raw?.trim();
    if s.is_empty() {
        return None;
    }
    let dec = Decimal::from_str(s).ok()?;
    let bps = dec.to_f64()? * 10_000.0;
    (bps.is_finite() && bps.abs() <= MAX_ABS_FUNDING_BPS_PER_PERIOD).then_some(bps)
}

fn normalize_arcus_next_funding_ms(raw: Option<i64>, fallback_now_ms: u64) -> Option<u64> {
    match raw {
        None => next_top_of_hour_ms(fallback_now_ms),
        Some(v) if (EPOCH_US_MIN..EPOCH_US_MAX).contains(&v) => Some((v / 1_000) as u64),
        Some(v) if (EPOCH_MS_MIN..EPOCH_MS_MAX).contains(&v) => Some(v as u64),
        Some(_) => None,
    }
}

fn build_hl_meta_map_from_iter<'a>(
    entries: impl IntoIterator<Item = (&'a str, Decimal, Decimal)>,
    observed_at_ms: u64,
) -> BTreeMap<String, CachedLegMeta> {
    let mut out = BTreeMap::new();
    let mut dupes = HashSet::new();
    let next_settle = next_top_of_hour_ms(observed_at_ms);
    for (name, oracle_price, hourly_funding) in entries {
        let key = name.to_owned();
        if dupes.contains(&key) {
            continue;
        }
        if out.contains_key(&key) {
            out.remove(&key);
            dupes.insert(key);
            continue;
        }
        let funding = next_settle.and_then(|ns| {
            let bps = hourly_funding.to_f64()? * 10_000.0;
            (bps.is_finite() && bps.abs() <= MAX_ABS_FUNDING_BPS_PER_PERIOD).then_some(
                VenueLegFundingSample {
                    rate_bps_per_period: bps,
                    period_ms: HOUR_MS,
                    next_settlement_ms: ns,
                    sampled_at_ms: observed_at_ms,
                },
            )
        });
        let oracle_px = (oracle_price > Decimal::ZERO).then_some(oracle_price);
        out.insert(
            key,
            CachedLegMeta {
                funding,
                oracle_px,
                oracle_source_ms: observed_at_ms,
                oracle_receipt_ms: observed_at_ms,
            },
        );
    }
    out
}

/// Build an immutable market-meta snapshot from Hyperliquid `metaAndAssetCtxs` (`PerpMarket`).
/// Duplicate market names fail closed (omitted).
pub(crate) fn build_hl_meta_map(
    markets: &[HlMarket],
    observed_at_ms: u64,
) -> BTreeMap<String, CachedLegMeta> {
    build_hl_meta_map_from_iter(
        markets
            .iter()
            .map(|m| (m.asset.name.as_str(), m.oracle_price, m.hourly_funding)),
        observed_at_ms,
    )
}

pub(crate) fn build_hl_context_meta_map(
    contexts: &[HlAssetContextMeta],
    observed_at_ms: u64,
) -> BTreeMap<String, CachedLegMeta> {
    build_hl_meta_map_from_iter(
        contexts
            .iter()
            .map(|c| (c.name.as_str(), c.oracle_price, c.hourly_funding)),
        observed_at_ms,
    )
}

/// Build an immutable market-meta snapshot from Arcus `GET /v1/markets`.
/// Prefers `oraclePrice` -> `indexPrice` (never falls back to `markPrice` as an oracle),
/// prefers `nextFundingRate` -> `fundingRate` (hourly cadence), and omits duplicate markets.
pub(crate) fn build_arcus_meta_map(
    markets: &[ArcusMarket],
    observed_at_ms: u64,
) -> BTreeMap<String, CachedLegMeta> {
    let mut out = BTreeMap::new();
    let mut dupes = HashSet::new();
    for m in markets {
        let key = m.market_display_name.clone();
        if dupes.contains(&key) {
            continue;
        }
        if out.contains_key(&key) {
            out.remove(&key);
            dupes.insert(key);
            continue;
        }
        let oracle_px = match m.oracle_price.as_deref() {
            Some(s) if !s.trim().is_empty() => parse_strict_positive_decimal(Some(s)),
            _ => parse_strict_positive_decimal(m.index_price.as_deref()),
        };
        let rate_bps = match m.next_funding_rate.as_deref() {
            Some(s) if !s.trim().is_empty() => parse_strict_rate_bps(Some(s)),
            _ => parse_strict_rate_bps(m.funding_rate.as_deref()),
        };
        let next_settle = normalize_arcus_next_funding_ms(m.next_funding_at, observed_at_ms);
        let funding = match (rate_bps, next_settle) {
            (Some(bps), Some(ns)) if ns >= observed_at_ms => Some(VenueLegFundingSample {
                rate_bps_per_period: bps,
                period_ms: HOUR_MS,
                next_settlement_ms: ns,
                sampled_at_ms: observed_at_ms,
            }),
            _ => None,
        };
        out.insert(
            key,
            CachedLegMeta {
                funding,
                oracle_px,
                oracle_source_ms: observed_at_ms,
                oracle_receipt_ms: observed_at_ms,
            },
        );
    }
    out
}

#[cfg(feature = "venue-lighter")]
#[derive(Debug, Deserialize)]
struct LighterFundingResp {
    #[serde(default)]
    code: i32,
    #[serde(default)]
    funding_rates: Vec<LighterFundingRow>,
}

#[cfg(feature = "venue-lighter")]
#[derive(Debug, Deserialize)]
struct LighterFundingRow {
    #[serde(default)]
    exchange: String,
    market_id: i64,
    rate: serde_json::Value,
}

/// Fetch and parse Lighter public `GET /api/v1/funding-rates` (8h decimal -> 1h bps).
/// Duplicate `market_id` entries fail closed (omitted). Oracle remains `None`.
#[cfg(feature = "venue-lighter")]
pub(crate) async fn fetch_lighter_funding_map(
    http: &reqwest::Client,
    base_url: &str,
    observed_at_ms: u64,
) -> Result<BTreeMap<String, CachedLegMeta>> {
    let url = format!("{}/api/v1/funding-rates", base_url.trim_end_matches('/'));
    let resp: LighterFundingResp = http
        .get(&url)
        .send()
        .await
        .context("Lighter funding-rates request")?
        .error_for_status()
        .context("Lighter funding-rates status")?
        .json()
        .await
        .context("Lighter funding-rates JSON")?;
    ensure!(
        resp.code == 0 || resp.code == 200,
        "Lighter funding-rates error code={}",
        resp.code
    );
    let next_settle = next_top_of_hour_ms(observed_at_ms).context("invalid observed_at_ms")?;
    let mut out = BTreeMap::new();
    let mut dupes = HashSet::new();
    for row in resp.funding_rates {
        if !row.exchange.eq_ignore_ascii_case("lighter") {
            continue;
        }
        let key = row.market_id.to_string();
        if dupes.contains(&key) {
            continue;
        }
        if out.contains_key(&key) {
            out.remove(&key);
            dupes.insert(key);
            continue;
        }
        let rate_8h = match &row.rate {
            serde_json::Value::Number(n) => n.as_f64(),
            serde_json::Value::String(s) => {
                Decimal::from_str(s.trim()).ok().and_then(|d| d.to_f64())
            }
            _ => None,
        };
        let Some(r8) = rate_8h.filter(|v| v.is_finite()) else {
            continue;
        };
        let hourly_bps = (r8 / 8.0) * 10_000.0;
        if !(hourly_bps.is_finite() && hourly_bps.abs() <= MAX_ABS_FUNDING_BPS_PER_PERIOD) {
            continue;
        }
        out.insert(
            key,
            CachedLegMeta {
                funding: Some(VenueLegFundingSample {
                    rate_bps_per_period: hourly_bps,
                    period_ms: HOUR_MS,
                    next_settlement_ms: next_settle,
                    sampled_at_ms: observed_at_ms,
                }),
                oracle_px: None,
                oracle_source_ms: 0,
                oracle_receipt_ms: 0,
            },
        );
    }
    Ok(out)
}

type RegistryKey = (&'static str, String, String);

struct RegistryEntry {
    store: VenueMetaStore,
    poller: Option<tokio::task::JoinHandle<()>>,
}

static META_REGISTRY: OnceLock<StdMutex<BTreeMap<RegistryKey, RegistryEntry>>> = OnceLock::new();

fn registry_get_or_init<F>(key: RegistryKey, start_poller: bool, spawn_poller: F) -> VenueMetaStore
where
    F: FnOnce(&tokio::runtime::Handle, VenueMetaStore) -> tokio::task::JoinHandle<()>,
{
    let runtime = start_poller
        .then(|| tokio::runtime::Handle::try_current().ok())
        .flatten();
    let reg = META_REGISTRY.get_or_init(|| StdMutex::new(BTreeMap::new()));
    let mut g = reg.lock().unwrap_or_else(|e| e.into_inner());
    let entry = g.entry(key).or_insert_with(|| RegistryEntry {
        store: VenueMetaStore::new(),
        poller: None,
    });
    if let Some(handle) = runtime
        && entry
            .poller
            .as_ref()
            .is_none_or(tokio::task::JoinHandle::is_finished)
    {
        entry.poller = Some(spawn_poller(&handle, entry.store.clone()));
    }
    entry.store.clone()
}

/// Seed and optionally start the deduplicated background Hyperliquid market-meta poller.
pub(crate) fn hl_meta_handle(
    info: &HyperliquidInfo,
    dex: &str,
    market: &str,
    initial_markets: &[HlMarket],
    initial_observed_at_ms: u64,
    spawn_poller: bool,
) -> VenueMetaHandle {
    let key = ("hl", info.base_url().to_owned(), dex.to_owned());
    let poll_info = info.clone();
    let poll_dex = dex.to_owned();
    let store = registry_get_or_init(key, spawn_poller, |handle, poll_store| {
        handle.spawn(async move {
            let mut backoff_ms = 0_u64;
            loop {
                let sleep_for = next_poll_delay(SystemClock.now_unix_ms(), backoff_ms);
                tokio::time::sleep(sleep_for).await;
                let ts = SystemClock.now_unix_ms();
                if crate::order_budget::rest_load::shared_venue_cooldown_until_ms("hyperliquid")
                    > ts
                    || crate::order_budget::rest_load::hl_wait_ms_for_budget(
                        HL_META_POLL_WEIGHT,
                        HL_META_POLL_BUDGET_CAP,
                    ) > 0
                {
                    continue;
                }
                let dex_opt = (!poll_dex.is_empty()).then_some(poll_dex.as_str());
                match poll_info.asset_contexts(dex_opt).await {
                    Ok(ctxs) => {
                        backoff_ms = 0;
                        let done_ms = SystemClock.now_unix_ms();
                        poll_store
                            .replace_if_newer(build_hl_context_meta_map(&ctxs, done_ms), done_ms);
                    }
                    Err(err) if is_rate_limit_err(&err) => {
                        backoff_ms = next_backoff_ms(backoff_ms);
                        let until = SystemClock.now_unix_ms().saturating_add(backoff_ms);
                        crate::order_budget::rest_load::record_venue_cooldown_by_name(
                            "hyperliquid",
                            until,
                        );
                    }
                    Err(_) => {
                        backoff_ms = next_backoff_ms(backoff_ms);
                    }
                }
            }
        })
    });
    store.replace_if_newer(
        build_hl_meta_map(initial_markets, initial_observed_at_ms),
        initial_observed_at_ms,
    );
    let source_id = if dex.is_empty() {
        "hyperliquid".to_owned()
    } else {
        format!("hyperliquid:{dex}")
    };
    VenueMetaHandle::new(store, market, source_id)
}

/// Seed and optionally start the deduplicated background Arcus `/v1/markets` meta poller.
pub(crate) fn arcus_meta_handle(
    info: &ArcusInfo,
    market: &str,
    initial_markets: &[ArcusMarket],
    initial_observed_at_ms: u64,
    spawn_poller: bool,
) -> VenueMetaHandle {
    let key = ("arcus", info.base_url().to_owned(), String::new());
    let poll_info = info.clone();
    let store = registry_get_or_init(key, spawn_poller, |handle, poll_store| {
        handle.spawn(async move {
            let mut backoff_ms = 0_u64;
            loop {
                let sleep_for = next_poll_delay(SystemClock.now_unix_ms(), backoff_ms);
                tokio::time::sleep(sleep_for).await;
                let ts = SystemClock.now_unix_ms();
                if crate::order_budget::rest_load::shared_venue_cooldown_until_ms("arcus") > ts {
                    continue;
                }
                match poll_info.markets().await {
                    Ok(mkts) => {
                        backoff_ms = 0;
                        let done_ms = SystemClock.now_unix_ms();
                        poll_store.replace_if_newer(build_arcus_meta_map(&mkts, done_ms), done_ms);
                    }
                    Err(err) if is_rate_limit_err(&err) => {
                        backoff_ms = next_backoff_ms(backoff_ms);
                        let until = SystemClock.now_unix_ms().saturating_add(backoff_ms);
                        crate::order_budget::rest_load::record_venue_cooldown_by_name(
                            "arcus", until,
                        );
                    }
                    Err(_) => {
                        backoff_ms = next_backoff_ms(backoff_ms);
                    }
                }
            }
        })
    });
    store.replace_if_newer(
        build_arcus_meta_map(initial_markets, initial_observed_at_ms),
        initial_observed_at_ms,
    );
    VenueMetaHandle::new(store, market, "arcus")
}

/// Initialize, optionally seed, and start the deduplicated background Lighter funding-rate poller.
#[cfg(feature = "venue-lighter")]
pub(crate) fn lighter_meta_handle(
    http: &reqwest::Client,
    base_url: &str,
    domain_label: &str,
    market_id: i64,
    initial_seed: Option<(BTreeMap<String, CachedLegMeta>, u64)>,
    spawn_poller: bool,
) -> VenueMetaHandle {
    let key = ("lighter", base_url.to_owned(), domain_label.to_owned());
    let poll_http = http.clone();
    let poll_url = base_url.to_owned();
    let store = registry_get_or_init(key, spawn_poller, |handle, poll_store| {
        handle.spawn(async move {
            let mut backoff_ms = 0_u64;
            loop {
                let sleep_for = next_poll_delay(SystemClock.now_unix_ms(), backoff_ms);
                tokio::time::sleep(sleep_for).await;
                let ts = SystemClock.now_unix_ms();
                match fetch_lighter_funding_map(&poll_http, &poll_url, ts).await {
                    Ok(map) => {
                        backoff_ms = 0;
                        poll_store.replace_if_newer(map, ts);
                    }
                    Err(_) => {
                        backoff_ms = next_backoff_ms(backoff_ms);
                    }
                }
            }
        })
    });
    if let Some((map, observed_ms)) = initial_seed {
        store.replace_if_newer(map, observed_ms);
    }
    VenueMetaHandle::new(
        store,
        market_id.to_string(),
        format!("lighter:{domain_label}"),
    )
}

#[cfg(test)]
#[path = "venue_port_live_meta_tests.rs"]
mod tests;
