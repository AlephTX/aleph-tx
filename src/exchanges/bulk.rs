//! Public BULK market discovery, top-of-book snapshots, account queries, and signed trading.
#[path = "bulk_trading.rs"]
pub mod trading;

pub use trading::{
    BulkLimitOrder, BulkNetwork, BulkOrderReceipt, BulkOrderStatus, BulkSigner, BulkTimeInForce,
    BulkTrading,
};

use anyhow::{Context, Result, bail, ensure};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::str::FromStr;
use std::time::Duration;

const API: &str = "https://mainnet-api1.bulk.trade/api/v1";

#[derive(Debug, Clone, Deserialize, Serialize)]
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

pub struct BulkInfo {
    client: reqwest::Client,
    api_base: String,
}

impl BulkInfo {
    pub fn new() -> Result<Self> {
        Self::with_base(None)
    }

    pub fn with_base(api_base: Option<String>) -> Result<Self> {
        let base = api_base
            .map(|u| u.trim().trim_end_matches('/').to_owned())
            .filter(|u| !u.is_empty())
            .unwrap_or_else(|| API.to_owned());
        Ok(Self {
            client: reqwest::Client::builder()
                .connect_timeout(Duration::from_secs(5))
                .timeout(Duration::from_secs(10))
                .no_proxy()
                .retry(reqwest::retry::never())
                .redirect(reqwest::redirect::Policy::none())
                .user_agent("AlephTX/BULK")
                .build()?,
            api_base: base,
        })
    }

    pub(crate) fn base_url(&self) -> &str {
        &self.api_base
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
        fetch_full_account(&self.client, &self.api_base, pubkey).await
    }

    async fn get<T: DeserializeOwned>(&self, path: &str, query: &[(&str, &str)]) -> Result<T> {
        self.client
            .get(format!("{}{path}", self.api_base))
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
    #[serde(default)]
    pub open_orders_by_symbol: BTreeMap<String, usize>,
    /// Open order IDs attributed to each symbol when returned by BULK `fullAccount.openOrders`.
    #[serde(default)]
    pub open_order_ids_by_symbol: BTreeMap<String, Vec<String>>,
    /// Fail-closed count of open orders whose symbol/coin field was missing or unrecognized.
    #[serde(default)]
    pub unattributed_open_orders: usize,
    pub fee_tier: Option<BulkFeeTier>,
    pub authorized_agent_wallets: Vec<String>,
}

fn canonical_usd_symbol(raw: &str) -> String {
    let norm = raw.trim().to_ascii_uppercase();
    match norm.split_once('-') {
        Some((base, "USD")) => base.to_owned(),
        _ => norm,
    }
}

impl BulkFullAccount {
    pub fn position_for(&self, symbol: &str) -> Decimal {
        let norm = symbol.trim().to_ascii_uppercase();
        if let Some(pos) = self
            .positions
            .iter()
            .find(|p| p.symbol.trim().to_ascii_uppercase() == norm)
        {
            return pos.size;
        }
        if let Some((base, "USD")) = norm.split_once('-')
            && let Some(pos) = self
                .positions
                .iter()
                .find(|p| p.symbol.trim().to_ascii_uppercase() == base)
        {
            return pos.size;
        }
        Decimal::ZERO
    }

    /// Open order count attributed to `symbol` (case-insensitive, matching both exact `"BTC-USD"`
    /// and bare base-ticker `"BTC"` items for USD-quoted symbols), conservatively adding any
    /// unattributed open orders.
    pub fn open_orders_for(&self, symbol: &str) -> usize {
        let norm = symbol.trim().to_ascii_uppercase();
        let exact = self.open_orders_by_symbol.get(&norm).copied().unwrap_or(0);
        let bare = match norm.split_once('-') {
            Some((base, "USD")) => self.open_orders_by_symbol.get(base).copied().unwrap_or(0),
            _ => 0,
        };
        exact
            .saturating_add(bare)
            .saturating_add(self.unattributed_open_orders)
    }

    /// Returns `true` if `oid` appears among `fullAccount.openOrders` attributed to `symbol`.
    pub fn has_open_order_id(&self, symbol: &str, oid: &str) -> bool {
        let needle = oid.trim();
        if needle.is_empty() {
            return false;
        }
        let norm = symbol.trim().to_ascii_uppercase();
        let in_key = |key: &str| {
            self.open_order_ids_by_symbol
                .get(key)
                .is_some_and(|ids| ids.iter().any(|id| id == needle))
        };
        if in_key(&norm) {
            return true;
        }
        matches!(norm.split_once('-'), Some((base, "USD")) if in_key(base))
    }
}

const B58_ALPHABET: &[u8; 58] = b"123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz";

/// Encode arbitrary bytes into Bitcoin/Solana Base58.
pub fn encode_base58(input: &[u8]) -> String {
    if input.is_empty() {
        return String::new();
    }
    let zeros = input.iter().take_while(|&&b| b == 0).count();
    let mut digits: Vec<u8> = Vec::with_capacity(input.len() * 138 / 100 + 1);
    for &byte in input {
        let mut carry = u32::from(byte);
        for d in &mut digits {
            carry += u32::from(*d) << 8;
            *d = (carry % 58) as u8;
            carry /= 58;
        }
        while carry > 0 {
            digits.push((carry % 58) as u8);
            carry /= 58;
        }
    }
    let mut out = String::with_capacity(zeros + digits.len());
    for _ in 0..zeros {
        out.push('1');
    }
    for &d in digits.iter().rev() {
        out.push(B58_ALPHABET[usize::from(d)] as char);
    }
    out
}

/// Decode a Bitcoin/Solana Base58 string into raw bytes.
pub fn decode_base58(raw: &str) -> Result<Vec<u8>> {
    ensure!(!raw.is_empty(), "empty base58 string");
    let zeros = raw.bytes().take_while(|&b| b == b'1').count();
    let mut bytes: Vec<u8> = Vec::with_capacity(raw.len() * 733 / 1000 + 1);
    for b in raw.bytes() {
        let val = B58_ALPHABET
            .iter()
            .position(|&c| c == b)
            .with_context(|| format!("invalid base58 character: '{}'", b as char))?
            as u32;
        let mut carry = val;
        for out in &mut bytes {
            carry += u32::from(*out) * 58;
            *out = (carry & 0xff) as u8;
            carry >>= 8;
        }
        while carry > 0 {
            bytes.push((carry & 0xff) as u8);
            carry >>= 8;
        }
    }
    let mut result = vec![0u8; zeros];
    result.extend(bytes.into_iter().rev());
    Ok(result)
}

pub fn decode_base58_32(raw: &str) -> Result<[u8; 32]> {
    let decoded = decode_base58(raw)?;
    ensure!(
        decoded.len() == 32,
        "expected 32-byte base58 key/hash, got {} bytes",
        decoded.len()
    );
    let mut out = [0u8; 32];
    out.copy_from_slice(&decoded);
    Ok(out)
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
    parse_full_account(&raw)
}

pub(crate) fn parse_full_account(raw: &Value) -> Result<BulkFullAccount> {
    let entry = match raw {
        Value::Array(arr) => arr.first().context("empty BULK account response")?,
        Value::Object(_) => raw,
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
    ensure!(
        margin.total_margin.is_finite() && margin.available_margin.is_finite(),
        "non-finite margin values in BULK fullAccount"
    );
    let mut positions = Vec::new();
    let mut seen_symbols = std::collections::HashSet::new();
    let supplied_positions = acct
        .get("positions")
        .and_then(Value::as_array)
        .context("missing or invalid positions in BULK fullAccount")?;
    for item in supplied_positions {
        let sym = item
            .get("symbol")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .context("missing position symbol")?;
        ensure!(
            seen_symbols.insert(canonical_usd_symbol(sym)),
            "duplicate BULK position row for {sym}"
        );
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
    let orders = acct
        .get("openOrders")
        .and_then(Value::as_array)
        .context("missing or invalid openOrders in BULK fullAccount")?;
    let open_orders_count = orders.len();
    let mut open_orders_by_symbol: BTreeMap<String, usize> = BTreeMap::new();
    let mut open_order_ids_by_symbol: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut unattributed_open_orders = 0usize;
    for item in orders {
        let inner = item
            .get("openOrder")
            .or_else(|| item.get("order"))
            .unwrap_or(item);
        let sym = inner
            .get("symbol")
            .or_else(|| inner.get("coin"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let oid = inner
            .get("orderId")
            .or_else(|| inner.get("order_id"))
            .or_else(|| inner.get("oid"))
            .or_else(|| inner.get("id"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        if let Some(s) = sym {
            let key = s.to_ascii_uppercase();
            *open_orders_by_symbol.entry(key.clone()).or_insert(0) += 1;
            if let Some(id) = oid {
                open_order_ids_by_symbol
                    .entry(key)
                    .or_default()
                    .push(id.to_owned());
            }
        } else {
            unattributed_open_orders += 1;
        }
    }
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
        open_orders_by_symbol,
        open_order_ids_by_symbol,
        unattributed_open_orders,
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

    #[test]
    fn pair_basis_bulk_flat_requires_both_authoritative_arrays() {
        let complete = json!({
            "margin":{"totalMargin":5.0,"availableMargin":4.0},
            "positions":[], "openOrders":[]
        });
        assert!(parse_full_account(&complete).is_ok());
        assert!(parse_full_account(&json!([{"fullAccount":complete}])).is_ok());
        for key in ["positions", "openOrders"] {
            let mut partial = complete.clone();
            partial.as_object_mut().unwrap().remove(key);
            assert!(parse_full_account(&partial).is_err());
            for value in [Value::Null, json!(false), json!({})] {
                partial[key] = value;
                assert!(parse_full_account(&partial).is_err());
            }
        }
    }

    #[test]
    fn full_account_attributes_open_orders_per_symbol_and_fails_closed_on_unattributed() {
        let raw = json!({
            "fullAccount": {
                "margin": { "totalMargin": 120.5, "availableMargin": 100.0 },
                "positions": [{ "symbol": "BTC-USD", "size": "0.1" }],
                "openOrders": [
                    { "symbol": "BTC-USD", "oid": "1" },
                    { "coin": "ETH-USD", "oid": "2" },
                    { "symbol": "BTC-USD", "oid": "3" }
                ]
            }
        });
        let acct = parse_full_account(&raw).expect("parse account");
        assert_eq!(acct.open_orders_count, 3);
        assert_eq!(acct.open_orders_for("BTC-USD"), 2);
        assert_eq!(acct.open_orders_for("ETH-USD"), 1);
        assert_eq!(acct.open_orders_for("SOL-USD"), 0);

        // Unattributed open order without symbol/coin fails closed across every market!
        let unattrib = json!({
            "fullAccount": {
                "margin": { "totalMargin": 120.5, "availableMargin": 100.0 },
                "positions": [],
                "openOrders": [{ "oid": "mystery" }]
            }
        });
        let acct2 = parse_full_account(&unattrib).expect("parse unattrib");
        assert_eq!(acct2.unattributed_open_orders, 1);
        assert_eq!(acct2.open_orders_for("SOL-USD"), 1);

        // Non-array openOrders must fail closed (never silently report 0 open orders)!
        let bad_open = json!({
            "fullAccount": {
                "margin": { "totalMargin": 120.5, "availableMargin": 100.0 },
                "positions": [],
                "openOrders": { "BTC-USD": [{"oid": "1"}] }
            }
        });
        assert!(parse_full_account(&bad_open).is_err());

        // Nested order wrapper, mixed case, and bare base-ticker "coin" must match "BTC-USD"!
        let wrapped = json!({
            "fullAccount": {
                "margin": { "totalMargin": 120.5, "availableMargin": 100.0 },
                "positions": [],
                "openOrders": [
                    { "order": { "coin": "btc", "oid": "1" } },
                    { "openOrder": { "symbol": "btc-usd", "oid": "2" } }
                ]
            }
        });
        let acct3 = parse_full_account(&wrapped).expect("parse wrapped");
        assert_eq!(acct3.open_orders_for("BTC-USD"), 2);
        assert_eq!(acct3.open_orders_for("ETH-USD"), 0);
        assert!(acct3.has_open_order_id("BTC-USD", "1"));
        assert!(acct3.has_open_order_id("BTC-USD", "2"));
        assert!(!acct3.has_open_order_id("BTC-USD", "999"));
        assert!(!acct3.has_open_order_id("ETH-USD", "1"));

        let norm_pos = json!({
            "fullAccount": {
                "margin": { "totalMargin": 120.5, "availableMargin": 100.0 },
                "positions": [
                    { "symbol": " btc-usd ", "size": "0.15" },
                    { "symbol": "eth", "size": "-0.25" }
                ],
                "openOrders": []
            }
        });
        let acct4 = parse_full_account(&norm_pos).expect("parse normalized positions");
        assert_eq!(acct4.position_for("BTC-USD"), Decimal::new(15, 2));
        assert_eq!(acct4.position_for("ETH-USD"), Decimal::new(-25, 2));
        assert_eq!(acct4.position_for("ETH-EUR"), Decimal::ZERO);
        assert_eq!(acct4.position_for("ETH-USDC"), Decimal::ZERO);
        assert_eq!(acct4.position_for("SOL-USD"), Decimal::ZERO);

        // Canonical duplicate ("BTC-USD" + bare "BTC") must fail closed instead of dropping exposure.
        let dup_canonical = json!({
            "fullAccount": {
                "margin": { "totalMargin": 120.5, "availableMargin": 100.0 },
                "positions": [
                    { "symbol": "BTC-USD", "size": "0.1" },
                    { "symbol": "BTC", "size": "0.5" }
                ],
                "openOrders": []
            }
        });
        assert!(parse_full_account(&dup_canonical).is_err());
    }
}
