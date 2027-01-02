use super::adapters::{SimOrderOutcome, SimVenuePort};
use super::*;
use crate::strategy::basis_core::NormalizedLegBook;
use crate::venues::ExecutionTopology;
use rust_decimal::Decimal;

fn spec(
    venue: VenueKind,
    market: &str,
    maker_fee_bps: f64,
    taker_fee_bps: f64,
    taker_delay_ms: u64,
) -> VenueMarketSpec {
    VenueMarketSpec {
        venue,
        market: market.to_owned(),
        asset_class: "equity".to_owned(),
        tier: "default".to_owned(),
        settlement_currency: None,
        maker_fee_bps,
        taker_fee_bps,
        maker_delay_ms: 0,
        taker_delay_ms,
        step_size: Decimal::new(1, 3),
        min_order_size: Decimal::new(1, 3),
        min_order_notional_usd: 10.0,
        shm_exchange_id: None,
        shm_symbol_id: None,
    }
}

#[test]
fn venue_kind_parses_all_supported_exchanges_and_aliases() {
    assert_eq!(VenueKind::parse("arcus").expect("arcus"), VenueKind::Arcus);
    assert_eq!(
        VenueKind::parse("tradexyz").expect("tradexyz"),
        VenueKind::TradeXyz
    );
    assert_eq!(VenueKind::parse("xyz").expect("xyz"), VenueKind::TradeXyz);
    assert_eq!(VenueKind::parse("io").expect("io"), VenueKind::Entropy);
    assert_eq!(VenueKind::parse("bulk").expect("bulk"), VenueKind::Bulk);
    assert_eq!(
        VenueKind::parse("hyperliquid").expect("hl"),
        VenueKind::Hyperliquid
    );
    assert_eq!(
        VenueKind::parse("lighter").expect("lighter"),
        VenueKind::Lighter
    );
    assert!(VenueKind::parse("unknown_exchange").is_err());
}

#[test]
fn audit_arcus_xyz_detects_cross_stablecoin_and_arcus_maker_first() {
    let arcus = spec(VenueKind::Arcus, "NVDA-USD", 0.0, 2.25, 0);
    let xyz = spec(VenueKind::TradeXyz, "xyz:NVDA", 0.30, 0.90, 0);

    let maker_audit = audit_pair_capabilities(&arcus, &xyz, false).expect("arcus-xyz maker audit");
    assert!(!maker_audit.same_settlement_currency);
    assert!(maker_audit.requires_cross_stablecoin_peg);
    assert_eq!(
        maker_audit.recommended_topology,
        ExecutionTopology::MakerFirst {
            maker_leg: 0,
            hedge_leg: 1
        }
    );
    assert_eq!(maker_audit.recommended_first_leg, LegRole::Primary);
    assert!((maker_audit.roundtrip_taker_fee_bps - 6.30).abs() < 1e-9);
    assert!((maker_audit.roundtrip_maker_primary_fee_bps - 4.05).abs() < 1e-9);

    let taker_audit = audit_pair_capabilities(&arcus, &xyz, true).expect("arcus-xyz taker audit");
    assert_eq!(
        taker_audit.recommended_topology,
        ExecutionTopology::ConcurrentProtectedIoc
    );
}

#[test]
fn audit_xyz_entropy_is_native_usdc_without_cross_stablecoin_peg() {
    let xyz = spec(VenueKind::TradeXyz, "xyz:NVDA", 0.30, 0.90, 0);
    let io = spec(VenueKind::Entropy, "io:NVDA", 0.30, 0.90, 0);

    let audit = audit_pair_capabilities(&xyz, &io, true).expect("xyz-io audit");
    assert!(audit.same_settlement_currency);
    assert!(!audit.requires_cross_stablecoin_peg);
    assert_eq!(audit.primary_settlement, "USDC");
    assert_eq!(audit.hedge_settlement, "USDC");
    assert_eq!(
        audit.recommended_topology,
        ExecutionTopology::ConcurrentProtectedIoc
    );
    assert!((audit.roundtrip_taker_fee_bps - 3.60).abs() < 1e-9);
}

#[test]
fn audit_bulk_hyperliquid_crypto_is_native_usdc_zero_speedbump() {
    let mut bulk = spec(VenueKind::Bulk, "BTC-USD", 0.0, 2.50, 0);
    bulk.asset_class = "crypto".to_owned();
    let mut hl = spec(VenueKind::Hyperliquid, "BTC", 1.50, 4.50, 0);
    hl.asset_class = "crypto".to_owned();

    let audit = audit_pair_capabilities(&bulk, &hl, false).expect("bulk-hl audit");
    assert!(audit.same_settlement_currency);
    assert!(!audit.requires_cross_stablecoin_peg);
    assert!(!audit.has_speed_bump_asymmetry);
    assert_eq!(
        audit.recommended_topology,
        ExecutionTopology::MakerFirst {
            maker_leg: 0,
            hedge_leg: 1
        }
    );
}

#[test]
fn audit_asymmetric_speedbump_selects_slow_leg_first_in_dual_taker() {
    let xyz = spec(VenueKind::TradeXyz, "xyz:NVDA", 0.30, 0.90, 0);
    let lighter = spec(VenueKind::Lighter, "110", 0.0, 0.0, 300);

    let audit = audit_pair_capabilities(&xyz, &lighter, true).expect("xyz-lighter audit");
    assert!(audit.same_settlement_currency);
    assert!(audit.has_speed_bump_asymmetry);
    assert_eq!(
        audit.recommended_topology,
        ExecutionTopology::SlowLegFirst {
            first_leg: 1,
            second_leg: 0
        }
    );
    assert_eq!(audit.recommended_first_leg, LegRole::Hedge);
}

#[test]
fn audit_rejects_same_liquidity_domain_pair() {
    let a = spec(VenueKind::Arcus, "NVDA-USD", 0.0, 2.25, 0);
    let b = spec(VenueKind::Arcus, "MU-USD", 0.0, 2.25, 0);
    assert!(audit_pair_capabilities(&a, &b, true).is_err());
}

#[tokio::test]
async fn sim_venue_port_tracks_fills_rejects_timeouts_and_account_faults() {
    let port =
        SimVenuePort::new(spec(VenueKind::Bulk, "BTC-USD", 0.0, 2.5, 0), 500.0).expect("sim port");
    let book = NormalizedLegBook::from_l1(
        1_700_000_000_000,
        1_700_000_000_005,
        Decimal::new(90000, 0),
        Decimal::new(5, 0),
        Decimal::new(90010, 0),
        Decimal::new(5, 0),
    )
    .expect("book");
    port.set_book(book);
    port.push_outcome(SimOrderOutcome::FillRatio(Decimal::new(5, 1)));
    port.push_outcome(SimOrderOutcome::UncertainTimeout);
    port.fail_next_account_queries(1);

    let r1 = port
        .submit_order(&VenueOrderReq {
            client_order_id: "c-1".to_owned(),
            is_buy: true,
            qty: Decimal::new(2, 0),
            limit_price: Decimal::new(90050, 0),
            tif: OrderTimeInForce::Ioc,
            reduce_only: false,
        })
        .await
        .expect("r1");
    assert_eq!(r1.status, VenueOrderStatus::PartialFill);
    assert_eq!(r1.filled_qty, Decimal::new(1, 0));
    assert_eq!(port.position(), Decimal::new(1, 0));

    let r2 = port
        .submit_order(&VenueOrderReq {
            client_order_id: "c-2".to_owned(),
            is_buy: false,
            qty: Decimal::new(1, 0),
            limit_price: Decimal::new(89950, 0),
            tif: OrderTimeInForce::Ioc,
            reduce_only: true,
        })
        .await
        .expect("r2");
    assert_eq!(r2.status, VenueOrderStatus::UncertainTimeout);

    assert!(port.fetch_account(1_700_000_001_000).await.is_err());
    let acct = port.fetch_account(1_700_000_002_000).await.expect("acct");
    assert_eq!(acct.position_qty, Decimal::new(1, 0));
    assert_eq!(port.account_queries(), 2);
}

#[test]
fn live_port_quantization_cloid_and_env_loader_work_deterministically() {
    use super::live::{
        derive_hl_cloid, load_env_files, quantize_price_for_tick, quantize_qty_for_step,
    };

    // Buy rounds down to avoid crossing more aggressively; sell rounds up.
    let tick = Decimal::new(1, 2); // 0.01
    assert_eq!(
        quantize_price_for_tick(Decimal::new(123456, 3), tick, true),
        Decimal::new(12345, 2)
    );
    assert_eq!(
        quantize_price_for_tick(Decimal::new(123451, 3), tick, false),
        Decimal::new(12346, 2)
    );
    // Quantity always truncates toward zero on step size.
    let step = Decimal::new(1, 3); // 0.001
    assert_eq!(
        quantize_qty_for_step(Decimal::new(12349, 4), step),
        Decimal::new(1234, 3)
    );

    // Valid 16-byte hex cloid passes through lowercase; arbitrary IDs hash to valid 0x + 32 hex.
    let valid_hex = "0x0123456789ABCDEF0123456789abcdef";
    assert_eq!(
        derive_hl_cloid(valid_hex),
        "0x0123456789abcdef0123456789abcdef"
    );
    let derived = derive_hl_cloid("pb-arcus-xyz-42");
    assert!(derived.starts_with("0x"));
    assert_eq!(derived.len(), 34);
    assert_eq!(derived, derive_hl_cloid("pb-arcus-xyz-42"));

    // Env file loader handles comments, export prefixes, quotes, and multi-file overrides.
    let dir =
        std::env::temp_dir().join(format!("aleph_venue_port_env_test_{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("mkdir");
    let f1 = dir.join("a.env");
    let f2 = dir.join("b.env");
    std::fs::write(&f1, "# comment\nexport FOO=\"one\"\nBAR='two'\n").expect("write f1");
    std::fs::write(&f2, "BAR=override\nBAZ=three\n").expect("write f2");
    let merged = load_env_files(&[
        f1.to_string_lossy().into_owned(),
        f2.to_string_lossy().into_owned(),
    ])
    .expect("load env");
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(merged.get("FOO").map(String::as_str), Some("one"));
    assert_eq!(merged.get("BAR").map(String::as_str), Some("override"));
    assert_eq!(merged.get("BAZ").map(String::as_str), Some("three"));
}

#[test]
fn arcus_direct_lookup_requires_matching_terminal_evidence() {
    use super::live::terminal_arcus_order_fill;
    use crate::exchanges::arcus::{Order, Side};

    let req = VenueOrderReq {
        client_order_id: "synthetic-intent".to_owned(),
        is_buy: true,
        qty: Decimal::ONE,
        limit_price: Decimal::from(100),
        tif: OrderTimeInForce::Ioc,
        reduce_only: false,
    };
    let snapshot = |status, remaining| Order {
        order_id: "synthetic-order".to_owned(),
        client_id: Some(req.client_order_id.clone()),
        market_id: 7,
        side: Side::Buy,
        status: String::from(status),
        price: req.limit_price,
        cancel_reason: None,
        original_size: req.qty,
        remaining_size: remaining,
        created_at: Some(1_750_000_000_000),
        updated_at: 1_750_000_000_100,
    };
    let classify = |order: &Order| {
        terminal_arcus_order_fill(order, &req, "synthetic-order", 7, req.qty, req.limit_price)
    };
    let half = Decimal::new(5, 1);
    assert_eq!(classify(&snapshot("OPEN", Decimal::ONE)), None);
    assert_eq!(classify(&snapshot("PENDING", half)), None);
    assert_eq!(classify(&snapshot("UNKNOWN", Decimal::ZERO)), None);
    assert_eq!(classify(&snapshot("FILLED", half)), None);
    assert_eq!(classify(&snapshot("REJECTED", half)), None);
    assert_eq!(
        classify(&snapshot("FILLED", Decimal::ZERO)),
        Some((VenueOrderStatus::Filled, Decimal::ONE))
    );
    assert_eq!(
        classify(&snapshot("CANCELED", half)),
        Some((VenueOrderStatus::PartialFill, half))
    );
    assert_eq!(
        classify(&snapshot("TPSL_CANCELED", Decimal::ONE)),
        Some((VenueOrderStatus::Rejected, Decimal::ZERO))
    );
    assert_eq!(
        classify(&snapshot("MARGIN_CANCELED", half)),
        Some((VenueOrderStatus::PartialFill, half))
    );
    assert_eq!(
        classify(&snapshot("REJECTED", Decimal::ONE)),
        Some((VenueOrderStatus::Rejected, Decimal::ZERO))
    );
    // REST history, direct lookup and passive WS must agree on the first half of a modify.
    for reason in ["MODIFY_CANCELED", "future_reason", ""] {
        let mut row = serde_json::to_value(snapshot("CANCELED", half)).unwrap();
        row["cancelReason"] = reason.into();
        let order: Order = serde_json::from_value(row).unwrap();
        assert_eq!(classify(&order), None);
        assert!(
            super::live::classify_arcus_order_lookup(
                &order,
                &req.client_order_id,
                Some("synthetic-order"),
                7
            )
            .is_err()
        );
    }
    let mut halted = snapshot("CANCELED", half);
    halted.cancel_reason = Some("MARKET_HALTED".into());
    assert_eq!(
        classify(&halted),
        Some((VenueOrderStatus::PartialFill, half))
    );
    halted.status = "FILLED".into();
    halted.remaining_size = Decimal::ZERO;
    assert_eq!(classify(&halted), None);
    assert_eq!(classify(&snapshot("UNTRIGGERED", Decimal::ONE)), None);
    let mut wrong_client = snapshot("FILLED", Decimal::ZERO);
    wrong_client.client_id = Some("other-intent".to_owned());
    assert_eq!(classify(&wrong_client), None);
    let mut wrong_oid = snapshot("FILLED", Decimal::ZERO);
    wrong_oid.order_id = "other-order".to_owned();
    assert_eq!(classify(&wrong_oid), None);
    let mut wrong_mkt = snapshot("FILLED", Decimal::ZERO);
    wrong_mkt.market_id = 8;
    assert_eq!(classify(&wrong_mkt), None);
    let mut wrong_side = snapshot("FILLED", Decimal::ZERO);
    wrong_side.side = Side::Sell;
    assert_eq!(classify(&wrong_side), None);
    let mut wrong_qty = snapshot("FILLED", Decimal::ZERO);
    wrong_qty.original_size = Decimal::from(2);
    assert_eq!(classify(&wrong_qty), None);
    let mut wrong_px = snapshot("FILLED", Decimal::ZERO);
    wrong_px.price = Decimal::from(101);
    assert_eq!(classify(&wrong_px), None);
}

#[test]
fn hl_and_bulk_classify_resting_and_contradictory_fills_as_uncertain() {
    #[cfg(feature = "venue-bulk")]
    use super::live::classify_bulk_order_receipt;
    use super::live::{classify_hl_exec_status, parse_hl_market_position};
    #[cfg(feature = "venue-bulk")]
    use crate::exchanges::bulk::{BulkOrderReceipt, BulkOrderStatus};
    use crate::exchanges::hyperliquid::{AssetPosition, ExecutionStatus as HlExecStatus, Position};

    let expected = Decimal::new(2, 0);
    let half = Decimal::new(1, 0);
    assert_eq!(
        classify_hl_exec_status("c1", expected, Some(HlExecStatus::Resting { order_id: 9 })).status,
        VenueOrderStatus::UncertainTimeout
    );
    assert_eq!(
        classify_hl_exec_status(
            "c1",
            expected,
            Some(HlExecStatus::Filled {
                order_id: 9,
                total_size: Decimal::ZERO,
                average_price: Decimal::new(100, 0),
            })
        )
        .status,
        VenueOrderStatus::UncertainTimeout
    );
    assert_eq!(
        classify_hl_exec_status(
            "c1",
            expected,
            Some(HlExecStatus::Filled {
                order_id: 9,
                total_size: Decimal::new(3, 0),
                average_price: Decimal::new(100, 0),
            })
        )
        .status,
        VenueOrderStatus::UncertainTimeout
    );
    let hl_partial = classify_hl_exec_status(
        "c1",
        expected,
        Some(HlExecStatus::Filled {
            order_id: 9,
            total_size: half,
            average_price: Decimal::new(100, 0),
        }),
    );
    assert_eq!(hl_partial.status, VenueOrderStatus::PartialFill);
    assert_eq!(hl_partial.filled_qty, half);

    #[cfg(feature = "venue-bulk")]
    {
        assert_eq!(
            classify_bulk_order_receipt(
                "c2",
                expected,
                BulkOrderReceipt {
                    order_id: Some("b1".into()),
                    status: BulkOrderStatus::Resting,
                    filled_qty: Decimal::ZERO,
                    avg_price: None,
                    reason: None,
                }
            )
            .status,
            VenueOrderStatus::UncertainTimeout
        );
        assert_eq!(
            classify_bulk_order_receipt(
                "c2",
                expected,
                BulkOrderReceipt {
                    order_id: Some("b2".into()),
                    status: BulkOrderStatus::Filled,
                    filled_qty: Decimal::ZERO,
                    avg_price: None,
                    reason: None,
                }
            )
            .status,
            VenueOrderStatus::UncertainTimeout
        );
        let bulk_partial = classify_bulk_order_receipt(
            "c2",
            expected,
            BulkOrderReceipt {
                order_id: Some("b3".into()),
                status: BulkOrderStatus::Filled,
                filled_qty: half,
                avg_price: Some(Decimal::new(101, 0)),
                reason: None,
            },
        );
        assert_eq!(bulk_partial.status, VenueOrderStatus::PartialFill);
        assert_eq!(bulk_partial.filled_qty, half);
    }

    let mk_pos = |coin: &str, szi: &str| AssetPosition {
        position: Position {
            coin: coin.into(),
            szi: szi.into(),
            entry_px: None,
            unrealized_pnl: "0".into(),
            liquidation_px: None,
        },
    };
    assert_eq!(
        parse_hl_market_position(&[mk_pos("xyz:NVDA", "0.25")], "xyz:MU").expect("missing flat"),
        Decimal::ZERO
    );
    assert_eq!(
        parse_hl_market_position(&[mk_pos("xyz:MU", "-1.5")], "xyz:MU").expect("valid short"),
        Decimal::new(-15, 1)
    );
    assert!(parse_hl_market_position(&[mk_pos("xyz:MU", "not_a_num")], "xyz:MU").is_err());
    assert!(
        parse_hl_market_position(&[mk_pos("xyz:MU", "1"), mk_pos("xyz:MU", "2")], "xyz:MU")
            .is_err()
    );
}

#[test]
fn hl_post_only_allows_resting_and_order_lookup_classifies_terminal_states() {
    use super::live::{classify_hl_exec_status_for_tif, classify_hl_order_lookup};
    use crate::exchanges::hyperliquid::{
        ExecutionStatus as HlExecStatus, LocatedOrder, OpenOrder, OrderLookup,
    };

    let qty = Decimal::new(2, 1);
    assert_eq!(
        classify_hl_exec_status_for_tif(
            "po-1",
            qty,
            Some(HlExecStatus::Resting { order_id: 77 }),
            OrderTimeInForce::PostOnly,
        )
        .status,
        VenueOrderStatus::Resting
    );
    assert_eq!(
        classify_hl_exec_status_for_tif(
            "ioc-1",
            qty,
            Some(HlExecStatus::Resting { order_id: 77 }),
            OrderTimeInForce::Ioc,
        )
        .status,
        VenueOrderStatus::UncertainTimeout
    );

    let mk_loc = |coin: &str, status: &str, sz: &str, orig: &str| {
        OrderLookup::Found(LocatedOrder {
            order: OpenOrder {
                coin: coin.into(),
                side: "B".into(),
                limit_px: "100.01".into(),
                sz: sz.into(),
                oid: 77,
                timestamp: 1_700_000_000_000,
                cloid: None,
                original_size: Some(orig.into()),
            },
            status: status.into(),
            status_timestamp: 1_700_000_000_100,
        })
    };
    assert!(
        classify_hl_order_lookup(
            "po-1",
            "xyz:MU",
            Some(77),
            mk_loc("xyz:MU", "open", "0.2", "0.2")
        )
        .unwrap()
        .is_none()
    );
    let filled = classify_hl_order_lookup(
        "po-1",
        "xyz:MU",
        Some(77),
        mk_loc("xyz:MU", "filled", "0", "0.2"),
    )
    .unwrap()
    .unwrap();
    assert_eq!(filled.status, VenueOrderStatus::Filled);
    assert_eq!(filled.filled_qty, qty);

    let partial = classify_hl_order_lookup(
        "po-1",
        "xyz:MU",
        Some(77),
        mk_loc("xyz:MU", "canceled", "0.1", "0.2"),
    )
    .unwrap()
    .unwrap();
    assert_eq!(partial.status, VenueOrderStatus::PartialFill);
    assert_eq!(partial.filled_qty, Decimal::new(1, 1));

    let zero = classify_hl_order_lookup(
        "po-1",
        "xyz:MU",
        Some(77),
        mk_loc("xyz:MU", "canceled", "0.2", "0.2"),
    )
    .unwrap()
    .unwrap();
    assert_eq!(zero.status, VenueOrderStatus::Rejected);
    assert!(zero.filled_qty.is_zero());

    let bad_alo = classify_hl_order_lookup(
        "po-1",
        "xyz:MU",
        Some(77),
        mk_loc("xyz:MU", "badAloPxRejected", "0.2", "0.2"),
    )
    .unwrap()
    .unwrap();
    assert_eq!(bad_alo.status, VenueOrderStatus::Rejected);
    assert!(bad_alo.filled_qty.is_zero());
    assert!(bad_alo.avg_fill_price.is_none());

    // Contradictory zero-fill reject reporting non-zero fill must fail closed.
    assert!(
        classify_hl_order_lookup(
            "po-1",
            "xyz:MU",
            Some(77),
            mk_loc("xyz:MU", "badAloPxRejected", "0.1", "0.2"),
        )
        .is_err()
    );

    // Unknown Hyperliquid order status must fail closed rather than silently stay open.
    assert!(
        classify_hl_order_lookup(
            "po-1",
            "xyz:MU",
            Some(77),
            mk_loc("xyz:MU", "unknownFutureStatus", "0.2", "0.2"),
        )
        .is_err()
    );

    assert!(
        classify_hl_order_lookup(
            "po-1",
            "xyz:MU",
            Some(77),
            mk_loc("io:MU", "filled", "0", "0.2")
        )
        .is_err()
    );
}

#[test]
fn hl_terminal_lookup_does_not_reassign_same_market_orders_or_guess_size() {
    use super::live::{classify_hl_order_lookup, derive_hl_cloid};
    use crate::exchanges::hyperliquid::{LocatedOrder, OpenOrder, OrderLookup};

    let client = "synthetic-passive-1";
    let cloid = derive_hl_cloid(client);
    let receipt = LocatedOrder {
        order: OpenOrder {
            coin: "xyz:TEST".into(),
            side: "B".into(),
            limit_px: "100".into(),
            sz: "0.1".into(),
            oid: 77,
            timestamp: 1_700_000_000_000,
            cloid: Some(cloid),
            original_size: Some("0.2".into()),
        },
        status: "canceled".into(),
        status_timestamp: 1_700_000_000_100,
    };
    let finish = |ack_oid, loc| {
        classify_hl_order_lookup(client, "xyz:TEST", ack_oid, OrderLookup::Found(loc))
    };

    let mut other_client = receipt.clone();
    other_client.order.cloid = Some(derive_hl_cloid("synthetic-passive-2"));
    let mut other_oid = receipt.clone();
    other_oid.order.oid = 78;
    let mut no_cloid = receipt.clone();
    no_cloid.order.cloid = None;
    let mut negative_remaining = receipt.clone();
    negative_remaining.order.sz = "-0.1".into();
    let mut excess_remaining = receipt.clone();
    excess_remaining.order.sz = "0.3".into();
    let mut missing_original = receipt.clone();
    missing_original.order.original_size = None;
    let mut zero_original = receipt.clone();
    zero_original.order.original_size = Some("0".into());
    zero_original.order.sz = "0".into();

    let verified = finish(None, receipt).unwrap().unwrap();
    assert_eq!(verified.filled_qty, Decimal::new(1, 1));
    for loc in [
        other_client,
        other_oid,
        negative_remaining,
        excess_remaining,
        missing_original,
        zero_original,
    ] {
        assert!(finish(Some(77), loc).is_err());
    }
    assert!(finish(None, no_cloid.clone()).is_err());
    let verified_by_ack = finish(Some(77), no_cloid).unwrap().unwrap();
    assert_eq!(verified_by_ack.filled_qty, Decimal::new(1, 1));
}

#[test]
fn arcus_order_lookup_and_spec_sizing_hydration_are_strict() {
    use super::live::{classify_arcus_order_lookup, hydrate_spec_sizing, is_arcus_order_open};
    use crate::exchanges::arcus::{Order as ArcusOrder, Side as ArcusSide};

    let mut sp = spec(VenueKind::TradeXyz, "xyz:RKLB", 0.30, 0.90, 0);
    sp.step_size = Decimal::new(1, 3);
    sp.min_order_size = Decimal::new(1, 3);
    hydrate_spec_sizing(&mut sp, Decimal::new(1, 2), None);
    assert_eq!(sp.step_size, Decimal::new(1, 2));
    assert_eq!(sp.min_order_size, Decimal::new(1, 2));
    // Never loosens a stricter operator minimum.
    hydrate_spec_sizing(&mut sp, Decimal::new(1, 4), Some(Decimal::new(5, 3)));
    assert_eq!(sp.step_size, Decimal::new(1, 2));
    assert_eq!(sp.min_order_size, Decimal::new(1, 2));

    let mk_ord = |status: &str, rem: Decimal| ArcusOrder {
        order_id: "arc-900".into(),
        client_id: Some("pb-1".into()),
        market_id: 46,
        side: ArcusSide::Buy,
        price: Decimal::new(10005, 2),
        cancel_reason: None,
        original_size: Decimal::new(2, 1),
        remaining_size: rem,
        status: status.into(),
        created_at: Some(1_700_000_000_000),
        updated_at: 1_700_000_000_000,
    };
    let req = VenueOrderReq {
        client_order_id: "pb-1".into(),
        is_buy: true,
        qty: Decimal::new(2, 1),
        limit_price: Decimal::new(10005, 2),
        tif: OrderTimeInForce::PostOnly,
        reduce_only: true,
    };
    let open = mk_ord("OPEN", Decimal::new(2, 1));
    assert!(is_arcus_order_open(
        &open,
        &req,
        "arc-900",
        46,
        req.qty,
        req.limit_price
    ));
    assert!(
        classify_arcus_order_lookup(&open, "pb-1", Some("arc-900"), 46)
            .unwrap()
            .is_none()
    );
    let filled = classify_arcus_order_lookup(
        &mk_ord("FILLED", Decimal::ZERO),
        "pb-1",
        Some("arc-900"),
        46,
    )
    .unwrap()
    .unwrap();
    assert_eq!(filled.status, VenueOrderStatus::Filled);
    assert_eq!(filled.filled_qty, Decimal::new(2, 1));

    let partial = classify_arcus_order_lookup(
        &mk_ord("CANCELED", Decimal::new(1, 1)),
        "pb-1",
        Some("arc-900"),
        46,
    )
    .unwrap()
    .unwrap();
    assert_eq!(partial.status, VenueOrderStatus::PartialFill);
    assert_eq!(partial.filled_qty, Decimal::new(1, 1));

    let rejected = classify_arcus_order_lookup(
        &mk_ord("REJECTED", Decimal::new(2, 1)),
        "pb-1",
        Some("arc-900"),
        46,
    )
    .unwrap()
    .unwrap();
    assert_eq!(rejected.status, VenueOrderStatus::Rejected);
    assert!(rejected.filled_qty.is_zero());

    // Fail-closed checks: wrong market, wrong oid, contradictory REJECTED with fill, unknown status.
    assert!(
        classify_arcus_order_lookup(
            &mk_ord("FILLED", Decimal::ZERO),
            "pb-1",
            Some("arc-900"),
            86
        )
        .is_err()
    );
    assert!(
        classify_arcus_order_lookup(
            &mk_ord("FILLED", Decimal::ZERO),
            "pb-1",
            Some("arc-999"),
            46
        )
        .is_err()
    );
    assert!(
        classify_arcus_order_lookup(
            &mk_ord("REJECTED", Decimal::new(1, 1)),
            "pb-1",
            Some("arc-900"),
            46
        )
        .is_err()
    );
    assert!(
        classify_arcus_order_lookup(
            &mk_ord("WEIRD_STATE", Decimal::ZERO),
            "pb-1",
            Some("arc-900"),
            46
        )
        .is_err()
    );
}
