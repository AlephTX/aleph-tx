---
description: Active trading and research strategies - Lighter inventory-neutral MM and causal two-leg relative-value replay
alwaysApply: true
---

# src/strategy/

> Active supervised quoting (`inventory_neutral_mm`), isolated three-track research/execution primitives (`quant_alpha_v2`, `track02_allocator`, `track03_shield`, `track_shadow`), and causal cross-venue paper replay (`sequential_basis`, `basis_core`, `basis_replay`, `relative_value/`, `cross_venue`, `matched_settlement`). Legacy v3 strategies were removed in v5 (preserved in Git history).

## Key Modules

| Path | Description |
|------|-------------|
| `mod.rs` | Common `Strategy` trait (`on_bbo_update`, `on_idle`, `on_shutdown`) |
| `inventory_neutral_mm.rs` | Production Lighter market maker (frozen contract): external fair-value anchor (Hyperliquid + Binance median with causal EWMA basis), A-S spread + quote hysteresis, directional markout/order-flow/cross-market reserves, bilateral `OrderTracker` accounting, and persistent daily loss guard |
| `quant_alpha_v2.rs` | Track 01 (`01_quant_profit`) volatility-normalized signal, sector residual filter, and monotonic toxicity classifier |
| `track02_allocator.rs` | Track 02 (`02_hedge_arbitrage`) edge-per-quota margin allocator (1.5× off-hours IMR & per-symbol shared cap), L2 depth clip sizer, hybrid hedge planner, and funding carry exit logic |
| `track03_shield/` & `track_shadow.rs` | Track 03 (`03_incentive_turnover`) pending-cancel queue, per-venue causal lead-venue cancel shield, decoupled Lagrangian turnover controller, and `cancel_delay_ms` / in-flight toxic-fill shadow simulator |
| `sequential_basis.rs` & `basis_core.rs` | Track 02 sequential multi-venue basis state machine and shared `basis-portfolio-replay` core |
| `relative_value/` | Causal two-leg paper execution engine (`pair_hedge`, maker-first queue simulation, `turnover` cost-budget & posture controls, exact cash/fee reconciliation, and cancel-window attribution) |
| `cross_venue.rs` & `matched_settlement.rs` | Cross-venue spread, carry, instrument equivalence, and settlement-domain (`USDG` vs `USDC`) checks |

## Key Design Invariants

- **Direct Execution (No Boomerang)**: `InventoryNeutralMM` signs and dispatches orders directly from Rust while consuming 64-byte BBO, depth, and 128-byte V2 private events from shared memory.
- **Three-Scenario Non-Subsidy Contract**: Quant profit, hedge arbitrage, and incentive turnover use separate configurations, state, capital/loss budgets, and ledgers (`[deployment]` STP & subaccount isolation in `src/config.rs`).
- **Causal Replay Fidelity**: `relative_value` advances state strictly by local receipt/availability time (`available_at_ms`), never backdating delayed feeds or valuing unconfirmed venue points above zero.
