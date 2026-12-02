// src/shm_reader.rs - Lock-free Shared Matrix for HFT
#![allow(unexpected_cfgs)]
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

#[allow(unused_imports)]
mod sync_atomic {
    #[cfg(loom)]
    pub use loom::hint::spin_loop;
    #[cfg(loom)]
    pub use loom::sync::atomic::{AtomicU32, AtomicU64, Ordering, fence};

    #[cfg(not(loom))]
    pub use std::hint::spin_loop;
    #[cfg(not(loom))]
    pub use std::sync::atomic::{AtomicU32, AtomicU64, Ordering, fence};
}

/// 64-byte cache-line-aligned storage unit for Miri-clean / mmap-free SHM tests.
#[repr(C, align(64))]
#[derive(Clone, Copy, Debug)]
pub struct Align64(pub [u8; 64]);

impl Default for Align64 {
    fn default() -> Self {
        Self([0u8; 64])
    }
}

const _: () = {
    assert!(std::mem::size_of::<Align64>() == 64);
    assert!(std::mem::align_of::<Align64>() == 64);
};

pub(crate) enum ShmBacking {
    #[allow(dead_code)]
    Mmap(memmap2::Mmap),
    Boxed {
        ptr: *mut Align64,
        len: usize,
    },
    Borrowed,
}

// SAFETY: `Mmap` is Send+Sync and `Boxed` exclusively owns its heap allocation until `Drop`.
unsafe impl Send for ShmBacking {}
// SAFETY: Shared readers only perform atomic/immutable reads through the backing pointer.
unsafe impl Sync for ShmBacking {}

impl Drop for ShmBacking {
    fn drop(&mut self) {
        if let Self::Boxed { ptr, len } = *self {
            // SAFETY: `ptr` and `len` were created by `Box::into_raw` in `from_boxed`.
            unsafe {
                drop(Box::from_raw(std::ptr::slice_from_raw_parts_mut(ptr, len)));
            }
        }
    }
}

impl ShmBacking {
    pub(crate) fn from_boxed(buf: Box<[Align64]>) -> (Self, *const u8) {
        let len = buf.len();
        let ptr = Box::into_raw(buf).cast::<Align64>();
        (Self::Boxed { ptr, len }, ptr.cast::<u8>().cast_const())
    }
}

pub(crate) fn read_aligned_magic(buf: &[Align64], offset: usize) -> [u8; 16] {
    let mut magic = [0u8; 16];
    for (i, dst) in magic.iter_mut().enumerate() {
        let pos = offset + i;
        *dst = buf[pos / 64].0[pos % 64];
    }
    magic
}

pub const NUM_SYMBOLS: usize = 2048;
pub const NUM_EXCHANGES: usize = 12; // 0=pad, 1=HL, 2=Lighter, 3..5=legacy, 6=Binance, 7=Arcus, 8=LighterRH, 9=Entropy, 10=TradeXYZ, 11=Extended
pub const SHM_MAGIC_V12: [u8; 16] = *b"ALEPHTX_SHM_V12\0";
const SLOT_SIZE: usize = 64;
const VERSION_SIZE: usize = 8;
/// Byte offset of the ABI v2 `feeder_receipt_ns` (`u64` nanoseconds) inside [`ShmBboMessage::_reserved`].
pub const FEEDER_RECEIPT_NS_OFFSET: usize = 48;

#[repr(C, align(64))]
#[derive(Clone, Copy, Debug, Default)]
pub struct ShmBboMessage {
    pub seqlock: u32,
    pub msg_type: u8,
    pub exchange_id: u8,
    pub symbol_id: u16,
    pub timestamp_ns: u64,
    pub bid_price: f64,
    pub bid_size: f64,
    pub ask_price: f64,
    pub ask_size: f64,
    /// Bytes `0..8` (struct offset 48..56) hold ABI v2 `feeder_receipt_ns` (`u64` wall-clock ns;
    /// `0` denotes legacy V12 / unknown receipt clock). Slot `[0][0]` reserves bytes `48..64` for
    /// [`SHM_MAGIC_V12`].
    pub _reserved: [u8; 16],
}

impl ShmBboMessage {
    /// Returns the raw feeder local receipt timestamp in nanoseconds (`0` if absent / V12).
    #[inline(always)]
    pub fn feeder_receipt_ns(&self) -> u64 {
        let mut bytes = [0u8; 8];
        bytes.copy_from_slice(&self._reserved[..8]);
        u64::from_ne_bytes(bytes)
    }

    /// Sets the feeder local receipt timestamp in nanoseconds (`0` clears to unknown).
    #[inline(always)]
    pub fn set_feeder_receipt_ns(&mut self, receipt_ns: u64) {
        self._reserved[..8].copy_from_slice(&receipt_ns.to_ne_bytes());
    }

    /// Returns the feeder local receipt timestamp in whole milliseconds if present and positive.
    #[inline(always)]
    pub fn feeder_receipt_ms(&self) -> Option<u64> {
        let ms = self.feeder_receipt_ns() / 1_000_000;
        (ms > 0).then_some(ms)
    }
}

const _: () = {
    assert!(std::mem::size_of::<ShmBboMessage>() == SLOT_SIZE);
    assert!(std::mem::align_of::<ShmBboMessage>() == 64);
    assert!(std::mem::offset_of!(ShmBboMessage, seqlock) == 0);
    assert!(std::mem::offset_of!(ShmBboMessage, msg_type) == 4);
    assert!(std::mem::offset_of!(ShmBboMessage, exchange_id) == 5);
    assert!(std::mem::offset_of!(ShmBboMessage, symbol_id) == 6);
    assert!(std::mem::offset_of!(ShmBboMessage, timestamp_ns) == 8);
    assert!(std::mem::offset_of!(ShmBboMessage, bid_price) == 16);
    assert!(std::mem::offset_of!(ShmBboMessage, bid_size) == 24);
    assert!(std::mem::offset_of!(ShmBboMessage, ask_price) == 32);
    assert!(std::mem::offset_of!(ShmBboMessage, ask_size) == 40);
    assert!(std::mem::offset_of!(ShmBboMessage, _reserved) == FEEDER_RECEIPT_NS_OFFSET);
    assert!(FEEDER_RECEIPT_NS_OFFSET.is_multiple_of(8));
    assert!(FEEDER_RECEIPT_NS_OFFSET + std::mem::size_of::<u64>() <= SLOT_SIZE);
};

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

fn validate_bbo_bounds(byte_len: usize, num_symbols: usize) -> anyhow::Result<()> {
    anyhow::ensure!(
        (1..=NUM_SYMBOLS).contains(&num_symbols),
        "invalid symbol count"
    );
    let expected_size = NUM_SYMBOLS * VERSION_SIZE + num_symbols * NUM_EXCHANGES * SLOT_SIZE;
    anyhow::ensure!(byte_len >= expected_size, "BBO shared memory is truncated");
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

    pub fn open(path: &str, num_symbols: usize) -> anyhow::Result<Self> {
        let file = std::fs::File::open(path)?;
        // SAFETY: The producer owns the file and must not truncate a live mapping.
        let mmap = unsafe { memmap2::Mmap::map(&file)? };
        validate_bbo_bounds(mmap.len(), num_symbols)?;
        let magic_offset = NUM_SYMBOLS * VERSION_SIZE + 48;
        let magic = &mmap[magic_offset..magic_offset + 16];
        anyhow::ensure!(
            magic == SHM_MAGIC_V12,
            "BBO shared memory ABI magic mismatch"
        );

        let data = mmap.as_ptr();
        Ok(Self::from_parts(ShmBacking::Mmap(mmap), data, num_symbols))
    }

    /// Construct a `ShmReader` backed by a caller-owned 64-byte-aligned slice.
    ///
    /// # Safety
    /// The caller must guarantee that `buf` outlives the returned `ShmReader` and is not
    /// mutated non-atomically while this reader is alive.
    pub unsafe fn from_aligned_slice(buf: &[Align64], num_symbols: usize) -> anyhow::Result<Self> {
        validate_bbo_bounds(std::mem::size_of_val(buf), num_symbols)?;
        let magic_offset = NUM_SYMBOLS * VERSION_SIZE + 48;
        let magic = read_aligned_magic(buf, magic_offset);
        anyhow::ensure!(
            magic == SHM_MAGIC_V12,
            "BBO shared memory ABI magic mismatch"
        );
        Ok(Self::from_parts(
            ShmBacking::Borrowed,
            buf.as_ptr().cast::<u8>(),
            num_symbols,
        ))
    }

    /// Construct a `ShmReader` owning a boxed 64-byte-aligned buffer.
    pub fn from_boxed_aligned(buf: Box<[Align64]>, num_symbols: usize) -> anyhow::Result<Self> {
        validate_bbo_bounds(std::mem::size_of_val(&*buf), num_symbols)?;
        let magic_offset = NUM_SYMBOLS * VERSION_SIZE + 48;
        let magic = read_aligned_magic(&buf, magic_offset);
        anyhow::ensure!(
            magic == SHM_MAGIC_V12,
            "BBO shared memory ABI magic mismatch"
        );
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
mod tests {
    use std::sync::atomic::{AtomicBool, fence};
    use std::sync::{Arc, Barrier};

    use super::*;

    fn reader(versions: &[u64]) -> ShmReader {
        let mut map = memmap2::MmapMut::map_anon(
            NUM_SYMBOLS * VERSION_SIZE + versions.len() * NUM_EXCHANGES * SLOT_SIZE,
        )
        .unwrap();
        for (i, value) in versions.iter().enumerate() {
            map[i * 8..i * 8 + 8].copy_from_slice(&value.to_ne_bytes());
        }
        let mmap = map.make_read_only().unwrap();
        let data = mmap.as_ptr();
        ShmReader {
            data,
            _backing: ShmBacking::Mmap(mmap),
            local_versions: [0; NUM_SYMBOLS],
            max_symbols: versions.len(),
            next_symbol: 0,
            torn_retries: 0,
            exhausted_spins: 0,
        }
    }

    #[test]
    fn polling_is_fair_when_first_symbol_is_continuously_updated() {
        let mut reader = reader(&[1, 1]);
        assert_eq!(reader.try_poll(), Some(0));
        reader.local_versions[0] = 0; // symbol zero has another pending update
        assert_eq!(reader.try_poll(), Some(1));
        assert_eq!(reader.try_poll(), Some(0));
        assert_eq!(reader.try_poll(), None);
    }

    #[test]
    fn invalid_symbols_never_read_outside_mapping() {
        let mut reader = reader(&[1]);
        assert_eq!(reader.shared_version(u16::MAX), 0);
        assert_eq!(reader.local_version(u16::MAX), 0);
        assert_eq!(reader.read_all_exchanges(u16::MAX)[0].1.timestamp_ns, 0);
        assert_eq!(reader.shared_version(1), 0);
    }

    #[test]
    fn opening_truncated_matrix_fails() {
        let path = std::env::temp_dir().join(format!("aleph-bbo-{}", uuid::Uuid::new_v4()));
        std::fs::write(&path, [0u8; 64]).unwrap();
        assert!(ShmReader::open(path.to_str().unwrap(), 1).is_err());
        assert!(ShmReader::open(path.to_str().unwrap(), NUM_SYMBOLS + 1).is_err());
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn rejects_mismatched_magic_and_misaddressed_slot() {
        let path = std::env::temp_dir().join(format!("aleph-bbo-magic-{}", uuid::Uuid::new_v4()));
        let mut buf = vec![0u8; NUM_SYMBOLS * VERSION_SIZE + 2 * NUM_EXCHANGES * SLOT_SIZE];
        // Zeroed/unstamped SHM files are rejected.
        std::fs::write(&path, &buf).unwrap();
        assert!(ShmReader::open(path.to_str().unwrap(), 2).is_err());

        let magic_offset = NUM_SYMBOLS * VERSION_SIZE + 48;
        buf[magic_offset..magic_offset + 16].copy_from_slice(b"ALEPHTX_SHM_V07\0");
        std::fs::write(&path, &buf).unwrap();
        assert!(ShmReader::open(path.to_str().unwrap(), 2).is_err());

        buf[magic_offset..magic_offset + 16].copy_from_slice(&SHM_MAGIC_V12);
        let slot_offset = NUM_SYMBOLS * VERSION_SIZE + (NUM_EXCHANGES + 2) * SLOT_SIZE;
        buf[slot_offset..slot_offset + 4].copy_from_slice(&2u32.to_le_bytes());
        buf[slot_offset + 4] = 1;
        buf[slot_offset + 5] = 6; // wrong exchange_id in slot 2
        buf[slot_offset + 6..slot_offset + 8].copy_from_slice(&1u16.to_le_bytes());
        buf[slot_offset + 8..slot_offset + 16].copy_from_slice(&999u64.to_le_bytes());
        std::fs::write(&path, &buf).unwrap();

        let mut r = ShmReader::open(path.to_str().unwrap(), 2).unwrap();
        assert_eq!(r.read_all_exchanges(1)[2].1.timestamp_ns, 0);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn concurrent_atomic_seqlock_writer_never_yields_torn_bbo() {
        const ITERATIONS: u64 = 20_000;
        const SYM: u16 = 1;
        const EXCH: usize = 2;

        let path = std::env::temp_dir().join(format!("aleph-bbo-stress-{}", uuid::Uuid::new_v4()));
        let total_len = NUM_SYMBOLS * VERSION_SIZE + 2 * NUM_EXCHANGES * SLOT_SIZE;
        let mut init_buf = vec![0u8; total_len];
        let magic_offset = NUM_SYMBOLS * VERSION_SIZE + 48;
        init_buf[magic_offset..magic_offset + 16].copy_from_slice(&SHM_MAGIC_V12);
        std::fs::write(&path, &init_buf).unwrap();

        let mut reader = ShmReader::open(path.to_str().unwrap(), 2).unwrap();
        let barrier = Arc::new(Barrier::new(2));
        let done = Arc::new(AtomicBool::new(false));

        let writer_path = path.clone();
        let writer_barrier = Arc::clone(&barrier);
        let writer_done = Arc::clone(&done);
        let writer = std::thread::spawn(move || {
            let file = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(&writer_path)
                .unwrap();
            // SAFETY: Pre-sized backing file is mapped exclusively by this writer thread.
            let mut mmap = unsafe { memmap2::MmapMut::map_mut(&file).unwrap() };
            let base_ptr = mmap.as_mut_ptr();
            let slot_offset =
                NUM_SYMBOLS * VERSION_SIZE + (SYM as usize * NUM_EXCHANGES + EXCH) * SLOT_SIZE;

            writer_barrier.wait();
            for step in 1..=ITERATIONS {
                let bid_price = 1000.0 + (step % 500) as f64;
                let bid_size = bid_price * 2.0;
                let ask_price = bid_price + 1.0;
                let ask_size = bid_price * 3.0;
                let ts_ns = step * 10;
                let header = 1u32 | ((EXCH as u32) << 8) | ((SYM as u32) << 16);

                // SAFETY: `base_ptr` is page-aligned and offsets match Go's `ShmBboMessage` ABI.
                unsafe {
                    let slot_ptr = base_ptr.add(slot_offset).cast::<ShmBboMessage>();
                    let seq_ptr = slot_ptr.cast::<AtomicU32>();
                    let prev = (*seq_ptr).fetch_add(1, Ordering::AcqRel);
                    fence(Ordering::Release);

                    (*slot_ptr.byte_add(4).cast::<AtomicU32>())
                        .store(header.to_le(), Ordering::Release);
                    (*slot_ptr.byte_add(8).cast::<AtomicU64>()).store(ts_ns, Ordering::Release);
                    (*slot_ptr.byte_add(16).cast::<AtomicU64>())
                        .store(bid_price.to_bits(), Ordering::Release);
                    (*slot_ptr.byte_add(24).cast::<AtomicU64>())
                        .store(bid_size.to_bits(), Ordering::Release);
                    (*slot_ptr.byte_add(32).cast::<AtomicU64>())
                        .store(ask_price.to_bits(), Ordering::Release);
                    (*slot_ptr.byte_add(40).cast::<AtomicU64>())
                        .store(ask_size.to_bits(), Ordering::Release);
                    (*slot_ptr
                        .byte_add(FEEDER_RECEIPT_NS_OFFSET)
                        .cast::<AtomicU64>())
                    .store(ts_ns.saturating_add(5_000_000), Ordering::Release);

                    (*seq_ptr).store(prev.wrapping_add(2), Ordering::Release);
                    let ver_ptr = base_ptr
                        .add(SYM as usize * VERSION_SIZE)
                        .cast::<AtomicU64>();
                    (*ver_ptr).fetch_add(1, Ordering::Release);
                }
            }
            writer_done.store(true, Ordering::Release);
            drop(mmap);
        });

        barrier.wait();
        let validate = |msg: &ShmBboMessage| {
            if msg.timestamp_ns == 0 {
                return;
            }
            assert_eq!(msg.msg_type, 1);
            assert_eq!(msg.exchange_id, EXCH as u8);
            assert_eq!(msg.symbol_id, SYM);
            assert_eq!(msg.ask_price, msg.bid_price + 1.0);
            assert_eq!(msg.bid_size, msg.bid_price * 2.0);
            assert_eq!(msg.ask_size, msg.bid_price * 3.0);
            let step = msg.timestamp_ns / 10;
            let expected_bid = 1000.0 + (step % 500) as f64;
            assert_eq!(msg.bid_price, expected_bid);
            assert_eq!(
                msg.feeder_receipt_ns(),
                msg.timestamp_ns.saturating_add(5_000_000)
            );
        };

        while !done.load(Ordering::Acquire) {
            let slots = reader.read_all_exchanges(SYM);
            validate(&slots[EXCH].1);
        }
        writer.join().unwrap();

        // A writer preempted mid-update can legitimately exhaust the reader's spin
        // budget while racing; only a quiescent read must never exhaust it.
        let spins_before_quiescent = reader.exhausted_spins();
        let final_slots = reader.read_all_exchanges(SYM);
        let final_msg = &final_slots[EXCH].1;
        validate(final_msg);
        assert_eq!(final_msg.timestamp_ns, ITERATIONS * 10);
        assert_eq!(reader.exhausted_spins(), spins_before_quiescent);
        let _ = reader.torn_retries();

        std::fs::remove_file(path).unwrap();
    }

    fn build_aligned_bbo_buf(num_symbols: usize) -> Box<[Align64]> {
        let total_bytes = NUM_SYMBOLS * VERSION_SIZE + num_symbols * NUM_EXCHANGES * SLOT_SIZE;
        let num_chunks = total_bytes.div_ceil(SLOT_SIZE);
        let mut buf = vec![Align64::default(); num_chunks].into_boxed_slice();
        let magic_offset = NUM_SYMBOLS * VERSION_SIZE + FEEDER_RECEIPT_NS_OFFSET;
        buf[magic_offset / 64].0[magic_offset % 64..magic_offset % 64 + 16]
            .copy_from_slice(&SHM_MAGIC_V12);
        buf
    }

    fn write_aligned_bbo_slot(buf: &mut [Align64], sym: u16, exch: usize, msg: &ShmBboMessage) {
        let slot_offset =
            NUM_SYMBOLS * VERSION_SIZE + (sym as usize * NUM_EXCHANGES + exch) * SLOT_SIZE;
        let chunk = slot_offset / 64;
        // SAFETY: `ShmBboMessage` is 64-byte aligned, 64 bytes wide, and `chunk` is in bounds.
        let raw = unsafe { std::mem::transmute::<ShmBboMessage, [u8; 64]>(*msg) };
        buf[chunk].0.copy_from_slice(&raw);
    }

    #[test]
    fn miri_aligned_slice_poll_and_bbo_offsets() {
        let mut buf = build_aligned_bbo_buf(2);
        buf[0].0[8..16].copy_from_slice(&3u64.to_ne_bytes());

        let mut msg = ShmBboMessage {
            seqlock: 4,
            msg_type: 1,
            exchange_id: 2,
            symbol_id: 1,
            timestamp_ns: 1_700_000_000_000,
            bid_price: 50_000.5,
            bid_size: 1.25,
            ask_price: 50_001.0,
            ask_size: 2.5,
            _reserved: [0; 16],
        };
        msg.set_feeder_receipt_ns(1_700_000_500_000);
        write_aligned_bbo_slot(&mut buf, 1, 2, &msg);

        // SAFETY: `buf` outlives `reader` and is not mutated while `reader` exists.
        let mut reader = unsafe { ShmReader::from_aligned_slice(&buf, 2).unwrap() };
        assert_eq!(reader.try_poll(), Some(1));
        assert_eq!(reader.try_poll(), None);
        let slots = reader.read_all_exchanges(1);
        let got = slots[2].1;
        assert_eq!(got.seqlock, 4);
        assert_eq!(got.msg_type, 1);
        assert_eq!(got.exchange_id, 2);
        assert_eq!(got.symbol_id, 1);
        assert_eq!(got.timestamp_ns, 1_700_000_000_000);
        assert_eq!(got.bid_price, 50_000.5);
        assert_eq!(got.bid_size, 1.25);
        assert_eq!(got.ask_price, 50_001.0);
        assert_eq!(got.ask_size, 2.5);
        assert_eq!(got.feeder_receipt_ns(), 1_700_000_500_000);
    }

    #[test]
    fn miri_boxed_aligned_rejects_bad_magic_and_out_of_bounds() {
        let mut bad = build_aligned_bbo_buf(1);
        let magic_offset = NUM_SYMBOLS * VERSION_SIZE + FEEDER_RECEIPT_NS_OFFSET;
        bad[magic_offset / 64].0[magic_offset % 64..magic_offset % 64 + 16].fill(0);
        assert!(ShmReader::from_boxed_aligned(bad, 1).is_err());

        let short = vec![Align64::default(); 4].into_boxed_slice();
        assert!(ShmReader::from_boxed_aligned(short, 1).is_err());

        let mut reader = ShmReader::from_boxed_aligned(build_aligned_bbo_buf(1), 1).unwrap();
        assert_eq!(reader.shared_version(1), 0);
        assert_eq!(reader.read_all_exchanges(1)[0].1.timestamp_ns, 0);
    }

    #[cfg(loom)]
    mod loom_tests {
        use super::*;

        struct AtomicBboSlot {
            seqlock: sync_atomic::AtomicU32,
            header: sync_atomic::AtomicU32,
            words: [sync_atomic::AtomicU64; 6],
        }

        impl AtomicBboSlot {
            fn new() -> Self {
                Self {
                    seqlock: sync_atomic::AtomicU32::new(0),
                    header: sync_atomic::AtomicU32::new(0),
                    words: std::array::from_fn(|_| sync_atomic::AtomicU64::new(0)),
                }
            }

            fn write_flip(&self, step: u64, sym: u16, exch: u8) {
                let bid = 1000.0 + step as f64;
                let ts_ns = step * 10;
                let header = 1u32 | ((exch as u32) << 8) | ((sym as u32) << 16);
                let vals = [
                    ts_ns,
                    bid.to_bits(),
                    (bid * 2.0).to_bits(),
                    (bid + 1.0).to_bits(),
                    (bid * 3.0).to_bits(),
                    ts_ns + 5_000_000,
                ];
                let prev = self.seqlock.fetch_add(1, sync_atomic::Ordering::AcqRel);
                sync_atomic::fence(sync_atomic::Ordering::Release);
                self.header
                    .store(header.to_le(), sync_atomic::Ordering::Relaxed);
                for (w, v) in self.words.iter().zip(vals) {
                    w.store(v, sync_atomic::Ordering::Relaxed);
                }
                self.seqlock
                    .store(prev.wrapping_add(2), sync_atomic::Ordering::Release);
            }
        }

        impl BboSlotWords for AtomicBboSlot {
            fn load_seq(&self) -> u32 {
                self.seqlock.load(sync_atomic::Ordering::Acquire)
            }
            fn load_payload(&self) -> (u32, [u64; 6]) {
                let w = self.header.load(sync_atomic::Ordering::Relaxed).to_le();
                let words =
                    std::array::from_fn(|i| self.words[i].load(sync_atomic::Ordering::Relaxed));
                (w, words)
            }
        }

        #[test]
        fn loom_single_slot_bbo_seqlock() {
            const SYM: u16 = 1;
            const EXCH: u8 = 2;
            let mut builder = loom::model::Builder::new();
            builder.preemption_bound = Some(2);
            builder.check(|| {
                let slot = loom::sync::Arc::new(AtomicBboSlot::new());
                let w = loom::sync::Arc::clone(&slot);
                let writer = loom::thread::spawn(move || {
                    w.write_flip(1, SYM, EXCH);
                    w.write_flip(2, SYM, EXCH);
                });
                let validate = |m: &ShmBboMessage| {
                    if m.timestamp_ns == 0 {
                        return;
                    }
                    let step = m.timestamp_ns / 10;
                    assert!(step == 1 || step == 2, "unexpected step {step}");
                    let bid = 1000.0 + step as f64;
                    assert_eq!((m.msg_type, m.exchange_id, m.symbol_id), (1, EXCH, SYM));
                    assert_eq!(
                        (m.bid_price, m.bid_size, m.ask_price, m.ask_size),
                        (bid, bid * 2.0, bid + 1.0, bid * 3.0)
                    );
                    assert_eq!(m.feeder_receipt_ns(), m.timestamp_ns + 5_000_000);
                };
                let (msg, _, _) = read_bbo_slot_seqlock(&*slot, 4);
                validate(&msg);
                writer.join().unwrap();
                let (final_msg, _, exhausted) = read_bbo_slot_seqlock(&*slot, 4);
                assert!(exhausted.is_none());
                validate(&final_msg);
                assert_eq!(final_msg.timestamp_ns, 20);
            });
        }
    }
}
