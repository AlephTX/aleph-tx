//! Negative evidence is usable even when a stream gap prevents *positive* WS proof.
//! Merge partial observations, but never overwrite a known contradiction.
use super::{
    ArcusPassiveWsLedger, ArcusSide, ArcusWsFill, ArcusWsOrder, MAX_FILLS_PER_ORDER, VenueOrderReq,
    VenueOrderResult, VenueOrderStatus,
};
use crate::exchanges::arcus::Order;
use rust_decimal::Decimal;
use std::collections::{BTreeMap, HashMap};
use std::time::Instant;

pub(super) enum FillCheck {
    Complete {
        vwap: Option<Decimal>,
        trade_count: usize,
        max_fill_seq: Option<u64>,
    },
    Incomplete {
        trade_count: usize,
        max_fill_seq: Option<u64>,
    },
    Contradiction(&'static str),
}

struct TradeSlice {
    seq: Option<u64>,
    size: Decimal,
    price: Decimal,
    created_at: u64,
    remaining: Option<Decimal>,
}

#[derive(Default)]
pub(super) struct TrackedOrderFills {
    pub(super) tainted: bool,
    // Fills can precede their order update and omit the client ID. Retain
    // enough information to check the wire when we first bind its venue ID.
    first_seen: Option<Instant>,
    latest_venue_time: Option<u64>,
    worst_price: Option<Decimal>,
    non_ioc_execution: bool,
    inconsistent_close: bool,
    market_id: Option<u16>,
    side: Option<ArcusSide>,
    client_id: Option<String>,
    original_size: Option<Decimal>,
    by_trade_id: HashMap<String, TradeSlice>,
    // A reported remainder identifies a half-open slice of the original size.
    // Check both neighbours so delivery order and snapshot replays do not matter.
    slices: BTreeMap<Decimal, Decimal>,
    total_qty: Decimal,
    total_notional: Decimal,
    max_seq: Option<u64>,
    ambiguous_sequence: bool,
}

fn compatible<T: PartialEq>(a: Option<T>, b: Option<T>) -> bool {
    a.zip(b).is_none_or(|(x, y)| x == y)
}

impl TrackedOrderFills {
    /// A necessary local consistency check, not a claim of feed coverage.
    pub(super) fn sequenced_after(&self, submitted_at: Instant) -> bool {
        !self.ambiguous_sequence
            && self.first_seen.is_some_and(|at| at > submitted_at)
            && self.max_seq.is_some_and(|seq| seq > 0)
    }

    fn fits_quantity(&self, original: Decimal, filled: Option<Decimal>) -> bool {
        self.total_qty <= original
            && self
                .slices
                .last_key_value()
                .is_none_or(|(_, before)| *before <= original)
            && filled.is_none_or(|qty| {
                self.total_qty <= qty
                    && qty <= original
                    && self
                        .slices
                        .first_key_value()
                        .is_none_or(|(after, _)| *after >= original - qty)
            })
    }

    fn record_slice(&mut self, after: Decimal, size: Decimal) -> bool {
        let Some(before) = after.checked_add(size) else {
            return false;
        };
        if after < Decimal::ZERO
            || before <= after
            || before.checked_sub(after) != Some(size)
            || self
                .slices
                .range(..after)
                .next_back()
                .is_some_and(|(_, end)| *end > after)
            || self
                .slices
                .range(after..)
                .next()
                .is_some_and(|(start, _)| *start < before)
        {
            return false;
        }
        self.slices.insert(after, before);
        true
    }

    fn matches(
        &self,
        market: u16,
        side: ArcusSide,
        cid: Option<&str>,
        size: Option<Decimal>,
    ) -> bool {
        !self.tainted
            && compatible(self.market_id, Some(market))
            && compatible(self.side, Some(side))
            && compatible(self.client_id.as_deref(), cid)
            && compatible(self.original_size, size)
    }

    // Called under the shared account lock. Commit a delta only after checking all
    // arithmetic. Replays can enrich optional fields, never the cumulative size.
    pub(super) fn ingest(&mut self, fill: &ArcusWsFill, observed_at: Instant) -> bool {
        let tid = fill.trade_id.trim();
        let side = fill.side.into();
        if tid.is_empty()
            || fill.price <= Decimal::ZERO
            || fill.size <= Decimal::ZERO
            || !self.matches(
                fill.market_id,
                side,
                fill.client_id.as_deref(),
                fill.original_size,
            )
        {
            return false;
        }
        let size = self.original_size.or(fill.original_size);
        // Keep sequence ambiguity diagnostic-only. A replay cannot repair
        // an initially missing sequence or change the sequence of a trade.
        self.ambiguous_sequence |= fill.sequence_number.is_none_or(|seq| seq == 0);
        if let Some(prev) = self.by_trade_id.get(tid) {
            self.ambiguous_sequence |= prev.seq != fill.sequence_number;
            if prev.size != fill.size
                || prev.price != fill.price
                || prev.created_at != fill.created_at
                || !compatible(prev.remaining, fill.remaining_size)
                || size.is_some_and(|v| v < self.total_qty)
            {
                return false;
            }
            if prev.remaining.is_none()
                && let Some(after) = fill.remaining_size
            {
                if !self.record_slice(after, fill.size) {
                    return false;
                }
                self.by_trade_id
                    .get_mut(tid)
                    .expect("existing trade")
                    .remaining = Some(after);
            }
        } else {
            let Some(qty) = self.total_qty.checked_add(fill.size) else {
                return false;
            };
            let Some(notional) = fill
                .size
                .checked_mul(fill.price)
                .and_then(|n| self.total_notional.checked_add(n))
            else {
                return false;
            };
            if self.by_trade_id.len() >= MAX_FILLS_PER_ORDER
                || size.is_some_and(|v| v < qty)
                || qty <= self.total_qty
                || notional <= self.total_notional
            {
                return false;
            }
            if let Some(after) = fill.remaining_size
                && !self.record_slice(after, fill.size)
            {
                return false;
            }
            self.by_trade_id.insert(
                tid.to_owned(),
                TradeSlice {
                    seq: fill.sequence_number,
                    size: fill.size,
                    price: fill.price,
                    created_at: fill.created_at,
                    remaining: fill.remaining_size,
                },
            );
            self.total_qty = qty;
            self.total_notional = notional;
            self.max_seq = self.max_seq.max(fill.sequence_number);
        }
        if size.is_some_and(|v| !self.fits_quantity(v, None)) {
            return false;
        }
        let time = fill.created_at;
        self.latest_venue_time = Some(self.latest_venue_time.map_or(time, |prev| prev.max(time)));
        self.first_seen = Some(
            self.first_seen
                .map_or(observed_at, |at| at.min(observed_at)),
        );
        self.non_ioc_execution |=
            !fill.role.eq_ignore_ascii_case("taker") || fill.liquidation.is_some();
        if let Some(effect) = fill.position_effect.as_deref() {
            // Canonical Arcus AsyncAPI `positionEffect` positive whitelist (8 values):
            // reject opposite-side, empty, and unknown qualifiers even when reduce_only is false.
            let side_valid = match side {
                ArcusSide::Buy => {
                    effect.eq_ignore_ascii_case("OPEN_LONG")
                        || effect.eq_ignore_ascii_case("ADD_LONG")
                        || effect.eq_ignore_ascii_case("CLOSE_SHORT")
                        || effect.eq_ignore_ascii_case("FLIP_SHORT_TO_LONG")
                }
                ArcusSide::Sell => {
                    effect.eq_ignore_ascii_case("OPEN_SHORT")
                        || effect.eq_ignore_ascii_case("ADD_SHORT")
                        || effect.eq_ignore_ascii_case("CLOSE_LONG")
                        || effect.eq_ignore_ascii_case("FLIP_LONG_TO_SHORT")
                }
            };
            if !side_valid {
                return false;
            }
            // Only pure closing effects satisfy a reduce_only submission.
            self.inconsistent_close |= !effect.eq_ignore_ascii_case(match side {
                ArcusSide::Buy => "CLOSE_SHORT",
                ArcusSide::Sell => "CLOSE_LONG",
            });
        }
        let prior = self.worst_price.unwrap_or(fill.price);
        self.worst_price = Some(match side {
            ArcusSide::Buy => prior.max(fill.price),
            ArcusSide::Sell => prior.min(fill.price),
        });
        self.market_id = Some(fill.market_id);
        self.side = Some(side);
        self.original_size = size;
        if self.client_id.is_none() {
            self.client_id.clone_from(&fill.client_id);
        }
        true
    }

    pub(super) fn fits_execution(
        &self,
        req: &VenueOrderReq,
        limit: Decimal,
        submitted_at: Instant,
    ) -> bool {
        // An average inside the limit cannot offset another trade beyond it.
        !self.tainted
            && self.first_seen.is_some_and(|at| at >= submitted_at)
            && self.fits_quantity(req.qty, None)
            && (req.tif != super::OrderTimeInForce::Ioc
                || (!self.non_ioc_execution
                    && (!req.reduce_only || !self.inconsistent_close)
                    && self
                        .worst_price
                        .is_some_and(|p| if req.is_buy { p <= limit } else { p >= limit })))
    }

    pub(super) fn agrees_with_submission(&self, s: &super::Submission) -> bool {
        let side = if s.wire.is_buy {
            ArcusSide::Buy
        } else {
            ArcusSide::Sell
        };
        self.fits_execution(&s.wire, s.wire.limit_price, s.at)
            && compatible(self.side, Some(side))
            && compatible(self.original_size, Some(s.wire.qty))
            && self.fits_quantity(s.wire.qty, s.terminal.map(|(_, filled)| filled))
    }

    pub(super) fn agrees_with(
        &self,
        ord: &ArcusWsOrder,
        terminal: Option<(VenueOrderStatus, Decimal)>,
    ) -> bool {
        self.matches(
            ord.market_id,
            ord.side.into(),
            ord.client_id.as_deref(),
            Some(ord.original_size),
        ) && self.fits_quantity(ord.original_size, terminal.map(|(_, filled)| filled))
            && self.latest_venue_time.is_some_and(|last| {
                // Both `fill.createdAt` and `order.updatedAt` use the matching-engine clock
                // (`fill.createdAt <= order.updatedAt`); `order.createdAt` is written later
                // by Arcus's persistence layer and must not gate engine fill timestamps.
                terminal.is_none() || ord.updated_at.is_none_or(|at| last <= at)
            })
    }

    pub(super) fn check(&self, market_id: u16, side: ArcusSide, expected: Decimal) -> FillCheck {
        if !self.matches(market_id, side, None, None) {
            return FillCheck::Contradiction("arcus_passive_ws_fills_tainted");
        }
        if self.total_qty > expected {
            return FillCheck::Contradiction("arcus_passive_ws_overfill_contradiction");
        }
        let trade_count = self.by_trade_id.len();
        let max_fill_seq = self.max_seq;
        if self.total_qty < expected {
            return FillCheck::Incomplete {
                trade_count,
                max_fill_seq,
            };
        }
        let vwap = if expected.is_zero() {
            None
        } else if let Some(price) = self.total_notional.checked_div(expected) {
            Some(price)
        } else {
            return FillCheck::Contradiction("arcus_passive_ws_vwap_div_error");
        };
        FillCheck::Complete {
            vwap,
            trade_count,
            max_fill_seq,
        }
    }
}

impl ArcusPassiveWsLedger {
    pub(super) fn allows_submission(&self, market: u16, wire: &VenueOrderReq) -> bool {
        let cid = &wire.client_order_id;
        // A registered CID represents a transmission, never a retry token.
        !cid.trim().is_empty()
            && !self.conflicts.blocks(market, None, Some(cid))
            && self.submission(market, cid).is_none()
            && self.observed_ids(market, cid).next().is_none()
    }

    // Keep the common path O(1). The first observed venue ID is immutable for
    // this submission, whether it came from a fill, an order, or the receipt.
    pub(super) fn bind_submission(&mut self, market: u16, cid: &str, oid: &str) -> bool {
        let Some(s) = self.submissions.get_mut(&(market, cid.trim().to_owned())) else {
            return false;
        };
        let oid = oid.trim();
        if self.orders.get(oid).is_some_and(|t| {
            t.first_observed_instant < s.at
                || t.order.market_id != market
                || !compatible(t.order.client_id.as_deref(), Some(cid))
                || !super::matches_wire(&t.order, &s.wire, s.wire.qty, s.wire.limit_price)
        }) || self.fills.get(oid).is_some_and(|fills| {
            !fills.agrees_with_submission(s)
                || !compatible(fills.market_id, Some(market))
                || !compatible(fills.client_id.as_deref(), Some(cid))
        }) {
            tracing::warn!(
                market_id = market,
                order_id = %oid,
                client_id = %cid,
                cause = "ws_bind_submission_mismatch",
                "arcus_lineage_conflict_recorded"
            );
            self.conflicts.record(market, oid, Some(cid));
        }
        match &s.oid {
            Some(previous) if previous != oid => {
                tracing::warn!(
                    market_id = market,
                    order_id = %oid,
                    prior_order_id = %previous,
                    client_id = %cid,
                    cause = "ws_bind_submission_oid_changed",
                    "arcus_lineage_conflict_recorded"
                );
                self.conflicts.record(market, previous, Some(cid));
                self.conflicts.record(market, oid, Some(cid));
            }
            None => s.oid = Some(oid.to_owned()),
            _ => {}
        }
        true
    }

    // For journal recovery without a registered send, consult retained rows.
    // A stream gap prevents affirmative proof but cannot establish absence.
    fn observed_ids<'a>(&'a self, market: u16, cid: &'a str) -> impl Iterator<Item = &'a str> {
        let orders = self.orders.iter().filter_map(move |(id, t)| {
            (t.order.market_id == market && t.order.client_id.as_deref() == Some(cid))
                .then_some(id.as_str())
        });
        let fills = self.fills.iter().filter_map(move |(id, f)| {
            (f.market_id == Some(market) && f.client_id.as_deref() == Some(cid))
                .then_some(id.as_str())
        });
        orders.chain(fills)
    }

    pub(super) fn permits_negative_lookup(&self, market: u16, cid: &str) -> bool {
        !self.conflicts.blocks(market, None, Some(cid))
            && self.submission(market, cid).is_none_or(|s| s.oid.is_none())
            && self.observed_ids(market, cid).next().is_none()
    }

    pub(super) fn bind_order(&mut self, market: u16, cid: &str, oid: &str) -> bool {
        let oid = oid.trim();
        if oid.is_empty() {
            return false;
        }
        if !self.bind_submission(market, cid, oid) {
            let other = self
                .observed_ids(market, cid)
                .find(|v| *v != oid)
                .map(str::to_owned);
            if let Some(prior) = other {
                self.conflicts.record(market, &prior, Some(cid));
                self.conflicts.record(market, oid, Some(cid));
            }
        }
        !self.conflicts.blocks(market, Some(oid), Some(cid))
    }

    // REST lacks TIF and reduce-only. Compare only the fields the endpoint supplies.
    pub(super) fn observe_rest(&mut self, row: &Order, cid: &str) -> bool {
        let oid = row.order_id.trim();
        if row.client_id.as_deref().is_some_and(|id| id != cid)
            || !self.bind_order(row.market_id, cid, oid)
        {
            return false;
        }
        let valid = self.submission(row.market_id, cid).is_none_or(|s| {
            s.wire.is_buy == (row.side == ArcusSide::Buy)
                && s.wire.qty == row.original_size
                && s.wire.limit_price == row.price
        }) && self.orders.get(oid).is_none_or(|t| {
            let ws = &t.order;
            ws.market_id == row.market_id
                && ArcusSide::from(ws.side) == row.side
                && ws.price == row.price
                && ws.original_size == row.original_size
                && compatible(ws.client_id.as_deref(), Some(cid))
        }) && self
            .fills
            .get(oid)
            .is_none_or(|f| f.matches(row.market_id, row.side, Some(cid), Some(row.original_size)));
        if !valid {
            tracing::warn!(
                market_id = row.market_id,
                order_id = %oid,
                client_id = %cid,
                status = %row.status,
                cause = "ws_observe_rest_mismatch",
                "arcus_lineage_conflict_recorded"
            );
            self.conflicts.record(row.market_id, oid, Some(cid));
        }
        valid
    }

    pub(super) fn confirm_result(&mut self, market: u16, result: &VenueOrderResult) -> bool {
        let cid = Some(result.client_order_id.as_str());
        let oid = result.exchange_order_id.as_deref().map(str::trim);
        let Some(oid) = oid else {
            return false;
        };
        if !self.bind_order(market, &result.client_order_id, oid) {
            return false;
        }
        // A resting acknowledgement is only a point-in-time observation. A fill can
        // legitimately race it. Do not treat the placeholder zero as a fill count.
        if result.status == VenueOrderStatus::Resting {
            return self
                .orders
                .get(oid)
                .is_none_or(|t| t.terminal_locked.is_none());
        }
        let qty = result.filled_qty;
        let order_ok = self.orders.get(oid).is_none_or(|t| {
            let ws = &t.order;
            ws.market_id == market
                && compatible(ws.client_id.as_deref(), cid)
                && qty <= ws.original_size
                && ws.original_size - ws.remaining_size <= qty
                && t.terminal_locked
                    .is_none_or(|known| known == (result.status, qty))
        });
        let fills_ok = self.fills.get(oid).is_none_or(|f| {
            !f.tainted
                && compatible(f.market_id, Some(market))
                && compatible(f.client_id.as_deref(), cid)
                && f.total_qty <= qty
                && f.original_size
                    .is_none_or(|size| f.fits_quantity(size, Some(qty)))
                && self
                    .submission(market, &result.client_order_id)
                    .is_none_or(|s| f.fits_quantity(s.wire.qty, Some(qty)))
                && (f.total_qty != qty
                    || result
                        .avg_fill_price
                        .is_none_or(|p| f.total_notional.checked_div(qty) == Some(p)))
        });
        let submission = self
            .submissions
            .get_mut(&(market, result.client_order_id.trim().to_owned()));
        let observed = (result.status, qty);
        if !order_ok
            || !fills_ok
            || submission
                .as_ref()
                .is_some_and(|s| !compatible(s.terminal, Some(observed)))
        {
            tracing::warn!(
                market_id = market,
                order_id = %oid,
                client_id = ?cid,
                order_ok,
                fills_ok,
                cause = "ws_confirm_result_mismatch",
                "arcus_lineage_conflict_recorded"
            );
            self.conflicts.record(market, oid, cid);
            return false;
        }
        if let Some(s) = submission {
            s.terminal = Some(observed);
        }
        true
    }
}
