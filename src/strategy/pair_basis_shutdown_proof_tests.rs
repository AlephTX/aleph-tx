//! A simulated matcher executes the real order, then loses its response.
//! Recovery must distinguish what the matcher did from what the client saw.
use super::*;
use crate::runtime::venue_port::{
    BeforeSend, RecoveryLookup, VenueAccountState, VenueOrderReq, VenueOrderResult,
    VenueOrderStatus, VenuePort, quantize_price_for_tick,
};
use crate::strategy::pair_basis::floor_stop_qty;
use anyhow::{Result, bail};
use async_trait::async_trait;
use std::sync::Mutex;

#[cfg(all(
    any(target_os = "linux", target_os = "macos"),
    target_pointer_width = "64"
))]
#[path = "pair_basis_shutdown_e4_tests.rs"]
mod e4;
#[path = "pair_basis_shutdown_guard_tests.rs"]
mod guards;
#[path = "pair_basis_shutdown_handoff_tests.rs"]
mod handoff;
#[path = "pair_basis_shutdown_pool_tests.rs"]
mod pool;

#[path = "pair_basis_shutdown_residual_tests.rs"]
mod residual;

const T: u64 = 1_700_000_000_000;
struct LostReply {
    inner: SimVenuePort,
    other: SimVenuePort,
    response: Mutex<Option<VenueOrderResult>>,
    fault: &'static str,
}
#[async_trait]
impl VenuePort for LostReply {
    fn spec(&self) -> &VenueMarketSpec {
        self.inner.spec()
    }
    fn quantize_limit_price(&self, _: Decimal, buy: bool) -> Option<Decimal> {
        (self.fault == "tick_worse").then_some(Decimal::new(if buy { 1004 } else { 995 }, 1))
    }
    async fn fetch_book(&self, now: u64) -> Result<NormalizedLegBook> {
        self.wait_for_peer_limit("defer_book").await;
        if self.fault == "book_429" {
            bail!("synthetic HTTP 429");
        }
        if self.fault == "slow_reprice" && self.inner.book_queries() >= 1 {
            tokio::time::sleep(std::time::Duration::from_millis(160)).await;
        }
        self.inner.fetch_book(now).await
    }
    async fn fetch_account(&self, now: u64) -> Result<VenueAccountState> {
        self.wait_for_peer_limit("defer_position").await;
        let mut st = self.inner.fetch_account(now).await?;
        if self.fault == "preexisting_orders" {
            st.open_orders_count = 1;
        }
        // Two reads per leg during single-pair preparation (unexpected position,
        // then fresh after cancel). The third is the lost-receipt proof.
        if self.inner.account_queries() == 3 {
            match self.fault {
                "position_429" => bail!("synthetic HTTP 429"),
                "position_500" => bail!("synthetic HTTP 500"),
                "position_hang" => return std::future::pending().await,
                _ => (),
            }
        }
        if self.response.lock().unwrap().is_some() {
            match self.fault {
                "exit_after_terminal" => std::process::exit(73),
                "stale" => st.observed_at_ms = now - 1,
                "conflict" => st.position_qty += Decimal::ONE,
                "non_authoritative" => st.is_authoritative = false,
                "resting" => st.open_orders_count = 1,
                "lag" if self.inner.account_queries() == 3 => st.position_qty = Decimal::new(30, 2),
                _ => (),
            }
        }
        Ok(st)
    }
    async fn cancel_all(&self) -> Result<usize> {
        self.inner.cancel_all().await
    }
    async fn submit_order(&self, req: &VenueOrderReq) -> Result<VenueOrderResult> {
        let mut ack = self.inner.submit_order(req).await?;
        *self.response.lock().unwrap() = Some(ack.clone());
        match self.fault {
            "normal" | "slow_reprice" => return Ok(ack),
            "limit_filled" | "limit_header" | "limit_rejected" | "limit_malformed" => {
                return guards::limited_ack(self.fault, ack);
            }
            "slow_ack" | "slow_stale" => {
                tokio::time::sleep(std::time::Duration::from_millis(400)).await;
                if self.fault == "slow_ack" {
                    self.other.set_book(book(T, "105", "105.1"));
                }
                return Ok(ack);
            }
            "hung_response" => return std::future::pending().await,
            "submit_429" => {
                ack.reason = Some("arcus_receipt_rate_limited".into());
            }
            "exit_after_match" => std::process::exit(73),
            "stale_hedge" => self.other.set_book(book(T - 6000, "100", "100.1")),
            "rally" => self.other.set_book(book(T, "200", "200.1")),
            _ => (),
        };
        if self.fault == "transport" {
            bail!("connection closed before receipt")
        }
        if self.fault == "malformed" {
            ack.filled_qty += Decimal::ONE;
            return Ok(ack);
        }
        ack.filled_qty = Decimal::ZERO;
        ack.avg_fill_price = None; // Lost receipt hides the fill price as well as the quantity.
        ack.status = VenueOrderStatus::UncertainTimeout;
        if self.fault == "no_oid" {
            ack.exchange_order_id = None
        }
        Ok(ack)
    }
    async fn submit_with_journal(
        &self,
        req: &VenueOrderReq,
        before: &mut BeforeSend<'_>,
    ) -> Result<VenueOrderResult> {
        let mut wire = req.clone();
        wire.limit_price = match self.fault {
            "wire_cap" => Decimal::from(150),
            "wire_worse" if req.is_buy => Decimal::new(10039, 2),
            "wire_worse" => Decimal::new(995, 1),
            _ => quantize_price_for_tick(req.limit_price, Decimal::new(1, 1), req.is_buy),
        };
        if self.fault == "exit_before_pending" {
            std::process::exit(73)
        }
        match self.fault {
            "slow_prepare" => tokio::time::sleep(std::time::Duration::from_millis(400)).await,
            "prepare_header" => guards::receive_429()?,
            _ => (),
        }
        before(&wire, Some(42))?;
        if self.fault == "exit_after_pending" {
            std::process::exit(73)
        }
        self.submit_order(&wire).await
    }
    async fn recovery_lookup(
        &self,
        req: &VenueOrderReq,
        oid: Option<&str>,
        market: u32,
        ns: JournalNs,
    ) -> Result<RecoveryLookup> {
        assert_eq!(market, 42);
        assert_eq!(req, &self.inner.submitted_orders()[0]);
        assert!(ns.0 >= T * 1_000_000);
        let mut actual = self.response.lock().unwrap().clone().unwrap();
        if matches!(self.fault, "no_oid" | "transport" | "hung_response") {
            assert!(oid.is_none())
        } else {
            assert_eq!(actual.exchange_order_id.as_deref(), oid)
        }
        match self.fault {
            "exit_after_ack" => std::process::exit(73),
            "not_found" => return Ok(RecoveryLookup::NotFound),
            "unsupported" => return Ok(RecoveryLookup::Unsupported),
            "inconclusive" => return Ok(RecoveryLookup::Inconclusive),
            "timeout" => bail!("simulated lookup failure"),
            "lookup_429" => bail!("synthetic HTTP 429"),
            "lookup_limit_filled" => actual.reason = Some("HTTP 429".into()),
            "lookup_429_stall" => {
                use crate::order_budget::rest_load::ArcusHttp;
                use tokio::io::{AsyncReadExt, AsyncWriteExt};
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
                let url = format!("http://{}/v1/order/synthetic", listener.local_addr()?);
                let client = reqwest::Client::builder()
                    .no_proxy()
                    .retry(reqwest::retry::never())
                    .redirect(reqwest::redirect::Policy::none())
                    .build()?;
                let sender = async {
                    let (mut socket, _) = listener.accept().await.unwrap();
                    let mut bytes = [0; 1024];
                    assert!(socket.read(&mut bytes).await.unwrap() > 0);
                    socket
                        .write_all(b"HTTP/1.1 429 Too Many Requests\r\nContent-Length: 100\r\n\r\n")
                        .await
                        .unwrap();
                    std::future::pending::<()>().await;
                };
                tokio::select! {
                    _ = sender => unreachable!(),
                    response = client.get(url).send() => {
                        ArcusHttp::default().received(&response?);
                        return std::future::pending().await;
                    }
                }
            }
            "submit_429" | "limit_filled" | "limit_header" | "limit_rejected"
            | "limit_malformed" => {
                panic!("must not query while throttled")
            }
            "cid" => actual.client_order_id.push('x'),
            "oid" => actual.exchange_order_id = None,
            "over" => actual.filled_qty += Decimal::ONE,
            "not_terminal" => actual.status = VenueOrderStatus::Resting,
            "slow_proof" => tokio::time::sleep(std::time::Duration::from_millis(680)).await,
            _ => (),
        }
        Ok(RecoveryLookup::Terminal(actual))
    }
}

async fn replay(
    sign: i64,
    ratio: i64,
    fault: &'static str,
    with_journal: bool,
    cap: f64,
) -> Result<()> {
    let primary = spec(VenueKind::TradeXyz, "xyz:NVDA");
    let hedge = spec(VenueKind::Entropy, "io:NVDA");
    let mut cfg = mk_test_cfg("proof_sd", primary.clone(), hedge.clone(), false);
    cfg.max_order_usd = cap;
    let p = SimVenuePort::new(primary, 200.)?;
    let h = SimVenuePort::new(hedge, 200.)?;
    let pos = Decimal::new(30 * sign, 2);
    p.set_position(pos);
    h.set_position(-pos);
    p.set_book(book(T, "100.07", "100.09"));
    h.set_book(book(T, "100", "100.1"));
    p.push_outcome(SimOrderOutcome::FillRatio(Decimal::new(ratio, 2)));
    let lost = lose(&p, &h, fault);
    let (dir, journal) = if with_journal {
        let (dir, j) = temp_journal("proof", T);
        (Some(dir), Some(j))
    } else {
        (None, None)
    };
    let mut c = PairBasisCoordinator::new(cfg, lost, h.clone(), 400., 20_000, journal)?;
    let flatten = c.flatten_for_shutdown(T).await;
    let confirmed = matches!(
        fault,
        "ok" | "transport" | "lag" | "no_oid" | "stale_hedge" | "rally"
    );
    let send = confirmed && ratio > 0 && !matches!(fault, "stale_hedge" | "rally") && cap >= 40.;
    assert_eq!(
        p.submitted_orders().len(),
        usize::from(cap >= 40.),
        "{fault}"
    );
    assert_eq!(
        h.submitted_orders().len(),
        usize::from(send),
        "{fault} {flatten:?}"
    );
    if send {
        let order = &h.submitted_orders()[0];
        assert!(order.reduce_only && order.tif == OrderTimeInForce::Ioc);
        assert_eq!(order.qty, pos.abs() * Decimal::new(ratio, 2));
        assert_eq!(h.book_queries(), 2);
        assert_eq!(h.position() + p.position(), Decimal::ZERO);
    }
    if let Some(j) = &c.journal {
        assert_eq!(
            j.unresolved_count(),
            usize::from(
                !confirmed
                    && !matches!(
                        fault,
                        "stale" | "conflict" | "non_authoritative" | "resting"
                    )
            ),
            "{fault}"
        )
    }
    assert_eq!(flatten.is_ok(), send && ratio == 100, "{fault}");
    if !confirmed {
        p.set_position(Decimal::ZERO);
        h.set_position(Decimal::ZERO);
    }
    let clean = c.verify_clean_shutdown(T + 25).await.is_ok();
    assert_eq!(clean, send && ratio == 100, "{fault}");
    drop(c);
    if let Some(dir) = dir {
        let clean_record =
            ExecutionJournal::check_clean_restart(&dir.join("journal.jsonl")).is_ok();
        assert_eq!(clean_record, clean, "{fault}");
        std::fs::remove_dir_all(dir)?;
    }
    Ok(())
}

#[tokio::test]
async fn shutdown_lost_receipt_matrix() -> Result<()> {
    for sign in [-1, 1] {
        for journal in [true, false] {
            for ratio in [0, 50, 100] {
                for fault in [
                    "ok",
                    "no_oid",
                    "transport",
                    "inconclusive",
                    "timeout",
                    "not_found",
                    "unsupported",
                ] {
                    replay(sign, ratio, fault, journal, 40.).await?;
                }
            }
            for fault in [
                "malformed",
                "oid",
                "cid",
                "over",
                "not_terminal",
                "conflict",
                "stale",
                "resting",
                "non_authoritative",
                "stale_hedge",
                "rally",
            ] {
                replay(sign, 100, fault, journal, 40.).await?;
            }
            replay(sign, 100, "ok", journal, 20.).await?;
        }
    }
    replay(1, 100, "lag", true, 40.).await
}

#[test]
fn shutdown_target_never_increases_or_reverses_net_exposure() {
    let mut checked = 0;
    let mut positive = 0;
    for sign in [-1i64, 1] {
        for p in 1i64..=20 {
            for h in 1i64..=20 {
                for filled in 0..=p {
                    for step in [1i64, 2, 5] {
                        let primary = (p - filled) * sign;
                        let hedge = -sign * h;
                        let net = primary + hedge;
                        let target =
                            super::super::safe_single_leg_flatten_qty(hedge.into(), primary.into());
                        let expected = ((h - (p - filled)).max(0) / step) * step;
                        let qty = if target < step.into() {
                            Decimal::ZERO
                        } else {
                            floor_stop_qty(target, step.into()).unwrap()
                        };
                        assert_eq!(qty, Decimal::from(expected));
                        let after = net + sign * expected;
                        assert!(expected <= h && after.abs() <= net.abs() && net * after >= 0);
                        checked += 1;
                        positive += usize::from(expected > 0);
                    }
                }
            }
        }
    }
    assert_eq!((checked, positive), (27600, 16102));
}

fn matched_pair() -> Result<(PairBasisConfig, SimVenuePort, SimVenuePort)> {
    let primary = spec(VenueKind::TradeXyz, "xyz:NVDA");
    let hedge = spec(VenueKind::Entropy, "io:NVDA");
    let mut cfg = mk_test_cfg("stop_checks", primary.clone(), hedge.clone(), false);
    cfg.max_order_usd = 50.;
    let p = SimVenuePort::new(primary, 200.)?;
    let h = SimVenuePort::new(hedge, 200.)?;
    for port in [&p, &h] {
        port.set_book(book(T, "100", "100.1"));
    }
    Ok((cfg, p, h))
}

fn lose(port: &SimVenuePort, other: &SimVenuePort, fault: &'static str) -> LostReply {
    LostReply {
        inner: port.clone(),
        other: other.clone(),
        response: Mutex::default(),
        fault,
    }
}

#[tokio::test]
async fn shutdown_preflight_rejects_unsafe_hedge_or_conflicting_identity_before_primary()
-> Result<()> {
    use crate::strategy::pair_basis::ids::OrderPurpose;
    use aleph_exec::journal::ExecutionJournalRecord as Record;
    for fault in [
        "preexisting_orders",
        "prepared_orders",
        "cancel",
        "over_cap",
        "hedge_only_cap",
        "wire_cap",
        "collision",
    ] {
        let (mut cfg, p, h) = matched_pair()?;
        let pos = Decimal::new(4, 1);
        p.set_position(pos);
        h.set_position(-pos);
        match fault {
            "over_cap" => cfg.max_order_usd = 20.,
            "hedge_only_cap" => h.set_book(book(T, "135", "135.01")),
            _ => {}
        }
        let (dir, j) = temp_journal(fault, T);
        let mut c =
            PairBasisCoordinator::new(cfg, lose(&p, &h, fault), h.clone(), 400., 20_000, Some(j))?;
        if fault == "collision" {
            let j = c.journal.as_mut().unwrap();
            let id = c.namespace.client_id(
                j.session_epoch(),
                LegRole::Primary,
                OrderPurpose::Shutdown,
                1,
            )?;
            for price in ["90", "91"] {
                j.append(&Record::IntentPendingCreate {
                    client_id: id.clone(),
                    market_id: 42,
                    venue: "trade_xyz".into(),
                    side: "sell".into(),
                    qty: "0.4".into(),
                    price: price.into(),
                    journal_ns: JournalNs(T * 1_000_000),
                    kind: None,
                })?;
            }
        }
        if matches!(fault, "prepared_orders" | "cancel") {
            let mut a = p.fetch_account(T).await?;
            let cancel = if fault == "cancel" {
                Err(anyhow::anyhow!("cancel failed"))
            } else {
                a.open_orders_count = 1;
                Ok(0)
            };
            let (sent, result) = c
                .flatten_prepared_for_shutdown(
                    T,
                    &(cancel, Ok(0)),
                    &(Ok(a), h.fetch_account(T).await),
                )
                .await;
            assert!(!sent && result.is_err());
        } else {
            assert!(c.flatten_for_shutdown(T).await.is_err(), "{fault}");
        }
        assert!(c.is_halted());
        assert!(
            p.submitted_orders().is_empty() && h.submitted_orders().is_empty(),
            "{fault}"
        );
        assert_eq!(
            c.journal.as_ref().unwrap().unresolved_count(),
            usize::from(fault == "collision")
        );
        assert!(c.verify_clean_shutdown(T + 1).await.is_err());
        drop(c);
        std::fs::remove_dir_all(dir)?;
    }
    Ok(())
}

#[tokio::test]
async fn shutdown_lost_second_leg_never_retries_or_infers_from_flat_balances() -> Result<()> {
    for fault in ["ok", "transport", "not_found", "resting", "timeout"] {
        let (cfg, p, h) = matched_pair()?;
        p.set_position(Decimal::new(3, 1));
        h.set_position(Decimal::new(-3, 1));
        let (dir, j) = temp_journal("second", T);
        let mut c =
            PairBasisCoordinator::new(cfg, p.clone(), lose(&h, &p, fault), 400., 20_000, Some(j))?;
        let verified = matches!(fault, "ok" | "transport");
        assert_eq!(c.flatten_for_shutdown(T).await.is_ok(), verified, "{fault}");
        assert_eq!(
            c.verify_clean_shutdown(T + 1).await.is_ok(),
            verified,
            "{fault}"
        );
        assert!(p.position().is_zero() && h.position().is_zero());
        assert_eq!(
            (p.submitted_orders().len(), h.submitted_orders().len()),
            (1, 1)
        );
        drop(c);
        assert_eq!(
            ExecutionJournal::check_clean_restart(&dir.join("journal.jsonl")).is_ok(),
            verified
        );
        std::fs::remove_dir_all(dir)?;
    }
    Ok(())
}

// Abruptly exit a child test harness without running Drop or verification.
// The parent exercises the real journal scanner and restart refusal.
#[tokio::test]
async fn shutdown_process_exit_at_write_boundaries() -> Result<()> {
    use crate::runtime::RecoveryJournal;
    const ENV: &str = "ALEPH_TEST_STOP_FAULT_DIR";
    const CASES: [&str; 5] = [
        "exit_before_pending",
        "exit_after_pending",
        "exit_after_match",
        "exit_after_ack",
        "exit_after_terminal",
    ];
    if let Some(dir) = std::env::var_os(ENV) {
        let i: usize = std::env::var("ALEPH_TEST_STOP_CASE")?.parse()?;
        let (cfg, p, h) = matched_pair()?;
        p.set_position(Decimal::new(3, 1));
        h.set_position(Decimal::new(-3, 1));
        let path = PathBuf::from(dir).join("journal.jsonl");
        let mut j = ExecutionJournal::open_and_check_restart(&path)?;
        j.write_session_start(
            "pair_basis",
            "track02",
            "stop_checks",
            JournalNs(T * 1_000_000),
        )?;
        let a = lose(&p, &h, if i < 5 { CASES[i] } else { "ok" });
        let b = lose(&h, &p, if i < 5 { "ok" } else { CASES[i - 5] });
        let mut c = PairBasisCoordinator::new(cfg, a, b, 400., 20_000, Some(j))?;
        c.flatten_for_shutdown(T).await?;
        panic!("missing fault injection")
    }
    let name = format!(
        "{}::shutdown_process_exit_at_write_boundaries",
        module_path!().split_once("::").unwrap().1
    );
    for i in 0..10 {
        let dir = std::env::temp_dir().join(format!("pb-stop-cut-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&dir)?;
        let path = dir.join("journal.jsonl");
        let output = std::process::Command::new(std::env::current_exe()?)
            .args(["--exact", &name])
            .env(ENV, &dir)
            .env("ALEPH_TEST_STOP_CASE", i.to_string())
            .output()?;
        assert_eq!(output.status.code(), Some(73), "boundary {i}");
        let snap = RecoveryJournal::inspect_recovery(&path)?;
        assert_eq!(snap.open_epoch, Some(1));
        assert!(!snap.last_record_is_clean_shutdown);
        assert_eq!(
            snap.unresolved.len(),
            usize::from(matches!(i % 5, 1..=3)),
            "boundary {i}"
        );
        if i % 5 == 3 {
            assert!(snap.unresolved.values().next().unwrap().order_id.is_some())
        }
        let frozen = std::fs::read(&path)?;
        assert!(ExecutionJournal::open_and_check_restart(&path).is_err());
        assert_eq!(std::fs::read(&path)?, frozen);
        assert_eq!(RecoveryJournal::inspect_recovery(&path)?, snap);
        std::fs::remove_dir_all(dir)?;
    }
    Ok(())
}

#[tokio::test]
async fn shutdown_38_loss_capacity_reserves_both_legs_before_each_pair() -> Result<()> {
    for (v, first, second, expected) in [
        (VenueKind::TradeXyz, "normal", "normal", 38),
        (VenueKind::TradeXyz, "ok", "normal", 9),
        (VenueKind::TradeXyz, "normal", "ok", 10),
        (VenueKind::TradeXyz, "ok", "ok", 5),
        (VenueKind::Arcus, "ok", "normal", 4),
        (VenueKind::Arcus, "no_oid", "normal", 3),
    ] {
        let mut budget = super::super::ShutdownBudget::new(std::time::Instant::now());
        let mut verified = 0;
        for i in 0..38 {
            let (mut cfg, mut p, h) = matched_pair()?;
            if v == VenueKind::Arcus {
                cfg.primary = spec(v, "NVDA-USD");
                cfg.primary.settlement_currency = None;
                p = SimVenuePort::new(cfg.primary.clone(), 200.)?;
                p.set_book(book(T, "100", "100.1"));
            }
            let pos = Decimal::new(if i % 2 == 0 { 3 } else { -3 }, 1);
            p.set_position(pos);
            h.set_position(-pos);
            let (dir, j) = temp_journal("slot", T);
            let mut c = PairBasisCoordinator::new(
                cfg,
                lose(&p, &h, first),
                lose(&h, &p, second),
                400.,
                20_000,
                Some(j),
            )?;
            let flat = c.flatten_for_shutdown_in(T, &mut budget).await.is_ok();
            verified += usize::from(flat);
            assert_eq!(c.journal.as_ref().unwrap().unresolved_count(), 0);
            assert_eq!(p.submitted_orders().len(), usize::from(flat));
            assert_eq!(h.submitted_orders().len(), usize::from(flat));
            assert_eq!(p.position() + h.position(), Decimal::ZERO);
            assert_eq!(p.position(), if flat { Decimal::ZERO } else { pos });
            assert_eq!(c.verify_clean_shutdown(T + 10).await.is_ok(), flat);
            drop(c);
            std::fs::remove_dir_all(dir)?;
        }
        assert_eq!(verified, expected, "{v} {first} {second}");
    }
    Ok(())
}

#[tokio::test]
async fn shutdown_rate_limit_stops_new_pairs_and_same_family_excess_or_single_writes() -> Result<()>
{
    for fault in ["lookup_429", "submit_429"] {
        let mut budget = super::super::ShutdownBudget::new(std::time::Instant::now());
        let (cfg, p, h) = matched_pair()?;
        p.set_position(Decimal::new(2, 1));
        h.set_position(Decimal::new(-2, 1));
        let mut c =
            PairBasisCoordinator::new(cfg, lose(&p, &h, fault), h.clone(), 400., 20_000, None)?;
        assert!(c.flatten_for_shutdown_in(T, &mut budget).await.is_err());
        assert!(h.submitted_orders().is_empty());
        assert!(c.verify_clean_shutdown(T + 1).await.is_err());
        for (pp, hh) in [(2, -2), (4, -2), (2, -4), (0, -2), (2, 0), (2, 2)] {
            let (cfg, p, h) = matched_pair()?;
            p.set_position(Decimal::new(pp, 1));
            h.set_position(Decimal::new(hh, 1));
            let mut c = PairBasisCoordinator::new(cfg, p.clone(), h.clone(), 400., 20_000, None)?;
            assert!(c.flatten_for_shutdown_in(T, &mut budget).await.is_err());
            assert!(p.submitted_orders().is_empty() && h.submitted_orders().is_empty());
            assert_eq!((p.book_queries(), h.book_queries()), (0, 0));
            assert_eq!(p.position(), Decimal::new(pp, 1));
            assert_eq!(h.position(), Decimal::new(hh, 1));
            assert!(c.verify_clean_shutdown(T + 1).await.is_err());
        }
    }
    Ok(())
}

#[tokio::test]
async fn shutdown_unsupported_venue_preserves_matched_position() -> Result<()> {
    for short in [false, true] {
        let (mut cfg, _, _) = matched_pair()?;
        cfg.primary = spec(VenueKind::Lighter, "TEST-USD");
        cfg.primary.asset_class = "crypto".into();
        cfg.hedge = spec(VenueKind::Hyperliquid, "TEST");
        cfg.hedge.asset_class = "crypto".into();
        let p = SimVenuePort::new(cfg.primary.clone(), 200.)?;
        let h = SimVenuePort::new(cfg.hedge.clone(), 200.)?;
        for side in [&p, &h] {
            side.set_book(book(T, "100", "100.1"));
        }
        let sign = if short { -1 } else { 1 };
        p.set_position(Decimal::new(2 * sign, 1));
        h.set_position(Decimal::new(-4 * sign, 1));
        let mut c = PairBasisCoordinator::new(cfg, p.clone(), h.clone(), 400., 20_000, None)?;
        assert!(c.flatten_for_shutdown(T).await.is_err());
        assert!(p.submitted_orders().is_empty());
        assert_eq!(h.submitted_orders().len(), 1);
        assert_eq!(h.position() + p.position(), Decimal::ZERO);
        assert!(c.verify_clean_shutdown(T + 1).await.is_err());
    }
    Ok(())
}

#[tokio::test]
async fn shutdown_outage_never_trusts_a_locally_flat_slot_with_surprise_inventory() -> Result<()> {
    let (cfg, p, h) = matched_pair()?;
    p.set_position(Decimal::new(3, 1));
    h.set_position(Decimal::new(-3, 1));
    p.fail_next_account_queries(1);
    let mut c = PairBasisCoordinator::new(cfg, p.clone(), h.clone(), 400., 20_000, None)?;
    assert!(c.flatten_for_shutdown(T).await.is_err());
    assert!(p.submitted_orders().is_empty() && h.submitted_orders().is_empty());
    Ok(())
}

#[tokio::test]
async fn shutdown_shared_deadline_cannot_be_restarted_by_a_later_slot() -> Result<()> {
    let mut budget = super::super::ShutdownBudget::new(std::time::Instant::now());
    budget.write_until = std::time::Instant::now() + std::time::Duration::from_secs(2);
    let (cfg, p, h) = matched_pair()?;
    p.set_position(Decimal::new(3, 1));
    h.set_position(Decimal::new(-3, 1));
    let mut c = PairBasisCoordinator::new(cfg, p.clone(), h.clone(), 400., 20_000, None)?;
    assert!(c.flatten_for_shutdown_in(T, &mut budget).await.is_err());
    assert!(p.submitted_orders().is_empty() && h.submitted_orders().is_empty());
    Ok(())
}

#[tokio::test]
async fn shutdown_cross_currency_cap_checks_both_legs_without_false_clean() -> Result<()> {
    // USD band ±30 bp. Raw buy of .3 at 100.30 is under 30.12 but its
    // conservative upper limit 30.18027 is not. Swap directions and currencies.
    for sign in [-1, 1] {
        for (pc, hc) in [("USDC", "USDG"), ("USDG", "USDC"), ("USDC", "USDC")] {
            for cap in [30.12, 30.20] {
                let (mut cfg, _, _) = matched_pair()?;
                cfg.primary.settlement_currency = Some(pc.to_owned());
                cfg.hedge.settlement_currency = Some(hc.to_owned());
                cfg.max_order_usd = cap;
                let p = SimVenuePort::new(cfg.primary.clone(), 200.)?;
                let h = SimVenuePort::new(cfg.hedge.clone(), 200.)?;
                let pos = Decimal::new(3 * sign, 1);
                p.set_position(pos);
                h.set_position(-pos);
                for side in [&p, &h] {
                    side.set_book(book(T, "99.9", "100"));
                }
                let mut c =
                    PairBasisCoordinator::new(cfg, p.clone(), h.clone(), 400., 20_000, None)?;
                let fits = pc == hc || cap > 30.12;
                assert_eq!(c.flatten_for_shutdown(T).await.is_ok(), fits);
                assert_eq!(p.submitted_orders().len(), usize::from(fits));
                assert_eq!(h.submitted_orders().len(), usize::from(fits));
                assert_eq!(p.position() + h.position(), Decimal::ZERO);
                assert_eq!(c.verify_clean_shutdown(T + 1).await.is_ok(), fits);
            }
        }
    }
    Ok(())
}

#[tokio::test]
async fn shutdown_cross_currency_band_rechecks_prepared_price_before_wire() -> Result<()> {
    let (mut cfg, _, h) = matched_pair()?;
    cfg.primary.settlement_currency = Some("USDG".to_owned());
    // Prepared price becomes 150; the raw amount 45.00 just fits, but
    // 45.135 when including the configured 30 bp band must fail before sending.
    cfg.max_order_usd = 45.05;
    let p = SimVenuePort::new(cfg.primary.clone(), 200.)?;
    p.set_book(book(T, "100", "100.1"));
    p.set_position(Decimal::new(3, 1));
    h.set_position(Decimal::new(-3, 1));
    let mut c =
        PairBasisCoordinator::new(cfg, lose(&p, &h, "wire_cap"), h.clone(), 400., 20_000, None)?;
    assert!(c.flatten_for_shutdown(T).await.is_err());
    assert!(p.submitted_orders().is_empty() && h.submitted_orders().is_empty());
    p.set_position(Decimal::ZERO);
    h.set_position(Decimal::ZERO);
    assert!(c.verify_clean_shutdown(T + 1).await.is_err());
    Ok(())
}

#[tokio::test]
async fn shutdown_cross_currency_partial_minimum_uses_lower_band() -> Result<()> {
    for cross in [false, true] {
        let (mut cfg, p, _) = matched_pair()?;
        if cross {
            cfg.hedge.settlement_currency = Some("USDG".to_owned());
        }
        let h = SimVenuePort::new(cfg.hedge.clone(), 200.)?;
        // Partial hedge .10 at 100.0994 passes nominal 10 but is below
        // 10 at the lower edge. A full-close exemption must not leak here.
        h.set_book(book(T, "99.7", "99.8"));
        p.set_position(Decimal::new(2, 1));
        h.set_position(Decimal::new(-2, 1));
        p.push_outcome(SimOrderOutcome::FillRatio(Decimal::new(5, 1)));
        let mut c = PairBasisCoordinator::new(cfg, p.clone(), h.clone(), 400., 20_000, None)?;
        assert!(c.flatten_for_shutdown(T).await.is_err());
        assert_eq!(p.submitted_orders().len(), 1);
        assert_eq!(h.submitted_orders().len(), usize::from(!cross));
        assert!(c.verify_clean_shutdown(T + 1).await.is_err());
    }
    Ok(())
}

#[tokio::test]
async fn shutdown_hung_submission_reserves_time_to_resolve_its_fill() -> Result<()> {
    for first in [true, false] {
        let (cfg, p, h) = matched_pair()?;
        p.set_position(Decimal::new(3, 1));
        h.set_position(Decimal::new(-3, 1));
        let mut c = PairBasisCoordinator::new(
            cfg,
            lose(&p, &h, if first { "hung_response" } else { "normal" }),
            lose(&h, &p, if first { "normal" } else { "hung_response" }),
            400.,
            20_000,
            None,
        )?;
        let mut b = super::super::ShutdownBudget::new(std::time::Instant::now());
        b.write_until = std::time::Instant::now() + std::time::Duration::from_millis(3250);
        c.flatten_for_shutdown_in(T, &mut b).await?;
        assert!(std::time::Instant::now() < b.write_until);
        assert_eq!(
            (p.submitted_orders().len(), h.submitted_orders().len()),
            (1, 1)
        );
        c.verify_clean_shutdown(T + 1).await?;
    }
    Ok(())
}
