# Shared-memory market data and private events

AlephTX uses shared memory for two data paths. Go publishes market and
account observations for Rust strategies, while a separate ring carries
ordered private events for the Lighter order tracker. The supervised session
sets `ALEPH_SHM_DIR` to a session-owned directory: `lighter_inventory_mm`
resolves it under `ALEPH_IPC_ROOT` (default `/dev/shm`), and the Oasis feeder
unit uses `/run/aleph-tx-market`. Standalone processes default to `/dev/shm`
when the variable is absent, and `ALEPH_SHM` overrides the matrix segment name
for the feeder.
[Supervised launch and cleanup](LIVE_TRADING.md#shutdown-and-restart).

## Data paths

| Path | Published data | Consumer contract |
| --- | --- | --- |
| Market and account observations | BBO, depth and account statistics | Check source and observation age before quoting or sizing. Keep the shared-memory symbol and exchange IDs separate from the venue market ID. |
| Lighter private events | A single-writer ring of creates, fills, cancels, rejects and private stream loss events | Apply events in sequence and reconcile authoritative state after an integrity alarm or a stream gap. |

## Multi-venue exchange slot ABI

The BBO and depth matrices share an exchange slot table. Print the compiled
capacity and slot IDs, including reserved slots, from the repository root.

```sh
cargo run --locked --bin shm_abi_check -- --exchange-slots
```

The [cross-process test](../scripts/test_shm_abi_cross_process.py) compares the
compiled Go and Rust tables and the monitor's active slots.

Hyperliquid Core, Entropy (`io:*`) and TradeXYZ (`xyz:*`) share a WebSocket
per configured `ws_url` and publish to separate slots. Lighter Core and
Lighter Robinhood have separate public feeds. Use `feeder_public_symbols`
for extra Lighter Core BBOs alongside the single-symbol account statistics.
Slot `0` is padding, slots `3..5` (EdgeX, 01, Backpack) are legacy and
reserved, and slot `11` is Extended; the feeder no longer publishes to them.

In `[strategy]`, `external_reference_exchanges` selects the fair-value and
cancel-shield inputs. USDG and RWA reference feeds are opt-in.
`primary_reference_exchange` selects the toxicity and basis anchor.

## Depth and book continuity

Hyperliquid Core, Lighter Core, Lighter Robinhood, Arcus, Entropy and TradeXYZ
publish top-five depth alongside BBO. Binance publishes a BBO reference feed.

- **Delta sequence continuity**: `lighterBook.apply` validates `nonce`,
  `begin_nonce` (`begin_nonce == previous nonce`), and monotonic
  `last_updated_at` when present on Lighter order-book messages. Duplicate or
  older nonces/offsets are ignored; any sequence gap, timestamp regression, or
  crossed book clears the reconstructed state and forces a WebSocket reconnect
  from a fresh snapshot.
- Startup and WebSocket disconnect invalidate both `aleph-matrix` and
  `aleph-depth`. Depth invalidation clears `TimestampNs`, `Bids` and
  `Asks` under the seqlock.
- Hyperliquid checks each output's last source timestamp when invalidating a
  one-sided or crossed `l2Book`. An L2 update newer than depth and older
  than the latest `bbo` clears depth and preserves that BBO. An invalid
  `bbo` update clears only its own output.
- The [Binance reader](../feeder/exchanges/binance.go) clears its BBOs
  before the first dial and on disconnect. Within the same process,
  reconnecting resets the per-stream update ID but retains both source
  clocks per symbol. After a timestamped halt, the first usable quote
  must explicitly report trading and advance both clocks past the halt.

## V2 event ABI

The supervised strategy reads `aleph-events-v2`. The V2 ring has a
64-byte header and 1,024 slots of 128 bytes. Rust lays each record out
with C representation and 64-byte alignment. The Go writer uses the same
field offsets for the sequence, exchange and symbol IDs, order IDs,
fill and fee fields, and feeder timestamp. The Rust type assertions and Go layout test
are the source for exact offsets. The feeder still opens the legacy 64-byte
V1 ring for compatibility. Private event publication uses V2.
The V2 header also carries `producer_epoch` at bytes `16..24`,
incremented on every writer start, and reopening a non-empty ring pushes
`PrivateStreamLost` immediately so consumers reconcile fills and cancels
missed while the feeder was down.
[Rust types](../crates/aleph-abi/src/events.rs) ·
[Go writer](../feeder/shm/events.go) · [ABI tests](../feeder/shm/shm_test.go).

The writer marks the generation odd, copies the event, advances the
write index to the next sequence and publishes the even generation. The reader checks that
the generation is even before copying and unchanged afterwards. A
concurrent write causes a retry. The reader checks the slot sequence
against its expected position and raises an integrity alarm on overflow,
a corrupt slot or a producer index reset. [Rust reader](../crates/aleph-shm/src/event.rs).

`open_at_tail` requires a stable producer epoch and a published write
index. If the writer stays busy for 64 attempts, opening returns
`WouldBlock` so the caller can retry within its startup budget. On an
existing reader, an unsuccessful `skip_to_end` retains the cursor and
raises the integrity alarm. A restart during a read also raises the alarm.
The reader adopts the new epoch only with a stable index, including when
the ring appears empty.

## Recovery and verification

The strategy marks its order tracker for reconciliation after integrity
loss. Releasing pending exposure requires terminal order evidence and a
position read that covers the applicable fill watermark. Run `make test`
to exercise both languages, including layout and publication tests. For
live recovery behavior, use the [execution runbook](LIVE_TRADING.md#execution-and-recovery).
