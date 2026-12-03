use super::super::live::init_live_runtime;
use super::super::live_ops::CanaryLoopOptions;
use super::super::live_tick::{TickContext, dispatch_step_actions};
use super::fake_api::HttpFakeVenueApi;
use super::fake_server::{FakeVenueState, spawn_fake_venue};
use super::{base_live_test_cfg, test_dir, write_test_shm_file};
use crate::execution::{ExecutionJournal, ExecutionJournalRecord};
use crate::strategy::arcus_rh_turnover::{BookStepActions, OrderSide, QuoteActionKind};
use aleph_domain::{Clock, SystemClock};
use std::fs;

#[tokio::test]
async fn fake_venue_wire_requests_match_journal_intents_and_timeout_blocks_restart() {
    let clock = SystemClock;
    let dir = test_dir("wire_journal_parity");
    let shm_path = dir.join("bbo.shm");
    let now_ns = clock.now_unix_ns();
    write_test_shm_file(
        &shm_path,
        1005,
        7,
        8,
        Some((99.98, 100.02, 5.0, 5.0, now_ns)),
        Some((99.99, 100.01, 5.0, 5.0, now_ns)),
    );

    // Case 1: Arcus ALO `1.0 @ 100.10` with `lot_size = 0.1, tick_size = 0.01` must NOT truncate `1.0 / 0.1 -> 9 lots`.
    let mut cfg_arc = base_live_test_cfg(&dir, &shm_path);
    cfg_arc.lot_size = 0.1;
    cfg_arc.min_order_size = 0.1;
    cfg_arc.tick_size = 0.01;
    cfg_arc.clip_usd = 120.0;
    cfg_arc.max_inventory_usd = 300.0;
    cfg_arc.allocated_capital_usd = 1_000.0;
    cfg_arc.max_orphan_notional_usd = 300.0;

    let srv = spawn_fake_venue(FakeVenueState {
        arcus_equity: 500.0,
        rh_equity: 500.0,
        rh_tx_time: 100,
        rh_fill_qty_on_send: 1.0,
        advance_rh_tx_on_send: true,
        ..Default::default()
    })
    .await;
    let api = HttpFakeVenueApi::new(srv.base_url.clone());

    let mut journal = ExecutionJournal::open_and_check_restart(&cfg_arc.journal_path).unwrap();
    let mut rt = init_live_runtime(&cfg_arc, &mut journal, &api, &clock)
        .await
        .unwrap();
    let opts = CanaryLoopOptions {
        hedge_verify_initial_delay_ms: Some(0),
        hedge_verify_max_attempts: 2,
        hedge_verify_retry_ms: 1,
        ..Default::default()
    };
    let mut tctx = TickContext {
        cfg: &cfg_arc,
        api: &api,
        journal: &mut journal,
        opts: &opts,
        clock: &clock,
        session_epoch: 1,
        rh_journal_market_id: 15,
        max_skew_us: 2_000_000,
        started_mono_ns: clock.now_monotonic_ns().0,
    };
    let step_arc = BookStepActions {
        quote_actions: [
            Some(QuoteActionKind::PlacePostOnly {
                side: OrderSide::Buy,
                price: 100.10,
                qty: 1.0,
                order_seq: 1,
            }),
            None,
        ],
        quote_action_len: 1,
        ..Default::default()
    };
    dispatch_step_actions(&mut rt, &mut tctx, step_arc, clock.now_unix_ms(), false)
        .await
        .unwrap();

    // Case 2: Lighter-RH IOC hedge `1.00 @ 100.10` with `lot_size = 0.01, tick_size = 0.01` must NOT re-quantize to `0.99 @ 100.11`.
    let mut cfg_rh = cfg_arc.clone();
    cfg_rh.lot_size = 0.01;
    cfg_rh.min_order_size = 0.01;
    cfg_rh.hedge_slippage_bps = 10.0;
    cfg_rh.hedge_delay_ms = 10;
    let mut rt_rh_eng =
        crate::strategy::arcus_rh_turnover::ArcusRhTurnoverEngine::new(cfg_rh.clone()).unwrap();
    rt_rh_eng
        .on_passive_fill(1_000, OrderSide::Sell, None, 1.00, 100.00)
        .unwrap();
    let mut step_rh = rt_rh_eng
        .on_book(
            1_050,
            crate::strategy::arcus_rh_turnover::VenueBook {
                bid_px: 99.98,
                ask_px: 100.02,
                bid_sz: 5.0,
                ask_sz: 5.0,
                source_ms: 1_050,
                receipt_ms: 1_050,
            },
            crate::strategy::arcus_rh_turnover::VenueBook {
                bid_px: 99.99,
                ask_px: 100.00,
                bid_sz: 5.0,
                ask_sz: 5.0,
                source_ms: 1_050,
                receipt_ms: 1_050,
            },
        )
        .unwrap();
    step_rh.quote_actions = [None, None];
    step_rh.quote_action_len = 0;
    assert!(step_rh.hedge_dispatch.is_some());
    rt.engine = rt_rh_eng;
    tctx.cfg = &cfg_rh;
    dispatch_step_actions(&mut rt, &mut tctx, step_rh, clock.now_unix_ms(), false)
        .await
        .unwrap();

    // Reducing maker quote against existing negative inventory must wire `reduceOnly: true`.
    let step_arc_reduce = BookStepActions {
        quote_actions: [
            Some(QuoteActionKind::PlacePostOnly {
                side: OrderSide::Buy,
                price: 99.98,
                qty: 0.50,
                order_seq: 2,
            }),
            None,
        ],
        quote_action_len: 1,
        ..Default::default()
    };
    dispatch_step_actions(
        &mut rt,
        &mut tctx,
        step_arc_reduce,
        clock.now_unix_ms(),
        false,
    )
    .await
    .unwrap();
    drop(rt);

    let st = srv.state.lock().await;
    assert_eq!(st.seen_arcus_places.len(), 2);
    assert_eq!(st.seen_rh_send_txs.len(), 1);
    let wire_arc = st.seen_arcus_places[0].clone();
    let wire_arc_reduce = st.seen_arcus_places[1].clone();
    let wire_rh = st.seen_rh_send_txs[0].clone();
    drop(st);

    let records: Vec<ExecutionJournalRecord> = fs::read_to_string(&cfg_arc.journal_path)
        .unwrap()
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    let arc_rec = records
        .iter()
        .find_map(|r| match r {
            ExecutionJournalRecord::IntentPendingCreate {
                client_id,
                venue,
                side,
                qty,
                price,
                ..
            } if client_id == wire_arc["clientId"].as_str().unwrap_or("") => {
                Some((client_id, venue, side, qty, price))
            }
            _ => None,
        })
        .expect("missing Arcus IntentPendingCreate in journal");
    assert_eq!(arc_rec.1, "arcus");
    assert_eq!(
        arc_rec.2.to_ascii_uppercase(),
        wire_arc["side"].as_str().unwrap()
    );
    assert_eq!(
        arc_rec.3.parse::<f64>().unwrap(),
        wire_arc["quantity"]
            .as_str()
            .unwrap()
            .parse::<f64>()
            .unwrap()
    );
    assert!((arc_rec.3.parse::<f64>().unwrap() - 1.0).abs() < 1e-12);
    assert!((wire_arc["price"].as_str().unwrap().parse::<f64>().unwrap() - 100.10).abs() < 1e-12);
    assert!((arc_rec.4.parse::<f64>().unwrap() - 100.10).abs() < 1e-12);
    assert_eq!(wire_arc["reduceOnly"].as_bool(), Some(false));
    assert_eq!(wire_arc_reduce["reduceOnly"].as_bool(), Some(true));

    let rh_rec = records
        .iter()
        .find_map(|r| match r {
            ExecutionJournalRecord::IntentPendingCreate {
                client_id,
                venue,
                side,
                qty,
                price,
                ..
            } if venue == "lighter_rh" && client_id.starts_with("rh-0001-") => {
                Some((client_id, venue, side, qty, price))
            }
            _ => None,
        })
        .expect("missing Lighter-RH IntentPendingCreate in journal");
    assert_eq!(rh_rec.2, wire_rh["side"].as_str().unwrap());
    assert!((wire_rh["qty"].as_f64().unwrap() - 1.0).abs() < 1e-12);
    assert!((rh_rec.3.parse::<f64>().unwrap() - 1.0).abs() < 1e-12);
    assert!((wire_rh["price"].as_f64().unwrap() - 100.10).abs() < 1e-12);
    assert!((rh_rec.4.parse::<f64>().unwrap() - 100.10).abs() < 1e-12);

    // Case 3: Timeout during unconfirmed RH hedge leaves unresolved intent -> restart MUST fail closed.
    let dir_to = test_dir("rh_timeout_restart");
    let shm_to = dir_to.join("bbo.shm");
    write_test_shm_file(
        &shm_to,
        1005,
        7,
        8,
        Some((99.98, 100.02, 5.0, 5.0, now_ns)),
        Some((99.99, 100.01, 5.0, 5.0, now_ns)),
    );
    let mut cfg_to = base_live_test_cfg(&dir_to, &shm_to);
    cfg_to.lot_size = 0.01;
    cfg_to.min_order_size = 0.01;
    cfg_to.tick_size = 0.01;
    cfg_to.hedge_delay_ms = 10;
    cfg_to.clip_usd = 120.0;
    cfg_to.max_inventory_usd = 300.0;
    cfg_to.allocated_capital_usd = 1_000.0;
    cfg_to.max_orphan_notional_usd = 300.0;
    let srv_to = spawn_fake_venue(FakeVenueState {
        arcus_equity: 500.0,
        rh_equity: 500.0,
        rh_tx_time: 100,
        ..Default::default()
    })
    .await;
    let api_to = HttpFakeVenueApi::new(srv_to.base_url.clone());
    let mut j_to = ExecutionJournal::open_and_check_restart(&cfg_to.journal_path).unwrap();
    let mut rt_to = init_live_runtime(&cfg_to, &mut j_to, &api_to, &clock)
        .await
        .unwrap();
    srv_to.state.lock().await.rh_active_orders = 1;
    let t_to = clock.now_unix_ms() + 100;
    rt_to
        .engine
        .on_passive_fill(t_to, OrderSide::Buy, None, 1.00, 100.00)
        .unwrap();
    let step_timeout = rt_to
        .engine
        .on_book(
            t_to + 50,
            crate::strategy::arcus_rh_turnover::VenueBook {
                bid_px: 99.98,
                ask_px: 100.02,
                bid_sz: 5.0,
                ask_sz: 5.0,
                source_ms: t_to + 50,
                receipt_ms: t_to + 50,
            },
            crate::strategy::arcus_rh_turnover::VenueBook {
                bid_px: 100.00,
                ask_px: 100.02,
                bid_sz: 5.0,
                ask_sz: 5.0,
                source_ms: t_to + 50,
                receipt_ms: t_to + 50,
            },
        )
        .unwrap();
    assert!(step_timeout.hedge_dispatch.is_some());
    let mut tctx_to = TickContext {
        cfg: &cfg_to,
        api: &api_to,
        journal: &mut j_to,
        opts: &opts,
        clock: &clock,
        session_epoch: 2,
        rh_journal_market_id: 15,
        max_skew_us: 2_000_000,
        started_mono_ns: clock.now_monotonic_ns().0,
    };
    assert!(
        dispatch_step_actions(
            &mut rt_to,
            &mut tctx_to,
            step_timeout,
            clock.now_unix_ms(),
            false
        )
        .await
        .is_err()
    );
    drop(rt_to);
    assert!(ExecutionJournal::check_clean_restart(&cfg_to.journal_path).is_err());

    let _ = fs::remove_dir_all(&dir);
    let _ = fs::remove_dir_all(&dir_to);
}
