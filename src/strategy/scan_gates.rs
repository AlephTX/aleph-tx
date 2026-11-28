//! WP3 scan staleness gates and asymmetric pause gate:
//! - 3 staleness gates: `hedge_quiet` (0.3 s), `io_momentum` (2 s / >1 bp),
//!   and dual-dimension `age + arrival latency` deducting known clock offset interval.
//! - Asymmetric pause gate: 2 hedge misses in 5 min OR hedge 60 s move > 100 bp
//!   pauses new opens for 300 s while keeping exits active.

use serde::{Deserialize, Serialize};
use std::collections::VecDeque;

/// Configuration for the WP3 scan staleness and asymmetric pause gates.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ScanGateConfig {
    /// Maximum quiet/silence duration on the hedge feed (`hedge_quiet`, default 300 ms = 0.3 s).
    pub hedge_quiet_ms: i64,
    /// Trailing lookback window for `io:` / hedge momentum checks (default 2000 ms = 2.0 s).
    pub io_momentum_window_ms: i64,
    /// Maximum absolute price move (bps) over `io_momentum_window_ms` before blocking opens (default 1.0 bp).
    pub io_momentum_max_bps: f64,
    /// Combined `local_age + arrival_latency_after_offset` ceiling for primary & hedge books (ms).
    pub max_effective_age_ms: i64,
    /// Upper bound of known clock offset `receipt - source` deducted before penalizing arrival latency (ms).
    pub known_clock_offset_upper_ms: i64,
    /// Rolling window for counting hedge misses (default 300_000 ms = 5 min).
    pub hedge_miss_window_ms: i64,
    /// Hedge miss count inside `hedge_miss_window_ms` triggering open pause (default 2).
    pub hedge_miss_threshold: usize,
    /// Trailing lookback for hedge extreme-move circuit breaker (default 60_000 ms = 60 s).
    pub hedge_jump_window_ms: i64,
    /// Hedge move threshold (bps) over `hedge_jump_window_ms` triggering open pause (default 100.0 bp).
    pub hedge_jump_max_bps: f64,
    /// Duration to pause new opens after asymmetric pause trigger (default 300_000 ms = 5 min).
    pub open_pause_duration_ms: i64,
}

impl Default for ScanGateConfig {
    fn default() -> Self {
        Self {
            hedge_quiet_ms: 300,
            io_momentum_window_ms: 2_000,
            io_momentum_max_bps: 1.0,
            max_effective_age_ms: 500,
            known_clock_offset_upper_ms: 0,
            hedge_miss_window_ms: 300_000,
            hedge_miss_threshold: 2,
            hedge_jump_window_ms: 60_000,
            hedge_jump_max_bps: 100.0,
            open_pause_duration_ms: 300_000,
        }
    }
}

/// Result of evaluating WP3 scan gates before opening/exiting a trade.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScanGateStatus {
    pub allows_open: bool,
    pub allows_exit: bool,
    pub open_paused_until_ms: Option<i64>,
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Copy)]
struct MidPoint {
    ts_ms: i64,
    mid: f64,
}

/// Stateful evaluator enforcing the 3 staleness gates and asymmetric pause gate.
#[derive(Debug, Clone)]
pub struct ScanGateEvaluator {
    cfg: ScanGateConfig,
    last_hedge_rx_ms: Option<i64>,
    hedge_mids: VecDeque<MidPoint>,
    hedge_misses_ms: VecDeque<i64>,
    open_paused_until_ms: Option<i64>,
    last_pause_reason: Option<String>,
}

impl ScanGateEvaluator {
    pub fn new(cfg: ScanGateConfig) -> Self {
        Self {
            cfg,
            last_hedge_rx_ms: None,
            hedge_mids: VecDeque::new(),
            hedge_misses_ms: VecDeque::new(),
            open_paused_until_ms: None,
            last_pause_reason: None,
        }
    }

    pub fn open_paused_until_ms(&self) -> Option<i64> {
        self.open_paused_until_ms
    }

    /// Record a fresh hedge (`io:` / HL) BBO tick and update the 60s extreme-move pause gate.
    pub fn on_hedge_tick(&mut self, receipt_ms: i64, hedge_mid: f64) {
        self.last_hedge_rx_ms = Some(
            self.last_hedge_rx_ms
                .map_or(receipt_ms, |prev| prev.max(receipt_ms)),
        );
        if hedge_mid > 0.0 && hedge_mid.is_finite() {
            self.hedge_mids.push_back(MidPoint {
                ts_ms: receipt_ms,
                mid: hedge_mid,
            });
            let retention = self
                .cfg
                .io_momentum_window_ms
                .max(self.cfg.hedge_jump_window_ms);
            while let Some(front) = self.hedge_mids.front() {
                if receipt_ms.saturating_sub(front.ts_ms) > retention {
                    self.hedge_mids.pop_front();
                } else {
                    break;
                }
            }
            if let Some(jump_bps) = self.window_move_bps(receipt_ms, self.cfg.hedge_jump_window_ms)
                && jump_bps > self.cfg.hedge_jump_max_bps
            {
                self.trigger_open_pause(receipt_ms, "hedge_60s_move_exceeded");
            }
        }
    }

    /// Record an orphan / missed hedge execution (`2` in `5 min` triggers `300 s` open pause).
    pub fn record_hedge_miss(&mut self, now_ms: i64) {
        self.hedge_misses_ms.push_back(now_ms);
        while let Some(&front) = self.hedge_misses_ms.front() {
            if now_ms.saturating_sub(front) > self.cfg.hedge_miss_window_ms {
                self.hedge_misses_ms.pop_front();
            } else {
                break;
            }
        }
        if self.hedge_misses_ms.len() >= self.cfg.hedge_miss_threshold {
            self.trigger_open_pause(now_ms, "hedge_misses_threshold");
        }
    }

    fn trigger_open_pause(&mut self, now_ms: i64, reason: &str) {
        let until = now_ms.saturating_add(self.cfg.open_pause_duration_ms);
        self.open_paused_until_ms = Some(
            self.open_paused_until_ms
                .map_or(until, |prev| prev.max(until)),
        );
        self.last_pause_reason = Some(reason.to_string());
    }

    fn window_move_bps(&self, now_ms: i64, window_ms: i64) -> Option<f64> {
        let mut lo = f64::INFINITY;
        let mut hi = f64::NEG_INFINITY;
        let mut count = 0usize;
        for pt in &self.hedge_mids {
            if now_ms.saturating_sub(pt.ts_ms) <= window_ms {
                lo = lo.min(pt.mid);
                hi = hi.max(pt.mid);
                count += 1;
            }
        }
        if count >= 2 && lo > 0.0 {
            Some(((hi - lo) / lo) * 10_000.0)
        } else {
            None
        }
    }

    /// Compute `effective_age = local_age + max(0, arrival_latency - known_clock_offset_upper)`.
    pub fn effective_age_ms(&self, now_ms: i64, source_ms: Option<i64>, receipt_ms: i64) -> i64 {
        let local_age = now_ms.saturating_sub(receipt_ms).max(0);
        let arrival_after_offset = match source_ms {
            Some(src) => receipt_ms
                .saturating_sub(src)
                .saturating_sub(self.cfg.known_clock_offset_upper_ms)
                .max(0),
            None => 0,
        };
        local_age.saturating_add(arrival_after_offset)
    }

    /// Evaluate all 3 staleness gates and the asymmetric open-pause gate.
    /// Exits stay active (`allows_exit = true`) even when asymmetric pause blocks opens.
    pub fn evaluate(
        &mut self,
        now_ms: i64,
        primary_source_ms: Option<i64>,
        primary_receipt_ms: i64,
        hedge_source_ms: Option<i64>,
        hedge_receipt_ms: i64,
    ) -> ScanGateStatus {
        if let Some(until) = self.open_paused_until_ms {
            if now_ms < until {
                return ScanGateStatus {
                    allows_open: false,
                    allows_exit: true,
                    open_paused_until_ms: Some(until),
                    reason: Some(
                        self.last_pause_reason
                            .clone()
                            .unwrap_or_else(|| "asymmetric_open_pause".to_string()),
                    ),
                };
            }
            self.open_paused_until_ms = None;
            self.last_pause_reason = None;
        }

        // Gate 1: hedge_quiet (0.3 s silence ceiling on hedge stream)
        let last_rx = self.last_hedge_rx_ms.unwrap_or(hedge_receipt_ms);
        if now_ms.saturating_sub(last_rx) > self.cfg.hedge_quiet_ms {
            return ScanGateStatus {
                allows_open: false,
                allows_exit: false,
                open_paused_until_ms: None,
                reason: Some("scan_gate_hedge_quiet".to_string()),
            };
        }

        // Gate 2: io_momentum (2 s / >1 bp blocks new opens; exits remain active)
        if let Some(momentum_bps) = self.window_move_bps(now_ms, self.cfg.io_momentum_window_ms)
            && momentum_bps > self.cfg.io_momentum_max_bps
        {
            return ScanGateStatus {
                allows_open: false,
                allows_exit: true,
                open_paused_until_ms: None,
                reason: Some("scan_gate_io_momentum".to_string()),
            };
        }

        // Gate 3: dual-dimension age + arrival latency deducting known clock offset interval
        let primary_eff = self.effective_age_ms(now_ms, primary_source_ms, primary_receipt_ms);
        let hedge_eff = self.effective_age_ms(now_ms, hedge_source_ms, hedge_receipt_ms);
        if primary_eff > self.cfg.max_effective_age_ms || hedge_eff > self.cfg.max_effective_age_ms
        {
            return ScanGateStatus {
                allows_open: false,
                allows_exit: false,
                open_paused_until_ms: None,
                reason: Some("scan_gate_age_plus_arrival_latency".to_string()),
            };
        }

        ScanGateStatus {
            allows_open: true,
            allows_exit: true,
            open_paused_until_ms: None,
            reason: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn three_staleness_gates_block_quiet_momentum_and_arrival_age() {
        let mut eval = ScanGateEvaluator::new(ScanGateConfig {
            hedge_quiet_ms: 300,
            io_momentum_window_ms: 2_000,
            io_momentum_max_bps: 1.0,
            max_effective_age_ms: 250,
            known_clock_offset_upper_ms: 100,
            ..ScanGateConfig::default()
        });

        // Fresh baseline tick + 100ms clock offset deducted -> allowed
        eval.on_hedge_tick(10_000, 100.00);
        let ok = eval.evaluate(10_100, Some(9_950), 10_050, Some(9_880), 10_000);
        assert!(ok.allows_open && ok.allows_exit, "{ok:?}");

        // Gate 1: hedge_quiet > 300ms
        let quiet = eval.evaluate(10_350, Some(10_300), 10_340, Some(9_880), 10_000);
        assert!(!quiet.allows_open);
        assert_eq!(quiet.reason.as_deref(), Some("scan_gate_hedge_quiet"));

        // Gate 2: io_momentum > 1 bp inside 2s blocks opens, exits remain active
        eval.on_hedge_tick(10_400, 100.02); // +2 bp
        let mom = eval.evaluate(10_420, Some(10_400), 10_410, Some(10_390), 10_400);
        assert!(!mom.allows_open);
        assert!(mom.allows_exit);
        assert_eq!(mom.reason.as_deref(), Some("scan_gate_io_momentum"));

        // Gate 3: age (200ms) + arrival_after_offset (250 - 100 = 150ms) = 350ms > 250ms
        let mut age_eval = ScanGateEvaluator::new(ScanGateConfig {
            max_effective_age_ms: 250,
            known_clock_offset_upper_ms: 100,
            ..ScanGateConfig::default()
        });
        age_eval.on_hedge_tick(20_000, 100.00);
        let stale = age_eval.evaluate(20_200, Some(19_990), 20_190, Some(19_750), 20_000);
        assert!(!stale.allows_open);
        assert_eq!(
            stale.reason.as_deref(),
            Some("scan_gate_age_plus_arrival_latency")
        );
    }

    #[test]
    fn asymmetric_pause_gate_triggers_on_two_misses_or_60s_100bp_jump_keeping_exits_active() {
        let mut eval = ScanGateEvaluator::new(ScanGateConfig::default());
        eval.on_hedge_tick(100_000, 100.0);
        eval.record_hedge_miss(100_010);
        eval.record_hedge_miss(200_010); // 2 misses inside 5 min -> pause 300 s
        let paused = eval.evaluate(200_050, Some(200_040), 200_045, Some(200_040), 200_045);
        assert!(!paused.allows_open);
        assert!(paused.allows_exit);
        assert_eq!(paused.open_paused_until_ms, Some(500_010));

        // 60 s jump > 100 bp also triggers asymmetric pause
        let mut jump_eval = ScanGateEvaluator::new(ScanGateConfig::default());
        jump_eval.on_hedge_tick(10_000, 100.0);
        jump_eval.on_hedge_tick(40_000, 101.2); // +120 bp inside 30s
        let jump_paused = jump_eval.evaluate(40_010, Some(40_005), 40_008, Some(40_005), 40_008);
        assert!(!jump_paused.allows_open);
        assert!(jump_paused.allows_exit);
        assert_eq!(jump_paused.open_paused_until_ms, Some(340_000));
    }
}
