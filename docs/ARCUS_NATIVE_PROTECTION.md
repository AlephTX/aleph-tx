# Arcus protection during a Pair Basis stop

An Arcus 429 on the first primary leaves 22 other Arcus primaries
undispatched under the [existing fence](PAIR_BASIS_E4_FENCE.md). No
reviewed Arcus primitive guarantees a reduction of these 22 positions
on receipt of a local stop signal within the 30-second E4 write window.
All 22 opposing hedges are on a different venue family. A primary fill
alone can leave a new imbalance. E4 verification ends at 40 seconds.
The 38-slot [runner budget](../src/strategy/pair_basis_shutdown_budget.rs)
of 65 seconds for writes and 80 for verification does not lift the fence.

The January 1, 2027 UTC refresh checked the public release notes,
the [public version](https://api.arcus.xyz/) and the
[cancel and usage specifications](PAIR_BASIS_E4_FENCE.md#observed-cancellation-charges).
It did not exercise any order or cancel endpoint.

## Cancellation can race with the fill

The [mainnet changelog](https://docs.arcus.xyz/changelog.md) describes
the matching change under `production-v1.23.0`. The two version probes
around that documentation read both returned `b23fe70`. The
[release check](../scripts/pair_basis_arcus_release.py) retains
`UNRESOLVED` until a release can be verified. Matching build identifiers
cannot date a rollout or establish which engine handled an earlier order.

* Under the published rules, a non-ALO order may execute before an in-flight
  cancellation applies. A GTT remainder can then be canceled. The engine
  can acknowledge a cancel for an IOC or FOK without interrupting it.
* The [latency guide](https://docs.arcus.xyz/guides/latency.md) describes
  a priority lane for cancels. Priority gives no terminal guarantee.
  [Cancel responses](https://docs.arcus.xyz/api-reference/exchange/cancel-order.md)
  can be asynchronous. A canceled remainder and a positive fill can coexist.

The exercise below tests both an optimistic cancel-first ordering and a
match-first ordering. It makes no claim about which deployed version,
or which sweep implementation, chooses a given ordering.

## Native order capabilities

| Mechanism | Relevant constraint | Implication for a stopped pair |
|---|---|---|
| [Position TP/SL](https://docs.arcus.xyz/api-reference/exchange/place-batch-orders.md) | The leg is submitted with zero quantity. Triggering sizes it to the then-current account position in that market. One TP and one SL can be active per account and market. | A zero declared quantity can represent active protection. The size can exceed a single strategy's share. |
| [Partial and entry TP/SL](https://docs.arcus.xyz/concepts/perpetuals/order-types.md) | Partial TP/SL targets a quantity. An entry's first fill arms the children. A resting parent can refill and re-arm them after a flat snapshot. Canceling the entry cancels its children. | Bind the parent and each child through finality. A filled child leaves parent risk if the entry can still execute. |
| [Price triggers](https://docs.arcus.xyz/concepts/perpetuals/order-types.md) | Mark price must cross. An immediately firing trigger is rejected. A triggered market IOC has a price bound. A limit GTT can rest. An entry stop can increase exposure. | A stop signal cannot compel a trigger, executable depth or completion. GTT expiry also provides no close instruction. |
| [Reduce-only](https://docs.arcus.xyz/concepts/perpetuals/order-types.md) | Placement can trim size. Execution checks the position again. A resting GTT or ALO can stay open after another order closes the position. The maximum order size still applies. | Check the actual size, fills and listings independently. A flat position can coexist with a live order. |
| [Dead man's switch](https://docs.arcus.xyz/api-reference/exchange/schedule-cancel-all-dead-mans-switch.md) | The REST switch runs a [cancel-all](https://docs.arcus.xyz/api-reference/exchange/cancel-all-open-orders.md) on expiry. Its scope includes untriggered TP/SL. The allowed lead is 5 to 300 seconds. | A successful sweep can remove protection before a price move, leaving the entire position. Acknowledgement alone cannot prove the sweep completed. |
| [Batch placement](https://docs.arcus.xyz/api-reference/exchange/place-batch-orders.md) | Up to 100 rows per subaccount. Ordinary validation can reject individual rows and forward others. A 202 leaves per-row outcomes unresolved. Entry plus children is a special bundle. | No atomic transaction spans both venue families. Dispatching primaries as a batch would change the serial evidence contract. |

The [Arcus projection](../src/runtime/venue_port_live_arcus_projection.rs)
counts every row from unfiltered open-order reads, including dormant
orders if returned. Keep that behavior. A
[status-filtered listing](https://docs.arcus.xyz/api-reference/public/get-open-orders.md)
of only `OPEN` can miss `UNTRIGGERED`. A full, truncated or contradictory
page cannot establish absence. Pre-arming protection would also conflict
with the initial clean-order check and could provoke a cancel-all.

## Reproduce the bounded counterexample

Run from the checkout with Python 3.11 or newer.

```sh
python3 -BS scripts/test_pair_basis_arcus_protection.py
python3 -BS scripts/pair_basis_arcus_protection.py --synthetic
```

The [exercise](../scripts/pair_basis_arcus_protection.py) accepts only
`--synthetic`. Exit 1 denotes `INCOMPLETE_EVIDENCE`, and exit 2 rejects
the invocation. The [tests](../scripts/test_pair_basis_arcus_protection.py)
also compare the compact result with an explicit enumeration on one to
four markets. No trial earns E4 credit.

Each illustrative pair starts with two primary lots and an opposite
two-lot hedge. No hedge is sent for an unproven primary. The disputed
submission is outside the 22-pair counts. Two lots let the exercise
distinguish no fill, a partial and a full fill without inventing trade
sizes or prices. All phases finish within the observation horizon by
assumption. No draw from a latency or price distribution is needed.

| Conditions on the 22 untouched pairs | Primary fill per market in lots | Residual legs | Imbalanced pairs |
|---|---|---:|---:|
| Existing fence, no pre-armed orders or other activity | 0 | 44 | 0 |
| Hypothetical protection swept before any mark trigger | 0 | 44 | 0 |
| Hypothetical protection, sweep in flight, effective cancel first | 0 | 44 | 0 |
| Hypothetical protection, sweep in flight, match first | 0, 1 or 2 | 22–44 | 0–22 |

The last row assumes a completed sweep of any resting remainder.
An empty order listing is compatible with **every row**. If markets can
have independent depths, the last row admits 3²² possible fill vectors.
This counts combinations in the synthetic model. It gives no probability
or estimate of live exposure. The baseline has one vector and the
overall ceiling remains 15/38 while the disputed intent is open.

If a primary filled `f` lots, maintaining an exact match would require
reducing its hedge by `f` lots. There is no single matching quantity
across all three outcomes. Independent account snapshots can narrow the
possibilities. If a different reduction can also explain the position
delta, a drop from two lots to zero remains compatible with zero, one
or two lots from the disputed order. Even proof of a partial fill and
a matching hedge would leave a nonzero pair under the hard write lock.

## Evidence worth collecting

1. Keep a clear distinction between a placement 429 and a **read** 429
   after acceptance. The [rate table](https://docs.arcus.xyz/api-reference/rate-limits.md)
   distinguishes `ip`, `account_empty` and `account_partial`. The
   [placement schema](https://docs.arcus.xyz/api-reference/exchange/place-order.md)
   also allows `unknown` and omitted fields. Correlate any echoed client
   IDs inside the private collector. Only an enum, exact-match flags
   and validated timing belong in a sanitized summary. The schema's
   whole-batch rejection statement applies to a correlated rate-limit
   rejection. It cannot be generalized to per-row validation errors,
   an absent response or a throttled receipt lookup.
2. Preserve `status`, `state`, time-in-force, `cancelReason`, original,
   filled and remaining lots, and trigger/parent metadata. The
   [single-order schema](https://docs.arcus.xyz/api-reference/public/get-order-status.md)
   describes IOC partials as `PARTIALLY_FILLED` with status `CANCELED`
   and no further implicit cancel update. A resting partial has status
   `OPEN`. A [modify cancellation](https://docs.arcus.xyz/api-reference/account/orders.md)
   marked `MODIFY_CANCELED` can precede a new state under the same order
   ID. Treat that intermediate update as unresolved.
3. Bind exact account, market, side, client and venue order IDs, original
   size and limit to the journal. Require continuous account evidence,
   independent monotonic timing and complete deduplicated
   [trade fills](https://docs.arcus.xyz/api-reference/account/userfills.md)
   totaling the reduction. The synthetic terminal controls assume these
   bindings and test only the lifecycle and quantity checks. They provide
   no authentication, private stream, deployment or hedge authority.

The [pool specification](https://docs.arcus.xyz/api-reference/public/get-current-rate-limit-usage.md)
uses signed `used`, which can be negative. Check the echoed subaccount,
compute `cap - used` without unsigned conversion and keep the existing
conservative budget. The published order pool is shared across markets
and transports. No separate reduce-only allowance was found. A 22-row
ordinary batch costs 22 order units even with zero IP base and zero
batch weight surcharge. With no further volume credits, an empty pool's
one action per ten seconds would need at least 210 seconds for 22 singles
even granting the first immediately. Neither headroom nor a retry hint
clears the lock. The [cancel charge discrepancy](PAIR_BASIS_E4_FENCE.md#observed-cancellation-charges)
also remains open.

## Checks implemented in the live adapter

The [wire parser](../src/exchanges/arcus/rest.rs) retains signed usage.
The [read path](../src/exchanges/arcus/read.rs) checks both pools and the
echoed account, including the signed 64-bit bounds for capacity and delay.
The [order budget](../src/order_budget.rs) charges at least zero usage.
This limits usable headroom to the published cap even when the wire value
is negative. A new snapshot cannot shorten a previously recorded 429
cooldown. [Shutdown admission](../src/strategy/pair_basis_shutdown_pool.rs)
continues to require an explicit zero delay and a positive remaining
balance for the live order pool.

The [order checks](../src/runtime/venue_port_live_arcus_lineage.rs)
retain a conflict when the adapter sees a modify cancellation or an
unrecognized cancellation reason. A later update can reuse an order ID,
client ID, price and size. A correct-looking replacement cannot clear the
conflict during that adapter's lifetime. The passive witness keeps its
conflicts across sequence gaps and FIFO eviction. The per-port REST
record also gates fast lookups, recovery, receipt polling and VWAP.
At the storage bound, a new conflict blocks further reliance on the
affected record set. No eviction restores eligibility. These in-memory
checks cannot prove that an unobserved modification never occurred.
Recovery after restart still needs independently retained evidence.

### How the passive witness handles disagreements

When the optional account witness is enabled, the adapter records the
quantized wire request immediately after the journal callback. It checks
for known conflicts before the callback and again before transmission.
The callback runs outside the witness lock. A conflict during that write
prevents transmission and leaves the journal entry for reconciliation.
The first venue order ID binds the registered market and client ID.
An active registration cannot be reused to retry a send.

| Observation | Decision |
| --- | --- |
| Gap or missing trade details, no contradictory evidence | Keep the existing REST verification policy and request budget. Strict passive VWAP needs complete trades. |
| A known order or fill for the client ID and empty history | Keep recovery inconclusive. Empty history cannot establish absence. |
| New venue order ID for the same registered market and client ID | Block both IDs and the client ID. |
| Same trade ID, price, size and venue execution time | Count once. A newly supplied remainder must agree with any prior observation. |
| An anonymous order later bound by the receipt | Recheck the first observation against submission, the market, the wire and any known client ID. |
| A rejected amendment, cancel, or rejection after an open order | Keep unresolved. Such a rejection cannot establish zero execution of the original IOC. |
| Conflicting trade, terminal quantity below known fills, or different locked terminal | Keep unresolved across a gap. A subsequent clean-looking response cannot clear the conflict. |
| HTTP 429 | Preserve the rate-limit reason and the existing shared order-pool fence. |

The [fill ledger](../src/runtime/venue_port_live_arcus_evidence.rs)
checks quantities and notionals before applying each new trade. Order
updates may omit a previously known client ID, time-in-force or reduce-only
flag. Omission preserves the last known constraint. A resting acknowledgement
has no final fill quantity.

For a registered IOC, every execution must be a taker fill inside the
quantized limit. A liquidation marker or an explicit position effect
inconsistent with a reduction blocks the claim. The ledger tracks the
least favorable price so a better fill cannot hide a worse one in VWAP.
Venue execution times must fit known native order timestamps. The local
first observation is compared separately against monotonic submission.
These are consistency checks. A delayed snapshot alone cannot date a send.

The [REST VWAP lookup](../src/runtime/venue_port_live_arcus_vwap.rs)
checks each fill against the available client ID, side and limit. A bound
submitted wire also constrains role to taker for IOC and maker for ALO.
GTT can execute either way. Repeated trade IDs must retain quantity, price,
side, role and creation time throughout polling. A contradiction against a
bound terminal blocks later recovery for that order on this port. A stale
quantity in an unbound pricing query, arithmetic overflow or incomplete
history cannot establish such a conflict. The price stays unavailable.
The lookup adds no HTTP request or independent source of evidence.

Each supplied remainder identifies the interval from that balance up to
the balance immediately before its trade. The ledger rejects overlapping
intervals, negative balances, overflow and observations outside the
original and final quantities. Missing details remain subject to the
existing completeness checks. The in-process witness does not satisfy
the [independent stop review](PAIR_BASIS_E4_FENCE.md#cross-check-one-disputed-ioc-against-independent-private-records).

The passive conflict ledger retains up to 512 distinct venue IDs and 512
client IDs per market. A duplicate at capacity consumes no space. A new
conflict beyond the limit blocks that market. A 257th distinct market with
conflicts blocks the account witness. This partition applies only to local
evidence. All markets continue to share the exchange rate limit. Ordinary
order, fill-order and submission caches are independently bounded at 4,096
entries each. Each order admits up to 512 unique trades. These in-memory
limits provide no cross-process deduplication or durable recovery.

The [loopback tests](../src/runtime/venue_port_live_arcus_terminal_tests.rs)
wait for actual requests and stream observations. They exercise consistent
REST fallback, contradictory side, and a full WS fill followed by a REST
zero-fill cancellation. The [receipt tests](../src/runtime/venue_port_live_arcus_receipt_tests.rs)
cover conflicts before and during the journal callback. The
[ledger tests](../src/runtime/venue_port_live_arcus_consistency_tests.rs)
cover both arrival orders, duplicate trades, bounded storage, cross-market
isolation and negative recovery.
