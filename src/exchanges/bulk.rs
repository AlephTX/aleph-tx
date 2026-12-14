//! Public BULK market discovery, top-of-book snapshots, account queries, and signed trading.
#[path = "bulk_trading.rs"]
pub mod trading;

pub use trading::{
    BulkLimitOrder, BulkNetwork, BulkOrderReceipt, BulkOrderStatus, BulkSigner, BulkTimeInForce,
    BulkTrading, decode_base58, decode_base58_32, encode_base58,
};

use anyhow::{Context, Result, bail, ensure};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::str::FromStr;
use std::time::Duration;

const API: &str = "https://mainnet-api1.bulk.trade/api/v1";

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Market {
    pub symbol: String,
    pub base_asset: String,
    pub quote_asset: String,
    pub status: String,
    pub tick_size: Decimal,
    #[serde(alias = "sizePrecision")]
    pub size_decimals: u32,
    #[serde(alias = "lotSize")]
    pub size_increment: Decimal,
    pub min_notional: Decimal,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct Level {
    pub px: Decimal,
    pub sz: Decimal,
}

#[derive(Debug, Serialize)]
pub struct BestBidAsk {
    pub symbol: String,
    pub timestamp_ms: u64,
    pub bid: Option<Level>,
    pub ask: Option<Level>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Snapshot {
    symbol: String,
    update_type: String,
    timestamp: u64,
    pub(crate) levels: [Vec<Level>; 2],
}

impl Snapshot {
    pub(crate) fn timestamp_for(&self, symbol: &str) -> Result<u64> {
        ensure!(
            self.symbol == symbol && self.update_type == "snapshot",
            "Unexpected BULK snapshot identity or type"
        );
        // The REST schema says milliseconds, while the mainnet endpoint also
        // serves Unix nanoseconds. Reject values outside both epoch ranges.
        const EPOCH_MS: std::ops::Range<u64> = 1_000_000_000_000..10_000_000_000_000;
        const NS_PER_MS: u64 = 1_000_000;
        let timestamp_ms = if EPOCH_MS.contains(&self.timestamp) {
            self.timestamp
        } else {
            self.timestamp / NS_PER_MS
        };
        ensure!(
            EPOCH_MS.contains(&timestamp_ms),
            "Invalid BULK snapshot timestamp"
        );
        Ok(timestamp_ms)
    }

    fn bbo(self, symbol: &str) -> Result<BestBidAsk> {
        let timestamp_ms = self.timestamp_for(symbol)?;
        let [bids, asks] = self.levels;
        ensure!(
            bids.len() <= 1 && asks.len() <= 1,
            "BULK returned more than the requested single level"
        );
        let (bid, ask) = (bids.into_iter().next(), asks.into_iter().next());
        ensure!(
            bid.iter()
                .chain(&ask)
                .all(|level| level.px > Decimal::ZERO && level.sz > Decimal::ZERO)
                && bid
                    .as_ref()
                    .zip(ask.as_ref())
                    .is_none_or(|(b, a)| b.px < a.px),
            "Invalid BULK book prices or sizes"
        );
        Ok(BestBidAsk {
            symbol: self.symbol,
            timestamp_ms,
            bid,
            ask,
        })
    }
}

pub struct BulkInfo(reqwest::Client);

impl BulkInfo {
    pub fn new() -> Result<Self> {
        Ok(Self(
            reqwest::Client::builder()
                .connect_timeout(Duration::from_secs(5))
                .timeout(Duration::from_secs(10))
                .redirect(reqwest::redirect::Policy::none())
                .user_agent("AlephTX/BULK")
                .build()?,
        ))
    }

    pub async fn markets(&self) -> Result<Vec<Market>> {
        self.get("/exchangeInfo", &[]).await
    }

    pub async fn bbo(&self, symbol: &str) -> Result<BestBidAsk> {
        ensure!(
            (1..=32).contains(&symbol.len())
                && symbol
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b)),
            "Invalid BULK market name"
        );
        self.get::<Snapshot>(
            "/l2book",
            &[("type", "l2book"), ("coin", symbol), ("nlevels", "1")],
        )
        .await?
        .bbo(symbol)
    }

    /// Query authoritative unsigned `fullAccount` state (margins, positions, open orders, fee tiers).
    pub async fn full_account(&self, pubkey: &str) -> Result<BulkFullAccount> {
        fetch_full_account(&self.0, API, pubkey).await
    }

    async fn get<T: DeserializeOwned>(&self, path: &str, query: &[(&str, &str)]) -> Result<T> {
        self.0
            .get(format!("{API}{path}"))
            .query(query)
            .send()
            .await?
            .error_for_status()?
            .json()
            .await
            .context("Invalid BULK public API response")
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct BulkAccountMargin {
    pub total_margin: f64,
    pub available_margin: f64,
    pub margin_used: f64,
    pub unrealized_pnl: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BulkPosition {
    pub symbol: String,
    pub size: Decimal,
    pub entry_price: Option<Decimal>,
    pub unrealized_pnl: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct BulkFeeTier {
    pub tier_index: u32,
    pub maker_bps: f64,
    pub taker_bps: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BulkFullAccount {
    pub margin: BulkAccountMargin,
    pub positions: Vec<BulkPosition>,
    pub open_orders_count: usize,
    pub fee_tier: Option<BulkFeeTier>,
    pub authorized_agent_wallets: Vec<String>,
}

impl BulkFullAccount {
    pub fn position_for(&self, symbol: &str) -> Decimal {
        self.positions
            .iter()
            .find(|p| p.symbol == symbol)
            .map(|p| p.size)
            .unwrap_or(Decimal::ZERO)
    }
}

pub(crate) fn parse_decimal_val(v: &Value) -> Option<Decimal> {
    if let Some(s) = v.as_str() {
        Decimal::from_str(s).ok()
    } else if let Some(n) = v.as_f64() {
        Decimal::from_f64_retain(n)
    } else {
        None
    }
}

pub(crate) async fn fetch_full_account(
    client: &reqwest::Client,
    api_base: &str,
    pubkey: &str,
) -> Result<BulkFullAccount> {
    let _ = decode_base58_32(pubkey)?;
    let raw: Value = client
        .post(format!("{api_base}/account"))
        .json(&json!({ "type": "fullAccount", "user": pubkey }))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await
        .context("parsing BULK fullAccount JSON")?;

    let entry = match &raw {
        Value::Array(arr) => arr.first().context("empty BULK account response")?,
        Value::Object(_) => &raw,
        _ => bail!("unexpected BULK account JSON type"),
    };
    let acct = entry.get("fullAccount").unwrap_or(entry);
    let m = acct
        .get("margin")
        .context("missing margin in BULK fullAccount")?;
    let margin = BulkAccountMargin {
        total_margin: m
            .get("totalMargin")
            .and_then(Value::as_f64)
            .context("missing totalMargin")?,
        available_margin: m
            .get("availableMargin")
            .and_then(Value::as_f64)
            .context("missing availableMargin")?,
        margin_used: m.get("marginUsed").and_then(Value::as_f64).unwrap_or(0.0),
        unrealized_pnl: m
            .get("unrealizedPnl")
            .and_then(Value::as_f64)
            .unwrap_or(0.0),
    };
    let mut positions = Vec::new();
    if let Some(arr) = acct.get("positions").and_then(Value::as_array) {
        for item in arr {
            let sym = item
                .get("symbol")
                .and_then(Value::as_str)
                .context("missing position symbol")?;
            let size = item
                .get("size")
                .and_then(parse_decimal_val)
                .context("missing position size")?;
            if size.is_zero() {
                continue;
            }
            positions.push(BulkPosition {
                symbol: sym.to_owned(),
                size,
                entry_price: item.get("entryPrice").and_then(parse_decimal_val),
                unrealized_pnl: item
                    .get("unrealizedPnl")
                    .and_then(Value::as_f64)
                    .unwrap_or(0.0),
            });
        }
    }
    let open_orders_count = acct
        .get("openOrders")
        .and_then(Value::as_array)
        .map(Vec::len)
        .unwrap_or(0);
    let fee_tier = acct
        .get("feeTiers")
        .and_then(Value::as_array)
        .and_then(|tiers| tiers.first())
        .and_then(|t| {
            Some(BulkFeeTier {
                tier_index: t.get("tierIndex")?.as_u64()? as u32,
                maker_bps: t.get("makerBps")?.as_f64()?,
                taker_bps: t.get("takerBps")?.as_f64()?,
            })
        });
    let authorized_agent_wallets = acct
        .get("authorizedAgentWallets")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();

    Ok(BulkFullAccount {
        margin,
        positions,
        open_orders_count,
        fee_tier,
        authorized_agent_wallets,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bbo_normalizes_mainnet_nanoseconds_and_rejects_wrong_market() {
        fn decode(body: &str) -> Snapshot {
            serde_json::from_str(body).unwrap()
        }
        let response = r#"{"updateType":"snapshot","symbol":"NVDA-USD",
            "levels":[[{"px":188.085,"sz":0.29242097}],[{"px":188.23,"sz":0.29219571}]],
            "timestamp":1794055537467878054}"#;
        let book = decode(response).bbo("NVDA-USD").unwrap();
        assert_eq!(book.timestamp_ms, 1_794_055_537_467);
        assert_eq!(book.bid.unwrap().px, Decimal::new(188085, 3));
        assert!(decode(response).bbo("BTC-USD").is_err());
        assert_eq!(
            decode(&response.replace("1794055537467878054", "1794055537467"))
                .bbo("NVDA-USD")
                .unwrap()
                .timestamp_ms,
            book.timestamp_ms
        );
        assert!(
            decode(&response.replace("188.23", "188.08"))
                .bbo("NVDA-USD")
                .is_err()
        );
    }
}
