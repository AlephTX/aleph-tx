# Supervised Lighter trading

The supervisor runs inventory-aware market making on one Lighter BTC or
ETH perpetual. With hedging enabled it uses the matching native
Hyperliquid perpetual to reduce confirmed net base exposure. The signer
and supervised session require Linux x86-64.

This runbook covers `lighter_inventory_mm`. The other supervised runners have
their own procedures: [Arcus × `xyz:` basis](ARCUS_XYZ_BASIS_RUNBOOK.md),
[Entropy and TradeXYZ × Lighter basis](ENTROPY_LIGHTER_BASIS_RUNBOOK.md) and
[Arcus turnover canary readiness](ARCUS_TURNOVER_LIVE_CANARY_READINESS_2026_11_27.md).
`arcus_lighter_basis` has no dedicated runbook yet; it uses the same
`--check` / `--shadow` / `--canary-preflight` / `--canary` / `--flatten-once`
sequence and the gates in [configuration](CONFIGURATION.md#runner-specific-profiles).
Behavior shared by all of them is listed under
[shared execution behavior](#shared-execution-behavior-across-runners).

## Configure and validate

Set `strategy_mode` before the TOML tables.

| Profile mode | Required configuration |
| --- | --- |
| `quant` | Lighter strategy and market data. Omit `[inventory_hedge]`. |
| `inventory_hedge` | Lighter post-only quotes, matching native Hyperliquid feed and `[inventory_hedge]` limits. |

With no explicit mode, the presence of `[inventory_hedge]` selects the
hedged session. `MODE=check` resolves the mode and validates market IDs,
precision, network URLs and configuration constraints without loading
credentials or starting the feeder. [Example profile](../config.example.toml).

```sh
make trade MODE=check CONFIG=config.example.toml
```

To verify multiple isolated scenario profiles together (ensuring owner-wide
common-control self-trade prevention so no two operator-controlled profiles
trade the same `(domain, market_id / symbol)` even across separate subaccounts
or L1 wallets, since Lighter native STP is single-account only and Lighter
Terms/Points forbid common-control wash trading), pass multiple files to
`--check`:

```sh
cargo run --bin lighter_inventory_mm -- --check \
  profiles/scenario1_quant_eth.example.toml \
  profiles/scenario2_hedge_btc.example.toml \
  profiles/scenario3_turnover_separate_l1.example.toml
```

1. Copy the example to a local profile. Set the Lighter market ID, symbol
   mapping, tick and lot from venue metadata. The shared-memory symbol ID
   and venue market ID are separate values.
2. Configure a dedicated Lighter account in a local environment file. The
   launcher reads `LIGHTER_PRIVATE_KEY` (40-byte hex),
   `LIGHTER_ACCOUNT_INDEX` and `LIGHTER_API_KEY_INDEX`. It also recognizes
   the existing `API_KEY_PRIVATE_KEY` name. Optional speed-bump isolation
   lanes may be configured on the same account via paired
   `LIGHTER_CANCEL_PRIVATE_KEY` + `LIGHTER_CANCEL_API_KEY_INDEX` (pure cancel
   lane) and `LIGHTER_TAKER_PRIVATE_KEY` + `LIGHTER_TAKER_API_KEY_INDEX`
   (IOC/market taker lane); configured lane indices must be pairwise distinct,
   and extra lane keys are stripped from the child feeder environment. Startup
   requires a flat position and zero open orders on the selected Lighter market.
3. For `inventory_hedge`, review the base cap, residual tolerance, maximum
   IOC notional, available balance and slippage. Set
   `HYPERLIQUID_ACCOUNT_ADDRESS` to the funded account and
   `HYPERLIQUID_AGENT_PRIVATE_KEY` to its approved agent key. The native
   Hyperliquid account must be flat with no open orders at startup.

## Start and stop

| Launcher mode | Default profile | Default credential file | Effect |
| --- | --- | --- | --- |
| `MODE=check` | `config.toml` | None | Validate and print the resolved mode offline |
| `MODE=shadow` | `config.toml` | None | Run zero-credential read-only SHM shadow observer against `ShadowExchange` (no HTTP/WS/signing keys) |
| `MODE=testnet` | `config.testnet.toml` | `.env.testnet` | Run the supervised session against testnet |
| `MODE=live` | `config.toml` | `.env.lighter` | Run the supervised session against mainnet |

`MODE=shadow` never loads credentials, signing keys, or outbound HTTP/WebSocket clients: it reads local shared memory against `ShadowExchange` to observe decisions, `DefenseStateMachine` transitions, and `ALEPH_TELEMETRY_DIR` logs with zero order dispatch (`make trade MODE=shadow CONFIG=config.example.toml`).

Both network modes submit and cancel orders. Run them only with
authorization for the selected network and accounts. Override the
defaults with `CONFIG=/path/to/profile.toml` and `ENV_FILE=/path/to/.env`.
Set `ENV_FILE=-` to use the process environment. Use
`make trade MODE=live` after the mainnet profile and account are verified.

### Testnet

Set `[lighter].feeder_ws_url` to `wss://testnet.zklighter.elliot.ai/stream` and
`[hyperliquid].feeder_ws_url` to `wss://api.hyperliquid-testnet.xyz/ws`. Use the
matching IDs and precision in the Lighter feed map and
`[inventory_neutral_mm]`. Verify current venue metadata before use.

| Lighter market | Mainnet ID | Testnet ID | Testnet tick | Testnet step |
| --- | ---: | ---: | ---: | ---: |
| ETH perpetual | 0 | 4095 | 0.01 | 0.0001 |
| BTC perpetual | 1 | 4096 | 0.1 | 0.00001 |

Set `LIGHTER_BASE_URL=https://testnet.zklighter.elliot.ai` and
`LIGHTER_CHAIN_ID=300` with the dedicated, funded credentials in
`.env.testnet`. Configure the Hyperliquid testnet account and agent if
exercising both legs. The launcher checks the profile and Lighter endpoint
against the selected network. The testnet maker uses local Lighter fair
value. The hedge uses the Hyperliquid book for its own limits.

```sh
make trade MODE=check CONFIG=config.testnet.toml
make trade MODE=testnet
```

### Lighter Robinhood Chain (`466324`)

Set `[lighter].feeder_ws_url` to `wss://api.rh.lighter.xyz/stream`,
`LIGHTER_BASE_URL=https://api.rh.lighter.xyz`, and `LIGHTER_CHAIN_ID=466324`.
API key index `157` is reserved on Robinhood Chain and rejected at startup in
both Go and Rust. Because Robinhood Chain settles in USDG rather than USDC,
`[inventory_hedge]` against USDC Hyperliquid is rejected by `Profile::load`;
use `strategy_mode = "quant"`. Host account locks and UTC daily-loss state use
the `Robinhood` domain slug so they cannot collide with Lighter Core (`Mainnet`)
state on the same integer `account_index`.

### Shutdown and restart

The session runs in the foreground. Ctrl+C and SIGTERM stop new quotes.
The supervisor keeps the feeder alive while the strategy cancels Lighter
orders and verifies or closes the primary position. It then closes the
Hyperliquid hedge and verifies cleanup on both legs. Resting quotes also
have a ten-minute venue expiry.

`make lighter-up` launches the supervised `lighter_inventory_mm` profile.
Other strategies use their route binaries with explicit mode and configuration arguments.
The local Make launcher sends both strategy and feeder logs to the invoking
terminal. The supervisor manages its own shared-memory directory.
For a local Make launch, `make lighter-down` requires a strategy PID record
and checks the executable before sending a signal. A missing strategy
record or a shutdown timeout leaves the feeder running. The command confirms
process exit. Use the runner's shutdown journal and venue orders and
positions to verify account cleanup.

The foreground Make launcher locks the strategy record, records its PID and
process start time, then runs the strategy under that same PID. A second
launch fails while the first owns the record. `make status` verifies the
recorded executable and start time when available. For a legacy numeric PID
record, it compares the process start time with the file's last modification time.

The supervisor owns a private directory under `/dev/shm` and locks each
configured account on the host. Use each account and signing key exclusively
for the session across hosts. The legacy launch targets and paper replay use
separate entry points.

## Execution and recovery

- Both a single leg and worst-case net exposure, including all resting Lighter
  bids or asks that could fill, are capped by `max_unhedged_base` (and enforced
  directionally at the `LighterTrading` execution boundary before wire dispatch,
  blocking exposure expansion while still permitting position-reducing orders).
  The hedge waits for confirmed Lighter cancellations and reads actual venue
  positions before sending a bounded IOC. Position reductions use reduce-only
  orders.
- By default (`require_external_fair_value = true`, `local_staleness_ms = 1000`,
  `stale_bbo_cancel_ms = 2500`), missing or stale external reference feeds
  withdraw resting quotes rather than silently falling back to the local book,
  while absorbing up to `500 ms` of benign exchange-to-host NTP skew without
  mutating recorded source timestamps.
- Quote allowances are refreshed by a single background REST observation.
  The strategy uses an allowance only while its Lighter position, Hyperliquid
  account and book evidence remain fresh. It can withdraw known Lighter
  orders by order index while an observation is still in flight. A hedge
  still waits for Lighter cancellation confirmation and a fresh position read.
- `deadband_base` is a running tolerance. It should account for both venues'
  lot sizes and the hedge venue's order minimum. Shutdown requires both legs
  to be flat.
- The strategy adds the configured round-trip taker fees and slippage budget
  to its maker quote spread floor. It also checks each side against fair
  value and, when hedged, the opposing Hyperliquid price after taker fees and
  slippage. A resting quote outside those limits triggers a cancellation.
  Execution depends on liquidity, venue limits and the book at order arrival.
- `pids/aleph-trade.active.jsonl` records the live session and each
  Hyperliquid order intent before dispatch. A lost acknowledgment retains
  that reservation. Recovery checks the client order ID and reconciles a
  provable terminal fill against the account position. Some terminal statuses
  do not report a provable fill size and require operator reconciliation.
- A session with unverified cleanup retains the active journal and blocks
  restart. Use the journal's client order IDs and both venues' order and
  position views to reconcile outstanding orders and inventory. After
  confirming zero open orders and zero positions, archive the active journal
  and start a fresh session. Verified cleanup archives the journal, including
  after a feeder exit that returned an error.
- When the authenticated Lighter equity stream is quiet, the feeder
  refreshes balances through REST. Position freshness remains independent,
  and an older REST request cannot overwrite a newer WebSocket update.
- Cleanup rebases Lighter inventory. Only orders registered after that rebase
  can advance the new inventory from private fills. An unseen fill for an
  older or untracked order suspends new risk and is retained when event
  telemetry is enabled. REST recovery checks the exact order's terminal
  history and the account transaction watermark before resuming or
  completing cleanup.
- Ordinary cleanup cannot discard any active tracker reservation, even when
  REST lists no open orders and a newer position snapshot is flat. Pending
  creates/cancels and late fills first enter REST recovery, which requires
  terminal history for every known order and a covering account fill watermark.
  A missing terminal record keeps cleanup blocked. A new order, late fill or
  reconciliation epoch change during the final position check also prevents
  the rebase.
  Legacy helpers that bulk-clear reservations or acknowledge a gap without
  terminal evidence are available only inside unit tests.
- If the feeder fails during shutdown, recovery queries Lighter open
  orders and confirms known orders by client ID. It checks the account
  transaction watermark after fills before issuing or confirming a
  reduce-only IOC. The hedge is unwound after Lighter confirms flat.

### Pair basis portfolio recovery

This section covers single-pair and portfolio recovery. Keep the service stopped during
recovery. Deployment, cancellation, orders, recovery and restart each require
explicit authorization. The Lighter recovery procedure above does not apply.

**Upgrade from `295741b3`.** Use the
[coordinated Oasis upgrade procedure](../deploy/oasis/README.md#pair-basis-and-arcus--xyz-upgrades).
Never swap just the binary. Before switching, use the candidate's offline
`--portfolio-check ORIGINAL_CONFIG --state-dir ORIGINAL_DIR` against the
stopped, original portfolio. Require the original inventory count in both
`verified_legacy_slots` and `pair_count` (38 of 38 for the reviewed deployment).
An ordinary config-only check provides no journal evidence. Each original
file must end in a matching `CleanShutdown` with no unresolved intent.
Compare the original accounts, market names and configuration independently.
Legacy journals cannot attest to those bindings. Keep the original inventory
independently. The check rejects omitted legacy portfolio files that still
exist on disk, but cannot discover a slot removed from both inputs.

For a single-pair upgrade, the original pair ID, route and ordered venue
names must match, and the last legacy record must be `CleanShutdown`.
An emergency journal always requires a versioned session binding when it
contains a session. A legacy recovery marker cannot replace a clean stop.

If a legacy journal is dirty, stop the cutover before any candidate
cancellation. Keep the original version and its state available for separately
authorized recovery. Independently confirm order terminals, positions and
open orders. A flat balance or a legacy recovery marker alone cannot authorize
the switch. Escalate unprovable orders for investigation. Do not start a
trading session solely to manufacture a clean record.

**New HL markets.** For an `onlyIsolated` asset, check the effective trading
account or vault and DEX-specific coin before enabling entry. If needed, an
authorized operator must set isolated leverage manually to at most
`min(2, market maximum)` and verify it in the read-only route preflight.
The runner never sets leverage on connection or during recovery.

1. Verify that both `pair_basis` and `arcus_xyz` binaries participate in the
   same host account locks. The Oasis tmpfiles configuration creates
   `/var/lib/aleph-tx/locks` with mode `0700` for `aleph-tx-trader`. Both
   service units need write access there. Exclude writers on other hosts and
   older binaries separately. Never remove a held lock or substitute a private
   directory.
2. Match the original pair or portfolio, effective trading accounts, vault, markets
   and state directory. Supply exactly one explicit `--state-dir` for
   `--canary`, `--portfolio-canary`, `--flatten-once` and
   `--portfolio-flatten-once`. Live writes
   require the existing canonical Oasis root `/var/lib/aleph-tx-pair-basis`,
   even outside systemd. If the original records live elsewhere, stop and
   review the migration before upgrading. Never create a fresh root to bypass
   old records. Use the same directory for `--canary-preflight` or
   `--portfolio-preflight`. With this option both run the startup journal
   checks read-only, including epoch sidecars, legacy coverage and effective
   account bindings. Without a directory the report omits journal checks.
   Preflight does not reserve the route or its accounts. The pair runner verifies
   required HL leverage read-only. A change needs separate authorization.
3. Preserve all `*.journal.jsonl`, including `*.flatten.journal.jsonl`, and
   their epoch sidecars. A missing pair in the config does not release an old
   dirty journal. The versioned session venue label binds the portfolio,
   ordered markets and both account scopes even after every order has closed.
   Startup and one-shot recovery take the route lock and each distinct
   `<pair>.lock` in sorted order. All configured main and emergency sessions
   must match before any cancellation. If a vault environment file was
   omitted, restore the original inputs and repeat read-only preflight.
   Never replace the log or change the pair name to clear a mismatch.
   Older sessions without this binding cannot be auto-reconciled. Stop on
   a torn record, ambiguous identity or unknown account. Do not delete,
   rename, reset epochs, reuse an open recovery session or downgrade to a
   reader that ignores the emergency journal.
4. Authorized one-shot flatten can cancel scoped orders and submit reduce-only
   IOC orders. It journals new attempts separately. Verification rounds only
   read venue state. `FLAT_RECONCILIATION_REQUIRED` blocks restart. Even
   `VERIFIED_FLAT` requires a fresh route preflight and restart authorization.
   With `--reconcile-journal`, check independent terminal evidence for every
   unresolved order. After any failure, re-inspect all files. Appends across
   journals cannot commit atomically. Both positions must be exactly zero.
   Even a remainder below the minimum reduction step blocks restart and
   manual attestation. Preserve the evidence and escalate for a separately
   authorized resolution. Do not widen the strategy lot to hide a remainder.
5. An unwitnessed IOC requires separate operator acceptance of residual risk
   and an audit ticket. Inspect for late fills first. Only when already flat,
   add `--attest-unwitnessed-terminal CID` once per eligible ID and a single
   `--reason TICKET` to authorized reconciliation. Use a non-sensitive ticket
   ID of 1–64 ASCII letters, digits, dots, underscores or hyphens. This mode
   first checks scoped open orders and completes cancellation, verifies flat
   state, then waits an additional 60 seconds before both proof rounds. It
   sends no new IOC. It requires no exchange order ID, at least 60 seconds of recorded
   age, successful scoped cancellation, two fresh consecutive authoritative
   flat rounds with zero open orders, and an explicit negative lookup or
   BULK's unsupported lookup. A transport failure, an incomplete history
   window or an ambiguous result blocks attestation. Check the separate
   `operator_unwitnessed_ioc_v1` evidence and `manual_attestations` count.
   Halt on any contradictory evidence, including a late fill.

#### Interpreting a bounded portfolio stop

Before a planned upgrade confirm flat accounts, no open orders and no
unresolved intents. Never use a service restart to obtain those conditions.
An emergency stop can finish with matched inventory. The runner reserves
time and venue request weight before breaking a pair. When evidence,
valid quotes or capacity are missing, it can leave the matched portion
untouched and reduce only a proven excess. Treat every remaining position
as a failed flat verification, even if no order was sent.

During a portfolio stop, cancellation requests run serially within each
venue and concurrently across venues. The runner reserves half of the time
remaining in each sweep for account reads and subsequent work. It starts
a fresh verification round after cancellations. A timed-out request and
any requests skipped in its lane lack proof. Healthy slots may verify
independently. A partial success still fails the portfolio stop. The 30 s
write deadline and 40 s final deadline both run from the original stop.
These budgets describe application behavior and do not guarantee venue latency.

If a receipt is lost, retain the pending record until the exact terminal
and both authoritative positions agree. The last verification sweep cannot
prove a missing order terminal on its own. Preserve the release, state root
and evidence, inspect outstanding orders and actual exposure, and escalate
for separately authorized recovery. Never retry an unknown order blindly.

The application accounts for its own recent REST attempts. Other clients
sharing the IP consume the same venue quota. Check their traffic and
recovery headroom separately. A reconciliation checkpoint can shorten a
resting passive exit. Review cancellation, late fill and confirmation
timings separately. The 200 ms protection window starts at confirmation.

Both runners check the account deadline immediately before logging a
new entry or passive exit and again before sending. At the deadline,
reconcile first. A retry delay never extends permission to submit.
Complete protective hedges, cancellations and confirmed residual work.
After a sweep, a slot interrupted by the deadline retries once behind
unvisited peers in the same priority class. Confirmed residuals go first.

To reproduce the 38-slot admission matrix offline, run
`cargo test --offline --locked -p aleph-tx --lib shared_ip_pressure_matrix_counts_admissions_only`.
The matrix models 15 TradeXYZ/Entropy and 23 Arcus/TradeXYZ slots. It
counts attempts admitted under assumed request weights. It cannot establish
flatness or measure shared-IP traffic.

Use `python3 -B -S scripts/pair_basis_stop_capacity.py` with a redacted
`pair_basis_stop_capacity_v1` export on stdin. The synthetic fixture in
`scripts/test_pair_basis_stop_capacity.py` documents the fields. Supply
normal, lost receipt, rate limit, timeout and partial fill traces. Record
every attempt, including retries and other clients, from 60 seconds before
the stop through the final proof. Use monotonic offsets from the stop,
the actual IP weight, and the affected slot, leg and fault when applicable.
Keep the same redacted slot numbers across all five traces. For this
portfolio, 15 primary legs and all hedges use the HL bucket (including
TradeXYZ and Entropy). The other 23 primary legs use Arcus. Bind retries
to the original leg and verify the mapping against the source configuration.
The replay checks sliding windows including the boundary millisecond,
terminal sweep reserves, last order time, final verification time and
outstanding exposure. Each fault must appear in its own trace. A correct
refusal can still leave the 38-slot capacity claim unproven. Verify source
coverage and the measured load independently. `TRACES_CONSISTENT` covers
only the supplied traces and grants no operational permission.

#### Collecting evidence for a portfolio stop

The production REST meter keeps process-local rolling totals. A heartbeat
cannot reconstruct individual retries or other users of the same egress IP.
Use an isolated exercise for fault injection. Never create positions, drop
responses or provoke rate limits on a trading account to populate a trace.

Run the following offline test for all 38 slots, both legs and four fault
types per leg, plus a healthy control.

```sh
cargo test --offline --locked -p aleph-tx --lib stop_matrix_sweeps_every_leg -- --nocapture
```

The test measures simulated venue calls and local elapsed time. A refusal
after a 429 can protect the remaining pairs while leaving inventory open.
Keep the count of verified slots separate from the number of orders sent.

For a controlled same-host capture, use the memory-only `AttemptRecorder`
from `scripts/pair_basis_stop_capture.py` at the request boundary or
provide equivalent redacted streams. The helper requires explicit
instrumentation. Running the audit command alone captures no traffic.

1. Inventory all processes sharing the egress first. Assign source 0 to the
   runner and distinct positive numbers to all others. Start one recorder
   per source at least 60 seconds before the stop. Use the same host's
   monotonic nanosecond clock for every timestamp, including the original
   signal and the end of authoritative verification. Never merge unrelated
   process-relative clocks.
2. Record every physical attempt including transport retries, with its
   actual weight, bucket and kind. Mark other processes as `external`.
   Bind each order to its redacted slot and leg. Use only numeric source
   indices and the documented categories. Exclude URLs, payloads, market
   names, account values, order IDs and credentials.
3. After final verification, call `finish()` for every source including idle
   ones. Keep the records private. Pair them with independent slot, order and
   verification outcomes. The fixture in `scripts/test_pair_basis_stop_capture.py`
   shows the `pair_basis_stop_capture_v1` envelope. Mark simulated runs as
   `exercise`. Leave clock or roster verification false unless independently
   checked. If other hosts share the IP and their measurements cannot be
   aligned, coverage remains incomplete.
4. Pipe the private envelope to `python3 -B -S scripts/pair_basis_stop_capture.py`.
   Inspect the aggregate status, coverage gaps and per-case results. Exit
   code zero means the input parsed. Even a complete exercise returns
   `EXERCISE_ONLY`. Source completeness and the claimed origin still require
   independent review. Never substitute an exercise for observed load.

#### Measuring consumers on a shared Linux host

Run `python3 -B -S scripts/pair_basis_egress_sample.py` for a read-only
120-second survey of the six Tokyo services. It needs access to cgroup v2,
`sudo -n ss` and the local monitor cache. Both the sampler and
`pair_basis_egress.py` also verify `ALEPH_SPREAD_FUNDING_HISTORY=1` on live
`rwa` and `crypto` capture supervisors and `perp-capture` children (reading
`/proc/<pid>/environ` directly as `root`/`aleph-tx`, or via `sudo -n cat`
under a non-root operator account); unset or unreadable status fails closed. Process columns give the number of
samples with established port 443 connections, peak concurrent sockets and
observed transmitted byte increments. First observations lack a baseline.
Short connections can carry REST traffic even when the sampled byte
delta is zero. Monitor timestamps count completed refreshes only. Discard interrupted
windows and recheck the service roster. No address or account row is exported.

For a separately controlled measurement, the Rust REST adapters, the
perp-capture Go client and the Python monitor recognize `ALEPH_E4_SOCKET`
at startup. Leave it unset outside that measurement. A running release
without these hooks cannot supply past attempts. Updating binaries or
restarting units requires the applicable maintenance authorization.

1. Inventory all consumers, including those on other hosts. Use a private
   local directory owned by the receiver with mode 0750, readable only by
   its trusted group. Give producers access to the socket, never write
   permission on its directory. Use an absolute path. For a diagnostic
   run, pass the same path to
   `python3 -B -S scripts/pair_basis_egress.py --socket PATH --seconds 320`.
   The Linux receiver binds a new socket, aligns its group to the private
   directory when run as `root` (failing closed on group mismatch otherwise),
   and uses kernel credentials to match the sending process against the
   service roster. It never replaces an existing socket. Transient verified
   read-only `systemctl show --no-pager`, `journalctl --no-pager` (`-u`/`-n`/`-o`),
   and `chronyc tracking` probes strictly inside `aleph-tx-monitor.service`
   (verified by binary inode and command line, falling back to `sudo -n readlink`/`stat`
   under a non-root operator account) are excluded; any other roster change
   invalidates the window.
   During a separately authorized maintenance window, `--maintenance`
   measures only the external consumers. It requires the trading service
   to be inactive after a successful exit and marks the runner as missing.
   It never starts or stops a service.
2. Each nonblocking frame contains a sequence, host monotonic timestamp,
   request category and weight. The Rust hooks cover adapter attempts
   and explicit retries, Go observes HTTP write callbacks and Python
   observes outgoing HTTPS requests including redirects. Their timing
   boundaries differ. Check transport retries independently. Only known
   fixed weights contribute to the displayed rolling peak. Reconcile list
   charges against actual response sizes. Unpriced actions and history
   requests, missing frames and clock regressions leave evidence incomplete.
   WebSocket connections and REST requests have separate accounting.
   The public collector sends a 25-byte `AE41` frame at each HTTP write.
   For a validated funding history it can also send an `AE42` receipt
   with the original write sequence and the number of returned rows.
   A receipt never increments the attempt count. Join on process, sequence
   and request type. Multiple writes, invalid responses and missing
   receipts leave the charge unresolved. Earlier collectors omit receipts.
   Upgrade the diagnostic receiver first. A new receipt is invalid input
   to an earlier receiver.
3. For the stop audit, retain the in-memory result of `collect` per case
   and call `audit_observations(capture, sources, windows)` in
   `scripts/pair_basis_egress.py`. Supply the independent stop envelope,
   a verified service-label to numeric-source mapping and the per-case
   results. Preserve the original producer timestamps in both streams.
   The comparison includes simultaneous retries and missing tails.
   Independently verify idle sources, terminal counts, pending intents and
   the final sweep. The diagnostic CLI prints aggregates only. It cannot
   recreate a stop envelope or authorize a release.

#### History costs and isolated stop measurements

The [Arcus rate table](https://docs.arcus.xyz/api-reference/rate-limits.md)
charges `fundingRates` a base of 20 plus one unit per complete group of
20 returned rows. Count rows before filtering or deduplication. The variable
charge is applied after execution. For single order actions track the
subaccount pools separately from their zero IP weight. One cancel-all
draws 1,000 cancel units. Scheduled cancellation has additional quotas.
Neither a zero IP charge nor a count of attempted units proves headroom.
The receiver flags pool verification as outstanding.

The [Hyperliquid rate table](https://hyperliquid.gitbook.io/hyperliquid-docs/for-developers/api/rate-limits-and-user-limits)
assigns `fundingHistory` a base of 20 plus a charge per 20 returned rows.
Keep both rounding scenarios for an incomplete group until independently
confirmed. Do not round across multiple requests. Use the upper scenario
in stress tests. The historical comparison in
`scripts/pair_basis_egress_history.py` checks per-process counts against
public response histograms from the same sampling interval. It cannot
recover individual timestamps, billable transport retries or tail loss.
The fixed-only peak excludes the variable histories. Keep their totals
separate and never add unrelated minute peaks.

To exercise the portfolio shutdown coordinator through an isolated HTTP
server, run the following explicit test with synthetic positions.

```sh
cargo test --offline --locked -p aleph-tx --lib controlled_http_stop_five_cases -- --ignored --nocapture
cargo test --offline --locked -p aleph-tx --lib funding_burst_pressure -- --nocapture
cargo test --offline --locked -p aleph-tx --lib spread_history_pressure -- --nocapture
cargo test --offline --locked -p aleph-tx --lib reduction_counts_each_stale_connection
```

The first command waits through a real 60-second pre-window. It uses
loopback only, with proxies, redirects and automatic retries disabled.
The server independently applies test fills and checks the attempt
multiset against the client. Four cases inject a fault on one primary
leg. Two further runs publish the missing terminal after an executed
order loses its reply or times out. Both require an independent lookup
and fresh snapshots of both legs before the hedge. Read the verified
slots and residual legs even when the assertions pass.

The pressure tests compare assumed background traffic, including the
[Tokyo funding schedule](PERP_RECORDING.md), under the same admission
rules. At six receipt attempts the spread case includes the initial
sweep, up to seven HL and five Arcus funding requests per minute, and
one affected leg at a time. The tests count slots admitted. They cannot
establish fill, latency, headroom for concurrent faults or actual quotas.
The final test counts physical GETs on stale connections. Reduce-only
Arcus IOC receipt polling uses a single attempt per poll within the
existing six-poll, two-second limit. The independent recovery lookup
and original final sweep reserve remain in force.

Keep these results in the exercise record. A controlled production stop
requires its own independently observed streams and terminal evidence.

For supervised Tokyo maintenance checks, use the original service user,
primary group and supplementary market-data group. A manual invocation
that omits the latter can silently fall back to REST for every book.
Check both shared files under the actual child identity. Isolate the
shadow check from external networking where possible. Verify SHM hits,
zero REST fallbacks and the complete slot list before any account query.

In the supervising Python process, wrap **one** synchronous check and
its exit in `maintenance_window("shadow")` or
`maintenance_window("preflight")` from
`scripts/pair_basis_egress_checks.py`.
Run the supervisor under the same identity as the child. It checks that
the service is stopped and uses a separate host lock in the existing
private locks directory. Propagate timeouts and nonzero exits. An
interrupted check leaves an incomplete marker for operator review. A
successful check blocks another participant through the last millisecond
of the next 60 seconds. Direct binary invocations and other consumers
do not acquire this lock. Verify their load and remaining budget as well.

To investigate two already completed serial checks on the same host,
use `audit_serial_checks` only when the supervisor independently bounded
the entire interval including the gap to at most 60 seconds. Do not add
unrelated rolling peaks. The receiver reports missing initial sequences
separately from later gaps. Both invalidate coverage. The peak count of
unresolved attempts is separate from the peak known weight. These peaks
can occur at different times. Neither diagnostic grants admission.

#### Choosing the recovery command

Both commands can place live orders. Run only the one covered by the
operator's authorization. Keep the original environment and state root.
Use the following forms with the original inputs substituted.

| Original session | Authorized one-shot command |
|---|---|
| Single `--canary` | `pair_basis --flatten-once SINGLE_CONFIG --env ENV_FILE --state-dir ORIGINAL_DIR --confirm-live-canary` |
| Portfolio `--portfolio-canary` | `pair_basis --portfolio-flatten-once PORTFOLIO_CONFIG --env ENV_FILE --state-dir ORIGINAL_DIR --confirm-live-canary` |

Single-pair recovery requires a live configuration and its existing bound
single-pair journal. It locks the original pair ID, uses the single-pair order
namespace for both legs and reports that ID in `portfolio_id` with
`pair_count = 1`. Do not wrap a single pair in a synthetic portfolio.
Portfolio recovery uses signers even when the base configuration has
`dry_run = true`. Neither recovery command is an offline rehearsal.

Only with separate authorization to reconcile, append `--reconcile-journal`
to the matching command. The extra attestation arguments in step 5 are
required for each unwitnessed IOC. A negative search alone leaves the intent
unresolved.

#### Arcus order evidence

An existing exchange order ID requires a matching terminal order.
Without an ID the runner queries [Arcus order history](https://docs.arcus.xyz/api-reference/public/get-order-history.md)
for the original account, subaccount and market. It uses inclusive
`updatedAt` microseconds from one minute before the journal intent through
one minute beyond the lookup clock. The padding tolerates clock skew and
does not guarantee delivery. Invalid or future intent times cannot establish
absence.

An automatic stop permits one history page of up to 1,000 rows per lost
receipt. A full or truncated page leaves the result unresolved even if it
contains a matching terminal. This preserves proof capacity for other slots.

Explicit recovery permits four pages of up to 1,000 rows, with two extra
seconds in total after the first full page. Each full page needs a follow-up
at the oldest timestamp with all boundary rows accounted for. Arcus documents `total`
as a page count. If a full page reports a larger count, the distinct orders
in that window must account for it after de-duplication. A short page must
match its count when present. Conflicting results, missing overlap or an
empty page after a full page block verification.

An unrelated order with a null client ID permits a unique matching terminal
order to serve as evidence. It prevents proving absence. Only a complete
window with a valid client ID on every row and no match can supply
`NotFound` for an IOC without an exchange order ID. Hyperliquid applies
the same IOC and ID restrictions to `unknownOid`. An inconclusive lookup
cannot be signed off through manual attestation.

## Shared execution behavior across runners

The basis and turnover runners reuse the shared execution core with
route-specific admission. These behaviors apply to them and are not specific to
`lighter_inventory_mm`.

- **WebSocket-first writes.** Lighter and Hyperliquid order and cancel writes
  prefer the venue WebSocket session and fall back to REST
  (`src/exchanges/lighter/trading/ws_ext.rs`,
  `src/exchanges/hyperliquid/ws_exec.rs`). A shared `RestWafCircuitBreaker`
  trips on WAF or `405` responses and gates the REST path until it recovers.
- **Hyperliquid fast cancel.** Shutdown, uncertain-order and reconciliation
  cancels set the venue `fast` flag through
  `CancelByCloidAction::with_fast(true)`.
- **Hyperliquid abstraction mode.** `HyperliquidTrading::agent_set_abstraction`
  switches the account abstraction through the `agentSetAbstraction` action
  (`i` = disabled/standard, `u` = unifiedAccount, `p` = portfolioMargin), and
  `HyperliquidInfo::user_abstraction` reads it back. The call itself performs no
  precondition checks; the caller must enforce flat accounts, zero open orders and
  a post-switch equity floor, as `--hl-latency-probe` does.
- **Post-fill markout telemetry.** `PostFillMarkoutTracker` writes one
  `markout_telemetry.ndjson` per symbol for the `250`, `500` and `1000` ms
  horizons. A horizon counts only when the book `receipt_ms` falls inside
  `[fill_ms + horizon, fill_ms + horizon + overshoot]`; a record that never
  completes is written with `expired_incomplete = true`.
- **CancelLease recovery.** A faulted or expired Arcus lease enters bounded
  recovery: cancel-all, open-order verification, dual-venue reconciliation and a
  fresh renewal. Recovery re-checks the synced daily-loss guard before it
  re-arms the lease, and consecutive recovery failures fail closed.
- **Node preflight audit.** `deploy/oasis/preflight_node.py --check` verifies
  cross-process Lighter API key-slot uniqueness, cross-runner same-account STP
  overlap, `feeder.toml` alignment, state and ledger writability and systemd
  drop-in consistency. `deploy/oasis/install.sh` runs it by default right after
  switching `current` (auto-rolling back on failure) and can only be bypassed
  explicitly with `ALEPH_RUN_PREFLIGHT_CHECK=0`.
- **Restart budget.** The basis and turnover `--canary-preflight` commands
  compare current route equity with the persisted UTC daily-loss budget.
  Preflight leaves the checkpoint untouched. Live startup records a same-day
  breach even when it is the first observation after a restart. Arcus × RH
  also reads authenticated Lighter open orders for the configured account and
  market before declaring that leg flat.

## Offline evidence and audit

Build the CLI with `make build`. These commands read frozen local files
without credentials. A report describes the supplied evidence. Restart
requires a separate reconciliation of both venues.

```sh
target/release/cross_venue hedge-journal-audit JOURNAL [EVIDENCE]
target/release/cross_venue hedge-fee-view JOURNAL EVIDENCE TELEMETRY CLOID
target/release/cross_venue hedge-fee-coverage JOURNAL EVIDENCE TELEMETRY
```

| Exit code | Journal audit | Fee view and coverage |
| --- | --- | --- |
| 0 | Each journaled IOC is explained in the supplied evidence | The selected fill or every positive fill in scope binds both fee records |
| 2 | Exposure or reconciliation evidence is unresolved | Missing evidence, an unresolved outcome, a torn file or an empty coverage denominator |
| 3 | Journal or evidence is inconsistent | Records conflict or name the wrong session, account or market |

### Journal and venue evidence

The journal audit labels each Hyperliquid IOC `recorded`, `matched`,
`pending` or `invalid`, with line numbers, position bounds and missing
evidence. Schema 2 records the Lighter market on session start. Each hedge
intent stores the Lighter account, market, position, transaction time,
request duration and observation age against a freshness budget capped at
5 s. The writer and audit enforce the same age contract. The audit reports
the observation as `journal_claim`, `unavailable` for older schemas, or
`invalid`. A journal claim describes what the strategy observed. Independent
venue evidence is needed to verify the primary leg.

- For a `pending` IOC, capture the raw Hyperliquid `orderStatus` response
  for its `cloid` and a later `clearinghouseState` response. Put them in an
  evidence file with `network`, `hyperliquid_account`, `coin`, `lookups`
  (`cloid`, `observed_at_ms`, `response`) and `account_snapshot`
  (`observed_at_ms`, `state`). An `unknownOid` lookup does not prove the IOC
  was never accepted.
- To check the venue's fee for a reconciled IOC, add `fills`: raw
  `userFills` or `userFillsByTime` responses with `observed_at_ms` and
  `response`. The audit binds fills through the OID from that IOC's
  `orderStatus` lookups. It sums `fee` per `feeToken` only when the fills
  cover the exact reconciled size. The declared fee already includes any
  builder fee. Short coverage leaves the fee unattributed. Excess,
  conflicting or foreign fills invalidate the attribution.
- For the Lighter leg of a schema 2 journal, an optional `lighter` section
  in the same evidence file takes `account_index`, `market_id`, `symbol`,
  the session's `client_order_ids`, raw `accountOrders` responses in
  `order_histories` (`observed_at_ms`, `response`) and a later raw
  `account?by=index` response in `account`. The report's `primary_leg`
  checks terminal orders for the named account and market. The account
  watermark must cover the highest fill watermark before its position
  counts. The report gives each order's state, the required and observed
  watermarks and residual position for the supplied IDs. Offline
  schema 3 trials also sync `lighter_create_batch` records before a
  create batch is sent. The audit checks the IDs from both the journal
  and evidence. A batch record establishes preparation. Order history
  and account observations establish the venue outcome.
- To check the declared Lighter fee rate for a terminal order, add raw
  `/api/v1/trades` responses to the `lighter` section as `trades`
  (`observed_at_ms`, `response`). Each order's `fee` view binds trades only
  through the `order_index` in that order's own history entry, and needs one
  trade that alone covers the exact filled size. It takes the account's
  maker or taker role from the trade's side and `is_maker_ask`, checked
  against the order's time in force, and reads only that role's rate in
  parts per million. `estimated_fee` is `rate / 1e6 * price * size`, exact.
  Lighter omits zero or empty fields, so an absent or null rate is
  `unknown` with no amount. An explicit `0` records a verifiable zero. Wrong
  account, market, side or client order, conflicting repeats of a trade ID
  and fills above the order's size are invalid. A short or split fill, a
  declared integrator fee or a liquidation trade stays `unknown`. The
  estimate applies the declared rate and carries no fee asset. Actual
  charged fees require separate evidence.

## Bind and measure fee evidence

`hedge-fee-view` binds a Hyperliquid telemetry estimate and the venue fee
through one exact CLOID. The telemetry session header must agree with the
journal's session ID, network, Lighter account and market, Hyperliquid
account and symbol. Schema 1 and legacy journals lack the Lighter market
and stay unresolved. The writer exports telemetry after persisting a
positive terminal. The fill must match the journal's size, position and
price source. `fill` uses the reported average and `limit` uses the
journaled IOC limit.

A journal with a torn tail withholds fee binding. When a complete intent
survives and its terminal is missing, the terminal may be in the cut line.
That gap yields exit 2. Independently verifiable contradictions, including
a foreign session, conflicting telemetry or a side that disagrees with
the intent, still yield exit 3. In a complete journal, a telemetry fill
with no matching terminal is a contradiction. The estimate names no fee
asset, so the view labels the two amounts `not_comparable`.

`hedge-fee-coverage` reads and hashes each input once. Each row carries the
single-IOC verdict and one class from `bound`, `missing_evidence`,
`evidence_only`, `unknown_outcome`, `no_fill` or `contradiction`. The
denominator is every IOC with a positive fill and a journaled terminal.
Venue-only confirmed fills keep their declared fees under `evidence_only`.
The ratio is null when an archive finding, contradiction, orphan telemetry,
unknown outcome, evidence-only fill or empty denominator applies.
`withheld` lists the reasons. Exact repeats count once. Costs remain per
IOC and fee asset. A complete ratio covers the supplied files.

Run both fee commands on the synthetic archive with CLOID
`0x0123456789abcdef0123456789abcdef`.
[Fee audit fixture](../examples/hedge_fee_view/).
