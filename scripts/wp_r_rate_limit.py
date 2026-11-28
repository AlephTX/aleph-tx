#!/usr/bin/env python3
"""Shared stdlib-only WP0 freeze enforcement, tiered rolling rate limits, and WP-R2 allocation.

Implements:
1. WP0 stop-research freeze list enforcement (BTC/ETH Core MM, unprotected L1 high-turnover MM,
   $2/M naked taker farming, io:SNDK naked IOC, static VVV, B0_funding_flat).
2. Codex-verified sliding-window `TieredRateLimitGate` across 3 tiers (`40_min`, `canary_45_60`,
   `60_min`), distinguishing client soft cooldown (blocks opens only) from exchange 429 hard
   cooldown (blocks all ops including reduce_ioc), reserving exit capacity even when cancel quota
   is full, and halting opens on 429 in `canary_45_60` mode.
3. WP-R2 per-symbol pre-allocation of `40/60` budget prioritized by marginal edge on
   `selection_dev`, plus blind-holdout retain/eliminate verdict evaluation for G4 and B0.
"""

from __future__ import annotations

from collections import deque
from dataclasses import dataclass
from enum import Enum
import math
from typing import Any, Mapping, Sequence


# --- WP0 Stop-Research Freeze List --------------------------------------------------------------

WP0_STOP_RESEARCH_FREEZE_LIST: dict[str, str] = {
    "btc_eth_core_mm": "BTC/ETH Lighter Core MM (negative pre-fee gross -0.41..-1.07 bp; frozen)",
    "unprotected_l1_high_turnover_mm": "Unprotected L1 high-turnover MM without external ref cancel shield",
    "zero_rebate_naked_taker_farming": "$2/M zero-rebate high-frequency naked taker farming",
    "io_sndk_naked_ioc": "Entropy io:SNDK naked IOC turnover farming (~$150/M)",
    "static_vvv_carry": "Static unconditional VVV carry (0/146 beating HL 9 bp fee)",
    "b0_funding_flat": "B0_funding_flat short-hold funding-flat carry (OOS negative across all sizes, DSR=0.0000)",
}


class WP0FreezeError(ValueError):
    """Raised when a frozen WP0 strategy/market target is invoked without explicit override."""


def classify_wp0_freeze(
    *,
    strategy_id: str | None = None,
    venue: str | None = None,
    symbol: str | None = None,
    arm: str | None = None,
    mode: str | None = None,
) -> str | None:
    """Return the WP0 freeze key if the target/strategy is frozen, else None."""
    strat = (strategy_id or "").strip().lower()
    ven = (venue or "").strip().lower()
    sym = (symbol or "").strip().upper()
    arm_l = (arm or "").strip().lower()
    mode_l = (mode or "").strip().lower()

    if mode_l == "b0_funding_flat" or arm_l == "b0_funding_flat" or "b0_funding_flat" in strat:
        return "b0_funding_flat"
    if sym in ("BTC", "ETH") and ven in ("lighter", "lighter_core", "lighter_std", "lighter_prem"):
        if "basis" not in strat and "carry" not in strat and "b0" not in arm_l and "a0" not in arm_l:
            return "btc_eth_core_mm"
    if sym in ("IO:SNDK", "SNDK") and (
        "naked_ioc" in strat
        or "naked_ioc" in arm_l
        or ven in ("entropy", "io", "hyperliquid", "hl")
    ):
        if "naked" in strat or "ioc" in strat or sym == "IO:SNDK":
            return "io_sndk_naked_ioc"
    if sym == "VVV" and ("static" in strat or "carry" in strat or "static" in arm_l):
        return "static_vvv_carry"
    if "naked_taker" in strat or "2_per_m" in strat or "2usd_m" in strat:
        return "zero_rebate_naked_taker_farming"
    if "unprotected_l1" in strat or "unprotected_mm" in strat or arm_l == "s0_baseline_touch_unprotected":
        return "unprotected_l1_high_turnover_mm"
    return None


def assert_wp0_not_frozen(
    *,
    strategy_id: str | None = None,
    venue: str | None = None,
    symbol: str | None = None,
    arm: str | None = None,
    mode: str | None = None,
    allow_wp0_frozen: bool = False,
) -> None:
    """Enforce WP0 stop-research freeze unless `allow_wp0_frozen=True`."""
    reason_key = classify_wp0_freeze(
        strategy_id=strategy_id,
        venue=venue,
        symbol=symbol,
        arm=arm,
        mode=mode,
    )
    if reason_key is not None and not allow_wp0_frozen:
        desc = WP0_STOP_RESEARCH_FREEZE_LIST[reason_key]
        raise WP0FreezeError(
            f"WP0 stop-research freeze blocks ({reason_key}): {desc} "
            f"[strategy={strategy_id!r}, venue={venue!r}, symbol={symbol!r}, arm={arm!r}, mode={mode!r}]"
        )


def filter_wp0_targets(
    targets: Sequence[Any],
    *,
    strategy_id: str = "mm",
    allow_wp0_frozen: bool = False,
) -> tuple[list[Any], list[dict[str, str]]]:
    """Filter target objects with `.venue` and `.symbol` attributes against WP0 freeze list."""
    kept: list[Any] = []
    excluded: list[dict[str, str]] = []
    for t in targets:
        ven = getattr(t, "venue", None)
        sym = getattr(t, "symbol", None)
        reason = classify_wp0_freeze(strategy_id=strategy_id, venue=ven, symbol=sym)
        if reason is not None and not allow_wp0_frozen:
            excluded.append(
                {
                    "venue": str(ven or ""),
                    "symbol": str(sym or ""),
                    "freeze_key": reason,
                    "reason": WP0_STOP_RESEARCH_FREEZE_LIST[reason],
                }
            )
            continue
        kept.append(t)
    return kept, excluded


# --- Known WP-R Latency & Fee Constants ---------------------------------------------------------

LIGHTER_CORE_STANDARD_LATENCY_MS: tuple[int, int, int] = (0, 300, 300)
LIGHTER_RH_STANDARD_LATENCY_MS: tuple[int, int, int] = (200, 200, 330)
KNOWN_REBATE_BPS: float = 0.0
KNOWN_VENUE_FEES_BPS: dict[str, dict[str, tuple[float, float]]] = {
    "lighter_core_standard": {"rwa": (0.0, 0.0), "crypto": (0.0, 0.0)},
    "lighter_rh_standard": {"rwa": (0.0, 0.0), "crypto": (0.0, 0.0)},
    "arcus": {"rwa": (0.0, 2.25), "crypto": (1.50, 4.50)},
}


# --- Sliding-Window Tiered Rate-Limit Gate ------------------------------------------------------

class AdmissionStatus(str, Enum):
    ADMITTED = "admitted"
    SOFT_COOLDOWN = "soft_cooldown"
    SOFT_ENTRY_CAP = "soft_entry_cap"
    QUOTA_EXHAUSTED = "quota_exhausted"
    EXTERNAL_COOLDOWN = "external_cooldown"
    HALTED_429 = "halted_429"


@dataclass(frozen=True)
class TieredLimitSpec:
    name: str
    hard_limit: int
    soft_entry_cap: int | None
    cancel_reserve: int = 2
    exit_reserve: int = 1
    interval_ms: int = 60_000
    halt_on_429: bool = False
    cooldown_on_429_ms: int = 60_000

    @property
    def open_ceiling(self) -> int:
        base = self.hard_limit - self.cancel_reserve - self.exit_reserve
        if self.soft_entry_cap is not None:
            return min(self.soft_entry_cap, base)
        return base

    @property
    def cancel_ceiling(self) -> int:
        return self.hard_limit - self.exit_reserve

    @property
    def exit_ceiling(self) -> int:
        return self.hard_limit


RATE_LIMIT_TIER_SPECS: dict[str, TieredLimitSpec] = {
    "40_min": TieredLimitSpec(
        name="40_min",
        hard_limit=40,
        soft_entry_cap=None,
        cancel_reserve=2,
        exit_reserve=1,
        halt_on_429=False,
    ),
    "canary_45_60": TieredLimitSpec(
        name="canary_45_60",
        hard_limit=60,
        soft_entry_cap=45,
        cancel_reserve=2,
        exit_reserve=1,
        halt_on_429=True,
        cooldown_on_429_ms=60_000,
    ),
    "60_min": TieredLimitSpec(
        name="60_min",
        hard_limit=60,
        soft_entry_cap=None,
        cancel_reserve=2,
        exit_reserve=1,
        halt_on_429=False,
    ),
}


class RollingRequestTracker:
    """Passive sliding-window 60 s request pressure tracker (for unconstrained audits)."""

    def __init__(self, interval_ms: int = 60_000) -> None:
        self._interval_ms = int(interval_ms)
        self._submitted: deque[int] = deque()
        self._last_ms: int | None = None
        self.max_rolling_60s_requests = 0
        self._minute_counts: dict[int, int] = {}
        self.total_requests = 0

    def record(self, at_ms: int) -> int:
        ts = int(at_ms) if self._last_ms is None else max(self._last_ms, int(at_ms))
        self._last_ms = ts
        cutoff = ts - self._interval_ms
        while self._submitted and self._submitted[0] <= cutoff:
            self._submitted.popleft()
        self._submitted.append(ts)
        self.total_requests += 1
        cur = len(self._submitted)
        if cur > self.max_rolling_60s_requests:
            self.max_rolling_60s_requests = cur
        mb = ts // self._interval_ms
        self._minute_counts[mb] = self._minute_counts.get(mb, 0) + 1
        return cur

    def metrics(self) -> dict[str, Any]:
        vals = list(self._minute_counts.values())
        return {
            "total_requests": self.total_requests,
            "max_rolling_60s_requests": self.max_rolling_60s_requests,
            "minutes_active": len(vals),
            "minutes_over_40": sum(1 for v in vals if v > 40),
            "minutes_over_45": sum(1 for v in vals if v > 45),
            "minutes_over_60": sum(1 for v in vals if v > 60),
        }


class TieredRateLimitGate:
    """Sliding-window rate-limit gate matching Codex `tiered_quota` / `phase_dispatch` semantics."""

    VALID_OPS = ("open", "modify_open", "modify_reduce", "cancel", "reduce_ioc")

    def __init__(self, spec: TieredLimitSpec) -> None:
        if min(spec.cancel_reserve, spec.exit_reserve) < 0:
            raise ValueError("nonnegative integer reserves required")
        if spec.cancel_reserve + spec.exit_reserve >= spec.hard_limit or spec.interval_ms <= 0:
            raise ValueError("reserves leave no open capacity or invalid window")
        self.spec = spec
        self._window_ms = spec.interval_ms
        self._open_cap = spec.open_ceiling
        self._cancel_cap = spec.cancel_ceiling
        self._exit_cap = spec.exit_ceiling
        self._submitted: deque[int] = deque()
        self._last_ms: int | None = None
        self._soft_cooldown_until_ms: int | None = None
        self._hard_cooldown_until_ms: int | None = None
        self.halted = False
        self.halt_count = 0

        self.requests_attempted = 0
        self.requests_admitted = 0
        self.admitted_by_op: dict[str, int] = {op: 0 for op in self.VALID_OPS}
        self.rejected_by_op: dict[str, int] = {op: 0 for op in self.VALID_OPS}
        self.rejected_by_status: dict[str, int] = {st.value: 0 for st in AdmissionStatus if st != AdmissionStatus.ADMITTED}
        self.max_rolling_60s_requests = 0
        self._minute_counts: dict[int, int] = {}

    @classmethod
    def from_tier(cls, tier_name: str) -> "TieredRateLimitGate":
        if tier_name not in RATE_LIMIT_TIER_SPECS:
            raise ValueError(f"Unknown tier {tier_name!r}; expected one of {sorted(RATE_LIMIT_TIER_SPECS)}")
        return cls(RATE_LIMIT_TIER_SPECS[tier_name])

    def _advance(self, at_ms: int) -> None:
        if type(at_ms) is not int or (self._last_ms is not None and at_ms < self._last_ms):
            raise ValueError(f"request clock must be monotone integer milliseconds: {at_ms} < {self._last_ms}")
        self._last_ms = at_ms
        cutoff = at_ms - self._window_ms
        while self._submitted and self._submitted[0] <= cutoff:
            self._submitted.popleft()

    def set_soft_cooldown(self, at_ms: int, until_ms: int) -> None:
        """Client soft cooldown: blocks opening requests only; allows cancel/modify_reduce/reduce_ioc."""
        if type(at_ms) is not int or type(until_ms) is not int or until_ms < at_ms:
            raise ValueError("invalid soft cooldown bounds")
        self._advance(at_ms)
        if self._soft_cooldown_until_ms is None or until_ms > self._soft_cooldown_until_ms:
            self._soft_cooldown_until_ms = until_ms

    def external_cooldown(self, at_ms: int, until_ms: int | None = None, *, is_429: bool = True) -> None:
        """Exchange 429 hard cooldown: blocks ALL actions until `until_ms`; halts opens in canary mode."""
        eff_until = (at_ms + self.spec.cooldown_on_429_ms) if until_ms is None else until_ms
        if type(at_ms) is not int or type(eff_until) is not int or eff_until < at_ms:
            raise ValueError("invalid external cooldown bounds")
        self._advance(at_ms)
        if self._hard_cooldown_until_ms is None or eff_until > self._hard_cooldown_until_ms:
            self._hard_cooldown_until_ms = eff_until
        if is_429 and self.spec.halt_on_429 and not self.halted:
            self.halted = True
            self.halt_count += 1

    def request_status(self, at_ms: int, op: str) -> AdmissionStatus:
        if op not in self.VALID_OPS:
            raise ValueError(f"unknown model action {op!r}")
        self._advance(at_ms)
        self.requests_attempted += 1

        # Exchange 429 hard cooldown blocks ALL operations (including reduce_ioc & cancel).
        if self._hard_cooldown_until_ms is not None and at_ms < self._hard_cooldown_until_ms:
            self.rejected_by_op[op] += 1
            self.rejected_by_status[AdmissionStatus.EXTERNAL_COOLDOWN.value] += 1
            return AdmissionStatus.EXTERNAL_COOLDOWN

        is_open = op in ("open", "modify_open")
        if is_open:
            if self.halted:
                self.rejected_by_op[op] += 1
                self.rejected_by_status[AdmissionStatus.HALTED_429.value] += 1
                return AdmissionStatus.HALTED_429
            if self._soft_cooldown_until_ms is not None and at_ms < self._soft_cooldown_until_ms:
                self.rejected_by_op[op] += 1
                self.rejected_by_status[AdmissionStatus.SOFT_COOLDOWN.value] += 1
                return AdmissionStatus.SOFT_COOLDOWN
            if len(self._submitted) >= self._open_cap:
                status = (
                    AdmissionStatus.SOFT_ENTRY_CAP
                    if (self.spec.soft_entry_cap is not None and self._open_cap == self.spec.soft_entry_cap)
                    else AdmissionStatus.QUOTA_EXHAUSTED
                )
                self.rejected_by_op[op] += 1
                self.rejected_by_status[status.value] += 1
                return status
        elif op in ("cancel", "modify_reduce"):
            if len(self._submitted) >= self._cancel_cap:
                self.rejected_by_op[op] += 1
                self.rejected_by_status[AdmissionStatus.QUOTA_EXHAUSTED.value] += 1
                return AdmissionStatus.QUOTA_EXHAUSTED
        else:  # reduce_ioc
            if len(self._submitted) >= self._exit_cap:
                self.rejected_by_op[op] += 1
                self.rejected_by_status[AdmissionStatus.QUOTA_EXHAUSTED.value] += 1
                return AdmissionStatus.QUOTA_EXHAUSTED

        self._submitted.append(at_ms)
        self.requests_admitted += 1
        self.admitted_by_op[op] += 1
        cur = len(self._submitted)
        if cur > self.max_rolling_60s_requests:
            self.max_rolling_60s_requests = cur
        mb = at_ms // self._window_ms
        self._minute_counts[mb] = self._minute_counts.get(mb, 0) + 1
        return AdmissionStatus.ADMITTED

    def __call__(self, at_ms: int, op: str) -> bool:
        return self.request_status(at_ms, op) is AdmissionStatus.ADMITTED

    def metrics(self) -> dict[str, Any]:
        vals = list(self._minute_counts.values())
        return {
            "tier": self.spec.name,
            "hard_limit": self.spec.hard_limit,
            "soft_entry_cap": self.spec.soft_entry_cap,
            "open_ceiling": self._open_cap,
            "cancel_ceiling": self._cancel_cap,
            "exit_ceiling": self._exit_cap,
            "requests_attempted": self.requests_attempted,
            "requests_admitted": self.requests_admitted,
            "admitted_by_op": dict(self.admitted_by_op),
            "rejected_by_op": dict(self.rejected_by_op),
            "rejected_by_status": dict(self.rejected_by_status),
            "max_rolling_60s_requests": self.max_rolling_60s_requests,
            "minutes_active": len(vals),
            "minutes_over_40": sum(1 for v in vals if v > 40),
            "minutes_over_45": sum(1 for v in vals if v > 45),
            "minutes_over_60": sum(1 for v in vals if v > 60),
            "halted": self.halted,
            "halt_count": self.halt_count,
        }


# --- WP-R2 Per-Symbol Marginal-Edge Pre-Allocation ----------------------------------------------

def allocate_symbol_budgets(
    total_limit: int,
    symbol_edges: Mapping[str, float],
    *,
    min_viable_limit: int = 8,
    cancel_reserve: int = 1,
    exit_reserve: int = 1,
    soft_entry_ratio: float | None = None,
    halt_on_429: bool = False,
) -> dict[str, TieredLimitSpec]:
    """Deterministically pre-allocate `40/60` req/min budget prioritized by marginal edge.

    Only positive-edge (or finite highest-edge if none positive? No: strictly `edge > 0` gets
    positive allocation; zero/negative marginal-edge symbols get 0 budget and are not quoted!).
    If `total_limit` cannot support all positive-edge symbols at `min_viable_limit`, top
    marginal-edge symbols are funded up to `total_limit // min_viable_limit` slots and remaining
    budget is distributed in proportion to positive marginal edge.
    """
    if total_limit <= 0:
        raise ValueError(f"total_limit must be > 0, got {total_limit}")
    if min_viable_limit <= cancel_reserve + exit_reserve:
        raise ValueError("min_viable_limit must exceed cancel_reserve + exit_reserve")

    ranked = sorted(
        ((str(sym), float(edge)) for sym, edge in symbol_edges.items() if math.isfinite(float(edge)) and float(edge) > 0.0),
        key=lambda kv: (-kv[1], kv[0]),
    )
    if not ranked:
        return {}

    max_syms = max(1, total_limit // min_viable_limit)
    chosen = ranked[:max_syms]
    allocs: dict[str, int] = {sym: min_viable_limit for sym, _ in chosen}
    rem = total_limit - len(chosen) * min_viable_limit

    if rem > 0:
        total_edge = sum(edge for _, edge in chosen)
        raw_shares = [(sym, (rem * edge / total_edge) if total_edge > 0 else 0.0) for sym, edge in chosen]
        floors = {sym: int(math.floor(val)) for sym, val in raw_shares}
        for sym, add in floors.items():
            allocs[sym] += add
        leftover = rem - sum(floors.values())
        by_rem = sorted(
            raw_shares,
            key=lambda kv: (-(kv[1] - math.floor(kv[1])), -dict(chosen)[kv[0]], kv[0]),
        )
        for sym, _ in by_rem[:leftover]:
            allocs[sym] += 1

    out: dict[str, TieredLimitSpec] = {}
    for sym, lim in allocs.items():
        soft_cap = None
        if soft_entry_ratio is not None:
            soft_cap = max(1, min(lim - cancel_reserve - exit_reserve, int(math.floor(lim * soft_entry_ratio))))
        out[sym] = TieredLimitSpec(
            name=f"alloc_{sym}_{lim}",
            hard_limit=lim,
            soft_entry_cap=soft_cap,
            cancel_reserve=cancel_reserve,
            exit_reserve=exit_reserve,
            halt_on_429=halt_on_429,
        )
    return out


# --- Blind Holdout Retain / Eliminate Verdict Helpers -------------------------------------------

def evaluate_g4_verdict(
    *,
    selection_summary: Mapping[str, Any],
    holdout_summary: Mapping[str, Any],
    target_usd_per_m: float = 20.0,
    min_holdout_ntl_usd: float = 1_000.0,
) -> dict[str, Any]:
    """Evaluate deterministic RETAIN / ELIMINATE verdict for Track 3 G4 under Standard limits."""
    hold_ntl = float(holdout_summary.get("ntl", 0.0) or 0.0)
    hold_cost = holdout_summary.get("double_sided_usd_per_m")
    hold_flat = bool(holdout_summary.get("terminal_flat", True))
    max_rpm = int(holdout_summary.get("max_rolling_60s_requests", 0) or 0)
    tier_limit = int(holdout_summary.get("tier_hard_limit", 60) or 60)
    halted_429 = int(holdout_summary.get("halted_by_429", 0) or 0)

    reasons: list[str] = []
    if hold_ntl < min_holdout_ntl_usd:
        reasons.append(f"insufficient_holdout_notional:{hold_ntl:.2f}<{min_holdout_ntl_usd:.2f}")
    if hold_cost is None or not math.isfinite(float(hold_cost)):
        reasons.append("missing_holdout_unit_cost")
    elif float(hold_cost) > target_usd_per_m:
        reasons.append(f"holdout_cost_exceeds_target:{float(hold_cost):.2f}>{target_usd_per_m:.2f}")
    if not hold_flat:
        reasons.append("non_flat_terminal_residual")
    if halted_429 > 0:
        reasons.append(f"halted_by_429:{halted_429}")
    if max_rpm > tier_limit:
        reasons.append(f"rolling_rpm_exceeded:{max_rpm}>{tier_limit}")

    verdict = "RETAIN" if not reasons else "ELIMINATE"
    return {
        "strategy": "G4",
        "verdict": verdict,
        "reasons": reasons if reasons else ["passes_blind_holdout_cost_and_rate_limit_gates"],
        "selection_ntl": float(selection_summary.get("ntl", 0.0) or 0.0),
        "selection_double_sided_usd_per_m": selection_summary.get("double_sided_usd_per_m"),
        "holdout_ntl": hold_ntl,
        "holdout_double_sided_usd_per_m": hold_cost,
        "target_usd_per_m": target_usd_per_m,
    }


def evaluate_b0_verdict(
    *,
    selection_summary: Mapping[str, Any],
    holdout_summary: Mapping[str, Any],
    ex_nvda_holdout_summary: Mapping[str, Any] | None = None,
    min_holdout_fills: int = 5,
    max_orphan_rate: float = 0.50,
) -> dict[str, Any]:
    """Evaluate deterministic RETAIN / ELIMINATE verdict for Track 2 B0 under Standard limits."""
    hold_fills = int(holdout_summary.get("fills", 0) or 0)
    hold_mtm = float(holdout_summary.get("mtm_incl_residual_pnl_usd", 0.0) or 0.0)
    hold_real = float(holdout_summary.get("realized_only_pnl_usd", 0.0) or 0.0)
    hold_orp_rate = float(holdout_summary.get("orphan_unwind_rate", 0.0) or 0.0)
    halted_429 = int(holdout_summary.get("halted_by_429", 0) or 0)

    reasons: list[str] = []
    if hold_fills < min_holdout_fills:
        reasons.append(f"insufficient_holdout_fills:{hold_fills}<{min_holdout_fills}")
    if hold_mtm <= 0.0:
        reasons.append(f"non_positive_holdout_mtm:{hold_mtm:.4f}")
    if hold_real <= 0.0:
        reasons.append(f"non_positive_holdout_realized:{hold_real:.4f}")
    if hold_orp_rate > max_orphan_rate:
        reasons.append(f"excessive_orphan_rate:{hold_orp_rate:.4f}>{max_orphan_rate:.4f}")
    if halted_429 > 0:
        reasons.append(f"halted_by_429:{halted_429}")
    if ex_nvda_holdout_summary is not None:
        ex_mtm = float(ex_nvda_holdout_summary.get("mtm_incl_residual_pnl_usd", 0.0) or 0.0)
        if ex_mtm <= 0.0:
            reasons.append(f"ex_nvda_holdout_non_positive:{ex_mtm:.4f}")

    verdict = "RETAIN" if not reasons else "ELIMINATE"
    return {
        "strategy": "B0",
        "verdict": verdict,
        "reasons": reasons if reasons else ["passes_blind_holdout_pnl_orphan_and_rate_limit_gates"],
        "selection_mtm_pnl_usd": float(selection_summary.get("mtm_incl_residual_pnl_usd", 0.0) or 0.0),
        "holdout_fills": hold_fills,
        "holdout_realized_pnl_usd": hold_real,
        "holdout_mtm_pnl_usd": hold_mtm,
        "holdout_orphan_unwind_rate": hold_orp_rate,
    }
