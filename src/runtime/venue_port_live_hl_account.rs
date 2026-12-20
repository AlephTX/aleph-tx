//! Project one account and DEX snapshot onto the requested market.
//! Forced verification and ordinary reconciliation never read or update one another's cache.

use super::super::{TtlAccountCache, VerificationReads};
use super::*;

pub(super) type DexSnapshot = (HlAccountState, Vec<HlOpenOrder>);
pub(super) static SHARED_HL_ACCOUNT_SNAP: TtlAccountCache<(String, String), DexSnapshot> =
    TtlAccountCache::new();
pub(super) static SHARED_HL_SPOT_SNAP: TtlAccountCache<String, SpotClearinghouseState> =
    TtlAccountCache::new();
static VERIFY_DEX: VerificationReads<(String, String), DexSnapshot> = VerificationReads::new();
static VERIFY_SPOT: VerificationReads<String, SpotClearinghouseState> = VerificationReads::new();

pub(super) async fn invalidate_hl_account_cache(account_address: &str, dex: &str) {
    let addr = account_address.to_ascii_lowercase();
    SHARED_HL_ACCOUNT_SNAP.invalidate(&(addr.clone(), dex.to_owned()));
    SHARED_HL_SPOT_SNAP.invalidate(&addr);
}

impl HyperliquidLivePort {
    async fn read_dex(&self, dex: &str) -> Result<DexSnapshot> {
        let (state, orders) = tokio::try_join!(
            super::super::watch_quota(self.info.account_state_for_dex(&self.account_address, dex)),
            super::super::watch_quota(self.info.open_orders_for_dex(&self.account_address, dex)),
        )?;
        Ok((state?, orders?))
    }

    async fn dex_snapshot(
        &self,
        dex: &str,
        now_ms: u64,
        fence: Option<Instant>,
    ) -> Result<(u64, Arc<DexSnapshot>)> {
        let key = (self.account_address.to_ascii_lowercase(), dex.to_owned());
        if let Some(fence) = fence {
            return VERIFY_DEX
                .read(key, now_ms, fence, self.read_dex(dex))
                .await
                .context("Hyperliquid DEX account verification");
        }
        let snap = SHARED_HL_ACCOUNT_SNAP
            .get_or_fetch(key, HL_ACCOUNT_SNAP_TTL, self.read_dex(dex))
            .await?;
        Ok((now_ms, snap))
    }

    /// Lost receipt checks need the market's own authoritative DEX position
    /// and open orders, not unified equity. Final verification still reads both.
    pub(super) async fn dex_position(&self, now_ms: u64, fence: Instant) -> Result<(u64, Decimal)> {
        let (ts, snap) = self.dex_snapshot(&self.dex, now_ms, Some(fence)).await?;
        ensure!(
            !snap.1.iter().any(|o| o.coin == self.spec.market),
            "pending orders on shutdown market"
        );
        Ok((
            ts,
            parse_hl_market_position(&snap.0.asset_positions, &self.spec.market)?,
        ))
    }

    pub(super) async fn account_snapshot(
        &self,
        now_ms: u64,
        fence: Option<Instant>,
    ) -> Result<VenueAccountState> {
        let unified = matches!(
            self.user_abstraction.as_deref(),
            Some("unifiedAccount" | "portfolioMargin")
        );
        let (mut observed_at_ms, dex) = self.dex_snapshot(&self.dex, now_ms, fence).await?;
        let (dex_state, orders) = dex.as_ref();
        let core = if unified && !self.dex.is_empty() {
            let (ts, core) = self.dex_snapshot("", now_ms, fence).await?;
            observed_at_ms = observed_at_ms.min(ts);
            core
        } else {
            Arc::clone(&dex)
        };
        let spot = if unified {
            let key = self.account_address.to_ascii_lowercase();
            let read = self.info.spot_clearinghouse_state(&self.account_address);
            Some(if let Some(fence) = fence {
                let (ts, snapshot) = VERIFY_SPOT
                    .read(key, now_ms, fence, read)
                    .await
                    .context("Hyperliquid spot account verification")?;
                observed_at_ms = observed_at_ms.min(ts);
                snapshot
            } else {
                SHARED_HL_SPOT_SNAP
                    .get_or_fetch(key, HL_ACCOUNT_SNAP_TTL, read)
                    .await?
            })
        } else {
            None
        };
        let (equity, margin_used) = compute_hl_port_equity_and_margin(
            &self.dex,
            self.user_abstraction.as_deref(),
            &core.0,
            dex_state,
            spot.as_deref(),
        )?;
        let equity_usd = equity.to_f64().context("HL equity f64")?;
        let avail_usd = (equity - margin_used)
            .max(Decimal::ZERO)
            .to_f64()
            .context("HL available margin f64")?;
        let pos_qty = parse_hl_market_position(&dex_state.asset_positions, &self.spec.market)?;
        let open_orders_count = orders.iter().filter(|o| o.coin == self.spec.market).count();
        Ok(VenueAccountState {
            equity_usd,
            available_margin_usd: avail_usd,
            position_qty: pos_qty,
            open_orders_count,
            observed_at_ms,
            is_authoritative: true,
        })
    }

    #[cfg(test)]
    pub(in super::super) fn for_unified_test(
        info: HyperliquidInfo,
        user: &str,
        venue: VenueKind,
        dex: &str,
        abstraction: &str,
    ) -> Self {
        Self {
            spec: VenueMarketSpec {
                venue,
                market: format!("{dex}:TEST"),
                asset_class: "equity".to_owned(),
                tier: "growth_mode".to_owned(),
                settlement_currency: Some("USDC".to_owned()),
                maker_fee_bps: 0.3,
                taker_fee_bps: 0.9,
                maker_delay_ms: 0,
                taker_delay_ms: 0,
                step_size: Decimal::new(1, 2),
                min_order_size: Decimal::new(1, 2),
                min_order_notional_usd: 10.0,
                shm_exchange_id: None,
                shm_symbol_id: None,
            },
            info,
            trading: None,
            ws_exec: None,
            private_ws: None,
            account_address: user.to_owned(),
            dex: dex.to_owned(),
            user_abstraction: Some(abstraction.to_owned()),
            market: HlMarket {
                asset_id: 1,
                asset: crate::exchanges::hyperliquid::PerpAsset {
                    name: format!("{dex}:TEST"),
                    sz_decimals: 2,
                    max_leverage: 10,
                    is_delisted: false,
                    growth_mode: Some("enabled".to_owned()),
                    deployer_fee_scale: None,
                },
                collateral_token: None,
                mark_price: Decimal::from(100),
                oracle_price: Decimal::from(100),
                hourly_funding: Decimal::ZERO,
                open_interest: Decimal::from(1000),
            },
            shm: None,
            max_shm_age_ms: 0,
        }
    }
}
