//! Track 03 capacity, shared L1 order-budget, simultaneous portfolio exposure,
//! pre-start metering, and qualified-maker denominator accounting.

#[path = "capacity_config.rs"]
mod config;

pub use config::{
    Track03CapacityConfig, Track03EntryAdmission, Track03PortfolioExposure,
    validate_track03_capacity_config,
};

use crate::order_budget::{BatchQuotaMode, OrderBudgetConfig, OrderIntentClass, VenueOrderBudget};
#[cfg(test)]
use crate::strategy::queue_priority_mm::QuoteSide;
use anyhow::Result;
use serde::Serialize;
use std::collections::VecDeque;

const CAPACITY_WINDOW_MS: u64 = 60_000;

/// Capacity, 1-minute order/cancel rate, simultaneous exposure, and qualified-maker telemetry.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Track03CapacityReport {
    pub peak_portfolio_position_gross_usd: f64,
    pub peak_portfolio_worst_case_exposure_usd: f64,
    pub peak_1m_order_events: u64,
    pub peak_1m_cancel_events: u64,
    pub peak_1m_place_events: u64,
    pub peak_1m_ioc_events: u64,
    pub peak_1m_create_tx_events: u64,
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
    pub portfolio_net_cap_usd: Option<f64>,
    pub portfolio_net_cap_blocked_entries: u64,
    pub peak_portfolio_signed_net_abs_usd: f64,
    pub peak_admitted_entry_exposure_usd: f64,
    pub budget_window_ms: Option<u64>,
    /// Configured hard weight limit per budget window (`None` when no order budget is modeled).
    pub budget_max_weight_per_window: Option<u32>,
    pub max_creates_per_window: Option<u32>,
    pub max_cancels_per_window: Option<u32>,
    /// Dispatch ticks after which any configured rolling-window limit (pooled or split create/cancel) overflowed.
    pub budget_overflow_dispatches: u64,
    pub create_budget_overflow_dispatches: u64,
    pub cancel_budget_overflow_dispatches: u64,
    /// `Some(false)` when exempt cancels/exits pushed rolling weight above the venue limit, so the
    /// replay would have triggered venue 429s; `None` when no budget is configured.
    pub quota_feasible: Option<bool>,
    pub hard_429_triggers: u64,
    pub hard_429_blocked_entries: u64,
    pub hard_429_blocked_cancels: u64,
    pub opportunity_scheduler_blocked_entries: u64,
    pub opportunity_scheduler_rotations: u64,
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
    portfolio_max_net_notional_usd: Option<f64>,
    batch_quota_mode: BatchQuotaMode,
    reserve_cancel_headroom: bool,
    enforce_hard_429_cooldown_ms: Option<u64>,
    cooldown_until_ms: u64,
    hard_429_triggers: u64,
    hard_429_blocked_entries: u64,
    hard_429_blocked_cancels: u64,
    budget: Option<VenueOrderBudget>,
    create_budget: Option<VenueOrderBudget>,
    cancel_budget: Option<VenueOrderBudget>,
    budget_window_ms: Option<u64>,
    peak_admitted_entry_exposure_usd: f64,
    budget_max_weight_per_window: Option<u32>,
    max_creates_per_window: Option<u32>,
    max_cancels_per_window: Option<u32>,
    budget_overflow_dispatches: u64,
    create_budget_overflow_dispatches: u64,
    cancel_budget_overflow_dispatches: u64,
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
    peak_1m_ioc_events: u64,
    peak_1m_create_tx_events: u64,
    peak_1m_batch_requests: u64,
    peak_1m_budget_weight: u32,
    quota_blocked_entries: u64,
    portfolio_cap_blocked_entries: u64,
    portfolio_net_cap_blocked_entries: u64,
    peak_portfolio_signed_net_abs_usd: f64,
    orders_before_declared_start: u64,
    fills_before_declared_start: u64,
}

impl Track03CapacityTracker {
    /// Construct a capacity tracker from optional [`Track03CapacityConfig`].
    pub fn new(cfg: Option<&Track03CapacityConfig>) -> Result<Self> {
        let mut budget = None;
        let mut create_budget = None;
        let mut cancel_budget = None;
        let mut budget_max_weight_per_window = None;
        let mut max_creates_per_window = None;
        let mut max_cancels_per_window = None;
        let mut budget_window_ms = None;
        if let Some(c) = cfg {
            validate_track03_capacity_config(c)?;
            let split_window_ms = c.order_budget.map_or(CAPACITY_WINDOW_MS, |b| b.window_ms);
            if let Some(bcfg) = c.order_budget {
                budget = Some(VenueOrderBudget::with_batch_mode(bcfg, c.batch_quota_mode)?);
                budget_max_weight_per_window = Some(bcfg.max_weight_per_window);
                budget_window_ms = Some(bcfg.window_ms);
            }
            if let Some(cap) = c.max_creates_per_window {
                let scfg = OrderBudgetConfig {
                    window_ms: split_window_ms,
                    max_weight_per_window: cap,
                    entry_soft_cap_pct: 100,
                    ..OrderBudgetConfig::default()
                };
                create_budget = Some(VenueOrderBudget::with_batch_mode(
                    scfg,
                    BatchQuotaMode::PerTransaction,
                )?);
                max_creates_per_window = Some(cap);
                budget_window_ms.get_or_insert(split_window_ms);
            }
            if let Some(cap) = c.max_cancels_per_window {
                let scfg = OrderBudgetConfig {
                    window_ms: split_window_ms,
                    max_weight_per_window: cap,
                    entry_soft_cap_pct: 100,
                    ..OrderBudgetConfig::default()
                };
                cancel_budget = Some(VenueOrderBudget::with_batch_mode(
                    scfg,
                    BatchQuotaMode::PerTransaction,
                )?);
                max_cancels_per_window = Some(cap);
                budget_window_ms.get_or_insert(split_window_ms);
            }
        }
        Ok(Self {
            declared_start_ms: cfg.and_then(|c| c.declared_start_ms),
            block_entries_before_declared_start: cfg
                .is_some_and(|c| c.block_entries_before_declared_start),
            portfolio_max_gross_notional_usd: cfg.and_then(|c| c.portfolio_max_gross_notional_usd),
            portfolio_max_net_notional_usd: cfg.and_then(|c| c.portfolio_max_net_notional_usd),
            batch_quota_mode: cfg.map_or(BatchQuotaMode::SingleUnit, |c| c.batch_quota_mode),
            reserve_cancel_headroom: cfg.is_some_and(|c| c.reserve_cancel_headroom),
            enforce_hard_429_cooldown_ms: cfg.and_then(|c| c.enforce_hard_429_cooldown_ms),
            cooldown_until_ms: 0,
            hard_429_triggers: 0,
            hard_429_blocked_entries: 0,
            hard_429_blocked_cancels: 0,
            budget,
            create_budget,
            cancel_budget,
            budget_window_ms,
            peak_admitted_entry_exposure_usd: 0.0,
            budget_max_weight_per_window,
            max_creates_per_window,
            max_cancels_per_window,
            budget_overflow_dispatches: 0,
            create_budget_overflow_dispatches: 0,
            cancel_budget_overflow_dispatches: 0,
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
            peak_1m_ioc_events: 0,
            peak_1m_create_tx_events: 0,
            peak_1m_batch_requests: 0,
            peak_1m_budget_weight: 0,
            quota_blocked_entries: 0,
            portfolio_cap_blocked_entries: 0,
            portfolio_net_cap_blocked_entries: 0,
            peak_portfolio_signed_net_abs_usd: 0.0,
            orders_before_declared_start: 0,
            fills_before_declared_start: 0,
        })
    }

    pub(crate) fn reserves_cancel_headroom(&self) -> bool {
        self.reserve_cancel_headroom
    }

    pub fn is_in_hard_429_cooldown(&self, now_ms: u64) -> bool {
        self.enforce_hard_429_cooldown_ms.is_some() && now_ms < self.cooldown_until_ms
    }

    /// Admit or reject a cancel/exit when hard venue-429 cooldown simulation is enabled.
    pub fn admit_cancel_or_exit(&mut self, now_ms: u64) -> bool {
        if self.is_in_hard_429_cooldown(now_ms) {
            self.hard_429_blocked_cancels += 1;
            false
        } else {
            true
        }
    }

    /// Return `true` when `side_net_wc_usd` exceeds `portfolio_max_net_notional_usd` (or non-finite).
    pub fn net_cap_exceeded(&self, side_net_wc_usd: f64) -> bool {
        self.portfolio_max_net_notional_usd
            .is_some_and(|cap| !side_net_wc_usd.is_finite() || side_net_wc_usd > cap + 1e-9)
    }

    /// Observe instantaneous signed net portfolio exposure for peak absolute telemetry.
    pub fn observe_signed_net(&mut self, signed_net_usd: f64) {
        if signed_net_usd.is_finite() {
            self.peak_portfolio_signed_net_abs_usd = self
                .peak_portfolio_signed_net_abs_usd
                .max(signed_net_usd.abs());
        }
    }

    /// Admit or reject a risk-increasing entry order; cancels and reduce-only exits never call this.
    pub fn admit_entry_order(
        &mut self,
        now_ms: u64,
        current_worst_case_usd: f64,
        order_notional_usd: f64,
        pending_tick_events: u32,
        owed_exempt_tx: u32,
    ) -> Track03EntryAdmission {
        self.admit_entry_order_with_net(
            now_ms,
            current_worst_case_usd,
            None,
            order_notional_usd,
            pending_tick_events,
            owed_exempt_tx,
        )
    }

    /// Admit or reject a risk-increasing entry order enforcing both gross and signed net caps.
    ///
    /// `owed_exempt_tx` counts exempt transactions already owed across the portfolio (one cancel
    /// per live resting order plus one exit per open position); it only matters when
    /// `reserve_cancel_headroom` is enabled.
    pub fn admit_entry_order_with_net(
        &mut self,
        now_ms: u64,
        current_worst_case_usd: f64,
        current_side_net_wc_usd: Option<f64>,
        order_notional_usd: f64,
        pending_tick_events: u32,
        owed_exempt_tx: u32,
    ) -> Track03EntryAdmission {
        self.admit_entry_order_split(
            now_ms,
            current_worst_case_usd,
            current_side_net_wc_usd,
            order_notional_usd,
            pending_tick_events,
            0,
            owed_exempt_tx,
            0,
            0,
            current_side_net_wc_usd.is_none() && order_notional_usd == 0.0,
        )
    }

    /// Admit or reject a quote enforcing pooled REST, split `L2CreateOrder` / `L2CancelOrder`
    /// buckets, gross portfolio cap, and signed net portfolio cap.
    #[allow(clippy::too_many_arguments)]
    pub fn admit_entry_order_split(
        &mut self,
        now_ms: u64,
        current_worst_case_usd: f64,
        current_side_net_wc_usd: Option<f64>,
        order_notional_usd: f64,
        pending_creates: u32,
        pending_cancels: u32,
        owed_cancels: u32,
        owed_exits: u32,
        owed_opening_resting: u32,
        reduce_only: bool,
    ) -> Track03EntryAdmission {
        if self.block_entries_before_declared_start
            && self.declared_start_ms.is_some_and(|s| now_ms < s)
        {
            return Track03EntryAdmission::BlockedPreStart;
        }
        if self.is_in_hard_429_cooldown(now_ms) {
            self.quota_blocked_entries += 1;
            self.hard_429_blocked_entries += 1;
            return Track03EntryAdmission::BlockedQuota;
        }
        let pending_tick_events = pending_creates.saturating_add(pending_cancels);
        let owed_exempt_tx = owed_cancels.saturating_add(owed_exits);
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
        if let Some(cb) = self.create_budget.as_mut() {
            let reserve = if self.reserve_cancel_headroom {
                owed_exits
                    .saturating_add(owed_opening_resting)
                    .saturating_add(u32::from(!reduce_only))
            } else {
                0
            };
            let need = pending_creates.saturating_add(1).saturating_add(reserve);
            if !cb
                .admit(now_ms, OrderIntentClass::RiskIncreasingEntry, need)
                .is_allowed()
            {
                self.quota_blocked_entries += 1;
                return Track03EntryAdmission::BlockedQuota;
            }
        }
        if let Some(xb) = self.cancel_budget.as_mut() {
            let reserve = if self.reserve_cancel_headroom {
                owed_cancels.saturating_add(1)
            } else {
                0
            };
            let need = pending_cancels.saturating_add(reserve);
            if need > 0
                && !xb
                    .admit(now_ms, OrderIntentClass::RiskIncreasingEntry, need)
                    .is_allowed()
            {
                self.quota_blocked_entries += 1;
                return Track03EntryAdmission::BlockedQuota;
            }
        }
        if self.portfolio_max_gross_notional_usd.is_some_and(|cap| {
            !current_worst_case_usd.is_finite()
                || !order_notional_usd.is_finite()
                || current_worst_case_usd + order_notional_usd > cap + 1e-9
        }) {
            self.portfolio_cap_blocked_entries += 1;
            return Track03EntryAdmission::BlockedPortfolioCap;
        }
        if let (Some(net_cap), Some(side_net)) =
            (self.portfolio_max_net_notional_usd, current_side_net_wc_usd)
            && (!side_net.is_finite()
                || !order_notional_usd.is_finite()
                || side_net + order_notional_usd > net_cap + 1e-9)
        {
            self.portfolio_net_cap_blocked_entries += 1;
            return Track03EntryAdmission::BlockedPortfolioNetCap;
        }
        let next_exposure = current_worst_case_usd + order_notional_usd;
        if next_exposure.is_finite() {
            self.peak_admitted_entry_exposure_usd =
                self.peak_admitted_entry_exposure_usd.max(next_exposure);
        }
        Track03EntryAdmission::Allowed
    }

    /// Record order/cancel/IOC dispatches emitted in one tick and update 1m peak gauges.
    pub fn record_tick_dispatches(&mut self, now_ms: u64, places: u32, cancels: u32, iocs: u32) {
        let events = places + cancels + iocs;
        if events == 0 {
            return;
        }
        let create_tx = places.saturating_add(iocs);
        let weight = match self.batch_quota_mode {
            BatchQuotaMode::SingleUnit => 1,
            BatchQuotaMode::PerTransaction => events,
        };
        if let Some(b) = self.budget.as_mut() {
            b.record_dispatch(now_ms, weight);
        }
        if create_tx > 0
            && let Some(cb) = self.create_budget.as_mut()
        {
            cb.record_dispatch(now_ms, create_tx);
        }
        if cancels > 0
            && let Some(xb) = self.cancel_budget.as_mut()
        {
            xb.record_dispatch(now_ms, cancels);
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
        self.peak_1m_ioc_events = self.peak_1m_ioc_events.max(self.sum_iocs);
        self.peak_1m_create_tx_events = self
            .peak_1m_create_tx_events
            .max(self.sum_places + self.sum_iocs);
        self.peak_1m_batch_requests = self.peak_1m_batch_requests.max(self.window.len() as u64);
        self.peak_1m_budget_weight = self.peak_1m_budget_weight.max(self.sum_weight);
        let pooled_ovf =
            if let (Some(b), Some(limit)) = (&mut self.budget, self.budget_max_weight_per_window) {
                b.used_weight(now_ms) > limit
            } else {
                false
            };
        let create_ovf = create_tx > 0
            && if let (Some(cb), Some(limit)) =
                (&mut self.create_budget, self.max_creates_per_window)
            {
                cb.used_weight(now_ms) > limit
            } else {
                false
            };
        let cancel_ovf = cancels > 0
            && if let (Some(xb), Some(limit)) =
                (&mut self.cancel_budget, self.max_cancels_per_window)
            {
                xb.used_weight(now_ms) > limit
            } else {
                false
            };
        if create_ovf {
            self.create_budget_overflow_dispatches += 1;
        }
        if cancel_ovf {
            self.cancel_budget_overflow_dispatches += 1;
        }
        if pooled_ovf || create_ovf || cancel_ovf {
            self.budget_overflow_dispatches += 1;
            if let Some(cd) = self.enforce_hard_429_cooldown_ms {
                self.cooldown_until_ms = self.cooldown_until_ms.max(now_ms.saturating_add(cd));
                self.hard_429_triggers += 1;
            }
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

    /// Observe full gross and signed exposure and record dispatches/fills for one step.
    pub fn record_step_exp(
        &mut self,
        now_ms: u64,
        places: u32,
        cancels: u32,
        iocs: u32,
        fills: u64,
        exp: Track03PortfolioExposure,
    ) {
        self.record_step(
            now_ms,
            places,
            cancels,
            iocs,
            fills,
            (exp.pos_gross_usd, exp.worst_case_usd),
        );
        self.observe_signed_net(exp.signed_net_usd);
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
        self.snapshot_with_scheduler(net_pnl_usd, maker_volume_usd, 0, 0)
    }

    /// Export final capacity snapshot including Top-K opportunity-scheduler counters.
    pub fn snapshot_with_scheduler(
        &self,
        net_pnl_usd: f64,
        maker_volume_usd: f64,
        opportunity_scheduler_blocked_entries: u64,
        opportunity_scheduler_rotations: u64,
    ) -> Track03CapacityReport {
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
            peak_1m_ioc_events: self.peak_1m_ioc_events,
            peak_1m_create_tx_events: self.peak_1m_create_tx_events,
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
            portfolio_net_cap_usd: self.portfolio_max_net_notional_usd,
            portfolio_net_cap_blocked_entries: self.portfolio_net_cap_blocked_entries,
            peak_portfolio_signed_net_abs_usd: self.peak_portfolio_signed_net_abs_usd,
            peak_admitted_entry_exposure_usd: self.peak_admitted_entry_exposure_usd,
            budget_window_ms: self.budget_window_ms,
            budget_max_weight_per_window: self.budget_max_weight_per_window,
            max_creates_per_window: self.max_creates_per_window,
            max_cancels_per_window: self.max_cancels_per_window,
            budget_overflow_dispatches: self.budget_overflow_dispatches,
            create_budget_overflow_dispatches: self.create_budget_overflow_dispatches,
            cancel_budget_overflow_dispatches: self.cancel_budget_overflow_dispatches,
            quota_feasible: (self.budget_max_weight_per_window.is_some()
                || self.max_creates_per_window.is_some()
                || self.max_cancels_per_window.is_some())
            .then_some(self.budget_overflow_dispatches == 0),
            hard_429_triggers: self.hard_429_triggers,
            hard_429_blocked_entries: self.hard_429_blocked_entries,
            hard_429_blocked_cancels: self.hard_429_blocked_cancels,
            opportunity_scheduler_blocked_entries,
            opportunity_scheduler_rotations,
        }
    }
}

#[cfg(test)]
#[path = "capacity_tests.rs"]
mod tests;
