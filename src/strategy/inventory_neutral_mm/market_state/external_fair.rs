use super::{is_stale_bbo_with_skew, live_future_skew_ns, valid_two_sided_book};
use crate::shm_reader::{NUM_EXCHANGES, ShmBboMessage};

/// Primary fair value anchor from external high-liquidity exchanges.
///
/// Takes ALL non-local exchange BBOs (exchange_id != local AND != 0),
/// filters stale data (> staleness_ms), calculates mid for each valid
/// exchange, and returns the median (robust against single-exchange outlier).
/// Returns None if no valid external data is available; otherwise the
/// median and the oldest feed timestamp (ns) among the books it used.
///
/// v6.0.1: Added DEBUG logging to track staleness and fallback behavior.
#[cfg(test)]
pub(in crate::strategy::inventory_neutral_mm) fn external_fair_value_mid(
    exchanges: &[(u8, ShmBboMessage); NUM_EXCHANGES],
    local_exchange_id: u8,
    now_ns: u64,
    staleness_ms: u64,
) -> Option<(f64, u64)> {
    external_fair_value_mid_filtered(exchanges, local_exchange_id, now_ns, staleness_ms, u16::MAX)
        .map(|fair| (fair.mid, fair.oldest_ns))
}

#[derive(Clone, Copy)]
pub(in crate::strategy::inventory_neutral_mm) struct ExternalFair {
    pub mid: f64,
    pub oldest_ns: u64,
    /// Source slots actually contributing to this median.
    pub contributors: u16,
}

pub(in crate::strategy::inventory_neutral_mm) fn external_fair_value_mid_filtered(
    exchanges: &[(u8, ShmBboMessage); NUM_EXCHANGES],
    local_exchange_id: u8,
    now_ns: u64,
    staleness_ms: u64,
    allowed_mask: u16,
) -> Option<ExternalFair> {
    // Exchange count is fixed by the SHM ABI: keep the fair-value hot path
    // on the stack, including median sorting and slot allowlist filtering.
    let mut valid_mids = [0.0_f64; NUM_EXCHANGES];
    let mut count = 0;
    let mut oldest_ns = u64::MAX;
    let mut contributors = 0;
    let skew_ns = live_future_skew_ns();
    for (exchange_id, bbo) in exchanges {
        if *exchange_id == local_exchange_id
            || *exchange_id == 0
            || (*exchange_id as usize) >= NUM_EXCHANGES
            || (allowed_mask & (1u16 << *exchange_id)) == 0
            || !valid_two_sided_book(bbo)
            || is_stale_bbo_with_skew(bbo.timestamp_ns, now_ns, staleness_ms, skew_ns)
        {
            continue;
        }
        // Halve before adding to avoid overflow on otherwise finite prices.
        valid_mids[count] = bbo.bid_price * 0.5 + bbo.ask_price * 0.5;
        oldest_ns = oldest_ns.min(bbo.timestamp_ns);
        contributors |= 1u16 << *exchange_id;
        count += 1;
    }
    if count == 0 {
        return None;
    }
    valid_mids[..count].sort_unstable_by(f64::total_cmp);
    let middle = count / 2;
    let mid = if count % 2 == 1 {
        valid_mids[middle]
    } else {
        valid_mids[middle - 1] * 0.5 + valid_mids[middle] * 0.5
    };
    Some(ExternalFair {
        mid,
        oldest_ns,
        contributors,
    })
}
