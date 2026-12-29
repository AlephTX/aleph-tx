//! Zero-allocation hotpath helpers and canonical book-timestamp vol guards for
//! [`super::QueuePriorityMmEngine`].

use super::{MmAction, RestingQuote, VenueBookUpdate};

/// Resolve the canonical exchange timestamp for realized-volatility sampling:
/// prefer `book.source_ms` when positive and within `received_at_ms + max_book_age_ms`,
/// preventing repeated SHM poll heartbeats with unchanged `source_ms` from shrinking `dt`
/// and inflating `sigma_bps_per_sqrt_s`.
#[inline]
pub(super) fn canonical_book_ts_ms(book: &VenueBookUpdate, max_book_age_ms: u64) -> u64 {
    book.source_ms
        .filter(|&s| s > 0 && s <= book.received_at_ms.saturating_add(max_book_age_ms))
        .unwrap_or(book.received_at_ms)
}

/// Stack-backed exact median for slices up to 8 elements (zero heap allocations).
#[inline]
pub(super) fn median_f64_stack(values: &[f64]) -> f64 {
    let n = values.len();
    if n == 0 {
        return 0.0;
    }
    if n == 1 {
        return values[0];
    }
    if n <= 8 {
        let mut buf = [0.0_f64; 8];
        buf[..n].copy_from_slice(values);
        for i in 1..n {
            let key = buf[i];
            let mut j = i;
            while j > 0 && buf[j - 1].total_cmp(&key).is_gt() {
                buf[j] = buf[j - 1];
                j -= 1;
            }
            buf[j] = key;
        }
        return if n.is_multiple_of(2) {
            0.5 * (buf[n / 2 - 1] + buf[n / 2])
        } else {
            buf[n / 2]
        };
    }
    let mut sorted = values.to_vec();
    sorted.sort_by(|a, b| a.total_cmp(b));
    if n.is_multiple_of(2) {
        0.5 * (sorted[n / 2 - 1] + sorted[n / 2])
    } else {
        sorted[n / 2]
    }
}

#[inline]
pub(super) fn push_cancel_all(
    resting: &[RestingQuote],
    reason: &'static str,
    out: &mut Vec<MmAction>,
) {
    for r in resting {
        out.push(MmAction::Cancel {
            client_id: r.client_id.clone(),
            side: r.side,
            reason,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::strategy::queue_priority_mm::{
        InventoryState, QueuePriorityMmConfig, QueuePriorityMmEngine,
    };

    #[test]
    fn median_f64_stack_matches_sorted_median() {
        assert_eq!(median_f64_stack(&[42.0]), 42.0);
        assert_eq!(median_f64_stack(&[3.0, 1.0, 2.0]), 2.0);
        assert_eq!(median_f64_stack(&[10.0, 2.0, 8.0, 4.0]), 6.0);
        assert_eq!(
            median_f64_stack(&[9.0, 1.0, 5.0, 3.0, 7.0, 2.0, 8.0, 4.0]),
            4.5
        );
    }

    #[test]
    fn duplicate_source_ms_heartbeats_do_not_inflate_realized_vol() {
        let cfg = QueuePriorityMmConfig {
            require_fresh_reference: false,
            ..Default::default()
        };
        let mut eng = QueuePriorityMmEngine::new(cfg).unwrap();
        let inv = InventoryState::default();
        let mut out = Vec::with_capacity(8);

        let b0 = VenueBookUpdate {
            bids: vec![(100.00, 10.0)],
            asks: vec![(100.10, 10.0)],
            received_at_ms: 10_000,
            source_ms: Some(10_000),
        };
        eng.evaluate_into(Some(&b0), &[], &[], inv, 10_000, &mut out);
        assert_eq!(eng.telemetry().sigma_bps_per_sqrt_s, 0.0);

        // 50 fast poll heartbeats with identical source_ms must leave sigma at 0.0.
        for step in 1..=50_u64 {
            let b_hb = VenueBookUpdate {
                bids: vec![(100.00, 10.0)],
                asks: vec![(100.10, 10.0)],
                received_at_ms: 10_000 + step * 5,
                source_ms: Some(10_000),
            };
            eng.evaluate_into(Some(&b_hb), &[], &[], inv, 10_000 + step * 5, &mut out);
        }
        assert_eq!(eng.telemetry().sigma_bps_per_sqrt_s, 0.0);

        // A real move at a new source_ms (+500ms) computes true volatility without 5ms heartbeat amplification.
        let b1 = VenueBookUpdate {
            bids: vec![(100.05, 10.0)],
            asks: vec![(100.15, 10.0)],
            received_at_ms: 10_500,
            source_ms: Some(10_500),
        };
        eng.evaluate_into(Some(&b1), &[], &[], inv, 10_500, &mut out);
        let sigma = eng.telemetry().sigma_bps_per_sqrt_s;
        assert!(sigma > 0.5 && sigma < 4.0, "unexpected sigma={sigma}");
    }
}
