//! Compatibility wrapper for BBO shared-memory reader from [`aleph_shm`].

pub use aleph_shm::{
    Align64, FEEDER_RECEIPT_NS_OFFSET, NUM_EXCHANGES, NUM_SYMBOLS, SHM_MAGIC_V12, ShmBboMessage,
};

pub const EXCH_HYPERLIQUID: u8 = 1;
pub const EXCH_LIGHTER: u8 = 2;
pub const EXCH_EDGEX: u8 = 3;
pub const EXCH_01: u8 = 4;
pub const EXCH_BACKPACK: u8 = 5;
pub const EXCH_BINANCE: u8 = 6;
pub const EXCH_ARCUS: u8 = 7;
pub const EXCH_LIGHTER_ROBINHOOD: u8 = 8;
pub const EXCH_ENTROPY: u8 = 9;
pub const EXCH_TRADEXYZ: u8 = 10;
pub const EXCH_EXTENDED: u8 = 11;

#[repr(transparent)]
pub struct ShmReader(aleph_shm::ShmReader);

const _: fn() = || {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<ShmReader>();
};

impl ShmReader {
    #[inline(always)]
    pub fn open(path: &str, num_symbols: usize) -> anyhow::Result<Self> {
        Ok(Self(aleph_shm::ShmReader::open(path, num_symbols)?))
    }

    /// Construct a `ShmReader` backed by a caller-owned 64-byte-aligned slice.
    ///
    /// # Safety
    /// The caller must guarantee that `buf` outlives the returned `ShmReader` and is not
    /// mutated non-atomically while this reader is alive.
    #[inline(always)]
    pub unsafe fn from_aligned_slice(
        buf: &mut [Align64],
        num_symbols: usize,
    ) -> anyhow::Result<Self> {
        // SAFETY: Forwarded directly to `aleph_shm::ShmReader::from_aligned_slice`.
        Ok(Self(unsafe {
            aleph_shm::ShmReader::from_aligned_slice(buf, num_symbols)?
        }))
    }

    #[inline(always)]
    pub fn from_boxed_aligned(buf: Box<[Align64]>, num_symbols: usize) -> anyhow::Result<Self> {
        Ok(Self(aleph_shm::ShmReader::from_boxed_aligned(
            buf,
            num_symbols,
        )?))
    }

    #[inline(always)]
    pub fn try_poll(&mut self) -> Option<u16> {
        self.0.try_poll()
    }

    #[inline(always)]
    pub fn read_slot(&self, symbol_id: u16, exchange_id: u8) -> Option<ShmBboMessage> {
        self.0.read_slot(symbol_id, exchange_id)
    }

    #[inline(always)]
    pub fn read_all_exchanges(&mut self, symbol_id: u16) -> [(u8, ShmBboMessage); NUM_EXCHANGES] {
        self.0.read_all_exchanges(symbol_id)
    }

    #[inline(always)]
    pub fn local_version(&self, symbol_id: u16) -> u64 {
        self.0.local_version(symbol_id)
    }

    #[inline(always)]
    pub fn shared_version(&self, symbol_id: u16) -> u64 {
        self.0.shared_version(symbol_id)
    }

    #[inline(always)]
    pub fn torn_retries(&self) -> u64 {
        self.0.torn_retries()
    }

    #[inline(always)]
    pub fn exhausted_spins(&self) -> u64 {
        self.0.exhausted_spins()
    }
}
