//! Causal extensions for [`super::queue_priority_mm::QueuePriorityMmEngine`]:
//! 1. [`PassiveTimeoutUnwindConfig`] — replaces IOC taker dumps on hold timeout with
//!    progressive PostOnly passive unwind + livelock escalation backstop.
//! 2. [`DirectionalBiasConfig`] / [`DirectionalBiasState`] — bounded, staleness-guarded,
//!    vol/drawdown-tapered causal trend inventory offset.

use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct PassiveTimeoutUnwindConfig {
    /// When `true`, inventory timeout uses aggressive PostOnly passive unwind before IOC escalation.
    pub enabled: bool,
    /// Base reservation skew (bps >= 0) added on the reducing direction upon hold timeout.
    pub skew_bps: f64,
    /// Hard livelock backstop (ms) after `max_inventory_hold_ms` before escalating to ReduceOnlyIoc.
    pub escalate_after_ms: u64,
    /// Adverse unrealized loss (bps > 0) threshold triggering immediate ReduceOnlyIoc escalation (`0.0` disables).
    pub max_adverse_excursion_bps: f64,
    /// Reduce-only passive pennying ticks inside wide spreads during passive timeout unwind.
    pub penny_ticks: u32,
}

impl Default for PassiveTimeoutUnwindConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            skew_bps: 4.0,
            escalate_after_ms: 1_800_000,
            max_adverse_excursion_bps: 40.0,
            penny_ticks: 2,
        }
    }
}

impl PassiveTimeoutUnwindConfig {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.skew_bps.is_finite() && self.skew_bps >= 0.0,
            "passive_timeout_unwind.skew_bps must be finite and >= 0"
        );
        ensure!(
            self.max_adverse_excursion_bps.is_finite() && self.max_adverse_excursion_bps >= 0.0,
            "passive_timeout_unwind.max_adverse_excursion_bps must be finite and >= 0"
        );
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct DirectionalBiasConfig {
    /// Bounded target inventory ratio in `[-0.35, 0.35]` (`0.0` disables; negative tests inverted control).
    pub max_ratio: f64,
    /// Fast EWMA time constant (ms > 0) driven strictly by fresh external reference mid.
    pub fast_tau_ms: f64,
    /// Slow EWMA time constant (ms > `fast_tau_ms`) also gating causal warmup.
    pub slow_tau_ms: f64,
    /// `tanh` denominator scale in bps (> 0).
    pub scale_bps: f64,
    /// Deadband around zero trend (bps >= 0) suppressing zero-crossing whipsaw.
    pub deadband_bps: f64,
    /// Short-term `sigma_1s` (bps/sqrt(s)) where directional bias starts linearly tapering toward `0.0`.
    pub vol_taper_start_bps: f64,
    /// Short-term `sigma_1s` where directional bias hits `0.0` (`<= vol_taper_start_bps` disables taper).
    pub vol_taper_full_bps: f64,
    /// Fraction of `max_session_loss_usd` where directional bias tapers to `0.0` (`[0.0, 1.0]`).
    pub dd_taper_loss_frac: f64,
}

impl Default for DirectionalBiasConfig {
    fn default() -> Self {
        Self {
            max_ratio: 0.0,
            fast_tau_ms: 60_000.0,
            slow_tau_ms: 300_000.0,
            scale_bps: 15.0,
            deadband_bps: 2.0,
            vol_taper_start_bps: 1.5,
            vol_taper_full_bps: 3.0,
            dd_taper_loss_frac: 0.25,
        }
    }
}

impl DirectionalBiasConfig {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.max_ratio.is_finite() && (-0.35..=0.35).contains(&self.max_ratio),
            "directional_bias.max_ratio must be finite and in [-0.35, 0.35]"
        );
        ensure!(
            self.fast_tau_ms.is_finite() && self.fast_tau_ms > 0.0,
            "directional_bias.fast_tau_ms must be finite and > 0"
        );
        ensure!(
            self.slow_tau_ms.is_finite() && self.slow_tau_ms > self.fast_tau_ms,
            "directional_bias.slow_tau_ms must be finite and > fast_tau_ms"
        );
        ensure!(
            self.scale_bps.is_finite() && self.scale_bps > 0.0,
            "directional_bias.scale_bps must be finite and > 0"
        );
        ensure!(
            self.deadband_bps.is_finite() && self.deadband_bps >= 0.0,
            "directional_bias.deadband_bps must be finite and >= 0"
        );
        ensure!(
            self.vol_taper_start_bps.is_finite() && self.vol_taper_start_bps >= 0.0,
            "directional_bias.vol_taper_start_bps must be finite and >= 0"
        );
        ensure!(
            self.vol_taper_full_bps.is_finite()
                && self.vol_taper_full_bps >= self.vol_taper_start_bps,
            "directional_bias.vol_taper_full_bps must be finite and >= vol_taper_start_bps"
        );
        ensure!(
            self.dd_taper_loss_frac.is_finite() && (0.0..=1.0).contains(&self.dd_taper_loss_frac),
            "directional_bias.dd_taper_loss_frac must be finite and in [0, 1]"
        );
        Ok(())
    }
}

#[derive(Debug, Clone, Default)]
pub struct DirectionalBiasState {
    first_ts_ms: Option<u64>,
    last_ts_ms: Option<u64>,
    sample_count: u32,
    fast_ewma: f64,
    slow_ewma: f64,
    obi_ewma: Option<f64>,
    last_obi_ts_ms: Option<u64>,
    obi_veto_blocks: u64,
    markout_cooldown_blocks: u64,
}

impl DirectionalBiasState {
    /// Independently maintain a causal accumulated OBI EWMA (decoupled from `max_ratio`).
    /// On first tick, clock regression, or gap > `max_book_age_ms`, resets to clamped `raw_obi`.
    pub fn update_obi_ewma(
        &mut self,
        raw_obi: f64,
        now_ms: u64,
        tau_ms: f64,
        max_book_age_ms: u64,
    ) -> f64 {
        let raw = if raw_obi.is_finite() {
            raw_obi.clamp(-1.0, 1.0)
        } else {
            0.0
        };
        if !tau_ms.is_finite() || tau_ms <= 0.0 {
            return raw;
        }
        let ewma = match (self.obi_ewma, self.last_obi_ts_ms) {
            (Some(prev_val), Some(prev_ts))
                if now_ms >= prev_ts && (now_ms - prev_ts) <= max_book_age_ms =>
            {
                let dt_ms = (now_ms - prev_ts) as f64;
                if dt_ms > 0.0 {
                    let alpha = 1.0 - (-dt_ms / tau_ms).exp();
                    (prev_val + alpha * (raw - prev_val)).clamp(-1.0, 1.0)
                } else {
                    prev_val
                }
            }
            _ => raw,
        };
        self.obi_ewma = Some(ewma);
        self.last_obi_ts_ms = Some(now_ms);
        ewma
    }

    pub fn record_obi_veto(&mut self) {
        self.obi_veto_blocks = self.obi_veto_blocks.saturating_add(1);
    }

    pub fn record_markout_cooldown_block(&mut self) {
        self.markout_cooldown_blocks = self.markout_cooldown_blocks.saturating_add(1);
    }

    pub fn obi_veto_blocks(&self) -> u64 {
        self.obi_veto_blocks
    }

    pub fn markout_cooldown_blocks(&self) -> u64 {
        self.markout_cooldown_blocks
    }
    pub fn update(
        &mut self,
        cfg: &DirectionalBiasConfig,
        now_ms: u64,
        fresh_ref_mid: Option<f64>,
        sigma_bps_per_sqrt_s: f64,
        total_pnl_usd: f64,
        max_session_loss_usd: f64,
    ) -> f64 {
        if cfg.max_ratio == 0.0 {
            return 0.0;
        }
        let Some(mid) = fresh_ref_mid.filter(|m| m.is_finite() && *m > 0.0) else {
            return 0.0;
        };
        match (self.first_ts_ms, self.last_ts_ms) {
            (None, _) | (_, None) => {
                self.first_ts_ms = Some(now_ms);
                self.last_ts_ms = Some(now_ms);
                self.sample_count = 1;
                self.fast_ewma = mid;
                self.slow_ewma = mid;
                return 0.0;
            }
            (Some(first_ms), Some(prev_ms)) => {
                let dt_ms = now_ms.saturating_sub(prev_ms) as f64;
                if dt_ms > cfg.slow_tau_ms {
                    self.first_ts_ms = Some(now_ms);
                    self.last_ts_ms = Some(now_ms);
                    self.sample_count = 1;
                    self.fast_ewma = mid;
                    self.slow_ewma = mid;
                    return 0.0;
                }
                if dt_ms > 0.0 {
                    let alpha_f = 1.0 - (-dt_ms / cfg.fast_tau_ms).exp();
                    let alpha_s = 1.0 - (-dt_ms / cfg.slow_tau_ms).exp();
                    self.fast_ewma += alpha_f * (mid - self.fast_ewma);
                    self.slow_ewma += alpha_s * (mid - self.slow_ewma);
                    self.last_ts_ms = Some(now_ms);
                    self.sample_count = self.sample_count.saturating_add(1);
                }
                if self.sample_count < 10
                    || now_ms.saturating_sub(first_ms) < cfg.slow_tau_ms as u64
                    || self.slow_ewma <= 0.0
                    || !self.fast_ewma.is_finite()
                    || !self.slow_ewma.is_finite()
                {
                    return 0.0;
                }
            }
        }
        let trend_bps = ((self.fast_ewma / self.slow_ewma) - 1.0) * 10_000.0;
        if !trend_bps.is_finite() || trend_bps.abs() <= cfg.deadband_bps {
            return 0.0;
        }
        let shifted_bps = trend_bps.signum() * (trend_bps.abs() - cfg.deadband_bps);
        let raw_target = cfg.max_ratio * (shifted_bps / cfg.scale_bps).tanh();

        let vol_scale = if !sigma_bps_per_sqrt_s.is_finite() {
            0.0
        } else if cfg.vol_taper_full_bps <= cfg.vol_taper_start_bps {
            1.0
        } else {
            1.0 - ((sigma_bps_per_sqrt_s - cfg.vol_taper_start_bps)
                / (cfg.vol_taper_full_bps - cfg.vol_taper_start_bps))
                .clamp(0.0, 1.0)
        };

        let dd_cap = cfg.dd_taper_loss_frac * max_session_loss_usd;
        let dd_scale = if !total_pnl_usd.is_finite() {
            0.0
        } else if dd_cap > 0.0 {
            let loss = (-total_pnl_usd).max(0.0);
            (1.0 - (loss / dd_cap)).clamp(0.0, 1.0)
        } else {
            1.0
        };

        let cap = cfg.max_ratio.abs();
        let out = raw_target * vol_scale * dd_scale;
        if out.is_finite() {
            out.clamp(-cap, cap)
        } else {
            0.0
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum TimeoutUnwindDecision {
    None,
    Passive {
        extra_skew_bps: f64,
        penny_ticks: u32,
    },
    EscalateIoc,
}

#[allow(clippy::too_many_arguments)]
pub fn eval_timeout_unwind(
    passive_cfg: &PassiveTimeoutUnwindConfig,
    max_inventory_hold_ms: u64,
    hold_ms: u64,
    inv_notional_abs_usd: f64,
    min_notional_usd: f64,
    inv_ratio: f64,
    target_inv_ratio: f64,
    directional_enabled: bool,
    unrealized_pnl_usd: f64,
) -> TimeoutUnwindDecision {
    if !inv_notional_abs_usd.is_finite() || inv_notional_abs_usd < min_notional_usd {
        return TimeoutUnwindDecision::None;
    }
    // Check adverse-excursion stop BEFORE hold_ms < max_inventory_hold_ms so fast drawdowns
    // cannot bleed unguarded for the entire hold window (gated on passive_cfg.enabled).
    if passive_cfg.enabled
        && passive_cfg.max_adverse_excursion_bps > 0.0
        && inv_notional_abs_usd > 0.0
        && unrealized_pnl_usd.is_finite()
    {
        let adv_bps = (unrealized_pnl_usd / inv_notional_abs_usd) * 10_000.0;
        if adv_bps.is_finite() && adv_bps <= -passive_cfg.max_adverse_excursion_bps {
            return TimeoutUnwindDecision::EscalateIoc;
        }
    }
    if hold_ms < max_inventory_hold_ms {
        return TimeoutUnwindDecision::None;
    }
    if !passive_cfg.enabled {
        return TimeoutUnwindDecision::EscalateIoc;
    }
    let hard_deadline = max_inventory_hold_ms.saturating_add(passive_cfg.escalate_after_ms);
    if directional_enabled
        && passive_cfg.escalate_after_ms > 0
        && (inv_ratio * target_inv_ratio) > 0.0
        && inv_ratio.abs() <= target_inv_ratio.abs() + 1e-9
        && hold_ms < hard_deadline
    {
        return TimeoutUnwindDecision::None;
    }
    if passive_cfg.escalate_after_ms > 0 && hold_ms >= hard_deadline {
        return TimeoutUnwindDecision::EscalateIoc;
    }
    let age_frac = if passive_cfg.escalate_after_ms > 0 {
        ((hold_ms.saturating_sub(max_inventory_hold_ms) as f64)
            / (passive_cfg.escalate_after_ms as f64))
            .clamp(0.0, 1.0)
    } else {
        0.0
    };
    TimeoutUnwindDecision::Passive {
        extra_skew_bps: passive_cfg.skew_bps * (1.0 + age_frac),
        penny_ticks: passive_cfg.penny_ticks,
    }
}

pub struct TimeoutSkewResult {
    pub passive_unwind_active: bool,
    pub unwind_skew_bps: f64,
    pub unwind_penny_ticks: u32,
    pub skew_bps: f64,
}

#[allow(clippy::too_many_arguments)]
pub fn compute_skew_and_unwind(
    cfg_dir: &DirectionalBiasConfig,
    inv_ratio: f64,
    target_inv_ratio: &mut f64,
    timeout_dec: TimeoutUnwindDecision,
    skew_full_limit_bps: f64,
    as_gamma: f64,
    var_bps2_per_s: f64,
) -> TimeoutSkewResult {
    let (passive_unwind_active, unwind_skew_bps, unwind_penny_ticks) = match timeout_dec {
        TimeoutUnwindDecision::Passive {
            extra_skew_bps,
            penny_ticks,
        } => {
            *target_inv_ratio = 0.0;
            (true, inv_ratio.signum() * extra_skew_bps, penny_ticks)
        }
        _ => (false, 0.0, 0),
    };
    let skew_ratio = if !passive_unwind_active && cfg_dir.max_ratio != 0.0 {
        (inv_ratio - *target_inv_ratio).clamp(-1.5, 1.5)
    } else {
        inv_ratio
    };
    let skew_factor = 0.5 * skew_ratio + 0.5 * skew_ratio * skew_ratio.abs();
    let as_skew_bps = if as_gamma > 0.0 {
        skew_ratio * as_gamma * (1.0 + var_bps2_per_s)
    } else {
        0.0
    };
    TimeoutSkewResult {
        passive_unwind_active,
        unwind_skew_bps,
        unwind_penny_ticks,
        skew_bps: skew_factor * skew_full_limit_bps + as_skew_bps + unwind_skew_bps,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::strategy::queue_priority_mm::{
        InventoryState, MmAction, QueuePriorityMmConfig, QueuePriorityMmEngine, QuoteSide,
        ReferenceBookUpdate, VenueBookUpdate,
    };

    #[test]
    fn directional_bias_respects_warmup_deadband_taper_and_sign_inversion() {
        let mut cfg = DirectionalBiasConfig {
            max_ratio: 0.25,
            fast_tau_ms: 10_000.0,
            slow_tau_ms: 60_000.0,
            scale_bps: 10.0,
            deadband_bps: 2.0,
            vol_taper_start_bps: 1.5,
            vol_taper_full_bps: 3.0,
            dd_taper_loss_frac: 0.25,
        };
        assert!(cfg.validate().is_ok());

        let mut st = DirectionalBiasState::default();
        // Warmup < 60_000ms or < 10 samples => 0.0; stale (None) => 0.0; dt == 0 safe.
        assert_eq!(st.update(&cfg, 0, Some(100.0), 0.5, 0.0, 20.0), 0.0);
        assert_eq!(st.update(&cfg, 0, Some(105.0), 0.5, 0.0, 20.0), 0.0);
        for k in 1..=9 {
            assert_eq!(st.update(&cfg, k * 5_000, Some(100.1), 0.5, 0.0, 20.0), 0.0);
        }
        assert_eq!(st.update(&cfg, 70_000, None, 0.5, 0.0, 20.0), 0.0);

        // Positive jump post-warmup produces positive target bounded by 0.25.
        let pos = st.update(&cfg, 65_000, Some(100.5), 0.5, 0.0, 20.0);
        assert!(pos > 0.0 && pos <= 0.25, "expected (0, 0.25], got {pos}");

        // Outage gap > slow_tau_ms resets warmup and suppresses 2-sample post-outage spikes.
        let mut st_gap = DirectionalBiasState::default();
        assert_eq!(st_gap.update(&cfg, 0, Some(100.0), 0.5, 0.0, 20.0), 0.0);
        assert_eq!(
            st_gap.update(&cfg, 70_000, Some(102.0), 0.5, 0.0, 20.0),
            0.0
        );

        // Vol taper full == start disables taper (returns full bias rather than killing to 0).
        let mut cfg_no_vol_taper = cfg;
        cfg_no_vol_taper.vol_taper_full_bps = cfg.vol_taper_start_bps;
        assert!(st.update(&cfg_no_vol_taper, 65_500, Some(100.5), 5.0, 0.0, 20.0) > 0.0);

        // Vol taper & DD taper each zero out bias when active.
        assert_eq!(st.update(&cfg, 66_000, Some(100.5), 3.0, 0.0, 20.0), 0.0);
        assert_eq!(st.update(&cfg, 67_000, Some(100.5), 0.5, -5.0, 20.0), 0.0);

        // Inverted-sign control produces equal-magnitude opposite sign.
        let mut st_inv = DirectionalBiasState::default();
        cfg.max_ratio = -0.25;
        let _ = st_inv.update(&cfg, 0, Some(100.0), 0.5, 0.0, 20.0);
        for k in 1..=9 {
            let _ = st_inv.update(&cfg, k * 5_000, Some(100.1), 0.5, 0.0, 20.0);
        }
        let neg = st_inv.update(&cfg, 65_000, Some(100.5), 0.5, 0.0, 20.0);
        assert!((neg + pos).abs() < 1e-12, "pos={pos} neg={neg}");
    }

    #[test]
    fn timeout_unwind_handles_sawtooth_cliff_escalation_and_post_only_one_tick_clamp() {
        let pcfg = PassiveTimeoutUnwindConfig {
            enabled: true,
            skew_bps: 4.0,
            escalate_after_ms: 120_000,
            max_adverse_excursion_bps: 30.0,
            penny_ticks: 2,
        };
        // Sawtooth guard: aligned with directional target before escalate_after_ms => None.
        assert_eq!(
            eval_timeout_unwind(&pcfg, 60_000, 90_000, 100.0, 10.0, 0.20, 0.25, true, 0.0),
            TimeoutUnwindDecision::None
        );
        // Directional adverse excursion breaching -max_adverse_excursion_bps MUST still EscalateIoc!
        assert_eq!(
            eval_timeout_unwind(&pcfg, 60_000, 90_000, 100.0, 10.0, 0.20, 0.25, true, -0.35),
            TimeoutUnwindDecision::EscalateIoc
        );
        // escalate_after_ms == 0 never grants indefinite directional immunity.
        let pcfg_no_ext = PassiveTimeoutUnwindConfig {
            escalate_after_ms: 0,
            ..pcfg
        };
        assert_eq!(
            eval_timeout_unwind(
                &pcfg_no_ext,
                60_000,
                90_000,
                100.0,
                10.0,
                0.20,
                0.25,
                true,
                0.0
            ),
            TimeoutUnwindDecision::Passive {
                extra_skew_bps: 4.0,
                penny_ticks: 2,
            }
        );
        // Exceeding target or non-directional => Passive ramp.
        assert!(matches!(
            eval_timeout_unwind(&pcfg, 60_000, 90_000, 100.0, 10.0, 0.20, 0.0, false, 0.0),
            TimeoutUnwindDecision::Passive { .. }
        ));
        // Adverse excursion or hard deadline => EscalateIoc.
        assert_eq!(
            eval_timeout_unwind(&pcfg, 60_000, 90_000, 100.0, 10.0, 0.20, 0.0, false, -0.35),
            TimeoutUnwindDecision::EscalateIoc
        );
        assert_eq!(
            eval_timeout_unwind(&pcfg, 60_000, 180_000, 100.0, 10.0, 0.20, 0.0, false, 0.0),
            TimeoutUnwindDecision::EscalateIoc
        );

        // End-to-end Engine test on 1-tick spread: passive unwind places strictly non-crossing ALO Ask at best_ask, zero IOC!
        let qcfg = QueuePriorityMmConfig {
            tick_size: 0.01,
            max_inventory_hold_ms: 60_000,
            passive_timeout_unwind: pcfg,
            ..Default::default()
        };
        let mut eng = QueuePriorityMmEngine::new(qcfg).expect("engine");
        let book_1tick = VenueBookUpdate {
            bids: vec![(100.00, 5.0)],
            asks: vec![(100.01, 5.0)],
            received_at_ms: 100_000,
            source_ms: Some(100_000),
        };
        let refs = vec![ReferenceBookUpdate {
            venue_id: "rh".into(),
            bid: 100.00,
            ask: 100.01,
            received_at_ms: 100_000,
        }];
        let inv = InventoryState {
            target_qty: 1.0,
            external_net_qty: 0.0,
            inventory_since_ms: Some(1_000),
            realized_pnl_usd: 0.0,
            unrealized_pnl_usd: 0.0,
        };
        let actions = eng.evaluate(Some(&book_1tick), &refs, &[], inv, 100_000);
        assert!(
            !actions
                .iter()
                .any(|a| matches!(a, MmAction::ReduceOnlyIoc { .. })),
            "passive timeout unwind must avoid IOC before deadline: {actions:?}"
        );
        assert!(
            actions.iter().any(|a| matches!(a, MmAction::PlaceAlo { side: QuoteSide::Ask, price, reduce_only: true, .. } if *price >= 100.01 - 1e-9)),
            "1-tick spread must join opposing BBO cleanly without crossing: {actions:?}"
        );
    }

    #[test]
    fn obi_ewma_works_when_directional_bias_off_and_resets_cleanly() {
        let mut st = DirectionalBiasState::default();
        assert_eq!(st.update_obi_ewma(0.75, 1_000, 0.0, 5_000), 0.75);
        assert_eq!(st.update_obi_ewma(f64::NAN, 1_000, 0.0, 5_000), 0.0);

        let v0 = st.update_obi_ewma(0.80, 1_000, 100.0, 5_000);
        assert!((v0 - 0.80).abs() < 1e-12);
        let v1 = st.update_obi_ewma(0.0, 1_050, 100.0, 5_000);
        let expected_v1 = 0.80 * (-0.5_f64).exp();
        assert!((v1 - expected_v1).abs() < 1e-12, "v1={v1}");

        // Outage gap (> 5_000ms) resets to clamped raw_obi (NOT 0.0).
        let v_gap = st.update_obi_ewma(-0.65, 10_000, 100.0, 5_000);
        assert!((v_gap - (-0.65)).abs() < 1e-12);
        // Clock regression also resets cleanly to clamped raw_obi.
        let v_reg = st.update_obi_ewma(1.5, 9_000, 100.0, 5_000);
        assert!((v_reg - 1.0).abs() < 1e-12);

        st.record_obi_veto();
        st.record_markout_cooldown_block();
        assert_eq!(st.obi_veto_blocks(), 1);
        assert_eq!(st.markout_cooldown_blocks(), 1);
    }

    #[test]
    fn adverse_excursion_stop_fires_before_max_hold_only_when_enabled() {
        let pcfg = PassiveTimeoutUnwindConfig {
            enabled: true,
            max_adverse_excursion_bps: 40.0,
            ..Default::default()
        };
        // Hold=5s << 600s, drawdown=-45 bps on $100 notional -> immediate EscalateIoc!
        assert_eq!(
            eval_timeout_unwind(&pcfg, 600_000, 5_000, 100.0, 10.0, 0.25, 0.25, true, -0.45),
            TimeoutUnwindDecision::EscalateIoc
        );
        // Dust below min_notional_usd never triggers IOC.
        assert_eq!(
            eval_timeout_unwind(&pcfg, 600_000, 5_000, 5.0, 10.0, 0.01, 0.0, false, -0.45),
            TimeoutUnwindDecision::None
        );
        // Disabled passive_cfg preserves legacy behavior (does not misfire on calibrator/default).
        let disabled = PassiveTimeoutUnwindConfig {
            enabled: false,
            max_adverse_excursion_bps: 40.0,
            ..Default::default()
        };
        assert_eq!(
            eval_timeout_unwind(
                &disabled, 600_000, 5_000, 100.0, 10.0, 0.25, 0.0, false, -10.0
            ),
            TimeoutUnwindDecision::None
        );
    }
}
