//! Deterministic offline M19–M25 multi-feature ablation matrix & dual-kernel (`Legacy` vs
//! `SameKernel`) parity harness (`Milestone 25B`).
//!
//! Strictly offline, zero network I/O, zero `.unwrap()`/`.expect()`, and fail-closed against
//! sealed holdout cohorts (`W22`, `W28`, `W41–W46`) across labels, raw paths, and canonicalized
//! filesystem paths.

use super::*;
#[path = "basis_replay_ablation_cli.rs"]
mod cli;
#[path = "basis_replay_ablation_guard.rs"]
pub(super) mod guard;
#[path = "basis_replay_ablation_metrics.rs"]
mod metrics;
use crate::strategy::basis_funding_ranking::{
    FundingCarryRankingConfig, ImminentFundingExitConfig,
};
use crate::strategy::basis_rotation::CapRotationConfig;
pub use cli::run_portfolio_ablation_cli_args;
use guard::validate_unsealed_path;
pub use guard::{validate_unsealed_identifier, validate_unsealed_manifest};
pub(super) use metrics::verify_parity_internal_consistency;
pub use metrics::{
    AblationArmReport, AblationBaselineDeltas, AblationKernelMetrics, DualKernelParityCheck,
    ParityTolerance, PortfolioAblationMatrixReport, SymbolEquitySummary,
    evaluate_dual_kernel_parity,
};

/// Risk-cap allocation plan override mode for one arm of a multi-feature ablation matrix
/// (`Milestone 27A`).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum AblationRiskCapMode {
    /// Preserve `base_manifest.risk_cap_plan` as configured on the manifest.
    #[default]
    InheritManifest,
    /// Disable `risk_cap_plan` for static-cap control arms.
    Disable,
    /// Apply an explicit inverse-volatility & crisis-correlation risk cap allocation plan.
    UsePlan {
        plan: Box<crate::strategy::portfolio_risk::BasisPortfolioCapRequest>,
    },
}

impl AblationRiskCapMode {
    fn is_default(&self) -> bool {
        matches!(self, Self::InheritManifest)
    }
}

/// Configurable feature overrides applied on top of a base portfolio manifest + symbol configs
/// for one arm of a multi-feature ablation matrix.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct AblationArmSpec {
    pub name: String,
    pub flat_ranking_mode: Option<ReplayFlatRankingMode>,
    pub funding_carry_ranking: FundingCarryRankingConfig,
    pub imminent_funding_exit: ImminentFundingExitConfig,
    pub cap_rotation: CapRotationConfig,
    pub allow_remaining_headroom_downsizing: bool,
    #[serde(default, skip_serializing_if = "AblationRiskCapMode::is_default")]
    pub risk_cap_mode: AblationRiskCapMode,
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
        match &self.risk_cap_mode {
            AblationRiskCapMode::InheritManifest => {}
            AblationRiskCapMode::Disable => {
                manifest.risk_cap_plan = None;
            }
            AblationRiskCapMode::UsePlan { plan } => {
                manifest.risk_cap_plan = Some((**plan).clone());
            }
        }
        manifest.validate()?;
        let mut configs = base_configs.to_vec();
        for cfg in &mut configs {
            cfg.core.funding_settlement.imminent_exit = self.imminent_funding_exit;
            if self.imminent_funding_exit.enabled {
                cfg.core.funding_settlement.enabled = true;
            }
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
    // Pin historical M22–M25 control arms to single-incumbent rotation even when the
    // caller's base manifest opts into M26 two-incumbent rotation.
    rot_full.max_incumbents_per_rotation = 1;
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
            ..Default::default()
        },
        AblationArmSpec {
            name: "m20b_flat_net_edge".into(),
            flat_ranking_mode: Some(ReplayFlatRankingMode::NetEdgeBps),
            ..Default::default()
        },
        AblationArmSpec {
            name: "m20b_flat_margin_eff".into(),
            flat_ranking_mode: Some(ReplayFlatRankingMode::MarginEfficiency {
                default_off_hours_imr_multiplier: 1.0,
            }),
            ..Default::default()
        },
        AblationArmSpec {
            name: "m19_m20_funding_carry".into(),
            flat_ranking_mode: Some(ReplayFlatRankingMode::NetEdgeBps),
            funding_carry_ranking: carry_on,
            ..Default::default()
        },
        AblationArmSpec {
            name: "m21a_imminent_funding_exit".into(),
            flat_ranking_mode: Some(ReplayFlatRankingMode::NetEdgeBps),
            funding_carry_ranking: carry_on,
            imminent_funding_exit: imm_on,
            ..Default::default()
        },
        AblationArmSpec {
            name: "m22a_cap_rotation_full".into(),
            flat_ranking_mode: Some(ReplayFlatRankingMode::NetEdgeBps),
            cap_rotation: rot_full,
            ..Default::default()
        },
        AblationArmSpec {
            name: "m23a_cap_rotation_partial".into(),
            flat_ranking_mode: Some(ReplayFlatRankingMode::NetEdgeBps),
            cap_rotation: rot_partial,
            ..Default::default()
        },
        AblationArmSpec {
            name: "m24a_cap_rotation_cosize".into(),
            flat_ranking_mode: Some(ReplayFlatRankingMode::NetEdgeBps),
            cap_rotation: rot_cosize,
            allow_remaining_headroom_downsizing: true,
            ..Default::default()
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
            ..Default::default()
        },
    ]
}

/// Extended 10-arm M19–M26 ablation matrix appending opt-in bounded two-incumbent split-release
/// co-sizing (`m26a_cap_rotation_pair`) and upgrading the joint full-stack arm to
/// `max_incumbents_per_rotation = 2` (`Milestone 26A + 26B`).
#[must_use]
pub fn default_m19_m26_ablation_arms(
    funding_carry: FundingCarryRankingConfig,
    imminent_exit: ImminentFundingExitConfig,
    base_rotation: CapRotationConfig,
) -> Vec<AblationArmSpec> {
    let mut arms = default_m19_m25_ablation_arms(funding_carry, imminent_exit, base_rotation);
    let mut joint = arms.pop().expect("9-arm matrix always ends with joint arm");
    let mut rot_pair = base_rotation;
    rot_pair.enabled = true;
    rot_pair.allow_partial_tranche = true;
    rot_pair.allow_downsized_challenger = true;
    rot_pair.preempt_resting_passive_exit = false;
    rot_pair.max_incumbents_per_rotation = 2;
    arms.push(AblationArmSpec {
        name: "m26a_cap_rotation_pair".into(),
        flat_ranking_mode: Some(ReplayFlatRankingMode::NetEdgeBps),
        cap_rotation: rot_pair,
        allow_remaining_headroom_downsizing: true,
        ..Default::default()
    });
    joint.name = "m19_m26_joint_full_stack".into();
    joint.cap_rotation.max_incumbents_per_rotation = 2;
    arms.push(joint);
    arms
}

/// Pin existing static-cap control arms in `arms` to [`AblationRiskCapMode::Disable`] and append
/// isolated (`m27a_risk_cap_plan_only`) and joint (`m19_m27_joint_risk_capped`) arms evaluating
/// `plan` (`Milestone 27A`).
pub fn append_risk_cap_plan_ablation_arms(
    arms: &mut Vec<AblationArmSpec>,
    plan: &crate::strategy::portfolio_risk::BasisPortfolioCapRequest,
) {
    for arm in arms.iter_mut() {
        arm.risk_cap_mode = AblationRiskCapMode::Disable;
    }
    let joint_template = arms.last().cloned().unwrap_or_default();
    arms.push(AblationArmSpec {
        name: "m27a_risk_cap_plan_only".into(),
        flat_ranking_mode: Some(ReplayFlatRankingMode::NetEdgeBps),
        risk_cap_mode: AblationRiskCapMode::UsePlan {
            plan: Box::new(plan.clone()),
        },
        ..Default::default()
    });
    arms.push(AblationArmSpec {
        name: "m19_m27_joint_risk_capped".into(),
        risk_cap_mode: AblationRiskCapMode::UsePlan {
            plan: Box::new(plan.clone()),
        },
        ..joint_template
    });
}

pub(super) fn ensure_dual_kernel_compatible(configs: &[BasisReplayConfig]) -> Result<()> {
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

/// Run an offline multi-feature ablation & dual-kernel parity matrix on an already-loaded,
/// unsealed [`PortfolioReplayManifest`] and its in-memory [`BasisReplayConfig`] slices (used both
/// by [`run_ablation_matrix_from_manifest_file`] and in-memory stress suites without mutating
/// on-disk configs).
pub(super) fn run_ablation_matrix_from_loaded_manifest(
    cohort_label: &str,
    base_manifest: &PortfolioReplayManifest,
    base_dir: Option<&Path>,
    base_configs: &[BasisReplayConfig],
    arms: &[AblationArmSpec],
    tol: ParityTolerance,
) -> Result<PortfolioAblationMatrixReport> {
    validate_unsealed_identifier("cohort_label", cohort_label)?;
    tol.validate()?;
    ensure!(
        !arms.is_empty(),
        "ablation matrix requires at least one arm"
    );
    base_manifest.validate()?;
    validate_unsealed_manifest(cohort_label, base_manifest, base_dir)?;
    ensure!(
        base_configs.len() == base_manifest.entries.len(),
        "loaded base_configs len ({}) != manifest entries len ({})",
        base_configs.len(),
        base_manifest.entries.len()
    );
    let mut resolved_tapes = Vec::with_capacity(base_manifest.entries.len());
    for entry in &base_manifest.entries {
        let tape_path = resolve_manifest_path(base_dir, &entry.tape_path);
        let fallback_ccy =
            same_kernel_helpers::settlement_currencies_from_venue_pair(&entry.venue_pair);
        resolved_tapes.push((tape_path, fallback_ccy));
    }
    ensure_dual_kernel_compatible(base_configs)?;

    let mut arm_reports = Vec::with_capacity(arms.len());
    let mut baseline_sk: Option<AblationKernelMetrics> = None;
    for arm in arms {
        let (manifest, configs) = arm.apply(base_manifest, base_configs)?;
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
        if entry.tape_sha256.is_some() {
            let tape_path = resolve_manifest_path(base_dir, &entry.tape_path);
            let _ = super::dossier::verify_optional_file_sha256(
                &format!("symbol '{}' tape_sha256", entry.symbol),
                &tape_path,
                entry.tape_sha256.as_deref(),
            )?;
        }
        let raw_cfg = fs::read_to_string(&cfg_path)
            .with_context(|| format!("read basis config '{}'", cfg_path.display()))?;
        let mut cfg: BasisReplayConfig = serde_json::from_str(&raw_cfg)
            .with_context(|| format!("parse BasisReplayConfig '{}'", cfg_path.display()))?;
        entry.apply_overrides(&mut cfg)?;
        base_configs.push(cfg);
    }
    run_ablation_matrix_from_loaded_manifest(
        cohort_label,
        &base_manifest,
        base_dir,
        &base_configs,
        arms,
        tol,
    )
}
