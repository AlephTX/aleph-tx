# Public perpetual data recording and replay

AlephTX can record Lighter L2 and market statistics, Hyperliquid core and
HIP-3 L2 and asset contexts, and Coinbase spot ticker quotes. The collector
writes public messages with their local receipt and availability times.
Arcus and BULK WebSocket books and REST snapshots can join the same recording.
The compiler preserves the exchange publication time for books and joins only
observations available at the replay clock. Both tools run without trading keys.
`recordings/` is local evidence excluded from Git: the paths below are produced
by the commands shown or by the campaigns they describe.

```sh
make build
mkdir -p recordings
feeder/perp-capture -lighter 0 -hyperliquid ETH -coinbase ETH-USD \
  -hl-snapshot-interval 1s -duration 5m -output recordings/eth-raw.ndjson
target/release/cross_venue perp-compile examples/eth_capture.json \
  recordings/eth-raw.ndjson recordings/eth-replay.ndjson
target/release/cross_venue perp-replay recordings/eth-replay.ndjson
```

The example compiles a coverage check with zero order capacity. It selects
Hyperliquid WebSocket books by default. Compare transports on the same
recording by setting `legs[1].hyperliquid_book_mode` to `websocket`, `snapshot`
or `freshest`. Existing configurations with `use_hyperliquid_snapshots: true`
select REST and omit the new field. The `freshest` mode accepts a book from
either transport once it has arrived and its exchange timestamp exceeds the
last accepted publication. A disconnected transport invalidates its own
current book, and the next publication must still advance that timestamp.
The optional REST polling supports at most four markets with a minimum
interval of one second. The exchange applies request weights across clients
on the same IP.
[Hyperliquid rate limits](https://hyperliquid.gitbook.io/hyperliquid-docs/for-developers/api/rate-limits-and-user-limits)

```sh
feeder/perp-capture -lighter 110 -hyperliquid xyz:NVDA \
  -duration 5m -output recordings/nvda-raw.ndjson
target/release/cross_venue perp-compile examples/nvda_capture.json \
  recordings/nvda-raw.ndjson recordings/nvda-replay.ndjson
```

To check the Entropy feed on the same Lighter market, copy the NVDA profile
and change `pair.legs[1].venue` to `entropy` and `pair.legs[1].market` to
`io:NVDA`. Set `legs[1].hyperliquid_book_mode` to `freshest` and leave
`paper_entries` disabled for the coverage check.

```sh
feeder/perp-capture -lighter 110 -hyperliquid io:NVDA \
  -lighter-clock-refresh 2m -hl-snapshot-interval 1s -duration 5m \
  -output recordings/entropy-nvda-raw.ndjson
target/release/cross_venue perp-compile recordings/entropy-nvda-config.json \
  recordings/entropy-nvda-raw.ndjson recordings/entropy-nvda-replay.ndjson
```

Enable Lighter calibration on the copied profile with `legs[0].lighter_clock`
as described below. Review Entropy's contract economics and session-specific
oracle before using the capture for paper entries.

See the [shared public archive](PUBLIC_MARKET_ARCHIVE.md) for Hyperliquid
trade and funding capture, domain partitions and reusable replay inputs.

## Continuous ten-hour studies

Use `-duration 10h15m -gzip -output /path/to/new.ndjson.gz.partial` for a
single-process compressed capture with time reserved for warm-up and drain.
`-gzip` controls compression; the filename alone does not. Existing output
files are never overwritten. Flush, gzip footer, fsync and close failures
remain capture failures. A requested duration is not proof of completed
coverage, and cancellation also writes a terminal marker.

After natural completion, validate the complete compressed stream, actual
duration, process exit and each source's continuity before sealing and
hashing. The compiler requires decompressed NDJSON; consume the decompressor
to EOF and verify its status/CRC. Preserve partials and source gaps instead
of concatenating them into apparent continuous coverage.

Quant, arbitrage and turnover require separate continuous ledgers. Existing
hourly flat-start replays are diagnostics, not ten-hour validation units.
See [the current execution limits and Oasis study](TEN_HOUR_RESEARCH.md)
and the durable [source registry](RESEARCH_DATA_SOURCES.md).

### In-process rolling segments (`-segment-duration`)

When running continuous capture alongside live monitoring (the
[Live-as-Data-Flywheel](QUANT_DATA_LAKEHOUSE.md#5-live-as-data-flywheel--post-trade-attribution)
workflow), pass `-segment-duration 1h` (or `2h`) with `-duration 10h15m -gzip`:

```sh
feeder/perp-capture -duration 10h15m -segment-duration 1h -gzip \
  -binance BTCUSDT,ETHUSDT -lighter 0,1 -lighter-robinhood 0,1 \
  -arcus-ws NVDA-USD,BTC-USD,ETH-USD -arcus-trades \
  -hyperliquid BTC,ETH,io:NVDA,xyz:NVDA -hl-trades \
  -output recordings/tokyo-flywheel.ndjson.gz
```

`perp-capture` writes each active slice to
`recordings/tokyo-flywheel.segNNNN.ndjson.gz.partial`. After closing and syncing
the segment, it publishes the final `.segNNNN.ndjson.gz` name with an atomic
hard link in the same directory. A name collision stops rotation and preserves
both files. After publication, the recorder syncs the directory, removes the
partial name, and syncs the directory again. A directory sync failure returns
an error. Scanners may already see the complete final file. If the first sync
failed, the partial name also refers to that file. Rolling output requires a
filesystem that supports hard links and directory sync.

Rotation preserves WebSocket connections, reconstructed L2 books,
`capture_timing.run_id`, and monotonic `sequence` numbers across segments. An
individual segment (`coverage_class = "rolling_segment"`) never certifies a
10-hour validation unit on its own; run
`python3 scripts/quant_lakehouse.py seal-segment-chain` over the full contiguous
chain (`seg0000`..`segNNNN`) to verify `run_id` and `sequence` continuity before
normalization or causal compilation (`cross_venue perp-compile config.json seg0.ndjson,seg1.ndjson out.ndjson`).

Other recorder flags:

- `-premium-log-1m` writes a 17-column one-minute cross-venue premium and
  executable-edge CSV sidecar next to the capture.
- `-arcus-funding-interval` (minimum `1m`) polls the public Arcus `/v1/markets`
  context and `/v1/fundingRates` history.
- `-lighter-clock-probe` collects Lighter clock evidence on an auxiliary
  WebSocket without disconnecting the primary stream.
- `-idle-read-timeout` (default `30s`, `0` disables it) bounds per-message reads
  on non-trade streams while the 15 s ping/pong keepalive stays active.

## Lighter Core and Robinhood Chain

Capture the two deployments with explicit source identities:

```sh
feeder/perp-capture -lighter 1,0 -lighter-trades \
  -lighter-robinhood 1,0 -lighter-robinhood-trades \
  -lighter-clock-refresh 4m -coinbase BTC-USD,ETH-USD \
  -duration 5m -output recordings/lighter-domains.ndjson
```

Recheck IDs against each domain's public `orderBookDetails` before a new
campaign. On 2026-11-13 both exposed BTC as 1 and ETH as 0; this coincidence
is not a mapping contract. Robinhood capture uses
`wss://api.rh.lighter.xyz/stream` and writes `lighter_robinhood` and
`lighter_robinhood_trades`. Public trade payloads use the same allowlist
sanitizer as Core. Clock refresh and snapshot evidence remain per connection.

A compiler leg selects `pair.legs[i].venue = "lighter_robinhood"` with its
own `legs[i].lighter_market_id` and `lighter_clock`. A Core message,
disconnect or clock observation cannot update that leg. The common
`lighter-clock-refresh` flag applies to both enabled deployments.

With both book feeds enabled, add `-stagger-lighter-clock-refresh` to schedule
the first Robinhood refresh halfway through the interval and the first Core
refresh at the full interval. Both feeds connect at startup. Each then keeps its
phase across reconnects and segment rotations. For a four-minute interval,
Robinhood refreshes at minutes 2, 6, 10 and Core at minutes 4, 8, 12.
The default measures each connection's interval from its own start. Each
refresh still invalidates that venue's book until fresh evidence arrives.

### Public fee signatures

New Lighter trade envelopes carry collector-owned `fee_fields_version: 1`
and retain optional signed integer `maker_fee` / `taker_fee` without float
conversion. Explicit zero stays zero; missing/null is not filled. Account,
order, position, PnL, transaction-hash and integrator fields remain excluded.
The marker distinguishes a fee-retaining collector from historical captures
that stripped fees. It does not certify reward qualification or change the
existing replay clock or matching decisions.

The official [trade schema](https://docs.lighter.xyz/api/websocket) describes
optional fields as omitted when zero or empty. The audit keeps this category
separate from explicit zero and legacy missing fields. Nonzero does not mean
Premium: the published Standard special-order fee is 1 bp, compatible with
wire value 100. Core and RH schedules are separate; the supplied dated policy
labels exact **schedule matches**, with unmapped integers left unmapped.
*(The one-off public fee signature wrapper `audit_lighter_public_fees.py` was
retired in Git history; `examples/lighter_fee_signature_review.json` remains
retained as the dated reference policy.)*

In that retired audit, optional `--books /research/eth-books.ndjson.zst
--book-config /research/eth-books.json --symbol ETH` added 1 s / 5 s markouts. The tape must
be compiled from the **same archive** using `compile_archive(...,
precise_times=True)`, with independent local-book semantics. The config hash,
venue, symbol and native ID must match. Entry uses a strictly earlier available
book; future marks use as-of books, reject stale/gapped books and censor the
unobserved tail. Positive markout is adverse to the passive side. These are
local-availability-relative public-print diagnostics, not strategy fills or PnL.

For a simulated Maker, the relevant peer signature is the **Taker** field.
Overall market flow fractions cannot replace the counterparty composition of
its eventual fills. Reports leave strategy eligibility fraction and confirmed
eligible turnover null, and never export account/order identities. Conflicts,
unacknowledged records, disconnections and missing markouts remain visible.

The retired historical driver `capture_lighter_fee_window.py` (archived in Git
history; active rolling capture uses `scripts/perp_rolling_runner.py`) accepted
a separately frozen campaign plan and started only its own public collector.
The continuous observation window is ten hours, with warm-up/drain separate, a
minimum 16 GiB disk reserve and maximum 512 MiB output budget. Budget failures
preserved the partial and stopped only that driver's process group. It verified
protected experiment hashes before starting and sealing. Natural completion
still requires continuity and fee audits; collecting ten hours is not strategy
validation.

Verify settlement currency, funding, fees, account tier, action delay and
incentive eligibility separately. Historical Core data cannot stand in for
Robinhood data. No Robinhood signer or private account path is enabled.
[Domain specifications](https://docs.robinhood.com/chain/lighter-domains/) ·
[Independent research](INDEPENDENT_STRATEGY_RESEARCH.md)

## Four-venue pair recordings

Record all four WebSocket books to the same file so every
pair is evaluated against the same arrival clock.

```sh
mkdir -p recordings
feeder/perp-capture -hyperliquid io:NVDA,xyz:NVDA -hl-trades -hl-snapshot-interval 1s \
  -arcus-ws NVDA-USD -arcus-trades -bulk-ws NVDA-USD -duration 2m \
  -output recordings/nvda-four-venues-raw.ndjson
target/release/cross_venue perp-compile examples/arcus_bulk_nvda_capture.json \
  recordings/nvda-four-venues-raw.ndjson recordings/nvda-arcus-bulk.ndjson
target/release/cross_venue perp-replay recordings/nvda-arcus-bulk.ndjson
```

The WebSocket flags subscribe to Arcus `l2Orderbook` and BULK `l2Snapshot`,
each with up to 20 unaggregated levels per side. Adding `-arcus-trades` records
acknowledged public `trades` batches (`arcus_trades`) on `wss://api.arcus.xyz/v1/ws`,
preserving microsecond timestamps and matching-engine sequence numbers while
stripping participant addresses and order IDs at the collector boundary. The existing `-arcus` and
`-bulk` flags still record one-second REST snapshots for up to four markets
per venue. Use both flags for a venue to compare transports on one arrival
clock. Each record preserves the original publication and its receipt and
availability times. The compiler converts Arcus epoch microseconds and
BULK epoch nanoseconds or milliseconds to milliseconds. It rejects future
or mismatched publications. A disconnect invalidates the active book from
that transport, and the next book must advance the publication time.
Arcus REST market context and hourly funding history, and `hyperliquid_funding`
messages, can carry `request_sent_at_ms`. The compiler validates the request and
receipt order and checks that the context identifies the same market as the
capture record. The request clock does not change when the publication becomes
available to the strategy.

For Arcus market contexts the recorder indexes market identities first,
then validates the configured rows independently. A repeated identity,
invalid price or malformed rate excludes that market from the batch and
reports an error. Other valid rows retain their original receipt times.
An invalid historical funding response produces no validated row-count
receipt. Missing required market coverage still blocks finalization.

The Tokyo RWA and crypto capture unit templates set
`ALEPH_SPREAD_FUNDING_HISTORY=1`. This shares each five-minute interval
across the configured markets. Arcus also schedules one markets request
per interval. The first sample for a market can take up to one interval
on a healthy stream. A slow response or failed request can delay the
next sample. The cursor survives reconnects within a worker. A new process
selects its first market from the current clock. Missed slots do not
trigger a catch-up burst. Check coverage at each rotation and count
actual HTTP attempts, including transport retries.

Unset or `0` retains batch polling. Enabling the option requires at least
one full interval of capture and a polling interval of at least one minute.
For a rollout check the effective unit environment and running binary
after a controlled rotation. An updated unit file alone does not change
an active worker. From `feeder/`, exercise the full interval with
`ALEPH_TEST_FUNDING_PERIOD=1 go test -mod=readonly -count=1 -run TestFundingScheduleFiveMinuteWindow -v ./cmd/perp-capture`.

An invalid arrival-order error includes the capture record number and the
failed clock or context check. The diagnostic omits the original payload.

[Arcus L2](https://docs.arcus.xyz/api-reference/public/get-l2-orderbook-snapshot) ·
[BULK WebSocket L2](https://docs.bulk.trade/api-reference/ws-market-data)

Compile the same recording with a separate configuration for each pair.
Select the native symbols `io:NVDA`, `xyz:NVDA` or `NVDA-USD` on the
corresponding venue. Arcus and BULK default to `freshest`. Set a leg's
`book_mode` to `websocket` or `snapshot` to measure either transport
independently. The same field works on Hyperliquid and HIP-3 legs, where
WebSocket remains the default. Existing `hyperliquid_book_mode` and
`use_hyperliquid_snapshots` profiles remain valid. Set one transport policy
per leg. Review contract identity,
tick, lot, fees, settlement and funding schedule on both legs before enabling
`paper_entries`. The checked-in example measures coverage with zero order
capacity and uses placeholder settlement and funding terms. A pair with Entropy and TradeXYZ also requires
`pair.allow_shared_risk_domain = true` in its configuration.

For paper entries on an Arcus or BULK leg, supply `legs[i].archived_contexts`
with the native `market`, `available_at_ms` and an `oracle` carrying its
source `timestamp_ms`, price and mode. An optional `forecast` uses the same
per-payment schema as `perp-replay`. The compiler only uses a context after
its availability time. Supply the independent reference and, for equities,
the session and corporate-action coverage separately. Preserve settled
funding as separate records. Keep both source and availability times for
each context, and record the origin and checksum of each external input.

### NVDA coverage check

A 75-second public capture on 2026-11-10 ran from the first receipt at
15:45:30.109 UTC through the footer at 15:46:44.369 UTC. It contains 164
Hyperliquid WebSocket messages, 148 Hyperliquid REST snapshots, 75 Arcus
snapshots and 74 BULK snapshots. All six compiles used the same raw data,
a 250 ms sample interval, a 2,200 ms maximum book age and a 750 ms maximum
skew. Both HIP-3 legs used `freshest` when present.

| Pair | Synchronized frames | Share of 153 frames |
| --- | ---: | ---: |
| Arcus × BULK | 51 | 33.3% |
| Arcus × Entropy | 80 | 52.3% |
| Arcus × TradeXYZ | 84 | 54.9% |
| BULK × Entropy | 83 | 54.2% |
| BULK × TradeXYZ | 86 | 56.2% |
| Entropy × TradeXYZ | 123 | 80.4% |

Strict clock checks rejected 22 Arcus publications and 18 BULK
publications ahead of local receipt, by up to 54 ms and 84 ms,
respectively. The HIP-3 legs had no such rejections. Each run used
`paper_entries: false` and zero order capacity with placeholder contract
terms. The sample measures book coverage. Entry, fills and return require
an independent reference, verified terms and a separate execution replay.

Raw archive SHA-256
`bd3a2644f4edbc9a6bb66d9521ba674da80a329e14e6949a6d141ad76882ccb4`.

## Timing and dataset coverage

- The recorder shares WebSocket keepalives with the production feeder.
  Hyperliquid also receives its application heartbeat. A failed transport
  probe ends the connection and triggers reconnect. Heartbeats are excluded
  from market publications and preserve the age of the last quote.
  [Hyperliquid heartbeats](https://hyperliquid.gitbook.io/hyperliquid-docs/for-developers/api/websocket/timeouts-and-heartbeats)
- The compiler reconstructs Lighter's exact decimal price levels. It
  invalidates the book after a nonce gap until a new snapshot arrives. The
  collector reconnects on a detected gap and records the disconnection.
- The default clock policy rejects a source timestamp ahead of receipt.
  A rejected clock observation never contributes an executable quote.
  Lighter's nonce-valid deltas still update its internal book, so a later
  timestamp-valid publication can restore execution coverage. If clocks are
  independently calibrated, `source_clock_ahead_bound_ms` subtracts a
  conservative upper bound from each exchange publication time.
- Hyperliquid's active asset context omits exchange publication time.
  `accept_receipt_time_for_oracle` opts into a receipt-time proxy for that
  context. Its L2 books always use their own source timestamps. Classify
  a venue oracle as external only for periods where its methodology is known.
- `perp-compile` reports book freshness and skew, reference and venue oracle
  coverage, sequence gaps, clock rejections and cashflow records.
  `book_age_at_availability_ms` describes valid accepted books at the time
  they became available, including any configured clock correction.
  `fresh_book_skew_ms` describes the source-time difference on frames where
  both books are fresh, including frames beyond the skew limit. Both fields
  report percentile upper bounds from fixed buckets and the observed maximum.
  Joined inputs still pass the strategy checks for economics and risk.
  Compiling requires a complete raw footer and writes a new output file only.
- Set `preserve_book_receipts` to `true` to retain each book's original
  `receipt_ms` along with its venue `timestamp_ms`. Track 02 falls back to
  `timestamp_ms` when reading an older tape without `receipt_ms`.
- To compile raw events directly onto a causal 10 ms clock, set
  `arrival_grid` to `{"start_ms": ..., "end_ms": ...}` and enable
  `precise_times`. Use aligned endpoints within the audited capture span.
  Each tick uses only events available through that tick. Grid mode retains
  book receipts and requires `available_at_ms` on every funding witness.
  `require_witness_availability` also enforces this requirement in sampled
  mode. Missing funding slots remain a separate replay coverage check.
- Supply an independent equity reference as `reference.kind = "external"`
  with observations containing `available_at_ms` and an `oracle` object
  from the replay schema. Include ordered `equity_sessions` with the
  availability time of each calendar or halt update and the checked company
  action window. A later publication cannot refresh an earlier frame.

## Lighter subscription clock evidence

New Lighter recordings include `request_sent_at_ms` on matched subscription
replies. With local send time `s`, receipt time `r`, and the venue publication
time `p`, the publication clock offset lies between `p - r` and `p - s`,
assuming the reply is stamped after the matching request. The compiler
expands each interval for millisecond precision and `drift_margin_ms`, then
intersects the eligible intervals for that leg and connection. It subtracts
the positive upper bound from the venue timestamp. The policy applies only
after the evidence arrives and expires after `valid_for_ms`. Missing or
conflicting evidence makes that leg unavailable, and disconnects reset it.

Set `legs[i].lighter_clock` on a Lighter leg to opt in. The measured run used
`{"max_rtt_ms":750,"valid_for_ms":360000,"drift_margin_ms":10}`. The compiler
checks that the committer stamp precedes the publication stamp and retains
that observed lag when shifting the book. This uses the assumption that the
publication clock bound also covers the committer clock. The request bounds
the publication clock directly. Older recordings without the probe field can
still use the strict clock policy or an explicit sensitivity bound.
[Lighter timestamp update](https://t.me/s/lighter_api_updates?before=119)

### Track 03 public trade replay clocks

In `track01_track02_shadow --track 3 --replay`, set `now_ms` to collector
availability and `recv_ms` to collector receipt. Write rows in availability
order and preserve collector sequence and within-message order for ties.

When venue execution time has a calibrated projection, add `venue_clock`
to the target `track3_print` row. The object contains `source_ms` and
`collector_minus_venue_ms`. For Lighter, derive `source_ms` from
`transaction_time_us` rounded down to milliseconds. The normalized Lighter
`source_time_ms` records block open. A subscription request brackets the
publication clock and requires separate evidence to bound the sequencer clock.

The replay validates `0 < source_ms + collector_minus_venue_ms <= recv_ms <= now_ms`.
It uses the projected time for quote activation, cancel effectiveness, and
cancel-in-flight eligibility. Freshness uses collector receipt, and risk and
turnover recognize the fill at `now_ms`. Tapes that omit `venue_clock` use
`recv_ms` for matching.

## Archived equity reference and sessions

For paper research, the retired helper `prepare_equity_replay.py` (archived in
Git history) previously attached an archived Nasdaq intraday chart and a
reviewed session to a capture configuration. It checked the equity and date,
converted the chart's New York wall times to UTC, and filtered the regular
session. Supply the open and close for the specific day, including any early
close, and review the Nasdaq holiday, halt, dividend and split records for the
proposed coverage window.
[Nasdaq market hours](https://www.nasdaqtrader.com/content/technicalsupport/nasdaq_sys_hours.pdf),
[trading calendar](https://nasdaqtrader.com/Trader.aspx?id=Calendar),
[halt RSS](https://www.nasdaqtrader.com/Trader.aspx?id=TradeHaltRSS),
[market data and corporate actions](https://www.nasdaq.com/market-activity/economic-calendar)

```json
{
  "underlying_id": "NASDAQ:NVDA",
  "trade_date": "2026-11-06",
  "opens_et": "09:30",
  "closes_et": "16:00",
  "actions_clear_through_et": "16:00",
  "halts": []
}
```

An entry in `halts` has `starts_et` and `resumes_et` local time strings.
Use `null` for a halt without an observed resumption. The compiler applies
each halt or resumption at its effective time in a historical run.

```sh
target/release/cross_venue perp-compile recordings/nvda-reviewed.json \
  recordings/nvda-raw.ndjson recordings/nvda-reviewed.ndjson
target/release/cross_venue perp-replay recordings/nvda-reviewed.ndjson
```

The importer keeps the base config's paper order policy and venue oracle
settings. Each minute price becomes an `equity_minute_close` only after the
minute ends and the modeled publication delay elapses. The default delay is
60 seconds. The separate reference age allows one minute between updates.
Venue book and oracle limits still apply. Archived charts carry trade-minute
labels, so the delay is a research assumption. When the recorder observed
each bar as it appeared, set `reference.kind` to
`observed_equity_minute_bars` and supply `underlying_id` and a `bars` array.
Each bar carries a UTC minute-end `ends_at_ms`, its first receipt
`available_at_ms`, and a decimal string `close`. The compiler exposes a bar
from its recorded receipt and measures reference age from the minute end.
Minute ends must increase and receipt times must be nondecreasing.
Point-in-time quote archives can use the `external` reference path.
[Nasdaq market data](https://www.nasdaq.com/market-activity)

## Research orders and funding

Review each venue's native market, contract multiplier, payout convention,
price grid, fees and collateral. The example configurations contain illustrative
economic assumptions. They do not certify live market equivalence. To enable
paper orders, explicitly set `paper_entries` and the two paper capacities.
Choose a chronological holdout via `trade_from_ms`.

Each optional `legs[i].funding` rule specifies `raw_rate_scale` and
`uncertainty_bps`. The compiler uses Lighter's current estimate and
Hyperliquid's context funding field to build at most one forecast for the next
configured payment. Once that payment time passes, a stale estimate cannot
become the next forecast. Archive settled rates separately. Supply
`settlements` as two arrays of reviewed payment records with normalized
per-interval rates, schedule times and the actual notional price used for each
payment in `oracle_price`.
The replay fails on missing cashflows for held legs. The public Hyperliquid
funding history supplies rates and timestamps, and settlement prices require
additional data. [Lighter SDK](https://github.com/elliottech/lighter-python),
[Hyperliquid funding history](https://hyperliquid.gitbook.io/hyperliquid-docs/for-developers/api/info-endpoint/perpetuals)

A capture folder is excluded from Git. Preserve the raw recording, coverage
report, exact configuration and replay report together to reproduce a run.

## Oasis research archive

The rolling runner checks capture-user free space before processing orphan
files and before starting each window. `--min-start-free-gib` defaults to
4 GiB and applies to both the output and quarantine paths. Below the
threshold the runner waits and keeps its watchdog active. The archive
process remains responsible for shipping and verified eviction.

### Current rolling capture

The deployed Oasis units run `scripts/perp_rolling_runner.py` with
`--window-duration 36900s` and `--evict-below-free-gib 16.0`. A completed window
is sealed as `{region}-{stream}-{UTC}-wNN.ndjson.gz`, and `scripts/flywheel_sync.py`
writes `<window>.ndjson.gz.bronze_manifest.json` for it. An interrupted window
moves to `quarantine/` with a `{campaign_id}.quarantine_manifest.json`
(`manifest_kind = quarantine_partial`, `split_role = quarantine_diagnostic`,
`sealed_cleanly = false`), so `selection_dev` never contains a short capture.
Each window also writes `{campaign_id}.window_health.json` with pre and post
`chronyc tracking`, the cgroup `cpu.stat` delta and stall observations.
`--stall-warn-secs` and `--max-intra-window-stall-secs` add a stall-age watchdog.
The `Type=notify` units feed `WatchdogSec` from `WATCHDOG_USEC/2` capped at 15 s,
and a stop first halts the watchdog thread, joins it, then sends `STOPPING=1`.
Shipping verifies the remote byte length and SHA-256 before writing
`.upload_receipt.json`, and a window whose Drive handoff is incomplete is not
evicted. `scripts/archive_public_capture.py` shards an archive by UTC hour, not
by the capture window.

For a multi-venue campaign, keep public L2 updates and snapshots alongside
the public trade tape. Preserve depth on both sides, sequence and transport
events, and source and receipt timestamps. Count validated L2 bytes after
sealing each shard. Coinbase spot prices provide a crypto reference and
are excluded from execution and the execution-venue byte target.

Archive venue oracle or mark context and the funding estimate with its
next payment time. Keep a separate payment history with per-payment rate,
exchange timestamp and first response receipt. For an endpoint without a
publication timestamp, retain the request and receipt times and leave the
publication time unknown. The compiler and funding study consume these
observations only after they were available. Keep any reviewed payment
valuation or witnessed settlement evidence separate from the rate history.

Preserve first-seen independent equity minute prices, session and halt
evidence, corporate actions, and the market terms used to size and price
the simulated orders. The [Oasis replay results](PERP_RELATIVE_VALUE.md#oasis-holdout-2026-11-12)
document the research policies and the archived artifacts they consume.

### Backpack perpetuals

`-backpack` takes uppercase USDC perpetual symbols such as
`ANT.US_USDC_PERP` or `BTC_USDC_PERP`. Each market has its own connection
and subscribes to `depth`, `trade` and `markPrice`. After subscribing, the
recorder archives one REST depth snapshot as `backpack_snapshot`. Deltas
that arrive meanwhile stay in the socket buffer and follow the snapshot in
the file. A delta whose `U` is not the previous `u + 1` ends the
connection, and the reconnect starts a new epoch with a fresh snapshot.
Trades keep price, quantity, maker side, trade ID and both venue times.
Maker and taker order IDs are dropped.

To rebuild a book, take the snapshot's `lastUpdateId`, skip deltas with
`u <= lastUpdateId`, and start at the first delta whose `U..u` covers
`lastUpdateId + 1`. Key levels by numeric price, because the snapshot and
the deltas format the same price differently (`85.00` and `85.0`).
Quantities are absolute and a zero quantity deletes the level. Event times
`E` and `T` are microseconds. Mark-price messages carry the index price and
the funding-rate estimate for the next hourly settlement, not a settled
payment.
[Backpack streams](https://docs.backpack.exchange/#tag/Streams)

```sh
feeder/perp-capture -backpack ANT.US_USDC_PERP,SPY.US_USDC_PERP \
  -precise-times -gzip -duration 15m -output recordings/backpack.ndjson.gz
```

### Extended × Lighter synchronized capture

Record both BTC and ETH books and trades on one receipt clock. Extended
metadata must identify each requested market as an active perpetual CLOB.
Each Extended market and stream has its own WebSocket and sequence.
The compiler applies absolute quantities from depth deltas, deletes
zero-quantity levels and waits for a fresh snapshot after a gap.
Lighter trades use a separate connection from the clock refresh and retain
only the public trade fields needed to model fills.
[Extended market data](https://api.docs.extended.exchange/) ·
[Lighter clock calibration](#lighter-subscription-clock-evidence)

```sh
feeder/perp-capture -lighter 1,0 -lighter-trades -lighter-clock-refresh 4m \
  -extended BTC-USD,ETH-USD -extended-index -coinbase BTC-USD,ETH-USD -duration 15m \
  -output recordings/extended-lighter.ndjson
```

`-extended-index` subscribes to the official index on its own connection per
market. The archive retains the index calculation, publication and receipt
times. A sequence gap or disconnect invalidates the oracle independently
of the order book. Set `external_oracle: true` on the Extended compiler leg
to use that feed in basis replay. The index is an input to price validation.
Funding amounts and the associated settlement evidence remain separate.
[Extended index stream](https://api.docs.extended.exchange/#index-price-stream) ·
[Oracle methodology](https://docs.extended.exchange/extended-resources/trading/oracle-prices)

On Oasis, the initial 48-hour campaign started on 2026-11-13 at
11:13:37 UTC. It seals approximately 15-minute shards after a 90-second
transport check and reserves 10 GiB of free disk. Each segment manifest
records source counts, sizes, times and checksums. The campaign snapshots
public market metadata and fee schedules at launch and every six hours.
The first full shard logged one Extended ETH trade read timeout during
a quiet interval. Starting with shard 003, the collector uses WebSocket
ping/pong to detect a failed Extended trade connection and permits
healthy idle streams. The archive records the collector hash transition
in `collector-versions.json`.
Select the metadata version for the shard being replayed. The replay
command and fee assumptions are in
[execution attribution and hedged exits](PERP_RELATIVE_VALUE.md#execution-attribution-and-hedged-exits-2026-11-13).

## First recordings

The 2026-11-06 UTC recordings contain about five minutes of ETH/BTC and
NVDA/TSLA data, plus a two minute ETH comparison with both book transports.
The table uses a 750 ms book skew limit and 2.2 s maximum book age. Joined
frames have both synchronized books and the required fresh reference inputs.

| Market and book transport | Frames | Synchronized | Joined |
| --- | ---: | ---: | ---: |
| ETH WebSocket | 1096 | 43 | 32 |
| BTC WebSocket | 1096 | 46 | 32 |
| NVDA WebSocket | 1085 | 60 | 0 |
| TSLA WebSocket | 1085 | 66 | 0 |
| ETH comparison WebSocket | 420 | 12 | 5 |
| ETH comparison REST | 420 | 40 | 5 |
| ETH comparison REST with a 50 ms clock bound | 420 | 139 | 139 |

The 50 ms bound is a sensitivity assumption. The largest rejected lead in
that recording was 31 ms. The assumed bound has no independent calibration.
ETH and BTC basis replays submitted zero orders under the recorded parameters.
The recordings did not span a settlement for a held position. The public
stock books were available, while the independent equity price check returned
HTTP 401 and company action coverage was unavailable. The RWA runs exercised
coverage checks only. [Pyth price endpoint](https://docs.pyth.network/api-reference/hermes/latest-price-updates)

## Audited funding cashflows

The funding audit supports Lighter, Hyperliquid core and the USDC-settled
Entropy and trade.xyz perpetuals. For HIP-3, use the full native coin in the
Hyperliquid policy (for example, `io:NVDA` or `xyz:NVDA`). Both the market
rate and witness receipts must name this exact coin. The compiler also matches
the policy to the leg's venue before attaching it.
A proof archives the venue responses, contract and witness policy,
the result for each requested hourly slot, and the accepted unit cashflow
intervals. The audit command reconstructs those intervals from the archive.

```sh
slot=1793991600000
target/release/cross_venue perp-funding-proof lighter \
  examples/eth_lighter_funding_evidence.json "$slot" "$slot" > recordings/llp-proof.json
target/release/cross_venue perp-funding-proof hyperliquid \
  examples/eth_funding_evidence.json "$slot" "$slot" > recordings/hlp-proof.json
target/release/cross_venue perp-funding-audit lighter recordings/llp-proof.json
target/release/cross_venue perp-funding-audit hyperliquid recordings/hlp-proof.json
target/release/cross_venue perp-compile examples/eth_capture.json \
  recordings/eth-raw.ndjson recordings/eth-settlement-replay.ndjson \
  recordings/llp-proof.json recordings/hlp-proof.json
target/release/cross_venue perp-replay recordings/eth-settlement-replay.ndjson
```

Use nominal UTC payment slots in milliseconds. A request can cover one slot
or an inclusive range of up to 24 hours. Select public witnesses with verified
market positions. Lighter checks the market's reported value and percentage
rate against signed, undiscounted position receipts from public pools. Its
funding notional uses the mark price. Hyperliquid matches the published
market payment time and rate to at least two distinct ledger witnesses and
uses the intersection of their cash per base unit intervals. Its funding
notional uses the spot oracle. The example's receipt tolerances are explicit
model inputs at the displayed quote precision. When a Hyperliquid ledger
response reaches 500 rows, the collector subdivides its time window and
retries within its public request budget.
[Lighter funding prefix sum](https://assets.lighter.xyz/whitepaper.pdf),
[Lighter position funding schema](https://github.com/elliottech/lighter-python/blob/main/docs/PositionFunding.md),
[Hyperliquid funding](https://hyperliquid.gitbook.io/hyperliquid-docs/trading/funding)

An attached archive is reconciled again and matched to the replay's venue,
native market, base units, settlement currency and cadence. Pass a hyphen
in place of one proof when only the other venue is available. Only events
inside the captured replay are emitted. The replay requires evidence for
every funding slot crossed by a held leg and rejects duplicate exact-price
and witnessed records for the same slot.

Witness cash bounds are expressed for one long base unit. A short reverses
the sign and the order of the bounds. The report's funding and realized PnL
use the lower cash outcome and include separate upper bounds. The
`funding_guard_ms` interval reserves time on either side of the nominal slot.
It must stay within `1..=60_000` ms and at most a quarter of the configured
funding interval.
Paper fills pause in that window and new entries require an execution
window outside it. This separates nominal replay booking time from the
exchange event time and the second precision of Lighter's public receipts.

Funding forecasts still use only observations available at the signal.
Lighter's context supplies its last settled epoch and mark price. Repeated
context messages from a completed epoch cannot become next-slot forecasts.
The witnessed payment archive contributes to cash accounting during replay.

### Prospective publication receipts

Use `cross_venue perp-funding-observe VENUE POLICY SLOT_MS` for one current
hourly slot. The command records the full HTTP response body's SHA-256, UTC
receipt time and monotonic request and receipt offsets for each public market
and ledger call. The latest receipt bounds when this collector had the complete
proof. Ledger timestamps still determine which position owed funding. A
publication receipt is available only for an observation completed within ten
minutes of its slot. A rate or nearby oracle quote alone does not prove the
funding amount.

Use [the independent funding observer](../scripts/capture_funding_publications.py)
with a protected JSON list containing one `venue` and `policy` per contract.
Choose `hyperliquid` or `lighter` and give the path to the corresponding
public witness policy. Run it at least 60 seconds after the hour and retry within
the same observation window for missing witnesses. It records partial attempts
separately and preserves the first complete proof. It calls public endpoints
and does not require exchange credentials.

For continuous replay, pass one JSON array of observed proofs per leg to
`perp-compile --precise-times`. The compiler reaudits each proof, checks the
contract, and emits its witnessed settlement on the first frame at or after the
receipt time. Exact 10 ms compilation requires publication receipts. Retain
proof files outside Git, including the unverified attempts.

To audit round trips in `basis-portfolio-replay`, opt in to
`execution_latency.episode_ledger` in the replay configuration. It requires
`execution_mode = sequential_bounded` and the same-kernel evaluator; the legacy
replay rejects it. Use the `episodes`
and `decision_path` fields only when the ledger status is `reconciled`. The
ledger accounts for entry, exit, recovery and verified funding cash. The existing
native summary remains available when the ledger cannot allocate the costs.

The 2026-11-06 ETH capture crossed the 20:00 UTC payment in 33 minutes of
public data. Both clock policies emitted one audited settlement per leg in
the first frame after the slot. The strict replay joined 443 of 6,952 frames,
and the replay with an assumed 50 ms clock bound joined 2,094. Both paper
books remained flat under the configured fee and edge policy. The conditional
funding for one ETH long on Lighter and short on Hyperliquid was
0.00111796–0.00111894 USDC before trading costs. The local manifest at
`recordings/2026-11-06-settlement/manifest.json` indexes the evidence,
parameters, coverage and replay reports by SHA-256.

## Recorder keepalive and transport comparison

The 2026-11-07 UTC capture recorded ETH, BTC and NVDA for six minutes with
zero disconnects and zero Lighter book nonce gaps. All comparisons below use
the same 1,323 frames per pair, the strict clock policy, a maximum book age of
2.2 seconds and a maximum book skew of 750 ms.

| Hyperliquid book mode | ETH joined | BTC joined | NVDA synchronized |
| --- | ---: | ---: | ---: |
| WebSocket | 3 | 6 | 144 |
| REST | 19 | 20 | 564 |
| Freshest | 21 | 24 | 606 |

The largest rejected Lighter clock lead was 29 ms. Under the separate 50 ms
sensitivity assumption, freshest joined 546 ETH and 562 BTC frames. Both
crypto pairs stayed flat in every paper holdout under the configured fees
and edge thresholds. NVDA was a book coverage check pending independent
equity reference and session data. The local manifest at
`recordings/2026-11-07-heartbeat/manifest.json` indexes the capture and all 18
replays by SHA-256.

## Measured clock and equity session replays

The five-minute clock capture on November 7 used the same Hyperliquid dual
book source and strategy settings across both clock policies. Two Lighter
replies per market gave padded publication clock intervals of −267 to 188 ms
for ETH and −266 to 190 ms for BTC. The compiler used the conservative upper
end of each interval. All 629 ETH and 985 BTC Lighter clock rejections seen
under the strict policy cleared with these connection-specific bounds.

| Market | Frames | Strict joined | Joined with subscription evidence |
| --- | ---: | ---: | ---: |
| ETH | 1,034 | 238 | 538 |
| BTC | 1,034 | 189 | 545 |

For the earlier November 6 equity capture, Nasdaq and the archived stock
charts put the regular session at 14:30–21:00 UTC. The halt, ex-dividend and
split records reviewed for that day did not list NVDA or TSLA. Each chart
supplied 390 regular-session minute prices. The older venue recording lacks
subscription probes, so its primary results use the strict clock policy.

| Market | Frames | Strict joined | Joined with a 50 ms sensitivity bound |
| --- | ---: | ---: | ---: |
| NVDA | 1,085 | 39 | 91 |
| TSLA | 1,085 | 40 | 101 |

The real after-hours NVDA control contributed zero eligible session frames
out of 1,323. Paper entries remained zero across all samples. Sparse equity
books and oracle coverage limited estimator warmup in the equity holdouts.
Contract equivalence and fees retain the replay configurations' research
assumptions. The local `recordings/2026-11-07-rwa/manifest.json` preserves
the chart and session sources, clock replies, configurations and reports.

## Longer RWA capture and execution checks

Choose the recording window from the reviewed underlying session. For an
hourly funding schedule, a 57-minute window from 10:01 to 10:58 New York time
fits between payments. Keep a fixed training cutoff and apply it through
`trade_from_ms`. The example below records the two equity markets with
independent per-market REST polling and the five-level WebSocket feed.

```sh
feeder/perp-capture -lighter 110,112 -lighter-clock-refresh 4m \
  -hyperliquid xyz:NVDA,xyz:TSLA -hl-fast-book -hl-snapshot-interval 1s \
  -duration 57m -output recordings/equity-session.ndjson
```

Use `hyperliquid_book_mode: "freshest"` on the Hyperliquid leg. An accepted
WebSocket book contributes its five displayed levels and a REST book
contributes the levels in that snapshot. The recorder polls the two REST
books concurrently. On Lighter, use a calibration lifetime longer than the
refresh interval. Each planned reconnect is counted in
`lighter_clock_refreshes` and invalidates the previous book and calibration
until new subscription evidence arrives. A 125-second transport check on
both equity markets received five-level WebSocket books about every 539 ms
at the median. Four scheduled Lighter refreshes yielded new clock evidence.
[Hyperliquid subscriptions](https://hyperliquid.gitbook.io/hyperliquid-docs/for-developers/api/websocket/subscriptions)

The estimator skips samples with temporarily stale external oracles. It
resets after a gap beyond `basis.max_sample_gap_ms`, a session interruption,
an oracle mismatch or a regressed book. A 15-second sample gap policy on the
previous regular-session recording raised the longest uninterrupted sample
sequence from 2 to 23 for NVDA and from 2 to 22 for TSLA. The holdout reached
one basis-ready frame on NVDA and submitted zero paper orders on both names.

`holdout_basis_ready_frames` counts scored observations after training.
`entry_signals` counts executable plans evaluated while the runner is flat.
`paired_entries` counts balanced opens, including partial opens retained at a
valid close lot. The opening and closing execution arrays follow the pair's
leg order. Slippage is the signed cost against the same-side touch at IOC
submission. Depth impact uses the touch of the later book that simulated
the fill. The report records fills without a valid submission touch
separately. Unhedged size, duration and any halt remain visible beside the
fill counts.

For a replay with zero entries, inspect `entry_diagnostics.blocked_by_gate`.
It counts the first blocking check on each flat holdout frame. Per-leg
failures use the pair's leg order in `blocked_by_leg`. The reported maximum
absolute z-score is from flat scored frames. The best net edge is measured
after size and budget checks and includes candidates below the configured
edge threshold. A missing edge value means no candidate reached that check.
For an IOC that resolves without a fill, `unfilled_by_gate` records its
terminal price or depth check, or the last condition it was waiting for at
expiry. An outstanding IOC at the end of the recording stays in its open
phase.

On the five-minute November 6 recording, each 15-second gap replay had 648
holdout frames and zero submitted IOC orders. The first blocking checks were
as follows.

| First gate | NVDA | TSLA |
| --- | ---: | ---: |
| Lighter book missing | 335 | 270 |
| Hyperliquid book stale | 208 | 244 |
| Pair timestamp skew | 83 | 108 |
| Lighter oracle stale | 21 | 26 |
| Basis below entry threshold | 1 | 0 |

NVDA's one scored holdout frame had an absolute z-score of about 0.266,
below the configured 2.5 entry threshold. TSLA's holdout never reached
scoring. Neither sample reached the net edge calculation.

## Binance same-process reference capture

The opt-in `-binance ETHUSDT,NVDAUSDT,SNDKUSDT` sources preserve native BBO fields and enable precise wall/monotonic receipt and availability clocks for every source in the same collector. They do not change the live SHM feeder. See [Binance A/B runbook](archive/ledgers/BINANCE_REFERENCE_AB.md) for independent-book compilation, frozen windows, provenance and resource limits.
