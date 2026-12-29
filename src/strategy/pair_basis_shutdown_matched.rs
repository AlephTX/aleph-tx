//! A positive, synchronous partial primary and a fully matched direct hedge
//! may leave a smaller intact pair. Re-evaluate it once, never replay an order.
use super::super::budget::{PER_SLOT, Reads};
use super::{
    LegPlan, LegRole, NormalizedLegBook, PairBasisCoordinator, ShutdownBudget, StopPass, VenuePort,
    fetch_shutdown_book, quantize_step_qty, safe_single_leg_flatten_qty,
};
use anyhow::{Context, Result, ensure};
use rust_decimal::Decimal;
use std::time::Duration;

/// A freshly fetched SHM value may still predate the inventory proof. Wait
/// only on the local feed, inside the same proof window, with no HTTP retry.
async fn residual_book<V: VenuePort>(port: &V, fence_ms: u64) -> Result<NormalizedLegBook> {
    if !port.has_fast_book_feed() {
        return fetch_shutdown_book(port, fence_ms).await;
    }
    let start = ShutdownBudget::mono_now();
    for attempt in 0..=6 {
        if attempt > 0 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let elapsed = ShutdownBudget::mono_now()
            .saturating_duration_since(start)
            .as_millis() as u64;
        if let Some(book) = port.try_read_fast_book(fence_ms.saturating_add(elapsed))
            && book.receipt_ms >= fence_ms
        {
            return Ok(book);
        }
    }
    anyhow::bail!("no post-verification local shutdown quote")
}

impl<P: VenuePort, H: VenuePort> PairBasisCoordinator<P, H> {
    async fn residual_books(
        &self,
        pass: &mut StopPass<'_>,
    ) -> Result<(NormalizedLegBook, NormalizedLegBook)> {
        let (p, h) = (self.cfg.primary.venue, self.cfg.hedge.venue);
        let now = pass.now();
        let mut started = false;
        let pair = pass
            .budget
            .probe(&mut pass.allowance, Reads::books(p, h)?, async {
                started = true;
                Ok(super::SweepFences::read_pair(
                    p,
                    h,
                    residual_book(&self.primary, now),
                    residual_book(&self.hedge, now),
                )
                .await)
            })
            .await;
        if started && pair.is_err() {
            // A timed-out join can mask a throttled sibling.
            pass.budget.rate_limited(p);
            pass.budget.rate_limited(h);
        }
        let (primary, hedge) = pair?;
        let primary = pass.budget.checked_read(p, primary);
        let hedge = pass.budget.checked_read(h, hedge);
        let (primary, hedge) = (primary?, hedge?);
        ensure!(
            primary.receipt_ms.min(hedge.receipt_ms) >= now,
            "pre-verification shutdown quotes"
        );
        Ok((primary, hedge))
    }

    async fn residual_plans(
        &self,
        p: Decimal,
        h: Decimal,
        previous_sources: [u64; 2],
        pass: &mut StopPass<'_>,
        slip: f64,
    ) -> Result<(LegPlan, LegPlan)> {
        ensure!(
            pass.allowance == PER_SLOT
                && !self.shutdown_state.unverified
                && !self.shutdown_state.journal_error
                && self
                    .journal
                    .as_ref()
                    .is_some_and(|j| j.unresolved_count() == 0),
            "shutdown residual lacks clean terminals"
        );
        let (vp, vh) = (self.cfg.primary.venue, self.cfg.hedge.venue);
        // Use only the remaining shared time outside the still-reserved 1.5 s
        // envelope. Every extra request debits the original stop budget.
        pass.allowance = pass.budget.residual_window(vp, vh)?;
        let deadline = ShutdownBudget::mono_now() + pass.allowance;
        self.check_residual_pool(pass).await?;
        ensure!(
            self.fresh_stop_positions(pass).await? == (p, h),
            "shutdown residual position mismatch"
        );
        let (pb, hb) = self.residual_books(pass).await?;
        ensure!(
            pb.source_ms >= previous_sources[0] && hb.source_ms >= previous_sources[1],
            "regressed shutdown residual quotes"
        );
        let primary = self
            .plan_shutdown_leg(LegRole::Primary, p, p.abs(), Ok(pb), slip, pass)?
            .context("no residual primary plan")?;
        let hedge = self
            .plan_shutdown_leg(LegRole::Hedge, h, h.abs(), Ok(hb), slip, pass)?
            .context("no residual hedge plan")?;
        ensure!(
            primary.qty == p.abs() && hedge.qty == h.abs(),
            "shutdown residual lot mismatch"
        );
        ensure!(
            ShutdownBudget::mono_now() < deadline,
            "shutdown residual verification expired"
        );
        pass.budget.admit_pair(vp, vh)?;
        pass.allowance = PER_SLOT;
        Ok((primary, hedge))
    }

    pub(super) async fn reduce_matched(
        &mut self,
        mut primary: LegPlan,
        mut hedge: LegPlan,
        positions: &mut [Option<Decimal>; 2],
        pass: &mut StopPass<'_>,
        slip: f64,
    ) -> Result<()> {
        for round in 0..=1 {
            let [Some(p), Some(h)] = *positions else {
                anyhow::bail!("missing shutdown positions")
            };
            // Reject a known impossible hedge before taking down the primary.
            self.checked_stop_plan(LegRole::Hedge, h, hedge)?;
            primary.valid_until_ms = primary.valid_until_ms.min(hedge.valid_until_ms);
            pass.reserve_pair();
            let (full, recovered) = self
                .send_reduction(LegRole::Primary, primary, positions, pass)
                .await?;
            let rem = positions[0].context("missing primary position")?;
            // Keep the legacy full-fill dust rule only for synchronous, certain fills.
            // A recovered fill always uses the exact verified remaining quantity.
            let against = if !recovered && full && rem.abs() < self.cfg.primary.step_size {
                Decimal::ZERO
            } else {
                rem
            };
            let target = safe_single_leg_flatten_qty(h, against).min(hedge.qty);
            if !target.is_zero() {
                ensure!(
                    !pass.budget.write_fenced(self.cfg.hedge.venue),
                    "shutdown hedge venue fenced"
                );
                pass.start_hedge();
                if recovered || pass.now() > hedge.valid_until_ms {
                    let now = pass.now();
                    let book = pass
                        .budget
                        .probe(
                            &mut pass.allowance,
                            Reads::reprice(self.cfg.hedge.venue)?,
                            fetch_shutdown_book(&self.hedge, now),
                        )
                        .await?;
                    hedge = self
                        .plan_shutdown_leg(LegRole::Hedge, h, target, Ok(book), slip, pass)?
                        .context("missing refreshed shutdown hedge plan")?;
                } else {
                    hedge.qty = quantize_step_qty(target, self.cfg.hedge.step_size)?;
                    ensure!(
                        hedge.qty > Decimal::ZERO,
                        "hedge excess below reduction step"
                    );
                }
                let (h_full, _) = self
                    .send_reduction(LegRole::Hedge, hedge, positions, pass)
                    .await?;
                ensure!(h_full, "hedge shutdown flatten incomplete");
            }
            if !full {
                ensure!(
                    round == 0
                        && pass.allow_residual
                        && p == -h
                        && primary.qty == p.abs()
                        && !rem.is_zero()
                        && rem.abs() < p.abs()
                        && rem.is_sign_positive() == p.is_sign_positive()
                        && positions[1] == Some(-rem)
                        && pass.standby.is_zero(),
                    "primary shutdown flatten incomplete"
                );
                pass.allow_residual = false;
                (primary, hedge) = self
                    .residual_plans(rem, -rem, [primary.source_ms, hedge.source_ms], pass, slip)
                    .await?;
                continue;
            }
            if recovered {
                ensure!(
                    positions.iter().all(|x| x == &Some(Decimal::ZERO)),
                    "verified shutdown residual"
                );
            }
            return Ok(());
        }
        anyhow::bail!("shutdown residual limit")
    }
}
