use super::tests::{base_cfg, book, healthy_guard, step_b};
use super::*;

#[test]
fn configured_route_owns_primary_and_hedge_orders_and_terminal_fills() {
    for (dex, coin, venue) in [
        ("io", "io:TEST", VenueId::ENTROPY),
        ("xyz", "xyz:TEST", VenueId::TRADE_XYZ),
        ("arcus", "TEST", VenueId::ARCUS),
    ] {
        for first in [SequentialLeg::Entropy, SequentialLeg::Lighter] {
            let mut cfg = base_cfg();
            cfg.hl_dex = dex.into();
            cfg.hl_coin = coin.into();
            cfg.shm_book_feed.entropy_exchange_id = venue.0;
            cfg.first_leg = first;
            cfg.entry_bp = 5.0;
            let mut engine =
                SequentialBasisEngine::new(cfg, SequentialLegConstraints::default(), 23, 1)
                    .unwrap();
            let name = match dex {
                "io" => "entropy",
                "xyz" => "trade_xyz",
                _ => "arcus",
            };
            assert_eq!(engine.venue_name_for(SequentialLeg::Entropy), name);
            assert_eq!(engine.venue_name_for(SequentialLeg::Lighter), "lighter");
            let ExecutionJournalRecord::SessionStart { venue: pair, .. } =
                engine.session_start_journal_record(1, 123)
            else {
                unreachable!()
            };
            assert_eq!(pair, format!("{name}_x_lighter"));
            let primary = book(1010, 1010, "99.99", "5", "100.00", "5");
            let hedge = book(1010, 1010, "100.15", "5", "100.16", "5");
            let guard = healthy_guard();
            let SequentialAction::DispatchLeg1 {
                client_id: cid1,
                qty,
                leg,
                ..
            } = step_b(&mut engine, 1010, 2_000_000, &primary, &hedge, &guard)
            else {
                panic!("{dex}: expected first leg")
            };
            assert_eq!(leg, first);
            let expected = |leg| {
                if leg == SequentialLeg::Entropy {
                    venue
                } else {
                    VenueId::LIGHTER_CORE
                }
            };
            assert_eq!(
                engine.oms().get_by_client_id(&cid1).unwrap().venue_id,
                expected(first),
                "{dex}"
            );
            let terminal = |client_id, oid, price| SequentialLegTerminalInput {
                now_ms: 1020,
                mono_ns: 3_000_000,
                client_id,
                venue_order_id: Some(oid),
                filled_qty: qty,
                avg_fill_px: price,
                fee_usd: 0.0,
                status_label: "filled",
                entropy_book: &primary,
                lighter_book: &hedge,
                daily_loss: &guard,
            };
            let first_px = if first == SequentialLeg::Entropy {
                primary.ask_px
            } else {
                hedge.bid_px
            };
            let second_px = if first == SequentialLeg::Entropy {
                hedge.bid_px
            } else {
                primary.ask_px
            };
            // Venue-scoped exchange IDs may be equal on opposite sides.
            let SequentialAction::DispatchLeg2 {
                client_id: cid2,
                leg,
                ..
            } = engine
                .on_leg1_terminal(terminal(&cid1, "42", first_px))
                .unwrap()
            else {
                panic!("{dex}: expected hedge")
            };
            assert_eq!(leg, first.other());
            assert_eq!(
                engine.oms().get_by_client_id(&cid2).unwrap().venue_id,
                expected(leg)
            );
            engine
                .on_leg2_terminal(SequentialLegTerminalInput {
                    now_ms: 1025,
                    mono_ns: 4_000_000,
                    client_id: &cid2,
                    venue_order_id: Some("42"),
                    filled_qty: qty,
                    avg_fill_px: second_px,
                    fee_usd: 0.0,
                    status_label: "filled",
                    entropy_book: &primary,
                    lighter_book: &hedge,
                    daily_loss: &guard,
                })
                .unwrap();
            for (leg, cid) in [(first, cid1), (first.other(), cid2)] {
                let order = engine.oms().get_by_order_id(expected(leg), "42").unwrap();
                assert_eq!(order.client_id, cid);
                assert_eq!(order.filled_qty, qty);
            }
            if venue != VenueId::ENTROPY {
                assert!(
                    engine
                        .oms()
                        .get_by_order_id(VenueId::ENTROPY, "42")
                        .is_none()
                );
            }
        }
    }
}

#[test]
fn both_shadow_entry_points_label_orders_with_the_route_loaded_from_toml() {
    use crate::runtime::runners::{arcus_lighter, entropy_lighter};
    for (dex, coin, venue) in [
        ("io", "io:TEST", VenueId::ENTROPY),
        ("xyz", "xyz:TEST", VenueId::TRADE_XYZ),
        ("arcus", "TEST", VenueId::ARCUS),
    ] {
        let cfg = EntropyLighterConfig {
            hl_dex: dex.into(),
            hl_coin: coin.into(),
            entry_bp: 5.0,
            ..base_cfg()
        };
        let path = std::env::temp_dir().join(format!("aleph-route-{}.toml", uuid::Uuid::new_v4()));
        std::fs::write(&path, toml::to_string(&cfg).unwrap()).unwrap();
        let hl = entropy_lighter::load_config(&path);
        let arc = arcus_lighter::load_config(&path);
        std::fs::remove_file(&path).unwrap();
        let primary = book(1010, 1010, "99.99", "5", "100.00", "5");
        let hedge = book(1010, 1010, "100.15", "5", "100.16", "5");
        let constraints = SequentialLegConstraints::default();
        let engine = if venue == VenueId::ARCUS {
            assert!(hl.is_err());
            let mut r =
                arcus_lighter::ArcusShadowRunner::new(arc.unwrap(), constraints, 23, None).unwrap();
            r.step_books(&primary, &hedge, 1010, 2_000_000).unwrap();
            r.engine
        } else {
            assert!(arc.is_err());
            let mut r =
                entropy_lighter::ShadowRunner::new(hl.unwrap(), constraints, 23, None).unwrap();
            r.step_books(1010, 2_000_000, &primary, &hedge, None)
                .unwrap();
            r.engine
        };
        let first = engine.oms().get_by_order_id(venue, "sim-l1").unwrap();
        let second = engine
            .oms()
            .get_by_order_id(VenueId::LIGHTER_CORE, "sim-l2")
            .unwrap();
        assert!(first.filled_qty > Decimal::ZERO);
        assert_eq!(first.filled_qty, second.filled_qty);
        assert!(
            engine
                .oms()
                .get_by_order_id(VenueId::LIGHTER_CORE, "sim-l1")
                .is_none()
        );
    }
}

#[test]
fn repo_example_tomls_resolve_exact_route_venues_and_reduce_only_exits() {
    use crate::runtime::runners::{arcus_lighter, entropy_lighter};
    use std::path::Path;

    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    for (file, is_arcus, expected_venue, expected_pair) in [
        (
            "config.arcus_lighter_basis.example.toml",
            true,
            VenueId::ARCUS,
            "arcus_x_lighter",
        ),
        (
            "config.entropy_lighter_basis.example.toml",
            false,
            VenueId::ENTROPY,
            "entropy_x_lighter",
        ),
        (
            "config.trade_xyz_lighter_basis.example.toml",
            false,
            VenueId::TRADE_XYZ,
            "trade_xyz_x_lighter",
        ),
    ] {
        let path = root.join(file);
        let cfg = if is_arcus {
            arcus_lighter::load_config(&path).unwrap()
        } else {
            entropy_lighter::load_config(&path).unwrap()
        };
        let engine =
            SequentialBasisEngine::new(cfg, SequentialLegConstraints::default(), 23, 1).unwrap();
        assert_eq!(
            engine.venue_id_for(SequentialLeg::Entropy),
            expected_venue,
            "{file}"
        );
        assert_eq!(
            engine.venue_id_for(SequentialLeg::Lighter),
            VenueId::LIGHTER_CORE,
            "{file}"
        );
        let ExecutionJournalRecord::SessionStart { venue: pair, .. } =
            engine.session_start_journal_record(1, 100)
        else {
            unreachable!()
        };
        assert_eq!(pair, expected_pair, "{file}");

        // Exercise reduce-only exit on a pre-existing paired position for each configured route.
        let mut ro_cfg = base_cfg();
        ro_cfg.hl_dex = engine.config().hl_dex.clone();
        ro_cfg.hl_coin = engine.config().hl_coin.clone();
        ro_cfg.shm_book_feed.entropy_exchange_id = expected_venue.0;
        ro_cfg.entry_bp = 5.0;
        ro_cfg.exit_bp = 1.0;
        let mut ro_engine =
            SequentialBasisEngine::new(ro_cfg, SequentialLegConstraints::default(), 23, 1).unwrap();
        let guard = healthy_guard();
        let open_p = book(1010, 1010, "99.99", "5", "100.00", "5");
        let open_h = book(1010, 1010, "100.15", "5", "100.16", "5");
        let SequentialAction::DispatchLeg1 {
            client_id: oc1,
            qty: oq,
            ..
        } = step_b(&mut ro_engine, 1010, 2_000_000, &open_p, &open_h, &guard)
        else {
            panic!("{file}: expected open leg1");
        };
        let SequentialAction::DispatchLeg2 { client_id: oc2, .. } = ro_engine
            .on_leg1_terminal(SequentialLegTerminalInput {
                now_ms: 1020,
                mono_ns: 3_000_000,
                client_id: &oc1,
                venue_order_id: Some("open-1"),
                filled_qty: oq,
                avg_fill_px: open_p.ask_px,
                fee_usd: 0.0,
                status_label: "filled",
                entropy_book: &open_p,
                lighter_book: &open_h,
                daily_loss: &guard,
            })
            .unwrap()
        else {
            panic!("{file}: expected open leg2");
        };
        ro_engine
            .on_leg2_terminal(SequentialLegTerminalInput {
                now_ms: 1025,
                mono_ns: 4_000_000,
                client_id: &oc2,
                venue_order_id: Some("open-2"),
                filled_qty: oq,
                avg_fill_px: open_h.bid_px,
                fee_usd: 0.0,
                status_label: "filled",
                entropy_book: &open_p,
                lighter_book: &open_h,
                daily_loss: &guard,
            })
            .unwrap();

        // Spread reverses -> reduce-only exit on both legs must preserve exact route venue IDs.
        let exit_p = book(2010, 2010, "100.15", "5", "100.16", "5");
        let exit_h = book(2010, 2010, "99.99", "5", "100.00", "5");
        let SequentialAction::DispatchLeg1 {
            client_id: ec1,
            qty: eq,
            reduce_only: ro1,
            leg: eleg1,
            ..
        } = step_b(&mut ro_engine, 2010, 5_000_000, &exit_p, &exit_h, &guard)
        else {
            panic!("{file}: expected reduce-only exit leg1");
        };
        assert!(ro1, "{file}: exit leg1 must be reduce-only");
        let expected_for = |leg| {
            if leg == SequentialLeg::Entropy {
                expected_venue
            } else {
                VenueId::LIGHTER_CORE
            }
        };
        assert_eq!(
            ro_engine.oms().get_by_client_id(&ec1).unwrap().venue_id,
            expected_for(eleg1),
            "{file}"
        );
        let SequentialAction::DispatchLeg2 {
            client_id: ec2,
            reduce_only: ro2,
            leg: eleg2,
            ..
        } = ro_engine
            .on_leg1_terminal(SequentialLegTerminalInput {
                now_ms: 2020,
                mono_ns: 6_000_000,
                client_id: &ec1,
                venue_order_id: Some("exit-same-id"),
                filled_qty: eq,
                avg_fill_px: exit_p.bid_px,
                fee_usd: 0.0,
                status_label: "filled",
                entropy_book: &exit_p,
                lighter_book: &exit_h,
                daily_loss: &guard,
            })
            .unwrap()
        else {
            panic!("{file}: expected reduce-only exit leg2");
        };
        assert!(ro2, "{file}: exit leg2 must be reduce-only");
        assert_eq!(
            ro_engine.oms().get_by_client_id(&ec2).unwrap().venue_id,
            expected_for(eleg2),
            "{file}"
        );
        ro_engine
            .on_leg2_terminal(SequentialLegTerminalInput {
                now_ms: 2025,
                mono_ns: 7_000_000,
                client_id: &ec2,
                venue_order_id: Some("exit-same-id"),
                filled_qty: eq,
                avg_fill_px: exit_h.ask_px,
                fee_usd: 0.0,
                status_label: "filled",
                entropy_book: &exit_p,
                lighter_book: &exit_h,
                daily_loss: &guard,
            })
            .unwrap();
        assert_eq!(
            ro_engine
                .oms()
                .get_by_order_id(expected_for(eleg1), "exit-same-id")
                .unwrap()
                .client_id,
            ec1
        );
        assert_eq!(
            ro_engine
                .oms()
                .get_by_order_id(expected_for(eleg2), "exit-same-id")
                .unwrap()
                .client_id,
            ec2
        );
        if expected_venue != VenueId::ENTROPY {
            assert!(
                ro_engine
                    .oms()
                    .get_by_order_id(VenueId::ENTROPY, "exit-same-id")
                    .is_none()
            );
        }
    }
}
