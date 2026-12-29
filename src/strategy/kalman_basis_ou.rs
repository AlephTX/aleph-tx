//! Time-aware OU moment fit over the causal residual ring.
use super::{KalmanBasisFilter, MIN_OU_SUM_XX, StationarityStatus};

impl KalmanBasisFilter {
    /// Estimate causal AR(1) slope `phi` and OU half-life over consecutive residual pairs.
    ///
    /// When residual variance is degenerate (`sum(x_{k-1}^2) <= 1e-12`, e.g., an identically flat
    /// series), the decay rate is unidentifiable; we fail safely to `WarmingUp` (`phi = None`,
    /// `half_life_ms = None`), which blocks new entries without falsely classifying flat
    /// converged equilibrium as a structural break.
    pub(super) fn estimate_ou(&self) -> (Option<f64>, Option<f64>, StationarityStatus) {
        let n = self.ring_len;
        if n < self.config.ou_min_samples || n < 2 {
            return (None, None, StationarityStatus::WarmingUp);
        }

        let w = self.config.ou_window;
        let oldest = (self.ring_head + w - n) % w;

        let mut sum_xx = 0.0_f64;
        let mut sum_xy = 0.0_f64;
        let mut sum_dt = 0.0_f64;
        let mut pair_count = 0usize;
        let mut shortest = f64::INFINITY;
        let mut longest = 0.0_f64;

        for i in 1..n {
            let prev_idx = (oldest + i - 1) % w;
            let curr_idx = (oldest + i) % w;
            let x_prev = self.residuals_bps[prev_idx];
            let x_curr = self.residuals_bps[curr_idx];
            let dt_sec = self.dt_secs[curr_idx];
            if dt_sec > 0.0 && x_prev.is_finite() && x_curr.is_finite() && dt_sec.is_finite() {
                sum_xx += x_prev * x_prev;
                sum_xy += x_prev * x_curr;
                sum_dt += dt_sec;
                shortest = shortest.min(dt_sec);
                longest = longest.max(dt_sec);
                pair_count += 1;
            }
        }

        if pair_count == 0
            || !sum_xx.is_finite()
            || !sum_xy.is_finite()
            || !sum_dt.is_finite()
            || sum_dt <= 0.0
            || sum_xx <= MIN_OU_SUM_XX
        {
            return (None, None, StationarityStatus::WarmingUp);
        }

        let raw = sum_xy / sum_xx;
        let mean_dt_sec = sum_dt / (pair_count as f64);
        let (theta_per_sec, phi) = if raw > 0.0 && raw < 1.0 && shortest < longest {
            // In a noise-free OU process x[i] = x[i-1] exp(-theta * dt[i]).
            // Match sum(x[i-1] * x[i]) directly. Taking log(raw) / mean(dt)
            // would mix exponentials with different intervals and residual weights.
            // The moment decreases monotonically. The two extreme intervals give a
            // bracket even if some intervals carry zero weight.
            let decay = -raw.ln();
            let mut low = decay / longest;
            let mut high = decay / shortest;
            for _ in 0..40 {
                let mid = low.sqrt() * high.sqrt();
                let mut expected = 0.0;
                for i in 1..n {
                    let prev = (oldest + i - 1) % w;
                    let curr = (oldest + i) % w;
                    let x = self.residuals_bps[prev];
                    let dt = self.dt_secs[curr];
                    if dt > 0.0
                        && x.is_finite()
                        && self.residuals_bps[curr].is_finite()
                        && dt.is_finite()
                    {
                        expected += x * x * (-mid * dt).exp();
                    }
                }
                if expected > sum_xy {
                    low = mid;
                } else {
                    high = mid;
                }
            }
            let theta = low + (high - low) * 0.5;
            (theta, (-theta * mean_dt_sec).exp())
        } else {
            (-raw.ln() / mean_dt_sec, raw)
        };
        if !phi.is_finite() || phi <= 0.0 || phi >= self.config.phi_max_stationary {
            return (
                phi.is_finite().then_some(phi),
                None,
                StationarityStatus::NonStationary,
            );
        }

        let half_life_ms = (std::f64::consts::LN_2 / theta_per_sec) * 1000.0;
        if !theta_per_sec.is_finite()
            || theta_per_sec <= 0.0
            || !half_life_ms.is_finite()
            || half_life_ms <= 0.0
        {
            return (Some(phi), None, StationarityStatus::NonStationary);
        }

        (
            Some(phi),
            Some(half_life_ms),
            StationarityStatus::Stationary,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::strategy::kalman_basis::KalmanBasisConfig;

    fn filter() -> KalmanBasisFilter {
        KalmanBasisFilter::new(KalmanBasisConfig {
            ou_window: 8,
            ou_min_samples: 4,
            ..Default::default()
        })
        .unwrap()
    }

    #[test]
    fn exact_ou_decay_at_regular_and_irregular_intervals_survives_rollover() {
        for steps in [[1.0, 1.0], [0.100, 1.900], [1.900, 0.100], [0.001, 2.500]] {
            let mut f = filter();
            let mut x = 8.0;
            f.push_ou_sample(x, 0.);
            for i in 0..23 {
                let dt = steps[i % 2];
                x *= (-std::f64::consts::LN_2 * dt / 5.).exp();
                f.push_ou_sample(x, dt);
                if i >= 2 {
                    let (phi, half, status) = f.estimate_ou();
                    assert_eq!(status, StationarityStatus::Stationary);
                    assert!((half.unwrap() - 5000.).abs() < 1e-5, "{steps:?} {half:?}");
                    let n = (i + 1).min(7);
                    let avg = (i + 1 - n..=i).map(|j| steps[j % 2]).sum::<f64>() / n as f64;
                    assert!((phi.unwrap() - 2.0_f64.powf(-avg / 5.)).abs() < 1e-9);
                }
            }
        }
    }

    #[test]
    fn irregular_degenerate_or_non_decaying_series_never_gets_a_time_stop() {
        for ratio in [-1., 1., 1.01] {
            let mut f = filter();
            for dt in [0., 0.1, 2., 0.1] {
                f.push_ou_sample(0., dt);
            }
            assert_eq!(f.estimate_ou(), (None, None, StationarityStatus::WarmingUp));
            let mut x = 1.;
            for dt in [0.5, 0.1, 1., 0.1] {
                f.push_ou_sample(x, dt);
                x *= ratio;
            }
            let (_, half, status) = f.estimate_ou();
            assert_eq!(status, StationarityStatus::NonStationary);
            assert!(half.is_none());
        }
    }
}
