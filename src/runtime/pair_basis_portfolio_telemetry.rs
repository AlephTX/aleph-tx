//! Structured execution telemetry and Oasis-compatible [`TelemetrySink`] export for
//! [`super::run_guarded_portfolio_loop`].
//!
//! Uses `exchange = "pair_basis_portfolio"` so records are strictly isolated from legacy
//! `aleph-tx-live` and `aleph-tx-arcus-xyz` SQLite session filters, deduplicates venue equity
//! across heterogeneous slots (`TradeXYZ` + `Entropy` + `Arcus` + `BULK`), and never blocks
//! the trading hot path.

use crate::daily_loss::DailyLossSnapshot;
#[cfg(test)]
use crate::runtime::app_harness::ShutdownLatch;
use crate::runtime::venue_port::{VenueAccountState, VenuePort};
pub(super) use crate::runtime::venue_port::{
    looks_like_rate_limit, looks_like_transient_outage, outage_backoff_ms,
    transient_error_backoff_ms,
};
use crate::strategy::pair_basis::{FxQuote, HaltState, PairBasisConfig, PairBasisCoordinator};
use crate::telemetry_sink::{
    InlineLabel, PairBasisSnapshotExt, SessionInfo, StrategySnapshot, TelemetrySink,
};
use rust_decimal::prelude::ToPrimitive;
use std::collections::BTreeMap;
use std::time::{Duration, Instant};

#[path = "pair_basis_portfolio_budget.rs"]
mod budget;
#[path = "pair_basis_cash_telemetry.rs"]
mod cash;
#[path = "pair_basis_quote_consumption.rs"]
mod consumption;
#[path = "pair_basis_portfolio_ranking.rs"]
mod ranking;
#[path = "pair_basis_portfolio_rotation.rs"]
pub(super) mod rotation;
pub(super) use budget::{
    PortfolioRankingBudget, SlotSiblingState, VirtualSweepOverlay,
    observe_portfolio_funding_settlements, slot_effective_imr, slot_effective_imr_raw,
    uses_per_leg_venue_open, validate_caps_and_policy,
};
pub(super) use rotation::{PortfolioRotationState, next_passive_wake_at, sleep_interruptible};

const TELEMETRY_TARGET: &str = module_path!();
const SNAPSHOT_INTERVAL: Duration = Duration::from_secs(5);

/// Preserve progress through account sweeps. An interrupted slot gets
/// one retry behind peers of the same class, never ahead of a residual.
/// A second timeout ends its turn so a whole slow class cannot block the rest.
pub(super) struct SlotPass {
    visited: Vec<bool>,
    deferred: Vec<bool>,
}

impl SlotPass {
    pub(super) fn new(n: usize) -> Self {
        Self {
            visited: vec![false; n],
            deferred: vec![false; n],
        }
    }
    pub(super) fn visited(&self, idx: usize) -> bool {
        self.visited[idx]
    }
    pub(super) fn visit(&mut self, idx: usize) {
        self.visited[idx] = true;
    }
    pub(super) fn defer_once(&mut self, idx: usize) {
        if !self.deferred[idx] {
            self.visited[idx] = false;
            self.deferred[idx] = true;
        }
    }
    pub(super) fn reset(&mut self) {
        self.visited.fill(false);
        self.deferred.fill(false);
    }
    #[cfg(test)]
    pub(super) fn order<P: VenuePort, H: VenuePort>(
        &self,
        coords: &[PairBasisCoordinator<P, H>],
        now_ms: u64,
        fx: &mut impl FnMut(&str, &str, u64) -> Option<FxQuote>,
    ) -> Vec<usize> {
        self.order_with_budget(coords, now_ms, fx, None)
    }

    pub(super) fn order_with_budget<P: VenuePort, H: VenuePort>(
        &self,
        coords: &[PairBasisCoordinator<P, H>],
        now_ms: u64,
        fx: &mut impl FnMut(&str, &str, u64) -> Option<FxQuote>,
        budget: Option<PortfolioRankingBudget<'_>>,
    ) -> Vec<usize> {
        let mut order: Vec<usize> = (0..coords.len()).collect();
        self.rerank_tail_with_budget(&mut order, coords, now_ms, fx, budget);
        // A reconcile checkpoint can resume a partially visited pass. Keep the same
        // executable slots for initial rotation planning, tail replans and dispatch.
        // Residuals and resting exits need supervision even after their regular turn.
        order.retain(|&idx| {
            !self.visited(idx)
                || coords[idx]
                    .confirmed_unplanned_residual_since_ms()
                    .is_some()
                || coords[idx].has_active_passive_exit()
        });
        order
    }

    pub(super) fn rerank_tail_with_budget<P: VenuePort, H: VenuePort>(
        &self,
        tail: &mut [usize],
        coords: &[PairBasisCoordinator<P, H>],
        now_ms: u64,
        fx: &mut impl FnMut(&str, &str, u64) -> Option<FxQuote>,
        budget: Option<PortfolioRankingBudget<'_>>,
    ) {
        if tail.len() <= 1 {
            return;
        }
        ranking::sort_slot_indices_with_budget(tail, coords, now_ms, fx, budget);
        if self.deferred.contains(&true) {
            tail.sort_by_key(|&idx| {
                let c = &coords[idx];
                if c.confirmed_unplanned_residual_since_ms().is_some() {
                    (0, false)
                } else if c.has_active_passive_exit() {
                    (1, self.deferred[idx])
                } else {
                    (
                        if c.has_open_position() { 2 } else { 3 },
                        self.deferred[idx],
                    )
                }
            });
        }
    }
}

/// Rank portfolio slots for execution priority on each decision tick (zero extra network calls):
/// 1. Slots holding a **confirmed** unplanned single-leg residual ALWAYS run first (earliest
///    `unplanned_residual_since_ms` first, then config order) so `EmergencyReduceLeg` executes
///    before balanced open slots can consume the `200 ms` ADL SLA.
/// 2. Balanced open-inventory slots run next in deterministic config order so exits release capital.
/// 3. Flat slots with fresh local/SHM books run last in descending **net expected edge** (after
///    4-leg roundtrip taker fees), channeling scarce portfolio/venue capital to the highest-alpha
///    pair across heterogeneous venues (e.g. `3.60 bp` `TradeXYZ<->Entropy` vs `6.30 bp` `Arcus<->TradeXYZ`).
/// 4. Ties and slots without fresh fast books preserve deterministic config order.
#[cfg(test)]
pub(crate) fn prioritize_slot_indices<P, H, F>(
    coords: &[PairBasisCoordinator<P, H>],
    now_ms: u64,
    fx_provider: &mut F,
) -> Vec<usize>
where
    P: VenuePort,
    H: VenuePort,
    F: FnMut(&str, &str, u64) -> Option<FxQuote>,
{
    ranking::prioritize_slot_indices_with_budget(coords, now_ms, fx_provider, None)
}

pub(crate) use super::slot_caps::SiblingBudgetSnapshot;

/// Evaluate portfolio-wide open-position valuation freshness and aggregate/venue notional caps
/// for a candidate entry clip. Fails closed with `stale_open_position_valuation` whenever any
/// open slot's valuation has expired or is missing at `ts_ms`.
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(crate) fn portfolio_notional_entry_block_reason(
    open_valuation_window: Option<(u64, u64)>,
    ts_ms: u64,
    agg_notional: f64,
    clip: f64,
    portfolio_max_notional_usd: f64,
    p_allowed: bool,
    h_allowed: bool,
) -> Option<&'static str> {
    portfolio_notional_entry_block_reason_with_basis(
        open_valuation_window,
        ts_ms,
        agg_notional,
        clip,
        portfolio_max_notional_usd,
        p_allowed,
        h_allowed,
        super::config::PortfolioNotionalCapBasis::LegacyOneSide,
    )
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(crate) fn portfolio_notional_entry_block_reason_with_basis(
    open_valuation_window: Option<(u64, u64)>,
    ts_ms: u64,
    agg_notional: f64,
    clip: f64,
    portfolio_max_notional_usd: f64,
    p_allowed: bool,
    h_allowed: bool,
    basis: super::config::PortfolioNotionalCapBasis,
) -> Option<&'static str> {
    if ts_ms == 0 || !open_valuation_window.is_some_and(|(lo, hi)| ts_ms >= lo && ts_ms <= hi) {
        return Some("stale_open_position_valuation");
    }
    let scale = match basis {
        super::config::PortfolioNotionalCapBasis::LegacyOneSide => 1.0,
        super::config::PortfolioNotionalCapBasis::TwoLegGross => 2.0,
    };
    if !((agg_notional + clip) * scale <= portfolio_max_notional_usd + 1e-6
        && p_allowed
        && h_allowed)
    {
        return Some("portfolio_notional_cap");
    }
    None
}

pub(super) struct PortfolioTelemetry {
    sink: Option<TelemetrySink>,
    pending_session: Option<consumption::PortfolioSession>,
    venue_accounts: BTreeMap<&'static str, (f64, f64)>,
    venue_account_observed_ms: BTreeMap<&'static str, u64>,
    venue_intra_margin_consumed: BTreeMap<&'static str, f64>,
    slot_intra_margin_consumed: BTreeMap<(String, &'static str), f64>,
    venue_cooldowns: BTreeMap<&'static str, (u32, u64)>,
    venue_shutdown_fence_until: [u64; super::slot_caps::VENUE_SLOT_CAP_LEN],
    use_shared_rest_load: bool,
    session_start_equity: f64,
    daily_loss: Option<DailyLossSnapshot>,
    portfolio_halted: bool,
    portfolio_halt_state: HaltState,
    last_snapshot: Option<Instant>,
}

impl PortfolioTelemetry {
    #[cfg(test)]
    pub(super) fn from_env(_portfolio: &str, _start_ms: u64) -> Self {
        let mut tel = Self::with_sink(None);
        // Isolate unit-test telemetry instances from the process-global `rest_load` static
        // so parallel tests using synthetic timestamps never cross-contaminate each other.
        tel.use_shared_rest_load = false;
        tel
    }

    pub(super) fn prepare_from_slots<P: VenuePort, H: VenuePort>(
        safe_portfolio: &str,
        start_ms: u64,
        slots: &[(PairBasisConfig, P, H)],
    ) -> Self {
        let session = SessionInfo {
            session_id: format!("pair-basis-{safe_portfolio}-{start_ms}"),
            network: "mainnet".to_owned(),
            exchange: "pair_basis_portfolio".to_owned(),
            symbol: safe_portfolio.to_owned(),
            market_id: 0,
            account: 0,
            hedge_account: Some("multi_venue".to_owned()),
        };
        let header = consumption::PortfolioSession::new(session, slots);
        let mut tel = Self::with_sink(None);
        tel.pending_session = Some(header);
        tel
    }

    /// Seed a read-only shadow [`PortfolioTelemetry`] with synthetic venue accounts sufficient
    /// to cover `caps.portfolio_max_notional_usd` under `caps.max_venue_leverage` (minimum
    /// `$1,000` per venue), so shadow sweeps enforce aggregate `portfolio_max_notional_usd`,
    /// `notional_cap_basis`, cooldowns, and daily-loss/reserve gates without live credentials.
    pub(super) fn new_shadow<P: VenuePort, H: VenuePort>(
        coords: &[PairBasisCoordinator<P, H>],
        caps: super::PortfolioRiskCaps,
        start_ms: u64,
    ) -> Self {
        let mut tel = Self::with_sink(None);
        let lev = if caps.max_venue_leverage.is_finite() && caps.max_venue_leverage > 0.0 {
            caps.max_venue_leverage
        } else {
            1.0
        };
        let per_venue_eq = if caps.portfolio_max_notional_usd.is_finite()
            && caps.portfolio_max_notional_usd > 0.0
        {
            (caps.portfolio_max_notional_usd / lev).max(1_000.0)
        } else {
            1_000.0
        };
        let synth = VenueAccountState {
            equity_usd: per_venue_eq,
            available_margin_usd: per_venue_eq,
            position_qty: rust_decimal::Decimal::ZERO,
            open_orders_count: 0,
            is_authoritative: true,
            observed_at_ms: start_ms.max(1),
        };
        for c in coords {
            let cfg = c.config();
            tel.record_venue_account(cfg.primary.venue.as_str(), &synth);
            tel.record_venue_account(cfg.hedge.venue.as_str(), &synth);
        }
        tel.finalize_session_start();
        tel
    }

    /// Open the telemetry JSONL sink only after all startup checks, journal locks,
    /// and early shutdown/drain guards succeed so aborted starts never leak unclosed sessions.
    pub(super) fn open_session(&mut self) {
        if let Some(header) = self.pending_session.take() {
            self.sink = TelemetrySink::from_env_record(header.session_id(), &header);
        }
    }

    #[cfg(test)]
    pub(super) fn open_session_in_dir(&mut self, dir: &std::path::Path) {
        if let Some(header) = self.pending_session.take() {
            self.sink = TelemetrySink::open_record(dir, header.session_id(), &header).ok();
        }
    }

    fn with_sink(sink: Option<TelemetrySink>) -> Self {
        Self {
            sink,
            pending_session: None,
            venue_accounts: BTreeMap::new(),
            venue_account_observed_ms: BTreeMap::new(),
            venue_intra_margin_consumed: BTreeMap::new(),
            slot_intra_margin_consumed: BTreeMap::new(),
            venue_cooldowns: BTreeMap::new(),
            venue_shutdown_fence_until: [0; super::slot_caps::VENUE_SLOT_CAP_LEN],
            use_shared_rest_load: true,
            session_start_equity: 0.0,
            daily_loss: None,
            portfolio_halted: false,
            portfolio_halt_state: HaltState::Running,
            last_snapshot: None,
        }
    }

    pub(super) fn set_daily_loss_snapshot(&mut self, snapshot: DailyLossSnapshot) {
        self.daily_loss = Some(snapshot);
    }

    pub(super) fn set_portfolio_halted(&mut self, halted: bool) {
        self.portfolio_halted = halted;
        if halted {
            self.portfolio_halt_state =
                self.portfolio_halt_state.max(HaltState::RiskFlattenAllowed);
        } else {
            self.portfolio_halt_state = HaltState::Running;
        }
    }

    pub(super) fn set_portfolio_halt_state(&mut self, state: HaltState) {
        if state == HaltState::Running {
            self.portfolio_halted = false;
            self.portfolio_halt_state = HaltState::Running;
        } else {
            self.portfolio_halted = true;
            self.portfolio_halt_state = self.portfolio_halt_state.max(state);
        }
    }

    pub(super) fn effective_halt_state<P: VenuePort, H: VenuePort>(
        &self,
        coords: &[PairBasisCoordinator<P, H>],
    ) -> HaltState {
        let mut state = self.portfolio_halt_state;
        if self.portfolio_halted && state == HaltState::Running {
            state = HaltState::RiskFlattenAllowed;
        }
        for c in coords {
            state = state.max(c.halt_state());
        }
        state
    }

    /// Record a transient/429 error for a pair and arm exponential entry cooldown ONLY on the
    /// implicated venue(s), keeping unrelated healthy venues trading at full speed.
    pub(super) fn record_pair_error(
        &mut self,
        p_venue: &'static str,
        h_venue: &'static str,
        err_str: &str,
        now_ms: u64,
    ) -> u64 {
        let lower = err_str.to_ascii_lowercase();
        let rate_limited = looks_like_rate_limit(err_str);
        let outage = rate_limited || looks_like_transient_outage(&lower);
        let p_hit = lower.contains(p_venue) || lower.contains("primary");
        let h_hit = lower.contains(h_venue) || lower.contains("hedge");
        let targets: &[&'static str] = match (p_hit, h_hit) {
            (true, false) => &[p_venue],
            (false, true) => &[h_venue],
            _ => &[p_venue, h_venue],
        };
        targets
            .iter()
            .map(|&v| self.record_venue_error(v, outage, rate_limited, now_ms))
            .max()
            .unwrap_or_default()
    }

    pub(super) fn record_venue_error(
        &mut self,
        venue: &'static str,
        outage: bool,
        rate_limited: bool,
        now_ms: u64,
    ) -> u64 {
        let entry = self.venue_cooldowns.entry(venue).or_insert((0, 0));
        entry.0 = entry.0.saturating_add(1);
        let bo = if outage || rate_limited {
            outage_backoff_ms(entry.0)
        } else {
            transient_error_backoff_ms(entry.0, false)
        };
        entry.1 = entry.1.max(now_ms.saturating_add(bo));
        // Only genuine HTTP 429 / WAF rate-limit errors arm the shared IP-pool cooldown and
        // shutdown fence. Non-429 5xx/timeouts and local lineage/validation errors stay in
        // local retry backoff so they never skip cancel/flatten on unrelated sibling slots.
        if rate_limited {
            if let Some(idx) = super::slot_caps::venue_index_from_str(venue) {
                self.venue_shutdown_fence_until[idx] =
                    self.venue_shutdown_fence_until[idx].max(entry.1);
            }
            if self.use_shared_rest_load {
                crate::order_budget::rest_load::record_venue_cooldown_by_name(venue, entry.1);
            }
        }
        bo
    }

    /// True iff `venue` currently has an active 429/rate-limit fence (local or shared IP ring)
    /// that must be honored by [`super::reconcile::shutdown_and_verify_portfolio_observed`].
    pub(super) fn venue_shutdown_fenced(
        &self,
        venue: crate::runtime::venue_port::VenueKind,
        now_ms: u64,
    ) -> bool {
        let local = now_ms < self.venue_shutdown_fence_until[super::slot_caps::venue_index(venue)];
        local
            || (self.use_shared_rest_load
                && now_ms
                    < crate::order_budget::rest_load::shared_venue_cooldown_until_ms(
                        venue.as_str(),
                    ))
    }

    pub(super) fn record_venue_healthy(&mut self, venue: &'static str, now_ms: u64) {
        if let Some(entry) = self.venue_cooldowns.get_mut(venue)
            && now_ms >= entry.1
        {
            entry.0 = 0;
        }
    }

    pub(super) fn venue_in_cooldown(&self, venue: &'static str, now_ms: u64) -> bool {
        let local = self
            .venue_cooldowns
            .get(venue)
            .is_some_and(|&(_, until)| now_ms < until);
        local
            || (self.use_shared_rest_load
                && now_ms < crate::order_budget::rest_load::shared_venue_cooldown_until_ms(venue))
    }

    /// A pending slot may retry only after both venues cool down. The earliest
    /// such retry and the normal periodic sweep bound passive wait and idle poll.
    pub(super) fn checkpoint_at<P: VenuePort, H: VenuePort>(
        &self,
        coords: &[PairBasisCoordinator<P, H>],
        last: Instant,
        interval: Duration,
        now_ms: u64,
    ) -> Instant {
        let now = Instant::now();
        let mut wait = interval.saturating_sub(now.saturating_duration_since(last));
        let until = |v| self.venue_cooldowns.get(v).map_or(0, |&(_, t)| t);
        for c in coords
            .iter()
            .filter(|c| c.has_pending_position_confirmation())
        {
            let cfg = c.config();
            let retry = until(cfg.primary.venue.as_str()).max(until(cfg.hedge.venue.as_str()));
            wait = wait.min(Duration::from_millis(retry.saturating_sub(now_ms)));
        }
        now.checked_add(wait).unwrap_or(now)
    }

    pub(super) fn any_slot_uncooled<P: VenuePort, H: VenuePort>(
        &self,
        coords: &[PairBasisCoordinator<P, H>],
        now_ms: u64,
    ) -> bool {
        coords.iter().any(|c| {
            !self.venue_in_cooldown(c.config().primary.venue.as_str(), now_ms)
                && !self.venue_in_cooldown(c.config().hedge.venue.as_str(), now_ms)
        })
    }

    pub(super) fn record_venue_account(&mut self, venue: &'static str, acct: &VenueAccountState) {
        if !acct.equity_usd.is_finite() || !acct.available_margin_usd.is_finite() {
            return;
        }
        let prev_obs = self
            .venue_account_observed_ms
            .get(venue)
            .copied()
            .unwrap_or(0);
        if prev_obs > 0 && (!acct.is_authoritative || acct.observed_at_ms < prev_obs) {
            return;
        }
        self.venue_accounts
            .insert(venue, (acct.equity_usd, acct.available_margin_usd));
        self.venue_intra_margin_consumed.insert(venue, 0.0);
        self.slot_intra_margin_consumed
            .retain(|(_, v), _| *v != venue);
        if acct.is_authoritative && acct.equity_usd > 0.0 && acct.observed_at_ms > 0 {
            self.venue_account_observed_ms
                .entry(venue)
                .and_modify(|prev| *prev = (*prev).max(acct.observed_at_ms))
                .or_insert(acct.observed_at_ms);
        }
    }

    pub(super) fn record_intra_window_margin_entry(
        &mut self,
        venue: &'static str,
        margin_usd: f64,
    ) {
        if margin_usd.is_finite() && margin_usd > 0.0 {
            let entry = self.venue_intra_margin_consumed.entry(venue).or_insert(0.0);
            *entry = (*entry + margin_usd).max(0.0);
        }
    }

    pub(super) fn release_intra_window_margin_exit(
        &mut self,
        venue: &'static str,
        margin_usd: f64,
    ) {
        if margin_usd.is_finite()
            && margin_usd > 0.0
            && let Some(entry) = self.venue_intra_margin_consumed.get_mut(venue)
        {
            *entry = (*entry - margin_usd).max(0.0);
        }
    }

    pub(super) fn finalize_session_start(&mut self) {
        self.session_start_equity = self.total_equity_usd();
    }

    pub(super) fn total_equity_usd(&self) -> f64 {
        self.venue_accounts.values().map(|(eq, _)| *eq).sum()
    }

    pub(super) fn total_available_margin_usd(&self) -> f64 {
        self.venue_accounts.values().map(|(_, avail)| *avail).sum()
    }

    /// Exchange-agnostic per-venue entry admission gate enforcing both margin utilization and
    /// venue-level gross leverage caps dynamically against the latest reconciled venue equity.
    #[cfg(test)]
    pub(super) fn venue_allows_entry(
        &self,
        venue: &'static str,
        venue_open_notional_usd: f64,
        clip_usd: f64,
        max_venue_margin_util: f64,
        max_venue_leverage: f64,
    ) -> bool {
        self.venue_allows_entry_with_extra_margin(
            venue,
            venue_open_notional_usd,
            clip_usd,
            0.0,
            max_venue_margin_util,
            max_venue_leverage,
        )
    }

    pub(super) fn build_snapshot<P: VenuePort, H: VenuePort>(
        &self,
        coords: &[PairBasisCoordinator<P, H>],
    ) -> StrategySnapshot {
        let equity = self.total_equity_usd();
        let avail = self.total_available_margin_usd();
        let margin_usage = if equity > 0.0 {
            ((equity - avail).max(0.0) / equity).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let open_notional: f64 = coords
            .iter()
            .map(PairBasisCoordinator::open_notional_usd)
            .sum();
        let open_slots = coords
            .iter()
            .filter(|c| !c.core().inv_primary().is_zero() || !c.core().inv_hedge().is_zero())
            .count();
        let abs_net_imbalance: f64 = coords
            .iter()
            .map(|c| {
                (c.core().inv_primary() + c.core().inv_hedge())
                    .abs()
                    .to_f64()
                    .unwrap_or(0.0)
            })
            .sum();
        let halt_state = self.effective_halt_state(coords);
        let (executed, unwinds, signals) = coords.iter().fold((0_u64, 0_u64, 0_u64), |acc, c| {
            let m = c.metrics();
            (
                acc.0 + m.executed_entries + m.executed_exits,
                acc.1 + m.orphan_unwinds,
                acc.2 + m.signals_enter + m.signals_exit,
            )
        });
        let total_fees: f64 = coords.iter().map(|c| c.metrics().total_est_fees_usd).sum();
        StrategySnapshot {
            equity,
            session_start_equity: self.session_start_equity,
            available_balance: avail,
            margin_usage,
            confirmed_position: abs_net_imbalance,
            pending_exposure: open_notional,
            total_fees,
            fill_count: executed,
            orders_placed: signals,
            orders_rejected: unwinds,
            active_orders: u32::try_from(open_slots).unwrap_or(u32::MAX),
            daily_loss: self.daily_loss,
            defense_regime: Some(if halt_state != HaltState::Running {
                "halt"
            } else {
                "normal"
            }),
            ..StrategySnapshot::default()
        }
    }

    /// Build strictly additive M51 portfolio observability fields (`halt_state`, true USD
    /// unhedged residual + worst offending pair, `residual_progress_resets`, `arrival_rtt_ms`,
    /// and `authoritative_step_size` drift count/warning).
    pub(super) fn build_snapshot_ext<P: VenuePort, H: VenuePort>(
        &self,
        coords: &[PairBasisCoordinator<P, H>],
    ) -> PairBasisSnapshotExt {
        let halt_state = self.effective_halt_state(coords);
        let mut total_residual_usd = 0.0_f64;
        let mut any_unpriced_residual = false;
        let mut worst_usd: Option<(f64, &str)> = None;
        let mut worst_unpriced_base: Option<(f64, &str)> = None;
        let mut residual_progress_resets = 0_u64;
        let mut max_arrival_rtt_ms: Option<f64> = None;
        let mut step_size_drift_count = 0_u64;
        let mut first_drift_warning: Option<String> = None;

        for c in coords {
            let abs_res_dec = (c.core().inv_primary() + c.core().inv_hedge()).abs();
            if !abs_res_dec.is_zero() {
                match c.unhedged_residual_usd() {
                    Some(usd) if usd.is_finite() && usd >= 0.0 => {
                        total_residual_usd += usd;
                        if usd > 0.0 && worst_usd.is_none_or(|(best, _)| usd > best) {
                            worst_usd = Some((usd, c.config().pair_id.as_str()));
                        }
                    }
                    _ => {
                        any_unpriced_residual = true;
                        let base_qty = abs_res_dec
                            .to_f64()
                            .filter(|v| v.is_finite())
                            .unwrap_or(0.0);
                        if worst_unpriced_base.is_none_or(|(best, _)| base_qty > best) {
                            worst_unpriced_base = Some((base_qty, c.config().pair_id.as_str()));
                        }
                    }
                }
            }
            residual_progress_resets =
                residual_progress_resets.saturating_add(c.residual_progress_resets());
            if let Some(rtt) = c.observed_arrival_ms()
                && rtt.is_finite()
                && rtt >= 0.0
            {
                max_arrival_rtt_ms = Some(max_arrival_rtt_ms.map_or(rtt, |prev| prev.max(rtt)));
            }
            let drifts = c.step_size_drift_count();
            if drifts > 0 {
                step_size_drift_count = step_size_drift_count.saturating_add(drifts);
                if first_drift_warning.is_none() {
                    first_drift_warning = c.step_size_drift_warning();
                }
            }
        }

        let unhedged_residual_usd = if !any_unpriced_residual && total_residual_usd.is_finite() {
            Some(total_residual_usd)
        } else {
            None
        };
        let worst_residual_pair_id = if any_unpriced_residual {
            worst_unpriced_base
                .map(|(_, id)| id)
                .or_else(|| worst_usd.map(|(_, id)| id))
        } else {
            worst_usd
                .map(|(_, id)| id)
                .or_else(|| worst_unpriced_base.map(|(_, id)| id))
        }
        .map(InlineLabel::from_str_trunc);
        let step_size_drift_warning = if step_size_drift_count > 0 {
            let text = match first_drift_warning {
                Some(first) if step_size_drift_count == 1 => first,
                Some(first) => format!("{step_size_drift_count} legs drifted (e.g. {first})"),
                None => format!("{step_size_drift_count} legs drifted"),
            };
            Some(InlineLabel::from_str_trunc(&text))
        } else {
            None
        };

        PairBasisSnapshotExt {
            halt_state: Some(halt_state.as_str()),
            unhedged_residual_usd,
            worst_residual_pair_id,
            residual_progress_resets: Some(residual_progress_resets),
            arrival_rtt_ms: max_arrival_rtt_ms.map(|ms| (ms * 100.0).round() / 100.0),
            step_size_drift_count: Some(step_size_drift_count),
            step_size_drift_warning,
        }
    }

    pub(super) fn emit_snapshot_now<P: VenuePort, H: VenuePort>(
        &mut self,
        coords: &[PairBasisCoordinator<P, H>],
    ) {
        if self.sink.is_none() {
            return;
        }
        self.last_snapshot = Some(Instant::now());
        let snap = self.build_snapshot(coords);
        let ext = self.build_snapshot_ext(coords);
        if let Some(sink) = &self.sink {
            sink.pair_basis_snapshot(snap, ext);
        }
    }

    pub(super) fn maybe_emit_snapshot<P: VenuePort, H: VenuePort>(
        &mut self,
        coords: &[PairBasisCoordinator<P, H>],
    ) {
        if self.sink.is_none() {
            return;
        }
        if self
            .last_snapshot
            .is_some_and(|prev| prev.elapsed() < SNAPSHOT_INTERVAL)
        {
            return;
        }
        self.emit_snapshot_now(coords);
    }

    pub(super) fn log_heartbeat<P: VenuePort, H: VenuePort>(
        &self,
        portfolio_id: &str,
        draining: bool,
        coords: &[PairBasisCoordinator<P, H>],
    ) {
        let open_slots = coords
            .iter()
            .filter(|c| !c.core().inv_primary().is_zero() || !c.core().inv_hedge().is_zero())
            .count();
        let open_notional_usd: f64 = coords
            .iter()
            .map(PairBasisCoordinator::open_notional_usd)
            .sum();
        let sum_u64 = |f: fn(&crate::strategy::pair_basis::PairBasisMetrics) -> u64| -> u64 {
            coords.iter().map(|c| f(c.metrics())).sum()
        };
        let est_fees: f64 = coords.iter().map(|c| c.metrics().total_est_fees_usd).sum();
        let unpriced_reserve: f64 = coords
            .iter()
            .map(|c| c.metrics().unpriced_loss_reserve_usd)
            .sum();
        tracing::info!(
            portfolio_id,
            pair_count = coords.len(),
            draining,
            open_slots,
            open_notional_usd = (open_notional_usd * 100.0).round() / 100.0,
            equity_usd = (self.total_equity_usd() * 100.0).round() / 100.0,
            available_margin_usd = (self.total_available_margin_usd() * 100.0).round() / 100.0,
            ticks = sum_u64(|m| m.ticks),
            book_errs = sum_u64(|m| m.book_errors),
            signals_enter = sum_u64(|m| m.signals_enter),
            signals_exit = sum_u64(|m| m.signals_exit),
            executed_entries = sum_u64(|m| m.executed_entries),
            executed_exits = sum_u64(|m| m.executed_exits),
            passive_exit_fills = sum_u64(|m| m.passive_exit_fills),
            passive_exit_ioc_bypasses = sum_u64(|m| m.passive_exit_ioc_bypasses),
            timeout_exit_deferrals = sum_u64(|m| m.timeout_exit_deferrals),
            imminent_funding_exits = sum_u64(|m| m.imminent_funding_exits_emitted),
            imminent_funding_passive_preempts = sum_u64(|m| m.imminent_funding_passive_preempts),
            cap_rotation_exits = sum_u64(|m| m.cap_rotation_exits_emitted),
            cap_rotation_passive_preempts = sum_u64(|m| m.cap_rotation_passive_preempts),
            total_est_fees_usd = (est_fees * 10_000.0).round() / 10_000.0,
            incomplete_cash_cycles = sum_u64(|m| m.incomplete_cash_cycles),
            unpriced_loss_reserve_usd = (unpriced_reserve * 10_000.0).round() / 10_000.0,
            orphan_unwinds = sum_u64(|m| m.orphan_unwinds),
            leg2_liquidity_blocks = sum_u64(|m| m.leg2_liquidity_blocks),
            cooldown_blocks = sum_u64(|m| m.cooldown_blocks),
            "pair_basis_portfolio_heartbeat"
        );
    }

    pub(super) async fn finish<P: VenuePort, H: VenuePort>(
        &mut self,
        coords: &[PairBasisCoordinator<P, H>],
    ) {
        let snap = self.build_snapshot(coords);
        let ext = self.build_snapshot_ext(coords);
        if let Some(sink) = &self.sink {
            sink.pair_basis_snapshot(snap, ext);
            if let Err(err) = sink.stopped().await {
                tracing::warn!(error = %err, "pair_basis_portfolio telemetry stop marker failed");
            }
        }
    }
}

#[cfg(test)]
#[path = "pair_basis_portfolio_telemetry_tests.rs"]
mod tests;
