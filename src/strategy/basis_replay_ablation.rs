//! Deterministic offline M19–M25 multi-feature ablation matrix & dual-kernel (`Legacy` vs
//! `SameKernel`) parity harness (`Milestone 25B`).
//!
//! Strictly offline, zero network I/O, zero `.unwrap()`/`.expect()`, and fail-closed against
//! sealed holdout cohorts (`W22`, `W28`, `W41–W46`) across labels, raw paths, and canonicalized
//! filesystem paths.

use super::*;
use crate::strategy::basis_funding_ranking::{
    FundingCarryRankingConfig, ImminentFundingExitConfig,
};
use crate::strategy::basis_rotation::{CapRotationConfig, RotationAttributionSummary};
use std::fmt::Write as _;

const SEALED_HOLDOUT_WINDOWS: [u32; 8] = [22, 28, 41, 42, 43, 44, 45, 46];

fn is_sealed_window(n: u32) -> bool {
    SEALED_HOLDOUT_WINDOWS.contains(&n)
}

fn parse_u32_prefix(bytes: &[u8], start: usize) -> Option<(u32, usize)> {
    let mut i = start;
    let mut val: u32 = 0;
    let mut digits = 0_usize;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        val = val
            .saturating_mul(10)
            .saturating_add(u32::from(bytes[i] - b'0'));
        i += 1;
        digits += 1;
    }
    (digits > 0).then_some((val, i))
}

fn find_sealed_holdout_token(text: &str) -> Option<u32> {
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let is_w = bytes[i] == b'w' || bytes[i] == b'W';
        let boundary_before = i == 0 || !bytes[i - 1].is_ascii_alphanumeric();
        if is_w
            && boundary_before
            && let Some((start_w, mut end)) = parse_u32_prefix(bytes, i + 1)
        {
            let boundary_after = end == bytes.len() || !bytes[end].is_ascii_digit();
            if boundary_after {
                if is_sealed_window(start_w) {
                    return Some(start_w);
                }
                // Check explicit range connectors: `-`, `..`, `to`/`TO`, UTF-8 en-dash, em-dash.
                let range_next = if bytes.get(end) == Some(&b'-') {
                    Some(end + 1)
                } else if bytes.get(end..end + 2) == Some(b"..")
                    || bytes
                        .get(end..end + 2)
                        .is_some_and(|s| s.eq_ignore_ascii_case(b"to"))
                {
                    Some(end + 2)
                } else if bytes.get(end..end + 3) == Some(&[0xE2, 0x80, 0x93])
                    || bytes.get(end..end + 3) == Some(&[0xE2, 0x80, 0x94])
                {
                    Some(end + 3)
                } else {
                    None
                };
                if let Some(mut rhs) = range_next {
                    if matches!(bytes.get(rhs), Some(b'w' | b'W')) {
                        rhs += 1;
                    }
                    if let Some((end_w, rhs_end)) = parse_u32_prefix(bytes, rhs)
                        && (rhs_end == bytes.len() || !bytes[rhs_end].is_ascii_digit())
                    {
                        let lo = start_w.min(end_w);
                        let hi = start_w.max(end_w);
                        if let Some(&hit) =
                            SEALED_HOLDOUT_WINDOWS.iter().find(|&&w| w >= lo && w <= hi)
                        {
                            return Some(hit);
                        }
                        end = rhs_end;
                    }
                }
            }
            i = end;
            continue;
        }
        i += 1;
    }
    None
}

/// Reject any cohort label or path referencing sealed holdout windows (`W22`, `W28`, `W41–W46`).
pub fn validate_unsealed_identifier(kind: &str, text: &str) -> Result<()> {
    ensure!(!text.trim().is_empty(), "{kind} must be non-empty");
    if let Some(w) = find_sealed_holdout_token(text) {
        anyhow::bail!(
            "refusing sealed holdout window W{w} in {kind} '{text}' (W22, W28, W41-W46 are strictly sealed)"
        );
    }
    Ok(())
}

fn validate_unsealed_path(kind: &str, path: &Path) -> Result<()> {
    let raw = path.to_string_lossy();
    if !raw.trim().is_empty() {
        validate_unsealed_identifier(kind, &raw)?;
    }
    if path.exists() {
        let canon = fs::canonicalize(path)
            .with_context(|| format!("canonicalize {kind} '{}'", path.display()))?;
        validate_unsealed_identifier(kind, &canon.to_string_lossy())?;
    }
    Ok(())
}

/// Enforce unsealed-cohort governance across `cohort_label` and all manifest symbol/config/tape paths.
pub fn validate_unsealed_manifest(
    cohort_label: &str,
    manifest: &PortfolioReplayManifest,
    base_dir: Option<&Path>,
) -> Result<()> {
    validate_unsealed_identifier("cohort_label", cohort_label)?;
    for entry in &manifest.entries {
        validate_unsealed_identifier("manifest symbol", &entry.symbol)?;
        if !entry.config_path.as_os_str().is_empty() {
            let resolved = resolve_manifest_path(base_dir, &entry.config_path);
            validate_unsealed_path("manifest config_path", &resolved)?;
        }
        if !entry.tape_path.as_os_str().is_empty() {
            let resolved = resolve_manifest_path(base_dir, &entry.tape_path);
            validate_unsealed_path("manifest tape_path", &resolved)?;
        }
    }
    Ok(())
}

/// Configurable feature overrides applied on top of a base portfolio manifest + symbol configs
/// for one arm of a multi-feature ablation matrix.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AblationArmSpec {
    pub name: String,
    pub flat_ranking_mode: Option<ReplayFlatRankingMode>,
    pub funding_carry_ranking: FundingCarryRankingConfig,
    pub imminent_funding_exit: ImminentFundingExitConfig,
    pub cap_rotation: CapRotationConfig,
    pub allow_remaining_headroom_downsizing: bool,
}

impl AblationArmSpec {
    /// Apply this arm's feature overrides cleanly onto cloned manifest and symbol configs.
    pub fn apply(
        &self,
        base_manifest: &PortfolioReplayManifest,
        base_configs: &[BasisReplayConfig],
    ) -> Result<(PortfolioReplayManifest, Vec<BasisReplayConfig>)> {
        let mut manifest = base_manifest.clone();
        manifest.flat_ranking_mode = self.flat_ranking_mode;
        manifest.funding_carry_ranking = self.funding_carry_ranking;
        manifest.cap_rotation = self.cap_rotation;
        manifest.allow_remaining_headroom_downsizing = self.allow_remaining_headroom_downsizing;
        manifest.validate()?;
        let mut configs = base_configs.to_vec();
        for cfg in &mut configs {
            cfg.core.funding_settlement.imminent_exit = self.imminent_funding_exit;
            cfg.validate()?;
        }
        Ok((manifest, configs))
    }
}

/// Default 9-arm orthogonal & joint M19–M25 ablation matrix spanning baseline FIFO, M20B flat
/// ranking (`NetEdgeBps` & `MarginEfficiency`), M19/M20 funding-carry ranking, M21A imminent
/// adverse funding exit, M22A full cap rotation, M23A partial-tranche rotation, M24A
/// downsized-challenger co-sizing, and the full M19–M25 joint stack.
#[must_use]
pub fn default_m19_m25_ablation_arms(
    funding_carry: FundingCarryRankingConfig,
    imminent_exit: ImminentFundingExitConfig,
    base_rotation: CapRotationConfig,
) -> Vec<AblationArmSpec> {
    let mut carry_on = funding_carry;
    carry_on.enabled = true;
    let mut imm_on = imminent_exit;
    imm_on.enabled = true;

    let mut rot_full = base_rotation;
    rot_full.enabled = true;
    rot_full.allow_partial_tranche = false;
    rot_full.allow_downsized_challenger = false;
    rot_full.preempt_resting_passive_exit = false;

    let mut rot_partial = rot_full;
    rot_partial.allow_partial_tranche = true;

    let mut rot_cosize = rot_partial;
    rot_cosize.allow_downsized_challenger = true;

    let mut rot_joint = rot_cosize;
    rot_joint.preempt_resting_passive_exit = rot_joint.force_ioc;

    vec![
        AblationArmSpec {
            name: "baseline_fifo".into(),
            flat_ranking_mode: None,
            funding_carry_ranking: FundingCarryRankingConfig::default(),
            imminent_funding_exit: ImminentFundingExitConfig::default(),
            cap_rotation: CapRotationConfig::default(),
            allow_remaining_headroom_downsizing: false,
        },
        AblationArmSpec {
            name: "m20b_flat_net_edge".into(),
            flat_ranking_mode: Some(ReplayFlatRankingMode::NetEdgeBps),
            funding_carry_ranking: FundingCarryRankingConfig::default(),
            imminent_funding_exit: ImminentFundingExitConfig::default(),
            cap_rotation: CapRotationConfig::default(),
            allow_remaining_headroom_downsizing: false,
        },
        AblationArmSpec {
            name: "m20b_flat_margin_eff".into(),
            flat_ranking_mode: Some(ReplayFlatRankingMode::MarginEfficiency {
                default_off_hours_imr_multiplier: 1.0,
            }),
            funding_carry_ranking: FundingCarryRankingConfig::default(),
            imminent_funding_exit: ImminentFundingExitConfig::default(),
            cap_rotation: CapRotationConfig::default(),
            allow_remaining_headroom_downsizing: false,
        },
        AblationArmSpec {
            name: "m19_m20_funding_carry".into(),
            flat_ranking_mode: Some(ReplayFlatRankingMode::NetEdgeBps),
            funding_carry_ranking: carry_on,
            imminent_funding_exit: ImminentFundingExitConfig::default(),
            cap_rotation: CapRotationConfig::default(),
            allow_remaining_headroom_downsizing: false,
        },
        AblationArmSpec {
            name: "m21a_imminent_funding_exit".into(),
            flat_ranking_mode: Some(ReplayFlatRankingMode::NetEdgeBps),
            funding_carry_ranking: carry_on,
            imminent_funding_exit: imm_on,
            cap_rotation: CapRotationConfig::default(),
            allow_remaining_headroom_downsizing: false,
        },
        AblationArmSpec {
            name: "m22a_cap_rotation_full".into(),
            flat_ranking_mode: Some(ReplayFlatRankingMode::NetEdgeBps),
            funding_carry_ranking: FundingCarryRankingConfig::default(),
            imminent_funding_exit: ImminentFundingExitConfig::default(),
            cap_rotation: rot_full,
            allow_remaining_headroom_downsizing: false,
        },
        AblationArmSpec {
            name: "m23a_cap_rotation_partial".into(),
            flat_ranking_mode: Some(ReplayFlatRankingMode::NetEdgeBps),
            funding_carry_ranking: FundingCarryRankingConfig::default(),
            imminent_funding_exit: ImminentFundingExitConfig::default(),
            cap_rotation: rot_partial,
            allow_remaining_headroom_downsizing: false,
        },
        AblationArmSpec {
            name: "m24a_cap_rotation_cosize".into(),
            flat_ranking_mode: Some(ReplayFlatRankingMode::NetEdgeBps),
            funding_carry_ranking: FundingCarryRankingConfig::default(),
            imminent_funding_exit: ImminentFundingExitConfig::default(),
            cap_rotation: rot_cosize,
            allow_remaining_headroom_downsizing: true,
        },
        AblationArmSpec {
            name: "m19_m25_joint_full_stack".into(),
            flat_ranking_mode: Some(ReplayFlatRankingMode::MarginEfficiency {
                default_off_hours_imr_multiplier: 1.0,
            }),
            funding_carry_ranking: carry_on,
            imminent_funding_exit: imm_on,
            cap_rotation: rot_joint,
            allow_remaining_headroom_downsizing: true,
        },
    ]
}

/// Numerical tolerances for dual-kernel (`Legacy` vs `SameKernel`) parity verification.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ParityTolerance {
    pub pnl_usd: f64,
    pub gross_notional_usd: f64,
    pub attribution_usd: f64,
    pub attribution_bps: f64,
}

impl Default for ParityTolerance {
    fn default() -> Self {
        Self {
            pnl_usd: 1e-4,
            gross_notional_usd: 1e-3,
            attribution_usd: 1e-3,
            attribution_bps: 1e-3,
        }
    }
}

impl ParityTolerance {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.pnl_usd.is_finite()
                && self.pnl_usd >= 0.0
                && self.gross_notional_usd.is_finite()
                && self.gross_notional_usd >= 0.0
                && self.attribution_usd.is_finite()
                && self.attribution_usd >= 0.0
                && self.attribution_bps.is_finite()
                && self.attribution_bps >= 0.0,
            "ParityTolerance fields must be finite and >= 0"
        );
        Ok(())
    }
}

/// Compact per-kernel summary metrics extracted from [`PortfolioBasisReplayReport`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AblationKernelMetrics {
    pub total_entries_filled: u64,
    pub total_exits_filled: u64,
    pub portfolio_realized_pnl_usd: f64,
    pub portfolio_net_cash_usd: f64,
    pub portfolio_net_cash_with_realized_funding_usd: f64,
    pub portfolio_terminal_net_equity_delta_usd: f64,
    pub peak_portfolio_gross_notional_usd: f64,
    pub max_portfolio_drawdown_usd: f64,
    pub total_imminent_funding_exits_emitted: u64,
    pub total_cap_rotation_exits_emitted: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rotation_attribution: Option<RotationAttributionSummary>,
}

impl AblationKernelMetrics {
    fn from_report(r: &PortfolioBasisReplayReport) -> Self {
        Self {
            total_entries_filled: r.total_entries_filled,
            total_exits_filled: r.total_exits_filled,
            portfolio_realized_pnl_usd: r.portfolio_realized_pnl_usd,
            portfolio_net_cash_usd: r.portfolio_net_cash_usd,
            portfolio_net_cash_with_realized_funding_usd: r
                .portfolio_net_cash_with_realized_funding_usd,
            portfolio_terminal_net_equity_delta_usd: r.portfolio_terminal_net_equity_delta_usd,
            peak_portfolio_gross_notional_usd: r.peak_portfolio_gross_notional_usd,
            max_portfolio_drawdown_usd: r.max_portfolio_drawdown_usd,
            total_imminent_funding_exits_emitted: r.total_imminent_funding_exits_emitted,
            total_cap_rotation_exits_emitted: r.total_cap_rotation_exits_emitted,
            rotation_attribution: r.rotation_attribution.clone(),
        }
    }
}

/// Marginal deltas of an arm's `SameKernel` report relative to the first (baseline) arm.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct AblationBaselineDeltas {
    pub delta_entries_filled: i64,
    pub delta_exits_filled: i64,
    pub delta_net_cash_usd: f64,
    pub delta_net_cash_with_funding_usd: f64,
    pub delta_terminal_equity_usd: f64,
    pub delta_max_drawdown_usd: f64,
}

/// Dual-kernel (`Legacy` vs `SameKernel`) parity and closed-loop conservation audit for one arm.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DualKernelParityCheck {
    pub entries_filled_match: bool,
    pub exits_filled_match: bool,
    pub imminent_exits_match: bool,
    pub cap_rotation_exits_match: bool,
    pub net_cash_abs_diff_usd: f64,
    pub terminal_equity_abs_diff_usd: f64,
    pub peak_gross_abs_diff_usd: f64,
    pub rotation_conservation_ok: bool,
    pub rotation_attribution_parity_ok: bool,
    pub parity_passed: bool,
}

fn attribution_summaries_match(
    a: Option<&RotationAttributionSummary>,
    b: Option<&RotationAttributionSummary>,
    tol: ParityTolerance,
) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(x), Some(y)) => {
            x.total_rotations == y.total_rotations
                && x.total_partial_tranches == y.total_partial_tranches
                && x.total_downsized_challengers == y.total_downsized_challengers
                && x.total_passive_preempts == y.total_passive_preempts
                && x.total_challengers_filled == y.total_challengers_filled
                && x.total_priority_windows_expired == y.total_priority_windows_expired
                && (x.total_rotated_notional_usd - y.total_rotated_notional_usd).abs()
                    <= tol.attribution_usd
                && (x.total_captured_challenger_notional_usd
                    - y.total_captured_challenger_notional_usd)
                    .abs()
                    <= tol.attribution_usd
                && (x.realized_sacrifice_bps - y.realized_sacrifice_bps).abs()
                    <= tol.attribution_bps
                && (x.expected_net_gain_bps - y.expected_net_gain_bps).abs() <= tol.attribution_bps
                && (x.realized_challenger_entry_edge_bps - y.realized_challenger_entry_edge_bps)
                    .abs()
                    <= tol.attribution_bps
                && (x.realized_net_rotation_gain_bps - y.realized_net_rotation_gain_bps).abs()
                    <= tol.attribution_bps
                && x.pairs.len() == y.pairs.len()
                && x.pairs.iter().zip(y.pairs.iter()).all(|(px, py)| {
                    px.incumbent_symbol == py.incumbent_symbol
                        && px.challenger_symbol == py.challenger_symbol
                        && px.rotations == py.rotations
                        && px.partial_tranches == py.partial_tranches
                        && px.downsized_challengers == py.downsized_challengers
                        && px.passive_preempts == py.passive_preempts
                        && px.challengers_filled == py.challengers_filled
                        && px.priority_windows_expired == py.priority_windows_expired
                        && (px.total_rotated_notional_usd - py.total_rotated_notional_usd).abs()
                            <= tol.attribution_usd
                        && (px.realized_sacrifice_bps - py.realized_sacrifice_bps).abs()
                            <= tol.attribution_bps
                        && (px.expected_net_gain_bps - py.expected_net_gain_bps).abs()
                            <= tol.attribution_bps
                        && (px.captured_challenger_notional_usd
                            - py.captured_challenger_notional_usd)
                            .abs()
                            <= tol.attribution_usd
                        && (px.realized_challenger_entry_edge_bps
                            - py.realized_challenger_entry_edge_bps)
                            .abs()
                            <= tol.attribution_bps
                        && (px.realized_net_rotation_gain_bps - py.realized_net_rotation_gain_bps)
                            .abs()
                            <= tol.attribution_bps
                })
        }
        _ => false,
    }
}

fn evaluate_dual_kernel_parity(
    legacy: &AblationKernelMetrics,
    same_kernel: &AblationKernelMetrics,
    tol: ParityTolerance,
) -> DualKernelParityCheck {
    let entries_filled_match = legacy.total_entries_filled == same_kernel.total_entries_filled;
    let exits_filled_match = legacy.total_exits_filled == same_kernel.total_exits_filled;
    let imminent_exits_match = legacy.total_imminent_funding_exits_emitted
        == same_kernel.total_imminent_funding_exits_emitted;
    let cap_rotation_exits_match =
        legacy.total_cap_rotation_exits_emitted == same_kernel.total_cap_rotation_exits_emitted;
    let net_cash_abs_diff_usd =
        (legacy.portfolio_net_cash_usd - same_kernel.portfolio_net_cash_usd).abs();
    let terminal_equity_abs_diff_usd = (legacy.portfolio_terminal_net_equity_delta_usd
        - same_kernel.portfolio_terminal_net_equity_delta_usd)
        .abs();
    let peak_gross_abs_diff_usd = (legacy.peak_portfolio_gross_notional_usd
        - same_kernel.peak_portfolio_gross_notional_usd)
        .abs();
    let rotation_conservation_ok = legacy
        .rotation_attribution
        .as_ref()
        .is_none_or(RotationAttributionSummary::conservation_invariants_hold)
        && same_kernel
            .rotation_attribution
            .as_ref()
            .is_none_or(RotationAttributionSummary::conservation_invariants_hold);
    let rotation_attribution_parity_ok = attribution_summaries_match(
        legacy.rotation_attribution.as_ref(),
        same_kernel.rotation_attribution.as_ref(),
        tol,
    );
    let parity_passed = entries_filled_match
        && exits_filled_match
        && imminent_exits_match
        && cap_rotation_exits_match
        && net_cash_abs_diff_usd.is_finite()
        && net_cash_abs_diff_usd <= tol.pnl_usd
        && terminal_equity_abs_diff_usd.is_finite()
        && terminal_equity_abs_diff_usd <= tol.pnl_usd
        && peak_gross_abs_diff_usd.is_finite()
        && peak_gross_abs_diff_usd <= tol.gross_notional_usd
        && rotation_conservation_ok
        && rotation_attribution_parity_ok;
    DualKernelParityCheck {
        entries_filled_match,
        exits_filled_match,
        imminent_exits_match,
        cap_rotation_exits_match,
        net_cash_abs_diff_usd,
        terminal_equity_abs_diff_usd,
        peak_gross_abs_diff_usd,
        rotation_conservation_ok,
        rotation_attribution_parity_ok,
        parity_passed,
    }
}

/// Result for one arm in a [`PortfolioAblationMatrixReport`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AblationArmReport {
    pub name: String,
    pub legacy: AblationKernelMetrics,
    pub same_kernel: AblationKernelMetrics,
    pub deltas_vs_baseline: AblationBaselineDeltas,
    pub parity: DualKernelParityCheck,
}

/// Full deterministic multi-feature ablation & dual-kernel parity matrix output.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PortfolioAblationMatrixReport {
    pub cohort_label: String,
    pub symbol_count: usize,
    pub all_parity_passed: bool,
    pub all_conservation_passed: bool,
    pub arms: Vec<AblationArmReport>,
}

impl PortfolioAblationMatrixReport {
    /// Render a compact Markdown table summarizing every arm's SameKernel metrics, baseline
    /// deltas, rotation conversions, and dual-kernel parity status.
    #[must_use]
    pub fn summary_markdown(&self) -> String {
        let mut out = String::new();
        let _ = writeln!(
            out,
            "| Arm | Entries | Exits | NetEq(\\$) | dEq(\\$) | MaxDD(\\$) | Rot/Fill/Exp | RealGain(bp) | Parity |"
        );
        let _ = writeln!(
            out,
            "| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | :---: |"
        );
        for arm in &self.arms {
            let sk = &arm.same_kernel;
            let (rot_str, gain_str) = match &sk.rotation_attribution {
                Some(a) => (
                    format!(
                        "{}/{}/{}",
                        a.total_rotations,
                        a.total_challengers_filled,
                        a.total_priority_windows_expired
                    ),
                    format!("{:+.2}", a.realized_net_rotation_gain_bps),
                ),
                None => ("0/0/0".into(), "0.00".into()),
            };
            let _ = writeln!(
                out,
                "| `{}` | {} | {} | {:+.4} | {:+.4} | {:.4} | {} | {} | {} |",
                arm.name,
                sk.total_entries_filled,
                sk.total_exits_filled,
                sk.portfolio_terminal_net_equity_delta_usd,
                arm.deltas_vs_baseline.delta_terminal_equity_usd,
                sk.max_portfolio_drawdown_usd,
                rot_str,
                gain_str,
                if arm.parity.parity_passed {
                    "PASS"
                } else {
                    "FAIL"
                },
            );
        }
        out
    }
}

fn ensure_dual_kernel_compatible(configs: &[BasisReplayConfig]) -> Result<()> {
    for (idx, cfg) in configs.iter().enumerate() {
        ensure!(
            cfg.execution_latency.execution_mode == ReplayExecutionMode::SequentialBounded,
            "ablation matrix requires SequentialBounded execution_mode on symbol index {idx} for strict Legacy/SameKernel parity"
        );
        same_kernel_helpers::require_legacy_compatible(cfg)?;
        ensure!(
            cfg.slow_band.is_none(),
            "ablation matrix does not support slow_band on symbol index {idx} (Legacy kernel incompatible)"
        );
    }
    Ok(())
}

/// Run an offline multi-feature ablation & dual-kernel parity matrix over in-memory frame tapes.
pub fn run_ablation_matrix_from_frames(
    cohort_label: &str,
    base_manifest: &PortfolioReplayManifest,
    base_configs: &[BasisReplayConfig],
    streams: &[Vec<BasisReplayFrame>],
    arms: &[AblationArmSpec],
    tol: ParityTolerance,
) -> Result<PortfolioAblationMatrixReport> {
    validate_unsealed_manifest(cohort_label, base_manifest, None)?;
    tol.validate()?;
    ensure!(
        !arms.is_empty(),
        "ablation matrix requires at least one arm"
    );
    ensure_dual_kernel_compatible(base_configs)?;
    ensure!(
        base_manifest.entries.len() == base_configs.len() && base_configs.len() == streams.len(),
        "manifest entries, configs, and frame streams must have matching lengths"
    );

    let mut arm_reports = Vec::with_capacity(arms.len());
    let mut baseline_sk: Option<AblationKernelMetrics> = None;
    for arm in arms {
        let (manifest, configs) = arm.apply(base_manifest, base_configs)?;
        let legacy_rep = run_portfolio_basis_replay(&manifest, &configs, streams.to_vec())?;
        let sk_rep = same_kernel_portfolio::run_same_kernel_portfolio_basis_replay(
            &manifest,
            &configs,
            streams.to_vec(),
        )?;
        let legacy = AblationKernelMetrics::from_report(&legacy_rep);
        let same_kernel = AblationKernelMetrics::from_report(&sk_rep);
        let base_ref = baseline_sk.get_or_insert_with(|| same_kernel.clone());
        let deltas_vs_baseline = AblationBaselineDeltas {
            delta_entries_filled: (same_kernel.total_entries_filled as i64)
                .saturating_sub(base_ref.total_entries_filled as i64),
            delta_exits_filled: (same_kernel.total_exits_filled as i64)
                .saturating_sub(base_ref.total_exits_filled as i64),
            delta_net_cash_usd: same_kernel.portfolio_net_cash_usd
                - base_ref.portfolio_net_cash_usd,
            delta_net_cash_with_funding_usd: same_kernel
                .portfolio_net_cash_with_realized_funding_usd
                - base_ref.portfolio_net_cash_with_realized_funding_usd,
            delta_terminal_equity_usd: same_kernel.portfolio_terminal_net_equity_delta_usd
                - base_ref.portfolio_terminal_net_equity_delta_usd,
            delta_max_drawdown_usd: same_kernel.max_portfolio_drawdown_usd
                - base_ref.max_portfolio_drawdown_usd,
        };
        let parity = evaluate_dual_kernel_parity(&legacy, &same_kernel, tol);
        arm_reports.push(AblationArmReport {
            name: arm.name.clone(),
            legacy,
            same_kernel,
            deltas_vs_baseline,
            parity,
        });
    }
    let all_parity_passed = arm_reports.iter().all(|a| a.parity.parity_passed);
    let all_conservation_passed = arm_reports
        .iter()
        .all(|a| a.parity.rotation_conservation_ok);
    Ok(PortfolioAblationMatrixReport {
        cohort_label: cohort_label.to_owned(),
        symbol_count: base_manifest.entries.len(),
        all_parity_passed,
        all_conservation_passed,
        arms: arm_reports,
    })
}

/// Run an offline multi-feature ablation & dual-kernel parity matrix directly from an unsealed
/// on-disk [`PortfolioReplayManifest`] JSON file (rejects any sealed `W22`/`W28`/`W41–W46` path
/// before reading tape data).
pub fn run_ablation_matrix_from_manifest_file(
    cohort_label: &str,
    manifest_path: &Path,
    arms: &[AblationArmSpec],
    tol: ParityTolerance,
) -> Result<PortfolioAblationMatrixReport> {
    validate_unsealed_identifier("cohort_label", cohort_label)?;
    validate_unsealed_path("manifest_path", manifest_path)?;
    tol.validate()?;
    ensure!(
        !arms.is_empty(),
        "ablation matrix requires at least one arm"
    );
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

    let mut base_configs = Vec::with_capacity(base_manifest.entries.len());
    let mut resolved_tapes = Vec::with_capacity(base_manifest.entries.len());
    for entry in &base_manifest.entries {
        let cfg_path = resolve_manifest_path(base_dir, &entry.config_path);
        ensure!(
            cfg_path.is_file(),
            "config file '{}' for symbol '{}' does not exist",
            cfg_path.display(),
            entry.symbol
        );
        let raw_cfg = fs::read_to_string(&cfg_path)
            .with_context(|| format!("read basis config '{}'", cfg_path.display()))?;
        let mut cfg: BasisReplayConfig = serde_json::from_str(&raw_cfg)
            .with_context(|| format!("parse BasisReplayConfig '{}'", cfg_path.display()))?;
        entry.apply_overrides(&mut cfg)?;
        let tape_path = resolve_manifest_path(base_dir, &entry.tape_path);
        let fallback_ccy =
            same_kernel_helpers::settlement_currencies_from_venue_pair(&entry.venue_pair);
        base_configs.push(cfg);
        resolved_tapes.push((tape_path, fallback_ccy));
    }
    ensure_dual_kernel_compatible(&base_configs)?;

    let mut arm_reports = Vec::with_capacity(arms.len());
    let mut baseline_sk: Option<AblationKernelMetrics> = None;
    for arm in arms {
        let (manifest, configs) = arm.apply(&base_manifest, &base_configs)?;
        let open_streams = || -> Result<Vec<BasisTapeStream>> {
            resolved_tapes
                .iter()
                .zip(configs.iter())
                .map(|((tape_path, fallback_ccy), cfg)| {
                    BasisTapeStream::open(tape_path, cfg, fallback_ccy.clone())
                })
                .collect()
        };
        let mut legacy_streams = open_streams()?;
        let legacy_rep = run_portfolio_with_streams(&manifest, &configs, &mut legacy_streams)?;
        let mut sk_streams = open_streams()?;
        let sk_rep = same_kernel_portfolio::run_same_kernel_portfolio_with_streams(
            &manifest,
            &configs,
            &mut sk_streams,
        )?;
        let legacy = AblationKernelMetrics::from_report(&legacy_rep);
        let same_kernel = AblationKernelMetrics::from_report(&sk_rep);
        let base_ref = baseline_sk.get_or_insert_with(|| same_kernel.clone());
        let deltas_vs_baseline = AblationBaselineDeltas {
            delta_entries_filled: (same_kernel.total_entries_filled as i64)
                .saturating_sub(base_ref.total_entries_filled as i64),
            delta_exits_filled: (same_kernel.total_exits_filled as i64)
                .saturating_sub(base_ref.total_exits_filled as i64),
            delta_net_cash_usd: same_kernel.portfolio_net_cash_usd
                - base_ref.portfolio_net_cash_usd,
            delta_net_cash_with_funding_usd: same_kernel
                .portfolio_net_cash_with_realized_funding_usd
                - base_ref.portfolio_net_cash_with_realized_funding_usd,
            delta_terminal_equity_usd: same_kernel.portfolio_terminal_net_equity_delta_usd
                - base_ref.portfolio_terminal_net_equity_delta_usd,
            delta_max_drawdown_usd: same_kernel.max_portfolio_drawdown_usd
                - base_ref.max_portfolio_drawdown_usd,
        };
        let parity = evaluate_dual_kernel_parity(&legacy, &same_kernel, tol);
        arm_reports.push(AblationArmReport {
            name: arm.name.clone(),
            legacy,
            same_kernel,
            deltas_vs_baseline,
            parity,
        });
    }
    let all_parity_passed = arm_reports.iter().all(|a| a.parity.parity_passed);
    let all_conservation_passed = arm_reports
        .iter()
        .all(|a| a.parity.rotation_conservation_ok);
    Ok(PortfolioAblationMatrixReport {
        cohort_label: cohort_label.to_owned(),
        symbol_count: base_manifest.entries.len(),
        all_parity_passed,
        all_conservation_passed,
        arms: arm_reports,
    })
}
