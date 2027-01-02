//! Simulated ports only. No CLI, exchange client or account is involved.
use super::*;
use crate::runtime::venue_port::adapters::SimVenuePort;
use crate::runtime::venue_port::{RecoveryLookup, VenueKind, VenueMarketSpec, VenueOrderResult};
use crate::strategy::basis_core::NormalizedLegBook;
use crate::strategy::pair_basis::test_support::{test_book_sz, test_cfg, test_spec};
use async_trait::async_trait;
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

#[path = "pair_basis_portfolio_flatten_prior_tests.rs"]
mod prior_tests;

#[derive(Clone)]
struct Port {
    sim: SimVenuePort,
    lookups: Arc<AtomicUsize>,
    fault: &'static str,
}

fn receive_429() -> Result<()> {
    let response = tokio_tungstenite::tungstenite::http::Response::builder()
        .status(429)
        .body(Vec::<u8>::new())?;
    crate::order_budget::rest_load::ArcusHttp::default().received(&response.into());
    Ok(())
}

#[async_trait]
impl VenuePort for Port {
    fn spec(&self) -> &VenueMarketSpec {
        self.sim.spec()
    }
    fn recovery_scope(&self) -> Option<String> {
        Some("synthetic".into())
    }
    async fn recovery_lookup(
        &self,
        req: &VenueOrderReq,
        _: Option<&str>,
        _: u32,
        _: aleph_domain::JournalNs,
    ) -> Result<RecoveryLookup> {
        let lookup = self.lookups.fetch_add(1, Ordering::Relaxed) + 1;
        let first = lookup == 1;
        let reason = match self.fault {
            "lineage" | "last-lineage" | "last-lineage-limit"
                if !first || self.fault == "lineage" =>
            {
                if self.fault == "last-lineage-limit" {
                    receive_429()?;
                }
                return Err(anyhow::anyhow!("arcus_order_lineage_conflict").context("lookup"));
            }
            "last-lineage" | "last-lineage-limit" => None,
            "lineage-status" => Some("arcus_order_lineage_conflict".into()),
            "missing" => return Ok(RecoveryLookup::NotFound),
            "timeout" => return std::future::pending().await,
            "final-timeout" if !first => return std::future::pending().await,
            "final-timeout" => None,
            "final-header" if !first => {
                receive_429()?;
                None
            }
            "third-header" if lookup == 3 => {
                receive_429()?;
                None
            }
            "changed-fill" | "third-header" | "third-changed" => None,
            "final-header" | "changed" | "missing-id" => None,
            "lookup" => anyhow::bail!("synthetic HTTP 429"),
            "terminal-limit" => Some("HTTP 429".into()),
            "terminal-header" => {
                receive_429()?;
                None
            }
            "terminal-ok" | "prior-filled" | "prior-partial" => None,
            _ => panic!("unexpected synthetic lookup"),
        };
        use crate::runtime::venue_port::VenueOrderStatus;
        let (status, filled_qty) = match self.fault {
            "changed-fill" if !first => (VenueOrderStatus::Filled, req.qty),
            "prior-filled" => (VenueOrderStatus::Filled, req.qty),
            "prior-partial" => (VenueOrderStatus::PartialFill, Decimal::new(4, 2)),
            _ => (VenueOrderStatus::Rejected, Decimal::ZERO),
        };
        Ok(RecoveryLookup::Terminal(VenueOrderResult {
            client_order_id: req.client_order_id.clone(),
            exchange_order_id: match (self.fault, first) {
                ("missing-id", _) => None,
                ("changed", false) => Some("other".into()),
                ("third-changed", _) if lookup == 3 => Some("other".into()),
                _ => Some("confirmed".into()),
            },
            status,
            filled_qty,
            avg_fill_price: (!filled_qty.is_zero()).then_some(req.limit_price),
            reason,
        }))
    }
    async fn fetch_account(&self, ms: u64) -> Result<VenueAccountState> {
        if self.fault == "account" {
            anyhow::bail!("synthetic HTTP 429");
        }
        let mut snap = self.sim.fetch_account(ms).await?;
        prior_tests::inject_inventory_fault(self, &mut snap)?;
        snap.observed_at_ms = match (self.fault, self.sim.account_queries()) {
            ("verify-header", 2) => {
                receive_429()?;
                snap.observed_at_ms
            }
            ("verify-err", 2) => anyhow::bail!("synthetic verification unavailable"),
            ("pre-cancel", 1) | ("pre-submit", 2) => 1,
            ("missing-initial", 1) | ("missing-final", 2) => 0,
            ("future-initial", 1) | ("future-final", 2) => u64::MAX,
            _ => snap.observed_at_ms,
        };
        Ok(snap)
    }
    async fn cancel_all(&self) -> Result<usize> {
        if self.fault == "defer" {
            tokio::task::yield_now().await;
        }
        let n = self.sim.cancel_all().await?;
        if self.fault == "cancel" {
            anyhow::bail!("synthetic HTTP 429");
        }
        Ok(n)
    }
    async fn fetch_book(&self, ms: u64) -> Result<NormalizedLegBook> {
        if self.fault == "defer" {
            tokio::task::yield_now().await;
        }
        if self.fault == "book-header" {
            // A fallback quote can be ready on the very same poll as a 429.
            receive_429()?;
        }
        self.sim.fetch_book(ms).await
    }
    async fn submit_with_journal_urgent(
        &self,
        req: &VenueOrderReq,
        before_send: &mut crate::runtime::venue_port::BeforeSend<'_>,
    ) -> Result<VenueOrderResult> {
        if self.fault == "prepare-header" {
            receive_429()?;
        }
        self.submit_with_journal(req, before_send).await
    }
    async fn submit_order(&self, req: &VenueOrderReq) -> Result<VenueOrderResult> {
        assert!(req.reduce_only && req.tif == OrderTimeInForce::Ioc);
        let mut ack = self.sim.submit_order(req).await?;
        match self.fault {
            "receipt" => ack.reason = Some("HTTP 429".into()),
            "error" => anyhow::bail!("synthetic HTTP 429"),
            "header" => receive_429()?,
            _ => {}
        }
        Ok(ack)
    }
}

#[tokio::test]
async fn flatten_arcus_lineage_error_blocks_recovery_across_restart() -> Result<()> {
    for emergency in [false, true] {
        for fault in [
            "lineage",
            "lineage-status",
            "last-lineage",
            "last-lineage-limit",
        ] {
            let dir = std::env::temp_dir().join(format!("lineage-{}", uuid::Uuid::new_v4()));
            let failed = slot("NVDA", true, fault)?;
            failed.1.sim.set_position(Decimal::ZERO);
            failed.2.sim.set_position(Decimal::ZERO);
            let path = if emergency {
                seed_unresolved(&dir, &failed)?;
                dir.join("NVDA.flatten.journal.jsonl")
            } else {
                seed_shutdown(&dir, &failed, "ioc")?;
                dir.join("NVDA.journal.jsonl")
            };
            let opts = PairPortfolioFlattenOptions {
                state_dir: dir.clone(),
                confirm_live_canary: true,
                reconcile_journal: true,
                verify_rounds: 1,
                verify_delay_ms: 0,
                ..Default::default()
            };
            run_portfolio_flatten_with_ports("limited", vec![failed.clone()], &opts)
                .await
                .expect_err(fault);
            let final_read = fault.starts_with("last-");
            assert_eq!(
                failed.1.lookups.load(Ordering::Relaxed),
                1 + usize::from(final_read)
            );
            for p in [&failed.1, &failed.2] {
                assert_eq!(p.sim.cancel_calls(), usize::from(final_read));
                assert!(p.sim.submitted_orders().is_empty());
            }
            let snapshot = crate::runtime::RecoveryJournal::inspect_recovery(&path)?;
            assert_eq!(snapshot.unresolved.len(), 1);
            assert!(snapshot.unresolved.values().next().unwrap().conflicting);
            let fresh = slot("NVDA", true, "terminal-ok")?;
            run_portfolio_flatten_with_ports("limited", vec![fresh.clone()], &opts)
                .await
                .expect_err(fault);
            assert_eq!(fresh.1.lookups.load(Ordering::Relaxed), 0);
            for p in [fresh.1, fresh.2] {
                assert_eq!(p.sim.cancel_calls(), 0);
                assert!(p.sim.submitted_orders().is_empty());
            }
            assert_eq!(
                crate::runtime::RecoveryJournal::inspect_recovery(&path)?,
                snapshot
            );
            std::fs::remove_dir_all(dir)?;
        }
    }
    Ok(())
}

#[tokio::test]
async fn flatten_clock_invalid_snapshot_cannot_size_one_leg_or_clear_a_recovery() -> Result<()> {
    for (fault, initial) in [
        ("pre-cancel", true),
        ("missing-initial", true),
        ("future-initial", true),
        ("pre-submit", false),
        ("missing-final", false),
        ("future-final", false),
    ] {
        let bad = slot("NVDA", true, fault)?;
        let good = slot("AMD", false, "ok")?;
        let dir = std::env::temp_dir().join(format!("flatten-time-{}", uuid::Uuid::new_v4()));
        let opts = PairPortfolioFlattenOptions {
            state_dir: dir.clone(),
            confirm_live_canary: true,
            reconcile_journal: true,
            verify_rounds: 3,
            verify_delay_ms: 0,
            ..Default::default()
        };
        let err = run_portfolio_flatten_with_ports("clock", vec![bad.clone(), good.clone()], &opts)
            .await
            .expect_err("invalid timestamp must fail closed even if later reads recover");
        assert!(
            err.to_string().contains("flatten account outside"),
            "{fault}"
        );
        for leg in [&bad.1, &bad.2] {
            assert_eq!(
                leg.sim.submitted_orders().len(),
                usize::from(!initial),
                "{fault}"
            );
        }
        let journal = dir.join("NVDA.flatten.journal.jsonl");
        if initial {
            assert!(!journal.exists());
        } else {
            assert!(journal.exists());
            assert!(aleph_exec::ExecutionJournal::check_clean_restart(&journal).is_err());
        }
        assert_eq!(good.1.sim.submitted_orders().len(), 1);
        assert_eq!(good.2.sim.submitted_orders().len(), 1);
        let other = dir.join("AMD.flatten.journal.jsonl");
        assert!(other.exists());
        aleph_exec::ExecutionJournal::check_clean_restart(&other)?;
        std::fs::remove_dir_all(dir)?;
    }
    Ok(())
}

#[tokio::test]
async fn flatten_clock_accepts_coalesced_reads_only_within_the_current_round() -> Result<()> {
    let s = slot("AMD", false, "ok")?;
    let early = s.1.fetch_account(10).await;
    let late = s.2.fetch_account(20).await;
    assert!(account_times_in_round(10, 20, [&early, &late]));
    assert!(!account_times_in_round(11, 20, [&late, &early]));
    assert!(!account_times_in_round(10, 19, [&early, &late]));
    Ok(())
}

fn slot(id: &str, arcus: bool, fault: &'static str) -> Result<(PairBasisConfig, Port, Port)> {
    let p = if arcus {
        VenueKind::Arcus
    } else {
        VenueKind::TradeXyz
    };
    let mut cfg = test_cfg(
        id,
        test_spec(p, &format!("{id}-USD")),
        test_spec(VenueKind::Entropy, &format!("io:{id}")),
    );
    cfg.dry_run = false;
    let make = |spec: &VenueMarketSpec, sign: i64, fault| -> Result<Port> {
        let sim = SimVenuePort::new(spec.clone(), 200.)?;
        sim.set_position(Decimal::new(sign, 1));
        sim.set_book(test_book_sz(
            SystemClock.now_unix_ms(),
            "100",
            "10",
            "100.1",
            "10",
        ));
        Ok(Port {
            sim,
            fault,
            lookups: Arc::default(),
        })
    };
    let p = make(&cfg.primary, 1, fault)?;
    let h = make(&cfg.hedge, -1, "defer")?;
    Ok((cfg, p, h))
}

#[tokio::test]
async fn flatten_sub_lot_never_rounds_up_to_a_full_order() -> Result<()> {
    let (_, p, h) = slot("NVDA", true, "ok")?;
    let step = Decimal::from(3);
    let below = step - Decimal::new(1, 28);
    for pos in [below, -below] {
        p.sim.set_position(pos);
        let err = reduce_leg(
            &p,
            (
                &recovery::RecoverySweep::default(),
                h.spec().venue,
                &FlattenClock::new(),
            ),
            0,
            p.fetch_account(SystemClock.now_unix_ms()).await?,
            None,
            step,
            30.0,
        )
        .await
        .expect_err("a sub-lot position must never reach order preparation");
        assert!(err.to_string().contains("below reduction step"), "{err}");
    }
    Ok(())
}

#[tokio::test]
async fn flatten_header_before_send_stops_both_legs_and_preserves_unrelated_slots() -> Result<()> {
    let mut sends = Vec::new();
    for fault in ["book-header", "prepare-header"] {
        let first = slot("NVDA", true, fault)?;
        let next = slot("MU", true, "ok")?;
        let healthy = slot("AMD", false, "ok")?;
        let dir = std::env::temp_dir().join(format!("flatten-before-{}", uuid::Uuid::new_v4()));
        let opts = PairPortfolioFlattenOptions {
            state_dir: dir.clone(),
            confirm_live_canary: true,
            verify_rounds: 1,
            verify_delay_ms: 0,
            ..Default::default()
        };
        run_portfolio_flatten_with_ports(
            "limited",
            vec![first.clone(), next.clone(), healthy.clone()],
            &opts,
        )
        .await
        .expect_err("a physical throttle must survive a successful adapter result");
        sends.push(
            [&first.1, &first.2, &next.1, &next.2, &healthy.1, &healthy.2]
                .map(|p| p.sim.submitted_orders().len()),
        );
        std::fs::remove_dir_all(dir)?;
    }
    assert_eq!(sends, [[0, 0, 0, 0, 1, 1]; 2]);
    Ok(())
}

#[tokio::test]
async fn flatten_fence_stops_same_family_sibling_and_subsequent_slots() -> Result<()> {
    for fault in ["cancel", "account", "receipt", "error", "header", "lookup"] {
        let arcus = fault == "header";
        let first = slot("NVDA", arcus, fault)?;
        let next = slot("MU", arcus, "ok")?;
        let dir = std::env::temp_dir().join(format!("flatten-limit-{}", uuid::Uuid::new_v4()));
        let opts = PairPortfolioFlattenOptions {
            state_dir: dir.clone(),
            confirm_live_canary: true,
            reconcile_journal: fault == "lookup",
            verify_rounds: 1,
            verify_delay_ms: 0,
            ..Default::default()
        };
        if fault == "lookup" {
            seed_unresolved(&dir, &first)?;
        }
        let mut slots = vec![first.clone(), next.clone()];
        let healthy = slot("AMD", false, "ok")?;
        if arcus {
            slots.push(healthy.clone());
        }
        let error = run_portfolio_flatten_with_ports("limited", slots, &opts)
            .await
            .expect_err("throttled flatten must stay unverified");
        assert!(
            error.to_string().contains("rate limited") || error.to_string().contains("fenced"),
            "{fault}"
        );
        assert_eq!(
            first.1.sim.submitted_orders().len(),
            usize::from(!matches!(fault, "cancel" | "account" | "lookup"))
        );
        assert!(first.2.sim.submitted_orders().is_empty(), "{fault}");
        assert!(next.2.sim.submitted_orders().is_empty(), "{fault}");
        if arcus {
            assert_eq!(healthy.1.sim.submitted_orders().len(), 1);
            assert_eq!(healthy.2.sim.submitted_orders().len(), 1);
        }
        if fault == "cancel" {
            assert_eq!(
                first.2.sim.cancel_calls() + next.1.sim.cancel_calls() + next.2.sim.cancel_calls(),
                0
            );
        }
        assert!(next.1.sim.submitted_orders().is_empty(), "{fault}");
        std::fs::remove_dir_all(dir)?;
    }
    Ok(())
}

fn seed_unresolved(dir: &std::path::Path, first: &(PairBasisConfig, Port, Port)) -> Result<()> {
    std::fs::create_dir_all(dir)?;
    let (cfg, p, h) = first;
    let attempt = Attempt::prepare(
        dir.join(format!("{}.flatten.journal.jsonl", cfg.pair_id)),
        &cfg.pair_id,
        OrderIdentityScope::portfolio("limited").namespace(cfg),
        [p, h],
    )?;
    attempt.append(
        aleph_exec::journal::ExecutionJournalRecord::IntentPendingCreate {
            client_id: attempt.ids[0].clone(),
            venue: p.spec().venue.as_str().to_owned(),
            market_id: 0,
            side: "sell".into(),
            qty: "0.1".into(),
            price: "100".into(),
            journal_ns: aleph_domain::JournalNs(SystemClock.now_unix_ms() * 1_000_000),
            kind: Some(format!("reduce_only:ioc:synthetic:{}", p.spec().market)),
        },
    )?;

    Ok(())
}

#[tokio::test]
async fn flatten_receipt_conflict_blocks_both_journals_before_cancel_or_new_epoch() -> Result<()> {
    use crate::strategy::pair_basis::ids::OrderPurpose;
    use aleph_domain::JournalNs;
    use aleph_exec::journal::{
        ExecutionJournal, ExecutionJournalRecord as Record, PAIR_BASIS_RECEIPT_CONFLICT,
    };
    for emergency in [false, true] {
        let first = slot("NVDA", true, "terminal-ok")?;
        let (cfg, p, h) = &first;
        let dir = std::env::temp_dir().join(format!("flatten-conflict-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir)?;
        let scope = OrderIdentityScope::portfolio("limited");
        let (file, track) = if emergency {
            ("NVDA.flatten.journal.jsonl", "pair_basis_flatten")
        } else {
            ("NVDA.journal.jsonl", scope.main_track())
        };
        let path = dir.join(file);
        let mut journal = ExecutionJournal::open_and_check_restart(&path)?;
        let ns = scope.namespace(cfg);
        let cid = ns.client_id(
            journal.session_epoch(),
            crate::runtime::venue_port::LegRole::Primary,
            if emergency {
                OrderPurpose::Flatten
            } else {
                OrderPurpose::Shutdown
            },
            1,
        )?;
        journal.write_session_start(ns.session_venue([p, h]), track, &cfg.pair_id, JournalNs(1))?;
        journal.append(&Record::IntentPendingCreate {
            client_id: cid.clone(),
            venue: p.spec().venue.as_str().into(),
            market_id: 0,
            side: "sell".into(),
            qty: "0.1".into(),
            price: "100".into(),
            journal_ns: JournalNs(2),
            kind: Some(format!("reduce_only:ioc:synthetic:{}", p.spec().market)),
        })?;
        journal.append(&Record::IntentAccepted202 {
            client_id: cid,
            order_id: None,
            journal_ns: JournalNs(3),
            http_status: None,
            status: Some(PAIR_BASIS_RECEIPT_CONFLICT.into()),
        })?;
        drop(journal);
        let before = std::fs::read(&path)?;
        let opts = PairPortfolioFlattenOptions {
            state_dir: dir.clone(),
            confirm_live_canary: true,
            reconcile_journal: true,
            verify_rounds: 1,
            verify_delay_ms: 0,
            ..Default::default()
        };
        let error = run_portfolio_flatten_with_ports("limited", vec![first.clone()], &opts)
            .await
            .unwrap_err();
        assert!(format!("{error:#}").contains("conflicting journal evidence"));
        assert_eq!(std::fs::read(&path)?, before);
        for port in [p, h] {
            assert_eq!(port.sim.cancel_calls(), 0);
            assert_eq!(port.sim.account_queries(), 0);
            assert!(port.sim.submitted_orders().is_empty());
        }
        std::fs::remove_dir_all(dir)?;
    }
    Ok(())
}

#[tokio::test]
async fn flatten_final_lookup_throttle_cannot_reconcile_an_unresolved_intent() -> Result<()> {
    for fault in ["terminal-limit", "terminal-header", "terminal-ok"] {
        let first = slot("NVDA", true, fault)?;
        first.1.sim.set_position(Decimal::ZERO);
        first.2.sim.set_position(Decimal::ZERO);
        let dir = std::env::temp_dir().join(format!("flatten-final-{}", uuid::Uuid::new_v4()));
        seed_unresolved(&dir, &first)?;
        let journal = dir.join("NVDA.flatten.journal.jsonl");
        let before = std::fs::read(&journal)?;
        let opts = PairPortfolioFlattenOptions {
            state_dir: dir.clone(),
            confirm_live_canary: true,
            reconcile_journal: true,
            verify_rounds: 1,
            verify_delay_ms: 0,
            ..Default::default()
        };
        let result = run_portfolio_flatten_with_ports("limited", vec![first.clone()], &opts).await;
        if fault == "terminal-ok" {
            assert_eq!(result?.status, "VERIFIED_FLAT");
            aleph_exec::ExecutionJournal::check_clean_restart(&journal)?;
        } else {
            let error = result.unwrap_err();
            assert!(format!("{error:#}").contains("rate limited"), "{fault}");
            assert_eq!(std::fs::read(&journal)?, before);
            assert!(aleph_exec::ExecutionJournal::check_clean_restart(&journal).is_err());
        }
        assert!(first.1.sim.submitted_orders().is_empty());
        assert!(first.2.sim.submitted_orders().is_empty());
        std::fs::remove_dir_all(dir)?;
    }
    Ok(())
}

fn seed_shutdown(
    dir: &std::path::Path,
    first: &(PairBasisConfig, Port, Port),
    tif: &str,
) -> Result<String> {
    use crate::strategy::pair_basis::ids::OrderPurpose;
    use aleph_domain::JournalNs;
    use aleph_exec::journal::{ExecutionJournal, ExecutionJournalRecord as Record};
    std::fs::create_dir_all(dir)?;
    let (cfg, p, h) = first;
    let ns = OrderIdentityScope::portfolio("limited").namespace(cfg);
    let mut journal = ExecutionJournal::open_and_check_restart(
        &dir.join(format!("{}.journal.jsonl", cfg.pair_id)),
    )?;
    let cid = ns.client_id(
        journal.session_epoch(),
        crate::runtime::venue_port::LegRole::Primary,
        OrderPurpose::Shutdown,
        1,
    )?;
    journal.write_session_start(
        ns.session_venue([p, h]),
        OrderIdentityScope::PORTFOLIO_TRACK,
        &cfg.pair_id,
        JournalNs(1),
    )?;
    journal.append(&Record::IntentPendingCreate {
        client_id: cid.clone(),
        venue: p.spec().venue.as_str().into(),
        market_id: 0,
        side: "sell".into(),
        qty: "0.1".into(),
        price: "100".into(),
        journal_ns: JournalNs(2),
        kind: Some(format!("reduce_only:{tif}:synthetic:{}", p.spec().market)),
    })?;
    Ok(cid)
}

#[tokio::test(start_paused = true)]
async fn flatten_last_arcus_prior_blocks_all_22_before_any_write() -> Result<()> {
    for (fault, emergency) in [
        ("terminal-header", false),
        ("terminal-limit", true),
        ("lookup", false),
        ("missing", true),
        ("missing-id", false),
        ("timeout", false),
        ("disabled", false),
        ("wrong-tif", false),
    ] {
        let dir = std::env::temp_dir().join(format!("precheck-{}", uuid::Uuid::new_v4()));
        let mut slots = (0..22)
            .map(|i| slot(&format!("TEST{i}"), true, "ok"))
            .collect::<Result<Vec<_>>>()?;
        let last = slot("NVDA", true, fault)?;
        let path = if emergency {
            seed_unresolved(&dir, &last)?;
            dir.join("NVDA.flatten.journal.jsonl")
        } else {
            seed_shutdown(
                &dir,
                &last,
                if fault == "wrong-tif" {
                    "post_only"
                } else {
                    "ioc"
                },
            )?;
            dir.join("NVDA.journal.jsonl")
        };
        let before = std::fs::read(&path)?;
        slots.push(last.clone());
        let opts = PairPortfolioFlattenOptions {
            state_dir: dir.clone(),
            confirm_live_canary: true,
            reconcile_journal: fault != "disabled",
            ..Default::default()
        };
        run_portfolio_flatten_with_ports("limited", slots.clone(), &opts)
            .await
            .expect_err(fault);
        assert_eq!(
            last.1.lookups.load(Ordering::Relaxed),
            usize::from(!matches!(fault, "disabled" | "wrong-tif")),
            "{fault}"
        );
        for (_, p, h) in slots {
            for port in [p, h] {
                assert_eq!(port.sim.cancel_calls(), 0, "{fault}");
                assert_eq!(port.sim.account_queries(), 0, "{fault}");
                assert!(port.sim.submitted_orders().is_empty(), "{fault}");
            }
        }
        assert_eq!(std::fs::read(path)?, before);
        std::fs::remove_dir_all(dir)?;
    }
    Ok(())
}

#[tokio::test]
async fn flatten_final_sweep_cannot_clear_failed_read_or_hidden_throttle() -> Result<()> {
    for fault in ["verify-header", "verify-err"] {
        let dir = std::env::temp_dir().join(format!("verify-{}", uuid::Uuid::new_v4()));
        let first = slot("NVDA", true, fault)?;
        let next = slot("AMD", true, "ok")?;
        let opts = PairPortfolioFlattenOptions {
            state_dir: dir.clone(),
            confirm_live_canary: true,
            reconcile_journal: true,
            verify_rounds: 3,
            verify_delay_ms: 0,
            ..Default::default()
        };
        let err =
            run_portfolio_flatten_with_ports("limited", vec![first.clone(), next.clone()], &opts)
                .await
                .expect_err("a failed read cannot be superseded by a successful poll");
        let limited = fault == "verify-header";
        assert_eq!(err.to_string().contains("rate limited"), limited);
        assert_eq!(first.1.sim.account_queries(), 2);
        assert_eq!(next.1.sim.account_queries(), if limited { 1 } else { 3 });
        for (pair, clean) in [("NVDA", false), ("AMD", !limited)] {
            let path = dir.join(format!("{pair}.flatten.journal.jsonl"));
            assert!(path.is_file());
            assert_eq!(
                aleph_exec::ExecutionJournal::check_clean_restart(&path).is_ok(),
                clean
            );
        }
        std::fs::remove_dir_all(dir)?;
    }
    Ok(())
}

// A *separate* authorized recovery after an interrupted stop. The failed
// stop itself keeps its fence and its original outcome. No E4 credit.
#[tokio::test]
async fn flatten_separate_recovery_covers_22_pairs_without_replaying_disputed_ioc() -> Result<()> {
    for (fault, residual) in [
        ("terminal-ok", Decimal::new(1, 1)),
        ("prior-partial", Decimal::new(6, 2)),
        ("prior-filled", Decimal::ZERO),
    ] {
        let dir = std::env::temp_dir().join(format!("separate-{}", uuid::Uuid::new_v4()));
        let mut slots = (0..37)
            .map(|i| slot(&format!("TEST{i}"), i >= 15, "ok"))
            .collect::<Result<Vec<_>>>()?;
        for (_, p, h) in &slots[..15] {
            p.sim.set_position(Decimal::ZERO);
            h.sim.set_position(Decimal::ZERO);
        }
        let last = slot("NVDA", true, fault)?;
        let disputed = seed_shutdown(&dir, &last, "ioc")?;
        last.1.sim.set_position(residual);
        slots.push(last);
        let opts = PairPortfolioFlattenOptions {
            state_dir: dir.clone(),
            confirm_live_canary: true,
            reconcile_journal: true,
            verify_rounds: 2,
            verify_delay_ms: 0,
            ..Default::default()
        };
        let report = run_portfolio_flatten_with_ports("limited", slots.clone(), &opts).await?;
        assert!(report.all_verified_flat && report.slots.len() == 38);
        assert_eq!(report.journals_reconciled, 1);
        assert_eq!(report.manual_attestations, 0);
        assert_eq!(slots[37].1.lookups.load(Ordering::Relaxed), 3);
        let mut seen = std::collections::BTreeSet::new();
        for (idx, (_, p, h)) in slots.iter().enumerate() {
            for (port, buy) in [(p, false), (h, true)] {
                let expected = if idx < 15 {
                    Decimal::ZERO
                } else if idx == 37 && !buy {
                    residual
                } else {
                    Decimal::new(1, 1)
                };
                assert_eq!(port.sim.position(), Decimal::ZERO);
                let orders = port.sim.submitted_orders();
                assert_eq!(orders.len(), usize::from(!expected.is_zero()));
                for req in orders {
                    assert!(req.reduce_only && req.tif == OrderTimeInForce::Ioc);
                    assert_eq!((req.is_buy, req.qty), (buy, expected));
                    assert_ne!(req.client_order_id, disputed);
                    assert!(seen.insert(req.client_order_id));
                }
            }
        }
        aleph_exec::ExecutionJournal::check_clean_restart(&dir.join("NVDA.journal.jsonl"))?;
        std::fs::remove_dir_all(dir)?;
    }
    Ok(())
}

#[tokio::test]
async fn m51_portfolio_flatten_uses_authoritative_step_size_for_7dec_arcus_dust() -> Result<()> {
    #[derive(Clone)]
    struct FineStepPort {
        sim: SimVenuePort,
        auth_step: Decimal,
    }

    #[async_trait]
    impl VenuePort for FineStepPort {
        fn spec(&self) -> &VenueMarketSpec {
            self.sim.spec()
        }
        fn authoritative_step_size(&self) -> Option<Decimal> {
            Some(self.auth_step)
        }
        async fn fetch_book(&self, now_ms: u64) -> Result<NormalizedLegBook> {
            self.sim.fetch_book(now_ms).await
        }
        async fn fetch_account(&self, now_ms: u64) -> Result<VenueAccountState> {
            self.sim.fetch_account(now_ms).await
        }
        async fn submit_order(&self, req: &VenueOrderReq) -> Result<VenueOrderResult> {
            self.sim.submit_order(req).await
        }
        async fn cancel_all(&self) -> Result<usize> {
            self.sim.cancel_all().await
        }
    }

    // Coarse TOML step_size = 0.001, but live Arcus WDC-USD exposes authoritative_step_size = 1e-7.
    let mut primary = test_spec(VenueKind::Arcus, "WDC-USD");
    primary.step_size = Decimal::new(1, 3);
    primary.min_order_size = Decimal::new(1, 3);
    let mut hedge = test_spec(VenueKind::TradeXyz, "xyz:WDC");
    hedge.step_size = Decimal::new(1, 3);
    hedge.min_order_size = Decimal::new(1, 3);
    let mut cfg = test_cfg("arcus_xyz_wdc", primary.clone(), hedge.clone());
    cfg.dry_run = false;

    let now = SystemClock.now_unix_ms();
    let p_sim = SimVenuePort::new(primary, 500.0)?;
    p_sim.set_position(Decimal::new(2745, 7)); // +0.0002745 (< 0.001 coarse TOML step!)
    p_sim.set_book(test_book_sz(now, "338.00", "10", "338.10", "10"));
    let h_sim = SimVenuePort::new(hedge, 500.0)?;
    h_sim.set_book(test_book_sz(now, "338.00", "10", "338.10", "10"));

    let dir = std::env::temp_dir().join(format!("m51-fine-step-{}", uuid::Uuid::new_v4()));
    let opts = PairPortfolioFlattenOptions {
        state_dir: dir.clone(),
        confirm_live_canary: true,
        reconcile_journal: true,
        verify_rounds: 2,
        verify_delay_ms: 0,
        ..Default::default()
    };
    let report = run_portfolio_flatten_with_ports(
        "m51_wdc_dust",
        vec![(
            cfg,
            FineStepPort {
                sim: p_sim.clone(),
                auth_step: Decimal::new(1, 7),
            },
            FineStepPort {
                sim: h_sim.clone(),
                auth_step: Decimal::new(1, 3),
            },
        )],
        &opts,
    )
    .await?;
    assert!(report.all_verified_flat);
    assert_eq!(p_sim.position(), Decimal::ZERO);
    assert_eq!(p_sim.submitted_orders().len(), 1);
    assert_eq!(p_sim.submitted_orders()[0].qty, Decimal::new(2745, 7));
    assert!(p_sim.submitted_orders()[0].reduce_only);
    std::fs::remove_dir_all(dir)?;
    Ok(())
}
