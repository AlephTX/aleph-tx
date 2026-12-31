//! Leak-free causal warmup basis-volatility & PSD crisis-correlation calibrator (`Milestone 28A`).
//!
//! Strictly offline, zero network I/O, zero `.unwrap()`/`.expect()`, fail-closed against sealed
//! holdout cohorts (`W22`, `W28`, `W41–W46`), and strictly causal: only observations arriving
//! strictly before `calibration_end_ms <= min_i(cfg[i].window.eval_start_ms)` enter volatility
//! and correlation estimation.

#[path = "basis_replay_risk_calibrator_cli.rs"]
mod cli;
use super::ablation::guard::{
    validate_unsealed_identifier, validate_unsealed_manifest, validate_unsealed_path,
};
use super::*;
use crate::strategy::portfolio_risk::{
    BasisPortfolioCapPlan, BasisPortfolioCapRequest, BasisSymbolInput, CorrMatrixDiagnostics,
    allocate_basis_portfolio_caps, corr_matrix_diagnostics, is_positive_semidefinite,
};
pub use cli::run_portfolio_calibrate_risk_cli_args;
use std::collections::{BTreeMap, HashSet};

const DEFAULT_CALIBRATION_BUCKET_MS: u64 = 60_000;
const MIN_CALIBRATION_BUCKET_MS: u64 = 1_000;
const DEFAULT_CALIBRATION_MIN_SAMPLES: usize = 5;
const DEFAULT_CALIBRATION_MIN_SIGMA_BPS: f64 = 0.10;
const MIN_CORR_DENOM: f64 = 1e-18;
const PSD_BISECT_ITERS: usize = 56;

/// Calibration and risk-budget allocation parameters for [`calibrate_basis_portfolio_risk_from_frames`]
/// and [`calibrate_basis_portfolio_risk_from_manifest_file`].
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct BasisPortfolioRiskCalibrationConfig {
    pub total_cap_usd: f64,
    pub min_symbol_cap_usd: f64,
    pub max_symbol_cap_usd: f64,
    pub clip_fraction: f64,
    pub stress_rho_floor: f64,
    /// Shared causal end-of-bucket aggregation interval (`ms`, default `60_000`, `>= 1_000`).
    pub bucket_ms: u64,
    /// Minimum consecutive-bucket basis diff samples per symbol & pairwise overlap (default `5`, `>= 2`).
    pub min_samples: usize,
    /// Positive volatility floor in bps applied when empirical warmup sigma is tiny/zero (default `0.10`).
    pub min_sigma_bps: f64,
    /// Optional explicit exclusive causal cutoff (`ms`); must be `<= min_i(cfg[i].window.eval_start_ms)`.
    /// Defaults to `min_i(cfg[i].window.eval_start_ms)`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub calibration_end_ms: Option<u64>,
}

impl Default for BasisPortfolioRiskCalibrationConfig {
    fn default() -> Self {
        Self {
            total_cap_usd: 0.0,
            min_symbol_cap_usd: 0.0,
            max_symbol_cap_usd: 0.0,
            clip_fraction: 0.5,
            stress_rho_floor: 0.70,
            bucket_ms: DEFAULT_CALIBRATION_BUCKET_MS,
            min_samples: DEFAULT_CALIBRATION_MIN_SAMPLES,
            min_sigma_bps: DEFAULT_CALIBRATION_MIN_SIGMA_BPS,
            calibration_end_ms: None,
        }
    }
}

impl BasisPortfolioRiskCalibrationConfig {
    pub fn validate(&self, symbol_count: usize) -> Result<()> {
        ensure!(
            symbol_count > 0,
            "risk calibration requires at least one symbol"
        );
        ensure!(
            self.total_cap_usd.is_finite() && self.total_cap_usd > 0.0,
            "total_cap_usd must be positive and finite"
        );
        ensure!(
            self.min_symbol_cap_usd.is_finite() && self.min_symbol_cap_usd >= 0.0,
            "min_symbol_cap_usd must be non-negative and finite"
        );
        ensure!(
            self.max_symbol_cap_usd.is_finite() && self.max_symbol_cap_usd > 0.0,
            "max_symbol_cap_usd must be positive and finite"
        );
        ensure!(
            self.min_symbol_cap_usd <= self.max_symbol_cap_usd,
            "min_symbol_cap_usd ({}) cannot exceed max_symbol_cap_usd ({})",
            self.min_symbol_cap_usd,
            self.max_symbol_cap_usd
        );
        let min_total = (symbol_count as f64) * self.min_symbol_cap_usd;
        ensure!(
            min_total <= self.total_cap_usd + 1e-9,
            "symbol_count * min_symbol_cap_usd ({min_total}) exceeds total_cap_usd ({})",
            self.total_cap_usd
        );
        ensure!(
            self.clip_fraction.is_finite() && self.clip_fraction > 0.0 && self.clip_fraction <= 1.0,
            "clip_fraction must be finite and in (0, 1]"
        );
        ensure!(
            self.stress_rho_floor.is_finite() && (0.0..=1.0).contains(&self.stress_rho_floor),
            "stress_rho_floor must be finite and in [0, 1]"
        );
        ensure!(
            self.bucket_ms >= MIN_CALIBRATION_BUCKET_MS,
            "bucket_ms ({}) must be >= {MIN_CALIBRATION_BUCKET_MS}",
            self.bucket_ms
        );
        ensure!(
            self.min_samples >= 2,
            "min_samples ({}) must be >= 2",
            self.min_samples
        );
        ensure!(
            self.min_sigma_bps.is_finite() && self.min_sigma_bps > 0.0,
            "min_sigma_bps must be positive and finite"
        );
        Ok(())
    }
}

/// Per-symbol causal warmup calibration diagnostics.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SymbolRiskCalibrationStats {
    pub symbol: String,
    pub warmup_start_ms: u64,
    pub valid_frames: u64,
    pub skipped_invalid_frames: u64,
    pub skipped_fx_frames: u64,
    pub populated_buckets: usize,
    pub diff_samples: usize,
    pub raw_sigma_bps: f64,
    pub effective_sigma_bps: f64,
    pub sigma_floored: bool,
}

/// Full leak-free causal warmup risk-calibration output, embedding both the ready-to-wire
/// [`BasisPortfolioCapRequest`] (for `PortfolioReplayManifest::risk_cap_plan` and live
/// `PairPortfolioConfig::risk_cap_plan`) and the pre-solved [`BasisPortfolioCapPlan`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BasisPortfolioRiskCalibrationReport {
    pub cohort_label: String,
    pub symbol_count: usize,
    pub calibration_start_ms: u64,
    pub calibration_end_ms: u64,
    pub effective_bucket_cutoff_ms: u64,
    pub bucket_ms: u64,
    pub min_samples: usize,
    pub min_sigma_bps: f64,
    pub per_symbol_stats: Vec<SymbolRiskCalibrationStats>,
    pub raw_corr_is_psd: bool,
    pub raw_corr_min_eigenvalue: f64,
    pub fallback_pairs_count: usize,
    pub psd_shrinkage_alpha: f64,
    pub corr_diagnostics: CorrMatrixDiagnostics,
    pub request: BasisPortfolioCapRequest,
    pub plan: BasisPortfolioCapPlan,
}

struct SampledSymbolWarmup {
    stats: SymbolRiskCalibrationStats,
    diffs: BTreeMap<u64, f64>,
}

fn sample_std_unbiased(diffs: &BTreeMap<u64, f64>) -> Result<f64> {
    let n = diffs.len();
    ensure!(
        n >= 2,
        "sample standard deviation requires at least 2 diffs"
    );
    let mean = diffs.values().copied().sum::<f64>() / (n as f64);
    let ss: f64 = diffs
        .values()
        .map(|&x| {
            let d = x - mean;
            d * d
        })
        .sum();
    let var = ss / ((n - 1) as f64);
    ensure!(
        var.is_finite() && var >= 0.0,
        "non-finite empirical basis diff variance"
    );
    Ok(var.sqrt())
}

fn sample_symbol_warmup(
    symbol: &str,
    cfg: &BasisReplayConfig,
    stream: &mut BasisTapeStream,
    calibration_start_ms: u64,
    calibration_end_ms: u64,
    effective_bucket_cutoff_ms: u64,
    calib_cfg: &BasisPortfolioRiskCalibrationConfig,
) -> Result<SampledSymbolWarmup> {
    let p_delay = cfg.execution_latency.primary_feed_delay_ms;
    let h_delay = cfg.execution_latency.hedge_feed_delay_ms;
    let max_feed_delay = p_delay.max(h_delay);
    let mut prev_now_ms: Option<u64> = None;
    let mut buckets: BTreeMap<u64, f64> = BTreeMap::new();
    let mut valid_frames = 0_u64;
    let mut skipped_invalid_frames = 0_u64;
    let mut skipped_fx_frames = 0_u64;

    while let Some(frame) = stream.next_frame()? {
        // Strict causal boundary: stop before inspecting any frame at or after calibration_end_ms.
        if frame.now_ms >= calibration_end_ms {
            break;
        }
        if let Some(prev) = prev_now_ms {
            ensure!(
                frame.now_ms >= prev,
                "non-monotonic frame timestamp ({} < {}) during calibration for symbol '{}'",
                frame.now_ms,
                prev,
                symbol
            );
        }
        prev_now_ms = Some(frame.now_ms);

        let visible_ms = frame.now_ms.saturating_add(max_feed_delay);
        if visible_ms < cfg.window.warmup_start_ms || visible_ms >= effective_bucket_cutoff_ms {
            continue;
        }

        if frame.primary.receipt_ms > frame.now_ms
            || frame.hedge.receipt_ms > frame.now_ms
            || frame.primary.receipt_ms.saturating_add(p_delay) >= effective_bucket_cutoff_ms
            || frame.hedge.receipt_ms.saturating_add(h_delay) >= effective_bucket_cutoff_ms
            || frame.primary.source_ms.saturating_add(p_delay) >= effective_bucket_cutoff_ms
            || frame.hedge.source_ms.saturating_add(h_delay) >= effective_bucket_cutoff_ms
            || cfg
                .core
                .book_problem(frame.now_ms, &frame.primary, &frame.hedge)
                .is_some()
        {
            skipped_invalid_frames += 1;
            continue;
        }

        let eval_primary = if cfg.cross_stablecoin_fx.is_some_and(|c| c.enabled) {
            if frame.fx_quote.is_some_and(|q| {
                q.observed_at_ms > frame.now_ms
                    || q.observed_at_ms.saturating_add(max_feed_delay) >= effective_bucket_cutoff_ms
            }) {
                skipped_fx_frames += 1;
                continue;
            }
            let mut fx_res = replay_fx::resolve_frame_fx(cfg, frame.fx_quote, frame.now_ms);
            if fx_res.parity_fallback
                || fx_res.corrupt_fx_fallback
                || fx_res.entry_block_reason.is_some()
            {
                skipped_fx_frames += 1;
                continue;
            }
            let scaled = replay_fx::scale_replay_primary_book(&frame.primary, &mut fx_res);
            if fx_res.corrupt_fx_fallback {
                skipped_fx_frames += 1;
                continue;
            }
            if cfg
                .core
                .book_problem(frame.now_ms, &scaled, &frame.hedge)
                .is_some()
            {
                skipped_invalid_frames += 1;
                continue;
            }
            scaled
        } else {
            std::borrow::Cow::Borrowed(&frame.primary)
        };

        let (Some(p_bid), Some(p_ask), Some(h_bid), Some(h_ask)) = (
            eval_primary.bid_px.to_f64(),
            eval_primary.ask_px.to_f64(),
            frame.hedge.bid_px.to_f64(),
            frame.hedge.ask_px.to_f64(),
        ) else {
            skipped_invalid_frames += 1;
            continue;
        };
        let p_mid = 0.5 * (p_bid + p_ask);
        let h_mid = 0.5 * (h_bid + h_ask);
        if !p_mid.is_finite() || !h_mid.is_finite() || p_mid <= 0.0 || h_mid <= 0.0 {
            skipped_invalid_frames += 1;
            continue;
        }
        let basis_bps = ((p_mid - h_mid) / h_mid) * 10_000.0;
        if !basis_bps.is_finite() {
            skipped_invalid_frames += 1;
            continue;
        }

        let bucket_id = (visible_ms - calibration_start_ms) / calib_cfg.bucket_ms;
        buckets.insert(bucket_id, basis_bps);
        valid_frames += 1;
    }

    // Consecutive-bucket first differences strictly with zero gap forward-fill.
    let mut diffs: BTreeMap<u64, f64> = BTreeMap::new();
    let mut prev_bucket: Option<(u64, f64)> = None;
    for (&bucket_id, &val) in &buckets {
        if let Some((prev_id, prev_val)) = prev_bucket
            && bucket_id == prev_id.saturating_add(1)
        {
            diffs.insert(bucket_id, val - prev_val);
        }
        prev_bucket = Some((bucket_id, val));
    }

    ensure!(
        diffs.len() >= calib_cfg.min_samples,
        "insufficient causal warmup basis diffs for symbol '{}': got {} consecutive diffs ({} populated buckets, {} valid frames), require min_samples={}",
        symbol,
        diffs.len(),
        buckets.len(),
        valid_frames,
        calib_cfg.min_samples
    );

    let raw_sigma_bps = sample_std_unbiased(&diffs)?;
    let sigma_floored = raw_sigma_bps < calib_cfg.min_sigma_bps;
    let effective_sigma_bps = raw_sigma_bps.max(calib_cfg.min_sigma_bps);

    Ok(SampledSymbolWarmup {
        stats: SymbolRiskCalibrationStats {
            symbol: symbol.to_owned(),
            warmup_start_ms: cfg.window.warmup_start_ms,
            valid_frames,
            skipped_invalid_frames,
            skipped_fx_frames,
            populated_buckets: buckets.len(),
            diff_samples: diffs.len(),
            raw_sigma_bps,
            effective_sigma_bps,
            sigma_floored,
        },
        diffs,
    })
}

fn empirical_pairwise_pearson(
    a: &BTreeMap<u64, f64>,
    b: &BTreeMap<u64, f64>,
    min_overlap: usize,
) -> Option<f64> {
    let mut pairs: Vec<(f64, f64)> = Vec::new();
    for (&bucket_id, &va) in a {
        if let Some(&vb) = b.get(&bucket_id) {
            pairs.push((va, vb));
        }
    }
    if pairs.len() < min_overlap {
        return None;
    }
    let n = pairs.len() as f64;
    let mean_a = pairs.iter().map(|(x, _)| *x).sum::<f64>() / n;
    let mean_b = pairs.iter().map(|(_, y)| *y).sum::<f64>() / n;
    let mut sxx = 0.0_f64;
    let mut syy = 0.0_f64;
    let mut sxy = 0.0_f64;
    for (x, y) in pairs {
        let dx = x - mean_a;
        let dy = y - mean_b;
        sxx += dx * dx;
        syy += dy * dy;
        sxy += dx * dy;
    }
    let denom = (sxx * syy).sqrt();
    if !denom.is_finite() || denom <= MIN_CORR_DENOM || !sxy.is_finite() {
        return None;
    }
    Some((sxy / denom).clamp(-1.0, 1.0))
}

fn shrink_corr_toward_identity(corr: &[Vec<f64>], alpha: f64) -> Vec<Vec<f64>> {
    let scale = 1.0 - alpha;
    corr.iter()
        .enumerate()
        .map(|(i, row)| {
            row.iter()
                .enumerate()
                .map(|(j, &v)| {
                    if i == j {
                        1.0
                    } else {
                        (scale * v).clamp(-1.0, 1.0)
                    }
                })
                .collect()
        })
        .collect()
}

#[derive(Debug, Clone, Copy)]
enum CalibrationCutoffPolicy {
    SelfWarmup,
    PriorWindowBefore { target_eval_start_ms: u64 },
}

fn calibrate_with_streams(
    cohort_label: &str,
    manifest: &PortfolioReplayManifest,
    configs: &[BasisReplayConfig],
    streams: &mut [BasisTapeStream],
    calib_cfg: &BasisPortfolioRiskCalibrationConfig,
    policy: CalibrationCutoffPolicy,
) -> Result<BasisPortfolioRiskCalibrationReport> {
    let n = manifest.entries.len();
    calib_cfg.validate(n)?;
    ensure!(
        configs.len() == n && streams.len() == n,
        "manifest entries, configs, and tape streams must have matching lengths"
    );

    let mut seen_syms = HashSet::with_capacity(n);
    for entry in &manifest.entries {
        let sym_upper = entry.symbol.trim().to_ascii_uppercase();
        ensure!(
            !sym_upper.is_empty(),
            "manifest entry symbol must be non-empty"
        );
        ensure!(
            seen_syms.insert(sym_upper.clone()),
            "duplicate case-insensitive manifest symbol '{sym_upper}' cannot be calibrated"
        );
    }

    let calibration_start_ms = configs
        .iter()
        .map(|c| c.window.warmup_start_ms)
        .min()
        .context("configs cannot be empty")?;
    let max_allowed_end_ms = match policy {
        CalibrationCutoffPolicy::SelfWarmup => configs
            .iter()
            .map(|c| c.window.eval_start_ms)
            .min()
            .context("configs cannot be empty")?,
        CalibrationCutoffPolicy::PriorWindowBefore {
            target_eval_start_ms,
        } => {
            let max_prior_drain = configs
                .iter()
                .map(|c| c.window.drain_end_ms)
                .max()
                .context("configs cannot be empty")?;
            ensure!(
                max_prior_drain <= target_eval_start_ms,
                "prior calibration manifest drain_end_ms ({max_prior_drain}) overlaps or exceeds target eval_start_ms ({target_eval_start_ms}); cross-window look-ahead is forbidden"
            );
            configs
                .iter()
                .map(|c| c.window.eval_end_ms)
                .min()
                .context("configs cannot be empty")?
                .min(target_eval_start_ms)
        }
    };
    let calibration_end_ms = match calib_cfg.calibration_end_ms {
        Some(end) => {
            ensure!(
                end <= max_allowed_end_ms,
                "calibration_end_ms ({end}) exceeds causal cutoff ({max_allowed_end_ms}); look-ahead into evaluation window is forbidden"
            );
            end
        }
        None => max_allowed_end_ms,
    };

    for (entry, cfg) in manifest.entries.iter().zip(configs.iter()) {
        ensure!(
            calibration_end_ms > cfg.window.warmup_start_ms,
            "empty causal calibration window for symbol '{}': warmup_start_ms ({}) >= calibration_end_ms ({})",
            entry.symbol,
            cfg.window.warmup_start_ms,
            calibration_end_ms
        );
    }
    let span_ms = calibration_end_ms.saturating_sub(calibration_start_ms);
    let full_buckets = span_ms / calib_cfg.bucket_ms;
    ensure!(
        full_buckets >= 2,
        "causal calibration span ({span_ms} ms) yields only {full_buckets} full buckets of {} ms (need >= 2 for diffs)",
        calib_cfg.bucket_ms
    );
    let effective_bucket_cutoff_ms = calibration_start_ms
        .checked_add(full_buckets.saturating_mul(calib_cfg.bucket_ms))
        .context("effective_bucket_cutoff_ms overflow")?;

    let mut sampled = Vec::with_capacity(n);
    for ((entry, cfg), stream) in manifest
        .entries
        .iter()
        .zip(configs.iter())
        .zip(streams.iter_mut())
    {
        sampled.push(sample_symbol_warmup(
            entry.symbol.trim(),
            cfg,
            stream,
            calibration_start_ms,
            calibration_end_ms,
            effective_bucket_cutoff_ms,
            calib_cfg,
        )?);
    }

    let mut r_raw = vec![vec![0.0_f64; n]; n];
    let mut fallback_pairs_count = 0_usize;
    for i in 0..n {
        r_raw[i][i] = 1.0;
        for j in (i + 1)..n {
            let rho = match empirical_pairwise_pearson(
                &sampled[i].diffs,
                &sampled[j].diffs,
                calib_cfg.min_samples,
            ) {
                Some(v) => v,
                None => {
                    fallback_pairs_count += 1;
                    0.0
                }
            };
            r_raw[i][j] = rho;
            r_raw[j][i] = rho;
        }
    }

    let raw_diag = corr_matrix_diagnostics(&r_raw)
        .map_err(|err| anyhow::anyhow!("empirical correlation matrix diagnostics failed: {err}"))?;
    let raw_corr_is_psd = raw_diag.is_psd;
    let raw_corr_min_eigenvalue = raw_diag.min_eigenvalue;

    let (psd_shrinkage_alpha, final_corr, corr_diagnostics) = if raw_corr_is_psd {
        (0.0, r_raw, raw_diag)
    } else {
        let mut lo = 0.0_f64;
        let mut hi = 1.0_f64;
        for _ in 0..PSD_BISECT_ITERS {
            let mid = 0.5 * (lo + hi);
            let cand = shrink_corr_toward_identity(&r_raw, mid);
            let ok = is_positive_semidefinite(&cand, 0.0)
                .map_err(|err| anyhow::anyhow!("PSD shrinkage check failed: {err}"))?;
            if ok {
                hi = mid;
            } else {
                lo = mid;
            }
        }
        let shrunk = shrink_corr_toward_identity(&r_raw, hi);
        let diag = corr_matrix_diagnostics(&shrunk)
            .map_err(|err| anyhow::anyhow!("shrunk correlation diagnostics failed: {err}"))?;
        ensure!(
            diag.is_psd,
            "shrunk correlation matrix failed PSD verification (min_eigenvalue={:.6e})",
            diag.min_eigenvalue
        );
        (hi, shrunk, diag)
    };

    let per_symbol_stats: Vec<SymbolRiskCalibrationStats> =
        sampled.into_iter().map(|s| s.stats).collect();
    let symbols: Vec<BasisSymbolInput> = per_symbol_stats
        .iter()
        .map(|s| BasisSymbolInput {
            symbol: s.symbol.clone(),
            sigma_bps: s.effective_sigma_bps,
        })
        .collect();
    let request = BasisPortfolioCapRequest {
        total_cap_usd: calib_cfg.total_cap_usd,
        min_symbol_cap_usd: calib_cfg.min_symbol_cap_usd,
        max_symbol_cap_usd: calib_cfg.max_symbol_cap_usd,
        clip_fraction: calib_cfg.clip_fraction,
        stress_rho_floor: calib_cfg.stress_rho_floor,
        symbols,
        corr: final_corr,
    };
    let plan = allocate_basis_portfolio_caps(&request)
        .map_err(|err| anyhow::anyhow!("calibrated risk cap allocation failed: {err}"))?;

    Ok(BasisPortfolioRiskCalibrationReport {
        cohort_label: cohort_label.to_owned(),
        symbol_count: n,
        calibration_start_ms,
        calibration_end_ms,
        effective_bucket_cutoff_ms,
        bucket_ms: calib_cfg.bucket_ms,
        min_samples: calib_cfg.min_samples,
        min_sigma_bps: calib_cfg.min_sigma_bps,
        per_symbol_stats,
        raw_corr_is_psd,
        raw_corr_min_eigenvalue,
        fallback_pairs_count,
        psd_shrinkage_alpha,
        corr_diagnostics,
        request,
        plan,
    })
}

/// Calibrate per-symbol causal warmup basis volatility and PSD empirical correlation from
/// in-memory frame streams strictly prior to `calibration_end_ms <= min_i(eval_start_ms)`.
pub fn calibrate_basis_portfolio_risk_from_frames(
    cohort_label: &str,
    manifest: &PortfolioReplayManifest,
    configs: &[BasisReplayConfig],
    streams: &[Vec<BasisReplayFrame>],
    calib_cfg: &BasisPortfolioRiskCalibrationConfig,
) -> Result<BasisPortfolioRiskCalibrationReport> {
    validate_unsealed_manifest(cohort_label, manifest, None)?;
    manifest.validate()?;
    let (effective_configs, mut iters) =
        prepare_portfolio_streams(manifest, configs, streams.to_vec())?;
    calibrate_with_streams(
        cohort_label,
        manifest,
        &effective_configs,
        &mut iters,
        calib_cfg,
        CalibrationCutoffPolicy::SelfWarmup,
    )
}

fn calibrate_manifest_file_with_policy(
    cohort_label: &str,
    manifest_path: &Path,
    calib_cfg: &BasisPortfolioRiskCalibrationConfig,
    policy: CalibrationCutoffPolicy,
) -> Result<BasisPortfolioRiskCalibrationReport> {
    validate_unsealed_identifier("cohort_label", cohort_label)?;
    validate_unsealed_path("manifest_path", manifest_path)?;
    ensure!(
        manifest_path.is_file(),
        "portfolio manifest '{}' does not exist or is not a file",
        manifest_path.display()
    );
    let raw_manifest = fs::read_to_string(manifest_path)
        .with_context(|| format!("read portfolio manifest '{}'", manifest_path.display()))?;
    let base_manifest: PortfolioReplayManifest =
        serde_json::from_str(&raw_manifest).with_context(|| {
            format!(
                "parse PortfolioReplayManifest '{}'",
                manifest_path.display()
            )
        })?;
    base_manifest.validate()?;
    let base_dir = manifest_path.parent();
    validate_unsealed_manifest(cohort_label, &base_manifest, base_dir)?;

    let mut effective_configs = Vec::with_capacity(base_manifest.entries.len());
    let mut streams = Vec::with_capacity(base_manifest.entries.len());
    for entry in &base_manifest.entries {
        let cfg_path = resolve_manifest_path(base_dir, &entry.config_path);
        ensure!(
            cfg_path.is_file(),
            "config file '{}' for symbol '{}' does not exist",
            cfg_path.display(),
            entry.symbol
        );
        if entry.config_sha256.is_some() {
            let _ = super::dossier::verify_optional_file_sha256(
                &format!("symbol '{}' config_sha256", entry.symbol),
                &cfg_path,
                entry.config_sha256.as_deref(),
            )?;
        }
        let raw_cfg = fs::read_to_string(&cfg_path)
            .with_context(|| format!("read basis config '{}'", cfg_path.display()))?;
        let mut cfg: BasisReplayConfig = serde_json::from_str(&raw_cfg)
            .with_context(|| format!("parse BasisReplayConfig '{}'", cfg_path.display()))?;
        entry.apply_overrides(&mut cfg)?;
        let tape_path = resolve_manifest_path(base_dir, &entry.tape_path);
        if entry.tape_sha256.is_some() {
            let _ = super::dossier::verify_optional_file_sha256(
                &format!("symbol '{}' tape_sha256", entry.symbol),
                &tape_path,
                entry.tape_sha256.as_deref(),
            )?;
        }
        let fallback_ccy =
            same_kernel_helpers::settlement_currencies_from_venue_pair(&entry.venue_pair);
        let stream = BasisTapeStream::open(&tape_path, &cfg, fallback_ccy)?;
        effective_configs.push(cfg);
        streams.push(stream);
    }

    calibrate_with_streams(
        cohort_label,
        &base_manifest,
        &effective_configs,
        &mut streams,
        calib_cfg,
        policy,
    )
}

/// Calibrate per-symbol causal warmup basis volatility and PSD empirical correlation directly
/// from an unsealed on-disk [`PortfolioReplayManifest`] JSON file.
pub fn calibrate_basis_portfolio_risk_from_manifest_file(
    cohort_label: &str,
    manifest_path: &Path,
    calib_cfg: &BasisPortfolioRiskCalibrationConfig,
) -> Result<BasisPortfolioRiskCalibrationReport> {
    calibrate_manifest_file_with_policy(
        cohort_label,
        manifest_path,
        calib_cfg,
        CalibrationCutoffPolicy::SelfWarmup,
    )
}

/// Calibrate from a strictly earlier, non-overlapping on-disk prior-window manifest whose
/// `max_i(drain_end_ms) <= target_eval_start_ms` (`Milestone 29A`).
pub(super) fn calibrate_prior_manifest_file_for_target_eval_start(
    cohort_label: &str,
    prior_manifest_path: &Path,
    target_eval_start_ms: u64,
    calib_cfg: &BasisPortfolioRiskCalibrationConfig,
) -> Result<BasisPortfolioRiskCalibrationReport> {
    calibrate_manifest_file_with_policy(
        cohort_label,
        prior_manifest_path,
        calib_cfg,
        CalibrationCutoffPolicy::PriorWindowBefore {
            target_eval_start_ms,
        },
    )
}
