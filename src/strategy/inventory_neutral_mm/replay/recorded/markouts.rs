use super::{MARKOUT_MS, Market, quote_constraints};

impl Market {
    /// Expiry advances on the replay clock, including at EOF. Only a fresh book
    /// published on or after the target can supply a price inside the window.
    pub(super) fn observe_maker_markouts(&mut self, now: u64, fresh_quote: Option<(u64, f64)>) {
        let Some(stats) = self.attribution.as_mut() else {
            return;
        };
        for (index, pending) in stats.pending_marks.iter_mut().enumerate() {
            while let Some(fill) = pending.front() {
                let expired = now > fill.due_ms.saturating_add(MARKOUT_MS);
                let mark = fresh_quote.filter(|(source, _)| !expired && *source >= fill.due_ms);
                if mark.is_none() && !expired {
                    break;
                }
                let fill = pending.pop_front().expect("checked pending fill");
                quote_constraints::mark(&fill, index, mark.map(|(_, mid)| mid), false);
                let Some((_, mid)) = mark else {
                    stats.maker_markouts[index].expired_fills += 1;
                    stats.cancel_timing.expire(index, fill.cancel_source_timing);
                    continue;
                };
                if let Some(cal) = self.calibration.as_mut() {
                    cal.on_mark(index, fill.signed_quantity, fill.price, mid);
                }
                stats.maker_markouts[index].mark(&fill, mid);
                stats.cancel_timing.mark(index, &fill, mid);
                if fill.cancel_pending
                    && let Some(reason) = fill.cancel_reason
                    && let Some(cancels) = self.cancel_attribution.as_mut()
                {
                    cancels.mark_cancel_pending(reason, index, &fill, mid);
                }
                if index == 0 {
                    stats.all_maker_fills.mark(&fill, mid);
                    if fill.changed_side {
                        stats.changed_side_maker_fills.mark(&fill, mid);
                    }
                }
            }
        }
    }
}
