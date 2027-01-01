//! A short, observable account-pool shortage can be avoided **before**
//! either matched leg is sent. Nothing here can clear a prior 429.
use super::PairBasisCoordinator;
use super::budget::{PER_SLOT, Reads, ShutdownBudget};
use super::proof::StopPass;
use crate::runtime::venue_port::{ShutdownOrderPool, VenueKind, VenuePort};
use anyhow::{Context, Result, ensure};
use rust_decimal::Decimal;
use std::time::Duration;

pub(super) enum PoolAdmission {
    Ready,
    /// Confirmed full on the first read. No wait or inventory refresh has begun.
    Full,
}

fn ready(pool: ShutdownOrderPool) -> bool {
    pool.used < pool.cap && pool.next_available_ms == Some(0)
}

// Keep a physical 429 header even if the adapter subsequently returns
// apparently usable data. All callers latch any failure in the shared budget.
async fn read_pool(port: &dyn VenuePort) -> Result<Option<ShutdownOrderPool>> {
    let pool = super::SweepFences::default()
        .run(VenueKind::Arcus, port.shutdown_order_pool())
        .await?;
    ensure!(
        pool.is_some() || !port.requires_shutdown_journal(),
        "missing live shutdown pool"
    );
    Ok(pool)
}

impl<P: VenuePort, H: VenuePort> PairBasisCoordinator<P, H> {
    /// A residual never waits for an Arcus reset. It needs a new positive
    /// observation, even if the first dispatch saw ample capacity.
    pub(super) async fn check_residual_pool(&self, pass: &mut StopPass<'_>) -> Result<()> {
        if self.cfg.primary.venue == VenueKind::Arcus {
            let pool = pass
                .budget
                .probe(
                    &mut pass.allowance,
                    Reads::ORDER_POOL,
                    read_pool(&self.primary),
                )
                .await;
            if !matches!(pool, Ok(Some(snapshot)) if ready(snapshot)) {
                pass.budget.rate_limited(VenueKind::Arcus);
                anyhow::bail!("shutdown residual pool unconfirmed")
            }
        }
        Ok(())
    }

    pub(super) async fn check_stop_pool(
        &self,
        positions: (Decimal, Decimal),
        pass: &mut StopPass<'_>,
    ) -> Result<PoolAdmission> {
        use VenueKind::Arcus;
        let (p, h) = (self.cfg.primary.venue, self.cfg.hedge.venue);
        let port: &dyn VenuePort = match (p, h) {
            (Arcus, Arcus) => anyhow::bail!("two Arcus legs have no joint pool reservation"),
            (Arcus, _) => &self.primary,
            (_, Arcus) => &self.hedge,
            _ => return Ok(PoolAdmission::Ready),
        };
        // A failed or inconclusive read must not start a storm of identical
        // probes across the remaining slots. Keep any prior cooldown latched.
        let admission = self.check_arcus_pool(port, positions, pass).await;
        if !matches!(admission, Ok(PoolAdmission::Ready)) {
            pass.budget.rate_limited(Arcus);
        }
        admission
    }

    async fn check_arcus_pool(
        &self,
        port: &dyn VenuePort,
        positions: (Decimal, Decimal),
        pass: &mut StopPass<'_>,
    ) -> Result<PoolAdmission> {
        let (p, h) = (self.cfg.primary.venue, self.cfg.hedge.venue);
        pass.budget.reserve_order_pool(p, h)?;
        let deadline = ShutdownBudget::mono_now() + PER_SLOT / 2;
        let observation = tokio::time::timeout_at(deadline.into(), read_pool(port))
            .await
            .context("shutdown pool read deadline")?;
        let Some(first) = pass.budget.checked_read(VenueKind::Arcus, observation)? else {
            // Simulated ports only. Both live Arcus dispatch paths return Some or an error.
            pass.allow_residual = false;
            return Ok(PoolAdmission::Ready);
        };
        ensure!(
            ShutdownBudget::mono_now() < deadline,
            "shutdown pool read deadline"
        );
        if !ready(first) {
            ensure!(
                first.cap > 0 && first.used == first.cap,
                "invalid shutdown pool observation"
            );
            // GET /v1/rateLimit reports a relative wait. Start at receipt so
            // neither a venue clock offset nor the RTT shortens the delay.
            let received = ShutdownBudget::mono_now();
            let wait = Duration::from_millis(first.next_available_ms.unwrap_or(0));
            // Pre-dispatch checks have their own short deadline. Incremental
            // work also consumes the shared 3 s and both venue read budgets.
            pass.allowance = deadline.saturating_duration_since(ShutdownBudget::mono_now());
            let resume_reads = Reads::ORDER_POOL.plus(Reads::round(p, h)?);
            if wait.is_zero()
                || wait >= pass.allowance
                || pass
                    .budget
                    .admit_with_wait(p, h, resume_reads, wait)
                    .is_err()
            {
                pass.allowance = pass.budget.begin_slot();
                return Ok(PoolAdmission::Full);
            }
            pass.budget
                .probe(&mut pass.allowance, Reads::default(), async {
                    tokio::time::sleep(wait).await;
                    Ok(())
                })
                .await?;
            ensure!(
                ShutdownBudget::mono_now().saturating_duration_since(received) >= wait,
                "shutdown pool timer early"
            );
            pass.budget.admit_with(p, h, Reads::ORDER_POOL)?;
            let second = pass
                .budget
                .probe(&mut pass.allowance, Reads::ORDER_POOL, read_pool(port))
                .await?
                .context("missing refreshed shutdown pool")?;
            ensure!(ready(second), "shutdown pool still unavailable");
            pass.budget.admit_with(p, h, Reads::round(p, h)?)?;
            ensure!(
                self.fresh_stop_positions(pass).await? == positions,
                "shutdown positions changed while awaiting pool"
            );
        }
        ensure!(
            ShutdownBudget::mono_now() < deadline,
            "shutdown pool check deadline"
        );
        // Require an entire new 1.5 s proof reservation before breaking
        // the hedge. The global budget is never replenished.
        pass.budget.admit_pair(p, h)?;
        pass.allowance = pass.budget.begin_slot();
        Ok(PoolAdmission::Ready)
    }
}
