//! WP3 basis lot accounting and binary-search protective close limit solver.

use crate::strategy::basis_core::quantize_step_qty;
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;

/// Individual paired basis lot recorded at entry.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BasisLot {
    pub lot_id: String,
    pub direction_arcus_buy: bool,
    pub open_qty: Decimal,
    pub remaining_qty: Decimal,
    pub arcus_entry_px: Decimal,
    pub hedge_entry_px: Decimal,
    pub entry_fee_bps: f64,
    pub opened_at_ms: i64,
}

impl BasisLot {
    /// Entry basis spread (bps) in favor of the opened position (`(hedge - arcus)/arcus` if Arcus buy).
    pub fn entry_basis_bps(&self) -> f64 {
        let a = self.arcus_entry_px.to_f64().unwrap_or(0.0);
        let h = self.hedge_entry_px.to_f64().unwrap_or(0.0);
        if a <= 0.0 || h <= 0.0 {
            return 0.0;
        }
        if self.direction_arcus_buy {
            ((h - a) / a) * 10_000.0
        } else {
            ((a - h) / a) * 10_000.0
        }
    }
}

/// FIFO basis lot ledger.
#[derive(Debug, Clone, Default)]
pub struct LotBook {
    lots: VecDeque<BasisLot>,
}

impl LotBook {
    pub fn push_open(&mut self, lot: BasisLot) {
        if lot.remaining_qty > Decimal::ZERO {
            self.lots.push_back(lot);
        }
    }

    pub fn open_lots(&self) -> &VecDeque<BasisLot> {
        &self.lots
    }

    pub fn total_open_qty(&self) -> Decimal {
        self.lots.iter().map(|l| l.remaining_qty).sum()
    }

    /// Consume `close_qty` FIFO from lots matching `!closing_arcus_buy`.
    pub fn record_close(&mut self, closing_arcus_buy: bool, mut close_qty: Decimal) -> Decimal {
        let mut closed = Decimal::ZERO;
        let target_dir = !closing_arcus_buy;
        for lot in &mut self.lots {
            if close_qty <= Decimal::ZERO {
                break;
            }
            if lot.direction_arcus_buy != target_dir || lot.remaining_qty <= Decimal::ZERO {
                continue;
            }
            let take = close_qty.min(lot.remaining_qty);
            lot.remaining_qty -= take;
            close_qty -= take;
            closed += take;
        }
        self.lots.retain(|l| l.remaining_qty > Decimal::ZERO);
        closed
    }
}

/// Solution from [`binary_search_protective_close_limit`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProtectiveCloseSolution {
    pub executable_qty: Decimal,
    pub protective_limit_px: Decimal,
    pub expected_vwap_px: Decimal,
    pub projected_margin_bps: f64,
}

/// Compute tightest protective limit price (and feasible quantized close quantity) via binary search
/// Input for [`binary_search_protective_close_limit`].
#[derive(Debug, Clone, Copy)]
pub struct ProtectiveCloseSearchInput<'a> {
    pub primary_is_buy_to_close: bool,
    pub target_qty: Decimal,
    pub step_size: Decimal,
    pub tick_size: Decimal,
    pub hedge_leg_px: Decimal,
    pub primary_l2_levels: &'a [(Decimal, Decimal)],
    pub roundtrip_fee_bps: f64,
    pub min_preserved_margin_bps: f64,
}

/// Binary-search the largest executable quantity and exact protective limit price
/// across `primary_l2_levels` (`bids` when closing by selling primary, `asks` when buying primary)
/// preserving at least `min_preserved_margin_bps` relative to `hedge_leg_px` and `roundtrip_fee_bps`.
///
/// For `primary_is_buy_to_close = false` (selling primary, buying hedge at `hedge_leg_px`):
///   net_bps(vwap) = ((vwap - hedge_leg_px) / hedge_leg_px) * 10000 - roundtrip_fee_bps >= min_preserved_margin_bps
/// For `primary_is_buy_to_close = true` (buying primary, selling hedge at `hedge_leg_px`):
///   net_bps(vwap) = ((hedge_leg_px - vwap) / hedge_leg_px) * 10000 - roundtrip_fee_bps >= min_preserved_margin_bps
pub fn binary_search_protective_close_limit(
    inp: ProtectiveCloseSearchInput<'_>,
) -> Option<ProtectiveCloseSolution> {
    let ProtectiveCloseSearchInput {
        primary_is_buy_to_close,
        target_qty,
        step_size,
        tick_size,
        hedge_leg_px,
        primary_l2_levels,
        roundtrip_fee_bps,
        min_preserved_margin_bps,
    } = inp;
    if target_qty <= Decimal::ZERO || hedge_leg_px <= Decimal::ZERO || primary_l2_levels.is_empty()
    {
        return None;
    }
    let hedge_f64 = hedge_leg_px.to_f64()?;
    let required_bps = roundtrip_fee_bps + min_preserved_margin_bps;
    let bound_ratio = required_bps / 10_000.0;

    // Theoretical protective price floor/cap preserving the required net margin.
    let raw_protective = if primary_is_buy_to_close {
        hedge_f64 * (1.0 - bound_ratio)
    } else {
        hedge_f64 * (1.0 + bound_ratio)
    };
    if !raw_protective.is_finite() || raw_protective <= 0.0 {
        return None;
    }
    let tick = tick_size.max(Decimal::new(1, 8));
    let mut protective_limit_px = Decimal::from_f64_retain(raw_protective)?;
    // Round conservatively to tick boundary so protective limit never violates margin.
    let ticks = (protective_limit_px / tick).to_f64()?;
    let rounded_ticks = if primary_is_buy_to_close {
        ticks.floor()
    } else {
        ticks.ceil()
    };
    protective_limit_px = Decimal::from_f64_retain(rounded_ticks)? * tick;

    // Binary search largest executable quantity on `primary_l2_levels` within `protective_limit_px`
    // whose VWAP still satisfies `projected_margin_bps >= min_preserved_margin_bps`.
    let total_book_qty: Decimal = primary_l2_levels
        .iter()
        .filter(|(px, sz)| {
            *sz > Decimal::ZERO
                && if primary_is_buy_to_close {
                    *px <= protective_limit_px
                } else {
                    *px >= protective_limit_px
                }
        })
        .map(|(_, sz)| *sz)
        .sum();
    let max_qty = quantize_step_qty(target_qty.min(total_book_qty), step_size).ok()?;
    if max_qty <= Decimal::ZERO {
        return None;
    }

    let step = if step_size > Decimal::ZERO {
        step_size
    } else {
        Decimal::new(1, 4)
    };
    let max_steps = (max_qty / step).floor().to_u64().unwrap_or(0);
    if max_steps == 0 {
        return None;
    }

    let eval_qty = |qty: Decimal| -> Option<(Decimal, f64)> {
        let mut rem = qty;
        let mut notional = Decimal::ZERO;
        for &(px, sz) in primary_l2_levels {
            if sz <= Decimal::ZERO {
                continue;
            }
            if primary_is_buy_to_close && px > protective_limit_px {
                break;
            }
            if !primary_is_buy_to_close && px < protective_limit_px {
                break;
            }
            let take = rem.min(sz);
            notional += take * px;
            rem -= take;
            if rem <= Decimal::ZERO {
                break;
            }
        }
        if rem > Decimal::ZERO || qty <= Decimal::ZERO {
            return None;
        }
        let vwap = notional / qty;
        let vwap_f64 = vwap.to_f64()?;
        let margin_bps = if primary_is_buy_to_close {
            ((hedge_f64 - vwap_f64) / hedge_f64) * 10_000.0 - roundtrip_fee_bps
        } else {
            ((vwap_f64 - hedge_f64) / hedge_f64) * 10_000.0 - roundtrip_fee_bps
        };
        Some((vwap, margin_bps))
    };

    let mut lo: u64 = 1;
    let mut hi: u64 = max_steps;
    let mut best: Option<ProtectiveCloseSolution> = None;
    while lo <= hi {
        let mid = lo + (hi - lo) / 2;
        let q = Decimal::from(mid) * step;
        if let Some((vwap, margin_bps)) = eval_qty(q)
            && margin_bps >= min_preserved_margin_bps - 1e-9
        {
            best = Some(ProtectiveCloseSolution {
                executable_qty: q,
                protective_limit_px,
                expected_vwap_px: vwap,
                projected_margin_bps: margin_bps,
            });
            lo = mid + 1;
            continue;
        }
        if mid == 0 {
            break;
        }
        hi = mid - 1;
    }
    best
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(s: &str) -> Decimal {
        s.parse().unwrap()
    }

    #[test]
    fn lot_book_tracks_fifo_closes_and_binary_search_preserves_margin() {
        let mut book = LotBook::default();
        book.push_open(BasisLot {
            lot_id: "lot-1".into(),
            direction_arcus_buy: true,
            open_qty: d("1.0"),
            remaining_qty: d("1.0"),
            arcus_entry_px: d("99.95"),
            hedge_entry_px: d("100.05"),
            entry_fee_bps: 3.15,
            opened_at_ms: 1_000,
        });
        assert!(book.open_lots()[0].entry_basis_bps() > 9.9);
        assert_eq!(book.record_close(false, d("0.4")), d("0.4"));
        assert_eq!(book.total_open_qty(), d("0.6"));

        // Close short Arcus / buy primary against asks; hedge selling at 100.10, roundtrip fee 3.15 bp,
        // require >= 1.5 bp net margin -> protective buy limit around 100.053.
        let asks = vec![
            (d("100.03"), d("0.3")),
            (d("100.05"), d("0.5")),
            (d("100.09"), d("1.0")),
        ];
        let sol = binary_search_protective_close_limit(ProtectiveCloseSearchInput {
            primary_is_buy_to_close: true,
            target_qty: d("1.0"),
            step_size: d("0.1"),
            tick_size: d("0.01"),
            hedge_leg_px: d("100.10"),
            primary_l2_levels: &asks,
            roundtrip_fee_bps: 3.15,
            min_preserved_margin_bps: 1.5,
        })
        .expect("should clear profitable L2 levels");
        assert_eq!(sol.executable_qty, d("0.8"));
        assert!(sol.projected_margin_bps >= 1.5 - 1e-6);
        assert!(sol.protective_limit_px <= d("100.06"));
    }
}
