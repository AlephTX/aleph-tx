# Independent strategy research

The [November 14 basis-risk selection](archive/BASIS_RISK_SELECTION_2026_11_14.md)
adds an optional entry-only reserve and matched warm-up controls to the
RH/Core incentive replay. It preserves the original exit and hedge policy;
its reused ten-hour sample is historical selection, not a new holdout.
The [follow-up review](archive/INDEPENDENT_RESEARCH_REVIEW_2026_11_14.md) records the
measured basis distribution, separate Binance attribution audit, and distinct
quant, arbitrage and incentive experiment identities. The [50 ms latency-adapted study](archive/plans/FIFTY_MS_STRATEGY_RESEARCH_2026_11_14.md) records
asymmetric quote hysteresis, decoupled fast inventory-reducing TTLs, local
momentum shock gating, causal EWMA basis reversion, hedge-leg entry-flow gating,
lot-exact reduce-only dust sweeps, sub-second RTT-probe blip immunity while
hedged, and their continuous ten-hour selection (`W1`), prospective (`W2`),
untouched RWA (`SNDK`), and untouched execution/continuity (`W3_holdout`)
evaluations (`fifty-ms-strategy-20261114` and `fifty-ms-strategy-20261115-v2`).

The three objectives share data and execution primitives but have separate
profiles, ledgers, risk budgets and acceptance criteria. A profitable run
in one objective cannot subsidize a loss in another.

New validation uses [continuous ten-hour units](TEN_HOUR_RESEARCH.md).
The short-window experiments below retain their original diagnostic scope;
their total duration does not establish uninterrupted execution.

| Objective | Decision | Primary measurements |
| --- | --- | --- |
| Quant profit | Select economically valuable trading events | Full net profit/hour, net bps, drawdown, inventory, capacity |
| Hedge arbitrage | Admit matched products when executable cash flows cover full costs | Completed legs, net cash flows, funding separately, capital occupied, residual risk |
| Incentive turnover | Maximize real target-venue fills within an explicit cost budget | Target volume/hour, full net cost per target volume, exit quality, program eligibility |

The research runner reserves `CANDIDATE` for results with verified ten-hour coverage
and all five breaker checks evaluated. Track 03 also requires a feasible modeled
venue quota and zero orders or fills before the declared start. When a portfolio
cap is declared, each window must supply its peak exposure at order admission.
Exposure revalued after submission is reported separately. An over-budget
window or pre-start activity yields `REJECTED_EXECUTION_CAPACITY`. Missing
capacity evidence leaves the result incomplete. Qualified maker turnover stays
unknown until confirmed, including when the cash strategy passes these checks.
Admission requires a positive terminal confirmation for each window. Track 02
also needs a settlement-slot audit in every window. An omitted audit or a
partial sum from the reported legs does not establish total funding cash.

The runner records three further terminal states: `REJECTED_INCOMPLETE_COVERAGE`
when `coverage_sufficient_10h` is not true or `summary.funding_evidence_complete`
is false, `INCOMPLETE_EVIDENCE` when a terminal is unconfirmed, an attack was not
evaluated or capacity feasibility is unknown, and `DEAD` when the breaker suite
kills the run. `ALEPH_MCUM_TRIALS` supplies an inclusive lower bound on the
cumulative trial count. `summary.dsr_effective_trials` gives the count used
for deflation. Before independent review, follow the
[research review procedure](QUANT_RESEARCH_GOVERNANCE.md) to verify the
selected arm, separate engineering and statistical judgments, and check
the trial journal for stale results. The
[paired selection experiments](QUANT_SELECTION_TESTS.md) are diagnostic only.

The sealed gateway (`scripts/aleph_sealed_eval_gateway.py`) admits one window or
a `windows[]` manifest. Each entry binds `window_id`, `config_path`, `tape_path`,
`config_sha256` and `tape_sha256`; duplicate or time-overlapping tapes and
inconsistent `capital_usd` across windows are rejected. Windows are independent
sessions that reset inventory, equity and budgets, so a multi-window aggregate
is diagnostic only. The breaker suite requires `TEN_HOUR_CONTINUOUS_MS =
36,000,000` per window and reads `full_10h_symbol_count`,
`is_full_10h_continuous`, `coverage_sufficient_10h` and
`terminal_confirmed_all_windows`; `--strict` also requires all five attacks plus
matching window IDs and tape SHA-256. Track 03 capacity metering
(`src/strategy/track03_shield/capacity.rs`, `CAPACITY_WINDOW_MS = 60,000`) runs
before ALO bookkeeping and reports `portfolio_cap_usd`, `budget_window_ms`,
`budget_max_weight_per_window` and `quota_feasible`; the gateway aggregates
`quota_feasible_all_windows` and `quota_infeasible_windows`.

Current perpetual basis reversion is statistical relative value, not a
locked terminal cash flow. Funding carry remains a separate, uncertain
cash-flow component. Neither is relabeled as risk-free arbitrage.

## Current research decisions

The priority venues remain **Arcus, Entropy, TradeXYZ, BULK and Lighter RH**.
Core is a separate control/hedge domain. Historical Extended results below
remain regression evidence, not the incentive venue priority.

| Independent objective | Next measured mechanism | Evidence required before a new strategy holdout |
| --- | --- | --- |
| Quant | Local state-conditioned quotes; public fee-class flow as a lagged toxicity hypothesis; Binance stale-only control in a new experiment | Fee-conditioned 1/5 s markouts, opportunity loss, available-time causality and unchanged baseline replay; existing Binance eight arms stay frozen |
| Arbitrage | NVDA/SNDK io/xyz/Arcus executable basis and realized funding differences | Contract/unit/session/settlement review, both-leg fees and exit depth, funding witnesses and separate capital; no points |
| Incentive | RH immediate hedge vs inventory-threshold hedge vs single-venue inventory control; Arcus RWA quote quality and retained capital | Each structure gets its own capital/loss budget and complete ledger; peer fee signatures do not certify rewards or substitute for observed points |

The public fee auditor and capture protocol are documented in
[Public fee signatures](PERP_RECORDING.md#public-fee-signatures). These are
alternative **offline** experiment identities, not instructions to create
multiple accounts or manufacture activity. Fee observations become available
only with the trade publication; the next order cannot know its future
counterparty. Use prior available flow summaries for any predictive feature.

For cost comparisons, keep both eligibility fractions unknown until verified:
`cost per eligible million = 100 * target_cost_bps / eligible_fraction`.
For positive costs, Standard is cheaper than Premium only when
`p_standard / p_premium > cost_standard / cost_premium`. Setting
`p_premium = 1` is an explicit sensitivity, not a consequence of paying fees.
Published latency differences and fee factors require separate execution and
reward measurements. No account tier is changed by the research.

Arcus quote quality is a candidate supported by its public program, not a
guaranteed allocation. Its off-hours price bands, anchor and margin affect
exit capacity. Entropy rebates stay in Entropy's own cash ledger only when
confirmed; TradeXYZ rewards remain unconfirmed. BULK competition eligibility
and market-making economics remain separate, including participant-level
exclusions that separate ledgers cannot override.

### Public measurement scheduled for November 14–15

`public-fee-observability-20261114T134000Z` is an independent Oasis capture
of Core/RH BTC/ETH public books and fee-retaining prints. Its observation
window is **November 14 23:20 through November 15 09:20 Beijing**, with
capture from 23:10 to 09:22. It is a ten-hour **measurement**, not a new
strategy-profit validation. Per-domain market metadata, collector, driver,
fee policy and protected experiment identities are frozen outside Git.
Plan SHA-256: `97fbc3705a206c33666c03bce96bfa884ee131ae4e93cce966c402e2bd1211a5`.
The driver reserves 16 GiB, caps its own file at 512 MiB, and preserves failures.
The previous prospective quant and Binance collectors were not replaced.

A separate 60 s smoke capture passed same-process timing and compilation.
After subscription snapshots were excluded, it had 46 RH ETH and 33 RH BTC
live prints. ETH's Premium-matching **Taker** fraction was 8.83% by notional;
91.17% had omitted Taker fee fields (zero/empty per the public schema).
These very short observations are not a population estimate, an eligibility
fraction or a strategy PnL. They demonstrate why the large Premium **Maker**
share in a market snapshot cannot estimate a Standard Maker's reward yield.
Same-source ETH 1/5 s markout joins also ran, retaining missing tail labels.

Verification used Rust 1.95.0 and Go 1.25.0: formatting, Clippy, Go vet,
the full Go race suite, 127 Python research tests and default release builds
passed. The Mac Rust library run had 551 passing tests, six ignored and seven
failures in existing local HTTP fixture tests: the environment returned 502
for loopback requests, including after a process-local proxy bypass attempt.
That is not a fully passing Rust test run; no Rust files changed in this patch.
The initial sandbox/cache failures and subsequent checks remain outside Git.

### Historical funding screen, independent of incentive research

The existing October 31 10:00–November 14 10:00 Beijing archives contain
336 matched hourly slots for NVDA and SNDK across io/xyz/Arcus. Published
decimal funding is multiplied by 10,000 **once**; today's fundingMultiplier
is not applied again or backdated. This screen has no trading decisions and
does not certify settlement cash flows.

| Fixed direction | NVDA mean bps/hour | SNDK mean bps/hour |
| --- | ---: | ---: |
| Long io / short xyz | −0.114725 | −0.072952 |
| Long io / short Arcus | −0.069109 | −0.007987 |
| Long xyz / short Arcus | +0.045616 | +0.064966 |

These use equal leg notionals and a **single-leg** denominator, before fees,
execution, collateral conversion and capital costs. The proposed positive
long-io/short-xyz structural carry is not supported by these published rates.
Reversing after inspecting the sample is selection, not a validated strategy.
Thirty-three disjoint ten-hour funding sums and six remaining hours are kept
separately; they are not continuous simulated strategy ledgers. Calendar-only
weekend cuts are descriptive, with holidays and exceptional sessions unaudited.
The ordinary Friday 20:00–Monday 04:00 New York interval is 56 hours; at an
assumed 5% annual rate it is about 3.24 bps on one leg, not locked net profit.

## Turnover postures

The user selects opening direction on the **target maker venue**. These are
three turnover variants, not three alpha models or different hedge ratios.

| Value | Opening decision | Closing and hedging |
| --- | --- | --- |
| `neutral` | Compare buy-first and sell-first candidates | Full hedge of confirmed fills; close both legs |
| `long_first` | Buy first on the target venue | Sell hedge; later sell target inventory and release hedge |
| `short_first` | Sell first on the target venue | Buy hedge; later buy target inventory and release hedge |

The replay holds one maker quote at a time. `neutral` admits both opening
directions; it does not imply simultaneous bid and ask orders. A directional
posture never blocks the opposite-side reduce order needed to close a cycle.
There is no intentional residual directional position. Partial fills, pending
cancels and hedge failures remain subject to the existing exposure guard.

Add this object to a `maker-first-replay` turnover configuration:

```json
"turnover_posture": {
  "initial": "neutral",
  "max_control_ttl_ms": 300000
}
```

This controller requires `pair.mode.kind = "turnover"` and `hedged_exit`;
it cannot be combined with `entry_side` or `passive_offset`. The first
experiment therefore compares immediate hedging and subsequent Maker
closing, with the same risk limits across all directions.

### External control contract

An external decision service may append a receipt-timed event to the replay
stream. The project contains no LLM signal generator or publicly exposed
control server. A future live adapter needs its own authentication,
durability and restart review before it can submit orders.

```json
{
  "kind": "turnover_control",
  "at_ms": 1800000000100,
  "control": {
    "revision": 1,
    "issued_at_ms": 1800000000000,
    "expires_at_ms": 1800000060000,
    "posture": "short_first"
  }
}
```

`at_ms` is the local availability time, not a backdated model decision.
Revisions must increase; future-issued, expired and overlong instructions
are rejected. Unknown fields are rejected, so a posture command cannot
raise size, leverage, loss, holding-time or exposure limits. Expiry returns
the posture to `neutral` on the next event.

Changing posture requests cancellation and drains the active cycle. The old
order retains its originating posture until terminal evidence and fill
delivery are resolved. A late first fill therefore starts an old-posture
cycle that must drain; it cannot become a fresh opposite-direction entry.
Only a flat, settled lifecycle can start the new posture. Reports preserve
started/completed cohorts and realized cash PnL by originating posture in
`neutral / long_first / short_first` order. Incomplete cohorts are retained.

## Research design and accounting

```sh
cargo build --locked --release --features research-replay \
  --bin cross_venue --bin maker_replay
```

*(The historical Python grid wrapper `replay_turnover_postures.py` was retired in Git history; the underlying Rust `cross_venue` and `maker_replay` engines remain behind `--features research-replay`.)*

The fixed initial grid uses three postures, $50/$100 target order sizes and
0/4 bps projected-cost allowances. Each arm receives its own turnover,
fee and loss budget. The 4 bps arm measures paid turnover; it is not a
zero-cost or profitable configuration by construction. No winner is fitted
inside the runner. A $500/$1,000 capital scenario must still account for
cash split across venues, minimum order sizes and reserve capital; changing
the denominator alone does not create an execution advantage.

In Track 03 shadow sessions, the optional turnover controller paces quotes
using maker fill volume. Taker exits contribute to PnL and the loss budget.
The report records `lagrangian_max_lambda` across arms at the report time and
`lagrangian_peak_lambda` across arms over the entire session.

The baseline is Extended Maker with Lighter Core Standard hedging. Public
reference fees are Extended 0/2.5 bps and Core Standard 0/0 bps, with the
Core 300 ms action delay added to the 250 ms transport assumption. These
are research assumptions pending account-level fee and latency calibration.
All postures use a 2.5 s unhedged timeout, 60 s hedged holding limit, 15 s
drain, protected IOC execution and 0.25 bps overhead on both venues' gross
turnover. Windows avoid hourly funding boundaries; zero funding in these
windows is not a finding that longer holding periods have zero funding cost.

For each arm:

`target cost bps = -full net PnL / all target-venue turnover × 10000`.

Full PnL includes both legs, fees, exits and modeled overhead. Target volume
includes forced exits; hedge volume cannot enlarge its denominator. Points
and unconfirmed rebates have zero value. Venue-confirmed eligible volume
remains unknown without a program statement. Any incomplete window makes
the corresponding aggregate net cost unknown, rather than silently dropping
the window or marking residual inventory as flat.

Historical reused periods are regression evidence. Newly sealed periods are
reported separately; posture selection made after observing their outcome
is an oracle comparison, not an external signal with proven profitability.
Different arms on the same tape are paired experiments, not independent
market observations. Each shard restarts flat; boundary drains and warm-up
costs differ from a continuously running account.

## Industry mechanisms to test

Cross-exchange market making provides the first execution baseline: make
on the target venue and hedge actual fills on the other venue. Hummingbot's
Cross-Exchange Mining adds realized-profit feedback to seek more turnover
near breakeven. Its published implementation targets spot CLOB exchanges;
perpetual funding, independent margin and final exit still need explicit
modeling here.
[XEMM](https://hummingbot.org/strategies/v1-strategies/cross-exchange-market-making/) ·
[Cross-Exchange Mining](https://hummingbot.org/strategies/v1-strategies/cross-exchange-mining/)

Single-venue spread capture and inventory-skewed quoting remain useful
comparators, but a buy-then-sell sequence is not itself an edge. Test queue
position, fill-conditioned markout and bounded inventory separately from
the chosen opening direction. A short passive-close window before hedging
has a different naked-exposure budget and must remain a separate execution
experiment. Increasing that window to hide exit losses is not an improvement.

## Lighter Robinhood Chain

`lighter_robinhood` has separate liquidity and source identity from Core.
Core historical profitability and account mechanics do not transfer to it.
The official announcement describes an 11 million LIT rewards pool and
different Wallet/web point multipliers. API eligibility, current campaign
terms and credited volume still need independent verification; the public
announcement does not establish an API multiplier. LIT already exists, so
this is an incentive-program case rather than an unissued-token assumption.
[Official domain documentation](https://docs.robinhood.com/chain/lighter-domains/) ·
[Official rewards announcement](https://robinhood.com/newsroom/robinhood-accelerates-global-expansion-robinhood-chain-mainnet-stock-tokens-agentic-trading/)

The collector and compiler are read-only. Live signing-domain, collateral,
fee-tier and account integration are not promoted by these changes. Raw
public archives and reproducibility hashes stay in the Oasis research
directory; authenticated records and credentials never enter this report
or Git.

## Verified run — 2026-11-13

Oasis run `independent-657d408146c7` used an isolated snapshot based on
`2692e2d` plus the posture/domain changes. All 124 Rust/Python build and
research dependency hashes matched the submitted working-tree snapshot
before compilation. The run identity hash is
`657d408146c7e079d43a3527fd1f5aca0091225c219d47f78f8744951592e0f1`.
Two additional synthetic regression tests and decimal-report formatting
were added afterwards; execution decisions were unchanged.

| Independent experiment | Data and execution scope | Result |
| --- | --- | --- |
| Quant | BTC and ETH, approximately 20 h each; 22 windows × 2 sizes × 2 assets = 88 runs | All windows completed; all four aggregate baselines lost money |
| Basis arbitrage | Approximately 6.50 h per asset; 377,527 total BTC/ETH frames; Core Standard / native Hyperliquid | No entries; best modeled net edge −13.90 / −16.11 bps |
| Extended turnover | 15 sealed public shards per asset; 336 posture/size/cost replay windows | A 90 s initial shard could not fit a full cycle; later feed gaps prevent some whole-campaign cost claims |
| Arcus turnover | 4.83 h per asset; 60 posture/size replay windows | ETH completed all arms; some BTC arms retained minimum-size residues |
| Robinhood capture | Separate 5 min public capture of Core/RH BTC and ETH | Domain-specific books, prints and clock refresh validated; no profitability inference |

Repeated configurations on the same market interval do not multiply its
independent sample size. The quant and Arcus periods were already studied
historical periods, not untouched out-of-sample evidence. The Extended
cohort is from the ongoing capture, with no fitting inside this grid.

### Quant: capital and size do not fix a negative edge

The fixed Standard 12 bps baseline includes current zero public fees and
the 300 ms venue action delay. The table deducts an additional 0.25 bps
model overhead from total maker plus taker turnover.

| Asset | Order size / simulated equity | Gross turnover | Net after overhead | Net bps of gross turnover |
| --- | --- | ---: | ---: | ---: |
| BTC | $50 / $500 | $4,866.07 | −$0.7361 | −1.513 |
| BTC | $100 / $1,000 | $8,657.08 | −$1.3301 | −1.536 |
| ETH | $50 / $500 | $7,669.78 | −$0.7972 | −1.039 |
| ETH | $100 / $1,000 | $10,667.47 | −$2.0552 | −1.927 |

Some individual windows were profitable, but their longer combined result
was negative. These are checks of a fixed baseline, not a proof that every
quant strategy or every 50–200 ms strategy is unprofitable. Larger capital
alone did not improve this policy's net bps; this run does not justify scaling it.

### Turnover: opening direction changes outcomes, not the fee structure

The following Arcus ETH comparison has five complete windows and 4.83 h
per arm, $50 target size and an 8 bps experimental cost allowance. Every
arm includes both legs, final exits and model overhead. Points are zero.

| Posture | Target turnover | Net cash after overhead | Cost per target volume | Maker / forced IOC completed cycles |
| --- | ---: | ---: | ---: | ---: |
| `neutral` | $1,721.40 | −$0.9263 | 5.381 bps | 2 / 23 |
| `long_first` | $1,097.45 | −$0.7790 | 7.098 bps | 1 / 13 |
| `short_first` | $1,732.34 | −$0.9255 | 5.342 bps | 1 / 20 |

At $100 target size, the same three ETH costs were 5.363, 6.130 and
5.282 bps. For BTC, short-first completed all windows at 4.211 / 4.332 bps
for $50 / $100; the other BTC arms left residues in one or two windows,
so their full aggregate net costs remain unknown. A residue is not a
zero-cost close. Short-first's lower historical cost is not evidence that
it should always be selected or that an external predictor can select it
profitably in advance.

Extended had 227,307 synchronized pair frames and 13,220 usable target
trade events across the compiled asset/shard studies. After the capture
repair boundary, 12 windows per asset covered 2.98 h. One window per asset
had a resting order during a trade-feed gap. Full-cohort claims remain
qualified by those gaps. For a **diagnostic paired comparison**, retaining
only the 11 windows where every posture/size/cost arm had complete evidence
gives 2.73 h per asset:

| Extended posture, $50 | BTC target volume / cost | ETH target volume / cost |
| --- | ---: | ---: |
| `neutral` | $30.49 / 3.052 bps | $196.39 / 6.079 bps |
| `long_first` | $0 / undefined | $97.81 / 4.051 bps |
| `short_first` | $129.48 / 4.687 bps | $97.61 / 2.595 bps |

These 4 bps admission-budget arms realized as much as 6.079 bps cost at
$50: admission estimates are not guarantees against asynchronous execution
loss. Each cell contains at most two completed cycles, so it is unsuitable
for selecting a production posture. All zero-cost admission arms produced
zero target turnover. The dominant rejection was `turnover_cost`, rather
than an instruction to trade a preferred side being ignored.

The immediate economic bottleneck remains completion quality: most tested
cycles required forced IOC exits. Further research should compare executable
passive-close opportunities and queue retention under the same complete-cost
ledger, then evaluate externally selected entry directions on new periods.
Increasing the allowable loss or retrospectively picking the best direction
cannot establish a profitable turnover policy.

### Robinhood evidence and validation

Capture `robinhood-domain-20261113T145647Z` archived 41.7 MB of public
records into a 5.36 MB compressed file. Each asset produced 1,163 compiler
frames, 1,160 synchronized frames and zero nonce gaps or clock rejections.
Both domains renewed clock evidence at four minutes. The compiler profiles
used zero capacity, disabled paper entries and an explicit synthetic common
unit solely to exercise ingestion; settlement equivalence is unverified.
The compressed public archive SHA-256 is
`72e8ca25244113d713a88c3552b3cded80da1f7d484fa4a0988599af48ed9f9e`.

Validation: `make fmt-check check test build`, research-feature Clippy,
`cargo test --locked --lib --bins --features research-replay`, and the
turnover Python accounting tests passed. New synthetic cases verify all
three full-hedge cycles, compatibility with legacy entry-side execution,
expiry, replayed controls, future controls, risk-field rejection and late
fills after a posture change. Existing Lighter and Hyperliquid regressions
remain enabled. These checks did not start a live trading session.

## Step 1 & Step 2 Execution Sensitivity and Multi-Venue Audits — 2026-11-15

Subsequent `50 ms` network / `200–300 ms` venue-delay follow-up experiments
(`fifty-ms-strategy-20261115-step1-step2`) extended the independent three-scenario
validation without cross-subsidy (`"0"` points cash value) and recorded exact
reproducibility hashes in the external campaign inventory:

1. **Bidirectional Cancel-Overlap & Official RH `200 ms` Delay Sensitivity (`80`
   continuous `10 h` runs across `W1` and `W2`)**: Comparing `strict` vs.
   `conservative_cancel_guard = true` (`300 ms` Core vs. official `200 ms` RH
   Standard action delay) confirmed that asymmetric `S2_V2_TailHedge_primary`
   incurred `0` cancel-overlap fills across all four `W2` cells (`BTC` and `ETH`,
   `$1,000` and `$500`), whereas high-churn symmetric paired makers suffered `2–9`
   adverse overlap fills. Switching RH's modeled Standard delay from `300 ms` to
   the official `200 ms` schedule reduced `S3_ModeA_RH_FlowPatient` realized cost
   after `0.25 bps` overhead to `0.397 bps` (`W1 BTC`), `0.478 bps` (`W1 ETH`),
   and `0.567 bps` (`W2 ETH`, down from `3.593 bps` at `300 ms`), while exact
   `post_only_rejected_{crossed,beyond_depth,new_level}` counters showed that
   `83.7%–86.2%` of RH `post_only` rejections were conservative `new_level`
   spread-interior paper rejections rather than crossed-book races.
2. **Diagnostic Sub-10h Fee-Dilution & Binance `2x2` Mechanism Studies (Explicitly
   Non-Qualification)**:
   - On the `21.41 min` live post-subscribe capture
     `public-fee-observability-20261114T134000Z` (`$89.15M` public notional),
     Standard `0 bps` Taker notional share was `89.61%` (`lighter:BTC`), `80.44%`
     (`lighter:ETH`), `90.63%` (`lighter_robinhood:BTC`), and **`52.48%`
     (`lighter_robinhood:ETH`, vs. `47.14%` Premium API Takers)**, tightening the
     `2.0 bps` per-eligible-turnover raw cost ceiling on `lighter_robinhood:ETH`
     to **`1.050 bps`** of total RH Maker volume and confirming positive `1 s / 5 s`
     adverse markouts on Premium/Plus Taker flow.
   - On the `6.45 h` continuous interior of `binance-reference-ab-20261114T152000Z-v2`
     (`32` runs across `A_control`, `B_combined`, `C_stale_only`, `D_shock_only`;
     `trade_feed_gaps = 1` -> `net_liquidation_pnl = None`), `C_stale_only`
     (`500 ms`) withdrew only `7–14` targets (`99.96%+` fresh `ETHUSDT` coverage),
     whereas `D_shock_only` (`1.0 bps / 1,000 ms`) drove `>99.9%` of quote
     withdrawals — reducing loss on tight `12 bps` Core quotes (`-$1.75` -> `-$0.14`
     unverified cash on `$500`) but over-filtering `70%–75%` of fills on `20 bps`
     wide-spread and `lighter_robinhood` arms.
3. **HIP-3 `0 ms` Cancel-Priority `ALO` (`84` runs) & Arcus `10.25 h` L2 Audit**:
   Single-venue HIP-3 `ALO` (`venue_cancel_delay_ms = 0`) remained negative in
   `81/84` raw and `83/84` `net025` runs (`trade_feed_gaps = 3` -> diagnostic),
   confirming standalone intraday HIP-3 `ALO` MM as **NO-GO**. Arcus RWA markets
   (`NVDA-USD`, `SNDK-USD`, `MU-USD`, `QQQ-USD`, `SPY-USD`) verified `0.00 bps`
   Maker / `2.25 bps` Taker fees and `-3.09 bps` (`NVDA`) / `-7.34 bps` (`SNDK`)
   median basis vs. `xyz`, but remain `execution_qualified = false` until a live
   Arcus `trade_stream` capture and Rulebook Annex C §8(c) low-churn gates are
   validated. Full tables and SHA-256 digests are recorded in
   [FIFTY_MS_STRATEGY_RESEARCH_2026_11_14.md](archive/plans/FIFTY_MS_STRATEGY_RESEARCH_2026_11_14.md#14-phase-3-step-1--step-2-execution-sensitivity-fee-dilution--multi-venue-audits-2026-11-15).
