//! Five-Venue Neutral HFT Passive-Passive Inventory Internalization & Shielded Quoter (`P1-HFT`).
//!
//! Enforces strict `<= 10 DoF` strategy discipline, log-dimension MLOFI scaling,
//! `max_zone1_hold_ms` forced Zone 2 IOC escape, Lean `L3` constant-TTL insight ring clearing,
//! and Lean `L4` projected net exposure tracking with zero hot-path heap allocations.

#[path = "passive_internalize_types.rs"]
mod types;
pub use types::*;

use crate::strategy::defense_fsm::DefenseState;
use anyhow::Result;

const MARKOUT_HORIZON_MS: u64 = 10_000;
const MARKOUT_EWMA_ALPHA: f64 = 0.15;
const TICK_EPS: f64 = 1e-12;
const FLAT_QTY_EPS: f64 = 1e-12;

#[derive(Debug, Clone, Copy, Default, PartialEq)]
struct PendingInsightSlot {
    expires_at_ms: u64,
    mlofi_norm_log: f64,
    active: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
struct PendingMarkoutSlot {
    is_buy: bool,
    fill_px: f64,
    eval_at_ms: u64,
    active: bool,
}

/// Zero-alloc Track 01 fair-price oracle, log-scaled MLOFI combiner, and L3 TTL ring.
#[derive(Debug, Clone)]
pub struct FairBasisShield {
    regime: AssetRegime,
    cfg: HftTenDofConfig,
    has_ema: bool,
    ema_basis_log: f64,
    ema_hedge_basis_log: f64,
    last_obs_ms: u64,
    insights: [PendingInsightSlot; L3_INSIGHT_RING_CAP],
    insight_cursor: usize,
    markouts: [PendingMarkoutSlot; MARKOUT_RING_CAP],
    markout_cursor: usize,
    bid_adv_ewma_bps: f64,
    ask_adv_ewma_bps: f64,
    bid_self_tox_bps: f64,
    ask_self_tox_bps: f64,
}

impl FairBasisShield {
    pub fn new(regime: AssetRegime, cfg: HftTenDofConfig) -> Result<Self> {
        cfg.validate()?;
        Ok(Self {
            regime,
            cfg,
            has_ema: false,
            ema_basis_log: 0.0,
            ema_hedge_basis_log: 0.0,
            last_obs_ms: 0,
            insights: [PendingInsightSlot::default(); L3_INSIGHT_RING_CAP],
            insight_cursor: 0,
            markouts: [PendingMarkoutSlot::default(); MARKOUT_RING_CAP],
            markout_cursor: 0,
            bid_adv_ewma_bps: 0.0,
            ask_adv_ewma_bps: 0.0,
            bid_self_tox_bps: 0.0,
            ask_self_tox_bps: 0.0,
        })
    }

    /// Record an observed passive fill for downstream 10s adverse markout and immediate self-fill impulse.
    pub fn record_fill(&mut self, is_buy: bool, fill_px: f64, now_ms: u64) {
        if !fill_px.is_finite() || fill_px <= 0.0 {
            return;
        }
        let slot = &mut self.markouts[self.markout_cursor % MARKOUT_RING_CAP];
        *slot = PendingMarkoutSlot {
            is_buy,
            fill_px,
            eval_at_ms: now_ms.saturating_add(MARKOUT_HORIZON_MS),
            active: true,
        };
        self.markout_cursor = self.markout_cursor.wrapping_add(1);
        if is_buy {
            self.bid_self_tox_bps += self.cfg.self_fill_alpha_bps;
        } else {
            self.ask_self_tox_bps += self.cfg.self_fill_alpha_bps;
        }
    }

    /// Lean `L3`: immediately expire all queued insights and reset transient impulses on defense escalation.
    pub fn clear_on_defense(&mut self, defense_state: DefenseState) {
        if matches!(
            defense_state,
            DefenseState::SideDefense { .. } | DefenseState::ReduceOnly | DefenseState::Halt
        ) {
            self.insights = [PendingInsightSlot::default(); L3_INSIGHT_RING_CAP];
            self.bid_self_tox_bps = 0.0;
            self.ask_self_tox_bps = 0.0;
        }
    }

    /// Observe maker & hedge touch vs fast-venue mid plus normalized 5-level MLOFI (`[-1, 1]`).
    pub fn observe(
        &mut self,
        now_ms: u64,
        maker_bid: f64,
        maker_ask: f64,
        fast_mid: f64,
        mlofi_signed: f64,
    ) -> Option<FairBasisSnapshot> {
        let mid = 0.5 * (maker_bid + maker_ask);
        self.observe_pair(now_ms, maker_bid, maker_ask, mid, fast_mid, mlofi_signed)
    }

    /// Dual-leg fair pricing: anchors `fair_maker_px` and Crypto `fair_hedge_px` purely to `fast_mid`
    /// plus slow basis EMA + log-scaled MLOFI (`P1-2` fix: never mixes lagging `maker_mid` back in).
    pub fn observe_pair(
        &mut self,
        now_ms: u64,
        maker_bid: f64,
        maker_ask: f64,
        hedge_mid: f64,
        fast_mid: f64,
        mlofi_signed: f64,
    ) -> Option<FairBasisSnapshot> {
        if now_ms < self.last_obs_ms
            || !maker_bid.is_finite()
            || !maker_ask.is_finite()
            || !hedge_mid.is_finite()
            || !fast_mid.is_finite()
            || maker_bid <= 0.0
            || maker_ask <= maker_bid
            || hedge_mid <= 0.0
            || fast_mid <= 0.0
        {
            return None;
        }
        let dt_ms = if self.last_obs_ms == 0 {
            0
        } else {
            now_ms.saturating_sub(self.last_obs_ms)
        };
        self.last_obs_ms = now_ms;

        let maker_mid = 0.5 * (maker_bid + maker_ask);
        let raw_basis_log = (maker_mid / fast_mid).ln();
        let raw_hedge_basis_log = (hedge_mid / fast_mid).ln();
        // Scale MLOFI [-1, 1] by log half-spread before summing with log basis.
        let half_spread_log = 0.5 * (maker_ask / maker_bid).ln();
        let mlofi_clamped = if mlofi_signed.is_finite() {
            mlofi_signed.clamp(-1.0, 1.0)
        } else {
            0.0
        };
        let mlofi_norm_log = mlofi_clamped * half_spread_log;

        if !self.has_ema {
            self.ema_basis_log = raw_basis_log;
            self.ema_hedge_basis_log = raw_hedge_basis_log;
            self.has_ema = true;
        } else if dt_ms > 0 {
            let alpha = 1.0 - (-(dt_ms as f64) / self.cfg.tau_basis_ms as f64).exp();
            self.ema_basis_log += alpha * (raw_basis_log - self.ema_basis_log);
            self.ema_hedge_basis_log += alpha * (raw_hedge_basis_log - self.ema_hedge_basis_log);
            let decay = (-(dt_ms as f64) / self.cfg.tau_basis_ms as f64).exp();
            self.bid_self_tox_bps *= decay;
            self.ask_self_tox_bps *= decay;
        }

        if mlofi_clamped.abs() > 0.0 {
            let idx = self.insight_cursor % L3_INSIGHT_RING_CAP;
            self.insights[idx] = PendingInsightSlot {
                expires_at_ms: now_ms.saturating_add(self.regime.insight_ttl_ms()),
                mlofi_norm_log,
                active: true,
            };
            self.insight_cursor = self.insight_cursor.wrapping_add(1);
        }

        let mut active_mlofi_log = 0.0;
        let mut latest_expiry = 0_u64;
        for slot in &mut self.insights {
            if slot.active {
                if now_ms >= slot.expires_at_ms {
                    *slot = PendingInsightSlot::default();
                } else if slot.expires_at_ms >= latest_expiry {
                    latest_expiry = slot.expires_at_ms;
                    active_mlofi_log = slot.mlofi_norm_log;
                }
            }
        }

        for slot in &mut self.markouts {
            if slot.active && now_ms >= slot.eval_at_ms {
                let adv_bps = if slot.is_buy {
                    (1.0 - maker_mid / slot.fill_px) * 1e4
                } else {
                    (maker_mid / slot.fill_px - 1.0) * 1e4
                };
                if slot.is_buy {
                    self.bid_adv_ewma_bps += MARKOUT_EWMA_ALPHA * (adv_bps - self.bid_adv_ewma_bps);
                } else {
                    self.ask_adv_ewma_bps += MARKOUT_EWMA_ALPHA * (adv_bps - self.ask_adv_ewma_bps);
                }
                slot.active = false;
            }
        }

        // Keep fair_log strictly fast-venue anchored (never blend lagging maker_mid back in).
        let fast_lead = self.cfg.lead_beta * active_mlofi_log;
        let fair_log = fast_mid.ln() + self.ema_basis_log + fast_lead;
        let fair_hedge_px = match self.regime {
            AssetRegime::Crypto => (fast_mid.ln() + self.ema_hedge_basis_log + fast_lead).exp(),
            AssetRegime::Rwa => hedge_mid,
        };

        Some(FairBasisSnapshot {
            fair_maker_px: fair_log.exp(),
            fair_hedge_px,
            ema_basis_log: self.ema_basis_log,
            mlofi_norm_log: active_mlofi_log,
            bid_shield_blocked: (self.bid_adv_ewma_bps + self.bid_self_tox_bps)
                >= self.cfg.markout_threshold_bps,
            ask_shield_blocked: (self.ask_adv_ewma_bps + self.ask_self_tox_bps)
                >= self.cfg.markout_threshold_bps,
        })
    }
}

/// Barzykin-Bergault-Gueant Zone 1 Passive-Passive + Zone 2 Threshold/Timeout IOC FSM.
#[derive(Debug, Clone)]
pub struct PassiveInternalizeController {
    cfg: HftTenDofConfig,
    spec: MarketPairSpec,
    shield: FairBasisShield,
    last_eval_ms: u64,
    zone1_entered_ms: Option<u64>,
    vwap_abs_qty: f64,
    vwap_notional_usd: f64,
    prev_net_qty: f64,
    last_nonzero_sign: i8,
}

impl PassiveInternalizeController {
    pub fn new(cfg: HftTenDofConfig, spec: MarketPairSpec) -> Result<Self> {
        cfg.validate()?;
        spec.validate()?;
        let shield = FairBasisShield::new(spec.regime, cfg)?;
        Ok(Self {
            cfg,
            spec,
            shield,
            last_eval_ms: 0,
            zone1_entered_ms: None,
            vwap_abs_qty: 0.0,
            vwap_notional_usd: 0.0,
            prev_net_qty: 0.0,
            last_nonzero_sign: 0,
        })
    }

    pub fn record_fill(&mut self, is_buy: bool, fill_px: f64, now_ms: u64) {
        self.shield.record_fill(is_buy, fill_px, now_ms);
    }

    /// Expose elapsed unhedged holding time (ms) while Zone 1 timer is latched.
    pub fn zone1_elapsed_ms(&self, now_ms: u64) -> u64 {
        self.zone1_entered_ms
            .map_or(0, |t0| now_ms.saturating_sub(t0))
    }

    /// Evaluate Passive-Passive Zone 1 quotes or Zone 2 `ProtectedIoc` escape (`0` heap allocs).
    pub fn evaluate(&mut self, input: InternalizeTickInput) -> InternalizeDecision {
        if input.now_ms < self.last_eval_ms {
            return InternalizeDecision::FailClosedHalt(InternalizeBlockReason::ClockRegression);
        }
        self.last_eval_ms = input.now_ms;

        if !valid_touch(
            input.primary_bid,
            input.primary_ask,
            input.primary_source_ms,
            input.now_ms,
            self.spec.max_book_age_ms,
        ) || !valid_touch(
            input.hedge_bid,
            input.hedge_ask,
            input.hedge_source_ms,
            input.now_ms,
            self.spec.max_book_age_ms,
        ) || !input.fast_mid.is_finite()
            || input.fast_mid <= 0.0
        {
            return InternalizeDecision::FailClosedHalt(InternalizeBlockReason::InvalidOrStaleBook);
        }

        let hedge_mid = 0.5 * (input.hedge_bid + input.hedge_ask);
        self.shield.clear_on_defense(input.defense_state);
        let fair = match self.shield.observe_pair(
            input.now_ms,
            input.primary_bid,
            input.primary_ask,
            hedge_mid,
            input.fast_mid,
            input.mlofi_signed,
        ) {
            Some(snap) => snap,
            None => {
                return InternalizeDecision::FailClosedHalt(
                    InternalizeBlockReason::InvalidOrStaleBook,
                );
            }
        };

        let net_qty = input.exposure.net_unhedged_qty();
        self.update_zone1_timer(input.now_ms, net_qty, hedge_mid);

        // Unrealized PnL uses true holding VWAP cost (updated on scale-in, non-resetting timer).
        let unrealized_bps = if net_qty.abs() > FLAT_QTY_EPS && self.vwap_abs_qty > FLAT_QTY_EPS {
            let vwap = self.vwap_notional_usd / self.vwap_abs_qty;
            if net_qty > 0.0 {
                (hedge_mid / vwap - 1.0) * 1e4
            } else {
                (1.0 - hedge_mid / vwap) * 1e4
            }
        } else {
            0.0
        };

        let projected_abs_usd = input.exposure.conservative_net_abs_qty() * hedge_mid;
        let zone2_reason = if self
            .zone1_entered_ms
            .is_some_and(|t0| input.now_ms.saturating_sub(t0) >= self.cfg.max_zone1_hold_ms)
        {
            Some(Zone2EscapeReason::MaxHoldTimeout)
        } else if net_qty.abs() > FLAT_QTY_EPS && unrealized_bps <= self.cfg.hazard_ioc_pnl_bps {
            Some(Zone2EscapeReason::HazardPnl)
        } else if projected_abs_usd > self.cfg.q_internalize_max_usd + 1e-9 {
            Some(Zone2EscapeReason::InventoryCap)
        } else {
            None
        };

        if let Some(reason) = zone2_reason
            && net_qty.abs() > FLAT_QTY_EPS
        {
            let is_buy = net_qty < 0.0;
            let limit_px = if is_buy {
                input.hedge_ask
            } else {
                input.hedge_bid
            };
            return InternalizeDecision::Zone2ProtectedIoc {
                leg: PairLeg::Hedge,
                is_buy,
                qty: net_qty.abs(),
                limit_px,
                reduce_only: true,
                reason,
            };
        }

        let blocked_entries_reason = if !self.spec.allow_cross_domain
            && self.spec.primary_domain != self.spec.hedge_domain
        {
            Some(InternalizeBlockReason::CrossDomainDisabled)
        } else if !input.growth_guard.is_eligible() {
            Some(InternalizeBlockReason::GrowthModeDisabled)
        } else if !input.pair_equity_usd.is_finite() || input.pair_equity_usd < MIN_PAIR_EQUITY_USD
        {
            Some(InternalizeBlockReason::InsufficientPairEquity)
        } else if matches!(
            input.defense_state,
            DefenseState::Halt | DefenseState::ReduceOnly
        ) {
            Some(InternalizeBlockReason::DefenseHalted)
        } else {
            None
        };

        let projected_net_usd = input.exposure.projected_net_qty() * hedge_mid;
        let q_clips = projected_net_usd / self.spec.clip_notional_usd;
        let skew_bps = self.cfg.skew_bps_per_clip * q_clips;
        let bid_offset_bps = (self.cfg.e0_bps + skew_bps).max(0.0);
        let ask_offset_bps = (self.cfg.e0_bps - skew_bps).max(0.0);

        let raw_p_bid = quantize_passive(
            fair.fair_maker_px * (1.0 - bid_offset_bps / 1e4),
            true,
            self.spec.primary_tick_size,
            input.primary_bid,
            input.primary_ask,
        );
        let raw_p_ask = quantize_passive(
            fair.fair_maker_px * (1.0 + ask_offset_bps / 1e4),
            false,
            self.spec.primary_tick_size,
            input.primary_bid,
            input.primary_ask,
        );
        let allow_hedge_open = !matches!(self.spec.regime, AssetRegime::Rwa);
        let (raw_h_bid, raw_h_ask) = if allow_hedge_open {
            (
                quantize_passive(
                    fair.fair_hedge_px * (1.0 - bid_offset_bps / 1e4),
                    true,
                    self.spec.hedge_tick_size,
                    input.hedge_bid,
                    input.hedge_ask,
                ),
                quantize_passive(
                    fair.fair_hedge_px * (1.0 + ask_offset_bps / 1e4),
                    false,
                    self.spec.hedge_tick_size,
                    input.hedge_bid,
                    input.hedge_ask,
                ),
            )
        } else {
            // RWA hedge unwinds rest at Lighter touch (strict Post-Only), never backed off by +e0_bps.
            (
                quantize_passive(
                    input.hedge_bid,
                    true,
                    self.spec.hedge_tick_size,
                    input.hedge_bid,
                    input.hedge_ask,
                ),
                quantize_passive(
                    input.hedge_ask,
                    false,
                    self.spec.hedge_tick_size,
                    input.hedge_bid,
                    input.hedge_ask,
                ),
            )
        };

        let reducing_buy = net_qty < -FLAT_QTY_EPS;
        let reducing_sell = net_qty > FLAT_QTY_EPS;
        let cap_open = projected_abs_usd >= self.cfg.q_internalize_max_usd - 1e-9;

        let allow_open_buy =
            blocked_entries_reason.is_none() && !fair.bid_shield_blocked && !cap_open;
        let allow_open_sell =
            blocked_entries_reason.is_none() && !fair.ask_shield_blocked && !cap_open;

        InternalizeDecision::Zone1Passive {
            primary_bid: side_directive(
                raw_p_bid,
                input.resting_primary_bid,
                self.cfg.cancel_gate_bps,
                reducing_buy,
                allow_open_buy || reducing_buy,
            ),
            primary_ask: side_directive(
                raw_p_ask,
                input.resting_primary_ask,
                self.cfg.cancel_gate_bps,
                reducing_sell,
                allow_open_sell || reducing_sell,
            ),
            hedge_bid: side_directive(
                raw_h_bid,
                input.resting_hedge_bid,
                self.cfg.cancel_gate_bps,
                reducing_buy,
                (allow_hedge_open && allow_open_buy) || reducing_buy,
            ),
            hedge_ask: side_directive(
                raw_h_ask,
                input.resting_hedge_ask,
                self.cfg.cancel_gate_bps,
                reducing_sell,
                (allow_hedge_open && allow_open_sell) || reducing_sell,
            ),
            fair_maker_px: fair.fair_maker_px,
            blocked_entries_reason,
        }
    }

    fn update_zone1_timer(&mut self, now_ms: u64, net_qty: f64, hedge_mid: f64) {
        let sign = if net_qty > FLAT_QTY_EPS {
            1
        } else if net_qty < -FLAT_QTY_EPS {
            -1
        } else {
            0
        };
        let abs_qty = net_qty.abs();
        let prev_abs = self.prev_net_qty.abs();
        if sign == 0 {
            self.zone1_entered_ms = None;
            self.vwap_abs_qty = 0.0;
            self.vwap_notional_usd = 0.0;
            self.last_nonzero_sign = 0;
        } else if self.last_nonzero_sign == 0 || sign != self.last_nonzero_sign {
            self.zone1_entered_ms = Some(now_ms);
            self.vwap_abs_qty = abs_qty;
            self.vwap_notional_usd = abs_qty * hedge_mid;
            self.last_nonzero_sign = sign;
        } else if abs_qty > prev_abs + FLAT_QTY_EPS {
            // Same-direction scale-in: preserve hold timer start, update holding VWAP cost.
            let delta = abs_qty - prev_abs;
            self.vwap_abs_qty += delta;
            self.vwap_notional_usd += delta * hedge_mid;
        } else if abs_qty < prev_abs - FLAT_QTY_EPS && self.vwap_abs_qty > FLAT_QTY_EPS {
            // Partial unwind keeps existing VWAP unit basis unchanged while scaling remaining qty.
            let avg = self.vwap_notional_usd / self.vwap_abs_qty;
            self.vwap_abs_qty = abs_qty;
            self.vwap_notional_usd = abs_qty * avg;
        }
        self.prev_net_qty = net_qty;
    }
}

#[inline]
pub(crate) fn valid_touch(
    bid: f64,
    ask: f64,
    source_ms: u64,
    now_ms: u64,
    max_age_ms: u64,
) -> bool {
    bid.is_finite()
        && ask.is_finite()
        && bid > 0.0
        && ask > bid
        && source_ms > 0
        && source_ms <= now_ms
        && now_ms.saturating_sub(source_ms) <= max_age_ms
}

#[inline]
pub(crate) fn quantize_passive(
    target: f64,
    is_buy: bool,
    tick: f64,
    best_bid: f64,
    best_ask: f64,
) -> f64 {
    if is_buy {
        let q = ((target / tick) + TICK_EPS).floor() * tick;
        let max_bid = ((best_ask - tick) / tick + TICK_EPS).floor() * tick;
        q.min(best_bid).min(max_bid).max(tick)
    } else {
        let q = ((target / tick) - TICK_EPS).ceil() * tick;
        let min_ask = ((best_bid + tick) / tick - TICK_EPS).ceil() * tick;
        q.max(best_ask).max(min_ask)
    }
}

#[inline]
pub(crate) fn side_directive(
    desired_px: f64,
    resting_px: Option<f64>,
    cancel_gate_bps: f64,
    reduce_only: bool,
    allowed: bool,
) -> QuoteDirective {
    if !allowed {
        return QuoteDirective::Cancel;
    }
    if let Some(prev) = resting_px
        && prev.is_finite()
        && prev > 0.0
    {
        let diff_bps = ((desired_px - prev).abs() / prev) * 1e4;
        if diff_bps < cancel_gate_bps {
            return QuoteDirective::Keep { price: prev };
        }
    }
    QuoteDirective::ReplaceOrPlace {
        price: desired_px,
        reduce_only,
    }
}

#[cfg(test)]
#[path = "passive_internalize_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "passive_internalize_r9_tests.rs"]
mod r9_tests;

#[cfg(test)]
#[path = "passive_internalize_codex_tests.rs"]
mod codex_tests;
