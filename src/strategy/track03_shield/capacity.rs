//! Track 03 capacity, shared L1 order-budget, simultaneous portfolio exposure,
//! pre-start metering, and qualified-maker denominator accounting.

use crate::order_budget::{BatchQuotaMode, OrderBudgetConfig, OrderIntentClass, VenueOrderBudget};
use crate::strategy::queue_priority_mm::QuoteSide;
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;

const CAPACITY_WINDOW_MS: u64 = 60_000;

fn default_true() -> bool {
    true
}

fn default_arm_rotation_dwell_ms() -> u64 {
    60_000
}

fn default_arm_rotation_hysteresis_ratio() -> f64 {
    0.15
}

fn default_opportunity_ewma_halflife_ms() -> u64 {
    15_000
}

fn default_opportunity_vol_floor_bps() -> f64 {
    0.25
}

fn default_opportunity_fairness_halflife_ms() -> u64 {
    1_800_000
}

/// Optional capacity, order-budget, and pre-start gating config for Track 03 shadow sessions.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Track03CapacityConfig {
    pub declared_start_ms: Option<u64>,
    pub block_entries_before_declared_start: bool,
    pub order_budget: Option<OrderBudgetConfig>,
    pub batch_quota_mode: BatchQuotaMode,
    pub portfolio_max_gross_notional_usd: Option<f64>,
    #[serde(default)]
    pub portfolio_max_net_notional_usd: Option<f64>,
    /// Admit an entry only if the budget can also absorb its own future cancel plus the exempt
    /// cancels/exits already owed by live resting orders and open positions. Cancels and exits
    /// stay exempt from blocking unless `enforce_hard_429_cooldown_ms` trips on real overflow.
    /// Exact per-transaction bound under `PerTransaction`; one future request under `SingleUnit`.
    #[serde(default = "default_true")]
    pub reserve_cancel_headroom: bool,
    /// When `Some(cooldown_ms)`, rolling-window weight exceeding `max_weight_per_window` triggers a
    /// simulated HTTP 429 cooldown that blocks both new entries and cancels until cooldown expires.
    #[serde(default)]
    pub enforce_hard_429_cooldown_ms: Option<u64>,
    /// Optional hard cap on how many arms may simultaneously place NEW risk-increasing opening
    /// quotes, ranked causally by online `net_spread_bps / sigma_1s_bps`. Cancels, shields, and
    /// reduce-only exits are never blocked. `None` disables the scheduler (default).
    #[serde(default)]
    pub max_active_opening_arms: Option<usize>,
    /// Minimum dwell time (ms) an eligible arm keeps its Top-K opening slot before a stronger
    /// challenger may displace it.
    #[serde(default = "default_arm_rotation_dwell_ms")]
    pub arm_rotation_dwell_ms: u64,
    /// Challenger score must exceed weakest dwell-expired incumbent by this fractional margin.
    #[serde(default = "default_arm_rotation_hysteresis_ratio")]
    pub arm_rotation_hysteresis_ratio: f64,
    /// Exponential half-life (ms) for online spread and realized-variance EWMA.
    #[serde(default = "default_opportunity_ewma_halflife_ms")]
    pub opportunity_ewma_halflife_ms: u64,
    /// Volatility floor (bps / sqrt(s)) in the opportunity score denominator.
    #[serde(default = "default_opportunity_vol_floor_bps")]
    pub opportunity_vol_floor_bps: f64,
    /// When `true`, rotated-out arms also retire existing resting opening quotes (`Keep` -> cancel).
    #[serde(default)]
    pub retire_inactive_opening_quotes: bool,
    /// Causal active-slot time-share fairness dampener gain (`0.0` = disabled). When `> 0`, an
    /// arm whose exponentially smoothed active time share exceeds `min(1, K / N)` has its score
    /// divided by `1 + gain * (share_i - target).max(0)`. Uses only past active time (zero PnL
    /// or future lookahead).
    #[serde(default)]
    pub opportunity_fairness_gain: f64,
    /// Half-life (ms) of the causal active-slot time-share EWMA (default 30 min).
    #[serde(default = "default_opportunity_fairness_halflife_ms")]
    pub opportunity_fairness_halflife_ms: u64,
}

impl Default for Track03CapacityConfig {
    fn default() -> Self {
        Self {
            declared_start_ms: None,
            block_entries_before_declared_start: false,
            order_budget: None,
            batch_quota_mode: BatchQuotaMode::SingleUnit,
            portfolio_max_gross_notional_usd: None,
            portfolio_max_net_notional_usd: None,
            reserve_cancel_headroom: true,
            enforce_hard_429_cooldown_ms: None,
            max_active_opening_arms: None,
            arm_rotation_dwell_ms: default_arm_rotation_dwell_ms(),
            arm_rotation_hysteresis_ratio: default_arm_rotation_hysteresis_ratio(),
            opportunity_ewma_halflife_ms: default_opportunity_ewma_halflife_ms(),
            opportunity_vol_floor_bps: default_opportunity_vol_floor_bps(),
            retire_inactive_opening_quotes: false,
            opportunity_fairness_gain: 0.0,
            opportunity_fairness_halflife_ms: default_opportunity_fairness_halflife_ms(),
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
    if let Some(cap) = cfg.portfolio_max_net_notional_usd {
        ensure!(
            cap.is_finite() && cap > 0.0,
            "capacity.portfolio_max_net_notional_usd must be finite and > 0"
        );
    }
    if let Some(cd) = cfg.enforce_hard_429_cooldown_ms {
        ensure!(
            cd > 0,
            "capacity.enforce_hard_429_cooldown_ms must be > 0 when set"
        );
    }
    if let Some(k) = cfg.max_active_opening_arms {
        ensure!(
            k >= 1,
            "capacity.max_active_opening_arms must be >= 1 when set"
        );
    }
    ensure!(
        cfg.arm_rotation_dwell_ms <= 3_600_000,
        "capacity.arm_rotation_dwell_ms must be <= 3_600_000"
    );
    ensure!(
        cfg.arm_rotation_hysteresis_ratio.is_finite()
            && (0.0..=10.0).contains(&cfg.arm_rotation_hysteresis_ratio),
        "capacity.arm_rotation_hysteresis_ratio must be finite and in [0.0, 10.0]"
    );
    ensure!(
        (500..=600_000).contains(&cfg.opportunity_ewma_halflife_ms),
        "capacity.opportunity_ewma_halflife_ms must be in [500, 600_000]"
    );
    ensure!(
        cfg.opportunity_vol_floor_bps.is_finite()
            && cfg.opportunity_vol_floor_bps > 0.0
            && cfg.opportunity_vol_floor_bps <= 50.0,
        "capacity.opportunity_vol_floor_bps must be finite and in (0.0, 50.0]"
    );
    ensure!(
        cfg.opportunity_fairness_gain.is_finite()
            && (0.0..=50.0).contains(&cfg.opportunity_fairness_gain),
        "capacity.opportunity_fairness_gain must be finite and in [0.0, 50.0]"
    );
    ensure!(
        (10_000..=14_400_000).contains(&cfg.opportunity_fairness_halflife_ms),
        "capacity.opportunity_fairness_halflife_ms must be in [10_000, 14_400_000]"
    );
    Ok(())
}

/// Admission outcome for a risk-increasing entry quote in Track 03.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Track03EntryAdmission {
    Allowed,
    BlockedPreStart,
    BlockedQuota,
    BlockedPortfolioCap,
    BlockedPortfolioNetCap,
}

/// Instantaneous gross and signed worst-case net exposure across Track 03 arms.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Track03PortfolioExposure {
    pub pos_gross_usd: f64,
    pub worst_case_usd: f64,
    pub signed_net_usd: f64,
    pub long_net_wc_usd: f64,
    pub short_net_wc_usd: f64,
}

impl Track03PortfolioExposure {
    /// Fold one arm's position and resting quotes (including `reduce_only` for directional net WC).
    pub fn add_arm(
        &mut self,
        pos_qty: f64,
        mid: f64,
        all_bid_qty: f64,
        all_ask_qty: f64,
        entry_qty: f64,
        has_resting: bool,
    ) {
        if !mid.is_finite() || mid <= 0.0 {
            if pos_qty.abs() > 1e-12 || has_resting {
                self.pos_gross_usd = f64::INFINITY;
                self.worst_case_usd = f64::INFINITY;
                self.long_net_wc_usd = f64::INFINITY;
                self.short_net_wc_usd = f64::INFINITY;
            }
            return;
        }
        let pos_usd = pos_qty * mid;
        self.pos_gross_usd += pos_usd.abs();
        self.worst_case_usd += (pos_qty.abs() + entry_qty) * mid;
        self.signed_net_usd += pos_usd;
        self.long_net_wc_usd += pos_usd + all_bid_qty * mid;
        self.short_net_wc_usd += -pos_usd + all_ask_qty * mid;
    }

    /// Update worst-case counters incrementally when an order is placed (`+1.0`) or removed (`-1.0`).
    pub fn apply_resting_delta(
        &mut self,
        side: QuoteSide,
        notional_usd: f64,
        reduce_only: bool,
        sign: f64,
    ) {
        if !notional_usd.is_finite() || notional_usd <= 0.0 {
            return;
        }
        let delta = sign * notional_usd;
        if !reduce_only {
            self.worst_case_usd = (self.worst_case_usd + delta).max(0.0);
        }
        match side {
            QuoteSide::Bid => self.long_net_wc_usd += delta,
            QuoteSide::Ask => self.short_net_wc_usd += delta,
        }
    }

    /// Return the worst-case net exposure for `side`.
    pub fn side_net(&self, side: QuoteSide) -> f64 {
        match side {
            QuoteSide::Bid => self.long_net_wc_usd,
            QuoteSide::Ask => self.short_net_wc_usd,
        }
    }

    /// Decrement exposure immediately when an order cancels with zero cancel latency.
    pub fn on_cancel(&mut self, delay_ms: u64, side: QuoteSide, qty: f64, mid: f64, ro: bool) {
        if delay_ms == 0 {
            self.apply_resting_delta(side, qty * mid, ro, -1.0);
        }
    }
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
    pub portfolio_net_cap_usd: Option<f64>,
    pub portfolio_net_cap_blocked_entries: u64,
    pub peak_portfolio_signed_net_abs_usd: f64,
    pub peak_admitted_entry_exposure_usd: f64,
    pub budget_window_ms: Option<u64>,
    /// Configured hard weight limit per budget window (`None` when no order budget is modeled).
    pub budget_max_weight_per_window: Option<u32>,
    /// Dispatch ticks after which the configured rolling-window weight (incl. exempt cancels/exits) exceeded the hard limit.
    pub budget_overflow_dispatches: u64,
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
    portfolio_net_cap_blocked_entries: u64,
    peak_portfolio_signed_net_abs_usd: f64,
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
            portfolio_max_net_notional_usd: cfg.and_then(|c| c.portfolio_max_net_notional_usd),
            batch_quota_mode: cfg.map_or(BatchQuotaMode::SingleUnit, |c| c.batch_quota_mode),
            reserve_cancel_headroom: cfg.is_some_and(|c| c.reserve_cancel_headroom),
            enforce_hard_429_cooldown_ms: cfg.and_then(|c| c.enforce_hard_429_cooldown_ms),
            cooldown_until_ms: 0,
            hard_429_triggers: 0,
            hard_429_blocked_entries: 0,
            hard_429_blocked_cancels: 0,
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
            budget_overflow_dispatches: self.budget_overflow_dispatches,
            quota_feasible: self
                .budget_max_weight_per_window
                .map(|_| self.budget_overflow_dispatches == 0),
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
