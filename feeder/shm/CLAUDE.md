---
description: Shared memory IPC writers - BBO matrix, top-5 depth, V1/V2 private event rings, and account stats
alwaysApply: true
---

# feeder/shm/

> Lock-free shared-memory writers for Go -> Rust IPC. Every byte offset and atomic publication sequence is a shared contract with the authoritative schemas in `crates/aleph-abi/src/{bbo,depth,events}.rs` and the readers in `crates/aleph-shm/src/{bbo,depth,event,path,backing}.rs`. `src/shm_*.rs` and `src/types/events.rs` are compatibility re-exports of those crates.

## Key Files

| File | Description |
|------|-------------|
| `matrix.go` | BBO matrix writer (`aleph-matrix`, 2,048 symbols × 12 exchanges = 1,552 KB, 64-byte seqlock cells; ABI v2 `FeederReceiptNs` at offset 48..56; `ALEPHTX_SHM_V12` magic in slot `[0][0]` bytes 48..64) |
| `depth.go` | Top-5 orderbook depth writer (`aleph-depth`, 16,384-byte version header + 2,048 × 12 `ShmDepthSnapshot` slots of 256 bytes, about 6.0 MiB; `ALEPHTX_DEP_V12` magic in `DepthMatrix[0][0]._Reserved[:16]`) |
| `events.go` | Private event ring writers: the 128-byte V2 ring (`aleph-events-v2`, generation seqlock, `producer_epoch` at header bytes 16..24, `FeeSource` byte at offset 112) and the legacy 64-byte V1 ring (`aleph-events`) |
| `account_stats.go` | 128-byte account stats writer (`aleph-account-stats`, serialized odd/even versioned writes with independent equity & position timestamps) |
| `path.go` | Resolves segment paths through `ALEPH_SHM_DIR`, defaulting to `/dev/shm` |

## ABI & Publication Invariants

- **Exact Struct Sizes**: `ShmBboMessage = 64B`, `ShmPrivateEvent = 64B`, `ShmPrivateEventV2 = 128B`, `ShmAccountStats = 128B`. Verified by Go and Rust unit tests (`TestEventV2LayoutMatchesRust`).
- **Seqlock Order**: Increment sequence to odd -> write payload -> atomic store even sequence. Never mutate payload under an even sequence. Reopening an existing segment clears or resumes it under the seqlock instead of truncating the file, so live readers never observe a zero-length mapping.
- **FeeSource Compatibility**: Byte `112` of `ShmPrivateEventV2` uses `0 = Unknown` so zero-initialized rings never masquerade as explicit zero-fee fills.
- **Invalidation Helpers**: `InvalidateBBO`, `InvalidateDepth`, `InvalidatePosition` and `InvalidateEquity` clear a slot under the seqlock; `PositionNeedsRefresh` and `EquityNeedsRefresh` drive the independent position and equity refresh paths.
- **Depth Validation**: Published depth must be monotonic per side, gap-free, positive at the top and uncrossed; `NewDepthWriter` requires exactly 2,048 symbols.
- **Producer Restart**: Every V2 writer start increments `producer_epoch` and pushes `PrivateStreamLost` when the ring is non-empty, so consumers reconcile before trusting sequence continuity.
