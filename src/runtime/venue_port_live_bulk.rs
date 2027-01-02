//! Live [`VenuePort`] adapter backed by BULK Exchange (`BulkInfo` + optional signed `BulkTrading`).

use super::{
    SHARED_REST_BOOK_GUARD, TtlAccountCache, VerificationReads, env_val, hydrate_spec_sizing,
    quantize_price_for_tick, quantize_qty_for_step,
};
use crate::exchanges::bulk::{
    BulkFullAccount, BulkInfo, BulkLimitOrder, BulkNetwork, BulkOrderReceipt, BulkOrderStatus,
    BulkSigner, BulkTimeInForce, BulkTrading, Market as BulkMarket,
};
use crate::runtime::venue_port::adapters::ShmBookPort;
use crate::runtime::venue_port::{
    OrderTimeInForce, VenueAccountState, VenueMarketSpec, VenueOrderReq, VenueOrderResult,
    VenueOrderStatus, VenuePort,
};
use crate::strategy::basis_core::NormalizedLegBook;
use anyhow::{Context, Result, ensure};
use async_trait::async_trait;
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex as StdMutex, OnceLock};
use std::time::{Duration, Instant};
use tokio::sync::Mutex as AsyncMutex;

type BulkTradingKey = (String, String, String);
type BulkMarketsCache = BTreeMap<String, (Instant, Vec<BulkMarket>)>;

static VERIFY_BULK: VerificationReads<String, BulkFullAccount> = VerificationReads::new();
static SHARED_BULK_ACCOUNT_SNAP: TtlAccountCache<String, BulkFullAccount> = TtlAccountCache::new();
static SHARED_BULK_MARKETS: OnceLock<AsyncMutex<BulkMarketsCache>> = OnceLock::new();
static SHARED_BULK_TRADING: OnceLock<StdMutex<BTreeMap<BulkTradingKey, Arc<BulkTrading>>>> =
    OnceLock::new();

const BULK_MARKETS_CACHE_TTL: Duration = Duration::from_secs(60);
const BULK_ACCOUNT_SNAP_TTL: Duration = Duration::from_millis(1_500);

fn invalidate_bulk_account_cache(account_pubkey: &str) {
    SHARED_BULK_ACCOUNT_SNAP.invalidate(&account_pubkey.to_owned());
}

async fn cached_bulk_markets(info: &BulkInfo, api_key: &str) -> Result<Vec<BulkMarket>> {
    let cache = SHARED_BULK_MARKETS.get_or_init(|| AsyncMutex::new(BTreeMap::new()));
    let mut g = cache.lock().await;
    if let Some((ts, mkts)) = g.get(api_key)
        && ts.elapsed() < BULK_MARKETS_CACHE_TTL
    {
        return Ok(mkts.clone());
    }
    let mkts = info.markets().await?;
    g.insert(api_key.to_owned(), (Instant::now(), mkts.clone()));
    Ok(mkts)
}

async fn shared_bulk_trading(
    account_pubkey: &str,
    priv_key: &str,
    api_override: Option<String>,
) -> Result<Arc<BulkTrading>> {
    let api_key = api_override.clone().unwrap_or_default();
    let digest = hex::encode(Sha256::digest(priv_key.as_bytes()));
    let key = (api_key, account_pubkey.to_owned(), digest);
    if let Some(existing) = SHARED_BULK_TRADING
        .get_or_init(|| StdMutex::new(BTreeMap::new()))
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&key)
        .cloned()
    {
        return Ok(existing);
    }
    let signer = BulkSigner::from_encoded(priv_key, BulkNetwork::Mainnet)?;
    let client = Arc::new(BulkTrading::new(
        account_pubkey.to_owned(),
        signer,
        api_override,
    )?);
    let _ = client.verify_signer_authorized().await?;
    let mut g = SHARED_BULK_TRADING
        .get_or_init(|| StdMutex::new(BTreeMap::new()))
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    Ok(Arc::clone(g.entry(key).or_insert(client)))
}

/// Classify a BULK order receipt fail-closed: Resting and contradictory fills halt for reconcile.
pub(crate) fn classify_bulk_order_receipt(
    client_order_id: &str,
    expected_qty: Decimal,
    receipt: BulkOrderReceipt,
) -> VenueOrderResult {
    match receipt.status {
        BulkOrderStatus::Filled => {
            if expected_qty <= Decimal::ZERO
                || receipt.filled_qty <= Decimal::ZERO
                || receipt.filled_qty > expected_qty
                || receipt.avg_price.is_some_and(|p| p <= Decimal::ZERO)
            {
                return VenueOrderResult {
                    client_order_id: client_order_id.to_owned(),
                    exchange_order_id: receipt.order_id,
                    status: VenueOrderStatus::UncertainTimeout,
                    filled_qty: Decimal::ZERO,
                    avg_fill_price: None,
                    reason: Some("bulk_contradictory_filled_receipt".to_owned()),
                };
            }
            let status = if receipt.filled_qty == expected_qty {
                VenueOrderStatus::Filled
            } else {
                VenueOrderStatus::PartialFill
            };
            VenueOrderResult {
                client_order_id: client_order_id.to_owned(),
                exchange_order_id: receipt.order_id,
                status,
                filled_qty: receipt.filled_qty,
                avg_fill_price: receipt.avg_price,
                reason: receipt.reason,
            }
        }
        BulkOrderStatus::Rejected => VenueOrderResult {
            client_order_id: client_order_id.to_owned(),
            exchange_order_id: receipt.order_id,
            status: VenueOrderStatus::Rejected,
            filled_qty: Decimal::ZERO,
            avg_fill_price: None,
            reason: receipt.reason,
        },
        BulkOrderStatus::Resting => VenueOrderResult {
            client_order_id: client_order_id.to_owned(),
            exchange_order_id: receipt.order_id,
            status: VenueOrderStatus::UncertainTimeout,
            filled_qty: Decimal::ZERO,
            avg_fill_price: None,
            reason: receipt
                .reason
                .or_else(|| Some("bulk_resting_order_requires_reconcile".to_owned())),
        },
        BulkOrderStatus::Uncertain => VenueOrderResult {
            client_order_id: client_order_id.to_owned(),
            exchange_order_id: receipt.order_id,
            status: VenueOrderStatus::UncertainTimeout,
            filled_qty: Decimal::ZERO,
            avg_fill_price: None,
            reason: receipt.reason,
        },
    }
}

/// Live [`VenuePort`] backed by BULK Exchange (`BulkInfo` + optional signed `BulkTrading`).
pub struct BulkLivePort {
    spec: VenueMarketSpec,
    info: BulkInfo,
    account_pubkey: String,
    trading: Option<Arc<BulkTrading>>,
    tick_size: Decimal,
    step_size: Decimal,
    shm: Option<ShmBookPort>,
    max_shm_age_ms: u64,
}

impl BulkLivePort {
    async fn cancel_market(&self, sweep: Option<(u64, Instant)>) -> Result<usize> {
        let trading = self
            .trading
            .as_ref()
            .context("BulkLivePort is read-only (no BULK_PRIVATE_KEY configured)")?;
        let count = if let Some((now, fence)) = sweep {
            self.fetch_account_since(now, fence)
                .await?
                .open_orders_count
        } else {
            trading
                .full_account()
                .await?
                .open_orders_for(&self.spec.market)
        };
        invalidate_bulk_account_cache(&self.account_pubkey);
        // BULK requires its own explicit cancellation ACK even for an empty listing.
        let res = trading
            .cancel_all(std::slice::from_ref(&self.spec.market))
            .await;
        invalidate_bulk_account_cache(&self.account_pubkey);
        res?;
        Ok(count)
    }

    pub async fn connect(
        spec: VenueMarketSpec,
        env: &BTreeMap<String, String>,
        shm: Option<ShmBookPort>,
        max_shm_age_ms: u64,
        require_signer: bool,
    ) -> Result<Self> {
        spec.validate()?;
        let account_pubkey = env_val(
            env,
            &[
                "BULK_ACCOUNT_PUBKEY",
                "BULK_PUBKEY",
                "ALEPH_MONITOR_BULK_PUBKEY",
            ],
        )
        .context("missing BULK_ACCOUNT_PUBKEY / ALEPH_MONITOR_BULK_PUBKEY")?
        .to_owned();
        let api_override = env_val(env, &["BULK_API_URL"]).map(str::to_owned);
        let api_key = api_override.clone().unwrap_or_default();
        let info = BulkInfo::with_base(api_override.clone())?;
        let markets = cached_bulk_markets(&info, &api_key).await?;
        let mkt = markets
            .into_iter()
            .find(|m| m.symbol == spec.market)
            .with_context(|| format!("BULK market {} not found", spec.market))?;
        ensure!(
            mkt.status == "TRADING",
            "BULK market {} status is {}",
            spec.market,
            mkt.status
        );
        let trading = if let Some(priv_key) = env_val(
            env,
            &[
                "BULK_PRIVATE_KEY",
                "BULK_API_PRIVATE_KEY",
                "BULK_SIGNER_PRIVATE_KEY",
            ],
        ) {
            Some(shared_bulk_trading(&account_pubkey, priv_key, api_override).await?)
        } else {
            ensure!(
                !require_signer,
                "missing BULK_PRIVATE_KEY for live BULK signing"
            );
            None
        };
        let mut spec = spec;
        hydrate_spec_sizing(&mut spec, mkt.size_increment, None);
        if let Some(min_ntl) = mkt.min_notional.to_f64()
            && min_ntl.is_finite()
            && min_ntl > 0.0
        {
            spec.min_order_notional_usd = spec.min_order_notional_usd.max(min_ntl);
        }
        Ok(Self {
            spec,
            info,
            account_pubkey,
            trading,
            tick_size: mkt.tick_size,
            step_size: mkt.size_increment,
            shm,
            max_shm_age_ms,
        })
    }

    pub(crate) fn account_pubkey(&self) -> &str {
        &self.account_pubkey
    }
    #[cfg(test)]
    pub(super) fn for_test(
        spec: VenueMarketSpec,
        info: BulkInfo,
        account_pubkey: String,
        trading: Option<Arc<BulkTrading>>,
    ) -> Self {
        Self {
            spec,
            info,
            account_pubkey,
            trading,
            tick_size: Decimal::new(1, 2),
            step_size: Decimal::new(1, 2),
            shm: None,
            max_shm_age_ms: 0,
        }
    }

    pub fn has_signer(&self) -> bool {
        self.trading.is_some()
    }

    async fn full_account(&self) -> Result<BulkFullAccount> {
        crate::order_budget::rest_load::bulk_req(1);
        match &self.trading {
            Some(t) => t.full_account().await,
            None => self.info.full_account(&self.account_pubkey).await,
        }
    }

    pub(super) async fn lookup_recovery(
        &self,
        _req: &VenueOrderReq,
        oid: Option<&str>,
    ) -> Result<super::super::RecoveryLookup> {
        let acct = self.full_account().await?;
        if acct.unattributed_open_orders > 0
            || oid.is_some_and(|id| acct.has_open_order_id(&self.spec.market, id))
        {
            return Ok(super::super::RecoveryLookup::Inconclusive);
        }
        Ok(super::super::RecoveryLookup::Unsupported)
    }

    fn project_account(&self, acct: &BulkFullAccount, now_ms: u64) -> VenueAccountState {
        VenueAccountState {
            equity_usd: acct.margin.total_margin,
            available_margin_usd: acct.margin.available_margin,
            position_qty: acct.position_for(&self.spec.market),
            open_orders_count: acct.open_orders_for(&self.spec.market),
            observed_at_ms: now_ms,
            is_authoritative: true,
        }
    }
}

#[async_trait]
impl VenuePort for BulkLivePort {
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
        let bbo = SHARED_REST_BOOK_GUARD
            .fetch_book(self.info.base_url(), || {
                crate::order_budget::rest_load::bulk_req(1);
                self.info.bbo(&self.spec.market)
            })
            .await?;
        let bid = bbo.bid.context("BULK BBO missing bid")?;
        let ask = bbo.ask.context("BULK BBO missing ask")?;
        NormalizedLegBook::from_l1(bbo.timestamp_ms, now_ms, bid.px, bid.sz, ask.px, ask.sz)
    }

    async fn fetch_account(&self, now_ms: u64) -> Result<VenueAccountState> {
        let acct = SHARED_BULK_ACCOUNT_SNAP
            .get_or_fetch(
                self.account_pubkey.clone(),
                BULK_ACCOUNT_SNAP_TTL,
                self.full_account(),
            )
            .await?;
        Ok(self.project_account(&acct, now_ms))
    }

    async fn fetch_account_since(
        &self,
        now_ms: u64,
        min_fresh_at: Instant,
    ) -> Result<VenueAccountState> {
        let (ts, account) = VERIFY_BULK
            .read(
                self.account_pubkey.clone(),
                now_ms,
                min_fresh_at,
                self.full_account(),
            )
            .await
            .context("BULK account verification")?;
        Ok(self.project_account(&account, ts))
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
            .context("BulkLivePort is read-only (no BULK_PRIVATE_KEY configured)")?;
        ensure!(
            req.tif == OrderTimeInForce::Ioc,
            "BulkLivePort currently supports only IOC orders (cancel_order/query_order_terminal not implemented for {:?})",
            req.tif
        );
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
        let order = BulkLimitOrder {
            symbol: self.spec.market.clone(),
            is_buy: req.is_buy,
            price: px,
            size: qty,
            tif: BulkTimeInForce::Ioc,
            reduce_only: req.reduce_only,
            iso: false,
        };
        invalidate_bulk_account_cache(&self.account_pubkey);
        // Local signing/1e8-scaling failure cannot reach the exchange; reject before journaling.
        let prepared = match trading.prepare_limit_order(&order) {
            Ok(p) => p,
            Err(err) => {
                tracing::warn!(market = %self.spec.market, reduce_only = req.reduce_only, qty = %qty, error = %err, "bulk local prepare_limit_order rejected");
                return Ok(VenueOrderResult {
                    client_order_id: req.client_order_id.clone(),
                    exchange_order_id: None,
                    status: VenueOrderStatus::Rejected,
                    filled_qty: Decimal::ZERO,
                    avg_fill_price: None,
                    reason: Some("bulk_local_prepare_failed".to_owned()),
                });
            }
        };
        let actual = VenueOrderReq {
            qty,
            limit_price: px,
            ..req.clone()
        };
        before_send(&actual, None)?;
        let res = trading.submit_prepared_limit_order(prepared).await;
        invalidate_bulk_account_cache(&self.account_pubkey);
        match res {
            Ok(receipt) => Ok(classify_bulk_order_receipt(
                &req.client_order_id,
                qty,
                receipt,
            )),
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
        self.cancel_market(None).await
    }

    async fn cancel_all_since(&self, now_ms: u64, min_fresh_at: Instant) -> Result<usize> {
        self.cancel_market(Some((now_ms, min_fresh_at))).await
    }

    async fn shutdown_open_orders_absent_since(
        &self,
        now_ms: u64,
        min_fresh_at: Instant,
    ) -> Result<usize> {
        let (_, acct) = VERIFY_BULK
            .read(
                self.account_pubkey.clone(),
                now_ms,
                min_fresh_at,
                self.full_account(),
            )
            .await
            .context("BULK shutdown order absence verification")?;
        let open = acct.open_orders_for(&self.spec.market);
        ensure!(
            open == 0,
            "BULK market {} still has {open} open orders during shutdown verification",
            self.spec.market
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
}

#[cfg(test)]
mod tests {
    use super::super::{LiveVenuePort, verification::tests::mock_exchange};
    use super::*;
    use serde_json::json;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    #[tokio::test]
    async fn pair_basis_bulk_cancel_sweep_shares_reads_but_requires_each_ack() {
        let signer = BulkSigner::from_seed_bytes([5; 32], BulkNetwork::Testnet);
        let account = signer.pubkey_base58().to_owned();
        let calls = Arc::new(std::sync::Mutex::new((0, 0)));
        let url = mock_exchange({
            let calls = calls.clone();
            move |path, _| {
                let mut counts = calls.lock().unwrap();
                match path {
                    "/account" => {
                        counts.0 += 1;
                        json!({"margin":{"totalMargin":10,"availableMargin":5},
                               "positions":[], "openOrders":[{"symbol":"FIRST-USD"}]})
                    }
                    "/order" => {
                        counts.1 += 1;
                        if counts.1 == 1 {
                            json!({"status":"ok"})
                        } else {
                            json!({})
                        }
                    }
                    _ => json!(null),
                }
            }
        })
        .await;
        let make = |market: &str| {
            LiveVenuePort::Bulk(BulkLivePort {
                spec: serde_json::from_value(json!({"venue":"bulk","market":market,
                "maker_fee_bps":0,"taker_fee_bps":1}))
                .unwrap(),
                info: BulkInfo::with_base(Some(url.clone())).unwrap(),
                account_pubkey: account.clone(),
                trading: Some(Arc::new(
                    BulkTrading::new(account.clone(), signer.clone(), Some(url.clone())).unwrap(),
                )),
                tick_size: Decimal::ONE,
                step_size: Decimal::ONE,
                shm: None,
                max_shm_age_ms: 0,
            })
        };
        let fence = Instant::now();
        assert_eq!(
            make("FIRST-USD").cancel_all_since(1, fence).await.unwrap(),
            1
        );
        assert!(make("SECOND-USD").cancel_all_since(1, fence).await.is_err());
        assert_eq!(*calls.lock().unwrap(), (1, 2));
    }

    #[tokio::test]
    async fn pair_basis_bulk_verification_projects_markets_and_shares_failures() {
        let account = crate::exchanges::bulk::encode_base58(&[21u8; 32]);
        let count = Arc::new(AtomicUsize::new(0));
        let url = mock_exchange({
            let count = count.clone();
            let account = account.clone();
            move |path, body| {
                assert_eq!(path, "/account");
                assert!(body["user"] == account && body["type"] == "fullAccount");
                let round = count.fetch_add(1, Ordering::Relaxed) + 1;
                if round == 2 {
                    return json!({"margin":{"totalMargin":10,"availableMargin":5}});
                }
                json!({"margin":{"totalMargin":10,"availableMargin":5},
                    "positions":[{"symbol":"FIRST-USD","size":"2"}],
                    "openOrders":[{"order":{"coin":"SECOND"}}]})
            }
        })
        .await;
        let port = |market: &str| {
            LiveVenuePort::Bulk(BulkLivePort {
                spec: serde_json::from_value(json!({"venue":"bulk","market":market,
                "maker_fee_bps":0,"taker_fee_bps":1}))
                .unwrap(),
                info: BulkInfo::with_base(Some(url.clone())).unwrap(),
                account_pubkey: account.clone(),
                trading: None,
                tick_size: Decimal::ONE,
                step_size: Decimal::ONE,
                shm: None,
                max_shm_age_ms: 0,
            })
        };
        let (first, second) = (port("FIRST-USD"), port("SECOND-USD"));
        for round in 1..=3 {
            let fence = Instant::now();
            let (a, b) = tokio::join!(
                first.fetch_account_since(round, fence),
                second.fetch_account_since(round, fence)
            );
            if round == 2 {
                assert!(a.is_err() && b.is_err());
            } else {
                let (a, b) = (a.unwrap(), b.unwrap());
                assert_eq!((a.position_qty, a.open_orders_count), (Decimal::from(2), 0));
                assert_eq!((b.position_qty, b.open_orders_count), (Decimal::ZERO, 1));
            }
        }
        assert_eq!(count.load(Ordering::Relaxed), 3);
    }

    #[tokio::test]
    async fn pair_basis_bulk_submit_rejects_non_ioc_without_send_and_encodes_ioc() {
        let signer = BulkSigner::from_seed_bytes([9; 32], BulkNetwork::Testnet);
        let account = signer.pubkey_base58().to_owned();
        let captured = Arc::new(std::sync::Mutex::new(Vec::<serde_json::Value>::new()));
        let url = mock_exchange({
            let captured = captured.clone();
            move |path, body| {
                assert_eq!(path, "/order");
                captured.lock().unwrap().push(body);
                json!({"status":"ok","response":{"data":{"statuses":[{"filled":{"oid":"bulk-ioc-1","totalSz":"1.23","avgPx":"99.95"}}]}}})
            }
        })
        .await;
        let port = LiveVenuePort::Bulk(BulkLivePort {
            spec: serde_json::from_value(json!({"venue":"bulk","market":"NVDA-USD",
                "maker_fee_bps":0,"taker_fee_bps":3.5}))
            .unwrap(),
            info: BulkInfo::with_base(Some(url.clone())).unwrap(),
            account_pubkey: account.clone(),
            trading: Some(Arc::new(
                BulkTrading::new(account, signer, Some(url)).unwrap(),
            )),
            tick_size: Decimal::new(5, 2), // 0.05
            step_size: Decimal::new(1, 2), // 0.01
            shm: None,
            max_shm_age_ms: 0,
        });

        for tif in [OrderTimeInForce::PostOnly, OrderTimeInForce::Gtc] {
            let mut before_called = false;
            let req = VenueOrderReq {
                client_order_id: "bulk-non-ioc".to_owned(),
                is_buy: true,
                qty: Decimal::new(125, 2),
                limit_price: Decimal::new(10003, 2),
                tif,
                reduce_only: false,
            };
            let err = port
                .submit_with_journal(&req, &mut |_, _| {
                    before_called = true;
                    Ok(())
                })
                .await
                .unwrap_err();
            assert!(err.to_string().contains("only IOC"), "{err}");
            assert!(!before_called, "non-IOC must fail before journaling");
        }
        assert!(
            captured.lock().unwrap().is_empty(),
            "non-IOC orders must perform zero HTTP sends"
        );

        let mut journaled = None;
        let ioc_req = VenueOrderReq {
            client_order_id: "bulk-ioc-ok".to_owned(),
            is_buy: false,
            qty: Decimal::new(1239, 3),         // quantizes down to 1.23
            limit_price: Decimal::new(9997, 2), // sell quantizes up (conservative) to 100.00
            tif: OrderTimeInForce::Ioc,
            reduce_only: true,
        };
        let res = port
            .submit_with_journal(&ioc_req, &mut |actual, _| {
                journaled = Some(actual.clone());
                Ok(())
            })
            .await
            .unwrap();
        assert_eq!(res.status, VenueOrderStatus::Filled);
        assert_eq!(res.filled_qty, Decimal::new(123, 2));
        assert_eq!(res.avg_fill_price, Some(Decimal::new(9995, 2)));
        assert_eq!(res.exchange_order_id.as_deref(), Some("bulk-ioc-1"));
        let actual = journaled.expect("before_send called");
        assert_eq!(actual.qty, Decimal::new(123, 2));
        assert_eq!(actual.limit_price, Decimal::from(100));
        assert!(actual.reduce_only);

        {
            let sent = captured.lock().unwrap();
            assert_eq!(sent.len(), 1);
            let wire = &sent[0]["actions"][0]["l"];
            assert_eq!(wire["c"], "NVDA-USD");
            assert_eq!(wire["b"], false);
            assert_eq!(wire["px"], 100.0);
            assert_eq!(wire["sz"], 1.23);
            assert_eq!(wire["r"], true);
            assert_eq!(wire["tif"], "IOC");
        }

        // Sub-tick BUY quantizing to 0 MUST reject locally BEFORE before_send (zero journal intent).
        let mut zero_px_journaled = false;
        let zero_px_req = VenueOrderReq {
            client_order_id: "bulk-zero-px".to_owned(),
            is_buy: true,
            qty: Decimal::new(100, 2),
            limit_price: Decimal::new(2, 2), // < tick_size 0.05 -> quantizes to 0
            tif: OrderTimeInForce::Ioc,
            reduce_only: false,
        };
        assert!(port.has_price_quantizer());
        assert_eq!(
            port.quantize_limit_price(zero_px_req.limit_price, true),
            None
        );
        let zero_res = port
            .submit_with_journal(&zero_px_req, &mut |_, _| {
                zero_px_journaled = true;
                Ok(())
            })
            .await
            .unwrap();
        assert_eq!(zero_res.status, VenueOrderStatus::Rejected);
        assert_eq!(zero_res.reason.as_deref(), Some("quantized_price_zero"));
        assert!(!zero_px_journaled, "zero quantized price must not journal");
        assert_eq!(captured.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn pair_basis_bulk_shutdown_order_absence_and_recovery_lookup() {
        use super::super::super::RecoveryLookup;
        let acct = crate::exchanges::bulk::encode_base58(&[33u8; 32]);
        let url = mock_exchange(|p, _| {
            assert_eq!(p, "/account");
            json!({"margin":{"totalMargin":100,"availableMargin":80},"positions":[],"openOrders":[{"symbol":"BUSY-USD","oid":"oid-42"}]})
        })
        .await;
        let mk = |m: &str| {
            let spec = serde_json::from_value(
                json!({"venue":"bulk","market":m,"maker_fee_bps":0,"taker_fee_bps":1}),
            )
            .unwrap();
            LiveVenuePort::Bulk(BulkLivePort::for_test(
                spec,
                BulkInfo::with_base(Some(url.clone())).unwrap(),
                acct.clone(),
                None,
            ))
        };
        let (flat, busy, fence) = (mk("FLAT-USD"), mk("BUSY-USD"), Instant::now());
        let ok0 = flat.shutdown_open_orders_absent_since(10, fence).await;
        let err1 = busy.shutdown_open_orders_absent_since(10, fence).await;
        assert_eq!(ok0.unwrap(), 0);
        assert!(err1.is_err());
        let req = VenueOrderReq {
            client_order_id: "c1".into(),
            is_buy: true,
            qty: Decimal::ONE,
            limit_price: Decimal::from(10),
            tif: OrderTimeInForce::Ioc,
            reduce_only: false,
        };
        let ns = aleph_domain::JournalNs(1);
        let r1 = busy.recovery_lookup(&req, Some("oid-42"), 0, ns).await;
        let r2 = flat.recovery_lookup(&req, Some("oid-99"), 0, ns).await;
        assert!(matches!(r1.unwrap(), RecoveryLookup::Inconclusive));
        assert!(matches!(r2.unwrap(), RecoveryLookup::Unsupported));
    }
}
