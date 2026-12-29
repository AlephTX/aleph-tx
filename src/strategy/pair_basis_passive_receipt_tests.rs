//! A terminal response can be internally consistent yet conflict with the submitted order.
use super::*;

const NOW: u64 = 1_797_300_000_000;

async fn supervise(
    primary: &impl VenuePort,
    initial: VenueOrderResult,
    wait_ms: u64,
) -> VenueOrderResult {
    let hedge = SimVenuePort::new(mk_spec(VenueKind::Entropy, "io:MU"), 500.0).unwrap();
    hedge.set_book(mk_book(NOW, "99.98", "100.00"));
    supervise_resting_passive_leg1(
        primary,
        &hedge,
        initial,
        &supervised_request(),
        LegRole::Primary,
        Decimal::ONE,
        wait_ms,
        0.0,
        0.5,
        NOW,
    )
    .await
    .unwrap()
}

#[tokio::test(start_paused = true)]
async fn passive_contradictory_fast_receipts_keep_original_identity_and_fill_floor() {
    for fault in [
        "cid",
        "oid",
        "missing_oid",
        "overfill",
        "short_fill",
        "regression",
        "reject",
    ] {
        let sim = SimVenuePort::new(mk_spec(VenueKind::TradeXyz, "xyz:MU"), 500.0).unwrap();
        sim.push_outcome(SimOrderOutcome::RestUntilCanceled {
            fill_on_cancel_ratio: Decimal::ZERO,
        });
        let req = supervised_request();
        let mut initial = sim.submit_order(&req).await.unwrap();
        initial.filled_qty = d("0.05");
        initial.avg_fill_price = Some(req.limit_price);
        let mut term = VenueOrderResult {
            status: VenueOrderStatus::Filled,
            filled_qty: req.qty,
            ..initial.clone()
        };
        match fault {
            "cid" => term.client_order_id = "other".into(),
            "oid" => term.exchange_order_id = Some("other".into()),
            "missing_oid" => term.exchange_order_id = None,
            "overfill" => term.filled_qty += d("0.01"),
            "short_fill" => term.filled_qty -= d("0.01"),
            "regression" => {
                term.status = VenueOrderStatus::PartialFill;
                term.filled_qty = d("0.04");
            }
            "reject" => term.status = VenueOrderStatus::Rejected,
            _ => unreachable!(),
        }
        let mut port = DelayedPort::new(&sim);
        port.fast_terminal = Some((Instant::now(), term));
        let result = supervise(&port, initial.clone(), 100).await;
        assert_eq!(result.status, VenueOrderStatus::UncertainTimeout, "{fault}");
        assert_eq!(result.client_order_id, initial.client_order_id);
        assert_eq!(result.exchange_order_id, initial.exchange_order_id);
        assert_eq!(result.filled_qty, initial.filled_qty);
        assert_eq!(result.avg_fill_price, initial.avg_fill_price);
    }
}

#[tokio::test(start_paused = true)]
async fn passive_rest_full_fill_for_smaller_original_size_is_not_a_terminal() {
    for wait_ms in [0, 100] {
        let sim = SimVenuePort::new(mk_spec(VenueKind::TradeXyz, "xyz:MU"), 500.0).unwrap();
        sim.push_outcome(SimOrderOutcome::RestThenFill { after_polls: 0 });
        // Emulate a lookup reporting origSz=0.10 and remaining=0 for a 0.20 order.
        let mut lookup = supervised_request();
        lookup.qty = d("0.10");
        let initial = sim.submit_order(&lookup).await.unwrap();
        let result = supervise(&sim, initial, wait_ms).await;
        assert_eq!(result.status, VenueOrderStatus::UncertainTimeout);
        assert_eq!(sim.cancel_calls(), usize::from(wait_ms == 0));
    }
}

#[tokio::test(start_paused = true)]
async fn passive_cancel_requires_monotonic_partial_fill_and_preserves_unverified_progress() {
    for (outcome, status, qty) in [
        (
            SimOrderOutcome::RestUncertainAfterCancel,
            VenueOrderStatus::UncertainTimeout,
            "0.05",
        ),
        (
            SimOrderOutcome::RestUntilCanceled {
                fill_on_cancel_ratio: d("0.10"),
            },
            VenueOrderStatus::UncertainTimeout,
            "0.05",
        ),
        (
            SimOrderOutcome::RestUntilCanceled {
                fill_on_cancel_ratio: d("0.25"),
            },
            VenueOrderStatus::PartialFill,
            "0.05",
        ),
        (
            SimOrderOutcome::RestUntilCanceled {
                fill_on_cancel_ratio: d("0.50"),
            },
            VenueOrderStatus::PartialFill,
            "0.10",
        ),
    ] {
        let sim = SimVenuePort::new(mk_spec(VenueKind::TradeXyz, "xyz:MU"), 500.0).unwrap();
        sim.push_outcome(outcome);
        let mut initial = sim.submit_order(&supervised_request()).await.unwrap();
        initial.filled_qty = d("0.05");
        let result = supervise(&sim, initial, 0).await;
        assert_eq!(result.status, status);
        assert_eq!(result.filled_qty, d(qty));
        assert_eq!(sim.cancel_calls(), 1);
    }
}

struct PreparedPort {
    sim: SimVenuePort,
    resize: bool,
    ack_qty: Decimal,
}

#[async_trait::async_trait]
impl VenuePort for PreparedPort {
    fn spec(&self) -> &VenueMarketSpec {
        self.sim.spec()
    }
    async fn fetch_book(&self, now: u64) -> Result<NormalizedLegBook> {
        self.sim.fetch_book(now).await
    }
    async fn fetch_account(
        &self,
        now: u64,
    ) -> Result<crate::runtime::venue_port::VenueAccountState> {
        self.sim.fetch_account(now).await
    }
    async fn cancel_all(&self) -> Result<usize> {
        self.sim.cancel_all().await
    }
    async fn submit_order(&self, req: &VenueOrderReq) -> Result<VenueOrderResult> {
        self.sim.submit_order(req).await
    }
    async fn submit_with_journal(
        &self,
        req: &VenueOrderReq,
        before: &mut crate::runtime::venue_port::BeforeSend<'_>,
    ) -> Result<VenueOrderResult> {
        let mut wire = req.clone();
        if self.resize {
            wire.qty = d("0.10");
        }
        before(&wire, None)?;
        let mut ack = self.sim.submit_order(&wire).await?;
        ack.filled_qty = self.ack_qty;
        Ok(ack)
    }
    async fn cancel_order(&self, cid: &str, oid: Option<&str>) -> Result<()> {
        assert_eq!(oid, Some("learned"));
        self.sim.cancel_order(cid, oid).await
    }
    async fn query_order_terminal(
        &self,
        cid: &str,
        oid: Option<&str>,
    ) -> Result<Option<VenueOrderResult>> {
        if oid.is_none() {
            return Ok(Some(VenueOrderResult {
                client_order_id: cid.into(),
                exchange_order_id: Some("learned".into()),
                status: VenueOrderStatus::Resting,
                filled_qty: d("0.05"),
                avg_fill_price: None,
                reason: None,
            }));
        }
        assert_eq!(oid, Some("learned"));
        self.sim.query_order_terminal(cid, oid).await
    }
}

#[tokio::test(start_paused = true)]
async fn passive_new_order_id_reaches_subsequent_polls_cancel_and_unverified_result() {
    let port = PreparedPort {
        sim: SimVenuePort::new(mk_spec(VenueKind::TradeXyz, "xyz:MU"), 500.0).unwrap(),
        resize: false,
        ack_qty: Decimal::ZERO,
    };
    port.sim
        .push_outcome(SimOrderOutcome::RestUncertainAfterCancel);
    let mut initial = port.submit_order(&supervised_request()).await.unwrap();
    initial.exchange_order_id = None;
    let result = supervise(&port, initial, 400).await;
    assert_eq!(result.status, VenueOrderStatus::UncertainTimeout);
    assert_eq!(result.exchange_order_id.as_deref(), Some("learned"));
    assert_eq!(result.filled_qty, d("0.05"));
    assert_eq!(port.sim.cancel_calls(), 1);
    assert_eq!(
        port.sim.terminal_queries(),
        1 + POST_CANCEL_POLL_BACKOFF_MS.len()
    );
}

#[tokio::test]
async fn passive_dispatch_blocks_changed_wire_and_keeps_invalid_ack_unresolved() {
    use crate::strategy::pair_basis::dispatch::submit_journaled;
    use aleph_exec::journal::ExecutionJournalRecord as Record;
    for (resize, ack_qty) in [
        (true, "0.10"),
        (false, "0.10"),
        (false, "0.21"),
        (false, "-0.01"),
    ] {
        let port = PreparedPort {
            sim: SimVenuePort::new(mk_spec(VenueKind::TradeXyz, "xyz:MU"), 500.0).unwrap(),
            resize,
            ack_qty: d(ack_qty),
        };
        let mut log = Vec::new();
        let outcome = submit_journaled(&port, &supervised_request(), NOW, |record| {
            log.push(record);
            Ok(())
        })
        .await;
        if resize {
            assert!(outcome.is_err());
            assert!(log.is_empty());
            assert!(port.sim.submitted_orders().is_empty());
        } else {
            let ack = outcome.unwrap();
            assert_eq!(ack.status, VenueOrderStatus::UncertainTimeout);
            assert!(ack.filled_qty.is_zero());
            assert!(ack.avg_fill_price.is_none());
            assert!(matches!(log.as_slice(), [
                Record::IntentPendingCreate { .. },
                Record::IntentAccepted202 { order_id: Some(oid), .. }
            ] if Some(oid) == ack.exchange_order_id.as_ref()));
        }
    }
}

#[test]
fn hl_terminal_must_agree_with_the_prepared_request_before_passive_settlement() {
    use crate::exchanges::hyperliquid::{LocatedOrder, OpenOrder, OrderLookup};
    use crate::runtime::venue_port::live::{classify_hl_lookup_for_request, derive_hl_cloid};
    use OrderTimeInForce::{Ioc, PostOnly};
    use VenueOrderStatus::{Filled, PartialFill};

    let partial = Some((PartialFill, 6));
    for (tif, status, original, remaining, side, oid, expected) in [
        (Ioc, "filled", 10, 4, "B", 77, partial),
        (PostOnly, "filled", 10, 4, "B", 77, None),
        (PostOnly, "canceled", 10, 4, "B", 77, partial),
        (PostOnly, "canceled", 20, 14, "B", 77, None),
        (PostOnly, "canceled", 10, 4, "A", 77, None),
        (PostOnly, "canceled", 10, 4, "B", 78, None),
        (PostOnly, "filled", 10, 0, "B", 77, Some((Filled, 10))),
        (PostOnly, "filled", 10, 10, "B", 77, None),
        (PostOnly, "canceled", 10, 11, "B", 77, None),
        (PostOnly, "open", 10, 4, "B", 77, None),
    ] {
        let req = VenueOrderReq {
            client_order_id: "synthetic-post".into(),
            is_buy: true,
            qty: Decimal::TEN,
            limit_price: Decimal::from(100),
            tif,
            reduce_only: true,
        };
        let lookup = OrderLookup::Found(LocatedOrder {
            order: OpenOrder {
                coin: "xyz:TEST".into(),
                side: side.into(),
                limit_px: "100".into(),
                sz: remaining.to_string(),
                oid,
                timestamp: 1,
                cloid: Some(derive_hl_cloid(&req.client_order_id)),
                original_size: Some(original.to_string()),
            },
            status: status.into(),
            status_timestamp: 2,
        });
        let parsed = classify_hl_lookup_for_request(&req, "xyz:TEST", Some(77), lookup);
        let Some((state, qty)) = expected else {
            if status == "open" {
                assert!(parsed.unwrap().is_none());
            } else {
                assert!(
                    parsed.is_err(),
                    "{status} {original} {remaining} {side} {oid}"
                );
            }
            continue;
        };
        let update = parsed.unwrap().unwrap();
        let result = if tif == PostOnly {
            let mut progress = VenueOrderResult {
                client_order_id: req.client_order_id.clone(),
                exchange_order_id: Some("77".into()),
                status: VenueOrderStatus::Resting,
                filled_qty: Decimal::ZERO,
                avg_fill_price: None,
                reason: None,
            };
            observe_passive_receipt(&req, &mut progress, update).unwrap()
        } else {
            update
        };
        assert_eq!(result.status, state);
        assert_eq!(result.filled_qty, Decimal::from(qty));
        assert_eq!(
            result.avg_fill_price,
            (tif == PostOnly).then_some(req.limit_price)
        );
    }
}
