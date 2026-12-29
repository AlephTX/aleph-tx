//! Optional 5-level SHM order-book depth reader and L1/L2 clock-skew alignment guard.

use super::ShmSlotData;
use crate::shm_book::{FastBookSnapshot, FastPriceLevels};
use aleph_abi::{DEPTH_LEVELS, PriceLevel, ShmDepthSnapshot};
use aleph_shm::ShmDepthReader;
use std::path::Path;

/// Maximum permitted timestamp skew between L1 BBO SHM and L2 Depth SHM snapshots.
pub const DEFAULT_MAX_L2_L1_SKEW_MS: u64 = 250;
const PX_EPS: f64 = 1e-12;

/// Open the companion depth shared-memory segment if present; returns `None` gracefully otherwise.
pub(crate) fn open_optional_depth_reader(
    bbo_shm_path: &str,
    num_symbols: usize,
) -> Option<ShmDepthReader> {
    if let Some(explicit) = std::env::var_os("ALEPH_DEPTH_SHM_PATH")
        && !explicit.is_empty()
    {
        let p = Path::new(&explicit);
        if p.exists()
            && let Some(s) = p.to_str()
            && let Ok(reader) = ShmDepthReader::open(s, num_symbols)
        {
            return Some(reader);
        }
        return None;
    }

    if let Some(parent) = Path::new(bbo_shm_path)
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
    {
        let sibling = parent.join("aleph-depth");
        if sibling.exists()
            && let Some(s) = sibling.to_str()
            && let Ok(reader) = ShmDepthReader::open(s, num_symbols)
        {
            return Some(reader);
        }
    }

    let default_path = Path::new("/dev/shm/aleph-depth");
    if default_path.exists() {
        return ShmDepthReader::open("/dev/shm/aleph-depth", num_symbols).ok();
    }
    None
}

#[inline]
fn populate_levels(levels: &[PriceLevel; DEPTH_LEVELS], descending: bool) -> FastPriceLevels {
    let mut out = FastPriceLevels::default();
    let mut prev_px: Option<f64> = None;
    for lvl in levels {
        if !lvl.price.is_finite() || !lvl.size.is_finite() || lvl.price <= 0.0 || lvl.size <= 0.0 {
            break;
        }
        if let Some(prev) = prev_px {
            let ordered = if descending {
                lvl.price < prev - PX_EPS
            } else {
                lvl.price > prev + PX_EPS
            };
            if !ordered {
                break;
            }
        }
        let _ = out.push(lvl.price, lvl.size);
        prev_px = Some(lvl.price);
    }
    out
}

/// Validate and align a raw L2 [`ShmDepthSnapshot`] against its companion L1 slot using zero heap allocations.
pub(super) fn align_depth_snapshot(
    depth: &ShmDepthSnapshot,
    l1_slot: &ShmSlotData,
    max_skew_ms: u64,
    last_depth_recv_ms: &mut u64,
) -> Option<FastBookSnapshot> {
    // Both `depth.timestamp_ns` (feeder `WriteDepth`) and `l1_slot.recv_ms`
    // (`shadow/mod.rs` decoding `ShmBboMessage::timestamp_ns`) hold venue event
    // time rather than wall-clock receipt time, so this comparison is same-domain.
    let depth_recv_ms = depth.timestamp_ns / 1_000_000;
    if depth_recv_ms == 0
        || depth_recv_ms < *last_depth_recv_ms
        || depth_recv_ms.abs_diff(l1_slot.recv_ms) > max_skew_ms
    {
        return None;
    }

    let bids = populate_levels(&depth.bids, true);
    let asks = populate_levels(&depth.asks, false);
    let best_bid = bids.as_slice().first()?;
    let best_ask = asks.as_slice().first()?;
    if best_bid.price >= best_ask.price - PX_EPS {
        return None;
    }
    if best_bid.price > l1_slot.ask - PX_EPS || best_ask.price < l1_slot.bid + PX_EPS {
        return None;
    }

    *last_depth_recv_ms = depth_recv_ms;
    Some(FastBookSnapshot {
        source_ms: depth_recv_ms,
        feeder_receipt_ms: l1_slot.feeder_receipt_ms,
        bid_px: best_bid.price,
        bid_sz: best_bid.size,
        ask_px: best_ask.price,
        ask_sz: best_ask.size,
        bids,
        asks,
    })
}

/// Read an exchange/symbol depth slot from [`ShmDepthReader`] and validate L1/L2 alignment.
pub(crate) fn decode_aligned_l2_snapshot(
    reader: &ShmDepthReader,
    symbol_id: u16,
    exchange_id: u8,
    l1_slot: &ShmSlotData,
    max_skew_ms: u64,
    last_depth_recv_ms: &mut u64,
) -> Option<FastBookSnapshot> {
    let depth = reader.read_depth(symbol_id, exchange_id)?;
    align_depth_snapshot(&depth, l1_slot, max_skew_ms, last_depth_recv_ms)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_l1(recv_ms: u64) -> ShmSlotData {
        ShmSlotData {
            bid: 99.99,
            ask: 100.01,
            bid_sz: 5.0,
            ask_sz: 5.0,
            recv_ms,
            feeder_receipt_ms: Some(recv_ms + 7),
        }
    }

    fn sample_depth(ts_ms: u64, bid0: f64, ask0: f64) -> ShmDepthSnapshot {
        let mut d = ShmDepthSnapshot {
            timestamp_ns: ts_ms * 1_000_000,
            ..ShmDepthSnapshot::default()
        };
        for i in 0..DEPTH_LEVELS {
            d.bids[i] = PriceLevel {
                price: bid0 - i as f64 * 0.01,
                size: 10.0 + i as f64,
            };
            d.asks[i] = PriceLevel {
                price: ask0 + i as f64 * 0.01,
                size: 10.0 + i as f64,
            };
        }
        d
    }

    #[test]
    fn align_depth_accepts_five_levels_and_updates_watermark() {
        let l1 = sample_l1(10_000);
        let depth = sample_depth(10_050, 99.99, 100.01);
        let mut watermark = 9_900;
        let snap = align_depth_snapshot(&depth, &l1, DEFAULT_MAX_L2_L1_SKEW_MS, &mut watermark)
            .expect("aligned L2 snapshot");
        assert_eq!(watermark, 10_050);
        assert_eq!(snap.source_ms, 10_050);
        assert_eq!(snap.feeder_receipt_ms, Some(10_007));
        assert_eq!(snap.bids.len(), 5);
        assert_eq!(snap.asks.len(), 5);
        assert!((snap.bid_px - 99.99).abs() < 1e-12);
        assert!((snap.ask_px - 100.01).abs() < 1e-12);

        let mut l1_legacy = sample_l1(10_050);
        l1_legacy.feeder_receipt_ms = None;
        let snap_legacy = align_depth_snapshot(
            &sample_depth(10_060, 99.99, 100.01),
            &l1_legacy,
            DEFAULT_MAX_L2_L1_SKEW_MS,
            &mut watermark,
        )
        .expect("legacy L1 without feeder_receipt_ms preserves None");
        assert_eq!(snap_legacy.feeder_receipt_ms, None);
    }

    #[test]
    fn align_depth_rejects_skewed_stale_and_crossed_snapshots() {
        let l1 = sample_l1(10_000);
        let mut watermark = 10_000;

        // Skew > max_skew_ms (250ms) rejected without moving watermark.
        let skewed = sample_depth(10_400, 99.99, 100.01);
        assert!(align_depth_snapshot(&skewed, &l1, 250, &mut watermark).is_none());
        assert_eq!(watermark, 10_000);

        // Stale / non-monotonic timestamp (< watermark) rejected.
        let stale = sample_depth(9_950, 99.99, 100.01);
        assert!(align_depth_snapshot(&stale, &l1, 250, &mut watermark).is_none());

        // Internally crossed L2 rejected.
        let crossed_internal = sample_depth(10_020, 100.02, 100.01);
        assert!(align_depth_snapshot(&crossed_internal, &l1, 250, &mut watermark).is_none());

        // Crossed against authoritative L1 (L2 bid > L1 ask) rejected.
        let crossed_vs_l1 = sample_depth(10_020, 100.02, 100.05);
        assert!(align_depth_snapshot(&crossed_vs_l1, &l1, 250, &mut watermark).is_none());
        assert_eq!(watermark, 10_000);
    }
}
