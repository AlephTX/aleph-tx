//! Pre-trade risk admission pipeline (§3.1C).
//!
//! Enforces clock monotonicity, daily loss limit, defensive FSM mode, exposure caps,
//! DMS validity, and rate-budget admission on `RiskIncreasingEntry`, while ALWAYS
//! exempting `Cancel`, `CancelAll`, `ScheduleCancel`, `ReduceOnlyExit`, and `EmergencyHedge`.

use super::types::MonotonicNs;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ExecutionIntentKind {
    RiskIncreasingEntry,
    ReduceOnlyExit,
    EmergencyHedge,
    Cancel,
    CancelAll,
    ScheduleCancel,
}

impl ExecutionIntentKind {
    /// Returns `true` for risk-reducing exits, emergency hedges, and cancellation/DMS
    /// controls that MUST NEVER be trapped behind entry risk gates.
    #[inline]
    pub const fn is_exempt(self) -> bool {
        !matches!(self, Self::RiskIncreasingEntry)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default, Serialize, Deserialize)]
pub enum DefensiveMode {
    #[default]
    Normal,
    ReduceOnly,
    Halted,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RiskBlockReason {
    ClockRegression,
    DailyLossBreached,
    DefensiveModeActive(DefensiveMode),
    ExposureCapExceeded,
    DmsInvalid,
    RateBudgetBlocked,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RiskVerdict {
    Allowed,
    Blocked(RiskBlockReason),
}

impl RiskVerdict {
    #[inline]
    pub const fn is_allowed(self) -> bool {
        matches!(self, Self::Allowed)
    }
}

#[derive(Debug, Clone, Copy)]
pub struct RiskCheckInput {
    pub intent: ExecutionIntentKind,
    pub monotonic_ns: MonotonicNs,
    pub projected_exposure_usd: f64,
    pub daily_loss_breached: bool,
    pub dms_valid: bool,
    pub rate_budget_allowed: bool,
}

#[derive(Debug, Clone)]
pub struct PreTradeRiskPipeline {
    max_exposure_usd: f64,
    defensive_mode: DefensiveMode,
    last_monotonic_ns: u64,
    clock_faulted: bool,
}

impl PreTradeRiskPipeline {
    pub fn new(max_exposure_usd: f64) -> anyhow::Result<Self> {
        anyhow::ensure!(
            max_exposure_usd.is_finite() && max_exposure_usd >= 0.0,
            "max_exposure_usd must be finite and non-negative"
        );
        Ok(Self {
            max_exposure_usd,
            defensive_mode: DefensiveMode::Normal,
            last_monotonic_ns: 0,
            clock_faulted: false,
        })
    }

    pub fn set_defensive_mode(&mut self, mode: DefensiveMode) {
        self.defensive_mode = self.defensive_mode.max(mode);
    }

    pub fn reset_defensive_mode_if_unfaulted(&mut self, mode: DefensiveMode) -> bool {
        if self.clock_faulted {
            return false;
        }
        self.defensive_mode = mode;
        true
    }

    pub fn defensive_mode(&self) -> DefensiveMode {
        self.defensive_mode
    }

    pub fn is_clock_faulted(&self) -> bool {
        self.clock_faulted
    }

    pub fn evaluate(&mut self, input: &RiskCheckInput) -> RiskVerdict {
        // Check clock monotonicity first; latch sticky fault on any regression.
        if input.monotonic_ns.0 < self.last_monotonic_ns {
            self.clock_faulted = true;
            self.defensive_mode = DefensiveMode::Halted;
        } else {
            self.last_monotonic_ns = input.monotonic_ns.0;
        }

        // Unconditional safety invariant: cancels, DMS, reduce-only exits, and emergency
        // hedges are ALWAYS exempt from all entry caps, defensive modes, and halts.
        if input.intent.is_exempt() {
            return RiskVerdict::Allowed;
        }

        if self.clock_faulted {
            return RiskVerdict::Blocked(RiskBlockReason::ClockRegression);
        }
        if input.daily_loss_breached {
            return RiskVerdict::Blocked(RiskBlockReason::DailyLossBreached);
        }
        if self.defensive_mode != DefensiveMode::Normal {
            return RiskVerdict::Blocked(RiskBlockReason::DefensiveModeActive(self.defensive_mode));
        }
        if !input.dms_valid {
            return RiskVerdict::Blocked(RiskBlockReason::DmsInvalid);
        }
        if !input.projected_exposure_usd.is_finite()
            || input.projected_exposure_usd > self.max_exposure_usd
        {
            return RiskVerdict::Blocked(RiskBlockReason::ExposureCapExceeded);
        }
        if !input.rate_budget_allowed {
            return RiskVerdict::Blocked(RiskBlockReason::RateBudgetBlocked);
        }

        RiskVerdict::Allowed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base_entry_input(mono_ns: u64) -> RiskCheckInput {
        RiskCheckInput {
            intent: ExecutionIntentKind::RiskIncreasingEntry,
            monotonic_ns: MonotonicNs(mono_ns),
            projected_exposure_usd: 100.0,
            daily_loss_breached: false,
            dms_valid: true,
            rate_budget_allowed: true,
        }
    }

    #[test]
    fn exempt_intents_bypass_every_blocker_including_clock_regression_and_halt() {
        let mut pipe = PreTradeRiskPipeline::new(200.0).unwrap();
        assert_eq!(
            pipe.evaluate(&base_entry_input(1_000)),
            RiskVerdict::Allowed
        );

        // Each gate blocks RiskIncreasingEntry.
        assert_eq!(
            pipe.evaluate(&RiskCheckInput {
                daily_loss_breached: true,
                ..base_entry_input(1_100)
            }),
            RiskVerdict::Blocked(RiskBlockReason::DailyLossBreached)
        );
        assert_eq!(
            pipe.evaluate(&RiskCheckInput {
                dms_valid: false,
                ..base_entry_input(1_200)
            }),
            RiskVerdict::Blocked(RiskBlockReason::DmsInvalid)
        );
        assert_eq!(
            pipe.evaluate(&RiskCheckInput {
                projected_exposure_usd: 250.0,
                ..base_entry_input(1_300)
            }),
            RiskVerdict::Blocked(RiskBlockReason::ExposureCapExceeded)
        );
        assert_eq!(
            pipe.evaluate(&RiskCheckInput {
                rate_budget_allowed: false,
                ..base_entry_input(1_400)
            }),
            RiskVerdict::Blocked(RiskBlockReason::RateBudgetBlocked)
        );

        // Clock regression latches sticky fault and halts defensive mode.
        assert_eq!(
            pipe.evaluate(&base_entry_input(900)),
            RiskVerdict::Blocked(RiskBlockReason::ClockRegression)
        );
        assert!(pipe.is_clock_faulted());
        assert_eq!(pipe.defensive_mode(), DefensiveMode::Halted);
        assert!(!pipe.reset_defensive_mode_if_unfaulted(DefensiveMode::Normal));

        // Exempt classes MUST STILL PASS even under sticky clock fault + daily loss + no DMS!
        for intent in [
            ExecutionIntentKind::Cancel,
            ExecutionIntentKind::CancelAll,
            ExecutionIntentKind::ScheduleCancel,
            ExecutionIntentKind::ReduceOnlyExit,
            ExecutionIntentKind::EmergencyHedge,
        ] {
            let verdict = pipe.evaluate(&RiskCheckInput {
                intent,
                monotonic_ns: MonotonicNs(500),
                projected_exposure_usd: 9_999.0,
                daily_loss_breached: true,
                dms_valid: false,
                rate_budget_allowed: false,
            });
            assert_eq!(verdict, RiskVerdict::Allowed, "intent {intent:?} trapped");
        }
    }
}
