//! Lock-free BBO Shared Matrix reader (`ShmReader`).

use crate::backing::{Align64, ShmBacking, read_aligned_magic};
use crate::error::{ShmError, ShmResult};
use aleph_abi::{
    FEEDER_RECEIPT_NS_OFFSET, NUM_EXCHANGES, NUM_SYMBOLS, SHM_MAGIC_V12, ShmBboMessage,
};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

mod sync_atomic {
    #[cfg(all(loom, test))]
    pub use loom::hint::spin_loop;
    #[cfg(all(loom, test))]
    pub use loom::sync::atomic::{AtomicU32, AtomicU64, Ordering, fence};

    #[cfg(not(all(loom, test)))]
    pub use std::hint::spin_loop;
    #[cfg(not(all(loom, test)))]
    pub use std::sync::atomic::{Ordering, fence};
}

const SLOT_SIZE: usize = 64;
const VERSION_SIZE: usize = 8;

trait BboSlotWords {
    fn load_seq(&self) -> u32;
    fn load_payload(&self) -> (u32, [u64; 6]);
}

struct RawBboSlot(*const ShmBboMessage);

impl BboSlotWords for RawBboSlot {
    #[inline(always)]
    fn load_seq(&self) -> u32 {
        // SAFETY: `self.0` points to a 64-byte-aligned `ShmBboMessage` within validated SHM.
        unsafe { (*self.0.cast::<AtomicU32>()).load(Ordering::Acquire) }
    }

    #[inline(always)]
    fn load_payload(&self) -> (u32, [u64; 6]) {
        // SAFETY: Offset 4 is u32-aligned and offsets 8..56 (`8 + i * 8`) are u64-aligned.
        unsafe {
            let w = (*self.0.byte_add(4).cast::<AtomicU32>())
                .load(Ordering::Relaxed)
                .to_le();
            let words = std::array::from_fn(|i| {
                (*self.0.byte_add(8 + i * 8).cast::<AtomicU64>()).load(Ordering::Relaxed)
            });
            (w, words)
        }
    }
}

#[derive(Clone, Copy)]
enum BboSeqlockExhausted {
    StuckOdd { seq: u32, spins: u32 },
    TornLimit { spins: u32 },
}

#[inline(always)]
fn read_bbo_slot_seqlock<S: BboSlotWords>(
    slot: &S,
    max_spins: u32,
) -> (ShmBboMessage, u64, Option<BboSeqlockExhausted>) {
    let mut spin_count: u32 = 0;
    let mut torn_retries: u64 = 0;

    loop {
        let seq1 = slot.load_seq();
        if seq1 & 1 != 0 {
            spin_count += 1;
            if spin_count > max_spins {
                return (
                    ShmBboMessage::default(),
                    torn_retries,
                    Some(BboSeqlockExhausted::StuckOdd {
                        seq: seq1,
                        spins: spin_count,
                    }),
                );
            }
            sync_atomic::spin_loop();
            continue;
        }

        let (w, words) = slot.load_payload();
        let mut _reserved = [0u8; 16];
        _reserved[..8].copy_from_slice(&words[5].to_ne_bytes());

        let msg = ShmBboMessage {
            seqlock: seq1,
            msg_type: (w & 0xff) as u8,
            exchange_id: ((w >> 8) & 0xff) as u8,
            symbol_id: (w >> 16) as u16,
            timestamp_ns: words[0],
            bid_price: f64::from_bits(words[1]),
            bid_size: f64::from_bits(words[2]),
            ask_price: f64::from_bits(words[3]),
            ask_size: f64::from_bits(words[4]),
            _reserved,
        };

        // Order payload loads before the validation load on ARM as well as x86.
        sync_atomic::fence(sync_atomic::Ordering::Acquire);

        let seq2 = slot.load_seq();
        if seq1 == seq2 {
            return (msg, torn_retries, None);
        }

        torn_retries = torn_retries.saturating_add(1);
        spin_count += 1;
        if spin_count > max_spins {
            return (
                ShmBboMessage::default(),
                torn_retries,
                Some(BboSeqlockExhausted::TornLimit { spins: spin_count }),
            );
        }
        sync_atomic::spin_loop();
    }
}

pub struct ShmReader {
    // Keeps backing storage alive when owned (mmap or boxed aligned buffer).
    _backing: ShmBacking,
    data: *const u8,
    local_versions: [u64; NUM_SYMBOLS],
    max_symbols: usize,
    next_symbol: usize,
    torn_retries: u64,
    exhausted_spins: u64,
}

fn validate_bbo_bounds(byte_len: usize, num_symbols: usize) -> ShmResult<()> {
    if !(1..=NUM_SYMBOLS).contains(&num_symbols) {
        return Err(ShmError::InvalidLayout(format!(
            "invalid symbol count {num_symbols}"
        )));
    }
    let expected_size = NUM_SYMBOLS * VERSION_SIZE + num_symbols * NUM_EXCHANGES * SLOT_SIZE;
    if byte_len < expected_size {
        return Err(ShmError::InvalidLayout(format!(
            "BBO shared memory is truncated: {byte_len} < {expected_size}"
        )));
    }
    Ok(())
}

impl ShmReader {
    fn from_parts(backing: ShmBacking, data: *const u8, num_symbols: usize) -> Self {
        Self {
            _backing: backing,
            data,
            local_versions: [0u64; NUM_SYMBOLS],
            max_symbols: num_symbols,
            next_symbol: 0,
            torn_retries: 0,
            exhausted_spins: 0,
        }
    }

    pub fn open(path: &str, num_symbols: usize) -> ShmResult<Self> {
        let file = std::fs::File::open(path)?;
        // SAFETY: The producer owns the file and must not truncate a live mapping.
        let mmap = unsafe { memmap2::Mmap::map(&file)? };
        validate_bbo_bounds(mmap.len(), num_symbols)?;
        let magic_offset = NUM_SYMBOLS * VERSION_SIZE + FEEDER_RECEIPT_NS_OFFSET;
        let magic = &mmap[magic_offset..magic_offset + 16];
        if magic != SHM_MAGIC_V12 {
            return Err(ShmError::MagicMismatch(
                "BBO shared memory ABI magic mismatch".into(),
            ));
        }

        let data = mmap.as_ptr();
        Ok(Self::from_parts(ShmBacking::Mmap(mmap), data, num_symbols))
    }

    /// Construct a `ShmReader` backed by a caller-owned 64-byte-aligned slice.
    ///
    /// # Safety
    /// The caller must guarantee that `buf` outlives the returned `ShmReader` and is not
    /// mutated non-atomically while this reader is alive.
    pub unsafe fn from_aligned_slice(buf: &mut [Align64], num_symbols: usize) -> ShmResult<Self> {
        validate_bbo_bounds(std::mem::size_of_val(buf), num_symbols)?;
        let magic_offset = NUM_SYMBOLS * VERSION_SIZE + FEEDER_RECEIPT_NS_OFFSET;
        let magic = read_aligned_magic(buf, magic_offset);
        if magic != SHM_MAGIC_V12 {
            return Err(ShmError::MagicMismatch(
                "BBO shared memory ABI magic mismatch".into(),
            ));
        }
        Ok(Self::from_parts(
            ShmBacking::Borrowed,
            buf.as_mut_ptr().cast::<u8>().cast_const(),
            num_symbols,
        ))
    }

    /// Construct a `ShmReader` owning a boxed 64-byte-aligned buffer.
    pub fn from_boxed_aligned(buf: Box<[Align64]>, num_symbols: usize) -> ShmResult<Self> {
        validate_bbo_bounds(std::mem::size_of_val(&*buf), num_symbols)?;
        let magic_offset = NUM_SYMBOLS * VERSION_SIZE + FEEDER_RECEIPT_NS_OFFSET;
        let magic = read_aligned_magic(&buf, magic_offset);
        if magic != SHM_MAGIC_V12 {
            return Err(ShmError::MagicMismatch(
                "BBO shared memory ABI magic mismatch".into(),
            ));
        }
        let (backing, data) = ShmBacking::from_boxed(buf);
        Ok(Self::from_parts(backing, data, num_symbols))
    }

    #[inline(always)]
    fn load_version(&self, symbol_id: u16) -> u64 {
        if symbol_id as usize >= self.max_symbols {
            return 0;
        }
        let offset = (symbol_id as usize) * VERSION_SIZE;
        // SAFETY: Bounds were validated above; the mmap base and offsets are u64 aligned.
        unsafe {
            let ptr = self.data.add(offset).cast::<AtomicU64>();
            (*ptr).load(Ordering::Acquire)
        }
    }

    #[inline(always)]
    pub fn try_poll(&mut self) -> Option<u16> {
        for _ in 0..self.max_symbols {
            let sym = self.next_symbol;
            self.next_symbol = (sym + 1) % self.max_symbols;
            let sym_id = sym as u16;
            let version = self.load_version(sym_id);

            if version != self.local_versions[sym] {
                self.local_versions[sym] = version;
                return Some(sym_id);
            }
        }
        None
    }

    /// Lock-free single-slot BBO read for `(symbol_id, exchange_id)` using the seqlock protocol.
    #[inline(always)]
    pub fn read_slot(&mut self, symbol_id: u16, exchange_id: u8) -> Option<ShmBboMessage> {
        let exch = exchange_id as usize;
        if symbol_id as usize >= self.max_symbols || exch >= NUM_EXCHANGES {
            return None;
        }
        let base = NUM_SYMBOLS * VERSION_SIZE;
        let offset = base + (symbol_id as usize * NUM_EXCHANGES + exch) * SLOT_SIZE;
        // SAFETY: Bounds were checked above; backing is page/64B-aligned and slots are 64B-aligned.
        let slot_ptr = unsafe { self.data.add(offset).cast::<ShmBboMessage>() };
        const MAX_SPINS: u32 = 10_000;
        let raw_slot = RawBboSlot(slot_ptr);
        let (msg, retries, exhausted) = read_bbo_slot_seqlock(&raw_slot, MAX_SPINS);
        self.torn_retries = self.torn_retries.saturating_add(retries);
        if exhausted.is_some() {
            self.exhausted_spins = self.exhausted_spins.saturating_add(1);
            return None;
        }
        if msg.timestamp_ns == 0 {
            return Some(msg);
        }
        if msg.msg_type != 1 || msg.exchange_id != exchange_id || msg.symbol_id != symbol_id {
            return None;
        }
        Some(msg)
    }

    #[inline(always)]
    pub fn read_all_exchanges(&mut self, symbol_id: u16) -> [(u8, ShmBboMessage); NUM_EXCHANGES] {
        if symbol_id as usize >= self.max_symbols {
            return [(0, ShmBboMessage::default()); NUM_EXCHANGES];
        }
        let version = self.load_version(symbol_id);
        self.local_versions[symbol_id as usize] = version;

        let mut result = [(0u8, ShmBboMessage::default()); NUM_EXCHANGES];
        for (exch, item) in result.iter_mut().enumerate().take(NUM_EXCHANGES) {
            let base = NUM_SYMBOLS * VERSION_SIZE;
            let offset = base + (symbol_id as usize * NUM_EXCHANGES + exch) * SLOT_SIZE;
            // SAFETY: Bounds were checked above; backing is page/64B-aligned and slots are 64B-aligned.
            let slot_ptr = unsafe { self.data.add(offset).cast::<ShmBboMessage>() };
            const MAX_SPINS: u32 = 10_000;
            let raw_slot = RawBboSlot(slot_ptr);
            let (mut msg, retries, exhausted) = read_bbo_slot_seqlock(&raw_slot, MAX_SPINS);
            self.torn_retries = self.torn_retries.saturating_add(retries);
            if let Some(reason) = exhausted {
                self.exhausted_spins = self.exhausted_spins.saturating_add(1);
                match reason {
                    BboSeqlockExhausted::StuckOdd { seq, spins } => tracing::error!(
                        "Seqlock stuck (writer dead?): symbol={} exch={} seq={} after {} spins",
                        symbol_id,
                        exch,
                        seq,
                        spins
                    ),
                    BboSeqlockExhausted::TornLimit { spins } => tracing::error!(
                        "Seqlock torn read limit: symbol={} exch={} after {} spins",
                        symbol_id,
                        exch,
                        spins
                    ),
                }
            }

            if msg.timestamp_ns != 0
                && (msg.msg_type != 1
                    || msg.exchange_id != exch as u8
                    || msg.symbol_id != symbol_id)
            {
                tracing::error!(
                    "SHM BBO slot identity mismatch: expected sym={} exch={} got msg_type={} sym={} exch={}",
                    symbol_id,
                    exch,
                    msg.msg_type,
                    msg.symbol_id,
                    msg.exchange_id
                );
                msg = ShmBboMessage::default();
            }

            *item = (exch as u8, msg);
        }
        result
    }

    pub fn local_version(&self, symbol_id: u16) -> u64 {
        self.local_versions
            .get(symbol_id as usize)
            .copied()
            .unwrap_or(0)
    }

    pub fn shared_version(&self, symbol_id: u16) -> u64 {
        self.load_version(symbol_id)
    }

    pub fn torn_retries(&self) -> u64 {
        self.torn_retries
    }

    pub fn exhausted_spins(&self) -> u64 {
        self.exhausted_spins
    }
}

#[cfg(test)]
#[path = "bbo_tests.rs"]
mod tests;
