"""Read-only, deterministic drift transitions and explanatory four-factor attribution.

The caller owns prior state and retains the private mapping of slice indices.
No alerts are transmitted. The factor fit explains aligned historical changes,
never feeds entry eligibility and is unavailable for deficient evidence.
"""

from __future__ import annotations

import math
from collections import defaultdict
from decimal import Decimal

if __package__:
    from .audit_multiple_testing_overfitting import newey_west_hac_variance
    from .lakehouse_grid import assert_no_sealed_reference
    from .pair_basis_comparison import REGIMES
    from .pair_basis_evidence import HEX64, amount, digest, label, natural, require, run_stdin
else:
    from audit_multiple_testing_overfitting import newey_west_hac_variance
    from lakehouse_grid import assert_no_sealed_reference
    from pair_basis_comparison import REGIMES
    from pair_basis_evidence import HEX64, amount, digest, label, natural, require, run_stdin

FACTORS = ("direction_bp", "volatility_jump_bp", "passive_carry_bp", "median_spread_bp")
LOW = ("first_fill_rate", "quantity_fill_rate", "net_bp", "markout_bp")
HIGH = ("mean_wait_ms", "open_share")
ZERO = Decimal(0)


def _dot(x: list[float], y: list[float]) -> float:
    return math.fsum(a * b for a, b in zip(x, y, strict=True))


def _fit(y: list[float], columns: list[list[float]], lag: int) -> dict:
    # A small reorthogonalized QR. Put the constant last, so the last
    # orthonormal column / R[-1,-1] gives the exact intercept influence weights.
    n = len(y)
    columns = [*columns, [1.0] * n]
    width = len(columns)
    q: list[list[float]] = []
    r = [[0.0] * width for _ in range(width)]
    for j, x in enumerate(columns):
        w = list(x)
        for _ in range(2):
            for i, v in enumerate(q):
                proj = _dot(w, v)
                r[i][j] += proj
                w = [a - proj * b for a, b in zip(w, v, strict=True)]
        r[j][j] = math.sqrt(_dot(w, w))
        if r[j][j] <= 1e-8 * math.sqrt(_dot(x, x)):
            return {"status": "INSUFFICIENT_RANK"}
        q.append([v / r[j][j] for v in w])
    beta = [0.0] * width
    for j in reversed(range(width)):
        beta[j] = (_dot(q[j], y) - _dot(r[j], beta)) / r[j][j]
    residual = [t - _dot(list(row), beta) for t, row in zip(y, zip(*columns, strict=True), strict=True)]
    influence = [n * u * w / r[-1][-1] for u, w in zip(residual, q[-1], strict=True)]
    se = math.sqrt(newey_west_hac_variance(influence, lag) / n)
    if se <= 1e-12 * max(1.0, max(abs(v) for v in y)):
        return {"status": "DEGENERATE_UNCERTAINTY"}
    alpha = beta[-1]
    return {
        "status": "EXPLANATORY_ONLY",
        "loadings": dict(zip(FACTORS, beta[:-1], strict=True)),
        "intercept_bp": alpha,
        "hac_se_bp": se,
        "t_alpha": alpha / se,
        "asymptotic_95_interval_bp": [alpha - 1.95996398454 * se, alpha + 1.95996398454 * se],
        "max_abs_residual_bp": max(abs(v) for v in residual),
    }


def risk_decomposition(plan: dict, data: dict) -> dict:
    lag = natural(plan["lag"], zero=True)
    minimum = natural(plan["minimum_periods"])
    step = natural(plan["period_ms"])
    start = natural(plan["start_ms"])
    count = natural(plan["periods"])
    rows = data["grid"]
    if (
        data.get("cash_status") != "reconciled"
        or len(rows) != count
        or count < max(minimum, len(FACTORS) + 2, (lag + 1) * 2)
    ):
        return {"status": "INSUFFICIENT_COVERAGE"}
    y: list[float] = []
    columns: list[list[float]] = [[] for _ in FACTORS]
    for i, row in enumerate(rows):
        opening = start + i * step
        if (
            row.get("start_ms") != opening
            or row.get("end_ms") != opening + step
            or row.get("funding_covered") is not True
            or row.get("carry_fixed_ms") != opening
            or any(row.get(key) is None for key in (*FACTORS, "net_bp"))
        ):
            return {"status": "INSUFFICIENT_COVERAGE"}
        y.append(float(amount(row["net_bp"])))
        for key, values in zip(FACTORS, columns, strict=True):
            values.append(float(amount(row[key])))
    return {
        **_fit(y, columns, lag),
        "lag": lag,
        "periods": count,
        "worst_period_bp": min(y),
        "best_period_bp": max(y),
    }


def _metrics(samples: list[dict], horizon: int, end_ms: int) -> dict | None:
    attempted = filled = 0
    qty = executed = basis = cash = wait = at_risk = markout = ZERO
    for s in samples:
        if s.get("complete") is not True or s.get("net_usd") is None or s.get("future_mid") is None:
            return None
        t = natural(s["decision_ms"])
        if s["observed_ms"] != t + horizon or s["observed_ms"] >= end_ms:
            return None
        require(s["side"] in ("buy", "sell"))
        px = amount(s["decision_price"], positive=True)
        observed = amount(s["future_mid"], positive=True)
        markout += (1 if s["side"] == "buy" else -1) * (observed / px - 1)
        size = amount(s["qty"], positive=True)
        done = amount(s["first_filled"])
        require(ZERO <= done <= size and type(s["submitted"]) is bool and (s["submitted"] or not done))
        attempted += int(s["submitted"])
        filled += int(done > 0)
        qty += size
        executed += done
        wait += natural(s["wait_ms"], zero=True)
        basis += amount(s["initial_notional_usd"], positive=True)
        cash += amount(s["net_usd"])
        open_notional = amount(s["open_notional_usd"])
        require(open_notional >= 0)
        at_risk += open_notional
    if not attempted:
        return None
    return {
        "first_fill_rate": Decimal(filled) / attempted,
        "quantity_fill_rate": executed / qty,
        "net_bp": cash * 10_000 / basis,
        "markout_bp": markout * 10_000 / len(samples),
        "mean_wait_ms": wait / len(samples),
        "open_share": at_risk / basis,
    }


def _slice(row: dict) -> tuple:
    require(row["regime"] in REGIMES and row["regime"] != "unknown")
    require(row["intent"] in ("enter", "exit") and row["route"] in ("post_only", "ioc"))
    return label(row["slot"]), row["regime"], row["intent"], row["route"]


def drift(plan: dict, data: dict) -> dict:
    """Recompute on a fixed grid. A gap resets persistence, never recovers an open alert."""
    start = natural(plan["start_ms"])
    width = natural(plan["window_ms"])
    horizon = natural(plan["markout_ms"])
    minimum = natural(plan["minimum_decisions"])
    patience = natural(plan["consecutive"])
    require(horizon < width)
    stop = natural(data["complete_until_ms"])
    require(start < stop and (stop - start) % width == 0 and (stop - start) // width <= 100_000)
    through = natural(data.get("observations_until_ms", stop))
    require(through >= stop)
    slices = {_slice(s): s for s in plan["slices"]}
    require(slices and len(slices) == len(plan["slices"]))
    grouped: dict[tuple, list] = defaultdict(list)
    seen = {}
    for row in data["decisions"]:
        key = _slice(row)
        require(key in slices)
        decision = natural(row["decision_ms"])
        require(start <= decision < stop)
        window = (decision - start) // width
        ident = (key[0], label(row["decision_key"]))
        if ident in seen:
            require(seen[ident] == row, "contradictory_duplicate")
            continue
        seen[ident] = row
        grouped[key, window].append(row)
    results = []
    for index, (key, spec) in enumerate(slices.items()):
        limits = {k: amount(spec["limits"][k]) for k in (*LOW, *HIGH)}
        require(all(0 <= limits[k] <= 1 for k in ("first_fill_rate", "quantity_fill_rate")))
        require(limits["mean_wait_ms"] >= 0 and limits["open_share"] >= 0)
        events = []
        last: dict | None = None
        active = False
        missing = bad = good = 0
        for w in range((stop - start) // width):
            samples = grouped.get((key, w), [])
            last = _metrics(samples, horizon, through) if len(samples) >= minimum else None
            if last is None:
                missing += 1
                good = bad = 0
                continue
            failed = [k for k in LOW if last[k] < limits[k]] + [k for k in HIGH if last[k] > limits[k]]
            bad, good = (bad + 1, 0) if failed else (0, good + 1)
            if (not active and bad == patience) or (active and good == patience):
                active = not active
                transition = "degraded" if active else "recovered"
                ticket = digest({"plan": digest(plan), "slice": index, "window": w, "transition": transition})
                events.append({"ticket": ticket, "window": w, "state": transition, "failed_metrics": failed})
        results.append({"slice": index, "active": active, "missing_windows": missing, "events": events, "last": last})
    return {
        "status": "INCOMPLETE_EVIDENCE" if any(r["missing_windows"] for r in results) else "OBSERVED",
        "slices": results,
    }


def diagnose(bundle: dict) -> dict:
    assert_no_sealed_reference(bundle)
    require(bundle["schema"] == "pair_basis_diagnostics_v1")
    plan = bundle["plan"]
    require(digest(plan) == bundle["plan_digest"] and HEX64.fullmatch(plan["baseline_digest"]))
    require(natural(plan["frozen_ms"]) < natural(plan["start_ms"]))
    if plan["mode"] == "drift":
        result = drift(plan, bundle["data"])
    else:
        require(plan["mode"] == "risk")
        result = risk_decomposition(plan, bundle["data"])
    return dict(result, input_digest=digest(bundle), schema="pair_basis_diagnostics_report_v1", live_authorized=False)


if __name__ == "__main__":
    raise SystemExit(run_stdin(diagnose))
