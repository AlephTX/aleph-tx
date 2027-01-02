"""Ingest strategy telemetry JSONL into SQLite and answer dashboard queries.

The strategy writes one append-only `<session_id>.jsonl` per session (see
src/telemetry_sink.rs). Ingest tracks a byte offset per file, consumes only
complete lines, and keys every row by (session_id, offset), so re-reading a
file is idempotent. Fills are additionally unique by exchange trade ID.

Trade PnL uses the average-cost method, updated incrementally per fill.
Fees are positive costs; negative fees are maker rebates. Hedge-venue IOC
fills (`hedge_fill` lines) are tracked as a separate leg with their own
average cost; funding payments are not included.

The summary labels each PnL component (see `valuation`): Lighter fill prices
and sizes are venue-reported. Each Lighter fee is estimated from the rate its
trade declared for the account's role; a fill whose `fee_source` is missing,
invalid, role_unknown or absent (older writers) leaves the fee total unknown,
even when its number is 0. Hedge prices are reported (`fill`), a worst-case
IOC bound (`limit`) or of unknown origin (legacy), and hedge fees are always
estimated from the configured rate. Open positions are marked to the latest
strategy mid; without one the unrealized part and every total that depends
on it is null, never zero. Figures cover this session's trades, not account
equity.
"""

import argparse
import json
import logging
import math
import os
import sqlite3
import threading
import time
from decimal import Context, Decimal, InvalidOperation, localcontext
from functools import wraps
from pathlib import Path
from typing import Any, overload
from urllib.parse import quote

if __package__:
    from .quote_consumption import PAIR_ROUTE, PAIR_UNIT, record_consumption
else:
    from quote_consumption import PAIR_ROUTE, PAIR_UNIT, record_consumption

EPS = 1e-12
MAX_RECORD_BYTES = 16 * 1024 * 1024  # Includes the terminating newline.
ARCUS_XYZ_EXCHANGES = ("arcus_xyz_basis", "arcus_xyz_portfolio")
PAIR_EXCHANGES = ("pair_basis", PAIR_ROUTE)
BASIS_ACTIVITY_EXCHANGES = ("arcus_xyz_portfolio", *PAIR_EXCHANGES)
SNAPSHOT_ONLY_BASIS_EXCHANGES = (*ARCUS_XYZ_EXCHANGES, *PAIR_EXCHANGES)
SHADOW_EXCHANGES = ("lighter_shadow", "lighter_robinhood_shadow")
SHADOW_SQL = f"lower(trim(coalesce(exchange,''))) IN {SHADOW_EXCHANGES}"
SHADOW_OBSERVATIONS = frozenset({
    "session_id", "ts_ms", "mid", "mark_source", "mark_sampled_ms", "mark_feed_ms", "spread_bps",
    "orders_placed", "orders_rejected", "active_orders", "defense_regime", "dropped",
})
# Legacy inventory headers predate the network field. Never attach an
# explicitly testnet or simulated session to a production systemd unit.
NETWORK_SQL = "lower(trim(coalesce(network,'mainnet')))"
LIVE_SESSION_SQL = f"NOT ({SHADOW_SQL}) AND {NETWORK_SQL}='mainnet'"
# The inventory tracker counts fills. Other writers reuse this field for actions.
INVENTORY_GAP_SQL = """
    s.exchange IN ('lighter','lighter_robinhood') AND s.fills <
    (SELECT fill_count FROM snapshots WHERE session_id=s.session_id ORDER BY ts_ms DESC LIMIT 1)
"""
UNIT_EXCHANGE_FILTERS = {
    "aleph-tx-live": (
        "(exchange IS NULL OR exchange IN ('lighter', 'lighter_robinhood'))"
        " AND (systemd_unit IS NULL OR systemd_unit IN ('aleph-tx-live', 'aleph-tx-live.service'))"
    ),
    "aleph-tx-arcus-xyz": "exchange IN ('arcus_xyz_basis', 'arcus_xyz_portfolio')",
    "aleph-tx-pair-basis": "exchange = 'pair_basis_portfolio'",
    "aleph-tx-entropy-lighter": "exchange = 'entropy_lighter_basis' AND systemd_unit = 'aleph-tx-entropy-lighter'",
    "aleph-tx-arcus-rh": "exchange = 'arcus_rh_turnover' AND systemd_unit = 'aleph-tx-arcus-rh'",
    "aleph-tx-arcus-core-mu": "exchange = 'arcus_lighter_basis' AND systemd_unit = 'aleph-tx-arcus-core-mu'",
    "aleph-tx-xyz-lighter": "exchange = 'trade_xyz_lighter_basis' AND systemd_unit = 'aleph-tx-xyz-lighter'",
    "aleph-tx-lighter-queue-mm": "exchange = 'lighter_queue_mm' AND systemd_unit = 'aleph-tx-lighter-queue-mm'",
}
SEQUENTIAL_PRIMARY = {"arcus_lighter_basis": "arcus", "trade_xyz_lighter_basis": "trade_xyz",
                      "entropy_lighter_basis": "entropy"}
BASIS_FILL_SOURCES = {
    ("arcus_lighter_basis", "primary"): ("arcus", "arcus_order_fills"),
    ("arcus_lighter_basis", "hedge"): ("lighter", "lighter_ws_fills"),
    ("entropy_lighter_basis", "primary"): ("entropy", "hl_user_fills"),
    ("entropy_lighter_basis", "hedge"): ("lighter", "lighter_ws_fills"),
    ("trade_xyz_lighter_basis", "primary"): ("trade_xyz", "hl_user_fills"),
    ("trade_xyz_lighter_basis", "hedge"): ("lighter", "lighter_ws_fills"),
}
BASIS_REPORTED_FEE_SOURCES = {"arcus_order_fills"}
BASIS_EQUITY_FRESH_MS = 120_000
# A replacement of a known singleton systemd runner sets an upper bound on the old
# session. An interactive session, silence, or another service on the same account cannot.
BASIS_SUCCESSOR_BEFORE = """
    SELECT 1 FROM sessions AS successor
    WHERE (s.exchange, s.systemd_unit) IN (
        ('arcus_lighter_basis', 'aleph-tx-arcus-core-mu'),
        ('entropy_lighter_basis', 'aleph-tx-entropy-lighter'),
        ('trade_xyz_lighter_basis', 'aleph-tx-xyz-lighter'))
      AND successor.exchange=s.exchange AND successor.systemd_unit=s.systemd_unit
      AND lower(trim(coalesce(successor.network,'mainnet')))=lower(trim(coalesce(s.network,'mainnet')))
      AND successor.session_id NOT IN held_history
      AND successor.started_ms>max(s.last_ms, coalesce(s.basis_last_fill_report_ms, 0))
      AND successor.started_ms<=?
      AND NOT EXISTS (
          SELECT 1 FROM sessions AS earlier
          WHERE earlier.exchange=s.exchange AND earlier.systemd_unit=s.systemd_unit
            AND lower(trim(coalesce(earlier.network,'mainnet')))=lower(trim(coalesce(s.network,'mainnet')))
            AND earlier.started_ms>s.started_ms
            AND earlier.started_ms<=max(s.last_ms, coalesce(s.basis_last_fill_report_ms, 0))
      )
"""
BASIS_SNAPSHOT_FIELDS = (("observed_ms", "INTEGER"), ("hedge_exchange_position", "REAL"),
                         ("primary_equity", "REAL"), ("hedge_equity", "REAL"))
SCHEMA = """
PRAGMA journal_mode=WAL;
CREATE TABLE IF NOT EXISTS ingest_offsets (
  file TEXT PRIMARY KEY, inode INTEGER NOT NULL, offset INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS ingest_records (
  session_id TEXT NOT NULL, offset INTEGER NOT NULL,
  PRIMARY KEY (session_id, offset)) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS quote_consumption (session_id TEXT PRIMARY KEY, manifest TEXT);
CREATE TABLE IF NOT EXISTS sessions (
  session_id TEXT PRIMARY KEY, network TEXT, exchange TEXT, symbol TEXT,
  market_id INTEGER, account INTEGER, hedge_account TEXT,
  started_ms INTEGER, last_ms INTEGER, stopped_ms INTEGER,
  position REAL NOT NULL DEFAULT 0, avg_cost REAL NOT NULL DEFAULT 0,
  realized REAL NOT NULL DEFAULT 0, fees REAL NOT NULL DEFAULT 0,
  volume REAL NOT NULL DEFAULT 0, fills INTEGER NOT NULL DEFAULT 0,
  buy_volume REAL NOT NULL DEFAULT 0, sell_volume REAL NOT NULL DEFAULT 0,
  stream_lost INTEGER NOT NULL DEFAULT 0, rejected INTEGER NOT NULL DEFAULT 0);
CREATE TABLE IF NOT EXISTS fills (
  session_id TEXT NOT NULL, offset INTEGER NOT NULL, ts_ms INTEGER NOT NULL,
  exchange_ts_ns INTEGER, client_order_id INTEGER, side TEXT NOT NULL,
  price REAL NOT NULL, size REAL NOT NULL, notional REAL NOT NULL,
  fee REAL NOT NULL, trade_id INTEGER NOT NULL, realized_delta REAL NOT NULL,
  position_after REAL NOT NULL, avg_cost_after REAL NOT NULL,
  net_pnl_after REAL NOT NULL, fee_source TEXT, PRIMARY KEY (session_id, offset));
CREATE UNIQUE INDEX IF NOT EXISTS fills_trade ON fills (session_id, trade_id) WHERE trade_id > 0;
CREATE INDEX IF NOT EXISTS fills_ts ON fills (ts_ms);
CREATE TABLE IF NOT EXISTS orders (
  session_id TEXT NOT NULL, client_order_id INTEGER NOT NULL, order_index INTEGER,
  side TEXT, price REAL, size REAL, status TEXT NOT NULL,
  filled REAL NOT NULL DEFAULT 0, fill_notional REAL NOT NULL DEFAULT 0,
  fee REAL NOT NULL DEFAULT 0, created_ms INTEGER, updated_ms INTEGER,
  PRIMARY KEY (session_id, client_order_id));
CREATE INDEX IF NOT EXISTS orders_updated ON orders (session_id, updated_ms);
CREATE TABLE IF NOT EXISTS hedge_fills (
  session_id TEXT NOT NULL, offset INTEGER NOT NULL, ts_ms INTEGER NOT NULL,
  venue TEXT NOT NULL, client_order_id TEXT NOT NULL, side TEXT NOT NULL,
  price REAL NOT NULL, price_source TEXT, size REAL NOT NULL, notional REAL NOT NULL,
  fee REAL NOT NULL, realized_delta REAL NOT NULL, position_after REAL NOT NULL,
  fee_source TEXT, PRIMARY KEY (session_id, offset));
CREATE UNIQUE INDEX IF NOT EXISTS hedge_fills_cloid ON hedge_fills (session_id, client_order_id);
CREATE INDEX IF NOT EXISTS hedge_fills_ts ON hedge_fills (ts_ms);
CREATE TABLE IF NOT EXISTS basis_fills (
  session_id TEXT NOT NULL, offset INTEGER NOT NULL, ts_ms INTEGER NOT NULL, exchange_ts_ms INTEGER,
  network TEXT NOT NULL, leg TEXT NOT NULL, venue TEXT NOT NULL, account_id TEXT NOT NULL, market_id TEXT NOT NULL,
  order_id TEXT NOT NULL, trade_id TEXT NOT NULL, client_order_id TEXT, evidence_source TEXT NOT NULL,
  side TEXT NOT NULL, price TEXT NOT NULL, size TEXT NOT NULL, notional TEXT NOT NULL, quote_asset TEXT,
  fee_amount TEXT, fee_asset TEXT, fee_usd TEXT, fee_source TEXT NOT NULL,
  PRIMARY KEY (session_id, offset), UNIQUE (session_id, leg, venue, account_id, market_id, order_id, trade_id));
CREATE INDEX IF NOT EXISTS basis_lighter_trade ON basis_fills (network,account_id,market_id,trade_id,session_id)
  WHERE venue='lighter' AND leg='hedge';
CREATE TABLE IF NOT EXISTS basis_fill_history (session_id TEXT PRIMARY KEY, cursor INTEGER NOT NULL,
  end_offset INTEGER);
CREATE TABLE IF NOT EXISTS pair_basis_cycles (
  session_id TEXT NOT NULL, offset INTEGER NOT NULL, ts_ms INTEGER NOT NULL,
  pair_id TEXT NOT NULL, direction TEXT NOT NULL, kind TEXT,
  qty REAL NOT NULL, second_filled REAL, orphan_unwound REAL NOT NULL DEFAULT 0,
  residual REAL, first_avg_px REAL, second_avg_px REAL,
  realized_edge_bps REAL, net_edge_bps REAL,
  est_trade_cash_usd REAL, est_fee_usd REAL, est_net_cash_usd REAL,
  gross_notional_usd REAL, cash_fx_basis TEXT, exec_ms INTEGER,
  PRIMARY KEY (session_id, offset));
CREATE INDEX IF NOT EXISTS pair_basis_cycles_ts ON pair_basis_cycles (ts_ms);
CREATE INDEX IF NOT EXISTS pair_basis_cycles_session_ts ON pair_basis_cycles (session_id, ts_ms);
CREATE TABLE IF NOT EXISTS snapshots (
  session_id TEXT NOT NULL, ts_ms INTEGER NOT NULL, equity REAL,
  session_start_equity REAL, available_balance REAL, margin_usage REAL,
  exchange_position REAL, quote_position REAL, confirmed_position REAL,
  pending_exposure REAL, worst_case_long REAL, worst_case_short REAL,
  mid REAL, spread_bps REAL, adverse_selection REAL, trade_cash_flow REAL,
  total_fees REAL, fill_count INTEGER, orders_placed INTEGER,
  orders_rejected INTEGER, active_orders INTEGER, dropped INTEGER,
  PRIMARY KEY (session_id, ts_ms));
"""
SNAPSHOT_FIELDS = ("equity", "session_start_equity", "available_balance", "margin_usage",
                   "exchange_position", "quote_position", "confirmed_position",
                   "pending_exposure", "worst_case_long", "worst_case_short", "mid",
                   "spread_bps", "adverse_selection", "trade_cash_flow", "total_fees",
                   "fill_count", "orders_placed", "orders_rejected", "active_orders", "dropped")


# Snapshot columns added after the first release, ingested when present.
SNAPSHOT_MIGRATIONS = (("markout_marked", "INTEGER"), ("markout_expired", "INTEGER"),
                       ("markout_overwritten", "INTEGER"), ("markout_missed", "INTEGER"),
                       ("markout_last_delay_ms", "REAL"), ("markout_ewma_bps", "REAL"))
# Price evidence behind `mid`; NULL on legacy rows (time and source unknown).
MARK_MIGRATIONS = (("mark_source", "TEXT"), ("mark_sampled_ms", "INTEGER"),
                   ("mark_feed_ms", "INTEGER"))
# Legacy snapshots have no evidence of the persisted daily loss budget.
DAILY_LOSS_MIGRATIONS = (("daily_loss_day_start_ms", "INTEGER"),
                         ("daily_loss_start_equity", "REAL"), ("daily_loss_limit_pct", "REAL"))
GUARD_MIGRATIONS = (("volume_quota_remaining", "INTEGER"), ("defense_regime", "TEXT"))
# Optional account-level equity attribution flows; NULL when absent (never fabricated as 0.0).
ATTRIBUTION_MIGRATIONS = (("funding_usd", "REAL"), ("transfer_usd", "REAL"))
# Additive M51 pair_basis_portfolio snapshot columns; NULL on legacy rows and omitted from legacy payloads.
M51_SNAPSHOT_MIGRATIONS = (
    ("halt_state", "TEXT"),
    ("unhedged_residual_usd", "REAL"),
    ("worst_residual_pair_id", "TEXT"),
    ("residual_progress_resets", "INTEGER"),
    ("arrival_rtt_ms", "REAL"),
    ("step_size_drift_count", "INTEGER"),
    ("step_size_drift_warning", "TEXT"),
)
HALT_STATES = ("running", "risk_flatten_allowed", "uncertain_fail_closed")
ORPHAN_UNWIND_RECENT_WINDOW_MS = 300_000
DEFENSE_REGIMES = (
    "normal",
    "caution",
    "side_defense_buy",
    "side_defense_sell",
    "side_defense_both",
    "reduce_only",
    "halt",
)
MARK_SOURCES = (
    "external_median",
    "lighter_book",
    "lighter_depth",
    "lighter_touch_micro",
    "local_book",
    "local_depth",
    "local_touch_micro",
)
# Rust reports these queue counters once, on a sequential basis stop. An
# upgraded checkpoint with no recorded counters has no evidence of zero gaps.
LIGHTER_GAP_FIELDS = ("pending_orders", "expired_orders", "queue_overflow_attempts", "conflicting_orders")
# Columns added after the first release; created on demand for old databases.
SESSION_MIGRATIONS = (("hedge_position", "REAL NOT NULL DEFAULT 0"),
                      ("hedge_avg_cost", "REAL NOT NULL DEFAULT 0"),
                      ("hedge_realized", "REAL NOT NULL DEFAULT 0"),
                      ("hedge_fees", "REAL NOT NULL DEFAULT 0"),
                      ("hedge_volume", "REAL NOT NULL DEFAULT 0"),
                      ("hedge_fills", "INTEGER NOT NULL DEFAULT 0"), ("systemd_unit", "TEXT"),
                      ("primary_account_id", "TEXT"), ("primary_market_id", "TEXT"), ("hedge_market_id", "TEXT"),
                      ("basis_last_fill_report_ms", "INTEGER"),
                      ("snapshot_scope", "TEXT"),
                      *((f"lighter_{key}", "INTEGER") for key in LIGHTER_GAP_FIELDS))
# Hedge fill columns added later; legacy rows keep NULL (= unknown source).
HEDGE_FILL_MIGRATIONS = (("fee_source", "TEXT"),)
HEDGE_PRICE_SOURCES = ("fill", "limit")
HEDGE_FEE_SOURCES = ("configured_rate",)
# Lighter fill fee provenance as the feeder labels it (FeeSource in
# src/types/events.rs). Legacy rows, absent labels (older writers) and the
# writer's "unknown" (older feeders) are all NULL.
FILL_MIGRATIONS = (("fee_source", "TEXT"),)
LIGHTER_FEE_SOURCES = ("rate_derived", "explicit_zero", "missing", "invalid", "role_unknown")
# A fee from these is the declared rate times price and size; any other
# source leaves the fee unknown, even when its number is 0.
LIGHTER_RATED = ("rate_derived", "explicit_zero")
# Worst component quality wins: missing > unknown > estimated > exact kinds.
QUALITY_RANK = {"none": 0, "flat": 0, "reported": 0, "estimated": 1, "unknown": 2, "missing": 3}


@overload
def finite(value: Any, default: float = 0.0) -> float: ...


@overload
def finite(value: Any, default: None) -> float | None: ...


def finite(value: Any, default: float | None = 0.0) -> float | None:
    try:
        value = float(value)
    except (TypeError, ValueError, OverflowError):
        return default
    return value if math.isfinite(value) else default


def _opt_finite(value: Any) -> float | None:
    if isinstance(value, bool) or value is None:
        return None
    parsed = finite(value, None)
    if parsed is None:
        return None
    return 0.0 if parsed == 0.0 else parsed


def _opt_nonneg_int(value: Any) -> int | None:
    if isinstance(value, bool) or value is None:
        return None
    parsed = integer(value, None)
    return parsed if parsed is not None and parsed >= 0 else None


def basis_activity(exchange, snapshot):
    """Decode the Rust basis writers without changing the alert snapshot.

    These routes report absolute residuals. Only Pair Basis
    repurposes the generic order counters and pending exposure.
    """
    if not snapshot:
        return None
    metrics: dict[str, Any] = {"abs_net_imbalance": snapshot["confirmed_position"]}
    if exchange == PAIR_ROUTE:
        metrics["open_slots"] = snapshot["active_orders"]
    if exchange in PAIR_EXCHANGES:
        metrics.update(
            open_notional_usd=snapshot["pending_exposure"],
            signals=snapshot["orders_placed"],
            executions=snapshot["fill_count"],
            orphan_unwinds=snapshot["orders_rejected"],
            estimated_fees_usd=snapshot["total_fees"],
        )
        for name, _ in M51_SNAPSHOT_MIGRATIONS:
            val = snapshot.get(name)
            if val is not None:
                metrics[name] = val
    return metrics


def compute_equity_attribution(
    session: dict[str, Any],
    snapshot: dict[str, Any] | None,
) -> dict[str, Any] | None:
    """Break down session equity change into trading PnL, fees, funding, transfers, and drift."""
    if not isinstance(session, dict):
        return None
    equity_change = _opt_finite(session.get("equity_change"))
    if equity_change is None:
        return None

    # Inventory snapshots report only the Lighter account, including in hedged
    # mode. Basis writers lack a full primary ledger and leave these fields null.
    realized_pnl = _opt_finite(session.get("realized"))
    unrealized_pnl = _opt_finite(session.get("unrealized"))
    raw_fees = _opt_finite(session.get("fees"))
    fees_usd = None if raw_fees is None else (0.0 if raw_fees == 0.0 else -raw_fees)

    funding_usd = _opt_finite(snapshot.get("funding_usd")) if isinstance(snapshot, dict) else None
    transfers_usd: float | None = None
    if isinstance(snapshot, dict):
        raw_transfer = snapshot.get("transfer_usd")
        if raw_transfer is None:
            raw_transfer = snapshot.get("transfers_usd")
        transfers_usd = _opt_finite(raw_transfer)

    explained_pnl = _opt_finite(session.get("total_pnl"))
    if explained_pnl is None:
        unexplained_drift: float | None = None
        drift_flag = "incomplete"
    else:
        drift = round(
            equity_change - explained_pnl - (funding_usd or 0.0) - (transfers_usd or 0.0),
            6,
        )
        unexplained_drift = 0.0 if drift == 0.0 else drift
        threshold = max(1.0, 0.02 * abs(equity_change))
        drift_flag = "transfer_or_funding_drift" if abs(unexplained_drift) > threshold else "ok"

    return {
        "equity_change_usd": equity_change,
        "realized_pnl_usd": realized_pnl,
        "unrealized_pnl_usd": unrealized_pnl,
        "fees_usd": fees_usd,
        "funding_usd": funding_usd,
        "transfers_usd": transfers_usd,
        "explained_pnl_usd": explained_pnl,
        "unexplained_drift_usd": unexplained_drift,
        "drift_flag": drift_flag,
    }


def positive_int(value):
    """Epoch-ms evidence time, or None when absent or not a positive integer."""
    if isinstance(value, bool) or not isinstance(value, int) or value <= 0:
        return None
    return value


def _lighter_fill_gaps(value):
    """Only publish a complete set of counts that SQLite and JS can both represent exactly."""
    if not isinstance(value, dict):
        return None
    counts = {key: value.get(key) for key in LIGHTER_GAP_FIELDS}
    if any(type(count) is not int or not 0 <= count < 2**53 for count in counts.values()):
        return None
    return counts


def _is_shadow(session):
    return str(session.get("exchange")).strip().lower() in SHADOW_EXCHANGES


def is_mainnet_session(session):
    """Match LIVE_SESSION_SQL, including the pre-network inventory headers."""
    network = session.get("network")
    return (network is None or str(network).strip().lower() == "mainnet") and not _is_shadow(session)


def _trade_scope(session_id):
    """Explicit Testnet trades are inspectable. Shadow events are never venue trades."""
    if session_id is None:
        return "session_id IN default_session_ids", ()
    return ("session_id IN (SELECT session_id FROM sessions WHERE session_id=?"
            f" AND session_id NOT IN held_history AND NOT ({SHADOW_SQL}))", (session_id,))


HL_BASIS_EXCHANGES = frozenset({"entropy_lighter_basis", "trade_xyz_lighter_basis"})


def basis_id(value):
    """Arcus account and market indices use canonical decimal text."""
    return value if isinstance(value, str) and value.isascii() and value.isdigit() \
        and len(value) <= 40 and (value == "0" or not value.startswith("0")) else None


def basis_account_id(exchange, value):
    """HL routes use canonical 42-char lowercase hex addresses; Arcus uses canonical decimal text."""
    if exchange in HL_BASIS_EXCHANGES:
        if isinstance(value, str) and len(value) == 42 and value.startswith("0x"):
            body = value[2:]
            if all(c in "0123456789abcdef" for c in body):
                return value
        return None
    return basis_id(value)


def venue_id(value):
    """Order, trade and client IDs are opaque strings, including their leading zeros."""
    return value if isinstance(value, str) and value and value.strip() == value and value.isprintable() else None


def basis_decimal(value):
    """The native writer sends rust_decimal values as strings (96-bit coefficient, at most 28 places)."""
    if isinstance(value, bool) or not isinstance(value, (str, int)):
        return None
    try:
        number = Decimal(value)
    except InvalidOperation:
        return None
    parts = number.as_tuple()
    if not isinstance(parts.exponent, int) or parts.exponent < -28 or number.adjusted() > 28 or len(parts.digits) > 29:
        return None
    return number


def decimal_text(value):
    if value is None:
        return None
    if value == 0:
        return "0"
    text = format(value, "f")
    return text.rstrip("0").rstrip(".") if "." in text else text


class DecimalSum:
    """Sum native notionals (at most 58 integer and 56 fractional places) across up to 2**63 rows."""
    def __init__(self):
        self.total = None
        self.context = Context(prec=140)

    def step(self, value):
        if value is not None:
            number = Decimal(value)
            self.total = number if self.total is None else self.context.add(self.total, number)

    def finalize(self) -> Any:
        return decimal_text(self.total)


@overload
def integer(value: Any, default: int = 0) -> int: ...


@overload
def integer(value: Any, default: None) -> int | None: ...


def integer(value: Any, default: int | None = 0) -> int | None:
    """Keep signed 64-bit IDs exact; a float round trip aliases adjacent IDs."""
    try:
        if isinstance(value, float) and not value.is_integer():
            return default
        parsed = int(value)
    except (TypeError, ValueError, OverflowError):
        return default
    return parsed if -(2**63) <= parsed < 2**63 else default


def apply_fill(position, avg_cost, sign, price, qty):
    """Average-cost update. Returns (position, avg_cost, realized_delta)."""
    realized = 0.0
    if abs(position) < EPS or (position > 0) == (sign > 0):
        new = position + sign * qty
        avg_cost = (abs(position) * avg_cost + qty * price) / abs(new)
        return new, avg_cost, realized
    close = min(qty, abs(position))
    realized = close * (price - avg_cost) * (1 if position > 0 else -1)
    position += sign * close
    remainder = qty - close
    if abs(position) < EPS:
        position, avg_cost = 0.0, 0.0
    if remainder > EPS:
        position, avg_cost = sign * remainder, price
    return position, avg_cost, realized


def locked(method):
    """Serialize access: one connection is shared by the ingest and HTTP threads."""
    @wraps(method)
    def wrapper(self, *args, **kwargs):
        with self.lock:
            return method(self, *args, **kwargs)
    return wrapper


def _read_record_batch(handle, max_bytes, end_offset):
    """Read complete JSONL records, allowing the first to exceed the poll budget."""
    offset = handle.tell()
    budget_end = end_offset if max_bytes < 0 else min(end_offset, offset + max_bytes)
    records = []
    while offset < budget_end:
        remaining = (budget_end if records else end_offset) - offset
        raw = handle.readline(min(MAX_RECORD_BYTES, remaining))
        if not raw.endswith(b"\n"):
            if len(raw) == MAX_RECORD_BYTES:
                logging.getLogger(__name__).warning(
                    "Telemetry record in %s at byte %d exceeds the %d-byte limit; checkpoint retained",
                    Path(handle.name).name, offset, MAX_RECORD_BYTES,
                )
            break
        records.append(raw)
        offset += len(raw)
    return records


def _is_pair_session_flat(exchange, snapshot):
    if snapshot is None:
        return False
    res_usd = snapshot.get("unhedged_residual_usd")
    raw_conf = snapshot.get("confirmed_position")
    res_base = abs(raw_conf) if raw_conf is not None else None
    residual_flat = (
        res_usd <= EPS if res_usd is not None
        else (res_base <= EPS if res_base is not None else False)
    )
    open_slots = snapshot.get("active_orders")
    open_notional = snapshot.get("pending_exposure")
    return (
        residual_flat
        and (open_notional is not None and open_notional <= EPS)
        and (exchange != PAIR_ROUTE or (open_slots is not None and open_slots == 0))
    )


def _pair_cycle_sign_and_kind(direction, raw_kind):
    d = str(direction or "").strip().lower()
    if raw_kind in ("enter", "exit"):
        kind = raw_kind
    elif d.startswith("enter"):
        kind = "enter"
    elif d.startswith("exit"):
        kind = "exit"
    else:
        return None, None
    if d == "enter_long_primary":
        return 1, "enter"
    if d == "exit_long_primary":
        return -1, "exit"
    if d == "enter_short_primary":
        return -1, "enter"
    if d == "exit_short_primary":
        return 1, "exit"
    return (1 if kind == "enter" else -1), kind


def _analyze_pair_basis_cycles(rows):
    """Pair enter/exit half-cycles per (session_id, pair_id) into closed round-trips.

    `est_net_cash_usd` on a single `enter` or `exit` step is signed leg cash flow
    (`sell_leg_usd - buy_leg_usd - fee`), which equals true realized PnL only after
    the pair returns to flat (`pos == 0`). Pairing per `(session_id, pair_id)` avoids
    reporting open entry basis as realized profit or misclassifying positive-basis
    profitable exits as losing trades, while failing closed on unpriced cycles,
    inherited exits from flat, or unhedged residuals.
    """
    states: dict[tuple[str, str], dict[str, Any]] = {}
    closed_round_trips: list[dict[str, Any]] = []
    incomplete_count = 0

    for r in rows:
        key = (str(r["session_id"]), str(r["pair_id"]))
        st = states.setdefault(
            key,
            {
                "pos": 0.0,
                "net_cash": 0.0,
                "trade_cash": 0.0,
                "trade_cash_ok": True,
                "fee": 0.0,
                "fee_ok": True,
                "volume": 0.0,
                "volume_ok": True,
                "incomplete": False,
                "corrupt": False,
            },
        )
        qty = float(r["qty"] or 0.0)
        orphan = float(r["orphan_unwound"] or 0.0)
        res = float(r["residual"] or 0.0)
        paired_qty = (
            float(r["second_filled"])
            if r["second_filled"] is not None
            else max(0.0, qty - orphan)
        )
        sign, kind = _pair_cycle_sign_and_kind(r["direction"], r["kind"])
        row_net = r["est_net_cash_usd"]
        row_trade = r["est_trade_cash_usd"]
        row_fee = r["est_fee_usd"]
        row_vol = r["gross_notional_usd"]

        row_incomplete = row_net is None or res > EPS or sign is None or kind is None
        if row_incomplete:
            incomplete_count += 1
        if res > EPS or sign is None or kind is None:
            st["corrupt"] = True
            st["incomplete"] = True
            continue
        if st["corrupt"]:
            if not row_incomplete:
                incomplete_count += 1
            continue

        if paired_qty <= EPS:
            # Self-contained 0-paired event (e.g. full orphan unwind back to flat).
            if abs(st["pos"]) <= EPS:
                closed_round_trips.append({
                    "session_id": key[0],
                    "pair_id": key[1],
                    "close_ts_ms": int(r["ts_ms"]),
                    "net_cash": None if (row_incomplete or row_net is None) else float(row_net),
                    "trade_cash": (
                        None if (row_incomplete or row_trade is None) else float(row_trade)
                    ),
                    "fee": None if row_fee is None else float(row_fee),
                    "volume": None if row_vol is None else float(row_vol),
                    "complete": not row_incomplete,
                })
            else:
                st["incomplete"] = st["incomplete"] or row_incomplete
                if row_net is not None:
                    st["net_cash"] += float(row_net)
                if row_trade is not None and st["trade_cash_ok"]:
                    st["trade_cash"] += float(row_trade)
                else:
                    st["trade_cash_ok"] = False
                if row_fee is not None and st["fee_ok"]:
                    st["fee"] += float(row_fee)
                else:
                    st["fee_ok"] = False
                if row_vol is not None and st["volume_ok"]:
                    st["volume"] += float(row_vol)
                else:
                    st["volume_ok"] = False
            continue

        if abs(st["pos"]) <= EPS:
            if kind != "enter":
                # Exit of an inherited pre-session position cannot be paired safely.
                st["corrupt"] = True
                st["incomplete"] = True
                if not row_incomplete:
                    incomplete_count += 1
                continue
            st["pos"] = sign * paired_qty
            st["net_cash"] = 0.0 if row_net is None else float(row_net)
            st["trade_cash"] = 0.0 if row_trade is None else float(row_trade)
            st["trade_cash_ok"] = row_trade is not None
            st["fee"] = 0.0 if row_fee is None else float(row_fee)
            st["fee_ok"] = row_fee is not None
            st["volume"] = 0.0 if row_vol is None else float(row_vol)
            st["volume_ok"] = row_vol is not None
            st["incomplete"] = row_incomplete
            continue

        # Already open: validate direction & non-crossing exit.
        if (
            (kind == "enter" and sign * st["pos"] < 0)
            or (kind == "exit" and sign * st["pos"] > 0)
            or (kind == "exit" and paired_qty > abs(st["pos"]) + EPS)
        ):
            st["corrupt"] = True
            st["incomplete"] = True
            if not row_incomplete:
                incomplete_count += 1
            continue

        st["incomplete"] = st["incomplete"] or row_incomplete
        if row_net is not None:
            st["net_cash"] += float(row_net)
        if row_trade is not None and st["trade_cash_ok"]:
            st["trade_cash"] += float(row_trade)
        else:
            st["trade_cash_ok"] = False
        if row_fee is not None and st["fee_ok"]:
            st["fee"] += float(row_fee)
        else:
            st["fee_ok"] = False
        if row_vol is not None and st["volume_ok"]:
            st["volume"] += float(row_vol)
        else:
            st["volume_ok"] = False
        st["pos"] += sign * paired_qty

        if abs(st["pos"]) <= EPS:
            complete = not st["incomplete"]
            closed_round_trips.append({
                "session_id": key[0],
                "pair_id": key[1],
                "close_ts_ms": int(r["ts_ms"]),
                "net_cash": float(st["net_cash"]) if complete else None,
                "trade_cash": (
                    float(st["trade_cash"]) if (complete and st["trade_cash_ok"]) else None
                ),
                "fee": float(st["fee"]) if st["fee_ok"] else None,
                "volume": float(st["volume"]) if st["volume_ok"] else None,
                "complete": complete,
            })
            st["pos"] = 0.0
            st["net_cash"] = 0.0
            st["trade_cash"] = 0.0
            st["trade_cash_ok"] = True
            st["fee"] = 0.0
            st["fee_ok"] = True
            st["volume"] = 0.0
            st["volume_ok"] = True
            st["incomplete"] = False

    open_pairs = sum(1 for st in states.values() if not st["corrupt"] and abs(st["pos"]) > EPS)
    corrupt_pairs = sum(1 for st in states.values() if st["corrupt"])
    return {
        "closed_round_trips": closed_round_trips,
        "open_pairs": open_pairs,
        "corrupt_pairs": corrupt_pairs,
        "incomplete_count": incomplete_count,
    }


def _is_queue_event(record):
    return (isinstance(record, dict) and record.get("type") is None
            and record.get("event") in ("fill", "markout", "session_summary"))


class TelemetryStore:
    def __init__(self, db_path, source_dir):
        self.lock = threading.RLock()
        self.source_dir = Path(source_dir)
        self.corrupt_lines = 0
        self.truncated_files = 0
        self.unreadable_files = 0
        self._truncated_marks: dict[str, tuple[int, int, int]] = {}
        self._unreadable_marks: dict[str, tuple[int, str]] = {}
        self._queue_holds: dict[str, tuple[int, int] | None] = {}
        self.db = sqlite3.connect(db_path, timeout=30.0, check_same_thread=False, isolation_level=None)
        self.db.row_factory = sqlite3.Row
        self.db.execute("PRAGMA busy_timeout=30000")
        self.db.create_aggregate("decimal_sum", 1, DecimalSum)
        self.db.executescript(SCHEMA)
        columns = {row["name"] for row in self.db.execute("PRAGMA table_info(sessions)")}
        for name, ddl in SESSION_MIGRATIONS:
            if name not in columns:
                self.db.execute(f"ALTER TABLE sessions ADD COLUMN {name} {ddl}")
        for table, migrations in (("snapshots", SNAPSHOT_MIGRATIONS + MARK_MIGRATIONS
                                   + DAILY_LOSS_MIGRATIONS + GUARD_MIGRATIONS
                                   + BASIS_SNAPSHOT_FIELDS + ATTRIBUTION_MIGRATIONS
                                   + M51_SNAPSHOT_MIGRATIONS),
                                  ("hedge_fills", HEDGE_FILL_MIGRATIONS),
                                  ("fills", FILL_MIGRATIONS)):
            columns = {row["name"] for row in self.db.execute(f"PRAGMA table_info({table})")}
            for name, ddl in migrations:
                if name not in columns:
                    self.db.execute(f"ALTER TABLE {table} ADD COLUMN {name} {ddl}")
        self._migrate_basis_fill_integrity()
        self.db.execute("PRAGMA synchronous=NORMAL")
        self._check_queue_history()
        # Unscoped reads use one network. A standalone Testnet store remains
        # inspectable, but Testnet can never supersede a production session.
        self.db.execute(f"""
            CREATE TEMP VIEW default_session_ids AS
            SELECT session_id FROM sessions WHERE session_id NOT IN held_history
              AND NOT ({SHADOW_SQL})
              AND ({NETWORK_SQL}='mainnet' OR ({NETWORK_SQL}='testnet'
                   AND NOT EXISTS (SELECT 1 FROM sessions WHERE session_id NOT IN held_history
                                   AND {LIVE_SESSION_SQL})))
        """)

    def _check_queue_history(self):
        # Older readers consumed Queue events through EOF. Check a bounded
        # prefix and the last indexed record once per reader, preserving the
        # original sessions and committed cursors for recovery.
        self.db.execute("CREATE TEMP TABLE held_history(session_id TEXT PRIMARY KEY)")
        for name, end in self.db.execute("SELECT file,offset FROM ingest_offsets WHERE offset>0"):
            path = self.source_dir / name
            if path.name != name or path.suffix != ".jsonl" or not path.is_file():
                continue
            try:
                with path.open("rb") as handle:
                    if not self._has_queue_history(handle, path.stem, end):
                        continue
                    self._queue_holds[name] = (os.fstat(handle.fileno()).st_ino, end)
                    logging.getLogger(__name__).warning("Previously consumed Queue telemetry in %s held", name)
            except FileNotFoundError:
                continue
            except OSError as exc:
                # A failed probe is not evidence that an EOF checkpoint is safe.
                self._queue_holds[name] = None
                self._mark_unreadable(name, exc)
                logging.getLogger(__name__).warning("Cannot check %s history: %s", name, type(exc).__name__)
            self.db.execute("INSERT INTO held_history VALUES (?)", (path.stem,))

    def _has_queue_history(self, handle, sid, end):
        first, last = self.db.execute(
            "SELECT (SELECT min(offset) FROM ingest_records WHERE session_id=?),"
            " (SELECT max(offset) FROM ingest_records WHERE session_id=?)", (sid, sid),
        ).fetchone()
        for pos, budget in ((first or 0, 4096), (last, 1)):
            if pos is None or not 0 <= pos < end:
                continue
            handle.seek(pos)
            for raw in _read_record_batch(handle, budget, end):
                try:
                    if _is_queue_event(json.loads(raw)):
                        return True
                except ValueError:
                    continue
        return False

    def _migrate_basis_fill_integrity(self):
        if any(row["name"] == "integrity_conflict" for row in self.db.execute("PRAGMA table_info(basis_fills)")):
            return
        self.db.execute("BEGIN IMMEDIATE")
        try:
            if any(r["name"] == "integrity_conflict" for r in self.db.execute("PRAGMA table_info(basis_fills)")):
                self.db.execute("COMMIT")
                return
            self.db.execute("ALTER TABLE basis_fills ADD COLUMN integrity_conflict INTEGER NOT NULL DEFAULT 0")
            self.db.execute("ALTER TABLE basis_fills ADD COLUMN duplicate_of INTEGER")
            self.db.execute("ALTER TABLE basis_fills ADD COLUMN venue_order_id TEXT")
            self.db.execute("INSERT INTO basis_fill_history SELECT DISTINCT f.session_id,0,i.offset FROM basis_fills f"
                            " LEFT JOIN ingest_offsets i ON i.file=f.session_id||'.jsonl'")
            # Different legacy TX/COI references can describe the same Lighter trade. Keep every historical row.
            groups = self.db.execute("SELECT network,account_id,market_id,trade_id FROM basis_fills"
                                     " WHERE venue='lighter' AND leg='hedge' GROUP BY 1,2,3,4 HAVING count(*)>1")
            for key in groups.fetchall():
                group = self._lighter_identity_rows(tuple(key))
                canonical = {}
                for row in group:
                    sid = row["session_id"]
                    if sid not in canonical:
                        canonical[sid] = row["offset"]
                        continue
                    first = self.db.execute("SELECT * FROM basis_fills WHERE session_id=? AND offset=?",
                                            (sid, canonical[sid])).fetchone()
                    self._merge_basis_fill(first, row)
                    self.db.execute("UPDATE basis_fills SET duplicate_of=? WHERE session_id=? AND offset=?",
                                    (canonical[sid], sid, row["offset"]))
                if len(canonical) > 1:
                    self._mark_lighter_claim_conflicts(tuple(key))
            self.db.execute("COMMIT")
        except BaseException:
            self.db.execute("ROLLBACK")
            raise

    def _mark_unreadable(self, filename: str, exc: OSError) -> None:
        mark = (int(exc.errno or 0), type(exc).__name__)
        if self._unreadable_marks.get(filename) != mark:
            self._unreadable_marks[filename] = mark
            self.unreadable_files += 1
            logging.getLogger(__name__).warning("Telemetry file %s unreadable: %s", filename, type(exc).__name__)

    @locked
    def ingest_health(self):
        """Return cumulative ingest anomaly counters observed by this store."""
        health = {
            "corrupt_lines": self.corrupt_lines,
            "truncated_files": self.truncated_files,
        }
        if self.unreadable_files or self._unreadable_marks:
            health["unreadable_files"] = len(self._unreadable_marks)
            health["unreadable_errors"] = self.unreadable_files
        return health

    # ── ingest ──────────────────────────────────────────────────────────
    @locked
    def ingest(self, max_bytes=8_000_000):
        """Consume a byte-budgeted batch per file, or one larger complete record. Returns lines read."""
        total = 0
        if not self.source_dir.is_dir():
            return 0
        paths = sorted(self.source_dir.glob("*.jsonl"))
        path_names = {p.name for p in paths}
        if self._queue_holds:
            self._queue_holds = {name: hold for name, hold in self._queue_holds.items() if name in path_names}
        if self._unreadable_marks:
            self._unreadable_marks = {
                name: mark for name, mark in self._unreadable_marks.items() if name in path_names
            }
        for path in paths:
            if (path.name in self._queue_holds and self._queue_holds[path.name] is None) or not path.is_file():
                continue
            self._recheck_basis_history(path, max_bytes)
            total += self._ingest_file(path, max_bytes)
        return total

    def _recheck_basis_history(self, path, max_bytes):
        sid = path.stem
        pending = self.db.execute("SELECT cursor,end_offset FROM basis_fill_history WHERE session_id=?",
                                  (sid,)).fetchone()
        if pending is None or not pending["end_offset"]:
            return
        pos, end = pending
        try:
            with path.open("rb") as handle:
                handle.seek(pos)
                records = _read_record_batch(handle, max_bytes, end)
        except FileNotFoundError:
            self._unreadable_marks.pop(path.name, None)
            return
        except OSError as exc:
            self._mark_unreadable(path.name, exc)
            return
        self._unreadable_marks.pop(path.name, None)
        if not records:
            return
        self.db.execute("BEGIN IMMEDIATE")
        try:
            # Restores may replace the inode. Check historical source identity and committed row offsets
            # before certifying a byte range, even if an unrelated file has the same name and length.
            batch_end = pos + sum(map(len, records))
            expected = {r["offset"]: r for r in self.db.execute(
                "SELECT offset,leg,venue,account_id,market_id,trade_id,order_id FROM basis_fills"
                " WHERE session_id=? AND offset>=? AND offset<?", (sid, pos, batch_end))}
            for raw in records:
                offset, pos = pos, pos + len(raw)
                try:
                    record = json.loads(raw)
                except ValueError:
                    record = None
                if offset == 0:
                    session = self.session(sid)
                    if (not isinstance(record, dict) or not session or record.get("type") != "session"
                            or record.get("session_id") != sid or record.get("exchange") != session["exchange"]
                            or record.get("network") != session["network"]):
                        self.db.execute("ROLLBACK")
                        return
                required = offset in expected
                if required:
                    row = expected.pop(offset)
                    if (not isinstance(record, dict) or record.get("type") != "basis_fill"
                            or record.get("session_id") != sid
                            or any(record.get(k) != row[k] for k in row.keys() if k != "offset")):
                        self.db.execute("ROLLBACK")
                        return
                if isinstance(record, dict) and record.get("type") == "basis_fill":
                    verified = self._apply_basis_fill(sid, offset, integer(record.get("ts_ms")),
                                                      record, historical=True)
                    if required and not verified:
                        self.db.execute("ROLLBACK")
                        return
            if expected:
                self.db.execute("ROLLBACK")
                return
            if pos == end:
                self.db.execute("DELETE FROM basis_fill_history WHERE session_id=?", (sid,))
            else:
                self.db.execute("UPDATE basis_fill_history SET cursor=? WHERE session_id=?", (pos, sid))
            self.db.execute("COMMIT")
        except BaseException:
            self.db.execute("ROLLBACK")
            raise

    def _ingest_file(self, path, max_bytes):
        row = self.db.execute("SELECT inode, offset FROM ingest_offsets WHERE file=?",
                              (path.name,)).fetchone()
        # A session filename is immutable, even if an archive restore changes
        # its inode. Retain the committed checkpoint, including for databases
        # created before per-record deduplication was introduced.
        offset = row["offset"] if row else 0
        try:
            with path.open("rb") as handle:
                stat = os.fstat(handle.fileno())
                if stat.st_size < offset:
                    self._unreadable_marks.pop(path.name, None)
                    mark = (stat.st_ino, stat.st_size, offset)
                    if self._truncated_marks.get(path.name) != mark:
                        self._truncated_marks[path.name] = mark
                        self.truncated_files += 1
                    return 0
                self._truncated_marks.pop(path.name, None)
                # The source is append-only. Retry an unsupported Queue record only
                # on restore, an explicit cursor change or a fresh reader.
                if self._queue_holds.get(path.name) == (stat.st_ino, offset):
                    self._unreadable_marks.pop(path.name, None)
                    return 0
                if stat.st_size == offset:
                    self._unreadable_marks.pop(path.name, None)
                    return 0
                handle.seek(offset)
                records = _read_record_batch(handle, max_bytes, stat.st_size)
        except FileNotFoundError:
            self._unreadable_marks.pop(path.name, None)
            return 0
        except OSError as exc:
            self._mark_unreadable(path.name, exc)
            return 0
        self._unreadable_marks.pop(path.name, None)
        if not records:
            return 0
        session_id = path.stem
        count = 0
        corrupt = 0
        self.db.execute("BEGIN IMMEDIATE")
        try:
            position = offset
            for raw in records:
                line_offset, position = position, position + len(raw)
                try:
                    record = json.loads(raw)
                except ValueError:
                    corrupt += 1
                    continue
                if isinstance(record, dict):
                    # Queue events have no per-session header or inventory order
                    # schema. Retain the checkpoint so prune cannot discard them.
                    if _is_queue_event(record):
                        position = line_offset
                        self._queue_holds[path.name] = (stat.st_ino, position)
                        logging.getLogger(__name__).warning(
                            "Unsupported Queue telemetry in %s at byte %d; checkpoint retained",
                            path.name, position,
                        )
                        break
                    self._apply(session_id, line_offset, record)
                    count += 1
                else:
                    corrupt += 1
            self.db.execute("INSERT INTO ingest_offsets VALUES (?,?,?) ON CONFLICT(file) DO UPDATE "
                            "SET inode=excluded.inode, offset=excluded.offset",
                            (path.name, stat.st_ino, position))
            self.db.execute("COMMIT")
        except BaseException:
            self.db.execute("ROLLBACK")
            raise
        self.corrupt_lines += corrupt
        return count

    def _apply(self, sid, offset, record):
        # The source may be restored/copied to a new inode. Deduplicate before
        # any additive update, in the same transaction as the file checkpoint.
        inserted = self.db.execute("INSERT OR IGNORE INTO ingest_records VALUES (?,?)", (sid, offset))
        if inserted.rowcount == 0:
            return
        kind = record.get("type")
        ts = integer(record.get("ts_ms"))
        if kind == "basis_snapshot":
            observed_ms = positive_int(record.get("observed_ms"))
            session = self.session(sid)
            if observed_ms is None or not session or session["exchange"] not in SEQUENTIAL_PRIMARY:
                return
            ts = observed_ms
        if kind == "session":
            if record.get("primary_account_id") is not None and record.get("session_id") != sid:
                return
            self.db.execute(
                "INSERT INTO sessions (session_id, network, exchange, symbol, market_id, account,"
                " hedge_account, started_ms, last_ms, systemd_unit, primary_account_id, primary_market_id,"
                " hedge_market_id, snapshot_scope) VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?)"
                " ON CONFLICT(session_id) DO NOTHING",
                (sid, record.get("network"), record.get("exchange"), record.get("symbol"),
                 record.get("market_id"), record.get("account"), record.get("hedge_account"), ts, ts,
                 record.get("systemd_unit"), basis_account_id(record.get("exchange"), record.get("primary_account_id")),
                 basis_id(record.get("primary_market_id")), basis_id(record.get("hedge_market_id")),
                 "portfolio" if record.get("exchange") == "arcus_xyz_portfolio"
                 and record.get("snapshot_scope") == "portfolio" else None))
            if record.get("exchange") == PAIR_ROUTE:
                record_consumption(self.db, sid, record)
            return
        if kind == "basis_fill":
            self._apply_basis_fill(sid, offset, ts, record)
            return
        if kind == "stopped":
            session = self.session(sid)
            if not session:
                return
            if session["exchange"] in SEQUENTIAL_PRIMARY:
                # The writer terminates after its first stop. Never let a replay
                # overwrite that marker or add queue attempts to trade counts.
                if (session["stopped_ms"] is not None or record.get("session_id", sid) != sid
                        or positive_int(record.get("ts_ms")) != ts or ts < (session["started_ms"] or 0)):
                    return
                gaps = _lighter_fill_gaps(record.get("lighter_fill_gaps"))
                if gaps is not None:
                    fields = ",".join(f"lighter_{key}=?" for key in gaps)
                    self.db.execute(f"UPDATE sessions SET {fields} WHERE session_id=?", (*gaps.values(), sid))
            self.db.execute(
                "UPDATE sessions SET last_ms=max(last_ms, ?), stopped_ms=? WHERE session_id=?",
                (ts, ts, sid),
            )
            return
        if kind == "basis_snapshot":
            self.db.execute(
                "UPDATE sessions SET last_ms=max(last_ms, ?) WHERE session_id=?",
                (ts, sid),
            )
        else:
            self.db.execute("INSERT INTO sessions (session_id, started_ms, last_ms) VALUES (?,?,?)"
                            " ON CONFLICT(session_id) DO UPDATE SET last_ms=max(last_ms, excluded.last_ms)",
                            (sid, ts, ts))
        if kind in ("snapshot", "basis_snapshot"):
            # A missing counter does not establish zero activity. This also
            # keeps incomplete portfolio observations distinct from flat ones.
            values = [_opt_finite(record.get(name)) for name in SNAPSHOT_FIELDS]
            # Optional markout fields: null stays null (estimate not warm yet).
            extra = [name for name, _ in SNAPSHOT_MIGRATIONS]
            values += [None if record.get(name) is None else finite(record.get(name))
                       for name in extra]
            source = record.get("mark_source")
            values += [source if source in MARK_SOURCES else None,
                       positive_int(record.get("mark_sampled_ms")),
                       positive_int(record.get("mark_feed_ms"))]
            values += [integer(record.get("daily_loss_day_start_ms"), None),
                       finite(record.get("daily_loss_start_equity"), None),
                       finite(record.get("daily_loss_limit_pct"), None)]
            raw_quota = record.get("volume_quota_remaining")
            quota = None if isinstance(raw_quota, bool) else integer(raw_quota, None)
            defense = record.get("defense_regime")
            values += [quota, defense if defense in DEFENSE_REGIMES else None]
            values += [positive_int(record.get("observed_ms")), *(finite(record.get(name), None)
                       for name, _ in BASIS_SNAPSHOT_FIELDS[1:])]
            values += [
                None if isinstance(record.get(name), bool) else finite(record.get(name), None)
                for name, _ in ATTRIBUTION_MIGRATIONS
            ]
            halt_state = record.get("halt_state")
            res_usd = _opt_finite(record.get("unhedged_residual_usd"))
            rtt_ms = _opt_finite(record.get("arrival_rtt_ms"))
            values += [
                halt_state if halt_state in HALT_STATES else None,
                res_usd if res_usd is not None and res_usd >= 0.0 else None,
                venue_id(record.get("worst_residual_pair_id")),
                _opt_nonneg_int(record.get("residual_progress_resets")),
                rtt_ms if rtt_ms is not None and rtt_ms >= 0.0 else None,
                _opt_nonneg_int(record.get("step_size_drift_count")),
                venue_id(record.get("step_size_drift_warning")),
            ]
            fields = (*SNAPSHOT_FIELDS, *extra, *(name for name, _ in
                      MARK_MIGRATIONS + DAILY_LOSS_MIGRATIONS + GUARD_MIGRATIONS
                      + BASIS_SNAPSHOT_FIELDS + ATTRIBUTION_MIGRATIONS
                      + M51_SNAPSHOT_MIGRATIONS))
            self.db.execute(f"INSERT OR REPLACE INTO snapshots (session_id, ts_ms, {', '.join(fields)})"
                            f" VALUES (?,?{',?' * len(fields)})", (sid, ts, *values))
        elif kind == "order":
            self._apply_order(sid, offset, ts, record)
        elif kind == "hedge_fill":
            self._apply_hedge_fill(sid, offset, ts, record)
        elif kind == "pair_basis_cycle":
            self._apply_pair_basis_cycle(sid, offset, ts, record)

    def _apply_pair_basis_cycle(self, sid, offset, ts, r):
        pair_id = venue_id(r.get("pair_id"))
        direction = venue_id(r.get("direction"))
        qty = _opt_finite(r.get("qty"))
        if pair_id is None or direction is None or qty is None or qty < 0.0:
            return
        orphan_unwound = _opt_finite(r.get("orphan_unwound"))
        if orphan_unwound is None:
            orphan_unwound = 0.0
        if orphan_unwound < 0.0:
            return
        second_filled = _opt_finite(r.get("second_filled"))
        if second_filled is not None and second_filled < 0.0:
            second_filled = None
        residual = _opt_finite(r.get("residual"))
        if residual is not None and residual < 0.0:
            residual = None
        first_avg_px = _opt_finite(r.get("first_avg_px"))
        if first_avg_px is not None and first_avg_px <= 0.0:
            first_avg_px = None
        second_avg_px = _opt_finite(r.get("second_avg_px"))
        if second_avg_px is not None and second_avg_px <= 0.0:
            second_avg_px = None
        realized_edge_bps = _opt_finite(r.get("realized_edge_bps"))
        net_edge_bps = _opt_finite(r.get("net_edge_bps"))
        est_trade_cash_usd = _opt_finite(r.get("est_trade_cash_usd"))
        est_fee_usd = _opt_finite(r.get("est_fee_usd"))
        est_net_cash_usd = _opt_finite(r.get("est_net_cash_usd"))
        gross_notional_usd = _opt_finite(r.get("gross_notional_usd"))
        if gross_notional_usd is not None and gross_notional_usd < 0.0:
            gross_notional_usd = None
        if (
            gross_notional_usd is None
            and qty > 0.0
            and orphan_unwound <= EPS
            and est_net_cash_usd is not None
        ):
            q2 = second_filled if second_filled is not None else qty
            if first_avg_px is not None and second_avg_px is not None and q2 > 0.0:
                gross_notional_usd = qty * first_avg_px + q2 * second_avg_px
        raw_kind = r.get("kind")
        if raw_kind in ("enter", "exit"):
            cycle_kind = raw_kind
        elif direction.startswith("enter"):
            cycle_kind = "enter"
        elif direction.startswith("exit"):
            cycle_kind = "exit"
        else:
            cycle_kind = None
        exec_ms = _opt_nonneg_int(r.get("exec_ms"))
        cash_fx_basis = venue_id(r.get("cash_fx_basis"))
        self.db.execute(
            "INSERT OR IGNORE INTO pair_basis_cycles (session_id, offset, ts_ms, pair_id, direction,"
            " kind, qty, second_filled, orphan_unwound, residual, first_avg_px, second_avg_px,"
            " realized_edge_bps, net_edge_bps, est_trade_cash_usd, est_fee_usd, est_net_cash_usd,"
            " gross_notional_usd, cash_fx_basis, exec_ms)"
            " VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)",
            (sid, offset, ts, pair_id, direction, cycle_kind, qty, second_filled, orphan_unwound,
             residual, first_avg_px, second_avg_px, realized_edge_bps, net_edge_bps,
             est_trade_cash_usd, est_fee_usd, est_net_cash_usd, gross_notional_usd,
             cash_fx_basis, exec_ms),
        )

    def _apply_basis_fill(self, sid, offset, ts, r, historical=False):
        session = self.session(sid)
        if not session or r.get("session_id") != sid or ts <= 0 or not session["network"]:
            return
        leg, venue, source = r.get("leg"), r.get("venue"), r.get("evidence_source")
        if leg not in ("primary", "hedge") or BASIS_FILL_SOURCES.get((session["exchange"], leg)) != (venue, source):
            return
        acct = session["primary_account_id"] if leg == "primary" else session["hedge_account"]
        market = session[f"{leg}_market_id"]
        order_id, trade_id = venue_id(r.get("order_id")), venue_id(r.get("trade_id"))
        if acct is None or market is None or r.get("account_id") != acct or r.get("market_id") != market \
                or order_id is None or trade_id is None or r.get("side") not in ("buy", "sell"):
            return
        price, size = basis_decimal(r.get("price")), basis_decimal(r.get("size"))
        if price is None or size is None or min(price, size) <= 0:
            return
        with localcontext() as context:
            context.prec = 58  # exact product of two 29-digit native coefficients
            notional = price * size
        quote_asset = venue_id(r.get("quote_asset"))
        fee_asset = venue_id(r.get("fee_asset"))
        if quote_asset and quote_asset.upper() == "USD":
            quote_asset = "USD"
        if fee_asset and fee_asset.upper() == "USD":
            fee_asset = "USD"
        fee_amount = basis_decimal(r.get("fee_amount"))
        fee_usd = basis_decimal(r.get("fee_usd")) if (
            source in BASIS_REPORTED_FEE_SOURCES and fee_asset == quote_asset == "USD"
            and r.get("fee_source") == "reported"
        ) else None
        if fee_usd != fee_amount:
            fee_usd = None
        raw_fee_source = r.get("fee_source")
        fee_source = ("reported" if fee_usd is not None
                      else "rate_derived" if source == "lighter_ws_fills" and raw_fee_source == "rate_derived"
                      and fee_amount is not None and fee_asset is not None and fee_asset == quote_asset
                      else "missing" if raw_fee_source == "missing" and fee_amount is None
                      else "unknown")
        exchange_ts = integer(positive_int(r.get("exchange_ts_ms")), None)
        incoming = dict(session_id=sid, offset=offset, ts_ms=ts, exchange_ts_ms=exchange_ts,
                        network=session["network"], leg=leg, venue=venue, account_id=acct, market_id=market,
                        order_id=order_id, trade_id=trade_id, client_order_id=venue_id(r.get("client_order_id")),
                        evidence_source=source, side=r["side"], price=decimal_text(price), size=decimal_text(size),
                        notional=decimal_text(notional), quote_asset=quote_asset, fee_amount=decimal_text(fee_amount),
                        fee_asset=fee_asset, fee_usd=decimal_text(fee_usd), fee_source=fee_source, venue_order_id=None)
        lighter_key = None
        foreign_claim = False
        if source == "lighter_ws_fills":
            marker = r.get("order_id_source")
            if marker == "venue_order_index":
                # Native Lighter order indices and trade IDs are positive i64s serialized canonically.
                if any(basis_id(v) is None or integer(v) <= 0 for v in (order_id, trade_id)):
                    return
                incoming["venue_order_id"] = order_id
            elif marker is not None:
                return
            lighter_key = (session["network"], acct, market, trade_id)
            claims = self._lighter_identity_rows(lighter_key)
            current = next((row for row in claims if row["session_id"] == sid), None)
            foreign_claim = any(row["session_id"] != sid for row in claims)
        else:
            # A Hyperliquid self-match legitimately shares tid on two different native order IDs.
            current = self.db.execute("SELECT * FROM basis_fills WHERE session_id=? AND leg=? AND venue=?"
                                      " AND account_id=? AND market_id=? AND order_id=? AND trade_id=?",
                                      (sid, leg, venue, acct, market, order_id, trade_id)).fetchone()
        if current:
            self._merge_basis_fill(current, incoming)
        elif historical:
            return
        else:
            columns = ",".join(incoming)
            params = ",".join("?" for _ in incoming)
            self.db.execute(f"INSERT INTO basis_fills ({columns}) VALUES ({params})", tuple(incoming.values()))
        if foreign_claim:
            self._mark_lighter_claim_conflicts(lighter_key)
        # A fresh delivery, even of an old trade, is evidence that the source session still wrote at ts.
        # Account snapshot freshness continues to use the independently observed account time.
        self.db.execute("UPDATE sessions SET basis_last_fill_report_ms=? WHERE session_id=?"
                        " AND (basis_last_fill_report_ms IS NULL OR basis_last_fill_report_ms<?)", (ts, sid, ts))
        return True

    def _lighter_identity_rows(self, key):
        return self.db.execute(
            "SELECT * FROM basis_fills WHERE venue='lighter' AND leg='hedge' AND network=? AND account_id=?"
            " AND market_id=? AND trade_id=? AND duplicate_of IS NULL ORDER BY session_id,offset",
            key).fetchall()

    def _mark_lighter_claim_conflicts(self, key):
        self.db.execute("UPDATE basis_fills SET integrity_conflict=1 WHERE venue='lighter' AND leg='hedge'"
                        " AND network=? AND account_id=? AND market_id=? AND trade_id=?", key)

    def _merge_basis_fill(self, current, incoming):
        identity = (current["session_id"], current["offset"])
        invariant = ("side", "price", "size", "exchange_ts_ms", "client_order_id", "venue_order_id",
                     "quote_asset", "fee_amount", "fee_asset", "fee_usd")
        if any(current[k] is not None and incoming[k] is not None and current[k] != incoming[k] for k in invariant):
            self.db.execute("UPDATE basis_fills SET integrity_conflict=1 WHERE session_id=? AND offset=?", identity)
            return
        if current["integrity_conflict"]:
            return
        optional = invariant[3:]
        changes = {k: incoming[k] for k in optional if current[k] is None and incoming[k] is not None}
        sources = (current["fee_source"], incoming["fee_source"])
        if "reported" in sources:
            fee_source = "reported"
        elif "rate_derived" in sources:
            fee_source = "rate_derived"
        elif "missing" in sources and current["fee_amount"] is None and incoming["fee_amount"] is None:
            fee_source = "missing"
        else:
            fee_source = "unknown"
        if fee_source != current["fee_source"]:
            changes["fee_source"] = fee_source
        if changes:
            fields = ",".join(f"{k}=?" for k in changes)
            self.db.execute(f"UPDATE basis_fills SET {fields} WHERE session_id=? AND offset=?",
                            (*changes.values(), *identity))

    def _apply_hedge_fill(self, sid, offset, ts, r):
        side, cloid = r.get("side"), r.get("client_order_id")
        price, qty, fee = finite(r.get("price")), finite(r.get("size")), finite(r.get("fee"))
        if side not in ("buy", "sell") or not isinstance(cloid, str) or not cloid \
                or price <= 0 or qty <= 0:
            return
        s = self.db.execute("SELECT hedge_position, hedge_avg_cost FROM sessions WHERE session_id=?",
                            (sid,)).fetchone()
        position, avg_cost, delta = apply_fill(s["hedge_position"], s["hedge_avg_cost"],
                                               1 if side == "buy" else -1, price, qty)
        notional = price * qty
        # Unrecognized provenance is stored as NULL: unknown, never promoted.
        price_source = r.get("price_source") if r.get("price_source") in HEDGE_PRICE_SOURCES else None
        fee_source = r.get("fee_source") if r.get("fee_source") in HEDGE_FEE_SOURCES else None
        inserted = self.db.execute(
            "INSERT OR IGNORE INTO hedge_fills (session_id, offset, ts_ms, venue, client_order_id,"
            " side, price, price_source, size, notional, fee, realized_delta, position_after,"
            " fee_source) VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?)",
            (sid, offset, ts, str(r.get("venue") or "hyperliquid"), cloid, side, price,
             price_source, qty, notional, fee, delta, finite(r.get("position_after")), fee_source))
        if inserted.rowcount == 0:
            return
        self.db.execute(
            "UPDATE sessions SET hedge_position=?, hedge_avg_cost=?, hedge_realized=hedge_realized+?,"
            " hedge_fees=hedge_fees+?, hedge_volume=hedge_volume+?, hedge_fills=hedge_fills+1"
            " WHERE session_id=?", (position, avg_cost, delta, fee, notional, sid))

    def _apply_order(self, sid, offset, ts, r):
        event = r.get("kind")
        coid = integer(r.get("client_order_id"))
        # V2 cancel/reject events do not carry side; their zero is not a buy.
        side = (r.get("side") if event in ("created", "filled")
                and r.get("side") in ("buy", "sell") else None)
        if event == "stream_lost":
            self.db.execute("UPDATE sessions SET stream_lost=stream_lost+1 WHERE session_id=?", (sid,))
            return
        if event == "rejected":
            self.db.execute("UPDATE sessions SET rejected=rejected+1 WHERE session_id=?", (sid,))
        if event in ("created", "canceled", "rejected"):
            status = {"created": "open", "canceled": "canceled", "rejected": "rejected"}[event]
            price, size = finite(r.get("price")), finite(r.get("size"))
            self.db.execute(
                "INSERT INTO orders (session_id, client_order_id, order_index, side, price, size, status,"
                " created_ms, updated_ms) VALUES (?,?,?,?,?,?,?,?,?) ON CONFLICT DO UPDATE SET"
                " order_index=coalesce(nullif(excluded.order_index,0), order_index),"
                " side=coalesce(excluded.side, side),"
                " price=CASE WHEN excluded.price>0 THEN excluded.price ELSE price END,"
                " size=CASE WHEN excluded.size>0 THEN excluded.size ELSE size END,"
                " status=CASE WHEN status IN ('filled','canceled','rejected')"
                " OR (status='partial' AND excluded.status='open') THEN status ELSE excluded.status END,"
                " updated_ms=excluded.updated_ms",
                (sid, coid, r.get("order_index"), side, price, size, status, ts, ts))
        elif event == "filled":
            self._apply_fill(sid, offset, ts, coid, side, r)

    def _apply_fill(self, sid, offset, ts, coid, side, r):
        price, qty, fee = finite(r.get("fill_price")), finite(r.get("fill_size")), finite(r.get("fee"))
        trade_id = integer(r.get("trade_id"))
        if side is None or price <= 0 or qty <= 0:
            return
        if trade_id and self.db.execute("SELECT 1 FROM fills WHERE session_id=? AND trade_id=?",
                                        (sid, trade_id)).fetchone():
            return
        s = self.db.execute("SELECT position, avg_cost, realized, fees FROM sessions WHERE session_id=?",
                            (sid,)).fetchone()
        position, avg_cost, delta = apply_fill(s["position"], s["avg_cost"],
                                               1 if side == "buy" else -1, price, qty)
        realized, fees, notional = s["realized"] + delta, s["fees"] + fee, price * qty
        # The label only describes `fee`; the number is booked as before.
        fee_source = r.get("fee_source") if r.get("fee_source") in LIGHTER_FEE_SOURCES else None
        inserted = self.db.execute(
            "INSERT OR IGNORE INTO fills (session_id, offset, ts_ms, exchange_ts_ns,"
            " client_order_id, side, price, size, notional, fee, trade_id, realized_delta,"
            " position_after, avg_cost_after, net_pnl_after, fee_source)"
            " VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)",
            (sid, offset, ts, r.get("exchange_ts_ns"), coid, side, price, qty, notional, fee,
             trade_id, delta, position, avg_cost, realized - fees, fee_source))
        if inserted.rowcount == 0:
            return
        self.db.execute(
            "UPDATE sessions SET position=?, avg_cost=?, realized=?, fees=?, volume=volume+?,"
            " fills=fills+1, buy_volume=buy_volume+?, sell_volume=sell_volume+? WHERE session_id=?",
            (position, avg_cost, realized, fees, notional, notional if side == "buy" else 0.0,
             notional if side == "sell" else 0.0, sid))
        remaining = finite(r.get("remaining"))
        self.db.execute(
            "INSERT INTO orders (session_id, client_order_id, order_index, side, status, filled,"
            " fill_notional, fee, created_ms, updated_ms) VALUES (?,?,?,?,?,?,?,?,?,?)"
            " ON CONFLICT DO UPDATE SET filled=filled+excluded.filled,"
            " fill_notional=fill_notional+excluded.fill_notional, fee=fee+excluded.fee,"
            " status=CASE WHEN status IN ('canceled','rejected') THEN status ELSE excluded.status END,"
            " side=coalesce(side, excluded.side), updated_ms=excluded.updated_ms",
            (sid, coid, r.get("order_index"), side, "filled" if remaining <= EPS else "partial",
             qty, notional, fee, ts, ts))

    # ── queries ─────────────────────────────────────────────────────────
    BUCKETS = {"1m": 60_000, "5m": 300_000, "15m": 900_000, "1h": 3_600_000, "1d": 86_400_000}

    def _rows(self, sql, args=()):
        return [dict(row) for row in self.db.execute(sql, args).fetchall()]

    @locked
    def latest_session(self):
        row = self.db.execute("SELECT * FROM sessions WHERE session_id IN default_session_ids"
                              " ORDER BY started_ms DESC, session_id DESC LIMIT 1").fetchone()
        return dict(row) if row else None

    @locked
    def latest_session_for_unit(self, unit):
        clause = UNIT_EXCHANGE_FILTERS.get(unit)
        if not clause:
            return None
        row = self.db.execute(
            f"SELECT * FROM sessions WHERE ({clause}) AND {LIVE_SESSION_SQL} AND session_id NOT IN held_history"
            " ORDER BY started_ms DESC, session_id DESC LIMIT 1"
        ).fetchone()
        return dict(row) if row else None

    @locked
    def unit_summaries(self, now_ms=None):
        now_ms = now_ms or int(time.time() * 1000)
        out = {}
        for unit in UNIT_EXCHANGE_FILTERS:
            session = self.latest_session_for_unit(unit)
            if session is None:
                if unit in (
                    "aleph-tx-pair-basis",
                    "aleph-tx-entropy-lighter",
                    "aleph-tx-arcus-rh",
                    "aleph-tx-arcus-core-mu",
                    "aleph-tx-xyz-lighter",
                    "aleph-tx-lighter-queue-mm",
                ):
                    out[unit] = {"telemetry_status": "awaiting_session", "session": None, "snapshot": None}
                continue
            enriched, snapshot = self._enrich_session(session, now_ms)
            out[unit] = {
                "telemetry_status": "ok",
                "session": enriched,
                "snapshot": snapshot,
            }
        return out

    @locked
    def ingested_offsets(self):
        # The prune CLI may only evict source bytes after both ingestion and any historical recheck.
        rows = self.db.execute("SELECT i.file,i.inode,min(i.offset,coalesce(h.cursor,i.offset)) AS offset"
                               " FROM ingest_offsets i LEFT JOIN basis_fill_history h"
                               " ON h.session_id=substr(i.file,1,length(i.file)-6)"
                               " WHERE substr(i.file,1,length(i.file)-6) NOT IN held_history").fetchall()
        return {row["file"]: (int(row["inode"]), int(row["offset"])) for row in rows}

    @locked
    def session(self, session_id):
        row = self.db.execute("SELECT * FROM sessions WHERE session_id=?", (session_id,)).fetchone()
        return dict(row) if row else None

    def _visible_session(self, session_id):
        # Retain quarantined records for local recovery, outside console queries.
        if self.db.execute("SELECT 1 FROM held_history WHERE session_id=?", (session_id,)).fetchone():
            return None
        return self.session(session_id)

    def _enrich_session(self, session, now_ms):
        sid = session["session_id"]
        exchange = session["exchange"]
        snapshot = self.latest_snapshot(sid)
        if _is_shadow(session):
            # ShadowExchange drives a local tracker. Its zero account index and
            # simulated order events cannot establish a venue balance or fill.
            observed = {key: session[key] for key in (
                "session_id", "exchange", "network", "symbol", "market_id", "started_ms", "last_ms", "stopped_ms",
            )}
            observed["execution_source"] = "shadow"
            observed.update(dict.fromkeys((
                "account", "hedge_account", "open_orders", "position", "avg_cost", "realized", "fees",
                "volume", "fills", "buy_volume", "sell_volume", "stream_lost", "rejected", "unrealized",
                "net_pnl", "total_pnl", "equity_change", "equity_attribution", "combined_pnl", "hedge_position",
                "hedge_avg_cost", "hedge_realized", "hedge_fees", "hedge_volume", "hedge_fills",
                "hedge_net_pnl", "hedge_total_pnl", "hedge_unrealized",
            )))
            if snapshot:
                snapshot = {k: v if k in SHADOW_OBSERVATIONS else None for k, v in snapshot.items()}
            return observed, snapshot
        sequential = exchange in SEQUENTIAL_PRIMARY
        has_activity = exchange in BASIS_ACTIVITY_EXCHANGES
        cycle_stats = (
            self._pair_basis_cycle_stats(sid, now_ms=now_ms, snapshot=snapshot)
            if exchange in PAIR_EXCHANGES
            else None
        )
        if sequential:
            source = "basis_fills"
        elif exchange in ARCUS_XYZ_EXCHANGES:
            source = "hedge_fills"
        elif exchange in PAIR_EXCHANGES:
            source = "pair_basis_cycles" if cycle_stats is not None else "snapshots"
        else:
            source = "orders"
        enriched = {
            **session,
            **self._session_pnl(session, snapshot, now_ms),
            "execution_source": source,
            "open_orders": None,
        }
        enriched.pop("basis_last_fill_report_ms", None)
        if exchange != "arcus_xyz_portfolio":
            enriched.pop("snapshot_scope", None)
        for key in LIGHTER_GAP_FIELDS:
            enriched.pop(f"lighter_{key}", None)
        if source == "orders":
            if (exchange in ("lighter", "lighter_robinhood") and snapshot
                    and (snapshot["fill_count"] or 0) > session["fills"]):
                # The tracker observed more fills than reached the ledger. Keep
                # the observed rows, but never value them as a complete position.
                enriched["inventory_fill_gap"] = snapshot["fill_count"] - session["fills"]
                enriched.update(position=None, avg_cost=None, realized=None, fees=None,
                                unrealized=None, net_pnl=None, total_pnl=None, combined_pnl=None)
                valuation = enriched["valuation"]
                valuation["lighter"].update(quality="missing", realized="unknown",
                                            fees="unknown", unrealized="unknown")
                valuation["combined_quality"] = "missing"
                valuation["missing"].append("lighter_fill_ledger_incomplete")
            enriched["open_orders"] = self.db.execute(
                "SELECT count(*) FROM orders WHERE session_id=? AND status IN ('open','partial')", (sid,),
            ).fetchone()[0]
        else:
            # Defaults in the SQLite accounting rows are not observed values.
            for key in ("avg_cost", "buy_volume", "sell_volume", "volume", "fills", "stream_lost", "rejected"):
                enriched[key] = None
            enriched["position"] = snapshot["exchange_position"] if snapshot and not has_activity else None
        if has_activity:
            enriched["basis_activity"] = basis_activity(exchange, snapshot)
            # Older Arcus portfolio files interleave single-slot signed positions
            # and whole-portfolio residuals. A zero cannot prove all slots are flat.
            if (exchange == "arcus_xyz_portfolio" and session.get("snapshot_scope") != "portfolio"
                    and enriched["basis_activity"]):
                enriched["basis_activity"]["abs_net_imbalance"] = None
            # A single average cost or position across unrelated symbols has no unit.
            enriched.update(hedge_position=None, hedge_avg_cost=None, hedge_realized=None)
        if exchange in PAIR_EXCHANGES and cycle_stats is not None:
            is_flat_pair = _is_pair_session_flat(exchange, snapshot)
            cycle_stats = dict(cycle_stats)
            if not is_flat_pair and cycle_stats["closed_round_trips"] == 0:
                cycle_stats["realized_net_cash_usd"] = None
                cycle_stats["trade_cash_usd"] = None
                cycle_stats["net_bps"] = None
            enriched["pair_basis_cycles"] = cycle_stats
            enriched["fills"] = cycle_stats["count"]
            enriched["volume"] = cycle_stats["gross_volume_usd"]
            enriched["fees"] = (
                cycle_stats["est_fee_usd"]
                if cycle_stats["est_fee_usd"] is not None
                else (snapshot["total_fees"] if snapshot else None)
            )
            enriched["realized"] = (
                cycle_stats["trade_cash_usd"]
                if cycle_stats["trade_cash_usd"] is not None
                else cycle_stats["realized_net_cash_usd"]
            )
            enriched["net_pnl"] = cycle_stats["realized_net_cash_usd"]
            all_cycles_closed = (
                cycle_stats["open_pairs"] == 0 and cycle_stats["incomplete_count"] == 0
            )
            if (
                is_flat_pair
                and all_cycles_closed
                and cycle_stats["realized_net_cash_usd"] is not None
            ):
                enriched["unrealized"] = 0.0
                enriched["total_pnl"] = cycle_stats["realized_net_cash_usd"]
                enriched["combined_pnl"] = cycle_stats["realized_net_cash_usd"]
            else:
                enriched["unrealized"] = None
                enriched["total_pnl"] = None
                enriched["combined_pnl"] = None
            valuation = enriched["valuation"]
            valuation["missing"] = [m for m in valuation["missing"] if m != "pair_basis_fill_ledger"]
            if cycle_stats["incomplete_count"] > 0:
                valuation["missing"].append("pair_basis_incomplete_cash_cycle")
                unr_q = "flat" if is_flat_pair and cycle_stats["open_pairs"] == 0 else "unknown"
                valuation["lighter"].update(realized="unknown", fees="unknown", unrealized=unr_q, quality="unknown")
                valuation["hedge"].update(realized="unknown", fees="unknown", unrealized=unr_q, quality="unknown")
                valuation["combined_quality"] = "unknown"
            else:
                valuation["missing"].append("pair_basis_cycle_estimated")
                flat_complete = is_flat_pair and cycle_stats["open_pairs"] == 0
                if not flat_complete:
                    valuation["missing"].append("pair_basis_open_unrealized")
                real_q = "estimated" if cycle_stats["realized_net_cash_usd"] is not None else "unknown"
                unr_q = "flat" if flat_complete else "unknown"
                comb_q = "estimated" if flat_complete else "unknown"
                valuation["lighter"].update(realized=real_q, fees="estimated", unrealized=unr_q, quality=comb_q)
                valuation["hedge"].update(realized=real_q, fees="estimated", unrealized=unr_q, quality=comb_q)
                valuation["combined_quality"] = comb_q
        if exchange == "arcus_xyz_basis":
            net = snapshot["confirmed_position"] if snapshot else None
            primary = enriched["position"]
            # Reconciled inventory and recorded trades can diverge, e.g. when
            # the runner inherited inventory or a fill record was dropped.
            hedge = net - primary if net is not None and primary is not None else (
                session["hedge_position"] if session["hedge_fills"] else None
            )
            enriched["hedge_position"] = hedge
            if hedge is None or abs(hedge - session["hedge_position"]) > EPS:
                enriched.update(hedge_avg_cost=None, hedge_realized=None, hedge_unrealized=None,
                                hedge_net_pnl=None, hedge_total_pnl=None)
                valuation = enriched["valuation"]
                valuation["hedge"].update(quality="unknown", realized="unknown", unrealized="unknown")
                valuation["missing"].append("hedge_inventory_reconciliation")
            if snapshot:
                # These generic snapshot fields are left at Rust's default.
                snapshot.update(available_balance=None, margin_usage=None)
        if sequential or exchange in PAIR_EXCHANGES:
            enriched.update(hedge_avg_cost=None, hedge_fees=None, hedge_realized=None, hedge_volume=None,
                            hedge_fills=None)
        if sequential:
            # The observed trades cannot certify a continuous fill ledger for either leg.
            enriched["basis_fill_coverage"] = self._basis_fill_coverage(session)
            enriched["hedge_position"] = snapshot.get("hedge_exchange_position") if snapshot else None
            if snapshot and snapshot.get("equity") is None:
                pair = self.db.execute(
                    "SELECT ts_ms, equity, primary_equity, hedge_equity, daily_loss_day_start_ms,"
                    " daily_loss_start_equity, daily_loss_limit_pct FROM snapshots"
                    " WHERE session_id=? AND equity IS NOT NULL AND hedge_equity IS NOT NULL"
                    " ORDER BY ts_ms DESC LIMIT 1",
                    (session["session_id"],),
                ).fetchone()
                if (
                    pair is not None
                    and 0 <= snapshot["ts_ms"] - pair["ts_ms"] <= BASIS_EQUITY_FRESH_MS
                    and 0 <= now_ms - pair["ts_ms"] <= BASIS_EQUITY_FRESH_MS
                ):
                    snapshot["paired_equity"] = pair["equity"]
                    snapshot["paired_primary_equity"] = pair["primary_equity"]
                    snapshot["paired_hedge_equity"] = pair["hedge_equity"]
                    snapshot["paired_equity_ts_ms"] = pair["ts_ms"]
                    snapshot["paired_daily_loss_day_start_ms"] = pair["daily_loss_day_start_ms"]
                    snapshot["paired_daily_loss_start_equity"] = pair["daily_loss_start_equity"]
                    snapshot["paired_daily_loss_limit_pct"] = pair["daily_loss_limit_pct"]
        else:
            for field in ("systemd_unit", "primary_account_id", "primary_market_id", "hedge_market_id"):
                enriched.pop(field, None)
            if snapshot:
                for name, _ in BASIS_SNAPSHOT_FIELDS:
                    snapshot.pop(name, None)
        if snapshot:
            # Omit absent M51 columns so legacy/non-M51 snapshots keep exact schema compatibility.
            for name, _ in M51_SNAPSHOT_MIGRATIONS:
                if snapshot.get(name) is None:
                    snapshot.pop(name, None)
        enriched["equity_attribution"] = compute_equity_attribution(enriched, snapshot)
        return enriched, snapshot

    @locked
    def sessions(self, limit=50, now_ms=None):
        now_ms = now_ms or int(time.time() * 1000)
        rows = self._rows("SELECT * FROM sessions WHERE session_id NOT IN held_history"
                          " ORDER BY started_ms DESC, session_id DESC LIMIT ?", (limit,))
        return [self._enrich_session(row, now_ms)[0] for row in rows]

    @locked
    def latest_snapshot(self, session_id):
        row = self.db.execute("SELECT * FROM snapshots WHERE session_id=? ORDER BY ts_ms DESC LIMIT 1",
                              (session_id,)).fetchone()
        return dict(row) if row else None

    def _primary_ledger_missing(self, since_ms, session_id=None):
        """Whether a session in this window has no primary fill ledger.

        The window can span multiple sessions. A missing primary ledger
        invalidates the PnL aggregate even when other sessions have fills, so
        every window-shaped PnL report must apply this same test. Callers build
        their own WHERE and parameters; this builds its own.
        """
        routes = (*SNAPSHOT_ONLY_BASIS_EXCHANGES, *SEQUENTIAL_PRIMARY)
        snap_in = "(" + ",".join("?" for _ in SNAPSHOT_ONLY_BASIS_EXCHANGES) + ")"
        args = (since_ms, *routes, since_ms, *SNAPSHOT_ONLY_BASIS_EXCHANGES, since_ms)
        return self.db.execute(
            f"SELECT 1 FROM sessions AS s WHERE ({SHADOW_SQL}"
            f" OR (last_ms>=? AND {INVENTORY_GAP_SQL})"
            f" OR (exchange IN ({','.join('?' for _ in routes)})"
            f" AND (last_ms>=? OR (exchange NOT IN {snap_in} AND stopped_ms IS NULL"
            f" AND NOT EXISTS ({BASIS_SUCCESSOR_BEFORE})))))"
            + (" AND session_id=?" if session_id is not None else " AND session_id IN default_session_ids")
            + " LIMIT 1",
            args if session_id is None else (*args, session_id),
        ).fetchone() is not None

    def _session_has_pair_basis_cycles(self, session_id):
        return self.db.execute(
            "SELECT 1 FROM pair_basis_cycles WHERE session_id=? LIMIT 1",
            (session_id,),
        ).fetchone() is not None

    def _is_zero_cycle_m51_session(self, session_id, snapshot=None):
        snap = self.latest_snapshot(session_id) if snapshot is None else snapshot
        if snap is None or snap.get("halt_state") is None:
            return False
        return (
            int(snap.get("fill_count") or 0) == 0
            and int(snap.get("orders_rejected") or 0) == 0
            and int(snap.get("dropped") or 0) == 0
        )

    def _session_is_cycle_backed_m51(self, session_id, snapshot=None):
        return self._session_has_pair_basis_cycles(session_id) or self._is_zero_cycle_m51_session(
            session_id, snapshot=snapshot
        )

    def _pair_basis_cycle_stats(self, session_id, now_ms=None, snapshot=None):
        rows = self.db.execute(
            "SELECT session_id, ts_ms, offset, pair_id, direction, kind, qty, second_filled,"
            " orphan_unwound, residual, realized_edge_bps, net_edge_bps, est_trade_cash_usd,"
            " est_fee_usd, est_net_cash_usd, gross_notional_usd, exec_ms"
            " FROM pair_basis_cycles WHERE session_id=? ORDER BY ts_ms ASC, offset ASC",
            (session_id,),
        ).fetchall()
        count = len(rows)
        if count == 0:
            if not self._is_zero_cycle_m51_session(session_id, snapshot=snapshot):
                return None
            stats: dict[str, Any] = {
                "count": 0,
                "closed_round_trips": 0,
                "open_pairs": 0,
                "priced_count": 0,
                "incomplete_count": 0,
                "realized_net_cash_usd": 0.0,
                "trade_cash_usd": 0.0,
                "est_fee_usd": 0.0,
                "gross_volume_usd": 0.0,
                "avg_realized_edge_bps": None,
                "avg_net_edge_bps": None,
                "net_bps": None,
                "winning": 0,
                "losing": 0,
                "orphan_unwind_cycles": 0,
                "avg_exec_ms": None,
            }
            if now_ms is not None:
                stats["recent_orphan_unwinds"] = 0
            return stats

        analysis = _analyze_pair_basis_cycles(rows)
        closed = analysis["closed_round_trips"]
        open_pairs = analysis["open_pairs"]
        priced_count = sum(1 for r in rows if r["est_net_cash_usd"] is not None)
        incomplete_count = analysis["incomplete_count"]
        fee_vals = [float(r["est_fee_usd"]) for r in rows if r["est_fee_usd"] is not None]
        fee_usd = sum(fee_vals) if len(fee_vals) == count else None
        vol_vals = [float(r["gross_notional_usd"]) for r in rows if r["gross_notional_usd"] is not None]
        volume_usd = sum(vol_vals) if len(vol_vals) == count else None
        realized_edges = [float(r["realized_edge_bps"]) for r in rows if r["realized_edge_bps"] is not None]
        net_edges = [float(r["net_edge_bps"]) for r in rows if r["net_edge_bps"] is not None]
        exec_vals = [float(r["exec_ms"]) for r in rows if r["exec_ms"] is not None]
        orphan_cycles = sum(1 for r in rows if float(r["orphan_unwound"] or 0.0) > EPS)

        if incomplete_count > 0:
            net_cash = None
            trade_cash = None
            winning = None
            losing = None
            net_bps = None
        elif not closed:
            net_cash = None
            trade_cash = None
            winning = 0
            losing = 0
            net_bps = None
        else:
            net_cash = sum(float(rt["net_cash"]) for rt in closed)
            trade_cash = (
                sum(float(rt["trade_cash"]) for rt in closed)
                if all(rt["trade_cash"] is not None for rt in closed)
                else None
            )
            closed_vol = (
                sum(float(rt["volume"]) for rt in closed)
                if all(rt["volume"] is not None for rt in closed)
                else None
            )
            winning = sum(1 for rt in closed if float(rt["net_cash"]) > EPS)
            losing = sum(1 for rt in closed if float(rt["net_cash"]) < -EPS)
            net_bps = (
                net_cash / closed_vol * 1e4
                if closed_vol is not None and closed_vol > 0
                else None
            )

        stats = {
            "count": count,
            "closed_round_trips": len(closed),
            "open_pairs": open_pairs,
            "priced_count": priced_count,
            "incomplete_count": incomplete_count,
            "realized_net_cash_usd": net_cash,
            "trade_cash_usd": trade_cash,
            "est_fee_usd": fee_usd,
            "gross_volume_usd": volume_usd,
            "avg_realized_edge_bps": sum(realized_edges) / len(realized_edges) if realized_edges else None,
            "avg_net_edge_bps": sum(net_edges) / len(net_edges) if net_edges else None,
            "net_bps": net_bps,
            "winning": winning,
            "losing": losing,
            "orphan_unwind_cycles": orphan_cycles,
            "avg_exec_ms": sum(exec_vals) / len(exec_vals) if exec_vals else None,
        }
        if now_ms is not None:
            cutoff = max(0, int(now_ms) - ORPHAN_UNWIND_RECENT_WINDOW_MS)
            stats["recent_orphan_unwinds"] = sum(
                1 for r in rows
                if int(r["ts_ms"]) >= cutoff and float(r["orphan_unwound"] or 0.0) > EPS
            )
        return stats

    def _scope_is_cycle_backed_pair_basis(self, since_ms, session_id=None):
        if session_id is not None:
            sess = self._visible_session(session_id)
            return bool(
                sess
                and sess["exchange"] in PAIR_EXCHANGES
                and self._session_is_cycle_backed_m51(session_id)
            )
        rows = self.db.execute(
            "SELECT session_id, exchange FROM sessions WHERE session_id IN default_session_ids"
            " AND last_ms>=?",
            (since_ms,),
        ).fetchall()
        if not rows:
            return False
        return all(
            row["exchange"] in PAIR_EXCHANGES and self._session_is_cycle_backed_m51(row["session_id"])
            for row in rows
        )

    def _pair_basis_cycle_window(self, since_ms, session_id=None):
        scope, args = _trade_scope(session_id)
        all_rows = self.db.execute(
            "SELECT session_id, ts_ms, offset, pair_id, direction, kind, qty, second_filled,"
            " orphan_unwound, residual, est_trade_cash_usd, est_fee_usd, est_net_cash_usd,"
            f" gross_notional_usd FROM pair_basis_cycles WHERE {scope}"
            " ORDER BY session_id ASC, ts_ms ASC, offset ASC",
            args,
        ).fetchall()
        win_rows = [r for r in all_rows if int(r["ts_ms"]) >= since_ms]
        fills = len(win_rows)
        vol_vals = [float(r["gross_notional_usd"]) for r in win_rows if r["gross_notional_usd"] is not None]
        volume = sum(vol_vals) if len(vol_vals) == fills else None
        fee_vals = [float(r["est_fee_usd"]) for r in win_rows if r["est_fee_usd"] is not None]
        fees = sum(fee_vals) if len(fee_vals) == fills else None

        analysis = _analyze_pair_basis_cycles(all_rows)
        closed_in_win = [rt for rt in analysis["closed_round_trips"] if int(rt["close_ts_ms"]) >= since_ms]
        win_incomplete = (
            analysis["incomplete_count"] > 0
            or any(not rt["complete"] for rt in closed_in_win)
        )
        if win_incomplete:
            return {
                "fills": fills, "volume": volume, "realized": None, "fees": None,
                "rebates": None, "buy_volume": None, "sell_volume": None,
                "winning": None, "losing": None, "net_pnl": None,
                "win_rate": None, "net_bps": None,
            }
        if not closed_in_win:
            net_pnl = 0.0 if fills == 0 else None
            realized = 0.0 if fills == 0 else None
            return {
                "fills": fills,
                "volume": volume,
                "realized": realized,
                "fees": fees,
                "rebates": 0.0 if fees is not None else None,
                "buy_volume": None,
                "sell_volume": None,
                "winning": 0,
                "losing": 0,
                "net_pnl": net_pnl,
                "win_rate": None,
                "net_bps": None,
            }
        net_pnl = sum(float(rt["net_cash"]) for rt in closed_in_win)
        realized = (
            sum(float(rt["trade_cash"]) for rt in closed_in_win)
            if all(rt["trade_cash"] is not None for rt in closed_in_win)
            else net_pnl
        )
        closed_vol = (
            sum(float(rt["volume"]) for rt in closed_in_win)
            if all(rt["volume"] is not None for rt in closed_in_win)
            else None
        )
        winning = sum(1 for rt in closed_in_win if float(rt["net_cash"]) > EPS)
        losing = sum(1 for rt in closed_in_win if float(rt["net_cash"]) < -EPS)
        closes = winning + losing
        return {
            "fills": fills,
            "volume": volume,
            "realized": realized,
            "fees": fees,
            "rebates": 0.0 if fees is not None else None,
            "buy_volume": None,
            "sell_volume": None,
            "winning": winning,
            "losing": losing,
            "net_pnl": net_pnl,
            "win_rate": winning / closes if closes else None,
            "net_bps": net_pnl / closed_vol * 1e4 if closed_vol is not None and closed_vol > 0 else None,
        }

    def _window(self, since_ms, session_id=None):
        if self._scope_is_cycle_backed_pair_basis(since_ms, session_id):
            return self._pair_basis_cycle_window(since_ms, session_id)
        scope, args = _trade_scope(session_id)
        row = self.db.execute(
            "SELECT count(*) AS fills, coalesce(sum(notional),0) AS volume,"
            " coalesce(sum(realized_delta),0) AS realized, coalesce(sum(fee),0) AS fees,"
            " coalesce(sum(CASE WHEN fee<0 THEN -fee ELSE 0 END),0) AS rebates,"
            " coalesce(sum(CASE WHEN side='buy' THEN notional ELSE 0 END),0) AS buy_volume,"
            " coalesce(sum(CASE WHEN side='sell' THEN notional ELSE 0 END),0) AS sell_volume,"
            " coalesce(sum(CASE WHEN realized_delta>0 THEN 1 ELSE 0 END),0) AS winning,"
            " coalesce(sum(CASE WHEN realized_delta<0 THEN 1 ELSE 0 END),0) AS losing"
            f" FROM fills WHERE ts_ms>=? AND {scope}", (since_ms, *args)).fetchone()
        result = dict(row)
        result["net_pnl"] = result["realized"] - result["fees"]
        closes = result["winning"] + result["losing"]
        result["win_rate"] = result["winning"] / closes if closes else None
        result["net_bps"] = result["net_pnl"] / result["volume"] * 1e4 if result["volume"] > 0 else None
        if self._primary_ledger_missing(since_ms, session_id):
            result.update(realized=None, fees=None, rebates=None, winning=None, losing=None,
                          net_pnl=None, net_bps=None, win_rate=None, volume=None, fills=None,
                          buy_volume=None, sell_volume=None)
        return result

    def _hedge_sources(self, session_id):
        price = {"fill": 0, "limit": 0, "unknown": 0}
        fee = {"configured_rate": 0, "unknown": 0}
        for row in self.db.execute(
                "SELECT price_source, fee_source, count(*) AS n FROM hedge_fills WHERE session_id=?"
                " GROUP BY price_source, fee_source", (session_id,)):
            price[row["price_source"] if row["price_source"] in HEDGE_PRICE_SOURCES else "unknown"] += row["n"]
            fee[row["fee_source"] if row["fee_source"] in HEDGE_FEE_SOURCES else "unknown"] += row["n"]
        return price, fee

    def _lighter_fee_sources(self, session_id):
        counts = dict.fromkeys((*LIGHTER_FEE_SOURCES, "unknown"), 0)
        for row in self.db.execute("SELECT fee_source, count(*) AS n FROM fills WHERE session_id=?"
                                   " GROUP BY fee_source", (session_id,)):
            source = row["fee_source"]
            counts[source if source in LIGHTER_FEE_SOURCES else "unknown"] += row["n"]
        return counts

    @staticmethod
    def _mark(session, snapshot, mid, now_ms):
        """Where the mark came from and how old its evidence is.

        Three clocks meet here: `feed_ms` is the feeder's SHM timestamp
        (mostly venue time), `sampled_ms` the strategy host's wall clock and
        `now_ms` the monitor's. `snapshot_ms` is only when the record was
        written; a later snapshot can carry an old price.

        Freshness is `clock_mismatch` when the known times contradict the
        required order feed <= sampled <= now; ages are then None, never
        clamped, and the raw times stay for diagnosis. `unknown` means a time
        is missing. Skew that keeps that order is not detectable here.
        """
        if mid is None:
            return {"price": None, "source": None, "snapshot_ms": snapshot["ts_ms"] if snapshot else None,
                    "sampled_ms": None, "feed_ms": None, "sample_age_ms": None,
                    "feed_age_ms": None, "freshness": "none",
                    "scope": "both legs marked to the strategy reference mid"}
        sampled, feed = snapshot.get("mark_sampled_ms"), snapshot.get("mark_feed_ms")
        known = [t for t in (feed, sampled) if t is not None]
        mismatch = (any(t > now_ms for t in known)
                    or (feed is not None and sampled is not None and feed > sampled))
        if mismatch:
            freshness = "clock_mismatch"
        elif feed is None or sampled is None:
            freshness = "unknown"  # legacy record or no feed time behind the sample
        elif session.get("stopped_ms"):
            freshness = "historical"  # last mark of a stopped session
        else:
            freshness = "observed"  # times consistent; see the ages

        def age(ts):
            return None if mismatch or ts is None else now_ms - ts

        return {"price": mid, "source": snapshot.get("mark_source") or "unknown",
                "snapshot_ms": snapshot["ts_ms"], "sampled_ms": sampled, "feed_ms": feed,
                "sample_age_ms": age(sampled), "feed_age_ms": age(feed), "freshness": freshness,
                "scope": "both legs marked to the strategy reference mid"}

    def _session_pnl(self, session, snapshot, now_ms):
        """PnL fields plus `valuation`, which labels where each number came from.

        A nonzero position without a valid mark has unknown unrealized PnL, so
        it and every total built on it are None. A flat position is exactly 0.
        """
        mid = snapshot["mid"] if snapshot and (snapshot["mid"] or 0) > 0 else None
        missing = []

        def mark(position, avg_cost):
            if abs(position) <= EPS:
                return 0.0, "flat"
            if mid is None:
                return None, "missing"
            return position * (mid - avg_cost), "estimated"

        def worst(*labels):
            label = max(labels, key=QUALITY_RANK.__getitem__)
            return "reported" if QUALITY_RANK[label] == 0 else label

        net = session["realized"] - session["fees"]
        unrealized, lighter_mark = mark(session["position"], session["avg_cost"])
        total = None if unrealized is None else net + unrealized
        # Lighter prices and sizes come from venue fill events. Each fee is the
        # rate its trade declared for this account's role times price and
        # size, so even a fully rated session is an estimate of the charge.
        # One fill without a usable rate, or from an older writer, makes the
        # fee total unknown, even when that fill's number is 0.
        lighter_fee = self._lighter_fee_sources(session["session_id"])
        rated = sum(lighter_fee[name] for name in LIGHTER_RATED)
        lighter_fees = ("none" if not sum(lighter_fee.values())
                        else "estimated" if rated == sum(lighter_fee.values()) else "unknown")
        lighter = {"realized": "reported", "fees": lighter_fees, "unrealized": lighter_mark,
                   "fee_sources": lighter_fee,
                   "quality": worst("reported", lighter_fees, lighter_mark)}

        price, fee = self._hedge_sources(session["session_id"])
        # Average cost carries every earlier price into later realized PnL, so
        # one limit or unknown price taints the whole leg.
        hedge_realized = ("none" if not sum(price.values()) else "unknown" if price["unknown"]
                          else "estimated" if price["limit"] else "reported")
        hedge_fees = ("none" if not sum(fee.values()) else "unknown" if fee["unknown"]
                      else "estimated")
        hedge_net = session["hedge_realized"] - session["hedge_fees"]
        # The hedge is marked to the same reference mid as Lighter; venue basis
        # makes this approximate.
        hedge_unrealized, hedge_mark = mark(session["hedge_position"], session["hedge_avg_cost"])
        hedge_total = None if hedge_unrealized is None else hedge_net + hedge_unrealized
        hedge = {"realized": hedge_realized, "fees": hedge_fees, "unrealized": hedge_mark,
                 "price_sources": price, "fee_sources": fee,
                 "quality": worst(hedge_realized, hedge_fees, hedge_mark)}

        mark_info = self._mark(session, snapshot, mid, now_ms)
        if "missing" in (lighter_mark, hedge_mark):
            missing.append("mark_price")
        elif "estimated" in (lighter_mark, hedge_mark) and mark_info["feed_ms"] is None:
            missing.append("mark_time")
        if rated:
            missing.append("lighter_actual_fee")
        if lighter_fee["missing"] + lighter_fee["invalid"] + lighter_fee["role_unknown"]:
            missing.append("lighter_fee_rate")
        if lighter_fee["unknown"]:
            missing.append("lighter_fee_source")
        if price["limit"]:
            missing.append("hedge_fill_price")
        if price["unknown"]:
            missing.append("hedge_price_source")
        if fee["configured_rate"]:
            missing.append("hedge_actual_fee")
        if fee["unknown"]:
            missing.append("hedge_fee_source")
        missing.append("funding")
        sequential_primary = SEQUENTIAL_PRIMARY.get(session["exchange"])
        primary_missing = session["exchange"] in SNAPSHOT_ONLY_BASIS_EXCHANGES or sequential_primary is not None
        if primary_missing:
            has_primary_source = (session["exchange"], "primary") in BASIS_FILL_SOURCES \
                and session.get("primary_account_id") is not None and session.get("primary_market_id") is not None
            primary_label = sequential_primary or (
                "pair_basis" if session["exchange"] in PAIR_EXCHANGES else "arcus"
            )
            missing.append(f"{primary_label}_fill_ledger_incomplete" if has_primary_source
                           else f"{primary_label}_fill_ledger")
            lighter.update(realized="unknown", fees="unknown", unrealized="unknown", quality="unknown")
            net = total = unrealized = None
        if sequential_primary is not None:
            has_hedge_source = (session["exchange"], "hedge") in BASIS_FILL_SOURCES \
                and session.get("hedge_account") is not None and session.get("hedge_market_id") is not None
            missing.append("lighter_hedge_fill_ledger_incomplete" if has_hedge_source else "lighter_hedge_fill_ledger")
        if sequential_primary is not None or session["exchange"] in BASIS_ACTIVITY_EXCHANGES:
            hedge.update(realized="unknown", fees="unknown", unrealized="unknown", quality="unknown")
            hedge_net = hedge_total = hedge_unrealized = None
        start_equity = snapshot["session_start_equity"] if snapshot else 0.0
        return {
            **({"realized": None, "fees": None} if primary_missing else {}),
            "unrealized": unrealized, "net_pnl": net, "total_pnl": total,
            "hedge_unrealized": hedge_unrealized, "hedge_net_pnl": hedge_net,
            "hedge_total_pnl": hedge_total,
            "combined_pnl": None if total is None or hedge_total is None else total + hedge_total,
            "equity_change": (snapshot["equity"] - start_equity if snapshot and snapshot["equity"] is not None
                              and start_equity and start_equity > 0 else None),
            "valuation": {
                "mark": mark_info,
                "lighter": lighter, "hedge": hedge,
                "combined_quality": worst(lighter["quality"], hedge["quality"]),
                "missing": missing, "excluded": ["funding"],
                "scope": "strategy session trades, not account equity"},
        }

    @locked
    def summary(self, now_ms=None, session_id=None):
        now_ms = now_ms or int(time.time() * 1000)
        day_start = now_ms - now_ms % 86_400_000
        if session_id is None:
            session = self.latest_session()
        else:
            session = self._visible_session(session_id)
            if session is None:
                raise ValueError("unknown session")
        current, snapshot = (None, None) if not session else self._enrich_session(session, now_ms)
        return {
            "session": current,
            "snapshot": snapshot,
            "windows": {
                "today": self._window(day_start, session_id=session_id),
                "24h": self._window(now_ms - 86_400_000, session_id=session_id),
                "7d": self._window(now_ms - 7 * 86_400_000, session_id=session_id),
                "all": self._window(0, session_id=session_id),
            },
        }

    @locked
    def alert_summary(self, now_ms=None):
        """Return latest summary augmented with per-unit sessions for isolated alerting."""
        now_ms = int(time.time() * 1000) if now_ms is None else now_ms
        payload = self.summary(now_ms=now_ms)
        payload["unit_sessions"] = self.unit_summaries(now_ms=now_ms)
        pair = payload["unit_sessions"].get(PAIR_UNIT)
        if pair and pair["session"]:
            row = self.db.execute(
                "SELECT manifest FROM quote_consumption WHERE session_id=?", (pair["session"]["session_id"],)
            ).fetchone()
            if row and row["manifest"]:
                try:
                    pair["quote_consumption"] = json.loads(row["manifest"])
                except (TypeError, ValueError):
                    pass  # The rules report unknown coverage instead of resolving prior warnings.
        return payload

    @locked
    def fills(self, limit=200, before_ms=None, session_id=None):
        return self._fill_rows("fills", limit, before_ms, session_id)

    @locked
    def hedge_fills(self, limit=200, before_ms=None, session_id=None):
        return self._fill_rows("hedge_fills", limit, before_ms, session_id)

    def _fill_rows(self, table, limit, before_ms, session_id):
        scope, params = _trade_scope(session_id)
        clauses, args = [scope], list(params)
        if before_ms is not None:
            clauses.append("ts_ms<?")
            args.append(before_ms)
        # The missing fill's position in the sequence is unknown. Neither the
        # running costs nor realized deltas are reliable for the affected book.
        invalid = "s.exchange='arcus_xyz_portfolio'" if table == "hedge_fills" else INVENTORY_GAP_SQL
        rows = self._rows("SELECT f.*, EXISTS(SELECT 1 FROM sessions AS s WHERE s.session_id=f.session_id"
                          f" AND {invalid}) AS _invalid_cost FROM {table} AS f WHERE {' AND '.join(clauses)}"
                          " ORDER BY ts_ms DESC, offset DESC, session_id DESC LIMIT ?", (*args, limit))
        for row in rows:
            if row.pop("_invalid_cost"):
                row["realized_delta"] = None
                if table == "fills":
                    row.update(position_after=None, avg_cost_after=None, net_pnl_after=None)
        return rows

    def _basis_fill_coverage(self, session):
        pending = self.db.execute("SELECT 1 FROM basis_fill_history WHERE session_id=?",
                                  (session["session_id"],)).fetchone() is not None
        totals = {row["leg"]: row for row in self._rows(
            "WITH entries AS (SELECT *, CASE WHEN integrity_conflict=0 AND quote_asset='USD' THEN notional END AS usd,"
            " CASE WHEN integrity_conflict=0 AND evidence_source='arcus_order_fills' AND fee_source='reported'"
            " AND fee_asset='USD' AND quote_asset='USD' THEN fee_usd END AS reported_fee FROM basis_fills"
            " WHERE session_id=? AND duplicate_of IS NULL)"
            " SELECT leg,count(CASE WHEN integrity_conflict=0 THEN 1 END) AS observed_count,"
            " sum(integrity_conflict) AS conflicts,count(usd) AS usd_count,decimal_sum(usd) AS notional,"
            " count(reported_fee) AS usd_fee_count,decimal_sum(reported_fee) AS fees FROM entries GROUP BY leg",
            (session["session_id"],))}
        coverage = {}
        for leg in ("primary", "hedge"):
            acct = session["primary_account_id"] if leg == "primary" else session["hedge_account"]
            registered = (session["exchange"], leg) in BASIS_FILL_SOURCES and acct is not None \
                and session[f"{leg}_market_id"] is not None
            row = totals.get(leg)
            notional = row["notional"] if row and not pending else None
            fees = row["fees"] if row and not pending else None
            coverage[leg] = {"coverage": "partial" if registered else "unavailable",
                             "observed_count": row["observed_count"] if row else 0,
                             "conflicted_count": row["conflicts"] if row else 0,
                             "history_recheck_pending": pending and row is not None,
                             "usd_count": row["usd_count"] if row else 0,
                             "observed_notional_usd_exact": notional,
                             "observed_notional_usd": float(notional) if notional is not None else None,
                             "usd_fee_count": row["usd_fee_count"] if row else 0,
                             "observed_fees_usd_exact": fees,
                             "observed_fees_usd": float(fees) if fees is not None else None}
        if session["stopped_ms"] is not None:
            coverage["hedge"]["lighter_fill_gaps"] = _lighter_fill_gaps(
                {key: session[f"lighter_{key}"] for key in LIGHTER_GAP_FIELDS}
            )
        return coverage

    @locked
    def basis_fills(self, session_id, limit=200, before_offset=None):
        session = self._visible_session(session_id)
        if not session or session["exchange"] not in SEQUENTIAL_PRIMARY:
            raise ValueError("basis fills require an existing sequential basis session")
        # Byte offsets provide a stable cursor even when multiple fills share a millisecond.
        where, args = "session_id=? AND duplicate_of IS NULL AND integrity_conflict=0", [session_id]
        if before_offset is not None:
            if integer(before_offset, None) is None or before_offset < 0:
                raise ValueError("invalid basis fill cursor")
            where += " AND offset<?"
            args.append(before_offset)
        rows = self._rows(f"SELECT * FROM basis_fills WHERE {where} ORDER BY offset DESC LIMIT ?", (*args, limit))
        for row in rows:
            order_index = row.pop("venue_order_id")
            if row["evidence_source"] == "lighter_ws_fills":
                row["order_id_source"] = "venue_order_index" if order_index is not None else "legacy_reference"
                if order_index is not None:
                    row["order_id"] = order_index
            row.pop("duplicate_of")
            row.pop("integrity_conflict")
        return {"coverage": self._basis_fill_coverage(session), "fills": rows}

    @locked
    def orders(self, status="open", limit=200, session_id=None):
        session = self.latest_session() if session_id is None else self._visible_session(session_id)
        if not session or _is_shadow(session):
            return []
        session_id = session["session_id"]
        if status == "open":
            return self._rows("SELECT * FROM orders WHERE session_id=? AND status IN ('open','partial')"
                              " ORDER BY price DESC", (session_id,))
        return self._rows("SELECT * FROM orders WHERE session_id=? ORDER BY updated_ms DESC LIMIT ?",
                          (session_id, limit))

    @locked
    def pair_basis_cycles(self, limit=200, before_ms=None, session_id=None):
        scope, params = _trade_scope(session_id)
        clauses, args = [scope], list(params)
        if before_ms is not None:
            clauses.append("ts_ms<?")
            args.append(before_ms)
        return self._rows(
            f"SELECT * FROM pair_basis_cycles WHERE {' AND '.join(clauses)}"
            " ORDER BY ts_ms DESC, offset DESC, session_id DESC LIMIT ?",
            (*args, limit),
        )

    @locked
    def pnl_series(self, bucket="5m", since_ms=0, session_id=None):
        width = self.BUCKETS[bucket]
        session = self.latest_session() if session_id is None else self._visible_session(session_id)
        if session_id is not None and session is None:
            raise ValueError("unknown session")
        scope, args = _trade_scope(session_id)
        equity_session = session["session_id"] if session and not _is_shadow(session) else None
        if self._scope_is_cycle_backed_pair_basis(since_ms, session_id):
            all_rows = self.db.execute(
                "SELECT session_id, ts_ms, offset, pair_id, direction, kind, qty, second_filled,"
                " orphan_unwound, residual, est_trade_cash_usd, est_fee_usd, est_net_cash_usd,"
                f" gross_notional_usd FROM pair_basis_cycles WHERE {scope}"
                " ORDER BY session_id ASC, ts_ms ASC, offset ASC",
                args,
            ).fetchall()
            analysis = _analyze_pair_basis_cycles(all_rows)
            window_missing = analysis["incomplete_count"] > 0
            cumulative_missing = window_missing or (
                since_ms > 0 and not self._scope_is_cycle_backed_pair_basis(0, session_id)
            )
            buckets: dict[int, dict[str, Any]] = {}
            for r in all_rows:
                ts_val = int(r["ts_ms"])
                if ts_val < since_ms:
                    continue
                t = (ts_val // width) * width
                b = buckets.setdefault(t, {"t": t, "net": 0.0, "volume": 0.0, "fills": 0})
                b["fills"] += 1
                if r["gross_notional_usd"] is not None:
                    b["volume"] += float(r["gross_notional_usd"])
            base_net = 0.0
            for rt in analysis["closed_round_trips"]:
                close_ts = int(rt["close_ts_ms"])
                rt_net = rt["net_cash"]
                if not rt["complete"] or rt_net is None:
                    window_missing = True
                    cumulative_missing = True
                    continue
                if close_ts < since_ms:
                    base_net += float(rt_net)
                else:
                    t = (close_ts // width) * width
                    b = buckets.setdefault(t, {"t": t, "net": 0.0, "volume": 0.0, "fills": 0})
                    b["net"] += float(rt_net)
            rows = [buckets[t] for t in sorted(buckets)]
            cumulative = base_net
            for row in rows:
                if not cumulative_missing:
                    cumulative += float(row["net"])
                    row["cumulative"] = cumulative
                else:
                    row["cumulative"] = None
                if window_missing:
                    row["net"] = None
        else:
            # Cumulative net PnL across sessions (or within the requested session) at the end of each bucket.
            rows = self._rows(
                f"SELECT (ts_ms/?)*? AS t, sum(realized_delta - fee) AS net, sum(notional) AS volume,"
                f" count(*) AS fills FROM fills WHERE ts_ms>=? AND {scope} GROUP BY t ORDER BY t",
                (width, width, since_ms, *args))
            base = self.db.execute(
                f"SELECT coalesce(sum(realized_delta - fee),0) FROM fills WHERE ts_ms<? AND {scope}", (since_ms, *args),
            ).fetchone()[0]
            window_missing = self._primary_ledger_missing(since_ms, session_id)
            # The opening balance also includes fills before the requested window.
            cumulative_missing = window_missing or (
                since_ms > 0 and self._primary_ledger_missing(0, session_id)
            )
            cumulative = base
            for row in rows:
                cumulative += row["net"]
                row["cumulative"] = None if cumulative_missing else cumulative
                if window_missing:
                    row["net"] = None
        # Generic snapshot position/price fields cannot identify a portfolio
        # instrument. Pair Basis leaves them at the writer's default.
        quote = ("NULL AS position, NULL AS mid" if session and session["exchange"] in BASIS_ACTIVITY_EXCHANGES
                 else "exchange_position AS position, mid")
        equity = self._rows(
            # SQLite returns bare columns from the row holding max(ts_ms).
            f"SELECT (ts_ms/?)*? AS t, max(ts_ms) AS last_ts, equity, {quote}"
            " FROM snapshots WHERE ts_ms>=? AND equity>0 AND session_id=? GROUP BY t ORDER BY t",
            (width, width, since_ms, equity_session))
        network = None
        if session:
            network = "mainnet" if session["network"] is None else str(session["network"]).strip().lower()
        return {"bucket": bucket, "network": network, "pnl": rows, "equity": equity,
                "equity_session_id": equity_session, "cumulative_ledger_missing": cumulative_missing,
                "window_ledger_missing": window_missing}

    @locked
    def prune_expired(self, retention_days=14, now_ms=None):
        """Delete stopped sessions older than `retention_days` and trim old snapshots."""
        if retention_days is None or retention_days <= 0:
            return {"sessions": 0, "snapshots": 0, "fills": 0, "hedge_fills": 0,
                    "basis_fills": 0, "pair_basis_cycles": 0, "orders": 0}
        now = int(time.time() * 1000) if now_ms is None else int(now_ms)
        cutoff_ms = now - int(float(retention_days) * 86_400_000)
        expired_ids = [
            row["session_id"]
            for row in self.db.execute(
                "SELECT session_id FROM sessions AS s WHERE session_id NOT IN held_history"
                " AND ((stopped_ms IS NOT NULL AND stopped_ms < ?)"
                f" OR (stopped_ms IS NULL AND EXISTS ({BASIS_SUCCESSOR_BEFORE})))", (cutoff_ms, cutoff_ms),
            ).fetchall()
        ]
        counts = {"sessions": 0, "snapshots": 0, "fills": 0, "hedge_fills": 0,
                  "basis_fills": 0, "pair_basis_cycles": 0, "orders": 0}
        self.db.execute("BEGIN IMMEDIATE")
        try:
            for sid in expired_ids:
                for table in ("snapshots", "fills", "hedge_fills", "basis_fills", "pair_basis_cycles", "orders"):
                    cur = self.db.execute(f"DELETE FROM {table} WHERE session_id=?", (sid,))
                    counts[table] += cur.rowcount
                self.db.execute("DELETE FROM ingest_records WHERE session_id=?", (sid,))
                # Keep ingest_offsets while the JSONL remains on disk so expired sessions are not re-ingested.
                if not (self.source_dir / f"{sid}.jsonl").is_file():
                    self.db.execute("DELETE FROM ingest_offsets WHERE file=?", (f"{sid}.jsonl",))
                self.db.execute("DELETE FROM basis_fill_history WHERE session_id=?", (sid,))
                self.db.execute("DELETE FROM quote_consumption WHERE session_id=?", (sid,))
                cur = self.db.execute("DELETE FROM sessions WHERE session_id=?", (sid,))
                counts["sessions"] += cur.rowcount
            cur = self.db.execute(
                "DELETE FROM snapshots WHERE session_id NOT IN held_history AND ts_ms < ? AND ts_ms < COALESCE("
                "(SELECT MAX(s2.ts_ms) FROM snapshots s2 WHERE s2.session_id = snapshots.session_id), 0)",
                (cutoff_ms,),
            )
            counts["snapshots"] += cur.rowcount
            self.db.execute("COMMIT")
        except BaseException:
            self.db.execute("ROLLBACK")
            raise
        if any(counts.values()):
            self.db.execute("PRAGMA wal_checkpoint(TRUNCATE)")
        return counts


def _verified_for_prune(path, original, offsets):
    # Older readers could advance through Queue events anywhere in a file.
    # Only actual deletion candidates pay for a full, record-bounded check.
    if original.st_size or path.name in offsets:
        inode, end = offsets.get(path.name, (None, 0))
        if inode != original.st_ino or end != original.st_size:
            return False
    try:
        with path.open("rb") as handle:
            if not os.path.samestat(original, os.fstat(handle.fileno())):
                return False
            remaining = original.st_size
            saw_corrupt = saw_typed = False
            while remaining:
                raw = handle.readline(min(remaining, MAX_RECORD_BYTES))
                if not raw.endswith(b"\n"):
                    return False
                remaining -= len(raw)
                try:
                    record = json.loads(raw)
                except ValueError:
                    # Ingest counts complete corrupt lines and advances past them.
                    # Keep scanning: a later Queue event still vetoes deletion.
                    saw_corrupt = True
                    continue
                if _is_queue_event(record):
                    return False
                if not saw_typed and isinstance(record, dict):
                    kind = record.get("type")
                    saw_typed = isinstance(kind, str) and bool(kind.strip())
            # An EOF cursor cannot identify a wholly damaged or untyped source.
            if saw_corrupt and not saw_typed:
                return False
            current = path.stat()
            return (os.path.samestat(original, current) and current.st_size == original.st_size
                    and current.st_mtime_ns == original.st_mtime_ns)
    except (OSError, ValueError, RecursionError):
        return False


def prune_telemetry_dir(
    telemetry_dir,
    max_age_days=7,
    max_total_bytes=200 * 1024 * 1024,
    active_grace_secs=600,
    now_secs=None,
    ingested_offsets=None,
    require_ingested=False,
):
    """Prune closed `*.jsonl` telemetry files by age first, then total size cap.

    When `ingested_offsets` (mapping filename -> (inode, offset)) is supplied or
    `require_ingested=True`, non-empty JSONL files are deleted only after their
    committed SQLite ingest offset matches the exact on-disk size for the matching inode.
    """
    root = Path(telemetry_dir)
    if not root.is_dir():
        return {"deleted": [], "deleted_bytes": 0, "remaining_bytes": 0, "skipped_uningested": []}
    if require_ingested and ingested_offsets is None:
        raise ValueError("require_ingested=True requires ingested_offsets")
    verify_ingest = ingested_offsets is not None
    offsets = ingested_offsets or {}

    now = time.time() if now_secs is None else float(now_secs)
    age_cutoff = None if (max_age_days is None or max_age_days <= 0) else float(max_age_days) * 86_400.0
    byte_cap = None if (max_total_bytes is None or max_total_bytes < 0) else int(max_total_bytes)

    files = []
    for path in root.glob("*.jsonl"):
        if not path.is_file():
            continue
        try:
            st = path.stat()
        except FileNotFoundError:
            continue
        files.append((path, st))
    files.sort(key=lambda item: (item[1].st_mtime, item[0].name))

    total_bytes = sum(st.st_size for _, st in files)
    deleted = []
    deleted_bytes = 0
    skipped_uningested = []

    # Oldest first, so all expired files precede any additional cap removals.
    for path, st in files:
        age = max(0.0, now - st.st_mtime)
        expired = age_cutoff is not None and age > age_cutoff
        over_cap = byte_cap is not None and total_bytes > byte_cap
        if age < active_grace_secs or not (expired or over_cap):
            continue
        if verify_ingest and not _verified_for_prune(path, st, offsets):
            skipped_uningested.append(path.name)
            continue
        os.unlink(path)
        deleted.append(path.name)
        deleted_bytes += st.st_size
        total_bytes -= st.st_size

    return {
        "deleted": deleted,
        "deleted_bytes": deleted_bytes,
        "remaining_bytes": max(0, total_bytes),
        "skipped_uningested": skipped_uningested,
    }


def read_ingested_offsets_readonly(db_path):
    """Read committed ingest offsets without acquiring SQLite write locks or mutating schema.

    Opens SQLite strictly with URI `?mode=ro` (plus `PRAGMA query_only=ON`) so closing the
    connection never triggers a WAL passive checkpoint or mutates the main database file.
    Honors both `ingest_offsets` and `basis_fill_history` cursors when present; `prune_telemetry_dir`
    additionally performs a full record-bounded EOF scan (`_verified_for_prune`) to veto
    queue-event, truncated, unreadable, or mutated files before unlinking.
    """
    path = Path(db_path)
    if not path.is_file():
        raise FileNotFoundError(f"telemetry database not found: {path}")
    uri = f"file:{quote(str(path.resolve()), safe='/')}?mode=ro"
    conn = sqlite3.connect(uri, uri=True, timeout=30.0, isolation_level=None)
    conn.row_factory = sqlite3.Row
    try:
        conn.execute("PRAGMA busy_timeout=30000")
        conn.execute("PRAGMA query_only=ON")
        tables = {
            row[0]
            for row in conn.execute("SELECT name FROM sqlite_master WHERE type='table'").fetchall()
        }
        if "ingest_offsets" not in tables:
            return {}
        if "basis_fill_history" in tables:
            rows = conn.execute(
                "SELECT i.file,i.inode,min(i.offset,coalesce(h.cursor,i.offset)) AS offset"
                " FROM ingest_offsets i LEFT JOIN basis_fill_history h"
                " ON h.session_id=substr(i.file,1,length(i.file)-6)"
            ).fetchall()
        else:
            rows = conn.execute("SELECT file,inode,offset FROM ingest_offsets").fetchall()
        return {row["file"]: (int(row["inode"]), int(row["offset"])) for row in rows}
    finally:
        conn.close()


def _main():
    parser = argparse.ArgumentParser(description="Manage AlephTX strategy telemetry SQLite & JSONL retention.")
    sub = parser.add_subparsers(dest="command", required=True)
    p = sub.add_parser("prune", help="Prune expired JSONL files and optionally SQLite telemetry rows")
    p.add_argument("--dir", type=Path, required=True, help="Telemetry JSONL directory")
    p.add_argument("--max-age-days", type=float, default=7.0)
    p.add_argument("--max-mb", type=float, default=200.0)
    p.add_argument("--active-grace-secs", type=float, default=600.0)
    p.add_argument("--db", type=Path, default=None, help="Optional SQLite path to verify ingestion & prune")
    p.add_argument("--retention-days", type=float, default=14.0)
    p.add_argument(
        "--verify-only-db",
        action="store_true",
        help="Read committed SQLite offsets read-only (no ingest, DB prune, or WAL checkpoint)",
    )
    p.add_argument(
        "--allow-uningested",
        action="store_true",
        help="Allow deleting un-verified JSONL files without `--db` offset checks",
    )
    args = parser.parse_args()
    if args.command == "prune":
        if args.verify_only_db and args.db is None:
            raise SystemExit("--verify-only-db requires --db")
        if args.db is not None and args.verify_only_db:
            offsets = read_ingested_offsets_readonly(args.db)
            file_stats = prune_telemetry_dir(
                args.dir,
                max_age_days=args.max_age_days,
                max_total_bytes=int(args.max_mb * 1024 * 1024),
                active_grace_secs=args.active_grace_secs,
                ingested_offsets=offsets,
                require_ingested=True,
            )
            db_stats = None
        elif args.db is not None:
            store = TelemetryStore(args.db, args.dir)
            try:
                # Flush complete records before file deletion so monitor downtime never drops uningested fills.
                ingested_lines = store.ingest()
                offsets = store.ingested_offsets()
                file_stats = prune_telemetry_dir(
                    args.dir,
                    max_age_days=args.max_age_days,
                    max_total_bytes=int(args.max_mb * 1024 * 1024),
                    active_grace_secs=args.active_grace_secs,
                    ingested_offsets=offsets,
                    require_ingested=True,
                )
                file_stats["ingested_before_prune"] = ingested_lines
                db_stats = store.prune_expired(retention_days=args.retention_days)
            finally:
                store.db.close()
        elif args.allow_uningested:
            file_stats = prune_telemetry_dir(
                args.dir,
                max_age_days=args.max_age_days,
                max_total_bytes=int(args.max_mb * 1024 * 1024),
                active_grace_secs=args.active_grace_secs,
            )
            db_stats = None
        else:
            raise SystemExit(
                "refusing to prune JSONL without --db ingest verification (pass --allow-uningested to override)"
            )
        print(json.dumps({"files": file_stats, "db": db_stats}, indent=2))


if __name__ == "__main__":
    _main()
