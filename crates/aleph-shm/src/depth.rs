//! Order book depth shared-memory reader (`ShmDepthReader`).

use crate::backing::{Align64, ShmBacking, read_aligned_magic};
use crate::error::{ShmError, ShmResult};
use crate::seqlock::{DEFAULT_MAX_SPINS, SeqlockWait};
use aleph_abi::{
    DEPTH_LEVELS, DEPTH_MAGIC_V12, NUM_EXCHANGES, NUM_SYMBOLS, PriceLevel, ShmDepthSnapshot,
};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

mod sync_atomic {
    #[cfg(all(loom, test))]
    pub use loom::sync::atomic::{AtomicU32, AtomicU64, Ordering, fence};

    #[cfg(not(all(loom, test)))]
    pub use std::sync::atomic::{Ordering, fence};
}

const HEADER_SIZE: usize = NUM_SYMBOLS * std::mem::size_of::<u64>();
const SLOT_SIZE: usize = 256;

trait DepthSlotWords {
    fn load_seq(&self) -> u32;
    fn load_payload(&self) -> (u32, u64, [u64; DEPTH_LEVELS * 4]);
}

struct RawDepthSlot(*const ShmDepthSnapshot);

impl DepthSlotWords for RawDepthSlot {
    #[inline(always)]
    fn load_seq(&self) -> u32 {
        // SAFETY: Seqlock is the aligned first field of a validated SHM depth slot.
        unsafe { (*self.0.cast::<AtomicU32>()).load(Ordering::Acquire) }
    }

    #[inline(always)]
    fn load_payload(&self) -> (u32, u64, [u64; DEPTH_LEVELS * 4]) {
        // SAFETY: Offset 4 is u32-aligned, offset 16 is u64-aligned, and offsets 24..184
        // (`24 + i * 8`) are u64-aligned contiguous bid/ask price-level words.
        unsafe {
            let header = (*self.0.byte_add(4).cast::<AtomicU32>())
                .load(Ordering::Relaxed)
                .to_le();
            let timestamp_ns = (*self.0.byte_add(16).cast::<AtomicU64>()).load(Ordering::Relaxed);
            let words = std::array::from_fn(|i| {
                (*self.0.byte_add(24 + i * 8).cast::<AtomicU64>()).load(Ordering::Relaxed)
            });
            (header, timestamp_ns, words)
        }
    }
}

#[inline(always)]
fn read_depth_slot_seqlock<S: DepthSlotWords>(
    slot: &S,
    symbol_id: u16,
    exchange_id: u8,
    mut wait: SeqlockWait,
) -> (Option<ShmDepthSnapshot>, u64, bool) {
    let mut torn_retries: u64 = 0;
    loop {
        let seq_before = slot.load_seq();
        if seq_before & 1 != 0 {
            if !wait.step() {
                return (None, torn_retries, true);
            }
            continue;
        }
        let (header, timestamp_ns, words) = slot.load_payload();
        sync_atomic::fence(sync_atomic::Ordering::Acquire);
        let seq_after = slot.load_seq();
        if seq_before == seq_after {
            let parsed_exchange = (header & 0xff) as u8;
            let parsed_symbol = (header >> 16) as u16;
            if timestamp_ns == 0 || parsed_exchange != exchange_id || parsed_symbol != symbol_id {
                return (None, torn_retries, false);
            }
            let bids = std::array::from_fn(|i| PriceLevel {
                price: f64::from_bits(words[2 * i]),
                size: f64::from_bits(words[2 * i + 1]),
            });
            let asks = std::array::from_fn(|i| PriceLevel {
                price: f64::from_bits(words[DEPTH_LEVELS * 2 + 2 * i]),
                size: f64::from_bits(words[DEPTH_LEVELS * 2 + 2 * i + 1]),
            });
            return (
                Some(ShmDepthSnapshot {
                    seqlock: seq_before,
                    exchange_id: parsed_exchange,
                    symbol_id: parsed_symbol,
                    _padding1: 0,
                    timestamp_ns,
                    bids,
                    asks,
                    _reserved: [0; 72],
                }),
                torn_retries,
                false,
            );
        }
        torn_retries += 1;
        if !wait.step() {
            return (None, torn_retries, true);
        }
    }
}

pub struct ShmDepthReader {
    _backing: ShmBacking,
    data: *const u8,
    max_symbols: usize,
    torn_retries: AtomicU64,
    exhausted_spins: AtomicU64,
}

fn validate_depth_bounds(byte_len: usize, num_symbols: usize) -> ShmResult<()> {
    if !(1..=NUM_SYMBOLS).contains(&num_symbols) {
        return Err(ShmError::InvalidLayout(format!(
            "invalid symbol count {num_symbols}"
        )));
    }
    let expected_size = HEADER_SIZE + num_symbols * NUM_EXCHANGES * SLOT_SIZE;
    if byte_len < expected_size {
        return Err(ShmError::InvalidLayout(format!(
            "Depth SHM too small: {byte_len} < {expected_size}"
        )));
    }
    Ok(())
}

impl ShmDepthReader {
    fn from_parts(backing: ShmBacking, data: *const u8, num_symbols: usize) -> Self {
        Self {
            _backing: backing,
            data,
            max_symbols: num_symbols,
            torn_retries: AtomicU64::new(0),
            exhausted_spins: AtomicU64::new(0),
        }
    }

    pub fn open(path: &str, num_symbols: usize) -> ShmResult<Self> {
        validate_depth_bounds(
            HEADER_SIZE + num_symbols.min(NUM_SYMBOLS) * NUM_EXCHANGES * SLOT_SIZE,
            num_symbols,
        )?;
        let file = std::fs::OpenOptions::new().read(true).open(path)?;

        // SAFETY: The producer must not truncate the file while readers are mapped.
        let mmap = unsafe { memmap2::MmapOptions::new().map(&file)? };
        validate_depth_bounds(mmap.len(), num_symbols)?;

        let magic_offset = HEADER_SIZE + std::mem::offset_of!(ShmDepthSnapshot, _reserved);
        let magic = &mmap[magic_offset..magic_offset + 16];
        if magic != DEPTH_MAGIC_V12 {
            return Err(ShmError::MagicMismatch(
                "Depth shared memory ABI magic mismatch".into(),
            ));
        }

        let data = mmap.as_ptr();
        Ok(Self::from_parts(ShmBacking::Mmap(mmap), data, num_symbols))
    }

    /// Construct a `ShmDepthReader` backed by a caller-owned 64-byte-aligned slice.
    ///
    /// # Safety
    /// The caller must guarantee that `buf` outlives the returned `ShmDepthReader` (including
    /// across any threads it is sent or shared to) and is not mutated non-atomically while alive.
    pub unsafe fn from_aligned_slice(buf: &mut [Align64], num_symbols: usize) -> ShmResult<Self> {
        validate_depth_bounds(std::mem::size_of_val(buf), num_symbols)?;
        let magic_offset = HEADER_SIZE + std::mem::offset_of!(ShmDepthSnapshot, _reserved);
        if read_aligned_magic(buf, magic_offset) != DEPTH_MAGIC_V12 {
            return Err(ShmError::MagicMismatch(
                "Depth shared memory ABI magic mismatch".into(),
            ));
        }
        Ok(Self::from_parts(
            ShmBacking::Borrowed,
            buf.as_mut_ptr().cast::<u8>().cast_const(),
            num_symbols,
        ))
    }

    /// Construct a `ShmDepthReader` owning a boxed 64-byte-aligned buffer.
    pub fn from_boxed_aligned(buf: Box<[Align64]>, num_symbols: usize) -> ShmResult<Self> {
        validate_depth_bounds(std::mem::size_of_val(&*buf), num_symbols)?;
        let magic_offset = HEADER_SIZE + std::mem::offset_of!(ShmDepthSnapshot, _reserved);
        if read_aligned_magic(&buf, magic_offset) != DEPTH_MAGIC_V12 {
            return Err(ShmError::MagicMismatch(
                "Depth shared memory ABI magic mismatch".into(),
            ));
        }
        let (backing, data) = ShmBacking::from_boxed(buf);
        Ok(Self::from_parts(backing, data, num_symbols))
    }

    #[inline]
    fn slot_offset(symbol_id: u16, exchange_id: u8) -> usize {
        HEADER_SIZE + (symbol_id as usize * NUM_EXCHANGES + exchange_id as usize) * SLOT_SIZE
    }

    /// Lock-free single-slot depth read alias matching `ShmReader::read_slot`.
    #[inline(always)]
    pub fn read_slot(&self, symbol_id: u16, exchange_id: u8) -> Option<ShmDepthSnapshot> {
        self.read_depth(symbol_id, exchange_id)
    }

    pub fn read_depth(&self, symbol_id: u16, exchange_id: u8) -> Option<ShmDepthSnapshot> {
        if symbol_id as usize >= self.max_symbols || exchange_id as usize >= NUM_EXCHANGES {
            return None;
        }
        let offset = Self::slot_offset(symbol_id, exchange_id);
        // SAFETY: Constructors validated the mapped extent; bounds above keep this slot inside it.
        let slot_ptr = unsafe { self.data.add(offset).cast::<ShmDepthSnapshot>() };
        let raw_slot = RawDepthSlot(slot_ptr);
        let (snap, retries, exhausted) = read_depth_slot_seqlock(
            &raw_slot,
            symbol_id,
            exchange_id,
            SeqlockWait::new(DEFAULT_MAX_SPINS),
        );
        if retries > 0 {
            self.torn_retries.fetch_add(retries, Ordering::Relaxed);
        }
        if exhausted {
            self.exhausted_spins.fetch_add(1, Ordering::Relaxed);
        }
        snap
    }

    pub fn read_all_exchanges(&self, symbol_id: u16) -> Vec<(u8, ShmDepthSnapshot)> {
        (0..NUM_EXCHANGES as u8)
            .filter_map(|exch_id| {
                self.read_depth(symbol_id, exch_id)
                    .map(|snapshot| (exch_id, snapshot))
            })
            .collect()
    }

    pub fn torn_retries(&self) -> u64 {
        self.torn_retries.load(Ordering::Relaxed)
    }

    pub fn exhausted_spins(&self) -> u64 {
        self.exhausted_spins.load(Ordering::Relaxed)
    }
}

// SAFETY: mmap owns the backing storage; reads copy snapshots under the seqlock.
unsafe impl Send for ShmDepthReader {}
// SAFETY: Concurrent readers only perform atomic loads on mmap and Relaxed AtomicU64 updates.
unsafe impl Sync for ShmDepthReader {}

#[cfg(test)]
#[path = "depth_tests.rs"]
mod tests;
