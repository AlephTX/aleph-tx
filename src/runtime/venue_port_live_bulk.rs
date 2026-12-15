//! Live [`VenuePort`] adapter backed by BULK Exchange (`BulkInfo` + optional signed `BulkTrading`).

use super::{env_val, hydrate_spec_sizing, quantize_price_for_tick, quantize_qty_for_step};
use crate::exchanges::bulk::{
    BulkInfo, BulkLimitOrder, BulkNetwork, BulkOrderReceipt, BulkOrderStatus, BulkSigner,
    BulkTimeInForce, BulkTrading,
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
use std::collections::BTreeMap;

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
                    exchange_order_id: Some(receipt.order_id),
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
                exchange_order_id: Some(receipt.order_id),
                status,
                filled_qty: receipt.filled_qty,
                avg_fill_price: receipt.avg_price,
                reason: receipt.reason,
            }
        }
        BulkOrderStatus::Rejected => VenueOrderResult {
            client_order_id: client_order_id.to_owned(),
            exchange_order_id: Some(receipt.order_id),
            status: VenueOrderStatus::Rejected,
            filled_qty: Decimal::ZERO,
            avg_fill_price: None,
            reason: receipt.reason,
        },
        BulkOrderStatus::Resting => VenueOrderResult {
            client_order_id: client_order_id.to_owned(),
            exchange_order_id: Some(receipt.order_id),
            status: VenueOrderStatus::UncertainTimeout,
            filled_qty: Decimal::ZERO,
            avg_fill_price: None,
            reason: receipt
                .reason
                .or_else(|| Some("bulk_resting_order_requires_reconcile".to_owned())),
        },
        BulkOrderStatus::Uncertain => VenueOrderResult {
            client_order_id: client_order_id.to_owned(),
            exchange_order_id: Some(receipt.order_id),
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
    trading: Option<BulkTrading>,
    tick_size: Decimal,
    step_size: Decimal,
    shm: Option<ShmBookPort>,
    max_shm_age_ms: u64,
}

impl BulkLivePort {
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
        let info = BulkInfo::with_base(api_override.clone())?;
        let markets = info.markets().await?;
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
            let signer = BulkSigner::from_encoded(priv_key, BulkNetwork::Mainnet)?;
            let client = BulkTrading::new(account_pubkey.clone(), signer, api_override)?;
            let _ = client.verify_signer_authorized().await?;
            Some(client)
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

    pub fn has_signer(&self) -> bool {
        self.trading.is_some()
    }
}

#[async_trait]
impl VenuePort for BulkLivePort {
    fn spec(&self) -> &VenueMarketSpec {
        &self.spec
    }

    async fn fetch_book(&self, now_ms: u64) -> Result<NormalizedLegBook> {
        if let Some(shm) = &self.shm
            && let Ok(book) = shm.try_read_sync()
            && now_ms.saturating_sub(book.receipt_ms) <= self.max_shm_age_ms
        {
            return Ok(book);
        }
        let bbo = self.info.bbo(&self.spec.market).await?;
        let bid = bbo.bid.context("BULK BBO missing bid")?;
        let ask = bbo.ask.context("BULK BBO missing ask")?;
        NormalizedLegBook::from_l1(bbo.timestamp_ms, now_ms, bid.px, bid.sz, ask.px, ask.sz)
    }

    async fn fetch_account(&self, now_ms: u64) -> Result<VenueAccountState> {
        let acct = match &self.trading {
            Some(t) => t.full_account().await?,
            None => self.info.full_account(&self.account_pubkey).await?,
        };
        Ok(VenueAccountState {
            equity_usd: acct.margin.total_margin,
            available_margin_usd: acct.margin.available_margin,
            position_qty: acct.position_for(&self.spec.market),
            open_orders_count: acct.open_orders_for(&self.spec.market),
            observed_at_ms: now_ms,
            is_authoritative: true,
        })
    }

    async fn submit_order(&self, req: &VenueOrderReq) -> Result<VenueOrderResult> {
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
        let tif = match req.tif {
            OrderTimeInForce::Ioc => BulkTimeInForce::Ioc,
            OrderTimeInForce::PostOnly => BulkTimeInForce::Alo,
            OrderTimeInForce::Gtc => BulkTimeInForce::Gtc,
        };
        let order = BulkLimitOrder {
            symbol: self.spec.market.clone(),
            is_buy: req.is_buy,
            price: px,
            size: qty,
            tif,
            reduce_only: req.reduce_only,
            iso: false,
        };
        match trading.place_limit_order(&order).await {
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
        let trading = self
            .trading
            .as_ref()
            .context("BulkLivePort is read-only (no BULK_PRIVATE_KEY configured)")?;
        let before = trading.full_account().await?;
        trading
            .cancel_all(std::slice::from_ref(&self.spec.market))
            .await?;
        Ok(before.open_orders_for(&self.spec.market))
    }

    fn price_tick_at(&self, _price: Decimal) -> Option<Decimal> {
        (self.tick_size > Decimal::ZERO).then_some(self.tick_size)
    }

    fn has_fast_book_feed(&self) -> bool {
        self.shm.is_some()
    }

    fn try_read_fast_book(&self, now_ms: u64) -> Option<NormalizedLegBook> {
        let shm = self.shm.as_ref()?;
        let book = shm.try_read_sync().ok()?;
        (now_ms.saturating_sub(book.receipt_ms) <= self.max_shm_age_ms).then_some(book)
    }
}
