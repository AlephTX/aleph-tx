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
use rust_decimal::prelude::ToPrimitive;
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
pub(in crate::runtime::runners) struct LighterMarketDetail {
    pub(in crate::runtime::runners) market_id: i64,
    pub(in crate::runtime::runners) symbol: String,
    pub(in crate::runtime::runners) market_type: String,
    pub(in crate::runtime::runners) status: String,
    pub(in crate::runtime::runners) size_decimals: u8,
    pub(in crate::runtime::runners) price_decimals: u8,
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

pub(in crate::runtime::runners) use crate::exchanges::lighter::account::{
    AccountSummaries as LighterAccountsResp, AccountSummary as LighterAccountEntry,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::runtime::runners) struct L1IsolationCheck {
    pub(in crate::runtime::runners) isolated: bool,
    pub(in crate::runtime::runners) warning: Option<String>,
}

pub(crate) struct LiveHandles {
    pub(crate) cfg: EntropyLighterConfig,
    pub(crate) hl_account: String,
    pub(crate) hl_user_abstraction: Option<String>,
    pub(crate) hl_initial_time_ms: u64,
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
    pub(crate) lighter_margin_used_usd: Option<f64>,
    pub(crate) lighter_account_type: Option<i64>,
    pub(crate) lighter_transaction_time: u64,
    pub(crate) shm_verified: bool,
    pub(crate) flat_start_verified: bool,
    pub(crate) ws: super::ws_state::EntropyLighterWsBundle,
}

pub(crate) fn parse_networks(network: &str) -> Result<(HlNetwork, LighterDomain)> {
    match network {
        "mainnet" => Ok((HlNetwork::Mainnet, LighterDomain::CoreMainnet)),
        "testnet" => Ok((HlNetwork::Testnet, LighterDomain::CoreTestnet)),
        other => bail!("unsupported network '{other}'"),
    }
}

pub(in crate::runtime::runners) async fn resolve_lighter_market_detail(
    client: &reqwest::Client,
    base_url: &str,
    cfg: &EntropyLighterConfig,
    waf_breaker: Option<&crate::exchanges::lighter::rest_guard::RestWafCircuitBreaker>,
    now_ms: u64,
) -> Result<LighterMarketDetail> {
    if let Some(ref prec) = cfg.lighter_static_precision {
        prec.validate(Some(&cfg.lighter_symbol))?;
        return Ok(LighterMarketDetail {
            market_id: cfg.lighter_market_id,
            symbol: prec.symbol.clone(),
            market_type: "perp".to_owned(),
            status: "active".to_owned(),
            size_decimals: prec.size_decimals,
            price_decimals: prec.price_decimals,
        });
    }
    if let Some(breaker) = waf_breaker {
        breaker.ensure_rest_allowed()?;
    }
    let url = format!(
        "{base_url}/api/v1/orderBookDetails?market_id={}",
        cfg.lighter_market_id
    );
    let resp: LighterMarketDetailsResp =
        super::ws_state::get_json_waf_aware(client, &url, waf_breaker, now_ms).await?;
    let detail = resp
        .order_book_details
        .into_iter()
        .find(|m| m.market_id == cfg.lighter_market_id)
        .with_context(|| format!("Lighter Core market {} not found", cfg.lighter_market_id))?;
    ensure!(
        detail.market_type == "perp" && detail.status == "active",
        "Lighter Core market {} ({}) is not an active perp (type={}, status={})",
        cfg.lighter_market_id,
        detail.symbol,
        detail.market_type,
        detail.status
    );
    Ok(detail)
}

pub(in crate::runtime::runners) async fn fetch_lighter_book_waf_aware<C: Clock>(
    client: &reqwest::Client,
    base_url: &str,
    market_id: i64,
    waf_breaker: Option<&crate::exchanges::lighter::rest_guard::RestWafCircuitBreaker>,
    now_ms: u64,
    clock: &C,
) -> Result<NormalizedLegBook> {
    let url = format!("{base_url}/api/v1/orderBookOrders?market_id={market_id}&limit=5");
    let resp: LighterOrderBookOrdersResp =
        crate::exchanges::lighter::rest_guard::get_json_waf_aware(
            client,
            &url,
            &[("cache-control", "no-cache")],
            waf_breaker,
            now_ms,
        )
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
    hyperliquid::parse_hl_market_position_rows(&state.asset_positions, coin)
}

pub(in crate::runtime::runners) fn parse_lighter_equity(
    entry: &LighterAccountEntry,
) -> Result<f64> {
    if let Some(total) = entry.reported_equity()? {
        return Ok(total);
    }
    for raw in [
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

pub(in crate::runtime::runners) fn parse_lighter_margin_used(
    entry: &LighterAccountEntry,
    equity_usd: f64,
) -> Option<f64> {
    if !equity_usd.is_finite() || equity_usd <= 0.0 {
        return None;
    }
    entry
        .available_balance
        .as_deref()
        .and_then(|raw| raw.parse::<f64>().ok())
        .filter(|avail| avail.is_finite() && *avail >= 0.0)
        .map(|avail| (equity_usd - avail).max(0.0))
}

pub(in crate::runtime::runners) fn validate_lighter_core_env_and_l1_isolation(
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
    waf_breaker: Option<&crate::exchanges::lighter::rest_guard::RestWafCircuitBreaker>,
    now_ms: u64,
) -> Result<Option<f64>> {
    let url = format!("{base_url}/api/v1/funding-rates");
    let resp: LighterFundingRatesResp = crate::exchanges::lighter::rest_guard::get_json_waf_aware(
        client,
        &url,
        &[("cache-control", "no-cache")],
        waf_breaker,
        now_ms,
    )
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

#[derive(Debug)]
pub(in crate::runtime::runners) struct FetchedBooks {
    pub(in crate::runtime::runners) books: (NormalizedLegBook, NormalizedLegBook),
    /// REST orderBookOrders supplies no venue timestamp. Its receipt clock still serves execution.
    pub(in crate::runtime::runners) lighter_has_source_time: bool,
}

pub(crate) async fn fetch_live_books_with_lighter_url<C: Clock>(
    shm_feed: &mut Option<ShmBookFeed>,
    handles: &LiveHandles,
    lighter_base_url: &str,
    cfg: &EntropyLighterConfig,
    now_ms: u64,
    clock: &C,
) -> Result<FetchedBooks> {
    if let Some(feed) = shm_feed.as_mut() {
        if let Some((eb, lb)) = feed.read_books(cfg, now_ms) {
            return Ok(FetchedBooks {
                books: (eb, lb),
                lighter_has_source_time: true,
            });
        }
        // Keep consuming raw SHM snapshots when temporarily stale so BasisCore `Hold`s on age
        // without triggering a Lighter REST `/api/v1/orderBookOrders` fallback storm.
        if let Some((eb, lb)) = feed.read_books_raw() {
            return Ok(FetchedBooks {
                books: (eb, lb),
                lighter_has_source_time: true,
            });
        }
    }
    let (hl_b, lt_b) = tokio::try_join!(
        async {
            let b = handles.hl_info.l2_book(&cfg.hl_coin).await?;
            Ok::<_, anyhow::Error>(hl_validated_to_normalized(&b, clock.now_unix_ms()))
        },
        fetch_lighter_book_waf_aware(
            &handles.http,
            lighter_base_url,
            cfg.lighter_market_id,
            Some(&handles.ws.waf_breaker),
            now_ms,
            clock,
        ),
    )?;
    Ok(FetchedBooks {
        books: (hl_b, lt_b),
        lighter_has_source_time: false,
    })
}

pub(crate) async fn fetch_live_books<C: Clock>(
    shm_feed: &mut Option<ShmBookFeed>,
    handles: &LiveHandles,
    cfg: &EntropyLighterConfig,
    now_ms: u64,
    clock: &C,
) -> Result<FetchedBooks> {
    fetch_live_books_with_lighter_url(
        shm_feed,
        handles,
        handles.lighter_domain.rest_url(),
        cfg,
        now_ms,
        clock,
    )
    .await
}

/// Per-leg freshness & BBO sanity check matching `BasisCore::book_problem`.
pub(in crate::runtime::runners) fn is_fresh_leg_book(
    book: &NormalizedLegBook,
    now_ms: u64,
    max_age_ms: u64,
    max_skew_ms: u64,
) -> bool {
    now_ms > 0
        && book.bid_px > Decimal::ZERO
        && book.ask_px > book.bid_px
        && book.bid_sz > Decimal::ZERO
        && book.ask_sz > Decimal::ZERO
        && book.receipt_ms > 0
        && book.receipt_ms <= now_ms
        && now_ms.saturating_sub(book.receipt_ms) <= max_age_ms
        && book.source_ms > 0
        && book.source_ms <= now_ms.saturating_add(max_skew_ms)
        && now_ms.saturating_sub(book.source_ms) <= max_age_ms.saturating_add(max_skew_ms)
}

/// Resolve fresh books per needed leg for shutdown flatten without letting one venue's stale
/// SHM or REST/WAF failure strand flattening an independent healthy leg.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn fetch_fresh_books_for_shutdown_with_lighter_url<C: Clock>(
    shm_feed: &mut Option<ShmBookFeed>,
    handles: &LiveHandles,
    lighter_base_url: &str,
    cfg: &EntropyLighterConfig,
    now_ms: u64,
    need_entropy: bool,
    need_lighter: bool,
    clock: &C,
) -> (
    Option<Result<NormalizedLegBook>>,
    Option<Result<NormalizedLegBook>>,
) {
    let raw_shm = shm_feed.as_mut().and_then(ShmBookFeed::read_books_raw);
    let core_cfg = cfg.to_basis_core_config();
    let fresh_hl = if need_entropy {
        raw_shm
            .as_ref()
            .map(|(eb, _)| eb)
            .filter(|b| {
                is_fresh_leg_book(
                    b,
                    now_ms,
                    core_cfg.max_primary_book_age_ms,
                    core_cfg.max_venue_clock_skew_ms,
                )
            })
            .cloned()
    } else {
        None
    };
    let fresh_lt = if need_lighter {
        raw_shm
            .as_ref()
            .map(|(_, lb)| lb)
            .filter(|b| {
                is_fresh_leg_book(
                    b,
                    now_ms,
                    core_cfg.max_hedge_book_age_ms,
                    core_cfg.max_venue_clock_skew_ms,
                )
            })
            .cloned()
    } else {
        None
    };

    let shm_present = shm_feed.is_some();
    let resolve_e = async {
        if !need_entropy {
            return None;
        }
        if let Some(book) = fresh_hl {
            return Some(Ok(book));
        }
        if shm_present {
            tracing::warn!(
                hl_coin = %cfg.hl_coin,
                "HL SHM book stale or unavailable during shutdown flatten; falling back to HL REST"
            );
        }
        Some(
            handles
                .hl_info
                .l2_book(&cfg.hl_coin)
                .await
                .map(|b| hl_validated_to_normalized(&b, clock.now_unix_ms())),
        )
    };
    let resolve_l = async {
        if !need_lighter {
            return None;
        }
        if let Some(book) = fresh_lt {
            return Some(Ok(book));
        }
        if shm_present {
            tracing::warn!(
                lighter_market_id = cfg.lighter_market_id,
                "Lighter SHM book stale or unavailable during shutdown flatten; falling back to Lighter REST"
            );
        }
        Some(
            fetch_lighter_book_waf_aware(
                &handles.http,
                lighter_base_url,
                cfg.lighter_market_id,
                Some(&handles.ws.waf_breaker),
                now_ms,
                clock,
            )
            .await,
        )
    };

    tokio::join!(resolve_e, resolve_l)
}

pub(crate) struct LiveRefreshSnapshot {
    pub(crate) dex_state: hyperliquid::AccountState,
    pub(crate) hl_equity_usd: f64,
    pub(crate) lt_pos: crate::exchanges::lighter::trading::PositionEvidence,
    pub(crate) lt_equity_usd: f64,
    pub(crate) lt_equity_fresh: bool,
    pub(crate) lt_margin_used_usd: Option<f64>,
}

pub(crate) async fn fetch_live_refresh_snapshot(
    handles: &LiveHandles,
    lighter_trading: &LighterTrading,
    now_ms: u64,
    fallback_lt_equity_usd: f64,
    refresh_lt_equity_rest: bool,
) -> Result<LiveRefreshSnapshot> {
    fetch_live_refresh_snapshot_with_lighter_url(
        handles,
        lighter_trading,
        handles.lighter_domain.rest_url(),
        now_ms,
        fallback_lt_equity_usd,
        refresh_lt_equity_rest,
    )
    .await
}

pub(crate) async fn fetch_live_refresh_snapshot_with_lighter_url(
    handles: &LiveHandles,
    lighter_trading: &LighterTrading,
    lighter_base_url: &str,
    now_ms: u64,
    fallback_lt_equity_usd: f64,
    refresh_lt_equity_rest: bool,
) -> Result<LiveRefreshSnapshot> {
    let cfg = &handles.cfg;
    let lt_acct_url = format!(
        "{lighter_base_url}/api/v1/account?by=index&value={}",
        handles.lighter_creds.account_index()
    );
    let is_unified = matches!(
        handles.hl_user_abstraction.as_deref(),
        Some("unifiedAccount" | "portfolioMargin")
    );
    let lt_acct_fut = async {
        if !refresh_lt_equity_rest || handles.ws.waf_breaker.is_tripped() {
            return Ok::<_, anyhow::Error>(None);
        }
        match super::ws_state::get_json_waf_aware::<LighterAccountsResp>(
            &handles.http,
            &lt_acct_url,
            Some(&handles.ws.waf_breaker),
            now_ms,
        )
        .await
        {
            Ok(resp) => Ok(Some(resp)),
            Err(err) if handles.ws.waf_breaker.observe_error(&err, now_ms) => Ok(None),
            Err(err) => Err(err),
        }
    };
    let (dex_state, hl_eq_dec, lt_pos, lt_acct_opt) = if is_unified {
        let (dex_st, spot_st, lt_pos, lt_acct_opt) = tokio::try_join!(
            handles
                .hl_info
                .account_state_for_dex(&handles.hl_account, &cfg.hl_dex),
            handles
                .hl_info
                .spot_clearinghouse_state(&handles.hl_account),
            handles
                .ws
                .lighter_position_ws_or_rest(lighter_trading, now_ms),
            lt_acct_fut,
        )?;
        let eq = hyperliquid::aggregate_multi_dex_equity_with_unified_spot(
            &dex_st,
            &[(&cfg.hl_dex, &dex_st)],
            Some(&spot_st),
            handles.hl_user_abstraction.as_deref(),
        )?;
        (dex_st, eq, lt_pos, lt_acct_opt)
    } else {
        let (core_st, dex_st, lt_pos, lt_acct_opt) = tokio::try_join!(
            handles.hl_info.account_state(&handles.hl_account),
            handles
                .hl_info
                .account_state_for_dex(&handles.hl_account, &cfg.hl_dex),
            handles
                .ws
                .lighter_position_ws_or_rest(lighter_trading, now_ms),
            lt_acct_fut,
        )?;
        let eq = hyperliquid::aggregate_multi_dex_equity(&core_st, &[(&cfg.hl_dex, &dex_st)])?;
        (dex_st, eq, lt_pos, lt_acct_opt)
    };
    let (lt_equity_usd, lt_equity_fresh, lt_margin_used_usd) = if let Some(lt_acct) = lt_acct_opt {
        let entry = lt_acct.account(handles.lighter_creds.account_index())?;
        let eq = parse_lighter_equity(&entry)?;
        let mu = parse_lighter_margin_used(&entry, eq);
        (eq, true, mu)
    } else {
        (fallback_lt_equity_usd, false, None)
    };
    Ok(LiveRefreshSnapshot {
        dex_state,
        hl_equity_usd: hl_eq_dec.to_f64().unwrap_or(0.0),
        lt_pos,
        lt_equity_usd,
        lt_equity_fresh,
        lt_margin_used_usd,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn shutdown_per_leg_isolation_and_freshness_gate() {
        let fresh = NormalizedLegBook {
            source_ms: 100_000,
            receipt_ms: 100_000,
            bid_px: Decimal::new(990, 1),
            bid_sz: Decimal::ONE,
            ask_px: Decimal::new(995, 1),
            ask_sz: Decimal::ONE,
            bids: vec![],
            asks: vec![],
        };
        assert!(is_fresh_leg_book(&fresh, 100_500, 1_000, 500));
        assert!(!is_fresh_leg_book(&fresh, 105_000, 1_000, 500));

        let hl_coin = EntropyLighterConfig::default().hl_coin;
        let hl_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let hl_addr = hl_listener.local_addr().unwrap();
        let hl_srv = tokio::spawn(async move {
            while let Ok((mut s, _)) = hl_listener.accept().await {
                let mut buf = [0_u8; 1024];
                let _ = tokio::io::AsyncReadExt::read(&mut s, &mut buf).await;
                let body = serde_json::json!({
                    "coin": hl_coin,
                    "time": 1_700_000_000_000_u64,
                    "levels": [[{"px": "101.0", "sz": "5.0", "n": 1}], [{"px": "101.2", "sz": "5.0", "n": 1}]]
                })
                .to_string();
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = tokio::io::AsyncWriteExt::write_all(&mut s, resp.as_bytes()).await;
            }
        });
        let (handles, cfg, _) = super::super::lbug_hardening_tests::build_test_handles(
            format!("http://{hl_addr}"),
            super::super::ws_state::EntropyLighterWsBundle::disabled(),
        );
        handles
            .ws
            .waf_breaker
            .trip("synthetic waf", 1_700_000_000_000);
        let mut no_shm = None;
        let (eb_only, lb_none) = fetch_fresh_books_for_shutdown_with_lighter_url(
            &mut no_shm,
            &handles,
            "http://127.0.0.1:9",
            &cfg,
            1_700_000_000_000,
            true,
            false,
            &aleph_domain::SystemClock,
        )
        .await;
        assert_eq!(eb_only.unwrap().unwrap().bid_px, Decimal::new(1010, 1));
        assert!(lb_none.is_none());

        let (eb_both, lb_both) = fetch_fresh_books_for_shutdown_with_lighter_url(
            &mut no_shm,
            &handles,
            "http://127.0.0.1:9",
            &cfg,
            1_700_000_000_001,
            true,
            true,
            &aleph_domain::SystemClock,
        )
        .await;
        assert_eq!(eb_both.unwrap().unwrap().bid_px, Decimal::new(1010, 1));
        assert!(lb_both.unwrap().is_err());
        hl_srv.abort();
    }

    #[test]
    fn parse_hl_market_position_rejects_duplicate_and_lossy_rows() {
        let mk = |rows: serde_json::Value| -> hyperliquid::AccountState {
            serde_json::from_value(serde_json::json!({
                "marginSummary": {"accountValue": "100", "totalNtlPos": "0", "totalMarginUsed": "0"},
                "assetPositions": rows,
                "withdrawable": "100",
                "time": 1_700_000_000_000_u64
            }))
            .unwrap()
        };
        let dup = mk(serde_json::json!([
            {"position": {"coin": "io:NVDA", "szi": "1.0", "unrealizedPnl": "0"}},
            {"position": {"coin": "io:NVDA", "szi": "2.0", "unrealizedPnl": "0"}}
        ]));
        assert!(parse_hl_market_position(&dup, "io:NVDA").is_err());
        for lossy in ["1e-35", "0.00000000000000000000000000001"] {
            let st = mk(serde_json::json!([
                {"position": {"coin": "io:NVDA", "szi": lossy, "unrealizedPnl": "0"}}
            ]));
            assert!(parse_hl_market_position(&st, "io:NVDA").is_err(), "{lossy}");
        }
    }
}
