# AlephTX on Oasis (`oasis-tokyo`)

`oasis-tokyo` (`asia-northeast1-b`, replacing legacy Taiwan `oasis` in `asia-east1-b`) runs the low-latency multi-venue public feeder, three physically isolated 24/7 rolling `10h15m` (`36900s`) public capture streams (`aleph-perp-capture-{crypto,rwa,bulk}.service` writing to `/var/lib/aleph-tx-captures/{crypto,rwa,bulk}`), and a loopback-only dashboard as systemd services. Shared memory (`aleph-matrix`, 12 exchange slots) carries Lighter Core, Lighter Robinhood, Arcus, Hyperliquid Core, Entropy (`io:*`), TradeXYZ (`xyz:*`), and Binance USD-M reference perpetual quotes simultaneously (`deploy/oasis/feeder.toml`); optional RWA/auxiliary reference slots do not raise false weekend quote-stall alerts while closed. Idle-priority flywheel units (`aleph-tx-flywheel.service` / `aleph-tx-flywheel.timer`) and the rolling runner (`scripts/perp_rolling_runner.py`) automatically seal `.bronze_manifest.json` on every completed `wNN` window, upload under `SCHED_IDLE` + `ionice -c 3` (`--bwlimit 3M`) once `ALEPH_PUBLIC_BRONZE_REMOTE` is configured in `/etc/aleph-tx/flywheel.env`, and evict SHA-256-verified older windows when local free disk drops below `16 GiB`. The installer ships `lighter_inventory_mm`, `arcus_xyz_basis`, `pair_basis`, `entropy_lighter_basis`, `arcus_lighter_basis`, `arcus_rh_turnover` and `cross_venue`, plus `track01_track02_shadow` when it was built. Unit files are provided for `aleph-tx-live.service` (`lighter_inventory_mm`), `aleph-tx-arcus-xyz.service` (`arcus_xyz_basis`), and `aleph-tx-pair-basis.service` (`pair_basis`), all available for manual operation; the monitor also watches and can stop operator-provisioned `aleph-tx-arcus-core-mu.service` and `aleph-tx-xyz-lighter.service`. This deployment starts the feeder and dashboard only.

From your Mac, run `bash deploy/oasis/dashboard.sh` (override `OASIS_HOST`, `OASIS_ZONE`, `OASIS_SSH_TARGET`, or `OASIS_GCP_PROJECT` if needed) and open [the dashboard](http://127.0.0.1:8765/). The Google Cloud CLI connects via IAP, and SSH forwards the remote loopback port to the local loopback port. No dashboard port is exposed on the VM's public interface. Stop the command with Ctrl+C when finished. If a tunnel is already running, open the dashboard directly.

The console (`dashboard/`, Vite + React 19 + TypeScript) organizes monitoring into four accessible workspaces: overview and risk guards (persisted UTC daily loss breaker, EWMA post-fill markout quality, and per-session unit cost per `$1M` gross turnover), orders and dual-leg fills (`fills` and `hedge_fills` with IOC price/fee provenance badges), a sortable multi-session matrix with one-click session pinning (`?session=<id>`), and shared-memory market basis alongside journal logs. Status, orders, and fills refresh every three seconds; quotes older than 15 seconds are labelled delayed. A failed account request is shown separately from a successful request with no open positions.

## Telemetry, retention and history

When `ALEPH_TELEMETRY_DIR` is set, live strategies (`lighter_inventory_mm`, `arcus_xyz_basis`, `entropy_lighter_basis`, `arcus_lighter_basis`) append one JSONL file per session (orders, fills, risk snapshots) to `/var/lib/aleph-tx-telemetry`. Writes go through a bounded channel off the trading path; dropped records are counted and shown on the console. For JSONL retention, run `python3 /opt/aleph-tx/current/telemetry_store.py prune --dir /var/lib/aleph-tx-telemetry --max-age-days 7 --max-mb 200 --db /var/lib/aleph-tx-monitor/telemetry.sqlite3 --retention-days 14` with directory write permission. It checks committed SQLite offsets and inode identity before applying the 7-day and 200 MB JSONL thresholds. The monitor ingests those files incrementally into SQLite at `/var/lib/aleph-tx-monitor/telemetry.sqlite3` and prunes stopped sessions older than `ALEPH_MONITOR_RETENTION_DAYS` (default `14` days) hourly, so history survives restarts while bounding disk growth. PnL uses average cost, includes fees and rebates, and marks open inventory to the latest snapshot mid.

The sequential basis runners write one session per process run, with distinct exchange identifiers for Arcus, Entropy, and TradeXYZ paired with Lighter. The monitor attributes a basis session to a managed unit when the Linux service cgroup and route both match. Interactive runs stay available in session history. An active managed unit without a matching session raises an alert.

A basis snapshot contains the two reconciled positions and primary equity. Hedge equity and paired equity are available only when the same refresh obtained fresh Lighter equity. Snapshot time is the runner's observation time. The equity change measures account balances. The shutdown marker ends telemetry. The execution journal records whether venue cleanup was verified.

Arcus×Lighter can export observed Arcus fills for orders owned by the session. The monitor checks the session, venue, leg, account, market and evidence source. Repeated reports of the same order and venue trade ID count once. Partial fills of one order retain their individual IDs. Each row preserves its quote asset, fee amount and fee currency when available. USD subtotals use only explicitly USD-denominated amounts. Negative fees are rebates. Missing fees stay unknown.

`GET /api/basis_fills?session=<id>` returns the newest observed rows and per-leg coverage. Row prices, quantities, notionals and fees are exact decimal strings. Use the last row's `offset` as `before_offset` for the next page, including when fills share a timestamp. `observed_count` counts available rows. `usd_count` and `usd_fee_count` give the coverage of the numeric USD display subtotals. Arcus×Lighter exports observed Arcus primary fills (`arcus_order_fills`), Entropy×Lighter (`io:*`) and TradeXYZ×Lighter (`xyz:*`) export observed Hyperliquid private WS primary fills (`hl_user_fills`, preserving native fee tokens without assuming USD), and all three sequential routes export Lighter private WS hedge fills (`lighter_ws_fills`, with `rate_derived` PPM fee estimates rather than reported `fee_usd`), none of which certifies uninterrupted capture. Full turnover and trading PnL remain unknown in these sessions and in aggregate windows that overlap them.

A silent basis session keeps its end time unknown until it records `stopped` or the same managed route starts a new session in its own systemd unit after the previous session's last evidence. This upper bound governs window coverage and SQLite retention. An interactive run or a different unit using the same account supplies no end-time evidence.

The monitor matches Lighter fills by network, account, market and native trade ID. A compatible replay can upgrade an older transaction reference or client order reference to `order_id_source=venue_order_index`. Two sessions claiming that trade, or contradictory known values for the same fill, leave a persistent conflict. `conflicted_count` reports excluded identities per leg. Compatible replays can supply missing fields. Hyperliquid keeps the native order and trade ID pair so both orders of a self-match survive.

`observed_notional_usd_exact` and `observed_fees_usd_exact` sum the eligible decimal amounts before rounding and return decimal strings. The corresponding numeric fields remain available for existing callers. Lighter's rate-derived fee is labeled as an estimate and does not enter the reported USD fee subtotal. An upgraded database rechecks retained JSONL incrementally using independent byte checkpoints. While historical source bytes are unavailable or still being verified, `history_recheck_pending` is true and the USD subtotals are unknown.

API: `/api/status`, `/api/summary?session=`, `/api/alerts`, `/api/orders?status=open|all&limit=&session=`, `/api/fills?limit=&before=&session=`, `/api/hedge_fills?limit=&before=&session=`, `/api/pnl?bucket=1m|5m|15m|1h|1d&since=&session=`, `/api/sessions?limit=`, `/api/logs?unit=aleph-tx-live|aleph-tx-arcus-xyz|aleph-tx-arcus-core-mu|aleph-tx-xyz-lighter|aleph-tx-feeder|aleph-tx-monitor`.

Lighter trade PnL covers Lighter fills, fees and rebates. Each Lighter fee
is the rate its trade declares for the account's role times price and size,
so the console labels it an estimate, not the amount charged. Every fill
records a `fee_source`: `rate_derived`, `explicit_zero`, `missing`
(Lighter omits zero fields, so an absent rate is not a known zero),
`invalid` or `role_unknown`. Fills from older feeders, and rows ingested
before this field existed, are `null`. Any fill without a declared rate
makes the session's Lighter fee total unknown; fee numbers are unchanged.
When the inventory
hedge is enabled, each reconciled Hyperliquid IOC is exported as a
`hedge_fill` record after it is journaled, and tracked as a separate leg with
its own average cost and an estimated taker fee. Its price is the venue's
average fill price, or the journaled IOC limit when that is unavailable. The
console's combined PnL marks both legs to the same reference mid; funding
payments are not included. Lighter account equity is shown separately. A successful
strategy shutdown drains the telemetry queue and persists the final marker
before returning. Ingest preserves checkpoints when session files are copied
or restored to new inodes, and deduplicates each record before updating totals.

## Alerts

The monitor evaluates alert rules every 15 seconds: feeder down, live unit failed (`aleph-tx-live`, `aleph-tx-arcus-xyz`, `aleph-tx-arcus-core-mu` or `aleph-tx-xyz-lighter`), stale or missing quotes while `aleph-tx-live` is active, stale telemetry, private-stream gaps, dropped telemetry records, daily drawdown approaching the loss breaker, cross-venue imbalance while hedged, persistent cross-venue account poller degradation (`cross_venue_monitor_degraded`, raised after three consecutive errors on a venue and blocking naked-exposure checks), low remaining Lighter volume quota (`volume_quota_low`), flywheel archive upload failures/Drive rate-limit backoff (`flywheel_upload_failed`), and host free disk space (`disk_space_low`, warning `< 25 GiB`, critical `< 3 GiB`). Daily drawdown uses the strategy's
persisted UTC-day equity baseline and configured `max_daily_loss_pct` from
telemetry. It warns at 60% and turns critical at 90% of that limit. Snapshots
without a baseline for the current UTC day cannot drive this alert. Active alerts appear
as banners in the console and at `/api/alerts`. To also receive a JSON
`{"text": ...}` POST when an alert is raised, changes severity, or resolves, set
`ALEPH_MONITOR_ALERT_WEBHOOK` in `/etc/aleph-tx/monitor.env` and restart the
monitor. Alerts never act on trading.

Tokyo public capture storage warns below 41 GiB when the probe reads the
configured capture volume. The critical threshold remains 3 GiB. The monitor
raises a per-archive warning after 15 minutes without progress during sealing,
upload, or whole-file readback. The status endpoint reports the last observed
progress and any unreadable receipt scope. An unreadable receipt keeps an
existing alert open until the monitor can observe progress again.

## Emergency stop

The console's stop button sends `systemctl stop --no-block` for the five live units `aleph-tx-live.service`, `aleph-tx-arcus-xyz.service`, `aleph-tx-pair-basis.service`, `aleph-tx-arcus-core-mu.service` and `aleph-tx-xyz-lighter.service`; each strategy cancels open orders and reconciles positions on `SIGTERM` / `SIGINT`. A polkit rule allows user `aleph-tx` to stop those five units and nothing else; there is no start control. `install.sh` generates the control token once in `/etc/aleph-tx/monitor.env` (mode 0600). Read it with `sudo grep CONTROL_TOKEN /etc/aleph-tx/monitor.env`; the browser keeps it only for the tab session. Remove the line and restart the monitor to disable the button.

## Add read-only positions and onboard credentials

Audit your unified local `.env` (no secrets printed) and split least-privilege files + public-only `monitor.env` (maps `HYPERLIQUID_VAULT_ADDRESS` to `ALEPH_MONITOR_HL_XYZ_ADDRESS` when set while preserving `CONTROL_TOKEN`, webhook settings, and existing overrides):

```sh
python3 scripts/onboard_exchange_env.py audit --env .env.all_exchanges
sudo python3 scripts/onboard_exchange_env.py split --env .env.all_exchanges --out-dir /etc/aleph-tx --owner root --group aleph-tx-trader --trading-mode 0640
sudo systemctl restart aleph-tx-monitor.service

# Read-only public readiness & fee-tier check across configured venues:
python3 scripts/verify_venue_readiness.py --monitor-env /etc/aleph-tx/monitor.env --live
```

Or synchronize only public identifiers directly via `deploy/oasis/sync_monitor_env.py`:

```sh
python3 /opt/aleph-tx/current/sync_monitor_env.py \
  --source /etc/aleph-tx/.env.all_exchanges \
  --output /etc/aleph-tx/monitor.env
sudo systemctl restart aleph-tx-monitor.service
```

Supported public variables in `/etc/aleph-tx/monitor.env` (no API/signing keys; preserves existing `ALEPH_MONITOR_CONTROL_TOKEN` and webhook settings):

```dotenv
ALEPH_MONITOR_LIGHTER_INDEX=<numeric Lighter Core account index>
ALEPH_MONITOR_LIGHTER_RH_INDEX=<numeric Lighter Robinhood account index>
ALEPH_MONITOR_HL_ADDRESS=<Hyperliquid 0x address (also used for TradeXYZ & Entropy unless overridden)>
ALEPH_MONITOR_HL_XYZ_ADDRESS=<optional separate xyz 0x address>
ALEPH_MONITOR_HL_IO_ADDRESS=<optional separate io 0x address>
ALEPH_MONITOR_ARCUS_ADDRESS=<Arcus 0x address>
ALEPH_MONITOR_ARCUS_INDEX=<Arcus index 0..9, default 0>
ALEPH_MONITOR_BULK_PUBKEY=<BULK Solana Base58 pubkey>
```

The monitor polls these public read-only endpoints (`Lighter`, `LighterRH`, `Hyperliquid`, `TradeXYZ`, `Entropy`, `Arcus`, `BULK`) about every 20 seconds without private keys, leaving trading latency and rate limits untouched. Apply changes with `sudo systemctl restart aleph-tx-monitor.service`.

## Pair basis and Arcus × XYZ upgrades

The first release with shared account locks requires a coordinated upgrade.
Replacing just the binaries can leave the services without their shared
directory or without access to it. Obtain separate approval for deployment
and for any live action. Follow the [pair recovery runbook](../../docs/LIVE_TRADING.md#pair-basis-portfolio-recovery)
before switching versions.

1. Confirm that both routes and any manual writers are stopped. Check every
   old journal with the original version. Block the switch if any slot is
   dirty, any order remains unresolved, or the original state is unavailable.
2. Use the release installer. It installs `aleph-tx-telemetry.conf` and runs
   `systemd-tmpfiles --create /etc/tmpfiles.d/aleph-tx-telemetry.conf` before
   activation. Verify that `/var/lib/aleph-tx/locks` is a real directory
   owned by `aleph-tx-trader` with mode `0700`. Check that the service user
   can traverse `/var/lib/aleph-tx` even when preflight runs as root.
   Keep the route state and journal directories separate. Never remove a
   held lock.
3. Install the matching `aleph-tx-pair-basis.service` and
   `aleph-tx-arcus-xyz.service` units together. Both must grant
   `ReadWritePaths=/var/lib/aleph-tx/locks` alongside telemetry. Check that
   drop-ins preserve this grant. The installer runs `preflight_node.py --check`
   after installing the units and before reloading systemd. Keep this check
   enabled. Repeat it after enabling a previously dormant configuration,
   before starting a live unit. A passing check does not authorize a start.

Linux always uses the fixed shared lock path. Non-Linux development requires
an explicit `ALEPH_ACCOUNT_LOCK_DIR` pointing to one existing absolute,
canonical private directory shared by all local writers. The account lock
does not coordinate different hosts.

## Operations

- `systemctl status aleph-tx-feeder aleph-tx-monitor aleph-tx-live aleph-tx-arcus-xyz aleph-tx-arcus-core-mu aleph-tx-xyz-lighter`
- For console development, keep the tunnel open and run `make dashboard-dev`; Vite proxies `/api` to `127.0.0.1:8765` (override with `ALEPH_API`).
- `sudo journalctl -u aleph-tx-feeder -u aleph-tx-monitor -n 80 --no-pager`
- `/opt/aleph-tx/current/release.json` records the source bundle hash and base commit; the bundle can include uncommitted workspace changes.
- For deployment, run `deploy/oasis/bootstrap.sh` as the SSH user if the host needs tools. Run `make dashboard-build` locally (Node 22.12+ or 24+) so the snapshot contains `dashboard/dist`. Build the credential-free source snapshot on Linux x86-64 with `RUSTUP_TOOLCHAIN=1.100.0 make build-release-portable` (which sets `ALEPH_PORTABLE_RELEASE=1` and checks Linux `DT_RPATH`/`DT_RUNPATH` with `readelf` when available), then run `deploy/oasis/install.sh RELEASE SHA256 COMMIT` from the snapshot (`ALEPH_VERIFY_PORTABLE_RPATH` defaults to `1` and `/etc/aleph-tx/prereg` is provisioned with mode `0755`). Use a release ID of the form `YYYYMMDD-<12 lowercase hexadecimal characters>`.
- Before adopting a previous release without a health marker, the installer checks the running feeder and monitor, the status response’s release ID, the manifest, and the installed managed unit files. It publishes the legacy unit archive before marking that release verified.
- Repeating an install with the same release ID, source hash, and commit verifies the active release or resumes its prepared activation. Inactive failed attempts stay under `failed-releases/`. Run `deploy/oasis/rollback.sh --dry-run` to inspect the verified target. After an interrupted rollback, `deploy/oasis/rollback.sh` retries the recorded target. An explicit verified release ID selects a different recovery target.
- Under the release lock, the installer checks the fallback against the units that would survive a rollback. Standalone rollback, including `--dry-run`, repeats this check before writing recovery markers, changing units or switching `current`. Keep `preflight_node.py` beside `rollback.sh` and `release-state.sh`. Required binaries must be executable. Archived templates use host drop-ins. Retained host services and capture scripts must resolve in the target, including templates retained by a legacy release without a verified unit manifest. Masked and dormant units keep their existing treatment. Same-version checks cover installed consumers. On failure, preserve the pointer and any pending marker and resolve the missing dependency before retrying.
- CPU affinity layout on 4+ vCPU hosts: `Feeder=0` (`aleph-tx-feeder.service`), `Live=1` (`aleph-tx-live.service`, Track 01/03), `ArcusXYZ=2` (`aleph-tx-arcus-xyz.service`, Track 02 — decoupled from Core 1), `Track03=3`. On a 2-vCPU VM, override `aleph-tx-arcus-xyz.service` via a systemd drop-in (`sudo systemctl edit aleph-tx-arcus-xyz.service` setting `CPUAffinity=1`).
- Before switching `current`, the installer runs `--help` for the staged rolling collector and `flywheel_sync.py ship-public` to check that their Python imports resolve within the release and standard library. Right after switching `current` and installing systemd units, `install.sh` runs the cross-process node auditor `preflight_node.py --check` by default (bypassable only explicitly with `ALEPH_RUN_PREFLIGHT_CHECK=0`), which verifies Lighter API key-slot uniqueness, cross-runner same-account STP overlap, `feeder.toml` alignment, state and ledger writability and systemd drop-in consistency, and auto-rolls back on failure.
- Keep live configuration separate from the monitor. The live units (`aleph-tx-live.service` with `/etc/aleph-tx/live.{toml,env}` and `aleph-tx-arcus-xyz.service` with `/etc/aleph-tx/arcus_xyz_basis.{toml,env}`) are manual and require files readable by `aleph-tx-trader`; use group-readable, non-world-readable credential files (`chmod 640`, owner `root:aleph-tx-trader`). Review the live trading profile and account before starting either unit. Starting either unit can place and cancel real orders.
