//! Strictly causal online Top-K opportunity-score opening quota scheduler for Track 03.
//!
//! Under a shared L1 venue order-rate budget (e.g., 40 tx/min `PerTransaction`), quoting all
//! symbols simultaneously splits write headroom and amplifies `owed_exempt_tx` cancel reserves.
//! This scheduler dynamically concentrates NEW risk-increasing opening entries onto the top `K`
//! fresh, eligible arms ranked by a scale-invariant, tick-rate-invariant online score:
//!
//!   `score_i = max(0, ewma_spread_bps_i - 2 * maker_fee_bps_i) / max(vol_floor_bps, sigma_1s_bps_i)`
//!
//! where `sigma_1s_bps_i` is the square root of the continuous-time exponentially weighted
//! realized variance per second (`V_t = decay(dt) * V_{t-1} + clamp(ret_bps, 50)^2 / tau_s`).
//! Cancels, shields, and reduce-only exits are NEVER gated by this scheduler.

use super::capacity::Track03CapacityConfig;

/// Static per-arm metadata required by [`Track03OpportunityScheduler`].
#[derive(Debug, Clone, Copy)]
pub struct Track03OpportunityArmSpec {
    pub max_book_age_ms: u64,
    pub maker_fee_bps: f64,
}

#[derive(Debug, Clone, Copy)]
struct ArmOpportunityState {
    max_book_age_ms: u64,
    maker_fee_bps: f64,
    last_mid: Option<f64>,
    last_obs_ms: u64,
    ewma_spread_bps: f64,
    ewma_var_bps2_per_s: f64,
    ewma_active_share: f64,
    initialized: bool,
    eligible: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ActiveArmSlot {
    arm_idx: usize,
    activated_at_ms: u64,
}

/// Deterministic, strictly causal Top-K opening-arm scheduler with dwell + score hysteresis.
#[derive(Debug, Clone)]
pub struct Track03OpportunityScheduler {
    max_active: usize,
    dwell_ms: u64,
    hysteresis_ratio: f64,
    halflife_ms: f64,
    tau_s: f64,
    vol_floor_bps: f64,
    fairness_gain: f64,
    fairness_halflife_ms: f64,
    target_active_share: f64,
    last_fairness_ms: Option<u64>,
    retire_inactive_opening_quotes: bool,
    arms: Vec<ArmOpportunityState>,
    active: Vec<ActiveArmSlot>,
    rotations: u64,
    blocked_entries: u64,
}

impl Track03OpportunityScheduler {
    /// Construct an enabled scheduler when `cfg.max_active_opening_arms` is `Some(k)`.
    /// Returns `None` when disabled so default configurations incur zero overhead.
    #[must_use]
    pub fn from_capacity_config(
        cfg: Option<&Track03CapacityConfig>,
        specs: &[Track03OpportunityArmSpec],
    ) -> Option<Self> {
        let cap = cfg?;
        let max_active = cap.max_active_opening_arms?;
        if max_active == 0 || specs.is_empty() {
            return None;
        }
        let halflife_ms = (cap.opportunity_ewma_halflife_ms.max(500)) as f64;
        let tau_s = (halflife_ms / 1_000.0) / std::f64::consts::LN_2;
        let vol_floor = cap.opportunity_vol_floor_bps.max(1e-3);
        let init_var = vol_floor * vol_floor;
        let target_active_share = (max_active as f64 / specs.len() as f64).min(1.0);
        let fairness_gain = if cap.opportunity_fairness_gain.is_finite() {
            cap.opportunity_fairness_gain.max(0.0)
        } else {
            0.0
        };
        let fairness_halflife_ms = (cap.opportunity_fairness_halflife_ms.max(10_000)) as f64;
        let arms = specs
            .iter()
            .map(|s| ArmOpportunityState {
                max_book_age_ms: s.max_book_age_ms.max(1),
                maker_fee_bps: if s.maker_fee_bps.is_finite() {
                    s.maker_fee_bps
                } else {
                    0.0
                },
                last_mid: None,
                last_obs_ms: 0,
                ewma_spread_bps: 0.0,
                ewma_var_bps2_per_s: init_var,
                ewma_active_share: target_active_share,
                initialized: false,
                eligible: false,
            })
            .collect();
        Some(Self {
            max_active,
            dwell_ms: cap.arm_rotation_dwell_ms,
            hysteresis_ratio: cap.arm_rotation_hysteresis_ratio.max(0.0),
            halflife_ms,
            tau_s,
            vol_floor_bps: vol_floor,
            fairness_gain,
            fairness_halflife_ms,
            target_active_share,
            last_fairness_ms: None,
            retire_inactive_opening_quotes: cap.retire_inactive_opening_quotes,
            arms,
            active: Vec::with_capacity(max_active.min(specs.len())),
            rotations: 0,
            blocked_entries: 0,
        })
    }

    /// Observe one fresh BBO tick for `arm_idx` and deterministically rebalance active slots.
    pub fn observe_arm_tick(
        &mut self,
        arm_idx: usize,
        now_ms: u64,
        bid: f64,
        ask: f64,
        eligible: bool,
    ) {
        let Some(st) = self.arms.get_mut(arm_idx) else {
            return;
        };
        if st.initialized && now_ms < st.last_obs_ms {
            return;
        }
        let valid_book = bid.is_finite() && ask.is_finite() && bid > 0.0 && ask > bid;
        if valid_book {
            let mid = 0.5 * (bid + ask);
            let inst_spread_bps = ((ask - bid) / mid) * 10_000.0;
            if !st.initialized {
                st.ewma_spread_bps = inst_spread_bps;
                st.ewma_var_bps2_per_s = self.vol_floor_bps * self.vol_floor_bps;
                st.last_mid = Some(mid);
                st.last_obs_ms = now_ms;
                st.initialized = true;
            } else {
                let dt_ms = now_ms.saturating_sub(st.last_obs_ms);
                let decay = 0.5_f64.powf(dt_ms as f64 / self.halflife_ms);
                let spread_alpha = if dt_ms == 0 { 0.05 } else { 1.0 - decay };
                st.ewma_spread_bps += spread_alpha * (inst_spread_bps - st.ewma_spread_bps);
                let ret_bps = st
                    .last_mid
                    .filter(|&pm| pm > 0.0)
                    .map_or(0.0, |pm| (((mid - pm) / pm) * 10_000.0).abs().min(50.0));
                st.ewma_var_bps2_per_s =
                    st.ewma_var_bps2_per_s * decay + (ret_bps * ret_bps) / self.tau_s;
                st.last_mid = Some(mid);
                st.last_obs_ms = now_ms;
            }
        }
        st.eligible = eligible && valid_book;
        self.advance_fairness_clock(now_ms);
        self.rebalance(now_ms);
    }

    /// Mark an arm ineligible (e.g. invalid/stale book or halt) and prune it from active slots.
    pub fn mark_arm_ineligible(&mut self, arm_idx: usize, now_ms: u64) {
        if let Some(st) = self.arms.get_mut(arm_idx) {
            st.eligible = false;
            self.advance_fairness_clock(now_ms);
            self.rebalance(now_ms);
        }
    }

    /// Return `true` iff `arm_idx` currently holds an active opening-quote slot.
    #[must_use]
    pub fn is_active(&self, arm_idx: usize) -> bool {
        self.active.iter().any(|slot| slot.arm_idx == arm_idx)
    }

    /// Return whether rotated-out arms should also cancel resting risk-increasing opening quotes.
    #[must_use]
    pub fn retires_inactive_opening_quotes(&self) -> bool {
        self.retire_inactive_opening_quotes
    }

    /// Record one risk-increasing opening entry blocked because its arm was outside Top-K.
    pub fn record_blocked_entry(&mut self) {
        self.blocked_entries = self.blocked_entries.saturating_add(1);
    }

    /// Total opening entries suppressed by the Top-K opportunity scheduler.
    #[must_use]
    pub fn blocked_entries(&self) -> u64 {
        self.blocked_entries
    }

    /// Total active-slot assignments and rotations performed during the session.
    #[must_use]
    pub fn rotations(&self) -> u64 {
        self.rotations
    }

    /// Current causal opportunity score for `arm_idx` at `now_ms` (`0.0` if ineligible/stale).
    #[must_use]
    pub fn arm_score(&self, arm_idx: usize, now_ms: u64) -> f64 {
        let Some(st) = self.arms.get(arm_idx) else {
            return 0.0;
        };
        if !self.is_arm_fresh_and_eligible(st, now_ms) {
            return 0.0;
        }
        let net_spread_bps = (st.ewma_spread_bps - 2.0 * st.maker_fee_bps).max(0.0);
        if net_spread_bps <= 0.0 {
            return 0.0;
        }
        let dt_ms = now_ms.saturating_sub(st.last_obs_ms);
        let decay = 0.5_f64.powf(dt_ms as f64 / self.halflife_ms);
        let sigma_1s = (st.ewma_var_bps2_per_s * decay)
            .max(0.0)
            .sqrt()
            .max(self.vol_floor_bps);
        let base_score = net_spread_bps / sigma_1s;
        if self.fairness_gain <= 0.0 {
            return base_score;
        }
        let excess = (st.ewma_active_share - self.target_active_share).max(0.0);
        base_score / (1.0 + self.fairness_gain * excess)
    }

    fn advance_fairness_clock(&mut self, now_ms: u64) {
        if self.fairness_gain <= 0.0 {
            return;
        }
        let Some(prev_ms) = self.last_fairness_ms else {
            self.last_fairness_ms = Some(now_ms);
            return;
        };
        if now_ms <= prev_ms {
            return;
        }
        let dt_ms = now_ms - prev_ms;
        let decay = 0.5_f64.powf(dt_ms as f64 / self.fairness_halflife_ms);
        let one_minus_decay = 1.0 - decay;
        for (idx, st) in self.arms.iter_mut().enumerate() {
            let is_act = if self.active.iter().any(|slot| slot.arm_idx == idx) {
                1.0
            } else {
                0.0
            };
            st.ewma_active_share = st.ewma_active_share * decay + is_act * one_minus_decay;
        }
        self.last_fairness_ms = Some(now_ms);
    }

    fn is_arm_fresh_and_eligible(&self, st: &ArmOpportunityState, now_ms: u64) -> bool {
        st.initialized
            && st.eligible
            && now_ms >= st.last_obs_ms
            && now_ms.saturating_sub(st.last_obs_ms) <= st.max_book_age_ms
    }

    fn rebalance(&mut self, now_ms: u64) {
        // 1. Drop active slots that turned ineligible, stale, or non-positive score.
        let mut i = 0;
        while i < self.active.len() {
            let idx = self.active[i].arm_idx;
            if self.arm_score(idx, now_ms) <= 0.0 {
                self.active.swap_remove(i);
            } else {
                i += 1;
            }
        }

        // 2. Fill vacant slots with highest-scoring fresh eligible non-active arms.
        while self.active.len() < self.max_active {
            let Some((best_idx, _)) = self.best_inactive_challenger(now_ms) else {
                break;
            };
            self.active.push(ActiveArmSlot {
                arm_idx: best_idx,
                activated_at_ms: now_ms,
            });
            self.rotations = self.rotations.saturating_add(1);
        }

        // 3. Hysteresis rotation: displace dwell-expired weakest incumbent only when a challenger
        //    strictly beats it by `hysteresis_ratio`.
        let max_swaps = self.active.len();
        for _ in 0..max_swaps {
            let Some((challenger_idx, challenger_score)) = self.best_inactive_challenger(now_ms)
            else {
                break;
            };
            let Some((weak_pos, weak_score)) = self.weakest_dwell_expired_incumbent(now_ms) else {
                break;
            };
            let threshold = weak_score * (1.0 + self.hysteresis_ratio);
            if challenger_score.is_finite() && threshold.is_finite() && challenger_score > threshold
            {
                self.active[weak_pos] = ActiveArmSlot {
                    arm_idx: challenger_idx,
                    activated_at_ms: now_ms,
                };
                self.rotations = self.rotations.saturating_add(1);
            } else {
                break;
            }
        }
    }

    fn best_inactive_challenger(&self, now_ms: u64) -> Option<(usize, f64)> {
        let mut best: Option<(usize, f64)> = None;
        for arm_idx in 0..self.arms.len() {
            if self.is_active(arm_idx) {
                continue;
            }
            let score = self.arm_score(arm_idx, now_ms);
            if !score.is_finite() || score <= 0.0 {
                continue;
            }
            let better = match best {
                None => true,
                Some((best_idx, best_score)) => {
                    score > best_score + 1e-12
                        || ((score - best_score).abs() <= 1e-12 && arm_idx < best_idx)
                }
            };
            if better {
                best = Some((arm_idx, score));
            }
        }
        best
    }

    fn weakest_dwell_expired_incumbent(&self, now_ms: u64) -> Option<(usize, f64)> {
        let mut weakest: Option<(usize, f64, u64, usize)> = None;
        for (pos, slot) in self.active.iter().enumerate() {
            if now_ms.saturating_sub(slot.activated_at_ms) < self.dwell_ms {
                continue;
            }
            let score = self.arm_score(slot.arm_idx, now_ms);
            let worse = match weakest {
                None => true,
                Some((_, w_score, w_act, w_arm)) => {
                    score + 1e-12 < w_score
                        || ((score - w_score).abs() <= 1e-12
                            && (slot.activated_at_ms < w_act
                                || (slot.activated_at_ms == w_act && slot.arm_idx > w_arm)))
                }
            };
            if worse {
                weakest = Some((pos, score, slot.activated_at_ms, slot.arm_idx));
            }
        }
        weakest.map(|(pos, score, _, _)| (pos, score))
    }
}

#[cfg(test)]
#[path = "opportunity_tests.rs"]
mod tests;
