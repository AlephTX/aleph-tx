use super::ShmBookFeed;
use crate::exchanges::hyperliquid::{
    self, HyperliquidInfo, HyperliquidTrading, Network as HlNetwork, PerpMarket as HlPerpMarket,
    ValidatedBook,
};
use crate::exchanges::lighter::trading::{LighterCredentials, LighterDomain, LighterTrading};
use crate::order_tracker::OrderTracker;
use crate::strategy::basis_core::{FundingClockSample, NormalizedLegBook};
use crate::strategy::sequential_basis::{EntropyLighterConfig, SequentialLegConstraints};
use aleph_domain::Clock;
use anyhow::{Context, Result, bail, ensure};
use rust_decimal::Decimal;
use serde::Deserialize;
use std::collections::HashMap;
use std::sync::Arc;

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct LighterOrderBookLevel {
    pub(crate) price: String,
    pub(crate) remaining_base_amount: String,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct LighterOrderBookOrdersResp {
    pub(crate) code: i32,
    pub(crate) bids: Vec<LighterOrderBookLevel>,
    pub(crate) asks: Vec<LighterOrderBookLevel>,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct LighterMarketDetail {
    pub(crate) market_id: i64,
    pub(crate) symbol: String,
    pub(crate) market_type: String,
    pub(crate) status: String,
    pub(crate) size_decimals: u8,
    pub(crate) price_decimals: u8,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct LighterMarketDetailsResp {
    pub(crate) order_book_details: Vec<LighterMarketDetail>,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct LighterFundingRateEntry {
    pub(crate) exchange: String,
    pub(crate) market_id: i64,
    pub(crate) rate: serde_json::Value,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct LighterFundingRatesResp {
    #[serde(default)]
    pub(crate) funding_rates: Vec<LighterFundingRateEntry>,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct LighterAccountPosition {
    pub(crate) market_id: i64,
    pub(crate) symbol: String,
    pub(crate) sign: i8,
    pub(crate) position: String,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct LighterAccountEntry {
    pub(crate) index: i64,
    #[serde(default)]
    pub(crate) account_type: Option<i64>,
    #[serde(default)]
    pub(crate) collateral: Option<String>,
    #[serde(default)]
    pub(crate) available_balance: Option<String>,
    #[serde(default)]
    pub(crate) total_asset_value: Option<String>,
    #[serde(default)]
    pub(crate) positions: Vec<LighterAccountPosition>,
    #[serde(default)]
    pub(crate) transaction_time: u64,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct LighterAccountsResp {
    pub(crate) code: i32,
    pub(crate) accounts: Vec<LighterAccountEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct L1IsolationCheck {
    pub(crate) isolated: bool,
    pub(crate) warning: Option<String>,
}

pub(crate) struct LiveHandles {
    pub(crate) cfg: EntropyLighterConfig,
    pub(crate) hl_account: String,
    pub(crate) hl_info: HyperliquidInfo,
    pub(crate) hl_trading: HyperliquidTrading,
    pub(crate) hl_market: HlPerpMarket,
    pub(crate) lighter_domain: LighterDomain,
    pub(crate) lighter_detail: LighterMarketDetail,
    pub(crate) lighter_creds: LighterCredentials,
    pub(crate) lighter_trading: Option<LighterTrading>,
    pub(crate) lighter_tracker: Arc<OrderTracker>,
    pub(crate) http: reqwest::Client,
    pub(crate) constraints: SequentialLegConstraints,
    pub(crate) l1_isolation: L1IsolationCheck,
    pub(crate) hl_equity_usd: f64,
    pub(crate) lighter_equity_usd: f64,
    pub(crate) lighter_account_type: Option<i64>,
    pub(crate) lighter_transaction_time: u64,
    pub(crate) shm_verified: bool,
    pub(crate) flat_start_verified: bool,
}

pub(crate) fn parse_networks(network: &str) -> Result<(HlNetwork, LighterDomain)> {
    match network {
        "mainnet" => Ok((HlNetwork::Mainnet, LighterDomain::CoreMainnet)),
        "testnet" => Ok((HlNetwork::Testnet, LighterDomain::CoreTestnet)),
        other => bail!("unsupported network '{other}'"),
    }
}

pub(crate) async fn fetch_lighter_market_detail(
    client: &reqwest::Client,
    base_url: &str,
    market_id: i64,
) -> Result<LighterMarketDetail> {
    let url = format!("{base_url}/api/v1/orderBookDetails?market_id={market_id}");
    let resp: LighterMarketDetailsResp = client
        .get(url)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let detail = resp
        .order_book_details
        .into_iter()
        .find(|m| m.market_id == market_id)
        .with_context(|| format!("Lighter Core market {market_id} not found"))?;
    ensure!(
        detail.market_type == "perp" && detail.status == "active",
        "Lighter Core market {market_id} ({}) is not an active perp (type={}, status={})",
        detail.symbol,
        detail.market_type,
        detail.status
    );
    Ok(detail)
}

pub(crate) async fn fetch_lighter_book<C: Clock>(
    client: &reqwest::Client,
    base_url: &str,
    market_id: i64,
    clock: &C,
) -> Result<NormalizedLegBook> {
    let url = format!("{base_url}/api/v1/orderBookOrders?market_id={market_id}&limit=5");
    let resp: LighterOrderBookOrdersResp = client
        .get(url)
        .header(reqwest::header::CACHE_CONTROL, "no-cache")
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    ensure!(
        resp.code == 200,
        "Lighter Core orderBookOrders returned code {}",
        resp.code
    );
    let mut bids = Vec::with_capacity(resp.bids.len());
    for lvl in &resp.bids {
        let px: Decimal = lvl.price.parse()?;
        let sz: Decimal = lvl.remaining_base_amount.parse()?;
        if px > Decimal::ZERO && sz > Decimal::ZERO {
            bids.push((px, sz));
        }
    }
    let mut asks = Vec::with_capacity(resp.asks.len());
    for lvl in &resp.asks {
        let px: Decimal = lvl.price.parse()?;
        let sz: Decimal = lvl.remaining_base_amount.parse()?;
        if px > Decimal::ZERO && sz > Decimal::ZERO {
            asks.push((px, sz));
        }
    }
    let (bid_px, bid_sz) = *bids.first().context("Lighter Core missing best bid")?;
    let (ask_px, ask_sz) = *asks.first().context("Lighter Core missing best ask")?;
    let now_ms = clock.now_unix_ms();
    ensure!(
        bid_px > Decimal::ZERO
            && ask_px > bid_px
            && bid_sz > Decimal::ZERO
            && ask_sz > Decimal::ZERO,
        "invalid Lighter Core BBO"
    );
    Ok(NormalizedLegBook {
        source_ms: now_ms,
        receipt_ms: now_ms,
        bid_px,
        bid_sz,
        ask_px,
        ask_sz,
        bids,
        asks,
    })
}

pub(crate) fn hl_validated_to_normalized(
    book: &ValidatedBook,
    receipt_ms: u64,
) -> NormalizedLegBook {
    NormalizedLegBook {
        source_ms: book.bbo.timestamp_ms,
        receipt_ms,
        bid_px: book.bbo.bid,
        bid_sz: book.bbo.bid_size,
        ask_px: book.bbo.ask,
        ask_sz: book.bbo.ask_size,
        bids: book.bids.clone(),
        asks: book.asks.clone(),
    }
}

pub(crate) fn parse_hl_market_position(
    state: &hyperliquid::AccountState,
    coin: &str,
) -> Result<Decimal> {
    let mut total = Decimal::ZERO;
    for entry in &state.asset_positions {
        if entry.position.coin == coin {
            let szi: Decimal = entry
                .position
                .szi
                .parse()
                .with_context(|| format!("invalid HL szi for {coin}"))?;
            total += szi;
        }
    }
    Ok(total)
}

pub(crate) fn parse_lighter_equity(entry: &LighterAccountEntry) -> Result<f64> {
    for raw in [
        entry.total_asset_value.as_deref(),
        entry.collateral.as_deref(),
        entry.available_balance.as_deref(),
    ]
    .into_iter()
    .flatten()
    {
        if let Ok(v) = raw.parse::<f64>()
            && v.is_finite()
            && v > 0.0
        {
            return Ok(v);
        }
    }
    bail!(
        "Lighter Core account {} missing positive equity field",
        entry.index
    )
}

pub(crate) fn validate_lighter_core_env_and_l1_isolation(
    cfg: &EntropyLighterConfig,
    env_map: &HashMap<String, String>,
    hl_account: &str,
) -> Result<(LighterCredentials, L1IsolationCheck)> {
    let expected_domain = match cfg.network.as_str() {
        "mainnet" => LighterDomain::CoreMainnet,
        "testnet" => LighterDomain::CoreTestnet,
        other => bail!("unsupported network '{other}'"),
    };
    let expected_chain = expected_domain.chain_id();
    let chain_id: i32 = env_map
        .get("LIGHTER_CHAIN_ID")
        .filter(|s| !s.is_empty())
        .map(|s| s.parse())
        .transpose()?
        .unwrap_or(expected_chain);
    ensure!(
        chain_id == expected_chain,
        "LIGHTER_CHAIN_ID ({chain_id}) does not match {} Core domain ({expected_chain}); Robinhood 466324 is forbidden here",
        cfg.network
    );

    let creds = LighterCredentials::from_env(|k| env_map.get(k).cloned())?;
    let creds_domain = creds.domain()?;
    ensure!(
        creds_domain == expected_domain,
        "LighterCredentials domain ({creds_domain:?}) does not match expected Core domain ({expected_domain:?})"
    );

    let isolation = match env_map
        .get("LIGHTER_L1_ADDRESS")
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
    {
        Some(lighter_l1) => {
            hyperliquid::validate_hex(lighter_l1, 20)
                .context("LIGHTER_L1_ADDRESS must be a 20-byte 0x hex address")?;
            let same = lighter_l1.eq_ignore_ascii_case(hl_account);
            if same && cfg.require_isolated_lighter_address {
                bail!(
                    "HOLD: LIGHTER_L1_ADDRESS matches HYPERLIQUID_ACCOUNT_ADDRESS; \
                     isolated L1 Lighter address is required when require_isolated_lighter_address = true"
                );
            }
            L1IsolationCheck {
                isolated: !same,
                warning: same.then(|| {
                    "LIGHTER_L1_ADDRESS matches HYPERLIQUID_ACCOUNT_ADDRESS (isolation disabled)"
                        .to_owned()
                }),
            }
        }
        None => L1IsolationCheck {
            isolated: false,
            warning: Some(
                "LIGHTER_L1_ADDRESS not set in env; confirm Lighter L1 address is isolated from Hyperliquid account"
                    .to_owned(),
            ),
        },
    };
    Ok((creds, isolation))
}

pub(crate) async fn fetch_lighter_hourly_funding_bps(
    client: &reqwest::Client,
    base_url: &str,
    market_id: i64,
) -> Result<Option<f64>> {
    let url = format!("{base_url}/api/v1/funding-rates");
    let resp: LighterFundingRatesResp = client
        .get(url)
        .header(reqwest::header::CACHE_CONTROL, "no-cache")
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    for row in resp.funding_rates {
        if !row.exchange.eq_ignore_ascii_case("lighter") || row.market_id != market_id {
            continue;
        }
        let rate_8h = match &row.rate {
            serde_json::Value::Number(n) => n.as_f64(),
            serde_json::Value::String(s) => s.trim().parse::<f64>().ok(),
            _ => None,
        };
        if let Some(r8) = rate_8h.filter(|v| v.is_finite()) {
            // Lighter /api/v1/funding-rates expresses 8-hour decimal fractions.
            return Ok(Some((r8 / 8.0) * 10_000.0));
        }
    }
    Ok(None)
}

pub(crate) fn build_live_funding_clock(
    eval_now_ms: u64,
    hl_hourly_funding: Decimal,
    lighter_hourly_bps: Option<f64>,
) -> Option<FundingClockSample> {
    use rust_decimal::prelude::ToPrimitive;
    let hl_bps = hl_hourly_funding.to_f64()? * 10_000.0;
    let lt_bps = lighter_hourly_bps?;
    if !(hl_bps.is_finite() && lt_bps.is_finite() && eval_now_ms > 0) {
        return None;
    }
    let next_settlement_ms = ((eval_now_ms / 3_600_000) + 1).saturating_mul(3_600_000);
    Some(FundingClockSample {
        next_settlement_ms,
        primary_funding_bps_per_period: hl_bps,
        hedge_funding_bps_per_period: lt_bps,
        primary_daily_carry_bps: Some(hl_bps * 24.0),
        hedge_daily_carry_bps: Some(lt_bps * 24.0),
        carry_rates_synchronous: true,
    })
}

pub(crate) async fn fetch_live_books<C: Clock>(
    shm_feed: &mut Option<ShmBookFeed>,
    handles: &LiveHandles,
    cfg: &EntropyLighterConfig,
    now_ms: u64,
    clock: &C,
) -> Result<(NormalizedLegBook, NormalizedLegBook)> {
    if let Some((eb, lb)) = shm_feed.as_mut().and_then(|f| f.read_books(cfg, now_ms)) {
        return Ok((eb, lb));
    }
    let (hl_b, lt_b) = tokio::try_join!(
        async {
            let b = handles.hl_info.l2_book(&cfg.hl_coin).await?;
            Ok::<_, anyhow::Error>(hl_validated_to_normalized(&b, clock.now_unix_ms()))
        },
        fetch_lighter_book(
            &handles.http,
            handles.lighter_domain.rest_url(),
            cfg.lighter_market_id,
            clock,
        ),
    )?;
    Ok((hl_b, lt_b))
}

pub(crate) fn verify_hl_resting_cancel_terminal(
    identity: &crate::live_hedge::IocIdentity<'_>,
    cancel_res: Result<Vec<self::hyperliquid::ExecutionStatus>>,
    lookup: &self::hyperliquid::OrderLookup,
) -> Result<Decimal> {
    let cancel_err = cancel_res.err().map(|e| format!("{e:#}"));
    let client_id = identity.cloid;
    let located = match lookup {
        self::hyperliquid::OrderLookup::Found(loc) => loc,
        self::hyperliquid::OrderLookup::Unknown => match cancel_err {
            Some(err) => {
                bail!(
                    "HL resting cancel failed ({err}) and lookup for {client_id} returned Unknown"
                )
            }
            None => bail!("HL resting order {client_id} lookup returned Unknown after cancel"),
        },
    };
    match crate::live_hedge::classify_lookup(identity, located)? {
        crate::live_hedge::LookupOutcome::Terminal { filled, .. } => Ok(filled),
        crate::live_hedge::LookupOutcome::Open { oid } => match cancel_err {
            Some(err) => bail!(
                "HL resting cancel failed ({err}) and order {client_id} (oid={oid}) remains open"
            ),
            None => bail!("HL resting order {client_id} (oid={oid}) remains open after cancel"),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::exchanges::hyperliquid::{LocatedOrder, OpenOrder, OrderLookup};

    fn d(s: &str) -> Decimal {
        s.parse().unwrap()
    }

    #[test]
    fn hl_resting_cancel_requires_verified_terminal_lookup() {
        let ord = |sz: &str| OpenOrder {
            coin: "xyz:NVDA".into(),
            side: "B".into(),
            limit_px: "100.0".into(),
            sz: sz.into(),
            oid: 42,
            timestamp: 10_000,
            cloid: Some("el-1".into()),
            original_size: Some("2.0".into()),
        };
        let mk = |st: &str, sz: &str| {
            OrderLookup::Found(LocatedOrder {
                order: ord(sz),
                status: st.into(),
                status_timestamp: 10_005,
            })
        };
        let ident = crate::live_hedge::IocIdentity {
            cloid: "el-1",
            coin: "xyz:NVDA",
            is_buy: true,
            size: d("2.0"),
            limit_price: d("100.0"),
            sent_at_ms: 10_000,
        };
        assert!(
            verify_hl_resting_cancel_terminal(&ident, Ok(vec![]), &OrderLookup::Unknown).is_err()
        );
        assert!(
            verify_hl_resting_cancel_terminal(
                &ident,
                Err(anyhow::anyhow!("502")),
                &mk("open", "2.0")
            )
            .is_err()
        );
        assert_eq!(
            verify_hl_resting_cancel_terminal(&ident, Ok(vec![]), &mk("canceled", "1.5")).unwrap(),
            d("0.5")
        );
    }
}
