# Historical Stage & Audit Archive (`docs/archive/`)

This folder preserves point-in-time engineering audits and intermediate Taiwan (`~50 ms`) stage reviews whose durable invariants and research conclusions have been promoted into active runbooks and synthesis reports. It also holds the closed 2026-11-20 research lines: every one of those variants was rejected or switched off by default, and the files remain the negative-result record for switches that still exist in the replay code. Superseded plans and external research digests live here as well.

## Archived Reports

| File | Original Scope | Active Superseding Reference |
| --- | --- | --- |
| [BASIS_RISK_SELECTION_2026_11_14.md](BASIS_RISK_SELECTION_2026_11_14.md) | 48-arm RH/Core entry-only basis-risk reserve selection | [INDEPENDENT_STRATEGY_RESEARCH.md](../INDEPENDENT_STRATEGY_RESEARCH.md) |
| [INDEPENDENT_RESEARCH_REVIEW_2026_11_14.md](INDEPENDENT_RESEARCH_REVIEW_2026_11_14.md) | Follow-up basis distribution & Binance attribution review | [INDEPENDENT_STRATEGY_RESEARCH.md](../INDEPENDENT_STRATEGY_RESEARCH.md) · [RESEARCH_PROGRESS_2026_11_14.md](RESEARCH_PROGRESS_2026_11_14.md) |
| [EXECUTION_CLOCK_REVIEW_2026_11_14.md](EXECUTION_CLOCK_REVIEW_2026_11_14.md) | Cancel-window attribution and exact cash-ledger reconciliation patch review | [RESEARCH_PROGRESS_2026_11_14.md](RESEARCH_PROGRESS_2026_11_14.md) · [TOKYO_RESEARCH_AND_EXECUTION_TODO.md](../TOKYO_RESEARCH_AND_EXECUTION_TODO.md) |
| [PRIORITY_VENUE_RESEARCH_DESIGN_2026_11_14.md](PRIORITY_VENUE_RESEARCH_DESIGN_2026_11_14.md) | Early priority-venue test protocol and execution sequencing design | [INDEPENDENT_STRATEGY_RESEARCH.md](../INDEPENDENT_STRATEGY_RESEARCH.md) · [TOKYO_RESEARCH_AND_EXECUTION_TODO.md](../TOKYO_RESEARCH_AND_EXECUTION_TODO.md) |
| [SPRINT8_FEASIBILITY_BOUNDARIES_QUEUE_SENSITIVITY_AND_CARRY_PIVOT_2026_11_18.md](SPRINT8_FEASIBILITY_BOUNDARIES_QUEUE_SENSITIVITY_AND_CARRY_PIVOT_2026_11_18.md) | Sprint 8 feasibility recalibration, overhead decomposition, and carry/MM pivot | [LIVE_PROFITABILITY_MASTERPLAN_2026_11_18.md](LIVE_PROFITABILITY_MASTERPLAN_2026_11_18.md) |
| [SPRINT9_MARKOUT_CALIBRATION_PASSIVE_CARRY_AND_DSR_AUDIT_2026_11_19.md](SPRINT9_MARKOUT_CALIBRATION_PASSIVE_CARRY_AND_DSR_AUDIT_2026_11_19.md) | Sprint 9 markout calibration, passive carry, and DSR/PBO audit delivery | [LIVE_PROFITABILITY_MASTERPLAN_2026_11_18.md](LIVE_PROFITABILITY_MASTERPLAN_2026_11_18.md) |
| [STRATEGY_RESEARCH_2026_11_13.md](STRATEGY_RESEARCH_2026_11_13.md) | Early finite-latency `$500–$1,000` scoping note | [FIFTY_MS_STRATEGY_RESEARCH_2026_11_14.md](../FIFTY_MS_STRATEGY_RESEARCH_2026_11_14.md) |

## Closed 2026-11-20 Research Lines

| File | Original Scope | Active Superseding Reference |
| --- | --- | --- |
| [ANT_CAMPAIGN_REVIEW_AND_48H_PLAN_2026_11_20.md](ANT_CAMPAIGN_REVIEW_AND_48H_PLAN_2026_11_20.md) | Arcus `ANT-USD` activity review and 48-hour implementation plan | [CROSS_VENUE.md](../CROSS_VENUE.md) · [ARCUS_XYZ_BASIS_RUNBOOK.md](../ARCUS_XYZ_BASIS_RUNBOOK.md) |
| [ANT_CONTINUOUS_INVENTORY_AND_QUEUE_COVERAGE_2026_11_20.md](ANT_CONTINUOUS_INVENTORY_AND_QUEUE_COVERAGE_2026_11_20.md) | Continuous maker inventory and queue-coverage model | [PERP_RELATIVE_VALUE.md](../PERP_RELATIVE_VALUE.md) · [RESEARCH_DATA_SOURCES.md](../RESEARCH_DATA_SOURCES.md) |
| [ANT_PROFIT_AND_TURNOVER_FRONTIER_2026_11_20.md](ANT_PROFIT_AND_TURNOVER_FRONTIER_2026_11_20.md) | Fee and inventory-hedge lower-bound cost frontier | [RESEARCH_DATA_SOURCES.md](../RESEARCH_DATA_SOURCES.md) |
| [BOUND_BREACH_LINKAGE_AND_GUARD_2026_11_20.md](BOUND_BREACH_LINKAGE_AND_GUARD_2026_11_20.md) | Quote-constraint linkage and the rejected `0.7 bp` bound-breach guard | [PERP_RELATIVE_VALUE.md](../PERP_RELATIVE_VALUE.md) (`diagnose_quote_fill_linkage`) |
| [INVENTORY_CYCLE_CASH_ATTRIBUTION_2026_11_20.md](INVENTORY_CYCLE_CASH_ATTRIBUTION_2026_11_20.md) | Full inventory-cycle cash attribution for the rejected variant | [PERP_RELATIVE_VALUE.md](../PERP_RELATIVE_VALUE.md) (`diagnose_inventory_cycles`) |
| [PAIRED_CASH_EXIT_AUDIT_2026_11_20.md](PAIRED_CASH_EXIT_AUDIT_2026_11_20.md) | Paired break-even quote to complete exit; variant not promoted, default off | [PERP_RELATIVE_VALUE.md](../PERP_RELATIVE_VALUE.md) (`paired_cash_exit`) |
| [RESIDUAL_SIGNAL_AND_CASH_FEASIBILITY_2026_11_20.md](RESIDUAL_SIGNAL_AND_CASH_FEASIBILITY_2026_11_20.md) | Residual ranking and three-scenario cash feasibility; rejected | [RESEARCH_DATA_SOURCES.md](../RESEARCH_DATA_SOURCES.md) · [causal_residual_signal.py](../../scripts/archive/causal_residual_signal.py) |
| [SHORT_HORIZON_FORECAST_AUDIT_2026_11_20.md](SHORT_HORIZON_FORECAST_AUDIT_2026_11_20.md) | Short-horizon forecast acceptance audit; model stopped | [RESEARCH_DATA_SOURCES.md](../RESEARCH_DATA_SOURCES.md) · [causal_book_forecast.py](../../scripts/archive/causal_book_forecast.py) |
| [TRADE_DELIVERY_CLOCK_LINEAGE_2026_11_20.md](TRADE_DELIVERY_CLOCK_LINEAGE_2026_11_20.md) | Public trade delivery tail and frozen-replay source lineage | [PERP_RELATIVE_VALUE.md](../PERP_RELATIVE_VALUE.md) |
| [RESEARCH_SYNTHESIS_AND_QUOTE_CONSTRAINTS_2026_11_20.md](RESEARCH_SYNTHESIS_AND_QUOTE_CONSTRAINTS_2026_11_20.md) | Two-report verification and quote-constraint diagnostics | [RESEARCH_DATA_SOURCES.md](../RESEARCH_DATA_SOURCES.md) |

## Superseded Plans and External Research Digests

| File | Original Scope | Active Superseding Reference |
| --- | --- | --- |
| [ALEPHTX_2_0_UPGRADE_BLUEPRINT_2026_12_02.md](ALEPHTX_2_0_UPGRADE_BLUEPRINT_2026_12_02.md) | 2.0 engineering and governance blueprint (baseline `49f03d5`); the Step 1 crate split has landed | [INDEPENDENT_STRATEGY_RESEARCH.md](../INDEPENDENT_STRATEGY_RESEARCH.md) · [AGENTS.md](../../AGENTS.md) |
| [OSS_QUANT_STACK_AND_AGENT_DESK_DEEP_RESEARCH_2026_12_02.md](OSS_QUANT_STACK_AND_AGENT_DESK_DEEP_RESEARCH_2026_12_02.md) | Open-source quant stack survey and adversarial research-desk proposals | [quant_breaker_suite.py](../../scripts/quant_breaker_suite.py) · [quant_tearsheet.py](../../scripts/quant_tearsheet.py) · [dead_hypothesis_gate.py](../../scripts/dead_hypothesis_gate.py) |
| [DEEP_OPTIMIZATION_RESEARCH_2026_11_17.md](DEEP_OPTIMIZATION_RESEARCH_2026_11_17.md) | Three-source optimization synthesis; still the definition of the `OPT-*` and `RWA-*` task IDs | [RESEARCH_DATA_SOURCES.md](../RESEARCH_DATA_SOURCES.md) · [PERP_RELATIVE_VALUE.md](../PERP_RELATIVE_VALUE.md) |
| [VERTOX_MARKET_MAKING_RESEARCH_2026_11_17.md](VERTOX_MARKET_MAKING_RESEARCH_2026_11_17.md) | Vertox market-making guide deep read (`VMM-01..10`) | [RESEARCH_DATA_SOURCES.md](../RESEARCH_DATA_SOURCES.md) |
| [RESEARCH_PROGRESS_2026_11_14.md](RESEARCH_PROGRESS_2026_11_14.md) | November 14 research checkpoint for capture, incentive and execution audits | [RESEARCH_DATA_SOURCES.md](../RESEARCH_DATA_SOURCES.md) · [PUBLIC_MARKET_ARCHIVE.md](../PUBLIC_MARKET_ARCHIVE.md) |
| [LIVE_PROFITABILITY_MASTERPLAN_2026_11_18.md](LIVE_PROFITABILITY_MASTERPLAN_2026_11_18.md) | Live profitability master plan with Sprint 8 and Sprint 9 errata | [SPRINT8_FEASIBILITY_BOUNDARIES_QUEUE_SENSITIVITY_AND_CARRY_PIVOT_2026_11_18.md](SPRINT8_FEASIBILITY_BOUNDARIES_QUEUE_SENSITIVITY_AND_CARRY_PIVOT_2026_11_18.md) · [SPRINT9_MARKOUT_CALIBRATION_PASSIVE_CARRY_AND_DSR_AUDIT_2026_11_19.md](SPRINT9_MARKOUT_CALIBRATION_PASSIVE_CARRY_AND_DSR_AUDIT_2026_11_19.md) |
