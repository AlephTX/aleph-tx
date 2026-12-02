//! Top-5 order book depth shared-memory C-ABI schema (`PriceLevel`, `ShmDepthSnapshot`).

pub const DEPTH_LEVELS: usize = 5;
pub const DEPTH_MAGIC_V12: [u8; 16] = *b"ALEPHTX_DEP_V12\0";

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct PriceLevel {
    pub price: f64,
    pub size: f64,
}

#[repr(C, align(64))]
#[derive(Clone, Copy, Debug)]
pub struct ShmDepthSnapshot {
    pub seqlock: u32,                     // 0..4
    pub exchange_id: u8,                  // 4..5 (1 implicit padding byte `_padding0` at 5..6)
    pub symbol_id: u16,                   // 6..8
    pub _padding1: u8,                    // 8..9 (7 implicit padding bytes at 9..16 to align u64)
    pub timestamp_ns: u64,                // 16..24
    pub bids: [PriceLevel; DEPTH_LEVELS], // 24..104 (5 * 16 = 80 bytes)
    pub asks: [PriceLevel; DEPTH_LEVELS], // 104..184 (5 * 16 = 80 bytes)
    pub _reserved: [u8; 72],              // 184..256 (72 bytes; total 256 bytes)
}

impl Default for ShmDepthSnapshot {
    fn default() -> Self {
        Self {
            seqlock: 0,
            exchange_id: 0,
            symbol_id: 0,
            _padding1: 0,
            timestamp_ns: 0,
            bids: [PriceLevel::default(); DEPTH_LEVELS],
            asks: [PriceLevel::default(); DEPTH_LEVELS],
            _reserved: [0; 72],
        }
    }
}

const _: () = {
    const SLOT_SIZE: usize = 256;
    assert!(std::mem::size_of::<PriceLevel>() == 16);
    assert!(std::mem::align_of::<PriceLevel>() == 8);
    assert!(std::mem::size_of::<ShmDepthSnapshot>() == SLOT_SIZE);
    assert!(std::mem::align_of::<ShmDepthSnapshot>() == 64);
    assert!(std::mem::offset_of!(ShmDepthSnapshot, seqlock) == 0);
    assert!(std::mem::offset_of!(ShmDepthSnapshot, exchange_id) == 4);
    assert!(std::mem::offset_of!(ShmDepthSnapshot, symbol_id) == 6);
    assert!(std::mem::offset_of!(ShmDepthSnapshot, _padding1) == 8);
    assert!(std::mem::offset_of!(ShmDepthSnapshot, timestamp_ns) == 16);
    assert!(std::mem::offset_of!(ShmDepthSnapshot, bids) == 24);
    assert!(std::mem::offset_of!(ShmDepthSnapshot, asks) == 104);
    assert!(std::mem::offset_of!(ShmDepthSnapshot, _reserved) == 184);
};
