"""Compare paired first-exit replay evidence, not an exchange simulator.

Analyze identical pre-route roots and aggregate their complete paths. A root is
a holding segment, not a retry. No estimates of queue position or execution are
created here. Missing marks, funding, fees or execution evidence block evaluation.
"""

from __future__ import annotations

import ast
from collections import Counter
from dataclasses import dataclass, field
from datetime import date, datetime
from decimal import Decimal, localcontext
from pathlib import Path
from typing import Any
from zoneinfo import ZoneInfo

if __package__:
    from .lakehouse_grid import assert_no_sealed_reference
    from .pair_basis_evidence import HEX64, amount, digest, label, natural, require, run_stdin
else:
    from lakehouse_grid import assert_no_sealed_reference
    from pair_basis_evidence import HEX64, amount, digest, label, natural, require, run_stdin

ZERO = Decimal(0)
DAY_MS = 86_400_000
REGIMES = ("us_rth", "pre_market", "post_market", "off_hours", "unknown")
ROUTES = ("arcus_trade_xyz", "trade_xyz_entropy", "other")
CASH_FIELDS = ("trade_cash_usd", "inventory_change_usd", "net_fee_expense_usd", "funding_usd")
CALENDAR = Path(__file__).resolve().parents[1] / "src/strategy/rwa_calendar.rs"


def _calendar() -> tuple[set[date], set[date]]:
    """Load exactly the two static Rust date tables. Do not maintain a second list."""
    source = CALENDAR.read_text(encoding="utf-8")

    def dates(name: str) -> set[date]:
        header = f"pub const {name}: &[(i32, u32, u32)] = &["
        require(source.count(header) == 1, "calendar_definition")
        body, close, _ = source.split(header)[1].partition("];")
        require(close, "calendar_definition")
        try:
            values = [date(*parts) for parts in ast.literal_eval("[" + body + "]")]
        except SyntaxError as exc:
            raise ValueError("calendar_definition") from exc
        require(values == sorted(set(values)) and {d.year for d in values} == set(range(2024, 2029)))
        return set(values)

    return dates("US_EQUITY_HOLIDAYS"), dates("US_EQUITY_EARLY_CLOSES_1300_ET")


def _regime(ms: int, holidays: set[date], half_days: set[date]) -> str:
    local = datetime.fromtimestamp(ms // 1000, ZoneInfo("America/New_York"))
    day, minute = local.date(), 60 * local.hour + local.minute
    if not 2024 <= day.year <= 2028:
        return "unknown"
    if day.weekday() >= 5 or day in holidays:
        return "off_hours"
    close = 780 if day in half_days else 960
    if 240 <= minute < 570:
        return "pre_market"
    if 570 <= minute < close:
        return "us_rth"
    if close <= minute < close + 240:
        return "post_market"
    return "off_hours"


def _duration(intervals: list[tuple[int, int]]) -> int:
    elapsed = stop = 0
    for start, end in sorted(intervals):
        elapsed += max(0, end - max(stop, start))
        stop = max(stop, end)
    return elapsed


@dataclass
class _Arm:
    counts: Counter = field(default_factory=Counter)
    qty: Decimal = ZERO
    filled: Decimal = ZERO
    cash: Decimal = ZERO
    open_notional: Decimal = ZERO
    longest_ms: int = 0
    intervals: list[tuple[int, int]] = field(default_factory=list)
    groups: dict[str, dict[str, Any]] = field(default_factory=dict)
    incomplete: bool = False

    def add(self, root: dict, arm: dict, cutoff: int, gaps: set[str]) -> None:
        self.counts["roots"] += 1
        size = amount(root["qty"], positive=True)
        self.qty += size
        filled = amount(arm["first_attempt_filled"])
        attempts = natural(arm["leg1_attempts"], zero=True)
        require(ZERO <= filled <= size)
        require(arm["actual_route"] in ("post_only", "ioc", "no_submission"))
        require(bool(attempts) == (arm["actual_route"] != "no_submission") and (attempts or not filled))
        require(not attempts or arm["planned_route"] == arm["actual_route"], "planned_submit_mismatch")
        self.counts["attempts"] += attempts
        self.counts["submitted"] += int(bool(attempts))
        self.counts["zero_submit"] += int(not attempts)
        self.counts["first_positive"] += int(filled > 0)
        self.filled += filled
        for start, end in arm["wait_intervals_ms"]:
            require(root["decision_ms"] <= natural(start) <= natural(end) <= cutoff)
            self.intervals.append((start, end))
        open_qty = amount(arm["open_qty"])
        exposure = amount(arm["open_notional_usd"])
        require(0 <= open_qty <= size and exposure >= 0 and bool(exposure) == bool(open_qty))
        require(not filled or size - open_qty >= filled)
        require(attempts or open_qty == size)
        self.open_notional += exposure
        terminal = natural(arm["position_observed_ms"])
        require(root["decision_ms"] <= terminal <= cutoff)
        if open_qty:
            require(terminal == cutoff)
        self.longest_ms = max(self.longest_ms, terminal - root["opened_ms"])
        closed = not open_qty and arm["terminal_complete"] is True
        self.counts["closed"] += int(closed)
        if arm["terminal_complete"] is not True:
            gaps.add("unresolved_terminal")
        if natural(arm.get("followed_through_ms", 0), zero=True) < max(root["opened_ms"] + DAY_MS, terminal):
            gaps.add("right_censored")
        cash = None
        if (
            arm["valuation_ms"] == cutoff
            and arm.get("funding_complete") is True
            and arm.get("fx_complete") is True
            and all(arm.get(k) is not None for k in CASH_FIELDS)
        ):
            trade, inventory, fees, funding = [amount(arm[k]) for k in CASH_FIELDS]
            cash = trade + inventory - fees + funding
            self.cash += cash
            self.counts["costed"] += 1
        else:
            self.incomplete = True
            gaps.add("incomplete_cash")
        for key in (root["route"], root["regime"], arm["actual_route"]):
            group = self.groups.setdefault(
                key, {"costed": 0, "roots": 0, "closed": 0, "first_positive": 0, "net_usd": ZERO}
            )
            group["roots"] += 1
            group["closed"] += int(closed)
            group["first_positive"] += int(filled > 0)
            if cash is not None:
                group["costed"] += 1
                group["net_usd"] += cash

    def report(self) -> dict:
        for group in self.groups.values():
            if group["costed"] != group["roots"]:
                group.pop("net_usd", None)
        return {
            **self.counts,
            "net_usd": None if self.incomplete else self.cash,
            "quantity_fill_rate": self.filled / self.qty if self.qty else None,
            "first_fill_rate": Decimal(self.counts["first_positive"]) / self.counts["submitted"]
            if self.counts["submitted"]
            else None,
            "closed_rate": Decimal(self.counts["closed"]) / self.counts["roots"] if self.counts["roots"] else None,
            "open_notional_usd": self.open_notional,
            "longest_exposure_ms": self.longest_ms,
            "wait_union_ms": _duration(self.intervals),
            "groups": self.groups,
        }


def _index(rows: list[dict]) -> dict[str, dict]:
    indexed = {row["root_digest"]: row for row in rows}
    require(len(indexed) == len(rows), "duplicate_outcome")
    return indexed


def _plan_matches(arm: dict, policy: str) -> bool:
    """Rust reports the feasible plan, after price and size checks."""
    actual = arm["planned_route"]
    if actual == "none":
        return arm.get("reason") == "infeasible" and arm["actual_route"] == "no_submission"
    if arm.get("reason") == "passive_infeasible":
        return policy == "post_only" and actual == "ioc"
    return actual == policy


def _compare(bundle: dict) -> dict:
    require(bundle["schema"] == "pair_basis_exit_paths_v1")
    assert_no_sealed_reference(bundle)
    cutoff = natural(bundle["cutoff_ms"])
    start = natural(bundle["start_ms"])
    require(start < cutoff)
    require(HEX64.fullmatch(bundle["tape_digest"]))
    roots: dict[str, dict] = {}
    seen = set()
    gaps: set[str] = set()
    switches: list[int] = []
    calendar = _calendar()
    for root in bundle["roots"]:
        key = (label(root["slot"]), label(root["holding_segment"]))
        require(key not in seen, "duplicate_holding_segment")
        seen.add(key)
        require(root["regime"] in REGIMES and root["route"] in ROUTES)
        decision = natural(root["decision_ms"])
        require(start <= decision < cutoff and natural(root["opened_ms"]) <= decision)
        require(natural(root["available_ms"]) <= decision and HEX64.fullmatch(root["state_digest"]))
        for flag in ("equity", "eligible", "bypass", "timed_out", "calendar_covered"):
            require(type(root[flag]) is bool)
        if root["equity"] and (not root["calendar_covered"] or root["regime"] == "unknown"):
            gaps.add("missing_calendar")
        elif root["equity"] and root["regime"] != _regime(decision, *calendar):
            gaps.add("contradictory_calendar")
        require(not root["timed_out"] or not root["eligible"])
        require(not root["bypass"] or root["eligible"])
        roots[digest(root)] = root
    a, b = _index(bundle["A"]), _index(bundle["B"])
    require(a.keys() == roots.keys() == b.keys(), "unpaired_root")
    if not roots:
        gaps.add("no_candidates")
    baseline, variant = _Arm(), _Arm()
    for key, root in roots.items():
        ra, rb = a[key], b[key]
        route = "post_only" if root["eligible"] and not root["bypass"] else "ioc"
        target = (
            root["equity"]
            and root["calendar_covered"]
            and root["regime"] == "us_rth"
            and root["route"] == "arcus_trade_xyz"
        )
        route_b = "ioc" if target else route
        require(
            _plan_matches(ra, route)
            and _plan_matches(rb, route_b)
            and (route != route_b or ra["planned_route"] == rb["planned_route"]),
            "unexpected_policy_difference",
        )
        if ra["planned_route"] == rb["planned_route"]:
            require(
                ra["actual_route"] == rb["actual_route"]
                and amount(ra["first_attempt_filled"]) == amount(rb["first_attempt_filled"]),
                "uncontrolled_first_attempt",
            )
        elif ra["actual_route"] == "post_only" and rb["actual_route"] == "ioc":
            switches.append(root["decision_ms"] // DAY_MS)
        baseline.add(root, ra, cutoff, gaps)
        variant.add(root, rb, cutoff, gaps)
    if not switches:
        gaps.add("no_observed_switch")
    if bundle["roots"] and (
        bundle.get("coverage_complete") is not True or bundle.get("causal_replay_verified") is not True
    ):
        gaps.add("unverified_replay")
    return {
        "schema": "pair_basis_exit_comparison_v1",
        "input_digest": digest(bundle),
        "status": "INCOMPLETE_EVIDENCE" if gaps else "PAIRED_ONLY",
        "reasons": sorted(gaps),
        "A": baseline.report(),
        "B": variant.report(),
        "actual_switches": len(switches),
        "actual_switch_days": len(set(switches)),
        "paired_delta_usd": None if gaps else variant.cash - baseline.cash,
    }


def compare_exit_paths(bundle: dict) -> dict:
    with localcontext() as ctx:
        ctx.prec = 160
        return _compare(bundle)


if __name__ == "__main__":
    raise SystemExit(run_stdin(compare_exit_paths))
