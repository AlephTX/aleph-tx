//! Structured execution telemetry and Oasis-compatible [`TelemetrySink`] export for
//! [`super::run_guarded_portfolio_loop`].
//!
//! Uses `exchange = "pair_basis_portfolio"` so records are strictly isolated from legacy
//! `aleph-tx-live` and `aleph-tx-arcus-xyz` SQLite session filters, deduplicates venue equity
//! across heterogeneous slots (`TradeXYZ` + `Entropy` + `Arcus` + `BULK`), and never blocks
//! the trading hot path.

use crate::runtime::app_harness::ShutdownLatch;
use crate::runtime::venue_port::{VenueAccountState, VenuePort};
use crate::strategy::pair_basis::{PairBasisCoordinator, PairStepOutcome};
use crate::telemetry_sink::{SessionInfo, StrategySnapshot, TelemetrySink};
use rust_decimal::Decimal;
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

pub(super) struct PortfolioTelemetry {
    sink: Option<TelemetrySink>,
    venue_accounts: BTreeMap<&'static str, (f64, f64)>,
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
            hedge_account: None,
        });
        Self {
            sink,
            venue_accounts: BTreeMap::new(),
            session_start_equity: 0.0,
            last_snapshot: None,
        }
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
                first_filled,
                second_filled,
                orphan_unwound,
                residual,
                first_avg_px,
                second_avg_px,
                realized_edge_bps,
                exec_ms,
            } => {
                tracing::info!(
                    pair_id,
                    kind,
                    first_leg = first_leg.as_str(),
                    first_filled = %first_filled,
                    second_filled = %second_filled,
                    orphan_unwound = %orphan_unwound,
                    residual = %residual,
                    first_avg_px = ?first_avg_px.map(|p| p.to_string()),
                    second_avg_px = ?second_avg_px.map(|p| p.to_string()),
                    realized_edge_bps = ?realized_edge_bps.map(|v| (v * 100.0).round() / 100.0),
                    exec_ms,
                    inv_primary = %inv_primary,
                    inv_hedge = %inv_hedge,
                    open_notional_usd = (open_notional_usd * 100.0).round() / 100.0,
                    cooldown_blocks,
                    "pair_basis_cycle_exec"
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
        let (executed, unwinds, signals) = coords.iter().fold((0_u64, 0_u64, 0_u64), |acc, c| {
            let m = c.metrics();
            (
                acc.0 + m.executed_entries + m.executed_exits,
                acc.1 + m.orphan_unwinds,
                acc.2 + m.signals_enter + m.signals_exit,
            )
        });
        StrategySnapshot {
            equity,
            session_start_equity: self.session_start_equity,
            available_balance: avail,
            margin_usage,
            pending_exposure: open_notional,
            fill_count: executed,
            orders_placed: signals,
            orders_rejected: unwinds,
            active_orders: u32::try_from(open_slots).unwrap_or(u32::MAX),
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
    }
}
