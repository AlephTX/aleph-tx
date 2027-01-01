//! Additional barriers used only by a separate attempt after an unresolved Arcus IOC.
use super::*;
use rust_decimal::Decimal;
use std::sync::atomic::Ordering;

type InitialLeg = Result<(usize, VenueAccountState)>;

fn has_residual((p, h): &(InitialLeg, InitialLeg)) -> bool {
    [p, h]
        .into_iter()
        .any(|leg| leg.as_ref().is_ok_and(|(_, a)| !a.position_qty.is_zero()))
}

impl RecoverySweep {
    pub(in super::super) fn should_renew(
        &self,
        pa: &InitialLeg,
        ha: &InitialLeg,
        opts: &PairPortfolioFlattenOptions,
    ) -> bool {
        !self.has_prior_ioc()
            && opts.reconcile_journal
            && opts.attestation.is_none()
            && [pa, ha].into_iter().all(|leg| {
                leg.as_ref()
                    .is_ok_and(|(_, a)| a.is_authoritative && a.open_orders_count == 0)
            })
            && [pa, ha]
                .into_iter()
                .any(|leg| leg.as_ref().is_ok_and(|(_, a)| !a.position_qty.is_zero()))
    }

    pub(in super::super) fn has_prior_ioc(&self) -> bool {
        !self.terminals.is_empty()
    }

    pub(super) fn check_originals(&self, prior: &[[Prior; 2]]) -> Result<()> {
        if self.has_prior_ioc() {
            // A terminal covers exactly one intent. Neither a second file
            // using the same CID nor an unresolved, non-Arcus sibling may
            // borrow it, even when both inventory snapshots appear flat.
            let mut remaining: BTreeSet<_> = self.terminals.keys().map(String::as_str).collect();
            for journal in prior.iter().flatten() {
                for cid in journal.scan.unresolved.keys() {
                    ensure!(
                        remaining.remove(cid.as_str()),
                        "unproven or duplicate intent in Arcus recovery"
                    );
                }
                ensure!(
                    crate::runtime::RecoveryJournal::inspect_recovery(&journal.path)?
                        == journal.scan,
                    "journal changed during Arcus recovery preflight"
                );
            }
            ensure!(remaining.is_empty(), "orphan Arcus recovery terminal");
        }
        Ok(())
    }

    /// A terminal for the disputed order cannot attest the remaining inventory.
    /// Reject the entire first sweep before quoting any leg, then confirm both
    /// positions in a second, independently fenced, coalescible account round.
    pub(in super::super) async fn confirm_inventory<P: VenuePort, H: VenuePort>(
        &self,
        slots: &[(PairBasisConfig, P, H)],
        prior: &[[Prior; 2]],
        initial: &[(InitialLeg, InitialLeg)],
        sizing: &[(Decimal, Decimal)],
        initial_fence: std::time::Instant,
        clock: &FlattenClock,
    ) -> Result<()> {
        if !self.has_prior_ioc() {
            return Ok(());
        }
        ensure!(
            slots.len() == initial.len()
                && initial.len() == prior.len()
                && initial.len() == sizing.len()
        );
        for ((p, h), &(ps, hs)) in initial.iter().zip(sizing) {
            for (leg, step) in [(p, ps), (h, hs)] {
                let (_, a) = leg
                    .as_ref()
                    .map_err(|err| anyhow::anyhow!("initial recovery sweep: {err:#}"))?;
                ensure!(
                    a.is_authoritative && a.open_orders_count == 0,
                    "unverified recovery inventory"
                );
                ensure!(
                    step > Decimal::ZERO && a.position_qty.checked_rem(step) == Some(Decimal::ZERO),
                    "recovery inventory leaves a sub-lot remainder"
                );
            }
        }
        let fence = std::time::Instant::now();
        ensure!(
            fence > initial_fence,
            "recovery confirmation clock did not advance"
        );
        let start = clock.now()?;
        for ((_, p, h), (pa, ha)) in slots.iter().zip(initial) {
            let now = clock.now()?;
            let (p2, h2) = tokio::join!(
                self.fences
                    .run(p.spec().venue, p.fetch_account_since(now, fence)),
                self.fences
                    .run(h.spec().venue, h.fetch_account_since(now, fence))
            );
            ensure!(
                account_times_in_round(start, now, [&p2, &h2]),
                "stale recovery confirmation"
            );
            for (first, refreshed) in [(pa, p2), (ha, h2)] {
                let a = refreshed.map_err(|err| anyhow::Error::msg(verification_error(&err)))?;
                ensure!(
                    a.is_authoritative
                        && a.open_orders_count == 0
                        && first
                            .as_ref()
                            .is_ok_and(|(_, initial)| a.position_qty == initial.position_qty),
                    "recovery inventory changed after cancellation"
                );
            }
        }
        self.check_originals(prior)
    }

    /// Recheck both journals after the inventory barrier. A contradiction
    /// in a later slot must veto every earlier reduction, even if that last
    /// slot is already flat. Only a renewed emergency can be committed here.
    pub(in super::super) async fn stage_prior_proofs<P: VenuePort, H: VenuePort>(
        &self,
        slots: &[(PairBasisConfig, P, H)],
        prior: &mut [[Prior; 2]],
        prepared: &mut [Option<Attempt>],
        initial: &[(InitialLeg, InitialLeg)],
        (scope, opts): (OrderIdentityScope<'_>, &PairPortfolioFlattenOptions),
        clock: &FlattenClock,
    ) -> Result<()> {
        if !self.has_prior_ioc() || !initial.iter().any(has_residual) {
            return Ok(());
        }
        ensure!(opts.reconcile_journal && opts.attestation.is_none());
        ensure!(
            slots.len() == prior.len()
                && slots.len() == initial.len()
                && slots.len() == prepared.len()
        );
        let mut proofs = Vec::new();
        let mut final_lookups = Vec::new();
        for (idx, (cfg, p, h)) in slots.iter().enumerate() {
            for old in &prior[idx] {
                if old.scan.dirty_epoch.is_none() {
                    continue;
                }
                clock.now()?;
                let proof = old
                    .clone()
                    .collect(cfg, scope, [p, h], opts, 0, self)
                    .await
                    .context("prior IOC recheck before reduction")?;
                if old.emergency && has_residual(&initial[idx]) {
                    proofs.push((idx, proof));
                } else {
                    // Discard this proof. Main journals and flat emergencies
                    // require fresh readings after the final flat check.
                    final_lookups
                        .extend(old.scan.unresolved.values().map(|i| i.order_id.is_some()));
                }
            }
        }
        if !final_lookups.is_empty() {
            self.prior_budget
                .as_ref()
                .context("missing prior IOC budget")?
                .lock()
                .await
                .admit_arcus_final(&final_lookups)?;
        }
        clock.now()?;
        self.check_originals(prior)?;
        // Commits are checked per file, not a cross-file transaction.
        // Any append or preparation error still aborts before any quote.
        for (idx, proof) in proofs {
            clock.now()?;
            proof.commit()?;
            let old = &mut prior[idx][1];
            *old = Prior::inspect(old.path.clone(), true)?;
            let (cfg, p, h) = &slots[idx];
            prepared[idx] = Some(Attempt::prepare(
                old.path.clone(),
                &cfg.pair_id,
                scope.namespace(cfg),
                [p, h],
            )?);
        }
        for journal in prior.iter().flatten() {
            ensure!(
                crate::runtime::RecoveryJournal::inspect_recovery(&journal.path)? == journal.scan,
                "journal changed while staging recovery"
            );
        }
        clock.now()?;
        Ok(())
    }

    /// Do not discard an acknowledgement for an already dispatched peer.
    /// Only veto the next pending-create callback after a failed reduction.
    pub(in super::super) async fn reduce<T>(
        &self,
        venue: VenueKind,
        task: impl Future<Output = Result<T>>,
    ) -> Result<T> {
        self.check_reduction()?;
        let result = self.fences.run(venue, task).await;
        if self.has_prior_ioc() && result.is_err() {
            self.failed_reduction.store(true, Ordering::Release);
        }
        result
    }
    pub(in super::super) fn check_reduction(&self) -> Result<()> {
        ensure!(
            !self.failed_reduction.load(Ordering::Acquire),
            "previous reduction incomplete"
        );
        Ok(())
    }
}
