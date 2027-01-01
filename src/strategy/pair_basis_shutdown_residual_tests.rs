//! Matched residuals require *new* authority on both sides and a new pair of
//! reduce-only intents. A verified partial receipt is never replayed.
use super::*;
use crate::runtime::venue_port::ShutdownOrderPool;
use crate::strategy::pair_basis::ShutdownBudget;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

struct PartialPort {
    sim: SimVenuePort,
    fault: &'static str,
    primary: bool,
    pools: AtomicUsize,
    terminal: Mutex<Option<VenueOrderResult>>,
}

#[async_trait]
impl VenuePort for PartialPort {
    fn spec(&self) -> &VenueMarketSpec {
        self.sim.spec()
    }
    async fn fetch_book(&self, now: u64) -> Result<NormalizedLegBook> {
        if self.fault == "book_429" && self.primary && !self.sim.submitted_orders().is_empty() {
            tokio::task::yield_now().await;
        }
        let mut live = self.sim.fetch_book(now).await?;
        if !self.sim.submitted_orders().is_empty() {
            assert!(self.sim.account_queries() >= 2, "no post-match fence");
            live = book(now, "101", "101.1");
            match (self.primary, self.fault) {
                (true, "stale_book") => live.receipt_ms -= 1,
                (false, "stale_source") => live.source_ms -= 20_000,
                (true, "regressed") => live.source_ms = T - 1,
                (false, "book_429") => bail!("HTTP 429"),
                (false, "book_hang") => return std::future::pending().await,
                (false, "cap") => live = book(now, "400", "401"),
                _ => {}
            }
        }
        Ok(live)
    }
    fn has_fast_book_feed(&self) -> bool {
        matches!(self.fault, "shm" | "shm_stuck")
    }
    fn try_read_fast_book(&self, now: u64) -> Option<NormalizedLegBook> {
        assert_eq!(self.sim.account_queries(), 2);
        Some(if now < T + 40 || self.fault == "shm_stuck" {
            book(T - 1, "100", "100.1")
        } else {
            book(now, "101", "101.1")
        })
    }
    async fn fetch_account(&self, now: u64) -> Result<VenueAccountState> {
        let mut state = self.sim.fetch_account(now).await?;
        if !self.sim.submitted_orders().is_empty() {
            match (self.primary, self.fault) {
                (false, "open") => state.open_orders_count = 1,
                (true, "conflict") => state.position_qty = Decimal::ZERO,
                (false, "stale") => state.observed_at_ms -= 1,
                (true, "future") => state.observed_at_ms += 1,
                (false, "untrusted") => state.is_authoritative = false,
                (true, "account_429") => bail!("HTTP 429"),
                (false, "account_hang") => return std::future::pending().await,
                (false, "deadline") => tokio::time::sleep(Duration::from_millis(100)).await,
                _ => {}
            }
        }
        Ok(state)
    }
    async fn shutdown_order_pool(&self) -> Result<Option<ShutdownOrderPool>> {
        let n = self.pools.fetch_add(1, Ordering::Relaxed);
        assert_eq!(self.spec().venue, VenueKind::Arcus);
        assert!(n < 2);
        let mut value = ShutdownOrderPool {
            used: n as u64,
            cap: 10,
            next_available_ms: Some(0),
        };
        if n == 1 {
            match self.fault {
                "pool_unknown" => return Ok(None),
                "pool_empty" => {
                    value.used = value.cap;
                    value.next_available_ms = Some(20);
                }
                "pool_delay" => value.next_available_ms = Some(1),
                "pool_429" => bail!("HTTP 429"),
                "pool_header" => guards::receive_429()?,
                "pool_hang" => return std::future::pending().await,
                _ => {}
            }
        }
        Ok(Some(value))
    }
    async fn cancel_all(&self) -> Result<usize> {
        self.sim.cancel_all().await
    }
    async fn submit_with_journal(
        &self,
        req: &VenueOrderReq,
        before: &mut BeforeSend<'_>,
    ) -> Result<VenueOrderResult> {
        let mut wire = req.clone();
        if matches!(self.fault, "bad_direct" | "bad_recovered") {
            // Native preparation improves the cap. A fill at the original
            // requested price fits the request but violates the signed IOC.
            wire.limit_price += Decimal::new(if req.is_buy { -1 } else { 1 }, 2);
        }
        before(&wire, None)?;
        if self.primary && self.fault == "submit_lineage" {
            return Err(anyhow::anyhow!("arcus_order_lineage_conflict").context("after journal"));
        }
        let mut ack = self.submit_order(&wire).await?;
        if self.primary && self.fault.starts_with("history_") {
            let mut history = ack.clone();
            match self.fault {
                "history_no_id" => history.exchange_order_id = None,
                "history_blank_id" => history.exchange_order_id = Some(" ".into()),
                _ => {}
            }
            *self.terminal.lock().unwrap() = Some(history);
            if self.fault != "history_known_lineage" {
                ack.exchange_order_id = None;
            }
            ack.status = VenueOrderStatus::UncertainTimeout;
            ack.filled_qty = Decimal::ZERO;
            ack.avg_fill_price = None;
        }
        match self.fault {
            "bad_direct" | "bad_recovered" => ack.avg_fill_price = Some(req.limit_price),
            "zero_price" => ack.avg_fill_price = Some(Decimal::ZERO),
            "priced_reject" => {
                ack.status = VenueOrderStatus::Rejected;
                ack.filled_qty = Decimal::ZERO;
                ack.avg_fill_price = Some(wire.limit_price);
            }
            _ => {}
        }
        if matches!(
            self.fault,
            "bad_recovered" | "oid_changed" | "oid_absent" | "oid_blank"
        ) {
            let mut history = ack.clone();
            match self.fault {
                "oid_changed" => history.exchange_order_id = Some("replacement-oid".into()),
                "oid_absent" => history.exchange_order_id = None,
                "oid_blank" => history.exchange_order_id = Some(" ".into()),
                _ => {}
            }
            *self.terminal.lock().unwrap() = Some(history);
            ack.filled_qty = Decimal::ZERO;
            ack.status = VenueOrderStatus::UncertainTimeout;
            ack.avg_fill_price = None;
        }
        Ok(ack)
    }
    async fn submit_order(&self, req: &VenueOrderReq) -> Result<VenueOrderResult> {
        let previous = self.sim.submitted_orders();
        assert!(previous.len() < 2 && req.reduce_only && req.tif == OrderTimeInForce::Ioc);
        assert_eq!(req.is_buy, self.sim.position().is_sign_negative());
        if let Some(old) = previous.first() {
            assert_ne!(old.client_order_id, req.client_order_id);
            assert_ne!(old.limit_price, req.limit_price);
            let size = self.sim.position().abs();
            assert_eq!(size, Decimal::new(2, 1));
            let expected = if self.fault == "again" && !self.primary {
                size / Decimal::TWO
            } else {
                size
            };
            assert_eq!(req.qty, expected);
            assert_eq!(
                self.sim.book_queries(),
                if self.has_fast_book_feed() { 1 } else { 2 }
            );
            assert_eq!(self.sim.account_queries(), 2);
            // Match at the same refreshed touch supplied by both book feeds.
            self.sim.set_book(book(T, "101", "101.1"));
        }
        let mut ack = self.sim.submit_order(req).await?;
        if self.primary && previous.is_empty() {
            match self.fault {
                "missing_id" => ack.exchange_order_id = None,
                "timeout_hint" => ack.reason = Some("timed out".into()),
                "submit_hint" => ack.reason = Some("HTTP 429".into()),
                "recovered" => {
                    *self.terminal.lock().unwrap() = Some(ack.clone());
                    ack.filled_qty = Decimal::ZERO;
                    ack.status = VenueOrderStatus::UncertainTimeout;
                    ack.avg_fill_price = None;
                }
                _ => {}
            }
        }
        Ok(ack)
    }
    async fn shutdown_lookup(
        &self,
        _: &VenueOrderReq,
        oid: Option<&str>,
        _: u32,
        _: JournalNs,
    ) -> Result<RecoveryLookup> {
        if self.fault.starts_with("history_") {
            assert!(self.primary);
            assert_eq!(oid.is_some(), self.fault == "history_known_lineage");
            let history = self.terminal.lock().unwrap().take().unwrap();
            match self.fault {
                "history_known_lineage" | "history_lineage" | "history_lineage_limit" => {
                    if self.fault == "history_lineage_limit" {
                        guards::receive_429()?;
                    }
                    return Err(anyhow::anyhow!("arcus_order_lineage_conflict").context("lookup"));
                }
                "history_unrelated" => bail!("transport error: arcus_order_lineage_conflict"),
                _ => return Ok(RecoveryLookup::Terminal(history)),
            }
        }
        assert!(matches!(
            self.fault,
            "recovered" | "bad_recovered" | "oid_changed" | "oid_absent" | "oid_blank"
        ));
        Ok(RecoveryLookup::Terminal(
            self.terminal.lock().unwrap().take().unwrap(),
        ))
    }
}

#[tokio::test(start_paused = true)]
async fn shutdown_arcus_lineage_errors_survive_restart_and_history_requires_native_id() -> Result<()>
{
    for fault in [
        "submit_lineage",
        "history_lineage",
        "history_known_lineage",
        "history_lineage_limit",
        "history_unrelated",
        "history_no_id",
        "history_blank_id",
        "history_valid",
    ] {
        let (mut cfg, _, h) = matched_pair()?;
        cfg.primary = spec(VenueKind::Arcus, "NVDA-USD");
        let p = SimVenuePort::new(cfg.primary.clone(), 200.)?;
        p.set_book(book(T, "100", "100.1"));
        let q = Decimal::new(2, 1);
        p.set_position(q);
        h.set_position(-q);
        let primary = PartialPort {
            sim: p.clone(),
            primary: true,
            fault,
            pools: AtomicUsize::new(0),
            terminal: Mutex::default(),
        };
        let (dir, journal) = temp_journal("arcus_lineage", T);
        let mut slot =
            PairBasisCoordinator::new(cfg, primary, h.clone(), 400., 20_000, Some(journal))?;
        let mut budget = ShutdownBudget::for_portfolio(ShutdownBudget::mono_now(), 38);
        budget.set_recent_load((0, 0));
        let accounts = (p.fetch_account(T).await, h.fetch_account(T).await);
        let (sent, result) = slot
            .flatten_prepared_in(T, &(Ok(0), Ok(0)), &accounts, &mut budget)
            .await;
        assert!(sent && slot.primary.terminal.lock().unwrap().is_none());
        let valid = fault == "history_valid";
        assert_eq!(result.is_ok(), valid, "{fault}: {result:?}");
        assert_eq!(slot.shutdown_state.unverified, !valid, "{fault}");
        assert_eq!(
            p.submitted_orders().len(),
            usize::from(fault != "submit_lineage")
        );
        assert_eq!(h.submitted_orders().len(), usize::from(valid), "{fault}");
        assert_eq!(
            budget.write_fenced(VenueKind::Arcus),
            fault == "history_lineage_limit"
        );
        if !valid {
            p.set_position(Decimal::ZERO);
            h.set_position(Decimal::ZERO);
        }
        let verified = slot.finalize_clean_shutdown_verification(
            T + 1,
            (Ok(0), Ok(0)),
            (p.fetch_account(T + 1).await, h.fetch_account(T + 1).await),
        );
        drop(slot);
        let path = dir.join("journal.jsonl");
        let scan = crate::runtime::RecoveryJournal::inspect_recovery(&path)?;
        let clean = ExecutionJournal::check_clean_restart(&path).is_ok();
        std::fs::remove_dir_all(dir)?;
        assert_eq!(verified.is_ok(), valid, "{fault}");
        assert_eq!(clean, valid, "{fault}");
        assert_eq!(scan.unresolved.len(), usize::from(!valid), "{fault}");
        if let Some(item) = scan.unresolved.values().next() {
            assert_eq!(item.conflicting, fault.contains("lineage"), "{fault}");
            assert_eq!(item.order_id.is_some(), fault == "history_known_lineage");
        }
    }
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn shutdown_inconsistent_fill_price_keeps_intent_open_and_hedge_protected() -> Result<()> {
    for fault in ["bad_direct", "bad_recovered", "zero_price", "priced_reject"] {
        check_disputed_receipt(fault, true).await?;
    }
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn shutdown_changed_oid_persists_conflict_while_missing_oid_only_blocks() -> Result<()> {
    for fault in ["oid_changed", "oid_absent", "oid_blank"] {
        check_disputed_receipt(fault, fault == "oid_changed").await?;
    }
    Ok(())
}

async fn check_disputed_receipt(fault: &'static str, conflict: bool) -> Result<()> {
    for (sign, locked) in [(1, false), (-1, false), (1, true), (-1, true)] {
        let (mut cfg, _, h) = matched_pair()?;
        cfg.primary = spec(VenueKind::Arcus, "NVDA-USD");
        let p = SimVenuePort::new(cfg.primary.clone(), 200.)?;
        p.set_book(book(T, "100", "100.1"));
        let q = Decimal::new(2 * sign, 1);
        p.set_position(q);
        h.set_position(if locked { -q - q } else { -q });
        let wrap = |sim, primary| PartialPort {
            sim,
            primary,
            fault,
            pools: AtomicUsize::new(0),
            terminal: Mutex::default(),
        };
        let (dir, journal) = temp_journal("bad_stop_price", T);
        let mut slot = PairBasisCoordinator::new(
            cfg,
            wrap(p.clone(), true),
            wrap(h.clone(), false),
            400.,
            20_000,
            Some(journal),
        )?;
        slot.core
            .reconcile_positions(p.position(), h.position(), T, T, T);
        let mut budget = ShutdownBudget::for_portfolio(ShutdownBudget::mono_now(), 38);
        budget.set_recent_load((0, 0));
        if locked {
            budget.rate_limited(VenueKind::Arcus);
        }
        let accounts = (p.fetch_account(T).await, h.fetch_account(T).await);
        let (sent, result) = slot
            .flatten_prepared_in(T, &(Ok(0), Ok(0)), &accounts, &mut budget)
            .await;
        let unverified = slot.shutdown_state.unverified && slot.shutdown_dispatched();
        let retried = unverified
            && slot
                .flatten_prepared_in(T, &(Ok(0), Ok(0)), &accounts, &mut budget)
                .await
                .0;
        let lookup_complete = slot.primary.terminal.lock().unwrap().is_none()
            && slot.hedge.terminal.lock().unwrap().is_none();
        let pending = slot.journal.as_ref().unwrap().unresolved_count();
        drop(slot);
        let path = dir.join("journal.jsonl");
        let log = std::fs::read_to_string(&path)?;
        let restart = ExecutionJournal::check_clean_restart(&path);
        let scan = crate::runtime::RecoveryJournal::inspect_recovery(&path)?;
        std::fs::remove_dir_all(dir)?;
        assert_eq!(pending, 1, "{fault} sign={sign} locked={locked}");
        assert!(sent && unverified && result.is_err() && !retried && lookup_complete);
        assert!(restart.is_err() && !log.contains("intent_terminal"));
        assert_eq!(scan.unresolved.len(), 1);
        let item = scan.unresolved.values().next().unwrap();
        assert_eq!(
            item.conflicting, conflict,
            "{fault} sign={sign} locked={locked}"
        );
        assert!(item.order_id.is_some());
        assert_ne!(item.order_id.as_deref(), Some("replacement-oid"));
        assert_eq!(
            log.contains(aleph_exec::journal::PAIR_BASIS_RECEIPT_CONFLICT),
            conflict
        );
        assert_eq!(p.submitted_orders().len(), usize::from(!locked));
        assert_eq!(h.submitted_orders().len(), usize::from(locked));
        assert_eq!(budget.is_rate_limited(VenueKind::Arcus), locked);
        assert!(!budget.is_rate_limited(VenueKind::Entropy));
    }
    Ok(())
}

async fn exercise(fault: &'static str, arcus: bool, sign: i64) -> Result<()> {
    let (mut cfg, _, h) = matched_pair()?;
    if arcus {
        cfg.primary = spec(VenueKind::Arcus, "NVDA-USD");
    }
    let p = SimVenuePort::new(cfg.primary.clone(), 200.)?;
    p.set_book(book(T, "100", "100.1"));
    p.set_position(Decimal::new(4 * sign, 1));
    h.set_position(Decimal::new(
        if fault == "unequal" { -45 } else { -40 } * sign,
        2,
    ));
    let half = || SimOrderOutcome::FillRatio(Decimal::new(5, 1));
    p.push_outcome(half());
    match fault {
        "again" => p.push_outcome(half()),
        "hedge_partial" => h.push_outcome(half()),
        _ => {}
    }
    let wrap = |sim, primary| PartialPort {
        sim,
        primary,
        fault,
        pools: AtomicUsize::new(0),
        terminal: Mutex::default(),
    };
    let (dir, journal) = temp_journal("paired_residual", T);
    let mut c = PairBasisCoordinator::new(
        cfg,
        wrap(p.clone(), true),
        wrap(h.clone(), false),
        400.,
        20_000,
        (fault != "no_journal").then_some(journal),
    )?;
    let start = ShutdownBudget::mono_now();
    let mut budget = ShutdownBudget::new(start);
    budget.set_recent_load(if fault == "pressure" {
        (0, 800)
    } else {
        (0, 0)
    });
    if fault == "deadline" {
        budget.write_until = start + Duration::from_millis(3050);
    }
    let until = (budget.write_until, budget.verify_until);
    let snapshots = (p.fetch_account(T).await, h.fetch_account(T).await);
    let (sent, result) = c
        .flatten_prepared_in(T, &(Ok(0), Ok(0)), &snapshots, &mut budget)
        .await;
    assert!(sent, "{fault}: {result:?}");
    assert_eq!(until, (budget.write_until, budget.verify_until));
    let clean = matches!(fault, "normal" | "shm");
    assert_eq!(result.is_ok(), clean, "{fault}: {result:?}");
    let expected = if clean || fault == "again" { 2 } else { 1 };
    assert_eq!(p.submitted_orders().len(), expected, "{fault}");
    let disputed = fault == "submit_hint";
    // A nominal partial fill carrying a 429 is still an unknown dispatch.
    // Prohibit both the dependent hedge and the residual pair.
    assert_eq!(
        h.submitted_orders().len(),
        if disputed { 0 } else { expected },
        "{fault}"
    );
    if disputed {
        assert_eq!(c.primary.pools.load(Ordering::Relaxed), 1);
        assert!(c.shutdown_state.unverified);
    }
    if expected == 2 {
        assert_eq!(
            c.primary.pools.load(Ordering::Relaxed),
            if arcus { 2 } else { 0 }
        );
        assert_eq!(p.position(), -h.position());
        assert_eq!(p.position().is_zero(), clean);
    }
    if matches!(
        fault,
        "pool_empty"
            | "pool_delay"
            | "pool_429"
            | "pool_header"
            | "pool_unknown"
            | "pool_hang"
            | "account_429"
            | "submit_hint"
    ) {
        assert!(budget.is_rate_limited(VenueKind::Arcus), "{fault}");
    }
    if fault == "book_429" {
        assert!(budget.is_rate_limited(VenueKind::Entropy));
        assert_eq!(p.book_queries(), 1 + usize::from(arcus));
    }
    if let Some(j) = c.journal.as_ref() {
        assert_eq!(j.unresolved_count(), usize::from(disputed), "{fault}");
    }
    if clean {
        c.verify_clean_shutdown(T + 1000).await?;
    }
    drop(c);
    assert_eq!(
        ExecutionJournal::check_clean_restart(&dir.join("journal.jsonl")).is_ok(),
        clean
    );
    std::fs::remove_dir_all(dir)?;
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn shutdown_concurrent_residual_books_stop_deferred_same_family_requests() -> Result<()> {
    exercise("book_429", true, 1).await?;
    exercise("book_429", false, 1).await
}

#[tokio::test(start_paused = true)]
async fn shutdown_matched_residual_one_bounded_pair_after_two_direct_terminals() -> Result<()> {
    for sign in [-1, 1] {
        for arcus in [false, true] {
            exercise("normal", arcus, sign).await?;
            exercise("shm", arcus, sign).await?;
            exercise("again", arcus, sign).await?;
        }
    }
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn shutdown_matched_residual_refuses_any_missing_authority_or_headroom() -> Result<()> {
    for fault in [
        "missing_id",
        "timeout_hint",
        "submit_hint",
        "recovered",
        "hedge_partial",
        "unequal",
        "no_journal",
        "pool_empty",
        "pool_delay",
        "pool_429",
        "pool_header",
        "pool_unknown",
        "pool_hang",
        "pressure",
        "deadline",
        "open",
        "conflict",
        "stale",
        "future",
        "untrusted",
        "account_429",
        "account_hang",
        "stale_book",
        "stale_source",
        "regressed",
        "shm_stuck",
        "book_429",
        "book_hang",
        "cap",
    ] {
        exercise(fault, true, 1).await?;
    }
    Ok(())
}
