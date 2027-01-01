//! Journal inspection and evidence collection. Never infer delivery from a flat balance.
use super::flatten::PairPortfolioFlattenOptions;
use crate::runtime::venue_port::{
    LegRole, OrderTimeInForce, RecoveryLookup, VenueAccountState, VenueKind, VenueOrderReq,
    VenueOrderResult, VenuePort, looks_like_rate_limit, verification_error,
};
use crate::strategy::pair_basis::{
    OrderIdentityScope, PairBasisConfig, ShutdownBudget, SweepFences, dispatch,
    ids::{OrderNamespace, OrderPurpose},
};
use aleph_domain::{Clock, JournalNs, SystemClock};
use aleph_exec::journal::{
    ExecutionJournal, ExecutionJournalRecord as Record, JournalPendingIntent,
    JournalRecoverySnapshot, ReconciledRecovery,
};
use anyhow::{Context, Result, bail, ensure};
use parking_lot::Mutex;
use std::collections::{BTreeMap, BTreeSet};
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

/// A time regression invalidates the entire invocation, even if one sibling
/// sees a recovered clock before the other returns its error.
pub(super) struct FlattenClock(Mutex<Option<u64>>);

impl FlattenClock {
    pub fn new() -> Self {
        Self(Mutex::new(Some(0)))
    }

    pub fn now(&self) -> Result<u64> {
        self.sample(SystemClock.now_unix_ms())
    }

    fn sample(&self, now: u64) -> Result<u64> {
        let mut last = self.0.lock();
        *last = last.filter(|&ms| now != 0 && ms <= now).map(|_| now);
        last.context("flatten clock regression")
    }
}

/// The monotonic request fence excludes pre-write cache entries. A shared
/// read can carry an earlier slot's timestamp, but only within this round.
pub(super) fn account_times_in_round(
    start: u64,
    requested: u64,
    pair: [&Result<VenueAccountState>; 2],
) -> bool {
    pair.into_iter()
        .filter_map(|r| r.as_ref().ok())
        .all(|a| a.observed_at_ms != 0 && (start..=requested).contains(&a.observed_at_ms))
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

fn check_attestation(opts: &PairPortfolioFlattenOptions, prior: &[[Prior; 2]]) -> Result<()> {
    if let Some((ids, ticket)) = &opts.attestation {
        ensure!(
            opts.reconcile_journal
                && opts.verify_rounds >= 2
                && (1..=64).contains(&ticket.len())
                && ticket
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"_-.".contains(&b)),
            "manual attestation requires reconciliation, two verification rounds and a ticket ID"
        );
        ensure!(!ids.is_empty(), "empty attestation selection");
        for id in ids {
            let mut candidates = prior
                .iter()
                .flatten()
                .filter_map(|p| p.scan.unresolved.get(id));
            let item = candidates.next().context("unknown attestation ID")?;
            ensure!(
                candidates.next().is_none() && item.order_id.is_none() && !item.conflicting,
                "attestation requires a unique unresolved intent without an order ID"
            );
        }
    }
    Ok(())
}

struct Request<'a> {
    req: VenueOrderReq,
    port: &'a dyn VenuePort,
    market_id: u32,
    journal_ns: JournalNs,
    market: &'a str,
    account: &'a str,
}

#[derive(Default)]
pub(super) struct RecoverySweep {
    pub fences: SweepFences,
    terminals: BTreeMap<String, VenueOrderResult>,
    prior_budget: Option<tokio::sync::Mutex<ShutdownBudget>>,
    failed_reduction: std::sync::atomic::AtomicBool,
}

#[path = "pair_basis_recovery_inventory.rs"]
mod inventory;
impl RecoverySweep {
    /// A previous Arcus IOC may have been transmitted even without an OID.
    /// Check the entire portfolio before the first cancel. The positive
    /// result is a veto only: collect still needs a matching fresh lookup.
    pub async fn prepare<P: VenuePort, H: VenuePort>(
        slots: &[(PairBasisConfig, P, H)],
        prior: &[[Prior; 2]],
        scope: OrderIdentityScope<'_>,
        opts: &PairPortfolioFlattenOptions,
    ) -> Result<Self> {
        check_attestation(opts, prior)?;
        let mut sweep = Self::default();
        // The attestation path never allocates a reduction attempt. Its two
        // flat rounds, waiting period and final negative lookup remain mandatory.
        if opts.attestation.is_some() {
            return Ok(sweep);
        }
        ensure!(slots.len() == prior.len(), "missing recovery inventory");
        let mut budget = ShutdownBudget::new(ShutdownBudget::mono_now());
        for ((cfg, p, h), journals) in slots.iter().zip(prior) {
            if cfg.primary.venue != VenueKind::Arcus && cfg.hedge.venue != VenueKind::Arcus {
                continue;
            }
            for journal in journals {
                for (cid, item) in &journal.scan.unresolved {
                    let epoch = journal
                        .scan
                        .dirty_epoch
                        .context("missing dirty recovery epoch")?;
                    let Request {
                        req,
                        port,
                        market_id,
                        journal_ns,
                        account,
                        ..
                    } = journal.request(cid, item, scope.namespace(cfg), epoch, [p, h])?;
                    if port.spec().venue != VenueKind::Arcus || req.tif != OrderTimeInForce::Ioc {
                        continue;
                    }
                    ensure!(
                        opts.reconcile_journal && !account.is_empty() && account != "-",
                        "Arcus prior IOC requires scoped journal reconciliation"
                    );
                    let oid = item.order_id.as_deref();
                    let lookup = sweep.fences.run(VenueKind::Arcus, async {
                        let reply = journal.check_lineage(
                            opts,
                            VenueKind::Arcus,
                            cid,
                            port.shutdown_lookup(&req, oid, market_id, journal_ns).await,
                        )?;
                        let RecoveryLookup::Terminal(result) = reply else {
                            bail!("prior Arcus IOC lacks positive terminal evidence");
                        };
                        ensure!(
                            !result.reason.as_deref().is_some_and(looks_like_rate_limit),
                            "prior Arcus IOC rate limited"
                        );
                        ensure!(
                            result
                                .exchange_order_id
                                .as_deref()
                                .is_some_and(|id| !id.trim().is_empty())
                                && crate::strategy::pair_basis::dispatch::terminal_matches(
                                    &req, oid, &result
                                ),
                            "contradictory prior Arcus IOC terminal"
                        );
                        Ok(result)
                    });
                    let result = budget.probe_arcus_prior(oid.is_some(), lookup).await?;
                    ensure!(
                        sweep.terminals.insert(cid.clone(), result).is_none(),
                        "duplicate prior Arcus IOC"
                    );
                }
            }
        }
        sweep.check_originals(prior)?;
        if sweep.has_prior_ioc() {
            sweep.prior_budget = Some(tokio::sync::Mutex::new(budget));
        }
        Ok(sweep)
    }
}

/// Hold the original snapshot until the compare-under-lock append.
#[derive(Clone)]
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
    /// Check the raw adapter result before sanitization or a concurrent
    /// throttle can hide an explicit veto. This only marks an existing
    /// pending intent. It never writes a venue outcome or a new session.
    fn check_lineage(
        &self,
        opts: &PairPortfolioFlattenOptions,
        venue: VenueKind,
        cid: &str,
        reply: Result<RecoveryLookup>,
    ) -> Result<RecoveryLookup> {
        let conflict = match &reply {
            Err(err) => dispatch::arcus_lineage_error(venue, err),
            Ok(RecoveryLookup::Terminal(result)) => {
                dispatch::arcus_lineage_reply(venue, cid, result)
            }
            _ => false,
        };
        if conflict {
            ensure!(
                opts.reconcile_journal,
                "conflict requires journal reconciliation"
            );
            let marked = crate::runtime::RecoveryJournal::record_pair_basis_conflict_checked(
                &self.path,
                &self.scan,
                cid,
                ns(),
            );
            // Preserve a concurrent throttle even if persisting the veto
            // fails. The sweep independently checks physical HTTP headers.
            if matches!(&reply, Err(e) if looks_like_rate_limit(&verification_error(e))) {
                marked.context("order recovery rate limited")?;
                bail!("order recovery rate limited with conflicting evidence");
            }
            marked?;
            bail!("conflicting journal evidence");
        }
        reply
    }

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
        // Main and emergency journals are both checked before the first
        // cancellation. Do not start a new attempt over a disputed receipt.
        ensure!(
            !self.scan.unresolved.values().any(|item| item.conflicting),
            "conflicting journal evidence"
        );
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

    fn request<'a>(
        &self,
        cid: &str,
        item: &'a JournalPendingIntent,
        namespace: OrderNamespace,
        epoch: u16,
        ports: [&'a dyn VenuePort; 2],
    ) -> Result<Request<'a>> {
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
        let (leg, purpose) = namespace.recover_order(cid, epoch, self.emergency)?;
        // A modified intent must not route a shutdown IOC around the barrier.
        if matches!(purpose, OrderPurpose::Shutdown | OrderPurpose::Flatten) {
            ensure!(
                reduce_only && tif == OrderTimeInForce::Ioc,
                "invalid recovery IOC"
            );
        }
        let port = ports[usize::from(leg == LegRole::Hedge)];
        ensure!(
            venue == port.spec().venue.as_str()
                && market == port.spec().market
                && account == port.recovery_scope().as_deref().unwrap_or("-"),
            "recovery venue, account or identity mismatch"
        );
        let req = VenueOrderReq {
            client_order_id: cid.to_owned(),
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
        Ok(Request {
            req,
            port,
            market_id: *market_id,
            journal_ns: *journal_ns,
            market,
            account,
        })
    }

    pub async fn collect(
        self,
        cfg: &PairBasisConfig,
        scope: OrderIdentityScope<'_>,
        ports: [&dyn VenuePort; 2],
        opts: &PairPortfolioFlattenOptions,
        flat_rounds: usize,
        sweep: &RecoverySweep,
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
        // Emergency proofs can precede a new epoch. Keep all prior IOC
        // rechecks under the same stop-page limit, deadline and read pool.
        let fences = &sweep.fences;
        for (cid, item) in &self.scan.unresolved {
            let Request {
                req,
                port,
                market_id,
                journal_ns,
                market,
                account,
            } = self.request(cid, item, namespace, epoch, ports)?;
            let oid = item.order_id.as_deref();
            let lookup = fences.run(port.spec().venue, async {
                let raw = if sweep.has_prior_ioc() {
                    ensure!(
                        port.spec().venue == VenueKind::Arcus && sweep.terminals.contains_key(cid),
                        "unproven intent during prior IOC recheck"
                    );
                    port.shutdown_lookup(&req, oid, market_id, journal_ns).await
                } else {
                    port.recovery_lookup(&req, oid, market_id, journal_ns).await
                };
                let reply = self.check_lineage(opts, port.spec().venue, cid, raw)?;
                if let RecoveryLookup::Terminal(result) = &reply
                    && result.reason.as_deref().is_some_and(looks_like_rate_limit)
                {
                    bail!("order recovery rate limited");
                }
                Ok(reply)
            });
            let observation = if sweep.has_prior_ioc() {
                sweep
                    .prior_budget
                    .as_ref()
                    .context("missing prior IOC budget")?
                    .lock()
                    .await
                    .probe_arcus_prior(oid.is_some(), lookup)
                    .await
            } else {
                lookup.await
            }
            .map_err(|err| anyhow::Error::msg(verification_error(&err)))
            .context("order recovery lookup failed")?;
            if let Some(first) = sweep.terminals.get(cid) {
                ensure!(
                    matches!(&observation, RecoveryLookup::Terminal(next) if next == first),
                    "Arcus prior terminal changed during recovery"
                );
            }
            match observation {
                RecoveryLookup::Terminal(result) => {
                    ensure!(
                        (port.spec().venue != VenueKind::Arcus
                            || result
                                .exchange_order_id
                                .as_deref()
                                .is_some_and(|id| !id.trim().is_empty()))
                            && dispatch::terminal_matches(&req, oid, &result),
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
                            && req.tif == OrderTimeInForce::Ioc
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
    fn flatten_clock_rollback_stays_latched_across_sibling_polls() -> Result<()> {
        let clock = FlattenClock::new();
        assert_eq!(clock.sample(10)?, 10);
        assert_eq!(clock.sample(10)?, 10);
        assert!(clock.sample(9).is_err());
        assert!(clock.sample(11).is_err());
        assert!(FlattenClock::new().sample(0).is_err());
        Ok(())
    }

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
