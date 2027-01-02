//! Shared `#[cfg(test)]` fixture builders and delegating [`VenuePort`] wrappers for `pair_basis`
//! strategy and runtime regression suites.

use super::{FxQuote, PairBasisConfig};
use crate::runtime::venue_port::adapters::SimVenuePort;
use crate::runtime::venue_port::{
    BeforeSend, RecoveryLookup, VenueAccountState, VenueKind, VenueMarketSpec, VenueOrderReq,
    VenueOrderResult, VenuePort, quantize_price_for_tick,
};
use crate::strategy::basis_core::NormalizedLegBook;
use aleph_domain::{Clock, VirtualClock};
use anyhow::{Result, ensure};
use async_trait::async_trait;
use rust_decimal::Decimal;
use std::ops::{Deref, DerefMut};
use std::str::FromStr;
use std::time::{Duration, Instant};

pub(crate) fn dec(s: &str) -> Decimal {
    Decimal::from_str(s).expect("valid test decimal")
}

pub(crate) fn fx_one(_: &str, _: &str, ts: u64) -> Option<FxQuote> {
    Some(FxQuote::new(1.0, 1.0, ts))
}

pub(crate) fn test_book(ts: u64, bid: &str, ask: &str) -> NormalizedLegBook {
    test_book_sz(ts, bid, "100", ask, "100")
}

pub(crate) fn test_book_sz(
    ts: u64,
    bid: &str,
    bid_sz: &str,
    ask: &str,
    ask_sz: &str,
) -> NormalizedLegBook {
    NormalizedLegBook::from_l1(ts, ts, dec(bid), dec(bid_sz), dec(ask), dec(ask_sz))
        .expect("valid test book")
}

pub(crate) fn test_book_cents(ts: u64, bid_cents: i64, ask_cents: i64) -> NormalizedLegBook {
    NormalizedLegBook::from_l1(
        ts,
        ts,
        Decimal::new(bid_cents, 2),
        Decimal::TEN,
        Decimal::new(ask_cents, 2),
        Decimal::TEN,
    )
    .expect("valid test book")
}

pub(crate) fn test_spec(venue: VenueKind, market: &str) -> VenueMarketSpec {
    VenueMarketSpec {
        venue,
        market: market.to_owned(),
        asset_class: "equity".to_owned(),
        tier: "default".to_owned(),
        settlement_currency: None,
        maker_fee_bps: 0.30,
        taker_fee_bps: 0.90,
        maker_delay_ms: 0,
        taker_delay_ms: 0,
        step_size: Decimal::new(1, 3),
        min_order_size: Decimal::new(1, 3),
        min_order_notional_usd: 5.0,
        shm_exchange_id: None,
        shm_symbol_id: None,
    }
}

pub(crate) fn test_cfg(
    pair_id: impl Into<String>,
    primary: VenueMarketSpec,
    hedge: VenueMarketSpec,
) -> PairBasisConfig {
    PairBasisConfig {
        pair_id: pair_id.into(),
        primary,
        hedge,
        entry_bp: 10.0,
        exit_bp: 0.0,
        max_entry_bp: 80.0,
        persist_ms: 0,
        post_trade_refresh_lock: false,
        clip_usd: 20.0,
        max_notional_usd: 40.0,
        max_order_usd: 20.0,
        max_total_notional_usd: 40.0,
        max_hold_ms: 3_600_000,
        max_book_age_ms: 5_000,
        max_venue_clock_skew_ms: 5_000,
        slippage_bps: 8.0,
        orphan_unwind_slippage_bps: 25.0,
        daily_loss_limit_pct: 0.05,
        first_leg_override: None,
        dual_taker_required: true,
        cross_stablecoin_max_depeg_bps: 30.0,
        cross_stablecoin_max_fx_age_ms: 60_000,
        dry_run: false,
        shm_bbo_path: None,
        shm_depth_path: None,
        leg1_edge_bounded_min_net_bps: None,
        leg2_entry_slip_reserve_bps: None,
        post_leg1_min_roundtrip_net_bps: None,
        passive_exit_min_notional_mult: None,
        passive_exit_wait_ms: 0,
        non_blocking_passive_supervision: false,
        passive_exit_improve_inside_spread: false,
        passive_exit_cancel_edge_floor_bps: 0.5,
        passive_exit_ioc_bypass_edge_bp: None,
        passive_exit_disable_during_us_rth: false,
        passive_exit_rth_fee_scaled_ioc: None,
        orphan_unwind_cooldown_ms: 0,
        exit_taper_start_ms: None,
        exit_taper_floor_bp: None,
        timeout_exit_min_edge_bp: None,
        spread_cost_entry_coeff: 0.0,
        toxicity_guard: Default::default(),
        entry_take_fraction: 1.0,
        leg2_liquidity_guard: Default::default(),
        market_meta: Default::default(),
        max_incomplete_cash_cycles: 3,
        base_imr_fraction: None,
        off_hours_imr_multiplier: None,
        session_bands: None,
        kalman_basis: None,
    }
}

/// Newtype implementing [`VenuePort`] for any [`SimPortDelegate`], eliminating per-test boilerplate.
#[derive(Clone)]
pub(crate) struct HookedPort<T>(pub T);

impl<T> Deref for HookedPort<T> {
    type Target = T;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl<T> DerefMut for HookedPort<T> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

/// Implement `sim(&self)` and override ONLY the fault-injection methods under test; every other
/// [`VenuePort`] method delegates automatically (preserving `VenuePort` default chaining for
/// `fetch_account_since`, `cancel_all_since`, `submit_with_journal`, etc.).
#[async_trait]
pub(crate) trait SimPortDelegate: Send + Sync {
    fn sim(&self) -> &SimVenuePort;

    async fn fetch_book(&self, now_ms: u64) -> Result<NormalizedLegBook> {
        self.sim().fetch_book(now_ms).await
    }
    async fn fetch_account(&self, now_ms: u64) -> Result<VenueAccountState> {
        self.sim().fetch_account(now_ms).await
    }
    async fn fetch_account_since(
        &self,
        now_ms: u64,
        min_fresh_at: Instant,
    ) -> Result<VenueAccountState> {
        ensure!(Instant::now() >= min_fresh_at, "future account fence");
        self.fetch_account(now_ms).await
    }
    async fn shutdown_position(&self, ms: u64, fence: Instant) -> Result<(u64, Decimal)> {
        let a = self.fetch_account_since(ms, fence).await?;
        ensure!(
            a.is_authoritative && a.open_orders_count == 0,
            "unsafe inventory"
        );
        Ok((a.observed_at_ms, a.position_qty))
    }
    async fn submit_order(&self, req: &VenueOrderReq) -> Result<VenueOrderResult> {
        self.sim().submit_order(req).await
    }
    async fn submit_with_journal(
        &self,
        req: &VenueOrderReq,
        before_send: &mut BeforeSend<'_>,
    ) -> Result<VenueOrderResult> {
        before_send(req, None)?;
        self.submit_order(req).await
    }
    async fn submit_with_journal_urgent(
        &self,
        req: &VenueOrderReq,
        before_send: &mut BeforeSend<'_>,
    ) -> Result<VenueOrderResult> {
        self.submit_with_journal(req, before_send).await
    }
    fn recovery_scope(&self) -> Option<String> {
        self.sim().recovery_scope()
    }
    async fn recovery_lookup(
        &self,
        req: &VenueOrderReq,
        oid: Option<&str>,
        market_id: u32,
        intent_ns: aleph_domain::JournalNs,
    ) -> Result<RecoveryLookup> {
        self.sim()
            .recovery_lookup(req, oid, market_id, intent_ns)
            .await
    }
    async fn shutdown_lookup(
        &self,
        req: &VenueOrderReq,
        oid: Option<&str>,
        market_id: u32,
        intent_ns: aleph_domain::JournalNs,
    ) -> Result<RecoveryLookup> {
        self.recovery_lookup(req, oid, market_id, intent_ns).await
    }
    async fn cancel_all(&self) -> Result<usize> {
        self.sim().cancel_all().await
    }
    async fn cancel_all_since(&self, _now_ms: u64, _min_fresh_at: Instant) -> Result<usize> {
        self.cancel_all().await
    }
    fn price_tick_at(&self, price: Decimal) -> Option<Decimal> {
        self.sim().price_tick_at(price)
    }
    fn has_price_quantizer(&self) -> bool {
        self.sim().has_price_quantizer()
    }
    fn quantize_limit_price(&self, price: Decimal, is_buy: bool) -> Option<Decimal> {
        let tick = self.price_tick_at(price)?;
        let q = quantize_price_for_tick(price, tick, is_buy);
        (q > Decimal::ZERO).then_some(q)
    }
    fn has_fast_book_feed(&self) -> bool {
        self.sim().has_fast_book_feed()
    }
    fn try_read_fast_book(&self, now_ms: u64) -> Option<NormalizedLegBook> {
        self.sim().try_read_fast_book(now_ms)
    }
    fn try_read_local_book_nonblocking(&self, now_ms: u64) -> Option<NormalizedLegBook> {
        self.try_read_fast_book(now_ms)
    }
    fn has_fast_terminal_feed(&self) -> bool {
        self.sim().has_fast_terminal_feed()
    }
    fn try_poll_order_terminal_fast(
        &self,
        client_order_id: &str,
        exchange_order_id: Option<&str>,
    ) -> Option<VenueOrderResult> {
        self.sim()
            .try_poll_order_terminal_fast(client_order_id, exchange_order_id)
    }
    /// Delegates to `self.sim().cancel_order(...)` so resting `SimVenuePort` orders cancel
    /// individually; delegates injecting cancel faults for passive exits should override this too.
    async fn cancel_order(
        &self,
        client_order_id: &str,
        exchange_order_id: Option<&str>,
    ) -> Result<()> {
        self.sim()
            .cancel_order(client_order_id, exchange_order_id)
            .await
    }
    async fn query_order_terminal(
        &self,
        client_order_id: &str,
        exchange_order_id: Option<&str>,
    ) -> Result<Option<VenueOrderResult>> {
        self.sim()
            .query_order_terminal(client_order_id, exchange_order_id)
            .await
    }
    async fn query_order_terminal_urgent(
        &self,
        client_order_id: &str,
        exchange_order_id: Option<&str>,
    ) -> Result<Option<VenueOrderResult>> {
        self.query_order_terminal(client_order_id, exchange_order_id)
            .await
    }
    async fn resolve_order_fill_vwap(
        &self,
        order_id: &str,
        filled_qty: Decimal,
    ) -> Option<Decimal> {
        self.sim()
            .resolve_order_fill_vwap(order_id, filled_qty)
            .await
    }
    fn try_read_funding_sample(
        &self,
        now_ms: u64,
    ) -> Option<crate::runtime::venue_port::VenueLegFundingSample> {
        self.sim().try_read_funding_sample(now_ms)
    }
    fn try_read_oracle_sample(
        &self,
        now_ms: u64,
    ) -> Option<crate::strategy::venue_guards::ReferenceOracleSample> {
        self.sim().try_read_oracle_sample(now_ms)
    }
    fn last_submit_ack_rtt_ms(&self) -> Option<u64> {
        self.sim().last_submit_ack_rtt_ms()
    }
}

#[async_trait]
impl<T: SimPortDelegate> VenuePort for HookedPort<T> {
    fn spec(&self) -> &VenueMarketSpec {
        self.0.sim().spec()
    }
    async fn fetch_book(&self, now_ms: u64) -> Result<NormalizedLegBook> {
        self.0.fetch_book(now_ms).await
    }
    async fn fetch_account(&self, now_ms: u64) -> Result<VenueAccountState> {
        self.0.fetch_account(now_ms).await
    }
    async fn fetch_account_since(
        &self,
        now_ms: u64,
        min_fresh_at: Instant,
    ) -> Result<VenueAccountState> {
        self.0.fetch_account_since(now_ms, min_fresh_at).await
    }
    async fn shutdown_position(&self, ms: u64, fence: Instant) -> Result<(u64, Decimal)> {
        self.0.shutdown_position(ms, fence).await
    }
    async fn submit_order(&self, req: &VenueOrderReq) -> Result<VenueOrderResult> {
        self.0.submit_order(req).await
    }
    async fn submit_with_journal(
        &self,
        req: &VenueOrderReq,
        before_send: &mut BeforeSend<'_>,
    ) -> Result<VenueOrderResult> {
        self.0.submit_with_journal(req, before_send).await
    }
    async fn submit_with_journal_urgent(
        &self,
        req: &VenueOrderReq,
        before_send: &mut BeforeSend<'_>,
    ) -> Result<VenueOrderResult> {
        self.0.submit_with_journal_urgent(req, before_send).await
    }
    fn recovery_scope(&self) -> Option<String> {
        self.0.recovery_scope()
    }
    async fn recovery_lookup(
        &self,
        req: &VenueOrderReq,
        oid: Option<&str>,
        market_id: u32,
        intent_ns: aleph_domain::JournalNs,
    ) -> Result<RecoveryLookup> {
        self.0.recovery_lookup(req, oid, market_id, intent_ns).await
    }
    async fn shutdown_lookup(
        &self,
        req: &VenueOrderReq,
        oid: Option<&str>,
        market_id: u32,
        intent_ns: aleph_domain::JournalNs,
    ) -> Result<RecoveryLookup> {
        self.0.shutdown_lookup(req, oid, market_id, intent_ns).await
    }
    async fn cancel_all(&self) -> Result<usize> {
        self.0.cancel_all().await
    }
    async fn cancel_all_since(&self, now_ms: u64, min_fresh_at: Instant) -> Result<usize> {
        self.0.cancel_all_since(now_ms, min_fresh_at).await
    }
    fn price_tick_at(&self, price: Decimal) -> Option<Decimal> {
        self.0.price_tick_at(price)
    }
    fn has_price_quantizer(&self) -> bool {
        self.0.has_price_quantizer()
    }
    fn quantize_limit_price(&self, price: Decimal, is_buy: bool) -> Option<Decimal> {
        self.0.quantize_limit_price(price, is_buy)
    }
    fn has_fast_book_feed(&self) -> bool {
        self.0.has_fast_book_feed()
    }
    fn try_read_fast_book(&self, now_ms: u64) -> Option<NormalizedLegBook> {
        self.0.try_read_fast_book(now_ms)
    }
    fn try_read_local_book_nonblocking(&self, now_ms: u64) -> Option<NormalizedLegBook> {
        self.0.try_read_local_book_nonblocking(now_ms)
    }
    fn has_fast_terminal_feed(&self) -> bool {
        self.0.has_fast_terminal_feed()
    }
    fn try_poll_order_terminal_fast(
        &self,
        client_order_id: &str,
        exchange_order_id: Option<&str>,
    ) -> Option<VenueOrderResult> {
        self.0
            .try_poll_order_terminal_fast(client_order_id, exchange_order_id)
    }
    /// Delegates to `self.sim().cancel_order(...)` so resting `SimVenuePort` orders cancel
    /// individually; delegates injecting cancel faults for passive exits should override this too.
    async fn cancel_order(
        &self,
        client_order_id: &str,
        exchange_order_id: Option<&str>,
    ) -> Result<()> {
        self.0
            .cancel_order(client_order_id, exchange_order_id)
            .await
    }
    async fn query_order_terminal(
        &self,
        client_order_id: &str,
        exchange_order_id: Option<&str>,
    ) -> Result<Option<VenueOrderResult>> {
        self.0
            .query_order_terminal(client_order_id, exchange_order_id)
            .await
    }
    async fn query_order_terminal_urgent(
        &self,
        client_order_id: &str,
        exchange_order_id: Option<&str>,
    ) -> Result<Option<VenueOrderResult>> {
        self.0
            .query_order_terminal_urgent(client_order_id, exchange_order_id)
            .await
    }
    async fn resolve_order_fill_vwap(
        &self,
        order_id: &str,
        filled_qty: Decimal,
    ) -> Option<Decimal> {
        self.0.resolve_order_fill_vwap(order_id, filled_qty).await
    }
    fn try_read_funding_sample(
        &self,
        now_ms: u64,
    ) -> Option<crate::runtime::venue_port::VenueLegFundingSample> {
        self.0.try_read_funding_sample(now_ms)
    }
    fn try_read_oracle_sample(
        &self,
        now_ms: u64,
    ) -> Option<crate::strategy::venue_guards::ReferenceOracleSample> {
        self.0.try_read_oracle_sample(now_ms)
    }
    fn last_submit_ack_rtt_ms(&self) -> Option<u64> {
        self.0.last_submit_ack_rtt_ms()
    }
}

/// Shared clock-advancing fill/unwind test port used across jump/valuation/fill-clock suites.
#[derive(Clone)]
pub(crate) struct TimedFillPortInner {
    pub(crate) sim: SimVenuePort,
    pub(crate) clock: VirtualClock,
    pub(crate) cancel_ms: u64,
    pub(crate) fill_ms: u64,
    pub(crate) first_submit_advances: bool,
    pub(crate) fail_fetch_after_cancel: bool,
    pub(crate) swap_unwind_book: Option<NormalizedLegBook>,
    pub(crate) submit_sleep_ms: u64,
}

pub(crate) type TimedFillPort = HookedPort<TimedFillPortInner>;

impl TimedFillPort {
    pub(crate) fn new(
        sim: SimVenuePort,
        clock: &VirtualClock,
        cancel_ms: u64,
        fill_ms: u64,
        first_submit_advances: bool,
    ) -> Self {
        HookedPort(TimedFillPortInner {
            sim,
            clock: clock.clone(),
            cancel_ms,
            fill_ms,
            first_submit_advances,
            fail_fetch_after_cancel: false,
            swap_unwind_book: None,
            submit_sleep_ms: 0,
        })
    }
}

#[async_trait]
impl SimPortDelegate for TimedFillPortInner {
    fn sim(&self) -> &SimVenuePort {
        &self.sim
    }
    async fn fetch_book(&self, now_ms: u64) -> Result<NormalizedLegBook> {
        if self.sim.submitted_orders().len() == 1 {
            if self.fail_fetch_after_cancel {
                anyhow::bail!("simulated_unwind_book_fetch_error");
            }
            if let Some(ref bk) = self.swap_unwind_book {
                self.sim.set_book(bk.clone());
                return Ok(bk.clone());
            }
        }
        self.sim.fetch_book(now_ms).await
    }
    async fn submit_order(&self, req: &VenueOrderReq) -> Result<VenueOrderResult> {
        if self.first_submit_advances || !self.sim.submitted_orders().is_empty() {
            if self.submit_sleep_ms > 0 {
                tokio::time::sleep(Duration::from_millis(self.submit_sleep_ms)).await;
            }
            if self.fill_ms != 0 {
                self.clock
                    .set_ms(self.fill_ms.max(self.clock.now_unix_ms()));
            }
        }
        self.sim.submit_order(req).await
    }
    fn try_read_fast_book(&self, t: u64) -> Option<NormalizedLegBook> {
        if !self.sim.has_fast_book_feed() {
            return None;
        }
        if self.sim.submitted_orders().len() == 1 {
            if self.fail_fetch_after_cancel {
                return None;
            }
            if let Some(ref bk) = self.swap_unwind_book {
                self.sim.set_book(bk.clone());
                return Some(bk.clone());
            }
        }
        self.sim.try_read_fast_book(t)
    }
    /// Delegates to `self.sim().cancel_order(...)` so resting `SimVenuePort` orders cancel
    /// individually; delegates injecting cancel faults for passive exits should override this too.
    async fn cancel_order(&self, cid: &str, oid: Option<&str>) -> Result<()> {
        if self.cancel_ms != 0 {
            self.clock.set_ms(self.cancel_ms);
        }
        self.sim.cancel_order(cid, oid).await
    }
}
