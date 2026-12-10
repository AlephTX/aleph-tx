//! Latest exchange-timestamped USD trades for the two collateral assets.
use crate::strategy::tail_risk::{
    StablecoinPegSample, TailRiskAction, TailRiskAssessment, TailRiskConfig, VenueMarginSnapshot,
    evaluate_tail_risk,
};
use crate::transport::http_rest::{HttpRestConfig, build_http_client};
use crate::venues::MIN_CROSS_STABLECOIN_PEG_SOURCES;
use aleph_domain::Clock;
use anyhow::{Context, Result};
use futures::future::join_all;
use serde_json::{Value, json};
use std::time::Duration;
use tokio::sync::watch;

const POLL_INTERVAL: Duration = Duration::from_secs(15);
const MAX_BODY_BYTES: usize = 1_048_576;
const ASSETS: [&str; 2] = ["USDG", "USDC"];

#[derive(Clone, Copy)]
enum Exchange {
    Kraken,
    Bitstamp,
}

#[derive(Clone, Copy)]
struct Market<'a> {
    exchange: Exchange,
    asset: &'static str,
    url: &'a str,
    fallback_url: Option<&'a str>,
}

const MARKETS: [Market<'static>; 4] = [
    Market {
        exchange: Exchange::Kraken,
        asset: "USDG",
        url: "https://api.kraken.com/0/public/Trades?pair=USDGUSD&count=1",
        fallback_url: None,
    },
    Market {
        exchange: Exchange::Bitstamp,
        asset: "USDG",
        url: "https://www.bitstamp.net/api/v2/transactions/usdgusd/?time=minute",
        fallback_url: Some("https://www.bitstamp.net/api/v2/transactions/usdgusd/?time=hour"),
    },
    Market {
        exchange: Exchange::Kraken,
        asset: "USDC",
        url: "https://api.kraken.com/0/public/Trades?pair=USDCUSD&count=1",
        fallback_url: None,
    },
    Market {
        exchange: Exchange::Bitstamp,
        asset: "USDC",
        url: "https://www.bitstamp.net/api/v2/transactions/usdcusd/?time=minute",
        fallback_url: Some("https://www.bitstamp.net/api/v2/transactions/usdcusd/?time=hour"),
    },
];

#[derive(Debug, Clone, Copy, PartialEq)]
struct Trade {
    price: f64,
    source_ms: u64,
    id: u64,
}

fn unsigned(value: &Value) -> Option<u64> {
    value.as_u64().or_else(|| value.as_str()?.parse().ok())
}

impl Market<'_> {
    fn decode(&self, body: &Value) -> Option<Trade> {
        let rows = match self.exchange {
            Exchange::Kraken if body["error"].as_array()?.is_empty() => body["result"]
                .get(format!("{}USD", self.asset))?
                .as_array()?,
            Exchange::Kraken => return None,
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
                    Trade {
                        source_ms: ms as u64,
                        price: row.get(0)?.as_str()?.parse().ok()?,
                        id: unsigned(row.get(6)?)?,
                    }
                }
                Exchange::Bitstamp => Trade {
                    source_ms: unsigned(row.get("date")?)?.checked_mul(1000)?,
                    price: row.get("price")?.as_str()?.parse().ok()?,
                    id: unsigned(row.get("tid")?)?,
                },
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
        let body: Value =
            crate::exchanges::lighter::rest_guard::check_bounded_response_waf_and_json(
                client.get(self.url).send().await?,
                self.url,
                MAX_BODY_BYTES,
            )
            .await?;
        if let Some(trade) = self.decode(&body) {
            return Ok(trade);
        }
        if body.as_array().is_some_and(Vec::is_empty)
            && let Some(fallback_url) = self.fallback_url
        {
            let fallback_body: Value =
                crate::exchanges::lighter::rest_guard::check_bounded_response_waf_and_json(
                    client.get(fallback_url).send().await?,
                    fallback_url,
                    MAX_BODY_BYTES,
                )
                .await?;
            return self
                .decode(&fallback_body)
                .context("missing or invalid exchange trade");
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
            Some(new) if new.source_ms > now_ms.saturating_add(max_skew) => {
                SourceStatus::FutureTimestamp
            }
            Some(new)
                if self.trade.is_some_and(|old| {
                    new != old && (new.source_ms, new.id) <= (old.source_ms, old.id)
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
                trade.source_ms <= now_ms.saturating_add(cfg.max_future_skew_ms)
                    && now_ms.saturating_sub(trade.source_ms) <= cfg.max_peg_age_ms
            })
    }
}

#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct PegSnapshot {
    slots: [Slot; MARKETS.len()],
}

impl PegSnapshot {
    pub(crate) fn assess(
        &self,
        now_ms: u64,
        venues: &[VenueMarginSnapshot],
        cfg: &TailRiskConfig,
    ) -> Result<TailRiskAssessment> {
        // Keep the last accepted trade for severity checks even if a later poll failed.
        // A failed/invalid poll immediately removes that exchange's quorum vote.
        let samples: Vec<_> = MARKETS
            .iter()
            .zip(&self.slots)
            .filter_map(|(market, slot)| {
                let trade = slot.trade?;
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

    fn fresh_count(&self, asset: &str, now_ms: u64, cfg: &TailRiskConfig) -> usize {
        MARKETS
            .iter()
            .zip(&self.slots)
            .filter(|(market, slot)| market.asset == asset && slot.fresh(now_ms, cfg))
            .count()
    }

    pub(crate) fn coverage(&self, now_ms: u64, cfg: &TailRiskConfig) -> Value {
        let sources: Vec<_> = MARKETS.iter().zip(&self.slots).map(|(market, slot)| json!({
            "asset": market.asset,
            "exchange": match market.exchange { Exchange::Kraken => "kraken", Exchange::Bitstamp => "bitstamp" },
            "source_ms": slot.trade.map(|trade| trade.source_ms),
            "age_ms": slot.trade.map(|trade| now_ms.saturating_sub(trade.source_ms)),
            "price_usd": slot.trade.map(|trade| trade.price),
            "last_poll": slot.status,
            "reported_source_ms": slot.reported_source_ms,
            "fresh": slot.fresh(now_ms,cfg),
        })).collect();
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
    markets: &[Market<'_>; MARKETS.len()],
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

pub(crate) fn start_feed<C: Clock + 'static>(
    enabled: bool,
    max_skew: u64,
    clock: C,
) -> Result<watch::Receiver<PegSnapshot>> {
    let (tx, rx) = watch::channel(PegSnapshot::default());
    if enabled {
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
    }
    Ok(rx)
}

#[cfg(test)]
mod tests;
