//! Envelope for **incremental** shutdown proof traffic. Initial and final
//! cancel/account sweeps, normal books and writes keep their existing paths.
//! These counters never assume a venue's shared IP bucket is full.
use crate::exchanges::arcus::history::STOP_HISTORY_PAGES;
use crate::order_budget::{
    ARCUS_IP_WEIGHT_ACCOUNT, ARCUS_IP_WEIGHT_OPEN_ORDERS_MAX, ARCUS_IP_WEIGHT_ORDER,
    ARCUS_IP_WEIGHT_ORDERS_MAX, ARCUS_IP_WEIGHT_POSITIONS,
};
use crate::runtime::venue_port::{VenueKind, looks_like_rate_limit, verification_error};
use anyhow::{Result, bail, ensure};
use std::time::{Duration, Instant};

const TOTAL: Duration = Duration::from_secs(3);
const PER_SLOT: Duration = Duration::from_millis(1500);

// At most half of either nominal IP allowance for additional proof reads in
// this stop. Do not count refill or reuse these shares for primary trading.
// See Arcus read weights in order_budget and HL's rate-limits-and-user-limits:
// orderStatus/clearinghouseState/l2Book = 2, openOrders = 20. All DEXes share IP.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Reads {
    hl: u32,
    arcus: u32,
}
impl Reads {
    const LIMIT: Self = Self {
        hl: 600,
        arcus: 750,
    };
    fn venue(v: VenueKind, hl: u32, arcus: u32) -> Result<Self> {
        if v.is_hyperliquid_family() {
            Ok(Self { hl, arcus: 0 })
        } else if v == VenueKind::Arcus {
            Ok(Self { hl: 0, arcus })
        } else {
            bail!("shutdown recovery has no bounded read contract")
        }
    }
    fn plus(self, other: Self) -> Self {
        Self {
            hl: self.hl.saturating_add(other.hl),
            arcus: self.arcus.saturating_add(other.arcus),
        }
    }
    pub(super) fn lookup(v: VenueKind, known_oid: bool) -> Result<Self> {
        // Direct GET can retry once. Stop history bypasses connection retries.
        let arcus = if known_oid {
            2 * ARCUS_IP_WEIGHT_ORDER
        } else {
            STOP_HISTORY_PAGES * ARCUS_IP_WEIGHT_ORDERS_MAX
        };
        Self::venue(v, 2, arcus)
    }
    pub(super) fn reprice(v: VenueKind) -> Result<Self> {
        // Arcus BBO GET weight 2 with at most one connection retry. Local
        // token-bucket waits do not call the venue. Charge even on SHM hits.
        Self::venue(v, 2, 2 * 2)
    }
    fn inventory(v: VenueKind) -> Result<Self> {
        Self::venue(
            v,
            2 + 20,
            2 * (ARCUS_IP_WEIGHT_ACCOUNT
                + ARCUS_IP_WEIGHT_POSITIONS
                + ARCUS_IP_WEIGHT_OPEN_ORDERS_MAX),
        )
    }
    pub(super) fn round(p: VenueKind, h: VenueKind) -> Result<Self> {
        Ok(Self::inventory(p)?.plus(Self::inventory(h)?))
    }
    fn pair(p: VenueKind, h: VenueKind) -> Result<Self> {
        let one = Self::round(p, h)?;
        let two = one.plus(one);
        Ok(Self::lookup(p, false)?
            .plus(Self::lookup(h, false)?)
            .plus(two)
            .plus(two)
            .plus(Self::reprice(h)?))
    }
    fn covers(self, cost: Self) -> bool {
        self.hl >= cost.hl && self.arcus >= cost.arcus
    }
}

/// The entire portfolio shares one stop signal, proof deadline and read pool.
/// No concurrent reservation is possible: the active slot borrows this mutably
/// through both orders. Check worst case before exposing the first leg; debit
/// only operations actually started, at their full cost even on error/timeout.
pub(crate) struct ShutdownBudget {
    pub(crate) write_until: Instant,
    pub(crate) verify_until: Instant,
    remaining: Duration,
    reads: Reads,
    other_rate_limited: Vec<VenueKind>,
    pub(crate) last_fence: Option<Instant>,
    #[cfg(test)]
    recent_override: Option<(u32, u32)>,
}
impl ShutdownBudget {
    // Core and both HIP-3 DEXes (including list + account) plus unified spot.
    const HL_SWEEP_RESERVE: u32 = 3 * (20 + 22) + 2;
    // Arcus final cancel list + account + positions (each can retry once).
    const ARCUS_SWEEP_RESERVE: u32 = 2
        * (2 * ARCUS_IP_WEIGHT_OPEN_ORDERS_MAX
            + ARCUS_IP_WEIGHT_ACCOUNT
            + ARCUS_IP_WEIGHT_POSITIONS);

    /// A separate admission check on actual adapter traffic. The per-stop
    /// proof cap alone could spend the same quota as a recent account sweep.
    /// Leave room for the final shared cancel list, account verification and
    /// the current pair's ordinary dispatch before spending recovery weight.
    fn fits_recent(cost: Reads, (hl, arcus): (u32, u32)) -> bool {
        // Keep the original reserve for two HL actions and twelve Arcus
        // reads per leg, even with six single-attempt reduction polls.
        const HL_FINISH: u32 = ShutdownBudget::HL_SWEEP_RESERVE + 2;
        const ARCUS_FINISH: u32 =
            ShutdownBudget::ARCUS_SWEEP_RESERVE + 2 * 6 * 2 * ARCUS_IP_WEIGHT_ORDER;
        (cost.hl == 0 || hl.saturating_add(cost.hl) <= 1200 - HL_FINISH)
            && (cost.arcus == 0 || arcus.saturating_add(cost.arcus) <= 1500 - ARCUS_FINISH)
    }

    /// Guard every live proof probe (including single-leg and excess-only
    /// reductions that bypass `admit_pair`) from spending the final sweep reserve.
    fn fits_recent_probe(cost: Reads, (hl, arcus): (u32, u32)) -> bool {
        (cost.hl == 0 || hl.saturating_add(cost.hl) <= 1200 - Self::HL_SWEEP_RESERVE)
            && (cost.arcus == 0
                || arcus.saturating_add(cost.arcus) <= 1500 - Self::ARCUS_SWEEP_RESERVE)
    }

    fn recent_load(&self) -> (u32, u32) {
        #[cfg(test)]
        if let Some(load) = self.recent_override {
            return load;
        }
        crate::order_budget::rest_load::recent()
    }

    #[cfg(test)]
    pub(crate) fn set_recent_load(&mut self, load: (u32, u32)) {
        self.recent_override = Some(load);
    }

    pub(crate) fn mono_now() -> Instant {
        if tokio::runtime::Handle::try_current().is_ok() {
            tokio::time::Instant::now().into_std()
        } else {
            Instant::now()
        }
    }

    pub(crate) fn new(start: Instant) -> Self {
        Self {
            write_until: start + Duration::from_secs(30),
            verify_until: start + Duration::from_secs(40),
            remaining: TOTAL,
            reads: Reads::LIMIT,
            other_rate_limited: Vec::new(),
            last_fence: None,
            #[cfg(test)]
            recent_override: None,
        }
    }
    pub(super) fn begin_slot(&self) -> Duration {
        self.remaining.min(PER_SLOT)
    }
    pub(super) fn admit_pair(&self, p: VenueKind, h: VenueKind) -> Result<()> {
        ensure!(
            self.write_until.saturating_duration_since(Self::mono_now()) >= Duration::from_secs(3)
                && self.remaining >= PER_SLOT,
            "insufficient shutdown time for paired reduction"
        );
        let cost = Reads::pair(p, h)?;
        ensure!(
            self.reads.covers(cost),
            "insufficient shutdown read budget for paired reduction"
        );
        ensure!(
            Self::fits_recent(cost, self.recent_load()),
            "insufficient recent REST headroom for paired reduction"
        );
        Ok(())
    }
    // A fast but inconclusive reply must not cause an unbounded sequence of
    // unverified primary trades. Keep the unused portion of its allowance
    // committed. A successfully verified slot only costs the elapsed time.
    pub(super) fn leave_unresolved(&mut self, unused: Duration) {
        self.remaining = self.remaining.saturating_sub(unused);
    }
    pub(crate) fn rate_limited(&mut self, venue: VenueKind) {
        if venue.is_hyperliquid_family() {
            self.reads.hl = 0;
        } else if venue == VenueKind::Arcus {
            self.reads.arcus = 0;
        } else if !self.other_rate_limited.contains(&venue) {
            self.other_rate_limited.push(venue);
        }
    }
    pub(crate) fn is_rate_limited(&self, venue: VenueKind) -> bool {
        if venue.is_hyperliquid_family() {
            self.reads.hl == 0
        } else if venue == VenueKind::Arcus {
            self.reads.arcus == 0
        } else {
            self.other_rate_limited.contains(&venue)
        }
    }
    /// Check each independent result before propagating *either* error.
    pub(super) fn checked_read<T>(&mut self, venue: VenueKind, result: Result<T>) -> Result<T> {
        result.map_err(|err| {
            let detail = verification_error(&err);
            if looks_like_rate_limit(&detail) {
                self.rate_limited(venue);
            }
            anyhow::Error::msg(detail)
        })
    }
    pub(super) async fn probe<T>(
        &mut self,
        slot: &mut Duration,
        cost: Reads,
        work: impl Future<Output = Result<T>>,
    ) -> Result<T> {
        let start = Self::mono_now();
        let limit = self.write_until.min(start + (*slot).min(self.remaining));
        ensure!(start < limit, "shutdown proof budget exhausted");
        ensure!(self.reads.covers(cost), "shutdown read budget exhausted");
        ensure!(
            Self::fits_recent_probe(cost, self.recent_load()),
            "insufficient recent REST headroom for shutdown proof"
        );
        self.reads.hl -= cost.hl;
        self.reads.arcus -= cost.arcus;
        let result = tokio::time::timeout_at(limit.into(), work).await;
        let elapsed = Self::mono_now().saturating_duration_since(start);
        self.remaining = self.remaining.saturating_sub(elapsed);
        *slot = slot.saturating_sub(elapsed);
        if let Ok(Err(err)) = &result
            && looks_like_rate_limit(&verification_error(err))
        {
            // Never retry a proof on a rate limited endpoint.
            if cost.hl > 0 {
                self.reads.hl = 0
            }
            if cost.arcus > 0 {
                self.reads.arcus = 0
            }
        }
        ensure!(Self::mono_now() < limit, "shutdown proof deadline");
        result
            .map_err(|_| anyhow::anyhow!("shutdown proof timeout"))?
            .map_err(|err| anyhow::Error::msg(verification_error(&err)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    // Replay the review's weight assumptions against the actual admission/probe paths.
    // No refill, elapsed network time or unrelated traffic is inferred from this model.
    async fn admitted_slots(
        polls: u32,
        fault: usize,
        primary: bool,
        known: bool,
        rounds: Option<usize>,
        mut recent: (u32, u32),
    ) -> usize {
        use VenueKind::*;
        let mut budget = ShutdownBudget::new(Instant::now());
        let mut count = 0;
        for i in 0..38 {
            let (p, h) = if i < 15 {
                (TradeXyz, Entropy)
            } else {
                (Arcus, TradeXyz)
            };
            budget.set_recent_load(recent);
            if budget.admit_pair(p, h).is_err() {
                continue;
            }
            count += 1;
            recent.0 += if i < 15 { 2 } else { 1 };
            if i >= 15 {
                recent.1 += polls * ARCUS_IP_WEIGHT_ORDER;
            }
            if i != fault {
                continue;
            }
            let venue = if primary { p } else { h };
            let Some(rounds) = rounds else {
                budget.rate_limited(venue);
                continue;
            };
            let mut slot = budget.begin_slot();
            let mut costs = vec![Reads::lookup(venue, known).unwrap()];
            for _ in 0..rounds {
                costs.push(Reads::round(p, h).unwrap());
            }
            if primary && rounds > 0 {
                costs.push(Reads::reprice(h).unwrap());
            }
            for cost in costs {
                budget.set_recent_load(recent);
                budget
                    .probe(&mut slot, cost, async { Ok(()) })
                    .await
                    .unwrap();
                recent.0 += cost.hl;
                recent.1 += cost.arcus;
            }
            if rounds == 0 {
                budget.leave_unresolved(slot);
            }
        }
        count
    }

    #[tokio::test]
    async fn shared_ip_pressure_matrix_counts_admissions_only() {
        for (polls, expected) in [(1, (456, 38)), (6, (346, 30)), (12, (0, 23))] {
            assert_eq!(matrix(polls, (698, 444)).await, expected, "polls={polls}");
        }
    }

    async fn matrix(polls: u32, recent: (u32, u32)) -> (usize, usize) {
        let (mut full, mut min_slots) = (0, 38);
        for i in 0..38 {
            for primary in [true, false] {
                if polls == 1 {
                    assert_eq!(
                        admitted_slots(polls, i, primary, false, None, recent).await,
                        i + 1
                    );
                }
                for known in [true, false] {
                    for rounds in 0..=2 {
                        let slots =
                            admitted_slots(polls, i, primary, known, Some(rounds), recent).await;
                        full += usize::from(slots == 38);
                        min_slots = min_slots.min(slots);
                    }
                }
            }
        }
        (full, min_slots)
    }

    #[tokio::test]
    async fn spread_history_pressure_preserves_full_terminal_reserves() {
        // Inclusive 60 s window. HL: six RWA plus one crypto request.
        // Arcus: four RWA plus one crypto slot including markets requests.
        // Charge the more expensive 21-unit history rate for all five slots.
        // Background only, then a complete initial cancel and account sweep.
        let background = (18 + 7 * 21, 6 + 5 * 21);
        let with_sweep = (
            background.0 + ShutdownBudget::HL_SWEEP_RESERVE,
            background.1 + ShutdownBudget::ARCUS_SWEEP_RESERVE,
        );
        // Compare the legacy burst with the identical initial sweep,
        // upper history charge and six receipt polls per Arcus leg.
        let burst_with_sweep = (
            18 + 28 * 21 + ShutdownBudget::HL_SWEEP_RESERVE,
            6 + 2 * 20 + 21 * 21 + ShutdownBudget::ARCUS_SWEEP_RESERVE,
        );
        let (full, min) = matrix(6, burst_with_sweep).await;
        eprintln!("spread reference={burst_with_sweep:?} polls=6 full={full}/456 min_slots={min}");
        assert_eq!(full, 0);
        for recent in [background, with_sweep] {
            for polls in [1, 6, 12] {
                let (full, min) = matrix(polls, recent).await;
                eprintln!("spread recent={recent:?} polls={polls} full={full}/456 min_slots={min}");
                if polls <= 6 {
                    assert_eq!((full, min), (456, 38));
                }
                if recent == with_sweep && polls == 12 {
                    assert!(full < 456 && min < 38);
                }
            }
        }
        // Extra Arcus traffic over the spread background and initial sweep.
        // Exercise both sides of the boundary without spending the final reserve.
        let extra = |weight| (with_sweep.0, with_sweep.1 + weight);
        assert_eq!(matrix(6, extra(73)).await, (456, 38));
        let (full, min) = matrix(6, extra(74)).await;
        assert!(full < 456 && min < 38);
    }

    #[tokio::test]
    async fn funding_burst_pressure_is_not_a_flat_proof() {
        // Hypothetical one-minute funding bursts. Neither model assumes
        // account traffic is idle outside this interval or certifies E4.
        for price in [20, 21] {
            let recent = (18 + 28 * price, 46 + 21 * 21);
            let mut previous = (456, 38);
            for polls in [1, 6, 12] {
                let (full, min) = matrix(polls, recent).await;
                eprintln!(
                    "modeled funding_price={price} polls={polls} full={full}/456 min_slots={min}"
                );
                assert!(full <= previous.0 && min <= previous.1);
                if polls == 12 {
                    assert!(full < 456 && min < 38);
                }
                previous = (full, min);
            }
        }
    }

    #[test]
    fn stop_capacity_accounts_for_recent_sweeps_and_terminal_reads() {
        use VenueKind::*;
        let both = Reads::pair(TradeXyz, Entropy).unwrap();
        assert!(ShutdownBudget::fits_recent(both, (888, 1500)));
        assert!(!ShutdownBudget::fits_recent(both, (889, 0)));
        let cross = Reads::pair(Arcus, TradeXyz).unwrap();
        assert_eq!(cross.arcus, 422);
        assert!(ShutdownBudget::fits_recent(cross, (978, 862)));
        assert!(!ShutdownBudget::fits_recent(cross, (979, 862)));
        assert!(!ShutdownBudget::fits_recent(cross, (978, 863)));
        assert!(!ShutdownBudget::fits_recent(cross, (0, u32::MAX)));
    }
    #[test]
    fn probe_recent_load_preserves_final_sweep_reserve() {
        let hl = Reads { hl: 1, arcus: 0 };
        let arcus = Reads { hl: 0, arcus: 1 };
        assert!(ShutdownBudget::fits_recent_probe(hl, (1071, 1500)));
        assert!(!ShutdownBudget::fits_recent_probe(hl, (1072, 0)));
        assert!(ShutdownBudget::fits_recent_probe(arcus, (1200, 1331)));
        assert!(!ShutdownBudget::fits_recent_probe(arcus, (0, 1332)));
        assert!(!ShutdownBudget::fits_recent_probe(hl, (u32::MAX, 0)));
        assert!(!ShutdownBudget::fits_recent_probe(arcus, (0, u32::MAX)));
    }
    #[tokio::test]
    async fn timeout_charges_other_slots_and_reserves_verification_time() {
        let mut budget = ShutdownBudget::new(Instant::now());
        assert_eq!(
            budget.verify_until.duration_since(budget.write_until),
            Duration::from_secs(10)
        );
        assert_eq!(budget.begin_slot(), Duration::from_millis(1500));
        budget.remaining = Duration::from_millis(5);
        let mut allowance = budget.begin_slot();
        assert!(
            budget
                .probe::<()>(&mut allowance, Reads::default(), std::future::pending())
                .await
                .is_err()
        );
        assert!(budget.begin_slot().is_zero());
        assert!(
            budget
                .probe::<()>(&mut allowance, Reads::default(), async {
                    panic!("must not poll")
                })
                .await
                .is_err()
        );
    }
}
