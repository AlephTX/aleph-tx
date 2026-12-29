use super::*;
use ed25519_dalek::{Signature, Verifier};

const ADDRESS: &str = "0x11111111111111111111111111111111111111Ab";
const TS: u64 = 1_800_000_000_000_000_000;

fn market() -> Market {
    serde_json::from_value(serde_json::json!({
        "marketId": 1, "marketDisplayName": "BTC-USD", "status":"ONLINE",
        "type":"PERPETUAL", "baseAsset":"BTC","quoteAsset":"USD","tickSize":"0.1",
        "stepSize":"0.001","minOrderSize":"0.001","maxOrderSize":"10",
        "minOrderNotional":"5",
        "tickTiers": [{"upToPrice":"50000","tick":"0.1"},{"tick":"0.5"}]
    }))
    .unwrap()
}

#[test]
fn typed_place_and_cancel_sign_the_exact_arcus_wire_values() {
    let signer = ArcusSigner::new(SigningKey::from_bytes(&[7; 32]), ADDRESS, 2).unwrap();
    let request = signer
        .place_limit(
            &market(),
            LimitOrder {
                side: Side::Sell,
                quantity: Decimal::new(2, 3),
                price: Decimal::new(600005, 1),
                time_in_force: TimeInForce::Ioc,
                reduce_only: true,
                client_id: "MixedCase",
            },
            TS,
        )
        .unwrap();
    assert_eq!(request.body["goodTilTime"], "1803456000000000");
    assert_eq!(request.body["timestamp"], TS);
    assert_eq!(request.body["clientId"], "MixedCase");
    assert_eq!(request.body["reduceOnly"], true);
    let canonical = br#"{"ad":"0x11111111111111111111111111111111111111ab","ai":2,"c":"MixedCase","ct":1800000000000000000,"g":1803456000000000000,"m":1,"op":1,"p":600005,"q":2,"r":1,"s":1,"t":2,"v":1}"#;
    verify(&signer, &request, canonical);
    let cancel = signer.cancel_by_order_id(1, "OrderCase", TS).unwrap();
    assert_eq!(cancel.body["kind"], "orderId");
    verify(&signer, &cancel, br#"{"ad":"0x11111111111111111111111111111111111111ab","ai":2,"ct":1800000000000000000,"id":"OrderCase","m":1,"op":2,"v":1}"#);
    let cancel = signer.cancel_by_client_id(1, "MixedCase", TS).unwrap();
    assert_eq!(cancel.body["kind"], "clientId");
    assert!(cancel.body.get("orderId").is_none());
    verify(&signer, &cancel, br#"{"ad":"0x11111111111111111111111111111111111111ab","ai":2,"c":"MixedCase","ct":1800000000000000000,"m":1,"op":2,"v":1}"#);
    let cancel_all = signer.cancel_all(Some(1), TS).unwrap();
    verify(&signer, &cancel_all, br#"1800000000000000000cancelAllOrders{"accountIndex":2,"address":"0x11111111111111111111111111111111111111ab","marketId":1}"#);
}

fn verify(signer: &ArcusSigner, request: &SignedRequest, bytes: &[u8]) {
    let signature = Signature::from_slice(&hex::decode(&request.signature).unwrap()).unwrap();
    signer
        .key
        .verifying_key()
        .verify(bytes, &signature)
        .unwrap();
}

#[test]
fn rejects_bad_tick_tier_quantity_step_or_market_status() {
    let signer = ArcusSigner::new(SigningKey::from_bytes(&[7; 32]), ADDRESS, 0).unwrap();
    let order = |p, q| LimitOrder {
        side: Side::Buy,
        quantity: Decimal::new(q, 4),
        price: Decimal::new(p, 1),
        time_in_force: TimeInForce::Ioc,
        reduce_only: false,
        client_id: "test",
    };
    let mut m = market();
    assert!(signer.place_limit(&m, order(600001, 20), TS).is_err());
    assert!(signer.place_limit(&m, order(600005, 21), TS).is_err());
    m.status = "OFFLINE".into();
    assert!(signer.place_limit(&m, order(600005, 20), TS).is_err());
}

#[test]
fn reduce_only_can_close_below_minimum_notional() {
    let signer = ArcusSigner::new(SigningKey::from_bytes(&[7; 32]), ADDRESS, 0).unwrap();
    let order = |reduce_only, client_id| LimitOrder {
        side: Side::Sell,
        quantity: Decimal::new(1, 3),
        price: Decimal::new(4000, 0),
        time_in_force: TimeInForce::Ioc,
        reduce_only,
        client_id,
    };
    let market = market();
    assert!(
        signer
            .place_limit(&market, order(false, "close-1"), TS)
            .is_err()
    );
    assert!(
        signer
            .place_limit(&market, order(true, "close-1"), TS)
            .is_ok()
    );
    assert!(
        signer
            .place_limit(&market, order(true, "invalid id"), TS)
            .is_err()
    );
}

#[test]
fn empty_book_does_not_invent_prices() {
    let book: Book = serde_json::from_value(serde_json::json!({
        "bestBid":null,"bestAsk":null,"lastSequenceId":1,
        "globalSequenceId":5,"timestamp":1800000000000000_u64
    }))
    .unwrap();
    book.validate().unwrap();
    assert!(book.best_bid.is_none() && book.best_ask.is_none());
}

#[test]
fn modify_limit_signs_exact_op3_payload_and_body_schema() {
    let signer = ArcusSigner::new(SigningKey::from_bytes(&[7; 32]), ADDRESS, 2).unwrap();
    let m = market();
    let base = ModifyOrder {
        target: ModifyTarget::ClientId("a-0001-000000000007"),
        side: Side::Buy,
        quantity: Decimal::new(3, 3),
        price: Decimal::new(600005, 1),
        time_in_force: TimeInForce::Alo,
        reduce_only: false,
        good_til_time_us: Some(1_803_456_000_000_000),
    };
    let by_cid = signer.modify_limit(&m, base.clone(), TS).unwrap();
    assert!(by_cid.path == "/v1/modifyOrder" && by_cid.body["side"] == "BUY");
    assert!(
        by_cid.body["clientTime"] == "1800000000000000000" && by_cid.body["reduceOnly"] == false
    );
    assert_eq!(by_cid.body["goodTilTime"], "1803456000000000");
    assert_eq!(by_cid.body["clientId"], "a-0001-000000000007");
    assert_eq!(by_cid.body.as_object().unwrap().len(), 11);
    for k in ["orderSide", "orderType", "timestamp", "orderId"] {
        assert!(by_cid.body.get(k).is_none());
    }
    verify(
        &signer,
        &by_cid,
        br#"{"ad":"0x11111111111111111111111111111111111111ab","ai":2,"c":"a-0001-000000000007","ct":1800000000000000000,"g":1803456000000000000,"m":1,"op":3,"p":600005,"q":3,"r":0,"s":0,"t":3,"v":1}"#,
    );
    for (gtt, msg) in [
        (None, "from placement"),
        (Some(TS / 1_000), "after clientTime"),
    ] {
        let mut bad = base.clone();
        bad.good_til_time_us = gtt;
        let err = signer.modify_limit(&m, bad, TS).err().unwrap();
        assert!(err.to_string().contains(msg), "{err}");
    }
    let oid_ord = ModifyOrder {
        target: ModifyTarget::OrderId("ord-999"),
        side: Side::Sell,
        quantity: Decimal::new(2, 3),
        price: Decimal::new(600010, 1),
        time_in_force: TimeInForce::Gtt,
        reduce_only: true,
        ..base
    };
    let by_oid = signer.modify_limit(&m, oid_ord, TS).unwrap();
    assert!(by_oid.body["orderId"] == "ord-999" && by_oid.body.get("clientId").is_none());
    assert!(by_oid.body["side"] == "SELL" && by_oid.body.as_object().unwrap().len() == 11);
    verify(
        &signer,
        &by_oid,
        br#"{"ad":"0x11111111111111111111111111111111111111ab","ai":2,"ct":1800000000000000000,"g":1803456000000000000,"id":"ord-999","m":1,"op":3,"p":600010,"q":2,"r":1,"s":1,"t":0,"v":1}"#,
    );
}
