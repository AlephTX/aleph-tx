# Configuration reference

Keep versioned strategy parameters and local credentials in separate
files. Start from the checked-in profile and validate it offline before
using a network mode. [Example profile](../config.example.toml).

```sh
make trade MODE=check CONFIG=config.example.toml
```

## Supervised profile

Set `strategy_mode` at the TOML root, before the first table.

| Mode | Constraints |
| --- | --- |
| `quant` | Run the Lighter inventory-aware strategy. Leave `[inventory_hedge]` absent. |
| `inventory_hedge` | Enable `[inventory_hedge]`, Lighter post-only quoting and the matching native Hyperliquid feed. |
| Omitted | Resolve the mode from the presence of `[inventory_hedge]`. Existing profiles use this rule. |

| Section | Contract |
| --- | --- |
| `[symbols]` | Maps tickers to Go and Rust shared-memory IDs. |
| `[lighter]` | Enable the feeder and map exactly one configured ticker to its native Lighter market ID. |
| `[hyperliquid]` | For hedging, enable the feed and map the same ticker to its native perpetual on the same network. |
| `[binance]` | Optional public USD-M `bookTicker` reference feed (`feeder_enabled`, `feeder_ws_url`, `feeder_symbols`) written into `EXCH_BINANCE = 6` SHM slots. |
| `[arcus]`, `[lighter_robinhood]`, `[entropy]`, `[tradexyz]` | Optional public reference feeds with the same three keys, written into slots `EXCH_ARCUS = 7`, `EXCH_LIGHTER_ROBINHOOD = 8`, `EXCH_ENTROPY = 9` and `EXCH_TRADEXYZ = 10`. Slots `3..5` (EdgeX, 01, Backpack) and `11` (Extended) stay reserved. |
| `[inventory_neutral_mm]` | Set the exchange and symbol IDs, Lighter market ID, native tick and step, maker fee, quote size, decoupled reducing TTL/hysteresis (`reducing_order_ttl_secs`, `reducing_requote_threshold_bps`), local shock gate (`max_local_momentum_bps`), and position and loss limits. `max_daily_loss_pct` (default `0.05`) bounds the persisted UTC-day loss breaker and must stay inside `(0, 1)`. |
| `[inventory_hedge]` | Set `max_unhedged_base`, `deadband_base`, per-IOC notional, minimum available balance, limit slippage and taker fee. |
| `[deployment]` | Optional multi-profile isolation metadata (`scenario`, `l1_group`, `subaccount_slot`, `expected_account_index`, `hedge_account_slot`) validated offline when passing two or more profiles to `lighter_inventory_mm --check`; rejects any same-domain `(exchange_id, market_id / symbol)` overlap across all operator-controlled profiles regardless of `l1_group` (preventing both single-account STP cancels and common-control wash trades). `scenario` accepts `quant_profit`, `hedge_arbitrage` or `incentive_turnover`; `hedge_arbitrage` requires `[inventory_hedge]`, `quant_profit` forbids it, and `hedge_account_slot` requires `[inventory_hedge]`. |

A shared-memory symbol ID identifies a local slot. A venue market ID
identifies an instrument in the venue protocol and can differ between
networks. `tick_size` and `step_size` come from the selected market.
Configure `max_spread_bps` to cover the maker round trip, configured hedge
cost and profit floor. The launcher validates this relationship when
hedging is enabled. [Trading runbook](LIVE_TRADING.md#configure-and-validate).

The optional `[inventory_neutral_mm.markout_reserve]` table widens the
inventory-adding side using its own recent fill markouts. An active external
fair value supplies the mark. With local pricing, explicitly enable
`local_toxicity.enable_local_markout` to use the fresh local touch microprice.
The strategy measures each horizon from local fill application. Every book
in the external median, or the local touch used for a local mark, must have
a source timestamp at or after that horizon and be read within its tolerance.
When the feeder supplies a receipt timestamp it must follow or equal the source
time and precede or equal the read time. Legacy V12 books use source time
and local read time. Repeated reads of a cached book keep its original age.
A new publication at the same price can supply the mark.
`max_widen_bps` caps the reserve on each side and
`max_spread_bps` caps the model's combined spread. Set `close_cost_bps` to
the modeled exit fee and impact. The gross markout target includes this
cost, the maker fee and half the round-trip profit floor. The estimate
requires eight marked fills per side and expires after
`max_sample_age_ms`. With `quantile_floor_p`, each side and horizon needs
eight individually fresh samples in its 32-fill window. Validate the
policy at the account tier's actual
placement, cancellation and IOC latencies in the public-data replay.
[Limit order placement and latency](https://arxiv.org/abs/1610.00261) ·
[Oasis execution sensitivity](PERP_RELATIVE_VALUE.md#market-selection-and-execution-sensitivity-2026-11-13)

The optional `[inventory_neutral_mm.order_flow_reserve]` table uses
changes in the native Hyperliquid best prices and displayed sizes.
`half_life_ms` sets the decay and `max_widen_bps` bounds the price
reserve on the side exposed to the pressure. The estimate advances
once per fresh publication and resets on stale books or a clock
regression. The quote loop takes the largest applicable reserve on
each side and preserves the spread cap and the quote toward flat.
Tune `min_cycle_interval_ms` against eligible fills, net PnL and
inventory at the modeled venue delays.
[Order flow imbalance](https://doi.org/10.1093/jjfinec/nbt003) ·
[Cross-venue crypto price discovery](https://arxiv.org/abs/2108.09750) ·
[Oasis cadence comparison](PERP_RELATIVE_VALUE.md#quote-cadence-and-hedge-recovery-2026-11-13)

The optional `[inventory_neutral_mm.cross_market_reserve]` table measures
the transient Hyperliquid–Lighter midpoint basis relative to an EWMA and
adds the Hyperliquid microprice offset derived from displayed bid and ask
sizes. A positive reading widens inventory-adding asks, and a negative
reading widens inventory-adding bids. The estimate uses fresh, two-sided
books within `max_quote_skew_ms` and updates once per timestamp pair.
`half_life_ms` controls the basis EWMA and discounts the signal through
the age of the older book plus `execution_delay_ms`. Set the latter to the
modeled one-way placement delay. `max_widen_bps` bounds the reserve.
This quote adjustment shares the existing spread cap, profit floors
and inventory controls. The default profile disables it.
[Cross-venue price discovery](https://arxiv.org/abs/2108.09750) ·
[Book pressure and related-market signals](https://blog.headlandstech.com/2017/08/03/quantitative-trading-summary/) ·
[Limit order placement and latency](https://arxiv.org/abs/1610.00261)

The optional `[inventory_neutral_mm.volatility_regime]` table uses the
last five completed one-minute ranges from native Hyperliquid midpoints.
The strategy samples at most once per receipt-time second and requires
45 fresh observations per minute. An incomplete minute resets warmup.
Pressure rises from zero at `range_trigger_bps` to full at twice that
range. It widens inventory-adding quotes by up to `max_widen_bps` and
scales their size down to `min_size_scale`. This adjustment uses the
root mean square of the five ranges. Flat inventory allows it on both
sides. Position and margin controls still apply to every quote.
The example profile leaves this option disabled.
[Crypto volatility and liquidity cycles](https://arxiv.org/abs/2109.12142) ·
[Oasis strategy comparison](PERP_RELATIVE_VALUE.md#adaptive-quoting-and-turnover-replay-2026-11-13)

## Runner-specific profiles

`config.example.toml` and the sections above describe the supervised
`lighter_inventory_mm` profile parsed by `AppConfig`. The dedicated basis and
turnover runners use their own profile schemas and their own `--check`:

| Profile | Runner |
| --- | --- |
| [config.arcus_xyz_basis.example.toml](../config.arcus_xyz_basis.example.toml) | `arcus_xyz_basis` |
| [config.entropy_lighter_basis.example.toml](../config.entropy_lighter_basis.example.toml) | `entropy_lighter_basis` |
| [config.trade_xyz_lighter_basis.example.toml](../config.trade_xyz_lighter_basis.example.toml) | `entropy_lighter_basis` (TradeXYZ `xyz:` variant) |
| [config.arcus_lighter_basis.example.toml](../config.arcus_lighter_basis.example.toml) | `arcus_lighter_basis` |

These profiles carry keys such as `execution_mode`, `first_leg`,
`ws_first_execution`, `daily_loss_limit_pct`, `max_venue_clock_skew_ms`,
`[lighter_budget]`, `[portfolio_cap]`, `[orphan_unwind]` and `[session_bands]`.
They are not parsed by `AppConfig`, so `make trade MODE=check` does not
validate them; use each runner's own `--check`, `--shadow` and
`--canary-preflight` modes instead. Every committed example keeps
`dry_run = true` and `live_enabled = false`.

For `arcus_lighter_basis --shadow`, choose a shadow-specific
`is_telemetry_path` for simulated fills. The optional `--telemetry-out`
writes a separate final summary. Its passive-fill model can assign a fill
from a single book observation. Use trade-driven replay to evaluate passive
queueing and realized execution costs.

## Credentials and network

Keep funded credentials in the local environment file or process
environment. The default file is `.env.lighter` for mainnet and
`.env.testnet` for testnet. Set `ENV_FILE=-` to use the process environment.
Treat account responses and session journals as private operational data.

| Venue | Environment keys |
| --- | --- |
| Lighter | `LIGHTER_PRIVATE_KEY` or legacy `API_KEY_PRIVATE_KEY`, `LIGHTER_ACCOUNT_INDEX`, `LIGHTER_API_KEY_INDEX` |
| Lighter isolation lanes | `LIGHTER_CANCEL_PRIVATE_KEY` + `LIGHTER_CANCEL_API_KEY_INDEX`, `LIGHTER_TAKER_PRIVATE_KEY` + `LIGHTER_TAKER_API_KEY_INDEX`; used only by the main process and stripped from the child feeder environment |
| Lighter network override | `LIGHTER_BASE_URL`, `LIGHTER_CHAIN_ID` |
| Hyperliquid inventory hedge | `HYPERLIQUID_ACCOUNT_ADDRESS`, `HYPERLIQUID_AGENT_PRIVATE_KEY`, optional `HYPERLIQUID_VAULT_ADDRESS` (routes orders, equity and positions to the vault or subaccount while the agent is still validated against the master address) |

Use the signer key for the selected Lighter API key slot and an approved
Hyperliquid agent for the selected account. The profile endpoints and
the Lighter signing network must match the launcher mode. The
[network runbook](LIVE_TRADING.md#start-and-stop) specifies testnet IDs
and stop and reconciliation procedures.

## Paper strategy configuration

The paper runner uses JSON or streaming NDJSON. Each run has two native
markets with a reviewed common underlying, payoff and settlement, plus
per-leg precision, minimums, fees and funding terms. Use `pair_hedge` for
unbudgeted strategy replay within the configured risk limits or `turnover`
with quote-denominated activity and fee caps. Both use the same signal
and exposure checks by default. An explicit incentive policy can study
the cost of activity on a reviewed unissued-token venue within a dated
eligibility window. [Pair sizing and replay](PERP_RELATIVE_VALUE.md#replay).

The capture compiler adds transport and timing settings, archived venue
context, independent reference prices and session evidence. Enable paper
entries after the inputs are verified. [Capture profiles](PERP_RECORDING.md).
