//! Journal inspection and evidence collection. Never infer delivery from a flat balance.
use super::flatten::PairPortfolioFlattenOptions;
use crate::runtime::venue_port::{
    LegRole, OrderTimeInForce, RecoveryLookup, VenueKind, VenueOrderReq, VenuePort,
    verification_error,
};
use crate::strategy::pair_basis::{
    OrderIdentityScope, PairBasisConfig,
    ids::{OrderNamespace, OrderPurpose},
};
use aleph_domain::{Clock, JournalNs, SystemClock};
use aleph_exec::journal::{
    ExecutionJournal, ExecutionJournalRecord as Record, JournalRecoverySnapshot, ReconciledRecovery,
};
use anyhow::{Context, Result, bail, ensure};
use parking_lot::Mutex;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

/// An allocated epoch may exist by itself after interrupted startup. Validate
/// all file types before opening any journal or sidecar, then read each once.
pub(super) fn journal_bases(dir: &Path) -> Result<BTreeSet<String>> {
    let mut bases = BTreeSet::new();
    ensure!(
        dir.symlink_metadata()?.is_dir(),
        "expected a real pair state directory"
    );
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_str().context("non-UTF8 pair state entry")?;
        if name.ends_with(".journal.jsonl.epoch.tmp") {
            ensure!(
                entry.file_type()?.is_file(),
                "unexpected journal sidecar type"
            );
            continue;
        }
        let Some(base) = name
            .strip_suffix(".journal.jsonl")
            .or_else(|| name.strip_suffix(".journal.jsonl.epoch"))
        else {
            continue;
        };
        ensure!(entry.file_type()?.is_file(), "unexpected journal file type");
        bases.insert(base.to_owned());
    }
    Ok(bases)
}

pub(crate) fn check_directory(dir: &Path, recovering: &[String]) -> Result<()> {
    for base in journal_bases(dir)? {
        let pair = base.strip_suffix(".flatten").unwrap_or(&base);
        if !recovering.iter().any(|id| id == pair) {
            ExecutionJournal::check_clean_restart(&dir.join(format!("{base}.journal.jsonl")))?;
        }
    }
    Ok(())
}

fn ns() -> JournalNs {
    JournalNs(SystemClock.now_unix_ms().saturating_mul(1_000_000))
}

/// A per-pair recovery attempt. No file is created until an IOC needs a WAL.
/// The mutex only spans synchronous appends, never network I/O.
pub(super) struct Attempt {
    path: PathBuf,
    pair: String,
    venue: String,
    epoch: u16,
    pub ids: [String; 2],
    journal: Mutex<AttemptState>,
}

#[derive(Default)]
struct AttemptState {
    journal: Option<ExecutionJournal>,
    failed: bool,
}
impl Attempt {
    pub fn prepare(
        path: PathBuf,
        pair: &str,
        namespace: OrderNamespace,
        ports: [&dyn VenuePort; 2],
    ) -> Result<Self> {
        let epoch = ExecutionJournal::check_clean_restart(&path)?.next_session_epoch;
        let ids = [
            namespace.client_id(epoch, LegRole::Primary, OrderPurpose::Flatten, 1)?,
            namespace.client_id(epoch, LegRole::Hedge, OrderPurpose::Flatten, 2)?,
        ];
        Ok(Self {
            path,
            pair: pair.to_owned(),
            venue: namespace.session_venue(ports),
            epoch,
            ids,
            journal: Mutex::new(AttemptState::default()),
        })
    }
    pub fn append(&self, record: Record) -> Result<()> {
        let mut guard = self.journal.lock();
        ensure!(
            !guard.failed,
            "cannot append after a recovery journal failure"
        );
        // Set this before doing any I/O. An interrupted write may have torn the tail.
        guard.failed = true;
        if guard.journal.is_none() {
            ensure!(
                matches!(record, Record::IntentPendingCreate { .. }),
                "recovery must begin with an intent"
            );
            let mut journal = ExecutionJournal::open_and_check_restart(&self.path)?;
            ensure!(
                journal.session_epoch() == self.epoch,
                "recovery epoch changed"
            );
            journal.write_session_start(&self.venue, "pair_basis_flatten", &self.pair, ns())?;
            guard.journal = Some(journal);
        }
        guard
            .journal
            .as_mut()
            .context("missing flatten journal")?
            .append(&record)?;
        guard.failed = false;
        Ok(())
    }
    pub fn finish(&self, flat: bool) -> Result<()> {
        let mut guard = self.journal.lock();
        ensure!(!guard.failed, "unverified recovery journal write");
        if let Some(j) = guard.journal.as_mut() {
            ensure!(
                j.unresolved_count() == 0,
                "flatten intent requires reconciliation"
            );
            if flat {
                j.write_clean_shutdown(ns())?;
            }
        }
        Ok(())
    }
}

/// One snapshot, one collection of independent evidence, one compare-under-lock append.
pub(super) struct Prior {
    pub path: PathBuf,
    pub scan: JournalRecoverySnapshot,
    pub emergency: bool,
}

pub(super) struct Proof {
    prior: Prior,
    evidence: ReconciledRecovery,
    pub attested: usize,
}

impl Proof {
    pub fn commit(self) -> Result<()> {
        crate::runtime::RecoveryJournal::record_reconciled_recovery_checked(
            &self.prior.path,
            &self.prior.scan,
            &self.evidence,
            ns(),
        )?;
        Ok(())
    }
}

/// Missing files are normal on first startup. Legacy sessions lack the
/// account/market fingerprint and are eligible only for a clean cutover.
pub(super) enum Binding<'a> {
    Absent,
    Legacy,
    Bound(&'a str),
}

impl Prior {
    pub fn binding(
        &self,
        cfg: &PairBasisConfig,
        scope: OrderIdentityScope<'_>,
    ) -> Result<Binding<'_>> {
        let Some(Record::SessionStart {
            venue,
            symbol,
            track,
            session_epoch,
            ..
        }) = &self.scan.last_session
        else {
            ensure!(
                self.scan.dirty_epoch.is_none(),
                "missing recovery session identity"
            );
            return Ok(Binding::Absent);
        };
        let expected_track = if self.emergency {
            "pair_basis_flatten"
        } else {
            scope.main_track()
        };
        ensure!(
            symbol == &cfg.pair_id
                && track == expected_track
                && self
                    .scan
                    .dirty_epoch
                    .is_none_or(|epoch| *session_epoch == epoch),
            "journal belongs to another pair or route, or has a mismatched epoch"
        );
        if venue.contains("@v1-") {
            return Ok(Binding::Bound(venue));
        }
        ensure!(
            !self.emergency
                && self.scan.dirty_epoch.is_none()
                && self.scan.last_record_is_clean_shutdown
                && *venue
                    == format!(
                        "{}_{}",
                        cfg.primary.venue.as_str(),
                        cfg.hedge.venue.as_str()
                    ),
            "legacy journal requires original venues and final CleanShutdown before cutover"
        );
        Ok(Binding::Legacy)
    }

    pub fn check_scope(
        &self,
        cfg: &PairBasisConfig,
        scope: OrderIdentityScope<'_>,
        expected: &str,
    ) -> Result<()> {
        match self.binding(cfg, scope)? {
            Binding::Bound(venue) => {
                ensure!(venue == expected, "journal account or market mismatch")
            }
            // A single-pair recovery always needs an existing, bound main session.
            Binding::Absent | Binding::Legacy => ensure!(
                self.emergency || scope.main_track() == OrderIdentityScope::PORTFOLIO_TRACK,
                "missing bound recovery session identity"
            ),
        }
        Ok(())
    }

    pub fn inspect(path: PathBuf, emergency: bool) -> Result<Self> {
        let scan = crate::runtime::RecoveryJournal::inspect_recovery(&path)?;
        Ok(Self {
            path,
            scan,
            emergency,
        })
    }

    pub async fn collect(
        self,
        cfg: &PairBasisConfig,
        scope: OrderIdentityScope<'_>,
        ports: [&dyn VenuePort; 2],
        opts: &PairPortfolioFlattenOptions,
        flat_rounds: usize,
    ) -> Result<Proof> {
        let epoch = self.scan.dirty_epoch.context("expected dirty journal")?;
        let namespace = scope.namespace(cfg);
        self.check_scope(cfg, scope, &namespace.session_venue(ports))?;
        ensure!(
            ports
                .iter()
                .all(|p| p.recovery_scope().is_some_and(|s| !s.is_empty())),
            "missing recovery account scope"
        );
        let mut resolved = Vec::new();
        let mut evidence = Vec::new();
        let mut attested = 0;
        for (cid, item) in &self.scan.unresolved {
            ensure!(!item.conflicting, "conflicting journal evidence");
            let Some(Record::IntentPendingCreate {
                venue,
                market_id,
                side,
                qty,
                price,
                journal_ns,
                kind: Some(kind),
                ..
            }) = &item.pending
            else {
                bail!("missing per-order request evidence")
            };
            let mut parts = kind.splitn(4, ':');
            let reduce_only = match parts.next() {
                Some("reduce_only") => true,
                Some("basis") => false,
                _ => bail!("missing intent operation"),
            };
            let tif = match parts.next() {
                Some("ioc") => OrderTimeInForce::Ioc,
                Some("post_only") => OrderTimeInForce::PostOnly,
                Some("gtc") => OrderTimeInForce::Gtc,
                _ => bail!("missing intent TIF"),
            };
            let account = parts.next().context("missing intent scope")?;
            let market = parts.next().context("missing intent market")?;
            let leg = namespace.recover_leg(cid, epoch, self.emergency)?;
            let port = ports[usize::from(leg == LegRole::Hedge)];
            ensure!(
                (!self.emergency || (reduce_only && tif == OrderTimeInForce::Ioc))
                    && venue == port.spec().venue.as_str()
                    && market == port.spec().market
                    && account == port.recovery_scope().as_deref().unwrap_or("-"),
                "recovery venue, account or identity mismatch"
            );
            let req = VenueOrderReq {
                client_order_id: cid.clone(),
                is_buy: match side.as_str() {
                    "buy" => true,
                    "sell" => false,
                    _ => bail!("invalid journal side"),
                },
                qty: qty.parse()?,
                limit_price: price.parse()?,
                tif,
                reduce_only,
            };
            ensure!(
                req.qty.is_sign_positive()
                    && !req.qty.is_zero()
                    && req.limit_price > rust_decimal::Decimal::ZERO,
                "invalid recovery quantity or price"
            );
            let oid = item.order_id.as_deref();
            let observation = port
                .recovery_lookup(&req, oid, *market_id, *journal_ns)
                .await
                .map_err(|err| anyhow::Error::msg(verification_error(&err)))
                .context("order recovery lookup failed")?;
            match observation {
                RecoveryLookup::Terminal(result) => {
                    ensure!(
                        crate::strategy::pair_basis::dispatch::terminal_matches(&req, oid, &result),
                        "contradictory terminal evidence"
                    );
                    evidence.push(serde_json::json!({"cid":cid,"source":"venue","status":result.status,"filled":result.filled_qty,"oid":result.exchange_order_id}));
                }
                other => {
                    let (target, ticket) = opts
                        .attestation
                        .as_ref()
                        .context("unresolved intent requires terminal evidence")?;
                    let elapsed = SystemClock
                        .now_unix_ms()
                        .checked_sub(journal_ns.0 / 1_000_000)
                        .context("journal clock ahead")?;
                    let is_bulk_local_blocker =
                        is_bulk_local_unverified_blocker(port.spec().venue, oid);
                    ensure!(
                        account != "-"
                            && target.contains(cid)
                            && opts.reconcile_journal
                            && tif == OrderTimeInForce::Ioc
                            && allow_manual_attestation_oid(port.spec().venue, oid)
                            && journal_ns.0 > 0
                            && elapsed >= 60_000
                            && flat_rounds >= 2
                            && (other == RecoveryLookup::NotFound
                                || (other == RecoveryLookup::Unsupported
                                    && port.spec().venue == VenueKind::Bulk)),
                        "missing conditions for manual attestation"
                    );
                    attested += 1;
                    evidence.push(serde_json::json!({"cid":cid,"source":"operator_unwitnessed_ioc_v1","ticket":ticket,
                      "elapsed_ms":elapsed,"flat_rounds":flat_rounds,"lookup":format!("{other:?}"),"market":market,"scope":account,"initial_cancel_succeeded":true,"unverified_local_blocker":is_bulk_local_blocker}));
                }
            }
            resolved.push(cid.clone());
        }
        let evidence=ReconciledRecovery {
            recovered_epoch:epoch,
            resolved_client_ids:resolved,
            venues:ports.iter().map(|p|format!("{}:{}",p.spec().venue,p.spec().market)).collect(),
            evidence:serde_json::json!({"pair":cfg.pair_id,"orders":evidence,"flat_rounds":flat_rounds,"emergency":self.emergency}).to_string(),
        };
        Ok(Proof {
            prior: self,
            evidence,
            attested,
        })
    }
}

const BULK_LOCAL_UNVERIFIED_PREFIX: &str = "bulk-local-unverified:";

pub(crate) fn is_bulk_local_unverified_blocker(venue: VenueKind, oid: Option<&str>) -> bool {
    venue == VenueKind::Bulk
        && oid.is_some_and(|id| {
            id.strip_prefix(BULK_LOCAL_UNVERIFIED_PREFIX)
                .is_some_and(|rest| !rest.trim().is_empty())
        })
}

pub(crate) fn allow_manual_attestation_oid(venue: VenueKind, oid: Option<&str>) -> bool {
    oid.is_none() || is_bulk_local_unverified_blocker(venue, oid)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manual_attestation_oid_permits_none_or_bulk_local_unverified_blocker_only() {
        assert!(allow_manual_attestation_oid(VenueKind::Bulk, None));
        assert!(allow_manual_attestation_oid(VenueKind::Arcus, None));
        assert!(allow_manual_attestation_oid(
            VenueKind::Bulk,
            Some("bulk-local-unverified:abc123")
        ));
        assert!(!allow_manual_attestation_oid(
            VenueKind::Bulk,
            Some("bulk-local-unverified:")
        ));
        assert!(!allow_manual_attestation_oid(
            VenueKind::Bulk,
            Some("3xJ9RealBase58Oid")
        ));
        assert!(!allow_manual_attestation_oid(
            VenueKind::Arcus,
            Some("bulk-local-unverified:abc123")
        ));
    }
}
