"""Offline funding-history accounting. Aggregate matches cannot recover wire identities."""

from __future__ import annotations

from collections import Counter

if __package__:
    from .pair_basis_evidence import natural, require, run_stdin
else:
    from pair_basis_evidence import natural, require, run_stdin


def charge(venue: str, rows: int) -> tuple[int, int]:
    """Arcus specifies floor. HL specifies a unit per 20, with partial groups unclear."""
    require(venue in ("hl", "arcus") and natural(rows, zero=True) <= 1000)
    base, fraction = divmod(rows, 20)
    low = 20 + base
    return low, low + int(venue == "hl" and fraction != 0)


def summarize(counts: dict[str, Counter[int]]) -> dict:
    totals = {}
    for venue, groups in counts.items():
        require(venue in ("hl", "arcus"))
        low = high = attempts = ambiguous = 0
        for rows, count in groups.items():
            minimum, maximum = charge(venue, rows)
            attempts += natural(count)
            low += minimum * count
            high += maximum * count
            if minimum != maximum:
                ambiguous += count
        totals[venue] = dict(responses=attempts, weight_min=low, weight_max=high,
                             rounding_unconfirmed=ambiguous)
    return totals


def audit_history(data: dict) -> dict:
    """Reconcile a single legacy sample against the public response histograms."""
    meter, archive = data["observation"], data["responses"]
    require(meter["schema"] == "pair_basis_egress_v1")
    # A legacy listener may attach after process startup. Its initial
    # discontinuities preclude individual verification, even when counts
    # coincide. A changed roster or a truncated window invalidates the join.
    require(set(meter["errors"]) <= {"missing_prefix", "runner_not_observed", "unpriced_or_bounded"}, "invalid_sample")
    require(natural(meter["duration_ms"]) >= 60_000, "short_sample")
    require(archive["near_boundary"] == {}, "ambiguous_boundary")
    require(0 <= natural(archive["elapsed_ms"]) - meter["duration_ms"] <= 4000,
            "different_window")
    histograms = archive["response_histograms"]
    require(set(histograms) == {f"{stream}_{v}" for stream in ("rwa", "crypto") for v in ("hl", "arcus")})
    counts: dict[str, Counter[int]] = {"hl": Counter(), "arcus": Counter()}
    observed = 0
    for label, histogram in histograms.items():
        stream, venue = label.split("_")
        prefix = f"aleph-perp-capture-{stream}/child-"
        children = [counts for proc, counts in meter["processes"].items() if proc.startswith(prefix)]
        require(children, "missing_capture_child")
        rows = Counter()
        for raw, count in histogram.items():
            require(type(raw) is str and raw == str(int(raw)))
            rows[int(raw)] = natural(count)
        attempts = sum(natural(child.get(venue + "_history", 0), zero=True) for child in children)
        require(sum(rows.values()) == attempts, "response_count_mismatch")
        observed += attempts
        counts[venue].update(rows)
    require(observed == natural(archive["unique_public_responses"]))
    require(observed == sum(natural(n) for source in meter["processes"].values()
                            for kind, n in source.items() if kind.endswith("_history")), "unmatched_source")
    return dict(status="AGGREGATE_ONLY", history=summarize(counts), matched_counts=observed,
                individual_attempts_verified=False, shared_ip_complete=False, live_authorized=False)


if __name__ == "__main__":
    raise SystemExit(run_stdin(audit_history))
