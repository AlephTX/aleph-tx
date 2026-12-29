#!/usr/bin/env python3
"""Joint Post-Trade Attribution Engine (`telemetry.sqlite3` x Lakehouse `v_bbo_quotes`).

Performs causal `ASOF JOIN` alignment between private live session fills/orders
and public multi-venue BBO recordings to answer three institutional diagnostics:
  1. Cross-venue lead/lag using the latest book state available by the fill:
     how many bps Binance, Arcus, Entropy, TradeXYZ, Lighter Robinhood, or
     Hyperliquid led our fill price and local DEX book when we got hit.
  2. Multi-horizon realized markout (`+100ms`, `+500ms`, `+1s`, `+5s`, `+30s`):
     signed drift at the first tradable midpoint available at or after the horizon,
     subject to quote-delay limits and feed continuity.
  3. Resting queue lifetime (`fill.ts_ms - order.created_ms`) and paired hedge
     leg slippage/fee summary, keeping source, receipt, and telemetry clocks
     distinct and preserving unrated fees as `None` (`AGENTS.md` invariants).
"""

from __future__ import annotations

import argparse
import gzip
import json
import math
import shutil
import sqlite3
import subprocess
import sys
from bisect import bisect_left, bisect_right
from pathlib import Path
from tempfile import TemporaryDirectory

try:
    import duckdb as _duckdb_mod  # type: ignore
except ModuleNotFoundError:
    _duckdb_mod = None


NS_PER_MS = 1_000_000
DEFAULT_HORIZONS_MS = (100, 500, 1_000, 5_000, 30_000)
PER_LEG_BASIS_EXCHANGES = {"arcus_lighter_basis", "entropy_lighter_basis", "trade_xyz_lighter_basis"}
RATED_FEE_SOURCES = ("rate_derived", "explicit_zero", "reported")
BARRIER_EVENTS = (
    "disconnect",
    "clock_refresh",
    "sequence_gap",
    "end",
    "segment_start",
    "segment_end",
)


def horizon_max_lag_ms(horizon_ms: int, max_quote_age_ms: int) -> int:
    """Cap post-fill markout lookup slack proportionally to `horizon_ms`."""
    if horizon_ms <= 0:
        raise ValueError("horizon_ms must be positive")
    if max_quote_age_ms <= 0:
        raise ValueError("max_quote_age_ms must be positive")
    return min(max_quote_age_ms, max(50, horizon_ms // 2))


def _bbo_raw_source(venue: str, domain: str) -> str | None:
    if (
        venue in ("hyperliquid", "trade_xyz", "entropy")
        or domain.startswith("hip3-")
        or venue.startswith("hyperliquid_")
    ):
        return "hyperliquid"
    mapping: dict[tuple[str, str], str] = {
        ("binance", "usdm"): "binance",
        ("lighter", "core"): "lighter",
        ("lighter_robinhood", "robinhood"): "lighter_robinhood",
        ("extended", "mainnet"): "extended",
        ("arcus", "mainnet"): "arcus",
        ("bulk", "mainnet"): "bulk",
        ("coinbase", "spot"): "coinbase",
    }
    return mapping.get((venue, domain))


def _lifecycle_row_matches_key(
    row: dict,
    *,
    venue: str,
    domain: str,
    market: str,
    collector_region: str | None,
    campaign_id: str | None,
) -> bool:
    if row.get("event") not in BARRIER_EVENTS:
        return False
    if type(row.get("available_at_ms")) is not int:
        return False
    if collector_region is not None and row.get("collector_region") != collector_region:
        return False
    if campaign_id is not None and row.get("campaign_id") != campaign_id:
        return False
    bbo_raw = _bbo_raw_source(venue, domain)
    r_venue = row.get("venue")
    r_domain = row.get("domain")
    r_raw = row.get("raw_source")
    r_mkt = row.get("market")
    mkt_ok = r_mkt is None or r_mkt == "" or r_mkt == market
    raw_ok = r_raw is None or r_raw == "" or bbo_raw is None or r_raw == bbo_raw
    is_collector = r_venue == "collector" or r_raw == "collector"
    is_direct = r_venue == venue and r_domain == domain and mkt_ok and raw_ok
    is_hl_shared = bbo_raw == "hyperliquid" and r_raw == "hyperliquid" and mkt_ok
    return is_collector or is_direct or is_hl_shared


def _open_sqlite_readonly(db_or_gz: Path) -> tuple[sqlite3.Connection, TemporaryDirectory | None]:
    if db_or_gz.is_symlink() or not db_or_gz.is_file():
        raise ValueError(f"SQLite path invalid or symlink: {db_or_gz}")
    if db_or_gz.suffix == ".gz":
        tmp = TemporaryDirectory()
        extracted = Path(tmp.name) / "telemetry.sqlite3"
        with gzip.open(db_or_gz, "rb") as src, extracted.open("wb") as dst:
            shutil.copyfileobj(src, dst)
        conn = sqlite3.connect(f"file:{extracted}?mode=ro", uri=True)
        conn.row_factory = sqlite3.Row
        return conn, tmp
    conn = sqlite3.connect(f"file:{db_or_gz.resolve()}?mode=ro", uri=True)
    conn.row_factory = sqlite3.Row
    return conn, None


def load_session_telemetry(db_path: Path, *, session_id: str | None = None) -> dict:
    """Load session metadata, fills, order creation times, and hedge fills."""
    conn, tmp = _open_sqlite_readonly(db_path)
    try:
        if session_id is None:
            row = conn.execute(
                "SELECT * FROM sessions ORDER BY started_ms DESC, session_id DESC LIMIT 1"
            ).fetchone()
        else:
            row = conn.execute(
                "SELECT * FROM sessions WHERE session_id = ?", (session_id,)
            ).fetchone()
        if row is None:
            raise ValueError("no matching session found in telemetry database")
        sess = dict(row)
        if sess.get("exchange") == "pair_basis_portfolio":
            raise ValueError("Pair Basis snapshots lack fills. Use --pair-basis with an offline capture bundle.")
        sid = sess["session_id"]

        fills = [
            dict(r)
            for r in conn.execute(
                "SELECT * FROM fills WHERE session_id = ? ORDER BY ts_ms ASC, offset ASC",
                (sid,),
            ).fetchall()
        ]
        orders = {
            int(r["client_order_id"]): dict(r)
            for r in conn.execute(
                "SELECT * FROM orders WHERE session_id = ?", (sid,)
            ).fetchall()
        }
        hedge_fills = [
            dict(r)
            for r in conn.execute(
                "SELECT * FROM hedge_fills WHERE session_id = ? ORDER BY ts_ms ASC, offset ASC",
                (sid,),
            ).fetchall()
        ]
        return {
            "session": sess,
            "fills": fills,
            "orders": orders,
            "hedge_fills": hedge_fills,
        }
    finally:
        conn.close()
        if tmp is not None:
            tmp.cleanup()


def load_bbo_series_from_ndjson(
    bbo_ndjson_path: Path,
    *,
    collector_region: str | None = None,
    campaign_id: str | None = None,
    include_untradable: bool = False,
) -> dict[str, tuple[list[int], list[dict]]]:
    """Load receipt-ordered BBOs. Attribution also needs untradable book states."""
    opener = gzip.open if bbo_ndjson_path.suffix == ".gz" else open
    grouped: dict[str, dict[tuple[int, int], dict]] = {}
    with opener(bbo_ndjson_path, "rt", encoding="utf-8") as handle:
        for line in handle:
            if not line.strip():
                continue
            row = json.loads(line)
            if collector_region is not None and row.get("collector_region") != collector_region:
                continue
            if campaign_id is not None and row.get("campaign_id") != campaign_id:
                continue
            avail = row.get("available_at_ms")
            if type(avail) is not int:
                continue
            key = f"{row['venue']}:{row['domain']}:{row['market']}"
            sequence = row.get("sequence")
            identity = (avail, sequence if type(sequence) is int else -1)
            bid, ask, mid = (row.get(field) for field in ("bid_px_f64", "ask_px_f64", "mid_px_f64"))
            valid = (row.get("tradable") is True
                     and all(type(v) in (int, float) and math.isfinite(v) for v in (bid, ask, mid))
                     and 0 < bid < ask and bid <= mid <= ask)
            wall_ns = row.get("available_wall_ns")
            available_ns = max(avail * NS_PER_MS, wall_ns) if type(wall_ns) is int else avail * NS_PER_MS
            record = {"available_at_ms": avail, "available_ns": available_ns, "sequence": identity[1],
                      "source_time_ms": row.get("source_time_ms"),
                      "bid_px_f64": bid, "ask_px_f64": ask, "mid_px_f64": mid if valid else None,
                      "spread_bps_f64": row.get("spread_bps_f64")}
            stored = grouped.setdefault(key, {}).setdefault(identity, record)
            if stored is not record:
                stored["available_ns"] = max(stored["available_ns"], available_ns)
                # An unresolved redelivery stays invalid until another sequenced state.
                if any(stored[k] != record[k] for k in ("bid_px_f64", "ask_px_f64", "mid_px_f64")):
                    stored["mid_px_f64"] = None
                for field in ("source_time_ms", "spread_bps_f64"):
                    if stored[field] != record[field]:
                        stored[field] = None
    indexed = {}
    for key, states in grouped.items():
        rows = []
        latest_ns = 0
        for _, record in sorted(states.items()):
            # Later sequence cannot be available before an earlier sequenced receipt,
            # including when only the earlier receipt has a precise clock.
            latest_ns = max(latest_ns, record["available_ns"])
            record["available_ns"] = latest_ns
            if include_untradable or record["mid_px_f64"] is not None:
                rows.append(record)
        if rows:
            indexed[key] = ([r["available_at_ms"] for r in rows], rows)
    return indexed


def load_lifecycle_barriers_from_ndjson(
    lifecycle_ndjson_path: Path | None,
    *,
    keys: list[str],
    collector_region: str | None = None,
    campaign_id: str | None = None,
) -> dict[str, list[tuple[int, float | int]]]:
    """Load receipt-ordered breaks. Without a sequence either same-ms order is possible."""
    barriers_by_key: dict[str, list[tuple[int, float | int]]] = {k: [] for k in keys}
    if lifecycle_ndjson_path is None:
        return barriers_by_key
    parsed_keys = [(k, *k.split(":", 2)) for k in keys]
    opener = gzip.open if lifecycle_ndjson_path.suffix == ".gz" else open
    with opener(lifecycle_ndjson_path, "rt", encoding="utf-8") as handle:
        for line in handle:
            if not line.strip():
                continue
            row = json.loads(line)
            for full_key, venue, domain, market in parsed_keys:
                if _lifecycle_row_matches_key(
                    row,
                    venue=venue,
                    domain=domain,
                    market=market,
                    collector_region=collector_region,
                    campaign_id=campaign_id,
                ):
                    ts, seq = row["available_at_ms"], row.get("sequence")
                    if type(seq) is int:
                        barriers_by_key[full_key].append((ts, seq))
                    else:
                        barriers_by_key[full_key].extend(((ts, -math.inf), (ts, math.inf)))
    for full_key in barriers_by_key:
        barriers_by_key[full_key].sort()
    return barriers_by_key


def generate_duckdb_asof_sql(
    *,
    fills_json_path: Path,
    bbo_source_expr: str,
    venue_key: str,
    max_quote_age_ms: int,
    horizons_ms: tuple[int, ...] = DEFAULT_HORIZONS_MS,
    collector_region: str | None = None,
    campaign_id: str | None = None,
    lifecycle_source_expr: str | None = None,
) -> str:
    """Generate exact DuckDB `ASOF JOIN` SQL for pre-fill lead/lag and post-fill markouts."""
    venue, domain, market = venue_key.split(":", 2)
    bbo_raw = _bbo_raw_source(venue, domain)

    def esc(s: str) -> str:
        return s.replace("'", "''")

    fills_esc = esc(str(fills_json_path.resolve()))

    region_pred = (
        f"\n      AND collector_region = '{esc(collector_region)}'"
        if collector_region is not None
        else ""
    )
    campaign_pred = (
        f"\n      AND campaign_id = '{esc(campaign_id)}'"
        if campaign_id is not None
        else ""
    )

    if lifecycle_source_expr is not None:
        events_sql = ", ".join(f"'{e}'" for e in BARRIER_EVENTS)
        raw_clause = (
            "TRUE"
            if bbo_raw is None
            else f"(raw_source IS NULL OR raw_source = '' OR raw_source = '{esc(bbo_raw)}')"
        )
        hl_clause = (
            f"(raw_source = 'hyperliquid' AND (market IS NULL OR market = '' OR market = '{esc(market)}'))"
            if bbo_raw == "hyperliquid"
            else "FALSE"
        )
        barriers_cte = f"""SELECT DISTINCT CAST(available_at_ms AS BIGINT) AS available_at_ms,
        CAST(sequence AS BIGINT) AS seq
    FROM (SELECT * FROM {lifecycle_source_expr}
          UNION ALL BY NAME SELECT NULL::BIGINT AS sequence WHERE FALSE)
    WHERE event IN ({events_sql})
      AND available_at_ms IS NOT NULL{region_pred}{campaign_pred}
      AND (
          venue = 'collector'
          OR raw_source = 'collector'
          OR (
              venue = '{esc(venue)}'
              AND domain = '{esc(domain)}'
              AND (market IS NULL OR market = '' OR market = '{esc(market)}')
              AND {raw_clause}
          )
          OR {hl_clause}
      )"""
    else:
        barriers_cte = "SELECT NULL::BIGINT AS available_at_ms, NULL::BIGINT AS seq WHERE FALSE"

    q0_valid = (
        f"q0.mid_px_f64 IS NOT NULL "
        f"AND f.fill_ns - q0.available_ns <= {max_quote_age_ms * NS_PER_MS} "
        f"AND NOT EXISTS ("
        f"SELECT 1 FROM barriers AS b "
        f"WHERE (b.available_at_ms > q0.available_at_ms OR (b.available_at_ms = q0.available_at_ms "
        f"AND (b.seq IS NULL OR q0.seq < 0 OR b.seq >= q0.seq))) "
        f"AND b.available_at_ms <= f.fill_alignment_ms)"
    )

    horizon_joins = []
    horizon_selects = []
    for h in horizons_ms:
        alias = f"q_h{h}"
        max_lag = horizon_max_lag_ms(h, max_quote_age_ms)
        qh_valid = (
            f"{alias}.available_at_ms IS NOT NULL "
            f"AND {alias}.available_ns <= f.fill_ns + {(h + max_lag) * NS_PER_MS} "
            f"AND NOT EXISTS ("
            f"SELECT 1 FROM barriers AS b "
            f"WHERE b.available_at_ms >= f.fill_alignment_ms "
            f"AND (b.available_at_ms < {alias}.available_at_ms OR (b.available_at_ms = {alias}.available_at_ms "
            f"AND (b.seq IS NULL OR {alias}.seq < 0 OR b.seq <= {alias}.seq))))"
        )
        horizon_selects.append(
            f"""CASE
                WHEN {qh_valid}
                THEN f.sign * (({alias}.mid_px_f64 - f.fill_price) / f.fill_price) * 10000.0
                ELSE NULL
            END AS markout_{h}ms_bps,
        CASE
                WHEN {qh_valid}
                THEN ({alias}.available_ns - f.fill_ns - {h * NS_PER_MS}) / {NS_PER_MS}.0
                ELSE NULL
            END AS markout_{h}ms_lag_ms"""
        )
        horizon_joins.append(
            f"""ASOF LEFT JOIN first_marks AS {alias}
              ON {alias}.available_ns >= f.fill_ns + {h * NS_PER_MS}"""
        )

    joins_sql = "\n".join(horizon_joins)
    selects_sql = ",\n        ".join(horizon_selects)

    return f"""WITH quote_events AS (
    SELECT available_at_ms, coalesce(sequence, -1) AS seq,
        greatest(available_at_ms::BIGINT * {NS_PER_MS}, max(available_wall_ns)) AS event_ns,
        CASE WHEN bool_and(coalesce(tradable AND isfinite(bid_px_f64) AND isfinite(ask_px_f64)
                  AND isfinite(mid_px_f64) AND bid_px_f64 > 0 AND ask_px_f64 > bid_px_f64
                  AND mid_px_f64 BETWEEN bid_px_f64 AND ask_px_f64, false))
              AND min(bid_px_f64) = max(bid_px_f64) AND min(ask_px_f64) = max(ask_px_f64)
              AND min(mid_px_f64) = max(mid_px_f64)
             THEN min(mid_px_f64) END AS mid_px_f64
    FROM (SELECT * FROM {bbo_source_expr}
          UNION ALL BY NAME SELECT NULL::BIGINT AS available_wall_ns, NULL::BIGINT AS sequence WHERE FALSE)
    WHERE available_at_ms IS NOT NULL AND venue = '{esc(venue)}'
      AND domain = '{esc(domain)}' AND market = '{esc(market)}'{region_pred}{campaign_pred}
    GROUP BY available_at_ms, coalesce(sequence, -1)
),
ordered_quotes AS (
    SELECT *, max(event_ns) OVER (ORDER BY available_at_ms, seq ROWS UNBOUNDED PRECEDING) AS available_ns
    FROM quote_events
),
last_states AS (
    SELECT * FROM ordered_quotes
    QUALIFY row_number() OVER (PARTITION BY available_ns ORDER BY available_at_ms DESC, seq DESC) = 1
),
first_marks AS (
    SELECT * FROM ordered_quotes WHERE mid_px_f64 IS NOT NULL
    QUALIFY row_number() OVER (PARTITION BY available_ns ORDER BY available_at_ms ASC, seq ASC) = 1
),
barriers AS (
    {barriers_cte}
),
fills_in AS (
    SELECT
        CAST(fill_idx AS INTEGER) AS fill_idx,
        CAST(fill_alignment_ms AS BIGINT) AS fill_alignment_ms,
        fill_alignment_ms * {NS_PER_MS} + coalesce(fill_sub_ms_ns, 0) AS fill_ns,
        CAST(sign AS DOUBLE) AS sign,
        CAST(fill_price AS DOUBLE) AS fill_price
    FROM read_json('{fills_esc}', format='newline_delimited', columns={{
        fill_idx: 'INTEGER',
        fill_alignment_ms: 'BIGINT',
        fill_sub_ms_ns: 'INTEGER',
        sign: 'DOUBLE',
        fill_price: 'DOUBLE'
    }})
)
SELECT
    f.fill_idx,
    CASE
        WHEN {q0_valid}
        THEN q0.mid_px_f64
        ELSE NULL
    END AS at_fill_mid,
    CASE
        WHEN {q0_valid}
        THEN (f.fill_ns - q0.available_ns) / {NS_PER_MS}.0
        ELSE NULL
    END AS at_fill_age_ms,
    CASE
        WHEN {q0_valid}
        THEN f.sign * ((q0.mid_px_f64 - f.fill_price) / f.fill_price) * 10000.0
        ELSE NULL
    END AS vs_fill_bps,
    {selects_sql}
FROM fills_in AS f
ASOF LEFT JOIN last_states AS q0
  ON q0.available_ns <= f.fill_ns
{joins_sql}
ORDER BY f.fill_idx ASC;
"""


def _run_duckdb_query_json(sql: str, *, db_path: Path | None = None) -> list[dict]:
    if _duckdb_mod is not None:
        conn = _duckdb_mod.connect(str(db_path) if db_path else ":memory:", read_only=bool(db_path))
        try:
            cur = conn.execute(sql)
            cols = [d[0] for d in cur.description]
            return [dict(zip(cols, row, strict=True)) for row in cur.fetchall()]
        finally:
            conn.close()
    duck_bin = shutil.which("duckdb") or str(Path.home() / ".local" / "bin" / "duckdb")
    if not Path(duck_bin).is_file():
        raise RuntimeError("neither python duckdb module nor duckdb CLI binary is installed")
    cmd = [duck_bin, "-json"]
    if db_path is not None:
        cmd.extend(["-readonly", str(db_path)])
    cmd.extend(["-c", sql])
    proc = subprocess.run(cmd, capture_output=True, text=True, check=True)
    out = proc.stdout.strip()
    return json.loads(out) if out else []


def _duckdb_table_or_view_exists(db_path: Path, name: str) -> bool:
    esc = name.replace("'", "''")
    rows = _run_duckdb_query_json(
        f"SELECT table_name FROM information_schema.tables WHERE table_name = '{esc}' LIMIT 1;",
        db_path=db_path,
    )
    return bool(rows)


def _has_barrier_between(
    barriers: list[tuple[int, int | float]],
    start: tuple[int, int | float],
    end: tuple[int, int | float],
) -> bool:
    return bisect_left(barriers, start) < bisect_right(barriers, end)


def _asof_at_or_before(
    times: list[int], rows: list[dict], target_ns: int, max_age_ns: int
) -> dict | None:
    idx = bisect_right(times, target_ns) - 1
    if idx < 0:
        return None
    row = rows[idx]
    if row["mid_px_f64"] is None or target_ns - row["available_ns"] > max_age_ns:
        return None
    return row


def _asof_at_or_after(
    times: list[int], rows: list[dict], target_ns: int, latest_ns: int
) -> dict | None:
    idx = bisect_left(times, target_ns)
    if idx >= len(rows):
        return None
    row = rows[idx]
    if row["available_ns"] > latest_ns:
        return None
    return row


def _mean_or_none(values: list[float]) -> float | None:
    return sum(values) / len(values) if values else None


def summarize_fill_metric(fills: list[dict], values: list[float | None]) -> dict:
    """Summarize one session's diagnostic labels, with explicit cohort coverage.

    Weights use the recorded fill size/notional, never a reference venue's price.
    These floating-point diagnostics are not a cash ledger or eligible turnover.
    Unknown labels/weights must not become zero or imply complete coverage.
    """
    if len(fills) != len(values):
        raise ValueError("one metric value per fill is required")
    valid = [v for v in values if v is not None and math.isfinite(v)]
    out = {
        "fill_count": len(fills),
        "valid_label_count": len(valid),
        "label_coverage": len(valid) / len(fills) if fills else None,
        "equal_weight_bps": _mean_or_none(valid),
    }
    for name, field in (("quantity", "size"), ("notional", "notional")):
        weights = []
        matched = []
        for fill, value in zip(fills, values, strict=True):
            w = fill.get(field)
            if isinstance(w, bool) or not isinstance(w, (int, float)) or not math.isfinite(w) or w <= 0:
                continue
            weights.append(w)
            if value is not None and math.isfinite(value):
                matched.append((value, w))
        denominator = math.fsum(w for _, w in matched)
        total = math.fsum(weights) if len(weights) == len(fills) else None
        out[f"{name}_weighted_bps"] = (
            math.fsum(value * (w / denominator) for value, w in matched)
            if denominator > 0 else None
        )
        out[f"valid_label_{name}"] = denominator
        out[f"total_{name}"] = total
        out[f"{name}_coverage"] = (
            denominator / total if total is not None and total > 0 else None
        )
        out[f"unknown_{name}_count"] = len(fills) - len(weights)
    return out


def attribute_session(
    telemetry: dict,
    *,
    bbo_ndjson_path: Path | None = None,
    duckdb_path: Path | None = None,
    parquet_bbo_glob: str | None = None,
    lifecycle_ndjson_path: Path | None = None,
    parquet_lifecycle_glob: str | None = None,
    collector_region: str | None = None,
    campaign_id: str | None = None,
    local_market_key: str,
    reference_market_keys: list[str],
    max_quote_age_ms: int = 5_000,
    horizons_ms: tuple[int, ...] = DEFAULT_HORIZONS_MS,
    prefer_duckdb: bool = True,
) -> dict:
    """Attribute each fill on the lakehouse availability clock.

    The pre-fill mark uses the final observed book state. A horizon takes the
    first valid mark within its delay bound. A precise capture clock can only
    delay normalized availability. Sequence orders receipts tied at that clock;
    a lifecycle break at an unresolved boundary invalidates that label.
    """
    session = telemetry["session"]
    if session.get("exchange") in PER_LEG_BASIS_EXCHANGES:
        raise ValueError(
            "this basis session records partial per-leg evidence in basis_fills; "
            "single-market fill attribution requires an inventory session (--session-id)"
        )
    if (duckdb_path is not None or parquet_bbo_glob is not None) and not collector_region:
        raise ValueError(
            "collector_region (e.g. 'tokyo') is required when querying DuckDB or Parquet lakehouse tables"
        )
    if max_quote_age_ms <= 0:
        raise ValueError("max_quote_age_ms must be positive")
    for h in horizons_ms:
        horizon_max_lag_ms(h, max_quote_age_ms)

    fills = telemetry["fills"]
    orders = telemetry["orders"]
    hedge_fills = telemetry["hedge_fills"]

    all_keys = list(dict.fromkeys([local_market_key, *reference_market_keys]))
    fill_inputs = []
    for idx, f in enumerate(fills):
        exch_ns = f.get("exchange_ts_ns")
        has_exch_ns = isinstance(exch_ns, int) and exch_ns > 0
        align_ms = (exch_ns // 1_000_000) if has_exch_ns else int(f["ts_ms"])
        sign = 1.0 if f["side"] == "buy" else -1.0
        fill_inputs.append(
            {
                "fill_idx": idx,
                "fill_alignment_ms": align_ms,
                "fill_sub_ms_ns": exch_ns % 1_000_000 if has_exch_ns else 0,
                "alignment_clock": "exchange_ts_ns" if has_exch_ns else "telemetry_ts_ms",
                "sign": sign,
                "fill_price": float(f["price"]),
            }
        )

    use_duck = False
    bbo_expr = ""
    lifecycle_expr: str | None = None
    if prefer_duckdb and (
        _duckdb_mod is not None or shutil.which("duckdb") or (Path.home() / ".local" / "bin" / "duckdb").is_file()
    ):
        if duckdb_path is not None:
            use_duck = True
            bbo_expr = "v_bbo_quotes"
        elif parquet_bbo_glob is not None:
            use_duck = True
            esc_glob = parquet_bbo_glob.replace("'", "''")
            bbo_expr = f"read_parquet('{esc_glob}', hive_partitioning=true)"
        elif bbo_ndjson_path is not None:
            use_duck = True
            esc_nd = str(bbo_ndjson_path.resolve()).replace("'", "''")
            bbo_expr = (
                f"read_json('{esc_nd}', format='newline_delimited', columns={{"
                "campaign_id:'VARCHAR', collector_region:'VARCHAR', "
                "venue:'VARCHAR', domain:'VARCHAR', market:'VARCHAR', sequence:'BIGINT', "
                "available_at_ms:'BIGINT', available_wall_ns:'BIGINT', source_time_ms:'BIGINT', bid_px_f64:'DOUBLE', "
                "ask_px_f64:'DOUBLE', mid_px_f64:'DOUBLE', tradable:'BOOLEAN'})"
            )
        if use_duck:
            if lifecycle_ndjson_path is not None:
                esc_lfc = str(lifecycle_ndjson_path.resolve()).replace("'", "''")
                lifecycle_expr = (
                    f"read_json('{esc_lfc}', format='newline_delimited', columns={{"
                    "campaign_id:'VARCHAR', collector_region:'VARCHAR', "
                    "venue:'VARCHAR', domain:'VARCHAR', raw_source:'VARCHAR', market:'VARCHAR', "
                    "sequence:'BIGINT', available_at_ms:'BIGINT', event:'VARCHAR'})"
                )
            elif parquet_lifecycle_glob is not None:
                esc_lfc_glob = parquet_lifecycle_glob.replace("'", "''")
                lifecycle_expr = f"read_parquet('{esc_lfc_glob}', hive_partitioning=true)"
            elif duckdb_path is not None and _duckdb_table_or_view_exists(
                duckdb_path, "v_feed_lifecycle"
            ):
                lifecycle_expr = "v_feed_lifecycle"

    per_venue_metrics: dict[str, list[dict]] = {}
    if use_duck and not fill_inputs:
        per_venue_metrics = {key: [] for key in all_keys}
    elif use_duck:
        with TemporaryDirectory() as tmp:
            fills_nd = Path(tmp) / "fills_in.ndjson"
            with fills_nd.open("w", encoding="utf-8") as fh:
                for item in fill_inputs:
                    fh.write(json.dumps(item) + "\n")
            for key in all_keys:
                sql = generate_duckdb_asof_sql(
                    fills_json_path=fills_nd,
                    bbo_source_expr=bbo_expr,
                    venue_key=key,
                    max_quote_age_ms=max_quote_age_ms,
                    horizons_ms=horizons_ms,
                    collector_region=collector_region,
                    campaign_id=campaign_id,
                    lifecycle_source_expr=lifecycle_expr,
                )
                per_venue_metrics[key] = _run_duckdb_query_json(sql, db_path=duckdb_path)
    else:
        if bbo_ndjson_path is None:
            raise ValueError("bbo_ndjson_path is required when DuckDB is unavailable")
        series_map = load_bbo_series_from_ndjson(
            bbo_ndjson_path,
            collector_region=collector_region,
            campaign_id=campaign_id,
            include_untradable=True,
        )
        barriers_map = load_lifecycle_barriers_from_ndjson(
            lifecycle_ndjson_path,
            keys=all_keys,
            collector_region=collector_region,
            campaign_id=campaign_id,
        )
        for key in all_keys:
            _, rows = series_map.get(key, ([], []))
            times = [r["available_ns"] for r in rows]
            valid_rows = [r for r in rows if r["mid_px_f64"] is not None]
            valid_times = [r["available_ns"] for r in valid_rows]
            barriers = barriers_map.get(key, [])
            venue_rows = []
            for item in fill_inputs:
                align_ms = item["fill_alignment_ms"]
                fill_ns = align_ms * NS_PER_MS + item["fill_sub_ms_ns"]
                sign = item["sign"]
                px = item["fill_price"]
                q0 = _asof_at_or_before(times, rows, fill_ns, max_quote_age_ms * NS_PER_MS)
                if q0 is not None and _has_barrier_between(
                    barriers, (q0["available_at_ms"], q0["sequence"] if q0["sequence"] >= 0 else -math.inf),
                    (align_ms, math.inf),
                ):
                    q0 = None
                rec: dict = {
                    "fill_idx": item["fill_idx"],
                    "at_fill_mid": q0["mid_px_f64"] if q0 else None,
                    "at_fill_age_ms": (fill_ns - q0["available_ns"]) / NS_PER_MS if q0 else None,
                    "vs_fill_bps": (
                        sign * ((q0["mid_px_f64"] - px) / px) * 10_000.0 if q0 else None
                    ),
                }
                for h in horizons_ms:
                    max_lag = horizon_max_lag_ms(h, max_quote_age_ms)
                    target_ns = fill_ns + h * NS_PER_MS
                    qh = _asof_at_or_after(valid_times, valid_rows, target_ns, target_ns + max_lag * NS_PER_MS)
                    if qh is not None and _has_barrier_between(
                        barriers, (align_ms, -math.inf),
                        (qh["available_at_ms"], qh["sequence"] if qh["sequence"] >= 0 else math.inf),
                    ):
                        qh = None
                    rec[f"markout_{h}ms_bps"] = (
                        sign * ((qh["mid_px_f64"] - px) / px) * 10_000.0 if qh else None
                    )
                    rec[f"markout_{h}ms_lag_ms"] = (
                        (qh["available_ns"] - target_ns) / NS_PER_MS if qh else None
                    )
                venue_rows.append(rec)
            per_venue_metrics[key] = venue_rows

    primary_ref_key = reference_market_keys[0] if reference_market_keys else local_market_key
    fill_reports = []
    sniped_count = 0
    toxic_500ms_count = 0
    rated_fee_bps_list: list[float] = []
    resting_lifetimes_ms: list[int] = []

    for idx, f in enumerate(fills):
        meta = fill_inputs[idx]
        coid = f.get("client_order_id")
        order_row = orders.get(int(coid)) if isinstance(coid, int) else None
        created_ms = order_row.get("created_ms") if order_row else None
        resting_ms = (
            int(f["ts_ms"]) - int(created_ms)
            if isinstance(created_ms, int) and int(f["ts_ms"]) >= int(created_ms)
            else None
        )
        if resting_ms is not None:
            resting_lifetimes_ms.append(resting_ms)
            if resting_ms < 250:
                sniped_count += 1

        notional = float(f["notional"])
        fee_source = f.get("fee_source")
        fee_bps = (
            (float(f["fee"]) / notional) * 10_000.0
            if fee_source in RATED_FEE_SOURCES and notional > 0
            else None
        )
        if fee_bps is not None:
            rated_fee_bps_list.append(fee_bps)

        local_m = per_venue_metrics[local_market_key][idx] if fill_inputs else {}
        local_mid = local_m.get("at_fill_mid")

        refs_out = {}
        for ref_key in reference_market_keys:
            rm = per_venue_metrics[ref_key][idx]
            ref_mid = rm.get("at_fill_mid")
            lead_vs_local = (
                meta["sign"] * ((ref_mid - local_mid) / local_mid) * 10_000.0
                if (ref_mid is not None and local_mid is not None and local_mid > 0)
                else None
            )
            refs_out[ref_key] = {
                "at_fill_mid": ref_mid,
                "at_fill_age_ms": rm.get("at_fill_age_ms"),
                "vs_fill_bps": rm.get("vs_fill_bps"),
                "lead_vs_local_bps": lead_vs_local,
                "markouts_bps": {
                    f"{h}ms": rm.get(f"markout_{h}ms_bps") for h in horizons_ms
                },
                "markouts_lag_ms": {
                    f"{h}ms": rm.get(f"markout_{h}ms_lag_ms") for h in horizons_ms
                },
            }

        primary_m = per_venue_metrics[primary_ref_key][idx]
        m500 = primary_m.get("markout_500ms_bps")
        if m500 is not None and m500 < -2.0:
            toxic_500ms_count += 1

        local_markouts = {f"{h}ms": local_m.get(f"markout_{h}ms_bps") for h in horizons_ms}
        local_markouts_lag = {f"{h}ms": local_m.get(f"markout_{h}ms_lag_ms") for h in horizons_ms}
        net_primary_markouts = {
            f"{h}ms": (
                gross - fee_bps
                if (gross := primary_m.get(f"markout_{h}ms_bps")) is not None and fee_bps is not None
                else None
            )
            for h in horizons_ms
        }

        fill_reports.append(
            {
                "trade_id": f["trade_id"],
                "client_order_id": coid,
                "side": f["side"],
                "price": float(f["price"]),
                "size": float(f["size"]),
                "notional": notional,
                "telemetry_ts_ms": int(f["ts_ms"]),
                "exchange_ts_ns": f.get("exchange_ts_ns"),
                "fill_alignment_ms": meta["fill_alignment_ms"],
                "fill_sub_ms_ns": meta["fill_sub_ms_ns"],
                "alignment_clock": meta["alignment_clock"],
                "resting_lifetime_ms": resting_ms,
                "fee_source": fee_source,
                "rated_fee_bps": fee_bps,
                "local_book": {
                    "market_key": local_market_key,
                    "at_fill_mid": local_mid,
                    "at_fill_age_ms": local_m.get("at_fill_age_ms"),
                    "vs_fill_bps": local_m.get("vs_fill_bps"),
                    "markouts_bps": local_markouts,
                    "markouts_lag_ms": local_markouts_lag,
                },
                "references": refs_out,
                "net_primary_markouts_after_fee_bps": net_primary_markouts,
            }
        )

    ref_summaries = {}
    for ref_key in reference_market_keys:
        vs_fill_vals = [
            r["references"][ref_key]["vs_fill_bps"]
            for r in fill_reports
            if r["references"][ref_key]["vs_fill_bps"] is not None
        ]
        lead_vals = [
            r["references"][ref_key]["lead_vs_local_bps"]
            for r in fill_reports
            if r["references"][ref_key]["lead_vs_local_bps"] is not None
        ]
        horizon_means = {}
        for h in horizons_ms:
            vals = [
                r["references"][ref_key]["markouts_bps"][f"{h}ms"]
                for r in fill_reports
                if r["references"][ref_key]["markouts_bps"][f"{h}ms"] is not None
            ]
            horizon_means[f"{h}ms"] = _mean_or_none(vals)
        ref_summaries[ref_key] = {
            "matched_fills": len(vs_fill_vals),
            "mean_vs_fill_bps": _mean_or_none(vs_fill_vals),
            "mean_lead_vs_local_bps": _mean_or_none(lead_vals),
            "mean_markouts_bps": horizon_means,
            "markout_statistics": {
                f"{h}ms": summarize_fill_metric(fill_reports, [
                    r["references"][ref_key]["markouts_bps"][f"{h}ms"]
                    for r in fill_reports
                ]) for h in horizons_ms
            },
        }

    hedge_reported = sum(1 for hf in hedge_fills if hf.get("price_source") == "fill")
    hedge_limit = sum(1 for hf in hedge_fills if hf.get("price_source") == "limit")

    return {
        "schema_version": 2,
        "engine": "duckdb_asof" if use_duck else "python_causal_bisect",
        "collector_region": collector_region,
        "campaign_id": campaign_id,
        "horizon_max_lag_ms": {
            f"{h}ms": horizon_max_lag_ms(h, max_quote_age_ms) for h in horizons_ms
        },
        "session_id": session["session_id"],
        "exchange": session.get("exchange"),
        "symbol": session.get("symbol"),
        "fill_count": len(fill_reports),
        "fast_sniped_fills_lt_250ms": sniped_count,
        "toxic_fills_500ms_lt_minus_2bps": toxic_500ms_count,
        "mean_resting_lifetime_ms": _mean_or_none([float(x) for x in resting_lifetimes_ms]),
        "all_fees_rated": bool(fill_reports) and len(rated_fee_bps_list) == len(fill_reports),
        "mean_rated_fee_bps": _mean_or_none(rated_fee_bps_list)
        if len(rated_fee_bps_list) == len(fill_reports)
        else None,
        "hedge_leg": {
            "hedge_fill_count": len(hedge_fills),
            "reported_price_fills": hedge_reported,
            "limit_bound_fills": hedge_limit,
        },
        "reference_summary": ref_summaries,
        "local_markout_statistics": {
            f"{h}ms": summarize_fill_metric(fill_reports, [
                r["local_book"]["markouts_bps"][f"{h}ms"] for r in fill_reports
            ]) for h in horizons_ms
        },
        "primary_reference_market_key": primary_ref_key,
        "net_primary_markout_statistics": {
            f"{h}ms": summarize_fill_metric(fill_reports, [
                r["net_primary_markouts_after_fee_bps"][f"{h}ms"] for r in fill_reports
            ]) for h in horizons_ms
        },
        "rated_fee_statistics": summarize_fill_metric(fill_reports, [
            r["rated_fee_bps"] for r in fill_reports
        ]),
        "fills": fill_reports,
    }


def render_markdown_summary(report: dict) -> str:
    """Format a concise GitHub-flavored Markdown attribution table."""
    lines = [
        f"# Live-vs-Lakehouse Post-Trade Attribution (`{report['session_id']}`)",
        "",
        f"- **Engine**: `{report['engine']}`",
        f"- **Symbol / Venue**: `{report.get('symbol')}` on `{report.get('exchange')}`",
        f"- **Total Fills**: `{report['fill_count']}`"
        f" (fast `<250ms` sniped: `{report['fast_sniped_fills_lt_250ms']}`,"
        f" `500ms < -2bps` toxic: `{report['toxic_fills_500ms_lt_minus_2bps']}`)",
        "",
        "## Cross-Venue Lead/Lag & Realized Markouts (equal weight)",
        "",
        "| Reference Market | Matched | At-Fill Edge (bps) | Lead vs Local (bps) |"
        " +100ms (bps) | +500ms (bps) | +5s (bps) |",
        "| --- | ---: | ---: | ---: | ---: | ---: | ---: |",
    ]

    def fmt(v: float | None) -> str:
        return "n/a" if v is None else f"{v:+.2f}"

    for key, s in report["reference_summary"].items():
        m = s["mean_markouts_bps"]
        lines.append(
            f"| `{key}` | {s['matched_fills']} | {fmt(s['mean_vs_fill_bps'])} |"
            f" {fmt(s['mean_lead_vs_local_bps'])} | {fmt(m.get('100ms'))} |"
            f" {fmt(m.get('500ms'))} | {fmt(m.get('5000ms'))} |"
        )
    lines.extend([
        "", "## Markout Weighting & Coverage", "",
        "Diagnostic markouts are not realized cash PnL or confirmed eligible turnover. "
        "Net labels subtract the rated fill fee once; unknown fees remain unrated.",
        "",
        "| Market / Cohort | Horizon | Equal (bps) | Quantity (bps) | Notional (bps) | Labels | Notional Coverage |",
        "| --- | --- | ---: | ---: | ---: | ---: | ---: |",
    ])
    cohorts = [(key, s.get("markout_statistics", {})) for key, s in report["reference_summary"].items()]
    cohorts.append(("primary after rated fee", report.get("net_primary_markout_statistics", {})))
    for key, stats in cohorts:
        for horizon, s in stats.items():
            coverage = s["notional_coverage"]
            coverage_text = "n/a" if coverage is None else f"{coverage:.1%}"
            lines.append(
                f"| `{key}` | {horizon} | {fmt(s['equal_weight_bps'])} | "
                f"{fmt(s['quantity_weighted_bps'])} | {fmt(s['notional_weighted_bps'])} | "
                f"{s['valid_label_count']}/{s['fill_count']} | {coverage_text} |"
            )
    return "\n".join(lines) + "\n"


def main() -> None:
    if sys.argv[1:] == ["--pair-basis"]:
        if __package__:
            from .pair_basis_attribution import attribute_portfolio
            from .pair_basis_evidence import run_stdin
        else:
            from pair_basis_attribution import attribute_portfolio
            from pair_basis_evidence import run_stdin
        raise SystemExit(run_stdin(attribute_portfolio))

    parser = argparse.ArgumentParser(description=__doc__, epilog=(
        "Pair Basis portfolios use a separate mode: --pair-basis reads one offline capture JSON on stdin."
    ))
    parser.add_argument("--telemetry-db", type=Path, required=True, help="Path to telemetry.sqlite3 or .sqlite3.gz")
    parser.add_argument("--session-id", default=None, help="Specific session_id (defaults to latest)")
    parser.add_argument("--duckdb", type=Path, default=None, help="Path to lakehouse.duckdb containing v_bbo_quotes")
    parser.add_argument("--parquet-bbo-glob", default=None, help="Optional Parquet glob for bbo_quotes")
    parser.add_argument("--bbo-ndjson", type=Path, default=None, help="Optional Silver staging bbo_quotes.ndjson.gz")
    parser.add_argument(
        "--lifecycle-ndjson", type=Path, default=None,
        help="Optional Silver staging feed_lifecycle.ndjson.gz",
    )
    parser.add_argument("--parquet-lifecycle-glob", default=None, help="Optional Parquet glob for feed_lifecycle")
    parser.add_argument(
        "--collector-region", default=None,
        help="Collector region filter (required for --duckdb / --parquet-bbo-glob, e.g. tokyo)",
    )
    parser.add_argument("--campaign-id", default=None, help="Optional campaign_id filter")
    parser.add_argument("--local-market", required=True, help="venue:domain:market, e.g. lighter:core:0")
    parser.add_argument("--reference-markets", nargs="+", required=True, help="Reference venue:domain:market keys")
    parser.add_argument("--max-quote-age-ms", type=int, default=5_000)
    parser.add_argument("--markdown-out", type=Path, default=None)
    args = parser.parse_args()

    try:
        telemetry = load_session_telemetry(args.telemetry_db, session_id=args.session_id)
        report = attribute_session(
            telemetry,
            bbo_ndjson_path=args.bbo_ndjson,
            duckdb_path=args.duckdb,
            parquet_bbo_glob=args.parquet_bbo_glob,
            lifecycle_ndjson_path=args.lifecycle_ndjson,
            parquet_lifecycle_glob=args.parquet_lifecycle_glob,
            collector_region=args.collector_region,
            campaign_id=args.campaign_id,
            local_market_key=args.local_market,
            reference_market_keys=args.reference_markets,
            max_quote_age_ms=args.max_quote_age_ms,
        )
    except ValueError as exc:
        parser.error(str(exc))
    if args.markdown_out is not None:
        args.markdown_out.write_text(render_markdown_summary(report), encoding="utf-8")
    print(json.dumps(report, indent=2, sort_keys=True))


if __name__ == "__main__":
    main()
