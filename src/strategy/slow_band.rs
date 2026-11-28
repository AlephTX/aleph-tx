//! WP3 slow-band mean reversion, OU kappa/s-score gating, Leung-Li joint optimal
//! threshold solver, corporate-action/split guard, and MTM equity stop loss.

use crate::strategy::kalman_basis::SessionRegime;
use chrono::{DateTime, NaiveDate, Utc};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, VecDeque};

/// Session bandwidth regime for slow-band mean reversion.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SlowBandRegime {
    UsRth,
    AfterHours,
    Closed,
}

impl From<SessionRegime> for SlowBandRegime {
    fn from(regime: SessionRegime) -> Self {
        match regime {
            SessionRegime::UsRth => Self::UsRth,
            SessionRegime::PreMarket | SessionRegime::PostMarket => Self::AfterHours,
            SessionRegime::OffHours => Self::Closed,
        }
    }
}

/// Configuration for the WP3 slow-band mean-reversion model and risk guards.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SlowBandConfig {
    /// Rolling window for minute-level basis midline in minutes (default 24h = 1440m).
    pub window_minutes: usize,
    /// Minimum minute samples required before allowing new opens (default 60).
    pub min_samples: usize,
    /// Cadence to refresh midline, empirical bandwidths, OU fit, and Leung-Li solver (default 5m).
    pub refresh_interval_ms: i64,
    /// Deadband around the previous midline to suppress churn (< 0.1 bp).
    pub midline_deadband_bps: f64,
    /// Fallback bandwidth (bps) when a regime has fewer empirical samples than `min_regime_samples`.
    pub rth_fallback_band_bps: f64,
    pub after_hours_fallback_band_bps: f64,
    pub closed_fallback_band_bps: f64,
    /// Minimum regime deviation samples before using empirical bandwidth.
    pub min_regime_samples: usize,
    /// Quantile of |basis - midline| per regime used as empirical half-width (e.g. 0.75).
    pub regime_bandwidth_quantile: f64,
    /// Minimum OU mean-reversion speed per minute (kappa > 0) required for new opens.
    pub min_kappa_per_min: f64,
    /// Maximum OU half-life in minutes allowed for new opens.
    pub max_half_life_minutes: f64,
    /// Minimum |s-score| for entry when OU gating is active.
    pub s_score_entry_min: f64,
    /// Maximum |s-score| for exit/mean-reversion completion.
    pub s_score_exit_max: f64,
    /// Continuous-time discount rate per minute used in the Leung-Li joint solver.
    pub leung_li_discount_per_min: f64,
    /// Round-trip transaction cost in bps used in Leung-Li joint optimization.
    pub roundtrip_cost_bps: f64,
    /// Maximum MTM drawdown fraction from peak/start equity before tripping stop loss.
    pub mtm_max_drawdown_pct: f64,
    /// Absolute MTM drawdown USD cap (if > 0) before tripping stop loss.
    pub mtm_max_drawdown_usd: f64,
}

impl Default for SlowBandConfig {
    fn default() -> Self {
        Self {
            window_minutes: 1_440,
            min_samples: 60,
            refresh_interval_ms: 300_000,
            midline_deadband_bps: 0.1,
            rth_fallback_band_bps: 6.0,
            after_hours_fallback_band_bps: 10.0,
            closed_fallback_band_bps: 14.0,
            min_regime_samples: 15,
            regime_bandwidth_quantile: 0.75,
            min_kappa_per_min: 0.005,
            max_half_life_minutes: 240.0,
            s_score_entry_min: 1.5,
            s_score_exit_max: 0.35,
            leung_li_discount_per_min: 0.002,
            roundtrip_cost_bps: 6.3,
            mtm_max_drawdown_pct: 0.03,
            mtm_max_drawdown_usd: 0.0,
        }
    }
}

/// Fitted Avellaneda-Lee Ornstein-Uhlenbeck parameters on the minute basis series.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct OuParameters {
    pub ar1_intercept: f64,
    pub ar1_slope: f64,
    pub kappa_per_min: f64,
    pub half_life_minutes: f64,
    pub equilibrium_bps: f64,
    pub sigma_eq_bps: f64,
}

/// Joint optimal entry/exit basis deviation thresholds from the Leung-Li OU solver.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct LeungLiThresholds {
    /// Optimal exit target above equilibrium (bps).
    pub exit_offset_bps: f64,
    /// Optimal entry threshold deviation below equilibrium (magnitude in bps, positive when entering mean reversion).
    pub entry_offset_bps: f64,
    /// Value of the optimal entry/exit strategy (bps) at entry.
    pub expected_net_value_bps: f64,
}

/// Corporate action / split schedule guard.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CorporateActionGuard {
    pub symbol: String,
    pub action_kind: String,
    /// Epoch ms when split/corporate action announcement takes effect (blocks new opens).
    pub announced_at_ms: i64,
    /// Epoch ms representing close of last trading day before ex-date (forces flat).
    pub force_flat_at_ms: i64,
}

impl CorporateActionGuard {
    /// Construct a split guard forcing flat at `20:55 UTC` (15:55 EST / 16:55 EDT safe pre-close buffer)
    /// on the trading day prior to `ex_date`.
    pub fn split_for_ex_date(
        symbol: impl Into<String>,
        announced_at_ms: i64,
        ex_date: NaiveDate,
        close_hour_utc: u32,
        close_minute_utc: u32,
    ) -> Option<Self> {
        let last_day = ex_date.pred_opt()?;
        let naive_dt = last_day.and_hms_opt(close_hour_utc, close_minute_utc, 0)?;
        let force_flat_at_ms =
            DateTime::<Utc>::from_naive_utc_and_offset(naive_dt, Utc).timestamp_millis();
        Some(Self {
            symbol: symbol.into(),
            action_kind: "split".to_string(),
            announced_at_ms,
            force_flat_at_ms,
        })
    }

    pub fn allows_open(&self, now_ms: i64) -> bool {
        now_ms < self.announced_at_ms
    }

    pub fn force_flat(&self, now_ms: i64) -> bool {
        now_ms >= self.force_flat_at_ms
    }
}

/// Total mark-to-market equity stop loss across both venues.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MtmEquityStopLoss {
    pub start_equity_usd: f64,
    pub peak_equity_usd: f64,
    pub current_equity_usd: f64,
    pub max_drawdown_pct: f64,
    pub max_drawdown_usd: f64,
    pub breached: bool,
    pub breach_reason: Option<String>,
}

impl MtmEquityStopLoss {
    pub fn new(start_equity_usd: f64, max_drawdown_pct: f64, max_drawdown_usd: f64) -> Self {
        let eq = start_equity_usd.max(0.0);
        Self {
            start_equity_usd: eq,
            peak_equity_usd: eq,
            current_equity_usd: eq,
            max_drawdown_pct: max_drawdown_pct.max(0.0),
            max_drawdown_usd: max_drawdown_usd.max(0.0),
            breached: false,
            breach_reason: None,
        }
    }

    /// Update total equity (`arcus_equity_usd + hl_equity_usd` including unrealized MTM).
    /// Returns `true` if the stop loss is tripped (sticky once breached).
    pub fn update_total_equity(&mut self, total_mtm_equity_usd: f64) -> bool {
        if !total_mtm_equity_usd.is_finite() {
            self.breached = true;
            self.breach_reason = Some("non_finite_mtm_equity".to_string());
            return true;
        }
        self.current_equity_usd = total_mtm_equity_usd;
        if total_mtm_equity_usd > self.peak_equity_usd {
            self.peak_equity_usd = total_mtm_equity_usd;
        }
        if self.breached {
            return true;
        }
        let drawdown_usd = (self.peak_equity_usd - total_mtm_equity_usd).max(0.0);
        let pct_limit_usd = if self.peak_equity_usd > 0.0 && self.max_drawdown_pct > 0.0 {
            self.peak_equity_usd * self.max_drawdown_pct
        } else {
            f64::INFINITY
        };
        let abs_limit_usd = if self.max_drawdown_usd > 0.0 {
            self.max_drawdown_usd
        } else {
            f64::INFINITY
        };
        if drawdown_usd >= pct_limit_usd || drawdown_usd >= abs_limit_usd {
            self.breached = true;
            self.breach_reason = Some(format!(
                "mtm_equity_stop_loss drawdown_usd={drawdown_usd:.4} peak={:.4} current={:.4}",
                self.peak_equity_usd, total_mtm_equity_usd
            ));
        }
        self.breached
    }
}

/// Snapshot decision produced by [`SlowBandTracker::evaluate`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SlowBandDecision {
    pub sample_count: usize,
    pub midline_bps: f64,
    pub regime: SlowBandRegime,
    pub bandwidth_bps: f64,
    pub s_score: Option<f64>,
    pub ou: Option<OuParameters>,
    pub leung_li: Option<LeungLiThresholds>,
    pub allows_open: bool,
    pub force_flat: bool,
    pub reason: String,
}

#[derive(Debug, Clone, Copy)]
struct MinuteSample {
    minute_bucket: i64,
    basis_bps: f64,
    regime: SlowBandRegime,
}

/// Stateful minute-level slow-band mean-reversion estimator and gatekeeper.
#[derive(Debug, Clone)]
pub struct SlowBandTracker {
    cfg: SlowBandConfig,
    samples: VecDeque<MinuteSample>,
    regime_abs_devs: BTreeMap<SlowBandRegime, VecDeque<f64>>,
    midline_bps: f64,
    last_refresh_ms: Option<i64>,
    cached_ou: Option<OuParameters>,
    cached_leung_li: Option<LeungLiThresholds>,
    cached_bandwidths: BTreeMap<SlowBandRegime, f64>,
}

impl SlowBandTracker {
    pub fn new(cfg: SlowBandConfig) -> Self {
        let mut cached_bandwidths = BTreeMap::new();
        cached_bandwidths.insert(SlowBandRegime::UsRth, cfg.rth_fallback_band_bps);
        cached_bandwidths.insert(
            SlowBandRegime::AfterHours,
            cfg.after_hours_fallback_band_bps,
        );
        cached_bandwidths.insert(SlowBandRegime::Closed, cfg.closed_fallback_band_bps);
        Self {
            cfg,
            samples: VecDeque::new(),
            regime_abs_devs: BTreeMap::new(),
            midline_bps: 0.0,
            last_refresh_ms: None,
            cached_ou: None,
            cached_leung_li: None,
            cached_bandwidths,
        }
    }

    pub fn sample_count(&self) -> usize {
        self.samples.len()
    }

    pub fn midline_bps(&self) -> f64 {
        self.midline_bps
    }

    pub fn bandwidth_for(&self, regime: SlowBandRegime) -> f64 {
        self.cached_bandwidths
            .get(&regime)
            .copied()
            .unwrap_or_else(|| self.fallback_band(regime))
    }

    pub fn cached_ou(&self) -> Option<OuParameters> {
        self.cached_ou
    }

    pub fn cached_leung_li(&self) -> Option<LeungLiThresholds> {
        self.cached_leung_li
    }

    fn fallback_band(&self, regime: SlowBandRegime) -> f64 {
        match regime {
            SlowBandRegime::UsRth => self.cfg.rth_fallback_band_bps,
            SlowBandRegime::AfterHours => self.cfg.after_hours_fallback_band_bps,
            SlowBandRegime::Closed => self.cfg.closed_fallback_band_bps,
        }
    }

    /// Record a basis observation at `now_ms`, collapsing observations into 1-minute buckets
    /// and refreshing rolling median / OU / Leung-Li thresholds at most every `refresh_interval_ms`.
    pub fn observe(&mut self, now_ms: i64, basis_bps: f64, session_regime: SessionRegime) {
        if !basis_bps.is_finite() {
            return;
        }
        let minute_bucket = now_ms.div_euclid(60_000);
        let regime = SlowBandRegime::from(session_regime);
        if let Some(last) = self.samples.back_mut() {
            if minute_bucket == last.minute_bucket {
                last.basis_bps = basis_bps;
                last.regime = regime;
            } else if minute_bucket > last.minute_bucket {
                self.samples.push_back(MinuteSample {
                    minute_bucket,
                    basis_bps,
                    regime,
                });
            }
        } else {
            self.samples.push_back(MinuteSample {
                minute_bucket,
                basis_bps,
                regime,
            });
        }
        while self.samples.len() > self.cfg.window_minutes {
            self.samples.pop_front();
        }
        let abs_dev = (basis_bps - self.midline_bps).abs();
        let dev_queue = self.regime_abs_devs.entry(regime).or_default();
        dev_queue.push_back(abs_dev);
        while dev_queue.len() > self.cfg.window_minutes {
            dev_queue.pop_front();
        }

        let should_refresh = match self.last_refresh_ms {
            None => true,
            Some(prev) => now_ms.saturating_sub(prev) >= self.cfg.refresh_interval_ms,
        };
        if should_refresh {
            self.refresh_models(now_ms);
        }
    }

    /// Force an immediate refresh of the rolling median midline, regime bandwidths,
    /// OU parameters, and Leung-Li joint solver.
    pub fn refresh_models(&mut self, now_ms: i64) {
        self.last_refresh_ms = Some(now_ms);
        if self.samples.is_empty() {
            return;
        }
        let mut vals: Vec<f64> = self.samples.iter().map(|s| s.basis_bps).collect();
        let candidate_mid = median_in_place(&mut vals);
        if (candidate_mid - self.midline_bps).abs() >= self.cfg.midline_deadband_bps
            || self.samples.len() <= 1
        {
            self.midline_bps = candidate_mid;
        }

        for regime in [
            SlowBandRegime::UsRth,
            SlowBandRegime::AfterHours,
            SlowBandRegime::Closed,
        ] {
            let empirical = self
                .samples
                .iter()
                .filter(|s| s.regime == regime)
                .map(|s| (s.basis_bps - self.midline_bps).abs())
                .collect::<Vec<_>>();
            let band = if empirical.len() >= self.cfg.min_regime_samples {
                let mut sorted = empirical;
                quantile_in_place(&mut sorted, self.cfg.regime_bandwidth_quantile)
                    .max(self.cfg.midline_deadband_bps)
            } else {
                self.fallback_band(regime)
            };
            self.cached_bandwidths.insert(regime, band);
        }

        let series: Vec<f64> = self.samples.iter().map(|s| s.basis_bps).collect();
        self.cached_ou = estimate_ou_ar1(&series);
        self.cached_leung_li = self.cached_ou.and_then(|ou| {
            if ou.kappa_per_min > 0.0 && ou.sigma_eq_bps > 0.0 {
                let sigma_ou = ou.sigma_eq_bps * (2.0 * ou.kappa_per_min).sqrt();
                Some(solve_leung_li_joint(
                    ou.kappa_per_min,
                    sigma_ou,
                    self.cfg.leung_li_discount_per_min,
                    self.cfg.roundtrip_cost_bps,
                ))
            } else {
                None
            }
        });
    }

    /// Evaluate slow-band mean reversion gating at `now_ms`.
    pub fn evaluate(
        &self,
        now_ms: i64,
        current_basis_bps: f64,
        session_regime: SessionRegime,
        corp_action: Option<&CorporateActionGuard>,
        mtm_stop: Option<&MtmEquityStopLoss>,
    ) -> SlowBandDecision {
        let regime = SlowBandRegime::from(session_regime);
        let bandwidth_bps = self.bandwidth_for(regime);
        let s_score = self.cached_ou.and_then(|ou| {
            (ou.sigma_eq_bps > 1e-6)
                .then_some((current_basis_bps - self.midline_bps) / ou.sigma_eq_bps)
        });

        if let Some(stop) = mtm_stop
            && stop.breached
        {
            return SlowBandDecision {
                sample_count: self.samples.len(),
                midline_bps: self.midline_bps,
                regime,
                bandwidth_bps,
                s_score,
                ou: self.cached_ou,
                leung_li: self.cached_leung_li,
                allows_open: false,
                force_flat: true,
                reason: stop
                    .breach_reason
                    .clone()
                    .unwrap_or_else(|| "mtm_equity_stop_loss".to_string()),
            };
        }

        if let Some(guard) = corp_action {
            if guard.force_flat(now_ms) {
                return SlowBandDecision {
                    sample_count: self.samples.len(),
                    midline_bps: self.midline_bps,
                    regime,
                    bandwidth_bps,
                    s_score,
                    ou: self.cached_ou,
                    leung_li: self.cached_leung_li,
                    allows_open: false,
                    force_flat: true,
                    reason: format!("corporate_action_force_flat:{}", guard.symbol),
                };
            }
            if !guard.allows_open(now_ms) {
                return SlowBandDecision {
                    sample_count: self.samples.len(),
                    midline_bps: self.midline_bps,
                    regime,
                    bandwidth_bps,
                    s_score,
                    ou: self.cached_ou,
                    leung_li: self.cached_leung_li,
                    allows_open: false,
                    force_flat: false,
                    reason: format!("corporate_action_open_halted:{}", guard.symbol),
                };
            }
        }

        if self.samples.len() < self.cfg.min_samples {
            return SlowBandDecision {
                sample_count: self.samples.len(),
                midline_bps: self.midline_bps,
                regime,
                bandwidth_bps,
                s_score,
                ou: self.cached_ou,
                leung_li: self.cached_leung_li,
                allows_open: false,
                force_flat: false,
                reason: "slow_band_warmup_exit_only".to_string(),
            };
        }

        let Some(ou) = self.cached_ou else {
            return SlowBandDecision {
                sample_count: self.samples.len(),
                midline_bps: self.midline_bps,
                regime,
                bandwidth_bps,
                s_score,
                ou: None,
                leung_li: self.cached_leung_li,
                allows_open: false,
                force_flat: false,
                reason: "ou_not_stationary".to_string(),
            };
        };
        if ou.kappa_per_min < self.cfg.min_kappa_per_min
            || ou.half_life_minutes > self.cfg.max_half_life_minutes
        {
            return SlowBandDecision {
                sample_count: self.samples.len(),
                midline_bps: self.midline_bps,
                regime,
                bandwidth_bps,
                s_score,
                ou: Some(ou),
                leung_li: self.cached_leung_li,
                allows_open: false,
                force_flat: false,
                reason: "ou_kappa_too_slow".to_string(),
            };
        }

        let abs_s = s_score.map(f64::abs).unwrap_or(0.0);
        let dev = (current_basis_bps - self.midline_bps).abs();
        let entry_band = self
            .cached_leung_li
            .map(|ll| bandwidth_bps.max(ll.entry_offset_bps))
            .unwrap_or(bandwidth_bps);
        let allows_open = abs_s >= self.cfg.s_score_entry_min && dev >= entry_band;
        let reason = if allows_open {
            "slow_band_entry_ready"
        } else if abs_s < self.cfg.s_score_entry_min {
            "ou_s_score_below_entry"
        } else {
            "within_regime_bandwidth"
        };

        SlowBandDecision {
            sample_count: self.samples.len(),
            midline_bps: self.midline_bps,
            regime,
            bandwidth_bps,
            s_score,
            ou: Some(ou),
            leung_li: self.cached_leung_li,
            allows_open,
            force_flat: false,
            reason: reason.to_string(),
        }
    }
}

/// Avellaneda-Lee discrete AR(1) OLS fit `x_{t} = a + b * x_{t-1} + eps_t`.
pub fn estimate_ou_ar1(series: &[f64]) -> Option<OuParameters> {
    if series.len() < 10 {
        return None;
    }
    let n = (series.len() - 1) as f64;
    let mut sum_x = 0.0;
    let mut sum_y = 0.0;
    for pair in series.windows(2) {
        sum_x += pair[0];
        sum_y += pair[1];
    }
    let mean_x = sum_x / n;
    let mean_y = sum_y / n;
    let mut sxx = 0.0;
    let mut sxy = 0.0;
    for pair in series.windows(2) {
        let dx = pair[0] - mean_x;
        let dy = pair[1] - mean_y;
        sxx += dx * dx;
        sxy += dx * dy;
    }
    if sxx <= 1e-12 {
        return None;
    }
    let b = sxy / sxx;
    if !(0.0001..0.9999).contains(&b) {
        return None;
    }
    let a = mean_y - b * mean_x;
    let mut sse = 0.0;
    for pair in series.windows(2) {
        let resid = pair[1] - (a + b * pair[0]);
        sse += resid * resid;
    }
    let var_eps = (sse / (n - 2.0).max(1.0)).max(1e-12);
    let sigma_eq_bps = (var_eps / (1.0 - b * b)).sqrt();
    let kappa_per_min = -b.ln();
    let half_life_minutes = std::f64::consts::LN_2 / kappa_per_min;
    let equilibrium_bps = a / (1.0 - b);
    Some(OuParameters {
        ar1_intercept: a,
        ar1_slope: b,
        kappa_per_min,
        half_life_minutes,
        equilibrium_bps,
        sigma_eq_bps,
    })
}

/// Leung-Li (2015) OU Laplace-transform eigenfunction $F(x) = \int_0^\infty u^{\rho - 1} e^{y u - u^2/2} du$
/// in dimensionless units $y = \sqrt{2\mu} x / \sigma$ and $\rho = r / \mu$.
fn ou_fundamental_f(y: f64, rho: f64) -> f64 {
    // Variable substitution u = t^2 compresses the integrable u^(rho-1) singularity near 0.
    // Integral = 2 * \int_0^{U_max} t^(2*rho - 1) exp(y * t^2 - t^4 / 2) dt
    let u_max = (y.max(0.0) + 8.0).clamp(6.0, 14.0);
    let t_max = u_max.sqrt();
    let steps: usize = 128;
    let h = t_max / steps as f64;
    let mut acc = 0.0;
    for i in 1..steps {
        let t = i as f64 * h;
        let t2 = t * t;
        let weight = if i % 2 == 0 { 2.0 } else { 4.0 };
        let val = t.powf(2.0 * rho - 1.0) * (y * t2 - 0.5 * t2 * t2).exp();
        if val.is_finite() {
            acc += weight * val;
        }
    }
    let end_t2 = t_max * t_max;
    let end_val = t_max.powf(2.0 * rho - 1.0) * (y * end_t2 - 0.5 * end_t2 * end_t2).exp();
    if end_val.is_finite() {
        acc += end_val;
    }
    (2.0 * (h / 3.0) * acc).max(1e-18)
}

/// Numerical Leung-Li joint optimal entry/exit solver around equilibrium `0` (in bps).
///
/// Solves:
/// 1) Optimal liquidation level `d* > c_exit` maximizing `(d - c_exit) / F(scale * d)`.
/// 2) Optimal entry level `b* < d*` maximizing `(V(b) - b - c_entry) / F(-scale * b)`,
///    where `V(b) = ((d* - c_exit) / F(scale * d*)) * F(scale * b)`.
pub fn solve_leung_li_joint(
    kappa_per_min: f64,
    sigma_bps_per_sqrt_min: f64,
    discount_per_min: f64,
    roundtrip_cost_bps: f64,
) -> LeungLiThresholds {
    let kappa = kappa_per_min.max(1e-5);
    let sigma = sigma_bps_per_sqrt_min.max(1e-4);
    let r = discount_per_min.max(1e-5);
    let rho = (r / kappa).clamp(0.02, 5.0);
    let scale = (2.0 * kappa).sqrt() / sigma;
    let c_leg = (roundtrip_cost_bps * 0.5).max(0.0);
    let eq_std = 1.0 / scale;
    let span = (eq_std * 5.0).max(c_leg + 15.0);

    // 1. Optimal exit threshold d* above c_leg.
    let mut best_d = c_leg + eq_std;
    let mut best_ratio = f64::NEG_INFINITY;
    let n_grid = 240;
    for i in 1..=n_grid {
        let d = c_leg + span * (i as f64 / n_grid as f64);
        let y = (scale * d).clamp(-5.5, 5.5);
        let ratio = (d - c_leg) / ou_fundamental_f(y, rho);
        if ratio > best_ratio {
            best_ratio = ratio;
            best_d = d;
        }
    }
    // Golden-section polish around best_d.
    let mut lo = (best_d - span / n_grid as f64).max(c_leg + 1e-4);
    let mut hi = best_d + span / n_grid as f64;
    let inv_phi = (5.0_f64.sqrt() - 1.0) * 0.5;
    for _ in 0..24 {
        let x1 = hi - inv_phi * (hi - lo);
        let x2 = lo + inv_phi * (hi - lo);
        let v1 = (x1 - c_leg) / ou_fundamental_f((scale * x1).clamp(-5.5, 5.5), rho);
        let v2 = (x2 - c_leg) / ou_fundamental_f((scale * x2).clamp(-5.5, 5.5), rho);
        if v1 < v2 {
            lo = x1;
        } else {
            hi = x2;
        }
    }
    let exit_offset_bps = 0.5 * (lo + hi);
    let f_exit = ou_fundamental_f((scale * exit_offset_bps).clamp(-5.5, 5.5), rho);
    let value_coeff = ((exit_offset_bps - c_leg) / f_exit).max(0.0);

    // 2. Optimal entry threshold b* < exit_offset_bps - c_leg.
    let b_min = -span;
    let b_max = exit_offset_bps - c_leg - 1e-4;
    let mut best_b = -(c_leg + eq_std);
    let mut best_entry_obj = 0.0;
    if b_max > b_min {
        for i in 0..=n_grid {
            let b = b_min + (b_max - b_min) * (i as f64 / n_grid as f64);
            let f_b = ou_fundamental_f((scale * b).clamp(-5.5, 5.5), rho);
            let v_b = value_coeff * f_b;
            let surplus = v_b - b - c_leg;
            if surplus > 0.0 {
                let g_b = ou_fundamental_f((-scale * b).clamp(-5.5, 5.5), rho);
                let obj = surplus / g_b;
                if obj > best_entry_obj {
                    best_entry_obj = obj;
                    best_b = b;
                }
            }
        }
    }

    LeungLiThresholds {
        exit_offset_bps,
        entry_offset_bps: (-best_b).max(c_leg),
        expected_net_value_bps: best_entry_obj.max(0.0),
    }
}

fn median_in_place(values: &mut [f64]) -> f64 {
    quantile_in_place(values, 0.5)
}

fn quantile_in_place(values: &mut [f64], q: f64) -> f64 {
    if values.is_empty() {
        return 0.0;
    }
    values.sort_by(|a, b| a.total_cmp(b));
    let clamped = q.clamp(0.0, 1.0);
    let idx = clamped * (values.len() - 1) as f64;
    let lo = idx.floor() as usize;
    let hi = idx.ceil() as usize;
    let frac = idx - lo as f64;
    values[lo] * (1.0 - frac) + values[hi] * frac
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rolling_median_requires_60_samples_enforces_deadband_and_adapts_by_regime() {
        let mut tracker = SlowBandTracker::new(SlowBandConfig {
            window_minutes: 1_440,
            min_samples: 60,
            refresh_interval_ms: 300_000,
            midline_deadband_bps: 0.1,
            min_regime_samples: 15,
            ..SlowBandConfig::default()
        });
        let t0 = 1_700_000_040_000_i64;
        // 59 minutes -> warmup (exit-only, no opens)
        for m in 0..59 {
            let oscillation = if m % 2 == 0 { 2.0 } else { -2.0 };
            tracker.observe(t0 + m * 60_000, 10.0 + oscillation, SessionRegime::UsRth);
        }
        let d59 = tracker.evaluate(t0 + 58 * 60_000, 25.0, SessionRegime::UsRth, None, None);
        assert_eq!(d59.sample_count, 59);
        assert!(!d59.allows_open);
        assert_eq!(d59.reason, "slow_band_warmup_exit_only");

        // Feed stationary AR(1)-like reverting path beyond 60 samples across RTH vs Closed.
        let mut x = 10.0;
        for m in 59..140 {
            let regime = if m < 100 {
                SessionRegime::UsRth
            } else {
                SessionRegime::OffHours
            };
            let shock = if m % 2 == 0 { 4.0 } else { -4.0 };
            x = 10.0
                + 0.72 * (x - 10.0)
                + shock
                    * if regime == SessionRegime::OffHours {
                        2.5
                    } else {
                        1.0
                    };
            tracker.observe(t0 + m * 60_000, x, regime);
        }
        tracker.refresh_models(t0 + 140 * 60_000);
        assert!(tracker.sample_count() >= 60);
        // Closed regime saw larger deviations than US RTH.
        assert!(
            tracker.bandwidth_for(SlowBandRegime::Closed)
                > tracker.bandwidth_for(SlowBandRegime::UsRth)
        );
        // Deadband preserves midline if candidate delta < 0.1 bp.
        let before_mid = tracker.midline_bps();
        tracker.observe(t0 + 140 * 60_000, before_mid + 0.02, SessionRegime::UsRth);
        tracker.refresh_models(t0 + 145 * 60_000);
        assert!((tracker.midline_bps() - before_mid).abs() < 0.15);
    }

    #[test]
    fn leung_li_joint_solver_is_monotone_in_transaction_cost_and_positive_margin() {
        let low_cost = solve_leung_li_joint(0.05, 1.5, 0.002, 2.0);
        let high_cost = solve_leung_li_joint(0.05, 1.5, 0.002, 10.0);
        assert!(low_cost.exit_offset_bps > 1.0);
        assert!(low_cost.entry_offset_bps >= 1.0);
        assert!(high_cost.entry_offset_bps > low_cost.entry_offset_bps);
        assert!(high_cost.exit_offset_bps > low_cost.exit_offset_bps);
    }

    #[test]
    fn corporate_action_and_mtm_stop_loss_enforce_halt_and_force_flat() {
        let mut tracker = SlowBandTracker::new(SlowBandConfig {
            min_samples: 10,
            ..SlowBandConfig::default()
        });
        let base_ms = 1_700_000_000_000_i64;
        for i in 0..25 {
            let val = if i % 2 == 0 { 5.0 } else { -5.0 };
            tracker.observe(base_ms + i * 60_000, val, SessionRegime::UsRth);
        }
        tracker.refresh_models(base_ms + 25 * 60_000);

        let ex_date = NaiveDate::from_ymd_opt(2026, 12, 10).unwrap();
        let announced_ms = DateTime::<Utc>::from_naive_utc_and_offset(
            NaiveDate::from_ymd_opt(2026, 12, 8)
                .unwrap()
                .and_hms_opt(12, 0, 0)
                .unwrap(),
            Utc,
        )
        .timestamp_millis();
        let guard =
            CorporateActionGuard::split_for_ex_date("NVDA", announced_ms, ex_date, 20, 55).unwrap();

        let after_announce = announced_ms + 60_000;
        let dec_open_halt = tracker.evaluate(
            after_announce,
            30.0,
            SessionRegime::UsRth,
            Some(&guard),
            None,
        );
        assert!(!dec_open_halt.allows_open);
        assert!(!dec_open_halt.force_flat);

        let before_ex_close = guard.force_flat_at_ms + 1_000;
        let dec_flat = tracker.evaluate(
            before_ex_close,
            30.0,
            SessionRegime::UsRth,
            Some(&guard),
            None,
        );
        assert!(!dec_flat.allows_open);
        assert!(dec_flat.force_flat);

        let mut mtm = MtmEquityStopLoss::new(10_000.0, 0.03, 0.0);
        assert!(!mtm.update_total_equity(10_500.0));
        assert!(mtm.update_total_equity(10_180.0)); // 320 / 10500 = 3.047% >= 3%
        let dec_mtm = tracker.evaluate(
            announced_ms - 60_000,
            30.0,
            SessionRegime::UsRth,
            Some(&guard),
            Some(&mtm),
        );
        assert!(!dec_mtm.allows_open);
        assert!(dec_mtm.force_flat);
    }
}
