use super::*;

#[tokio::test]
async fn w5_2_bundle_resolve_venue_fill_ms_reads_hl_and_lighter() {
    use crate::strategy::sequential_basis::SequentialLeg;
    let (hl_tx, hl_rx) = mpsc::channel(8);
    let hl_ws = SharedHlPrivateWs::from_rx_for_test(hl_rx, "io:NVDA");
    let hl_fill: UserFill = serde_json::from_str(
        r#"{"coin":"io:NVDA","px":"100.0","sz":"0.5","side":"B","time":1795900004800,"oid":77,"tid":88,"fee":"0.01","cloid":"0xcloid"}"#,
    )
    .unwrap();
    let mut hl_final = hl_fill.clone();
    hl_final.tid += 1;
    hl_final.time += 50;
    hl_final.cloid = None;
    hl_tx
        .send(HyperliquidPrivateWsEvent::UserFills {
            connection_epoch: 1,
            is_snapshot: false,
            fills: vec![hl_fill, hl_final],
        })
        .await
        .unwrap();
    tokio::task::yield_now().await;

    let ((_exec_tx, exec_rx), (priv_tx, priv_rx)) = (mpsc::channel(8), mpsc::channel(8));
    let mut bundle = EntropyLighterWsBundle::disabled();
    let mut lt = LighterWsSession::from_parts(
        LighterDomain::CoreMainnet,
        42,
        110,
        None,
        priv_rx,
        None,
        exec_rx,
        Arc::clone(&bundle.waf_breaker),
    );
    let lt_fill: crate::exchanges::lighter::private_ws::LighterWsFill = serde_json::from_str(
        r#"{"trade_id":99,"market_id":110,"size":"0.5","price":"100.0","ask_id":1,"bid_id":2,"ask_account_id":32,"bid_account_id":42,"bid_client_id":17,"is_maker_ask":false,"timestamp":1795900004,"transaction_time":1795900004900}"#,
    )
    .unwrap();
    let mut later_fill = lt_fill.clone();
    later_fill.trade_id += 1;
    later_fill.bid_client_id = Some(18);
    later_fill.ask_client_id = Some(17);
    later_fill.transaction_time = Some(1_795_900_004_999);
    let mut final_fill = lt_fill.clone();
    final_fill.trade_id += 2;
    // The first fill uses microseconds, the final fill milliseconds.
    final_fill.transaction_time = Some(1_795_900_004_925);
    let mut lt_fill = lt_fill;
    lt_fill.transaction_time = Some(1_795_900_004_900_123);
    priv_tx
        .send(LighterPrivateWsEvent::Fills {
            domain: LighterDomain::CoreMainnet,
            channel: "account_market:110:42".into(),
            is_snapshot: false,
            fills: vec![lt_fill, later_fill, final_fill],
            transaction_time: Some(1_795_900_004_900),
            high_water_block_height: None,
        })
        .await
        .unwrap();
    lt.remember_signed_order("signed-17".into(), 17);
    lt.drain_events(1_795_900_005_000);
    bundle.hl_ws = Some(hl_ws);
    bundle.lighter_ws = Some(Arc::new(AsyncMutex::new(lt)));

    let r1 =
        bundle.resolve_venue_fill_ms(SequentialLeg::Entropy, "0xcloid", None, true, Decimal::ONE);
    let r2 = bundle.resolve_venue_fill_ms(
        SequentialLeg::Entropy,
        "0xcloid",
        Some("77"),
        true,
        Decimal::ONE,
    );
    let r3 = bundle.resolve_venue_fill_ms(
        SequentialLeg::Lighter,
        "local-17",
        Some("signed-17"),
        true,
        Decimal::ONE,
    );
    assert_eq!(
        bundle.resolve_venue_fill_ms(
            SequentialLeg::Lighter,
            "other",
            Some("missing"),
            true,
            Decimal::ONE
        ),
        None
    );
    assert_eq!(r1, Some((1_795_900_004_850, "hl_ws_user_fill")));
    assert_eq!(r2, Some((1_795_900_004_850, "hl_ws_user_fill")));
    assert_eq!(r3, Some((1_795_900_004_925, "lighter_ws_transaction_time")));
    for (leg, cloid, oid, is_buy, size) in [
        (SequentialLeg::Entropy, "other", "77", true, Decimal::ONE),
        (SequentialLeg::Entropy, "0xcloid", "78", true, Decimal::ONE),
        (
            SequentialLeg::Entropy,
            "0xcloid",
            "invalid",
            true,
            Decimal::ONE,
        ),
        (SequentialLeg::Entropy, "0xcloid", "77", false, Decimal::ONE),
        (SequentialLeg::Entropy, "0xcloid", "77", true, Decimal::TWO),
        (
            SequentialLeg::Lighter,
            "local-17",
            "signed-17",
            false,
            Decimal::ONE,
        ),
        (
            SequentialLeg::Lighter,
            "local-17",
            "signed-17",
            true,
            Decimal::TWO,
        ),
    ] {
        assert_eq!(
            bundle.resolve_venue_fill_ms(leg, cloid, Some(oid), is_buy, size),
            None
        );
    }
    let _busy = bundle.lighter_ws.as_ref().unwrap().lock().await;
    assert_eq!(
        bundle.resolve_venue_fill_ms(
            SequentialLeg::Lighter,
            "local-17",
            Some("signed-17"),
            true,
            Decimal::ONE
        ),
        None,
    );
}
