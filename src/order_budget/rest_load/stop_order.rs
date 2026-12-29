//! Shutdown submission scope. The safety latch is independent of diagnostic
//! correlation, which copies AE41 stamps from the actual meter call only.
use super::egress::{self, Attempt, Kind};
use parking_lot::Mutex;
use rust_decimal::Decimal;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

tokio::task_local! {
    // Scoped to polling one shutdown submission or its identified recovery.
    // Never attached to sweeps, history scans or ordinary dispatches.
    static SUBMIT: Arc<Trace>;
    // Survives cancellation of the HTTP future, even with no journal or meters.
    static ARCUS_LIMITED: Arc<AtomicBool>;
}

pub(super) fn arcus_limited() {
    let _ = ARCUS_LIMITED.try_with(|limited| limited.store(true, Ordering::Release));
}

#[repr(u8)]
#[derive(Clone, Copy)]
pub(crate) enum ReceiptGap {
    Unknown = 2,
    Deadline = 3,
    // A rate-limit signal in a reason is not an independently observed HTTP 429.
    Limited = 4,
}

enum Stage {
    BeforeJournal,
    Armed,
    Linked(Attempt),
    AwaitingLookup(Attempt),
    Closed,
}

struct Trace {
    slot: u8,
    hedge: bool,
    kind: Kind,
    stage: Mutex<Stage>,
    arcus_receipt: std::sync::OnceLock<ReceiptTag>,
}

pub(crate) struct StopOrderTrace {
    trace: Option<Arc<Trace>>,
    arcus_limited: Option<Arc<AtomicBool>>,
}

impl StopOrderTrace {
    pub(crate) fn new(slot: Option<u8>, hedge: bool, arcus: bool) -> Self {
        Self {
            arcus_limited: arcus.then(|| Arc::new(AtomicBool::new(false))),
            trace: slot
                .filter(|&slot| slot < 38 && egress::orders_enabled())
                .map(|slot| {
                    Arc::new(Trace {
                        slot,
                        hedge,
                        kind: if arcus {
                            Kind::ArcusOrderPool
                        } else {
                            Kind::HlAction
                        },
                        stage: Mutex::new(Stage::BeforeJournal),
                        arcus_receipt: std::sync::OnceLock::new(),
                    })
                }),
        }
    }

    pub(crate) async fn scope<F: Future>(&self, submit: F) -> F::Output {
        let run = async {
            match &self.trace {
                Some(trace) => SUBMIT.scope(trace.clone(), submit).await,
                None => submit.await,
            }
        };
        match &self.arcus_limited {
            Some(limited) => ARCUS_LIMITED.scope(limited.clone(), run).await,
            None => run.await,
        }
    }

    pub(crate) fn saw_arcus_limit(&self) -> bool {
        self.arcus_limited
            .as_ref()
            .is_some_and(|flag| flag.load(Ordering::Acquire))
    }

    /// Keep the lookup's transport latch separate. A previously verified
    /// placement may identify a GET, but never a historical list query.
    /// The actual request must still match the private account/order tag.
    pub(crate) fn recovery_latch(&self, has_order_id: bool) -> Self {
        let mut lookup = Self::new(None, false, self.arcus_limited.is_some());
        if has_order_id && !self.saw_arcus_limit() {
            lookup.trace = self
                .trace
                .as_ref()
                .filter(|t| {
                    t.arcus_receipt.get().is_some()
                        && matches!(*t.stage.lock(), Stage::AwaitingLookup(_))
                })
                .cloned();
        }
        lookup
    }

    /// Called only after durable pending intent and the final pre-send guard.
    pub(crate) fn arm(&self) {
        if let Some(trace) = &self.trace {
            let mut stage = trace.stage.lock();
            *stage = if matches!(*stage, Stage::BeforeJournal) {
                Stage::Armed
            } else {
                Stage::Closed
            };
        }
    }

    pub(crate) fn gap(&self, gap: ReceiptGap) {
        let Some(trace) = &self.trace else { return };
        let mut stage = trace.stage.lock();
        if let Stage::Linked(attempt) = std::mem::replace(&mut *stage, Stage::Closed)
            && trace.emit(attempt, gap as u8, (0, 0))
            && !matches!(gap, ReceiptGap::Limited)
        {
            *stage = Stage::AwaitingLookup(attempt);
        }
    }

    /// After a validated, durably journaled terminal. A recovered terminal
    /// still needs an independent inventory check before a dependent write.
    pub(crate) fn terminal(&self, requested: Decimal, filled: Decimal, recovered: bool) {
        let Some(trace) = &self.trace else { return };
        let previous = std::mem::replace(&mut *trace.stage.lock(), Stage::Closed);
        let (attempt, phase) = match (previous, recovered) {
            (Stage::Linked(attempt), false) => (attempt, 5),
            (Stage::AwaitingLookup(attempt), true) => (attempt, 6),
            _ => return,
        };
        if let Some(parts) = normalized_parts(requested, filled) {
            trace.emit(attempt, phase, parts);
        }
    }
}

/// Multiple candidate actions or a dropped AE41 invalidate the association.
/// Never attach a later terminal to an arbitrary first or last attempt.
pub(super) fn placement(attempt: Option<Attempt>) {
    let _ = SUBMIT.try_with(|trace| {
        let mut stage = trace.stage.lock();
        let previous = std::mem::replace(&mut *stage, Stage::Closed);
        if matches!(previous, Stage::Armed)
            && let Some(attempt) = attempt
            && attempt.kind == trace.kind
            && trace.emit(attempt, 1, (0, 0))
        {
            *stage = Stage::Linked(attempt);
        }
    });
}

// An ephemeral equality check scoped to this submission. Never persist or
// transmit the key, tag, account, or identifier, even in a debug message.
struct ReceiptTag(std::hash::RandomState, u64);

fn linked_arcus<T>(receipt: bool, f: impl FnOnce(&Trace, Attempt) -> Option<T>) -> Option<T> {
    SUBMIT
        .try_with(|trace| {
            let parent = match *trace.stage.try_lock()? {
                Stage::Linked(attempt) => attempt,
                Stage::AwaitingLookup(attempt) if receipt => attempt,
                _ => return None,
            };
            (parent.kind == Kind::ArcusOrderPool).then_some(())?;
            f(trace, parent)
        })
        .ok()
        .flatten()
}

pub(super) fn arcus_binding(
    attempt: Attempt,
    lookup: Option<(&str, u8, &str)>,
) -> Option<(u64, u8, u8)> {
    use std::hash::BuildHasher;
    linked_arcus(lookup.is_some(), |trace, parent| {
        if let Some(identity) = lookup {
            let tag = trace.arcus_receipt.get()?;
            if attempt.kind != Kind::ArcusRead
                || attempt.seq <= parent.seq
                || attempt.ns < parent.ns
                || tag.0.hash_one(identity) != tag.1
            {
                return None;
            }
        } else if attempt.kind != parent.kind
            || attempt.seq != parent.seq
            || attempt.ns != parent.ns
        {
            return None;
        }
        Some((parent.seq, trace.slot, trace.hedge.into()))
    })
}

pub(super) fn confirm_arcus_receipt(attempt: Attempt, identity: (&str, u8, &str)) {
    use std::hash::BuildHasher;
    let _ = linked_arcus(false, |trace, parent| {
        if attempt.seq != parent.seq || attempt.ns != parent.ns || attempt.kind != parent.kind {
            return None;
        }
        let key = std::hash::RandomState::new();
        let tag = key.hash_one(identity);
        trace.arcus_receipt.set(ReceiptTag(key, tag)).ok()
    });
}

impl Trace {
    fn emit(&self, attempt: Attempt, phase: u8, parts: (u64, u64)) -> bool {
        let Some(now) = egress::monotonic_ns().filter(|&ns| ns >= attempt.ns) else {
            return false;
        };
        let mut frame = [0u8; 48];
        frame[..4].copy_from_slice(b"AE43");
        frame[4..12].copy_from_slice(&attempt.seq.to_be_bytes());
        frame[12..20].copy_from_slice(&attempt.ns.to_be_bytes());
        frame[20..28].copy_from_slice(&now.to_be_bytes());
        frame[28..32].copy_from_slice(&[attempt.kind as u8, self.slot, self.hedge.into(), phase]);
        frame[32..40].copy_from_slice(&parts.0.to_be_bytes());
        frame[40..48].copy_from_slice(&parts.1.to_be_bytes());
        egress::send_order_event(&frame)
    }
}

/// Exact, reduced requested/filled parts for ONE order. Different orders have
/// unrelated scales. Only an independent common-scale witness can close a chain.
fn normalized_parts(requested: Decimal, filled: Decimal) -> Option<(u64, u64)> {
    if requested <= Decimal::ZERO || filled < Decimal::ZERO || filled > requested {
        return None;
    }
    let scale = requested.scale().max(filled.scale());
    let units = |qty: Decimal| {
        qty.mantissa()
            .unsigned_abs()
            .checked_mul(10_u128.pow(scale - qty.scale()))
    };
    let (qty, fill) = (units(requested)?, units(filled)?);
    let (mut divisor, mut remainder) = (qty, fill);
    while remainder != 0 {
        (divisor, remainder) = (remainder, divisor % remainder);
    }
    Some((
        (qty / divisor).try_into().ok()?,
        (fill / divisor).try_into().ok()?,
    ))
}
