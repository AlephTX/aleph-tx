//! Structured execution telemetry and Oasis-compatible [`TelemetrySink`] export for
//! [`super::run_guarded_portfolio_loop`].
//!
//! Uses `exchange = "pair_basis_portfolio"` so records are strictly isolated from legacy
//! `aleph-tx-live` and `aleph-tx-arcus-xyz` SQLite session filters, deduplicates venue equity
//! across heterogeneous slots (`TradeXYZ` + `Entropy` + `Arcus` + `BULK`), and never blocks
//! the trading hot path.

use crate::runtime::app_harness::ShutdownLatch;
use crate::runtime::venue_port::{VenueAccountState, VenuePort};
use crate::strategy::pair_basis::{FxQuote, PairBasisCoordinator, PairStepOutcome};
use crate::telemetry_sink::{SessionInfo, StrategySnapshot, TelemetrySink};
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;
use std::collections::BTreeMap;
use std::time::{Duration, Instant};

const SNAPSHOT_INTERVAL: Duration = Duration::from_secs(5);
const MAX_BACKOFF_MS: u64 = 15_000;

/// Detect HTTP 429 / exchange rate-limit responses in error chains without venue-specific imports.
pub(super) fn looks_like_rate_limit(msg: &str) -> bool {
    let lower = msg.to_ascii_lowercase();
    lower.contains("429")
        || lower.contains("too many requests")
        || lower.contains("rate limit")
        || lower.contains("rate_limit")
}

/// Exponential backoff matching live `arcus_xyz` (`2s -> 4s -> 8s -> 15s` on 429;
/// `250ms -> 500ms -> 1s -> ... -> 15s` on generic transient network/502 errors).
pub(super) fn transient_error_backoff_ms(consecutive_errs: u32, rate_limited: bool) -> u64 {
    let shift = consecutive_errs.saturating_sub(1).min(6);
    let base = if rate_limited { 2_000_u64 } else { 250_u64 };
    base.saturating_mul(1_u64 << shift).min(MAX_BACKOFF_MS)
}

/// Sleep up to `total_ms` while waking promptly (`<= 50 ms`) if shutdown is requested.
pub(super) async fn sleep_interruptible(shutdown: &ShutdownLatch, total_ms: u64) {
    let mut rem = total_ms;
    while rem > 0 && !shutdown.is_triggered() {
        let step = rem.min(50);
        tokio::time::sleep(Duration::from_millis(step)).await;
        rem = rem.saturating_sub(step);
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
    let rt_fee_bps = 2.0 * (cfg.primary.taker_fee_bps + cfg.hedge.taker_fee_bps);
    let net_bp = best_raw - rt_fee_bps;
    net_bp.is_finite().then_some(net_bp)
}

/// Rank portfolio slots for execution priority on each decision tick (zero extra network calls):
/// 1. Slots holding open inventory ALWAYS run first so exits/emergency reduces release capital first.
/// 2. Flat slots with fresh local/SHM books run in descending **net expected edge** (after 4-leg
///    roundtrip taker fees), channeling scarce portfolio/venue capital to the highest-alpha pair
///    across heterogeneous venues (e.g. `3.60 bp` `TradeXYZ<->Entropy` vs `6.30 bp` `Arcus<->TradeXYZ`).
/// 3. Ties and slots without fresh fast books preserve deterministic config order.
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
    let mut keys: Vec<(bool, f64, usize)> = Vec::with_capacity(coords.len());
    for (idx, coord) in coords.iter().enumerate() {
        let open = !coord.core().inv_primary().is_zero() || !coord.core().inv_hedge().is_zero();
        let net_edge_bp = if open {
            f64::INFINITY
        } else {
            estimate_fast_net_entry_edge_bp(coord, now_ms, fx_provider).unwrap_or(f64::NEG_INFINITY)
        };
        keys.push((open, net_edge_bp, idx));
    }
    keys.sort_by(|a, b| {
        b.0.cmp(&a.0)
            .then_with(|| b.1.total_cmp(&a.1))
            .then_with(|| a.2.cmp(&b.2))
    });
    keys.into_iter().map(|(_, _, idx)| idx).collect()
}

pub(super) struct PortfolioTelemetry {
    sink: Option<TelemetrySink>,
    venue_accounts: BTreeMap<&'static str, (f64, f64)>,
    venue_cooldowns: BTreeMap<&'static str, (u32, u64)>,
    session_start_equity: f64,
    last_snapshot: Option<Instant>,
}

impl PortfolioTelemetry {
    pub(super) fn from_env(safe_portfolio: &str, start_ms: u64) -> Self {
        let sink = TelemetrySink::from_env(&SessionInfo {
            session_id: format!("pair-basis-{safe_portfolio}-{start_ms}"),
            network: "mainnet".to_owned(),
            exchange: "pair_basis_portfolio".to_owned(),
            symbol: safe_portfolio.to_owned(),
            market_id: 0,
            account: 0,
            hedge_account: Some("multi_venue".to_owned()),
        });
        Self {
            sink,
            venue_accounts: BTreeMap::new(),
            venue_cooldowns: BTreeMap::new(),
            session_start_equity: 0.0,
            last_snapshot: None,
        }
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
        let rl = looks_like_rate_limit(&lower);
        let p_hit = lower.contains(p_venue) || lower.contains("primary");
        let h_hit = lower.contains(h_venue) || lower.contains("hedge");
        let targets: &[&'static str] = match (p_hit, h_hit) {
            (true, false) => &[p_venue],
            (false, true) => &[h_venue],
            _ => &[p_venue, h_venue],
        };
        let mut max_backoff = 0_u64;
        for &v in targets {
            let entry = self.venue_cooldowns.entry(v).or_insert((0, 0));
            entry.0 = entry.0.saturating_add(1);
            let bo = transient_error_backoff_ms(entry.0, rl);
            entry.1 = entry.1.max(now_ms.saturating_add(bo));
            max_backoff = max_backoff.max(bo);
        }
        max_backoff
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

    pub(super) fn venue_open_notional_usd<P: VenuePort, H: VenuePort>(
        coords: &[PairBasisCoordinator<P, H>],
        venue: &'static str,
    ) -> f64 {
        coords
            .iter()
            .filter(|c| {
                c.config().primary.venue.as_str() == venue
                    || c.config().hedge.venue.as_str() == venue
            })
            .map(PairBasisCoordinator::open_notional_usd)
            .sum()
    }

    pub(super) fn record_step_outcome(
        &self,
        pair_id: &str,
        outcome: &PairStepOutcome,
        inv_primary: Decimal,
        inv_hedge: Decimal,
        open_notional_usd: f64,
        cooldown_blocks: u64,
    ) {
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
                    pair_id, kind, first_leg = first_leg.as_str(), first_leg_passive,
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
                    pair_id,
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
            defense_regime: Some(if any_halted { "halt" } else { "normal" }),
            ..StrategySnapshot::default()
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
        self.last_snapshot = Some(Instant::now());
        let snap = self.build_snapshot(coords);
        if let Some(sink) = &self.sink {
            sink.snapshot(snap);
        }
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
mod tests {
    use super::*;

    #[test]
    fn venue_equity_is_deduplicated_across_heterogeneous_slots() {
        let mut tel = PortfolioTelemetry {
            sink: None,
            venue_accounts: BTreeMap::new(),
            venue_cooldowns: BTreeMap::new(),
            session_start_equity: 0.0,
            last_snapshot: None,
        };
        let acct = |eq: f64, avail: f64| VenueAccountState {
            equity_usd: eq,
            available_margin_usd: avail,
            position_qty: Decimal::ZERO,
            open_orders_count: 0,
            observed_at_ms: 1_700_000_000_000,
            is_authoritative: true,
        };
        // Two slots sharing TradeXYZ + one Entropy + one Arcus -> TradeXYZ counted once!
        tel.record_venue_account("trade_xyz", &acct(51.0, 40.0));
        tel.record_venue_account("entropy", &acct(22.0, 22.0));
        tel.record_venue_account("arcus", &acct(100.88, 82.0));
        tel.record_venue_account("trade_xyz", &acct(51.0, 40.0));
        tel.finalize_session_start();

        assert!((tel.total_equity_usd() - 173.88).abs() < 1e-9);
        assert!((tel.total_available_margin_usd() - 144.0).abs() < 1e-9);
        assert!((tel.session_start_equity - 173.88).abs() < 1e-9);

        // Entropy ($22 * 1.5x = $33) admits 1x $20 clip, blocks 2nd $20 clip ($40 > $33).
        assert!(tel.venue_allows_entry("entropy", 0.0, 20.0, 0.70, 1.5));
        assert!(!tel.venue_allows_entry("entropy", 20.0, 20.0, 0.70, 1.5));
        // TradeXYZ ($51 * 1.5x = $76.5) still admits $20 on top of $40 open ($60 <= $76.5).
        assert!(tel.venue_allows_entry("trade_xyz", 40.0, 20.0, 0.70, 1.5));
        // High margin util (75% >= 70%) blocks entries even at zero tracked open notional.
        tel.record_venue_account("entropy", &acct(20.0, 5.0));
        assert!(!tel.venue_allows_entry("entropy", 0.0, 10.0, 0.70, 1.5));
        // Unknown venue fails closed.
        assert!(!tel.venue_allows_entry("bulk", 0.0, 10.0, 0.70, 1.5));
    }

    #[test]
    fn transient_and_rate_limit_backoff_scales_and_caps_at_15s() {
        assert!(looks_like_rate_limit("HTTP 429 Too Many Requests"));
        assert!(looks_like_rate_limit("venue rate_limit exceeded"));
        assert!(!looks_like_rate_limit("HTTP 502 Bad Gateway"));

        assert_eq!(transient_error_backoff_ms(1, true), 2_000);
        assert_eq!(transient_error_backoff_ms(2, true), 4_000);
        assert_eq!(transient_error_backoff_ms(3, true), 8_000);
        assert_eq!(transient_error_backoff_ms(4, true), 15_000);
        assert_eq!(transient_error_backoff_ms(9, true), 15_000);

        assert_eq!(transient_error_backoff_ms(1, false), 250);
        assert_eq!(transient_error_backoff_ms(2, false), 500);
        assert_eq!(transient_error_backoff_ms(3, false), 1_000);
        assert_eq!(transient_error_backoff_ms(8, false), 15_000);

        let mut tel = PortfolioTelemetry {
            sink: None,
            venue_accounts: BTreeMap::new(),
            venue_cooldowns: BTreeMap::new(),
            session_start_equity: 0.0,
            last_snapshot: None,
        };
        let t0 = 1_700_000_000_000_u64;
        // Primary Arcus 429 arms 2s cooldown on arcus ONLY; trade_xyz & entropy stay unblocked!
        assert_eq!(
            tel.record_pair_error(
                "arcus",
                "trade_xyz",
                "failed to query primary venue account: HTTP 429",
                t0
            ),
            2_000
        );
        assert!(tel.venue_in_cooldown("arcus", t0 + 500));
        assert!(!tel.venue_in_cooldown("trade_xyz", t0 + 500));
        assert!(!tel.venue_in_cooldown("entropy", t0 + 500));
        // Second 429 scales to 4s; ambiguous error arms both legs of that pair, still not entropy.
        assert_eq!(
            tel.record_pair_error("arcus", "trade_xyz", "HTTP 429", t0 + 500),
            4_000
        );
        assert!(tel.venue_in_cooldown("arcus", t0 + 4_400));
        assert!(tel.venue_in_cooldown("trade_xyz", t0 + 2_400));
        assert!(!tel.venue_in_cooldown("entropy", t0 + 500));
        // Once cooldown elapses, healthy mark resets consecutive error escalation cleanly.
        assert!(!tel.venue_in_cooldown("arcus", t0 + 4_500));
        tel.record_venue_healthy("arcus", t0 + 4_500);
        assert_eq!(
            tel.record_pair_error("arcus", "trade_xyz", "primary HTTP 429", t0 + 5_000),
            2_000
        );
    }

    fn sim_spec(
        venue: crate::runtime::venue_port::VenueKind,
        market: &str,
        ccy: &str,
        taker_bp: f64,
    ) -> crate::runtime::venue_port::VenueMarketSpec {
        crate::runtime::venue_port::VenueMarketSpec {
            venue,
            market: market.to_owned(),
            asset_class: "equity".to_owned(),
            tier: "growth_mode".to_owned(),
            settlement_currency: Some(ccy.to_owned()),
            maker_fee_bps: 0.3,
            taker_fee_bps: taker_bp,
            maker_delay_ms: 0,
            taker_delay_ms: 0,
            step_size: Decimal::new(1, 3),
            min_order_size: Decimal::new(1, 3),
            min_order_notional_usd: 10.0,
            shm_exchange_id: None,
            shm_symbol_id: None,
        }
    }

    fn sim_book(now: u64, bid: i64, ask: i64) -> crate::strategy::basis_core::NormalizedLegBook {
        crate::strategy::basis_core::NormalizedLegBook::from_l1(
            now,
            now,
            Decimal::new(bid, 2),
            Decimal::from(100),
            Decimal::new(ask, 2),
            Decimal::from(100),
        )
        .unwrap()
    }

    fn sim_slot(
        id: &str,
        primary: crate::runtime::venue_port::VenueMarketSpec,
        hedge: crate::runtime::venue_port::VenueMarketSpec,
        entry_bp: f64,
        pb: crate::strategy::basis_core::NormalizedLegBook,
        hb: crate::strategy::basis_core::NormalizedLegBook,
    ) -> (
        crate::strategy::pair_basis::PairBasisConfig,
        crate::runtime::venue_port::adapters::SimVenuePort,
        crate::runtime::venue_port::adapters::SimVenuePort,
    ) {
        use crate::runtime::venue_port::adapters::{SimOrderOutcome, SimVenuePort};
        let cfg = crate::strategy::pair_basis::PairBasisConfig {
            pair_id: id.to_owned(),
            primary: primary.clone(),
            hedge: hedge.clone(),
            entry_bp,
            exit_bp: 50.0,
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
            slippage_bps: 10.0,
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
            passive_exit_wait_ms: 0,
            passive_exit_improve_inside_spread: false,
            passive_exit_cancel_edge_floor_bps: 0.5,
            passive_exit_ioc_bypass_edge_bp: None,
            orphan_unwind_cooldown_ms: 0,
            exit_taper_start_ms: None,
            exit_taper_floor_bp: None,
        };
        let p = SimVenuePort::new(primary, 100.0).unwrap();
        let h = SimVenuePort::new(hedge, 100.0).unwrap();
        p.set_fast_book_max_age_ms(Some(5_000));
        h.set_fast_book_max_age_ms(Some(5_000));
        p.set_book(pb);
        h.set_book(hb);
        for _ in 0..2 {
            p.push_outcome(SimOrderOutcome::FillRatio(Decimal::ONE));
            h.push_outcome(SimOrderOutcome::FillRatio(Decimal::ONE));
        }
        (cfg, p, h)
    }

    #[tokio::test]
    async fn portfolio_prioritizes_open_exits_then_highest_net_edge_across_heterogeneous_venues() {
        use super::super::{
            PairBasisRunOptions, PortfolioRiskCaps, run_guarded_portfolio_loop_with_caps,
        };
        use crate::runtime::venue_port::VenueKind;
        use aleph_domain::{Clock, SystemClock};

        let now = SystemClock.now_unix_ms();
        // Slot 0: Arcus <-> TradeXYZ (6.30 bp RT fee), raw = +11.0 bp -> NET = +4.70 bp
        let s0 = sim_slot(
            "arc_xyz_rklb",
            sim_spec(VenueKind::Arcus, "RKLB-USD", "USDG", 2.25),
            sim_spec(VenueKind::TradeXyz, "xyz:RKLB", "USDC", 0.90),
            10.0,
            sim_book(now, 9999, 10000),
            sim_book(now, 10011, 10012),
        );
        // Slot 1: TradeXYZ <-> Entropy (3.60 bp RT fee), raw = +10.0 bp -> NET = +6.40 bp (wins cap!)
        let s1 = sim_slot(
            "xyz_io_ewy",
            sim_spec(VenueKind::TradeXyz, "xyz:EWY", "USDC", 0.90),
            sim_spec(VenueKind::Entropy, "io:EWY", "USDC", 0.90),
            6.0,
            sim_book(now, 9999, 10000),
            sim_book(now, 10010, 10011),
        );
        // Slot 2: outlier raw = +120 bp (> max_entry_bp = 80 bp) -> demoted!
        let s2 = sim_slot(
            "xyz_io_outlier",
            sim_spec(VenueKind::TradeXyz, "xyz:SOXS", "USDC", 0.90),
            sim_spec(VenueKind::Entropy, "io:SOXS", "USDC", 0.90),
            6.0,
            sim_book(now, 9999, 10000),
            sim_book(now, 10120, 10121),
        );

        let mut fx_fn = |_: &str, _: &str, ts: u64| {
            Some(FxQuote {
                primary_usd: 1.0,
                hedge_usd: 1.0,
                observed_at_ms: ts,
            })
        };
        let coords: Vec<_> = [&s0, &s1, &s2]
            .into_iter()
            .map(|(c, p, h)| {
                PairBasisCoordinator::new(c.clone(), p.clone(), h.clone(), 200.0, 20_000, None)
                    .unwrap()
            })
            .collect();
        assert_eq!(
            prioritize_slot_indices(&coords, now, &mut fx_fn),
            vec![1, 0, 2]
        );

        let state_dir = std::env::temp_dir().join(format!("pb-rank-{}", uuid::Uuid::new_v4()));
        let opts = PairBasisRunOptions {
            env_files: Vec::new(),
            state_dir: state_dir.clone(),
            confirm_live_canary: true,
            poll_ms: 5,
            reconcile_interval_ms: 60_000,
            max_duration_secs: Some(1),
        };
        let latch = ShutdownLatch::new();
        let latch_c = latch.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            latch_c.trigger();
        });
        let rep = run_guarded_portfolio_loop_with_caps(
            "net_edge_rank",
            PortfolioRiskCaps {
                portfolio_max_notional_usd: 25.0,
                max_venue_margin_util: 0.70,
                max_venue_leverage: 1.5,
            },
            vec![s0, s1, s2],
            &opts,
            latch,
            fx_fn,
        )
        .await
        .unwrap();
        assert!(rep.all_clean_shutdown_verified);
        assert_eq!(rep.pairs[0].metrics.executed_entries, 0);
        assert_eq!(rep.pairs[1].metrics.executed_entries, 1);
        assert_eq!(rep.pairs[2].metrics.executed_entries, 0);
        let _ = std::fs::remove_dir_all(&state_dir);
    }

    #[tokio::test]
    async fn venue_reconcile_fault_cools_faulted_venue_without_stalling_healthy_venues() {
        use super::super::{
            PairBasisRunOptions, PortfolioRiskCaps, run_guarded_portfolio_loop_with_caps,
        };
        use crate::runtime::venue_port::VenueKind;
        use aleph_domain::{Clock, SystemClock};

        let now = SystemClock.now_unix_ms();
        let s_arc = sim_slot(
            "arc_xyz_rklb",
            sim_spec(VenueKind::Arcus, "RKLB-USD", "USDG", 2.25),
            sim_spec(VenueKind::TradeXyz, "xyz:RKLB", "USDC", 0.9),
            10.0,
            sim_book(now, 9999, 10000),
            sim_book(now, 10015, 10016),
        );
        let s_io = sim_slot(
            "xyz_io_ewy",
            sim_spec(VenueKind::TradeXyz, "xyz:EWY", "USDC", 0.9),
            sim_spec(VenueKind::Entropy, "io:EWY", "USDC", 0.9),
            6.0,
            sim_book(now, 9999, 10000),
            sim_book(now, 10015, 10016),
        );
        let arc_port = s_arc.1.clone();
        let state_dir = std::env::temp_dir().join(format!("pb-iso-{}", uuid::Uuid::new_v4()));
        let opts = PairBasisRunOptions {
            env_files: Vec::new(),
            state_dir: state_dir.clone(),
            confirm_live_canary: true,
            poll_ms: 5,
            reconcile_interval_ms: 15,
            max_duration_secs: Some(1),
        };
        let latch = ShutdownLatch::new();
        let latch_c = latch.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(8)).await;
            arc_port.fail_next_account_queries(1);
            tokio::time::sleep(Duration::from_millis(55)).await;
            latch_c.trigger();
        });
        let rep = run_guarded_portfolio_loop_with_caps(
            "venue_iso",
            PortfolioRiskCaps {
                portfolio_max_notional_usd: 100.0,
                max_venue_margin_util: 0.70,
                max_venue_leverage: 1.5,
            },
            vec![s_arc, s_io],
            &opts,
            latch,
            |_, _, ts| {
                Some(FxQuote {
                    primary_usd: 1.0,
                    hedge_usd: 1.0,
                    observed_at_ms: ts,
                })
            },
        )
        .await
        .unwrap();
        assert!(rep.all_clean_shutdown_verified);
        assert!(rep.pairs[1].metrics.executed_entries >= 1);
        let _ = std::fs::remove_dir_all(&state_dir);
    }
}
