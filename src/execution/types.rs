//! Strongly-typed execution domain identifiers, multi-clock timestamps, latency trace,
//! and per-venue client order ID codecs (§3.2).

use anyhow::{Result, ensure};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::fmt;

/// Strongly typed venue identifier (`#[repr(transparent)]`, aligned with SHM exchange IDs).
#[repr(transparent)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct VenueId(pub u8);

impl VenueId {
    pub const HYPERLIQUID: Self = Self(1);
    pub const LIGHTER_CORE: Self = Self(2);
    pub const BINANCE: Self = Self(6);
    pub const ARCUS: Self = Self(7);
    pub const LIGHTER_ROBINHOOD: Self = Self(8);
    pub const ENTROPY: Self = Self(9);
    pub const TRADE_XYZ: Self = Self(10);
    pub const EXTENDED: Self = Self(11);
    pub const BULK: Self = Self(12);
}

/// Strongly typed internal canonical instrument/symbol identifier (`#[repr(transparent)]`).
#[repr(transparent)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct InstrumentId(pub u32);

/// Strongly typed venue-specific market identifier (`#[repr(transparent)]`).
/// Kept strictly distinct from [`InstrumentId`] and [`VenueId`].
#[repr(transparent)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct VenueMarketId(pub u32);

/// Exchange-reported source timestamp in Unix nanoseconds (`#[repr(transparent)]`).
#[repr(transparent)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct SourceNs(pub u64);

/// Local feed/socket receipt timestamp in Unix nanoseconds (`#[repr(transparent)]`).
#[repr(transparent)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ReceiptNs(pub u64);

/// Local monotonic clock timestamp in nanoseconds (`#[repr(transparent)]`).
#[repr(transparent)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct MonotonicNs(pub u64);

/// Durable journal write timestamp in Unix nanoseconds (`#[repr(transparent)]`).
#[repr(transparent)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct JournalNs(pub u64);

/// Named stage indices inside [`LatencyTrace`].
#[repr(usize)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LatencyStage {
    Source = 0,
    FeedReceipt = 1,
    StrategyDecision = 2,
    RiskAdmitted = 3,
    Signed = 4,
    WireSent = 5,
    VenueAck = 6,
}

/// Fixed-size zero-allocation stack trace across 7 execution pipeline stages.
#[repr(transparent)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(transparent)]
pub struct LatencyTrace(pub [u64; 7]);

impl LatencyTrace {
    pub const STAGE_COUNT: usize = 7;

    #[inline]
    pub const fn new() -> Self {
        Self([0; 7])
    }

    #[inline]
    pub fn record(&mut self, stage: LatencyStage, ts_ns: u64) {
        self.0[stage as usize] = ts_ns;
    }

    #[inline]
    pub const fn get(&self, stage: LatencyStage) -> u64 {
        self.0[stage as usize]
    }

    #[inline]
    pub fn set_source(&mut self, ns: SourceNs) {
        self.record(LatencyStage::Source, ns.0);
    }

    #[inline]
    pub fn set_feed_receipt(&mut self, ns: ReceiptNs) {
        self.record(LatencyStage::FeedReceipt, ns.0);
    }

    #[inline]
    pub fn set_strategy_decision(&mut self, ns: MonotonicNs) {
        self.record(LatencyStage::StrategyDecision, ns.0);
    }

    #[inline]
    pub fn set_risk_admitted(&mut self, ns: MonotonicNs) {
        self.record(LatencyStage::RiskAdmitted, ns.0);
    }

    #[inline]
    pub fn set_signed(&mut self, ns: MonotonicNs) {
        self.record(LatencyStage::Signed, ns.0);
    }

    #[inline]
    pub fn set_wire_sent(&mut self, ns: MonotonicNs) {
        self.record(LatencyStage::WireSent, ns.0);
    }

    #[inline]
    pub fn set_venue_ack(&mut self, ns: MonotonicNs) {
        self.record(LatencyStage::VenueAck, ns.0);
    }

    /// Elapsed nanoseconds between `from` and `to` if both are populated and `to >= from`.
    #[inline]
    pub fn stage_delta_ns(&self, from: LatencyStage, to: LatencyStage) -> Option<u64> {
        let a = self.get(from);
        let b = self.get(to);
        if a == 0 || b == 0 || b < a {
            None
        } else {
            Some(b - a)
        }
    }

    /// Total local execution pipeline latency from `StrategyDecision` to `VenueAck`.
    #[inline]
    pub fn local_decision_to_ack_ns(&self) -> Option<u64> {
        self.stage_delta_ns(LatencyStage::StrategyDecision, LatencyStage::VenueAck)
    }

    #[inline]
    pub const fn as_array(&self) -> &[u64; 7] {
        &self.0
    }
}

/// Fixed 19-byte ASCII Arcus `clientId`: `a-{epoch:04x}-{seq:012x}`.
///
/// Always satisfies Arcus `1..=36` ASCII `[A-Za-z0-9_-]` rules and guarantees
/// zero cross-restart collisions when backed by a persisted monotonic `session_epoch: u16`.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ArcusClientOrderId([u8; Self::LEN]);

impl ArcusClientOrderId {
    pub const LEN: usize = 19;
    pub const MAX_VENUE_ASCII_LEN: usize = 36;
    pub const MAX_SEQ: u64 = (1_u64 << 48) - 1;

    /// Format a fixed 19-byte `a-{epoch:04x}-{seq:012x}` identifier without heap allocation.
    pub fn format(epoch: u16, seq: u64) -> Result<Self> {
        ensure!(
            seq <= Self::MAX_SEQ,
            "ArcusClientOrderId seq {seq} exceeds 48-bit limit"
        );
        let mut buf = [0_u8; Self::LEN];
        buf[0] = b'a';
        buf[1] = b'-';
        write_lower_hex_u16(&mut buf[2..6], epoch);
        buf[6] = b'-';
        write_lower_hex_u48(&mut buf[7..19], seq);
        Ok(Self(buf))
    }

    /// Parse and strictly validate a 19-byte `a-{epoch:04x}-{seq:012x}` string.
    pub fn parse(raw: &str) -> Result<Self> {
        Self::validate_venue_ascii(raw)?;
        let bytes = raw.as_bytes();
        ensure!(
            bytes.len() == Self::LEN,
            "ArcusClientOrderId must be exactly {} bytes, got {}",
            Self::LEN,
            bytes.len()
        );
        ensure!(
            bytes[0] == b'a' && bytes[1] == b'-' && bytes[6] == b'-',
            "ArcusClientOrderId must start with 'a-{{epoch}}-{{seq}}'"
        );
        ensure!(
            bytes[2..6].iter().all(|b| is_lower_hex(*b))
                && bytes[7..19].iter().all(|b| is_lower_hex(*b)),
            "ArcusClientOrderId epoch and seq must be lowercase hex"
        );
        let mut buf = [0_u8; Self::LEN];
        buf.copy_from_slice(bytes);
        Ok(Self(buf))
    }

    /// Validate Arcus venue-level `clientId` constraints (`1..=36` ASCII `[A-Za-z0-9_-]`).
    pub fn validate_venue_ascii(raw: &str) -> Result<()> {
        ensure!(
            (1..=Self::MAX_VENUE_ASCII_LEN).contains(&raw.len())
                && raw
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'),
            "Arcus clientId must be 1..=36 ASCII alphanumeric, '-', or '_' characters"
        );
        Ok(())
    }

    pub fn epoch(&self) -> u16 {
        let s = self.as_str();
        u16::from_str_radix(&s[2..6], 16).expect("validated 4-hex epoch")
    }

    pub fn seq(&self) -> u64 {
        let s = self.as_str();
        u64::from_str_radix(&s[7..19], 16).expect("validated 12-hex seq")
    }

    #[inline]
    pub fn as_str(&self) -> &str {
        // SAFETY: constructors only populate valid ASCII bytes.
        std::str::from_utf8(&self.0).expect("valid ASCII ArcusClientOrderId")
    }
}

impl fmt::Debug for ArcusClientOrderId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("ArcusClientOrderId")
            .field(&self.as_str())
            .finish()
    }
}

impl fmt::Display for ArcusClientOrderId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl Serialize for ArcusClientOrderId {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for ArcusClientOrderId {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        let s = String::deserialize(deserializer)?;
        Self::parse(&s).map_err(serde::de::Error::custom)
    }
}

/// Fixed 34-byte Hyperliquid 128-bit hex `cloid`: `0x{epoch:016x}{seq:016x}`.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct HyperliquidCloid([u8; Self::LEN]);

impl HyperliquidCloid {
    pub const LEN: usize = 34;

    /// Format `0x{epoch:016x}{seq:016x}` without heap allocation.
    pub fn format(epoch: u64, seq: u64) -> Self {
        let mut buf = [0_u8; Self::LEN];
        buf[0] = b'0';
        buf[1] = b'x';
        write_lower_hex_u64(&mut buf[2..18], epoch);
        write_lower_hex_u64(&mut buf[18..34], seq);
        Self(buf)
    }

    /// Parse and validate a 34-byte `0x{epoch:016x}{seq:016x}` Hyperliquid cloid.
    pub fn parse(raw: &str) -> Result<Self> {
        let bytes = raw.as_bytes();
        ensure!(
            bytes.len() == Self::LEN && bytes[0] == b'0' && bytes[1] == b'x',
            "HyperliquidCloid must be 34 bytes starting with '0x'"
        );
        ensure!(
            bytes[2..34].iter().all(|b| is_lower_hex(*b)),
            "HyperliquidCloid payload must be 32 lowercase hex digits"
        );
        let mut buf = [0_u8; Self::LEN];
        buf.copy_from_slice(bytes);
        Ok(Self(buf))
    }

    pub fn epoch(&self) -> u64 {
        u64::from_str_radix(&self.as_str()[2..18], 16).expect("validated 16-hex epoch")
    }

    pub fn seq(&self) -> u64 {
        u64::from_str_radix(&self.as_str()[18..34], 16).expect("validated 16-hex seq")
    }

    pub fn to_u128(&self) -> u128 {
        (u128::from(self.epoch()) << 64) | u128::from(self.seq())
    }

    #[inline]
    pub fn as_str(&self) -> &str {
        std::str::from_utf8(&self.0).expect("valid ASCII HyperliquidCloid")
    }
}

impl fmt::Debug for HyperliquidCloid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("HyperliquidCloid")
            .field(&self.as_str())
            .finish()
    }
}

impl fmt::Display for HyperliquidCloid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl Serialize for HyperliquidCloid {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for HyperliquidCloid {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        let s = String::deserialize(deserializer)?;
        Self::parse(&s).map_err(serde::de::Error::custom)
    }
}

/// Validated Lighter Core & Robinhood `client_order_index` in `1..=(1<<48)-1` (`0` is null).
///
/// NOTE: Lighter Core & Lighter Robinhood explicitly retain their existing startup-ms
/// `1..=(1<<48)-1` monotonic atomic counter in `src/exchanges/lighter/trading.rs#L1535`
/// (`client_order_counter`), rather than adopting `ArcusClientOrderId` or `HyperliquidCloid`.
#[repr(transparent)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct LighterClientOrderIndex(u64);

impl LighterClientOrderIndex {
    pub const MIN: u64 = 1;
    pub const MAX: u64 = (1_u64 << 48) - 1;

    pub fn new(value: u64) -> Result<Self> {
        ensure!(
            (Self::MIN..=Self::MAX).contains(&value),
            "Lighter client_order_index {value} must be in 1..=(1<<48)-1"
        );
        Ok(Self(value))
    }

    #[inline]
    pub const fn get(self) -> u64 {
        self.0
    }
}

#[inline]
const fn is_lower_hex(b: u8) -> bool {
    matches!(b, b'0'..=b'9' | b'a'..=b'f')
}

const HEX_LOWER: &[u8; 16] = b"0123456789abcdef";

#[inline]
fn write_lower_hex_u16(dst: &mut [u8], val: u16) {
    dst[0] = HEX_LOWER[((val >> 12) & 0xf) as usize];
    dst[1] = HEX_LOWER[((val >> 8) & 0xf) as usize];
    dst[2] = HEX_LOWER[((val >> 4) & 0xf) as usize];
    dst[3] = HEX_LOWER[(val & 0xf) as usize];
}

#[inline]
fn write_lower_hex_u48(dst: &mut [u8], val: u64) {
    for (i, slot) in dst.iter_mut().enumerate() {
        let shift = (11 - i) * 4;
        *slot = HEX_LOWER[((val >> shift) & 0xf) as usize];
    }
}

#[inline]
fn write_lower_hex_u64(dst: &mut [u8], val: u64) {
    for (i, slot) in dst.iter_mut().enumerate() {
        let shift = (15 - i) * 4;
        *slot = HEX_LOWER[((val >> shift) & 0xf) as usize];
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::mem::{align_of, size_of};

    #[test]
    fn transparent_newtypes_preserve_primitive_layout() {
        assert_eq!(size_of::<VenueId>(), size_of::<u8>());
        assert_eq!(align_of::<VenueId>(), align_of::<u8>());
        assert_eq!(size_of::<InstrumentId>(), size_of::<u32>());
        assert_eq!(size_of::<VenueMarketId>(), size_of::<u32>());
        assert_eq!(size_of::<SourceNs>(), size_of::<u64>());
        assert_eq!(size_of::<ReceiptNs>(), size_of::<u64>());
        assert_eq!(size_of::<MonotonicNs>(), size_of::<u64>());
        assert_eq!(size_of::<JournalNs>(), size_of::<u64>());
        assert_eq!(size_of::<LatencyTrace>(), size_of::<[u64; 7]>());
    }

    #[test]
    fn latency_trace_records_stages_without_allocation() {
        let mut trace = LatencyTrace::new();
        trace.set_source(SourceNs(100));
        trace.set_feed_receipt(ReceiptNs(250));
        trace.set_strategy_decision(MonotonicNs(1_000));
        trace.set_risk_admitted(MonotonicNs(1_200));
        trace.set_signed(MonotonicNs(1_800));
        trace.set_wire_sent(MonotonicNs(2_000));
        trace.set_venue_ack(MonotonicNs(5_500));

        assert_eq!(trace.get(LatencyStage::Source), 100);
        assert_eq!(trace.get(LatencyStage::FeedReceipt), 250);
        assert_eq!(trace.local_decision_to_ack_ns(), Some(4_500));
        assert_eq!(
            trace.stage_delta_ns(LatencyStage::Signed, LatencyStage::WireSent),
            Some(200)
        );
        assert_eq!(
            trace.stage_delta_ns(LatencyStage::VenueAck, LatencyStage::Signed),
            None
        );
    }

    #[test]
    fn arcus_client_order_id_formats_and_validates_19_bytes() {
        let id = ArcusClientOrderId::format(0x002a, 0x0000_0000_12ef).unwrap();
        assert_eq!(id.as_str(), "a-002a-0000000012ef");
        assert_eq!(id.as_str().len(), 19);
        assert!(id.as_str().len() <= 36);
        assert_eq!(id.epoch(), 0x002a);
        assert_eq!(id.seq(), 0x12ef);

        let parsed = ArcusClientOrderId::parse(id.as_str()).unwrap();
        assert_eq!(parsed, id);

        assert!(ArcusClientOrderId::format(1, ArcusClientOrderId::MAX_SEQ + 1).is_err());
        assert!(ArcusClientOrderId::parse("a-002A-0000000012ef").is_err());
        assert!(ArcusClientOrderId::parse("b-002a-0000000012ef").is_err());
        assert!(ArcusClientOrderId::parse("short").is_err());
        assert!(ArcusClientOrderId::validate_venue_ascii("").is_err());
        assert!(ArcusClientOrderId::validate_venue_ascii(&"x".repeat(37)).is_err());
        assert!(ArcusClientOrderId::validate_venue_ascii("bad space").is_err());
    }

    #[test]
    fn hyperliquid_cloid_and_lighter_index_validate_exact_bounds() {
        let cloid = HyperliquidCloid::format(7, 42);
        assert_eq!(cloid.as_str(), "0x0000000000000007000000000000002a");
        assert_eq!(cloid.as_str().len(), 34);
        assert_eq!(cloid.epoch(), 7);
        assert_eq!(cloid.seq(), 42);
        assert_eq!(HyperliquidCloid::parse(cloid.as_str()).unwrap(), cloid);
        assert!(HyperliquidCloid::parse("0x1234").is_err());

        assert!(LighterClientOrderIndex::new(0).is_err());
        assert!(LighterClientOrderIndex::new(1).is_ok());
        assert!(LighterClientOrderIndex::new((1_u64 << 48) - 1).is_ok());
        assert!(LighterClientOrderIndex::new(1_u64 << 48).is_err());
    }
}
