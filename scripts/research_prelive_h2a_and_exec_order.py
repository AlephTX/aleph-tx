#!/usr/bin/env python3
"""Pre-Live Strategy Validation: H2-A Session Attribution, Sequential Exec, & Lead-Lag Defense.

Strictly stdlib-only at module top level (`duckdb` is imported lazily inside
lakehouse query helpers ONLY; verified under `python3 -S`).

Implements three read-only decision-grade strategy validation experiments on the
frozen Tokyo lakehouse (strictly excluding `-w28` / `W28` everywhere, and
strictly separating `selection_dev` from `prospective_oos` `W35-W38`):

  - Experiment A (`H2-A` Track 2 Slow-Band Session Attribution):
    Classifies `W01-W34` (ex-`W28`) and `W35-W38` slow-band events/PnL into
    pricing regimes (`US_RTH`, `Arcus_EXT`, `Mixed_External_vs_EWMA`,
    `Weekend_Stale_Anchor`) across `Entropy(io:) x Lighter` (WP5 frozen arm) and
    `Arcus x trade_xyz` / `Arcus x Lighter`.
  - Experiment B (Track 2 Sequential-Leg vs Simultaneous `tokio::join` Execution):
    Using `W26-W34` (ex-`W28`) and `W35-W38`, compares simultaneous 2-leg IOC vs
    `thin/stale-leg-first -> hedge-fast-leg-on-confirmed-fill` under `10/310 ms`
    arrival, single-use L1 depth consumption, 4-leg fees (`0 / 0.90 / 2.25 bps`),
    and `100/200 ms` protective unwind (`8 bps` limit) in a 1-pair-in-flight wallet.
  - Experiment C (Track 1 Lead-Lag Passive-Defense Falsification, v9 §9.4):
    On `W01-W34` (ex-`W28`) and `W35-W38`, compares `5s` & `30s` markout of Arcus
    passive fills preceded by a `300-1000 ms` leading-venue (`xyz`/`HL`/`Lighter`)
    move vs quiet fills, testing the `>= 2 bp` improvement over all fills and
    cross-week sign stability threshold.
"""

from __future__ import annotations

import argparse
import bisect
from collections import Counter, defaultdict, deque
import dataclasses
from datetime import datetime, timezone
import gc
import glob
import json
import math
from pathlib import Path
import re
import sys
from typing import Any, Iterable, Sequence
from zoneinfo import ZoneInfo

ET_TZ = ZoneInfo("America/New_York")

TEN_HOURS_MS = 36_000_000
HOUR_MS = 3_600_000
MINUTE_MS = 60_000
DEFAULT_STEP_MS = 250
BPS_SCALE = 10_000.0

PRICING_REGIMES: tuple[str, ...] = (
    "US_RTH",
    "Arcus_EXT",
    "Mixed_External_vs_EWMA",
    "Weekend_Stale_Anchor",
)

REGIME_TO_BAND_GROUP: dict[str, str] = {
    "US_RTH": "UsRth",
    "Arcus_EXT": "AfterHours",
    "Mixed_External_vs_EWMA": "Closed",
    "Weekend_Stale_Anchor": "Closed",
}

VENUE_MAX_AGE_MS: dict[str, int] = {
    "arcus": 30_000,
    "entropy": 30_000,
    "trade_xyz": 30_000,
    "hyperliquid": 15_000,
    "lighter": 10_000,
    "lighter_robinhood": 10_000,
}

# Verified venue fee rates (bps per leg; zero rebate policy).
VENUE_TAKER_FEE_BPS: dict[str, float] = {
    "lighter": 0.0,
    "lighter_robinhood": 0.0,
    "entropy": 0.90,
    "trade_xyz": 0.90,
    "arcus_rwa": 2.25,
    "arcus_crypto": 4.50,
    "hyperliquid": 4.50,
}

RWA_VENUE_MARKETS: dict[str, dict[str, str]] = {
    "arcus": {
        s: f"{s}-USD"
        for s in (
            "AAPL", "AMD", "AMZN", "COIN", "CRCL", "DRAM", "GOOGL", "HOOD",
            "META", "MSFT", "MSTR", "MU", "NVDA", "PLTR", "QQQ", "SNDK", "SPY", "TSLA",
        )
    },
    "trade_xyz": {
        "AAPL": "xyz:AAPL", "AMD": "xyz:AMD", "AMZN": "xyz:AMZN", "COIN": "xyz:COIN",
        "CRCL": "xyz:CRCL", "DRAM": "xyz:DRAM", "GOOGL": "xyz:GOOGL", "HOOD": "xyz:HOOD",
        "META": "xyz:META", "MSFT": "xyz:MSFT", "MSTR": "xyz:MSTR", "MU": "xyz:MU",
        "NVDA": "xyz:NVDA", "PLTR": "xyz:PLTR", "SNDK": "xyz:SNDK", "TSLA": "xyz:TSLA",
    },
    "entropy": {
        "AAPL": "io:AAPL", "CRCL": "io:CRCL", "DRAM": "io:DRAM",
        "MU": "io:MU", "NVDA": "io:NVDA", "SNDK": "io:SNDK",
    },
    "lighter": {
        "HOOD": "108", "COIN": "109", "NVDA": "110", "PLTR": "111", "TSLA": "112",
        "AAPL": "113", "AMZN": "114", "MSFT": "115", "GOOGL": "116", "META": "117",
        "MSTR": "122", "SPY": "128", "QQQ": "129", "AMD": "138", "SNDK": "139", "MU": "164",
    },
    "lighter_robinhood": {
        "AAPL": "10", "AMZN": "11", "GOOGL": "12", "META": "13", "MSFT": "14",
        "NVDA": "15", "TSLA": "16", "COIN": "23", "CRCL": "24", "QQQ": "25",
        "SPY": "26", "AMD": "29", "MU": "31", "SNDK": "32", "PLTR": "34",
    },
}

CRYPTO_VENUE_MARKETS: dict[str, dict[str, str]] = {
    "arcus": {"BTC": "BTC-USD", "ETH": "ETH-USD", "SOL": "SOL-USD"},
    "hyperliquid": {"BTC": "BTC", "ETH": "ETH", "SOL": "SOL"},
    "lighter": {"ETH": "0", "BTC": "1", "SOL": "2"},
    "lighter_robinhood": {"ETH": "0", "BTC": "1", "SOL": "3"},
}

EXP_A_ARCUS_SYMBOLS: tuple[str, ...] = (
    "NVDA", "AAPL", "TSLA", "AMZN", "META", "MSFT", "GOOGL", "PLTR", "AMD", "COIN",
)
EXP_A_WP5_SYMBOLS: tuple[str, ...] = ("NVDA", "AAPL")
EXP_B_SYMBOLS: tuple[str, ...] = ("NVDA", "AAPL")

_CAMPAIGN_RE = re.compile(r"^tokyo-(rwa|crypto)-(\d{8}T\d{6}Z)-w(\d+)$")


def assert_not_w28(campaign_id: str, window: str | None = None) -> None:
    """Fail closed if any caller attempts to touch excluded window W28."""
    cid = str(campaign_id).lower()
    win = str(window or "").lower()
    if cid.endswith("-w28") or "-w28" in cid or win == "w28":
        raise ValueError(f"W28 is strictly excluded from all evaluations: {campaign_id!r}")


def split_for_window(window_num: int, *, exp_b: bool = False) -> str | None:
    """Classify a window number into `selection_dev` or `prospective_oos`, rejecting W28."""
    if window_num == 28:
        raise ValueError("W28 is strictly excluded")
    if 35 <= window_num <= 38:
        return "prospective_oos"
    if exp_b:
        return "selection_dev" if 26 <= window_num <= 34 else None
    return "selection_dev" if 1 <= window_num <= 34 else None


def classify_pricing_regime(ts_ms: int) -> str:
    """Classify epoch ms into one of the four H2-A ET pricing regimes.

    Schedule (America/New_York):
      - `US_RTH`: Mon-Fri [09:30, 16:00) ET
      - `Arcus_EXT`: Mon-Fri [04:00, 09:30) or [16:00, 20:00) ET
      - `Mixed_External_vs_EWMA`: Sun [20:05, 24:00) ET, Mon-Thu [20:00, 24:00) ET,
        and Mon-Fri [00:00, 04:00) ET (`xyz` 24/5 external vs Arcus 2.5m EWMA)
      - `Weekend_Stale_Anchor`: Fri [20:00, 24:00) ET, Sat [00:00, 24:00) ET,
        and Sun [00:00, 20:05) ET (markets closed, Fri 20:00 stale anchor)
    """
    dt_et = datetime.fromtimestamp(ts_ms / 1000.0, tz=timezone.utc).astimezone(ET_TZ)
    wd = dt_et.weekday()  # Mon=0 .. Sun=6
    hm = dt_et.hour * 60 + dt_et.minute
    if wd == 5:
        return "Weekend_Stale_Anchor"
    if wd == 6:
        return "Mixed_External_vs_EWMA" if hm >= 20 * 60 + 5 else "Weekend_Stale_Anchor"
    if wd == 4 and hm >= 20 * 60:
        return "Weekend_Stale_Anchor"
    if 9 * 60 + 30 <= hm < 16 * 60:
        return "US_RTH"
    if (4 * 60 <= hm < 9 * 60 + 30) or (16 * 60 <= hm < 20 * 60):
        return "Arcus_EXT"
    return "Mixed_External_vs_EWMA"


def classify_transition_bucket(ts_ms: int) -> str:
    """Tag key H2-A transition windows around Sun 20:05 ET, weekday 04:00 ET, and 09:30 ET."""
    dt_et = datetime.fromtimestamp(ts_ms / 1000.0, tz=timezone.utc).astimezone(ET_TZ)
    wd = dt_et.weekday()
    hm = dt_et.hour * 60 + dt_et.minute
    if wd == 6 and (20 * 60 <= hm < 21 * 60):
        return "sun_2005_et_reopen"
    if wd < 5 and (3 * 60 + 55 <= hm < 4 * 60 + 30):
        return "weekday_0400_et_arcus_reanchor"
    if wd < 5 and (9 * 60 + 25 <= hm < 10 * 60):
        return "weekday_0930_et_rth_open"
    return "other"


def iso_week_label(ts_ms: int) -> str:
    dt = datetime.fromtimestamp(ts_ms / 1000.0, tz=timezone.utc)
    iso = dt.isocalendar()
    return f"{iso.year}-W{iso.week:02d}"


# ---------------------------------------------------------------------------
# Pure-Python causal quote stream & SlowBandTracker (mirrors src/strategy/slow_band.rs)
# ---------------------------------------------------------------------------


@dataclasses.dataclass(frozen=True, slots=True)
class QuoteTick:
    avail_ms: int
    received_ms: int
    source_ms: int
    avail_wall_ns: int
    usable: bool
    bid_px: float
    bid_sz: float
    ask_px: float
    ask_sz: float
    bid_run: int
    ask_run: int


@dataclasses.dataclass(slots=True)
class QuoteStream:
    """Causal ASOF quote lookup indexed by `available_at_ms`."""

    ticks: list[QuoteTick]
    avail_ms: list[int]
    max_age_ms: int

    @classmethod
    def from_rows(cls, rows: Iterable[tuple[int, int, int, int, bool, float, float, float, float]], max_age_ms: int) -> "QuoteStream":
        ticks: list[QuoteTick] = []
        avail_ms: list[int] = []
        bid_run = 0
        ask_run = 0
        prev_bid: float | None = None
        prev_ask: float | None = None
        for av_ms, rx_ms, src_ms, wall_ns, tradable, bpx, bsz, apx, asz in rows:
            usable = bool(
                tradable
                and math.isfinite(bpx)
                and math.isfinite(apx)
                and math.isfinite(bsz)
                and math.isfinite(asz)
                and bpx > 0.0
                and apx > bpx
                and bsz > 0.0
                and asz > 0.0
            )
            eff_bid = float(bpx) if usable else 0.0
            eff_ask = float(apx) if usable else 0.0
            if prev_bid is None or eff_bid != prev_bid:
                bid_run += 1
                prev_bid = eff_bid
            if prev_ask is None or eff_ask != prev_ask:
                ask_run += 1
                prev_ask = eff_ask
            ticks.append(
                QuoteTick(
                    avail_ms=int(av_ms),
                    received_ms=int(rx_ms),
                    source_ms=int(src_ms),
                    avail_wall_ns=int(wall_ns),
                    usable=usable,
                    bid_px=eff_bid,
                    bid_sz=float(bsz) if usable else 0.0,
                    ask_px=eff_ask,
                    ask_sz=float(asz) if usable else 0.0,
                    bid_run=bid_run,
                    ask_run=ask_run,
                )
            )
            avail_ms.append(int(av_ms))
        return cls(ticks=ticks, avail_ms=avail_ms, max_age_ms=int(max_age_ms))

    def latest_at(self, eval_ms: int) -> QuoteTick | None:
        idx = bisect.bisect_right(self.avail_ms, eval_ms) - 1
        if idx < 0:
            return None
        return self.ticks[idx]

    def usable_at(self, eval_ms: int) -> QuoteTick | None:
        idx = bisect.bisect_right(self.avail_ms, eval_ms) - 1
        if idx < 0:
            return None
        return _usable_check(self.ticks[idx], eval_ms, self.max_age_ms)

    def grid_usable(self, t0_ms: int, t1_ms: int, step_ms: int) -> list[QuoteTick | None]:
        """Linear O(N + T) causal quote scan across `[t0_ms, t1_ms)` in `step_ms` increments."""
        ticks = self.ticks
        avail = self.avail_ms
        n_ticks = len(ticks)
        max_age = self.max_age_ms
        out: list[QuoteTick | None] = []
        idx = bisect.bisect_right(avail, t0_ms) - 1
        for eval_ms in range(t0_ms, t1_ms, step_ms):
            while idx + 1 < n_ticks and avail[idx + 1] <= eval_ms:
                idx += 1
            if idx < 0:
                out.append(None)
            else:
                out.append(_usable_check(ticks[idx], eval_ms, max_age))
        return out


def _usable_check(q: QuoteTick, eval_ms: int, max_age_ms: int) -> QuoteTick | None:
    if not q.usable:
        return None
    if (eval_ms - q.received_ms) > max_age_ms:
        return None
    if q.source_ms > 0:
        if q.source_ms > eval_ms + 30_000:
            return None
        if (eval_ms - q.source_ms) > max_age_ms + 30_000:
            return None
    return q


@dataclasses.dataclass(frozen=True, slots=True)
class OuParameters:
    kappa_per_min: float
    half_life_minutes: float
    equilibrium_bps: float
    sigma_eq_bps: float


@dataclasses.dataclass(frozen=True, slots=True)
class LeungLiThresholds:
    exit_offset_bps: float
    entry_offset_bps: float
    expected_net_value_bps: float


def estimate_ou_ar1(series: Sequence[float]) -> OuParameters | None:
    """Exact mirror of `src/strategy/slow_band.rs::estimate_ou_ar1`."""
    if len(series) < 10:
        return None
    n = float(len(series) - 1)
    mean_x = sum(series[:-1]) / n
    mean_y = sum(series[1:]) / n
    sxx = 0.0
    sxy = 0.0
    for i in range(len(series) - 1):
        dx = series[i] - mean_x
        dy = series[i + 1] - mean_y
        sxx += dx * dx
        sxy += dx * dy
    if sxx <= 1e-12:
        return None
    b = sxy / sxx
    if not (0.0001 <= b < 0.9999):
        return None
    a = mean_y - b * mean_x
    sse = 0.0
    for i in range(len(series) - 1):
        resid = series[i + 1] - (a + b * series[i])
        sse += resid * resid
    var_eps = max(sse / max(n - 2.0, 1.0), 1e-12)
    sigma_eq_bps = math.sqrt(var_eps / (1.0 - b * b))
    kappa_per_min = -math.log(b)
    half_life_minutes = math.log(2.0) / kappa_per_min
    equilibrium_bps = a / (1.0 - b)
    return OuParameters(
        kappa_per_min=kappa_per_min,
        half_life_minutes=half_life_minutes,
        equilibrium_bps=equilibrium_bps,
        sigma_eq_bps=sigma_eq_bps,
    )


def _ou_fundamental_f(y: float, rho: float) -> float:
    u_max = min(14.0, max(6.0, max(y, 0.0) + 8.0))
    t_max = math.sqrt(u_max)
    steps = 48
    h = t_max / float(steps)
    acc = 0.0
    exp = math.exp
    pow_exp = 2.0 * rho - 1.0
    for i in range(1, steps):
        t = float(i) * h
        t2 = t * t
        weight = 2.0 if (i % 2 == 0) else 4.0
        expo = y * t2 - 0.5 * t2 * t2
        if expo < 700.0:
            val = (t ** pow_exp) * exp(expo)
            if math.isfinite(val):
                acc += weight * val
    end_t2 = t_max * t_max
    end_expo = y * end_t2 - 0.5 * end_t2 * end_t2
    if end_expo < 700.0:
        end_val = (t_max ** pow_exp) * exp(end_expo)
        if math.isfinite(end_val):
            acc += end_val
    return max(1e-18, 2.0 * (h / 3.0) * acc)


def solve_leung_li_joint(
    kappa_per_min: float,
    sigma_bps_per_sqrt_min: float,
    discount_per_min: float,
    roundtrip_cost_bps: float,
) -> LeungLiThresholds:
    """Exact mirror of `src/strategy/slow_band.rs::solve_leung_li_joint`."""
    kappa = max(kappa_per_min, 1e-5)
    sigma = max(sigma_bps_per_sqrt_min, 1e-4)
    r = max(discount_per_min, 1e-5)
    rho = min(5.0, max(0.02, r / kappa))
    scale = math.sqrt(2.0 * kappa) / sigma
    c_leg = max(0.0, roundtrip_cost_bps * 0.5)
    eq_std = 1.0 / scale
    span = max(c_leg + 15.0, eq_std * 5.0)
    n_grid = 64

    best_d = c_leg + eq_std
    best_ratio = float("-inf")
    for i in range(1, n_grid + 1):
        d = c_leg + span * (float(i) / float(n_grid))
        y = min(5.5, max(-5.5, scale * d))
        ratio = (d - c_leg) / _ou_fundamental_f(y, rho)
        if ratio > best_ratio:
            best_ratio = ratio
            best_d = d

    lo = max(c_leg + 1e-4, best_d - span / float(n_grid))
    hi = best_d + span / float(n_grid)
    inv_phi = (math.sqrt(5.0) - 1.0) * 0.5
    for _ in range(16):
        x1 = hi - inv_phi * (hi - lo)
        x2 = lo + inv_phi * (hi - lo)
        v1 = (x1 - c_leg) / _ou_fundamental_f(min(5.5, max(-5.5, scale * x1)), rho)
        v2 = (x2 - c_leg) / _ou_fundamental_f(min(5.5, max(-5.5, scale * x2)), rho)
        if v1 < v2:
            lo = x1
        else:
            hi = x2
    exit_offset_bps = 0.5 * (lo + hi)
    f_exit = _ou_fundamental_f(min(5.5, max(-5.5, scale * exit_offset_bps)), rho)
    value_coeff = max(0.0, (exit_offset_bps - c_leg) / f_exit)

    b_min = -span
    b_max = exit_offset_bps - c_leg - 1e-4
    best_b = -(c_leg + eq_std)
    best_entry_obj = 0.0
    if b_max > b_min:
        for i in range(0, n_grid + 1):
            b = b_min + (b_max - b_min) * (float(i) / float(n_grid))
            f_b = _ou_fundamental_f(min(5.5, max(-5.5, scale * b)), rho)
            surplus = value_coeff * f_b - b - c_leg
            if surplus > 0.0:
                g_b = _ou_fundamental_f(min(5.5, max(-5.5, -scale * b)), rho)
                obj = surplus / g_b
                if obj > best_entry_obj:
                    best_entry_obj = obj
                    best_b = b
    return LeungLiThresholds(
        exit_offset_bps=exit_offset_bps,
        entry_offset_bps=max(c_leg, -best_b),
        expected_net_value_bps=max(0.0, best_entry_obj),
    )


def _quantile_sorted(sorted_vals: Sequence[float], q: float) -> float:
    if not sorted_vals:
        return 0.0
    clamped = min(1.0, max(0.0, q))
    idx = clamped * float(len(sorted_vals) - 1)
    lo = int(math.floor(idx))
    hi = int(math.ceil(idx))
    if lo == hi:
        return sorted_vals[lo]
    frac = idx - float(lo)
    return sorted_vals[lo] * (1.0 - frac) + sorted_vals[hi] * frac


@dataclasses.dataclass
class SlowBandConfig:
    window_minutes: int = 1440
    min_samples: int = 60
    refresh_interval_ms: int = 300_000
    midline_deadband_bps: float = 0.1
    rth_fallback_band_bps: float = 6.0
    after_hours_fallback_band_bps: float = 10.0
    closed_fallback_band_bps: float = 14.0
    min_regime_samples: int = 15
    regime_bandwidth_quantile: float = 0.75
    min_kappa_per_min: float = 0.002
    max_half_life_minutes: float = 480.0
    s_score_entry_min: float = 1.0
    s_score_exit_max: float = 0.35
    leung_li_discount_per_min: float = 0.002
    roundtrip_cost_bps: float = 1.80
    entry_bp: float = 2.0
    exit_bp: float = 0.0
    max_entry_bp: float = 100.0
    max_hold_ms: int = 14_400_000
    clip_usd: float = 500.0
    take_fraction: float = 0.5


class SlowBandTracker:
    """Causal minute-level slow-band tracker matching `src/strategy/slow_band.rs`."""

    def __init__(self, cfg: SlowBandConfig) -> None:
        self.cfg = cfg
        self.samples: deque[tuple[int, float, str]] = deque()
        self.midline_bps: float = 0.0
        self.last_refresh_ms: int | None = None
        self.cached_ou: OuParameters | None = None
        self.cached_ll: LeungLiThresholds | None = None
        self.cached_bandwidths: dict[str, float] = {
            "UsRth": cfg.rth_fallback_band_bps,
            "AfterHours": cfg.after_hours_fallback_band_bps,
            "Closed": cfg.closed_fallback_band_bps,
        }

    def _fallback(self, band_group: str) -> float:
        if band_group == "UsRth":
            return self.cfg.rth_fallback_band_bps
        if band_group == "AfterHours":
            return self.cfg.after_hours_fallback_band_bps
        return self.cfg.closed_fallback_band_bps

    def observe(self, now_ms: int, basis_bps: float, pricing_regime: str) -> None:
        if not math.isfinite(basis_bps):
            return
        minute_bucket = now_ms // MINUTE_MS
        band_group = REGIME_TO_BAND_GROUP[pricing_regime]
        if self.samples:
            last_b, _, _ = self.samples[-1]
            if minute_bucket == last_b:
                self.samples[-1] = (minute_bucket, basis_bps, band_group)
            elif minute_bucket > last_b:
                self.samples.append((minute_bucket, basis_bps, band_group))
        else:
            self.samples.append((minute_bucket, basis_bps, band_group))
        while len(self.samples) > self.cfg.window_minutes:
            self.samples.popleft()
        if self.last_refresh_ms is None or (now_ms - self.last_refresh_ms) >= self.cfg.refresh_interval_ms:
            self.refresh_models(now_ms)

    def refresh_models(self, now_ms: int) -> None:
        self.last_refresh_ms = now_ms
        if not self.samples:
            return
        vals = sorted(s[1] for s in self.samples)
        cand_mid = _quantile_sorted(vals, 0.5)
        if abs(cand_mid - self.midline_bps) >= self.cfg.midline_deadband_bps or len(self.samples) <= 1:
            self.midline_bps = cand_mid
        for bg in ("UsRth", "AfterHours", "Closed"):
            emp = sorted(abs(s[1] - self.midline_bps) for s in self.samples if s[2] == bg)
            if len(emp) >= self.cfg.min_regime_samples:
                self.cached_bandwidths[bg] = max(
                    self.cfg.midline_deadband_bps,
                    _quantile_sorted(emp, self.cfg.regime_bandwidth_quantile),
                )
            else:
                self.cached_bandwidths[bg] = self._fallback(bg)
        series = [s[1] for s in self.samples]
        self.cached_ou = estimate_ou_ar1(series)
        if self.cached_ou is not None and self.cached_ou.kappa_per_min > 0.0 and self.cached_ou.sigma_eq_bps > 0.0:
            sigma_ou = self.cached_ou.sigma_eq_bps * math.sqrt(2.0 * self.cached_ou.kappa_per_min)
            self.cached_ll = solve_leung_li_joint(
                self.cached_ou.kappa_per_min,
                sigma_ou,
                self.cfg.leung_li_discount_per_min,
                self.cfg.roundtrip_cost_bps,
            )
        else:
            self.cached_ll = None

    def allows_open(self, current_basis_bps: float, pricing_regime: str) -> tuple[bool, str]:
        if len(self.samples) < self.cfg.min_samples:
            return False, "warmup"
        ou = self.cached_ou
        if ou is None:
            return False, "ou_not_stationary"
        if ou.kappa_per_min < self.cfg.min_kappa_per_min or ou.half_life_minutes > self.cfg.max_half_life_minutes:
            return False, "ou_too_slow"
        if ou.sigma_eq_bps <= 1e-6:
            return False, "ou_zero_sigma"
        s_score = (current_basis_bps - self.midline_bps) / ou.sigma_eq_bps
        dev = abs(current_basis_bps - self.midline_bps)
        bg = REGIME_TO_BAND_GROUP[pricing_regime]
        bw = self.cached_bandwidths.get(bg, self._fallback(bg))
        entry_band = max(bw, self.cached_ll.entry_offset_bps) if self.cached_ll is not None else bw
        if abs(s_score) >= self.cfg.s_score_entry_min and dev >= entry_band:
            return True, "ready"
        return False, "below_band_or_s_score"


# ---------------------------------------------------------------------------
# Experiment A: H2-A Track 2 Slow-Band Session Attribution
# ---------------------------------------------------------------------------


def simulate_slow_band_window(
    *,
    window: str,
    split: str,
    symbol: str,
    pair_label: str,
    primary_stream: QuoteStream,
    hedge_stream: QuoteStream,
    t0_ms: int,
    t1_ms: int,
    primary_fee_bps: float,
    hedge_fee_bps: float,
    cfg: SlowBandConfig,
    step_ms: int = 1_000,
    delay_ms: int = 250,
) -> dict[str, Any]:
    """Simulate causal slow-band mean reversion on one 10h window and attribute by pricing regime."""
    tracker = SlowBandTracker(cfg)
    roundtrip_fee_rate = (primary_fee_bps + hedge_fee_bps) / BPS_SCALE
    per_regime: dict[str, dict[str, Any]] = {
        r: {
            "eval_steps": 0,
            "hours": 0.0,
            "ready_steps": 0,
            "entries": 0,
            "exits_by_regime": 0,
            "entry_attributed_net_usd": 0.0,
            "entry_attributed_gross_usd": 0.0,
            "entry_attributed_fees_usd": 0.0,
            "entry_attributed_notional_usd": 0.0,
            "exit_attributed_net_usd": 0.0,
            "wins": 0,
            "losses": 0,
        }
        for r in PRICING_REGIMES
    }
    transition_buckets: dict[str, dict[str, Any]] = {
        k: {"entries": 0, "exits": 0, "entry_net_usd": 0.0, "exit_net_usd": 0.0}
        for k in (
            "sun_2005_et_reopen",
            "weekday_0400_et_arcus_reanchor",
            "weekday_0930_et_rth_open",
            "other",
        )
    }
    trades: list[dict[str, Any]] = []
    # Open slot state: None or dict with direction (+1 = long primary / short hedge, -1 = short primary / long hedge)
    open_pos: dict[str, Any] | None = None
    # Precompute causal grid quotes once in O(N + T) and skip bisect inside inner loop.
    p_grid = primary_stream.grid_usable(t0_ms, t1_ms, step_ms)
    h_grid = hedge_stream.grid_usable(t0_ms, t1_ms, step_ms)
    last_eval_ms = t1_ms - 60_000  # 1m terminal drain guard inside 10h boundary

    for step_idx, eval_ms in enumerate(range(t0_ms, t1_ms, step_ms)):
        regime = classify_pricing_regime(eval_ms)
        per_regime[regime]["eval_steps"] += 1
        qp = p_grid[step_idx]
        qh = h_grid[step_idx]
        if qp is None or qh is None:
            continue

        p_mid = 0.5 * (qp.bid_px + qp.ask_px)
        h_mid = 0.5 * (qh.bid_px + qh.ask_px)
        mid_avg = 0.5 * (p_mid + h_mid)
        if mid_avg <= 0.0:
            continue
        basis_bps = ((p_mid - h_mid) / mid_avg) * BPS_SCALE
        tracker.observe(eval_ms, basis_bps, regime)

        # Check exit first if holding a position
        if open_pos is not None:
            held_ms = eval_ms - open_pos["entry_ms"]
            is_terminal = eval_ms >= last_eval_ms
            direction = open_pos["direction"]
            # Direction +1: bought primary, sold hedge -> exit sells primary bid, buys hedge ask
            if direction == 1:
                exit_gross_bps = ((qp.bid_px - qh.ask_px) / mid_avg) * BPS_SCALE
            else:
                exit_gross_bps = ((qh.bid_px - qp.ask_px) / mid_avg) * BPS_SCALE
            exit_net_bps = exit_gross_bps - (primary_fee_bps + hedge_fee_bps)
            should_exit = is_terminal or held_ms >= cfg.max_hold_ms or exit_net_bps >= cfg.exit_bp
            if should_exit:
                arr_ms = min(t1_ms - 1, eval_ms + delay_ms)
                qp_arr = primary_stream.usable_at(arr_ms) or qp
                qh_arr = hedge_stream.usable_at(arr_ms) or qh
                qty = open_pos["qty"]
                if direction == 1:
                    p_exit_px = qp_arr.bid_px
                    h_exit_px = qh_arr.ask_px
                    gross_usd = (p_exit_px - open_pos["p_entry_px"]) * qty + (open_pos["h_entry_px"] - h_exit_px) * qty
                else:
                    p_exit_px = qp_arr.ask_px
                    h_exit_px = qh_arr.bid_px
                    gross_usd = (open_pos["p_entry_px"] - p_exit_px) * qty + (h_exit_px - open_pos["h_entry_px"]) * qty
                exit_fee_usd = (p_exit_px * qty * (primary_fee_bps / BPS_SCALE)) + (
                    h_exit_px * qty * (hedge_fee_bps / BPS_SCALE)
                )
                total_fees = open_pos["entry_fee_usd"] + exit_fee_usd
                net_usd = gross_usd - total_fees
                exit_regime = classify_pricing_regime(arr_ms)
                entry_regime = open_pos["entry_regime"]
                tr_notional = open_pos["entry_notional_usd"] + (p_exit_px + h_exit_px) * qty

                er_bucket = per_regime[entry_regime]
                er_bucket["entry_attributed_net_usd"] += net_usd
                er_bucket["entry_attributed_gross_usd"] += gross_usd
                er_bucket["entry_attributed_fees_usd"] += total_fees
                er_bucket["entry_attributed_notional_usd"] += tr_notional
                if net_usd > 0.0:
                    er_bucket["wins"] += 1
                else:
                    er_bucket["losses"] += 1

                per_regime[exit_regime]["exits_by_regime"] += 1
                per_regime[exit_regime]["exit_attributed_net_usd"] += net_usd

                tb_in = classify_transition_bucket(open_pos["entry_ms"])
                tb_out = classify_transition_bucket(arr_ms)
                transition_buckets[tb_in]["entry_net_usd"] += net_usd
                transition_buckets[tb_out]["exits"] += 1
                transition_buckets[tb_out]["exit_net_usd"] += net_usd

                trades.append(
                    {
                        "entry_ms": open_pos["entry_ms"],
                        "exit_ms": arr_ms,
                        "entry_regime": entry_regime,
                        "exit_regime": exit_regime,
                        "direction": "long_primary" if direction == 1 else "short_primary",
                        "qty": qty,
                        "hold_mins": (arr_ms - open_pos["entry_ms"]) / float(MINUTE_MS),
                        "gross_usd": gross_usd,
                        "fees_usd": total_fees,
                        "net_usd": net_usd,
                        "exit_reason": "terminal_drain" if is_terminal else ("max_hold" if held_ms >= cfg.max_hold_ms else "target_revert"),
                    }
                )
                open_pos = None
            continue

        if eval_ms >= last_eval_ms:
            continue

        ready, _reason = tracker.allows_open(basis_bps, regime)
        if not ready:
            continue
        per_regime[regime]["ready_steps"] += 1

        # Two routes: +1 = buy primary ask, sell hedge bid; -1 = buy hedge ask, sell primary bid
        edge_long_p = ((qh.bid_px - qp.ask_px) / mid_avg) * BPS_SCALE - (primary_fee_bps + hedge_fee_bps)
        edge_short_p = ((qp.bid_px - qh.ask_px) / mid_avg) * BPS_SCALE - (primary_fee_bps + hedge_fee_bps)
        direction = 0
        if edge_long_p >= cfg.entry_bp and edge_long_p <= cfg.max_entry_bp and edge_long_p >= edge_short_p:
            direction = 1
        elif edge_short_p >= cfg.entry_bp and edge_short_p <= cfg.max_entry_bp:
            direction = -1
        if direction == 0:
            continue

        arr_ms = min(last_eval_ms - 1, eval_ms + delay_ms)
        qp_arr = primary_stream.usable_at(arr_ms)
        qh_arr = hedge_stream.usable_at(arr_ms)
        if qp_arr is None or qh_arr is None:
            continue
        if direction == 1:
            p_px, h_px = qp_arr.ask_px, qh_arr.bid_px
            l1_cap_usd = min(p_px * qp_arr.ask_sz, h_px * qh_arr.bid_sz)
            arr_edge = ((h_px - p_px) / mid_avg) * BPS_SCALE - (primary_fee_bps + hedge_fee_bps)
        else:
            p_px, h_px = qp_arr.bid_px, qh_arr.ask_px
            l1_cap_usd = min(p_px * qp_arr.bid_sz, h_px * qh_arr.ask_sz)
            arr_edge = ((p_px - h_px) / mid_avg) * BPS_SCALE - (primary_fee_bps + hedge_fee_bps)
        if arr_edge < cfg.entry_bp:
            continue
        target_usd = min(cfg.clip_usd, cfg.take_fraction * l1_cap_usd)
        if target_usd < 10.0:
            continue
        qty = target_usd / (0.5 * (p_px + h_px))
        entry_fee_usd = (p_px * qty * (primary_fee_bps / BPS_SCALE)) + (
            h_px * qty * (hedge_fee_bps / BPS_SCALE)
        )
        entry_regime = classify_pricing_regime(arr_ms)
        per_regime[entry_regime]["entries"] += 1
        tb_in = classify_transition_bucket(arr_ms)
        transition_buckets[tb_in]["entries"] += 1
        open_pos = {
            "entry_ms": arr_ms,
            "entry_regime": entry_regime,
            "direction": direction,
            "qty": qty,
            "p_entry_px": p_px,
            "h_entry_px": h_px,
            "entry_fee_usd": entry_fee_usd,
            "entry_notional_usd": (p_px + h_px) * qty,
        }

    for r in PRICING_REGIMES:
        per_regime[r]["hours"] = (per_regime[r]["eval_steps"] * step_ms) / float(HOUR_MS)

    return {
        "window": window,
        "split": split,
        "symbol": symbol,
        "pair": pair_label,
        "total_roundtrips": len(trades),
        "total_net_usd": sum(t["net_usd"] for t in trades),
        "total_gross_usd": sum(t["gross_usd"] for t in trades),
        "total_fees_usd": sum(t["fees_usd"] for t in trades),
        "per_regime": per_regime,
        "transition_buckets": transition_buckets,
    }


def aggregate_exp_a(window_results: Sequence[dict[str, Any]]) -> dict[str, Any]:
    """Aggregate Experiment A results strictly separated by `(split, pair)`."""
    grouped: dict[tuple[str, str], dict[str, Any]] = {}
    for wr in window_results:
        key = (wr["split"], wr["pair"])
        if key not in grouped:
            grouped[key] = {
                "split": wr["split"],
                "pair": wr["pair"],
                "windows": set(),
                "symbols": set(),
                "total_roundtrips": 0,
                "total_net_usd": 0.0,
                "total_gross_usd": 0.0,
                "total_fees_usd": 0.0,
                "per_regime": {
                    r: {
                        "hours": 0.0,
                        "ready_steps": 0,
                        "entries": 0,
                        "exits_by_regime": 0,
                        "entry_attributed_net_usd": 0.0,
                        "entry_attributed_gross_usd": 0.0,
                        "entry_attributed_fees_usd": 0.0,
                        "entry_attributed_notional_usd": 0.0,
                        "exit_attributed_net_usd": 0.0,
                        "wins": 0,
                        "losses": 0,
                    }
                    for r in PRICING_REGIMES
                },
                "transition_buckets": {
                    k: {"entries": 0, "exits": 0, "entry_net_usd": 0.0, "exit_net_usd": 0.0}
                    for k in (
                        "sun_2005_et_reopen",
                        "weekday_0400_et_arcus_reanchor",
                        "weekday_0930_et_rth_open",
                        "other",
                    )
                },
                "per_symbol_net_usd": defaultdict(float),
            }
        g = grouped[key]
        g["windows"].add(wr["window"])
        g["symbols"].add(wr["symbol"])
        g["total_roundtrips"] += wr["total_roundtrips"]
        g["total_net_usd"] += wr["total_net_usd"]
        g["total_gross_usd"] += wr["total_gross_usd"]
        g["total_fees_usd"] += wr["total_fees_usd"]
        g["per_symbol_net_usd"][wr["symbol"]] += wr["total_net_usd"]
        for r in PRICING_REGIMES:
            src = wr["per_regime"][r]
            dst = g["per_regime"][r]
            for fld in (
                "hours",
                "ready_steps",
                "entries",
                "exits_by_regime",
                "entry_attributed_net_usd",
                "entry_attributed_gross_usd",
                "entry_attributed_fees_usd",
                "entry_attributed_notional_usd",
                "exit_attributed_net_usd",
                "wins",
                "losses",
            ):
                dst[fld] += src[fld]
        for tb, src_tb in wr["transition_buckets"].items():
            dst_tb = g["transition_buckets"][tb]
            for fld in ("entries", "exits", "entry_net_usd", "exit_net_usd"):
                dst_tb[fld] += src_tb[fld]

    summaries: list[dict[str, Any]] = []
    for (_split, _pair), g in sorted(grouped.items()):
        tot_net = g["total_net_usd"]
        for r in PRICING_REGIMES:
            reg = g["per_regime"][r]
            hrs = reg["hours"]
            reg["net_usd_per_hour"] = (reg["entry_attributed_net_usd"] / hrs) if hrs > 0 else 0.0
            reg["share_of_total_net_pct"] = (
                (reg["entry_attributed_net_usd"] / tot_net) * 100.0 if abs(tot_net) > 1e-9 else None
            )
            n_tr = reg["wins"] + reg["losses"]
            reg["win_rate"] = (reg["wins"] / n_tr) if n_tr > 0 else None
        rth_net = g["per_regime"]["US_RTH"]["entry_attributed_net_usd"]
        non_rth_net = tot_net - rth_net
        rth_hrs = g["per_regime"]["US_RTH"]["hours"]
        non_rth_hrs = sum(g["per_regime"][r]["hours"] for r in PRICING_REGIMES if r != "US_RTH")
        summaries.append(
            {
                "split": g["split"],
                "pair": g["pair"],
                "n_windows": len(g["windows"]),
                "windows": sorted(g["windows"]),
                "symbols": sorted(g["symbols"]),
                "total_roundtrips": g["total_roundtrips"],
                "total_net_usd": tot_net,
                "total_gross_usd": g["total_gross_usd"],
                "total_fees_usd": g["total_fees_usd"],
                "rth_vs_non_rth": {
                    "us_rth_hours": rth_hrs,
                    "us_rth_net_usd": rth_net,
                    "us_rth_usd_per_hour": (rth_net / rth_hrs) if rth_hrs > 0 else 0.0,
                    "non_rth_hours": non_rth_hrs,
                    "non_rth_net_usd": non_rth_net,
                    "non_rth_usd_per_hour": (non_rth_net / non_rth_hrs) if non_rth_hrs > 0 else 0.0,
                    "rth_share_of_net_pct": (rth_net / tot_net) * 100.0 if abs(tot_net) > 1e-9 else None,
                    "generalizes_to_rth": rth_net > 0.0 and (rth_hrs > 0 and (rth_net / rth_hrs) > 0.0),
                },
                "per_regime": g["per_regime"],
                "transition_buckets": g["transition_buckets"],
                "per_symbol_net_usd": dict(sorted(g["per_symbol_net_usd"].items())),
            }
        )
    return {"summaries": summaries}


# ---------------------------------------------------------------------------
# Experiment B: Track 2 Sequential-Leg vs Simultaneous Execution Backtest
# ---------------------------------------------------------------------------


class SideDepthTracker:
    """Single-use L1 depth consumer keyed on `(avail_wall_ns, price_run)`."""

    def __init__(self) -> None:
        self._used: dict[tuple[str, str], tuple[int, float]] = {}

    def available_shares(self, venue: str, side: str, q: QuoteTick) -> float:
        shown = q.bid_sz if side == "sell" else q.ask_sz
        key = (venue, side)
        prev_ns, prev_used = self._used.get(key, (-1, 0.0))
        consumed = prev_used if prev_ns == q.avail_wall_ns else 0.0
        return max(0.0, shown - consumed)

    def consume(self, venue: str, side: str, q: QuoteTick, shares: float) -> None:
        key = (venue, side)
        prev_ns, prev_used = self._used.get(key, (-1, 0.0))
        base = prev_used if prev_ns == q.avail_wall_ns else 0.0
        self._used[key] = (q.avail_wall_ns, base + max(0.0, shares))


def _protective_unwind_leg(
    *,
    stream: QuoteStream,
    depth: SideDepthTracker,
    venue: str,
    is_long: bool,
    open_px: float,
    qty: float,
    ack_ms: int,
    recovery_ms: int,
    fee_bps: float,
    t_end_ms: int,
    limit_bps: float = 8.0,
) -> dict[str, Any]:
    """Simulate 100/200 ms protective unwind with 8 bp limit & single-use L1 depth, settling any residual cleanly."""
    close_side = "sell" if is_long else "buy"
    direction = 1.0 if is_long else -1.0
    q_ack = stream.usable_at(ack_ms)
    ack_close_px = (q_ack.bid_px if is_long else q_ack.ask_px) if q_ack is not None else open_px

    closed_qty = 0.0
    gross_usd = 0.0
    fees_usd = 0.0
    first_attempt_status = "missing_book"
    first_closed_qty = 0.0
    first_cash_usd = 0.0

    # Attempt 1 at ack_ms + recovery_ms with 8 bp protective limit (matches recovery.py)
    t_try = ack_ms + recovery_ms
    if t_try >= t_end_ms:
        first_attempt_status = "past_boundary"
    else:
        q = stream.usable_at(t_try)
        if q_ack is None:
            first_attempt_status = "ack_book_missing"
        elif q is None:
            first_attempt_status = "arrival_book_missing"
        else:
            px = q.bid_px if is_long else q.ask_px
            within_limit = (px * 10_000.0 >= ack_close_px * (10_000.0 - limit_bps)) if is_long else (
                px * 10_000.0 <= ack_close_px * (10_000.0 + limit_bps)
            )
            if not within_limit:
                first_attempt_status = "limit_breached"
            else:
                avail = depth.available_shares(venue, close_side, q)
                if avail <= 1e-12:
                    first_attempt_status = "depleted"
                else:
                    fill = min(qty, avail)
                    depth.consume(venue, close_side, q, fill)
                    closed_qty += fill
                    first_closed_qty = fill
                    g = direction * (px - open_px) * fill
                    f = px * fill * (fee_bps / BPS_SCALE)
                    gross_usd += g
                    fees_usd += f
                    first_cash_usd = g - f
                    first_attempt_status = "covered" if fill >= qty - 1e-12 else "partial_depth"

    # Residual unwind retries at +recovery_ms steps up to terminal drain so wallet returns strictly flat
    rem = max(0.0, qty - closed_qty)
    t_cur = t_try
    retries = 0
    while rem > 1e-12 and t_cur + recovery_ms < t_end_ms and retries < 20:
        retries += 1
        t_cur += recovery_ms
        q = stream.usable_at(t_cur)
        if q is None:
            continue
        px = q.bid_px if is_long else q.ask_px
        avail = depth.available_shares(venue, close_side, q)
        if avail <= 1e-12:
            continue
        fill = min(rem, avail)
        depth.consume(venue, close_side, q, fill)
        closed_qty += fill
        rem -= fill
        gross_usd += direction * (px - open_px) * fill
        fees_usd += px * fill * (fee_bps / BPS_SCALE)

    # Terminal mark-to-close if still residual at window end
    if rem > 1e-12:
        q_term = stream.latest_at(t_end_ms - 1)
        px_term = open_px
        if q_term is not None and q_term.usable:
            px_term = q_term.bid_px if is_long else q_term.ask_px
        gross_usd += direction * (px_term - open_px) * rem
        fees_usd += px_term * rem * (fee_bps / BPS_SCALE)
        closed_qty += rem

    open_entry_fee = open_px * qty * (fee_bps / BPS_SCALE)
    total_fees = open_entry_fee + fees_usd
    return {
        "first_status": first_attempt_status,
        "first_closed_notional": first_closed_qty * open_px,
        "first_unclosed_notional": max(0.0, qty - first_closed_qty) * open_px,
        "first_net_usd": first_cash_usd - (open_px * first_closed_qty * (fee_bps / BPS_SCALE)),
        "total_gross_usd": gross_usd,
        "total_fees_usd": total_fees,
        "total_net_usd": gross_usd - total_fees,
        "end_ms": min(t_end_ms - 1, max(t_try, t_cur)),
    }


@dataclasses.dataclass(slots=True)
class ExecPairPrecomputed:
    """Precomputed O(N + T) causal decision grid & positive-edge candidate indices for Exp B."""

    t0_ms: int
    t1_ms: int
    step_ms: int
    p_grid: list[QuoteTick | None]
    h_grid: list[QuoteTick | None]
    # List of (step_idx, eval_ms, p_long, p_dec_px, h_dec_px, p_cap_usd, h_cap_usd, target_usd, best_edge_bps)
    candidates: list[tuple[int, int, bool, float, float, float, float, float, float]]
    cand_ms: list[int]

    @classmethod
    def build(
        cls,
        primary_stream: QuoteStream,
        hedge_stream: QuoteStream,
        t0_ms: int,
        t1_ms: int,
        step_ms: int = DEFAULT_STEP_MS,
        max_clip_usd: float = 500.0,
        min_clip_usd: float = 100.0,
    ) -> "ExecPairPrecomputed":
        p_grid = primary_stream.grid_usable(t0_ms, t1_ms, step_ms)
        h_grid = hedge_stream.grid_usable(t0_ms, t1_ms, step_ms)
        last_entry_ms = t1_ms - 60_000
        candidates: list[tuple[int, int, bool, float, float, float, float, float, float]] = []
        cand_ms: list[int] = []
        for idx, (qp, qh) in enumerate(zip(p_grid, h_grid)):
            if qp is None or qh is None:
                continue
            eval_ms = t0_ms + idx * step_ms
            if eval_ms >= last_entry_ms:
                break
            p_mid = 0.5 * (qp.bid_px + qp.ask_px)
            h_mid = 0.5 * (qh.bid_px + qh.ask_px)
            mid_avg = 0.5 * (p_mid + h_mid)
            if mid_avg <= 0.0:
                continue
            edge_buy_p = ((qh.bid_px - qp.ask_px) / mid_avg) * BPS_SCALE
            edge_buy_h = ((qp.bid_px - qh.ask_px) / mid_avg) * BPS_SCALE
            if edge_buy_p <= 0.0 and edge_buy_h <= 0.0:
                continue
            if edge_buy_p >= edge_buy_h:
                p_long = True
                p_dec_px, h_dec_px = qp.ask_px, qh.bid_px
                p_cap_usd, h_cap_usd = qp.ask_px * qp.ask_sz, qh.bid_px * qh.bid_sz
                best_edge = edge_buy_p
            else:
                p_long = False
                p_dec_px, h_dec_px = qp.bid_px, qh.ask_px
                p_cap_usd, h_cap_usd = qp.bid_px * qp.bid_sz, qh.ask_px * qh.ask_sz
                best_edge = edge_buy_h
            avail_usd = min(p_cap_usd, h_cap_usd)
            target_usd = min(max_clip_usd, math.floor(avail_usd * 0.75))
            if target_usd < min_clip_usd or avail_usd < target_usd:
                continue
            candidates.append(
                (idx, eval_ms, p_long, p_dec_px, h_dec_px, p_cap_usd, h_cap_usd, target_usd, best_edge)
            )
            cand_ms.append(eval_ms)
        return cls(
            t0_ms=t0_ms, t1_ms=t1_ms, step_ms=step_ms,
            p_grid=p_grid, h_grid=h_grid, candidates=candidates, cand_ms=cand_ms,
        )


def simulate_exec_order_window(
    *,
    window: str,
    split: str,
    symbol: str,
    pair_label: str,
    primary_venue: str,
    hedge_venue: str,
    primary_stream: QuoteStream,
    hedge_stream: QuoteStream,
    t0_ms: int,
    t1_ms: int,
    primary_fee_bps: float,
    hedge_fee_bps: float,
    primary_delay_ms: int,
    hedge_delay_ms: int,
    recovery_ms: int,
    exec_mode: str,
    gate_mode: str = "entry_fee_only",
    step_ms: int = DEFAULT_STEP_MS,
    max_clip_usd: float = 500.0,
    min_clip_usd: float = 100.0,
    max_hold_ms: int = 14_400_000,
    precomputed: ExecPairPrecomputed | None = None,
) -> dict[str, Any]:
    """Simulate a 1-pair-in-flight wallet comparing simultaneous vs sequential execution.

    `exec_mode`:
      - `"simultaneous"`: dispatch both IOCs at `t_dec` (`tokio::join`).
      - `"sequential_static"`: dispatch thin/stale primary leg first; hedge fast leg on confirmed fill.
      - `"sequential_dynamic_thin"`: dispatch whichever leg has smaller L1 notional at decision first.
      - `"sequential_bounded"`: thin/stale primary leg first + pre-hedge book sanity check at `t_1` before dispatching leg 2.
    `gate_mode`:
      - `"entry_fee_only"`: positive gross spread after 2-leg entry fees (`async_quote.py` W37/W38 admission).
      - `"roundtrip_fee"`: positive gross spread after full 4-leg roundtrip fees.
    """
    if exec_mode not in ("simultaneous", "sequential_static", "sequential_dynamic_thin", "sequential_bounded"):
        raise ValueError(f"unknown exec_mode: {exec_mode}")
    pre = precomputed or ExecPairPrecomputed.build(
        primary_stream, hedge_stream, t0_ms, t1_ms, step_ms=step_ms,
        max_clip_usd=max_clip_usd, min_clip_usd=min_clip_usd,
    )
    depth = SideDepthTracker()
    free_ms = t0_ms
    open_pair: dict[str, Any] | None = None
    last_entry_ms = t1_ms - 60_000
    n_grid = len(pre.p_grid)

    counts: Counter[str] = Counter()
    first_unwind_counts: Counter[str] = Counter()
    paired_gross_usd = 0.0
    paired_fees_usd = 0.0
    orphan_gross_usd = 0.0
    orphan_fees_usd = 0.0
    orphan_first_unclosed_usd = 0.0
    orphan_first_closed_usd = 0.0
    orphan_first_net_usd = 0.0
    paired_notional_usd = 0.0
    orphan_notional_usd = 0.0

    entry_fee_sum_bps = primary_fee_bps + hedge_fee_bps
    req_entry_bps = entry_fee_sum_bps if gate_mode == "entry_fee_only" else 2.0 * entry_fee_sum_bps

    def _try_fill_leg(venue_name: str, stream: QuoteStream, side: str, limit_px: float, arr_ms: int, qty_val: float) -> tuple[bool, float]:
        q_arr = stream.usable_at(arr_ms)
        if q_arr is None:
            return False, 0.0
        px = q_arr.ask_px if side == "buy" else q_arr.bid_px
        ok_px = (px <= limit_px) if side == "buy" else (px >= limit_px)
        if not ok_px:
            return False, 0.0
        avail_sh = depth.available_shares(venue_name, side, q_arr)
        if avail_sh < qty_val:
            return False, 0.0
        depth.consume(venue_name, side, q_arr, qty_val)
        return True, px

    cand_pos = 0
    n_cands = len(pre.candidates)
    while True:
        if open_pair is not None:
            # Step 250ms through precomputed grid until open_pair exits
            idx = max(0, (free_ms - t0_ms + step_ms - 1) // step_ms)
            exited = False
            while idx < n_grid:
                eval_ms = t0_ms + idx * step_ms
                is_term = eval_ms >= last_entry_ms
                held_ms = eval_ms - open_pair["entry_ms"]
                can_exit = is_term or held_ms >= max_hold_ms
                if not can_exit:
                    qp = pre.p_grid[idx]
                    qh = pre.h_grid[idx]
                    if qp is not None and qh is not None:
                        mid_avg = 0.5 * (0.5 * (qp.bid_px + qp.ask_px) + 0.5 * (qh.bid_px + qh.ask_px))
                        if open_pair["p_long"]:
                            ex_bps = ((qp.bid_px - qh.ask_px) / mid_avg) * BPS_SCALE
                        else:
                            ex_bps = ((qh.bid_px - qp.ask_px) / mid_avg) * BPS_SCALE
                        if ex_bps >= entry_fee_sum_bps:
                            can_exit = True
                if not can_exit:
                    idx += 1
                    continue
                t_ex_p = min(t1_ms - 1, eval_ms + primary_delay_ms)
                t_ex_h = min(t1_ms - 1, eval_ms + hedge_delay_ms)
                qp_ex = primary_stream.usable_at(t_ex_p) or primary_stream.latest_at(t_ex_p)
                qh_ex = hedge_stream.usable_at(t_ex_h) or hedge_stream.latest_at(t_ex_h)
                p_px = (qp_ex.bid_px if open_pair["p_long"] else qp_ex.ask_px) if (qp_ex and qp_ex.usable) else open_pair["p_px"]
                h_px = (qh_ex.ask_px if open_pair["p_long"] else qh_ex.bid_px) if (qh_ex and qh_ex.usable) else open_pair["h_px"]
                qty = open_pair["qty"]
                if open_pair["p_long"]:
                    gross = (p_px - open_pair["p_px"]) * qty + (open_pair["h_px"] - h_px) * qty
                else:
                    gross = (open_pair["p_px"] - p_px) * qty + (h_px - open_pair["h_px"]) * qty
                ex_fee = p_px * qty * (primary_fee_bps / BPS_SCALE) + h_px * qty * (hedge_fee_bps / BPS_SCALE)
                paired_gross_usd += gross
                paired_fees_usd += open_pair["entry_fee_usd"] + ex_fee
                paired_notional_usd += (p_px + h_px) * qty
                counts["paired_exited"] += 1
                free_ms = max(t_ex_p, t_ex_h)
                open_pair = None
                exited = True
                break
            if not exited:
                break
            continue

        # Jump directly to next candidate decision step >= free_ms
        if cand_pos >= n_cands:
            break
        if pre.cand_ms[cand_pos] < free_ms:
            cand_pos = bisect.bisect_left(pre.cand_ms, free_ms, lo=cand_pos)
            if cand_pos >= n_cands:
                break
        _idx, eval_ms, p_long, p_dec_px, h_dec_px, p_cap_usd, h_cap_usd, target_usd, best_edge = pre.candidates[cand_pos]
        cand_pos += 1
        if best_edge <= req_entry_bps:
            continue

        p_side, h_side = ("buy", "sell") if p_long else ("sell", "buy")
        qty = target_usd / (0.5 * (p_dec_px + h_dec_px))
        counts["submitted"] += 1

        if exec_mode == "simultaneous":
            t_p = eval_ms + primary_delay_ms
            t_h = eval_ms + hedge_delay_ms
            t_ack = max(t_p, t_h)
            p_ok, p_px = _try_fill_leg(primary_venue, primary_stream, p_side, p_dec_px, t_p, qty)
            h_ok, h_px = _try_fill_leg(hedge_venue, hedge_stream, h_side, h_dec_px, t_h, qty)
            if not p_ok and not h_ok:
                counts["neither"] += 1
                free_ms = t_ack
            elif p_ok and h_ok:
                counts["both"] += 1
                entry_fee = p_px * qty * (primary_fee_bps / BPS_SCALE) + h_px * qty * (hedge_fee_bps / BPS_SCALE)
                paired_notional_usd += (p_px + h_px) * qty
                open_pair = {
                    "entry_ms": t_ack,
                    "p_long": p_long,
                    "qty": qty,
                    "p_px": p_px,
                    "h_px": h_px,
                    "entry_fee_usd": entry_fee,
                }
                free_ms = t_ack
            else:
                counts["single_leg_orphan"] += 1
                if p_ok:
                    counts["primary_only_orphan"] += 1
                    unw = _protective_unwind_leg(
                        stream=primary_stream, depth=depth, venue=primary_venue,
                        is_long=p_long, open_px=p_px, qty=qty, ack_ms=t_ack,
                        recovery_ms=recovery_ms, fee_bps=primary_fee_bps, t_end_ms=t1_ms,
                    )
                    orphan_notional_usd += p_px * qty
                else:
                    counts["hedge_only_orphan"] += 1
                    unw = _protective_unwind_leg(
                        stream=hedge_stream, depth=depth, venue=hedge_venue,
                        is_long=(not p_long), open_px=h_px, qty=qty, ack_ms=t_ack,
                        recovery_ms=recovery_ms, fee_bps=hedge_fee_bps, t_end_ms=t1_ms,
                    )
                    orphan_notional_usd += h_px * qty
                first_unwind_counts[unw["first_status"]] += 1
                orphan_gross_usd += unw["total_gross_usd"]
                orphan_fees_usd += unw["total_fees_usd"]
                orphan_first_closed_usd += unw["first_closed_notional"]
                orphan_first_unclosed_usd += unw["first_unclosed_notional"]
                orphan_first_net_usd += unw["first_net_usd"]
                free_ms = unw["end_ms"]
        else:
            leg1_is_primary = not (exec_mode == "sequential_dynamic_thin" and h_cap_usd < p_cap_usd)
            if leg1_is_primary:
                l1_v, l1_st, l1_side, l1_lim, l1_d, l1_fee, l1_long = (
                    primary_venue, primary_stream, p_side, p_dec_px, primary_delay_ms, primary_fee_bps, p_long
                )
                l2_v, l2_st, l2_side, l2_lim, l2_d, l2_fee = (
                    hedge_venue, hedge_stream, h_side, h_dec_px, hedge_delay_ms, hedge_fee_bps
                )
            else:
                l1_v, l1_st, l1_side, l1_lim, l1_d, l1_fee, l1_long = (
                    hedge_venue, hedge_stream, h_side, h_dec_px, hedge_delay_ms, hedge_fee_bps, (not p_long)
                )
                l2_v, l2_st, l2_side, l2_lim, l2_d, l2_fee = (
                    primary_venue, primary_stream, p_side, p_dec_px, primary_delay_ms, primary_fee_bps
                )

            t_1 = eval_ms + l1_d
            l1_ok, l1_px = _try_fill_leg(l1_v, l1_st, l1_side, l1_lim, t_1, qty)
            if not l1_ok:
                counts["leg1_missed_clean"] += 1
                counts["neither"] += 1
                free_ms = t_1
                continue

            abort_to_unwind = False
            if exec_mode == "sequential_bounded":
                q2_now = l2_st.usable_at(t_1)
                if q2_now is None:
                    abort_to_unwind = True
                else:
                    px2_now = q2_now.ask_px if l2_side == "buy" else q2_now.bid_px
                    adverse_ok = (px2_now <= l2_lim * 1.0008) if l2_side == "buy" else (px2_now >= l2_lim * 0.9992)
                    if not adverse_ok:
                        abort_to_unwind = True

            if abort_to_unwind:
                counts["single_leg_orphan"] += 1
                counts["seq_aborted_before_leg2"] += 1
                unw = _protective_unwind_leg(
                    stream=l1_st, depth=depth, venue=l1_v,
                    is_long=l1_long, open_px=l1_px, qty=qty, ack_ms=t_1,
                    recovery_ms=recovery_ms, fee_bps=l1_fee, t_end_ms=t1_ms,
                )
                orphan_notional_usd += l1_px * qty
                first_unwind_counts[unw["first_status"]] += 1
                orphan_gross_usd += unw["total_gross_usd"]
                orphan_fees_usd += unw["total_fees_usd"]
                orphan_first_closed_usd += unw["first_closed_notional"]
                orphan_first_unclosed_usd += unw["first_unclosed_notional"]
                orphan_first_net_usd += unw["first_net_usd"]
                free_ms = unw["end_ms"]
                continue

            t_2 = t_1 + l2_d
            l2_ok, l2_px = _try_fill_leg(l2_v, l2_st, l2_side, l2_lim, t_2, qty)
            if l2_ok:
                counts["both"] += 1
                p_px_f = l1_px if leg1_is_primary else l2_px
                h_px_f = l2_px if leg1_is_primary else l1_px
                entry_fee = p_px_f * qty * (primary_fee_bps / BPS_SCALE) + h_px_f * qty * (hedge_fee_bps / BPS_SCALE)
                paired_notional_usd += (p_px_f + h_px_f) * qty
                open_pair = {
                    "entry_ms": t_2,
                    "p_long": p_long,
                    "qty": qty,
                    "p_px": p_px_f,
                    "h_px": h_px_f,
                    "entry_fee_usd": entry_fee,
                }
                free_ms = t_2
            else:
                counts["single_leg_orphan"] += 1
                counts["seq_leg2_missed_orphan"] += 1
                unw = _protective_unwind_leg(
                    stream=l1_st, depth=depth, venue=l1_v,
                    is_long=l1_long, open_px=l1_px, qty=qty, ack_ms=t_2,
                    recovery_ms=recovery_ms, fee_bps=l1_fee, t_end_ms=t1_ms,
                )
                orphan_notional_usd += l1_px * qty
                first_unwind_counts[unw["first_status"]] += 1
                orphan_gross_usd += unw["total_gross_usd"]
                orphan_fees_usd += unw["total_fees_usd"]
                orphan_first_closed_usd += unw["first_closed_notional"]
                orphan_first_unclosed_usd += unw["first_unclosed_notional"]
                orphan_first_net_usd += unw["first_net_usd"]
                free_ms = unw["end_ms"]

    # Force-settle any lingering pair if last_entry_ms wasn't crossed
    if open_pair is not None:
        qp_end = primary_stream.latest_at(t1_ms - 1)
        qh_end = hedge_stream.latest_at(t1_ms - 1)
        p_px = (qp_end.bid_px if open_pair["p_long"] else qp_end.ask_px) if (qp_end and qp_end.usable) else open_pair["p_px"]
        h_px = (qh_end.ask_px if open_pair["p_long"] else qh_end.bid_px) if (qh_end and qh_end.usable) else open_pair["h_px"]
        qty = open_pair["qty"]
        if open_pair["p_long"]:
            gross = (p_px - open_pair["p_px"]) * qty + (open_pair["h_px"] - h_px) * qty
        else:
            gross = (open_pair["p_px"] - p_px) * qty + (h_px - open_pair["h_px"]) * qty
        ex_fee = p_px * qty * (primary_fee_bps / BPS_SCALE) + h_px * qty * (hedge_fee_bps / BPS_SCALE)
        paired_gross_usd += gross
        paired_fees_usd += open_pair["entry_fee_usd"] + ex_fee
        paired_notional_usd += (p_px + h_px) * qty
        counts["paired_exited"] += 1

    paired_net = paired_gross_usd - paired_fees_usd
    orphan_net = orphan_gross_usd - orphan_fees_usd
    sub = counts["submitted"]
    orph = counts["single_leg_orphan"]
    return {
        "window": window,
        "split": split,
        "symbol": symbol,
        "pair": pair_label,
        "exec_mode": exec_mode,
        "gate_mode": gate_mode,
        "primary_delay_ms": primary_delay_ms,
        "hedge_delay_ms": hedge_delay_ms,
        "recovery_ms": recovery_ms,
        "submitted": sub,
        "both_filled": counts["both"],
        "neither_filled": counts["neither"],
        "leg1_missed_clean": counts["leg1_missed_clean"],
        "single_leg_orphan": orph,
        "orphan_rate": (orph / sub) if sub > 0 else 0.0,
        "paired_exited": counts["paired_exited"],
        "paired_gross_usd": paired_gross_usd,
        "paired_fees_usd": paired_fees_usd,
        "paired_net_usd": paired_net,
        "orphan_gross_usd": orphan_gross_usd,
        "orphan_fees_usd": orphan_fees_usd,
        "orphan_net_usd": orphan_net,
        "total_net_cash_usd": paired_net + orphan_net,
        "paired_notional_usd": paired_notional_usd,
        "orphan_notional_usd": orphan_notional_usd,
        "orphan_first_closed_usd": orphan_first_closed_usd,
        "orphan_first_unclosed_usd": orphan_first_unclosed_usd,
        "orphan_first_net_usd": orphan_first_net_usd,
        "first_unwind_counts": dict(first_unwind_counts),
        "counts": dict(counts),
    }


def aggregate_exp_b(rows: Sequence[dict[str, Any]]) -> dict[str, Any]:
    """Aggregate Experiment B results strictly by `(split, pair, gate_mode, exec_mode, primary_delay_ms, hedge_delay_ms, recovery_ms)`."""
    grouped: dict[tuple[Any, ...], dict[str, Any]] = {}
    for r in rows:
        key = (
            r["split"], r["pair"], r["gate_mode"], r["exec_mode"],
            r["primary_delay_ms"], r["hedge_delay_ms"], r["recovery_ms"],
        )
        if key not in grouped:
            grouped[key] = {
                "split": r["split"],
                "pair": r["pair"],
                "gate_mode": r["gate_mode"],
                "exec_mode": r["exec_mode"],
                "primary_delay_ms": r["primary_delay_ms"],
                "hedge_delay_ms": r["hedge_delay_ms"],
                "recovery_ms": r["recovery_ms"],
                "windows": set(),
                "submitted": 0,
                "both_filled": 0,
                "neither_filled": 0,
                "leg1_missed_clean": 0,
                "single_leg_orphan": 0,
                "paired_gross_usd": 0.0,
                "paired_fees_usd": 0.0,
                "paired_net_usd": 0.0,
                "orphan_gross_usd": 0.0,
                "orphan_fees_usd": 0.0,
                "orphan_net_usd": 0.0,
                "total_net_cash_usd": 0.0,
                "orphan_first_closed_usd": 0.0,
                "orphan_first_unclosed_usd": 0.0,
                "orphan_first_net_usd": 0.0,
                "per_window_net_usd": defaultdict(float),
            }
        g = grouped[key]
        g["windows"].add(r["window"])
        for fld in (
            "submitted", "both_filled", "neither_filled", "leg1_missed_clean", "single_leg_orphan",
            "paired_gross_usd", "paired_fees_usd", "paired_net_usd",
            "orphan_gross_usd", "orphan_fees_usd", "orphan_net_usd", "total_net_cash_usd",
            "orphan_first_closed_usd", "orphan_first_unclosed_usd", "orphan_first_net_usd",
        ):
            g[fld] += r[fld]
        g["per_window_net_usd"][r["window"]] += r["total_net_cash_usd"]

    out: list[dict[str, Any]] = []
    for _k, g in sorted(grouped.items()):
        sub = g["submitted"]
        orph = g["single_leg_orphan"]
        out.append(
            {
                "split": g["split"],
                "pair": g["pair"],
                "gate_mode": g["gate_mode"],
                "exec_mode": g["exec_mode"],
                "primary_delay_ms": g["primary_delay_ms"],
                "hedge_delay_ms": g["hedge_delay_ms"],
                "recovery_ms": g["recovery_ms"],
                "n_windows": len(g["windows"]),
                "submitted": sub,
                "both_filled": g["both_filled"],
                "neither_filled": g["neither_filled"],
                "leg1_missed_clean": g["leg1_missed_clean"],
                "single_leg_orphan": orph,
                "orphan_rate": (orph / sub) if sub > 0 else 0.0,
                "paired_gross_usd": g["paired_gross_usd"],
                "paired_fees_usd": g["paired_fees_usd"],
                "paired_net_usd": g["paired_net_usd"],
                "orphan_gross_usd": g["orphan_gross_usd"],
                "orphan_fees_usd": g["orphan_fees_usd"],
                "orphan_net_usd": g["orphan_net_usd"],
                "total_net_cash_usd": g["total_net_cash_usd"],
                "orphan_first_closed_usd": g["orphan_first_closed_usd"],
                "orphan_first_unclosed_usd": g["orphan_first_unclosed_usd"],
                "orphan_first_net_usd": g["orphan_first_net_usd"],
                "produces_positive_net_cash": g["total_net_cash_usd"] > 0.0,
                "per_window_net_usd": dict(sorted(g["per_window_net_usd"].items())),
            }
        )
    return {"summaries": out}


# ---------------------------------------------------------------------------
# Experiment C: Track 1 Lead-Lag Passive-Defense Falsification (v9 §9.4)
# ---------------------------------------------------------------------------


def evaluate_lead_lag_passive_defense_symbol(
    *,
    window: str,
    split: str,
    dataset: str,
    symbol: str,
    arcus_stream: QuoteStream,
    arcus_trades: Sequence[tuple[int, str, float, float]],
    leader_streams: dict[str, QuoteStream],
    t1_ms: int,
    move_thresholds_bps: Sequence[float] = (1.0, 2.0, 5.0),
) -> list[dict[str, Any]]:
    """Compute 5s & 30s markouts for Arcus passive fills conditioned on prior 300-1000 ms leader moves."""
    records: list[dict[str, Any]] = []
    for t_fill, agg_side, px, sz in arcus_trades:
        if t_fill + 30_000 >= t1_ms:
            continue
        side_u = agg_side.upper()
        if side_u not in ("BUY", "SELL"):
            continue
        # Passive maker side is opposite of aggressor
        passive_side = -1 if side_u == "BUY" else 1
        q0 = arcus_stream.usable_at(t_fill)
        q5 = arcus_stream.usable_at(t_fill + 5_000)
        q30 = arcus_stream.usable_at(t_fill + 30_000)
        if q0 is None or q5 is None or q30 is None or px <= 0.0:
            continue
        mid0 = 0.5 * (q0.bid_px + q0.ask_px)
        mid5 = 0.5 * (q5.bid_px + q5.ask_px)
        mid30 = 0.5 * (q30.bid_px + q30.ask_px)
        if mid0 <= 0.0 or mid5 <= 0.0 or mid30 <= 0.0:
            continue

        # BBO touch check: passive buyer hit at/below bid, or passive seller lifted at/above ask
        is_bbo_touch = (px <= q0.bid_px * 1.0001) if passive_side == 1 else (px >= q0.ask_px * 0.9999)
        mid_mo_5s = passive_side * ((mid5 - mid0) / mid0) * BPS_SCALE
        mid_mo_30s = passive_side * ((mid30 - mid0) / mid0) * BPS_SCALE
        fill_mo_5s = passive_side * ((mid5 - px) / px) * BPS_SCALE
        fill_mo_30s = passive_side * ((mid30 - px) / px) * BPS_SCALE

        # Leader mid changes in two windows:
        #   - causal_300_1000: [t_fill - 1000, t_fill - 300] (cancel leaves 300 ms ahead of fill)
        #   - total_0_1000: [t_fill - 1000, t_fill] (full prior 1000 ms)
        adverse_causal_max = 0.0
        abs_causal_max = 0.0
        adverse_total_max = 0.0
        abs_total_max = 0.0
        per_leader_adverse_causal: dict[str, float] = {}
        per_leader_adverse_total: dict[str, float] = {}
        has_any_leader = False

        for lname, lstream in leader_streams.items():
            ql_1000 = lstream.usable_at(t_fill - 1_000)
            ql_300 = lstream.usable_at(t_fill - 300)
            ql_0 = lstream.usable_at(t_fill)
            if ql_1000 is None:
                continue
            m_1000 = 0.5 * (ql_1000.bid_px + ql_1000.ask_px)
            if m_1000 <= 0.0:
                continue
            if ql_300 is not None:
                has_any_leader = True
                m_300 = 0.5 * (ql_300.bid_px + ql_300.ask_px)
                ret_c = ((m_300 - m_1000) / m_1000) * BPS_SCALE
                # Adverse for passive_side=+1 (bought) is leader dropping (ret < 0), so -passive_side * ret
                adv_c = -passive_side * ret_c
                per_leader_adverse_causal[lname] = adv_c
                if adv_c > adverse_causal_max:
                    adverse_causal_max = adv_c
                if abs(ret_c) > abs_causal_max:
                    abs_causal_max = abs(ret_c)
            if ql_0 is not None:
                has_any_leader = True
                m_0 = 0.5 * (ql_0.bid_px + ql_0.ask_px)
                ret_t = ((m_0 - m_1000) / m_1000) * BPS_SCALE
                adv_t = -passive_side * ret_t
                per_leader_adverse_total[lname] = adv_t
                if adv_t > adverse_total_max:
                    adverse_total_max = adv_t
                if abs(ret_t) > abs_total_max:
                    abs_total_max = abs(ret_t)

        if not has_any_leader:
            continue

        records.append(
            {
                "window": window,
                "split": split,
                "dataset": dataset,
                "symbol": symbol,
                "iso_week": iso_week_label(t_fill),
                "is_bbo_touch": is_bbo_touch,
                "mid_mo_5s": mid_mo_5s,
                "mid_mo_30s": mid_mo_30s,
                "fill_mo_5s": fill_mo_5s,
                "fill_mo_30s": fill_mo_30s,
                "adverse_causal_max": adverse_causal_max,
                "abs_causal_max": abs_causal_max,
                "adverse_total_max": adverse_total_max,
                "abs_total_max": abs_total_max,
                "per_leader_adverse_causal": per_leader_adverse_causal,
                "per_leader_adverse_total": per_leader_adverse_total,
            }
        )
    return records


def summarize_exp_c(
    records: Sequence[dict[str, Any]],
    *,
    move_thresholds_bps: Sequence[float] = (1.0, 2.0, 5.0),
) -> dict[str, Any]:
    """Summarize Experiment C and evaluate v9 §9.4 falsification threshold (>= 2 bp & cross-week sign stability)."""
    results: list[dict[str, Any]] = []
    splits = sorted({r["split"] for r in records})
    datasets = sorted({r["dataset"] for r in records})

    for split in splits:
        for dataset in datasets:
            sub = [r for r in records if r["split"] == split and r["dataset"] == dataset]
            if not sub:
                continue
            for fill_scope, scoped in (
                ("all_fills", sub),
                ("bbo_touch_fills", [r for r in sub if r["is_bbo_touch"]]),
            ):
                if not scoped:
                    continue
                for lookback_mode, field_name in (
                    ("causal_300_1000ms_adverse", "adverse_causal_max"),
                    ("causal_300_1000ms_abs", "abs_causal_max"),
                    ("prior_0_1000ms_adverse", "adverse_total_max"),
                    ("prior_0_1000ms_abs", "abs_total_max"),
                ):
                    for thresh in move_thresholds_bps:
                        n_all = len(scoped)
                        moved = [r for r in scoped if r[field_name] >= thresh]
                        quiet = [r for r in scoped if r[field_name] < thresh]
                        n_mov, n_q = len(moved), len(quiet)
                        if n_q == 0:
                            continue

                        def _mean(xs: Sequence[dict[str, Any]], k: str) -> float | None:
                            return (sum(x[k] for x in xs) / len(xs)) if xs else None

                        all_m5 = _mean(scoped, "mid_mo_5s")
                        q_m5 = _mean(quiet, "mid_mo_5s")
                        m_m5 = _mean(moved, "mid_mo_5s")
                        all_m30 = _mean(scoped, "mid_mo_30s")
                        q_m30 = _mean(quiet, "mid_mo_30s")
                        m_m30 = _mean(moved, "mid_mo_30s")

                        all_f5 = _mean(scoped, "fill_mo_5s")
                        q_f5 = _mean(quiet, "fill_mo_5s")
                        all_f30 = _mean(scoped, "fill_mo_30s")
                        q_f30 = _mean(quiet, "fill_mo_30s")

                        imp_5s = (q_m5 - all_m5) if (q_m5 is not None and all_m5 is not None) else 0.0
                        imp_30s = (q_m30 - all_m30) if (q_m30 is not None and all_m30 is not None) else 0.0

                        # Cross-week & cross-window sign stability
                        by_week: dict[str, dict[str, Any]] = {}
                        for wk in sorted({r["iso_week"] for r in scoped}):
                            ws = [r for r in scoped if r["iso_week"] == wk]
                            wq = [r for r in ws if r[field_name] < thresh]
                            if not wq:
                                continue
                            w_all5 = sum(x["mid_mo_5s"] for x in ws) / len(ws)
                            w_q5 = sum(x["mid_mo_5s"] for x in wq) / len(wq)
                            w_all30 = sum(x["mid_mo_30s"] for x in ws) / len(ws)
                            w_q30 = sum(x["mid_mo_30s"] for x in wq) / len(wq)
                            by_week[wk] = {
                                "n_all": len(ws),
                                "n_quiet": len(wq),
                                "delta_quiet_vs_all_5s_bps": w_q5 - w_all5,
                                "delta_quiet_vs_all_30s_bps": w_q30 - w_all30,
                            }

                        by_win: dict[str, dict[str, float]] = {}
                        for wn in sorted({r["window"] for r in scoped}):
                            ws = [r for r in scoped if r["window"] == wn]
                            wq = [r for r in ws if r[field_name] < thresh]
                            if not wq:
                                continue
                            by_win[wn] = {
                                "delta_5s_bps": (sum(x["mid_mo_5s"] for x in wq) / len(wq)) - (sum(x["mid_mo_5s"] for x in ws) / len(ws)),
                                "delta_30s_bps": (sum(x["mid_mo_30s"] for x in wq) / len(wq)) - (sum(x["mid_mo_30s"] for x in ws) / len(ws)),
                            }

                        wk_5_pos = sum(1 for v in by_week.values() if v["delta_quiet_vs_all_5s_bps"] > 0.0)
                        wk_30_pos = sum(1 for v in by_week.values() if v["delta_quiet_vs_all_30s_bps"] > 0.0)
                        n_wks = len(by_week)
                        win_5_pos = sum(1 for v in by_win.values() if v["delta_5s_bps"] > 0.0)
                        win_30_pos = sum(1 for v in by_win.values() if v["delta_30s_bps"] > 0.0)
                        n_wins = len(by_win)

                        pass_2bp = (imp_5s >= 2.0) or (imp_30s >= 2.0)
                        stable_weeks = (n_wks > 0) and (
                            (imp_5s >= 2.0 and wk_5_pos == n_wks) or (imp_30s >= 2.0 and wk_30_pos == n_wks)
                        )
                        verdict = "PASS_DEFENSE_GATE" if (pass_2bp and stable_weeks) else "FALSIFIED"
                        results.append(
                            {
                                "split": split,
                                "dataset": dataset,
                                "fill_scope": fill_scope,
                                "lookback_mode": lookback_mode,
                                "move_threshold_bps": thresh,
                                "n_all": n_all,
                                "n_moved": n_mov,
                                "n_quiet": n_q,
                                "moved_share_pct": (n_mov / n_all) * 100.0,
                                "all_mid_markout_5s_bps": all_m5,
                                "quiet_mid_markout_5s_bps": q_m5,
                                "moved_mid_markout_5s_bps": m_m5,
                                "delta_quiet_vs_all_5s_bps": imp_5s,
                                "delta_quiet_vs_moved_5s_bps": (q_m5 - m_m5) if (q_m5 is not None and m_m5 is not None) else None,
                                "all_mid_markout_30s_bps": all_m30,
                                "quiet_mid_markout_30s_bps": q_m30,
                                "moved_mid_markout_30s_bps": m_m30,
                                "delta_quiet_vs_all_30s_bps": imp_30s,
                                "delta_quiet_vs_moved_30s_bps": (q_m30 - m_m30) if (q_m30 is not None and m_m30 is not None) else None,
                                "all_fill_markout_5s_bps": all_f5,
                                "quiet_fill_markout_5s_bps": q_f5,
                                "all_fill_markout_30s_bps": all_f30,
                                "quiet_fill_markout_30s_bps": q_f30,
                                "iso_weeks": by_week,
                                "week_pos_5s": f"{wk_5_pos}/{n_wks}",
                                "week_pos_30s": f"{wk_30_pos}/{n_wks}",
                                "window_pos_5s": f"{win_5_pos}/{n_wins}",
                                "window_pos_30s": f"{win_30_pos}/{n_wins}",
                                "passes_2bp_threshold": pass_2bp,
                                "passes_week_stability": stable_weeks,
                                "verdict": verdict,
                            }
                        )
    return {"summaries": results}


# ---------------------------------------------------------------------------
# Lakehouse read-only loader (duckdb imported lazily inside functions)
# ---------------------------------------------------------------------------


def discover_campaigns(lakehouse: Path, dataset: str) -> list[dict[str, Any]]:
    """Discover all Tokyo campaigns for `dataset` (`rwa` or `crypto`), strictly excluding W28."""
    pattern = (
        Path(lakehouse)
        / "parquet"
        / "bbo_quotes"
        / "collector_region=tokyo"
        / "venue=arcus"
        / "utc_date=*"
        / f"campaign_id=tokyo-{dataset}-*"
    )
    seen: dict[str, dict[str, Any]] = {}
    for p_str in sorted(glob.glob(str(pattern))):
        cid = Path(p_str).name.split("campaign_id=", 1)[-1]
        if "-w28" in cid.lower():
            continue  # Strictly exclude W28 everywhere
        m = _CAMPAIGN_RE.match(cid)
        if not m:
            continue
        wnum = int(m.group(3))
        if wnum == 28:
            continue
        seen[cid] = {
            "campaign_id": cid,
            "dataset": dataset,
            "window": f"w{wnum:02d}",
            "window_num": wnum,
        }
    return sorted(seen.values(), key=lambda c: c["window_num"])


def _campaign_files(lakehouse: Path, table: str, venue: str, campaign_id: str) -> list[str]:
    assert_not_w28(campaign_id)
    pattern = (
        Path(lakehouse)
        / "parquet"
        / table
        / "collector_region=tokyo"
        / f"venue={venue}"
        / "utc_date=*"
        / f"campaign_id={campaign_id}"
        / "*.parquet"
    )
    return sorted(glob.glob(str(pattern)))


def _connect_readonly():
    import duckdb

    con = duckdb.connect(":memory:")
    con.execute("SET preserve_insertion_order=false; SET threads=4; SET memory_limit='4GB';")
    return con


def _load_bbo_streams_for_venue(
    con: Any,
    lakehouse: Path,
    venue: str,
    campaign_id: str,
    markets: Sequence[str],
) -> dict[str, QuoteStream]:
    assert_not_w28(campaign_id)
    files = _campaign_files(lakehouse, "bbo_quotes", venue, campaign_id)
    if not files or not markets:
        return {}
    mk_list = list(markets)
    rows = con.execute(
        """
        SELECT market,
               available_at_ms,
               received_at_ms,
               COALESCE(source_time_ms, 0) AS source_time_ms,
               COALESCE(available_wall_ns, available_at_ms * 1000000) AS available_wall_ns,
               COALESCE(tradable, false) AS tradable,
               COALESCE(bid_px_f64, 0.0) AS bid_px,
               COALESCE(CAST(bid_sz AS DOUBLE), 0.0) AS bid_sz,
               COALESCE(ask_px_f64, 0.0) AS ask_px,
               COALESCE(CAST(ask_sz AS DOUBLE), 0.0) AS ask_sz
        FROM read_parquet(?, hive_partitioning=true)
        WHERE campaign_id = ?
          AND collector_region = 'tokyo'
          AND market IN (SELECT UNNEST(?))
        ORDER BY market, available_at_ms, sequence
        """,
        [files, campaign_id, mk_list],
    ).fetchall()
    grouped: dict[str, list[tuple[int, int, int, int, bool, float, float, float, float]]] = defaultdict(list)
    for mk, av_ms, rx_ms, src_ms, wall_ns, trad, bpx, bsz, apx, asz in rows:
        grouped[str(mk)].append((int(av_ms), int(rx_ms), int(src_ms), int(wall_ns), bool(trad), float(bpx), float(bsz), float(apx), float(asz)))
    max_age = VENUE_MAX_AGE_MS[venue]
    return {mk: QuoteStream.from_rows(vrows, max_age_ms=max_age) for mk, vrows in grouped.items()}


def _load_arcus_trades_for_campaign(
    con: Any,
    lakehouse: Path,
    campaign_id: str,
    markets: Sequence[str],
) -> dict[str, list[tuple[int, str, float, float]]]:
    assert_not_w28(campaign_id)
    files = _campaign_files(lakehouse, "public_trades", "arcus", campaign_id)
    if not files or not markets:
        return {}
    rows = con.execute(
        """
        SELECT market,
               available_at_ms,
               upper(COALESCE(aggressor_side, '')) AS agg,
               price_f64,
               size_f64
        FROM read_parquet(?, hive_partitioning=true)
        WHERE campaign_id = ?
          AND collector_region = 'tokyo'
          AND NOT COALESCE(is_zero_price_transfer, false)
          AND price_f64 > 0 AND size_f64 > 0
          AND market IN (SELECT UNNEST(?))
        ORDER BY market, available_at_ms, sequence
        """,
        [files, campaign_id, list(markets)],
    ).fetchall()
    out: dict[str, list[tuple[int, str, float, float]]] = defaultdict(list)
    for mk, av_ms, agg, px, sz in rows:
        if agg in ("BUY", "SELL"):
            out[str(mk)].append((int(av_ms), str(agg), float(px), float(sz)))
    return out


def _overlap_bounds(streams: Sequence[QuoteStream]) -> tuple[int, int] | None:
    if any(not s.avail_ms for s in streams):
        return None
    t0 = max(s.avail_ms[0] for s in streams)
    t1 = min(s.avail_ms[-1] for s in streams)
    if t1 - t0 < 2 * HOUR_MS:
        return None
    return t0, min(t1, t0 + TEN_HOURS_MS)


def run_all_lakehouse(
    *,
    lakehouse: Path,
    out_dir: Path,
    experiments: Sequence[str],
) -> dict[str, Any]:
    out_dir.mkdir(parents=True, exist_ok=True)
    con = _connect_readonly()
    rwa_camps = discover_campaigns(lakehouse, "rwa")
    crypto_camps = discover_campaigns(lakehouse, "crypto")
    for c in rwa_camps + crypto_camps:
        assert_not_w28(c["campaign_id"], c["window"])

    report: dict[str, Any] = {
        "schema": "prelive_h2a_exec_order_leadlag_v1",
        "excluded_windows": ["w28"],
        "rwa_windows_discovered": [c["window"] for c in rwa_camps],
        "crypto_windows_discovered": [c["window"] for c in crypto_camps],
    }

    if "A" in experiments:
        exp_a_rows: list[dict[str, Any]] = []
        cfg_wp5 = SlowBandConfig(roundtrip_cost_bps=1.80)
        cfg_arcus_xyz = SlowBandConfig(roundtrip_cost_bps=6.30)
        cfg_arcus_ltr = SlowBandConfig(roundtrip_cost_bps=4.50)

        for camp in rwa_camps:
            cid = camp["campaign_id"]
            win = camp["window"]
            wnum = camp["window_num"]
            sp = split_for_window(wnum, exp_b=False)
            if sp is None:
                continue
            arc_mkts = [RWA_VENUE_MARKETS["arcus"][s] for s in EXP_A_ARCUS_SYMBOLS]
            xyz_mkts = [RWA_VENUE_MARKETS["trade_xyz"][s] for s in EXP_A_ARCUS_SYMBOLS]
            ltr_mkts = [RWA_VENUE_MARKETS["lighter"][s] for s in EXP_A_ARCUS_SYMBOLS]
            ent_mkts = [RWA_VENUE_MARKETS["entropy"][s] for s in EXP_A_WP5_SYMBOLS]

            arc_bbo = _load_bbo_streams_for_venue(con, lakehouse, "arcus", cid, arc_mkts)
            xyz_bbo = _load_bbo_streams_for_venue(con, lakehouse, "trade_xyz", cid, xyz_mkts)
            ltr_bbo = _load_bbo_streams_for_venue(con, lakehouse, "lighter", cid, ltr_mkts)
            ent_bbo = _load_bbo_streams_for_venue(con, lakehouse, "entropy", cid, ent_mkts)

            # Arm A1: WP5 Entropy x Lighter (NVDA, AAPL)
            for sym in EXP_A_WP5_SYMBOLS:
                em, lm = RWA_VENUE_MARKETS["entropy"][sym], RWA_VENUE_MARKETS["lighter"][sym]
                if em in ent_bbo and lm in ltr_bbo:
                    bnds = _overlap_bounds((ent_bbo[em], ltr_bbo[lm]))
                    if bnds is not None:
                        exp_a_rows.append(
                            simulate_slow_band_window(
                                window=win, split=sp, symbol=sym, pair_label="entropy_x_lighter",
                                primary_stream=ent_bbo[em], hedge_stream=ltr_bbo[lm],
                                t0_ms=bnds[0], t1_ms=bnds[1],
                                primary_fee_bps=0.90, hedge_fee_bps=0.0,
                                cfg=cfg_wp5, step_ms=1_000, delay_ms=250,
                            )
                        )
            # Arm A2: Arcus x trade_xyz & Arcus x Lighter (10 RWA symbols)
            for sym in EXP_A_ARCUS_SYMBOLS:
                am = RWA_VENUE_MARKETS["arcus"][sym]
                xm = RWA_VENUE_MARKETS["trade_xyz"][sym]
                lm = RWA_VENUE_MARKETS["lighter"][sym]
                if am in arc_bbo and xm in xyz_bbo:
                    bnds = _overlap_bounds((arc_bbo[am], xyz_bbo[xm]))
                    if bnds is not None:
                        exp_a_rows.append(
                            simulate_slow_band_window(
                                window=win, split=sp, symbol=sym, pair_label="arcus_x_trade_xyz",
                                primary_stream=arc_bbo[am], hedge_stream=xyz_bbo[xm],
                                t0_ms=bnds[0], t1_ms=bnds[1],
                                primary_fee_bps=2.25, hedge_fee_bps=0.90,
                                cfg=cfg_arcus_xyz, step_ms=1_000, delay_ms=250,
                            )
                        )
                if am in arc_bbo and lm in ltr_bbo:
                    bnds = _overlap_bounds((arc_bbo[am], ltr_bbo[lm]))
                    if bnds is not None:
                        exp_a_rows.append(
                            simulate_slow_band_window(
                                window=win, split=sp, symbol=sym, pair_label="arcus_x_lighter",
                                primary_stream=arc_bbo[am], hedge_stream=ltr_bbo[lm],
                                t0_ms=bnds[0], t1_ms=bnds[1],
                                primary_fee_bps=2.25, hedge_fee_bps=0.0,
                                cfg=cfg_arcus_ltr, step_ms=1_000, delay_ms=250,
                            )
                        )
            print(json.dumps({"exp": "A", "window": win, "rows": len(exp_a_rows)}), flush=True)
            gc.collect()
        report["experiment_a"] = aggregate_exp_a(exp_a_rows)

    if "B" in experiments:
        exp_b_rows: list[dict[str, Any]] = []
        delay_pairs = ((10, 10), (10, 310), (310, 10), (310, 310))
        rec_delays = (100, 200)
        exec_modes = ("simultaneous", "sequential_static", "sequential_dynamic_thin", "sequential_bounded")
        gate_modes = ("entry_fee_only", "roundtrip_fee")
        pair_specs = (
            ("entropy_x_lighter", "entropy", "lighter", 0.90, 0.0),
            ("arcus_x_lighter", "arcus", "lighter", 2.25, 0.0),
            ("arcus_x_trade_xyz", "arcus", "trade_xyz", 2.25, 0.90),
        )
        for camp in rwa_camps:
            cid = camp["campaign_id"]
            win = camp["window"]
            wnum = camp["window_num"]
            sp = split_for_window(wnum, exp_b=True)
            if sp is None:
                continue
            ent_bbo = _load_bbo_streams_for_venue(con, lakehouse, "entropy", cid, [RWA_VENUE_MARKETS["entropy"][s] for s in EXP_B_SYMBOLS])
            arc_bbo = _load_bbo_streams_for_venue(con, lakehouse, "arcus", cid, [RWA_VENUE_MARKETS["arcus"][s] for s in EXP_B_SYMBOLS])
            ltr_bbo = _load_bbo_streams_for_venue(con, lakehouse, "lighter", cid, [RWA_VENUE_MARKETS["lighter"][s] for s in EXP_B_SYMBOLS])
            xyz_bbo = _load_bbo_streams_for_venue(con, lakehouse, "trade_xyz", cid, [RWA_VENUE_MARKETS["trade_xyz"][s] for s in EXP_B_SYMBOLS])
            bbo_by_venue = {"entropy": ent_bbo, "arcus": arc_bbo, "lighter": ltr_bbo, "trade_xyz": xyz_bbo}

            for pair_label, v_prim, v_hedge, f_prim, f_hedge in pair_specs:
                for sym in EXP_B_SYMBOLS:
                    pm = RWA_VENUE_MARKETS[v_prim][sym]
                    hm = RWA_VENUE_MARKETS[v_hedge][sym]
                    ps = bbo_by_venue[v_prim].get(pm)
                    hs = bbo_by_venue[v_hedge].get(hm)
                    if ps is None or hs is None:
                        continue
                    bnds = _overlap_bounds((ps, hs))
                    if bnds is None:
                        continue
                    precomp = ExecPairPrecomputed.build(ps, hs, bnds[0], bnds[1], step_ms=DEFAULT_STEP_MS)
                    for gmode in gate_modes:
                        for d_prim, d_hedge in delay_pairs:
                            for rec_ms in rec_delays:
                                for emode in exec_modes:
                                    exp_b_rows.append(
                                        simulate_exec_order_window(
                                            window=win, split=sp, symbol=sym, pair_label=pair_label,
                                            primary_venue=v_prim, hedge_venue=v_hedge,
                                            primary_stream=ps, hedge_stream=hs,
                                            t0_ms=bnds[0], t1_ms=bnds[1],
                                            primary_fee_bps=f_prim, hedge_fee_bps=f_hedge,
                                            primary_delay_ms=d_prim, hedge_delay_ms=d_hedge,
                                            recovery_ms=rec_ms, exec_mode=emode, gate_mode=gmode,
                                            precomputed=precomp,
                                        )
                                    )
            print(json.dumps({"exp": "B", "window": win, "rows": len(exp_b_rows)}), flush=True)
            gc.collect()
        report["experiment_b"] = aggregate_exp_b(exp_b_rows)

    if "C" in experiments:
        exp_c_records: list[dict[str, Any]] = []
        rwa_syms = sorted(RWA_VENUE_MARKETS["arcus"])
        for camp in rwa_camps:
            cid, win, wnum = camp["campaign_id"], camp["window"], camp["window_num"]
            sp = split_for_window(wnum, exp_b=False)
            if sp is None:
                continue
            arc_mkts = [RWA_VENUE_MARKETS["arcus"][s] for s in rwa_syms]
            arc_bbo = _load_bbo_streams_for_venue(con, lakehouse, "arcus", cid, arc_mkts)
            arc_tr = _load_arcus_trades_for_campaign(con, lakehouse, cid, arc_mkts)
            xyz_bbo = _load_bbo_streams_for_venue(con, lakehouse, "trade_xyz", cid, list(RWA_VENUE_MARKETS["trade_xyz"].values()))
            ltr_bbo = _load_bbo_streams_for_venue(con, lakehouse, "lighter", cid, list(RWA_VENUE_MARKETS["lighter"].values()))
            ent_bbo = _load_bbo_streams_for_venue(con, lakehouse, "entropy", cid, list(RWA_VENUE_MARKETS["entropy"].values()))
            for sym in rwa_syms:
                am = RWA_VENUE_MARKETS["arcus"][sym]
                if am not in arc_bbo or am not in arc_tr:
                    continue
                leaders: dict[str, QuoteStream] = {}
                if sym in RWA_VENUE_MARKETS["trade_xyz"] and RWA_VENUE_MARKETS["trade_xyz"][sym] in xyz_bbo:
                    leaders["trade_xyz"] = xyz_bbo[RWA_VENUE_MARKETS["trade_xyz"][sym]]
                if sym in RWA_VENUE_MARKETS["lighter"] and RWA_VENUE_MARKETS["lighter"][sym] in ltr_bbo:
                    leaders["lighter"] = ltr_bbo[RWA_VENUE_MARKETS["lighter"][sym]]
                if sym in RWA_VENUE_MARKETS["entropy"] and RWA_VENUE_MARKETS["entropy"][sym] in ent_bbo:
                    leaders["entropy_hl"] = ent_bbo[RWA_VENUE_MARKETS["entropy"][sym]]
                if not leaders or not arc_bbo[am].avail_ms:
                    continue
                t1_ms = arc_bbo[am].avail_ms[-1]
                exp_c_records.extend(
                    evaluate_lead_lag_passive_defense_symbol(
                        window=win, split=sp, dataset="rwa", symbol=sym,
                        arcus_stream=arc_bbo[am], arcus_trades=arc_tr[am],
                        leader_streams=leaders, t1_ms=t1_ms,
                    )
                )
            print(json.dumps({"exp": "C_rwa", "window": win, "records": len(exp_c_records)}), flush=True)
            gc.collect()

        crypto_syms = ("BTC", "ETH", "SOL")
        for camp in crypto_camps:
            cid, win, wnum = camp["campaign_id"], camp["window"], camp["window_num"]
            sp = split_for_window(wnum, exp_b=False)
            if sp is None:
                continue
            arc_mkts = [CRYPTO_VENUE_MARKETS["arcus"][s] for s in crypto_syms]
            arc_bbo = _load_bbo_streams_for_venue(con, lakehouse, "arcus", cid, arc_mkts)
            arc_tr = _load_arcus_trades_for_campaign(con, lakehouse, cid, arc_mkts)
            hl_bbo = _load_bbo_streams_for_venue(con, lakehouse, "hyperliquid", cid, list(CRYPTO_VENUE_MARKETS["hyperliquid"].values()))
            ltr_bbo = _load_bbo_streams_for_venue(con, lakehouse, "lighter", cid, list(CRYPTO_VENUE_MARKETS["lighter"].values()))
            for sym in crypto_syms:
                am = CRYPTO_VENUE_MARKETS["arcus"][sym]
                if am not in arc_bbo or am not in arc_tr:
                    continue
                leaders = {}
                hm = CRYPTO_VENUE_MARKETS["hyperliquid"][sym]
                lm = CRYPTO_VENUE_MARKETS["lighter"][sym]
                if hm in hl_bbo:
                    leaders["hyperliquid"] = hl_bbo[hm]
                if lm in ltr_bbo:
                    leaders["lighter"] = ltr_bbo[lm]
                if not leaders or not arc_bbo[am].avail_ms:
                    continue
                t1_ms = arc_bbo[am].avail_ms[-1]
                exp_c_records.extend(
                    evaluate_lead_lag_passive_defense_symbol(
                        window=win, split=sp, dataset="crypto", symbol=sym,
                        arcus_stream=arc_bbo[am], arcus_trades=arc_tr[am],
                        leader_streams=leaders, t1_ms=t1_ms,
                    )
                )
            print(json.dumps({"exp": "C_crypto", "window": win, "records": len(exp_c_records)}), flush=True)
            gc.collect()
        report["experiment_c"] = summarize_exp_c(exp_c_records)

    json_path = out_dir / "prelive_strategy_validation_report.json"
    json_path.write_text(json.dumps(report, indent=2, sort_keys=True) + "\n", encoding="utf-8")
    md_path = out_dir / "PRELIVE_STRATEGY_VALIDATION_REPORT.md"
    md_path.write_text(render_markdown_summary(report), encoding="utf-8")
    return report


def render_markdown_summary(report: dict[str, Any]) -> str:
    """Render concise decision-grade Markdown summary strictly separating selection_dev and prospective_oos."""
    lines = [
        "# Pre-Live Strategy Validation Report (Ex-W28)",
        "",
        f"- Excluded windows: `{report.get('excluded_windows', ['w28'])}`",
        f"- RWA windows: `{len(report.get('rwa_windows_discovered', []))}` | Crypto windows: `{len(report.get('crypto_windows_discovered', []))}`",
        "",
    ]
    if "experiment_a" in report:
        lines.append("## Experiment A: H2-A Track 2 Slow-Band Session Attribution")
        lines.append("")
        lines.append("| Split | Pair | Windows | Trades | Net USD | US_RTH Net | Non-RTH Net | RTH $/h | Non-RTH $/h | RTH Share |")
        lines.append("| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |")
        for s in report["experiment_a"]["summaries"]:
            rv = s["rth_vs_non_rth"]
            sh = f"{rv['rth_share_of_net_pct']:.1f}%" if rv["rth_share_of_net_pct"] is not None else "n/a"
            lines.append(
                f"| `{s['split']}` | `{s['pair']}` | {s['n_windows']} | {s['total_roundtrips']} | "
                f"${s['total_net_usd']:.2f} | ${rv['us_rth_net_usd']:.2f} | ${rv['non_rth_net_usd']:.2f} | "
                f"${rv['us_rth_usd_per_hour']:.3f} | ${rv['non_rth_usd_per_hour']:.3f} | {sh} |"
            )
        lines.append("")

    if "experiment_b" in report:
        lines.append("## Experiment B: Track 2 Sequential-Leg vs Simultaneous IOC Execution")
        lines.append("")
        lines.append("| Split | Pair | Gate | Mode | Delays | Rec ms | Sub | Orphans | Orphan Rate | Paired Net | Orphan Net | Total Net Cash |")
        lines.append("| --- | --- | --- | --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |")
        for s in report["experiment_b"]["summaries"]:
            lines.append(
                f"| `{s['split']}` | `{s['pair']}` | `{s['gate_mode']}` | `{s['exec_mode']}` | "
                f"`{s['primary_delay_ms']}/{s['hedge_delay_ms']}` | {s['recovery_ms']} | {s['submitted']} | "
                f"{s['single_leg_orphan']} | {s['orphan_rate']*100:.2f}% | ${s['paired_net_usd']:.2f} | "
                f"${s['orphan_net_usd']:.2f} | ${s['total_net_cash_usd']:.2f} |"
            )
        lines.append("")

    if "experiment_c" in report:
        lines.append("## Experiment C: Track 1 Lead-Lag Passive-Defense Falsification (v9 §9.4)")
        lines.append("")
        lines.append("| Split | Dataset | Scope | Lookback | Thresh | N_all | Moved % | Δ(Quiet-All) 5s | Δ(Quiet-All) 30s | Wk Pos 5s | Wk Pos 30s | Verdict |")
        lines.append("| --- | --- | --- | --- | ---: | ---: | ---: | ---: | ---: | --- | --- | --- |")
        for s in report["experiment_c"]["summaries"]:
            lines.append(
                f"| `{s['split']}` | `{s['dataset']}` | `{s['fill_scope']}` | `{s['lookback_mode']}` | "
                f"{s['move_threshold_bps']:.1f}bp | {s['n_all']} | {s['moved_share_pct']:.1f}% | "
                f"{s['delta_quiet_vs_all_5s_bps']:+.3f}bp | {s['delta_quiet_vs_all_30s_bps']:+.3f}bp | "
                f"{s['week_pos_5s']} | {s['week_pos_30s']} | `{s['verdict']}` |"
            )
        lines.append("")
    return "\n".join(lines)


def main(argv: Sequence[str] | None = None) -> int:
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("--lakehouse", type=Path, default=Path.home() / "aleph-tx-lakehouse")
    ap.add_argument("--out-dir", type=Path, required=True)
    ap.add_argument("--experiments", nargs="+", choices=["A", "B", "C"], default=["A", "B", "C"])
    args = ap.parse_args(argv)
    run_all_lakehouse(lakehouse=args.lakehouse, out_dir=args.out_dir, experiments=args.experiments)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
