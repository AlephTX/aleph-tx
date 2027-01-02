//! Latest exchange-timestamped USD trades for the two collateral assets.
use crate::strategy::tail_risk::TailRiskConfig;
#[cfg(any(test, feature = "legacy-routes"))]
use crate::strategy::tail_risk::{
    StablecoinPegSample, TailRiskAction, TailRiskAssessment, VenueMarginSnapshot,
    evaluate_tail_risk,
};
use crate::transport::http_rest::{
    HttpRestConfig, build_http_client, check_bounded_response_waf_and_json,
};
use crate::venues::MIN_CROSS_STABLECOIN_PEG_SOURCES;
use aleph_domain::Clock;
use anyhow::{Context, Result};
use futures::future::join_all;
use serde_json::Value;
#[cfg(any(test, feature = "legacy-routes"))]
use serde_json::json;
use std::time::Duration;
use tokio::sync::watch;

const POLL_INTERVAL: Duration = Duration::from_secs(15);
const MAX_BODY_BYTES: usize = 1_048_576;
const MAX_TICKER_SPREAD_BPS: f64 = 25.0;
#[cfg(any(test, feature = "legacy-routes"))]
const ASSETS: [&str; 2] = ["USDG", "USDC"];

#[derive(Clone, Copy)]
enum Exchange {
    Kraken,
    Bitstamp,
    OkxCross,
}

impl Exchange {
    const fn name(self) -> &'static str {
        match self {
            Self::Kraken => "kraken",
            Self::Bitstamp => "bitstamp",
            Self::OkxCross => "okx",
        }
    }
}

#[derive(Clone, Copy)]
struct Market<'a> {
    exchange: Exchange,
    asset: &'static str,
    url: &'a str,
    fallback_url: Option<&'a str>,
    ticker_url: Option<&'a str>,
}

const MARKETS: [Market<'static>; 6] = [
    Market {
        exchange: Exchange::Kraken,
        asset: "USDG",
        url: "https://api.kraken.com/0/public/Trades?pair=USDGUSD&count=1",
        fallback_url: None,
        ticker_url: None,
    },
    Market {
        exchange: Exchange::Bitstamp,
        asset: "USDG",
        url: "https://www.bitstamp.net/api/v2/transactions/usdgusd/?time=minute",
        fallback_url: Some("https://www.bitstamp.net/api/v2/transactions/usdgusd/?time=hour"),
        ticker_url: Some("https://www.bitstamp.net/api/v2/ticker/usdgusd/"),
    },
    Market {
        exchange: Exchange::Kraken,
        asset: "USDC",
        url: "https://api.kraken.com/0/public/Trades?pair=USDCUSD&count=1",
        fallback_url: None,
        ticker_url: None,
    },
    Market {
        exchange: Exchange::Bitstamp,
        asset: "USDC",
        url: "https://www.bitstamp.net/api/v2/transactions/usdcusd/?time=minute",
        fallback_url: Some("https://www.bitstamp.net/api/v2/transactions/usdcusd/?time=hour"),
        ticker_url: Some("https://www.bitstamp.net/api/v2/ticker/usdcusd/"),
    },
    Market {
        exchange: Exchange::OkxCross,
        asset: "USDG",
        url: "https://www.okx.com/api/v5/market/ticker?instId=USDG-USDT",
        fallback_url: Some("https://www.okx.com/api/v5/market/ticker?instId=USDT-USD"),
        ticker_url: None,
    },
    Market {
        exchange: Exchange::OkxCross,
        asset: "USDC",
        url: "https://www.okx.com/api/v5/market/ticker?instId=USDC-USDT",
        fallback_url: Some("https://www.okx.com/api/v5/market/ticker?instId=USDT-USD"),
        ticker_url: None,
    },
];

#[derive(Debug, Clone, Copy, PartialEq)]
struct Trade {
    /// Conservative worst-case price (furthest BBO side from $1.00 for tickers) used for depeg risk.
    price: f64,
    /// Unbiased mid/trade price used for cross-stablecoin FX valuation multipliers.
    fair_price: f64,
    /// Executable bid price (`== fair_price` for trade-only feeds; `<= fair_price` for BBO feeds).
    bid_price: f64,
    /// Executable ask price (`== fair_price` for trade-only feeds; `>= fair_price` for BBO feeds).
    ask_price: f64,
    /// Oldest exchange leg timestamp (conservative freshness / age bound).
    source_ms: u64,
    /// Newest exchange leg timestamp (`== source_ms` on single-leg venues; prevents future skew or regression on leg 2).
    max_source_ms: u64,
    id: u64,
    /// Per-leg `(source_ms, bid, ask)` for synthesized cross-USD feeds (OKX). Preserves each
    /// leg's individual monotonicity and conflict checks even when fast/slow legs swap.
    cross_legs: Option<[(u64, f64, f64); 2]>,
}

fn unsigned(value: &Value) -> Option<u64> {
    value.as_u64().or_else(|| value.as_str()?.parse().ok())
}

fn bbo_peg_prices(bid: f64, ask: f64) -> Option<(f64, f64)> {
    if !bid.is_finite() || !ask.is_finite() || bid <= 0.0 || ask < bid {
        return None;
    }
    let mid = 0.5 * (bid + ask);
    if !mid.is_finite() || mid <= 0.0 {
        return None;
    }
    let spread_bps = ((ask - bid) / mid) * 10_000.0;
    if !spread_bps.is_finite() || spread_bps > MAX_TICKER_SPREAD_BPS {
        return None;
    }
    // Conservative side furthest from $1.00 for depeg severity; unbiased mid for FX pricing.
    let worst = if (bid - 1.0).abs() >= (ask - 1.0).abs() {
        bid
    } else {
        ask
    };
    Some((worst, mid))
}

fn median_f64(values: &mut [f64]) -> Option<f64> {
    if values.is_empty() || values.iter().any(|v| !v.is_finite() || *v <= 0.0) {
        return None;
    }
    values.sort_by(f64::total_cmp);
    let n = values.len();
    if n % 2 == 1 {
        Some(values[n / 2])
    } else {
        Some(0.5 * (values[n / 2 - 1] + values[n / 2]))
    }
}

fn decode_okx_ticker(body: &Value) -> Option<(f64, f64, u64)> {
    if body.get("code").and_then(Value::as_str) != Some("0") {
        return None;
    }
    let row = body.get("data")?.as_array()?.first()?;
    let bid: f64 = row.get("bidPx")?.as_str()?.parse().ok()?;
    let ask: f64 = row.get("askPx")?.as_str()?.parse().ok()?;
    let ts_ms = unsigned(row.get("ts")?)?;
    if ts_ms == 0 || !bid.is_finite() || !ask.is_finite() || bid <= 0.0 || ask < bid {
        return None;
    }
    Some((bid, ask, ts_ms))
}

fn decode_bitstamp_ticker(body: &Value) -> Option<Trade> {
    let bid: f64 = body.get("bid")?.as_str()?.parse().ok()?;
    let ask: f64 = body.get("ask")?.as_str()?.parse().ok()?;
    let source_ms = unsigned(body.get("timestamp")?)?.checked_mul(1000)?;
    if source_ms == 0 {
        return None;
    }
    let (price, fair_price) = bbo_peg_prices(bid, ask)?;
    Some(Trade {
        price,
        fair_price,
        bid_price: bid,
        ask_price: ask,
        source_ms,
        max_source_ms: source_ms,
        // Use id=0 so any real trade (`tid > 0`) in the same 1s bucket cleanly supersedes ticker fallback.
        id: 0,
        cross_legs: None,
    })
}

fn decode_okx_cross_usd(leg1_body: &Value, leg2_body: &Value) -> Option<Trade> {
    let (b1, a1, ts1) = decode_okx_ticker(leg1_body)?;
    let (b2, a2, ts2) = decode_okx_ticker(leg2_body)?;
    // Conservative cross-implied bid/ask and older of the two exchange timestamps;
    // keep per-leg `(ts, bid, ask)` so each leg is checked monotonically without
    // losing leg identity when fast/slow legs swap.
    let bid = b1 * b2;
    let ask = a1 * a2;
    let source_ms = ts1.min(ts2);
    let max_source_ms = ts1.max(ts2);
    let (price, fair_price) = bbo_peg_prices(bid, ask)?;
    Some(Trade {
        price,
        fair_price,
        bid_price: bid,
        ask_price: ask,
        source_ms,
        max_source_ms,
        id: max_source_ms,
        cross_legs: Some([(ts1, b1, a1), (ts2, b2, a2)]),
    })
}

impl Market<'_> {
    fn decode(&self, body: &Value) -> Option<Trade> {
        let rows = match self.exchange {
            Exchange::Kraken if body["error"].as_array()?.is_empty() => body["result"]
                .get(format!("{}USD", self.asset))?
                .as_array()?,
            Exchange::Kraken | Exchange::OkxCross => return None,
            Exchange::Bitstamp => body.as_array()?,
        };
        let mut latest: Option<Trade> = None;
        for row in rows {
            let trade = match self.exchange {
                Exchange::Kraken => {
                    let seconds = row.get(2)?.as_f64()?;
                    let ms = seconds * 1000.0;
                    if !ms.is_finite() || ms < 1.0 || ms >= u64::MAX as f64 {
                        return None;
                    }
                    let px = row.get(0)?.as_str()?.parse().ok()?;
                    let source_ms = ms as u64;
                    Trade {
                        source_ms,
                        max_source_ms: source_ms,
                        price: px,
                        fair_price: px,
                        bid_price: px,
                        ask_price: px,
                        id: unsigned(row.get(6)?)?,
                        cross_legs: None,
                    }
                }
                Exchange::Bitstamp => {
                    let px = row.get("price")?.as_str()?.parse().ok()?;
                    let source_ms = unsigned(row.get("date")?)?.checked_mul(1000)?;
                    Trade {
                        source_ms,
                        max_source_ms: source_ms,
                        price: px,
                        fair_price: px,
                        bid_price: px,
                        ask_price: px,
                        id: unsigned(row.get("tid")?)?,
                        cross_legs: None,
                    }
                }
                Exchange::OkxCross => return None,
            };
            if trade.source_ms == 0 || !trade.price.is_finite() || trade.price <= 0.0 {
                return None;
            }
            if latest.is_none_or(|prev| (trade.source_ms, trade.id) > (prev.source_ms, prev.id)) {
                latest = Some(trade);
            }
        }
        latest
    }

    async fn fetch(&self, client: &reqwest::Client) -> Result<Trade> {
        if matches!(self.exchange, Exchange::OkxCross) {
            let leg2_url = self
                .fallback_url
                .context("OKX cross peg market missing quote leg URL")?;
            let (r1, r2) = tokio::join!(client.get(self.url).send(), client.get(leg2_url).send());
            let b1: Value =
                check_bounded_response_waf_and_json(r1?, self.url, MAX_BODY_BYTES).await?;
            let b2: Value =
                check_bounded_response_waf_and_json(r2?, leg2_url, MAX_BODY_BYTES).await?;
            return decode_okx_cross_usd(&b1, &b2).context("missing or invalid OKX cross peg");
        }

        let body: Value = check_bounded_response_waf_and_json(
            client.get(self.url).send().await?,
            self.url,
            MAX_BODY_BYTES,
        )
        .await?;
        if let Some(trade) = self.decode(&body) {
            return Ok(trade);
        }
        let mut fallback_trade: Option<Trade> = None;
        if body.as_array().is_some_and(Vec::is_empty)
            && let Some(fallback_url) = self.fallback_url
        {
            let fallback_body: Value = check_bounded_response_waf_and_json(
                client.get(fallback_url).send().await?,
                fallback_url,
                MAX_BODY_BYTES,
            )
            .await?;
            fallback_trade = self.decode(&fallback_body);
        }
        if let Some(ticker_url) = self.ticker_url
            && let Ok(resp) = client.get(ticker_url).send().await
            && let Ok(ticker_body) =
                check_bounded_response_waf_and_json::<Value>(resp, ticker_url, MAX_BODY_BYTES).await
            && let Some(ticker_trade) = decode_bitstamp_ticker(&ticker_body)
            && fallback_trade.is_none_or(|prev| ticker_trade.source_ms > prev.source_ms)
        {
            return Ok(ticker_trade);
        }
        if let Some(trade) = fallback_trade {
            return Ok(trade);
        }
        anyhow::bail!("missing or invalid exchange trade")
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
enum SourceStatus {
    #[default]
    NotPolled,
    Unavailable,
    FutureTimestamp,
    RegressingOrConflictingTrade,
    Accepted,
}

#[derive(Debug, Clone, Copy, Default)]
struct Slot {
    trade: Option<Trade>,
    reported_source_ms: Option<u64>,
    status: SourceStatus,
}

impl Slot {
    fn observe(&mut self, next: Option<Trade>, now_ms: u64, max_skew: u64) {
        self.reported_source_ms = next.map(|trade| trade.source_ms);
        self.status = match next {
            None => SourceStatus::Unavailable,
            Some(new) if new.max_source_ms > now_ms.saturating_add(max_skew) => {
                SourceStatus::FutureTimestamp
            }
            Some(new)
                if self.trade.is_some_and(|old| {
                    if let (Some(old_legs), Some(new_legs)) = (old.cross_legs, new.cross_legs) {
                        old_legs
                            .into_iter()
                            .zip(new_legs)
                            .any(|(o, n)| n.0 < o.0 || (n.0 == o.0 && (n.1 != o.1 || n.2 != o.2)))
                    } else {
                        new != old
                            && ((new.source_ms, new.id) <= (old.source_ms, old.id)
                                || new.max_source_ms < old.max_source_ms)
                    }
                }) =>
            {
                SourceStatus::RegressingOrConflictingTrade
            }
            Some(new) => {
                self.trade = Some(new);
                SourceStatus::Accepted
            }
        };
    }

    fn fresh(&self, now_ms: u64, cfg: &TailRiskConfig) -> bool {
        self.status == SourceStatus::Accepted
            && self.trade.is_some_and(|trade| {
                trade.max_source_ms <= now_ms.saturating_add(cfg.max_future_skew_ms)
                    && now_ms.saturating_sub(trade.source_ms) <= cfg.max_peg_age_ms
            })
    }
}

#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct PegSnapshot {
    slots: [Slot; MARKETS.len()],
}

impl PegSnapshot {
    #[cfg(any(test, feature = "legacy-routes"))]
    pub(crate) fn assess(
        &self,
        now_ms: u64,
        venues: &[VenueMarginSnapshot],
        cfg: &TailRiskConfig,
    ) -> Result<TailRiskAssessment> {
        // Keep the last accepted trade for severity checks even if a later poll failed.
        // A failed/invalid poll immediately removes that exchange's quorum vote.
        // When >= MIN_CROSS_STABLECOIN_PEG_SOURCES independent fresh exchanges already form
        // a valid quorum for an asset, ignore a redundant 3rd exchange's healthy stale print
        // (while ALWAYS retaining any stale/failed sample whose depeg breached reduce-only).
        let samples: Vec<_> = MARKETS
            .iter()
            .zip(&self.slots)
            .filter_map(|(market, slot)| {
                let trade = slot.trade?;
                let is_fresh = slot.fresh(now_ms, cfg);
                let depeg_bps = (trade.price - 1.0).abs() * 10_000.0;
                let has_quorum =
                    self.fresh_count(market.asset, now_ms, cfg) >= MIN_CROSS_STABLECOIN_PEG_SOURCES;
                if !is_fresh
                    && has_quorum
                    && depeg_bps.is_finite()
                    && depeg_bps < cfg.depeg_reduce_only_bps
                {
                    return None;
                }
                Some(StablecoinPegSample {
                    asset: market.asset.into(),
                    price_usd: trade.price,
                    available_at_ms: trade.source_ms,
                })
            })
            .collect();
        let mut risk = evaluate_tail_risk(now_ms, venues, &samples, cfg)?;
        for asset in ASSETS {
            if self.fresh_count(asset, now_ms, cfg) < MIN_CROSS_STABLECOIN_PEG_SOURCES {
                risk.action = risk.action.max(TailRiskAction::ReduceOnly);
                risk.reasons
                    .push(format!("insufficient_peg_quorum:{asset}"));
            }
        }
        risk.reasons.sort_unstable();
        Ok(risk)
    }

    #[cfg(any(test, feature = "legacy-routes"))]
    fn fresh_count(&self, asset: &str, now_ms: u64, cfg: &TailRiskConfig) -> usize {
        let mut exchanges = std::collections::BTreeSet::new();
        for (market, slot) in MARKETS.iter().zip(&self.slots) {
            if market.asset == asset && slot.fresh(now_ms, cfg) {
                exchanges.insert(market.exchange.name());
            }
        }
        exchanges.len()
    }

    pub(crate) fn fx_quote_for(
        &self,
        primary_asset: &str,
        hedge_asset: &str,
        now_ms: u64,
        max_age_ms: u64,
        max_future_skew_ms: u64,
    ) -> Option<crate::strategy::pair_basis::FxQuote> {
        let cfg = TailRiskConfig {
            max_peg_age_ms: max_age_ms,
            max_future_skew_ms,
            ..TailRiskConfig::default()
        };
        let resolve = |asset: &str| -> Option<(f64, f64, f64, f64, u64)> {
            let norm = asset.trim().to_ascii_uppercase();
            if norm == "USD" {
                return Some((1.0, 1.0, 1.0, 0.0, now_ms));
            }
            let mut exchanges = std::collections::BTreeSet::new();
            let mut fair_prices = Vec::new();
            let mut bid_prices = Vec::new();
            let mut ask_prices = Vec::new();
            let mut worst_depeg_bps = 0.0_f64;
            let mut oldest_ms = u64::MAX;
            for (market, slot) in MARKETS.iter().zip(&self.slots) {
                if market.asset == norm
                    && slot.fresh(now_ms, &cfg)
                    && let Some(trade) = slot.trade
                {
                    exchanges.insert(market.exchange.name());
                    oldest_ms = oldest_ms.min(trade.source_ms);
                    fair_prices.push(trade.fair_price);
                    bid_prices.push(trade.bid_price);
                    ask_prices.push(trade.ask_price);
                    let depeg = (trade.price - 1.0).abs() * 10_000.0;
                    if depeg.is_finite() {
                        worst_depeg_bps = worst_depeg_bps.max(depeg);
                    } else {
                        worst_depeg_bps = f64::INFINITY;
                    }
                }
            }
            if exchanges.len() < MIN_CROSS_STABLECOIN_PEG_SOURCES {
                return None;
            }
            let mid = median_f64(&mut fair_prices)?;
            let bid = median_f64(&mut bid_prices)?.min(mid);
            let ask = median_f64(&mut ask_prices)?.max(mid);
            Some((mid, bid, ask, worst_depeg_bps, oldest_ms))
        };
        let (primary_usd, p_bid, p_ask, p_depeg, p_ms) = resolve(primary_asset)?;
        let (hedge_usd, h_bid, h_ask, h_depeg, h_ms) = resolve(hedge_asset)?;
        Some(crate::strategy::pair_basis::FxQuote {
            primary_usd,
            hedge_usd,
            observed_at_ms: p_ms.min(h_ms),
            worst_depeg_bps: Some(p_depeg.max(h_depeg)),
            primary_bid_usd: Some(p_bid),
            primary_ask_usd: Some(p_ask),
            hedge_bid_usd: Some(h_bid),
            hedge_ask_usd: Some(h_ask),
        })
    }

    #[cfg(any(test, feature = "legacy-routes"))]
    pub(crate) fn coverage(&self, now_ms: u64, cfg: &TailRiskConfig) -> Value {
        let sources: Vec<_> = MARKETS
            .iter()
            .zip(&self.slots)
            .map(|(market, slot)| {
                json!({
                    "asset": market.asset,
                    "exchange": market.exchange.name(),
                    "source_ms": slot.trade.map(|trade| trade.source_ms),
                    "age_ms": slot.trade.map(|trade| now_ms.saturating_sub(trade.source_ms)),
                    "price_usd": slot.trade.map(|trade| trade.price),
                    "last_poll": slot.status,
                    "reported_source_ms": slot.reported_source_ms,
                    "fresh": slot.fresh(now_ms,cfg),
                })
            })
            .collect();
        json!({
            "required_fresh_sources_per_asset": MIN_CROSS_STABLECOIN_PEG_SOURCES,
            "fresh_sources": {"USDG": self.fresh_count("USDG", now_ms, cfg), "USDC": self.fresh_count("USDC", now_ms, cfg)},
            "sources": sources
        })
    }
}

pub(crate) async fn probe_once<C: Clock>(
    enabled: bool,
    max_skew: u64,
    clock: &C,
) -> Result<PegSnapshot> {
    if !enabled {
        return Ok(PegSnapshot::default());
    }
    let client = build_http_client(&HttpRestConfig::default())?;
    Ok(probe_markets(&MARKETS, &client, max_skew, clock).await)
}

async fn probe_markets<C: Clock>(
    markets: &[Market<'_>],
    client: &reqwest::Client,
    max_skew: u64,
    clock: &C,
) -> PegSnapshot {
    let mut snapshot = PegSnapshot::default();
    let trades = join_all(markets.iter().map(|market| async {
        let trade = market.fetch(client).await.ok();
        (trade, clock.now_unix_ms())
    }))
    .await;
    for (slot, (trade, received_ms)) in snapshot.slots.iter_mut().zip(trades) {
        slot.observe(trade, received_ms, max_skew);
    }
    snapshot
}

#[cfg(any(test, feature = "legacy-routes"))]
pub(crate) fn start_feed<C: Clock + 'static>(
    enabled: bool,
    max_skew: u64,
    clock: C,
) -> Result<watch::Receiver<PegSnapshot>> {
    if !enabled {
        return Ok(watch::channel(PegSnapshot::default()).1);
    }
    start_feed_seeded(PegSnapshot::default(), max_skew, clock)
}

/// Each exchange's first poll updates the probe slot in place, including failures.
pub(crate) fn start_feed_seeded<C: Clock + 'static>(
    initial: PegSnapshot,
    max_skew: u64,
    clock: C,
) -> Result<watch::Receiver<PegSnapshot>> {
    let (tx, rx) = watch::channel(initial);
    let client = build_http_client(&HttpRestConfig::default())?;
    for (index, market) in MARKETS.into_iter().enumerate() {
        let (tx, client, clock) = (tx.clone(), client.clone(), clock.clone());
        tokio::spawn(async move {
            loop {
                let trade = tokio::select! {
                    _ = tx.closed() => break,
                    trade = market.fetch(&client) => trade.ok(),
                };
                let received_ms = clock.now_unix_ms();
                tx.send_modify(|snapshot| {
                    snapshot.slots[index].observe(trade, received_ms, max_skew)
                });
                tokio::select! {
                    _ = tx.closed() => break,
                    _ = tokio::time::sleep(POLL_INTERVAL) => {}
                }
            }
        });
    }
    Ok(rx)
}

/// Pair entries require a running feed and quorum in its latest published state.
pub(crate) fn current_fx_quote(
    rx: &watch::Receiver<PegSnapshot>,
    primary: &str,
    hedge: &str,
    now_ms: u64,
    max_age_ms: u64,
    max_skew: u64,
) -> Option<crate::strategy::pair_basis::FxQuote> {
    rx.has_changed().ok()?;
    let snapshot = *rx.borrow();
    snapshot.fx_quote_for(primary, hedge, now_ms, max_age_ms, max_skew)
}

#[cfg(test)]
impl PegSnapshot {
    pub(crate) fn record_test_trade(
        &mut self,
        slot: usize,
        source_ms: u64,
        price: f64,
        id: u64,
        now_ms: u64,
    ) {
        self.slots[slot].observe(
            Some(Trade {
                source_ms,
                max_source_ms: source_ms,
                price,
                fair_price: price,
                bid_price: price,
                ask_price: price,
                id,
                cross_legs: None,
            }),
            now_ms,
            TailRiskConfig::default().max_future_skew_ms,
        );
    }

    pub(crate) fn record_test_unavailable(&mut self, slot: usize, now_ms: u64) {
        self.slots[slot].observe(None, now_ms, TailRiskConfig::default().max_future_skew_ms);
    }

    #[cfg(feature = "legacy-routes")]
    pub(crate) fn seed_all_fresh_for_test(&mut self, now_ms: u64, price: f64, id: u64) {
        for slot in &mut self.slots {
            slot.observe(
                Some(Trade {
                    price,
                    fair_price: price,
                    bid_price: price,
                    ask_price: price,
                    source_ms: now_ms,
                    max_source_ms: now_ms,
                    id,
                    cross_legs: None,
                }),
                now_ms,
                0,
            );
        }
    }
}

#[cfg(test)]
mod tests;
