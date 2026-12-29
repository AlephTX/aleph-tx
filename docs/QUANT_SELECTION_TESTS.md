# Calibrating selection on paired net cash

The [offline diagnostic](../scripts/quant_selection_calibration.py) asks whether any member of a frozen candidate family earns more net cash per window than a fixed baseline. On persistent synthetic noise, all three comparison methods either missed planted gains or flagged too many false positives in the experiment below. **The scores cannot authorize a promotion, order or change to risk limits.**

## Reproduce the controls

Run from the repository root with Python 3.11 or later. The command generates its own data in memory, prints aggregate JSON and takes no path, account or network inputs.

```sh
python3 -BS -m unittest -v scripts.test_quant_selection_calibration
python3 -BS scripts/quant_selection_calibration.py --seed 42 --repetitions 200 --n-boot 499 --avg-block-len 8
```

Each of 200 markets has 128 windows and three independent Gaussian series. Each series starts at unit variance and evolves as `x[t] = ρ x[t-1] + sqrt(1-ρ²) z[t]` with standard normal innovations. The seven columns are the three series, their negatives and a copy of the second series. The common baseline is zero. The positive control adds 0.8 per window to the first series before taking its negative, so only one candidate has positive expected net cash. All cases share shocks and resampling seeds within a repetition. These are abstract cash units with no trading or fill simulation.

| Case | Raw DSR > .95 | Effective DSR > .95 | SPA p ≤ .05 | Any adjusted p ≤ .05 | First long flagged | Any false positive after stepdown |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| IID noise | 0 | 0 | 19 | 15 | 3 | 15 |
| AR(1) noise, ρ = .65 | 0 | 39 | 48 | 46 | 7 | 46 |
| AR(1), ρ = .65, planted gain | 40 | 198 | 199 | 198 | 198 | 33 |

Every entry counts markets out of 200. SPA checks the entire family. Stepdown gives adjusted per-arm results, so it can flag both a true gain and a false positive in one market. The two DSR columns count screens of the sample Sharpe winner. Their thresholds have a different interpretation from a family error target.

In the persistent null case, 46/200 markets (23%) produced at least one stepdown discovery at a nominal 5% level. The Monte Carlo standard error of that observed rate is about 3 percentage points. In the planted case raw DSR flagged just 40/200 markets. Neither result estimates the error rate in any AlephTX route. The block length, finite horizon, serial dependence and mirrored candidates all affect these comparisons. More bootstrap draws reduce simulation noise but cannot repair a misspecified null model.

## Compare a frozen family in memory

```python
from scripts.quant_selection_calibration import compare_net_cash

baseline = {t: (t % 5) - 2.0 for t in range(64)}
delta = {t: (t % 7) - 3.0 for t in baseline}
family = {
    "forward": {t: baseline[t] + delta[t] for t in baseline},
    "reverse": {t: baseline[t] - delta[t] for t in baseline},
}
report = compare_net_cash(family, baseline, avg_block_len=4, n_boot=1999, seed=42)
assert report["diagnostic_only"]
assert report["mirror_pairs"] == [["forward", "reverse"]]
```

Use one research track, one capital budget, a common cost model and the same scheduled non-overlapping windows for every arm. Provide net USD increments, including known zero windows and all fees, hedge costs and applicable funding. Supply actual after-cost results for each searched direction. Reversing an actual trade can change its costs. The API never manufactures a reverse arm.

Inputs are mappings from unique integer window starts to finite floats or integers. The caller must check uniqueness **before** constructing the mappings and independently verify calendar completeness, tape provenance, causal availability, final inventory accounting, and that the baseline and candidate list were frozen. A panel missing the same regularly spaced rows everywhere can appear regular. The API cannot attest to any of those external facts.

The function sorts the baseline times, rejects irregular spacing, and requires each candidate to have exactly that calendar. It raises `ValueError` for empty, short, nonfinite or constant-difference panels and invalid parameters. At least 16 windows and four mean block lengths are required as computational guards. They provide no statistical sufficiency guarantee. Missing evidence invalidates the comparison. Preserve the attempted family in the research ledger and investigate gaps before reassessment.

## Reading the statistics

1. Subtract baseline net cash on each timestamp. For each differential, divide the mean by its [Newey–West standard error](../scripts/audit_multiple_testing_overfitting.py) to obtain a one-sided score. Report lag-one autocorrelation, the naive score and the HAC lag alongside it. No annualization is applied.
2. Draw circular time blocks with geometric lengths, restarting uniformly with probability `1 / avg_block_len` each step. Each replicate uses **one time index sequence for all arms**. Bootstrap scores use centered differences and the original HAC scales, held fixed across resamples. This is a fixed-scale variant of the procedures below.
3. For the family null that every mean difference is nonpositive, apply [Hansen's SPA consistent recentering, sections 2–3](https://doi.org/10.1198/073500105000000063). Keep the original mean only for scores below `-sqrt(2 log log T)` in each simulated null. Compare the largest simulated score, floored at zero, to the similarly floored observed maximum.
4. Separately, use the centered null for all arms in [Romano–Wolf stepdown, Algorithm 4.1](https://www.econstor.eu/bitstream/10419/162422/1/econwp219.pdf#page=6). Sort by decreasing observed score. Compare each score to the bootstrap maximum over itself and all remaining arms. Enforce nondecreasing adjusted p-values in that order. Both methods count ties as exceedances and use `(hits + 1) / (n_boot + 1)`.
5. For sensitivity, run the existing [deflated Sharpe report](../scripts/audit_multiple_testing_overfitting.py) on the same paired increments. Compare [DSR using cross-trial dispersion](https://www.davidhbailey.com/dhbpapers/deflated-sharpe.pdf#page=8) at both the raw count and the repository's correlation-based effective rank. The effective rank squares correlations, so identical copies and opposite directions both look redundant. Searching both signs lets the researcher select a positive deviation either way. The joint maxima preserve this distinction. The report identifies exact duplicate groups and approximately opposite standardized profiles, keeping every submitted column.

All tests condition on the submitted family. They cannot correct for unlogged searches, adaptively reused evaluation windows, or hindsight about a benchmark. Before interpreting any result, predeclare a time scale and block-length sensitivity analysis, test realistic nulls and planted effects on independent development simulations, and report uncertainty. Sparse fills, overlapping exposures, regime changes or too few independent blocks can invalidate inference. A small p-value does not establish economic viability, capacity or execution safety.
