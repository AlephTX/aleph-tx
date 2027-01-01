# Pair Basis E4 after a submitted Arcus 429

This is an offline diagnostic for the 38-pair workload. The
[release gates](LIVE_TRADING.md) still require all five independently
observed cases. A bound on a failed run cannot certify a flat slot.

## Why at most 15 of 38 can be verified after the first Arcus primary hits a 429

The [capacity model](../scripts/pair_basis_stop_capacity.py) starts with
15 Hyperliquid-family primaries and 23 Arcus primaries. All hedges are
on the Hyperliquid family. The [portfolio](../src/runtime/pair_basis_portfolio_shutdown.rs)
dispatches serially. A [hedge](../src/strategy/pair_basis_shutdown_matched.rs)
requires a proven primary fill. The [application budget](../src/strategy/pair_basis_shutdown_budget.rs)
for 38 slots allows 65 seconds for writes and 80 for verification. The
[E4 deadlines](../scripts/pair_basis_e4_timing.py) remain 30 and 40 seconds
from the same stop. Neither clock lifts a shared write fence.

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

### Test a separate recovery without crediting the original stop

The manual recovery regression in `pair_basis_portfolio_flatten_fence_tests.rs`
places the disputed journal last. An unknown or throttled lookup must
block every earlier cancellation and reduction. The positive control starts
with 15 flat slots, 22 intact pairs and a disputed primary. It checks three
different authoritative outcomes, namely zero fill, partial fill and full
fill. Every new IOC must have a unique ID and exactly match the independently
observed residual. A fully filled primary needs no second primary order.

The independent recovery tests also put an unproved HL intent or a
duplicate client ID in the last slot. All four main/emergency combinations
stop before the first cancellation. Twelve invalid last-slot account
scenarios stop the whole portfolio before a quote. A rejected, partial
or uncertain new IOC interrupts the remaining slots. The dispatch gate
cannot withdraw a request already sent to the peer venue. The
[recovery runbook](LIVE_TRADING.md#before-a-separate-recovery-involving-an-unresolved-arcus-ioc)
describes both post-cancel account rounds and the additional load.

This is a synthetic, separately initiated operation. It cannot change the
failed run's deadlines, qualify as an observed trial or lift its fence.
The [recovery procedure](LIVE_TRADING.md#before-a-separate-recovery-involving-an-unresolved-arcus-ioc)
still requires independent operational checks and explicit authorization.

### Check the serial dispatch order

The portfolio sorts by risk before dispatch and writes the original slot
index to AE43. A larger matched pair in slot 16 can run before slot 15.
The [chain reader](../scripts/pair_basis_e4_chain.py) follows attempt
sequence numbers. The preceding order must reach a terminal state before
the next attempt. Each slot must occupy one contiguous block, including
any permitted residual pair. Returning to slot 16 after starting slot 15
fails the check. The journal, attempt stream and AE43 must agree on the
original slot and leg throughout.

These records lack the positions and notionals used to rank the initial
sweep. The reader reports `dispatch_priority_verified=false` even for an
ascending sequence. To verify ranking, independently bind the initial sweep
and the runner's priority inputs to the same stop. The serial check cannot
lift a 429 fence or attest that the ranking was correct.

### Preserve a throttle across ordinary orders, passive cancellation and shutdown

[Ordinary orders](../src/strategy/pair_basis_dispatch.rs) retain a
physical Arcus 429 even if the response body stalls. The final tick can
also return a throttled receipt as an uncertain result or a transport
error. Record the shared limit before validating the response identity,
updating the journal or turning the result into a halt. Keep a prepared
intent unresolved. A transport timeout alone does not establish a 429.
Check the same quota again before preparing a subsequent order and at
the pre-send journal callback. A 429 received during preparation can
otherwise share a single poll with the callback. If the callback never
authorized a send, no new pending intent is needed. Preserve all older
pending intents, including a submission followed by a 429.

[Passive supervision](../src/strategy/pair_basis_passive_nonblocking.rs)
retains a throttle from the last ordinary tick. It checks the raw receipt
before contradictory IDs or fills can replace the venue reason. The
portfolio inherits all such limits before draining the first slot.
[The drain](../src/runtime/pair_basis_portfolio_shutdown.rs) uses the
same deadline and fences for cancellation, terminal lookup, repricing
and settlement. An uncertain cancellation keeps the intent unresolved.

With Arcus locked, an independently confirmed offsetting position on a
healthy Hyperliquid venue can exceed the protected primary quantity.
[The reduction check](../src/strategy/pair_basis_shutdown_flatten.rs)
allows at most one reduce-only IOC against this existing excess. It rounds
down to the quantity step and checks the final price, depeg bound, minimum
size and order cap. At tick rounding and again before the journal write,
a buy limit must stay at or below its prior bound and a sell limit at or
above it. A smaller notional alone cannot validate a worse price.
Equal opposing positions have zero releasable excess.
A partial close cannot use the minimum-size exemption for a full close.
Round the excess down to its lot size before requesting a quote. A
sub-lot or sub-minimum excess needs no quote and remains unverified.
The [22-slot regression](../src/strategy/pair_basis_shutdown_pool_tests.rs)
checks that 21 such slots spend no quote requests and a final confirmed
excess remains eligible under its original size and price caps.
The [local budget](../src/strategy/pair_basis_shutdown_budget.rs) keeps
128 of the 1,200 Hyperliquid units for final checks. The 60-second load
can be at most 1,069 before pricing a standalone HL reduction while
the Arcus write fence is active (two for a possible REST book and one
for the order). This covers excess, single-leg and same-side positions.
A later slot with two HL venues shares the reserve even when its primary
is the only leg being reduced. Paired reductions retain their existing
pair admission checks. The standalone limit is 1,071 before submission,
including a recheck after the journal append. If the latter fails, the
local abort record accounts for the unsent order. The
[boundary tests](../src/strategy/pair_basis_shutdown_pool_tests.rs)
also cover load changes after pricing and after journaling.
These checks see this process's load only. Shared egress still requires
independent measurements from every producer. No check unlocks Arcus.
A partial reduction leaves the slot unverified until independent proof of
both positions and open orders is available.

In the [loopback exercise](../src/runtime/pair_basis_portfolio_stop_http_tests.rs),
`PoolRecovered` restores synthetic capacity before the first Arcus order.
Both pool reads succeed over HTTP. The submitted `RateLimit` and
`RateLimitAfterFill` cases test a placement 429. The mock server knows
whether it filled the order, but the runner has the same unresolved
intent in either case.

The [one-shot recovery path](../src/runtime/pair_basis_portfolio_flatten.rs)
also shares a fence across slots. A limit while checking an old emergency
journal can arrive before the first cancel. The paired leg must stay
protected. Hyperliquid can report a per-order rejection in a successful
HTTP response. Both batch and single-order cancels check for throttling
before accepting an already-terminal order. A later status message or
a successful read does not authorize a new reduction.
Check quote throttles before accepting a fallback price, and use the
same exact lot floor as graceful shutdown. Manual recovery still runs
both legs concurrently. A throttle can prevent future sends but cannot
undo a peer request already sent. Retain the journal and independently
reconcile that request before making any further recovery decision.

### Account protection at the end of a stop

The portfolio checks all expected slots for a flat position, no open
orders and no unresolved intents before releasing any registered passive
dead man's switch. The [local lease registry](../src/runtime/venue_port_live_dms.rs)
is account-scoped. A busy registry is inconclusive. A missing lease
requires no write. Every required disarm must finish before the original
write deadline and respect existing limits. Failure blocks subsequent
disarms in the same domain, including other Hyperliquid DEXes sharing it.
Every sampled wall time from the start of verification through the
pre-disarm check must be nondecreasing. A temporary rollback invalidates
the proof even if the final account timestamps look consistent. A rollback
at disarm completion also prevents a clean journal.

The coordinator writes clean journal tails only after required disarms
succeed. A failed or ambiguous disarm after successful position checks
leaves `passive_dms_disarm_unverified` and blocks a clean restart.
Retain the venue evidence. Never resend a disarm or assume an expired
lease on the strength of a local timeout. See the `dms` cases in the
[portfolio stop suite](../src/runtime/pair_basis_portfolio_stop_tests.rs).

### Separate remaining exposure from unavailable proof

Run `python3 -IBS scripts/pair_basis_fence_exposure.py < "$projection"`
locally on an anonymized, post-cancel stress input. See
`projection()` in `scripts/test_pair_basis_fence_exposure.py` for a synthetic
example. Supply schema `pair_basis_fence_exposure_v1`, flags `post_cancel`,
`no_pending`, `no_orders` all true and 38 unique slots numbered 0 through
37. Each row uses a primary bucket (`hl` or `arcus`), signed integer leg
quantities, positive steps in the same base units, a common valuation
unit per atom and the runner's integer priority score before negation.
The flags describe the **starting** projection. Exit 1 reports conditional
bounds only. Exit 2 rejects invalid input.

The model cuts the serial schedule at each nonzero submission. Healthy
legs can shed only excess over opposite locked inventory, rounded down
to the leg step. For 38 equal-value matched pairs, an unchanged write
fence after the first Arcus primary protects all 22 opposing hedges.
Those untouched pairs retain at least 22/38 of the initial gross value.
The 45 or 46 residual legs include these 44 plus the disputed pair.
With a depleted pool and no new credits, even one immediate write
followed by [one every ten seconds](https://docs.arcus.xyz/api-reference/rate-limits.md)
would need at least 210 seconds for the 22 primaries. A 429 alone does
not identify a depleted pool. The model grants no retries.

With just one active Arcus pair, 37 slots could already be physically flat.
After dispatch, the omitted Arcus markets still lack the fresh final sweep
needed for verification. Both projections can therefore report 15 verified
slots. Neither changes the stop protocol or clears a journal.

### Check the local inventory before counting any reduction

For `pair_basis_fence_exposure_v2`, include signed `local_primary` and
`local_hedge` on every row, using the respective leg's units and step.
Use the actual local inventory before dispatch. Copying in the venue
snapshot would mask disagreement. The v1 projection retains its optimistic
bound and adds `cold_local_tail` for a zero local inventory on later slots.

If local and observed quantities differ and either local leg or the
observed net is nonzero, the [coordinator](../src/strategy/pair_basis_shutdown_flatten.rs)
requires another authoritative read of both legs. A fence that exhausts
that read budget prevents even a healthy-side reduction. The model reports
`confirmation_blocked_slots` and the corresponding loss of potential
reduction in `tail_confirmation_blocked_bps`. It never borrows the final
sweep. The `after_partial_primary` branch covers a hedge submission limited
after a positive, incomplete primary fill. That primary still has inventory.

When the reads permit a reduction, the shutdown path checks that subtracting
the proposed excess preserves the opposing quantity exactly. It floors the
excess by the lot remainder and checks the result against the excess itself.
For example, with a healthy quantity of 4, opposite inventory of 10⁻²⁸ and
a step of 2, the maximum order is 2. Rounding the ratio before truncation
could send 4 and strip the last hedge. If the protected remainder cannot be
represented exactly, no excess is released.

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

## Cross-check one disputed IOC against independent private records

The offline reader checks a separately attested, closed capture. It never
connects to a venue, exports orders, signs data or changes a journal.
Keep inputs on the authorized host, using canonical absolute paths and
private permissions. Supply the trusted authority's Ed25519 public key
from outside both input directories
as 64 lowercase hex digits and a newline. Signature verification requires
the existing Python environment with `cryptography`.

```sh
python3 -IB scripts/pair_basis_stop_terminal.py \
  --archive "$archive" --portfolio "$portfolio" --journal-dir "$journals" \
  --authority "$authority"
```

The archive needs the four failed-prefix files above, the original
`rate_limit.timing.json` supervisor interval and a separate
`rate_limit.passive.json`. The synthetic example in
`scripts/test_pair_basis_stop_terminal.py` shows the projected fields.
Never generate a substitute for missing production evidence.

* The authority signs the `pair_basis_stop_terminal_v2` context. It binds
  three distinct collector keys, an independent invocation digest, the
  receiver, configuration and disputed journal file hashes, the digest of
  all streams, initial positions and external evidence references. Each
  collector signs its role, context digest and stream using canonical JSON
  with a final newline. Context and stream digests omit the newline.
* To examine the other primaries in that same stop, include
  `journals_sha256` before any collector signs. Compute it over canonical
  JSON mapping all 38 configured journal basenames to the lowercase
  SHA-256 of their exact bytes, including the disputed journal. Omit the
  newline on the map. The check reopens every file, binds each latest
  session to its configured legs and requires all closing markers inside
  the failed stop. It checks the other dispatches against AE43 by slot,
  leg and fill fraction. An undispatched Arcus primary must have an
  explicit omission marker and no shutdown intent on either leg.
  A bad or incomplete signed set invalidates this review. Without the
  digest the reader reports only the disputed IOC and the structural count.
  `omitted_journal_claims` reports the four categories separately, with
  no credit for flatness, free capacity or permission to send.
* All 38 pair identifiers and 76 venue and market combinations must be
  distinct. Every recorded AE43 leg must agree with its configured venue
  family. Rust preflight still validates strategy and risk settings.
  The disputed pair needs an externally witnessed, equal and opposite
  position snapshot strictly after the supervisor returns from delivering
  the signal (`after_ns`) and before its first reduction. The signed
  quantities must match the original full reduction.
  A second attempt must conserve the partial fill and matched hedge.
* `stop_wall_ns` maps monotonic `before_ns` to Unix nanoseconds. The
  independent AE41 placement receipt must arrive within 30 seconds.
  The unresolved journal intent must precede submission. A single
  uncertain acknowledgement can bind an order ID after a 200 or 202.
  The unverified shutdown marker must follow the 429 and all retained
  receipts, precede or coincide with failed AE44 completion and fit
  within 40 seconds including its millisecond timestamp precision.
* Independently retained dispatch and projected Arcus `orders` and
  `userFills` deltas must cover 40 seconds with consecutive local sequence
  numbers, zero drops and no reconnects. The [Arcus sequence tracker](../src/exchanges/arcus/private_ws.rs)
  documents uncertainty about the fill counter. Only use this reader when
  independent `sequence_evidence` supports `account_inclusive_terminal` for
  this capture. Native sequences must advance within each channel. Every
  fill must follow any OPEN watermark and stay within the terminal
  watermark. Equality at the terminal requires the same update time and
  remaining size. Sockets may deliver the two streams in either order.
* Every taker fill must respect the limit and its exact remaining balance.
  Prices and quantities must fit the 96-bit Rust decimal coefficient and
  28-digit scale. For an [implicit IOC cancellation](https://docs.arcus.xyz/api-reference/public/get-order-status.md)
  the same event has status `CANCELED` and state `PARTIALLY_FILLED`.
  Only a strictly positive, incomplete fill with the exact matching
  remainder qualifies. An open resting partial remains unresolved.
  A signed empty fill stream requires an explicit CANCELED
  terminal with the full original quantity remaining. A generic REJECTED
  response could concern a later cancel or modification and is insufficient.
* Review source custody, clock mapping, position and sequence references,
  coverage of other account events and collector independence separately.
  Signatures alone cannot establish these facts or venue provenance.
  This reader supplies no live exporter.
* Exit 1 reports `zero`, `partial` or `full` for that IOC alone. Exit 2
  reports `missing` or `unavailable`. All results remain
  `INCOMPLETE_EVIDENCE`. Even a full fill earns no flat slot or E4
  credit, clears no fence and authorizes no hedge or restart. A 429 on the
  first Arcus primary still blocks the other 22.

### Inspect the cached Arcus outcome under a placement fence

With the passive witness already collecting private events, the runner can
sample its local cache when the placement fails and again before recording
`shutdown_unverified`. Neither sample sends a request or waits for a fill.
The optional final reason has the form
`arcus_fenced_ws_observation_only:primary:FIRST:LAST` for the primary
under review. Each observation is `filled`, `partial`, `canceled_zero`
or `unproven`. Missing coverage, a busy cache and conflicting identifiers
can all produce `unproven`. This value says nothing about execution.

The independent reader accepts one such suffix only for an AE43 phase 4
gap. When checking a private terminal, each classification other than
`unproven` must agree with the independently reconstructed order and
fills. A placement-only report cannot establish any terminal. The suffix
supplies no clock, sequence or custody evidence. A terminal in the cache cannot generate phase 6,
retire the intent, release the fence or trigger another order.

Before reviewing the terminal, replay the runner attempts and both
receipt streams from the supervisor's `before_ns`, including the interval
before AE44 begins. Reject pending attempts at the boundary, hidden
throttles and earlier fills without complete receipts. The later private
terminal cannot repair gaps in that prefix.

### Check private events after a failed stop

If an independent collector kept running after the failed AE44, add
`--after-failure` to the command above. The original signed streams must
cover the same supervisor interval. At least one order or fill must arrive
strictly after AE44. A late dispatch, a gap, a placement response alone or
an observation outside the signed window fails this check.

The reader checks journal timing against the original prefix, then
reconciles the terminal against **all** private events, including late
ones. It reports `late_private_terminal` instead of `private_terminal`.
The result cannot be credited to the failed stop. Never backdate a hedge,
reset a deadline or release the shared fence using this result.

### Check private events between slot failure and portfolio failure

Use `--after-journal` when an order or fill arrives after the slot has
recorded `shutdown_unverified` but before the portfolio emits failed AE44.
This option is mutually exclusive with `--after-failure`. The slot journal
floors wall time to milliseconds. Map the receiver clock with the signed
`stop_wall_ns` and require at least one private observation at or after
the next millisecond and strictly before failed AE44. An observation in
the journal's own millisecond, an exact AE44 tie, a late dispatch or a
placement response alone cannot qualify.

Only the journal timing check uses the earlier prefix. The reader still
checks the full signed order and fill streams for the original 40 seconds.
Any contradictory later receipt, even one after AE44, invalidates the result.
The separate field `post_journal_private_terminal` describes a historical
IOC outcome. It earns no credit for the failed stop, never clears the
unresolved intent and authorizes no hedge, retry or restart.

### Preserve a conflicting reduction receipt

The [dispatcher](../src/strategy/pair_basis_dispatch.rs) checks the actual
prepared reduce-only IOC. A contradictory receipt for that client ID
can leave an `intent_accepted202` record with local status
`pair_basis_receipt_conflict_v1` and no HTTP status. Examples include a
fill beyond the limit, a price on zero filled quantity, or different
explicit order IDs on the acknowledgement and history lookup. A missing
required ID keeps the order open. A 429 by itself supplies no conflict
marker and still fences writes.

An Arcus identity conflict can also reach the dispatcher as an adapter
error after the durable pre-send callback. Ordinary submission, automatic
shutdown and manual reduction preserve that explicit error against the
pending intent. A missing receipt, timeout or generic transport failure
does not establish an identity conflict. A terminal lookup without a
nonblank native order ID cannot close a pending Arcus IOC.

During explicitly requested reconciliation, an identity conflict on
either the initial lookup or the final recheck can append a conflict
marker to the original journal. The [journal writer](../crates/aleph-exec/src/journal/mod.rs)
reacquires the exclusive lock, checks the original snapshot and requires
the same unresolved Arcus client order ID. A changed journal or a failed
append stops reconciliation. The marker cannot start a new attempt or
authorize a venue write.

All three [pool checks](../src/strategy/pair_basis_shutdown_pool.rs)
retain a 429 response header even if the body appears usable. A live port
must supply a pool snapshot. A later snapshot with apparent headroom
cannot release a fence set by an earlier submission.

Keep both main and emergency journals intact. The recovery scan rejects
the conflict before cancellation or allocating a new epoch, even after a
later terminal. The offline journal readers reject it before selecting
the latest session. Older binaries may ignore this marker. Do not use
them to recover these journals. An earlier build or a read-only review
may have recorded no marker, so its absence cannot clear disputed evidence.

### Identify a placement throttle without inferring an order outcome

The same reader accepts a separate `pair_basis_stop_placement_429_v1`
context when an independent collector preserved the actual HTTP response.
Use the same journal, timing, dispatch, coverage and authority contracts.
Register a fourth distinct key and stream called `response` before
collection. Bind all four streams to the same signed context. The collector
must retain the original response on the authorized host and reject
duplicate JSON keys or ambiguous headers before projection.

* The response contains exactly one event in the dispatch scope. Its
  `raw` record contains `parent_seq`, `attempt_ns`, `headers_ns`, `status`,
  `retry_after_s` and `body`. Match the placement AE47 sequence, attempt
  and header times, then require the independently timed response within
  the same cut. A limited GET cannot satisfy this check.
* Require HTTP 429, the original single `clientId`, the exact error
  `rate limited` and a [documented reason](https://docs.arcus.xyz/api-reference/rate-limits.md).
  Verify the positive `retryAfterMs` rounded up to seconds against the
  observed Retry-After header. No local retry follows.
* Both fully covered order and fill streams for that attempt must be
  empty and the pending journal must have no exchange order ID. Any
  contradictory creation or fill requires investigation. Never remove
  a contradictory event to produce an empty stream.

Exit 1 reports the placement reason and a conditional capacity estimate.
The reader emits no terminal quantity or client identifier. No retry,
hedge, clearance or E4 credit follows from the result. Exit 2 indicates
missing or inconsistent input.
See `scripts/test_pair_basis_placement_response.py` for synthetic examples.

### Bind the placement response to a later private terminal

Use `pair_basis_stop_fenced_receipt_v1` in a single signed context when
the placement collector and both private channels retained evidence for
the same IOC. Run the existing terminal reader without either late-event
flag. Preserve the original files. The authority and four distinct
collectors sign the same context and stream commitments. The context
must include `journals_sha256` for all 38 files. Every final journal
timestamp must equal the disputed slot's common portfolio close.
Joining two independently signed summary reports is insufficient.

Use `--full-window` on the AE43/44, AE46 and AE47 receivers and allow
enough seconds for startup, the wait for the signal and the original
40-second interval. Each listener records its actual end. It can drain
queued messages when the sender exits. A new epoch, a returning PID or
more data after a quiet interval following exit invalidates the capture.
This option neither sends a signal nor starts the runner. It cannot
provide the separate private collectors or their custody evidence.

The HTTP response must meet the placement rules above. For this schema
the private streams must establish a terminal, including explicit
cancellation for zero execution. The closing update must arrive after the
placement body, the gap and both independently received headers. All
required fills and the terminal must arrive before the slot failure and
strictly inside the 30-second window. Replay the entire signed interval
to reject late contradictions. Reject overlapping dispatches, untracked
orders and subsequent active probes. In the final sweep only compatible
listing and account read classes are allowed in their respective phases.
These classes cannot establish the actual returned account state.

`independent_post_gap_receipt` reports this association only.
`runner_recovery_verified` remains false. The result has no phase 6,
flatness, E4 or trading credit. Keep the other primaries and their
protective hedges fenced. The legacy placement-only reader continues to
require empty private streams.

`retry_capacity` charges the rounded header delay from independent
receipt against the original supervisor window. A write at exactly
30 seconds is late. The estimate assumes the untouched primaries share
one order pool and each needs only one successful IOC. For a signed
`account_empty` response, allow one action after that wait and another
every ten seconds, without saved tokens, new credits or competing debits.
The two shortfalls cover an already closed disputed primary and one
requiring another order. With 22 untouched primaries, at most three
actions fit even under those assumptions. The model leaves at least
19 or 20 actions uncovered, respectively. For `ip` or `account_partial`
the pool estimate remains unknown. Neither a waiting period nor an
account snapshot establishes shared IP headroom or releases the fence.

## Limits of alternative recovery paths

* The [passive witness](../src/runtime/venue_port_live_arcus_passive_ws.rs)
  can compare a submitted intent with private order and fill updates
  in memory. A runner-local observation cannot supply the independent
  signed capture described above or resolve the other 23 − A primaries.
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

Public Arcus documentation checked on 2027-01-01 UTC disagrees about
`cancelAllOrders`. The [endpoint](https://docs.arcus.xyz/api-reference/exchange/cancel-all-open-orders.md)
lists one request unit, the [rate table](https://docs.arcus.xyz/api-reference/rate-limits.md)
lists 1,000 cancel units and the [usage endpoint's embedded OpenAPI](https://docs.arcus.xyz/api-reference/public/get-current-rate-limit-usage.md)
lists 5,000. The two endpoint specifications identify version
`openapi-2026.12.31`. None establishes the deployed debit. Both the rate
table and usage endpoint describe `nextAvailableMs` as a relative delay.

A nonempty listing can cause the Arcus port to send a market cancel-all
in the initial or final sweep. A fenced final listing is read-only.
AE41 code 14 identifies that action but cannot establish its charge.
Code 15 can be represented before the stop. Arming or refreshing a
scheduled cancel draws from the cancel pool and has separate quotas.
A count of scheduled calls cannot establish that combined budget.

The [observed capture audit](../scripts/pair_basis_stop_capture.py)
blocks either action from the runner in the inclusive minute before the
stop through verification. The [independent meter](../scripts/pair_basis_egress.py)
also checks every covered producer across the entire retained interval,
including actions earlier than that minute. The reasons are
`unverified_arcus_cancel_all_charge` and
`unverified_arcus_schedule_cancel_charge`. A generic pool headroom
assertion does not resolve either gap. Historical exercise units remain
unchanged. Resolution requires authoritative applicable charging rules
and independent evidence covering actual debit, competing use and quotas.

## Locating retained evidence without opening records

Run the offline inventory `scripts/pair_basis_e4_inventory.py` on the
review host with explicit, disjoint absolute paths to approved evidence
directories. Use an unsealed development archive only.

```sh
python3 -B -S scripts/pair_basis_e4_inventory.py \
  --root "$receiver" --root "$supervisor" --max-depth 6 --max-nodes 20000
```

The scanner opens directories only and reports fixed categories and counts.
It skips links, sealed windows W41–W43, holdouts and credential paths.
Each root and each child entry consumes one node. Depth zero lists direct
entries. Exit 1 indicates a partial scan including errors or budget limits.
Exit 2 rejects invalid inputs. Exit 0 means metadata only. Inspect skipped
counts even on exit 0. No scan establishes absence beyond the inspected scope.

Within each directory, `case_*` counts groups with standard case names
and `trial_*` counts other valid tokens. The suffixes distinguish seven
parts together, five receiver parts, two supervisor parts and fragments.
Groups are never joined across directories. Review the original
[archive or separate supervisor index](LIVE_TRADING.md#independent-e4-receivers-for-a-supervised-stop)
under independent custody. Preserve the original case mapping and timestamps.
Queue files, clock names, historical order files, `node_order_statuses`
and `node_order_statuses_by_block` are leads only. Names cannot establish
source, order identity, terminal state, coverage or E4 credit.
