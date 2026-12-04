//! Track 03 capacity, shared L1 order-budget, simultaneous portfolio exposure,
//! pre-start metering, and qualified-maker denominator accounting.

use crate::order_budget::{BatchQuotaMode, OrderBudgetConfig, OrderIntentClass, VenueOrderBudget};
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;

const CAPACITY_WINDOW_MS: u64 = 60_000;

/// Optional capacity, order-budget, and pre-start gating config for Track 03 shadow sessions.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Track03CapacityConfig {
    pub declared_start_ms: Option<u64>,
    pub block_entries_before_declared_start: bool,
    pub order_budget: Option<OrderBudgetConfig>,
    pub batch_quota_mode: BatchQuotaMode,
    pub portfolio_max_gross_notional_usd: Option<f64>,
    /// Admit an entry only if the budget can also absorb its own future cancel plus the exempt
    /// cancels/exits already owed by live resting orders and open positions. Cancels and exits
    /// stay exempt from blocking; this keeps them inside the venue limit instead of overflowing it.
    /// Exact per-transaction bound under `PerTransaction`; one future request under `SingleUnit`.
    pub reserve_cancel_headroom: bool,
}

impl Default for Track03CapacityConfig {
    fn default() -> Self {
        Self {
            declared_start_ms: None,
            block_entries_before_declared_start: false,
            order_budget: None,
            batch_quota_mode: BatchQuotaMode::SingleUnit,
            portfolio_max_gross_notional_usd: None,
            reserve_cancel_headroom: false,
        }
    }
}

/// Validate optional Track 03 capacity and budget limits.
pub fn validate_track03_capacity_config(cfg: &Track03CapacityConfig) -> Result<()> {
    if let Some(budget) = cfg.order_budget {
        budget.validate()?;
    }
    if let Some(cap) = cfg.portfolio_max_gross_notional_usd {
        ensure!(
            cap.is_finite() && cap > 0.0,
            "capacity.portfolio_max_gross_notional_usd must be finite and > 0"
        );
    }
    Ok(())
}

/// Admission outcome for a risk-increasing entry quote in Track 03.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Track03EntryAdmission {
    Allowed,
    BlockedPreStart,
    BlockedQuota,
    BlockedPortfolioCap,
}

/// Capacity, 1-minute order/cancel rate, simultaneous exposure, and qualified-maker telemetry.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Track03CapacityReport {
    pub peak_portfolio_position_gross_usd: f64,
    pub peak_portfolio_worst_case_exposure_usd: f64,
    pub peak_1m_order_events: u64,
    pub peak_1m_cancel_events: u64,
    pub peak_1m_place_events: u64,
    pub peak_1m_batch_requests: u64,
    pub peak_1m_budget_weight: u32,
    pub quota_blocked_entries: u64,
    pub portfolio_cap_blocked_entries: u64,
    pub orders_before_declared_start: u64,
    pub fills_before_declared_start: u64,
    pub maker_only_usd_per_m: f64,
    pub qualified_maker_volume_usd: Option<f64>,
    pub unverified_maker_volume_usd: f64,
    pub portfolio_cap_usd: Option<f64>,
    pub peak_admitted_entry_exposure_usd: f64,
    pub budget_window_ms: Option<u64>,
    /// Configured hard weight limit per budget window (`None` when no order budget is modeled).
    pub budget_max_weight_per_window: Option<u32>,
    /// Dispatch ticks after which the configured rolling-window weight (incl. exempt cancels/exits) exceeded the hard limit.
    pub budget_overflow_dispatches: u64,
    /// `Some(false)` when exempt cancels/exits pushed rolling weight above the venue limit, so the
    /// replay would have triggered venue 429s; `None` when no budget is configured.
    pub quota_feasible: Option<bool>,
}

#[derive(Debug, Clone, Copy)]
struct DispatchWindowEntry {
    ts_ms: u64,
    places: u32,
    cancels: u32,
    iocs: u32,
    weight: u32,
}

/// Tracks 60s order/cancel weight, simultaneous exposure, and pre-start activity.
pub struct Track03CapacityTracker {
    declared_start_ms: Option<u64>,
    block_entries_before_declared_start: bool,
    portfolio_max_gross_notional_usd: Option<f64>,
    batch_quota_mode: BatchQuotaMode,
    reserve_cancel_headroom: bool,
    budget: Option<VenueOrderBudget>,
    budget_window_ms: Option<u64>,
    peak_admitted_entry_exposure_usd: f64,
    budget_max_weight_per_window: Option<u32>,
    budget_overflow_dispatches: u64,
    window: VecDeque<DispatchWindowEntry>,
    sum_places: u64,
    sum_cancels: u64,
    sum_iocs: u64,
    sum_weight: u32,
    peak_portfolio_position_gross_usd: f64,
    peak_portfolio_worst_case_exposure_usd: f64,
    peak_1m_order_events: u64,
    peak_1m_cancel_events: u64,
    peak_1m_place_events: u64,
    peak_1m_batch_requests: u64,
    peak_1m_budget_weight: u32,
    quota_blocked_entries: u64,
    portfolio_cap_blocked_entries: u64,
    orders_before_declared_start: u64,
    fills_before_declared_start: u64,
}

impl Track03CapacityTracker {
    /// Construct a capacity tracker from optional [`Track03CapacityConfig`].
    pub fn new(cfg: Option<&Track03CapacityConfig>) -> Result<Self> {
        let mut budget = None;
        let mut budget_max_weight_per_window = None;
        if let Some(c) = cfg {
            validate_track03_capacity_config(c)?;
            if let Some(bcfg) = c.order_budget {
                budget = Some(VenueOrderBudget::with_batch_mode(bcfg, c.batch_quota_mode)?);
                budget_max_weight_per_window = Some(bcfg.max_weight_per_window);
            }
        }
        Ok(Self {
            declared_start_ms: cfg.and_then(|c| c.declared_start_ms),
            block_entries_before_declared_start: cfg
                .is_some_and(|c| c.block_entries_before_declared_start),
            portfolio_max_gross_notional_usd: cfg.and_then(|c| c.portfolio_max_gross_notional_usd),
            batch_quota_mode: cfg.map_or(BatchQuotaMode::SingleUnit, |c| c.batch_quota_mode),
            reserve_cancel_headroom: cfg.is_some_and(|c| c.reserve_cancel_headroom),
            budget,
            budget_window_ms: cfg.and_then(|c| c.order_budget.map(|b| b.window_ms)),
            peak_admitted_entry_exposure_usd: 0.0,
            budget_max_weight_per_window,
            budget_overflow_dispatches: 0,
            window: VecDeque::with_capacity(256),
            sum_places: 0,
            sum_cancels: 0,
            sum_iocs: 0,
            sum_weight: 0,
            peak_portfolio_position_gross_usd: 0.0,
            peak_portfolio_worst_case_exposure_usd: 0.0,
            peak_1m_order_events: 0,
            peak_1m_cancel_events: 0,
            peak_1m_place_events: 0,
            peak_1m_batch_requests: 0,
            peak_1m_budget_weight: 0,
            quota_blocked_entries: 0,
            portfolio_cap_blocked_entries: 0,
            orders_before_declared_start: 0,
            fills_before_declared_start: 0,
        })
    }

    pub(crate) fn reserves_cancel_headroom(&self) -> bool {
        self.reserve_cancel_headroom
    }

    /// Admit or reject a risk-increasing entry order; cancels and reduce-only exits never call this.
    ///
    /// `owed_exempt_tx` counts exempt transactions already owed across the portfolio (one cancel
    /// per live resting order plus one exit per open position); it only matters when
    /// `reserve_cancel_headroom` is enabled.
    pub fn admit_entry_order(
        &mut self,
        now_ms: u64,
        current_worst_case_usd: f64,
        order_notional_usd: f64,
        pending_tick_events: u32,
        owed_exempt_tx: u32,
    ) -> Track03EntryAdmission {
        if self.block_entries_before_declared_start
            && self.declared_start_ms.is_some_and(|s| now_ms < s)
        {
            return Track03EntryAdmission::BlockedPreStart;
        }
        if let Some(b) = self.budget.as_mut() {
            let base = match self.batch_quota_mode {
                BatchQuotaMode::SingleUnit => u32::from(pending_tick_events == 0),
                BatchQuotaMode::PerTransaction => pending_tick_events.saturating_add(1),
            };
            let reserve = match (self.reserve_cancel_headroom, self.batch_quota_mode) {
                (false, _) => 0,
                (true, BatchQuotaMode::SingleUnit) => 1,
                (true, BatchQuotaMode::PerTransaction) => owed_exempt_tx.saturating_add(1),
            };
            let need = base.saturating_add(reserve);
            if need > 0
                && !b
                    .admit(now_ms, OrderIntentClass::RiskIncreasingEntry, need)
                    .is_allowed()
            {
                self.quota_blocked_entries += 1;
                return Track03EntryAdmission::BlockedQuota;
            }
        }
        if self
            .portfolio_max_gross_notional_usd
            .is_some_and(|cap| current_worst_case_usd + order_notional_usd > cap + 1e-9)
        {
            self.portfolio_cap_blocked_entries += 1;
            return Track03EntryAdmission::BlockedPortfolioCap;
        }
        self.peak_admitted_entry_exposure_usd = self
            .peak_admitted_entry_exposure_usd
            .max(current_worst_case_usd + order_notional_usd);
        Track03EntryAdmission::Allowed
    }

    /// Record order/cancel/IOC dispatches emitted in one tick and update 1m peak gauges.
    pub fn record_tick_dispatches(&mut self, now_ms: u64, places: u32, cancels: u32, iocs: u32) {
        let events = places + cancels + iocs;
        if events == 0 {
            return;
        }
        let weight = match self.batch_quota_mode {
            BatchQuotaMode::SingleUnit => 1,
            BatchQuotaMode::PerTransaction => events,
        };
        if let Some(b) = self.budget.as_mut() {
            b.record_dispatch(now_ms, weight);
        }
        while let Some(front) = self.window.front() {
            if now_ms.saturating_sub(front.ts_ms) >= CAPACITY_WINDOW_MS {
                let old = self.window.pop_front().expect("checked front");
                self.sum_places = self.sum_places.saturating_sub(u64::from(old.places));
                self.sum_cancels = self.sum_cancels.saturating_sub(u64::from(old.cancels));
                self.sum_iocs = self.sum_iocs.saturating_sub(u64::from(old.iocs));
                self.sum_weight = self.sum_weight.saturating_sub(old.weight);
            } else {
                break;
            }
        }
        self.window.push_back(DispatchWindowEntry {
            ts_ms: now_ms,
            places,
            cancels,
            iocs,
            weight,
        });
        self.sum_places += u64::from(places);
        self.sum_cancels += u64::from(cancels);
        self.sum_iocs += u64::from(iocs);
        self.sum_weight = self.sum_weight.saturating_add(weight);

        let total_orders = self.sum_places + self.sum_cancels + self.sum_iocs;
        self.peak_1m_order_events = self.peak_1m_order_events.max(total_orders);
        self.peak_1m_cancel_events = self.peak_1m_cancel_events.max(self.sum_cancels);
        self.peak_1m_place_events = self.peak_1m_place_events.max(self.sum_places);
        self.peak_1m_batch_requests = self.peak_1m_batch_requests.max(self.window.len() as u64);
        self.peak_1m_budget_weight = self.peak_1m_budget_weight.max(self.sum_weight);
        if let (Some(budget), Some(limit)) = (&mut self.budget, self.budget_max_weight_per_window)
            && budget.used_weight(now_ms) > limit
        {
            self.budget_overflow_dispatches += 1;
        }

        if self.declared_start_ms.is_some_and(|s| now_ms < s) {
            self.orders_before_declared_start += u64::from(places + iocs);
        }
    }

    /// Record `count` fills at `now_ms`, attributing pre-start fills when `now_ms < declared_start_ms`.
    pub fn record_fills_at(&mut self, now_ms: u64, count: u64) {
        if count > 0 && self.declared_start_ms.is_some_and(|s| now_ms < s) {
            self.fills_before_declared_start += count;
        }
    }

    /// Observe exposure and record dispatches/fills for one step.
    pub fn record_step(
        &mut self,
        now_ms: u64,
        places: u32,
        cancels: u32,
        iocs: u32,
        fills: u64,
        exposure: (f64, f64),
    ) {
        self.record_tick_dispatches(now_ms, places, cancels, iocs);
        self.record_fills_at(now_ms, fills);
        self.observe_exposure(exposure.0, exposure.1);
    }

    /// Observe instantaneous portfolio position gross notional and worst-case exposure.
    pub fn observe_exposure(&mut self, pos_gross_usd: f64, worst_case_usd: f64) {
        if pos_gross_usd.is_finite() {
            self.peak_portfolio_position_gross_usd =
                self.peak_portfolio_position_gross_usd.max(pos_gross_usd);
        }
        if worst_case_usd.is_finite() {
            self.peak_portfolio_worst_case_exposure_usd = self
                .peak_portfolio_worst_case_exposure_usd
                .max(worst_case_usd);
        }
    }

    /// Export final capacity and maker-denominator telemetry snapshot.
    pub fn snapshot(&self, net_pnl_usd: f64, maker_volume_usd: f64) -> Track03CapacityReport {
        let maker_only_usd_per_m = if maker_volume_usd > 0.0 {
            -net_pnl_usd / (maker_volume_usd / 1_000_000.0)
        } else {
            0.0
        };
        Track03CapacityReport {
            peak_portfolio_position_gross_usd: self.peak_portfolio_position_gross_usd,
            peak_portfolio_worst_case_exposure_usd: self.peak_portfolio_worst_case_exposure_usd,
            peak_1m_order_events: self.peak_1m_order_events,
            peak_1m_cancel_events: self.peak_1m_cancel_events,
            peak_1m_place_events: self.peak_1m_place_events,
            peak_1m_batch_requests: self.peak_1m_batch_requests,
            peak_1m_budget_weight: self.peak_1m_budget_weight,
            quota_blocked_entries: self.quota_blocked_entries,
            portfolio_cap_blocked_entries: self.portfolio_cap_blocked_entries,
            orders_before_declared_start: self.orders_before_declared_start,
            fills_before_declared_start: self.fills_before_declared_start,
            maker_only_usd_per_m,
            qualified_maker_volume_usd: None,
            unverified_maker_volume_usd: maker_volume_usd,
            portfolio_cap_usd: self.portfolio_max_gross_notional_usd,
            peak_admitted_entry_exposure_usd: self.peak_admitted_entry_exposure_usd,
            budget_window_ms: self.budget_window_ms,
            budget_max_weight_per_window: self.budget_max_weight_per_window,
            budget_overflow_dispatches: self.budget_overflow_dispatches,
            quota_feasible: self
                .budget_max_weight_per_window
                .map(|_| self.budget_overflow_dispatches == 0),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capacity_tracker_enforces_quota_cap_prestart_and_60s_peaks() {
        let cfg = Track03CapacityConfig {
            declared_start_ms: Some(10_000),
            block_entries_before_declared_start: true,
            order_budget: Some(OrderBudgetConfig {
                window_ms: 60_000,
                max_weight_per_window: 5,
                entry_soft_cap_pct: 80, // soft limit = 4
                ..OrderBudgetConfig::default()
            }),
            batch_quota_mode: BatchQuotaMode::PerTransaction,
            portfolio_max_gross_notional_usd: Some(400.0),
            reserve_cancel_headroom: false,
        };
        let mut t = Track03CapacityTracker::new(Some(&cfg)).unwrap();
        assert_eq!(
            t.admit_entry_order(9_999, 0.0, 200.0, 0, 0),
            Track03EntryAdmission::BlockedPreStart
        );
        t.record_fills_at(9_999, 1);
        assert_eq!(
            t.admit_entry_order(10_000, 250.0, 200.0, 0, 0),
            Track03EntryAdmission::BlockedPortfolioCap
        );
        assert_eq!(
            t.admit_entry_order(10_000, 100.0, 200.0, 0, 0),
            Track03EntryAdmission::Allowed
        );
        // Same-tick 5th order exceeds soft limit (4) under PerTransaction when pending_tick_events=4.
        assert_eq!(
            t.admit_entry_order(10_000, 100.0, 50.0, 4, 0),
            Track03EntryAdmission::BlockedQuota
        );
        t.record_tick_dispatches(10_000, 2, 2, 0);
        // Weight is now 4 == soft limit, so next risk-increasing entry is quota-blocked.
        assert_eq!(
            t.admit_entry_order(10_500, 100.0, 100.0, 0, 0),
            Track03EntryAdmission::BlockedQuota
        );
        // Advancing past 60s window expires prior weight cleanly.
        assert_eq!(
            t.admit_entry_order(70_000, 100.0, 100.0, 0, 0),
            Track03EntryAdmission::Allowed
        );
        t.observe_exposure(150.0, 350.0);
        let rep = t.snapshot(2.5, 500_000.0);
        assert_eq!(rep.peak_1m_order_events, 4);
        assert_eq!(rep.peak_1m_cancel_events, 2);
        assert_eq!(rep.peak_1m_place_events, 2);
        assert_eq!(rep.peak_1m_batch_requests, 1);
        assert_eq!(rep.peak_1m_budget_weight, 4);
        assert_eq!(rep.quota_blocked_entries, 2);
        assert_eq!(rep.portfolio_cap_blocked_entries, 1);
        assert_eq!(rep.fills_before_declared_start, 1);
        assert!((rep.maker_only_usd_per_m - (-5.0)).abs() < 1e-9);
        assert!(rep.qualified_maker_volume_usd.is_none());
        assert!((rep.unverified_maker_volume_usd - 500_000.0).abs() < 1e-9);
        assert_eq!(rep.budget_max_weight_per_window, Some(5));
        assert_eq!(rep.budget_overflow_dispatches, 0);
        assert_eq!(rep.quota_feasible, Some(true));
    }

    #[test]
    fn exempt_cancel_weight_above_venue_limit_marks_quota_infeasible() {
        let cfg = Track03CapacityConfig {
            order_budget: Some(OrderBudgetConfig {
                window_ms: 60_000,
                max_weight_per_window: 5,
                entry_soft_cap_pct: 80,
                ..OrderBudgetConfig::default()
            }),
            batch_quota_mode: BatchQuotaMode::PerTransaction,
            ..Track03CapacityConfig::default()
        };
        let mut t = Track03CapacityTracker::new(Some(&cfg)).unwrap();
        // Entries stop at the soft cap, but exempt cancels keep dispatching past the hard limit.
        t.record_tick_dispatches(1_000, 0, 4, 0);
        t.record_tick_dispatches(2_000, 0, 3, 0);
        t.record_tick_dispatches(3_000, 0, 1, 0);
        let rep = t.snapshot(0.0, 0.0);
        assert_eq!(rep.peak_1m_budget_weight, 8);
        assert_eq!(rep.budget_overflow_dispatches, 2);
        assert_eq!(rep.quota_feasible, Some(false));

        let unmetered = Track03CapacityTracker::new(None)
            .unwrap()
            .snapshot(0.0, 0.0);
        assert_eq!(unmetered.budget_max_weight_per_window, None);
        assert_eq!(unmetered.quota_feasible, None);
    }

    #[test]
    fn overflow_uses_the_configured_window_independently_of_minute_telemetry() {
        let cfg = Track03CapacityConfig {
            order_budget: Some(OrderBudgetConfig {
                window_ms: 10_000,
                max_weight_per_window: 10,
                ..OrderBudgetConfig::default()
            }),
            batch_quota_mode: BatchQuotaMode::PerTransaction,
            ..Track03CapacityConfig::default()
        };
        let mut tracker = Track03CapacityTracker::new(Some(&cfg)).unwrap();
        tracker.record_tick_dispatches(1000, 0, 8, 0);
        tracker.record_tick_dispatches(11000, 0, 8, 0);
        let report = tracker.snapshot(0.0, 0.0);
        assert_eq!(report.peak_1m_budget_weight, 16);
        assert_eq!(report.quota_feasible, Some(true));
    }

    #[test]
    fn reserve_cancel_headroom_counts_own_cancel_and_owed_exempt_tx() {
        let budget = OrderBudgetConfig {
            window_ms: 60_000,
            max_weight_per_window: 10,
            entry_soft_cap_pct: 80, // soft limit = 8
            ..OrderBudgetConfig::default()
        };
        let mk = |reserve: bool| Track03CapacityConfig {
            order_budget: Some(budget),
            batch_quota_mode: BatchQuotaMode::PerTransaction,
            reserve_cancel_headroom: reserve,
            ..Track03CapacityConfig::default()
        };
        let mut plain = Track03CapacityTracker::new(Some(&mk(false))).unwrap();
        let mut reserved = Track03CapacityTracker::new(Some(&mk(true))).unwrap();
        plain.record_tick_dispatches(1_000, 3, 0, 0);
        reserved.record_tick_dispatches(1_000, 3, 0, 0);
        // Window weight 3; 3 live resting orders + 1 open position owe 4 exempt tx.
        // Plain: 3 + 1 <= 8 admits. Reserved: 3 + 1 (place) + 1 (own cancel) + 4 owed = 9 > 8 blocks.
        assert_eq!(
            plain.admit_entry_order(1_100, 0.0, 100.0, 0, 4),
            Track03EntryAdmission::Allowed
        );
        assert_eq!(
            reserved.admit_entry_order(1_100, 0.0, 100.0, 0, 4),
            Track03EntryAdmission::BlockedQuota
        );
        // With 2 owed: 3 + 1 + 1 + 2 = 7 <= 8 admits.
        assert_eq!(
            reserved.admit_entry_order(1_100, 0.0, 100.0, 0, 2),
            Track03EntryAdmission::Allowed
        );
        // Settling every reserved tx keeps the rolling weight at the soft limit, inside the hard limit.
        reserved.record_tick_dispatches(1_200, 1, 0, 0);
        reserved.record_tick_dispatches(1_300, 0, 3, 1);
        let rep = reserved.snapshot(0.0, 0.0);
        assert_eq!(rep.peak_1m_budget_weight, 8);
        assert_eq!(rep.quota_feasible, Some(true));
    }
}
