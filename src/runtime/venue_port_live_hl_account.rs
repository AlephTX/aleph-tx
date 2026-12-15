//! Project one account and DEX snapshot onto the requested market.
//! Forced verification and ordinary reconciliation never read or update one another's cache.

use super::super::VerificationReads;
use super::*;

pub(super) type DexSnapshot = (HlAccountState, Vec<HlOpenOrder>);
static VERIFY_DEX: VerificationReads<(String, String), DexSnapshot> = VerificationReads::new();
static VERIFY_SPOT: VerificationReads<String, SpotClearinghouseState> = VerificationReads::new();

impl HyperliquidLivePort {
    async fn read_dex(&self, dex: &str) -> Result<DexSnapshot> {
        let (state, orders) = tokio::join!(
            self.info.account_state_for_dex(&self.account_address, dex),
            self.info.open_orders_for_dex(&self.account_address, dex),
        );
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
        let cache = SHARED_HL_ACCOUNT_SNAP.get_or_init(|| AsyncMutex::new(BTreeMap::new()));
        let mut g = cache.lock().await;
        if let Some((ts, snap)) = g.get(&key)
            && ts.elapsed() < HL_ACCOUNT_SNAP_TTL
        {
            return Ok((now_ms, Arc::clone(snap)));
        }
        let snap = Arc::new(self.read_dex(dex).await?);
        g.insert(key, (Instant::now(), Arc::clone(&snap)));
        Ok((now_ms, snap))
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
            let read = self.info.spot_clearinghouse_state(&self.account_address);
            Some(if let Some(fence) = fence {
                let (ts, snapshot) = VERIFY_SPOT
                    .read(
                        self.account_address.to_ascii_lowercase(),
                        now_ms,
                        fence,
                        read,
                    )
                    .await
                    .context("Hyperliquid spot account verification")?;
                observed_at_ms = observed_at_ms.min(ts);
                snapshot
            } else {
                Arc::new(read.await?)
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
}
