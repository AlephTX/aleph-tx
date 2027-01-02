//! Live [`VenuePort`] adapter backed by Lighter Core / Robinhood (`LighterTrading` + optional SHM fast book).
//!
//! Enables [`crate::strategy::pair_basis::PairBasisCoordinator`] Stage 2 multi-venue portfolios
//! pairing Lighter directly with TradeXYZ, Entropy, Arcus, or BULK behind the uniform `VenuePort` trait.

use super::super::adapters::ShmBookPort;
use super::super::{
    OrderTimeInForce, VenueAccountState, VenueMarketSpec, VenueOrderReq, VenueOrderResult,
    VenueOrderStatus, VenuePort,
};
use super::{
    SHARED_REST_BOOK_GUARD, env_val, hydrate_spec_sizing, quantize_price_for_tick,
    quantize_qty_for_step,
};
use crate::exchange::{OrderParams, OrderType, Side as LighterSide};
use crate::exchanges::lighter::trading::{LighterCredentials, LighterDomain, LighterTrading};
use crate::strategy::basis_core::NormalizedLegBook;
use aleph_domain::{Clock, SystemClock};
use anyhow::{Context, Result, bail, ensure};
use async_trait::async_trait;
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;
use serde::Deserialize;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

#[derive(Debug, Deserialize)]
struct LighterOrderBookResp {
    #[serde(default)]
    code: i32,
    #[serde(default)]
    bids: Vec<LighterLevel>,
    #[serde(default)]
    asks: Vec<LighterLevel>,
}

#[derive(Debug, Deserialize)]
struct LighterLevel {
    price: String,
    #[serde(alias = "remaining_base_amount", alias = "size")]
    remaining_base_amount: String,
}

#[derive(Debug, Deserialize)]
struct LighterAccountsResp {
    #[serde(default)]
    code: i32,
    #[serde(default)]
    accounts: Vec<LighterAccountEntry>,
}

#[derive(Debug, Deserialize)]
struct LighterAccountEntry {
    index: i64,
    #[serde(default)]
    collateral: String,
    #[serde(default)]
    available_balance: String,
    #[serde(default)]
    total_asset_value: String,
    #[serde(default)]
    positions: Vec<LighterPosEntry>,
}

#[derive(Debug, Deserialize)]
struct LighterPosEntry {
    market_id: i64,
    #[serde(default)]
    sign: i8,
    #[serde(default)]
    position: String,
}

const MAX_LIGHTER_REST_BODY_BYTES: usize = 1_048_576;

fn parse_f64_or_zero(s: &str) -> f64 {
    s.trim()
        .parse::<f64>()
        .ok()
        .filter(|v| v.is_finite())
        .unwrap_or(0.0)
}

/// Live [`VenuePort`] backed by Lighter Core or Robinhood Chain.
pub struct LighterLivePort {
    spec: VenueMarketSpec,
    market_id: i64,
    account_index: i64,
    domain_label: &'static str,
    base_url: String,
    http: reqwest::Client,
    trading: Option<Arc<LighterTrading>>,
    tick_size: Decimal,
    step_size: Decimal,
    shm: Option<ShmBookPort>,
    max_shm_age_ms: u64,
    meta: super::meta::VenueMetaHandle,
}

impl LighterLivePort {
    pub async fn connect(
        mut spec: VenueMarketSpec,
        env: &BTreeMap<String, String>,
        shm: Option<ShmBookPort>,
        max_shm_age_ms: u64,
        require_signer: bool,
    ) -> Result<Self> {
        spec.validate()?;
        let market_id: i64 = spec
            .market
            .trim()
            .parse::<i64>()
            .ok()
            .or_else(|| env_val(env, &["LIGHTER_MARKET_ID"]).and_then(|v| v.parse().ok()))
            .context("LighterLivePort requires numeric spec.market or LIGHTER_MARKET_ID")?;
        let domain_str = env_val(env, &["LIGHTER_DOMAIN"]).unwrap_or("core");
        let (domain, domain_label) = if domain_str.eq_ignore_ascii_case("robinhood") {
            (LighterDomain::RobinhoodMainnet, "robinhood")
        } else {
            (LighterDomain::CoreMainnet, "core")
        };
        let base_url = env_val(env, &["LIGHTER_API_URL"])
            .unwrap_or_else(|| domain.rest_url())
            .trim_end_matches('/')
            .to_owned();
        let http = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(5))
            .build()?;

        let (trading, account_index) = if env_val(env, &["LIGHTER_API_PRIVATE_KEY"]).is_some() {
            let creds = LighterCredentials::from_env(|k| env.get(k).cloned())?;
            ensure!(
                creds.domain()? == domain,
                "Lighter credentials domain mismatch for {domain_label}"
            );
            let mut client = LighterTrading::with_credentials(market_id, creds).await?;
            if let Some(hw_dir) = env_val(env, &["LIGHTER_NONCE_HIGH_WATER_DIR"]) {
                client = client.with_nonce_high_water_dir(PathBuf::from(hw_dir))?;
            }
            let acct_idx = client.account_index();
            (Some(Arc::new(client)), acct_idx)
        } else {
            ensure!(
                !require_signer,
                "missing LIGHTER_API_PRIVATE_KEY for live LighterLivePort"
            );
            let acct_idx: i64 = env_val(env, &["LIGHTER_ACCOUNT_INDEX"])
                .context("missing LIGHTER_ACCOUNT_INDEX for read-only LighterLivePort")?
                .parse()
                .context("invalid LIGHTER_ACCOUNT_INDEX")?;
            (None, acct_idx)
        };

        let step_size = if spec.step_size > Decimal::ZERO {
            spec.step_size
        } else {
            Decimal::new(1, 4)
        };
        let tick_size = Decimal::new(1, 2);
        hydrate_spec_sizing(&mut spec, step_size, None);
        let seed_ms = SystemClock.now_unix_ms();
        let initial_seed = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            super::meta::fetch_lighter_funding_map(&http, &base_url, seed_ms),
        )
        .await
        .ok()
        .and_then(Result::ok)
        .map(|map| (map, seed_ms));
        let meta = super::meta::lighter_meta_handle(
            &http,
            &base_url,
            domain_label,
            market_id,
            initial_seed,
            true,
        );
        Ok(Self {
            spec,
            market_id,
            account_index,
            domain_label,
            base_url,
            http,
            trading,
            tick_size,
            step_size,
            shm,
            max_shm_age_ms,
            meta,
        })
    }

    pub(crate) fn account_index(&self) -> i64 {
        self.account_index
    }

    pub(crate) fn domain_label(&self) -> &'static str {
        self.domain_label
    }

    pub fn has_signer(&self) -> bool {
        self.trading.is_some()
    }

    async fn fetch_rest_book(&self, now_ms: u64) -> Result<NormalizedLegBook> {
        let url = format!(
            "{}/api/v1/orderBookOrders?market_id={}&limit=5",
            self.base_url, self.market_id
        );
        let http_resp = self
            .http
            .get(&url)
            .send()
            .await
            .context("Lighter orderBookOrders request")?;
        let resp: LighterOrderBookResp =
            crate::transport::http_rest::check_bounded_response_waf_and_json(
                http_resp,
                &url,
                MAX_LIGHTER_REST_BODY_BYTES,
            )
            .await
            .context("Lighter orderBookOrders parse")?;
        ensure!(
            resp.code == 0 || resp.code == 200,
            "Lighter orderBookOrders returned code {}",
            resp.code
        );
        let best_bid = resp.bids.first().context("Lighter book missing bids")?;
        let best_ask = resp.asks.first().context("Lighter book missing asks")?;
        let bid_px: Decimal = best_bid.price.trim().parse().context("Lighter bid px")?;
        let bid_sz: Decimal = best_bid
            .remaining_base_amount
            .trim()
            .parse()
            .context("Lighter bid sz")?;
        let ask_px: Decimal = best_ask.price.trim().parse().context("Lighter ask px")?;
        let ask_sz: Decimal = best_ask
            .remaining_base_amount
            .trim()
            .parse()
            .context("Lighter ask sz")?;
        NormalizedLegBook::from_l1(now_ms, now_ms, bid_px, bid_sz, ask_px, ask_sz)
    }

    async fn fetch_account_raw(&self, now_ms: u64) -> Result<VenueAccountState> {
        let url = format!(
            "{}/api/v1/account?by=index&value={}",
            self.base_url, self.account_index
        );
        let http_resp = self
            .http
            .get(&url)
            .send()
            .await
            .context("Lighter account request")?;
        let resp: LighterAccountsResp =
            crate::transport::http_rest::check_bounded_response_waf_and_json(
                http_resp,
                &url,
                MAX_LIGHTER_REST_BODY_BYTES,
            )
            .await
            .context("Lighter account parse")?;
        ensure!(
            resp.code == 0 || resp.code == 200,
            "Lighter account returned code {}",
            resp.code
        );
        let entry = resp
            .accounts
            .into_iter()
            .find(|a| a.index == self.account_index)
            .with_context(|| format!("Lighter account {} missing", self.account_index))?;
        let equity_usd = {
            let total = parse_f64_or_zero(&entry.total_asset_value);
            if total > 0.0 {
                total
            } else {
                parse_f64_or_zero(&entry.collateral)
            }
        };
        let available_margin_usd = parse_f64_or_zero(&entry.available_balance);
        let mut position_qty = Decimal::ZERO;
        for pos in entry.positions {
            if pos.market_id == self.market_id {
                let raw: Decimal = pos
                    .position
                    .trim()
                    .parse()
                    .context("Lighter position decimal")?;
                position_qty = if pos.sign < 0 { -raw.abs() } else { raw.abs() };
                break;
            }
        }
        let open_orders_count = if let Some(trading) = &self.trading {
            trading.get_active_orders().await?.len()
        } else {
            0
        };
        Ok(VenueAccountState {
            equity_usd,
            available_margin_usd,
            position_qty,
            open_orders_count,
            observed_at_ms: now_ms,
            is_authoritative: true,
        })
    }
}

#[async_trait]
impl VenuePort for LighterLivePort {
    fn requires_shutdown_journal(&self) -> bool {
        true
    }

    fn spec(&self) -> &VenueMarketSpec {
        &self.spec
    }

    fn authoritative_step_size(&self) -> Option<Decimal> {
        (self.step_size > Decimal::ZERO).then_some(self.step_size)
    }

    async fn fetch_book(&self, now_ms: u64) -> Result<NormalizedLegBook> {
        if let Some(shm) = &self.shm
            && let Some(book) = shm.try_read_fresh(now_ms, Some(self.max_shm_age_ms))
        {
            return Ok(book);
        }
        SHARED_REST_BOOK_GUARD
            .fetch_book(&self.base_url, || self.fetch_rest_book(now_ms))
            .await
    }

    async fn fetch_account(&self, now_ms: u64) -> Result<VenueAccountState> {
        self.fetch_account_raw(now_ms).await
    }

    async fn fetch_account_since(
        &self,
        now_ms: u64,
        _min_fresh_at: Instant,
    ) -> Result<VenueAccountState> {
        self.fetch_account_raw(now_ms).await
    }

    async fn submit_order(&self, req: &VenueOrderReq) -> Result<VenueOrderResult> {
        self.submit_with_journal(req, &mut |_, _| Ok(())).await
    }

    async fn submit_with_journal(
        &self,
        req: &VenueOrderReq,
        before_send: &mut super::super::BeforeSend<'_>,
    ) -> Result<VenueOrderResult> {
        let trading = self
            .trading
            .as_ref()
            .context("LighterLivePort is read-only (no LIGHTER_API_PRIVATE_KEY configured)")?;
        let px = quantize_price_for_tick(req.limit_price, self.tick_size, req.is_buy);
        if px <= Decimal::ZERO {
            return Ok(VenueOrderResult {
                client_order_id: req.client_order_id.clone(),
                exchange_order_id: None,
                status: VenueOrderStatus::Rejected,
                filled_qty: Decimal::ZERO,
                avg_fill_price: None,
                reason: Some("quantized_price_zero".to_owned()),
            });
        }
        let qty = quantize_qty_for_step(req.qty, self.step_size);
        if qty <= Decimal::ZERO {
            return Ok(VenueOrderResult {
                client_order_id: req.client_order_id.clone(),
                exchange_order_id: None,
                status: VenueOrderStatus::Rejected,
                filled_qty: Decimal::ZERO,
                avg_fill_price: None,
                reason: Some("quantized_qty_zero".to_owned()),
            });
        }
        let (px_f, qty_f) = (
            px.to_f64().context("Lighter price f64")?,
            qty.to_f64().context("Lighter qty f64")?,
        );
        let actual = VenueOrderReq {
            qty,
            limit_price: px,
            ..req.clone()
        };
        let mkt_u32 = u32::try_from(self.market_id).ok();
        before_send(&actual, mkt_u32)?;
        let order_type = match req.tif {
            OrderTimeInForce::Ioc => OrderType::Ioc,
            OrderTimeInForce::PostOnly => OrderType::PostOnly,
            OrderTimeInForce::Gtc => OrderType::Limit,
        };
        let params = OrderParams {
            side: if req.is_buy {
                LighterSide::Buy
            } else {
                LighterSide::Sell
            },
            size: qty_f,
            price: px_f,
            order_type,
            reduce_only: req.reduce_only,
        };
        match trading.place_order(params).await {
            Ok(res) => {
                // Lighter sendTx returns only a tx_hash + coi; IOC fills require authoritative
                // reconciliation while PostOnly/GTC transition to Resting for active supervision.
                let status = match req.tif {
                    OrderTimeInForce::Ioc => VenueOrderStatus::UncertainTimeout,
                    OrderTimeInForce::PostOnly | OrderTimeInForce::Gtc => VenueOrderStatus::Resting,
                };
                Ok(VenueOrderResult {
                    client_order_id: req.client_order_id.clone(),
                    exchange_order_id: Some(res.client_order_index.to_string()),
                    status,
                    filled_qty: Decimal::ZERO,
                    avg_fill_price: None,
                    reason: Some(format!("lighter_tx:{}", res.tx_hash)),
                })
            }
            Err(err) => Ok(VenueOrderResult {
                client_order_id: req.client_order_id.clone(),
                exchange_order_id: None,
                status: VenueOrderStatus::UncertainTimeout,
                filled_qty: Decimal::ZERO,
                avg_fill_price: None,
                reason: Some(err.to_string()),
            }),
        }
    }

    async fn cancel_all(&self) -> Result<usize> {
        let trading = self
            .trading
            .as_ref()
            .context("LighterLivePort is read-only (no LIGHTER_API_PRIVATE_KEY configured)")?;
        let n = trading.cancel_all().await?;
        Ok(n as usize)
    }

    async fn cancel_order(
        &self,
        _client_order_id: &str,
        exchange_order_id: Option<&str>,
    ) -> Result<()> {
        let trading = self
            .trading
            .as_ref()
            .context("LighterLivePort is read-only")?;
        if let Some(oid) = exchange_order_id
            && let Ok(idx) = oid.parse::<i64>()
        {
            return trading.cancel_order(idx).await;
        }
        bail!("LighterLivePort::cancel_order requires numeric exchange_order_id")
    }

    async fn shutdown_open_orders_absent_since(
        &self,
        _now_ms: u64,
        _min_fresh_at: Instant,
    ) -> Result<usize> {
        let trading = self
            .trading
            .as_ref()
            .context("LighterLivePort read-only shutdown order proof unavailable")?;
        let open = trading.get_active_orders().await?;
        ensure!(
            open.is_empty(),
            "Lighter market {} still has {} open orders during shutdown verification",
            self.market_id,
            open.len()
        );
        Ok(0)
    }

    fn has_price_quantizer(&self) -> bool {
        self.tick_size > Decimal::ZERO
    }

    fn price_tick_at(&self, _price: Decimal) -> Option<Decimal> {
        (self.tick_size > Decimal::ZERO).then_some(self.tick_size)
    }

    fn has_fast_book_feed(&self) -> bool {
        self.shm.is_some()
    }

    fn try_read_fast_book(&self, now_ms: u64) -> Option<NormalizedLegBook> {
        self.shm
            .as_ref()?
            .try_read_fresh(now_ms, Some(self.max_shm_age_ms))
    }

    fn try_read_funding_sample(&self, now_ms: u64) -> Option<super::super::VenueLegFundingSample> {
        self.meta.try_read_funding(now_ms)
    }
}

#[cfg(test)]
mod tests {
    use super::super::verification::tests::mock_exchange;
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn lighter_live_port_fetches_book_account_and_quantizes_fail_closed() {
        let url = mock_exchange(|path, _| match path {
            p if p.starts_with("/api/v1/orderBookOrders") => json!({
                "code": 200,
                "bids": [{"price": "145.10", "remaining_base_amount": "5.5"}],
                "asks": [{"price": "145.20", "remaining_base_amount": "4.2"}]
            }),
            p if p.starts_with("/api/v1/account") => json!({
                "code": 200,
                "accounts": [{
                    "index": 77,
                    "collateral": "1200.50",
                    "available_balance": "980.25",
                    "total_asset_value": "1210.75",
                    "positions": [{"market_id": 15, "sign": -1, "position": "2.5"}]
                }]
            }),
            _ => json!({"code": 404}),
        })
        .await;

        let spec: VenueMarketSpec = serde_json::from_value(json!({
            "venue": "lighter",
            "market": "15",
            "maker_fee_bps": 0.0,
            "taker_fee_bps": 0.0
        }))
        .unwrap();
        let port = LighterLivePort {
            spec,
            market_id: 15,
            account_index: 77,
            domain_label: "core",
            base_url: url,
            http: reqwest::Client::new(),
            trading: None,
            tick_size: Decimal::new(5, 2),
            step_size: Decimal::new(1, 2),
            shm: None,
            max_shm_age_ms: 0,
            meta: super::super::meta::VenueMetaHandle::empty("15", "lighter:core"),
        };
        let book = port.fetch_book(1_700_000_000_000).await.unwrap();
        assert_eq!(book.bid_px, Decimal::new(14510, 2));
        assert_eq!(book.ask_px, Decimal::new(14520, 2));

        let acct = port.fetch_account(1_700_000_000_000).await.unwrap();
        assert!((acct.equity_usd - 1210.75).abs() < 1e-9);
        assert!((acct.available_margin_usd - 980.25).abs() < 1e-9);
        assert_eq!(acct.position_qty, Decimal::new(-25, 1));
        assert!(port.has_price_quantizer());
        assert_eq!(port.quantize_limit_price(Decimal::new(2, 2), true), None);
        assert_eq!(
            port.quantize_limit_price(Decimal::new(10003, 2), false),
            Some(Decimal::new(10005, 2))
        );
    }

    #[tokio::test]
    async fn lighter_live_port_surfaces_waf_challenge_on_book_and_account() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            for _ in 0..2 {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut buf = [0u8; 1024];
                let _ = stream.read(&mut buf).await;
                let body = "<html>challenge</html>";
                let resp = format!(
                    "HTTP/1.1 202 Accepted\r\nx-amzn-waf-action: challenge\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(resp.as_bytes()).await;
            }
        });

        let spec: VenueMarketSpec = serde_json::from_value(json!({
            "venue": "lighter",
            "market": "15",
            "maker_fee_bps": 0.0,
            "taker_fee_bps": 0.0
        }))
        .unwrap();
        let port = LighterLivePort {
            spec,
            market_id: 15,
            account_index: 77,
            domain_label: "core",
            base_url: format!("http://{addr}"),
            http: reqwest::Client::new(),
            trading: None,
            tick_size: Decimal::new(5, 2),
            step_size: Decimal::new(1, 2),
            shm: None,
            max_shm_age_ms: 0,
            meta: super::super::meta::VenueMetaHandle::empty("15", "lighter:core"),
        };

        let book_err = port.fetch_book(1_700_000_000_000).await.unwrap_err();
        assert!(
            format!("{book_err:#}").contains("awswaf challenge"),
            "unexpected book error: {book_err:#}"
        );
        let acct_err = port.fetch_account(1_700_000_000_000).await.unwrap_err();
        assert!(
            format!("{acct_err:#}").contains("awswaf challenge"),
            "unexpected account error: {acct_err:#}"
        );
        server.await.unwrap();
    }
}
