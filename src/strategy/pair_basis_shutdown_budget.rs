//! Envelope for **incremental** shutdown proof traffic. Initial and final
//! cancel/account sweeps, normal books and writes keep their existing paths.
//! These counters never assume a venue's shared IP bucket is full.
use crate::exchanges::arcus::history::MAX_HISTORY_PAGES;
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
        // Direct GET can retry once. History bypasses that retry and instead
        // makes up to MAX_HISTORY_PAGES inclusive, overlap-checked reads.
        let arcus = if known_oid {
            2 * ARCUS_IP_WEIGHT_ORDER
        } else {
            MAX_HISTORY_PAGES * ARCUS_IP_WEIGHT_ORDERS_MAX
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
    pub(crate) last_fence: Option<Instant>,
}
impl ShutdownBudget {
    /// A separate admission check on actual adapter traffic. The per-stop
    /// proof cap alone could spend the same quota as a recent account sweep.
    /// Leave room for the final shared cancel list, account verification and
    /// the current pair's ordinary dispatch before spending recovery weight.
    fn fits_recent(cost: Reads, (hl, arcus): (u32, u32)) -> bool {
        // Core and both HIP-3 DEXes (including list + account), unified spot,
        // and two single actions. Arcus list + account can each retry once;
        // the ordinary IOC receipt path polls up to six times per leg.
        const HL_FINISH: u32 = 3 * (20 + 22) + 2 + 2;
        const ARCUS_FINISH: u32 = 2
            * (2 * ARCUS_IP_WEIGHT_OPEN_ORDERS_MAX
                + ARCUS_IP_WEIGHT_ACCOUNT
                + ARCUS_IP_WEIGHT_POSITIONS)
            + 2 * 6 * 2 * ARCUS_IP_WEIGHT_ORDER;
        (cost.hl == 0 || hl.saturating_add(cost.hl) <= 1200 - HL_FINISH)
            && (cost.arcus == 0 || arcus.saturating_add(cost.arcus) <= 1500 - ARCUS_FINISH)
    }

    pub(crate) fn new(start: Instant) -> Self {
        Self {
            write_until: start + Duration::from_secs(30),
            verify_until: start + Duration::from_secs(40),
            remaining: TOTAL,
            reads: Reads::LIMIT,
            last_fence: None,
        }
    }
    pub(super) fn begin_slot(&self) -> Duration {
        self.remaining.min(PER_SLOT)
    }
    pub(super) fn admit_pair(&self, p: VenueKind, h: VenueKind) -> Result<()> {
        ensure!(
            self.write_until.saturating_duration_since(Instant::now()) >= Duration::from_secs(3)
                && self.remaining >= PER_SLOT,
            "insufficient shutdown time for paired reduction"
        );
        let cost = Reads::pair(p, h)?;
        ensure!(
            self.reads.covers(cost),
            "insufficient shutdown read budget for paired reduction"
        );
        ensure!(
            Self::fits_recent(cost, crate::order_budget::rest_load::recent()),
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
        let start = Instant::now();
        let limit = self.write_until.min(start + (*slot).min(self.remaining));
        ensure!(start < limit, "shutdown proof budget exhausted");
        ensure!(self.reads.covers(cost), "shutdown read budget exhausted");
        self.reads.hl -= cost.hl;
        self.reads.arcus -= cost.arcus;
        let result = tokio::time::timeout_at(limit.into(), work).await;
        let elapsed = start.elapsed();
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
        ensure!(Instant::now() < limit, "shutdown proof deadline");
        result
            .map_err(|_| anyhow::anyhow!("shutdown proof timeout"))?
            .map_err(|err| anyhow::Error::msg(verification_error(&err)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn stop_capacity_accounts_for_recent_sweeps_and_terminal_reads() {
        use VenueKind::*;
        let both = Reads::pair(TradeXyz, Entropy).unwrap();
        assert!(ShutdownBudget::fits_recent(both, (888, 1500)));
        assert!(!ShutdownBudget::fits_recent(both, (889, 0)));
        let cross = Reads::pair(Arcus, TradeXyz).unwrap();
        assert!(ShutdownBudget::fits_recent(cross, (978, 652)));
        assert!(!ShutdownBudget::fits_recent(cross, (979, 652)));
        assert!(!ShutdownBudget::fits_recent(cross, (978, 653)));
        assert!(!ShutdownBudget::fits_recent(cross, (0, u32::MAX)));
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
