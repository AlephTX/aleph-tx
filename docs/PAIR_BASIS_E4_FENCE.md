# Pair Basis E4 after a submitted Arcus 429

This is an offline diagnostic for the 38-pair workload. The
[release gates](LIVE_TRADING.md) still require all five independently
observed cases. A bound on a failed run cannot certify a flat slot.

## Why at most 15 of 38 can be verified after the first Arcus primary hits a 429

The [capacity model](../scripts/pair_basis_stop_capacity.py) starts with
15 Hyperliquid-family primaries and 23 Arcus primaries. All hedges are
on the Hyperliquid family. The [portfolio](../src/runtime/pair_basis_portfolio_shutdown.rs)
dispatches serially. A [hedge](../src/strategy/pair_basis_shutdown_matched.rs)
requires a proven primary fill. The [budget](../src/strategy/pair_basis_shutdown_budget.rs)
limits writes to 30 seconds and verification to 40 seconds.

A 429 on placement, a direct receipt lookup or a bound recovery lookup
fences further Arcus writes. A placement limit leaves the intent pending
and prevents the [recovery lookup](../src/strategy/pair_basis_shutdown_proof.rs).
The reserved final listing and account reads can check a previously
dispatched slot. They cannot prove the disputed order's terminal fill,
dispatch the missing hedge or close an untouched Arcus position.

Let A count distinct Arcus primary slots dispatched through the affected
submission, including it. A second reduction on a partially filled pair
counts once. Under the existing serial protocol, with no other closure
path and the initial E4 positions intact, 23 − A more Arcus primaries
are blocked. Assume optimistically that all 15 Hyperliquid primaries and
all earlier Arcus pairs finish successfully.

| A | Untouched Arcus primaries | Ceiling with the current intent open | Ceiling if the current pair alone can also close |
|---:|---:|---:|---:|
| 1 | 22 | 15 | 16 |
| 2 | 21 | 16 | 17 |
| 22 | 1 | 36 | 37 |
| 23 | 0 | 37 | 38 |

The ceilings are 14 + A and 15 + A. The last column is hypothetical.
A fully proven, filled primary, a permitted hedge and subsequent proof
of both legs would all be necessary. A proven rejection or a partial
fill can still leave exposure. Reordering cannot improve the worst
case at the first Arcus primary. The observed number of flat slots
alone cannot identify the trigger or establish A.

## Read the risk on omitted Arcus primaries

After a write has occurred, the final sweep can sometimes describe the
remaining 22 pairs without contacting Arcus again. The original reserved
listing and account reads for a dispatched market cover the same Arcus
account's other markets. The [projection](../src/runtime/venue_port_live_arcus_projection.rs)
looks up those two completed responses by account address, index and exact
monotonic sweep fences. Both the standalone listing and the account round's
second listing must be complete and empty for the market. A missing,
busy, interrupted, stale or superseded round produces no observation.
No TTL snapshot, extra request or wait is permitted.

The [portfolio diagnostic](../src/runtime/pair_basis_portfolio_fenced_observation.rs)
applies only to an undispatched slot with an omitted Arcus primary. It
also requires the matching Hyperliquid-family hedge sweep, authoritative
in-window snapshots, no orders or cancellations for either leg, and a
journal without outstanding intent or confirmation. Both checks must
complete within the original deadline. The failure reason retains a
fixed category in the existing `shutdown_unverified` record when the
journal append succeeds.

| Category suffix after `arcus_fenced_pair_` | Meaning |
|---|---|
| `unchanged` | Both quantities match the initial observation and are nonzero, equal and opposite. |
| `changed` | At least one quantity differs, including a change to zero. Investigate both legs. |
| `imbalanced` | The quantities are unchanged and have a nonzero net amount. |
| `unknown` | Required evidence is missing or both observations show two zero quantities. |

All four categories keep the omitted slot unverified and block clean
restart. The disputed submission itself remains a separate pending intent.
Two point observations cannot establish intermediate activity, execution
prices, terminal order identity or continuous risk neutrality. They cannot
authorize an order, clear the lock, reconcile the journal or earn E4 credit.
An earlier pool check without a dispatched Arcus market supplies no final
read for these diagnostics.

The [loopback matrix](../src/runtime/pair_basis_portfolio_stop_matrix_tests.rs)
checks both first-Arcus 429 outcomes. The 22 untouched pairs have the same
two nonzero quantities in each outcome. Both still verify only 15 slots.
The synthetic ledger distinguishes 45 from 46 residual legs. The
[HTTP assertions](../src/runtime/pair_basis_portfolio_stop_http_tests.rs)
require exactly the original three listings and three account reads after
the disputed request, with no new order, pool probe or lookup. The
[adapter fixture](../src/runtime/venue_port_live_arcus_projection.rs)
separately checks that all 22 projections reuse a single Arcus listing
and one account round, four physical loopback requests in that fixture.

## Inspect a retained failure

Use the existing private archive directory, owned by the reviewer without
group or other access. It must have a canonical absolute path. Only the
original four receiver files named `rate_limit.{meter,orders,http,witness}.json`
are read. No account access, network lookup, service control or order
submission is involved.

```sh
python3 -BS scripts/pair_basis_e4_fence.py --archive "$archive"
```

* Exit 1 reports `INCOMPLETE_EVIDENCE` with aggregate counts only.
  Exit 2 means the prefix could not be checked. Neither authorizes trading.
* AE44 phase 1 anchors the local handler. AE45 must cover its start.
  AE41 sequence and clock checks run through the last received runner
  attempt. AE43, AE46 and AE47 must agree on the order binding and the
  single 429. A receipt needs a matching prior 200 or 202 placement.
  The trigger is `placement`, `direct_receipt` or `recovery_receipt`.
* A failed process can leave no successful systemd exit or closing AE45.
  A reported runner change or exit weakens attribution. The prefix cannot
  prove identity, a complete tail, the initial positions or a final flat
  count. A claimed later terminal, a dependent hedge or another Arcus
  submission is flagged and earns no extra slot.
* Keep complete independent supervisor, journal, timing, account and
  capacity evidence separate. Never fill gaps using synthetic frames.
  The [regression suite](../scripts/test_pair_basis_e4_fence.py) exercises
  three failure stages at each of the 23 primary slots and a second
  submission for a partial pair. These are synthetic tests only.

## Inspect the last 38 journal sessions separately

On the authorized host, use closed, private journals and the original
portfolio. The optional archive is the four-file receiver prefix described
above. Use canonical absolute paths. No new network or account reads occur.

```sh
python3 -BS scripts/pair_basis_e4_residual.py \
  --portfolio "$portfolio" --journal-dir "$journals" --archive "$archive"
```

The [reader](../scripts/pair_basis_e4_residual.py) requires 38 distinct
configured slots, 23 Arcus primaries, a common session interval and the
last shutdown marker from each file. It never falls back to an earlier
session. For an untouched leg with no intent it can try a unique scope
observed on the same venue in those sessions. The original ordered session
binding must still match the portfolio, markets and both scopes. Without
sufficient scope data, the session contributes to `unbound_sessions` and
earns no category. A wrong binding, repeated tail, shutdown intent on a
tagged slot, unresolved count on that slot or malformed category prevents
the summary. File contents and identities are rechecked before reporting.

`unverified_categories` counts only the fixed labels reported in the
journal. Neither these claims nor a clean marker prove the positions or
the absence of writes. A matching count does not tie these wall-clock
records to the monotonic receiver prefix. The reports stay separate with
`sources_linked=false`, even if both mention 22 slots. Exit 1 is an
incomplete diagnostic. Exit 2 means at least one requested source was
unavailable or inconsistent. Neither permits restart or earns E4 credit.

## Limits of alternative recovery paths

* A passive, authenticated venue order and fill journal could help resolve
  the disputed order. It would need the exact account, market, client and
  venue order identifiers, side, size, cumulative fills, terminal state,
  sequence continuity and independent local timing. The current
  [private stream](../src/exchanges/arcus/private_ws.rs) can perform
  active backfill. The Pair Basis [live port](../src/runtime/venue_port_live_arcus.rs)
  has no independent passive proof path for this stop. Even such a proof
  would leave the remaining 23 − A untouched primaries.
* [Native conditional orders](https://docs.arcus.xyz/concepts/perpetuals/order-types.md)
  depend on price triggers. A stop signal does not guarantee a trigger
  or fill. [Cancel all](https://docs.arcus.xyz/api-reference/exchange/cancel-all-open-orders.md)
  can also cancel untriggered protection. The
  [dead man's switch](https://docs.arcus.xyz/api-reference/exchange/schedule-cancel-all-dead-mans-switch.md)
  cancels orders and does not flatten positions.
* A [batch](https://docs.arcus.xyz/api-reference/exchange/place-batch-orders.md)
  can have partial success. An asynchronous acknowledgement leaves
  individual outcomes open. The entry-plus-protection group has no
  cross-venue atomicity. Concurrent primary submissions would also break
  the [serial evidence contract](../scripts/pair_basis_e4_chain.py).
* The [rate table](https://docs.arcus.xyz/api-reference/rate-limits.md)
  describes one order pool per subaccount across markets and transports.
  A 429 alone does not identify exhaustion of that pool. If it is depleted
  and there are no other credits, even one immediate action followed by
  one per ten seconds takes at least 210 seconds for 22 actions. This
  illustrative constraint is independent of the hard fence. No retry or
  live fault is needed to establish the bound.

## Observed cancellation charges

Public Arcus documentation checked on 2026-12-29 UTC disagrees about
`cancelAllOrders`. The [endpoint](https://docs.arcus.xyz/api-reference/exchange/cancel-all-open-orders.md)
lists one request unit, the [rate table](https://docs.arcus.xyz/api-reference/rate-limits.md)
lists 1,000 cancel units and the [usage endpoint's embedded OpenAPI](https://docs.arcus.xyz/api-reference/public/get-current-rate-limit-usage.md)
lists 5,000. The two endpoint specifications identify version
`openapi-2026.12.28`. None establishes the deployed debit. Both the rate
table and usage endpoint describe `nextAvailableMs` as a relative delay.

A nonempty listing can cause the Arcus port to send a market cancel-all
in the initial or final sweep. A fenced final listing is read-only.
AE41 code 14 identifies that action but cannot establish its charge.
Code 15 can be represented before the stop. Arming or refreshing a
scheduled cancel draws from the cancel pool and has separate quotas.
A count of scheduled calls cannot establish that combined budget.

The [observed capture audit](../scripts/pair_basis_stop_capture.py)
blocks either action from the runner in the inclusive minute before the
stop through verification. The reasons are
`unverified_arcus_cancel_all_charge` and
`unverified_arcus_schedule_cancel_charge`. A generic pool headroom
assertion does not resolve either gap. Historical exercise units remain
unchanged. Resolution requires authoritative applicable charging rules
and independent evidence covering actual debit, competing use and quotas.
