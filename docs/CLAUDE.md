---
description: Reference documentation - architecture guides, optimization, quickstart, code patterns
alwaysApply: true
---

# docs/

Use the [root README](../README.md) for current entry points and
[AGENTS.md](../AGENTS.md) for repository-wide engineering rules. Use the
owning runbook for operations.

## Key Files

| File | Description |
|------|-------------|
| LIVE_TRADING.md | Supervised Lighter and Hyperliquid operation, shutdown, and recovery |
| PERP_RECORDING.md and PERP_RELATIVE_VALUE.md | Public market capture and offline paper replay (`basis-portfolio-replay` & `maker-first`) |
| QUICKSTART.md and CONFIGURATION.md | Offline quickstart and current profile contract |
| DUAL_TRACK_IPC.md | Shared-memory data paths, 12-slot matrix ABI, and 128B V2 event recovery |
| QUICK_REFERENCE.md | Execution invariants and full CI/hygiene verification commands |
| RESEARCH_DATA_SOURCES.md and QUANT_DATA_LAKEHOUSE.md | Durable public archive registry and 3-tier Medallion data lakehouse pipeline |
| INDEPENDENT_STRATEGY_RESEARCH.md and TEN_HOUR_RESEARCH.md | Isolated 3-scenario research contract and continuous 10-hour validation protocol |
| ARCUS_XYZ_BASIS_RUNBOOK.md and ENTROPY_LIGHTER_BASIS_RUNBOOK.md | Track 02 cross-venue basis operational runbooks |
| VENUE_AGNOSTIC_EXECUTION_INFRA_DESIGN_2026_11_28.md and OSS_QUANT_STACK_AND_AGENT_DESK_DEEP_RESEARCH_2026_12_02.md | Layer 3 execution architecture and open-source quant / AI-native engineering benchmarks |
| ALEPHTX_2_0_UPGRADE_BLUEPRINT_2026_12_02.md | AlephTX 2.0 4-phase engineering & governance upgrade blueprint (workspace, same-kernel `VenueGateway<C: Clock>`, gateway hardening, DST) |
| W41_W43_PORTFOLIO_CAP_SEMANTICS_ADDENDUM_2026_12_02.md | Frozen `W41–W43` shared portfolio margin cap and latency semantics |
| archive/ | Preserved early stage baseline notes referenced by the data-source registry (`archive/README.md`) |
