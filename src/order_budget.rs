//! Per-venue sliding-window order budget, soft-cap entry suppression, and 429 cooldown/halt guard.
//!
//! Risk-reducing exits, emergency hedges, and cancels are strictly exempt from all caps,
//! cooldowns, and halts so open exposure can always be flattened.

use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;

/// Classification of an order intent for per-venue budget admission.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum OrderIntentClass {
    RiskIncreasingEntry,
    ReduceOnlyExit,
    EmergencyHedge,
    Cancel,
}

impl OrderIntentClass {
    /// Returns `true` for risk-reducing / cancel classes that are strictly exempt
    /// from soft caps, hard caps, rate-limit cooldowns, and halts.
    #[inline]
    pub const fn is_exempt(self) -> bool {
        !matches!(self, Self::RiskIncreasingEntry)
    }
}

/// How a multi-transaction batch (`SendTxBatch`) accounts quota weight (`OPT-05`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BatchQuotaMode {
    /// Legacy flat-weight accounting: one non-empty batch consumes 1 quota unit total.
    #[default]
    SingleUnit,
    /// Lighter `SendTxBatch` semantics: each admitted transaction consumes 1 quota unit.
    PerTransaction,
}

/// Per-batch admission breakdown returned by [`VenueOrderBudget::admit_batch`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BatchBudgetDecision {
    pub mode: BatchQuotaMode,
    /// Per-intent decision aligned 1:1 with the input `&[OrderIntentClass]` slice.
    pub item_decisions: Vec<BudgetDecision>,
    pub admitted_count: usize,
    pub exempt_admitted: usize,
    pub entry_admitted: usize,
    pub entry_blocked: usize,
    /// Exact weight to pass to [`VenueOrderBudget::record_dispatch`] when sending the admitted items.
    pub admitted_weight: u32,
}

impl BatchBudgetDecision {
    pub fn is_allowed(&self, idx: usize) -> bool {
        self.item_decisions.get(idx).is_some_and(|d| d.is_allowed())
    }

    pub fn all_allowed(&self) -> bool {
        self.entry_blocked == 0
    }

    pub fn any_allowed(&self) -> bool {
        self.admitted_count > 0
    }
}

/// Per-venue sliding order weight budget and 429 rate-limit escalation settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct OrderBudgetConfig {
    pub window_ms: u64,
    pub max_weight_per_window: u32,
    pub entry_soft_cap_pct: u8,
    pub cooldown_ms_on_rate_limit: u64,
    pub max_consecutive_rate_limits_before_halt: u32,
}

impl Default for OrderBudgetConfig {
    fn default() -> Self {
        Self {
            window_ms: 60_000,
            max_weight_per_window: 60,
            entry_soft_cap_pct: 80,
            cooldown_ms_on_rate_limit: 15_000,
            max_consecutive_rate_limits_before_halt: 5,
        }
    }
}

impl OrderBudgetConfig {
    /// Validate that every window, cap, cooldown, and escalation threshold is strictly positive and bounded.
    pub fn validate(&self) -> Result<()> {
        ensure!(self.window_ms > 0, "order_budget.window_ms must be > 0");
        ensure!(
            self.max_weight_per_window > 0,
            "order_budget.max_weight_per_window must be > 0"
        );
        ensure!(
            (1..=100).contains(&self.entry_soft_cap_pct),
            "order_budget.entry_soft_cap_pct must be in 1..=100"
        );
        ensure!(
            self.cooldown_ms_on_rate_limit > 0,
            "order_budget.cooldown_ms_on_rate_limit must be > 0"
        );
        ensure!(
            self.max_consecutive_rate_limits_before_halt > 0,
            "order_budget.max_consecutive_rate_limits_before_halt must be > 0"
        );
        Ok(())
    }

    /// Soft entry weight threshold within one sliding window (`>= 1`).
    pub fn entry_soft_limit(&self) -> u32 {
        ((u64::from(self.max_weight_per_window) * u64::from(self.entry_soft_cap_pct)) / 100)
            .max(1)
            .min(u64::from(u32::MAX)) as u32
    }
}

/// Admission decision for an order intent against a single venue's budget.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum BudgetDecision {
    Allowed,
    BlockedSoftCap { used_weight: u32, soft_limit: u32 },
    BlockedHardCap { used_weight: u32, max_weight: u32 },
    BlockedCooldown { remaining_ms: u64 },
    BlockedHalted { consecutive_rate_limits: u32 },
}

impl BudgetDecision {
    pub fn is_allowed(self) -> bool {
        matches!(self, Self::Allowed)
    }

    pub fn is_halted(self) -> bool {
        matches!(self, Self::BlockedHalted { .. })
    }
}

/// Sliding-window order budget and 429 rate-limit circuit breaker for one venue.
#[derive(Debug, Clone)]
pub struct VenueOrderBudget {
    config: OrderBudgetConfig,
    batch_mode: BatchQuotaMode,
    events: VecDeque<(u64, u32)>,
    window_weight: u32,
    last_now_ms: u64,
    cooldown_until_ms: u64,
    consecutive_rate_limits: u32,
    halted: bool,
}

impl VenueOrderBudget {
    /// Construct a validated per-venue order budget (defaults to [`BatchQuotaMode::SingleUnit`]).
    pub fn new(config: OrderBudgetConfig) -> Result<Self> {
        Self::with_batch_mode(config, BatchQuotaMode::SingleUnit)
    }

    /// Construct a validated per-venue order budget with an explicit [`BatchQuotaMode`].
    pub fn with_batch_mode(config: OrderBudgetConfig, batch_mode: BatchQuotaMode) -> Result<Self> {
        config.validate()?;
        Ok(Self {
            config,
            batch_mode,
            events: VecDeque::new(),
            window_weight: 0,
            last_now_ms: 0,
            cooldown_until_ms: 0,
            consecutive_rate_limits: 0,
            halted: false,
        })
    }

    pub fn batch_mode(&self) -> BatchQuotaMode {
        self.batch_mode
    }

    pub fn set_batch_mode(&mut self, batch_mode: BatchQuotaMode) {
        self.batch_mode = batch_mode;
    }

    fn clamp_and_prune(&mut self, now_ms: u64) -> u64 {
        let now = self.last_now_ms.max(now_ms);
        self.last_now_ms = now;
        while let Some(&(ts, w)) = self.events.front() {
            if ts.saturating_add(self.config.window_ms) <= now {
                self.events.pop_front();
                self.window_weight = self.window_weight.saturating_sub(w);
            } else {
                break;
            }
        }
        if self.events.is_empty() {
            self.window_weight = 0;
        }
        now
    }

    fn check_entry_at(&self, now: u64, baseline_weight: u32, add_weight: u32) -> BudgetDecision {
        if self.halted {
            return BudgetDecision::BlockedHalted {
                consecutive_rate_limits: self.consecutive_rate_limits,
            };
        }
        if now < self.cooldown_until_ms {
            return BudgetDecision::BlockedCooldown {
                remaining_ms: self.cooldown_until_ms - now,
            };
        }
        let projected = baseline_weight.saturating_add(add_weight);
        if projected > self.config.max_weight_per_window {
            return BudgetDecision::BlockedHardCap {
                used_weight: baseline_weight,
                max_weight: self.config.max_weight_per_window,
            };
        }
        let soft_limit = self.config.entry_soft_limit();
        if projected > soft_limit {
            return BudgetDecision::BlockedSoftCap {
                used_weight: baseline_weight,
                soft_limit,
            };
        }
        BudgetDecision::Allowed
    }

    /// Admit or block an intent at `now_ms`.
    ///
    /// Critical safety invariant: `ReduceOnlyExit`, `EmergencyHedge`, and `Cancel` are
    /// NEVER blocked by soft cap, hard cap, 429 cooldown, or halt.
    pub fn admit(&mut self, now_ms: u64, class: OrderIntentClass, weight: u32) -> BudgetDecision {
        let now = self.clamp_and_prune(now_ms);
        if class.is_exempt() {
            return BudgetDecision::Allowed;
        }
        self.check_entry_at(now, self.window_weight, weight)
    }

    /// Admit or partially filter a batch of intents using the budget's configured [`BatchQuotaMode`].
    ///
    /// Critical safety invariant: `ReduceOnlyExit`, `EmergencyHedge`, and `Cancel` items in a batch
    /// are ALWAYS admitted first and NEVER blocked or starved by `RiskIncreasingEntry` items in the
    /// same batch (regardless of slice ordering). Under [`BatchQuotaMode::PerTransaction`], each
    /// admitted transaction (exempt or entry) consumes 1 weight unit (`SendTxBatch` semantics), so
    /// exempt items reserve their tx weight before entry headroom is allocated.
    pub fn admit_batch(
        &mut self,
        now_ms: u64,
        intents: &[OrderIntentClass],
    ) -> BatchBudgetDecision {
        self.admit_batch_with_mode(now_ms, intents, self.batch_mode)
    }

    /// Admit or partially filter a batch of intents using an explicit [`BatchQuotaMode`].
    pub fn admit_batch_with_mode(
        &mut self,
        now_ms: u64,
        intents: &[OrderIntentClass],
        mode: BatchQuotaMode,
    ) -> BatchBudgetDecision {
        let now = self.clamp_and_prune(now_ms);
        if intents.is_empty() {
            return BatchBudgetDecision {
                mode,
                item_decisions: Vec::new(),
                admitted_count: 0,
                exempt_admitted: 0,
                entry_admitted: 0,
                entry_blocked: 0,
                admitted_weight: 0,
            };
        }

        let exempt_count = intents.iter().filter(|c| c.is_exempt()).count();
        let mut item_decisions = vec![BudgetDecision::Allowed; intents.len()];
        let mut entry_admitted = 0_usize;
        let mut entry_blocked = 0_usize;

        match mode {
            BatchQuotaMode::SingleUnit => {
                let entry_decision = self.check_entry_at(now, self.window_weight, 1);
                for (idx, class) in intents.iter().enumerate() {
                    if class.is_exempt() {
                        item_decisions[idx] = BudgetDecision::Allowed;
                    } else if entry_decision.is_allowed() {
                        item_decisions[idx] = BudgetDecision::Allowed;
                        entry_admitted += 1;
                    } else {
                        item_decisions[idx] = entry_decision;
                        entry_blocked += 1;
                    }
                }
                let admitted_count = exempt_count + entry_admitted;
                BatchBudgetDecision {
                    mode,
                    item_decisions,
                    admitted_count,
                    exempt_admitted: exempt_count,
                    entry_admitted,
                    entry_blocked,
                    admitted_weight: u32::from(admitted_count > 0),
                }
            }
            BatchQuotaMode::PerTransaction => {
                // Reserve 1 weight unit per exempt item first so entries cannot push total
                // batch dispatch over soft/hard caps and entries can never starve exits/cancels.
                let exempt_weight = u32::try_from(exempt_count).unwrap_or(u32::MAX);
                let mut running_weight = self.window_weight.saturating_add(exempt_weight);

                for (idx, class) in intents.iter().enumerate() {
                    if class.is_exempt() {
                        item_decisions[idx] = BudgetDecision::Allowed;
                        continue;
                    }
                    let decision = self.check_entry_at(now, running_weight, 1);
                    if decision.is_allowed() {
                        item_decisions[idx] = BudgetDecision::Allowed;
                        running_weight = running_weight.saturating_add(1);
                        entry_admitted += 1;
                    } else {
                        item_decisions[idx] = decision;
                        entry_blocked += 1;
                    }
                }
                let admitted_count = exempt_count + entry_admitted;
                let admitted_weight = u32::try_from(admitted_count).unwrap_or(u32::MAX);
                BatchBudgetDecision {
                    mode,
                    item_decisions,
                    admitted_count,
                    exempt_admitted: exempt_count,
                    entry_admitted,
                    entry_blocked,
                    admitted_weight,
                }
            }
        }
    }

    /// Record a dispatched order weight in the sliding window.
    pub fn record_dispatch(&mut self, now_ms: u64, weight: u32) {
        let now = self.clamp_and_prune(now_ms);
        if weight > 0 {
            self.events.push_back((now, weight));
            self.window_weight = self.window_weight.saturating_add(weight);
        }
    }

    /// Convenience helper to record `decision.admitted_weight` from [`Self::admit_batch`].
    pub fn record_batch_dispatch(&mut self, now_ms: u64, decision: &BatchBudgetDecision) {
        self.record_dispatch(now_ms, decision.admitted_weight);
    }

    /// Remaining weight headroom before hitting the entry soft cap (0 if halted or in cooldown).
    pub fn remaining_entry_headroom(&mut self, now_ms: u64) -> u32 {
        let now = self.clamp_and_prune(now_ms);
        if self.halted || now < self.cooldown_until_ms {
            return 0;
        }
        self.config
            .entry_soft_limit()
            .saturating_sub(self.window_weight)
    }

    /// Current sliding-window weight utilization as a percentage of `max_weight_per_window`.
    pub fn utilization_pct(&mut self, now_ms: u64) -> f64 {
        self.clamp_and_prune(now_ms);
        (f64::from(self.window_weight) / f64::from(self.config.max_weight_per_window)) * 100.0
    }

    /// Record a rate-limit (HTTP 429 / throttle) response, arming cooldown and escalating
    /// to sticky `halted` after `max_consecutive_rate_limits_before_halt`. Returns `true` if halted.
    pub fn record_rate_limit(&mut self, now_ms: u64) -> bool {
        let now = self.clamp_and_prune(now_ms);
        self.consecutive_rate_limits = self.consecutive_rate_limits.saturating_add(1);
        self.cooldown_until_ms = self
            .cooldown_until_ms
            .max(now.saturating_add(self.config.cooldown_ms_on_rate_limit));
        if self.consecutive_rate_limits >= self.config.max_consecutive_rate_limits_before_halt {
            self.halted = true;
        }
        self.halted
    }

    /// Reset the consecutive rate-limit streak after a clean non-rate-limited success.
    ///
    /// Once `halted` is triggered by sustained rate limits, both the sticky halt flag and its
    /// breach streak are preserved fail-closed.
    pub fn record_success(&mut self) {
        if !self.halted {
            self.consecutive_rate_limits = 0;
        }
    }

    pub fn is_halted(&self) -> bool {
        self.halted
    }

    pub fn used_weight(&mut self, now_ms: u64) -> u32 {
        self.clamp_and_prune(now_ms);
        self.window_weight
    }

    pub fn cooldown_remaining_ms(&mut self, now_ms: u64) -> u64 {
        let now = self.clamp_and_prune(now_ms);
        self.cooldown_until_ms.saturating_sub(now)
    }
}

/// Detect HTTP 429 / rate-limit / throttling messages case-insensitively without allocating.
pub fn looks_like_rate_limit_error(msg: &str) -> bool {
    const PATTERNS: [&[u8]; 5] = [
        b"429",
        b"rate limit",
        b"rate_limit",
        b"too many requests",
        b"throttl",
    ];
    let bytes = msg.as_bytes();
    PATTERNS.iter().any(|needle| {
        bytes
            .windows(needle.len())
            .any(|window| window.eq_ignore_ascii_case(needle))
    })
}

/// Official Arcus per-IP base read weights and post-flight per-item charge helpers.
pub const ARCUS_IP_WEIGHT_ORDER: u32 = 2;
pub const ARCUS_IP_WEIGHT_ACCOUNT: u32 = 2;
pub const ARCUS_IP_WEIGHT_POSITIONS: u32 = 2;
pub const ARCUS_IP_WEIGHT_RATE_LIMIT: u32 = 2;
pub const ARCUS_IP_WEIGHT_OPEN_ORDERS_BASE: u32 = 20;
pub const ARCUS_IP_WEIGHT_FILLS_BASE: u32 = 20;
/// `GET /v1/orders` (order history) base weight; its per-item divisor is the list default `20`.
pub const ARCUS_IP_WEIGHT_ORDERS_BASE: u32 = 20;
/// Arcus caps list pages (`openOrders`, `orders`, `fills`) at 1,000 rows
/// (<https://docs.arcus.xyz/api-reference/rate-limits.md>), which bounds every per-item charge.
pub const ARCUS_LIST_PAGE_MAX_ROWS: usize = 1_000;
/// Worst-case weight of one `GET /v1/openOrders` page: `20 + floor(1000 / 50) = 40`.
pub const ARCUS_IP_WEIGHT_OPEN_ORDERS_MAX: u32 = ARCUS_IP_WEIGHT_OPEN_ORDERS_BASE
    + arcus_open_orders_post_flight_weight(ARCUS_LIST_PAGE_MAX_ROWS);
/// Worst-case weight of one `GET /v1/orders` page: `20 + floor(1000 / 20) = 70`.
pub const ARCUS_IP_WEIGHT_ORDERS_MAX: u32 =
    ARCUS_IP_WEIGHT_ORDERS_BASE + arcus_orders_post_flight_weight(ARCUS_LIST_PAGE_MAX_ROWS);
const _: () = assert!(ARCUS_IP_WEIGHT_OPEN_ORDERS_MAX == 40);
const _: () = assert!(ARCUS_IP_WEIGHT_ORDERS_MAX == 70);

/// Official Arcus post-flight add-on for `GET /v1/openOrders`: `floor(items / 50)`.
#[inline]
pub const fn arcus_open_orders_post_flight_weight(items: usize) -> u32 {
    let extra = items / 50;
    if extra > u32::MAX as usize {
        u32::MAX
    } else {
        extra as u32
    }
}

/// Official Arcus post-flight add-on for `GET /v1/fills`: `floor(items / 20)`.
#[inline]
pub const fn arcus_fills_post_flight_weight(items: usize) -> u32 {
    let extra = items / 20;
    if extra > u32::MAX as usize {
        u32::MAX
    } else {
        extra as u32
    }
}

/// Official Arcus post-flight add-on for `GET /v1/orders`: `floor(items / 20)`.
#[inline]
pub const fn arcus_orders_post_flight_weight(items: usize) -> u32 {
    arcus_fills_post_flight_weight(items)
}

/// Token-bucket IP read guard (default Arcus IP read bucket: capacity `1,500`, refill `25/s`).
#[derive(Debug, Clone)]
pub struct IpReadBucketGuard {
    capacity: u32,
    refill_per_sec: u32,
    /// Exact signed milli-tokens (`1_000` per whole token) so post-flight charges can
    /// briefly drive the bucket negative without losing debt accuracy.
    tokens_milli: i64,
    last_now_ms: u64,
    cooldown_until_ms: u64,
    default_cooldown_ms: u64,
    consecutive_rate_limits: u32,
    max_consecutive_rate_limits_before_halt: u32,
    halted: bool,
}

impl Default for IpReadBucketGuard {
    fn default() -> Self {
        Self::new(1_500, 25, 10_000, 5).expect("valid default Arcus IP read bucket")
    }
}

impl IpReadBucketGuard {
    pub fn new(
        capacity: u32,
        refill_per_sec: u32,
        default_cooldown_ms: u64,
        max_consecutive_rate_limits_before_halt: u32,
    ) -> Result<Self> {
        ensure!(capacity > 0, "ip_read_bucket.capacity must be > 0");
        ensure!(
            refill_per_sec > 0,
            "ip_read_bucket.refill_per_sec must be > 0"
        );
        ensure!(
            default_cooldown_ms > 0,
            "ip_read_bucket.default_cooldown_ms must be > 0"
        );
        ensure!(
            max_consecutive_rate_limits_before_halt > 0,
            "ip_read_bucket.max_consecutive_rate_limits_before_halt must be > 0"
        );
        Ok(Self {
            capacity,
            refill_per_sec,
            tokens_milli: i64::from(capacity) * 1_000,
            last_now_ms: 0,
            cooldown_until_ms: 0,
            default_cooldown_ms,
            consecutive_rate_limits: 0,
            max_consecutive_rate_limits_before_halt,
            halted: false,
        })
    }

    fn refill_at(&mut self, now_ms: u64) -> u64 {
        let now = self.last_now_ms.max(now_ms);
        let elapsed_ms = now.saturating_sub(self.last_now_ms);
        self.last_now_ms = now;
        if elapsed_ms > 0 {
            let max_milli = i64::from(self.capacity) * 1_000;
            // `refill_per_sec` tokens per 1000 ms == `refill_per_sec` milli-tokens per 1 ms.
            let added_milli = elapsed_ms
                .saturating_mul(u64::from(self.refill_per_sec))
                .min(i64::MAX as u64) as i64;
            self.tokens_milli = self.tokens_milli.saturating_add(added_milli).min(max_milli);
        }
        now
    }

    /// Configured bucket capacity in read weight tokens.
    pub const fn capacity(&self) -> u32 {
        self.capacity
    }

    /// Milliseconds until `try_acquire(now_ms + result, weight)` can succeed if nothing else
    /// consumes tokens, including any rate-limit cooldown. `None` when it never can: the guard
    /// is halted or `weight` exceeds the capacity.
    pub fn ms_until_acquirable(&mut self, now_ms: u64, weight: u32) -> Option<u64> {
        let now = self.refill_at(now_ms);
        if self.halted || weight > self.capacity {
            return None;
        }
        let deficit_milli = (i64::from(weight) * 1_000 - self.tokens_milli).max(0) as u64;
        // `refill_per_sec` tokens per second is `refill_per_sec` milli-tokens per millisecond.
        let refill_ms = deficit_milli.div_ceil(u64::from(self.refill_per_sec));
        Some(refill_ms.max(self.cooldown_until_ms.saturating_sub(now)))
    }

    /// Available whole read weight tokens at `now_ms`.
    pub fn available_tokens(&mut self, now_ms: u64) -> u32 {
        self.refill_at(now_ms);
        (self.tokens_milli.max(0) / 1_000).min(i64::from(self.capacity)) as u32
    }

    /// Check whether a read of `weight` is admitted at `now_ms` and consume its tokens if allowed.
    pub fn try_acquire(&mut self, now_ms: u64, weight: u32) -> BudgetDecision {
        let now = self.refill_at(now_ms);
        if self.halted {
            return BudgetDecision::BlockedHalted {
                consecutive_rate_limits: self.consecutive_rate_limits,
            };
        }
        if now < self.cooldown_until_ms {
            return BudgetDecision::BlockedCooldown {
                remaining_ms: self.cooldown_until_ms - now,
            };
        }
        let cost_milli = i64::from(weight) * 1_000;
        if self.tokens_milli < cost_milli {
            let available = (self.tokens_milli.max(0) / 1_000).min(i64::from(self.capacity)) as u32;
            return BudgetDecision::BlockedHardCap {
                used_weight: self.capacity.saturating_sub(available),
                max_weight: self.capacity,
            };
        }
        self.tokens_milli = self.tokens_milli.saturating_sub(cost_milli);
        BudgetDecision::Allowed
    }

    /// Deduct post-flight per-item response weight (e.g., `floor(rows / 20)` or `floor(rows / 50)`),
    /// allowing the local mirror to briefly track negative server-side debt cleanly.
    pub fn consume_post_flight(&mut self, now_ms: u64, extra_weight: u32) {
        self.refill_at(now_ms);
        if extra_weight == 0 {
            return;
        }
        let min_milli = -(i64::from(self.capacity) * 1_000);
        let cost_milli = i64::from(extra_weight) * 1_000;
        self.tokens_milli = self.tokens_milli.saturating_sub(cost_milli).max(min_milli);
    }

    /// Record a 429 rate-limit response with optional precise `retry_after_ms`.
    pub fn record_rate_limit(&mut self, now_ms: u64, retry_after_ms: Option<u64>) -> bool {
        let now = self.refill_at(now_ms);
        self.consecutive_rate_limits = self.consecutive_rate_limits.saturating_add(1);
        let cooldown = retry_after_ms.unwrap_or(self.default_cooldown_ms).max(1);
        self.cooldown_until_ms = self.cooldown_until_ms.max(now.saturating_add(cooldown));
        if self.consecutive_rate_limits >= self.max_consecutive_rate_limits_before_halt {
            self.halted = true;
        }
        self.halted
    }

    pub fn record_success(&mut self) {
        if !self.halted {
            self.consecutive_rate_limits = 0;
        }
    }

    pub fn cooldown_remaining_ms(&mut self, now_ms: u64) -> u64 {
        let now = self.refill_at(now_ms);
        self.cooldown_until_ms.saturating_sub(now)
    }

    pub fn is_halted(&self) -> bool {
        self.halted
    }
}

/// Lighter Standard / Lighter-RH strict `60 req/min` sliding-window budget.
///
/// Enforces a `60 req/min` hard cap, a configurable soft entry cap (default `45/min`),
/// mandatory `>= 60s` cooldown on HTTP `429` or `405`, and sticky halt escalation while
/// strictly exempting `ReduceOnlyExit`, `EmergencyHedge`, and `Cancel`.
#[derive(Debug, Clone)]
pub struct LighterStandardBudget {
    window_ms: u64,
    hard_cap_per_min: u32,
    soft_entry_cap: u32,
    cooldown_ms_on_rate_limit: u64,
    max_consecutive_rate_limits_before_halt: u32,
    events: VecDeque<(u64, u32)>,
    window_weight: u32,
    last_now_ms: u64,
    cooldown_until_ms: u64,
    consecutive_rate_limits: u32,
    halted: bool,
}

impl Default for LighterStandardBudget {
    fn default() -> Self {
        Self::new(45, 60_000, 3).expect("valid default Lighter Standard budget")
    }
}

impl LighterStandardBudget {
    pub const HARD_CAP_PER_MIN: u32 = 60;
    pub const MIN_COOLDOWN_MS: u64 = 60_000;
    pub const WINDOW_MS: u64 = 60_000;

    pub fn new(
        soft_entry_cap: u32,
        cooldown_ms_on_rate_limit: u64,
        max_consecutive_rate_limits_before_halt: u32,
    ) -> Result<Self> {
        ensure!(
            (1..=Self::HARD_CAP_PER_MIN).contains(&soft_entry_cap),
            "lighter_standard.soft_entry_cap must be in 1..={}",
            Self::HARD_CAP_PER_MIN
        );
        ensure!(
            cooldown_ms_on_rate_limit >= Self::MIN_COOLDOWN_MS,
            "lighter_standard.cooldown_ms_on_rate_limit must be >= {}ms",
            Self::MIN_COOLDOWN_MS
        );
        ensure!(
            max_consecutive_rate_limits_before_halt > 0,
            "lighter_standard.max_consecutive_rate_limits_before_halt must be > 0"
        );
        Ok(Self {
            window_ms: Self::WINDOW_MS,
            hard_cap_per_min: Self::HARD_CAP_PER_MIN,
            soft_entry_cap,
            cooldown_ms_on_rate_limit,
            max_consecutive_rate_limits_before_halt,
            events: VecDeque::new(),
            window_weight: 0,
            last_now_ms: 0,
            cooldown_until_ms: 0,
            consecutive_rate_limits: 0,
            halted: false,
        })
    }

    fn clamp_and_prune(&mut self, now_ms: u64) -> u64 {
        let now = self.last_now_ms.max(now_ms);
        self.last_now_ms = now;
        while let Some(&(ts, w)) = self.events.front() {
            if ts.saturating_add(self.window_ms) <= now {
                self.events.pop_front();
                self.window_weight = self.window_weight.saturating_sub(w);
            } else {
                break;
            }
        }
        if self.events.is_empty() {
            self.window_weight = 0;
        }
        now
    }

    /// Admit or block an intent (`ReduceOnlyExit`, `EmergencyHedge`, and `Cancel` are ALWAYS allowed).
    pub fn admit(&mut self, now_ms: u64, class: OrderIntentClass, weight: u32) -> BudgetDecision {
        let now = self.clamp_and_prune(now_ms);
        if class.is_exempt() {
            return BudgetDecision::Allowed;
        }
        if self.halted {
            return BudgetDecision::BlockedHalted {
                consecutive_rate_limits: self.consecutive_rate_limits,
            };
        }
        if now < self.cooldown_until_ms {
            return BudgetDecision::BlockedCooldown {
                remaining_ms: self.cooldown_until_ms - now,
            };
        }
        let projected = self.window_weight.saturating_add(weight);
        if projected > self.hard_cap_per_min {
            return BudgetDecision::BlockedHardCap {
                used_weight: self.window_weight,
                max_weight: self.hard_cap_per_min,
            };
        }
        if projected > self.soft_entry_cap {
            return BudgetDecision::BlockedSoftCap {
                used_weight: self.window_weight,
                soft_limit: self.soft_entry_cap,
            };
        }
        BudgetDecision::Allowed
    }

    /// Check whether an urgent hedge verification or recovery read of `weight` stays within
    /// Lighter's hard `60 req/min` ceiling (bypassing the `45/min` soft entry cap while still
    /// honoring cooldowns, halts, and the `60/min` hard cliff).
    pub fn admit_within_hard_cap(&mut self, now_ms: u64, weight: u32) -> BudgetDecision {
        let now = self.clamp_and_prune(now_ms);
        if self.halted {
            return BudgetDecision::BlockedHalted {
                consecutive_rate_limits: self.consecutive_rate_limits,
            };
        }
        if now < self.cooldown_until_ms {
            return BudgetDecision::BlockedCooldown {
                remaining_ms: self.cooldown_until_ms - now,
            };
        }
        let projected = self.window_weight.saturating_add(weight);
        if projected > self.hard_cap_per_min {
            return BudgetDecision::BlockedHardCap {
                used_weight: self.window_weight,
                max_weight: self.hard_cap_per_min,
            };
        }
        BudgetDecision::Allowed
    }

    /// Record any Lighter REST/write request weight (orders, cancels, activeOrders, account/positions).
    pub fn record_dispatch(&mut self, now_ms: u64, weight: u32) {
        let now = self.clamp_and_prune(now_ms);
        if weight > 0 {
            self.events.push_back((now, weight));
            self.window_weight = self.window_weight.saturating_add(weight);
        }
    }

    /// Record an HTTP `429` or `405` rate limit (`>= 60s` cooldown enforced). Returns `true` if halted.
    pub fn record_rate_limit(&mut self, now_ms: u64, retry_after_ms: Option<u64>) -> bool {
        let now = self.clamp_and_prune(now_ms);
        self.consecutive_rate_limits = self.consecutive_rate_limits.saturating_add(1);
        let cooldown = retry_after_ms
            .unwrap_or(self.cooldown_ms_on_rate_limit)
            .max(self.cooldown_ms_on_rate_limit);
        self.cooldown_until_ms = self.cooldown_until_ms.max(now.saturating_add(cooldown));
        if self.consecutive_rate_limits >= self.max_consecutive_rate_limits_before_halt {
            self.halted = true;
        }
        self.halted
    }

    /// Record an HTTP response status (`429`/`405` triggers cooldown/escalation; `2xx` resets streak).
    pub fn record_http_status(
        &mut self,
        now_ms: u64,
        status: u16,
        retry_after_ms: Option<u64>,
    ) -> bool {
        if matches!(status, 405 | 429) {
            return self.record_rate_limit(now_ms, retry_after_ms);
        }
        if (200..300).contains(&status) {
            self.record_success();
        }
        self.halted
    }

    pub fn record_success(&mut self) {
        if !self.halted {
            self.consecutive_rate_limits = 0;
        }
    }

    pub fn used_weight(&mut self, now_ms: u64) -> u32 {
        self.clamp_and_prune(now_ms);
        self.window_weight
    }

    pub fn remaining_entry_headroom(&mut self, now_ms: u64) -> u32 {
        let now = self.clamp_and_prune(now_ms);
        if self.halted || now < self.cooldown_until_ms {
            return 0;
        }
        self.soft_entry_cap.saturating_sub(self.window_weight)
    }

    pub fn cooldown_remaining_ms(&mut self, now_ms: u64) -> u64 {
        let now = self.clamp_and_prune(now_ms);
        self.cooldown_until_ms.saturating_sub(now)
    }

    pub fn is_halted(&self) -> bool {
        self.halted
    }
}

/// Arcus lifetime pool baseline & `cancelAll` weight constants.
pub const ARCUS_ORDER_POOL_BASE_CAP: u64 = 20_000;
pub const ARCUS_CANCEL_POOL_BASE_CAP: u64 = 40_000;
pub const ARCUS_CANCEL_ALL_COST: u64 = 1_000;

/// Compute Arcus lifetime quota bonus points `floor(volume_usd / 0.10)`.
pub fn arcus_pool_bonus_points(lifetime_volume_usd: f64) -> u64 {
    if !lifetime_volume_usd.is_finite() || lifetime_volume_usd <= 0.0 {
        return 0;
    }
    let points = (lifetime_volume_usd / 0.10).floor();
    if points >= u64::MAX as f64 {
        u64::MAX
    } else {
        points as u64
    }
}

/// Cold-start pacer configuration for Arcus `OrderPool` headroom preservation.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ArcusColdStartPacerConfig {
    /// Minimum OrderPool points reserved for exits/unwind before blocking new entries.
    pub entry_reserve_floor: u64,
    /// Remaining OrderPool points below which quote throttling begins ramping up.
    pub pacer_start_remaining: u64,
    pub max_requote_threshold_multiplier: f64,
    pub max_min_quote_dwell_multiplier: f64,
}

impl Default for ArcusColdStartPacerConfig {
    fn default() -> Self {
        Self {
            entry_reserve_floor: 500,
            pacer_start_remaining: 10_000,
            max_requote_threshold_multiplier: 4.0,
            max_min_quote_dwell_multiplier: 5.0,
        }
    }
}

impl ArcusColdStartPacerConfig {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.pacer_start_remaining >= self.entry_reserve_floor,
            "arcus_pacer.pacer_start_remaining must be >= entry_reserve_floor"
        );
        ensure!(
            self.max_requote_threshold_multiplier.is_finite()
                && self.max_requote_threshold_multiplier >= 1.0,
            "arcus_pacer.max_requote_threshold_multiplier must be >= 1.0"
        );
        ensure!(
            self.max_min_quote_dwell_multiplier.is_finite()
                && self.max_min_quote_dwell_multiplier >= 1.0,
            "arcus_pacer.max_min_quote_dwell_multiplier must be >= 1.0"
        );
        Ok(())
    }
}

/// Dynamic cold-start pacer multipliers applied to quoting thresholds & dwell timers.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct ArcusPacerMultipliers {
    pub requote_threshold_multiplier: f64,
    pub min_quote_dwell_multiplier: f64,
}

/// Reconnect/recovery cancellation strategy chosen to protect Arcus `CancelPool` (`cancelAll = 1,000`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum ArcusCancelStrategy {
    PerOrder,
    CancelAll,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct ArcusPoolState {
    pub used: u64,
    pub cap: u64,
    pub next_available_ms: u64,
}

impl ArcusPoolState {
    pub fn remaining(&self) -> u64 {
        self.cap.saturating_sub(self.used)
    }
}

/// Arcus three-pool rate-limit governor (`OrderPool`, `CancelPool`, `IpReadBucketGuard`).
#[derive(Debug, Clone)]
pub struct ArcusThreePoolBudget {
    account_index: u32,
    order_pool: ArcusPoolState,
    cancel_pool: ArcusPoolState,
    pub ip_read: IpReadBucketGuard,
    pacer: ArcusColdStartPacerConfig,
    cooldown_until_ms: u64,
    default_write_cooldown_ms: u64,
    consecutive_rate_limits: u32,
    max_consecutive_rate_limits_before_halt: u32,
    halted: bool,
}

impl ArcusThreePoolBudget {
    pub fn new(
        account_index: u32,
        lifetime_volume_usd: f64,
        pacer: ArcusColdStartPacerConfig,
    ) -> Result<Self> {
        pacer.validate()?;
        let bonus = arcus_pool_bonus_points(lifetime_volume_usd);
        Ok(Self {
            account_index,
            order_pool: ArcusPoolState {
                used: 0,
                cap: ARCUS_ORDER_POOL_BASE_CAP.saturating_add(bonus),
                next_available_ms: 0,
            },
            cancel_pool: ArcusPoolState {
                used: 0,
                cap: ARCUS_CANCEL_POOL_BASE_CAP.saturating_add(bonus),
                next_available_ms: 0,
            },
            ip_read: IpReadBucketGuard::default(),
            pacer,
            cooldown_until_ms: 0,
            default_write_cooldown_ms: 10_000,
            consecutive_rate_limits: 0,
            max_consecutive_rate_limits_before_halt: 5,
            halted: false,
        })
    }

    pub fn account_index(&self) -> u32 {
        self.account_index
    }

    pub fn order_pool(&self) -> ArcusPoolState {
        self.order_pool
    }

    pub fn cancel_pool(&self) -> ArcusPoolState {
        self.cancel_pool
    }

    /// Admit an order write (`placeOrder` or `modifyOrder`) or exempt risk-reducing action.
    pub fn admit_order_write(&self, now_ms: u64, class: OrderIntentClass) -> BudgetDecision {
        if class.is_exempt() {
            return BudgetDecision::Allowed;
        }
        if self.halted {
            return BudgetDecision::BlockedHalted {
                consecutive_rate_limits: self.consecutive_rate_limits,
            };
        }
        if now_ms < self.cooldown_until_ms {
            return BudgetDecision::BlockedCooldown {
                remaining_ms: self.cooldown_until_ms - now_ms,
            };
        }
        if now_ms < self.order_pool.next_available_ms {
            return BudgetDecision::BlockedCooldown {
                remaining_ms: self.order_pool.next_available_ms - now_ms,
            };
        }
        let remaining = self.order_pool.remaining();
        if remaining == 0 {
            return BudgetDecision::BlockedHardCap {
                used_weight: self.order_pool.used.min(u64::from(u32::MAX)) as u32,
                max_weight: self.order_pool.cap.min(u64::from(u32::MAX)) as u32,
            };
        }
        if remaining <= self.pacer.entry_reserve_floor {
            let soft_limit = self
                .order_pool
                .cap
                .saturating_sub(self.pacer.entry_reserve_floor)
                .min(u64::from(u32::MAX)) as u32;
            return BudgetDecision::BlockedSoftCap {
                used_weight: self.order_pool.used.min(u64::from(u32::MAX)) as u32,
                soft_limit,
            };
        }
        BudgetDecision::Allowed
    }

    /// Record one `placeOrder` or `modifyOrder` write (`1` point from `OrderPool`).
    pub fn record_order_write(&mut self) {
        self.order_pool.used = self.order_pool.used.saturating_add(1);
    }

    /// Record one per-order cancel (`cancelOrder`, `1` point from `CancelPool`).
    pub fn record_cancel_order(&mut self) {
        self.cancel_pool.used = self.cancel_pool.used.saturating_add(1);
    }

    /// Record one DMS `scheduleCancel` request (`1` point from `CancelPool`).
    pub fn record_schedule_cancel(&mut self) {
        self.cancel_pool.used = self.cancel_pool.used.saturating_add(1);
    }

    /// Record one `cancelAllOrders` (`1,000` points from `CancelPool`).
    pub fn record_cancel_all(&mut self) {
        self.cancel_pool.used = self.cancel_pool.used.saturating_add(ARCUS_CANCEL_ALL_COST);
    }

    /// Targeted cancel helper: `<= 2` open orders -> `PerOrder`, else `CancelAll`.
    pub const fn choose_cancel_strategy(open_order_count: usize) -> ArcusCancelStrategy {
        if open_order_count <= 2 {
            ArcusCancelStrategy::PerOrder
        } else {
            ArcusCancelStrategy::CancelAll
        }
    }

    /// Cold-start pacer multipliers scaling `requote_threshold` and `min_quote_dwell`
    /// smoothly as `OrderPool` remaining drops toward `entry_reserve_floor`.
    pub fn pacer_multipliers(&self) -> ArcusPacerMultipliers {
        let remaining = self.order_pool.remaining();
        if remaining >= self.pacer.pacer_start_remaining
            || self.pacer.pacer_start_remaining <= self.pacer.entry_reserve_floor
        {
            return ArcusPacerMultipliers {
                requote_threshold_multiplier: 1.0,
                min_quote_dwell_multiplier: 1.0,
            };
        }
        let span = (self.pacer.pacer_start_remaining - self.pacer.entry_reserve_floor) as f64;
        let clamped_rem = remaining.max(self.pacer.entry_reserve_floor);
        let pressure =
            ((self.pacer.pacer_start_remaining - clamped_rem) as f64 / span).clamp(0.0, 1.0);
        ArcusPacerMultipliers {
            requote_threshold_multiplier: 1.0
                + pressure * (self.pacer.max_requote_threshold_multiplier - 1.0),
            min_quote_dwell_multiplier: 1.0
                + pressure * (self.pacer.max_min_quote_dwell_multiplier - 1.0),
        }
    }

    /// Admit an authenticated/public read against the Arcus IP read bucket.
    pub fn admit_read(&mut self, now_ms: u64, weight: u32) -> BudgetDecision {
        self.ip_read.try_acquire(now_ms, weight)
    }

    /// Synchronize `OrderPool` and `CancelPool` from an Arcus `/v1/rateLimit` snapshot.
    ///
    /// Asserts `resp.account_index == expected_account_index` (and matches this budget's
    /// configured `account_index`) to guard against Arcus silent fallback to `accountIndex=0`.
    pub fn sync_rate_limit_snapshot(
        &mut self,
        expected_account_index: u32,
        resp: &crate::exchanges::arcus::RateLimitSnapshot,
    ) -> Result<()> {
        ensure!(
            expected_account_index == self.account_index,
            "Arcus budget accountIndex mismatch: expected {expected_account_index}, budget={}",
            self.account_index
        );
        ensure!(
            resp.account_index == expected_account_index,
            "Arcus /v1/rateLimit accountIndex mismatch: expected {expected_account_index}, got {}",
            resp.account_index
        );
        self.order_pool = ArcusPoolState {
            used: resp.order.used,
            cap: resp.order.cap,
            next_available_ms: resp.order.next_available_ms.unwrap_or(0),
        };
        self.cancel_pool = ArcusPoolState {
            used: resp.cancel.used,
            cap: resp.cancel.cap,
            next_available_ms: resp.cancel.next_available_ms.unwrap_or(0),
        };
        Ok(())
    }

    /// Record a write-side 429 rate-limit (`reason` / `retryAfterMs`).
    pub fn record_write_rate_limit(&mut self, now_ms: u64, retry_after_ms: Option<u64>) -> bool {
        self.consecutive_rate_limits = self.consecutive_rate_limits.saturating_add(1);
        let cooldown = retry_after_ms
            .unwrap_or(self.default_write_cooldown_ms)
            .max(1);
        self.cooldown_until_ms = self.cooldown_until_ms.max(now_ms.saturating_add(cooldown));
        if self.consecutive_rate_limits >= self.max_consecutive_rate_limits_before_halt {
            self.halted = true;
        }
        self.halted
    }

    pub fn record_write_success(&mut self) {
        if !self.halted {
            self.consecutive_rate_limits = 0;
        }
    }

    pub fn is_halted(&self) -> bool {
        self.halted
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_validation_rejects_zero_and_out_of_range_bounds() {
        let valid = OrderBudgetConfig::default();
        assert!(valid.validate().is_ok());
        assert_eq!(valid.entry_soft_limit(), 48);

        let mut cfg = valid;
        cfg.window_ms = 0;
        assert!(cfg.validate().is_err());

        cfg = valid;
        cfg.max_weight_per_window = 0;
        assert!(cfg.validate().is_err());

        cfg = valid;
        cfg.entry_soft_cap_pct = 0;
        assert!(cfg.validate().is_err());

        cfg = valid;
        cfg.entry_soft_cap_pct = 101;
        assert!(cfg.validate().is_err());

        cfg = valid;
        cfg.cooldown_ms_on_rate_limit = 0;
        assert!(cfg.validate().is_err());

        cfg = valid;
        cfg.max_consecutive_rate_limits_before_halt = 0;
        assert!(cfg.validate().is_err());

        // Small max_weight floors soft limit at 1.
        cfg = valid;
        cfg.max_weight_per_window = 5;
        cfg.entry_soft_cap_pct = 10;
        assert!(cfg.validate().is_ok());
        assert_eq!(cfg.entry_soft_limit(), 1);
        assert!(
            VenueOrderBudget::new(OrderBudgetConfig {
                window_ms: 0,
                ..valid
            })
            .is_err()
        );
    }

    #[test]
    fn decision_helpers_reflect_allowed_and_halted_variants() {
        assert!(BudgetDecision::Allowed.is_allowed());
        assert!(!BudgetDecision::Allowed.is_halted());

        let soft = BudgetDecision::BlockedSoftCap {
            used_weight: 8,
            soft_limit: 8,
        };
        assert!(!soft.is_allowed());
        assert!(!soft.is_halted());

        let hard = BudgetDecision::BlockedHardCap {
            used_weight: 10,
            max_weight: 10,
        };
        assert!(!hard.is_allowed());
        assert!(!hard.is_halted());

        let cd = BudgetDecision::BlockedCooldown { remaining_ms: 500 };
        assert!(!cd.is_allowed());
        assert!(!cd.is_halted());

        let halt = BudgetDecision::BlockedHalted {
            consecutive_rate_limits: 5,
        };
        assert!(!halt.is_allowed());
        assert!(halt.is_halted());
    }

    #[test]
    fn soft_cap_and_hard_cap_block_entries_while_exempting_risk_reducing_classes() {
        let cfg = OrderBudgetConfig {
            window_ms: 10_000,
            max_weight_per_window: 10,
            entry_soft_cap_pct: 80, // soft limit = 8
            cooldown_ms_on_rate_limit: 5_000,
            max_consecutive_rate_limits_before_halt: 5,
        };
        let mut budget = VenueOrderBudget::new(cfg).unwrap();

        for i in 0..8 {
            assert_eq!(
                budget.admit(1_000 + i * 100, OrderIntentClass::RiskIncreasingEntry, 1),
                BudgetDecision::Allowed
            );
            budget.record_dispatch(1_000 + i * 100, 1);
        }
        assert_eq!(budget.used_weight(1_800), 8);

        // 9th unit exceeds soft cap (8) -> entry blocked with BlockedSoftCap.
        assert_eq!(
            budget.admit(1_800, OrderIntentClass::RiskIncreasingEntry, 1),
            BudgetDecision::BlockedSoftCap {
                used_weight: 8,
                soft_limit: 8,
            }
        );

        // Risk-reducing classes remain strictly allowed and can consume through hard cap.
        for class in [
            OrderIntentClass::ReduceOnlyExit,
            OrderIntentClass::EmergencyHedge,
            OrderIntentClass::Cancel,
        ] {
            assert_eq!(budget.admit(1_800, class, 1), BudgetDecision::Allowed);
        }
        budget.record_dispatch(1_800, 2); // weight now at 10 (hard cap)
        budget.record_dispatch(1_850, 1); // weight now at 11 (> hard cap)
        assert_eq!(budget.used_weight(1_850), 11);

        // Entry now hits BlockedHardCap while exempt classes remain Allowed.
        assert_eq!(
            budget.admit(1_900, OrderIntentClass::RiskIncreasingEntry, 1),
            BudgetDecision::BlockedHardCap {
                used_weight: 11,
                max_weight: 10,
            }
        );
        for class in [
            OrderIntentClass::ReduceOnlyExit,
            OrderIntentClass::EmergencyHedge,
            OrderIntentClass::Cancel,
        ] {
            assert_eq!(budget.admit(1_900, class, 5), BudgetDecision::Allowed);
        }
    }

    #[test]
    fn sliding_window_recovers_after_window_ms_and_clamps_backward_clocks() {
        let cfg = OrderBudgetConfig {
            window_ms: 1_000,
            max_weight_per_window: 10,
            entry_soft_cap_pct: 50, // soft limit = 5
            cooldown_ms_on_rate_limit: 2_000,
            max_consecutive_rate_limits_before_halt: 3,
        };
        let mut budget = VenueOrderBudget::new(cfg).unwrap();

        budget.record_dispatch(10_000, 3);
        budget.record_dispatch(10_500, 2);
        budget.record_dispatch(10_600, 0); // zero weight ignored
        assert_eq!(budget.used_weight(10_600), 5);
        assert_eq!(
            budget.admit(10_600, OrderIntentClass::RiskIncreasingEntry, 1),
            BudgetDecision::BlockedSoftCap {
                used_weight: 5,
                soft_limit: 5,
            }
        );

        // Just before first event expires (10_999 < 10_000 + 1_000): still blocked.
        assert_eq!(budget.used_weight(10_999), 5);
        assert!(
            !budget
                .admit(10_999, OrderIntentClass::RiskIncreasingEntry, 1)
                .is_allowed()
        );

        // At 11_000: first event (ts=10_000, w=3) expires; remaining weight is 2.
        assert_eq!(budget.used_weight(11_000), 2);
        assert_eq!(
            budget.admit(11_000, OrderIntentClass::RiskIncreasingEntry, 3),
            BudgetDecision::Allowed
        );

        // Out-of-order earlier timestamp clamps to 11_000 and does not resurrect expired weight.
        assert_eq!(budget.used_weight(10_100), 2);

        // At 11_500: second event (ts=10_500, w=2) expires; window is completely clear.
        assert_eq!(budget.used_weight(11_500), 0);
    }

    #[test]
    fn rate_limit_cooldown_success_reset_and_sticky_halt_escalation() {
        let cfg = OrderBudgetConfig {
            window_ms: 60_000,
            max_weight_per_window: 60,
            entry_soft_cap_pct: 80,
            cooldown_ms_on_rate_limit: 15_000,
            max_consecutive_rate_limits_before_halt: 5,
        };
        let mut budget = VenueOrderBudget::new(cfg).unwrap();

        // 4 rate limits: cooldown active, not yet halted.
        for i in 0..4 {
            let t = 1_000 + i * 1_000;
            assert!(!budget.record_rate_limit(t));
            assert!(!budget.is_halted());
        }
        // Cooldown until 4_000 + 15_000 = 19_000.
        assert_eq!(budget.cooldown_remaining_ms(10_000), 9_000);
        assert_eq!(
            budget.admit(10_000, OrderIntentClass::RiskIncreasingEntry, 1),
            BudgetDecision::BlockedCooldown {
                remaining_ms: 9_000
            }
        );
        // Exempt intents remain allowed during cooldown.
        for class in [
            OrderIntentClass::ReduceOnlyExit,
            OrderIntentClass::EmergencyHedge,
            OrderIntentClass::Cancel,
        ] {
            assert_eq!(budget.admit(10_000, class, 1), BudgetDecision::Allowed);
        }

        // Cooldown expires at 19_000; record_success resets consecutive streak.
        assert_eq!(budget.cooldown_remaining_ms(19_000), 0);
        assert_eq!(
            budget.admit(19_000, OrderIntentClass::RiskIncreasingEntry, 1),
            BudgetDecision::Allowed
        );
        budget.record_success();

        // Another 4 rate limits do not halt because streak was reset; 5th halts.
        for i in 0..4 {
            assert!(!budget.record_rate_limit(20_000 + i * 100));
        }
        assert!(budget.record_rate_limit(20_500));
        assert!(budget.is_halted());

        // record_success does NOT clear sticky halt.
        budget.record_success();
        assert!(budget.is_halted());
        assert_eq!(
            budget.admit(100_000, OrderIntentClass::RiskIncreasingEntry, 1),
            BudgetDecision::BlockedHalted {
                consecutive_rate_limits: 5,
            }
        );
        assert!(
            budget
                .admit(100_000, OrderIntentClass::RiskIncreasingEntry, 1)
                .is_halted()
        );

        // Exempt risk-reducing intents remain strictly allowed even when halted.
        for class in [
            OrderIntentClass::ReduceOnlyExit,
            OrderIntentClass::EmergencyHedge,
            OrderIntentClass::Cancel,
        ] {
            assert_eq!(budget.admit(100_000, class, 1), BudgetDecision::Allowed);
        }
    }

    #[test]
    fn looks_like_rate_limit_error_matches_case_insensitively() {
        for msg in [
            "HTTP 429 Too Many Requests",
            "Arcus rejected /v1/scheduleCancel with HTTP 429: cancel schedule rejected",
            "Rate Limit exceeded on exchange endpoint",
            "ERR_RATE_LIMIT: slow down",
            "too many requests from IP",
            "API request Throttled by gateway",
        ] {
            assert!(looks_like_rate_limit_error(msg), "expected match for {msg}");
        }
        for msg in [
            "HTTP 503 Service Unavailable",
            "insufficient margin",
            "timeout waiting for gateway",
            "42",
            "utf8 café \u{1f600}",
        ] {
            assert!(
                !looks_like_rate_limit_error(msg),
                "unexpected match for {msg}"
            );
        }
    }

    #[test]
    fn batch_single_unit_vs_per_transaction_accounts_weight_and_exempts_risk_reducing() {
        let cfg = OrderBudgetConfig {
            window_ms: 10_000,
            max_weight_per_window: 10,
            entry_soft_cap_pct: 80, // soft_limit = 8
            cooldown_ms_on_rate_limit: 5_000,
            max_consecutive_rate_limits_before_halt: 5,
        };

        // SingleUnit mode: 4 entries in one batch consume 1 unit total.
        let mut single = VenueOrderBudget::new(cfg).unwrap();
        assert_eq!(single.batch_mode(), BatchQuotaMode::SingleUnit);
        assert_eq!(single.remaining_entry_headroom(1_000), 8);
        assert!((single.utilization_pct(1_000) - 0.0).abs() < 1e-12);

        let batch = [
            OrderIntentClass::RiskIncreasingEntry,
            OrderIntentClass::RiskIncreasingEntry,
            OrderIntentClass::Cancel,
            OrderIntentClass::ReduceOnlyExit,
        ];
        let dec = single.admit_batch(1_000, &batch);
        assert_eq!(dec.mode, BatchQuotaMode::SingleUnit);
        assert!(dec.all_allowed());
        assert_eq!(dec.admitted_count, 4);
        assert_eq!(dec.exempt_admitted, 2);
        assert_eq!(dec.entry_admitted, 2);
        assert_eq!(dec.entry_blocked, 0);
        assert_eq!(dec.admitted_weight, 1);
        single.record_batch_dispatch(1_000, &dec);
        assert_eq!(single.used_weight(1_000), 1);
        assert_eq!(single.remaining_entry_headroom(1_000), 7);
        assert!((single.utilization_pct(1_000) - 10.0).abs() < 1e-12);

        // PerTransaction (Lighter SendTxBatch) mode: 1 weight unit per tx.
        let mut per_tx =
            VenueOrderBudget::with_batch_mode(cfg, BatchQuotaMode::PerTransaction).unwrap();
        assert_eq!(per_tx.batch_mode(), BatchQuotaMode::PerTransaction);

        // Seed 5 units -> soft headroom = 3.
        per_tx.record_dispatch(1_000, 5);
        assert_eq!(per_tx.remaining_entry_headroom(1_000), 3);
        assert!((per_tx.utilization_pct(1_000) - 50.0).abs() < 1e-12);

        // Mixed batch with entries BEFORE exempt items:
        // Exempt items (ReduceOnlyExit + Cancel = 2 units) reserve first -> 5 + 2 = 7 used,
        // leaving exactly 1 entry slot before soft_limit=8.
        // Thus entry[0] is Allowed (7->8), entry[1] is BlockedSoftCap, and BOTH exempt items
        // remain strictly Allowed (never starved by earlier entries!).
        let mixed = [
            OrderIntentClass::RiskIncreasingEntry,
            OrderIntentClass::RiskIncreasingEntry,
            OrderIntentClass::ReduceOnlyExit,
            OrderIntentClass::Cancel,
            OrderIntentClass::EmergencyHedge,
        ];
        // Wait: 3 exempt items -> 5 + 3 = 8 == soft_limit -> 0 entries allowed, all 3 exempt allowed!
        let dec_3_exempt = per_tx.admit_batch(1_100, &mixed);
        assert_eq!(dec_3_exempt.exempt_admitted, 3);
        assert_eq!(dec_3_exempt.entry_admitted, 0);
        assert_eq!(dec_3_exempt.entry_blocked, 2);
        assert_eq!(dec_3_exempt.admitted_weight, 3);
        assert!(!dec_3_exempt.is_allowed(0));
        assert!(!dec_3_exempt.is_allowed(1));
        assert!(dec_3_exempt.is_allowed(2));
        assert!(dec_3_exempt.is_allowed(3));
        assert!(dec_3_exempt.is_allowed(4));

        // Now with 1 exempt item (Cancel): 5 + 1 = 6 -> 2 entries fit (6->7->8), 3rd blocked!
        let partial_batch = [
            OrderIntentClass::RiskIncreasingEntry,
            OrderIntentClass::RiskIncreasingEntry,
            OrderIntentClass::RiskIncreasingEntry,
            OrderIntentClass::Cancel,
        ];
        let dec_partial = per_tx.admit_batch(1_200, &partial_batch);
        assert_eq!(dec_partial.exempt_admitted, 1);
        assert_eq!(dec_partial.entry_admitted, 2);
        assert_eq!(dec_partial.entry_blocked, 1);
        assert_eq!(dec_partial.admitted_weight, 3);
        assert!(dec_partial.is_allowed(0));
        assert!(dec_partial.is_allowed(1));
        assert!(!dec_partial.is_allowed(2));
        assert!(dec_partial.is_allowed(3));
        per_tx.record_batch_dispatch(1_200, &dec_partial);
        assert_eq!(per_tx.used_weight(1_200), 8);
        assert_eq!(per_tx.remaining_entry_headroom(1_200), 0);
        assert!((per_tx.utilization_pct(1_200) - 80.0).abs() < 1e-12);
    }

    #[test]
    fn batch_cooldown_and_halt_block_entries_while_admitting_all_exempt_items() {
        let cfg = OrderBudgetConfig {
            window_ms: 10_000,
            max_weight_per_window: 10,
            entry_soft_cap_pct: 80,
            cooldown_ms_on_rate_limit: 5_000,
            max_consecutive_rate_limits_before_halt: 2,
        };
        let mut budget =
            VenueOrderBudget::with_batch_mode(cfg, BatchQuotaMode::PerTransaction).unwrap();
        let batch = [
            OrderIntentClass::RiskIncreasingEntry,
            OrderIntentClass::ReduceOnlyExit,
            OrderIntentClass::EmergencyHedge,
            OrderIntentClass::Cancel,
        ];

        // 1st rate limit -> cooldown active -> headroom == 0, entries blocked, exempt items admitted.
        assert!(!budget.record_rate_limit(1_000));
        assert_eq!(budget.remaining_entry_headroom(1_500), 0);
        let cd = budget.admit_batch(1_500, &batch);
        assert_eq!(cd.entry_admitted, 0);
        assert_eq!(cd.entry_blocked, 1);
        assert_eq!(cd.exempt_admitted, 3);
        assert_eq!(cd.admitted_weight, 3);
        assert!(matches!(
            cd.item_decisions[0],
            BudgetDecision::BlockedCooldown {
                remaining_ms: 4_500
            }
        ));
        assert!(cd.is_allowed(1) && cd.is_allowed(2) && cd.is_allowed(3));

        // 2nd rate limit -> halted -> headroom == 0, entries blocked, exempt items admitted even past hard cap.
        assert!(budget.record_rate_limit(2_000));
        budget.record_dispatch(2_000, 12); // 120% utilization
        assert!((budget.utilization_pct(2_000) - 120.0).abs() < 1e-12);
        assert_eq!(budget.remaining_entry_headroom(2_000), 0);
        let halted = budget.admit_batch(2_000, &batch);
        assert_eq!(halted.entry_admitted, 0);
        assert_eq!(halted.entry_blocked, 1);
        assert_eq!(halted.exempt_admitted, 3);
        assert_eq!(halted.admitted_weight, 3);
        assert!(halted.item_decisions[0].is_halted());
        assert!(halted.is_allowed(1) && halted.is_allowed(2) && halted.is_allowed(3));

        // Empty batch returns zero admitted weight.
        let empty = budget.admit_batch(2_000, &[]);
        assert_eq!(empty.admitted_count, 0);
        assert_eq!(empty.admitted_weight, 0);
        assert!(empty.all_allowed());
        assert!(!empty.any_allowed());
    }

    #[test]
    fn ip_read_bucket_refills_handles_cooldown_and_escalates_halt() {
        let mut guard = IpReadBucketGuard::default();
        assert_eq!(guard.available_tokens(1_000), 1_500);
        assert_eq!(guard.try_acquire(1_000, 1_450), BudgetDecision::Allowed);
        assert_eq!(guard.available_tokens(1_000), 50);

        // Weight 100 exceeds remaining 50 -> BlockedHardCap.
        assert!(matches!(
            guard.try_acquire(1_000, 100),
            BudgetDecision::BlockedHardCap { .. }
        ));

        // After 2 seconds at 25/s -> +50 tokens = 100 available.
        assert_eq!(guard.available_tokens(3_000), 100);
        assert_eq!(guard.try_acquire(3_000, 100), BudgetDecision::Allowed);
        assert_eq!(guard.available_tokens(3_000), 0);

        // Rate limit with precise retry_after_ms=2_500 arms cooldown; 5th halts.
        assert!(!guard.record_rate_limit(4_000, Some(2_500)));
        assert_eq!(
            guard.try_acquire(5_000, 1),
            BudgetDecision::BlockedCooldown {
                remaining_ms: 1_500
            }
        );
        guard.record_success();
        for i in 0..4 {
            assert!(!guard.record_rate_limit(10_000 + i * 100, Some(500)));
        }
        assert!(guard.record_rate_limit(10_500, Some(500)));
        assert!(guard.is_halted());
        assert!(guard.try_acquire(99_000, 1).is_halted());
    }

    #[test]
    fn lighter_standard_budget_enforces_60_rpm_and_60s_cooldown_on_429_405() {
        let mut rh = LighterStandardBudget::default();
        for i in 0..45 {
            assert_eq!(
                rh.admit(1_000 + i * 10, OrderIntentClass::RiskIncreasingEntry, 1),
                BudgetDecision::Allowed
            );
            rh.record_dispatch(1_000 + i * 10, 1);
        }
        // 46th entry blocked at soft cap 45/min while exits/hedges/cancels remain allowed.
        assert_eq!(
            rh.admit(2_000, OrderIntentClass::RiskIncreasingEntry, 1),
            BudgetDecision::BlockedSoftCap {
                used_weight: 45,
                soft_limit: 45,
            }
        );
        for class in [
            OrderIntentClass::ReduceOnlyExit,
            OrderIntentClass::EmergencyHedge,
            OrderIntentClass::Cancel,
        ] {
            assert_eq!(rh.admit(2_000, class, 1), BudgetDecision::Allowed);
        }

        // HTTP 405 forces >= 60s cooldown; HTTP 429 escalates to sticky halt on 3rd breach.
        assert!(!rh.record_http_status(3_000, 405, Some(1_000)));
        assert_eq!(rh.cooldown_remaining_ms(4_000), 59_000);
        assert_eq!(
            rh.admit(4_000, OrderIntentClass::RiskIncreasingEntry, 1),
            BudgetDecision::BlockedCooldown {
                remaining_ms: 59_000
            }
        );
        assert!(!rh.record_http_status(5_000, 429, None));
        assert!(rh.record_http_status(6_000, 429, None));
        assert!(rh.is_halted());
        assert_eq!(
            rh.admit(200_000, OrderIntentClass::EmergencyHedge, 1),
            BudgetDecision::Allowed
        );
    }

    #[test]
    fn arcus_three_pool_budget_tracks_pools_pacer_snapshot_and_cancel_strategy() {
        let pacer = ArcusColdStartPacerConfig::default();
        let mut arc = ArcusThreePoolBudget::new(2, 100.0, pacer).unwrap();
        // Bonus = floor(100 / 0.10) = 1_000 -> Order=21_000, Cancel=41_000.
        assert_eq!(arc.order_pool().cap, 21_000);
        assert_eq!(arc.cancel_pool().cap, 41_000);
        assert_eq!(arc.pacer_multipliers().requote_threshold_multiplier, 1.0);

        arc.record_order_write();
        assert_eq!(arc.order_pool().used, 1);
        arc.record_cancel_order();
        arc.record_schedule_cancel();
        assert_eq!(arc.cancel_pool().used, 2);
        arc.record_cancel_all();
        assert_eq!(arc.cancel_pool().used, 1_002);

        // Targeted cancel helper: <= 2 -> PerOrder, else CancelAll.
        assert_eq!(
            ArcusThreePoolBudget::choose_cancel_strategy(0),
            ArcusCancelStrategy::PerOrder
        );
        assert_eq!(
            ArcusThreePoolBudget::choose_cancel_strategy(2),
            ArcusCancelStrategy::PerOrder
        );
        assert_eq!(
            ArcusThreePoolBudget::choose_cancel_strategy(3),
            ArcusCancelStrategy::CancelAll
        );

        // Snapshot sync validates accountIndex == expected.
        let bad_snap = crate::exchanges::arcus::RateLimitSnapshot {
            address: "0x11111111111111111111111111111111111111ab".into(),
            account_index: 0,
            order: crate::exchanges::arcus::RateLimitPool {
                used: 0,
                cap: 20_000,
                next_available_ms: None,
            },
            cancel: crate::exchanges::arcus::RateLimitPool {
                used: 0,
                cap: 40_000,
                next_available_ms: None,
            },
        };
        assert!(arc.sync_rate_limit_snapshot(2, &bad_snap).is_err());

        // Low remaining OrderPool ramps pacer multipliers and blocks entries at entry_reserve_floor.
        let low_snap = crate::exchanges::arcus::RateLimitSnapshot {
            address: "0x11111111111111111111111111111111111111ab".into(),
            account_index: 2,
            order: crate::exchanges::arcus::RateLimitPool {
                used: 19_500,
                cap: 20_000,
                next_available_ms: None,
            },
            cancel: crate::exchanges::arcus::RateLimitPool {
                used: 100,
                cap: 40_000,
                next_available_ms: None,
            },
        };
        arc.sync_rate_limit_snapshot(2, &low_snap).unwrap();
        let mults = arc.pacer_multipliers();
        assert!(mults.requote_threshold_multiplier > 3.5);
        assert!(mults.min_quote_dwell_multiplier > 4.5);
        assert!(matches!(
            arc.admit_order_write(1_000, OrderIntentClass::RiskIncreasingEntry),
            BudgetDecision::BlockedSoftCap { .. }
        ));
        assert_eq!(
            arc.admit_order_write(1_000, OrderIntentClass::ReduceOnlyExit),
            BudgetDecision::Allowed
        );
    }

    #[test]
    fn arcus_post_flight_weight_and_lighter_hard_cap_admit_work() {
        assert_eq!(arcus_fills_post_flight_weight(19), 0);
        assert_eq!(arcus_fills_post_flight_weight(20), 1);
        assert_eq!(arcus_fills_post_flight_weight(50), 2);
        assert_eq!(arcus_open_orders_post_flight_weight(49), 0);
        assert_eq!(arcus_open_orders_post_flight_weight(50), 1);
        assert_eq!(arcus_open_orders_post_flight_weight(100), 2);
        // Arcus rate-limits doc: a full 1,000-row page of a /20 list costs 20 + 50 = 70.
        assert_eq!(arcus_orders_post_flight_weight(1_000), 50);
        assert_eq!(
            ARCUS_IP_WEIGHT_FILLS_BASE + arcus_fills_post_flight_weight(ARCUS_LIST_PAGE_MAX_ROWS),
            70
        );
        assert_eq!(ARCUS_IP_WEIGHT_OPEN_ORDERS_MAX, 40);
        assert_eq!(ARCUS_IP_WEIGHT_ORDERS_MAX, 70);

        let mut bucket = IpReadBucketGuard::new(30, 10, 10_000, 3).unwrap();
        assert_eq!(
            bucket.try_acquire(1_000, ARCUS_IP_WEIGHT_FILLS_BASE),
            BudgetDecision::Allowed
        );
        assert_eq!(bucket.available_tokens(1_000), 10);
        // Post-flight deduction can briefly drive bucket negative, blocking reads until refilled.
        bucket.consume_post_flight(1_000, 15);
        assert_eq!(bucket.available_tokens(1_000), 0);
        assert!(matches!(
            bucket.try_acquire(1_000, 1),
            BudgetDecision::BlockedHardCap { .. }
        ));
        // At 10/s refill, +1s restores from -5 to +5 tokens.
        assert_eq!(bucket.available_tokens(2_000), 5);
        // 25 more tokens at 10/s take 2.5 s; a weight above capacity never fits.
        assert_eq!(bucket.ms_until_acquirable(2_000, 30), Some(2_500));
        assert_eq!(bucket.ms_until_acquirable(2_000, 5), Some(0));
        assert_eq!(bucket.ms_until_acquirable(2_000, 31), None);
        assert!(bucket.try_acquire(4_500, 30).is_allowed());
        // A cooldown longer than the refill wait dominates.
        bucket.record_rate_limit(4_500, Some(7_000));
        assert_eq!(bucket.ms_until_acquirable(4_500, 10), Some(7_000));

        let mut rh = LighterStandardBudget::new(45, 60_000, 2).unwrap();
        rh.record_dispatch(1_000, 45);
        assert!(matches!(
            rh.admit(1_000, OrderIntentClass::RiskIncreasingEntry, 1),
            BudgetDecision::BlockedSoftCap { .. }
        ));
        // Hard-cap admit still permits recovery/verification polls up to 60/min, but blocks 61st.
        assert_eq!(rh.admit_within_hard_cap(1_000, 15), BudgetDecision::Allowed);
        rh.record_dispatch(1_000, 15);
        assert!(matches!(
            rh.admit_within_hard_cap(1_000, 1),
            BudgetDecision::BlockedHardCap {
                used_weight: 60,
                max_weight: 60
            }
        ));
        // Cooldown and halt also block `admit_within_hard_cap`.
        assert!(!rh.record_rate_limit(2_000, None));
        assert!(matches!(
            rh.admit_within_hard_cap(61_000, 1),
            BudgetDecision::BlockedCooldown { .. }
        ));
        assert!(rh.record_rate_limit(61_500, None));
        assert!(matches!(
            rh.admit_within_hard_cap(200_000, 1),
            BudgetDecision::BlockedHalted { .. }
        ));
    }
}
