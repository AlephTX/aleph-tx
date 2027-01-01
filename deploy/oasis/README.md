# AlephTX on Oasis (`oasis-tokyo`)

The [installer](install.sh) enables and restarts only the public feeder and
loopback monitor on `oasis-tokyo` (`asia-northeast1-b`). Trading units require
manual starts. The [feeder configuration](feeder.toml) maps Lighter Core,
Lighter Robinhood, Arcus, Hyperliquid Core, Entropy, TradeXYZ and Binance
USD-M into the 12 exchange slots of `aleph-matrix`.

The separate `aleph-perp-capture-{crypto,rwa,bulk}.service` units record
10h15m windows under `/var/lib/aleph-tx-captures/{crypto,rwa,bulk}`.
The [rolling runner](../../scripts/perp_rolling_runner.py) and
[flywheel timer](aleph-tx-flywheel.timer) seal completed windows.
With `ALEPH_PUBLIC_BRONZE_REMOTE` in `/etc/aleph-tx/flywheel.env`, the
[archive service](aleph-tx-flywheel.service) uploads at idle priority
(`--bwlimit 3M`) and can evict older SHA-256-verified windows below 16 GiB free.

Each remote metadata lookup has a 600-second limit. Each upload and hash
check gets the larger of 600 seconds and the object size divided by 100,000
bytes per second. The direct Drive handoff also stops after 600 seconds
without an increasing byte count. Repeated stats do not extend that limit.
Timeouts leave the local archive pending for a later attempt. A reported
rate limit still triggers the existing Drive backoff.

## Trading console

Run [`bash deploy/oasis/dashboard.sh`](dashboard.sh) and open
[the dashboard](http://127.0.0.1:8765/). The Google Cloud CLI uses IAP and
SSH to forward the VM's loopback port to local loopback. Override
`OASIS_HOST`, `OASIS_ZONE`, `OASIS_SSH_TARGET` or `OASIS_GCP_PROJECT` as
needed. Ctrl+C closes the tunnel.

The [console](../../dashboard/src/App.tsx) stores the workspace in `?tab=`.
Use the session matrix to pin a run (`?session=<id>`). Pinning scopes
telemetry only. Service state, markets, account polls, alerts and emergency
stop always refer to the current host.

| Workspace | What to inspect |
| --- | --- |
| `overview` | UTC daily loss guard, post-fill markouts, cost per `$1M` turnover, PnL and equity attribution |
| `execution` | Orders, depth and fill evidence available for the selected route |
| `sessions` | Session history, unit costs and comparisons |
| `infra` | Market data, account polls, host health, archive progress and service logs |
| `research` | Synthetic examples, locally parsed research JSON, breaker checks and development data coverage |

### Read-only endpoints

The [monitor](monitor.py) serves these GET routes on the loopback port.
[Dashboard queries](../../dashboard/src/queries.ts) refresh status, summary
and the latest execution data every three seconds while in use. Books use server-sent
events where available and fall back to status snapshots on stream errors.
Quotes older than 15 seconds are stale. Timestamps and cursors must be
nonnegative integers within SQLite's signed 64-bit range.

| Path | Scope and parameters |
| --- | --- |
| `/api/status` | Service states, `live_units`, quotes, depth, account polls, host and archive health, `ingest_health`, active alerts and `control_enabled` |
| `/api/alerts` | Active alerts, webhook configuration flag and heartbeat status |
| `/api/stream/book` | `book` events on shared-memory changes, sampled every 200 ms by default. Optional `compress=deflate` |
| `/api/sessions` | Newest first, optional `limit` up to 500 |
| `/api/summary` | Optional `session`. Without it, the latest session and snapshot appear alongside windows across sessions |
| `/api/orders` | `session` defaults to the latest. `status=open` includes partial orders. `status=all` accepts `limit` |
| `/api/fills`, `/api/hedge_fills` | Optional `session`, `limit` and exclusive `before` in milliseconds |
| `/api/basis_fills` | Sequential basis `session` required. Use `limit` and the last row's `offset` as the next exclusive `before_offset`, including when timestamps tie |
| `/api/pnl` | Optional `session`, `since` in milliseconds and `bucket` of `1m`, `5m` (default), `15m`, `1h` or `1d`. Without a session, PnL spans sessions and equity follows the latest |
| `/api/logs` | `unit` is a key from `status.services`, including `aleph-tx-pair-basis`. Optional `lines` up to 1000. HTTP 503 indicates a failed journal query |
| `/api/research/coverage` | Validated development coverage from `ALEPH_DEV_COVERAGE_PATH`. Absent or rejected input returns `available=false` |
| `/metrics` | Prometheus text exposition |

## Telemetry, retention and history

When `ALEPH_TELEMETRY_DIR` is set, the [telemetry sink](../../src/telemetry_sink.rs)
writes one JSONL file per session through a bounded channel and counts dropped
records. The [store](telemetry_store.py) ingests complete lines into SQLite
and prunes expired sessions hourly (`ALEPH_MONITOR_RETENTION_DAYS`, default 14).
In `ingest_health`, `unreadable_files` counts current problems. The store
accumulates `unreadable_errors`, `corrupt_lines` and `truncated_files`.
Sessions held for queue-history review stay outside console queries and
retention pruning. They cannot establish a predecessor’s end time.

JSONL pruning requires directory write permission and checks inode identity,
committed offsets and historical recheck progress. The following example uses
the installed paths and thresholds of seven days and 200 MB.

```sh
python3 /opt/aleph-tx/current/telemetry_store.py prune \
  --dir /var/lib/aleph-tx-telemetry --max-age-days 7 --max-mb 200 \
  --db /var/lib/aleph-tx-monitor/telemetry.sqlite3 --retention-days 14
```

### Execution data by route

The execution page follows `session.execution_source`. An unavailable
ledger leaves turnover and trading PnL unknown, including in aggregate
windows that overlap the session.

| Session exchange | Source | Available evidence |
| --- | --- | --- |
| `lighter`, `lighter_robinhood` | `orders` | Primary orders and fills, plus recorded hedge trades where configured |
| `lighter_shadow`, `lighter_robinhood_shadow` | `shadow` | Simulated quoting and order counters only |
| `arcus_xyz_basis`, `arcus_xyz_portfolio` | `hedge_fills` | Hedge trades and estimated strategy equity, with no primary trade ledger |
| `arcus_lighter_basis`, `entropy_lighter_basis`, `trade_xyz_lighter_basis` | `basis_fills` | Observed trades with independent coverage per leg |
| `pair_basis`, `pair_basis_portfolio` | `snapshots` | Strategy counters only. The portfolio also reports quote consumption |

The session list includes shadow and Testnet runs. Unpinned summaries, trade
lists and charts exclude shadow runs and prefer Mainnet. A Testnet-only store
defaults to Testnet. Older headers without a network retain Mainnet semantics.
The monitor excludes both shadow and Testnet from service alerts and
unlabelled session gauges. Use the session selector to inspect a specific run.

The [Queue writer](../../src/runtime/runners/lighter_queue/live.rs) has a
separate event format. [Arcus turnover](../../src/runtime/runners/arcus_rh/live.rs)
and [research shadow tracks](../../src/runtime/runners/shadow/) use their own
reports. None supplies a standard console session. A basis session header
alone cannot prove that a canary sent orders.

For `pair_basis`, `pair_basis_portfolio` and `arcus_xyz_portfolio`, read
`session.basis_activity` when present. In a single pair, `abs_net_imbalance`
is the absolute net quantity across both legs. Portfolios sum the absolute
residuals per slot in native units. This value cannot price exposure across
symbols. Both [single-pair](../../src/runtime/pair_basis_runner.rs) and
[portfolio](../../src/runtime/pair_basis_portfolio_telemetry.rs) Pair Basis
report open USD notional, entry and exit signals, executions, orphan unwinds
and estimated fees. Only the portfolio reports open slots. The
[Arcus × XYZ writer](../../src/runtime/runners/arcus_xyz/portfolio_state.rs)
reports the primary position and book mark only for a single open slot.
For Arcus × XYZ portfolios, only `snapshot_scope=portfolio` establishes a
portfolio-wide residual. Legacy runs can mix signed single-slot readings
and aggregate snapshots. Their residuals remain unknown. Hedge fills lack
the symbol needed for per-instrument cost, so `realized_delta` stays null.
For a single Arcus × XYZ pair, the signed net and primary inventory in the
same snapshot determine the hedge inventory. Conflicting trade records
leave its cost and PnL unknown.

### Sequential basis fills

The monitor matches managed sequential sessions by systemd unit and route.
Interactive runs appear in history. A `stopped` marker ends telemetry.
Check the execution journal for evidence of verified cleanup.
Without a marker, window coverage and SQLite retention treat the end time
as unknown until the same managed route starts a successor in the same
unit after the last observation.

Snapshots record reconciled positions and primary equity at observation
time. A paired equity measurement requires fresh Lighter equity in that
refresh. The monitor can retain an earlier pair for up to 120 seconds,
with its original `paired_equity_ts_ms`.

Arcus×Lighter supplies session-owned Arcus fills (`arcus_order_fills`).
Entropy×Lighter and TradeXYZ×Lighter use Hyperliquid private WebSocket
events (`hl_user_fills`). All three use `lighter_ws_fills` for hedge fills.
The monitor checks session, venue, leg, account, market and source.
Pagination preserves separate partial fills and excludes duplicates.

On shutdown, `coverage.hedge.lighter_fill_gaps` reports pending, expired
and conflicting orders plus queue overflow attempts. The field is absent
while the session is running and null if no valid stop counters survived.
These counts do not change the number of observed trades.

- Lighter identity uses network, account, market and native trade ID.
  Compatible replays can supply missing fields or upgrade an order reference
  to `order_id_source=venue_order_index`. Conflicting values or competing
  session claims exclude the identity. `conflicted_count` counts exclusions
  per leg. Hyperliquid retains both order and trade IDs to preserve self-matches.
- Prices, sizes, notionals and fees use decimal strings. `observed_count`
  counts available rows. `usd_count` and `usd_fee_count` count explicit USD
  amounts eligible for `observed_notional_usd_exact` and
  `observed_fees_usd_exact`. These strings preserve sums before rounding.
  Numeric fields remain for compatibility. Native tokens keep their currency.
  Negative fees are rebates, missing fees stay unknown and Lighter's
  rate-derived estimates stay outside reported fees.
- After an upgrade, the store rechecks retained JSONL using separate byte
  checkpoints. While source bytes are missing or verification is pending,
  `history_recheck_pending` is true and USD subtotals remain unknown.

### Lighter inventory

Lighter PnL uses average cost. Each fee estimate multiplies the role's
declared rate by price and size. `fee_source` can be `rate_derived`,
`explicit_zero`, `missing`, `invalid`, `role_unknown` or `null` for legacy
rows. An absent rate leaves the fee unknown.

The runner journals each reconciled Hyperliquid hedge IOC before emitting
a `hedge_fill` with its own cost basis and estimated taker fee. If the venue
omits average price, the record uses the IOC limit. Combined PnL marks
both legs to the same reference mid and excludes funding. The equity and
daily loss guard belong to the Lighter account, so equity attribution
uses only primary PnL. The snapshot reports successful order submissions
and failed batches separately from private-stream rejection events.
If the tracker reports more fills than the recorded ledger, the monitor
reports `inventory_fill_gap` and withholds affected PnL and cost estimates.
A successful shutdown drains queued telemetry and persists
the final marker. The store preserves checkpoints across inode changes
and deduplicates records before updating totals.

## Alerts

The monitor checks the feeder, all five live units and their telemetry
every 15 seconds. [Quote alerts](quote_consumption.py) cover required
markets for active `aleph-tx-live` and the markets consumed by the active
Pair Basis portfolio, including otherwise optional slots. Missing evidence
of the current portfolio's subscriptions keeps prior quote warnings open.

The [rules](alerts.py) also cover stale snapshots, private-stream gaps,
dropped or unreadable telemetry, low Lighter quota, hedge imbalance and
archive failures. Alerts never act on trading.

- Incomplete account polls leave cross-venue exposure unconfirmed. Three
  consecutive errors on one venue raise `cross_venue_monitor_degraded`.
- Drawdown requires the strategy's persisted equity baseline for the current
  UTC day. It warns at 60% of the configured daily loss limit and turns
  critical at 90%.
- Disk warnings start below 41 GiB free on the capture volume and 25 GiB
  elsewhere. The critical threshold is 3 GiB. Archives stalled for 15 minutes
  during sealing, upload or readback trigger a warning. Unreadable receipts
  keep existing warnings open.

The console displays active alerts. Missing readings retain an existing
imbalance warning within the same session, and retain a drawdown warning
within the same session and UTC day. A valid normal observation clears it. In `/etc/aleph-tx/monitor.env`,
`ALEPH_MONITOR_ALERT_WEBHOOK` enables JSON `{"text": ...}` notifications
for alert changes. The optional external heartbeat uses
`ALEPH_MONITOR_HEARTBEAT_URL` and `ALEPH_MONITOR_HEARTBEAT_INTERVAL_SEC`
(default 60, minimum 15). The webhook flag indicates configuration only.
Check the heartbeat state and last successful ping separately.

## Emergency stop

The [polkit rule](50-aleph-tx-monitor.rules) permits the monitor user to
stop only the five units in `/api/status` → `live_units`. This includes the
three shipped trading units and the operator-provisioned
`aleph-tx-arcus-core-mu` and `aleph-tx-xyz-lighter`. The console has no
start control.

With explicit authorization, review the full target list in the dialog,
enter the control token and type `STOP`. The server rejects a changed unit
list with HTTP 409. HTTP 202 confirms acceptance of the asynchronous stop
request. Verify service state, logs, orders, positions and journal evidence
using the [recovery procedure](../../docs/LIVE_TRADING.md#execution-and-recovery).

The installer generates a token if the `ALEPH_MONITOR_CONTROL_TOKEN=` line
is absent from the root-only `/etc/aleph-tx/monitor.env` (0600). Keep the
value out of logs and command output. An empty assignment disables control
on the next authorized monitor restart. Verify the assignment after syncing
configuration and check `control_enabled` after upgrades.

## Add read-only positions and onboard credentials

With authorization for configuration changes and a monitor restart, audit
and split the local environment by role. The monitor receives public account
identifiers only. `HYPERLIQUID_VAULT_ADDRESS` takes precedence over an
existing `ALEPH_MONITOR_HL_XYZ_ADDRESS`. The [sync tool](sync_monitor_env.py)
retains the control token (including an explicit empty assignment),
`ALEPH_DEV_COVERAGE_PATH`, `ALEPH_E4_SOCKET`, and `ALEPH_E4_BOUNDARY_SOCKET`
only from the existing destination. Its `--dry-run`
preview masks those values, the webhook and the heartbeat URL.

```sh
python3 scripts/onboard_exchange_env.py audit --env .env.all_exchanges
sudo python3 scripts/onboard_exchange_env.py split --env .env.all_exchanges --out-dir /etc/aleph-tx --owner root --group aleph-tx-trader --trading-mode 0640
sudo systemctl restart aleph-tx-monitor.service

# Read-only public readiness & fee-tier check across configured venues:
python3 scripts/verify_venue_readiness.py --monitor-env /etc/aleph-tx/monitor.env --live
```

To update only public identifiers, use the installed sync tool.

```sh
python3 /opt/aleph-tx/current/sync_monitor_env.py \
  --source /etc/aleph-tx/.env.all_exchanges \
  --output /etc/aleph-tx/monitor.env
sudo systemctl restart aleph-tx-monitor.service
```

Keep trading API and signing keys out of `/etc/aleph-tx/monitor.env`.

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

The monitor staggers configured public account polls and waits 20 seconds
between successful requests. Errors trigger backoff. Hyperliquid, TradeXYZ
and Entropy share a rate-limit cooldown. A failed poll leaves positions
unknown. Arcus and BULK positions can have `null` unrealized PnL when the
venue omits it.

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

- `systemctl status aleph-tx-feeder aleph-tx-monitor aleph-tx-live aleph-tx-arcus-xyz aleph-tx-pair-basis aleph-tx-arcus-core-mu aleph-tx-xyz-lighter`
- For console development, use `make dashboard-install` once, keep the tunnel open and run `make dashboard-dev`. Vite proxies `/api` to `127.0.0.1:8765` (override with `ALEPH_API`).
- `sudo journalctl -u aleph-tx-feeder -u aleph-tx-monitor -n 80 --no-pager`
- `/opt/aleph-tx/current/release.json` records the source bundle hash and base commit; the bundle can include uncommitted workspace changes.
- If the host needs tools, run [bootstrap.sh](bootstrap.sh) as the SSH user.
  It refreshes the apt index and installs missing packages with
  `--no-remove --no-upgrade`. Schedule OS upgrades separately because they
  can restart services. Check dependency changes before using it on a live host.
- For deployment, run `make dashboard-build` locally (Node 22.12+ on the 22.x line used by CI) so the snapshot contains `dashboard/dist`. Build the credential-free source snapshot on Linux x86-64 with `RUSTUP_TOOLCHAIN=1.100.0 make build-release-portable` (which sets `ALEPH_PORTABLE_RELEASE=1` and checks Linux `DT_RPATH`/`DT_RUNPATH` with `readelf` when available), then run `deploy/oasis/install.sh RELEASE SHA256 COMMIT` from the snapshot (`ALEPH_VERIFY_PORTABLE_RPATH` defaults to `1` and `/etc/aleph-tx/prereg` is provisioned with mode `0755`). Use a release ID of the form `YYYYMMDD-<12 lowercase hexadecimal characters>`.
- Before adopting a previous release without a health marker, the installer checks the running feeder and monitor, the status response’s release ID, the manifest, and the installed managed unit files. It publishes the legacy unit archive before marking that release verified.
- Repeating an install with the same release ID, source hash, and commit verifies the active release or resumes its prepared activation. Inactive failed attempts stay under `failed-releases/`. Run `deploy/oasis/rollback.sh --dry-run` to inspect the verified target. After an interrupted rollback, `deploy/oasis/rollback.sh` retries the recorded target. An explicit verified release ID selects a different recovery target.
- Under the release lock, the installer checks the fallback against the units that would survive a rollback. Standalone rollback, including `--dry-run`, repeats this check before writing recovery markers, changing units or switching `current`. Keep `preflight_node.py` beside `rollback.sh` and `release-state.sh`. Required binaries must be executable. Archived templates use host drop-ins. Retained host services and capture scripts must resolve in the target, including templates retained by a legacy release without a verified unit manifest. Masked and dormant units keep their existing treatment. Same-version checks cover installed consumers. On failure, preserve the pointer and any pending marker and resolve the missing dependency before retrying.
- The feeder template pins CPU 0 and Lighter pins CPU 1. Arcus × XYZ and Pair Basis both default to CPU 2. On a two-vCPU host, review the affinity drop-ins for both basis units before use.
- Before switching `current`, the installer runs `--help` for the staged rolling collector and `flywheel_sync.py ship-public` to check that their Python imports resolve within the release and standard library. Right after switching `current` and installing systemd units, `install.sh` runs the cross-process node auditor `preflight_node.py --check` by default (bypassable only explicitly with `ALEPH_RUN_PREFLIGHT_CHECK=0`), which verifies Lighter API key-slot uniqueness, cross-runner same-account STP overlap, `feeder.toml` alignment, state and ledger writability and systemd drop-in consistency, and auto-rolls back on failure.
- Keep live configuration separate from the monitor. The [Lighter](aleph-tx-live.service), [Arcus × XYZ](aleph-tx-arcus-xyz.service) and [Pair Basis](aleph-tx-pair-basis.service) units declare their configuration and credential paths. Restrict credentials to `root:aleph-tx-trader` with mode `0640`. Review the profile and account before an authorized start. All three can place and cancel real orders.
