# `entropy_lighter_basis` Runbook (`Entropy io:/xyz: HIP-3 <-> Lighter Core`)

Current status: **`HOLD` across all three tracks**. Keep `dry_run = true` and `live_enabled = false` in committed profiles (`config.entropy_lighter_basis.example.toml` and `config.trade_xyz_lighter_basis.example.toml`). Do not enable `--canary` without explicit live promotion sign-off after untouched `W41–W43` holdout validation.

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
| `--shadow` | `cargo run --release --locked --bin entropy_lighter_basis -- --shadow config.entropy_lighter_basis.example.toml --duration-secs 60` | None / Public REST | Zero-credential read-only shadow loop. **Latency caveat**: REST polling has ~170 ms median RTT and does NOT exercise Tokyo SHM `< 50 ms` first-leg latency regimes; use compiled SHM capture replay (`cross_venue`) for economic latency evaluation. |
| `--canary-preflight` | `entropy_lighter_basis --canary-preflight <cfg.toml> --env <env_file>` | Read-only live account checks | Verifies clean `ExecutionJournal`, HL agent, `growthMode`, Lighter `account_type = 0` (`Standard`), L1 isolation, zero open orders, zero residual positions on both venues, and fresh SHM snapshots (`feeder_receipt_ms`). |
| `--canary` | `entropy_lighter_basis --canary <cfg.toml> --env <env_file> --confirm-live-canary` | Live trading (GATED) | Requires `dry_run = false`, `live_enabled = true`, non-empty `kill_switch_path`, non-empty `[lighter_budget].shared_quota_dir`, valid `[portfolio_cap]`, and `--confirm-live-canary`. |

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

## 4. Emergency Kill Switch, Cancel Semantics & Restart Barrier

- **Kill Switch (`kill_switch_path`, e.g. `state/KILL_SWITCH`)**:
  - Creating the kill-switch file halts new entries, cancels resting Lighter orders, disarms Hyperliquid's dead-man's switch, and attempts reduce-only IOC flatten for any non-zero position on either leg.
  - The kill-switch path **never** writes `CleanShutdown` and always exits non-zero so `ShutdownUnverified` is appended to `ExecutionJournal`, preventing unattended restarts until manually reconciled.
- **SIGTERM Shutdown**:
  - Runs the same cancel/flatten verification (`shutdown_flatten_if_needed`) and writes `CleanShutdown` **only** when both legs are confirmed flat (`|inv| <= 1e-4`), `unresolved_active_orders == 0`, and zero cancel/flatten errors occurred. Otherwise it appends `ShutdownUnverified` and fails closed.
- **Venue Cancel Semantics**:
  - Hyperliquid legs in `entropy_lighter_basis` submit IOC orders only and never arm `schedule_cancel(Some(..))`. Calling `hl_trading.schedule_cancel(None)` disarms any prior HL dead-man's timer rather than cancelling resting orders.
  - Lighter Core calls `lighter_trading.cancel_all()` to clear any resting orders.
