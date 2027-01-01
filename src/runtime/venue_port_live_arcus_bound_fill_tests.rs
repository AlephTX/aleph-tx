//! Order-bound REST evidence, price and role checks.
use super::*;

#[tokio::test]
async fn bound_rest_query_checks_every_slice_and_keeps_conflicts() {
    for case in [
        "valid",
        "sell",
        "side",
        "client",
        "limit",
        "changed_timestamp",
        "changed_role",
    ] {
        let calls = Arc::new(AtomicUsize::new(0));
        let submit_calls = calls.clone();
        let url = mock_status_exchange(move |path, _| match path {
            "/v1/order/oid-bound" => (
                "200 OK",
                json!({
                    "orderId":"oid-bound", "clientId":"pb-vwap-1", "marketId":53, "side":"SELL",
                    "status":"FILLED", "price":"100", "originalSize":"1", "remainingSize":"0",
                    "updatedAt":1_800_000_000_000_100_u64
                }),
            ),
            "/v1/fills" => {
                let round = submit_calls.fetch_add(1, Ordering::SeqCst);
                let side = if case == "side" { "BUY" } else { "SELL" };
                let mut first = fill_json("first", "oid-bound", side, "0.5", "102");
                if round == 0 && matches!(case, "changed_timestamp" | "changed_role") {
                    return ("200 OK", json!({"fills":[first]}));
                }
                if case == "changed_timestamp" {
                    first["createdAt"] = json!(1_800_000_000_000_001_u64);
                }
                if case == "changed_role" {
                    first["role"] = json!("maker");
                }
                if case == "client" {
                    first["clientId"] = json!("other");
                }
                if case == "sell" {
                    first.as_object_mut().unwrap().remove("clientId");
                }
                let second = fill_json(
                    "second",
                    "oid-bound",
                    side,
                    "0.5",
                    if case == "limit" { "99" } else { "100" },
                );
                ("200 OK", json!({"fills":[first,second]}))
            }
            _ => ("404 Not Found", Value::Null),
        })
        .await;
        let port = live_arcus_port(&format!("0x{}", "d2".repeat(20)), url);
        let term = port
            .query_order_terminal_inner("pb-vwap-1", Some("oid-bound"), true)
            .await;
        if matches!(case, "valid" | "sell") {
            assert_eq!(
                term.unwrap().unwrap().avg_fill_price,
                Some(Decimal::new(101, 0))
            );
        } else {
            assert!(term.is_err(), "{case}");
            assert!(
                port.query_order_terminal_inner("pb-vwap-1", Some("oid-bound"), false)
                    .await
                    .is_err()
            );
            assert!(port.lineage_clear(Some("distinct"), Some("unrelated")));
        }
        assert_eq!(
            calls.load(Ordering::SeqCst),
            if case.starts_with("changed_") { 2 } else { 1 }
        );
    }
}

#[tokio::test]
async fn bound_rest_ioc_never_averages_away_a_worse_fill_or_maker_execution() {
    for case in ["limit", "maker", "client", "valid"] {
        let url = mock_status_exchange(move |path, _| match path {
            "/v1/placeOrder" => (
                "200 OK",
                json!({"status":"accepted","orderId":"oid-buy","clientId":"pb-vwap-1"}),
            ),
            "/v1/order/oid-buy" => (
                "200 OK",
                json!({
                    "orderId":"oid-buy", "clientId":"pb-vwap-1", "marketId":53, "side":"BUY",
                    "status":"FILLED", "price":"100", "originalSize":"1", "remainingSize":"0",
                    "updatedAt":1_800_000_000_000_100_u64
                }),
            ),
            "/v1/fills" => {
                let mut b = fill_json(
                    "b",
                    "oid-buy",
                    "BUY",
                    "0.5",
                    if case == "limit" { "101" } else { "100" },
                );
                if case == "maker" {
                    b["role"] = json!("MAKER");
                }
                if case == "client" {
                    b["clientId"] = json!("other");
                }
                (
                    "200 OK",
                    json!({"fills":[fill_json("a","oid-buy","BUY","0.5","98"),b]}),
                )
            }
            _ => ("404 Not Found", Value::Null),
        })
        .await;
        let port = LiveVenuePort::Arcus(live_arcus_port(&format!("0x{}", "d3".repeat(20)), url));
        let req = VenueOrderReq {
            client_order_id: "pb-vwap-1".to_owned(),
            is_buy: true,
            qty: Decimal::ONE,
            limit_price: Decimal::new(100, 0),
            tif: OrderTimeInForce::Ioc,
            reduce_only: true,
        };
        let receipt = port
            .submit_with_journal(&req, &mut |_, _| Ok(()))
            .await
            .unwrap();
        if case == "valid" {
            assert_eq!(receipt.status, VenueOrderStatus::Filled);
            assert_eq!(receipt.avg_fill_price, Some(Decimal::new(99, 0)));
        } else {
            assert_eq!(receipt.status, VenueOrderStatus::UncertainTimeout, "{case}");
            assert!(receipt.avg_fill_price.is_none());
            assert!(
                port.query_order_terminal("pb-vwap-1", Some("oid-buy"))
                    .await
                    .is_err()
            );
        }
    }
}

#[tokio::test]
async fn bound_rest_post_only_requires_maker_but_gtc_can_cross() {
    for (tif, role, accepted) in [
        (OrderTimeInForce::PostOnly, "taker", false),
        (OrderTimeInForce::PostOnly, "MAKER", true),
        (OrderTimeInForce::Gtc, "taker", true),
        (OrderTimeInForce::Gtc, "maker", true),
    ] {
        let url = mock_status_exchange(move |_, _| {
            let mut row = fill_json("t", "oid-role", "BUY", "1", "100");
            row["role"] = json!(role);
            ("200 OK", json!({"fills":[row]}))
        })
        .await;
        let port = live_arcus_port(&format!("0x{}", "d4".repeat(20)), url);
        let wire = VenueOrderReq {
            client_order_id: "pb-vwap-1".to_owned(),
            is_buy: true,
            qty: Decimal::ONE,
            limit_price: Decimal::new(100, 0),
            tif,
            reduce_only: true,
        };
        let px = port
            .resolve_bound_fill_vwap(
                "oid-role",
                Decimal::ONE,
                Some(vwap::FillBinding::submitted(&wire)),
            )
            .await;
        assert_eq!(px, accepted.then_some(wire.limit_price));
        assert_eq!(
            port.lineage_clear(Some("oid-role"), Some(&wire.client_order_id)),
            accepted
        );
    }
}

#[tokio::test]
async fn bound_rest_rechecks_after_stale_unbound_quantity_and_unrepresentable_notional() {
    let calls = Arc::new(AtomicUsize::new(0));
    let polls = calls.clone();
    let url = mock_status_exchange(move |_, _| {
        let price = if polls.fetch_add(1, Ordering::SeqCst) == 1 {
            "79228162514264337593543950335"
        } else {
            "100"
        };
        (
            "200 OK",
            json!({"fills":[fill_json("t", "oid-old", "SELL", "2", price)]}),
        )
    })
    .await;
    let port = live_arcus_port(&format!("0x{}", "d5".repeat(20)), url);
    let binding = Some(vwap::FillBinding::recovered("pb-vwap-1", None));
    assert_eq!(port.resolve_fill_vwap("oid-old", Decimal::ONE).await, None);
    assert!(port.lineage_clear(Some("oid-old"), None));
    assert_eq!(
        port.resolve_bound_fill_vwap("oid-old", Decimal::TWO, binding)
            .await,
        None
    );
    assert!(port.lineage_clear(Some("oid-old"), Some("pb-vwap-1")));
    assert_eq!(
        port.resolve_bound_fill_vwap("oid-old", Decimal::TWO, binding)
            .await,
        Some(Decimal::new(100, 0))
    );
    assert_eq!(calls.load(Ordering::SeqCst), 3);
}
