use aleph_tx::strategy::basis_replay::{
    run_basis_replay_cli_args, run_portfolio_ablation_cli_args,
    run_portfolio_audit_bundle_cli_args, run_portfolio_audit_ledger_cli_args,
    run_portfolio_calibrate_risk_cli_args, run_portfolio_compare_dossiers_cli_args,
    run_portfolio_dossier_cli_args, run_portfolio_export_risk_caps_cli_args,
    run_portfolio_freeze_spec_cli_args, run_portfolio_lint_spec_cli_args,
    run_portfolio_replay_cli_args, run_portfolio_stress_cli_args,
    run_portfolio_verify_dossier_cli_args, run_portfolio_verify_packet_cli_args,
    run_portfolio_verify_risk_caps_cli_args, run_portfolio_walkforward_cli_args,
};
use anyhow::Result;

pub(super) fn handles(command: &str) -> bool {
    matches!(
        command,
        "basis-replay"
            | "basis-portfolio-replay"
            | "basis-portfolio-ablation"
            | "basis-portfolio-calibrate-risk"
            | "basis-portfolio-walkforward"
            | "basis-portfolio-stress"
            | "basis-portfolio-dossier"
            | "basis-portfolio-verify-dossier"
            | "basis-portfolio-compare-dossiers"
            | "basis-portfolio-export-risk-caps"
            | "basis-portfolio-verify-risk-caps"
            | "basis-portfolio-audit-bundle"
            | "basis-portfolio-audit-ledger"
            | "basis-portfolio-verify-packet"
            | "basis-portfolio-lint-spec"
            | "basis-portfolio-freeze-spec"
    )
}

pub(super) fn run(command: &str, rest: &[String]) -> Result<serde_json::Value> {
    match command {
        "basis-replay" => run_basis_replay_cli_args(rest),
        "basis-portfolio-replay" => run_portfolio_replay_cli_args(rest),
        "basis-portfolio-ablation" => run_portfolio_ablation_cli_args(rest),
        "basis-portfolio-calibrate-risk" => run_portfolio_calibrate_risk_cli_args(rest),
        "basis-portfolio-walkforward" => run_portfolio_walkforward_cli_args(rest),
        "basis-portfolio-stress" => run_portfolio_stress_cli_args(rest),
        "basis-portfolio-dossier" => run_portfolio_dossier_cli_args(rest),
        "basis-portfolio-verify-dossier" => run_portfolio_verify_dossier_cli_args(rest),
        "basis-portfolio-compare-dossiers" => run_portfolio_compare_dossiers_cli_args(rest),
        "basis-portfolio-export-risk-caps" => run_portfolio_export_risk_caps_cli_args(rest),
        "basis-portfolio-verify-risk-caps" => run_portfolio_verify_risk_caps_cli_args(rest),
        "basis-portfolio-audit-bundle" => run_portfolio_audit_bundle_cli_args(rest),
        "basis-portfolio-audit-ledger" => run_portfolio_audit_ledger_cli_args(rest),
        "basis-portfolio-verify-packet" => run_portfolio_verify_packet_cli_args(rest),
        "basis-portfolio-lint-spec" => run_portfolio_lint_spec_cli_args(rest),
        "basis-portfolio-freeze-spec" => run_portfolio_freeze_spec_cli_args(rest),
        other => anyhow::bail!("unknown basis CLI command '{other}'"),
    }
}
