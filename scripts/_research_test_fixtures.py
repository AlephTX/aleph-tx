"""Synthetic reports for research pipeline integration tests."""

from hashlib import sha256


def attach_tape_binding(report):
    """Label every synthetic scored variant with the same synthetic cohort."""
    for row in report["windows"]:
        row["tape_sha256"] = sha256(row["window_id"].encode()).hexdigest()
    reports = [*report["param_neighborhood"], *report["latency_cohorts"].values()]
    center_net = sum(row.get("net_cash_usd", row.get("portfolio_net_cash_usd")) for row in report["windows"])
    for variant in reports:
        factor = variant.get("net_cash_usd", variant.get("net_usd")) / center_net
        variant["windows"] = [
            {"window_id": row["window_id"], "tape_sha256": row["tape_sha256"],
             "net_cash_usd": row.get("net_cash_usd", row.get("portfolio_net_cash_usd")) * factor,
             **({"funding_evidence_complete": True} if variant.get("funding_evidence_complete") else {})}
            for row in report["windows"]
        ]
    return report


def healthy_metrics(*, with_funding=True, with_duration=False):
    """Synthetic realized zero funding for each marked symbol, neighbor, and latency arm."""
    result = {
        "track": "track02",
        "windows": [
            {
                "window_id": f"W{i + 1:02d}",
                "portfolio_unverified_settlement_slots": 0,
                "terminal_drain_verified": True,
                "net_cash_usd": 4.0 + (i % 3),
                "traded_notional_usd": 20_000.0,
                "max_drawdown_usd": 5.0,
                "symbols": {"NVDA": 1.6, "AAPL": 1.4, "META": 1.0 + (i % 3)},
            }
            for i in range(6)
        ],
        "param_neighborhood": [
            {"param": "entry_z", "label": "+10%", "net_usd": 28.0},
            {"param": "entry_z", "label": "-10%", "net_usd": 27.0},
            {"param": "half_life", "label": "+20%", "net_usd": 26.0},
            {"param": "half_life", "label": "-20%", "net_usd": 25.0},
        ],
        "latency_cohorts": {
            "10/310": {"net_cash_usd": 30.0, "single_leg_orphans": 1, "entries_filled": 100},
            "310/310_feed250": {"net_cash_usd": 24.0, "single_leg_orphans": 2, "entries_filled": 100},
        },
    }
    for idx, window in enumerate(result["windows"]):
        if with_duration:
            window.update(eval_start_ms=idx * 36_000_000, eval_end_ms=(idx + 1) * 36_000_000, max_gap_ms=100)
        if with_funding:
            window["symbols"] = [
                {"symbol": symbol, "report": {"net_cash_usd": net, **_audited_funding(net)}}
                for symbol, net in window["symbols"].items()
            ]
            window.update(_audited_funding(window["net_cash_usd"]))
    if with_funding:
        for neighbor in result["param_neighborhood"]:
            neighbor.update(_audited_funding(neighbor["net_usd"]))
        for cohort in result["latency_cohorts"].values():
            cohort.update(_audited_funding(cohort["net_cash_usd"]))
    return attach_tape_binding(result)


def _audited_funding(net):
    return {
        "funding_evidence_complete": True,
        "funding_attribution": {
            "realized_funding_net_usd": 0.0, "unverified_settlement_slots": 0,
            "net_cash_with_realized_funding_usd": net,
        },
    }
