use crate::strategy::slow_band::SlowBandConfig;
use anyhow::{Result, ensure};

pub(super) fn validate_slow_band_opt(opt: &Option<SlowBandConfig>) -> Result<()> {
    let Some(sb) = opt else {
        return Ok(());
    };
    let all_finite = [
        sb.midline_deadband_bps,
        sb.rth_fallback_band_bps,
        sb.after_hours_fallback_band_bps,
        sb.closed_fallback_band_bps,
        sb.regime_bandwidth_quantile,
        sb.min_kappa_per_min,
        sb.max_half_life_minutes,
        sb.s_score_entry_min,
        sb.s_score_exit_max,
        sb.leung_li_discount_per_min,
        sb.roundtrip_cost_bps,
        sb.mtm_max_drawdown_pct,
        sb.mtm_max_drawdown_usd,
    ]
    .into_iter()
    .all(f64::is_finite);
    ensure!(
        all_finite
            && sb.min_samples > 0
            && sb.window_minutes >= sb.min_samples
            && sb.refresh_interval_ms > 0
            && sb.roundtrip_cost_bps >= 0.0
            && sb.max_half_life_minutes > 0.0,
        "invalid slow_band config"
    );
    Ok(())
}
