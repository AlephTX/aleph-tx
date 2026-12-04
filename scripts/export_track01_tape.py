#!/usr/bin/env python3
"""Export one collector campaign's Silver BBO Parquet files to Track 01 replay NDJSON.

Pass each input file explicitly. Each --pair specifies the shadow symbol ID followed
by the reference and target venue, domain and market. The start and end are inclusive
availability times covering the intended warm-up, decisions and drain.
"""

from __future__ import annotations

import argparse
import math
import os
import tempfile
from pathlib import Path


def write_tape(rows, output, symbol_ids: set[int], start_ms: int) -> int:
    books = {sid: [None, None] for sid in symbol_ids}
    emitted_symbols = set()
    previous = None
    count = 0
    for ts, seq, sid, target, rx, tradable, bid, ask, bid_qty, ask_qty in rows:
        if ts is None or seq is None or seq < 0:
            raise ValueError("missing or invalid collector order key")
        key = (ts, seq)
        if previous is not None and key <= previous:
            raise ValueError("conflicting or regressing collector order at an availability timestamp")
        previous = key
        if rx is None or not 0 < rx <= ts:
            raise ValueError("invalid receipt/availability time")
        if tradable:
            if (
                not all(v is not None and math.isfinite(v) and v > 0 for v in (bid, ask, bid_qty, ask_qty))
                or ask <= bid
            ):
                raise ValueError("tradable Silver BBO has invalid prices or sizes")
        else:
            # An invalidating observation must replace the preceding quote on that leg.
            bid = ask = bid_qty = ask_qty = 0.0
        pair = books[sid]
        pair[target] = (bid, ask, bid_qty, ask_qty, rx)
        ref, tgt = pair
        if ts < start_ms or ref is None or tgt is None:
            continue
        output.write(
            f'{{"kind":"track1_bbo","symbol_id":{sid},"now_ms":{ts},'
            f'"ref_bid":{ref[0]},"ref_ask":{ref[1]},"ref_recv_ms":{ref[4]},'
            f'"tgt_bid":{tgt[0]},"tgt_ask":{tgt[1]},"tgt_recv_ms":{tgt[4]},'
            f'"tgt_bid_sz":{tgt[2]},"tgt_ask_sz":{tgt[3]}}}\n'
        )
        count += 1
        emitted_symbols.add(sid)
    if emitted_symbols != symbol_ids:
        raise ValueError("one or more requested pairs have no paired observations in the interval")
    return count


def export_tape(connection, files, campaign, region, pairs, start_ms, end_ms, output):
    if not 0 < start_ms <= end_ms:
        raise ValueError("invalid inclusive availability interval")
    symbols = set()
    markets = set()
    mapping = []
    for symbol, rv, rd, rm, tv, td, tm in pairs:
        sid = int(symbol)
        if sid in symbols or not 0 <= sid <= 65535:
            raise ValueError("shadow symbol IDs must be unique u16 values")
        symbols.add(sid)
        for target, key in enumerate(((rv, rd, rm), (tv, td, tm))):
            if key in markets or not all(key):
                raise ValueError("each input market must identify one leg of one pair")
            markets.add(key)
            mapping.extend([sid, target, *key])
    if not mapping or not files or not all(Path(p).is_file() for p in files):
        raise ValueError("explicit existing Parquet files and at least one pair are required")
    placeholders = ",".join("(?,?,?,?,?)" for _ in markets)
    cursor = connection.execute(
        f"""WITH legs(sid,target,venue,domain,market) AS (VALUES {placeholders})
            SELECT b.available_at_ms,b.sequence,l.sid,l.target,b.received_at_ms,b.tradable,
                   b.bid_px_f64,b.ask_px_f64,CAST(b.bid_sz AS DOUBLE),CAST(b.ask_sz AS DOUBLE)
            FROM read_parquet(?,union_by_name=true) b
            JOIN legs l ON b.venue=l.venue AND b.domain=l.domain AND b.market=l.market
            WHERE b.campaign_id=? AND b.collector_region=? AND b.available_at_ms<=?
            ORDER BY b.available_at_ms,b.sequence""",
        [*mapping, [str(p) for p in files], campaign, region, end_ms],
    )
    rows = (row for batch in iter(lambda: cursor.fetchmany(8192), []) for row in batch)
    return write_tape(rows, output, symbols, start_ms)


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--campaign", required=True)
    parser.add_argument("--region", required=True)
    parser.add_argument(
        "--pair",
        nargs=7,
        action="append",
        required=True,
        metavar=("ID", "REF_VENUE", "REF_DOMAIN", "REF_MARKET", "TARGET_VENUE", "TARGET_DOMAIN", "TARGET_MARKET"),
    )
    parser.add_argument("--start-ms", type=int, required=True)
    parser.add_argument("--end-ms", type=int, required=True)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("files", type=Path, nargs="+")
    args = parser.parse_args()
    from quant_research_runner import check_sealed_holdout_paths

    check_sealed_holdout_paths(
        [
            *args.files,
            *(p.resolve() for p in args.files),
            Path(f"campaign_id={args.campaign}") / "bbo.parquet",
            args.output,
        ]
    )
    import duckdb

    with duckdb.connect() as conn:
        conn.execute("SET memory_limit='1GB'")
        conn.execute("SET threads=2")
        with tempfile.NamedTemporaryFile(mode="w", dir=args.output.parent, encoding="ascii", delete=False) as tape:
            try:
                n = export_tape(
                    conn, args.files, args.campaign, args.region, args.pair, args.start_ms, args.end_ms, tape
                )
                tape.flush()
                # Publish only a complete export and preserve an existing tape.
                os.link(tape.name, args.output)
            finally:
                Path(tape.name).unlink(missing_ok=True)
    print(f"{n} paired BBO observations")


if __name__ == "__main__":
    main()
