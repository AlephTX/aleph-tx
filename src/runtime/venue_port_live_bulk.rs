//! Live [`VenuePort`] adapter backed by BULK Exchange (`BulkInfo` + optional signed `BulkTrading`).

use super::{env_val, quantize_price_for_tick, quantize_qty_for_step};
use crate::exchanges::bulk::{
    BulkInfo, BulkLimitOrder, BulkNetwork, BulkOrderStatus, BulkSigner, BulkTimeInForce,
    BulkTrading,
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
use std::collections::BTreeMap;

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
        let info = BulkInfo::new()?;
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
        let api_override = env_val(env, &["BULK_API_URL"]).map(str::to_owned);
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
            open_orders_count: acct.open_orders_count,
            observed_at_ms: now_ms,
            is_authoritative: true,
        })
    }

    async fn submit_order(&self, req: &VenueOrderReq) -> Result<VenueOrderResult> {
        let trading = self
            .trading
            .as_ref()
            .context("BulkLivePort is read-only (no BULK_PRIVATE_KEY configured)")?;
        let px = quantize_price_for_tick(req.limit_price, self.tick_size, req.is_buy);
        let qty = quantize_qty_for_step(req.qty, self.step_size);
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
        let receipt = trading.place_limit_order(&order).await?;
        let status = match receipt.status {
            BulkOrderStatus::Filled if receipt.filled_qty >= qty => VenueOrderStatus::Filled,
            BulkOrderStatus::Filled => VenueOrderStatus::PartialFill,
            BulkOrderStatus::Rejected | BulkOrderStatus::Resting => VenueOrderStatus::Rejected,
            BulkOrderStatus::Uncertain => VenueOrderStatus::UncertainTimeout,
        };
        Ok(VenueOrderResult {
            client_order_id: req.client_order_id.clone(),
            exchange_order_id: Some(receipt.order_id),
            status,
            filled_qty: receipt.filled_qty,
            avg_fill_price: receipt.avg_price,
            reason: receipt.reason,
        })
    }

    async fn cancel_all(&self) -> Result<usize> {
        let trading = self
            .trading
            .as_ref()
            .context("BulkLivePort is read-only (no BULK_PRIVATE_KEY configured)")?;
        let before = self.info.full_account(&self.account_pubkey).await?;
        trading
            .cancel_all(std::slice::from_ref(&self.spec.market))
            .await?;
        Ok(before.open_orders_count)
    }
}
