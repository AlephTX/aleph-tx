//! BBO shared-memory matrix C-ABI schema (`ShmBboMessage`).

pub const NUM_SYMBOLS: usize = 2048;
/// 0=pad, 1=HL, 2=Lighter, 3..5=legacy, 6=Binance, 7=Arcus, 8=LighterRH, 9=Entropy, 10=TradeXYZ, 11=Extended.
pub const NUM_EXCHANGES: usize = 12;
pub const SHM_MAGIC_V12: [u8; 16] = *b"ALEPHTX_SHM_V12\0";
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
    const SLOT_SIZE: usize = 64;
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
