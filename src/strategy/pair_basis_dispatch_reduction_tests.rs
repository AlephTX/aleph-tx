//! The one-shot recovery entry point must not bypass stop-time verification.
use super::*;
use crate::runtime::venue_port::{BeforeSend, VenueAccountState, VenueMarketSpec};
use crate::strategy::basis_core::NormalizedLegBook;
use crate::strategy::pair_basis::test_support::test_spec;
use async_trait::async_trait;
use rust_decimal::Decimal;
use std::sync::atomic::{AtomicUsize, Ordering};

struct Probe {
    spec: VenueMarketSpec,
    fault: &'static str,
    sent: AtomicUsize,
}

#[async_trait]
impl VenuePort for Probe {
    fn spec(&self) -> &VenueMarketSpec {
        &self.spec
    }
    async fn fetch_book(&self, _: u64) -> Result<NormalizedLegBook> {
        unreachable!()
    }
    async fn fetch_account(&self, _: u64) -> Result<VenueAccountState> {
        unreachable!()
    }
    async fn cancel_all(&self) -> Result<usize> {
        unreachable!()
    }
    async fn submit_order(&self, _: &VenueOrderReq) -> Result<VenueOrderResult> {
        unreachable!()
    }
    async fn submit_with_journal_urgent(
        &self,
        req: &VenueOrderReq,
        before: &mut BeforeSend<'_>,
    ) -> Result<VenueOrderResult> {
        if self.fault == "lineage-before" {
            anyhow::bail!(ARCUS_LINEAGE_CONFLICT);
        }
        let mut wire = req.clone();
        let adverse_tick = if req.is_buy {
            Decimal::ONE
        } else {
            -Decimal::ONE
        };
        match self.fault {
            "flip" => wire.is_buy = !wire.is_buy,
            "opening" => wire.reduce_only = false,
            "larger" => wire.qty += Decimal::ONE,
            "rest" => wire.tif = OrderTimeInForce::Gtc,
            "worse" => wire.limit_price += adverse_tick,
            "better" => wire.limit_price -= adverse_tick,
            _ => {}
        }
        before(&wire, Some(17))?;
        if self.fault == "lineage-after" {
            return Err(anyhow::anyhow!(ARCUS_LINEAGE_CONFLICT).context("synthetic wrapper"));
        }
        if self.fault == "lineage-text" {
            anyhow::bail!("transport error: arcus_order_lineage_conflict");
        }
        self.sent.fetch_add(1, Ordering::Relaxed);
        let mut ack = VenueOrderResult {
            client_order_id: req.client_order_id.clone(),
            exchange_order_id: Some("test-oid".into()),
            status: VenueOrderStatus::Filled,
            filled_qty: wire.qty,
            avg_fill_price: Some(wire.limit_price),
            reason: None,
        };
        match self.fault {
            "short" => ack.filled_qty -= Decimal::ONE,
            "excess" => ack.filled_qty += Decimal::ONE,
            "reject" => ack.status = VenueOrderStatus::Rejected,
            "full-partial" => ack.status = VenueOrderStatus::PartialFill,
            "partial" => {
                ack.status = VenueOrderStatus::PartialFill;
                ack.filled_qty -= Decimal::ONE;
            }
            "limited" => {
                ack.reason = Some("HTTP 429".into());
                ack.filled_qty += Decimal::ONE;
            }
            "limited_price" => {
                ack.reason = Some("HTTP 429".into());
                ack.avg_fill_price = Some(wire.limit_price + adverse_tick);
            }
            "priced_timeout" | "priced_resting" | "limited_only" => {
                ack.status = if self.fault == "priced_resting" {
                    VenueOrderStatus::Resting
                } else {
                    VenueOrderStatus::UncertainTimeout
                };
                ack.filled_qty = Decimal::ZERO;
                if self.fault == "limited_only" {
                    ack.avg_fill_price = None;
                    ack.reason = Some("HTTP 429".into());
                }
            }
            "hl_contradictory_filled_status"
            | "bulk_contradictory_filled_receipt"
            | "arcus_order_lineage_conflict" => {
                ack.status = VenueOrderStatus::UncertainTimeout;
                ack.filled_qty = Decimal::ZERO;
                ack.avg_fill_price = None;
                ack.reason = Some(self.fault.into());
            }
            _ => {}
        }
        Ok(ack)
    }
}

#[tokio::test]
async fn ordinary_and_manual_arcus_lineage_errors_persist_only_after_journal() {
    for fault in [
        "lineage-before",
        "lineage-after",
        "lineage-text",
        ARCUS_LINEAGE_CONFLICT,
    ] {
        let (result, _, log, limited) = run(fault, true).await;
        assert!(result.is_err() && !limited);
        let conflict = matches!(fault, "lineage-after" | ARCUS_LINEAGE_CONFLICT);
        assert_eq!(
            log.len(),
            usize::from(fault != "lineage-before") + usize::from(conflict)
        );
        for tif in [OrderTimeInForce::Ioc, OrderTimeInForce::PostOnly] {
            let port = Probe {
                spec: test_spec(VenueKind::Arcus, "SYNTH-USD"),
                fault,
                sent: AtomicUsize::new(0),
            };
            let req = VenueOrderReq {
                client_order_id: "test-client".into(),
                is_buy: true,
                qty: Decimal::TWO,
                limit_price: Decimal::new(100, 0),
                tif,
                reduce_only: false,
            };
            let mut events = Vec::new();
            let limits = SweepFences::default();
            let result = submit_journaled_mode(
                &port,
                &req,
                1000,
                true,
                |r| {
                    events.push(r);
                    Ok(())
                },
                &limits,
            )
            .await;
            assert!(result.is_err() && !limits.blocked(VenueKind::Arcus));
            assert_eq!(events.len(), log.len());
            for records in [&events, &log] {
                if conflict {
                    assert_eq!(
                        records[1],
                        Record::pair_basis_conflict(
                            &req.client_order_id,
                            (fault == ARCUS_LINEAGE_CONFLICT).then_some("test-oid"),
                            JournalNs(1_000_000_000)
                        )
                    );
                }
            }
        }
    }
}

async fn run(
    fault: &'static str,
    buy: bool,
) -> (Result<VenueOrderResult>, usize, Vec<Record>, bool) {
    let port = Probe {
        spec: test_spec(VenueKind::Arcus, "SYNTH-USD"),
        fault,
        sent: AtomicUsize::new(0),
    };
    let req = VenueOrderReq {
        client_order_id: "test-client".into(),
        is_buy: buy,
        qty: Decimal::TWO,
        limit_price: Decimal::new(100, 0),
        tif: OrderTimeInForce::Ioc,
        reduce_only: fault != "invalid",
    };
    let mut records = Vec::new();
    let limits = SweepFences::default();
    if fault == "blocked" {
        limits.latch(VenueKind::Arcus);
    }
    let result = submit_journaled_urgent(
        &port,
        &req,
        1000,
        |r| {
            records.push(r);
            Ok(())
        },
        &limits,
    )
    .await;
    (
        result,
        port.sent.load(Ordering::Relaxed),
        records,
        limits.blocked(VenueKind::Arcus),
    )
}

#[tokio::test]
async fn manual_reduction_refuses_changed_native_order_before_intent() {
    for buy in [false, true] {
        for fault in [
            "invalid", "flip", "opening", "larger", "rest", "worse", "blocked",
        ] {
            let (result, sent, log, _) = run(fault, buy).await;
            assert!(result.is_err(), "{fault}");
            assert_eq!(sent, 0, "{fault}");
            assert!(log.is_empty(), "{fault}");
        }
    }
}

#[tokio::test]
async fn manual_reduction_inconsistent_fill_stays_pending_and_429_latches() {
    for fault in [
        "short",
        "excess",
        "reject",
        "full-partial",
        "limited",
        "limited_price",
        "priced_timeout",
        "priced_resting",
        "hl_contradictory_filled_status",
        "bulk_contradictory_filled_receipt",
        "arcus_order_lineage_conflict",
    ] {
        let (result, sent, log, limited) = run(fault, true).await;
        assert!(result.is_err(), "{fault}");
        assert_eq!(sent, 1);
        assert!(
            matches!(log.as_slice(), [Record::IntentPendingCreate { .. },
                Record::IntentAccepted202 { status: Some(label), order_id: Some(id), http_status: None, .. }]
                if label == aleph_exec::journal::PAIR_BASIS_RECEIPT_CONFLICT && id == "test-oid"),
            "{fault}"
        );
        assert_eq!(limited, fault.starts_with("limited"));
    }
}

#[tokio::test]
async fn manual_reduction_plain_429_preserves_pending_oid_without_conflict() {
    let (result, sent, log, limited) = run("limited_only", false).await;
    assert!(result.is_err() && limited);
    assert_eq!(sent, 1);
    assert!(
        matches!(log.as_slice(), [Record::IntentPendingCreate { .. },
        Record::IntentAccepted202 { status, order_id: Some(id), .. }]
        if status.as_deref() != Some(aleph_exec::journal::PAIR_BASIS_RECEIPT_CONFLICT) && id == "test-oid")
    );
}

#[tokio::test]
async fn manual_reduction_accepts_conservative_quantization_and_partial_terminal() -> Result<()> {
    for buy in [true, false] {
        for fault in ["better", "partial"] {
            let (result, sent, log, limited) = run(fault, buy).await;
            let ack = result?;
            assert_eq!(sent, 1);
            assert!(!limited);
            assert!(matches!(
                log.as_slice(),
                [
                    Record::IntentPendingCreate { .. },
                    Record::IntentTerminal { .. }
                ]
            ));
            assert_eq!(
                ack.filled_qty,
                if fault == "better" {
                    Decimal::TWO
                } else {
                    Decimal::ONE
                }
            );
        }
    }
    Ok(())
}
