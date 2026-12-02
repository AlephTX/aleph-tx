//! Lock-Free Event Ring Buffer Reader (V2: 128-byte events + proper memory barriers)
//!
//! This module provides a non-blocking reader for the private event ring buffer.
//! Events are written by the Go feeder and consumed by Rust strategies.
//!
//! # Safety
//!
//! V2 changes:
//! - Replaced `read_volatile` with `AtomicU64::load(Acquire)` for correct memory ordering
//!   on ARM/Apple Silicon (read_volatile does NOT provide hardware memory barriers)
//! - Added `compiler_fence(Acquire)` after index load to prevent instruction reordering
//! - Supports both V1 (64-byte) and V2 (128-byte) event formats
//!
//! Memory ordering guarantee:
//! - Go writer: `atomic.StoreUint64(&write_idx, val)` (Release semantics)
//! - Rust reader: `AtomicU64::load(Acquire)` (Acquire semantics)
//! - This Release-Acquire pair ensures all event slot writes are visible before
//!   the reader sees the updated write_idx.
#![allow(unexpected_cfgs)]

use crate::error::{Result, TradingError};
pub use crate::shm_reader::Align64;
use crate::shm_reader::ShmBacking;
use crate::types::{ShmPrivateEvent, ShmPrivateEventV2};
use memmap2::Mmap;
use std::fs::OpenOptions;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering, fence};

#[allow(unused_imports)]
mod sync_atomic {
    #[cfg(loom)]
    pub use loom::hint::spin_loop;
    #[cfg(loom)]
    pub use loom::sync::atomic::{AtomicU64, Ordering, fence};

    #[cfg(not(loom))]
    pub use std::hint::spin_loop;
    #[cfg(not(loom))]
    pub use std::sync::atomic::{AtomicU64, Ordering, fence};
}

// ─── V1 Constants (64-byte events) ──────────────────────────────────────────

const V1_RING_BUFFER_SLOTS: u64 = 1024;
const V1_EVENT_SIZE: usize = 64;
const V1_HEADER_SIZE: usize = 64;
const V1_TOTAL_SIZE: usize = V1_HEADER_SIZE + (V1_RING_BUFFER_SLOTS as usize * V1_EVENT_SIZE);

// ─── V2 Constants (128-byte events) ─────────────────────────────────────────

const V2_RING_BUFFER_SLOTS: u64 = 1024;
const V2_EVENT_SIZE: usize = 128;
const V2_HEADER_SIZE: usize = 64;
const V2_TOTAL_SIZE: usize = V2_HEADER_SIZE + (V2_RING_BUFFER_SLOTS as usize * V2_EVENT_SIZE);

// Header bytes 8..16 form a producer generation (odd while writing, even when stable).
// Header bytes 16..24 track V2 producer epoch across restarts/reopens.
#[inline]
unsafe fn load_header_u64(data: *const u8, byte_offset: usize) -> u64 {
    // SAFETY: Constructors validate the complete 64-byte-aligned header.
    unsafe { (*data.add(byte_offset).cast::<AtomicU64>()).load(Ordering::Acquire) }
}

fn mmap_readonly(path: &Path) -> Result<Mmap> {
    let file = OpenOptions::new().read(true).open(path).map_err(|e| {
        TradingError::SharedMemory(format!("Failed to open {}: {}", path.display(), e))
    })?;
    // SAFETY: Producer owns the SHM file and does not truncate a live mapping.
    unsafe { Mmap::map(&file) }
        .map_err(|e| TradingError::SharedMemory(format!("Failed to mmap: {}", e)))
}

fn validate_ring_len(len: usize, required: usize, label: &str) -> Result<()> {
    if len < required {
        return Err(TradingError::SharedMemory(format!(
            "{label} too small: {len} < {required}"
        )));
    }
    Ok(())
}

// ─── V1 Reader (backward compatible) ────────────────────────────────────────

/// Lock-free event ring buffer reader (V1: 64-byte events)
///
/// DEPRECATED: Use ShmEventReaderV2 for new code.
///
/// # Safety
/// - Single reader, single writer (SPSC) model
/// - Uses AtomicU64::load(Acquire) for correct memory ordering on all architectures
/// - No heap allocations in hot path
pub struct ShmEventReader {
    _backing: ShmBacking,
    data: *const u8,
    local_read_idx: u64,
    integrity_lost: bool,
}

// SAFETY: `ShmBacking` owns/borrows immutable-or-atomic SHM storage and `ShmEventReader` is SPSC.
unsafe impl Send for ShmEventReader {}
// SAFETY: Shared references only read atomic header fields.
unsafe impl Sync for ShmEventReader {}

impl ShmEventReader {
    fn from_parts(backing: ShmBacking, data: *const u8) -> Self {
        Self {
            _backing: backing,
            data,
            local_read_idx: 0,
            integrity_lost: false,
        }
    }

    /// Open the event ring buffer at the specified path
    pub fn new<P: AsRef<Path>>(path: P) -> Result<Self> {
        let mmap = mmap_readonly(path.as_ref())?;
        validate_ring_len(mmap.len(), V1_TOTAL_SIZE, "Shared memory")?;
        let data = mmap.as_ptr();
        Ok(Self::from_parts(ShmBacking::Mmap(mmap), data))
    }

    /// Open the event ring buffer at the `aleph-events` in the session SHM directory
    pub fn new_default() -> Result<Self> {
        Self::new(crate::shm_path::shm_dir().join("aleph-events"))
    }

    /// Construct a V1 event reader over a caller-owned 64-byte-aligned slice.
    ///
    /// # Safety
    /// The caller must guarantee `buf` outlives `Self` and is not mutated non-atomically.
    pub unsafe fn from_aligned_slice(buf: &[Align64]) -> Result<Self> {
        validate_ring_len(std::mem::size_of_val(buf), V1_TOTAL_SIZE, "Shared memory")?;
        Ok(Self::from_parts(
            ShmBacking::Borrowed,
            buf.as_ptr().cast::<u8>(),
        ))
    }

    /// Construct a V1 event reader owning a boxed 64-byte-aligned buffer.
    pub fn from_boxed_aligned(buf: Box<[Align64]>) -> Result<Self> {
        validate_ring_len(std::mem::size_of_val(&*buf), V1_TOTAL_SIZE, "Shared memory")?;
        let (backing, data) = ShmBacking::from_boxed(buf);
        Ok(Self::from_parts(backing, data))
    }

    /// Read the current write index using proper atomic load (Acquire ordering)
    #[inline]
    fn read_write_idx(&self) -> u64 {
        // SAFETY: First 8 bytes of validated SHM header hold `write_idx`.
        let val = unsafe { load_header_u64(self.data, 0) };
        fence(Ordering::Acquire);
        val
    }

    /// Read an event from a specific slot using aligned atomic word loads.
    #[inline]
    fn read_slot(&self, slot: usize) -> ShmPrivateEvent {
        const _: () = assert!(V1_HEADER_SIZE.is_multiple_of(8) && V1_EVENT_SIZE == 64);
        let offset = V1_HEADER_SIZE + (slot * V1_EVENT_SIZE);
        // SAFETY: Backing is page/64B-aligned and validated >= V1_TOTAL_SIZE; slot < V1_RING_BUFFER_SLOTS.
        let words_ptr = unsafe { self.data.add(offset).cast::<AtomicU64>() };
        let words: [u64; 8] =
            std::array::from_fn(|i| unsafe { (*words_ptr.add(i)).load(Ordering::Relaxed) });
        ShmPrivateEvent::from_words(words)
    }

    /// Try to read the next event (non-blocking)
    ///
    /// Returns `None` if no new events are available.
    pub fn try_read(&mut self) -> Option<ShmPrivateEvent> {
        // SAFETY: Header bytes 8..16 hold producer generation.
        let before = unsafe { load_header_u64(self.data, 8) };
        if before & 1 != 0 {
            return None;
        }
        let write_idx = self.read_write_idx();
        if write_idx < self.local_read_idx {
            self.integrity_lost = true;
            return None;
        }
        if self.local_read_idx == write_idx {
            return None;
        }
        let read_idx = self
            .local_read_idx
            .max(write_idx.saturating_sub(V1_RING_BUFFER_SLOTS));
        let slot = (read_idx % V1_RING_BUFFER_SLOTS) as usize;
        let event = self.read_slot(slot);
        fence(Ordering::Acquire);
        // If the writer touched the ring during our copy, retry without consuming.
        if unsafe { load_header_u64(self.data, 8) } != before {
            return None;
        }
        if event.sequence != read_idx {
            self.integrity_lost = true;
            return None;
        }
        if read_idx > self.local_read_idx {
            self.integrity_lost = true;
            tracing::error!(
                "V1 event ring overflow: {} events lost",
                read_idx - self.local_read_idx
            );
        }
        self.local_read_idx = read_idx + 1;
        Some(event)
    }

    /// Consume an integrity alarm (overflow, corrupt slot, or producer index reset).
    /// The caller must stop new orders and reconcile authoritative account state.
    pub fn take_integrity_loss(&mut self) -> bool {
        std::mem::take(&mut self.integrity_lost)
    }

    pub fn local_read_idx(&self) -> u64 {
        self.local_read_idx
    }

    pub fn write_idx(&self) -> u64 {
        self.read_write_idx()
    }

    pub fn has_events(&self) -> bool {
        self.local_read_idx < self.read_write_idx()
    }

    pub fn unread_count(&self) -> u64 {
        let write_idx = self.read_write_idx();
        write_idx.saturating_sub(self.local_read_idx)
    }
}

// ─── V2 Reader (128-byte events, world-class) ──────────────────────────────

trait V2RingAccess {
    fn load_write_idx(&self) -> u64;
    fn load_generation(&self) -> u64;
    fn load_producer_epoch(&self) -> u64;
    fn load_slot_words(&self, slot: usize) -> [u64; 16];
}

struct RawV2Ring(*const u8);

impl V2RingAccess for RawV2Ring {
    #[inline]
    fn load_write_idx(&self) -> u64 {
        // SAFETY: First 8 bytes of validated V2 header hold `write_idx`.
        let val = unsafe { load_header_u64(self.0, 0) };
        sync_atomic::fence(sync_atomic::Ordering::Acquire);
        val
    }

    #[inline]
    fn load_generation(&self) -> u64 {
        // SAFETY: Bytes 8..16 of validated V2 header hold `generation`.
        unsafe { load_header_u64(self.0, 8) }
    }

    #[inline]
    fn load_producer_epoch(&self) -> u64 {
        // SAFETY: Bytes 16..24 of validated V2 header hold `producer_epoch`.
        unsafe { load_header_u64(self.0, 16) }
    }

    #[inline]
    fn load_slot_words(&self, slot: usize) -> [u64; 16] {
        const _: () = assert!(V2_HEADER_SIZE.is_multiple_of(8) && V2_EVENT_SIZE == 128);
        let offset = V2_HEADER_SIZE + (slot * V2_EVENT_SIZE);
        // SAFETY: Backing is page/64B-aligned and validated >= V2_TOTAL_SIZE; slot < V2_RING_BUFFER_SLOTS.
        let words_ptr = unsafe { self.0.add(offset).cast::<AtomicU64>() };
        std::array::from_fn(|i| unsafe { (*words_ptr.add(i)).load(Ordering::Relaxed) })
    }
}

fn try_read_v2_ring<R: V2RingAccess>(
    ring: &R,
    ring_slots: u64,
    max_retries: usize,
    local_read_idx: &mut u64,
    local_epoch: &mut u64,
    integrity_lost: &mut bool,
) -> Option<ShmPrivateEventV2> {
    let current_epoch = ring.load_producer_epoch();
    if current_epoch != *local_epoch {
        *integrity_lost = true;
        *local_epoch = current_epoch;
    }

    for _ in 0..max_retries {
        let before = ring.load_generation();
        if before & 1 != 0 {
            sync_atomic::spin_loop();
            continue;
        }
        let write_idx = ring.load_write_idx();
        if write_idx < *local_read_idx {
            *integrity_lost = true;
            return None;
        }
        if *local_read_idx == write_idx {
            return None;
        }
        let read_idx = (*local_read_idx).max(write_idx.saturating_sub(ring_slots));
        let slot = (read_idx % ring_slots) as usize;
        let event = ShmPrivateEventV2::from_words(ring.load_slot_words(slot));
        sync_atomic::fence(sync_atomic::Ordering::Acquire);
        // If the writer touched the ring or restarted during our copy, retry without consuming.
        let after_epoch = ring.load_producer_epoch();
        if ring.load_generation() != before || after_epoch != *local_epoch {
            if after_epoch != *local_epoch {
                *integrity_lost = true;
                *local_epoch = after_epoch;
            }
            sync_atomic::spin_loop();
            continue;
        }
        if event.sequence != read_idx {
            *integrity_lost = true;
            return None;
        }
        if read_idx > *local_read_idx {
            *integrity_lost = true;
            tracing::error!(
                "V2 event ring overflow: {} events lost",
                read_idx - *local_read_idx
            );
        }
        *local_read_idx = read_idx + 1;
        return Some(event);
    }
    None
}

/// Lock-free event ring buffer reader (V2: 128-byte events)
///
/// # Safety
/// - Single reader, single writer (SPSC) model
/// - Uses AtomicU64::load(Acquire) + compiler_fence for correct memory ordering
///   on x86, ARM, and Apple Silicon
/// - No heap allocations in hot path
pub struct ShmEventReaderV2 {
    _backing: ShmBacking,
    data: *const u8,
    local_read_idx: u64,
    local_epoch: u64,
    integrity_lost: bool,
}

// SAFETY: `ShmBacking` owns/borrows immutable-or-atomic SHM storage and `ShmEventReaderV2` is SPSC.
unsafe impl Send for ShmEventReaderV2 {}
// SAFETY: Shared references only read atomic header fields.
unsafe impl Sync for ShmEventReaderV2 {}

impl ShmEventReaderV2 {
    fn from_parts(backing: ShmBacking, data: *const u8) -> Self {
        // SAFETY: Constructors validate the complete 64-byte-aligned header.
        let local_epoch = unsafe { load_header_u64(data, 16) };
        Self {
            _backing: backing,
            data,
            local_read_idx: 0,
            local_epoch,
            integrity_lost: false,
        }
    }

    /// Open the V2 event ring buffer at the specified path
    pub fn new<P: AsRef<Path>>(path: P) -> Result<Self> {
        let mmap = mmap_readonly(path.as_ref())?;
        validate_ring_len(mmap.len(), V2_TOTAL_SIZE, "V2 shared memory")?;
        let data = mmap.as_ptr();
        Ok(Self::from_parts(ShmBacking::Mmap(mmap), data))
    }

    /// Open the V2 event ring buffer at the default path
    pub fn new_default() -> Result<Self> {
        Self::new(crate::shm_path::shm_dir().join("aleph-events-v2"))
    }

    /// Construct a V2 event reader over a caller-owned 64-byte-aligned slice.
    ///
    /// # Safety
    /// The caller must guarantee `buf` outlives `Self` and is not mutated non-atomically.
    pub unsafe fn from_aligned_slice(buf: &[Align64]) -> Result<Self> {
        validate_ring_len(
            std::mem::size_of_val(buf),
            V2_TOTAL_SIZE,
            "V2 shared memory",
        )?;
        Ok(Self::from_parts(
            ShmBacking::Borrowed,
            buf.as_ptr().cast::<u8>(),
        ))
    }

    /// Construct a V2 event reader owning a boxed 64-byte-aligned buffer.
    pub fn from_boxed_aligned(buf: Box<[Align64]>) -> Result<Self> {
        validate_ring_len(
            std::mem::size_of_val(&*buf),
            V2_TOTAL_SIZE,
            "V2 shared memory",
        )?;
        let (backing, data) = ShmBacking::from_boxed(buf);
        Ok(Self::from_parts(backing, data))
    }

    /// Skip all existing events, only consume events written after this call
    pub fn skip_to_end(&mut self) {
        // SAFETY: Constructors validate the complete 64-byte-aligned header.
        self.local_epoch = unsafe { load_header_u64(self.data, 16) };
        self.local_read_idx = self.read_write_idx();
    }

    /// Read the current write index using proper atomic load (Acquire ordering)
    #[inline]
    fn read_write_idx(&self) -> u64 {
        RawV2Ring(self.data).load_write_idx()
    }

    /// Try to read the next V2 event (non-blocking)
    ///
    /// Returns `None` if no new events are available.
    pub fn try_read(&mut self) -> Option<ShmPrivateEventV2> {
        let ring = RawV2Ring(self.data);
        try_read_v2_ring(
            &ring,
            V2_RING_BUFFER_SLOTS,
            64,
            &mut self.local_read_idx,
            &mut self.local_epoch,
            &mut self.integrity_lost,
        )
    }

    /// Consume an integrity alarm (overflow, corrupt slot, or producer index reset).
    /// The caller must stop new orders and reconcile authoritative account state.
    pub fn take_integrity_loss(&mut self) -> bool {
        std::mem::take(&mut self.integrity_lost)
    }

    pub fn local_read_idx(&self) -> u64 {
        self.local_read_idx
    }

    pub fn write_idx(&self) -> u64 {
        self.read_write_idx()
    }

    pub fn has_events(&self) -> bool {
        self.local_read_idx < self.read_write_idx()
    }

    pub fn unread_count(&self) -> u64 {
        self.read_write_idx().saturating_sub(self.local_read_idx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ring_v2(index: u64, generation: u64, event: ShmPrivateEventV2) -> ShmEventReaderV2 {
        let mut map = memmap2::MmapMut::map_anon(V2_TOTAL_SIZE).unwrap();
        map[0..8].copy_from_slice(&index.to_ne_bytes());
        map[8..16].copy_from_slice(&generation.to_ne_bytes());
        let slot = event.sequence as usize % V2_RING_BUFFER_SLOTS as usize;
        // SAFETY: anonymous mmap is page aligned; slot is within allocated extent.
        unsafe {
            std::ptr::write(
                map.as_mut_ptr()
                    .add(V2_HEADER_SIZE + slot * V2_EVENT_SIZE)
                    .cast(),
                event,
            );
        }
        let mmap = map.make_read_only().unwrap();
        let data = mmap.as_ptr();
        ShmEventReaderV2 {
            _backing: ShmBacking::Mmap(mmap),
            data,
            local_read_idx: 0,
            local_epoch: 0,
            integrity_lost: false,
        }
    }

    #[test]
    fn v2_reads_zero_based_first_event_once() {
        let event = ShmPrivateEventV2::order_created(0, 2, 1, 5, 7, 5, 100.0, 0.1, false, 0);
        let mut reader = ring_v2(1, 2, event);
        assert_eq!(reader.try_read().unwrap().client_order_id, 7);
        assert_eq!(reader.local_read_idx(), 1);
        assert!(reader.try_read().is_none());
    }

    #[test]
    fn v2_does_not_consume_while_writer_is_overwriting() {
        let event = ShmPrivateEventV2::order_created(0, 2, 1, 5, 7, 5, 100.0, 0.1, false, 0);
        let mut reader = ring_v2(1, 3, event);
        assert!(reader.try_read().is_none());
        assert_eq!(reader.local_read_idx(), 0);
    }

    #[test]
    fn v2_overflow_reads_oldest_surviving_slot() {
        let event = ShmPrivateEventV2::order_created(5, 2, 1, 5, 7, 5, 100.0, 0.1, false, 0);
        let mut reader = ring_v2(V2_RING_BUFFER_SLOTS + 5, 10, event);
        assert_eq!(reader.try_read().unwrap().sequence, 5);
        assert_eq!(reader.local_read_idx(), 6);
        assert!(reader.take_integrity_loss());
        assert!(!reader.take_integrity_loss());
    }

    #[test]
    fn v2_rejects_mismatched_slot_sequence() {
        let event = ShmPrivateEventV2::order_created(
            V2_RING_BUFFER_SLOTS,
            2,
            1,
            5,
            7,
            5,
            100.0,
            0.1,
            false,
            0,
        );
        let mut reader = ring_v2(1, 2, event);
        assert!(reader.try_read().is_none());
        assert_eq!(reader.local_read_idx(), 0);
    }

    #[test]
    fn producer_index_regression_is_reported() {
        let mut reader = ring_v2(1, 2, ShmPrivateEventV2::default());
        reader.local_read_idx = 100;
        assert!(reader.try_read().is_none());
        assert!(reader.take_integrity_loss());
    }

    #[test]
    fn v1_uses_the_same_generation_protocol() {
        let mut map = memmap2::MmapMut::map_anon(V1_TOTAL_SIZE).unwrap();
        map[0..8].copy_from_slice(&1u64.to_ne_bytes());
        map[8..16].copy_from_slice(&2u64.to_ne_bytes());
        let event = ShmPrivateEvent::order_created(0, 2, 1, 5, 0.1, false);
        // SAFETY: anonymous map has a fully allocated aligned first slot.
        unsafe {
            std::ptr::write(map.as_mut_ptr().add(V1_HEADER_SIZE).cast(), event);
        }
        let mmap = map.make_read_only().unwrap();
        let data = mmap.as_ptr();
        let mut reader = ShmEventReader {
            _backing: ShmBacking::Mmap(mmap),
            data,
            local_read_idx: 0,
            integrity_lost: false,
        };
        assert_eq!(reader.try_read().unwrap().order_id, 5);
        assert!(reader.try_read().is_none());
    }

    #[test]
    fn v2_producer_epoch_change_reports_integrity_loss() {
        let mut map = memmap2::MmapMut::map_anon(V2_TOTAL_SIZE).unwrap();
        map[0..8].copy_from_slice(&1u64.to_ne_bytes());
        map[8..16].copy_from_slice(&2u64.to_ne_bytes());
        map[16..24].copy_from_slice(&1u64.to_ne_bytes());
        let event = ShmPrivateEventV2::order_created(0, 2, 1, 5, 7, 5, 100.0, 0.1, false, 0);
        // SAFETY: anonymous mmap is page aligned; slot 0 is within allocated extent.
        unsafe {
            std::ptr::write(map.as_mut_ptr().add(V2_HEADER_SIZE).cast(), event);
        }
        let mmap = map.make_read_only().unwrap();
        let data = mmap.as_ptr();
        let mut reader = ShmEventReaderV2 {
            _backing: ShmBacking::Mmap(mmap),
            data,
            local_read_idx: 0,
            local_epoch: 0,
            integrity_lost: false,
        };
        assert_eq!(reader.try_read().unwrap().client_order_id, 7);
        assert!(reader.take_integrity_loss());
        assert!(!reader.take_integrity_loss());
    }

    #[test]
    fn v2_and_v1_atomic_slot_loads_preserve_all_fields() {
        let v1_orig = ShmPrivateEvent::order_filled(9, 2, 1, 42, 123.45, 0.25, 0.75, 0.003, true);
        let mut v1_map = memmap2::MmapMut::map_anon(V1_TOTAL_SIZE).unwrap();
        v1_map[0..8].copy_from_slice(&10u64.to_ne_bytes());
        v1_map[8..16].copy_from_slice(&2u64.to_ne_bytes());
        let v1_slot = 9usize;
        unsafe {
            std::ptr::write(
                v1_map
                    .as_mut_ptr()
                    .add(V1_HEADER_SIZE + v1_slot * V1_EVENT_SIZE)
                    .cast(),
                v1_orig,
            );
        }
        let v1_mmap = v1_map.make_read_only().unwrap();
        let v1_data = v1_mmap.as_ptr();
        let mut v1_reader = ShmEventReader {
            _backing: ShmBacking::Mmap(v1_mmap),
            data: v1_data,
            local_read_idx: 9,
            integrity_lost: false,
        };
        let v1_read = v1_reader.try_read().unwrap();
        assert_eq!(v1_read.sequence, v1_orig.sequence);
        assert_eq!(v1_read.exchange_id, v1_orig.exchange_id);
        assert_eq!(v1_read.event_type, v1_orig.event_type);
        assert_eq!(v1_read.symbol_id, v1_orig.symbol_id);
        assert_eq!(v1_read.order_id, v1_orig.order_id);
        assert_eq!(v1_read.fill_price, v1_orig.fill_price);
        assert_eq!(v1_read.fill_size, v1_orig.fill_size);
        assert_eq!(v1_read.remaining_size, v1_orig.remaining_size);
        assert_eq!(v1_read.fee_paid, v1_orig.fee_paid);
        assert_eq!(v1_read.is_ask, v1_orig.is_ask);

        let v2_orig = ShmPrivateEventV2::order_filled(
            4,
            2,
            1,
            88,
            99,
            555,
            2500.5,
            0.75,
            0.25,
            -0.012,
            false,
            1_700_000_000_123,
            9876,
        )
        .with_fee_source(crate::types::events::FeeSource::RateDerived);
        let mut v2_reader = ring_v2(5, 2, v2_orig);
        v2_reader.local_read_idx = 4;
        let v2_read = v2_reader.try_read().unwrap();
        assert_eq!(v2_read.sequence, v2_orig.sequence);
        assert_eq!(v2_read.exchange_id, v2_orig.exchange_id);
        assert_eq!(v2_read.event_type, v2_orig.event_type);
        assert_eq!(v2_read.symbol_id, v2_orig.symbol_id);
        assert_eq!(v2_read.exchange_order_id, v2_orig.exchange_order_id);
        assert_eq!(v2_read.fill_price, v2_orig.fill_price);
        assert_eq!(v2_read.fill_size, v2_orig.fill_size);
        assert_eq!(v2_read.remaining_size, v2_orig.remaining_size);
        assert_eq!(v2_read.fee_paid, v2_orig.fee_paid);
        assert_eq!(v2_read.is_ask, v2_orig.is_ask);
        assert_eq!(v2_read.client_order_id, v2_orig.client_order_id);
        assert_eq!(v2_read.order_index, v2_orig.order_index);
        assert_eq!(v2_read.original_size, v2_orig.original_size);
        assert_eq!(v2_read.order_price, v2_orig.order_price);
        assert_eq!(v2_read.timestamp_ns, v2_orig.timestamp_ns);
        assert_eq!(v2_read.trade_id, v2_orig.trade_id);
        assert_eq!(v2_read.fee_source, v2_orig.fee_source);
    }

    #[test]
    fn miri_aligned_slice_v1_and_v2_event_rings() {
        let mut v1_buf = vec![Align64::default(); V1_TOTAL_SIZE / 64].into_boxed_slice();
        v1_buf[0].0[0..8].copy_from_slice(&1u64.to_ne_bytes());
        v1_buf[0].0[8..16].copy_from_slice(&2u64.to_ne_bytes());
        let ev1 = ShmPrivateEvent::order_created(0, 2, 1, 55, 0.25, true);
        // SAFETY: `ShmPrivateEvent` is 64B-aligned and 64 bytes wide.
        v1_buf[1]
            .0
            .copy_from_slice(&unsafe { std::mem::transmute::<ShmPrivateEvent, [u8; 64]>(ev1) });
        // SAFETY: `v1_buf` outlives `r1` and is not mutated while `r1` exists.
        let mut r1 = unsafe { ShmEventReader::from_aligned_slice(&v1_buf).unwrap() };
        assert_eq!(r1.try_read().unwrap().order_id, 55);
        assert!(r1.try_read().is_none());

        let mut v2_buf = vec![Align64::default(); V2_TOTAL_SIZE / 64].into_boxed_slice();
        v2_buf[0].0[0..8].copy_from_slice(&1u64.to_ne_bytes());
        v2_buf[0].0[8..16].copy_from_slice(&2u64.to_ne_bytes());
        v2_buf[0].0[16..24].copy_from_slice(&1u64.to_ne_bytes());
        let ev2 = ShmPrivateEventV2::order_created(0, 2, 1, 88, 777, 9, 100.0, 0.5, false, 1234);
        // SAFETY: `ShmPrivateEventV2` is 64B-aligned and 128 bytes wide (2 cache lines).
        let raw2 = unsafe { std::mem::transmute::<ShmPrivateEventV2, [[u8; 64]; 2]>(ev2) };
        v2_buf[1].0.copy_from_slice(&raw2[0]);
        v2_buf[2].0.copy_from_slice(&raw2[1]);
        let mut r2 = ShmEventReaderV2::from_boxed_aligned(v2_buf).unwrap();
        let got = r2.try_read().unwrap();
        assert_eq!(
            (got.sequence, got.client_order_id, got.timestamp_ns),
            (0, 777, 1234)
        );
        assert!(!r2.take_integrity_loss());
        let short = vec![Align64::default(); 2].into_boxed_slice();
        assert!(ShmEventReaderV2::from_boxed_aligned(short).is_err());
    }

    #[cfg(loom)]
    mod loom_tests {
        use super::*;

        struct AtomicV2SingleSlotRing {
            write_idx: sync_atomic::AtomicU64,
            generation: sync_atomic::AtomicU64,
            producer_epoch: sync_atomic::AtomicU64,
            // Boundary slot words (seq=0, client_order_id=8, order_price=11, timestamp_ns=12).
            seq_word: sync_atomic::AtomicU64,
            cloid_word: sync_atomic::AtomicU64,
            price_word: sync_atomic::AtomicU64,
            ts_word: sync_atomic::AtomicU64,
        }

        impl AtomicV2SingleSlotRing {
            fn new() -> Self {
                Self {
                    write_idx: sync_atomic::AtomicU64::new(0),
                    generation: sync_atomic::AtomicU64::new(0),
                    producer_epoch: sync_atomic::AtomicU64::new(0),
                    seq_word: sync_atomic::AtomicU64::new(0),
                    cloid_word: sync_atomic::AtomicU64::new(0),
                    price_word: sync_atomic::AtomicU64::new(0),
                    ts_word: sync_atomic::AtomicU64::new(0),
                }
            }

            fn write_flip(&self, seq: u64, gen_base: u64) {
                self.generation
                    .store(gen_base + 1, sync_atomic::Ordering::Release);
                sync_atomic::fence(sync_atomic::Ordering::Release);
                self.seq_word.store(seq, sync_atomic::Ordering::Relaxed);
                self.cloid_word
                    .store(200 + seq, sync_atomic::Ordering::Relaxed);
                self.price_word.store(
                    (1000.0 + seq as f64).to_bits(),
                    sync_atomic::Ordering::Relaxed,
                );
                self.ts_word
                    .store((seq + 1) * 1000, sync_atomic::Ordering::Relaxed);
                self.write_idx
                    .store(seq + 1, sync_atomic::Ordering::Release);
                self.generation
                    .store(gen_base + 2, sync_atomic::Ordering::Release);
            }
        }

        impl V2RingAccess for AtomicV2SingleSlotRing {
            fn load_write_idx(&self) -> u64 {
                let val = self.write_idx.load(sync_atomic::Ordering::Acquire);
                sync_atomic::fence(sync_atomic::Ordering::Acquire);
                val
            }
            fn load_generation(&self) -> u64 {
                self.generation.load(sync_atomic::Ordering::Acquire)
            }
            fn load_producer_epoch(&self) -> u64 {
                self.producer_epoch.load(sync_atomic::Ordering::Acquire)
            }
            fn load_slot_words(&self, _slot: usize) -> [u64; 16] {
                let mut w = [0u64; 16];
                w[0] = self.seq_word.load(sync_atomic::Ordering::Relaxed);
                w[8] = self.cloid_word.load(sync_atomic::Ordering::Relaxed);
                w[11] = self.price_word.load(sync_atomic::Ordering::Relaxed);
                w[12] = self.ts_word.load(sync_atomic::Ordering::Relaxed);
                w
            }
        }

        #[test]
        fn loom_single_slot_v2_event_ring() {
            let mut builder = loom::model::Builder::new();
            builder.preemption_bound = Some(2);
            builder.check(|| {
                let ring = loom::sync::Arc::new(AtomicV2SingleSlotRing::new());
                let w = loom::sync::Arc::clone(&ring);
                let writer = loom::thread::spawn(move || {
                    w.write_flip(0, 0);
                    w.write_flip(1, 2);
                });
                let validate = |ev: &ShmPrivateEventV2| {
                    let s = ev.sequence;
                    assert!(s == 0 || s == 1, "unexpected seq {s}");
                    assert_eq!(ev.client_order_id, 200 + s as i64);
                    assert_eq!(ev.order_price, 1000.0 + s as f64);
                    assert_eq!(ev.timestamp_ns, (s + 1) * 1000);
                };
                let (mut ridx, mut ep, mut lost) = (0, 0, false);
                if let Some(ev) = try_read_v2_ring(&*ring, 1, 2, &mut ridx, &mut ep, &mut lost) {
                    validate(&ev);
                }
                writer.join().unwrap();
                while let Some(ev) = try_read_v2_ring(&*ring, 1, 2, &mut ridx, &mut ep, &mut lost) {
                    validate(&ev);
                }
                assert_eq!(ridx, 2);
            });
        }
    }
}
