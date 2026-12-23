//! Structured execution telemetry and Oasis-compatible [`TelemetrySink`] export for
//! [`super::run_guarded_portfolio_loop`].
//!
//! Uses `exchange = "pair_basis_portfolio"` so records are strictly isolated from legacy
//! `aleph-tx-live` and `aleph-tx-arcus-xyz` SQLite session filters, deduplicates venue equity
//! across heterogeneous slots (`TradeXYZ` + `Entropy` + `Arcus` + `BULK`), and never blocks
//! the trading hot path.

use crate::daily_loss::DailyLossSnapshot;
use crate::runtime::app_harness::ShutdownLatch;
use crate::runtime::venue_port::{VenueAccountState, VenuePort};
pub(super) use crate::runtime::venue_port::{
    looks_like_rate_limit, looks_like_transient_outage, outage_backoff_ms,
    transient_error_backoff_ms,
};
use crate::strategy::pair_basis::{
    FxQuote, PairBasisConfig, PairBasisCoordinator, PairStepOutcome,
};
use crate::telemetry_sink::{SessionInfo, StrategySnapshot, TelemetrySink};
use rust_decimal::prelude::ToPrimitive;
use std::collections::BTreeMap;
use std::time::{Duration, Instant};

#[path = "pair_basis_quote_consumption.rs"]
mod consumption;

const SNAPSHOT_INTERVAL: Duration = Duration::from_secs(5);

/// Bound total sleep by a monotonic checkpoint even if individual timers wake late.
pub(super) async fn sleep_interruptible(shutdown: &ShutdownLatch, duration: Duration) {
    let start = tokio::time::Instant::now();
    while !shutdown.is_triggered() {
        let rem = duration.saturating_sub(start.elapsed());
        if rem.is_zero() {
            break;
        }
        tokio::time::sleep(rem.min(Duration::from_millis(50))).await;
    }
}

/// Zero-network estimate of a flat slot's instantaneous **net** entry edge (bps, after 4-leg
/// roundtrip taker fees and cross-stablecoin FX normalization) from local SHM/fast books.
///
/// Returns `None` when either leg lacks a fresh fast book, cross-stablecoin FX is unavailable or
/// depegged, or the raw spread exceeds `max_entry_bp` (outlier spikes must not preempt valid slots).
fn estimate_fast_net_entry_edge_bp<P, H, F>(
    coord: &PairBasisCoordinator<P, H>,
    now_ms: u64,
    fx_provider: &mut F,
) -> Option<f64>
where
    P: VenuePort,
    H: VenuePort,
    F: FnMut(&str, &str, u64) -> Option<FxQuote>,
{
    let p_book = coord.primary_port().try_read_fast_book(now_ms)?;
    let h_book = coord.hedge_port().try_read_fast_book(now_ms)?;
    if coord
        .core()
        .config()
        .book_problem(now_ms, &p_book, &h_book)
        .is_some()
    {
        return None;
    }
    let cfg = coord.config();
    let audit = coord.audit();
    let scale = if audit.requires_cross_stablecoin_peg {
        let fx = fx_provider(&audit.primary_settlement, &audit.hedge_settlement, now_ms);
        let (scale_d, block_reason) = cfg.resolve_fx_scale(true, fx, now_ms).ok()?;
        if block_reason.is_some() {
            return None;
        }
        scale_d.to_f64()?
    } else {
        1.0
    };
    let p_bid = p_book.bid_px.to_f64()? * scale;
    let p_ask = p_book.ask_px.to_f64()? * scale;
    let h_bid = h_book.bid_px.to_f64()?;
    let h_ask = h_book.ask_px.to_f64()?;
    if !(p_bid.is_finite()
        && p_ask.is_finite()
        && h_bid.is_finite()
        && h_ask.is_finite()
        && p_bid > 0.0
        && p_ask > 0.0
        && h_bid > 0.0
        && h_ask > 0.0)
    {
        return None;
    }
    let long_p_short_h = ((h_bid - p_ask) / p_ask) * 10_000.0;
    let short_p_long_h = ((p_bid - h_ask) / h_ask) * 10_000.0;
    let best_raw = long_p_short_h.max(short_p_long_h);
    if !best_raw.is_finite() || best_raw > cfg.max_entry_bp {
        return None;
    }
    let spread_bps = (((p_ask - p_bid).max(0.0) / (0.5 * (p_bid + p_ask)))
        + ((h_ask - h_bid).max(0.0) / (0.5 * (h_bid + h_ask))))
        * 10_000.0;
    if cfg.toxicity_guard.enabled
        && cfg.toxicity_guard.max_entry_combined_spread_bps > 0.0
        && spread_bps > cfg.toxicity_guard.max_entry_combined_spread_bps
    {
        return None;
    }
    let rt_fee_bps = 2.0 * (cfg.primary.taker_fee_bps + cfg.hedge.taker_fee_bps);
    let net_bp = best_raw - rt_fee_bps - cfg.spread_cost_entry_coeff.max(0.0) * spread_bps;
    net_bp.is_finite().then_some(net_bp)
}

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
    pub(super) fn order<P: VenuePort, H: VenuePort>(
        &self,
        coords: &[PairBasisCoordinator<P, H>],
        now_ms: u64,
        fx: &mut impl FnMut(&str, &str, u64) -> Option<FxQuote>,
    ) -> Vec<usize> {
        let mut order = prioritize_slot_indices(coords, now_ms, fx);
        if self.deferred.contains(&true) {
            order.sort_by_key(|&idx| {
                let c = &coords[idx];
                if c.confirmed_unplanned_residual_since_ms().is_some() {
                    (0, false)
                } else {
                    (
                        if c.has_open_position() { 1 } else { 2 },
                        self.deferred[idx],
                    )
                }
            });
        }
        order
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
pub(super) fn prioritize_slot_indices<P, H, F>(
    coords: &[PairBasisCoordinator<P, H>],
    now_ms: u64,
    fx_provider: &mut F,
) -> Vec<usize>
where
    P: VenuePort,
    H: VenuePort,
    F: FnMut(&str, &str, u64) -> Option<FxQuote>,
{
    let mut keys: Vec<(u8, u64, f64, usize)> = Vec::with_capacity(coords.len());
    for (idx, coord) in coords.iter().enumerate() {
        if let Some(since_ms) = coord.confirmed_unplanned_residual_since_ms() {
            keys.push((2, since_ms, f64::INFINITY, idx));
        } else if coord.has_open_position() {
            keys.push((1, u64::MAX, f64::INFINITY, idx));
        } else {
            let net_edge_bp = estimate_fast_net_entry_edge_bp(coord, now_ms, fx_provider)
                .unwrap_or(f64::NEG_INFINITY);
            keys.push((0, u64::MAX, net_edge_bp, idx));
        }
    }
    keys.sort_by(|a, b| {
        b.0.cmp(&a.0)
            .then_with(|| a.1.cmp(&b.1))
            .then_with(|| b.2.total_cmp(&a.2))
            .then_with(|| a.3.cmp(&b.3))
    });
    keys.into_iter().map(|(_, _, _, idx)| idx).collect()
}

/// Sibling-only (excluding `slot_idx`) notional and valuation-window snapshot so the active slot
/// can fold in its freshly sampled post-book valuation at both decision time and pre-send guard time.
#[derive(Clone, Copy, Debug)]
pub(crate) struct SiblingBudgetSnapshot {
    pub(crate) pending_position_confirmation: bool,
    pub(crate) confirmed_unplanned_residual: bool,
    pub(crate) valuation_window: Option<(u64, u64)>,
    pub(crate) agg_notional: f64,
    pub(crate) primary_venue_open: f64,
    pub(crate) hedge_venue_open: f64,
}

impl SiblingBudgetSnapshot {
    pub(crate) fn capture<P: VenuePort, H: VenuePort>(
        coords: &[PairBasisCoordinator<P, H>],
        slot_idx: usize,
        primary_venue: &'static str,
        hedge_venue: &'static str,
    ) -> Self {
        let mut pending_position_confirmation = false;
        let mut confirmed_unplanned_residual = false;
        let mut lo = 0_u64;
        let mut hi = u64::MAX;
        let mut window_ok = true;
        let mut agg = 0.0_f64;
        let mut p_open = 0.0_f64;
        let mut h_open = 0.0_f64;
        for (j, c) in coords.iter().enumerate() {
            if j == slot_idx {
                continue;
            }
            if c.has_pending_position_confirmation() {
                pending_position_confirmation = true;
            }
            if c.confirmed_unplanned_residual_since_ms().is_some() {
                confirmed_unplanned_residual = true;
            }
            if window_ok {
                match c.open_valuation_valid_window() {
                    Some((c_lo, c_hi)) => {
                        lo = lo.max(c_lo);
                        hi = hi.min(c_hi);
                        if lo > hi {
                            window_ok = false;
                        }
                    }
                    None => window_ok = false,
                }
            }
            let n = c.open_notional_usd();
            agg += n;
            let cp = c.config().primary.venue.as_str();
            let ch = c.config().hedge.venue.as_str();
            if cp == primary_venue || ch == primary_venue {
                p_open += n;
            }
            if cp == hedge_venue || ch == hedge_venue {
                h_open += n;
            }
        }
        Self {
            pending_position_confirmation,
            confirmed_unplanned_residual,
            valuation_window: window_ok.then_some((lo, hi)),
            agg_notional: agg,
            primary_venue_open: p_open,
            hedge_venue_open: h_open,
        }
    }

    pub(crate) fn with_slot(
        self,
        slot_val: crate::strategy::pair_basis::SlotValuation,
    ) -> (Option<(u64, u64)>, f64, f64, f64) {
        let combined_win = match (self.valuation_window, slot_val.valid_window) {
            (Some((a_lo, a_hi)), Some((b_lo, b_hi))) => {
                let lo = a_lo.max(b_lo);
                let hi = a_hi.min(b_hi);
                (lo <= hi).then_some((lo, hi))
            }
            _ => None,
        };
        (
            combined_win,
            self.agg_notional + slot_val.open_notional_usd,
            self.primary_venue_open + slot_val.open_notional_usd,
            self.hedge_venue_open + slot_val.open_notional_usd,
        )
    }
}

/// Evaluate portfolio-wide open-position valuation freshness and aggregate/venue notional caps
/// for a candidate entry clip. Fails closed with `stale_open_position_valuation` whenever any
/// open slot's valuation has expired or is missing at `ts_ms`.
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
    if ts_ms == 0 || !open_valuation_window.is_some_and(|(lo, hi)| ts_ms >= lo && ts_ms <= hi) {
        return Some("stale_open_position_valuation");
    }
    if !(agg_notional + clip <= portfolio_max_notional_usd + 1e-6 && p_allowed && h_allowed) {
        return Some("portfolio_notional_cap");
    }
    None
}

pub(super) struct PortfolioTelemetry {
    sink: Option<TelemetrySink>,
    pending_session: Option<consumption::PortfolioSession>,
    venue_accounts: BTreeMap<&'static str, (f64, f64)>,
    venue_cooldowns: BTreeMap<&'static str, (u32, u64)>,
    session_start_equity: f64,
    daily_loss: Option<DailyLossSnapshot>,
    portfolio_halted: bool,
    last_snapshot: Option<Instant>,
}

impl PortfolioTelemetry {
    #[cfg(test)]
    pub(super) fn from_env(_portfolio: &str, _start_ms: u64) -> Self {
        Self::with_sink(None)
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
            venue_cooldowns: BTreeMap::new(),
            session_start_equity: 0.0,
            daily_loss: None,
            portfolio_halted: false,
            last_snapshot: None,
        }
    }

    pub(super) fn set_daily_loss_snapshot(&mut self, snapshot: DailyLossSnapshot) {
        self.daily_loss = Some(snapshot);
    }

    pub(super) fn set_portfolio_halted(&mut self, halted: bool) {
        self.portfolio_halted = halted;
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
        let outage = looks_like_transient_outage(&lower);
        let p_hit = lower.contains(p_venue) || lower.contains("primary");
        let h_hit = lower.contains(h_venue) || lower.contains("hedge");
        let targets: &[&'static str] = match (p_hit, h_hit) {
            (true, false) => &[p_venue],
            (false, true) => &[h_venue],
            _ => &[p_venue, h_venue],
        };
        targets
            .iter()
            .map(|&v| self.record_venue_error(v, outage, now_ms))
            .max()
            .unwrap_or_default()
    }

    pub(super) fn record_venue_error(
        &mut self,
        venue: &'static str,
        outage: bool,
        now_ms: u64,
    ) -> u64 {
        let entry = self.venue_cooldowns.entry(venue).or_insert((0, 0));
        entry.0 = entry.0.saturating_add(1);
        let bo = if outage {
            outage_backoff_ms(entry.0)
        } else {
            transient_error_backoff_ms(entry.0, false)
        };
        entry.1 = entry.1.max(now_ms.saturating_add(bo));
        bo
    }

    pub(super) fn record_venue_healthy(&mut self, venue: &'static str, now_ms: u64) {
        if let Some(entry) = self.venue_cooldowns.get_mut(venue)
            && now_ms >= entry.1
        {
            entry.0 = 0;
        }
    }

    pub(super) fn venue_in_cooldown(&self, venue: &'static str, now_ms: u64) -> bool {
        self.venue_cooldowns
            .get(venue)
            .is_some_and(|&(_, until)| now_ms < until)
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

    pub(super) fn entry_budget_block(
        &self,
        siblings: SiblingBudgetSnapshot,
        slot: crate::strategy::pair_basis::SlotValuation,
        ts: u64,
        clip: f64,
        venues: (&'static str, &'static str),
        caps: super::PortfolioRiskCaps,
    ) -> Option<&'static str> {
        let (window, total, p, h) = siblings.with_slot(slot);
        let allowed = |venue, open| {
            self.venue_allows_entry(
                venue,
                open,
                clip,
                caps.max_venue_margin_util,
                caps.max_venue_leverage,
            )
        };
        portfolio_notional_entry_block_reason(
            window,
            ts,
            total,
            clip,
            caps.portfolio_max_notional_usd,
            allowed(venues.0, p),
            allowed(venues.1, h),
        )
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
        if acct.equity_usd.is_finite() && acct.available_margin_usd.is_finite() {
            self.venue_accounts
                .insert(venue, (acct.equity_usd, acct.available_margin_usd));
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
    pub(super) fn venue_allows_entry(
        &self,
        venue: &'static str,
        venue_open_notional_usd: f64,
        clip_usd: f64,
        max_venue_margin_util: f64,
        max_venue_leverage: f64,
    ) -> bool {
        let Some(&(equity, avail)) = self.venue_accounts.get(venue) else {
            return false;
        };
        if !equity.is_finite() || equity <= 0.0 || !avail.is_finite() {
            return false;
        }
        let util = ((equity - avail).max(0.0)) / equity;
        if util >= max_venue_margin_util {
            return false;
        }
        venue_open_notional_usd + clip_usd <= equity * max_venue_leverage + 1e-6
    }

    pub(super) fn record_step_outcome<P: VenuePort, H: VenuePort>(
        &self,
        coord: &PairBasisCoordinator<P, H>,
        outcome: &PairStepOutcome,
    ) {
        let pair_id = coord.config().pair_id.as_str();
        if matches!(
            outcome,
            PairStepOutcome::Hold { .. } | PairStepOutcome::ShadowSignal { .. }
        ) {
            return;
        }
        let inv_primary = coord.core().inv_primary();
        let inv_hedge = coord.core().inv_hedge();
        let open_notional_usd = coord.open_notional_usd();
        let cooldown_blocks = coord.metrics().cooldown_blocks;
        let (decision_seq, session_epoch, seq_start, seq_end) = coord.decision_range();
        match outcome {
            PairStepOutcome::PairedExecuted {
                kind,
                first_leg,
                first_leg_passive,
                first_filled,
                second_filled,
                orphan_unwound,
                residual,
                first_avg_px,
                second_avg_px,
                realized_edge_bps,
                est_cycle_fee_bps,
                est_fee_usd,
                exec_ms,
            } => {
                let net_edge_bps =
                    realized_edge_bps.map(|g| ((g - est_cycle_fee_bps) * 100.0).round() / 100.0);
                tracing::info!(
                    pair_id, kind, decision_seq,session_epoch,seq_start,seq_end, first_leg = first_leg.as_str(), first_leg_passive,
                    first_filled = %first_filled, second_filled = %second_filled,
                    orphan_unwound = %orphan_unwound, residual = %residual,
                    first_avg_px = ?first_avg_px.map(|p| p.to_string()),
                    second_avg_px = ?second_avg_px.map(|p| p.to_string()),
                    realized_edge_bps = ?realized_edge_bps.map(|v| (v * 100.0).round() / 100.0),
                    est_cycle_fee_bps = (est_cycle_fee_bps * 100.0).round() / 100.0,
                    net_edge_bps = ?net_edge_bps,
                    est_fee_usd = (est_fee_usd * 10_000.0).round() / 10_000.0,
                    exec_ms, inv_primary = %inv_primary, inv_hedge = %inv_hedge,
                    open_notional_usd = (open_notional_usd * 100.0).round() / 100.0,
                    cooldown_blocks, "pair_basis_cycle_exec"
                );
            }
            PairStepOutcome::SingleLegReduced { leg, filled } => {
                tracing::info!(
                    pair_id,decision_seq,session_epoch,seq_start,seq_end,
                    leg = leg.as_str(),
                    filled = %filled,
                    inv_primary = %inv_primary,
                    inv_hedge = %inv_hedge,
                    open_notional_usd = (open_notional_usd * 100.0).round() / 100.0,
                    "pair_basis_single_leg_reduced"
                );
            }
            PairStepOutcome::HaltedUncertain {
                client_order_id,
                leg,
                reason,
            } => {
                tracing::error!(
                    pair_id,
                    client_order_id,
                    leg = leg.as_str(),
                    reason,
                    inv_primary = %inv_primary,
                    inv_hedge = %inv_hedge,
                    "pair_basis_halted_uncertain"
                );
            }
            PairStepOutcome::HaltedRisk { reason } => {
                tracing::error!(
                    pair_id,
                    reason,
                    inv_primary = %inv_primary,
                    inv_hedge = %inv_hedge,
                    "pair_basis_halted_risk"
                );
            }
            PairStepOutcome::Hold { .. } | PairStepOutcome::ShadowSignal { .. } => {}
        }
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
        let any_halted = coords.iter().any(PairBasisCoordinator::is_halted);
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
            defense_regime: Some(if any_halted || self.portfolio_halted {
                "halt"
            } else {
                "normal"
            }),
            ..StrategySnapshot::default()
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
        if let Some(sink) = &self.sink {
            sink.snapshot(snap);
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
            total_est_fees_usd = (est_fees * 10_000.0).round() / 10_000.0,
            orphan_unwinds = sum_u64(|m| m.orphan_unwinds),
            cooldown_blocks = sum_u64(|m| m.cooldown_blocks),
            "pair_basis_portfolio_heartbeat"
        );
    }

    pub(super) async fn finish<P: VenuePort, H: VenuePort>(
        &mut self,
        coords: &[PairBasisCoordinator<P, H>],
    ) {
        let snap = self.build_snapshot(coords);
        if let Some(sink) = &self.sink {
            sink.snapshot(snap);
            if let Err(err) = sink.stopped().await {
                tracing::warn!(error = %err, "pair_basis_portfolio telemetry stop marker failed");
            }
        }
    }
}

#[cfg(test)]
#[path = "pair_basis_portfolio_telemetry_tests.rs"]
mod tests;
