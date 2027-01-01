//! Lock-free private event ring buffer readers (`ShmEventReader`, `ShmEventReaderV2`).

use crate::backing::{Align64, ShmBacking};
use crate::error::{ShmError, ShmResult};
use aleph_abi::{ShmPrivateEvent, ShmPrivateEventV2};
use memmap2::Mmap;
use std::fs::OpenOptions;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering, fence};

mod sync_atomic {
    #[cfg(all(loom, test))]
    pub use loom::hint::spin_loop;
    #[cfg(all(loom, test))]
    pub use loom::sync::atomic::{AtomicU64, Ordering, fence};

    #[cfg(not(all(loom, test)))]
    pub use std::hint::spin_loop;
    #[cfg(not(all(loom, test)))]
    pub use std::sync::atomic::{Ordering, fence};
}

const V1_RING_BUFFER_SLOTS: u64 = 1024;
const V1_EVENT_SIZE: usize = 64;
const V1_HEADER_SIZE: usize = 64;
const V1_TOTAL_SIZE: usize = V1_HEADER_SIZE + (V1_RING_BUFFER_SLOTS as usize * V1_EVENT_SIZE);

const V2_RING_BUFFER_SLOTS: u64 = 1024;
const V2_EVENT_SIZE: usize = 128;
const V2_HEADER_SIZE: usize = 64;
const V2_TOTAL_SIZE: usize = V2_HEADER_SIZE + (V2_RING_BUFFER_SLOTS as usize * V2_EVENT_SIZE);

#[inline]
unsafe fn load_header_u64(data: *const u8, byte_offset: usize) -> u64 {
    // SAFETY: Constructors validate the complete 64-byte-aligned header.
    unsafe { (*data.add(byte_offset).cast::<AtomicU64>()).load(Ordering::Acquire) }
}

fn mmap_readonly(path: &Path) -> ShmResult<Mmap> {
    let file = OpenOptions::new().read(true).open(path).map_err(|e| {
        ShmError::InvalidLayout(format!("Failed to open {}: {}", path.display(), e))
    })?;
    // SAFETY: Producer owns the SHM file and does not truncate a live mapping.
    unsafe { Mmap::map(&file) }
        .map_err(|e| ShmError::InvalidLayout(format!("Failed to mmap: {}", e)))
}

fn validate_ring_len(len: usize, required: usize, label: &str) -> ShmResult<()> {
    if len < required {
        return Err(ShmError::InvalidLayout(format!(
            "{label} too small: {len} < {required}"
        )));
    }
    Ok(())
}

/// Lock-free event ring buffer reader (V1: 64-byte events).
///
/// DEPRECATED: Use `ShmEventReaderV2` for new code.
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

    pub fn new<P: AsRef<Path>>(path: P) -> ShmResult<Self> {
        let mmap = mmap_readonly(path.as_ref())?;
        validate_ring_len(mmap.len(), V1_TOTAL_SIZE, "Shared memory")?;
        let data = mmap.as_ptr();
        Ok(Self::from_parts(ShmBacking::Mmap(mmap), data))
    }

    pub fn new_default() -> ShmResult<Self> {
        Self::new(crate::path::shm_dir().join("aleph-events"))
    }

    /// Construct a V1 event reader over a caller-owned 64-byte-aligned slice.
    ///
    /// # Safety
    /// The caller must guarantee `buf` outlives `Self` and is not mutated non-atomically.
    pub unsafe fn from_aligned_slice(buf: &mut [Align64]) -> ShmResult<Self> {
        validate_ring_len(std::mem::size_of_val(buf), V1_TOTAL_SIZE, "Shared memory")?;
        Ok(Self::from_parts(
            ShmBacking::Borrowed,
            buf.as_mut_ptr().cast::<u8>().cast_const(),
        ))
    }

    pub fn from_boxed_aligned(buf: Box<[Align64]>) -> ShmResult<Self> {
        validate_ring_len(std::mem::size_of_val(&*buf), V1_TOTAL_SIZE, "Shared memory")?;
        let (backing, data) = ShmBacking::from_boxed(buf);
        Ok(Self::from_parts(backing, data))
    }

    #[inline]
    fn read_write_idx(&self) -> u64 {
        // SAFETY: First 8 bytes of validated SHM header hold `write_idx`.
        let val = unsafe { load_header_u64(self.data, 0) };
        fence(Ordering::Acquire);
        val
    }

    #[inline]
    fn read_slot(&self, slot: usize) -> ShmPrivateEvent {
        const _: () = assert!(V1_HEADER_SIZE.is_multiple_of(8) && V1_EVENT_SIZE == 64);
        let offset = V1_HEADER_SIZE + (slot * V1_EVENT_SIZE);
        // SAFETY: Backing is page/64B-aligned and validated >= V1_TOTAL_SIZE; slot < V1_RING_BUFFER_SLOTS.
        let words_ptr = unsafe { self.data.add(offset).cast::<AtomicU64>() };
        let words: [u64; 8] = std::array::from_fn(|i| {
            // SAFETY: `i < 8` and the 64-byte event fits inside the validated mapping, so
            // `words_ptr.add(i)` stays within the slot. The words are read as atomics.
            unsafe { (*words_ptr.add(i)).load(Ordering::Relaxed) }
        });
        ShmPrivateEvent::from_words(words)
    }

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
        // SAFETY: Header bytes 8..16 hold the producer generation, validated at construction.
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
        std::array::from_fn(|i| {
            // SAFETY: `i < 16` and the 128-byte event fits inside the validated mapping, so
            // `words_ptr.add(i)` stays within the slot. The words are read as atomics.
            unsafe { (*words_ptr.add(i)).load(Ordering::Relaxed) }
        })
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
    // Report a restart immediately, but commit the new epoch only together
    // with a stable write index. A busy first poll must not cause the next
    // poll to mistake a reset for a same-epoch regression and skip its data.
    let mut epoch = ring.load_producer_epoch();
    *integrity_lost |= epoch != *local_epoch;
    for _ in 0..max_retries {
        let before = ring.load_generation();
        if before & 1 != 0 {
            sync_atomic::spin_loop();
            continue;
        }
        let write_idx = ring.load_write_idx();
        let read_idx = (*local_read_idx).max(write_idx.saturating_sub(ring_slots));
        let words =
            (read_idx < write_idx).then(|| ring.load_slot_words((read_idx % ring_slots) as usize));
        sync_atomic::fence(sync_atomic::Ordering::Acquire);
        let after_epoch = ring.load_producer_epoch();
        if ring.load_generation() != before || after_epoch != epoch {
            *integrity_lost |= after_epoch != epoch;
            epoch = after_epoch;
            sync_atomic::spin_loop();
            continue;
        }
        let epoch_changed = epoch != *local_epoch;
        *local_epoch = epoch;
        if write_idx < *local_read_idx {
            *integrity_lost = true;
            *local_read_idx = if epoch_changed {
                write_idx.saturating_sub(ring_slots)
            } else {
                write_idx
            };
            return None;
        }
        let event = ShmPrivateEventV2::from_words(words?);
        if event.sequence != read_idx {
            *integrity_lost = true;
            if epoch_changed {
                *local_read_idx = write_idx.saturating_sub(ring_slots);
            }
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

/// Lock-free event ring buffer reader (V2: 128-byte events).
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

    pub fn new<P: AsRef<Path>>(path: P) -> ShmResult<Self> {
        let mmap = mmap_readonly(path.as_ref())?;
        validate_ring_len(mmap.len(), V2_TOTAL_SIZE, "V2 shared memory")?;
        let data = mmap.as_ptr();
        Ok(Self::from_parts(ShmBacking::Mmap(mmap), data))
    }

    pub fn new_default() -> ShmResult<Self> {
        Self::new(crate::path::shm_dir().join("aleph-events-v2"))
    }

    /// Open at a stable producer tail. Returns an I/O `WouldBlock` error when
    /// the producer is restarting or no even generation survives the bounded retries.
    pub fn open_at_tail<P: AsRef<Path>>(path: P) -> ShmResult<Self> {
        let mut reader = Self::new(path)?;
        reader.skip_to_end();
        if reader.integrity_lost {
            return Err(std::io::Error::new(
                std::io::ErrorKind::WouldBlock,
                "V2 event producer tail is unstable",
            )
            .into());
        }
        Ok(reader)
    }

    pub fn open_at_tail_default() -> ShmResult<Self> {
        Self::open_at_tail(crate::path::shm_dir().join("aleph-events-v2"))
    }

    /// Construct a V2 event reader over a caller-owned 64-byte-aligned slice.
    ///
    /// # Safety
    /// The caller must guarantee `buf` outlives `Self` and is not mutated non-atomically.
    pub unsafe fn from_aligned_slice(buf: &mut [Align64]) -> ShmResult<Self> {
        validate_ring_len(
            std::mem::size_of_val(buf),
            V2_TOTAL_SIZE,
            "V2 shared memory",
        )?;
        Ok(Self::from_parts(
            ShmBacking::Borrowed,
            buf.as_mut_ptr().cast::<u8>().cast_const(),
        ))
    }

    pub fn from_boxed_aligned(buf: Box<[Align64]>) -> ShmResult<Self> {
        validate_ring_len(
            std::mem::size_of_val(&*buf),
            V2_TOTAL_SIZE,
            "V2 shared memory",
        )?;
        let (backing, data) = ShmBacking::from_boxed(buf);
        Ok(Self::from_parts(backing, data))
    }

    /// Skip to a published tail. A producer change raises the integrity alarm.
    /// An unstable snapshot raises the same alarm and leaves the cursor intact.
    pub fn skip_to_end(&mut self) {
        let ring = RawV2Ring(self.data);
        for _ in 0..64 {
            let gen_before = ring.load_generation();
            if gen_before & 1 != 0 {
                sync_atomic::spin_loop();
                continue;
            }
            let epoch = ring.load_producer_epoch();
            let write_idx = ring.load_write_idx();
            if ring.load_generation() == gen_before && ring.load_producer_epoch() == epoch {
                self.integrity_lost |= epoch != self.local_epoch || write_idx < self.local_read_idx;
                self.local_epoch = epoch;
                self.local_read_idx = write_idx;
                return;
            }
            sync_atomic::spin_loop();
        }
        self.integrity_lost = true;
    }

    #[inline]
    fn read_write_idx(&self) -> u64 {
        RawV2Ring(self.data).load_write_idx()
    }

    /// Pop the next V2 private event from the SPSC ring buffer (alias for [`Self::try_read`]).
    #[inline(always)]
    pub fn try_pop(&mut self) -> Option<ShmPrivateEventV2> {
        self.try_read()
    }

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
#[path = "event_tests.rs"]
mod tests;
