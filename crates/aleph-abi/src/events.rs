//! Private Event Schema for Lock-Free IPC (V2: 128-byte dual cache line)
//!
//! This module defines the C-ABI compatible event structure for private order flow.
//! Events are written by the Go feeder and consumed by Rust strategies via shared memory.

use std::fmt;

/// Private event types from exchange WebSocket streams
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EventType {
    /// Order successfully created on exchange
    OrderCreated = 1,
    /// Order filled (partial or complete)
    OrderFilled = 2,
    /// Order canceled
    OrderCanceled = 3,
    /// Order rejected by exchange
    OrderRejected = 4,
    /// Private websocket disconnected and may have dropped order or fill events.
    PrivateStreamLost = 5,
}

impl EventType {
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            1 => Some(Self::OrderCreated),
            2 => Some(Self::OrderFilled),
            3 => Some(Self::OrderCanceled),
            4 => Some(Self::OrderRejected),
            5 => Some(Self::PrivateStreamLost),
            _ => None,
        }
    }
}

// ─── V1 Event (64 bytes) — kept for backward compatibility ───────────────────

/// V1 C-ABI compatible private event structure (64 bytes, single cache line)
///
/// DEPRECATED: Use ShmPrivateEventV2 for new code.
#[repr(C, align(64))]
#[derive(Clone, Copy)]
pub struct ShmPrivateEvent {
    pub sequence: u64,
    pub exchange_id: u8,
    pub event_type: u8,
    pub symbol_id: u16,
    _pad1: u32,
    pub order_id: u64,
    pub fill_price: f64,
    pub fill_size: f64,
    pub remaining_size: f64,
    pub fee_paid: f64,
    pub is_ask: u8,
    _padding: [u8; 7],
}

/// Parameters for constructing a V1 `OrderFilled` private event.
#[derive(Clone, Copy, Debug, PartialEq, Default)]
pub struct OrderFilledV1Params {
    pub sequence: u64,
    pub exchange_id: u8,
    pub symbol_id: u16,
    pub order_id: u64,
    pub fill_price: f64,
    pub fill_size: f64,
    pub remaining_size: f64,
    pub fee_paid: f64,
    pub is_ask: bool,
}

impl ShmPrivateEvent {
    pub fn order_created(
        sequence: u64,
        exchange_id: u8,
        symbol_id: u16,
        order_id: u64,
        size: f64,
        is_ask: bool,
    ) -> Self {
        Self {
            sequence,
            exchange_id,
            event_type: EventType::OrderCreated as u8,
            symbol_id,
            _pad1: 0,
            order_id,
            fill_price: 0.0,
            fill_size: 0.0,
            remaining_size: size,
            fee_paid: 0.0,
            is_ask: if is_ask { 1 } else { 0 },
            _padding: [0; 7],
        }
    }

    pub fn order_filled(params: OrderFilledV1Params) -> Self {
        Self {
            sequence: params.sequence,
            exchange_id: params.exchange_id,
            event_type: EventType::OrderFilled as u8,
            symbol_id: params.symbol_id,
            _pad1: 0,
            order_id: params.order_id,
            fill_price: params.fill_price,
            fill_size: params.fill_size,
            remaining_size: params.remaining_size,
            fee_paid: params.fee_paid,
            is_ask: if params.is_ask { 1 } else { 0 },
            _padding: [0; 7],
        }
    }

    pub fn order_canceled(sequence: u64, exchange_id: u8, symbol_id: u16, order_id: u64) -> Self {
        Self {
            sequence,
            exchange_id,
            event_type: EventType::OrderCanceled as u8,
            symbol_id,
            _pad1: 0,
            order_id,
            fill_price: 0.0,
            fill_size: 0.0,
            remaining_size: 0.0,
            fee_paid: 0.0,
            is_ask: 0,
            _padding: [0; 7],
        }
    }

    pub fn order_rejected(sequence: u64, exchange_id: u8, symbol_id: u16, order_id: u64) -> Self {
        Self {
            sequence,
            exchange_id,
            event_type: EventType::OrderRejected as u8,
            symbol_id,
            _pad1: 0,
            order_id,
            fill_price: 0.0,
            fill_size: 0.0,
            remaining_size: 0.0,
            fee_paid: 0.0,
            is_ask: 0,
            _padding: [0; 7],
        }
    }

    pub fn event_type(&self) -> Option<EventType> {
        EventType::from_u8(self.event_type)
    }

    /// Reconstruct a V1 event from 8 aligned little-endian atomic words.
    #[inline(always)]
    pub fn from_words(words: [u64; 8]) -> Self {
        let w1 = words[1].to_le();
        Self {
            sequence: words[0],
            exchange_id: (w1 & 0xff) as u8,
            event_type: ((w1 >> 8) & 0xff) as u8,
            symbol_id: ((w1 >> 16) & 0xffff) as u16,
            _pad1: 0,
            order_id: words[2],
            fill_price: f64::from_bits(words[3]),
            fill_size: f64::from_bits(words[4]),
            remaining_size: f64::from_bits(words[5]),
            fee_paid: f64::from_bits(words[6]),
            is_ask: (words[7].to_le() & 0xff) as u8,
            _padding: [0; 7],
        }
    }
}

impl fmt::Debug for ShmPrivateEvent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ShmPrivateEvent")
            .field("sequence", &self.sequence)
            .field("exchange_id", &self.exchange_id)
            .field(
                "event_type",
                &self.event_type().unwrap_or(EventType::OrderCreated),
            )
            .field("symbol_id", &self.symbol_id)
            .field("order_id", &self.order_id)
            .field("fill_price", &self.fill_price)
            .field("fill_size", &self.fill_size)
            .field("remaining_size", &self.remaining_size)
            .field("fee_paid", &self.fee_paid)
            .field("is_ask", &(self.is_ask != 0))
            .finish()
    }
}

impl Default for ShmPrivateEvent {
    fn default() -> Self {
        Self {
            sequence: 0,
            exchange_id: 0,
            event_type: 0,
            symbol_id: 0,
            _pad1: 0,
            order_id: 0,
            fill_price: 0.0,
            fill_size: 0.0,
            remaining_size: 0.0,
            fee_paid: 0.0,
            is_ask: 0,
            _padding: [0; 7],
        }
    }
}

// V1 compile-time assertions
const _: () = {
    assert!(std::mem::size_of::<ShmPrivateEvent>() == 64);
    assert!(std::mem::align_of::<ShmPrivateEvent>() == 64);
};

// ─── V2 Event (128 bytes) — world-class per-order tracking ──────────────────

/// V2 C-ABI compatible private event structure (128 bytes, dual cache line)
#[repr(C, align(64))]
#[derive(Clone, Copy)]
pub struct ShmPrivateEventV2 {
    // ─── Cache Line 1 (64 bytes) ─────────────────────────────────────
    pub sequence: u64,
    pub exchange_id: u8,
    pub event_type: u8,
    pub symbol_id: u16,
    _pad1: u32,
    pub exchange_order_id: u64,
    pub fill_price: f64,
    pub fill_size: f64,
    pub remaining_size: f64,
    pub fee_paid: f64,
    pub is_ask: u8,
    _padding1: [u8; 7],

    // ─── Cache Line 2 (64 bytes) ─────────────────────────────────────
    pub client_order_id: i64,
    pub order_index: i64,
    pub original_size: f64,
    pub order_price: f64,
    pub timestamp_ns: u64,
    pub trade_id: u64,
    /// Provenance of `fee_paid` (see [`FeeSource`]); offset 112.
    pub fee_source: u8,
    _reserved: [u8; 15],
}

/// Where a V2 fill's `fee_paid` came from, as the Go feeder classifies the
/// rate field selected for this account's role.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum FeeSource {
    /// Older writer or no evidence (byte 0).
    Unknown = 0,
    /// Explicit nonzero integer rate in ppm times price and size.
    RateDerived = 1,
    /// The role's rate field was an explicit 0.
    ExplicitZero = 2,
    /// The role's rate field was absent or null; Lighter omits zero or empty
    /// fields, so this is not a known zero.
    Missing = 3,
    /// The role's rate field was not an integer within +-1e6 ppm.
    Invalid = 4,
    /// `is_maker_ask` was not a boolean, so the role was guessed.
    RoleUnknown = 5,
}

impl FeeSource {
    /// Unrecognized bytes (a newer writer) read as unknown.
    pub fn from_u8(value: u8) -> Self {
        match value {
            1 => Self::RateDerived,
            2 => Self::ExplicitZero,
            3 => Self::Missing,
            4 => Self::Invalid,
            5 => Self::RoleUnknown,
            _ => Self::Unknown,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Unknown => "unknown",
            Self::RateDerived => "rate_derived",
            Self::ExplicitZero => "explicit_zero",
            Self::Missing => "missing",
            Self::Invalid => "invalid",
            Self::RoleUnknown => "role_unknown",
        }
    }
}

/// Parameters for constructing a V2 `OrderCreated` private event.
#[derive(Clone, Copy, Debug, PartialEq, Default)]
pub struct OrderCreatedV2Params {
    pub sequence: u64,
    pub exchange_id: u8,
    pub symbol_id: u16,
    pub exchange_order_id: u64,
    pub client_order_id: i64,
    pub order_index: i64,
    pub price: f64,
    pub size: f64,
    pub is_ask: bool,
    pub timestamp_ns: u64,
}

/// Parameters for constructing a V2 `OrderFilled` private event.
#[derive(Clone, Copy, Debug, PartialEq, Default)]
pub struct OrderFilledV2Params {
    pub sequence: u64,
    pub exchange_id: u8,
    pub symbol_id: u16,
    pub exchange_order_id: u64,
    pub client_order_id: i64,
    pub order_index: i64,
    pub fill_price: f64,
    pub fill_size: f64,
    pub remaining_size: f64,
    pub fee_paid: f64,
    pub is_ask: bool,
    pub timestamp_ns: u64,
    pub trade_id: u64,
}

/// Parameters for constructing a V2 `OrderCanceled` private event.
#[derive(Clone, Copy, Debug, PartialEq, Default)]
pub struct OrderCanceledV2Params {
    pub sequence: u64,
    pub exchange_id: u8,
    pub symbol_id: u16,
    pub exchange_order_id: u64,
    pub client_order_id: i64,
    pub order_index: i64,
    pub remaining_size: f64,
    pub timestamp_ns: u64,
}

impl ShmPrivateEventV2 {
    /// Create an OrderCreated event from structured parameters.
    pub fn order_created_with(params: OrderCreatedV2Params) -> Self {
        Self {
            sequence: params.sequence,
            exchange_id: params.exchange_id,
            event_type: EventType::OrderCreated as u8,
            symbol_id: params.symbol_id,
            _pad1: 0,
            exchange_order_id: params.exchange_order_id,
            fill_price: 0.0,
            fill_size: 0.0,
            remaining_size: params.size,
            fee_paid: 0.0,
            is_ask: if params.is_ask { 1 } else { 0 },
            _padding1: [0; 7],
            client_order_id: params.client_order_id,
            order_index: params.order_index,
            original_size: params.size,
            order_price: params.price,
            timestamp_ns: params.timestamp_ns,
            trade_id: 0,
            fee_source: 0,
            _reserved: [0; 15],
        }
    }

    /// Frozen-compat wrapper for `order_created_with`; prefer `order_created_with` in new code.
    #[doc(hidden)]
    #[allow(clippy::too_many_arguments)]
    pub fn order_created(
        sequence: u64,
        exchange_id: u8,
        symbol_id: u16,
        exchange_order_id: u64,
        client_order_id: i64,
        order_index: i64,
        price: f64,
        size: f64,
        is_ask: bool,
        timestamp_ns: u64,
    ) -> Self {
        Self::order_created_with(OrderCreatedV2Params {
            sequence,
            exchange_id,
            symbol_id,
            exchange_order_id,
            client_order_id,
            order_index,
            price,
            size,
            is_ask,
            timestamp_ns,
        })
    }

    /// Create an OrderFilled event from structured parameters.
    pub fn order_filled_with(params: OrderFilledV2Params) -> Self {
        Self {
            sequence: params.sequence,
            exchange_id: params.exchange_id,
            event_type: EventType::OrderFilled as u8,
            symbol_id: params.symbol_id,
            _pad1: 0,
            exchange_order_id: params.exchange_order_id,
            fill_price: params.fill_price,
            fill_size: params.fill_size,
            remaining_size: params.remaining_size,
            fee_paid: params.fee_paid,
            is_ask: if params.is_ask { 1 } else { 0 },
            _padding1: [0; 7],
            client_order_id: params.client_order_id,
            order_index: params.order_index,
            original_size: 0.0,
            order_price: 0.0,
            timestamp_ns: params.timestamp_ns,
            trade_id: params.trade_id,
            fee_source: FeeSource::Unknown as u8,
            _reserved: [0; 15],
        }
    }

    /// Frozen-compat wrapper for `order_filled_with`; prefer `order_filled_with` in new code.
    #[doc(hidden)]
    #[allow(clippy::too_many_arguments)]
    pub fn order_filled(
        sequence: u64,
        exchange_id: u8,
        symbol_id: u16,
        exchange_order_id: u64,
        client_order_id: i64,
        order_index: i64,
        fill_price: f64,
        fill_size: f64,
        remaining_size: f64,
        fee_paid: f64,
        is_ask: bool,
        timestamp_ns: u64,
        trade_id: u64,
    ) -> Self {
        Self::order_filled_with(OrderFilledV2Params {
            sequence,
            exchange_id,
            symbol_id,
            exchange_order_id,
            client_order_id,
            order_index,
            fill_price,
            fill_size,
            remaining_size,
            fee_paid,
            is_ask,
            timestamp_ns,
            trade_id,
        })
    }

    /// Create an OrderCanceled event
    pub fn order_canceled(params: OrderCanceledV2Params) -> Self {
        Self {
            sequence: params.sequence,
            exchange_id: params.exchange_id,
            event_type: EventType::OrderCanceled as u8,
            symbol_id: params.symbol_id,
            _pad1: 0,
            exchange_order_id: params.exchange_order_id,
            fill_price: 0.0,
            fill_size: 0.0,
            remaining_size: params.remaining_size,
            fee_paid: 0.0,
            is_ask: 0,
            _padding1: [0; 7],
            client_order_id: params.client_order_id,
            order_index: params.order_index,
            original_size: 0.0,
            order_price: 0.0,
            timestamp_ns: params.timestamp_ns,
            trade_id: 0,
            fee_source: 0,
            _reserved: [0; 15],
        }
    }

    /// Create an OrderRejected event
    pub fn order_rejected(
        sequence: u64,
        exchange_id: u8,
        symbol_id: u16,
        client_order_id: i64,
        timestamp_ns: u64,
    ) -> Self {
        Self {
            sequence,
            exchange_id,
            event_type: EventType::OrderRejected as u8,
            symbol_id,
            _pad1: 0,
            exchange_order_id: 0,
            fill_price: 0.0,
            fill_size: 0.0,
            remaining_size: 0.0,
            fee_paid: 0.0,
            is_ask: 0,
            _padding1: [0; 7],
            client_order_id,
            order_index: 0,
            original_size: 0.0,
            order_price: 0.0,
            timestamp_ns,
            trade_id: 0,
            fee_source: 0,
            _reserved: [0; 15],
        }
    }

    /// Get the event type as an enum
    pub fn event_type(&self) -> Option<EventType> {
        EventType::from_u8(self.event_type)
    }

    /// Provenance of `fee_paid`; unknown for older writers.
    pub fn fee_source(&self) -> FeeSource {
        FeeSource::from_u8(self.fee_source)
    }

    /// The same event labeled with a fee source, as the feeder writes it.
    pub fn with_fee_source(mut self, source: FeeSource) -> Self {
        self.fee_source = source as u8;
        self
    }

    /// Reconstruct a V2 event from 16 aligned little-endian atomic words.
    #[inline(always)]
    pub fn from_words(words: [u64; 16]) -> Self {
        let w1 = words[1].to_le();
        Self {
            sequence: words[0],
            exchange_id: (w1 & 0xff) as u8,
            event_type: ((w1 >> 8) & 0xff) as u8,
            symbol_id: ((w1 >> 16) & 0xffff) as u16,
            _pad1: 0,
            exchange_order_id: words[2],
            fill_price: f64::from_bits(words[3]),
            fill_size: f64::from_bits(words[4]),
            remaining_size: f64::from_bits(words[5]),
            fee_paid: f64::from_bits(words[6]),
            is_ask: (words[7].to_le() & 0xff) as u8,
            _padding1: [0; 7],
            client_order_id: words[8] as i64,
            order_index: words[9] as i64,
            original_size: f64::from_bits(words[10]),
            order_price: f64::from_bits(words[11]),
            timestamp_ns: words[12],
            trade_id: words[13],
            fee_source: (words[14].to_le() & 0xff) as u8,
            _reserved: [0; 15],
        }
    }
}

impl fmt::Debug for ShmPrivateEventV2 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ShmPrivateEventV2")
            .field("sequence", &self.sequence)
            .field("exchange_id", &self.exchange_id)
            .field(
                "event_type",
                &self.event_type().unwrap_or(EventType::OrderCreated),
            )
            .field("symbol_id", &self.symbol_id)
            .field("exchange_order_id", &self.exchange_order_id)
            .field("client_order_id", &self.client_order_id)
            .field("order_index", &self.order_index)
            .field("fill_price", &self.fill_price)
            .field("fill_size", &self.fill_size)
            .field("remaining_size", &self.remaining_size)
            .field("fee_paid", &self.fee_paid)
            .field("is_ask", &(self.is_ask != 0))
            .field("original_size", &self.original_size)
            .field("order_price", &self.order_price)
            .field("trade_id", &self.trade_id)
            .field("fee_source", &self.fee_source())
            .finish()
    }
}

impl Default for ShmPrivateEventV2 {
    fn default() -> Self {
        Self {
            sequence: 0,
            exchange_id: 0,
            event_type: 0,
            symbol_id: 0,
            _pad1: 0,
            exchange_order_id: 0,
            fill_price: 0.0,
            fill_size: 0.0,
            remaining_size: 0.0,
            fee_paid: 0.0,
            is_ask: 0,
            _padding1: [0; 7],
            client_order_id: 0,
            order_index: 0,
            original_size: 0.0,
            order_price: 0.0,
            timestamp_ns: 0,
            trade_id: 0,
            fee_source: 0,
            _reserved: [0; 15],
        }
    }
}

// V2 compile-time assertions: strict 128-byte, 64-byte aligned, and the
// offsets the Go writer uses (feeder/shm TestEventV2LayoutMatchesRust).
const _: () = {
    use std::mem::offset_of;
    assert!(std::mem::size_of::<ShmPrivateEventV2>() == 128);
    assert!(std::mem::align_of::<ShmPrivateEventV2>() == 64);
    assert!(offset_of!(ShmPrivateEventV2, sequence) == 0);
    assert!(offset_of!(ShmPrivateEventV2, exchange_id) == 8);
    assert!(offset_of!(ShmPrivateEventV2, event_type) == 9);
    assert!(offset_of!(ShmPrivateEventV2, symbol_id) == 10);
    assert!(offset_of!(ShmPrivateEventV2, exchange_order_id) == 16);
    assert!(offset_of!(ShmPrivateEventV2, fill_price) == 24);
    assert!(offset_of!(ShmPrivateEventV2, fill_size) == 32);
    assert!(offset_of!(ShmPrivateEventV2, remaining_size) == 40);
    assert!(offset_of!(ShmPrivateEventV2, fee_paid) == 48);
    assert!(offset_of!(ShmPrivateEventV2, is_ask) == 56);
    assert!(offset_of!(ShmPrivateEventV2, client_order_id) == 64);
    assert!(offset_of!(ShmPrivateEventV2, order_index) == 72);
    assert!(offset_of!(ShmPrivateEventV2, original_size) == 80);
    assert!(offset_of!(ShmPrivateEventV2, order_price) == 88);
    assert!(offset_of!(ShmPrivateEventV2, timestamp_ns) == 96);
    assert!(offset_of!(ShmPrivateEventV2, trade_id) == 104);
    assert!(offset_of!(ShmPrivateEventV2, fee_source) == 112);
    assert!(offset_of!(ShmPrivateEventV2, _reserved) == 113);
};

#[cfg(test)]
#[path = "events_tests.rs"]
mod tests;
