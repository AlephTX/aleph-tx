//! Differential test of [`ArcusMakerOms`] (backed by `UnifiedOms`) against
//! [`LegacyArcusMakerOms`], the verbatim pre-`UnifiedOms` tracker.
//!
//! Seeded random event sequences drive both trackers in lockstep. After every step the test
//! compares each method's return value, every order snapshot, `len`, `is_empty`,
//! `pending_cancel_seqs`, `has_pending_cancels`, `all_orders`, and `due_reconcile_seqs`.
//!
//! Two stricter release rules can leave only the new tracker holding the order:
//! - a non-`FILLED` venue terminal without a fill quantity is not release evidence
//!   (`StricterRule::UnknownFillTotal`);
//! - a placement reject after venue evidence (`OPEN` or a fill) does not release
//!   (`StricterRule::PlaceRejectAfterVenueEvidence`).
//!
//! When the legacy tracker releases an order that the new one keeps under one of these rules,
//! the order is *quarantined*: the new tracker must keep holding it with a reservation, and
//! comparisons skip it until the new tracker releases it too (or it is drained).
//!
//! Conflicting identities and contradictory FILLED totals must preserve the entire order and
//! its reservation and schedule reconciliation. The legacy tracker never receives that evidence.
//!
//! Replay one failing sequence with `MAKER_OMS_DIFF_SEED=<seed> cargo test ... differential`.

use super::legacy_maker_oms::{LegacyArcusMakerOms, LegacyPlaceSubmit};
use super::*;
use std::collections::{BTreeMap, BTreeSet, HashSet};

/// Sequences run by the main differential test.
const SEQUENCES: u64 = 10_000;
const BASE_SEED: u64 = 0x5EED_A7C5_0000_0000;
/// An `order_seq` no generated order ever uses.
const UNKNOWN_SEQ: u64 = 999_999;
const MAX_LIVE_ORDERS: usize = 6;

/// xorshift64 seeded through splitmix64, so neighbouring seeds give unrelated streams.
struct XorShift(u64);

impl XorShift {
    fn new(seed: u64) -> Self {
        let mut z = seed.wrapping_add(0x9E37_79B9_7F4A_7C15);
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^= z >> 31;
        Self(z | 1)
    }

    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next_u64() % n.max(1)
    }

    fn chance(&mut self, pct: u64) -> bool {
        self.below(100) < pct
    }

    fn pick<T: Copy>(&mut self, items: &[T]) -> T {
        items[self.below(items.len() as u64) as usize]
    }
}

/// Field-by-field comparison of two order snapshots. Floats compare bit for bit: both trackers
/// run the same `f64` arithmetic. The exhaustive destructuring fails to compile if a field is
/// added without being compared here.
fn order_diff(a: &TrackedMakerOrder, b: &TrackedMakerOrder) -> Option<String> {
    let TrackedMakerOrder {
        order_seq,
        side,
        client_id,
        intent_id,
        order_id,
        state,
        price,
        original_qty,
        remaining_qty,
        was_ever_open,
        created_at_ms,
        cancel_requested_at_ms,
        terminal_status,
        reconcile_attempts,
        next_reconcile_at_ms,
        venue_filled_at_ms,
        venue_filled_qty,
        unapplied_fill_attempts,
        unresolved_evidence_rounds,
        budget_deferred_since_ms,
    } = a;
    macro_rules! same {
        ($($field:ident),* $(,)?) => {$(
            if *$field != b.$field {
                return Some(format!(
                    "{}: legacy {:?} != new {:?}",
                    stringify!($field),
                    $field,
                    b.$field
                ));
            }
        )*};
    }
    macro_rules! same_f64 {
        ($($field:ident),* $(,)?) => {$(
            if $field.to_bits() != b.$field.to_bits() {
                return Some(format!(
                    "{}: legacy {:?} != new {:?}",
                    stringify!($field),
                    $field,
                    b.$field
                ));
            }
        )*};
    }
    same!(
        order_seq,
        side,
        client_id,
        intent_id,
        order_id,
        state,
        was_ever_open,
        created_at_ms,
        cancel_requested_at_ms,
        terminal_status,
        reconcile_attempts,
        next_reconcile_at_ms,
        venue_filled_at_ms,
        unapplied_fill_attempts,
        unresolved_evidence_rounds,
        budget_deferred_since_ms,
    );
    same_f64!(price, original_qty, remaining_qty, venue_filled_qty);
    None
}

/// Why the new tracker may keep an order the legacy tracker released.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StricterRule {
    /// Venue terminal evidence without a fill total (non-`FILLED` status, no finite quantity).
    UnknownFillTotal,
    /// Placement reject for an order that already has `OPEN` or fill evidence.
    PlaceRejectAfterVenueEvidence,
}

#[derive(Clone)]
struct GenOrder {
    seq: u64,
    cid: String,
    oid: String,
    qty_lots: u64,
}

/// A fill delivered with a trade key, kept for duplicate re-delivery.
#[derive(Clone)]
struct DeliveredFill {
    key: String,
    cid: Option<String>,
    oid: Option<String>,
    qty: f64,
}

#[derive(Default, Debug)]
struct Stats {
    sequences: u64,
    steps: u64,
    events: BTreeMap<&'static str, u64>,
    released: u64,
    duplicate_fills: u64,
    unmatched_fills: u64,
    stricter_unknown_total: u64,
    stricter_place_reject: u64,
    stricter_conflict: u64,
    order_not_found_non_pending_cancel: u64,
}

impl Stats {
    fn merge(&mut self, other: Stats) {
        self.sequences += other.sequences;
        self.steps += other.steps;
        for (k, v) in other.events {
            *self.events.entry(k).or_default() += v;
        }
        self.released += other.released;
        self.duplicate_fills += other.duplicate_fills;
        self.unmatched_fills += other.unmatched_fills;
        self.stricter_unknown_total += other.stricter_unknown_total;
        self.stricter_place_reject += other.stricter_place_reject;
        self.stricter_conflict += other.stricter_conflict;
        self.order_not_found_non_pending_cancel += other.order_not_found_non_pending_cancel;
    }
}

struct Harness {
    seed: u64,
    step: usize,
    event: String,
    legacy: LegacyArcusMakerOms,
    new: ArcusMakerOms,
    /// Orders the new tracker still holds after the legacy tracker released them.
    quarantined: BTreeSet<u64>,
    /// The live loop's own fill dedup (`seen_trade_ids`). The legacy tracker relied on it; the
    /// new tracker also dedups in `UnifiedOms`, so duplicates still reach it here.
    seen_keys: HashSet<String>,
    delivered: Vec<DeliveredFill>,
    orders: Vec<GenOrder>,
    now_ms: u64,
    next_seq: u64,
    next_trade: u64,
    lot: f64,
    stats: Stats,
}

impl Harness {
    fn new(seed: u64, lot: f64) -> Self {
        Self {
            seed,
            step: 0,
            event: String::new(),
            legacy: LegacyArcusMakerOms::new(),
            new: ArcusMakerOms::new(),
            quarantined: BTreeSet::new(),
            seen_keys: HashSet::new(),
            delivered: Vec::new(),
            orders: Vec::new(),
            now_ms: 1_000,
            next_seq: 1,
            next_trade: 1,
            lot,
            stats: Stats::default(),
        }
    }

    fn fail(&self, msg: impl std::fmt::Display) -> ! {
        panic!(
            "maker OMS differential mismatch: seed={:#018x} step={} event={}: {msg}",
            self.seed, self.step, self.event
        )
    }

    fn lots(&self, n: u64) -> f64 {
        n as f64 * self.lot
    }

    fn gen_order(&self, seq: u64) -> Option<&GenOrder> {
        self.orders.iter().find(|o| o.seq == seq)
    }

    fn compare_orders(
        &self,
        what: &str,
        legacy: Option<&TrackedMakerOrder>,
        new: Option<&TrackedMakerOrder>,
    ) {
        match (legacy, new) {
            (None, None) => {}
            (Some(l), Some(n)) => {
                if let Some(d) = order_diff(l, n) {
                    self.fail(format!("{what}: {d}"));
                }
            }
            (l, n) => self.fail(format!(
                "{what}: legacy {:?} vs new {:?}",
                l.map(|o| o.order_seq),
                n.map(|o| o.order_seq)
            )),
        }
    }

    /// Compare a release result. A difference is accepted only as `rule` allows it, and it
    /// quarantines the order.
    fn compare_release(
        &mut self,
        seq: u64,
        legacy: Option<TrackedMakerOrder>,
        new: Option<TrackedMakerOrder>,
        rule: StricterRule,
    ) {
        if self.quarantined.contains(&seq) {
            if legacy.is_some() {
                self.fail(format!("legacy released quarantined order {seq} again"));
            }
            if new.is_some() {
                self.quarantined.remove(&seq);
            }
            return;
        }
        match (&legacy, &new) {
            (None, None) => {}
            (Some(_), Some(_)) => {
                self.compare_orders("released order", legacy.as_ref(), new.as_ref());
                self.stats.released += 1;
            }
            (Some(l), None) => {
                let Some(held) = self.new.get(seq) else {
                    self.fail(format!(
                        "legacy released {seq}; new returned None without it"
                    ));
                };
                // Apart from the release itself, both trackers saw the same order.
                if let Some(d) = order_diff(l, held) {
                    self.fail(format!("order {seq} held by new differs: {d}"));
                }
                let reserved = self.new.reserved_qty(seq).unwrap_or(Decimal::ZERO);
                let allowed = match rule {
                    StricterRule::UnknownFillTotal => self.new.fill_total_unknown(seq),
                    StricterRule::PlaceRejectAfterVenueEvidence => held.was_ever_open,
                };
                if !allowed || reserved <= Decimal::ZERO {
                    self.fail(format!(
                        "new kept order {seq} (reserved {reserved}) without the {rule:?} rule"
                    ));
                }
                match rule {
                    StricterRule::UnknownFillTotal => self.stats.stricter_unknown_total += 1,
                    StricterRule::PlaceRejectAfterVenueEvidence => {
                        self.stats.stricter_place_reject += 1;
                    }
                }
                self.quarantined.insert(seq);
            }
            (None, Some(_)) => self.fail(format!("new released {seq}; legacy kept it")),
        }
    }

    /// Order sequences to compare: every generated order plus an unknown one.
    fn universe(&self) -> Vec<u64> {
        let mut seqs: Vec<u64> = self.orders.iter().map(|o| o.seq).collect();
        seqs.push(UNKNOWN_SEQ);
        seqs
    }

    fn due_legacy_and_new(&self, at_ms: u64, healthy: bool) {
        let legacy = self.legacy.due_reconcile_seqs(at_ms, healthy);
        let new: Vec<u64> = self
            .new
            .due_reconcile_seqs(at_ms, healthy)
            .into_iter()
            .filter(|s| !self.quarantined.contains(s))
            .collect();
        // Special case (`StricterRule::UnknownFillTotal`): the new tracker also schedules a
        // terminal order with no fill total for reconciliation; the legacy tracker counted
        // that total as zero and did not.
        let expected: Vec<u64> = self
            .new
            .all_orders()
            .filter(|o| !self.quarantined.contains(&o.order_seq))
            .filter(|o| {
                legacy.contains(&o.order_seq)
                    || (self.new.fill_total_unknown(o.order_seq) && at_ms >= o.next_reconcile_at_ms)
                    || self.new.is_conflict_reconcile_due(o.order_seq, at_ms)
            })
            .map(|o| o.order_seq)
            .collect();
        if new != expected {
            self.fail(format!(
                "due_reconcile_seqs({at_ms}, {healthy}): legacy {legacy:?}, new {new:?}, \
                 expected {expected:?}"
            ));
        }
    }

    fn check_state(&self) {
        for seq in self.universe() {
            if self.quarantined.contains(&seq) {
                if self.legacy.get(seq).is_some() {
                    self.fail(format!("legacy holds quarantined order {seq}"));
                }
                if self.new.get(seq).is_none() || self.new.reserved_qty(seq).is_none() {
                    self.fail(format!("quarantined order {seq} lost its reservation"));
                }
                continue;
            }
            self.compare_orders(
                &format!("get({seq})"),
                self.legacy.get(seq),
                self.new.get(seq),
            );
        }
        if self.new.len() != self.legacy.len() + self.quarantined.len() {
            self.fail(format!(
                "len: legacy {} + quarantined {} != new {}",
                self.legacy.len(),
                self.quarantined.len(),
                self.new.len()
            ));
        }
        if self.new.is_empty() != (self.legacy.is_empty() && self.quarantined.is_empty()) {
            self.fail("is_empty disagrees");
        }
        let new_pending: Vec<u64> = self
            .new
            .pending_cancel_seqs()
            .into_iter()
            .filter(|s| !self.quarantined.contains(s))
            .collect();
        if new_pending != self.legacy.pending_cancel_seqs() {
            self.fail(format!(
                "pending_cancel_seqs: legacy {:?}, new {new_pending:?}",
                self.legacy.pending_cancel_seqs()
            ));
        }
        let quarantined_pending = self.quarantined.iter().any(|s| {
            self.new
                .get(*s)
                .is_some_and(|o| o.state == MakerOrderState::PendingCancel)
        });
        if self.new.has_pending_cancels()
            != (self.legacy.has_pending_cancels() || quarantined_pending)
        {
            self.fail("has_pending_cancels disagrees");
        }
        let legacy_all: Vec<u64> = self.legacy.all_orders().map(|o| o.order_seq).collect();
        let new_all: Vec<u64> = self
            .new
            .all_orders()
            .map(|o| o.order_seq)
            .filter(|s| !self.quarantined.contains(s))
            .collect();
        if legacy_all != new_all {
            self.fail(format!(
                "all_orders: legacy {legacy_all:?}, new {new_all:?}"
            ));
        }
        for (at_ms, healthy) in [
            (self.now_ms, true),
            (self.now_ms, false),
            (self.now_ms + 300, true),
            (self.now_ms + 1_500, true),
            (self.now_ms + 70_000, false),
        ] {
            self.due_legacy_and_new(at_ms, healthy);
        }
        self.check_unified_oms_is_source_of_truth();
    }

    /// Internal invariants of the adapter: every tracked order has a live `UnifiedOms` record
    /// whose state matches, whose remaining size matches the tracker's, and whose reservation
    /// covers that remaining size.
    fn check_unified_oms_is_source_of_truth(&self) {
        let tol = Decimal::new(1, 9);
        for (seq, ord) in &self.new.orders {
            if self.new.unsynced.contains(seq) {
                self.fail(format!("valid order {seq} was refused by UnifiedOms"));
            }
            let Some(o) = self.new.oms.get_by_client_id(&ord.client_id) else {
                self.fail(format!("tracked order {seq} missing from UnifiedOms"));
            };
            if oms_order_released(o) {
                self.fail(format!("UnifiedOms released tracked order {seq}"));
            }
            let Some(state) = maker_state_of(o) else {
                continue;
            };
            if state != ord.state {
                self.fail(format!(
                    "order {seq}: UnifiedOms {state:?} != tracker {:?}",
                    ord.state
                ));
            }
            let remaining = maker_oms_decimal_from_f64(ord.remaining_qty)
                .unwrap_or_else(|| self.fail(format!("order {seq}: non-finite remaining")));
            if (o.remaining_qty - remaining).abs() > tol {
                self.fail(format!(
                    "order {seq}: UnifiedOms remaining {} != tracker {remaining}",
                    o.remaining_qty
                ));
            }
            if o.reserved_qty + tol < o.remaining_qty || o.reserved_qty <= Decimal::ZERO {
                self.fail(format!(
                    "order {seq}: reservation {} below remaining {}",
                    o.reserved_qty, o.remaining_qty
                ));
            }
        }
    }
}

const PRICES: [f64; 5] = [99.98, 100.0, 100.01, 0.1 + 0.2, 123.456_789];
const LOTS: [f64; 5] = [0.01, 0.001, 0.1, 1.0, 0.07];
const TERMINAL_STATUSES: [&str; 7] = [
    "FILLED",
    "CANCELED",
    "MARGIN_CANCELED",
    "REJECTED",
    "LIQUIDATED",
    "ADL",
    "canceled",
];
const SNAPSHOT_STATUSES: [&str; 13] = [
    "OPEN",
    "PARTIALLY_FILLED",
    "PENDING",
    "NEW",
    "ACK",
    "CANCEL_PENDING",
    "ERROR",
    "CANCELED",
    "FILLED",
    "MARGIN_CANCELED",
    "REJECTED",
    "LIQUIDATED",
    "weird",
];

impl Harness {
    fn count(&mut self, kind: &'static str, detail: String) {
        *self.stats.events.entry(kind).or_default() += 1;
        self.event = format!("{kind} {detail}");
    }

    /// A tracked order (live in the new tracker) most of the time, else any generated or an
    /// unknown sequence.
    fn pick_seq(&self, rng: &mut XorShift) -> u64 {
        let live: Vec<u64> = self.new.all_orders().map(|o| o.order_seq).collect();
        if !live.is_empty() && rng.chance(80) {
            return rng.pick(&live);
        }
        if !self.orders.is_empty() && rng.chance(85) {
            return self.orders[rng.below(self.orders.len() as u64) as usize].seq;
        }
        UNKNOWN_SEQ
    }

    fn applied_lots(&self, seq: u64) -> u64 {
        self.new
            .get(seq)
            .map_or(0, |o| (o.applied_fill_qty() / self.lot).round() as u64)
    }

    /// Venue-reported cumulative fill for a terminal or snapshot: often exact, sometimes
    /// ahead of or behind the applied fills, unknown, or (when `allow_nan`) unparsable.
    fn venue_fill(&self, rng: &mut XorShift, seq: u64, allow_nan: bool) -> Option<f64> {
        let applied = self.applied_lots(seq);
        let qty = self.gen_order(seq).map_or(1, |o| o.qty_lots);
        match rng.below(if allow_nan { 8 } else { 7 }) {
            0 | 1 => Some(self.lots(applied)),
            2 => Some(self.lots((applied + 1 + rng.below(qty)).min(qty + 1))),
            3 => Some(self.lots(applied.saturating_sub(1))),
            4 => Some(0.0),
            5 => Some(self.lots(qty)),
            6 => None,
            _ => Some(f64::NAN),
        }
    }

    fn ids_for(&self, rng: &mut XorShift, seq: u64) -> (Option<String>, Option<String>) {
        let Some(o) = self.gen_order(seq) else {
            return (
                Some("a-ffff-ffffffffffff".to_owned()),
                Some("ord-x".to_owned()),
            );
        };
        let other = if self.orders.len() > 1 {
            let o2 = &self.orders[rng.below(self.orders.len() as u64) as usize];
            Some(o2.oid.clone())
        } else {
            None
        };
        match rng.below(6) {
            0 | 1 => (Some(o.cid.clone()), None),
            2 => (None, Some(o.oid.clone())),
            3 => (Some(o.cid.clone()), Some(o.oid.clone())),
            // Client id of this order with (possibly) another order's venue id.
            4 => (Some(o.cid.clone()), other),
            _ => (None, Some("ord-unknown".to_owned())),
        }
    }

    fn snapshot(&self, rng: &mut XorShift, seq: u64) -> VenueOrderSnapshot {
        let o = self.gen_order(seq);
        let status = rng.pick(&SNAPSHOT_STATUSES).to_owned();
        VenueOrderSnapshot {
            order_id: o.map_or_else(|| "ord-x".to_owned(), |o| o.oid.clone()),
            client_id: o.map(|o| o.cid.clone()),
            status,
            remaining_qty: self.lots(o.map_or(1, |o| o.qty_lots)),
            filled_qty: self.venue_fill(rng, seq, false),
        }
    }

    fn oid_conflicts(&self, seq: u64, oid: Option<&str>) -> bool {
        self.new
            .get(seq)
            .zip(oid.filter(|id| !id.is_empty()))
            .is_some_and(|(ord, id)| {
                self.new
                    .lookup_order_identity(Some(&ord.client_id), Some(id))
                    != OrderIdentityLookup::Matched(seq)
            })
    }

    fn filled_quantity_conflicts(&self, seq: u64, status: &str, qty: Option<f64>) -> bool {
        let Some(reported) = qty.filter(|q| q.is_finite()) else {
            return false;
        };
        // Synthetic quantities use integral lots: any unequal total differs by at least one lot.
        status.eq_ignore_ascii_case("filled")
            && self
                .new
                .get(seq)
                .is_some_and(|ord| reported != ord.original_qty)
    }

    fn snapshot_conflicts_with_new(&self, seq: u64, snap: &VenueOrderSnapshot) -> bool {
        self.new.get(seq).is_some_and(|ord| {
            snap.client_id
                .as_deref()
                .is_some_and(|cid| cid != ord.client_id)
                || self.oid_conflicts(seq, Some(&snap.order_id))
                || self.filled_quantity_conflicts(seq, &snap.status, snap.filled_qty)
        })
    }

    fn reconcile_conflicts_with_new(
        &self,
        seq: u64,
        direct: &DirectLookup<'_>,
        in_open: bool,
    ) -> bool {
        match direct {
            DirectLookup::Found(v) => self.snapshot_conflicts_with_new(seq, v),
            DirectLookup::Skipped | DirectLookup::NotFound => {
                in_open
                    && self.new.get(seq).is_some_and(|ord| {
                        (ord.order_id.is_none() && self.new.needs_reconciliation(seq))
                            || self.oid_conflicts(seq, ord.order_id.as_deref())
                    })
            }
        }
    }

    fn assert_conflict_held(&mut self, seq: u64, event: impl FnOnce(&mut ArcusMakerOms) -> bool) {
        let before = self.new.get(seq).cloned();
        let reserved = self.new.reserved_qty(seq);
        let known = self.new.fill_total_known.contains(&seq);
        if !event(&mut self.new) || !self.new.needs_reconciliation(seq) {
            self.fail("conflicting evidence was accepted or lost its reconciliation flag");
        }
        self.compare_orders("conflicting evidence", before.as_ref(), self.new.get(seq));
        self.compare_value("reserved on conflict", reserved, self.new.reserved_qty(seq));
        self.compare_value(
            "fill total known on conflict",
            known,
            self.new.fill_total_known.contains(&seq),
        );
    }

    fn quarantined(&self, seq: u64) -> bool {
        self.quarantined.contains(&seq)
    }

    /// Drive a release-returning call on both trackers, or on the new one only when the target
    /// is quarantined (the legacy tracker already released it).
    fn release_call(
        &mut self,
        seq: u64,
        rule: StricterRule,
        f: impl Fn(&mut dyn MakerOmsApi) -> Option<TrackedMakerOrder>,
    ) {
        if self.quarantined(seq) {
            if f(&mut self.new).is_some() {
                self.quarantined.remove(&seq);
            }
            return;
        }
        let legacy = f(&mut self.legacy);
        let new = f(&mut self.new);
        self.compare_release(seq, legacy, new, rule);
    }

    fn deliver_fill(&mut self, rng: &mut XorShift) {
        let duplicate = !self.delivered.is_empty() && rng.chance(15);
        let fill = if duplicate {
            self.delivered[rng.below(self.delivered.len() as u64) as usize].clone()
        } else {
            let seq = self.pick_seq(rng);
            let (cid, oid) = self.ids_for(rng, seq);
            let qty_lots = self.gen_order(seq).map_or(1, |o| o.qty_lots);
            let qty = self.lots(1 + rng.below(qty_lots + 1));
            self.next_trade += 1;
            let key = format!("15:{}:t{}", oid.as_deref().unwrap_or("-"), self.next_trade);
            DeliveredFill { key, cid, oid, qty }
        };
        self.count(
            "fill",
            format!(
                "key={} cid={:?} oid={:?} qty={} dup={duplicate}",
                fill.key, fill.cid, fill.oid, fill.qty
            ),
        );
        let lookup = self
            .new
            .lookup_order_identity(fill.cid.as_deref(), fill.oid.as_deref());
        let conflict_seqs: Vec<u64> = match lookup {
            OrderIdentityLookup::Conflict {
                by_client_id,
                by_order_id,
            } => vec![by_client_id, by_order_id],
            OrderIdentityLookup::RetiredConflict { by_client_id } => vec![by_client_id],
            OrderIdentityLookup::Matched(_) | OrderIdentityLookup::NotFound => Vec::new(),
        };
        if !conflict_seqs.is_empty() {
            if !duplicate {
                self.stats.stricter_conflict += 1;
            }
            let before: Vec<(u64, f64, Option<Decimal>)> = conflict_seqs
                .iter()
                .map(|&s| {
                    (
                        s,
                        self.new.get(s).map_or(-1.0, |o| o.remaining_qty),
                        self.new.reserved_qty(s),
                    )
                })
                .collect();
            let new = self.new.on_trade_fill_observed(
                &fill.key,
                fill.cid.as_deref(),
                fill.oid.as_deref(),
                fill.qty,
            );
            if new.is_some() {
                self.fail("identity-conflicting fill released an order");
            }
            for (s, rem, res) in before {
                if !self.new.needs_reconciliation(s) {
                    self.fail(format!(
                        "conflicted order {s} not flagged for reconciliation"
                    ));
                }
                if self.new.get(s).map_or(-1.0, |o| o.remaining_qty) != rem
                    || self.new.reserved_qty(s) != res
                {
                    self.fail(format!("identity-conflicting fill mutated order {s}"));
                }
            }
            return;
        }
        let target = match lookup {
            OrderIdentityLookup::Matched(seq) => Some(seq),
            OrderIdentityLookup::NotFound => None,
            _ => unreachable!(),
        };
        let first = self.seen_keys.insert(fill.key.clone());
        if !duplicate {
            self.delivered.push(fill.clone());
        }
        // The new tracker dedups in `UnifiedOms`, so it also receives every re-delivery. The
        // legacy tracker relied on the live loop's dedup and only sees first deliveries.
        let new = self.new.on_trade_fill_observed(
            &fill.key,
            fill.cid.as_deref(),
            fill.oid.as_deref(),
            fill.qty,
        );
        if !first {
            self.stats.duplicate_fills += 1;
            if new.is_some() {
                self.fail("duplicate trade key released an order");
            }
            return;
        }
        if target.is_none() {
            self.stats.unmatched_fills += 1;
        }
        if let Some(seq) = target
            && self.quarantined(seq)
        {
            if new.is_some() {
                self.quarantined.remove(&seq);
            }
            return;
        }
        let legacy =
            self.legacy
                .on_fill_observed(fill.cid.as_deref(), fill.oid.as_deref(), fill.qty);
        let seq = target.unwrap_or(UNKNOWN_SEQ);
        self.compare_release(seq, legacy, new, StricterRule::UnknownFillTotal);
    }

    /// Fill without a trade id (`on_fill_observed`): never deduplicated.
    fn deliver_keyless_fill(&mut self, rng: &mut XorShift) {
        let seq = self.pick_seq(rng);
        let (cid, oid) = self.ids_for(rng, seq);
        let qty_lots = self.gen_order(seq).map_or(1, |o| o.qty_lots);
        let qty = self.lots(1 + rng.below(qty_lots + 1));
        self.count("keyless_fill", format!("cid={cid:?} oid={oid:?} qty={qty}"));
        let lookup = self
            .new
            .lookup_order_identity(cid.as_deref(), oid.as_deref());
        let conflict_seqs: Vec<u64> = match lookup {
            OrderIdentityLookup::Conflict {
                by_client_id,
                by_order_id,
            } => vec![by_client_id, by_order_id],
            OrderIdentityLookup::RetiredConflict { by_client_id } => vec![by_client_id],
            OrderIdentityLookup::Matched(_) | OrderIdentityLookup::NotFound => Vec::new(),
        };
        if !conflict_seqs.is_empty() {
            self.stats.stricter_conflict += 1;
            if self
                .new
                .on_fill_observed(cid.as_deref(), oid.as_deref(), qty)
                .is_some()
            {
                self.fail("identity-conflicting keyless fill released an order");
            }
            for s in conflict_seqs {
                if !self.new.needs_reconciliation(s) {
                    self.fail(format!(
                        "conflicted order {s} not flagged for reconciliation"
                    ));
                }
            }
            return;
        }
        let target = match lookup {
            OrderIdentityLookup::Matched(seq) => Some(seq),
            OrderIdentityLookup::NotFound => None,
            _ => unreachable!(),
        };
        if let Some(t) = target
            && self.quarantined(t)
        {
            if self
                .new
                .on_fill_observed(cid.as_deref(), oid.as_deref(), qty)
                .is_some()
            {
                self.quarantined.remove(&t);
            }
            return;
        }
        let legacy = self
            .legacy
            .on_fill_observed(cid.as_deref(), oid.as_deref(), qty);
        let new = self
            .new
            .on_fill_observed(cid.as_deref(), oid.as_deref(), qty);
        self.compare_release(
            target.unwrap_or(UNKNOWN_SEQ),
            legacy,
            new,
            StricterRule::UnknownFillTotal,
        );
    }

    fn compare_value<T: PartialEq + std::fmt::Debug>(&self, what: &str, legacy: T, new: T) {
        if legacy != new {
            self.fail(format!("{what}: legacy {legacy:?} != new {new:?}"));
        }
    }

    fn drain(&mut self) {
        self.count("drain_all", String::new());
        let legacy = self.legacy.drain_all();
        let new = self.new.drain_all();
        let new_kept: Vec<TrackedMakerOrder> = new
            .into_iter()
            .filter(|o| !self.quarantined.contains(&o.order_seq))
            .collect();
        if legacy.len() != new_kept.len() {
            self.fail(format!(
                "drain_all: legacy {} orders, new {} (excluding quarantined)",
                legacy.len(),
                new_kept.len()
            ));
        }
        for (l, n) in legacy.iter().zip(&new_kept) {
            self.compare_orders("drain_all", Some(l), Some(n));
        }
        self.quarantined.clear();
        // Every live order was dropped at its applied fill total, so `UnifiedOms` reserves
        // nothing (the tracker never leaves an order in terminal fill coverage).
        if self.new.total_reserved_qty() != Decimal::ZERO {
            self.fail(format!(
                "UnifiedOms still reserves {} after drain_all",
                self.new.total_reserved_qty()
            ));
        }
    }
}

/// The release-returning calls shared by both trackers, so one closure drives either.
trait MakerOmsApi {
    fn on_place_rejected(&mut self, order_seq: u64) -> Option<TrackedMakerOrder>;
    fn on_venue_terminal(
        &mut self,
        order_seq: u64,
        status: &str,
        venue_filled_qty: Option<f64>,
        now_ms: u64,
    ) -> Option<TrackedMakerOrder>;
}

macro_rules! impl_maker_oms_api {
    ($t:ty) => {
        impl MakerOmsApi for $t {
            fn on_place_rejected(&mut self, order_seq: u64) -> Option<TrackedMakerOrder> {
                <$t>::on_place_rejected(self, order_seq)
            }
            fn on_venue_terminal(
                &mut self,
                order_seq: u64,
                status: &str,
                venue_filled_qty: Option<f64>,
                now_ms: u64,
            ) -> Option<TrackedMakerOrder> {
                <$t>::on_venue_terminal(self, order_seq, status, venue_filled_qty, now_ms)
            }
        }
    };
}
impl_maker_oms_api!(LegacyArcusMakerOms);
impl_maker_oms_api!(ArcusMakerOms);

impl Harness {
    /// Apply one non-release call to both trackers (skipped on a quarantined order, which the
    /// legacy tracker no longer has) and compare its return value.
    fn both<T: PartialEq + std::fmt::Debug>(
        &mut self,
        seq: u64,
        what: &str,
        legacy: impl FnOnce(&mut LegacyArcusMakerOms) -> T,
        new: impl FnOnce(&mut ArcusMakerOms) -> T,
    ) {
        if self.quarantined(seq) {
            let _ = new(&mut self.new);
            return;
        }
        let l = legacy(&mut self.legacy);
        let n = new(&mut self.new);
        self.compare_value(what, l, n);
    }

    fn submit(&mut self, rng: &mut XorShift) {
        let seq = self.next_seq;
        self.next_seq += 1;
        let cid = format_arcus_client_id(1, seq).expect("48-bit seq");
        let oid = format!("ord-{seq}");
        let qty_lots = 1 + rng.below(8);
        let qty = self.lots(qty_lots);
        let price = rng.pick(&PRICES);
        let side = if rng.chance(50) {
            OrderSide::Buy
        } else {
            OrderSide::Sell
        };
        self.count("submit", format!("seq={seq} qty={qty} px={price} {side:?}"));
        self.legacy.on_place_submit(LegacyPlaceSubmit {
            order_seq: seq,
            side,
            client_id: cid.clone(),
            intent_id: cid.clone(),
            price,
            qty,
            now_ms: self.now_ms,
        });
        self.new.on_place_submit(MakerPlaceSubmit {
            order_seq: seq,
            side,
            client_id: cid.clone(),
            intent_id: cid.clone(),
            price,
            qty,
            now_ms: self.now_ms,
        });
        self.orders.push(GenOrder {
            seq,
            cid,
            oid,
            qty_lots,
        });
    }

    fn step(&mut self, rng: &mut XorShift) {
        self.now_ms += rng.pick(&[0, 1, 50, 250, 400, 1_000, 2_500, 61_000]);
        let live = self.new.len();
        let roll = rng.below(100);
        if live < MAX_LIVE_ORDERS && (live == 0 || roll < 12) {
            self.submit(rng);
            return;
        }
        let seq = self.pick_seq(rng);
        let now = self.now_ms;
        match roll {
            0..=11 => self.submit(rng),
            12..=19 => {
                let http = rng.pick(&[200u16, 202, 200, 202, 500]);
                let status = rng.pick(&["OPEN", "PARTIALLY_FILLED", "NEW", "ACK", "PENDING", ""]);
                let oid = match rng.below(4) {
                    0 => None,
                    1 => self
                        .orders
                        .get(rng.below(self.orders.len().max(1) as u64) as usize)
                        .map(|o| o.oid.clone()),
                    _ => self.gen_order(seq).map(|o| o.oid.clone()),
                };
                self.count("receipt", format!("seq={seq} {http} {oid:?} {status}"));
                let conflicts = self.oid_conflicts(seq, oid.as_deref());
                if conflicts {
                    self.stats.stricter_conflict += 1;
                    let prev_oid = self.new.get(seq).and_then(|o| o.order_id.clone());
                    self.new.on_place_receipt(seq, http, oid, status);
                    if self.new.get(seq).and_then(|o| o.order_id.clone()) != prev_oid {
                        self.fail("conflicting on_place_receipt overwrote order_id");
                    }
                    if !self.new.needs_reconciliation(seq) {
                        self.fail("conflicting on_place_receipt did not flag reconciliation");
                    }
                    if !self.quarantined(seq) {
                        self.legacy.on_place_receipt(seq, http, None, status);
                    }
                } else {
                    let o2 = oid.clone();
                    self.both(
                        seq,
                        "on_place_receipt",
                        |l| l.on_place_receipt(seq, http, oid, status),
                        |n| n.on_place_receipt(seq, http, o2, status),
                    );
                }
            }
            20..=22 => {
                self.count("place_rejected", format!("seq={seq}"));
                self.release_call(seq, StricterRule::PlaceRejectAfterVenueEvidence, |t| {
                    t.on_place_rejected(seq)
                });
            }
            23..=28 => {
                let (cid, oid) = self.ids_for(rng, seq);
                self.count("mark_open", format!("cid={cid:?} oid={oid:?}"));
                let lookup = self
                    .new
                    .lookup_order_identity(cid.as_deref(), oid.as_deref());
                match lookup {
                    OrderIdentityLookup::Conflict {
                        by_client_id,
                        by_order_id,
                    } => {
                        self.stats.stricter_conflict += 1;
                        if self.new.mark_open(cid.as_deref(), oid.as_deref()).is_some() {
                            self.fail("conflicting mark_open returned Some");
                        }
                        if !self.new.needs_reconciliation(by_client_id)
                            || !self.new.needs_reconciliation(by_order_id)
                        {
                            self.fail("conflicting mark_open did not flag both orders");
                        }
                    }
                    OrderIdentityLookup::RetiredConflict { by_client_id } => {
                        self.stats.stricter_conflict += 1;
                        if self.new.mark_open(cid.as_deref(), oid.as_deref()).is_some() {
                            self.fail("retired-conflicting mark_open returned Some");
                        }
                        if !self.new.needs_reconciliation(by_client_id) {
                            self.fail("retired-conflicting mark_open did not flag order");
                        }
                    }
                    OrderIdentityLookup::Matched(target) => {
                        self.both(
                            target,
                            "mark_open",
                            |l| l.mark_open(cid.as_deref(), oid.as_deref()),
                            |n| n.mark_open(cid.as_deref(), oid.as_deref()),
                        );
                    }
                    OrderIdentityLookup::NotFound => {
                        self.both(
                            UNKNOWN_SEQ,
                            "mark_open",
                            |l| l.mark_open(cid.as_deref(), oid.as_deref()),
                            |n| n.mark_open(cid.as_deref(), oid.as_deref()),
                        );
                    }
                }
            }
            29..=46 => self.deliver_fill(rng),
            47..=49 => self.deliver_keyless_fill(rng),
            50..=55 => {
                self.count("request_cancel", format!("seq={seq}"));
                self.both(
                    seq,
                    "request_cancel",
                    |l| l.request_cancel(seq, now).cloned().map(|o| o.order_seq),
                    |n| n.request_cancel(seq, now).cloned().map(|o| o.order_seq),
                );
            }
            56..=61 => {
                let outcome = match rng.below(7) {
                    0 => CancelRpcOutcome::GatewayTerminal {
                        status: "FILLED".to_owned(),
                    },
                    1 => CancelRpcOutcome::GatewayTerminal {
                        status: rng.pick(&["CANCELED", "REJECTED", "filled"]).to_owned(),
                    },
                    2 => CancelRpcOutcome::Accepted202,
                    3 | 4 => CancelRpcOutcome::OrderNotFound,
                    5 => CancelRpcOutcome::RateLimited {
                        retry_after_ms: Some(100),
                        message: "429".to_owned(),
                    },
                    _ => CancelRpcOutcome::Uncertain {
                        message: "timeout".to_owned(),
                    },
                };
                self.count("cancel_response", format!("seq={seq} {outcome:?}"));
                if matches!(outcome, CancelRpcOutcome::OrderNotFound)
                    && self
                        .new
                        .get(seq)
                        .is_some_and(|o| o.state != MakerOrderState::PendingCancel)
                {
                    self.stats.order_not_found_non_pending_cancel += 1;
                }
                let o2 = outcome.clone();
                self.both(
                    seq,
                    "on_cancel_response",
                    |l| l.on_cancel_response(seq, &outcome, now),
                    |n| n.on_cancel_response(seq, &o2, now),
                );
            }
            62..=73 => {
                let release = roll < 70;
                let kind = if release {
                    "venue_terminal"
                } else {
                    "terminal_evidence"
                };
                let status = rng.pick(&TERMINAL_STATUSES);
                let filled = self.venue_fill(rng, seq, true);
                let at = if release && rng.chance(25) { 0 } else { now };
                self.count(
                    kind,
                    format!("seq={seq} {status} filled={filled:?} at={at}"),
                );
                if self.filled_quantity_conflicts(seq, status, filled) {
                    let event = if release {
                        "conflicting_terminal"
                    } else {
                        "conflicting_terminal_evidence"
                    };
                    *self.stats.events.entry(event).or_default() += 1;
                    self.assert_conflict_held(seq, |oms| {
                        if release {
                            oms.on_venue_terminal(seq, status, filled, at).is_none()
                        } else {
                            oms.record_terminal_evidence(seq, status, filled, at);
                            true
                        }
                    });
                } else if release {
                    self.release_call(seq, StricterRule::UnknownFillTotal, |t| {
                        t.on_venue_terminal(seq, status, filled, at)
                    });
                } else {
                    self.both(
                        seq,
                        kind,
                        |l| l.record_terminal_evidence(seq, status, filled, at),
                        |n| n.record_terminal_evidence(seq, status, filled, at),
                    );
                }
            }
            74..=80 => {
                let mut snap = self.snapshot(rng, seq);
                let kind = rng.below(3);
                let in_open = rng.chance(30);
                if kind == 2 && self.orders.len() > 1 && rng.chance(25) {
                    let other = &self.orders[rng.below(self.orders.len() as u64) as usize];
                    snap.order_id = other.oid.clone();
                    if rng.chance(30) {
                        snap.client_id = Some(other.cid.clone());
                    } else if rng.chance(20) {
                        snap.client_id = None;
                    }
                }
                self.count(
                    "evaluate_reconciliation",
                    format!("seq={seq} kind={kind} in_open={in_open} {snap:?}"),
                );
                let direct = match kind {
                    0 => DirectLookup::Skipped,
                    1 => DirectLookup::NotFound,
                    _ => DirectLookup::Found(&snap),
                };
                let direct_conflict = self.reconcile_conflicts_with_new(seq, &direct, in_open);
                if direct_conflict {
                    self.stats.stricter_conflict += 1;
                    self.assert_conflict_held(seq, |oms| {
                        matches!(
                            oms.evaluate_reconciliation(seq, direct, in_open),
                            ReconcileOrderAction::Unresolved { .. }
                        )
                    });
                } else {
                    self.both(
                        seq,
                        "evaluate_reconciliation",
                        |l| l.evaluate_reconciliation(seq, direct, in_open),
                        |n| n.evaluate_reconciliation(seq, direct, in_open),
                    );
                }
            }
            81..=83 => {
                let snap = self.snapshot(rng, seq);
                let found = rng.chance(60);
                self.count(
                    "evaluate_history",
                    format!("seq={seq} found={found} {snap:?}"),
                );
                let lookup = if found {
                    HistoryLookup::Found(&snap)
                } else {
                    HistoryLookup::NotFound
                };
                if found && self.snapshot_conflicts_with_new(seq, &snap) {
                    self.stats.stricter_conflict += 1;
                    self.assert_conflict_held(seq, |oms| {
                        matches!(
                            oms.evaluate_history(seq, lookup),
                            ReconcileOrderAction::Unresolved { .. }
                        )
                    });
                } else {
                    self.both(
                        seq,
                        "evaluate_history",
                        |l| l.evaluate_history(seq, lookup),
                        |n| n.evaluate_history(seq, lookup),
                    );
                }
            }
            84..=85 => {
                self.count("reconcile_no_change", format!("seq={seq}"));
                self.both(
                    seq,
                    "record_reconcile_no_change",
                    |l| l.record_reconcile_no_change(seq, now),
                    |n| n.record_reconcile_no_change(seq, now),
                );
            }
            86..=87 => {
                self.count("unresolved_round", format!("seq={seq}"));
                self.both(
                    seq,
                    "record_unresolved_round",
                    |l| l.record_unresolved_round(seq, now),
                    |n| n.record_unresolved_round(seq, now),
                );
            }
            88..=89 => {
                self.count("unapplied_terminal_fill", format!("seq={seq}"));
                self.both(
                    seq,
                    "record_unapplied_terminal_fill",
                    |l| l.record_unapplied_terminal_fill(seq, now),
                    |n| n.record_unapplied_terminal_fill(seq, now),
                );
            }
            90..=91 => {
                self.count("defer_for_budget", format!("seq={seq}"));
                self.both(
                    seq,
                    "defer_for_budget",
                    |l| l.defer_for_budget(seq, now),
                    |n| n.defer_for_budget(seq, now),
                );
            }
            92 => {
                self.count("clear_budget_deferral", format!("seq={seq}"));
                self.both(
                    seq,
                    "clear_budget_deferral",
                    |l| l.clear_budget_deferral(seq),
                    |n| n.clear_budget_deferral(seq),
                );
            }
            93..=94 => {
                let oid = self.gen_order(seq).map_or_else(
                    || "ord-x".to_owned(),
                    |o| {
                        if rng.chance(80) {
                            o.oid.clone()
                        } else {
                            format!("{}-alt", o.oid)
                        }
                    },
                );
                self.count("set_order_id", format!("seq={seq} {oid}"));
                if self.oid_conflicts(seq, Some(&oid)) {
                    self.assert_conflict_held(seq, |oms| {
                        oms.set_order_id(seq, &oid);
                        true
                    });
                } else {
                    self.both(
                        seq,
                        "set_order_id",
                        |l| l.set_order_id(seq, &oid),
                        |n| n.set_order_id(seq, &oid),
                    );
                }
            }
            95 => {
                let (cid, oid) = self.ids_for(rng, seq);
                self.count("find_seq", format!("cid={cid:?} oid={oid:?}"));
                let lookup = self
                    .new
                    .lookup_order_identity(cid.as_deref(), oid.as_deref());
                let l = self.legacy.find_seq(cid.as_deref(), oid.as_deref());
                let n = self.new.find_seq(cid.as_deref(), oid.as_deref());
                match lookup {
                    OrderIdentityLookup::Conflict { .. }
                    | OrderIdentityLookup::RetiredConflict { .. } => {
                        self.stats.stricter_conflict += 1;
                        if n.is_some() {
                            self.fail("find_seq returned Some on identity conflict");
                        }
                    }
                    _ => {
                        // A quarantined order is only in the new tracker.
                        if !n.is_some_and(|s| self.quarantined(s)) {
                            self.compare_value("find_seq", l, n);
                        }
                    }
                }
            }
            96 => {
                self.count("remove", format!("seq={seq}"));
                if self.quarantined(seq) {
                    if self.new.remove(seq).is_none() {
                        self.fail("quarantined order missing on remove");
                    }
                    self.quarantined.remove(&seq);
                } else {
                    let l = self.legacy.remove(seq);
                    let n = self.new.remove(seq);
                    self.compare_orders("remove", l.as_ref(), n.as_ref());
                }
            }
            _ => self.drain(),
        }
    }
}

/// Run one seeded sequence. Panics with the seed, step, and event on the first mismatch.
fn run_sequence(seed: u64) -> Stats {
    let mut rng = XorShift::new(seed);
    let lot = rng.pick(&LOTS);
    let steps = 20 + rng.below(100) as usize;
    let mut h = Harness::new(seed, lot);
    for step in 0..steps {
        h.step = step;
        h.step(&mut rng);
        h.stats.steps += 1;
        h.check_state();
    }
    h.step = steps;
    h.drain();
    h.check_state();
    h.stats.sequences = 1;
    h.stats
}

#[test]
fn arcus_maker_oms_matches_legacy_tracker_on_random_sequences() {
    if let Ok(raw) = std::env::var("MAKER_OMS_DIFF_SEED") {
        let seed = u64::from_str_radix(raw.trim_start_matches("0x"), 16)
            .expect("MAKER_OMS_DIFF_SEED is a hex u64");
        let stats = run_sequence(seed);
        eprintln!("replayed seed {seed:#018x}: {stats:?}");
        return;
    }
    let mut total = Stats::default();
    for i in 0..SEQUENCES {
        total.merge(run_sequence(BASE_SEED.wrapping_add(i)));
    }
    eprintln!("maker OMS differential: {total:?}");
    assert_eq!(total.sequences, SEQUENCES);
    // Coverage floor: every event kind ran, and the special cases were actually exercised.
    for kind in [
        "submit",
        "receipt",
        "place_rejected",
        "mark_open",
        "fill",
        "keyless_fill",
        "request_cancel",
        "cancel_response",
        "venue_terminal",
        "terminal_evidence",
        "conflicting_terminal",
        "conflicting_terminal_evidence",
        "evaluate_reconciliation",
        "evaluate_history",
        "reconcile_no_change",
        "unresolved_round",
        "unapplied_terminal_fill",
        "defer_for_budget",
        "clear_budget_deferral",
        "set_order_id",
        "find_seq",
        "remove",
        "drain_all",
    ] {
        assert!(
            total.events.get(kind).copied().unwrap_or(0) > 100,
            "event {kind} barely exercised: {total:?}"
        );
    }
    assert!(total.released > 10_000, "{total:?}");
    assert!(total.duplicate_fills > 1_000, "{total:?}");
    assert!(total.unmatched_fills > 1_000, "{total:?}");
    assert!(total.stricter_unknown_total > 0, "{total:?}");
    assert!(total.stricter_conflict > 0, "{total:?}");
    assert!(total.order_not_found_non_pending_cancel > 0, "{total:?}");
}

#[test]
fn f64_boundary_conversion_recovers_venue_decimals_and_rejects_non_finite() {
    let d = |v: f64| maker_oms_decimal_from_f64(v).expect("finite");
    // `lots * lot_size` artefacts recover the venue decimal exactly.
    assert_eq!(d(3.0 * 0.01), Decimal::new(3, 2));
    assert_eq!(d(0.1 + 0.2), Decimal::new(3, 1));
    assert_eq!(d(7.0 * 0.07), Decimal::new(49, 2));
    assert_eq!(d(99.98), Decimal::new(9998, 2));
    assert_eq!(d(123.456_789), Decimal::new(123_456_789, 6));
    assert_eq!(d(0.0), Decimal::ZERO);
    assert_eq!(d(-0.5), Decimal::new(-5, 1));
    assert_eq!(d(1e-9), Decimal::new(1, 9));
    // Fifteen significant digits survive unchanged.
    assert_eq!(
        d(0.123_456_789_012_345),
        Decimal::new(123_456_789_012_345, 15)
    );
    for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, 1e30, -1e30] {
        assert_eq!(maker_oms_decimal_from_f64(bad), None, "{bad}");
    }
}

/// A fully filled order whose fills are not lot multiples can leave `UnifiedOms` a
/// sub-tolerance remainder that the `f64` tracker rounds to zero. The new tracker keeps the
/// slot until venue terminal evidence covers it (a stricter difference the random sequences
/// never produce, because their fills are lot multiples).
fn submit_both(
    legacy: &mut LegacyArcusMakerOms,
    new: &mut ArcusMakerOms,
    order_seq: u64,
    side: OrderSide,
    cid: &str,
) {
    legacy.on_place_submit(LegacyPlaceSubmit {
        order_seq,
        side,
        client_id: cid.to_owned(),
        intent_id: cid.to_owned(),
        price: 100.0,
        qty: 1.0,
        now_ms: 1_000,
    });
    new.on_place_submit(MakerPlaceSubmit {
        order_seq,
        side,
        client_id: cid.to_owned(),
        intent_id: cid.to_owned(),
        price: 100.0,
        qty: 1.0,
        now_ms: 1_000,
    });
}

fn submit_maker(
    oms: &mut ArcusMakerOms,
    order_seq: u64,
    side: OrderSide,
    cid: &str,
    price: f64,
    qty: f64,
    now_ms: u64,
) {
    oms.on_place_submit(MakerPlaceSubmit {
        order_seq,
        side,
        client_id: cid.to_owned(),
        intent_id: cid.to_owned(),
        price,
        qty,
        now_ms,
    });
}

#[test]
fn dust_remainder_is_held_until_venue_terminal_covers_it() {
    let mut legacy = LegacyArcusMakerOms::new();
    let mut new = ArcusMakerOms::new();
    let cid = format_arcus_client_id(1, 3).unwrap();
    submit_both(&mut legacy, &mut new, 3, OrderSide::Buy, &cid);
    let third = 1.0 / 3.0;
    for i in 0..2 {
        let key = format!("15:ord-3:t{i}");
        assert!(legacy.on_fill_observed(Some(&cid), None, third).is_none());
        assert!(
            new.on_trade_fill_observed(&key, Some(&cid), None, third)
                .is_none()
        );
    }
    // The f64 remainder is below 1e-12, so the legacy tracker releases on the last fill.
    assert!(legacy.on_fill_observed(Some(&cid), None, third).is_some());
    // `UnifiedOms` applied 3 * 0.333333333333333 = 0.999999999999999 of 1: still reserved.
    assert!(
        new.on_trade_fill_observed("15:ord-3:t2", Some(&cid), None, third)
            .is_none()
    );
    assert!(new.reserved_qty(3).is_some_and(|r| r > Decimal::ZERO));
    // The WS `FILLED` terminal covers it within the 1e-9 relative tolerance and releases.
    let released = new
        .on_venue_terminal(3, "FILLED", None, 2_000)
        .expect("FILLED terminal releases the dust");
    assert_eq!(released.terminal_status.as_deref(), Some("filled"));
    assert!(new.is_empty());
    assert_eq!(new.total_reserved_qty(), Decimal::ZERO);
}

/// A non-`FILLED` terminal with no fill quantity is not release evidence: the order stays
/// reserved and due for reconciliation, and a lookup that reports the total releases it.
#[test]
fn terminal_without_fill_total_is_held_until_a_lookup_reports_it() {
    let mut legacy = LegacyArcusMakerOms::new();
    let mut new = ArcusMakerOms::new();
    let cid = format_arcus_client_id(1, 4).unwrap();
    submit_both(&mut legacy, &mut new, 4, OrderSide::Sell, &cid);
    legacy.on_place_receipt(4, 200, Some("ord-4".to_owned()), "OPEN");
    new.on_place_receipt(4, 200, Some("ord-4".to_owned()), "OPEN");

    // Legacy counted the unknown total as zero and released at once.
    assert!(
        legacy
            .on_venue_terminal(4, "CANCELED", None, 1_100)
            .is_some()
    );
    assert!(new.on_venue_terminal(4, "CANCELED", None, 1_100).is_none());
    assert!(new.fill_total_unknown(4));
    assert!(new.reserved_qty(4).is_some_and(|r| r == Decimal::ONE));
    assert_eq!(new.due_reconcile_seqs(1_100, true), vec![4]);

    // A `/v1/order/{id}` 404 adds no total: still held.
    assert_eq!(
        new.evaluate_reconciliation(4, DirectLookup::NotFound, false),
        ReconcileOrderAction::Terminal {
            status: "canceled".to_owned(),
            venue_filled_qty: None,
        }
    );
    new.record_terminal_evidence(4, "canceled", None, 1_200);
    assert!(new.on_venue_terminal(4, "canceled", None, 1_200).is_none());

    // The history row reports 0 filled: released.
    let row = VenueOrderSnapshot {
        order_id: "ord-4".to_owned(),
        client_id: Some(cid),
        status: "CANCELED".to_owned(),
        remaining_qty: 1.0,
        filled_qty: Some(0.0),
    };
    let ReconcileOrderAction::Terminal {
        status,
        venue_filled_qty,
    } = new.evaluate_history(4, HistoryLookup::Found(&row))
    else {
        panic!("terminal history row");
    };
    new.record_terminal_evidence(4, &status, venue_filled_qty, 1_300);
    assert!(!new.fill_total_unknown(4));
    assert!(
        new.on_venue_terminal(4, &status, venue_filled_qty, 1_300)
            .is_some()
    );
    assert!(new.is_empty());
    assert_eq!(new.total_reserved_qty(), Decimal::ZERO);
}

#[test]
fn on_place_receipt_conflicting_order_id_preserves_local_id_and_flags_reconciliation() {
    let mut oms = ArcusMakerOms::new();
    let cid_a = format_arcus_client_id(1, 10).unwrap();
    let cid_b = format_arcus_client_id(1, 11).unwrap();
    let cid_c = format_arcus_client_id(1, 12).unwrap();

    submit_maker(&mut oms, 10, OrderSide::Buy, &cid_a, 100.0, 1.0, 1_000);
    oms.on_place_receipt(10, 200, Some("ord-A".to_owned()), "OPEN");
    submit_maker(&mut oms, 11, OrderSide::Sell, &cid_b, 100.1, 2.0, 1_010);

    // Live conflict on 202 receipt: ord-A belongs to order 10.
    oms.on_place_receipt(11, 202, Some("ord-A".to_owned()), "ACK");
    let ord_b = oms.get(11).unwrap();
    assert_eq!(ord_b.order_id, None);
    assert_eq!(ord_b.state, MakerOrderState::GatewayAccepted202);
    assert!(oms.needs_reconciliation(11));
    assert_eq!(oms.due_reconcile_seqs(1_020, true), vec![11]);
    assert_eq!(oms.find_seq(Some(&cid_a), Some("ord-A")), Some(10));

    // Live conflict on 200 OPEN receipt when order 12 already has its own order_id keeps ord-C.
    submit_maker(&mut oms, 12, OrderSide::Buy, &cid_c, 99.9, 1.0, 1_020);
    oms.on_place_receipt(12, 202, Some("ord-C".to_owned()), "ACK");
    oms.on_place_receipt(12, 200, Some("ord-A".to_owned()), "OPEN");
    let ord_c = oms.get(12).unwrap();
    assert_eq!(ord_c.order_id.as_deref(), Some("ord-C"));
    assert_eq!(ord_c.state, MakerOrderState::Open);
    assert!(oms.needs_reconciliation(12));

    // Retire order 10 cleanly, then send ord-A in a receipt for order 11 (retired conflict).
    assert!(
        oms.on_trade_fill_observed("15:ord-A:t1", Some(&cid_a), Some("ord-A"), 1.0)
            .is_some()
    );
    oms.on_place_receipt(11, 200, Some("ord-A".to_owned()), "OPEN");
    let ord_b = oms.get(11).unwrap();
    assert_eq!(ord_b.order_id, None);
    assert_eq!(ord_b.state, MakerOrderState::Open);
    assert!(oms.needs_reconciliation(11));
}

#[test]
fn evaluate_reconciliation_conflicting_order_id_refuses_mutation_and_keeps_conflict_flag() {
    let mut oms = ArcusMakerOms::new();
    let cid_a = format_arcus_client_id(1, 20).unwrap();
    let cid_b = format_arcus_client_id(1, 21).unwrap();

    submit_maker(&mut oms, 20, OrderSide::Buy, &cid_a, 100.0, 1.0, 1_000);
    oms.on_place_receipt(20, 200, Some("ord-A".to_owned()), "OPEN");

    submit_maker(&mut oms, 21, OrderSide::Sell, &cid_b, 100.1, 2.0, 1_010);
    oms.on_place_receipt(21, 202, None, "ACK");

    // cid_consistent is true (client_id matches B), but order_id belongs to A (live).
    for status in ["OPEN", "CANCELED", "ACK"] {
        let snap = VenueOrderSnapshot {
            order_id: "ord-A".to_owned(),
            client_id: Some(cid_b.clone()),
            status: status.to_owned(),
            remaining_qty: 2.0,
            filled_qty: Some(0.0),
        };
        assert!(matches!(
            oms.evaluate_reconciliation(21, DirectLookup::Found(&snap), status == "OPEN"),
            ReconcileOrderAction::Unresolved { .. }
        ));
        let ord_b = oms.get(21).unwrap();
        assert_eq!(ord_b.order_id, None);
        assert_eq!(ord_b.state, MakerOrderState::GatewayAccepted202);
        assert!(oms.needs_reconciliation(21));
    }

    // Retire order 20 and verify DirectLookup::Found with retired ord-A still keeps conflict flag.
    assert!(
        oms.on_trade_fill_observed("15:ord-A:t1", Some(&cid_a), Some("ord-A"), 1.0)
            .is_some()
    );
    let retired_snap = VenueOrderSnapshot {
        order_id: "ord-A".to_owned(),
        client_id: Some(cid_b.clone()),
        status: "OPEN".to_owned(),
        remaining_qty: 2.0,
        filled_qty: Some(0.0),
    };
    assert!(matches!(
        oms.evaluate_reconciliation(21, DirectLookup::Found(&retired_snap), true),
        ReconcileOrderAction::Unresolved { .. }
    ));
    assert_eq!(oms.get(21).unwrap().order_id, None);
    assert_eq!(
        oms.get(21).unwrap().state,
        MakerOrderState::GatewayAccepted202
    );
    assert!(oms.needs_reconciliation(21));

    // Neither binding the retired ID nor unscoped open-list presence can clear the conflict.
    oms.set_order_id(21, "ord-A");
    assert_eq!(oms.get(21).unwrap().order_id, None);
    assert!(matches!(
        oms.evaluate_reconciliation(21, DirectLookup::Skipped, true),
        ReconcileOrderAction::Unresolved { .. }
    ));
    assert_eq!(
        oms.get(21).unwrap().state,
        MakerOrderState::GatewayAccepted202
    );
    assert!(oms.needs_reconciliation(21));

    // Genuine non-conflicting snapshot for B resolves normally and clears reconcile_conflicts.
    let valid_snap = VenueOrderSnapshot {
        order_id: "ord-B".to_owned(),
        client_id: Some(cid_b),
        status: "OPEN".to_owned(),
        remaining_qty: 2.0,
        filled_qty: Some(0.0),
    };
    assert_eq!(
        oms.evaluate_reconciliation(21, DirectLookup::Found(&valid_snap), true),
        ReconcileOrderAction::NoChange
    );
    assert_eq!(oms.get(21).unwrap().state, MakerOrderState::Open);
    assert!(!oms.needs_reconciliation(21));
}

#[test]
fn on_cancel_response_order_not_found_from_open_and_202_aligns_with_oms() {
    let mut oms = ArcusMakerOms::new();

    // 1. From PendingCreate
    let cid_1 = format_arcus_client_id(1, 30).unwrap();
    submit_maker(&mut oms, 30, OrderSide::Buy, &cid_1, 100.0, 1.0, 1_000);
    oms.on_cancel_response(30, &CancelRpcOutcome::OrderNotFound, 1_010);
    assert_eq!(oms.get(30).unwrap().state, MakerOrderState::PendingCreate);
    assert_eq!(oms.reserved_qty(30), Some(Decimal::ONE));

    // 2. From GatewayAccepted202
    let cid_2 = format_arcus_client_id(1, 31).unwrap();
    submit_maker(&mut oms, 31, OrderSide::Buy, &cid_2, 100.0, 1.5, 1_020);
    oms.on_place_receipt(31, 202, Some("ord-31".to_owned()), "ACK");
    assert_eq!(
        oms.get(31).unwrap().state,
        MakerOrderState::GatewayAccepted202
    );
    oms.on_cancel_response(31, &CancelRpcOutcome::OrderNotFound, 1_030);
    assert_eq!(
        oms.get(31).unwrap().state,
        MakerOrderState::GatewayAccepted202
    );
    assert_eq!(oms.reserved_qty(31), Some(Decimal::new(15, 1)));

    // 3. From Open
    let cid_3 = format_arcus_client_id(1, 32).unwrap();
    submit_maker(&mut oms, 32, OrderSide::Sell, &cid_3, 100.2, 2.0, 1_040);
    oms.on_place_receipt(32, 200, Some("ord-32".to_owned()), "OPEN");
    assert_eq!(oms.get(32).unwrap().state, MakerOrderState::Open);
    oms.on_cancel_response(32, &CancelRpcOutcome::OrderNotFound, 1_050);
    assert_eq!(oms.get(32).unwrap().state, MakerOrderState::Open);
    assert_eq!(oms.reserved_qty(32), Some(Decimal::TWO));

    // 4. From PendingCancel -> accepted cleanly by UnifiedOms, stays PendingCancel.
    oms.request_cancel(32, 1_060);
    oms.on_cancel_response(32, &CancelRpcOutcome::OrderNotFound, 1_070);
    assert_eq!(oms.get(32).unwrap().state, MakerOrderState::PendingCancel);
    assert_eq!(oms.reserved_qty(32), Some(Decimal::TWO));
}
