//! Project one account and DEX snapshot onto the requested market.
//! Forced verification and ordinary reconciliation never read or update one another's cache.

use super::super::{TtlAccountCache, VerificationReads};
use super::*;
use std::collections::HashSet;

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

/// Fail closed when a live port requests HIP-3 `growth_mode` fees but the live exchange asset
/// does not report `growthMode == "enabled"` (prevents silent 10x fee exposure).
pub(crate) fn validate_hl_live_growth_mode(
    tier: &str,
    market: &str,
    live_growth_mode: Option<&str>,
) -> Result<()> {
    if tier.eq_ignore_ascii_case("growth_mode") {
        ensure!(
            live_growth_mode == Some("enabled"),
            "Hyperliquid market {market} configured with tier='growth_mode' but live growthMode is {live_growth_mode:?} (refusing 10x standard fee exposure)"
        );
    }
    Ok(())
}

/// Reject portfolios/pairs that combine `>= 2` distinct Hyperliquid-family venues
/// (`Hyperliquid`, `TradeXyz`, `Entropy`) on the SAME account unless `userAbstraction` is
/// explicitly in isolated standard/manual DEX mode (`disabled` / `default` / `standard`),
/// preventing shared `unifiedAccount` / `portfolioMargin` collateral double-counting.
pub(crate) fn validate_hl_multi_dex_collateral(
    ports: &[(VenueKind, Option<&str>, Option<&str>)],
) -> Result<()> {
    let mut by_acct: BTreeMap<String, (std::collections::HashSet<VenueKind>, Vec<Option<&str>>)> =
        BTreeMap::new();
    for &(venue, acct_opt, mode_opt) in ports {
        if !matches!(
            venue,
            VenueKind::Hyperliquid | VenueKind::TradeXyz | VenueKind::Entropy
        ) {
            continue;
        }
        let Some(acct) = acct_opt
            .map(|a| a.trim().to_ascii_lowercase())
            .filter(|a| !a.is_empty())
        else {
            continue;
        };
        let entry = by_acct.entry(acct).or_default();
        entry.0.insert(venue);
        entry.1.push(mode_opt);
    }
    for (venues, modes) in by_acct.into_values() {
        if venues.len() < 2 {
            continue;
        }
        for mode in modes {
            ensure!(
                matches!(mode, Some("disabled" | "default" | "standard")),
                "Hyperliquid account spans multiple DEXs ({venues:?}) with an unsupported userAbstraction; multi-DEX portfolios require isolated standard/disabled mode to prevent unifiedAccount/portfolioMargin collateral double-counting"
            );
        }
    }
    Ok(())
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
            meta: super::super::meta::VenueMetaHandle::empty(
                &format!("{dex}:TEST"),
                "hyperliquid:test",
            ),
            last_submit_ack_rtt_ms: std::sync::atomic::AtomicU64::new(u64::MAX),
        }
    }
}

/// Marker error returned exclusively when [`validate_hl_entry_leverage_cancelable`]
/// aborts cleanly due to a shutdown or drain signal latch before entering a live session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HlLeverageCheckCanceled;

impl std::fmt::Display for HlLeverageCheckCanceled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("shutdown signal during Hyperliquid entry leverage verification")
    }
}

impl std::error::Error for HlLeverageCheckCanceled {}

/// Cap process-local HL weight during multi-slot startup / preflight leverage verification so
/// 38-slot isolated HIP-3 portfolios (`activeAssetData`, weight 20/market) never burst near
/// Hyperliquid's shared 1,200/min IP ceiling alongside live monitor and capture traffic.
pub(crate) const HL_ENTRY_LEVERAGE_PACING_CAP: u32 = 500;
const HL_ENTRY_LEVERAGE_CALL_WEIGHT: u32 = 20;

async fn pace_hl_entry_read(
    cancels: &[&crate::runtime::app_harness::ShutdownLatch],
    wait_ms_fn: &mut impl FnMut(u32) -> u64,
) -> Result<()> {
    loop {
        if cancels.iter().any(|l| l.is_triggered()) {
            return Err(anyhow::Error::new(HlLeverageCheckCanceled));
        }
        let wait_ms = wait_ms_fn(HL_ENTRY_LEVERAGE_CALL_WEIGHT);
        if wait_ms == 0 {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(wait_ms.min(250))).await;
    }
}

/// Check before enabling new risk. Never gate emergency exits or recovery on leverage.
/// Deduplicate within this check only, so subsequent starts always read fresh settings.
pub async fn validate_hl_entry_leverage(
    ports: &[(&VenueMarketSpec, &LiveVenuePort)],
) -> Result<()> {
    validate_hl_entry_leverage_cancelable(ports, &[]).await
}

/// Cancelable variant of [`validate_hl_entry_leverage`] that aborts pacing sleeps promptly on
/// shutdown or drain signals (`SIGTERM`/`SIGINT`/`SIGUSR1`) during multi-slot portfolio startup.
pub async fn validate_hl_entry_leverage_cancelable(
    ports: &[(&VenueMarketSpec, &LiveVenuePort)],
    cancels: &[&crate::runtime::app_harness::ShutdownLatch],
) -> Result<()> {
    validate_hl_entry_leverage_with_wait(ports, cancels, |needed| {
        crate::order_budget::rest_load::hl_wait_ms_for_budget(needed, HL_ENTRY_LEVERAGE_PACING_CAP)
    })
    .await
}

async fn validate_hl_entry_leverage_with_wait(
    ports: &[(&VenueMarketSpec, &LiveVenuePort)],
    cancels: &[&crate::runtime::app_harness::ShutdownLatch],
    mut wait_ms_fn: impl FnMut(u32) -> u64,
) -> Result<()> {
    let mut by_dex = BTreeMap::new();
    let mut checked = HashSet::new();
    for &(spec, port) in ports {
        ensure!(
            spec.venue == port.spec().venue && spec.market == port.spec().market,
            "entry leverage check received a mismatched port"
        );
        let LiveVenuePort::Hyperliquid(hl) = port else {
            continue;
        };
        let dex = hl.dex.as_str();
        if let std::collections::btree_map::Entry::Vacant(entry) = by_dex.entry(dex) {
            pace_hl_entry_read(cancels, &mut wait_ms_fn).await?;
            let limits = crate::runtime::app_harness::ShutdownLatch::run_cancelable(
                cancels,
                hl.info.perp_margin_limits(dex),
            )
            .await
            .ok_or_else(|| anyhow::Error::new(HlLeverageCheckCanceled))??;
            entry.insert(limits);
        }
        let coin = spec.market.as_str();
        let &(max_leverage, isolated) = by_dex[dex]
            .get(coin)
            .with_context(|| format!("Hyperliquid margin metadata missing for {coin}"))?;
        ensure!(
            max_leverage == hl.market.asset.max_leverage,
            "Hyperliquid margin metadata changed for {coin}"
        );
        if isolated && checked.insert((hl.account_address.to_ascii_lowercase(), dex, coin)) {
            pace_hl_entry_read(cancels, &mut wait_ms_fn).await?;
            let leverage = crate::runtime::app_harness::ShutdownLatch::run_cancelable(
                cancels,
                hl.info.isolated_leverage(&hl.account_address, coin),
            )
            .await
            .ok_or_else(|| anyhow::Error::new(HlLeverageCheckCanceled))?
            .with_context(|| format!("cannot verify isolated leverage for {coin}"))?;
            ensure!(
                leverage <= 2.min(max_leverage),
                "Hyperliquid isolated leverage exceeds the entry limit for {coin}"
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod leverage_pacing_tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn pace_hl_entry_read_waits_for_budget_and_aborts_promptly_on_shutdown() {
        let mut checks = 0_u32;
        pace_hl_entry_read(&[], &mut |needed| {
            assert_eq!(needed, HL_ENTRY_LEVERAGE_CALL_WEIGHT);
            checks += 1;
            if checks < 3 { 500 } else { 0 }
        })
        .await
        .unwrap();
        assert_eq!(checks, 3);

        let shutdown = crate::runtime::app_harness::ShutdownLatch::new();
        let drain = crate::runtime::app_harness::ShutdownLatch::new();
        let trigger_drain = drain.clone();
        let mut ticks = 0_u32;
        let err = pace_hl_entry_read(&[&shutdown, &drain], &mut |_| {
            ticks += 1;
            if ticks == 2 {
                trigger_drain.trigger();
            }
            60_000
        })
        .await
        .unwrap_err();
        assert!(err.is::<HlLeverageCheckCanceled>());
        assert_eq!(ticks, 2);
    }

    #[tokio::test]
    async fn validate_hl_entry_leverage_with_wait_paces_each_unique_call_and_honors_shutdown() {
        use super::super::super::verification::tests::mock_exchange;
        use serde_json::json;

        let user = "0x1111111111111111111111111111111111111111";
        let calls: Arc<StdMutex<Vec<String>>> = Arc::new(StdMutex::new(Vec::new()));
        let c = Arc::clone(&calls);
        let url = mock_exchange(move |_, body| {
            let kind = body["type"].as_str().unwrap_or("").to_owned();
            let coin = body["coin"].as_str().unwrap_or("").to_owned();
            c.lock().unwrap().push(format!("{kind}:{coin}"));
            if kind == "meta" {
                json!({
                    "universe": [
                        {"name": "xyz:A", "maxLeverage": 10, "onlyIsolated": true},
                        {"name": "xyz:B", "maxLeverage": 10, "onlyIsolated": true}
                    ]
                })
            } else {
                json!({
                    "user": user,
                    "coin": coin,
                    "leverage": {"type": "isolated", "value": 2}
                })
            }
        })
        .await;
        let info = HyperliquidInfo::new(HlNetwork::Testnet)
            .unwrap()
            .with_test_url(url);
        let mk_port = |coin: &str| {
            let mut p = HyperliquidLivePort::for_unified_test(
                info.clone(),
                user,
                VenueKind::TradeXyz,
                "xyz",
                "disabled",
            );
            p.spec.market = coin.to_owned();
            p.market.asset.name = coin.to_owned();
            LiveVenuePort::Hyperliquid(p)
        };
        let p_a = mk_port("xyz:A");
        let p_b = mk_port("xyz:B");
        let refs = [
            (p_a.spec(), &p_a),
            (p_a.spec(), &p_a), // duplicate market must not re-pace or re-query
            (p_b.spec(), &p_b),
        ];

        // Full pass paces once before meta + once per unique isolated coin (3 waits, 3 HTTP calls).
        let mut wait_calls = 0_u32;
        validate_hl_entry_leverage_with_wait(&refs, &[], |needed| {
            assert_eq!(needed, HL_ENTRY_LEVERAGE_CALL_WEIGHT);
            wait_calls += 1;
            0
        })
        .await
        .unwrap();
        assert_eq!(wait_calls, 3);
        assert_eq!(
            *calls.lock().unwrap(),
            ["meta:", "activeAssetData:xyz:A", "activeAssetData:xyz:B"]
        );

        // Triggering ShutdownLatch before the 2nd coin returns typed HlLeverageCheckCanceled.
        calls.lock().unwrap().clear();
        let latch = crate::runtime::app_harness::ShutdownLatch::new();
        let mut step = 0_u32;
        let err = validate_hl_entry_leverage_with_wait(&refs, &[&latch], |_| {
            step += 1;
            if step == 3 {
                latch.trigger();
            }
            if step == 3 { 60_000 } else { 0 }
        })
        .await
        .unwrap_err();
        assert!(err.is::<HlLeverageCheckCanceled>());
        assert_eq!(*calls.lock().unwrap(), ["meta:", "activeAssetData:xyz:A"]);
    }

    #[tokio::test]
    async fn validate_hl_entry_leverage_cancels_inflight_http_request_on_shutdown() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let _server = tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((sock, _)) = listener.accept().await {
                held.push(sock);
            }
        });
        let info = HyperliquidInfo::new(HlNetwork::Testnet)
            .unwrap()
            .with_test_url(format!("http://{addr}"));
        let port = LiveVenuePort::Hyperliquid(HyperliquidLivePort::for_unified_test(
            info,
            "0x1111111111111111111111111111111111111111",
            VenueKind::TradeXyz,
            "xyz",
            "disabled",
        ));
        let refs = [(port.spec(), &port)];
        let shutdown = crate::runtime::app_harness::ShutdownLatch::new();
        let trigger = shutdown.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(60)).await;
            trigger.trigger();
        });
        let started = Instant::now();
        let err = validate_hl_entry_leverage_cancelable(&refs, &[&shutdown])
            .await
            .unwrap_err();
        assert!(err.is::<HlLeverageCheckCanceled>(), "{err:#}");
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "slow HTTP leverage read must cancel promptly on shutdown"
        );
    }
}
