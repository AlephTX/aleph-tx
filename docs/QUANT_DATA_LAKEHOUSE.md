# Quantitative Market Data Lakehouse & WSL Backtest Guide

Defines the end-to-end engineering architecture and operating procedures for
storing multi-terabyte public market captures in Google Drive
(`AlephTX-Quant-Lakehouse`) while running low-latency collection on
`oasis-tokyo` (`asia-northeast1`) and heavy columnar analytics + causal 10-hour
replays on a local Linux/WSL2 workstation (`aleph`).

Related contracts and tools:
- [Strategy & safety guide](../AGENTS.md)
- [Data-source registry](RESEARCH_DATA_SOURCES.md)
- [Public capture recording](PERP_RECORDING.md)
- [Partitioned public archive](PUBLIC_MARKET_ARCHIVE.md)
- [Lakehouse CLI](../scripts/quant_lakehouse.py)

---

## 1. System Topology & Design Principles

```
┌──────────────────────────────────────────────────────────────────────────┐
│ 1. Cloud Primary Host: oasis-tokyo (GCP asia-northeast1, Static JP IP)   │
│    - Live trading + perp-capture (Arcus, Entropy, TradeXYZ, Lighter RH,  │
│      Lighter Core, Binance USD-M, BULK, Extended)                        │
│    - Writes locally -> collector/end seal -> seal-bronze manifest        │
│    - Low-priority background upload -> SHA-256 verify -> evict-local     │
└───────────────────────────────┬──────────────────────────────────────────┘
                                │ Internal Google backbone ($0 GCP egress)
                                ▼
┌──────────────────────────────────────────────────────────────────────────┐
│ 2. Durable 20 TB Object Hub: Google Drive (AlephTX-Quant-Lakehouse)      │
│    - 00_catalog/            Immutable schema & campaign manifests        │
│    - 10_bronze_raw/         Coarse-grained .ndjson.gz/.zst streams       │
│      ├── tokyo_selection_dev/    Open for SQL screening & tuning         │
│      ├── tokyo_holdout_vault/    Frozen W_holdout 10h validation vault   │
│      └── taiwan_legacy_archive/  Historical ~50ms+ regime (split_role=legacy_diagnostic, never pooled) │
│    - 20_silver_normalized/  Single-file .parquet.tar & replay tapes      │
│    - 30_external_evidence/  Market terms, fee schedules, RWA calendars   │
│    - 40_gold_experiments/   Isolated ledgers (quant / arb / turnover)    │
└───────────────────────────────┬──────────────────────────────────────────┘
                                │ Asynchronous batch pull (store & forward)
                                ▼
┌──────────────────────────────────────────────────────────────────────────┐
│ 3. Research & Backtest Workstation: WSL2 Ubuntu NVMe (32 GB / RTX 4070Ti)│
│    - Native ext4 storage: ~/aleph-tx-lakehouse/ (never /mnt/c 9P mount)  │
│    - DuckDB + Hive Zstd Parquet: millisecond SQL screening & markouts    │
│    - GPU/CPU feature research on W_train / selection_dev                 │
│    - Deterministic Rust 10-hour causal replay (cross_venue)              │
└──────────────────────────────────────────────────────────────────────────┘
```

### Four Hard Engineering Rules

1. **Public Market Data Only**: Private keys, credentials, profile TOMLs,
   account IDs, signed payloads, and private order/fill/balance/telemetry/journal
   records are strictly prohibited from entering the Lakehouse. Keep personal
   Google Drive Folder IDs in untracked local config (`~/.config/aleph-tx/`),
   never in Git.
2. **Never Mount Google Drive via FUSE for Live Writes or Mutable Databases**:
   Google Drive is an immutable blob object store, not a POSIX block device.
   Never stream `.partial` captures or open `.duckdb` / `.sqlite3` files over a
   Drive FUSE mount.
3. **Avoid Small-File API Throttling**: Google Drive throttles object creation
   to roughly 2–3 files/sec. Keep Bronze captures as coarse-grained multi-hour
   `.ndjson.gz`/`.ndjson.zst` files, and pack partitioned Silver Parquet trees
   into deterministic `.parquet.tar` bundles (`bundle-parquet`) before syncing
   back to Drive.
4. **Dual Silver Representation (SQL Analytics vs. Causal Execution)**:
   - **Analytical Store (`DuckDB + Zstd Parquet`)**: Used for cross-venue spread
     discovery, lead-lag regression, adverse-selection markouts, fee-signature
     audits, and ML feature engineering on `tokyo_selection_dev`.
   - **Causal Simulation Store (`perp-compile` `.ndjson.zst` tapes)**: Final
     strategy validation always runs continuous **10-hour validation units**
     through the Rust execution state machine (`cross_venue`) with independent
     capital and loss budgets per strategy arm.

---

## 2. Receipt-Causal Silver Schema (`DuckDB + Zstd Parquet`)

`scripts/quant_lakehouse.py normalize` and `build-duckdb` materialize four
canonical tables sorted strictly by **`(venue, domain, market, available_at_ms, sequence)`**
(`public_trades` adds `trade_index` as a sixth key)
and Hive-partitioned by **`(collector_region, venue, utc_date, campaign_id)`** with
`COMPRESSION ZSTD` and `ROW_GROUP_SIZE 250000`:

| Table | Primary Contents | Critical Causal & Precision Invariants |
| --- | --- | --- |
| `bbo_quotes` | Top-of-book & depth counts across `arcus`, `entropy` (`io:*`), `trade_xyz` (`xyz:*`), `lighter_robinhood`, `lighter`, `binance`, `bulk`, `extended`, `hyperliquid`, `coinbase`, plus `hyperliquid_<prefix>` for other HIP-3 deployers | Reconstructs stateful L2 deltas (`lighter`, `lighter_robinhood`, `extended`), converts wire µs/ns clocks (`arcus`, `lighter`, `bulk`) to `source_time_ms` while preserving `raw_source_time`, and stores both `DECIMAL(38, 12)` (`bid_px`, `ask_px`, `bid_sz`, `ask_sz`) and `DOUBLE` (`mid_px_f64`, `spread_bps_f64`). |
| `public_trades` | Post-subscription acknowledged public trades (`arcus_trades`, `hyperliquid_trades`, `lighter_trades`, `lighter_robinhood_trades`, `extended_trades`) | Requires explicit subscription ack before accepting prints, drops pre-subscription cached snapshots (`subscribed/trade`, Extended `seq=1`, Hyperliquid `time < online_since`), deduplicates reconnect prints, preserves Arcus and Lighter `transaction_time_us` plus Lighter integer `maker_fee_raw`/`taker_fee_raw`, and flags `price == 0` bankruptcy transfers via `is_zero_price_transfer = true`. |
| `funding_and_ctx` | `market_stats`, `active_asset_ctx`, `hourly_funding_history`, `index_price`, `market_ctx` (Arcus REST) | Preserves `source_time_ms = NULL` when a venue publishes no exchange clock (`Hyperliquid activeAssetCtx`) instead of fabricating receipt time; binds settled hourly funding rates to their true receipt `available_at_ms`. |
| `feed_lifecycle` | `connected`, `subscribed`, `disconnect`, `clock_refresh`, `clock_probe`, `sequence_gap`, `segment_start`, `segment_end`, `end` | Captures Lighter subscription RTT brackets (`request_sent_at_ms`..`received_at_ms`) and records sequence/nonce discontinuities explicitly so downstream queries never bridge across unrecorded gaps. `v_stream_health` excludes `clock_probe` rows. |

> **Why sort by `available_at_ms, sequence` instead of `source_time_ms`?**
> Sorting a backtest table by exchange timestamp (`source_time_ms`) moves
> network-delayed venue packets backward in time before the collector actually
> observed them, creating synthetic arbitrage edges. Always join across venues
> using `ASOF JOIN` on `available_at_ms`. The nanosecond columns
> `available_wall_ns` and `receipt_wall_ns` exist only in `v_bbo_quotes`, so a
> `--precise-times` join on them is limited to that table.

---

## 3. `oasis-tokyo` Primary Cloud Host Specification & Workflow

### Provisioned Hardware & Network Spec (`asia-northeast1`)

`oasis-tokyo` uses dedicated AMD Milan physical cores, `GVNIC`, and low-latency
TCP sysctls sized to stay comfortably within a 49-day promotional credit budget:

| Component | `oasis-tokyo` Production Spec | Engineering Rationale |
| --- | --- | --- |
| Machine type | `t2d-standard-2` (2 vCPU = 2 dedicated non-SMT physical AMD EPYC Milan Zen 3 cores, 8 GB RAM + 4 GB swap) | Tau T2D provides one physical core per vCPU without hyperthreading (matching `src/transport/mod.rs`), while 2 total cores still do not fit the 4+ vCPU `CPUAffinity=2` layout in [the edge runbook](../deploy/oasis/README.md); override `CPUAffinity` through a systemd drop-in when a second live unit shares the host. Can be resized offline to `t2d-standard-4` in 30s without changing IP or disk. |
| Boot disk | **`60 GB` `pd-balanced`** (Ubuntu 24.04 LTS) | Provides >`40 GiB` free buffer for 10-hour multi-venue capture windows prior to verified Google Drive eviction (`evict-local`) and permanent local SQLite order history (`telemetry.sqlite3`). |
| NIC driver | **`GVNIC`** (`--network-interface=nic-type=GVNIC,network-tier=PREMIUM`) | Replaces legacy `virtio_net` (`ens4`) with Google Virtual NIC (`gve`) for cleaner packet pacing and lower tail latency. |
| External IP | **Reserved Static Regional IP (`asia-northeast1`, `PREMIUM`)** | Verified for `country=JP` (`NRT`) and `200 OK` / `101 Switching Protocols` across Arcus, Entropy (`io:*`), TradeXYZ (`xyz:*`), Lighter Robinhood, Lighter Core, and Binance USD-M. |
| Kernel sysctl | `fq` + `bbr` + `tcp_slow_start_after_idle=0` + `16 MB` socket buffers | Prevents keep-alive HTTPS congestion-window resets between order bursts and paces background Drive uploads smoothly. |

### Cloud Seal -> Low-Impact Drive Upload -> Local Eviction

1. **Configure least-privilege `rclone` on `oasis-tokyo`**:
   - Use OAuth scope **`drive.file`** (grants access *only* to files/folders
     created by `rclone` or explicitly placed in its root folder, never your
     personal Drive root).
2. **Seal completed capture**:
   ```bash
   python3 scripts/quant_lakehouse.py seal-bronze \
     data/captures/2026-11-16-tokyo-priority.ndjson.gz \
     --campaign-id 2026-11-16-tokyo-priority \
     --collector-region tokyo \
     --split-role selection_dev \
     --manifest-out data/captures/2026-11-16-tokyo-priority.manifest.json
   ```
3. **Upload with idle CPU/IO priority and bandwidth cap** (protects live trading;
   the deployed flywheel unit uses `--bwlimit 3M`):
   ```bash
   nice -n 19 ionice -c 3 rclone copyto --bwlimit 5M --drive-chunk-size 64M \
     data/captures/2026-11-16-tokyo-priority.ndjson.gz \
     aleph-lakehouse:10_bronze_raw/tokyo_selection_dev/2026-11-16-tokyo-priority.ndjson.gz

   nice -n 19 ionice -c 3 rclone copyto --bwlimit 5M \
     data/captures/2026-11-16-tokyo-priority.manifest.json \
     aleph-lakehouse:00_catalog/campaigns/2026-11-16-tokyo-priority.manifest.json
   ```
4. **Verify remote hash and evict local multi-GB blob**:
   - After verifying the remote SHA-256 and byte count via `rclone hashsum sha256`
     or `rclone lsl` and writing `2026-11-16-tokyo-priority.receipt.json`:
   ```bash
   python3 scripts/quant_lakehouse.py evict-local \
     --capture data/captures/2026-11-16-tokyo-priority.ndjson.gz \
     --manifest data/captures/2026-11-16-tokyo-priority.manifest.json \
     --remote-receipt data/captures/2026-11-16-tokyo-priority.receipt.json
   ```
   - `evict-local` refuses deletion if any byte count or SHA-256 differs, and
     replaces the raw blob with a tiny `.evicted.json` receipt while preserving
     the local `.manifest.json`.

---

## 4. `aleph` WSL2 Ubuntu Backtest Workstation Setup

### 1. Multi-Partition WSL2 NVMe Tiering & Memory Tuning (Critical)

When Windows 11 splits a large PCIe 4.0 NVMe SSD across multiple partitions
(for example, `C:\` OS + `D:\` host apps + `E:\` data + WSL `ext4.vhdx`), split
hot random/analytical workloads from cold sequential archives across tiers:

| Storage Tier | Mount & Backing | Measured Throughput | Assigned Workloads |
| --- | --- | --- | --- |
| **Tier 0 — Hot Compute (`ext4`)** | `~/aleph-tx-lakehouse/` & `~/funspace/aleph-tx` (native WSL2 `ext4.vhdx` block device) | `~2.4 GB/s` write, `15+ GB/s` cached read, native POSIX `mmap` | `lakehouse.duckdb` + WAL, unpacked Silver Zstd Parquet (`parquet/`), `silver_staging/`, active causal `replay_tapes/`, `gold/` ledgers, Rust `cargo` `target/`, `uv` `.venv` |
| **Tier 1 — Cold Bronze Vault (`E:\`)** | `/mnt/e/AlephTX-Lakehouse/10_bronze_raw/` | `~420–475 MB/s` sequential stream | Multi-hundred-GB immutable raw `.ndjson.gz`/`.zst` archives (`tokyo_selection_dev`, `tokyo_holdout_vault`, `taiwan_legacy_archive`). Prevents `ext4.vhdx` dynamic bloat while streaming faster than gzip/zstd JSON parsing. |
| **Tier 2 — Bundle & Evidence Cache (`C:\`)** | `/mnt/c/AlephTX-Lakehouse/` | `~375–470 MB/s` sequential stream | `.parquet.tar` transport bundles (`20_silver_bundles/`), `30_external_evidence/`, and `rclone` staging cache on idle NVMe space (keep `>75%`-used host partitions excluded). |

> **Rule**: Never put `.duckdb` databases, unpacked `.parquet` query trees,
> Python `.venv`, or Rust `target/` directories on `/mnt/c` or `/mnt/e` `9p`
> mounts — keep all random/metadata-heavy workloads on Tier 0 native `ext4`, and
> pass canonical real paths (not directory symlinks) to `scripts/quant_lakehouse.py`.

1. **Reserve 24 GB RAM for WSL2** in Windows `%USERPROFILE%\.wslconfig`:
   ```ini
   [wsl2]
   memory=24GB
   swap=8GB
   localhostForwarding=true
   ```
2. **Bootstrap workstation toolchain (`uv`, `duckdb`, `rclone`, CUDA PATH)**:
   ```bash
   # User-space install (no root required)
   curl -LsSf https://astral.sh/uv/install.sh | sh
   curl -fsSL https://install.duckdb.org | sh
   uv venv ~/aleph-tx-lakehouse/.venv --python python3
   uv pip install --python ~/aleph-tx-lakehouse/.venv/bin/python \
     duckdb pyarrow polars numpy scipy xgboost
   ```

### 2. Pull Bronze -> Normalize -> Build DuckDB + Zstd Parquet

```bash
source ~/aleph-tx-lakehouse/lakehouse_env.sh

# 1. Pull new sealed Tokyo selection captures into Tier 1 Cold Bronze Vault (E:\)
rclone copy --transfers 4 --drive-chunk-size 128M \
  aleph-lakehouse:10_bronze_raw/tokyo_selection_dev/ \
  "$ALEPH_BRONZE_VAULT/tokyo_selection_dev/"

# 2. Stream-normalize from Tier 1 (E:\) into Tier 0 Hot ext4 staging
~/aleph-tx-lakehouse/.venv/bin/python scripts/quant_lakehouse.py normalize \
  "$ALEPH_BRONZE_VAULT/tokyo_selection_dev/2026-11-16-tokyo-priority.ndjson.gz" \
  --output-dir "$ALEPH_SILVER_STAGING/2026-11-16-tokyo-priority" \
  --campaign-id 2026-11-16-tokyo-priority \
  --collector-region tokyo \
  --precise-times

# 3. Compile sorted Zstd Parquet partitions + DuckDB views on Tier 0 Hot ext4
~/aleph-tx-lakehouse/.venv/bin/python scripts/quant_lakehouse.py build-duckdb \
  --staging-dir "$ALEPH_SILVER_STAGING/2026-11-16-tokyo-priority" \
  --parquet-root "$ALEPH_PARQUET_ROOT" \
  --db-path "$ALEPH_DUCKDB_PATH" \
  --require-duckdb

# 4. (Optional) Pack Parquet shards into Tier 2 Bundle Cache (C:\) for Drive upload
~/aleph-tx-lakehouse/.venv/bin/python scripts/quant_lakehouse.py bundle-parquet \
  --source-dir "$ALEPH_PARQUET_ROOT" \
  --bundle-out "$ALEPH_BUNDLE_CACHE/2026-11-16-tokyo-priority.parquet.tar" \
  --campaign-id 2026-11-16-tokyo-priority

# 5. (Optional) Verify and unpack a Silver bundle back onto local storage
~/aleph-tx-lakehouse/.venv/bin/python scripts/quant_lakehouse.py unpack-bundle \
  --bundle "$ALEPH_BUNDLE_CACHE/2026-11-16-tokyo-priority.parquet.tar" \
  --manifest "$ALEPH_BUNDLE_CACHE/2026-11-16-tokyo-priority.parquet.manifest.json" \
  --target-dir "$ALEPH_PARQUET_ROOT"
```

Before writing Parquet or DuckDB output, `build-duckdb` checks each staged
gzip file against the compressed length and SHA-256 in its Silver manifest.
Zero-row tables have an empty gzip stream with its own recorded digest.

A sealed capture with conflicting Arcus trade identities can still support research
on unaffected streams. First retain the strict normalization error and identify the
affected markets from the Bronze archive. For a separate derived campaign, repeat
`--withhold-arcus-trade-market MARKET` on the `normalize` command for each affected
market. Use a distinct campaign ID, staging directory, Parquet root and DuckDB file
for the projection, then pass `--allow-partial-projection` to `build-duckdb`.
The build rejects partial staging by default before writing any output. The projection
manifest and build result record `silver_partial_market_projection` and the
number of omitted subscription and trade messages by market. The receipt clock sees
every original row, and unaffected records retain their original sequence numbers.
Books for an excluded trade market remain available for book-only work. Strategies
that need those prints must record missing trade coverage. Check the market keys in
`withheld_arcus_trade_messages` first, including keys with zero observed messages.
For other markets, `v_stream_health.arcus_trade_subscriptions` counts observed
Arcus trade subscriptions. Check the relevant connection epochs and gaps as well
when a strategy needs continuous trade coverage.

For a Lighter public trade update with positive price and zero quantity, first
audit the sealed Bronze input. Record its digest, the source, the numeric market
ID, the number of observations (including retransmissions), and whether the same
trade identity also appears with different economics. In a separate projection
pass `--quarantine-zero-size-trade SOURCE MARKET_ID OBSERVATIONS` to `normalize`.
For example, the audited W08 RWA input uses
`--quarantine-zero-size-trade lighter_robinhood_trades 32 1`. This scope may
accompany `--withhold-arcus-trade-market` when both omissions apply.

The normalizer checks identities across subscription snapshots and updates.
A conflicting duplicate, an unexpected zero, a negative size, or a different
count prevents publication of the Silver manifest. A count mismatch removes the
staging directory created by that attempt. After rechecking the source count,
retry at the same path. Positive-quantity transfers at zero price retain their
transfer flag. Build the partial catalog at a distinct
destination with `--allow-partial-projection`. Both receipts record the scope
under `quarantined_zero_quantity`. Reconcile retained identities, times, sides,
prices and sizes against Bronze before using the affected market.

For a Lighter book with nonpositive sequence numbers, audit the sealed source
by venue and numeric market ID. In a separate campaign,
`--withhold-lighter-book SOURCE MARKET_ID INVALID_NONCES` omits every book
snapshot and update for that channel, including valid observations. An exact
count mismatch aborts publication. Other venues, market statistics and trade
channels retain their own coverage. Both the partial Silver manifest and the
DuckDB build receipt record the scope, snapshot count and update count under
`withheld_lighter_book`. Use a dedicated database and Parquet root. Verify any
dependent strategy’s book, reference clock and public trades independently
against the original archive before scoring it.

### 3. Example Causal DuckDB Queries (Zero Look-Ahead)

```sql
-- 1. Causal ASOF cross-venue NVDA quote dislocation: Arcus vs TradeXYZ (xyz:NVDA)
--    Always pre-filter each leg in a CTE and tie-break same-ms multi-updates by
--    highest sequence (`QUALIFY ROW_NUMBER()`) before ASOF JOIN so each venue matches
--    the deterministic latest prior quote of the counterparty venue rather than itself.
WITH arcus_bbo AS (
    SELECT collector_region, available_at_ms, sequence, bid_px, ask_px, bid_px_f64, ask_px_f64, mid_px_f64
    FROM v_bbo_quotes
    WHERE collector_region = 'tokyo' AND venue = 'arcus' AND market = 'NVDA-USD' AND tradable
    QUALIFY ROW_NUMBER() OVER (PARTITION BY collector_region, available_at_ms ORDER BY sequence DESC) = 1
),
xyz_bbo AS (
    SELECT collector_region, available_at_ms, sequence, bid_px, ask_px, bid_px_f64, ask_px_f64, mid_px_f64
    FROM v_bbo_quotes
    WHERE collector_region = 'tokyo' AND venue = 'trade_xyz' AND market = 'xyz:NVDA' AND tradable
    QUALIFY ROW_NUMBER() OVER (PARTITION BY collector_region, available_at_ms ORDER BY sequence DESC) = 1
)
SELECT
    x.available_at_ms,
    a.bid_px AS arcus_bid,
    a.ask_px AS arcus_ask,
    x.bid_px AS xyz_bid,
    x.ask_px AS xyz_ask,
    ((a.bid_px_f64 - x.ask_px_f64) / x.mid_px_f64) * 10000.0 AS buy_xyz_sell_arcus_bps
FROM xyz_bbo x
ASOF JOIN arcus_bbo a
  ON x.collector_region = a.collector_region
 AND x.available_at_ms >= a.available_at_ms
WHERE (x.available_at_ms - a.available_at_ms) <= 1000;

-- 2. Lighter Robinhood fee-signature & non-bankruptcy volume distribution
SELECT
    market,
    maker_fee_raw,
    taker_fee_raw,
    COUNT(*) AS fills,
    SUM(notional_f64) AS notional_usd
FROM v_public_trades
WHERE collector_region = 'tokyo'
  AND venue = 'lighter_robinhood'
  AND NOT is_zero_price_transfer
GROUP BY market, maker_fee_raw, taker_fee_raw
ORDER BY notional_usd DESC;
```

### 4. Continuous 10-Hour Validation Contract

1. Use DuckDB SQL and GPU notebooks (`RTX 4070 Ti`) **only** on
   `tokyo_selection_dev` to screen spreads, latency distributions, markouts,
   and candidate parameters.
2. Freeze strategy parameters and split boundaries before touching any file in
   `10_bronze_raw/tokyo_holdout_vault/`.
3. Compile causal replay tapes (`scripts/archive_public_capture.py compile`) and
   run continuous **10-hour** Rust replays (`cross_venue`) separately for each
   strategy arm (`01_quant_profit`, `02_hedge_arbitrage`, `03_incentive_turnover`),
   storing resulting manifests and reports in the matching subfolder under
   `40_gold_experiments/`.

---

## 5. Live-as-Data-Flywheel & Post-Trade Attribution

During live or shadow operations on `oasis-tokyo`, public multi-venue market
slices and strictly isolated private telemetry snapshots ship asynchronously to
feed post-trade attribution on `aleph` with zero impact on order/cancel latency:

1. **In-Process Zero-Gap Rolling Capture (`perp-capture -segment-duration 1h`)**:
   - Rotates active `.segNNNN.ndjson.gz.partial` slices into immutable
     `.segNNNN.ndjson.gz` files every 1–2 hours without dropping WebSockets or
     resetting L2 delta books, `run_id`, or `sequence`.
   - Individual segments record `coverage_class = "rolling_segment"` and
     `meets_ten_hour_validation_unit = false`; `quant_lakehouse.py seal-segment-chain`
     certifies a continuous 10-hour unit only after verifying unbroken `run_id`
     and `sequence` continuity (`seg[k].last_sequence + 1 == seg[k+1].first_sequence`).
2. **Linux Idle-Priority Shipper & Isolated Private Hot-Backup ([flywheel_sync.py](../scripts/flywheel_sync.py))**:
   - **Public Bronze (`ship-public`)**: Runs under `chrt -i 0 nice -n 19 ionice -c 3`
     with `rclone copyto --bwlimit 3M --drive-chunk-size 64M`, verifies remote
     size and SHA-256 into `.upload_receipt.json`, and evicts local `.ndjson.gz`
     slices after `--min-evict-age-secs` (see opt-in unit templates
     [aleph-tx-flywheel.service](../deploy/oasis/aleph-tx-flywheel.service) and
     [aleph-tx-flywheel.timer](../deploy/oasis/aleph-tx-flywheel.timer)).
     With a configured upload destination, `shipped_count` includes archives
     covered by a matching size and SHA-256 receipt. A shipped entry reports
     `remote_uri` only when its receipt names the configured object exactly.
     A Drive object receipt or an earlier destination yields `remote_uri=null`
     and `configured_uri_matches_receipt=false`. The original receipt stays
     available for recovery. The summary and the eviction check both require
     an integer byte count, the matching hash, and a nonempty object location.
     The shipper checks `--evict-below-free-gib` before starting each archive
     and after the final archive. If free space falls below the threshold
     during a pass, the next check prioritizes eligible closed captures with a
     manifest and upload receipt in age order, including captures already
     processed in that pass. The minimum age is checked when considering files
     for eviction, so a verified capture can become eligible during a long pass.
     Each eviction recomputes the archive size and SHA-256 and verifies the
     receipt before writing the tombstone and removing the local copy.
     A failed eviction preserves the affected archive and increments
     `eviction_failure_count`. The same pass can reclaim other verified files.
     The public summary reports `pending_backup_count`, `pending_backup_bytes`,
     `available_bytes` and `disk_below_eviction_threshold`, including when Tokyo
     has no configured upload destination. Compare those fields to distinguish
     active cleanup with no eligible archives from a stalled timer.
   - **Private Telemetry (`backup-private`)**: Hard-blocks any destination path
     matching public Lakehouse folders (`10_bronze_raw`, `20_silver_normalized`,
     `public`, etc.). Uses SQLite's online `Connection.backup()` API (`0600`
     `.sqlite3.gz`) and archives only completed `<session_id>.jsonl` files with a
     terminal `stopped` marker to `~/aleph-tx-lakehouse/private_telemetry/` (or
     an isolated `rclone crypt` remote).

   **Tokyo direct Drive handoff.** With `ship-public --drive-handoff`, Tokyo
   uploads each complete development capture from W44 onward into the configured
   Drive archive folder. The handoff accepts only files named
   `tokyo-(crypto|rwa|bulk)-YYYYMMDDTHHMMSSZ-wNN.ndjson.gz` with `wNN >= 44`
   whose parent is `<capture-dir>/<stream>`, so `--capture-dir` must be the
   parent of the stream directories; a shipper started against a single stream
   directory cannot use `--drive-handoff`. It also requires a configured remote
   destination with `collector_region = tokyo` and `split_role = selection_dev`.
   The job streams back the compressed capture and its
   manifest and compares sizes and SHA-256 before publishing the associated
   `.drive-ready.json`. It writes its local `.drive-complete.json` receipt only
   after reading back that marker. A legacy upload receipt alone leaves the
   Drive handoff pending. Tokyo may reclaim a verified archive under the disk
   watermark without waiting for a workstation. The remote ready marker
   remains available for Mac delivery after Tokyo has reclaimed its copy.
   Drive rate limiting backs off from `900 s` for up to four steps and records
   `drive_rate_limit_count`, `drive_deferred_count` and `drive_retry_not_before`.
   Give the flywheel service a private writable state directory for its own
   OAuth configuration and refresh token. Keep that configuration outside the
   repository. The opt-in scope excludes W41–W43 and unsealed fragments.

   **Mac-managed Drive delivery.** Use the current operator account's Tokyo IAP,
   aleph SSH, and gdrive CLI credentials. The checkout must contain
   `.agent-state/forward_ops_20261118/standing_capture_archive.py` and the existing
   IAP wrapper for legacy collection. In Tokyo direct mode the Mac worker
   reads and validates Drive ready markers, downloads their archives, and
   transfers verified bytes into aleph over the existing LAN SSH route. Select
   this mode with `--from-drive` on the worker and the plist renderer.
   The workers share the ordinary dispatcher lock. The legacy worker scans
   sealed development windows starting at W44, handles each archive independently
   of replay and the other lanes' window counters, verifies the aleph cold copy,
   then verifies the complete Drive download. It saves the readback result before
   publishing the Tokyo cleanup receipt so it can retry interrupted publication.
   Incomplete archives and sealed research holdouts stay outside this worker.

   Render and validate the direct reader as the existing Mac operator. The
   read-only plan counts Drive objects with readiness receipts.

   ```bash
   ops=.agent-state/forward_ops_20261118
   python3 -B "$ops/standing_capture_archive.py" --from-drive --plan
   jobdir=$(mktemp -d)
   job="$jobdir/com.alephtx.public-capture-archive.plist"
   python3 -B scripts/render_capture_archive_launch_agent.py --from-drive > "$job"
   plutil -lint "$job"
   ```

   After deployment is authorized, install the validated plist under the
   operator's `~/Library/LaunchAgents/` and bootstrap it in that user's GUI
   launchd domain. It runs on load and every quarter hour without ChatGPT open.
   A logged-out, powered-off, or disconnected Mac cannot archive. The next run
   enumerates the backlog. Per-run counts and the last result are available at
   `.agent-state/forward_ops_20261118/standing_drive_receive/status.json`.
   The launchd logs are in the same private directory. To suspend delivery,
   boot out the LaunchAgent. Receipts and unfinished staging stay available
   to the next run.

3. **Inventory maker fill attribution** ([live_attribution.py](../scripts/live_attribution.py))
   ```bash
   ~/aleph-tx-lakehouse/.venv/bin/python scripts/live_attribution.py \
     --telemetry-db ~/aleph-tx-lakehouse/private_telemetry/telemetry-latest.sqlite3.gz \
     --duckdb "$ALEPH_DUCKDB_PATH" \
     --collector-region tokyo \
     --local-market lighter_robinhood:robinhood:1 \
     --reference-markets binance:usdm:BTCUSDT arcus:mainnet:BTC-USD trade_xyz:hip3-xyz:xyz:NVDA \
     --markdown-out ~/aleph-tx-lakehouse/private_telemetry/attribution_latest.md
   ```
   - Uses the venue's `exchange_ts_ns` when available and otherwise records
     `telemetry_ts_ms` as the alignment clock. At-fill attribution uses the last
     observed book at or before the fill. A locked, withdrawn or conflicting book
     clears that price. Each horizon uses the first valid book in its own window.
     The NDJSON and DuckDB readers order same-millisecond updates by sequence and
     use `available_wall_ns` when present to resolve sub-millisecond arrivals.
     With millisecond-only input, quote ages retain millisecond precision.
   - The single-market report covers inventory maker sessions. Sequential basis
     sessions require attribution for each leg. Use `--session-id` to select a maker
     session when the latest session belongs to a basis runner.
   - Attribution schema 2 preserves the existing equal-weight means and adds
     `markout_statistics` per reference/horizon, `local_markout_statistics`,
     `net_primary_markout_statistics`, and `rated_fee_statistics`. Each reports
     equal-, fill-quantity-, and recorded-notional-weighted bps, valid-label
     counts, matched quantity/notional, and coverage against the entire session.
     Missing labels are excluded from means but remain in coverage denominators;
     unknown weights make total weight and coverage unknown. Empty cohorts have
     null means and coverage. Quantity weights are within one session/market,
     never pooled across different assets.
   - Net primary labels deduct the rated fill fee once and show their own coverage;
     missing fees cannot imply zero cost. These floating-point markout diagnostics
     do not replace exact cash/fee ledgers, add hedge slippage to realized PnL,
     or establish target-venue, paired, or reward-eligible turnover. Preserve those
     separate denominators in the replay `turnover_breakdown` and reward evidence.
