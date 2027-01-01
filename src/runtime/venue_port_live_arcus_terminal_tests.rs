//! End-to-end fast-terminal & zero-REST parity tests for `LiveVenuePort::Arcus`.

use super::super::super::LiveVenuePort;
use super::super::super::verification::tests::mock_exchange;
use super::super::ArcusLivePort;
use super::super::passive_ws::{ArcusPassiveWsWitness, PassiveOrderQuery, PassiveTerminalOutcome};
use crate::exchanges::arcus::{
    Account as ArcusAccount, ArcusInfo, ArcusSigner, ArcusTrading, Network as ArcusNetwork,
};
use crate::runtime::venue_port::adapters::SimVenuePort;
use crate::runtime::venue_port::{
    LegRole, OrderTimeInForce, VenueKind, VenueOrderReq, VenueOrderResult, VenueOrderStatus,
    VenuePort,
};
use crate::strategy::pair_basis::passive::settle_resting_passive_leg1;
use crate::strategy::pair_basis::test_support::{test_book_sz, test_spec};
use ed25519_dalek::SigningKey;
use futures::{SinkExt, StreamExt};
use rust_decimal::Decimal;
use serde_json::{Value, json};
use std::str::FromStr;
use std::sync::{
    Arc, Mutex as StdMutex,
    atomic::{AtomicUsize, Ordering},
};
use std::time::{Duration, Instant};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Notify;
use tokio::time::timeout;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;

const ADDR_FAST: &str = "0x2222222222222222222222222222222222222222";
const ADDR_GAP: &str = "0x3333333333333333333333333333333333333333";
const ADDR_E2E_FAST: &str = "0x4444444444444444444444444444444444444444";
const ADDR_E2E_GAP: &str = "0x5555555555555555555555555555555555555555";

fn dec(s: &str) -> Decimal {
    Decimal::from_str(s).unwrap()
}

fn post_only_req(cid: &str, is_buy: bool, qty: &str, px: &str) -> VenueOrderReq {
    VenueOrderReq {
        client_order_id: cid.to_owned(),
        is_buy,
        qty: dec(qty),
        limit_price: dec(px),
        tif: OrderTimeInForce::PostOnly,
        reduce_only: true,
    }
}

const READY: Duration = Duration::from_secs(2);

fn order_frame(oid: &str, cid: &str, status: &str, seq: u64) -> Value {
    let remaining = match status {
        "OPEN" => "1.00",
        "FILLED" => "0.00",
        _ => panic!("unsupported fixture order state"),
    };
    json!({
        "type": "channel_data", "channel": "orders",
        "contents": {"isSnapshot": false, "orders": [{
            "orderId": oid, "clientId": cid, "marketId": 53,
            "side": "BUY", "status": status, "price": "100.00",
            "originalSize": "1.00", "remainingSize": remaining, "sequenceNumber": seq
        }]}
    })
}

// These synchronous fast lookups have no subscription API. Wait on the actual
// predicate while allowing the WS consumer to run, with a bounded failure time.
async fn wait_for_fast_state<T>(mut probe: impl FnMut() -> Option<T>) -> T {
    timeout(READY, async {
        loop {
            if let Some(value) = probe() {
                return value;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("timed out waiting for passive WS state")
}

/// The test owns the loopback socket directly. No detached frame producers,
/// no queued sends surviving a failed assertion, and all WS errors propagate.
struct PassiveExchange {
    socket: WebSocketStream<TcpStream>,
    witness: Arc<ArcusPassiveWsWitness>,
    placed: Arc<Notify>,
    oid: &'static str,
    cid: &'static str,
}

impl PassiveExchange {
    async fn connect(
        addr: &'static str,
        oid: &'static str,
        cid: &'static str,
        read: impl Fn(&str) -> Value + Send + 'static,
    ) -> (Self, LiveVenuePort) {
        let placed = Arc::new(Notify::new());
        let on_place = Arc::clone(&placed);
        let http_url = mock_exchange(move |path, _| {
            if path == "/v1/placeOrder" {
                // notify_one stores a permit if submit has not polled its WS peer yet.
                on_place.notify_one();
                return json!({"status": "accepted", "orderId": oid, "clientId": cid});
            }
            read(path)
        })
        .await;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ws_url = format!("ws://{}", listener.local_addr().unwrap());
        let witness = Arc::new(ArcusPassiveWsWitness::spawn_with_url(ws_url, addr, 1).unwrap());
        let mut socket = timeout(READY, async {
            let (stream, _) = listener.accept().await.unwrap();
            stream.set_nodelay(true).unwrap();
            let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
            for _ in 0..2 {
                let Some(Ok(Message::Text(frame))) = socket.next().await else {
                    panic!("expected a private subscription");
                };
                let request: Value = serde_json::from_str(&frame).unwrap();
                assert_eq!(request["type"], "subscribe");
            }
            socket
        })
        .await
        .expect("passive WS handshake timed out");
        for msg in [
            json!({
                "type": "subscribed", "channel": "orders", "id": addr, "accountIndex": 1,
                "contents": {"isSnapshot": true, "lastSequenceId": 10, "openOrders": [], "recentClosedOrders": []}
            }),
            json!({
                "type": "subscribed", "channel": "userFills", "id": addr, "accountIndex": 1,
                "contents": {"isSnapshot": true, "fills": []}
            }),
        ] {
            socket
                .send(Message::Text(msg.to_string().into()))
                .await
                .unwrap();
        }
        assert!(witness.wait_continuous(READY).await);
        let port = build_arcus_port(addr, http_url, Arc::clone(&witness));
        (
            Self {
                socket,
                witness,
                placed,
                oid,
                cid,
            },
            LiveVenuePort::Arcus(port),
        )
    }

    async fn send(&mut self, frame: Value) {
        self.socket
            .send(Message::Text(frame.to_string().into()))
            .await
            .unwrap();
    }

    async fn submit(
        &mut self,
        port: &LiveVenuePort,
        req: &VenueOrderReq,
        seq: u64,
    ) -> VenueOrderResult {
        assert_eq!(req.client_order_id, self.cid);
        let (result, ()) = tokio::join!(port.submit_order(req), async {
            timeout(READY, self.placed.notified())
                .await
                .expect("no loopback placeOrder request");
            self.send(order_frame(self.oid, self.cid, "OPEN", seq))
                .await;
        });
        result.unwrap()
    }

    async fn settle(
        &mut self,
        primary: &LiveVenuePort,
        initial: VenueOrderResult,
        wait_ms: u64,
        frames: impl IntoIterator<Item = Value>,
    ) -> VenueOrderResult {
        let hedge = SimVenuePort::new(test_spec(VenueKind::TradeXyz, "xyz:NVDA"), 500.0).unwrap();
        let t0 = 1_797_300_000_000_u64;
        hedge.set_book(test_book_sz(t0, "100.12", "10", "100.15", "10"));

        // Exercise a transition during supervision, after the first terminal
        // lookup and hedge book check, not just any time after submission.
        let first_book = Notify::new();
        let mut on_book = |_, _| first_book.notify_one();
        let clock = || t0;
        let (settled, ()) = tokio::join!(
            settle_resting_passive_leg1(
                primary,
                &hedge,
                LegRole::Primary,
                initial,
                true,
                dec("1.00"),
                dec("100.00"),
                true,
                Decimal::ONE,
                wait_ms,
                None,
                2.0,
                1.0,
                t0,
                &clock,
                &mut on_book,
                None,
            ),
            async {
                timeout(READY, first_book.notified())
                    .await
                    .expect("supervision never observed the hedge book");
                for frame in frames {
                    self.send(frame).await;
                }
            }
        );
        settled.unwrap()
    }
}

fn build_arcus_port(
    addr: &str,
    http_url: String,
    witness: Arc<ArcusPassiveWsWitness>,
) -> ArcusLivePort {
    let signer = ArcusSigner::new(SigningKey::from_bytes(&[9; 32]), addr, 1).unwrap();
    let port = ArcusLivePort::for_test(
        serde_json::from_value(json!({
            "venue": "arcus", "market": "TEST-USD", "maker_fee_bps": 0, "taker_fee_bps": 2.25
        }))
        .unwrap(),
        ArcusInfo::new(ArcusNetwork::Testnet)
            .unwrap()
            .with_test_url(http_url.clone()),
        Some(Arc::new(
            ArcusTrading::new(ArcusNetwork::Testnet, signer)
                .unwrap()
                .with_test_url(http_url),
        )),
        ArcusAccount::new(addr, 1).unwrap(),
    );
    port.with_passive_witness(witness)
}

#[tokio::test]
async fn live_venue_port_arcus_fast_terminal_and_vwap_use_zero_rest() {
    let rest_reads = Arc::new(AtomicUsize::new(0));
    let rest_reads_srv = Arc::clone(&rest_reads);
    let (mut exchange, adapter) =
        PassiveExchange::connect(ADDR_FAST, "ord-p-1", "cid-p-1", move |_| {
            rest_reads_srv.fetch_add(1, Ordering::SeqCst);
            json!({"error": "unexpected rest read"})
        })
        .await;
    assert!(adapter.has_fast_terminal_feed());

    // First prove that the ledger actually observed the external order. A missing
    // frame must not make the two negative lookups below pass vacuously.
    let ext_req = post_only_req("cid-ext", true, "1.00", "100.00");
    let observed_after = Instant::now();
    exchange
        .send(order_frame("ord-ext", "cid-ext", "FILLED", 11))
        .await;
    let external = PassiveOrderQuery {
        req: &ext_req,
        expected_order_id: Some("ord-ext"),
        market_id: 53,
        qty: ext_req.qty,
        price: ext_req.limit_price,
        submitted_at: observed_after,
        require_complete_fills: false,
    };
    assert!(matches!(
        exchange
            .witness
            .wait_for_outcome(ADDR_FAST, 1, external, READY)
            .await,
        PassiveTerminalOutcome::Terminal(_)
    ));
    assert!(
        adapter
            .try_poll_order_terminal_fast("cid-ext", Some("ord-ext"))
            .is_none(),
        "unrecorded external order must fail closed"
    );
    assert!(
        adapter
            .try_poll_passive_terminal_fast(&ext_req, Some("ord-ext"))
            .is_none()
    );

    let req = post_only_req("cid-p-1", true, "1.00", "100.00");
    let sub = exchange.submit(&adapter, &req, 12).await;
    assert_eq!(sub.status, VenueOrderStatus::Resting);
    assert_eq!(sub.exchange_order_id.as_deref(), Some("ord-p-1"));
    assert!(
        adapter
            .try_poll_passive_terminal_fast(&req, Some("ord-p-1"))
            .is_none()
    );

    // The urgent path must resolve FILLED before the first fill report arrives.
    exchange
        .send(order_frame("ord-p-1", "cid-p-1", "FILLED", 13))
        .await;
    let fast =
        wait_for_fast_state(|| adapter.try_poll_passive_terminal_fast(&req, Some("ord-p-1"))).await;
    assert_eq!(fast.status, VenueOrderStatus::Filled);
    assert_eq!(fast.filled_qty, dec("1.00"));
    assert_eq!(fast.avg_fill_price, None);
    assert_eq!(
        adapter
            .query_passive_terminal_urgent(&req, Some("ord-p-1"))
            .await
            .unwrap(),
        Some(fast.clone())
    );
    assert_eq!(
        adapter.try_poll_order_terminal_fast("cid-p-1", None),
        Some(fast)
    );

    // Push two fills -> resolve_order_fill_vwap & query_order_terminal compute exact VWAP with 0 REST.
    exchange
        .send(json!({
            "type": "channel_data", "channel": "userFills",
            "contents": {"isSnapshot": false, "fills": [
                {"tradeId": "tp-1", "orderId": "ord-p-1", "marketId": 53, "side": "BUY",
                 "size": "0.40", "price": "100.00", "fee": "0", "role": "MAKER",
                 "createdAt": 1700000000100u64, "sequenceNumber": 14},
                {"tradeId": "tp-2", "orderId": "ord-p-1", "marketId": 53, "side": "BUY",
                 "size": "0.60", "price": "100.50", "fee": "0", "role": "MAKER",
                 "createdAt": 1700000000101u64, "sequenceNumber": 15}
            ]}
        }))
        .await;
    wait_for_fast_state(|| {
        exchange
            .witness
            .lookup_recorded_fill_vwap(ADDR_FAST, 1, 53, "ord-p-1", dec("1.00"))
    })
    .await;
    assert_eq!(
        adapter
            .resolve_order_fill_vwap("ord-p-1", dec("1.00"))
            .await,
        Some(dec("100.3"))
    );
    let full = adapter
        .query_order_terminal("cid-p-1", Some("ord-p-1"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(full.avg_fill_price, Some(dec("100.3")));
    assert_eq!(
        rest_reads.load(Ordering::SeqCst),
        0,
        "all fast-terminal, urgent passive, and fill VWAP paths must make zero REST reads"
    );
}

#[tokio::test]
async fn live_venue_port_arcus_fails_closed_on_gap_and_validates_rest_fallback() {
    check_rest_after_gap("BUY").await;
}

#[tokio::test]
async fn same_oid_and_client_with_contradictory_side_cannot_recover_in_place() {
    check_rest_after_gap("SELL").await;
}

async fn check_rest_after_gap(first_side: &str) {
    let rest_order = Arc::new(StdMutex::new(json!({
        "orderId": "ord-gap-1", "clientId": "cid-gap-1", "marketId": 53,
        "side": first_side, "status": "FILLED", "price": "100.00",
        "originalSize": "1.00", "remainingSize": "0.00",
        "updatedAt": 1_800_000_000_000_000_u64
    })));
    let rest_order_srv = Arc::clone(&rest_order);
    let (mut exchange, adapter) =
        PassiveExchange::connect(ADDR_GAP, "ord-gap-1", "cid-gap-1", move |path| {
            if path.starts_with("/v1/order/") {
                return rest_order_srv.lock().unwrap().clone();
            }
            if path.starts_with("/v1/fills") {
                return json!({"fills": [{
                    "tradeId": "tf-1", "orderId": "ord-gap-1", "clientId": "cid-gap-1",
                    "marketId": 53, "side": "BUY", "size": "1.00", "price": "99.75", "fee": "0",
                    "role": "MAKER", "createdAt": 1_800_000_000_000_500_u64
                }]});
            }
            json!({})
        })
        .await;

    let req = post_only_req("cid-gap-1", true, "1.00", "100.00");
    let sub = exchange.submit(&adapter, &req, 11).await;
    assert_eq!(sub.status, VenueOrderStatus::Resting);

    // Inject an uncovered sequence gap and wait for the actual loss of continuity.
    exchange
        .send(order_frame("ord-gap-1", "cid-gap-1", "FILLED", 19))
        .await;
    wait_for_fast_state(|| (!adapter.has_fast_terminal_feed()).then_some(())).await;
    assert!(
        adapter
            .try_poll_passive_terminal_fast(&req, Some("ord-gap-1"))
            .is_none()
    );

    if first_side == "SELL" {
        // The same OID and CID contradicted the wire. A later clean-looking row
        // cannot erase that evidence or make the VWAP authoritative.
        for side in ["SELL", "BUY"] {
            rest_order.lock().unwrap()["side"] = json!(side);
            let err = adapter
                .query_passive_terminal_urgent(&req, Some("ord-gap-1"))
                .await
                .unwrap_err();
            assert_eq!(err.to_string(), super::super::lineage::CONFLICT);
        }
        assert_eq!(
            adapter
                .resolve_order_fill_vwap("ord-gap-1", Decimal::ONE)
                .await,
            None
        );
        return;
    }
    // A gap without contradictory evidence still permits the usual REST verification.
    let term = adapter
        .query_passive_terminal_urgent(&req, Some("ord-gap-1"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(term.status, VenueOrderStatus::Filled);
    assert_eq!(term.filled_qty, dec("1.00"));
    assert_eq!(
        adapter
            .resolve_order_fill_vwap("ord-gap-1", dec("1.00"))
            .await,
        Some(dec("99.75"))
    );
}

#[tokio::test]
async fn settle_resting_passive_leg1_over_arcus_ws_resolves_fast_with_zero_rest() {
    let rest_reads = Arc::new(AtomicUsize::new(0));
    let rest_reads_srv = Arc::clone(&rest_reads);
    let (mut exchange, primary) =
        PassiveExchange::connect(ADDR_E2E_FAST, "ord-e2e-1", "cid-e2e-1", move |_| {
            rest_reads_srv.fetch_add(1, Ordering::SeqCst);
            json!({})
        })
        .await;
    let req = post_only_req("cid-e2e-1", true, "1.00", "100.00");
    let initial = exchange.submit(&primary, &req, 11).await;
    assert_eq!(initial.status, VenueOrderStatus::Resting);
    let fills = json!({
        "type": "channel_data", "channel": "userFills",
        "contents": {"isSnapshot": false, "fills": [
            {"tradeId": "e2e-f1", "orderId": "ord-e2e-1", "marketId": 53, "side": "BUY",
             "size": "0.40", "price": "99.90", "fee": "0", "role": "MAKER",
             "createdAt": 1700000000200u64, "sequenceNumber": 12},
            {"tradeId": "e2e-f2", "orderId": "ord-e2e-1", "marketId": 53, "side": "BUY",
             "size": "0.60", "price": "100.00", "fee": "0", "role": "MAKER",
             "createdAt": 1700000000201u64, "sequenceNumber": 13}
        ]}
    });
    let started = tokio::time::Instant::now();
    let settled = exchange
        .settle(
            &primary,
            initial,
            5_000,
            [fills, order_frame("ord-e2e-1", "cid-e2e-1", "FILLED", 12)],
        )
        .await;
    let elapsed = started.elapsed();

    assert_eq!(settled.status, VenueOrderStatus::Filled);
    assert_eq!(settled.filled_qty, dec("1.00"));
    assert_eq!(
        primary
            .resolve_order_fill_vwap("ord-e2e-1", dec("1.00"))
            .await,
        Some(dec("99.96"))
    );
    assert!(
        elapsed < Duration::from_secs(1),
        "passive WS exit should resolve far ahead of 5s wait_ms, took {elapsed:?}"
    );
    assert_eq!(
        rest_reads.load(Ordering::SeqCst),
        0,
        "settle_resting_passive_leg1 over Arcus passive WS must execute 0 REST reads"
    );
}

#[tokio::test]
async fn settle_resting_passive_leg1_over_arcus_ws_recovers_via_rest_on_mid_wait_gap() {
    let rest_order_calls = Arc::new(AtomicUsize::new(0));
    let rest_order_calls_srv = Arc::clone(&rest_order_calls);
    let (mut exchange, primary) =
        PassiveExchange::connect(ADDR_E2E_GAP, "ord-e2e-gap", "cid-e2e-gap", move |path| {
            if path.starts_with("/v1/order/") {
                rest_order_calls_srv.fetch_add(1, Ordering::SeqCst);
                return json!({
                    "orderId": "ord-e2e-gap", "clientId": "cid-e2e-gap", "marketId": 53,
                    "side": "BUY", "status": "FILLED", "price": "100.00",
                    "originalSize": "1.00", "remainingSize": "0.00",
                    "updatedAt": 1_800_000_000_000_000_u64
                });
            }
            if path.starts_with("/v1/fills") {
                return json!({"fills": [{
                    "tradeId": "e2e-gap-f1", "orderId": "ord-e2e-gap", "clientId": "cid-e2e-gap",
                    "marketId": 53, "side": "BUY", "size": "1.00", "price": "99.92", "fee": "0",
                    "role": "MAKER", "createdAt": 1_800_000_000_000_500_u64
                }]});
            }
            json!({})
        })
        .await;

    let req = post_only_req("cid-e2e-gap", true, "1.00", "100.00");
    let initial = exchange.submit(&primary, &req, 11).await;
    assert_eq!(initial.status, VenueOrderStatus::Resting);
    assert_eq!(rest_order_calls.load(Ordering::SeqCst), 0);
    let gap = order_frame("ord-e2e-gap", "cid-e2e-gap", "FILLED", 99);
    let settled = exchange.settle(&primary, initial, 3_000, [gap]).await;
    assert!(!primary.has_fast_terminal_feed());
    assert_eq!(settled.status, VenueOrderStatus::Filled);
    assert_eq!(settled.filled_qty, dec("1.00"));
    assert!(
        rest_order_calls.load(Ordering::SeqCst) >= 1,
        "after StreamLost gap, supervision must fail closed to authoritative REST lookup"
    );
    assert_eq!(
        primary
            .resolve_order_fill_vwap("ord-e2e-gap", dec("1.00"))
            .await,
        Some(dec("99.92"))
    );
}

#[tokio::test]
async fn arcus_rest_zero_cancel_cannot_replace_ws_filled_without_fill_details() {
    use super::super::lineage::CONFLICT;

    const ADDR: &str = "0x6666666666666666666666666666666666666666";
    const OID: &str = "ord-conflict";
    const CID: &str = "cid-conflict";
    let reads = Arc::new(AtomicUsize::new(0));
    let observed = Arc::clone(&reads);
    let (mut exchange, port) = PassiveExchange::connect(ADDR, OID, CID, move |path| {
        assert_eq!(path, "/v1/order/ord-conflict");
        observed.fetch_add(1, Ordering::SeqCst);
        json!({
            "orderId": OID, "clientId": CID, "marketId": 53, "side": "BUY",
            "status": "CANCELED", "price": "100.00", "originalSize": "1.00",
            "remainingSize": "1.00", "updatedAt": 1_800_000_000_000_000_u64
        })
    })
    .await;
    let req = post_only_req(CID, true, "1.00", "100.00");
    let sub = exchange.submit(&port, &req, 11).await;
    assert_eq!(sub.status, VenueOrderStatus::Resting);
    assert_eq!(sub.exchange_order_id.as_deref(), Some(OID));

    exchange.send(order_frame(OID, CID, "FILLED", 12)).await;
    let fast = wait_for_fast_state(|| port.try_poll_passive_terminal_fast(&req, Some(OID))).await;
    assert_eq!(fast.status, VenueOrderStatus::Filled);
    assert_eq!(fast.filled_qty, Decimal::ONE);
    assert_eq!(fast.avg_fill_price, None);
    assert_eq!(
        exchange
            .witness
            .lookup_recorded_order_fast(ADDR, 1, 53, CID, Some(OID), true),
        PassiveTerminalOutcome::NotReady
    );

    // Lose continuity on a different order so the original terminal evidence
    // stays intact while the urgent query must consult REST.
    exchange
        .send(order_frame("ord-other", "cid-other", "OPEN", 99))
        .await;
    wait_for_fast_state(|| (!port.has_fast_terminal_feed()).then_some(())).await;
    assert_eq!(reads.load(Ordering::SeqCst), 0);
    let err = port
        .query_passive_terminal_urgent(&req, Some(OID))
        .await
        .unwrap_err();
    assert_eq!(err.to_string(), CONFLICT);
    assert_eq!(reads.load(Ordering::SeqCst), 1);

    // A later lookup must not re-read an apparently clean replacement.
    let err = port.query_order_terminal(CID, Some(OID)).await.unwrap_err();
    assert_eq!(err.to_string(), CONFLICT);
    assert_eq!(reads.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn live_fenced_ioc_observation_waits_for_passive_fills_with_no_reads() {
    use crate::runtime::venue_port::{FencedIoc, FencedObservation};
    let reads = Arc::new(AtomicUsize::new(0));
    let on_read = reads.clone();
    let (mut exchange, adapter) =
        PassiveExchange::connect(ADDR_FAST, "limited", "cid-ioc", move |_| {
            on_read.fetch_add(1, Ordering::SeqCst);
            json!({"error":"unexpected"})
        })
        .await;
    let mut req = post_only_req("cid-ioc", true, "1", "100");
    req.tif = OrderTimeInForce::Ioc;
    let t = Instant::now();
    assert!(exchange.witness.record_submission(53, &req, t));
    let mut query = FencedIoc {
        wire: req,
        market: 53,
        oid: None,
        reported_average: None,
        reported_fill: Decimal::ZERO,
        submission: t..=t,
    };
    let mut frame = order_frame("limited", "cid-ioc", "FILLED", 11);
    let row = &mut frame["contents"]["orders"][0];
    row["timeInForce"] = json!("IOC");
    row["reduceOnly"] = json!(true);
    exchange.send(frame).await;
    wait_for_fast_state(|| adapter.try_poll_order_terminal_fast("cid-ioc", None)).await;
    assert!(adapter.observe_fenced_ioc(&query).is_none());
    exchange.send(json!({"type":"channel_data","channel":"userFills","contents":{"isSnapshot":false,
        "fills":[{"tradeId":"ioc-trade","orderId":"limited","marketId":53,"side":"BUY",
        "size":"1","price":"99","fee":"0","role":"TAKER","createdAt":1700000000111u64,"sequenceNumber":12}]}})).await;
    assert_eq!(
        wait_for_fast_state(|| adapter.observe_fenced_ioc(&query)).await,
        FencedObservation::Filled
    );
    query.reported_fill = Decimal::ONE;
    query.reported_average = Some(dec("99"));
    assert_eq!(
        adapter.observe_fenced_ioc(&query),
        Some(FencedObservation::Filled)
    );
    query.reported_average = Some(dec("98"));
    assert_eq!(adapter.observe_fenced_ioc(&query), None);
    assert_eq!(reads.load(Ordering::SeqCst), 0);
}
