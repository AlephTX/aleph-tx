# `entropy_lighter_basis` Runbook (`Entropy io:/xyz: HIP-3 <-> Lighter Core`)

Current status: **`HOLD` across all three tracks**. Keep `dry_run = true` and `live_enabled = false` in committed profiles (`config.entropy_lighter_basis.example.toml` and `config.trade_xyz_lighter_basis.example.toml`). Do not enable `--canary` without explicit live promotion sign-off after untouched `W41–W43` holdout validation. `--hl-latency-probe` is the one exception: it submits and cancels real Hyperliquid orders even when the profile keeps `dry_run = true` and `live_enabled = false`, and its only authorization gate is `--confirm-live-canary`, so it requires the same explicit live authorization as `--canary`.

## Session telemetry

When `ALEPH_TELEMETRY_DIR` is configured, the live runner records its session, accepted account observations and a final telemetry marker. Entropy and TradeXYZ sessions have distinct route IDs. Confirmed positions, per-leg equity availability, unit attribution and missing fill-ledger semantics are documented in the [monitor runbook](../deploy/oasis/README.md#telemetry-retention-and-history).

## 1. Architecture & Strategy Invariants

- **Binary**: [`src/bin/entropy_lighter_basis.rs`](../src/bin/entropy_lighter_basis.rs) running [`SequentialBasisEngine`](../src/strategy/sequential_basis.rs).
- **Execution Mode**: Fixed `execution_mode = "sequential_bounded"` with `first_leg = "entropy"` and `dynamic_leg_switching = false` (fires the thinner/lagging `io:` or `xyz:` HIP-3 leg via IOC first, then hedges confirmed fills onto Lighter Core Standard).
- **Fee Gate**: `enforce_roundtrip_fee_gate = true` accounts all 4 legs without rebates (Entropy/TradeXYZ HIP-3 `growthMode` `0.90 bps` taker per leg; Lighter Core Standard `0/0 bps`).
- **Session & Risk Controls**:
  - Optional `[session_bands]` distinguishing `us_rth` and `non_rth` entry/exit/slippage hurdles.
  - `100 ms` bounded protective orphan unwind (`[orphan_unwind]`).
  - Live HIP-3 `growthMode = "enabled"`, `deployerFeeScale <= max_hl_deployer_fee_scale`, delisting check, `CorporateActionGuard`, and isolated Lighter L1 address preflight (`require_isolated_lighter_address = true`).

## 2. Operating Modes

| Mode | Command | Credentials / Network | Notes |
| --- | --- | --- | --- |
| `--check` | `cargo run --release --locked --bin entropy_lighter_basis -- --check config.entropy_lighter_basis.example.toml` | None / Offline | Validates TOML bounds, fee gate, `kill_switch_path`, `[lighter_budget]`, and `[portfolio_cap]`. |
| `--shadow` | `cargo run --release --locked --bin entropy_lighter_basis -- --shadow config.entropy_lighter_basis.example.toml --duration-secs 60 [--telemetry-out <path>]` | None / Public REST | Zero-credential read-only shadow loop. **Latency caveat**: REST polling has ~170 ms median RTT and does NOT exercise Tokyo SHM `< 50 ms` first-leg latency regimes; use compiled SHM capture replay (`cross_venue`) for economic latency evaluation. |
| `--canary-preflight` | `entropy_lighter_basis --canary-preflight <cfg.toml> --env <env_file>` | Read-only live account checks | Verifies clean `ExecutionJournal`, HL agent, `growthMode`, Lighter `account_type = 0` (`Standard`), L1 isolation, zero open orders, zero residual positions on both venues, and fresh SHM snapshots (`feeder_receipt_ms`). |
| `--canary` | `entropy_lighter_basis --canary <cfg.toml> --env <env_file> --confirm-live-canary` | Live trading (GATED) | Requires `dry_run = false`, `live_enabled = true`, non-empty `kill_switch_path`, non-empty `[lighter_budget].shared_quota_dir`, valid `[portfolio_cap]`, and `--confirm-live-canary`. |
| `--flatten-once` | `entropy_lighter_basis --flatten-once <cfg.toml> --env <env_file> --confirm-live-canary` | Live trading (GATED) | One authorized flatten pass under the same gates as `--canary`. |
| `--hl-latency-probe` | `entropy_lighter_basis --hl-latency-probe <cfg.toml> --env <env_file> --confirm-live-canary [--shots N] [--interval-ms N] [--set-abstraction MODE] [--revert-abstraction] [--out <path>]` | Live Hyperliquid orders (GATED) | Zero-crossing ALO latency probe. `--shots` defaults to `200` and must stay in `1..=500`; `--interval-ms` defaults to `250` and must stay in `50..=5000`. |

`--hl-latency-probe` details:

- It places a limit buy about 15% below the best bid, strictly below it, targeting `$11.50` notional, and cancels immediately through `CancelByCloidAction::with_fast(true)`. Any `Filled` status aborts the probe.
- It takes the journal process lock (`<journal_path>.lock`), validates the Hyperliquid agent against the master address, and refuses to start while `cfg.hl_coin` has open orders. It touches Hyperliquid only; the Lighter leg is not used. Orders route to `HYPERLIQUID_VAULT_ADDRESS` when set, otherwise to the master account.
- `--set-abstraction` accepts `disabled` / `standard` (`i`), `unifiedAccount` (`u`) and `portfolioMargin` (`p`). A switch requires zero perpetual positions on both the main and `cfg.hl_dex` accounts and zero open orders; afterwards it waits `500 ms` and re-reads the dex account value, and an absent or sub-`$15` value triggers a best-effort rollback and an `aborted_margin_isolated` stop. `--revert-abstraction` restores the previous mode only when a switch actually happened.
- `--out` receives one appended JSONL record per shot; the final report goes to standard output. Cleanup cancels any remaining probe orders in batches of 100 with the fast flag.

Live and canary execution is WebSocket-first (`ws_first_execution`, default `true`)
with a WAF-gated REST fallback; only the read-only shadow loop polls public REST.

## 3. Cross-Process Limits (`flock`)

When running multiple single-symbol `entropy_lighter_basis` processes on the same L1 / host:

1. **`[lighter_budget].shared_quota_dir`**:
   - Stores `lighter_rest.qta`, `lighter_create.qta`, `lighter_cancel.qta`, and `lighter_modify.qta`.
   - Enforces Lighter Core Standard's `60 REST/60s` and independent `40/40/40 per 60s` Create/Cancel/Modify caps atomically across processes (`LighterStandardBudget::try_admit_and_record_tx`).
   - Exempt exit/cancel intents (`ReduceOnlyExit`, `EmergencyHedge`, `Cancel`) are never starved while still debiting shared headroom.
2. **`[portfolio_cap]` (`ledger_path` + `max_gross_notional_usd`)**:
   - Shares an `flock`-protected JSON ledger (`SharedPortfolioGrossLedger`, default `$500.0` portfolio gross cap across processes).
   - Every non-`reduce_only` `DispatchLeg1` calls `try_reserve_entry` for worst-case paired notional (`2 * qty * px`) before order dispatch; reduce-only exits bypass the entry gate.
   - Fails closed across process crashes until a restarting process passes clean on-exchange zero-position preflight and resets its slot via `sync_slot_gross`.

Implementation shortfall reports retain the first-leg fill, the cumulative hedge and unwind quantities, and their quantity-weighted prices across retries. A missing price on any component keeps that aggregate price unknown. The reports use configured fee rates. For fills, `fee_source = "configured_rate"` identifies the estimate and `fee_unknown = true` indicates that the venue-paid amount is unknown. The runner does not reconcile funding cash flows and records `funding_reconciled = false`.

The `track02_order_latency` event identifies the network, venue and time in force.
Its monotonic durations are nanoseconds. For WebSocket orders, `signed_to_submit_ns`
ends on the transport’s socket-write event and `submit_to_ack_ns` ends on a correlated
venue reply. HTTP submits omit both durations because the client exposes no
socket-write timestamp. A validated HTTP receipt supplies the acknowledgement. `ack_to_terminal_ns` covers subsequent terminal evidence and
its local journal write. Missing stages are omitted, including the terminal
duration when reconciliation fails. Count attempts and missing acknowledgements
alongside per-venue quantiles. Matching-engine arrival and one-way latency
require independent evidence.

Post-fill markouts use the terminal order's volume-weighted fill price. The
250, 500 and 1,000 ms windows start at the last constituent trade when private
fill evidence covers the full quantity, side and order identity. Hyperliquid
supplies per-trade `time`. Lighter supplies `transaction_time` in milliseconds
or microseconds. Seconds-only, incomplete, disputed or unavailable evidence
uses the local confirmation clock, recorded as `fill_ms_source = "local"`.
Compare coverage and markouts by clock source.

Each leg needs a two-sided book with positive depth and a venue publication at
or after the horizon. Receipt and observation must also fit the window. A
missing Lighter venue clock on the REST fallback leaves that leg's markout
empty. A valid primary-leg mark can still be recorded. Missing or late labels
count against coverage when comparing routes.

If the Lighter private event channel closes, new entries wait for reconciliation.
A venue rejection with code `21104` also invalidates that signing key's cached
nonce. Repeated reports of the rejected nonce leave the key waiting. An
independently validated, different REST `nextNonce` or an advancing private
watermark can resume signing. The rejection is tracked for the current process.
If an earlier send may have reached the venue, a rejected retry leaves the
original order unresolved. A lower REST cursor preserves the signed intent for
that nonce. A batch rejection also leaves each member pending until reconciled.

## 4. Emergency Kill Switch, Cancel Semantics & Restart Barrier

- **Kill Switch (`kill_switch_path`, e.g. `state/KILL_SWITCH`)**:
  - Creating the kill-switch file halts entries, cancels owned venue orders, and attempts a reduce-only IOC flatten for tradable residual inventory.
  - The kill-switch path **never** writes `CleanShutdown` and always exits non-zero so `ShutdownUnverified` is appended to `ExecutionJournal`, preventing unattended restarts until manually reconciled.
- **SIGTERM Shutdown**:
  - Runs the same cancel/flatten verification (`shutdown_flatten_if_needed`) and writes `CleanShutdown` **only** when both legs are confirmed flat (`|inv| <= min(lot_size / 2, 1e-4)` on each venue), `unresolved_active_orders == 0`, and zero cancel/flatten errors occurred. Otherwise it appends `ShutdownUnverified` and fails closed. Shutdown reconciliation polls through the shared bounded-lag primitives (`src/runtime/reconcile_lag.rs`), which remove single-shot false positives from venue propagation lag without weakening terminal verification.
- **Entry order lifetime.** Both venues require IOC for risk-increasing live entries on this shared-account route. Keep `track02_extensions.leg1_passive_wait_ms = 0`. A positive value fails the offline configuration check and canary preflight. An unexpected resting entry also fails risk admission before journal reservation or network submission. Protective exits, emergency hedges and owned-order cancellation remain available. Use same-kernel replay for resting-order experiments. A positive `leg1_passive_exit_wait_ms` applies only to a protective first-leg exit. The shadow runner models immediate fills and rejects either passive mode.
- Hyperliquid `expiresAfter` bounds acceptance of a signed action. An accepted ALO can rest after that deadline. A server-side `scheduleCancel` would cancel every open order on the account, including sibling strategies' orders. The shared-account runner uses scoped cancellation for its own orders. [Hyperliquid exchange API](https://hyperliquid.gitbook.io/hyperliquid-docs/for-developers/api/exchange-endpoint)
- **Venue Cancel Semantics**:
  - Hyperliquid shutdown cancels the exact CLOIDs of locally tracked orders, including uncertain ALO submissions absent from the first open-order snapshot. Resting orders discovered on the venue must match the market and an outstanding local identity. The account-wide dead-man timer remains under the control of the process that armed it.
  - The runner starts from verified flat venues and maintains its own signed inventory from confirmed submissions and terminal reconciliation. A stale account refresh pauses new entries until freshness is restored. A fresh position that disagrees with local fills halts the runner. Shutdown uses a fresh venue snapshot, reduces at most the same-direction quantity attributable to this runner, and retains the restart barrier when unowned exposure or locally attributed residuals remain. A dedicated subaccount prevents other strategies from changing the net position during execution.
  - Lighter shutdown cancels order indices matched by account, market and the client order index recorded for the local reservation. Other active orders in this market prevent clean shutdown. A journal intent without terminal evidence also blocks restart.
