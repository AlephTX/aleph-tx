# Supervised Lighter trading

The supervisor runs inventory-aware market making on one Lighter BTC or
ETH perpetual. With hedging enabled it uses the matching native
Hyperliquid perpetual to reduce confirmed net base exposure. The signer
and supervised session require Linux x86-64.

This runbook covers `lighter_inventory_mm`. The other supervised runners have
their own procedures: [Arcus × `xyz:` basis](ARCUS_XYZ_BASIS_RUNBOOK.md),
[Entropy and TradeXYZ × Lighter basis](ENTROPY_LIGHTER_BASIS_RUNBOOK.md) and
[Arcus turnover canary readiness](archive/plans/ARCUS_TURNOVER_LIVE_CANARY_READINESS_2026_11_27.md).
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
   IOC orders. It journals new attempts separately. A rate limit during
   prior-order lookup, cancellation or reduction blocks subsequent writes
   in that shared domain for the run. Preserve the paired exposure and
   review both journals before considering another attempt. Verification
   rounds only read venue state. `FLAT_RECONCILIATION_REQUIRED` blocks restart. Even
   `VERIFIED_FLAT` requires a fresh route preflight and restart authorization.
   Check both account timestamps against their own post-cancel round.
   Reject a zero timestamp, an earlier round, a time after the request or a
   clock rollback. Venue preparation must preserve the client ID, side,
   quantity, IOC and reduce-only flag. It may only tighten the protective
   price. A contradictory fill leaves the original intent unresolved.
   A final order lookup that reports throttling cannot settle that intent.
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

#### Before a separate recovery involving an unresolved Arcus IOC

A submitted 429 still ends writes in that domain for the original run.
An unrelated successful read, an elapsed wait or the release of an editor
lock gives no permission to start a new attempt. Keep the service stopped.
Check the shared exit, limits, accounts, other writers and authorization
independently before any separate manual recovery.

For a reduction-capable invocation the [recovery check](../src/runtime/pair_basis_recovery.rs)
scans **both journals across the portfolio** before the first cancellation.
An outstanding Arcus IOC requires explicit journal reconciliation. The
bounded preflight must find a consistent positive terminal record with a
nonempty native order ID for every such intent. A complete negative search
still fails this check. A changed journal, an inconclusive result, a timeout
or a throttle blocks the invocation. Never retry on a timer.

When that preflight finds an old Arcus IOC, it requires a unique positive
terminal for **every** unresolved intent in the main and emergency journals.
A mixed unresolved leg outside this lookup or a reused client ID stops the
whole attempt before the first cancellation. Preserve all files and resolve
the other intent independently. A flat inventory does not remove this gate.

After scoped cancellation the same recovery must finish two portfolio-wide
account reads before pricing any reduction. Every first-round leg must be
authoritative, have no open orders and have a position exactly divisible
by its reduction step. The second round must start behind a new read
barrier. It must confirm the same signed positions and zero open orders
on every leg. Both rounds enforce their own timestamp bounds. Recheck the
original journal snapshots again before reducing. Budget for 76 extra
logical reads on a 38-slot roster. Adapters may share physical requests
within one round. Verify actual charges from the shared exit independently.

When an old Arcus IOC is present and any position remains, the
recovery checks all dirty main and emergency journals again before the first
reduction quote, including journals for slots that already look flat.
Every lookup draws from the original shared budget. A changed terminal,
429, timeout or exhausted budget in the last slot vetoes the entire
reduction pass. Cancellations may already have occurred. Once all proofs
and original files agree, only slots with residual positions can close
their previous emergency attempt and prepare a new one. These appends
are per file. If any append or preparation fails, preserve the files
and inspect each one before another authorized attempt.

An incomplete new reduction interrupts this recovery before any further
slot. A peer that has already entered dispatch can still fill. Retain its
acknowledgement and check both legs and both journals before considering
a separately authorized attempt. Only the normal final verification and
reconciliation can establish a clean result. These checks leave the
original stop outcome and E4 deadlines unchanged.

Budget each lookup separately for every unresolved Arcus IOC. A known
order ID reserves up to two direct GETs per lookup. Without one, each
lookup allows one page of order history. A full page is inconclusive.
All slots share the original budget. Count the preflight, the recheck
before any reduction, and final reconciliation. Skip the middle pass
if all slots were already flat. A renewed emergency uses its second
proof to close the old attempt before the new one starts.

Before committing any staged proofs, the recovery checks that the
remaining read allowance and recent load can accommodate every required
final lookup. For example, four main intents without order IDs would
require twelve 70-unit pages across three passes. The 750-unit budget
cannot cover that. The check blocks reductions before any quote. It
does not reserve future venue capacity. Actual probes still recheck
and debit the budget.
The separate reconciliation lookup must agree. For main journals this
happens after the final flat checks. An old emergency journal on an
already flat slot also requires final reconciliation, even if its
terminal was checked again before another slot's reduction. Budget for
that extra lookup in mixed portfolios. The attestation
path cannot create a reduction attempt. Its existing cancellation and
verification requirements still apply.

Final account reads share the same per-venue throttle latch as the
cancellation and reduction steps. A physical Arcus 429 invalidates that
read even if a fallback snapshot looks flat. A failed verification read
prevents a clean close of the affected emergency journal in this invocation.
Keep it for review. A successful read showing a nonzero balance can still
be followed by another verification round within the original limits.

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
independently. A partial success still fails the portfolio stop.
The [application deadlines](../src/strategy/pair_basis_shutdown_budget.rs)
both run from the original stop. Up to two slots have 30 s for writes and
40 s for verification. Larger portfolios, including 38 slots, have 65 s
and 80 s respectively. The [unit](../deploy/oasis/aleph-tx-pair-basis.service)
sets `TimeoutStopSec=90`. Venue latency can exhaust any of these budgets.
The [strict E4 audit](../scripts/pair_basis_e4_timing.py) still uses 30 s
and 40 s. A later clean application exit cannot qualify a release.

If a receipt is lost, retain the pending record until the exact terminal
and both authoritative positions agree. The last verification sweep cannot
prove a missing order terminal on its own. Preserve the release, state root
and evidence, inspect outstanding orders and actual exposure, and escalate
for separately authorized recovery. Never retry an unknown order blindly.

A portfolio stop may reduce an intact residual pair once. Require a
synchronous positive partial fill on the primary, a full direct fill of
the exact matching hedge and both exchange order IDs. Confirm a clean
journal, no pending orders, unchanged opposite residual positions, zero
open orders and fresh quotes on both venues. Recheck the Arcus pool
where applicable, debit all reads and repeat the original risk checks.
The additional checks may use at most 750 ms of the remaining shared
3 s recovery budget and must preserve the 1.5 s proof allowance.
The second pair uses fresh order IDs. Never repeat the attempt after
another partial, an ambiguous response, a rate limit or a failed check.
The final account sweep must still verify every slot.

Flat positions and active account protection are separate checks.
Before writing a clean shutdown, verify the complete roster and any
required passive dead man's switch disarms. Treat
`passive_dms_disarm_unverified` as a restart blocker. See the
[account protection checks](PAIR_BASIS_E4_FENCE.md#account-protection-at-the-end-of-a-stop).

Before reducing an opposite-sign pair with an Arcus leg, the live adapter
checks the address and account index returned by a single `GET /v1/rateLimit`.
Each check costs two Arcus IP units, including on failure. The ordinary
read runs inside the write deadline. A full 23-Arcus-slot pass adds 46
units. The stop does not assume a refill or reserve that capacity on
behalf of other clients.

Use the [pool response](https://docs.arcus.xyz/api-reference/public/get-current-rate-limit-usage.md)
as a relative delay in milliseconds. Headroom requires `used < cap` and
an explicit zero delay. A missing or positive delay with reported headroom
blocks admission. Only an exactly full pool reporting a positive delay
can wait once **before sending either leg**. Measure from local receipt
with the monotonic clock, then require a fresh response. The entire
check must finish in less than 750 ms. The wait, second pool check and
new two-venue account round spend the shared 3 s recovery budget.
Require positive capacity, no remaining cooldown, authoritative positions
matching both original quantities, zero open orders and fresh books.
Admission must still leave the full 1.5 s receipt-proof allowance.
An unavailable first reading or inconclusive refresh blocks subsequent
paired attempts on that pool. A confirmed full pool without a usable
wait can still permit reduction of existing excess on the healthy leg.
Never use a failed post-wait comparison to size an order.

An account-pool snapshot cannot predict IP throttling or prove delivery.
A real HTTP 429 still fences the affected family. A timer or a
`Retry-After` header cannot release it. The fence also blocks same-family
excess reductions. A 429 response header fences a stop submission even if its body stalls. Keep protective
reductions on a healthy venue subject to all original checks.
The original denied-submit exercise at the first Arcus slot must leave
23 matched pairs intact. If a gateway replies 429 after executing the
order, keep its intent unresolved until the exact terminal is proved.
A zero balance alone cannot justify a dependent hedge or a retry.

During the initial sweep, honor pre-existing cooldowns. Once a lane
observes a 429, stop pending work in that family before its next poll.
A previously dispatched slot must still have both legs checked. Where
the original verification reserve permits, read the open-order list
without issuing a cancellation and then obtain a fresh account snapshot.
A nonempty or truncated list, a second limit or insufficient headroom
blocks verification. Never count a skipped leg as freshly checked after
a write or an expired write window.

The controlled loopback suite checks POST for orders and cancellations,
GET for pool, terminal, open-order and account queries. Record the
wire method separately from the path. Reproduce both the pre-execution
refusal and the uncertain post-execution 429 response. Neither is a
successful flat stop.
The separate pre-send recovery exercise must show 38 verified slots
without a second submission. Keep these two outcomes separate.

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

For the isolated HTTP exercise, run
`cargo test --frozen -p aleph-tx --lib controlled_http_stop_five_cases -- --ignored --nocapture`.
It uses private loopback listeners, a 60 s pre-window and synthetic
background attempts. Check the client/server multiset, pool probes,
lookups, writes, residual legs and both deadlines. All rows are
`exercise_only`, including successful receipt and pool recovery.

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

An `observed` trial also needs `lifecycle_proofs` keyed by the exact source
roster. Each source records a positive `producer_epoch`, `start_seq=1`,
`end_seq` equal to the attempt count, `clean_exit_verified=true` and
`idle_confirmed` true only for a verified idle stream. The recorder closing
its own buffer cannot establish the producer's exit or the absence of other
traffic. Verify both independently. Attach `terminal_proof_ms` to every
observed primary order, including retries, as the offset from the stop when
its terminal evidence was available. The dependent hedge must wait for
all preceding primary proofs on that slot. Keep the evidence incomplete if
the ordering cannot be established at the supplied resolution.

For observed cases on one verified host monotonic clock, preserve absolute
nanoseconds. Reusing a stop window, the same runner request (nanosecond
and sequence), or a collector window invalidates both affected cases.
Pre-stop background can overlap. Do not combine clock domains after a
reboot. AE41 does not identify the host boot, order, slot or fault.

#### Rechecking retained evidence offline

When an independent supervisor has retained redacted wire frames,
pipe a private `pair_basis_e4_reaudit_v1` object into
`python3 -B -S scripts/pair_basis_e4_reaudit.py`. The top-level fields
are `schema`, `capture` (the unchanged `pair_basis_stop_capture_v1`
envelope), and `windows` keyed by case. The synthetic fixture in
`scripts/test_pair_basis_e4_reaudit.py` exercises the reader.

* Each window contains the independent numeric `sources` roster,
  `start_ns`, `end_ns`, the collector error count `errors`, `frames`
  and the supervisor's `faults`. Preserve original receive order.
  Each frame has `source`, `received_ns` and `frame_hex` containing
  exactly the 25 bytes of AE41 or AE42. Exclude socket credentials.
* For each independently observed runner fault supply `seq`,
  `attempt_ns`, `observed_ns` and `outcome`. Supported outcomes are
  `lost_receipt`, `http_429`, `timeout` and `partial_fill`. The normal
  case has an empty list. A pool wait cannot satisfy `http_429`.
  Never derive supervisor records from the labels under review.
* Use the time the fault became known to the runner for `observed_ns`.
  For order faults, supply `terminals` in execution order. Each proof
  carries `seq`, `terminal_ns`, `requested_parts` and `filled_parts`.
  Use a common normalized integer scale within that chain, without raw
  quantities. The first proof must match the disputed order. A partial
  terminal requires evidence of the residual on the same leg. Check
  subsequent writes against prior proof times. All disputed quantities
  must reconcile before final verification. A 429 cannot justify another
  order in the same pool. These checks review existing records only.
  AE41 cannot distinguish endpoints sharing a read code and weight.
* Inspect `status`, `consistent_cases`, `missing_cases`, `coverage_gaps`
  and per-case `results`. Zero exit indicates a parsable report.
  Validate the supervisor, clock domain, producer lifetimes, slot
  mapping, outcomes and flat proofs independently. The reader always
  returns `provenance_verified=false` and `live_authorized=false` on
  valid input. Aggregate diagnostics cannot be converted into raw trials.

#### Independent E4 receivers for a supervised stop

Enable only in an authorized measurement release after the route is
verified flat, with no orders or unresolved intents. Keep the five paths
distinct and absolute under a private socket directory owned by the
collector, group accessible to the service users (0750, sockets 0620).
Set `ALEPH_E4_SOCKET` and `ALEPH_E4_BOUNDARY_SOCKET` for the runner,
feeder, monitor and each rolling recorder, including its child (both keys are
preserved from destination `/etc/aleph-tx/monitor.env` and redacted in
`--dry-run` by `deploy/oasis/sync_monitor_env.py`). Set
`ALEPH_E4_ORDER_SOCKET`, `ALEPH_E4_HTTP_SOCKET` and
`ALEPH_E4_WITNESS_SOCKET` only for the portfolio
runner. These are service environment variables. A receiver cannot enable
hooks on an existing PID.
A missing peer must never delay an order or relax a budget.

Use five separate read-only observers on the same Linux boot. Use
Python 3.11 or later. Reserve a fresh private directory (0700, files 0600)
outside Git. Each observer creates its output exclusively. The example
uses the independent supervisor's archive directory in `$archive`,
approved socket directory in `$sockets`, and an opaque trial key in
`$trial`. Run each command separately before the observation. A trial
key does not establish a fault classification.

Resolve the five socket names to distinct paths under a shared, protected
directory such as one under `/run`. Service-private temporary directories
can hide sockets from other units. Existing receiver sockets are never
replaced. Use one trusted collector UID for all private files and verify
access to the required process environments, file descriptors, journals
and systemd metadata. A new service invocation must not be mistaken for
an old one. Rehearse clean exit and failed exit on the matching Linux
service manager with a nontrading stand-in. If the manager discards the
original ExecMain identity or exit status, keep the trial incomplete.

```bash
python3 -B -S scripts/pair_basis_e4_collector.py \
  --socket "$sockets/rest.sock" --boundary-socket "$sockets/boundary.sock" \
  --seconds 900 --progress-seconds 30 --output "$archive/$trial.meter.json"

python3 -B -S scripts/pair_basis_e4_orders.py \
  --socket "$sockets/orders.sock" --seconds 900 --output "$archive/$trial.orders.json"

python3 -B -S scripts/pair_basis_e4_http.py \
  --socket "$sockets/http.sock" --seconds 900 --output "$archive/$trial.http.json"

python3 -B -S scripts/pair_basis_e4_witness.py \
  --socket "$sockets/witness.sock" --seconds 900 --output "$archive/$trial.witness.json"

python3 -B -S scripts/pair_basis_e4_watch.py \
  --portfolio /etc/aleph-tx/pair_basis_portfolio.toml \
  --journal-dir /var/lib/aleph-tx-pair-basis --seconds 900 --output "$archive/$trial.journal.json"
```

* Retain the complete minute before the independent signal time, plus
  leading and trailing producer snapshots. Allow time for journals to
  open, the five observers to initialize and the process to exit. The
  observers never send signals or query accounts. A timed-out capture,
  failed exit, changed roster or missing stream remains incomplete.
* AE45 reports an absolute attempt counter, cumulative send or history
  failures, pending histories and monotonic time under the producer lock.
  Version 2 checks both endpoints and intermediate snapshots. It verifies
  a live source with no new attempts by equal counters and no pending
  work. The runner also needs its exit frame and successful systemd
  exit for the same invocation. Keep other producers alive. A prefix can
  predate the proven window, but no sequence number may be rewritten.
  The legacy v1 reader still requires its original lifecycle proofs.
* For runner Arcus pool actions before the stop, and initial cancellations
  before the first shutdown order, record `kind=arcus_pool`, `venue=arcus`,
  `weight=0`, `pool_code` and `pool_units`. The legacy exercise encodes
  codes 12, 13, 14, 15 as 1, 1, 1000, 1 respectively. Only 13 and 14
  qualify for that initial cancel phase. Preserve the original sequence,
  time, AE41 code and separate pool evidence. Ordinary shutdown orders
  retain `kind=order`. An observed runner action 14 or 15 in the billing
  window blocks acceptance pending [verified charges](PAIR_BASIS_E4_FENCE.md).
* AE43 binds an actual submission to source zero, the exact AE41
  attempt, slot and leg. A synchronous terminal or a later verified
  terminal after an uncertain response is required. Ratios are reduced
  for each order separately. The journal witness pins the active files
  via the original process's open descriptors, checks unchanged prefixes,
  configuration and sessions, then recovers the common quantity scale
  for retries on each slot and leg. AE44 records signal handling, the
  final cancellation and verification rounds, and the local result.
  An error string, a pool wait and a timeout cannot establish HTTP 429.
* AE46 records Arcus HTTP response headers on a separate socket. The
  32-byte network-order frame `!4sQQQBBH` carries `AE46`, the original
  AE41 sequence and attempt time, the header observation time, AE41
  kind, endpoint class and HTTP status. Both producer times use
  `CLOCK_MONOTONIC` nanoseconds. Endpoint classes 1 through 5 are POST
  placement, GET order lookup, other GET, other POST and GET rate limit.
  No URL, request body, order ID or response text is retained. Responses
  can arrive out of order. Missing headers never prove a status.
* AE47 independently classifies the request given to the transport.
  The runner samples one monotonic header time and supplies that value
  to both encoders. Independent Linux receivers check kernel PID and
  UID credentials, the original process start and host boot. They
  preserve their own receive times. The two receive times may differ.
  Never reconstruct either input by copying the other channel.
* The AE47 frame is 44 bytes in network order `!4sQQQQBBBBBBH`.
  It carries the magic, AE41 sequence, attempt time, header time,
  parent placement sequence, kind, method (1 GET, 2 POST), endpoint,
  scope, slot, leg and HTTP status. Scope 1 is a stop placement with
  its own sequence as parent. Scope 2 is a receipt GET with an earlier
  placement sequence, matching slot and leg, and a prior 200 or 202
  response to that submission. Scope 0 has no parent (0), slot (255)
  or leg (255). It cannot establish an order association.
  For a given placement, sort receipt GETs by dispatch sequence.
  Each subsequent attempt must start at or after the previous header.
  Reject overlapping polls even when AE46 and AE47 agree on a 200.
  Independent receiver arrival order may differ.
  The [direct receipt check](../scripts/pair_basis_e4_witness.py) allows
  up to six serial polls per placement. After the first poll, the minimum
  waits are 35, 75, 150, 300 and 500 ms. Compare each runner attempt to
  the prior runner header on the same monotonic clock. Time spent reading
  the body can increase that interval. A 404 means the order was absent
  at that read. A 408 also permits another poll within the same budget.
  Any other 4xx ends direct polling for that placement. A later success
  cannot repair that sequence. A distinct recovery lookup still needs
  its own phase and order binding.
* The strict reader requires matching AE41 attempts and both headers for
  each runner Arcus request during the stop. It checks times, request
  kinds, endpoints, statuses, account-free order bindings and AE43 phases.
  An apparent direct positive fill requires a successful bound receipt
  lookup. A transport error with no response leaves coverage incomplete.
  If the supervisor observed a timeout on that specific GET, its HTTP
  200 headers cannot prove the direct fill or a subsequent recovery.
  Keep that lookup distinct from the parent POST and earlier probes.
  A request pending at listener startup retains its original clock. A
  response spanning the stop boundary raises `pending_http_at_stop`.
  Pre-stop responses cannot supply a missing in-stop event.
  Final sweep responses must succeed before the next phase is recorded.
  A 429 in another case or a new 429 request after claimed verification
  raises `unexpected_http_429`. Neither can be hidden by a clean journal.
* The strict v3 audit requires the Arcus list from the cancellation phase
  and, separately, two account-class reads and another list in the final
  verification phase. A single-order or rate-limit lookup cannot stand in
  for an account read. A read used to establish a complete response needs
  HTTP 200. These are minimum counts. The classes do not distinguish two
  summaries from a summary and positions or prove the account identity.
  Check the independent account evidence even when the counts match.
* A recovery following AE43 phase 2 or 3 can reuse an existing verified
  placement binding for a direct receipt GET. The request must match the
  original account and order, and its own response must precede phase 6.
  A lookup completed before the gap, an unbound history scan, a later
  position snapshot or a shared timestamp cannot prove that recovery.
  The observer never creates a lookup to fill an evidence gap.
* After a phase 6 recovery, check fresh account and open-order reads for
  both legs before the next order, pool probe or final cancellation.
  Never reuse the final sweep. A timed-out body with HTTP 200 headers
  cannot prove a successful account read or pool admission.
* The current 38-slot runner reserves 65 seconds for writes. Its earliest
  AE43 phase 3 occurs 62.75 seconds after the latch, allowing 750 ms for
  proof and two further 750 ms reserves for the hedge. The independent
  stop starts no later than the latch. An observed phase 3 inside the
  40-second verification window is inconsistent with this build
  (`unreachable_portfolio_deadline`). A transport error can produce
  phase 2. Preserve that classification and any independently observed
  non-order timeout. Neither proves an expired order deadline. Recheck
  the [budget](../src/strategy/pair_basis_shutdown_budget.rs) and
  [send deadline](../src/strategy/pair_basis_shutdown_proof.rs) together
  when changing the runner.
* For `rate_limit` the chain requires a matching AE46 header for every
  runner Arcus attempt during the stop. The `pair_basis_e4_http_v1`
  format cannot establish an observed 429 case for this runner. A
  placement 429 fences the reads needed for the recovery lookup.
  Its order sequence stops at AE43 phases 1 and 4. A proposed phase 6
  after that fence is unreachable (`unreachable_post_429`). Other POST
  endpoints cannot substitute for placement. A GET 429 belongs only to
  its own read. A bound receipt GET 429 also fences recovery
  (`unreachable_receipt_429_terminal`). An unbound read cannot prove
  it came from the stop task (`unverified_get_429_stage`). Background
  requests may overlap the stop. These outcomes remain `INCOMPLETE_EVIDENCE`.
  A [joint passive receipt](PAIR_BASIS_E4_FENCE.md#bind-the-placement-response-to-a-later-private-terminal)
  can document the disputed IOC independently. Preserve the original
  phase 4 and its unresolved intent even when the private terminal is full.
  Keep the fence intact. Synthetic sequences are exercise controls only.
* Preserve separate independent timing, account, capacity and fault
  records. Bind each trial to its actual outcome only after reviewing
  those sources. Never create live faults, open new positions or restart
  a service to populate a case. A natural drain does not establish the
  38 initially paired slots required by the capacity test.
  Starting the live canary enables trading. Observation tooling gives
  no permission to start it or to bypass release gates.

For offline review, organize the retained private files by the five
v1 case names. Keep `capture.json` from the independent supervisor, and
`<case>.meter.json`, `<case>.orders.json`, `<case>.http.json`, `<case>.witness.json`,
`<case>.journal.json`, `<case>.timing.json` and `<case>.faults.json` (the independently recorded
fault array described below). The supervisor's `pair_basis_stop_capture_v2` keeps the v1
event and summary fields, uses original absolute sequences and omits
v1 lifecycle proofs. Each stream covers the verified interval from
`pair_basis_e4_boundaries.window_bounds`, exclusive of the starting
sequence and inclusive of the ending sequence. Use the complete source
map, including all recorder children. Do not infer the independent
stream from the archive being evaluated.

For the independent start time, the authorized external sender can use
`pair_basis_e4_timing.dispatch_interval` around a single already authorized
synchronous stop notification. It accepts a private output path, the
previously verified PID and invocation, and the signal name. The sender
calls the yielded marker once immediately on successful return. The helper
never sends signals or invokes service controls. A recording failure must
never delay protective actions or justify another signal. Leave the case
incomplete. Never wrap a manual wait, an asynchronous service job or a
natural drain. SIGUSR1 does not qualify.

The sender checks the pinned pidfd, process start ticks, service identity,
restart count, boot and time namespace. Preserve the return interval and
verify the sending process independently. Record the lower bound as
`stop_ns`. Measure the full minute of prior activity from that bound.
Neither an AE44 handler nor a systemd state change can recover a missing
dispatch time. Preserve independent verification time in `verified_ns`.
The strict reader requires each order's AE41 arrival before 30 seconds
and an external upper bound on application completion before 40 seconds.
It takes the earlier of AE44 success receipt and the end of the original
process exit timestamp's microsecond. The same invocation must still
exit cleanly. Those bounds cover timing only. They cannot establish
account state or authenticate a sender. Keep the original exchange and
supervisor records separately.

Run `python3 -B -S scripts/pair_basis_e4_archive.py --archive "$archive" --require-timing`.
This includes the AE47 requirements of `--require-witness`.
The private in-memory equivalent is `pair_basis_e4_chain_v3` with
`capture` and `records` keyed by case, each containing `meter`, `orders`,
`http`, `witness`, `journal`, `timing` and `faults`. Pipe only that envelope into
`python3 -B -S scripts/pair_basis_e4_chain.py`. Inspect every missing case,
component and coverage gap. The archive command exits 0 for consistent
traces, 1 for exercise or incomplete evidence, 2 for invalid input.
Neither command authenticates the original supervisor or authorizes
production. Preserve separate provenance review and all release gates.

Inspect `witness_diagnostics` for each trial. It separates matching
headers, stop placements, receipt lookups and unbound requests. Counts
remain diagnostic when a terminal, journal or exit is missing.
`same_runner=true` and `third_party_verified=false` identify the common
source. Independent delivery can reveal disagreement and loss. It cannot
authenticate a venue response or replace the external supervisor.
Use the legacy reader only to investigate older captures. Check new
trials with the strict option even if one receiver has not produced a
file. A receiver cannot attest its own input or enable trading.

Close each archive before review. The file readers check ownership,
permissions, file identity and content again after the audit. A change
during review, including replacement of the archive directory, invalidates
the result. These checks cannot establish what happened before review.
An incomplete trial may still identify a reused runner, invocation or
journal session. Keep every surviving part of each declared trial.
Overlapping stop intervals cannot be separate observations. On the same
boot two generations of the portfolio service cannot both be active.
The v2 meter comparison checks the first runner AE45 against the end of
the previous runner's systemd exit microsecond. A receiver can continue
after producer exit. External background windows can overlap.

**Reviewing original trial names against a separate supervisor index**

When the supervisor retained an independent index, use the following
offline reader. It enforces the v3 checks without renaming files,
inferring outcomes from filenames or merging records on disk.

```bash
python3 -B -S scripts/pair_basis_e4_intake.py \
  --archive "$archive" --supervisor "$supervisor"
```

Use two disjoint, owner-only directories on the review host. The receiver
directory holds `<trial>.meter.json`, `<trial>.orders.json`,
`<trial>.journal.json`, `<trial>.http.json` and `<trial>.witness.json`.
The independent supervisor directory holds `<trial>.timing.json`,
`<trial>.faults.json`, the original v2 `capture.json` and `e4-index.json`.
Preserve original file bytes, including line endings.

The supervisor retains the following exact index fields. See the
[synthetic tests](../scripts/test_pair_basis_e4_intake.py) for the format.

| Field | Meaning |
|---|---|
| `schema` | `pair_basis_e4_index_v1` |
| `origin` | `exercise` or `observed`, matching the original capture |
| `capture_sha256` | Lowercase SHA-256 of the exact supervisor capture |
| `cases` | Map of independently classified case names to `trial` and `sha256` |
| `trial` | Unique opaque token using 1 to 96 ASCII letters, digits, underscores or hyphens, distinct even ignoring case |
| `sha256` | Map from the seven part names to lowercase SHA-256 values independently retained for that trial |

Record the digests at original handoff, and preserve the separately
reviewed case mapping and index under independent custody. Do not rebuild
the index from files under review. The tool cannot authenticate that
custody, distinguish fabricated observations from genuine records or
authorize trading. Missing inputs yield only a fixed category or the
affected case and part names. A partial bundle receives no consistent
case credit. With complete inputs the report gives per-case gap counts
and the placement and receipt fence indicators. Exit 1 covers exercises
and incomplete evidence, exit 2 covers invalid or changing inputs, and
exit 0 indicates consistency only. Keep the original archive for further
review. The older reader remains available for existing archives.

For observed Tokyo records, check the exact nine producers. These are the
runner, the feeder, the monitor, and three recording supervisors with one
child each. Each supervisor emits zero counters and no AE41 or AE42 frames,
including at the edges of the recording. Its declarations cannot stand in
for the child's measured requests or independent network attribution.

The strict v3 reader checks that the live runner could have sent each
order. A new submission must follow the preceding terminal, including
across slot boundaries. A zero fill cannot establish a completed pair.
An intact residual can be reduced once after a synchronous partial primary
and a synchronous, fully filled matching hedge. The follow-up pair must
close the exact remaining quantities with two full fills. A single hedge
retry cannot satisfy this test.

Every Arcus primary, including a residual, needs a successful new order
pool GET before submission and after the preceding terminal. The response
must precede the residual inventory checks. Those checks require fresh
account and open-order reads for both legs before the second pair.
Arcus needs two complete account-class responses and one listing.
A pool GET, a receipt GET, a partial response or a later final sweep
cannot replace them. The classes cannot establish the account identity,
exact position, pool headroom or freshness of a local book. Preserve the
independent evidence for each of those facts.

#### Measuring consumers on a shared Linux host

For a stopped-runner maintenance window, verify the new release in each
recording supervisor and its child after the previous window has sealed.
Leave active recordings intact. Check both socket settings on every live
producer, the two funding history schedules and a stable process roster.
For an already retained private `pair_basis_maintenance_external_v1`
capture, run the following offline on the evidence host.

```bash
python3 -B -S scripts/pair_basis_e4_maintenance.py < "$private_sample"
```

The audit expects the feeder, monitor, three recorder supervisors and
their three children. It requires at least 300 seconds of common AE45
coverage and replays AE41 attempts and AE42 receipts against each
producer's absolute counters. The first counter can be nonzero. A
source can be silent only when its counter history supports that result.
Check every unmatched charge, socket owner and change of process identity.
The per-source classes use the private source map's numeric IDs. The
rolling estimate includes history debits through their receipt time and
excludes unpriced calls. It covers only the selected interval. Inventory
other consumers of the same IP separately, including other machines.

The [archive sync service](../deploy/oasis/aleph-tx-flywheel.service)
can own TLS connections outside these eight producers. For a separate
socket survey, match each observed owner to its service cgroup and
executable inode at sampling time. Keep unmatched observations and
record gaps. A running timer, an overlapping service lifetime or a later
snapshot cannot establish earlier socket ownership. Even a confirmed
storage process does not establish the destination or prove the absence
of exchange traffic between samples. Keep these counts separate from
AE41 requests and from the exchange's billing evidence.

The maintenance reader also checks pending history counts outside the
first and last idle counters against the original AE41/AE42 order. These
checks cannot extend the measured interval. Inspect `peak_coverage`
and `modeled_peak_60s_covered` separately from the common interval totals.
Only complete rolling windows get that estimate. Preloaded requests do
not prove coverage before the first counter.

Exit 1 reports a readable maintenance sample with incomplete stop
evidence. Exit 2 rejects invalid, inconsistent or insufficient input.
Neither result authorizes a start. A stopped runner cannot supply an
order terminal, the independent stop clock or a 38-slot capacity trial.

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
   For each history attempt, preserve the AE41 source, sequence, time and
   venue and the AE42 receipt time and original row count. In a capture
   stream these are `seq`, `ns`, `venue`, `receipt_ns` and `history_rows`,
   with `weight=0` on the raw request. The merged trace uses
   `receipt_offset_ms` relative to the stop. A verified conservative billing
   bound counts the upper charge once whenever the attempt-to-receipt
   interval overlaps the inclusive 60-second window. Debits for different
   requests can occur at opposite ends of those intervals. Applying the
   same timing assumption to every request can understate the peak.
   The comparison includes simultaneous retries and missing tails.
   Independently verify idle sources, terminal counts, pending intents and
   the final sweep. The diagnostic CLI prints aggregates only. It cannot
   recreate a stop envelope or authorize a release.

#### History costs and isolated stop measurements

The [Arcus rate table](https://docs.arcus.xyz/api-reference/rate-limits.md)
charges `fundingRates` a base of 20 plus one unit per complete group of
20 returned rows. Count rows before filtering or deduplication. The variable
charge is applied after execution. For single order actions track the
subaccount pools separately from their zero IP weight. Published cancel-all
charges conflict. Arming or refreshing a scheduled cancellation draws from
the cancel pool and has separate quotas. Neither zero IP weight nor an
attempt count proves headroom. See the [429 stop analysis](PAIR_BASIS_E4_FENCE.md)
for the conflicting sources and the offline failed-stop diagnostic.

For each Arcus action pool, use `initial_available` from before the first
covered action. Include additional debits absent from the measured streams
once in `external_used` for the full observation interval. Deduct all
measured attempts, including pre-stop activity and residual reductions.
The v1 `window_ms` field remains required for compatibility. It grants
no refill. Account debits persist beyond the rolling IP minute.

For a point check, `order_pool_snapshot` in
[the capacity audit](../scripts/pair_basis_stop_capacity.py) verifies
the echoed account and signed usage of both pools. It ignores bonus
credits and requires an observation under 750 ms. After other assumed
debits, compare against 23 primaries, 24 actions with one residual, or
46 with one residual per slot. These bounds do not reserve quota,
predict shared IP availability or release a prior fence.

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

#### Read-only monitoring during a trading hold

Use `scripts/pair_basis_live_watch.py` only on the trusted monitor host
with the expected release. It reads the existing loopback status and
alert caches. A new connection requires all seven source timestamps to
advance. An alert on either read remains visible if the other read fails.
A working HTTP endpoint does not establish that the alert loop ran, or
that there are no open orders.

The local receiver in `scripts/pair_basis_watch_stream.py` accepts only
redacted fields over an approved IAP connection. It checks the frozen
observer digest, bounds a stalled upload or incomplete line and records
reconnections. The independent file reader in
`scripts/pair_basis_watch_health.py` marks a sample at least 55 seconds
old as unknown. Check its own `checked_at` first. An old health file
cannot attest to current coverage. A gap is never a clear signal.
Local observation depends on the login session, network and IAP access.
Neither helper changes any trading service or enables order placement.

**Investigating a Lighter Core exposure during a hold.** Compare the monitor
account with the registered public Core index inside the trusted environment.
Keep Robinhood Chain and other accounts separate. To check one nonzero Core
perpetual position, use the in-memory [ledger review](../scripts/lighter_exposure_review.py)
with the [synthetic example](../scripts/test_lighter_exposure_review.py).
The caller supplies a trusted cutoff in Unix milliseconds and parsed responses
from one authenticated scope. Collect account snapshots around the active
order list, market-specific inactive orders and descending trades. Supply
the matching market metadata. Reject duplicate JSON fields before decoding.
Do not log these inputs or use a trading runner to investigate.

The review checks the stable account watermark, empty active response and
owner-bound fills back to the last zero position. It validates older rows
on the supplied trade page. An unmatched filled order timestamped in seconds
requires matching earlier fills, with its entire second before the replayed
segment. An older millisecond timestamp must precede the first fill.
Market quantity, absolute quote amounts, exact average and sub-tick differences
are separate diagnostics. An empty response does not establish continuous
order coverage. Neither the source nor the complete history is authenticated
by this parser. To attribute an order to a strategy, independently match its
venue, account, market, order and trade identifiers to a retained session.
An unresolved exposure still blocks recovery.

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

### M51 `lean_pair_basis` operator runbook

The `lean_pair_basis` release profile builds the zero-Lighter multi-venue
`pair_basis_portfolio` binary (`TradeXYZ <-> Entropy` and
`Arcus <-> TradeXYZ`) without compiling `legacy-routes` or linking
`lighter-signer-linux-amd64.so`.

#### Build, validation and canary bring-up

```sh
# Offline zero-Lighter lean build and unit verification
cargo build --release --locked --no-default-features --bin pair_basis
cargo test --locked --no-default-features --lib pair_basis

# Route config validation and live account/quantization preflight
pair_basis --portfolio-check /etc/aleph-tx/pair_basis_portfolio.toml
pair_basis --portfolio-preflight /etc/aleph-tx/pair_basis_portfolio.toml \
  --env-optional /etc/aleph-tx/arcus_xyz_basis.env \
  --env-optional /etc/aleph-tx/pair_basis_portfolio.env

# Host preflight (validates RWA session_bands on pair_basis_portfolio.toml too)
python3 -S deploy/oasis/preflight_node.py --check
```

`pair_basis_portfolio` requires `[base.session_bands]` (`enabled = true`) or
per-slot `session_bands` on RWA equity pairs; `preflight_node.py` emits
`session_bands_disabled_for_rwa` listing any uncovered `pair_id`s.

#### Interpreting 3-state `HaltState`

Every `pair_basis_portfolio` snapshot emits an explicit monotonic `halt_state`
alongside legacy `defense_regime`:

| `halt_state` | Legacy `defense_regime` | Monitor alert | Meaning and operator action |
| --- | --- | --- | --- |
| `running` | `normal` | None | Normal two-venue trading and scheduled reconciliation. |
| `risk_flatten_allowed` | `halt` | `pair_basis_halt_risk_flatten` (`warning`) | Deterministic risk halt (e.g. UTC daily-loss guard, ADL risk breaker, consecutive step-error limit). New entries are blocked; proof-checked graceful shutdown flattening remains allowed. Inspect daily-loss / risk logs before restarting. |
| `uncertain_fail_closed` | `halt` | `pair_basis_halt_uncertain` (`critical`) | Uncertain dispatch outcome, unverified order receipt, or reconcile exhaustion. Automatic shutdown flattening is **blocked** fail-closed. Preserve journal and telemetry evidence, verify both venues independently, and use explicit operator `--portfolio-flatten-once` (and `--reconcile-journal` only when authorized) before restarting. |

#### USD residual, cycle PnL and alert telemetry endpoints

- **USD unhedged residual (`unhedged_residual_usd`, `worst_residual_pair_id`):**
  Portfolio snapshots sum per-pair `|inv_primary + inv_hedge| * mid_usd` rather
  than relying on mixed-unit base share counts across heterogeneous equities. If
  any unhedged slot lacks a valid finite reference mid, `unhedged_residual_usd`
  is omitted (`null` in SQLite) fail-closed while `worst_residual_pair_id` and
  legacy `confirmed_position` still identify the offending pair so alerting
  never masks an unpriced residual as `$0`.
- **Operational diagnostics:** Snapshots also record cumulative
  `residual_progress_resets`, worst-slot `arrival_rtt_ms`, and
  `step_size_drift_count` / `step_size_drift_warning` whenever live exchange
  `authoritative_step_size` diverges from the configured TOML `step_size`.
- **Structured cycle telemetry (`pair_basis_cycle`):** Every completed paired
  execution emits an additive `type = "pair_basis_cycle"` JSONL record
  (`pair_id`, `direction`, `qty`, `realized_edge_bps`, `net_edge_bps`,
  `est_net_cash_usd`, `first_avg_px`, `second_avg_px`, `exec_ms`,
  `orphan_unwound`) ingested into SQLite `pair_basis_cycles`. Legacy
  snapshot-only databases continue to fall back cleanly to `execution_source =
  "snapshots"` with unknown PnL.
- **Monitor endpoints (`deploy/oasis/monitor.py`):**
  - `GET /api/summary[?session=...]`: Returns `session.execution_source =
    "pair_basis_cycles"`, realized cycle PnL/volume/edge aggregates
    (`session.pair_basis_cycles`), `windows`, and M51 snapshot fields.
  - `GET /api/pair_basis_cycles[?session=...&limit=...&before=...]`: Returns
    newest-first completed cycle rows.
  - `GET /api/pnl?bucket=...[&session=...]`: Buckets cycle realized net cash
    PnL alongside portfolio equity curves.
  - `GET /api/alerts`: Returns active alerts, `heartbeat`, and redacted
    `webhook_health` (`state`, `last_attempt_ms`, `last_success_ms`,
    `last_failure_ms`, `consecutive_failures`, `last_error` without secret URL
    paths or tokens).

## Shared execution behavior across runners

The basis and turnover runners reuse the shared execution core with
route-specific admission. These behaviors apply to them and are not specific to
`lighter_inventory_mm`.

- **WebSocket-first writes.** Lighter and Hyperliquid order and cancel writes
  prefer the venue WebSocket session and fall back to REST
  (`src/exchanges/lighter/trading/ws_ext.rs`,
  `src/exchanges/hyperliquid/ws_exec.rs`). A shared `RestWafCircuitBreaker`
  trips on WAF or `405` responses and gates the REST path until it recovers.
- **Reconnects and worker exits.** The [WS transport](../crates/aleph-transport/src/ws_exec.rs)
  checks the session generation captured before waiting for queue capacity.
  A failed connection invalidates queued submissions and blocked producers.
  The worker reports a stale command as unsent even if it first reads the
  command after reconnecting. A planned rollover preserves eligible queued
  commands. A write with no definitive outcome still requires reconciliation.
  An aborted worker sets `worker_aborted` and the missing-event alarm
  `event_overflow`. Preserve reservations, reconcile open orders and replace
  the worker before relying on that transport again.
- **WS write timing.** The [per-lane metrics](../crates/aleph-transport/src/ws_exec.rs)
  cover completed frame writes. `capacity_wait_ns` ends at channel admission,
  `command_wait_ns` ends when the worker receives the command, `lane_wait_ns`
  ends at priority dispatch, and `encode_write_ns` ends after the socket write.
  These monotonic intervals travel with each command. The optional
  `ws_frame_dispatch` trace emits them together. Each `max_*` counter can
  come from a different frame. Keep the maxima separate. The seven-field
  transport trace still uses Unix time and records enqueue after capacity
  becomes available. Neither clock proves a venue acknowledgement or fill.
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
