//! PSD-safe symmetric spectral validation and crisis correlation operators for portfolio risk.
//!
//! Pure-Rust, zero-external-dependency helpers backing [`super::portfolio_risk`]:
//! - Cyclic Jacobi symmetric eigensolver (`O(N^3)` for small multi-asset baskets)
//! - Positive semi-definiteness (PSD) validation and spectral diagnostics (`condition_number`, PC1 share)
//! - Convex crisis correlation shrinkage toward the all-ones crisis matrix (PSD-preserving)
//! - PSD-safe `stressed_corr_matrix` preserving exact elementwise floor when PSD and lifting
//!   the off-diagonal floor minimally to `rho*(floor) >= floor` so `max(R, rho*)` stays PSD and
//!   strictly monotone in `stress_rho_floor`.

use serde::{Deserialize, Serialize};

use super::portfolio_risk::PortfolioRiskError;

const SYMMETRY_TOL: f64 = 1e-6;
const DIAG_TOL: f64 = 1e-6;
const ENTRY_BOUND_TOL: f64 = 1e-9;
const PSD_EIG_TOL: f64 = 1e-8;
const STRESS_PSD_TOL: f64 = 1e-10;
const COND_SINGULAR_RATIO: f64 = 1e-12;
const JACOBI_MAX_SWEEPS: usize = 100;

/// Spectral and conditioning diagnostics for a correlation matrix.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CorrMatrixDiagnostics {
    pub dimension: usize,
    pub min_eigenvalue: f64,
    pub max_eigenvalue: f64,
    pub is_psd: bool,
    /// `None` when singular (`min_eigenvalue <= 1e-12 * max_eigenvalue`).
    pub condition_number: Option<f64>,
    /// Share of total variance explained by PC1 (`lambda_max / sum(max(lambda, 0))`).
    pub pc1_variance_share: f64,
    /// Eigenvalues sorted descending.
    pub eigenvalues: Vec<f64>,
}

fn check_unit_closed(val: f64, field: &'static str) -> Result<(), PortfolioRiskError> {
    if !val.is_finite() || !(0.0..=1.0).contains(&val) {
        return Err(PortfolioRiskError::InvalidValue {
            field,
            reason: "must be finite and in [0.0, 1.0]",
        });
    }
    Ok(())
}

/// Validate structural correlation matrix invariants (non-empty, square, unit diagonal,
/// entries in `[-1, 1]`, symmetry) without checking positive semi-definiteness.
pub(crate) fn validate_corr_structure(
    corr: &[Vec<f64>],
    expected_n: usize,
) -> Result<(), PortfolioRiskError> {
    if corr.is_empty() {
        return Err(PortfolioRiskError::EmptyInput("corr"));
    }
    if corr.len() != expected_n {
        return Err(PortfolioRiskError::LengthMismatch {
            context: "correlation matrix row count",
            expected: expected_n,
            actual: corr.len(),
        });
    }
    for (row_idx, row) in corr.iter().enumerate() {
        if row.len() != expected_n {
            return Err(PortfolioRiskError::InvalidCorrelationMatrix {
                row: row_idx,
                col: row.len(),
                reason: format!("row length {} != {expected_n}", row.len()),
            });
        }
    }
    for (i, row) in corr.iter().enumerate() {
        let diag = row[i];
        if !diag.is_finite() || (diag - 1.0).abs() > DIAG_TOL {
            return Err(PortfolioRiskError::InvalidCorrelationMatrix {
                row: i,
                col: i,
                reason: "diagonal entry must equal 1.0 within 1e-6".to_string(),
            });
        }
        for (j, &val) in row.iter().enumerate() {
            if !val.is_finite() || val < -1.0 - ENTRY_BOUND_TOL || val > 1.0 + ENTRY_BOUND_TOL {
                return Err(PortfolioRiskError::InvalidCorrelationMatrix {
                    row: i,
                    col: j,
                    reason: "entry must be finite and within [-1.0, 1.0]".to_string(),
                });
            }
            if (val - corr[j][i]).abs() > SYMMETRY_TOL {
                return Err(PortfolioRiskError::InvalidCorrelationMatrix {
                    row: i,
                    col: j,
                    reason: "matrix must be symmetric within 1e-6".to_string(),
                });
            }
        }
    }
    Ok(())
}

/// Compute eigenvalues (sorted descending) of a real symmetric matrix via cyclic Jacobi rotations.
pub(crate) fn jacobi_symmetric_eigenvalues(
    matrix: &[Vec<f64>],
) -> Result<Vec<f64>, PortfolioRiskError> {
    if matrix.is_empty() {
        return Err(PortfolioRiskError::EmptyInput("matrix"));
    }
    let n = matrix.len();
    for (row_idx, row) in matrix.iter().enumerate() {
        if row.len() != n {
            return Err(PortfolioRiskError::InvalidCorrelationMatrix {
                row: row_idx,
                col: row.len(),
                reason: format!("row length {} != {n}", row.len()),
            });
        }
    }
    for (i, row) in matrix.iter().enumerate() {
        for (j, &val) in row.iter().enumerate() {
            if !val.is_finite() {
                return Err(PortfolioRiskError::InvalidCorrelationMatrix {
                    row: i,
                    col: j,
                    reason: "matrix entry must be finite".to_string(),
                });
            }
            if (val - matrix[j][i]).abs() > SYMMETRY_TOL {
                return Err(PortfolioRiskError::InvalidCorrelationMatrix {
                    row: i,
                    col: j,
                    reason: "matrix must be symmetric within 1e-6".to_string(),
                });
            }
        }
    }

    if n == 1 {
        return Ok(vec![matrix[0][0]]);
    }

    let mut a = vec![vec![0.0_f64; n]; n];
    for i in 0..n {
        a[i][i] = matrix[i][i];
        for j in (i + 1)..n {
            let sym = 0.5 * (matrix[i][j] + matrix[j][i]);
            a[i][j] = sym;
            a[j][i] = sym;
        }
    }

    let mut converged = false;

    for _ in 0..JACOBI_MAX_SWEEPS {
        let mut max_off = 0.0_f64;
        let mut max_diag = 0.0_f64;
        for (i, row) in a.iter().enumerate() {
            max_diag = max_diag.max(row[i].abs());
            for &val in row.iter().skip(i + 1) {
                max_off = max_off.max(val.abs());
            }
        }
        if max_off <= 1e-13 * max_diag.max(1.0) {
            converged = true;
            break;
        }

        for p in 0..n {
            for q in (p + 1)..n {
                let apq = a[p][q];
                if apq.abs() <= 1e-15 {
                    continue;
                }
                let tau = (a[q][q] - a[p][p]) / (2.0 * apq);
                let t = if tau >= 0.0 {
                    1.0 / (tau + (1.0 + tau * tau).sqrt())
                } else {
                    -1.0 / (-tau + (1.0 + tau * tau).sqrt())
                };
                let c = 1.0 / (1.0 + t * t).sqrt();
                let s = t * c;

                a[p][p] -= t * apq;
                a[q][q] += t * apq;
                a[p][q] = 0.0;
                a[q][p] = 0.0;

                for k in 0..n {
                    if k == p || k == q {
                        continue;
                    }
                    let akp = a[k][p];
                    let akq = a[k][q];
                    let new_kp = c * akp - s * akq;
                    let new_kq = s * akp + c * akq;
                    a[k][p] = new_kp;
                    a[p][k] = new_kp;
                    a[k][q] = new_kq;
                    a[q][k] = new_kq;
                }
            }
        }
    }

    if !converged {
        let mut max_off = 0.0_f64;
        let mut max_diag = 0.0_f64;
        for (i, row) in a.iter().enumerate() {
            max_diag = max_diag.max(row[i].abs());
            for &val in row.iter().skip(i + 1) {
                max_off = max_off.max(val.abs());
            }
        }
        if max_off > 1e-7 * max_diag.max(1.0) {
            return Err(PortfolioRiskError::InvalidCorrelationMatrix {
                row: 0,
                col: 0,
                reason: format!("Jacobi eigensolver did not converge (max_off={max_off:.6e})"),
            });
        }
    }

    let mut eigenvalues = Vec::with_capacity(n);
    for (i, row) in a.iter().enumerate() {
        let diag = row[i];
        if !diag.is_finite() {
            return Err(PortfolioRiskError::InvalidCorrelationMatrix {
                row: i,
                col: i,
                reason: "eigensolver produced non-finite eigenvalue".to_string(),
            });
        }
        eigenvalues.push(diag);
    }
    eigenvalues.sort_by(|x, y| y.total_cmp(x));
    Ok(eigenvalues)
}

/// Return `true` if symmetric `matrix` has minimum eigenvalue `>= -tol`.
pub fn is_positive_semidefinite(matrix: &[Vec<f64>], tol: f64) -> Result<bool, PortfolioRiskError> {
    if !tol.is_finite() || tol < 0.0 {
        return Err(PortfolioRiskError::InvalidValue {
            field: "tol",
            reason: "must be non-negative and finite",
        });
    }
    let eigs = jacobi_symmetric_eigenvalues(matrix)?;
    let min_eig = eigs.last().copied().unwrap_or(0.0);
    Ok(min_eig >= -tol)
}

/// Validate structural correlation matrix invariants AND positive semi-definiteness (PSD).
pub(crate) fn validate_corr_matrix(
    corr: &[Vec<f64>],
    expected_n: usize,
) -> Result<(), PortfolioRiskError> {
    validate_corr_structure(corr, expected_n)?;
    let eigs = jacobi_symmetric_eigenvalues(corr)?;
    let min_eig = eigs.last().copied().unwrap_or(0.0);
    if min_eig < -PSD_EIG_TOL {
        return Err(PortfolioRiskError::InvalidCorrelationMatrix {
            row: 0,
            col: 0,
            reason: format!("matrix is not positive semi-definite (min_eigenvalue={min_eig:.6e})"),
        });
    }
    Ok(())
}

/// Compute spectral conditioning and PC1 variance share diagnostics for a correlation matrix.
///
/// Accepts non-PSD matrices so callers can inspect `is_psd` and `min_eigenvalue` directly.
pub fn corr_matrix_diagnostics(
    corr: &[Vec<f64>],
) -> Result<CorrMatrixDiagnostics, PortfolioRiskError> {
    validate_corr_structure(corr, corr.len())?;
    let eigenvalues = jacobi_symmetric_eigenvalues(corr)?;
    let dimension = eigenvalues.len();
    let max_eigenvalue = eigenvalues[0];
    let min_eigenvalue = *eigenvalues.last().unwrap_or(&max_eigenvalue);
    let is_psd = min_eigenvalue >= -PSD_EIG_TOL;
    let condition_number =
        if max_eigenvalue > 0.0 && min_eigenvalue > COND_SINGULAR_RATIO * max_eigenvalue {
            Some(max_eigenvalue / min_eigenvalue)
        } else {
            None
        };
    let pos_sum: f64 = eigenvalues.iter().map(|&v| v.max(0.0)).sum();
    let pc1_variance_share = if pos_sum > 0.0 {
        max_eigenvalue.max(0.0) / pos_sum
    } else {
        0.0
    };
    Ok(CorrMatrixDiagnostics {
        dimension,
        min_eigenvalue,
        max_eigenvalue,
        is_psd,
        condition_number,
        pc1_variance_share,
        eigenvalues,
    })
}

/// Convex crisis correlation shrinkage toward the all-ones rank-1 matrix:
/// `(1 - delta) * R + delta * 11^T`. Strictly preserves PSD for all `delta in [0, 1]`.
pub fn stressed_corr_matrix_convex(
    corr: &[Vec<f64>],
    shrinkage_delta: f64,
) -> Result<Vec<Vec<f64>>, PortfolioRiskError> {
    check_unit_closed(shrinkage_delta, "shrinkage_delta")?;
    validate_corr_matrix(corr, corr.len())?;
    let stressed = corr
        .iter()
        .enumerate()
        .map(|(i, row)| {
            row.iter()
                .enumerate()
                .map(|(j, &val)| {
                    if i == j {
                        1.0
                    } else {
                        (1.0 - shrinkage_delta) * val + shrinkage_delta
                    }
                })
                .collect()
        })
        .collect();
    Ok(stressed)
}

fn floor_corr_matrix(corr: &[Vec<f64>], floor: f64) -> Vec<Vec<f64>> {
    corr.iter()
        .enumerate()
        .map(|(i, row)| {
            row.iter()
                .enumerate()
                .map(|(j, &val)| if i == j { 1.0 } else { val.max(floor) })
                .collect()
        })
        .collect()
}

fn bisect_psd_floor(
    corr: &[Vec<f64>],
    mut lo: f64,
    mut hi: f64,
) -> Result<Vec<Vec<f64>>, PortfolioRiskError> {
    for _ in 0..52 {
        let mid = 0.5 * (lo + hi);
        if is_positive_semidefinite(&floor_corr_matrix(corr, mid), STRESS_PSD_TOL)? {
            hi = mid;
        } else {
            lo = mid;
        }
    }
    Ok(floor_corr_matrix(corr, hi))
}

/// Lift off-diagonal correlations to at least `stress_rho_floor` for crisis sizing.
///
/// Returns `max(R, u)` (unit diagonal) at the smallest `u in [stress_rho_floor, 1.0]` such that
/// `max(R, u)` is positive semi-definite (`min_eigenvalue >= -1e-10`). When elementwise flooring
/// at `stress_rho_floor` is already PSD, `u = stress_rho_floor` is returned unchanged; otherwise
/// minimal piecewise-affine floor lifting preserves entrywise and portfolio-vol monotonicity.
pub fn stressed_corr_matrix(
    corr: &[Vec<f64>],
    stress_rho_floor: f64,
) -> Result<Vec<Vec<f64>>, PortfolioRiskError> {
    check_unit_closed(stress_rho_floor, "stress_rho_floor")?;
    validate_corr_matrix(corr, corr.len())?;

    let cand = floor_corr_matrix(corr, stress_rho_floor);
    if is_positive_semidefinite(&cand, STRESS_PSD_TOL)? {
        return Ok(cand);
    }

    let mut pts: Vec<f64> = Vec::new();
    for (i, row) in corr.iter().enumerate() {
        for &val in row.iter().skip(i + 1) {
            if val > stress_rho_floor && val < 1.0 {
                pts.push(val);
            }
        }
    }
    pts.sort_by(f64::total_cmp);
    pts.dedup_by(|a, b| (*a - *b).abs() <= 1e-15);

    let mut breaks = Vec::with_capacity(pts.len() + 2);
    breaks.push(stress_rho_floor);
    breaks.extend(pts);
    breaks.push(1.0);

    let phi = 0.5 * (5.0_f64.sqrt() - 1.0);
    for win in breaks.windows(2) {
        let (lo, hi) = (win[0], win[1]);
        if hi - lo <= 1e-15 {
            continue;
        }
        if is_positive_semidefinite(&floor_corr_matrix(corr, hi), STRESS_PSD_TOL)? {
            return bisect_psd_floor(corr, lo, hi);
        }
        // min_eig(max(R, u)) is concave on the affine segment [lo, hi], so check any interior peak.
        let (mut ga, mut gb) = (lo, hi);
        let mut c = gb - phi * (gb - ga);
        let mut d = ga + phi * (gb - ga);
        let mut fc = corr_matrix_diagnostics(&floor_corr_matrix(corr, c))?.min_eigenvalue;
        if fc >= -STRESS_PSD_TOL {
            return bisect_psd_floor(corr, lo, c);
        }
        let mut fd = corr_matrix_diagnostics(&floor_corr_matrix(corr, d))?.min_eigenvalue;
        if fd >= -STRESS_PSD_TOL {
            return bisect_psd_floor(corr, lo, d);
        }
        for _ in 0..32 {
            if fc < fd {
                ga = c;
                c = d;
                fc = fd;
                d = ga + phi * (gb - ga);
                fd = corr_matrix_diagnostics(&floor_corr_matrix(corr, d))?.min_eigenvalue;
                if fd >= -STRESS_PSD_TOL {
                    return bisect_psd_floor(corr, lo, d);
                }
            } else {
                gb = d;
                d = c;
                fd = fc;
                c = gb - phi * (gb - ga);
                fc = corr_matrix_diagnostics(&floor_corr_matrix(corr, c))?.min_eigenvalue;
                if fc >= -STRESS_PSD_TOL {
                    return bisect_psd_floor(corr, lo, c);
                }
            }
            if gb - ga <= 1e-12 {
                break;
            }
        }
    }
    Ok(floor_corr_matrix(corr, 1.0))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::strategy::portfolio_risk::{
        BasisPortfolioCapRequest, BasisSymbolInput, allocate_basis_portfolio_caps,
        portfolio_vol_and_rc,
    };

    fn assert_close(actual: f64, expected: f64, tol: f64) {
        assert!(
            actual.is_finite() && (actual - expected).abs() <= tol,
            "expected {expected} +/- {tol}, got {actual}"
        );
    }

    fn corr_from_factors(factors: &[[f64; 3]]) -> Vec<Vec<f64>> {
        let norms: Vec<[f64; 3]> = factors
            .iter()
            .map(|r| {
                let n = (r[0] * r[0] + r[1] * r[1] + r[2] * r[2]).sqrt();
                [r[0] / n, r[1] / n, r[2] / n]
            })
            .collect();
        let m = norms.len();
        let mut corr = vec![vec![0.0_f64; m]; m];
        for i in 0..m {
            for j in 0..m {
                corr[i][j] = if i == j {
                    1.0
                } else {
                    norms[i][0] * norms[j][0]
                        + norms[i][1] * norms[j][1]
                        + norms[i][2] * norms[j][2]
                };
            }
        }
        corr
    }

    #[test]
    fn equicorrelated_spectral_diagnostics_match_analytic_values() {
        let n = 5;
        let rho = 0.80;
        let corr: Vec<Vec<f64>> = (0..n)
            .map(|i| (0..n).map(|j| if i == j { 1.0 } else { rho }).collect())
            .collect();

        let diag = corr_matrix_diagnostics(&corr).expect("valid equicorrelated matrix");
        assert_eq!(diag.dimension, 5);
        assert!(diag.is_psd);
        assert_close(diag.max_eigenvalue, 4.2, 1e-11);
        assert_close(diag.min_eigenvalue, 0.2, 1e-11);
        assert_close(diag.condition_number.expect("finite cond"), 21.0, 1e-10);
        assert_close(diag.pc1_variance_share, 0.84, 1e-11);
        for &eig in &diag.eigenvalues[1..] {
            assert_close(eig, 0.2, 1e-11);
        }
    }

    #[test]
    fn non_psd_correlation_matrix_is_diagnosed_and_rejected_fail_closed() {
        let non_psd = vec![
            vec![1.0, 0.9, 0.9],
            vec![0.9, 1.0, -0.9],
            vec![0.9, -0.9, 1.0],
        ];
        assert!(!is_positive_semidefinite(&non_psd, 1e-8).expect("eigensolver ok"));
        let diag = corr_matrix_diagnostics(&non_psd).expect("diagnostics inspect non-psd");
        assert!(!diag.is_psd);
        assert!(diag.min_eigenvalue < -0.5);
        assert!(diag.condition_number.is_none());

        assert!(validate_corr_matrix(&non_psd, 3).is_err());
        assert!(stressed_corr_matrix(&non_psd, 0.70).is_err());
        assert!(stressed_corr_matrix_convex(&non_psd, 0.70).is_err());
        assert!(portfolio_vol_and_rc(&[0.3, 0.3, 0.4], &[0.02, 0.02, 0.02], &non_psd).is_err());

        let req = BasisPortfolioCapRequest {
            total_cap_usd: 500.0,
            min_symbol_cap_usd: 50.0,
            max_symbol_cap_usd: 300.0,
            clip_fraction: 0.5,
            stress_rho_floor: 0.70,
            symbols: vec![
                BasisSymbolInput {
                    symbol: "NVDA".to_owned(),
                    sigma_bps: 10.0,
                },
                BasisSymbolInput {
                    symbol: "AMD".to_owned(),
                    sigma_bps: 15.0,
                },
                BasisSymbolInput {
                    symbol: "MU".to_owned(),
                    sigma_bps: 20.0,
                },
            ],
            corr: non_psd,
        };
        assert!(allocate_basis_portfolio_caps(&req).is_err());
    }

    #[test]
    fn elementwise_floor_counterexample_falls_back_to_psd_convex_shrinkage() {
        // Low-rank 5x5 factor correlation matrix where elementwise max(R, 0.70) breaks PSD.
        let r = corr_from_factors(&[
            [0.90, 0.40, 0.1732],
            [0.10, 0.98, 0.172],
            [0.75, 0.50, 0.433],
            [0.35, 0.92, 0.176],
            [0.55, 0.75, 0.367],
        ]);
        assert!(is_positive_semidefinite(&r, 1e-8).expect("valid PSD input"));

        let naive_floor: Vec<Vec<f64>> = r
            .iter()
            .enumerate()
            .map(|(i, row)| {
                row.iter()
                    .enumerate()
                    .map(|(j, &v)| if i == j { 1.0 } else { v.max(0.70) })
                    .collect()
            })
            .collect();
        assert!(
            !is_positive_semidefinite(&naive_floor, 1e-8).expect("naive floor check"),
            "counterexample naive elementwise floor must break PSD"
        );

        let stressed = stressed_corr_matrix(&r, 0.70).expect("PSD-safe fallback");
        assert!(is_positive_semidefinite(&stressed, 1e-8).expect("stressed PSD"));
        for i in 0..5 {
            assert_close(stressed[i][i], 1.0, 1e-12);
            for j in 0..5 {
                if i != j {
                    assert!(
                        stressed[i][j] >= r[i][j].max(0.70) - 1e-12,
                        "off-diagonal ({i},{j})={} < floor",
                        stressed[i][j]
                    );
                }
            }
        }

        let convex = stressed_corr_matrix_convex(&r, 0.70).expect("convex stress");
        assert!(is_positive_semidefinite(&convex, 1e-8).expect("convex PSD"));
        let w = [0.2; 5];
        let vols = [0.02; 5];
        let (base_vol, _) = portfolio_vol_and_rc(&w, &vols, &r).expect("base vol");
        let (convex_vol, rcs) = portfolio_vol_and_rc(&w, &vols, &convex).expect("convex vol");
        assert!(convex_vol > base_vol);
        assert_close(rcs.iter().sum(), 1.0, 1e-12);
    }

    #[test]
    fn negative_correlation_psd_fallback_still_dominates_floor_and_stays_psd() {
        // 3x3 rank-2 valid PSD matrix where two pairs are negative / low and one is high,
        // or 4x4 valid PSD matrix where naive floor breaks PSD with negative entries.
        let r = corr_from_factors(&[
            [1.0, 0.0, 0.0],
            [-0.5, 0.8660254, 0.0],
            [0.85, 0.5267827, 0.0],
        ]);
        assert!(is_positive_semidefinite(&r, 1e-8).expect("input PSD"));
        let stressed = stressed_corr_matrix(&r, 0.70).expect("fallback PSD");
        assert!(is_positive_semidefinite(&stressed, 1e-8).expect("result PSD"));
        for i in 0..3 {
            for j in 0..3 {
                if i != j {
                    assert!(stressed[i][j] >= r[i][j].max(0.70) - 1e-12);
                }
            }
        }
    }

    #[test]
    fn stressed_corr_matrix_is_monotone_across_codex_five_asset_boundary() {
        let r = corr_from_factors(&[
            [0.90, 0.40, 0.1732],
            [0.10, 0.98, 0.172],
            [0.75, 0.50, 0.433],
            [0.35, 0.92, 0.176],
            [0.55, 0.75, 0.367],
        ]);
        let w = [0.2; 5];
        let vols = [10.0; 5];
        let floors = [0.50, 0.70, 0.80, 0.88, 0.885, 0.89, 0.90, 0.95, 1.0];
        let mut prev_mat: Option<Vec<Vec<f64>>> = None;
        let mut prev_vol = -1.0_f64;

        for &floor in &floors {
            let m = stressed_corr_matrix(&r, floor).expect("PSD stressed corr");
            validate_corr_matrix(&m, 5).expect("valid PSD corr");
            assert!(is_positive_semidefinite(&m, STRESS_PSD_TOL).expect("psd check"));
            let (vol, _) = portfolio_vol_and_rc(&w, &vols, &m).expect("vol ok");
            assert!(
                vol >= prev_vol - 1e-11,
                "portfolio vol dropped at floor={floor}: {vol} < {prev_vol}"
            );
            for i in 0..5 {
                assert_close(m[i][i], 1.0, 1e-12);
                for j in 0..5 {
                    if i != j {
                        assert!(m[i][j] >= r[i][j].max(floor) - 1e-12);
                        if let Some(prev) = &prev_mat {
                            assert!(
                                m[i][j] >= prev[i][j] - 1e-12,
                                "entry ({i},{j}) dropped at floor={floor}: {} < {}",
                                m[i][j],
                                prev[i][j]
                            );
                        }
                    }
                }
            }
            prev_mat = Some(m);
            prev_vol = vol;
        }
    }
}
