<h1><img src="docs/assets/aleph-tx-hero.svg" width="1120" alt="AlephTX — execution and research infrastructure for perpetual markets"></h1>

The Go feeder publishes market snapshots and private order events to Rust over shared memory.
The execution runtime reserves exposure before sending orders and reconciles it against
venue evidence. A separate capture pipeline records when public market information
became available, so replay and post-trade analysis can use the appropriate event times.

[Quickstart](docs/QUICKSTART.md) · [Validate locally](#validate-locally) ·
[Trading and recovery](docs/LIVE_TRADING.md) · [Recording and replay](docs/PERP_RECORDING.md)

## Architecture

![AlephTX architecture. Live market and order events reach the Rust runners over shared memory. Sealed public captures feed causal replay and normalized analytics. Attribution joins public quotes with private fills.](docs/assets/aleph-tx-architecture.svg)

[Open the full-size architecture diagram](docs/assets/aleph-tx-architecture.svg)

**Market data.** The feeder reconstructs venue books and publishes best bid and offer
(BBO) through seqlocks, with top-five depth where supported. The supervised Lighter
tracker consumes a separate ordered ring of 128-byte V2 private events. A stream gap
or ring integrity alarm requires reconciliation. Symbol IDs, exchange slots, and
venue market IDs are distinct parts of the wire contract.
[Go writers](feeder/shm/) · [Rust readers](crates/aleph-shm/) ·
[ABI and publication rules](docs/DUAL_TRACK_IPC.md)

**Operating topology.** The Tokyo edge hosts the feeder, isolated public capture
services, and the loopback monitor. The lakehouse stores sealed recordings and
normalized data. The research workstation compiles tapes, runs experiments, and
joins private execution records to public quotes for attribution. The adapter
reference lists execution, live feed, and capture support by venue.
[Edge runbook](deploy/oasis/README.md) · [Lakehouse and workstation](docs/QUANT_DATA_LAKEHOUSE.md) ·
[Adapter reference](docs/CROSS_VENUE.md)

## Execution and recovery

![A pending cancel leaves the order's exposure reserved. The runner releases it after reconciling terminal venue evidence.](docs/assets/aleph-tx-exposure.svg)

**Admission before dispatch.** Routes using the shared execution core move an order
through `DraftIntent`, `RiskReservedIntent`, and `JournaledIntent` before sending it
to the venue. These Rust types enforce the order of the steps. The runtime expresses
prices and quantities in ticks and lots at this boundary. `PreTradeRiskPipeline`
checks the intent, and the route's write-ahead journal persists it before dispatch.
[Execution core](crates/aleph-exec/) · [Dispatch implementation](src/runtime/live_dispatch.rs)

**Exposure through uncertainty.** A working order can still fill while its cancel is
pending. `UnifiedOms` distinguishes gateway acceptance, pending cancels, and terminal
state. Releasing uncertain exposure requires authoritative terminal order evidence
and up-to-date position or fill evidence as required by the route. Two-venue recovery
requires reconciliation of both legs before clearing the active journal. Where
supported, venue-side cancel leases provide protection if the runner stops renewing.
[Order management](crates/aleph-exec/src/oms/) · [Execution journal](crates/aleph-exec/src/journal/) ·
[Recovery procedure](docs/LIVE_TRADING.md#execution-and-recovery)

**Runner boundaries.** The supervised Lighter runner uses its own order tracker,
session supervision, and hedge recovery path. It supports inventory-neutral quoting
and a Lighter Core mode that hedges confirmed inventory with protected Hyperliquid
immediate-or-cancel (IOC) orders. The basis and turnover runners — Arcus × `xyz:`
(`arcus_xyz_basis`), Entropy or TradeXYZ × Lighter (`entropy_lighter_basis`),
Arcus × Lighter Core (`arcus_lighter_basis`), Arcus turnover (`arcus_rh_turnover`),
and the exchange-agnostic single-pair and portfolio basis CLI (`pair_basis`:
`--check`, `--probe`, `--shadow`, `--canary-preflight`, `--canary`, `--flatten-once`,
`--portfolio-check`, `--portfolio-shadow`, `--portfolio-preflight`,
`--portfolio-canary`, `--portfolio-flatten-once`, `--matrix`) — use the shared
dispatch and journal primitives with route-specific preflight, reconciliation,
explicit state-directory recovery, and WebSocket-first venue writes. The shadow
runner replays research tracks without credentials.
[Lighter entry point](src/bin/lighter_inventory_mm.rs) ·
[Pair-basis entry point](src/bin/pair_basis.rs) · [Live hedge](src/live_hedge.rs) ·
[Route implementations](src/runtime/runners/) ·
[Shared execution core](crates/aleph-exec/src/lib.rs)

**Audit and observability.** A bounded channel moves telemetry writes off the
execution path and counts dropped records. The monitor ingests session records
into SQLite for the console. The recovery audit is read-only. Exact fee attribution
requires reconciled coverage for the fills being attributed.
[Telemetry writer](src/telemetry_sink.rs) · [Recovery audit](src/live_hedge/audit.rs) ·
[Fee evidence](docs/LIVE_TRADING.md#bind-and-measure-fee-evidence)

## Capture, replay, and research

The recorder keeps venue source time distinct from `received_at_ms` and
`available_at_ms`, when the collector received an event and when it became available
for a decision. Rolling capture seals completed raw files with SHA-256 manifests and
quarantines interrupted windows. The lakehouse normalizes books, public trades, and
funding observations into Parquet. `cross_venue perp-compile` converts recorded
events to replay frames and admits observations by their recorded availability time.
[Recorder](feeder/cmd/perp-capture/) · [Rolling runner](scripts/perp_rolling_runner.py) ·
[Normalizer](scripts/quant_lakehouse.py) · [Replay compiler](src/capture.rs)

The maker-first simulator advances passive queues with eligible public trade prints,
models order and cancel latency, and hedges confirmed fills. Post-trade attribution
uses time-aligned public quotes and private fill evidence to calculate markouts.
[Maker-first replay](docs/PERP_RELATIVE_VALUE.md#maker-first-replay) ·
[Attribution](scripts/live_attribution.py)

Research runs three independent programs with separate configurations, capital and
loss budgets, execution state, and ledgers.

| Program | What it measures |
| --- | --- |
| **Quant profit** | Net cash PnL after fees, drawdown, and fill-conditioned markouts for passive quoting. |
| **Hedge arbitrage** | Matched two-leg basis or funding economics, including execution costs and residual exposure. |
| **Incentive turnover** | Cash cost and risk alongside target, candidate, and confirmed eligible volume. Unredeemed points carry zero assumed cash value. |

Validation uses a continuous **10-hour decision window**. Inventory and cash carry
across file shards, and warm-up and terminal drain are reported separately. Strategy
parameters and data splits are frozen before sealed evaluation. Synthetic and
historical diagnostics support development. The sealed gateway verifies the
preregistered manifest and records its use in a one-shot evaluation ledger. It also
admits a manifest of several windows; each window is an independent session with
inventory, equity and budgets reset, so a multi-window aggregate stays diagnostic and
is not a continuous ten-hour session.
[Research contract](docs/INDEPENDENT_STRATEGY_RESEARCH.md) ·
[Ten-hour protocol](docs/TEN_HOUR_RESEARCH.md) · [Data-source registry](docs/RESEARCH_DATA_SOURCES.md) ·
[Sealed evaluation gateway](scripts/aleph_sealed_eval_gateway.py)

## Validate locally

The repository pins Rust and Go in [rust-toolchain.toml](rust-toolchain.toml) and
[feeder/go.mod](feeder/go.mod). Run the examples from the repository root. The
profile check validates configuration without credentials, a feeder, or order
submission. The replay fixtures cover reconciliation after an uncertain hedge
acknowledgment and a two-leg funding carry scenario.

```sh
make trade MODE=check CONFIG=config.example.toml
cargo build --locked --release --bin cross_venue
target/release/cross_venue hedge-replay examples/hedge_replay.json
target/release/cross_venue perp-replay examples/crypto_funding_paper.json
target/release/cross_venue dst-sim --seed 42
```

Run `make test` for the Rust, Go, and research suites. Use `make test-python`
for the monitor and `make dashboard-build` to type-check, lint, test and build
the [trading console](deploy/oasis/README.md#trading-console). The suites cover
[deterministic execution faults](tests/dst_chaos_sim.rs),
[shared-kernel replay parity](tests/integration/same_kernel_golden_parity.rs), and
[shared-memory layout and publication](feeder/shm/shm_test.go).
[CI workflow](.github/workflows/ci.yml) · [Build targets](Makefile)

To observe decisions on current books, use the Lighter runner's read-only shadow
mode. Live operation requires explicit authorization and follows the route's preflight,
launch, and shutdown procedures. The native Lighter signer and supervised live
workflow target x86-64 Linux.
[Shadow and live modes](docs/LIVE_TRADING.md#start-and-stop) ·
[Canary readiness](docs/archive/plans/ARCUS_TURNOVER_LIVE_CANARY_READINESS_2026_11_27.md)

## Code map

| Area | Entry points |
| --- | --- |
| Wire formats and feed | [Go feeder](feeder/) · [Domain types](crates/aleph-domain/) · [ABI types](crates/aleph-abi/) · [Shared-memory readers](crates/aleph-shm/) |
| Order execution | [Execution core](crates/aleph-exec/) · [Runtime and venue gateways](src/runtime/) · [Venue adapters](src/exchanges/) |
| Strategies and replay | [Strategy implementations](src/strategy/) · [Replay CLI](src/bin/cross_venue.rs) · [Shadow CLI](src/bin/track01_track02_shadow.rs) · [Synthetic examples](examples/) |
| Research and operations | [Research library](alephtx_research/) · [Experiment runner](scripts/quant_research_runner.py) · [Adversarial checks](scripts/quant_breaker_suite.py) · [Deployment and monitor](deploy/oasis/) · [Dashboard](dashboard/) |

Keep credentials, private profiles, and raw account records outside Git.
[Engineering rules](AGENTS.md#sensitive-data-and-git) · [MIT License](LICENSE)
