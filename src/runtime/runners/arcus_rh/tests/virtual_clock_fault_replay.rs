//! Deterministic seeded compound fault replay (`VirtualClock` + `SplitMix64`) for `arcus_rh`.
//! Replays `LBUG-013` (202 cancel-all read-lag + dirty-journal barrier), `LBUG-014` (`/v1/fills`
//! HTTP 429 halt), and `LBUG-015` (WS `PLACED` delta absorption -> backward-regression `StreamLost`).

use super::super::fills::FillsCursorState;
use super::super::live::run_canary_live_with_api;
use super::super::live_ops::{CanaryLoopOptions, LeaseRecoveryCtx, recover_cancel_lease};
use super::super::venues::{
    ArcusFillSnap, ArcusOrderSnap, ArcusPlaceSnap, CanaryVenueApi, RhAccountSnap,
};
use super::fake_api::HttpFakeVenueApi;
use super::fake_server::{FakeVenueState, spawn_fake_venue};
use super::{base_live_test_cfg, test_dir, write_test_shm_file};
use crate::daily_loss::{DailyLossGuard, utc_day_from_ms};
use crate::exchanges::arcus::{Account as ArcusAccount, CancelLease, HistoryWindow};
use crate::exchanges::lighter::trading::recovery::HistoricalOrder;
use crate::execution::ExecutionJournal;
use crate::order_budget::{IpReadBucketGuard, LighterStandardBudget};
use crate::runtime::app_harness::clock_to_monotonic_instant;
use crate::strategy::arcus_rh_turnover::{
    ARCUS_JOURNAL_VENUE, ArcusMakerOms, ArcusRhTurnoverConfig, ArcusRhTurnoverEngine,
    CancelRpcOutcome, MakerPlaceSubmit, OrderSide, TurnoverIntentOpenInput,
    turnover_intent_open_record,
};
use aleph_domain::{Clock, VirtualClock};
use anyhow::Result;
use async_trait::async_trait;
use futures::{SinkExt, StreamExt};
use rust_decimal::Decimal;
use serde_json::{Value, json};
use std::fs;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Mutex, Notify};
use tokio_tungstenite::{WebSocketStream, accept_async, tungstenite::Message};

const ARCUS_TEST_ADDR: &str = "0x1111111111111111111111111111111111111111";
const SEED_PRIMARY: u64 = 0xA1E9_2026_0014;
const SEED_ALTERNATE: u64 = 0xA1E9_2026_0015;
const BUY_CID_TICK2: &str = "a-0001-000000000003";
const BUY_OID_TICK2: &str = "oid-a-0001-000000000003";

#[derive(Debug, Clone, Copy)]
struct SplitMix64(u64);

impl SplitMix64 {
    const fn new(seed: u64) -> Self {
        Self(seed)
    }

    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = (self.0 ^ (self.0 >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn range(&mut self, lo: u64, hi_inclusive: u64) -> u64 {
        lo + (self.next_u64() % (hi_inclusive - lo + 1))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CompoundFaultSchedule {
    seed: u64,
    base_unix_ms: u64,
    ws_base_seq: u64,
    placed_seq_jump: u64,
    stream_loss_advance_ms: u64,
    fills_429_retry_after_ms: u64,
    cancel_all_advance_ms: u64,
    cancel_read_lag_polls: usize,
    read_lag_step_ms: u64,
    restart_barrier_advance_ms: u64,
    lease_recovery_lag_polls: usize,
    order_lookup_lag_polls: usize,
}

impl CompoundFaultSchedule {
    fn from_seed(seed: u64) -> Self {
        let mut rng = SplitMix64::new(seed);
        Self {
            seed,
            base_unix_ms: 1_704_067_200_000 + rng.range(0, 3_600_000),
            ws_base_seq: rng.range(100, 999),
            placed_seq_jump: rng.range(2, 9),
            stream_loss_advance_ms: rng.range(150, 950),
            fills_429_retry_after_ms: rng.range(1_200, 9_500),
            cancel_all_advance_ms: rng.range(40, 250),
            cancel_read_lag_polls: usize::try_from(rng.range(1, 3)).unwrap(),
            read_lag_step_ms: rng.range(120, 350),
            restart_barrier_advance_ms: 86_400_000 + rng.range(1_000, 60_000),
            lease_recovery_lag_polls: usize::try_from(rng.range(1, 3)).unwrap(),
            order_lookup_lag_polls: usize::try_from(rng.range(1, 2)).unwrap(),
        }
    }

    fn placed_seq(&self) -> u64 {
        self.ws_base_seq + self.placed_seq_jump
    }
    fn post_placed_snapshot_seq(&self) -> u64 {
        self.placed_seq() - 1
    }
    fn regress_snapshot_seq(&self) -> u64 {
        self.placed_seq() - 2
    }
}

fn account_snapshot_text(last_seq: u64) -> String {
    format!(
        r#"{{"type":"channel_data","channel":"account","id":"{ARCUS_TEST_ADDR}","accountIndex":0,"contents":{{"isSnapshot":true,"address":"{ARCUS_TEST_ADDR}","accountIndex":0,"lastSequenceId":{last_seq},"netQuoteBalance":"250.0","freeCollateral":"250.0","accountEquity":"250.0","positions":{{}}}}}}"#
    )
}

fn subscribed_ack_text(ch: &str, seq: u64) -> String {
    match ch {
        "orders" => format!(
            r#"{{"type":"subscribed","channel":"orders","contents":{{"isSnapshot":true,"lastSequenceId":{seq},"openOrders":[],"recentClosedOrders":[]}}}}"#
        ),
        "userFills" => {
            r#"{"type":"subscribed","channel":"userFills","contents":{"isSnapshot":true,"fills":[]}}"#
                .to_owned()
        }
        "positions" => format!(
            r#"{{"type":"subscribed","channel":"positions","contents":{{"isSnapshot":true,"lastSequenceId":{seq},"positions":{{}}}}}}"#
        ),
        _ => format!(
            r#"{{"type":"subscribed","channel":"account","contents":{{"isSnapshot":true,"address":"{ARCUS_TEST_ADDR}","accountIndex":0,"accountEquity":"250.0","freeCollateral":"250.0","netQuoteBalance":"250.0","lastSequenceId":{seq}}}}}"#
        ),
    }
}

fn order_row(
    oid: &str,
    cid: &str,
    side: &str,
    status: &str,
    px: &str,
    qty: &str,
    ts_us: u64,
) -> Value {
    serde_json::from_str(&format!(
        r#"{{"orderId":"{oid}","clientId":"{cid}","marketId":1,"side":"{side}","status":"{status}","price":"{px}","originalSize":"{qty}","remainingSize":"{qty}","updatedAt":{ts_us}}}"#
    ))
    .unwrap()
}

async fn ws_ping_barrier(ws: &mut WebSocketStream<TcpStream>, tag: &'static [u8]) -> bool {
    if ws.send(Message::Ping(tag.to_vec().into())).await.is_err() {
        return false;
    }
    while let Some(Ok(msg)) = ws.next().await {
        if matches!(msg, Message::Pong(p) if p.as_ref() == tag) {
            return true;
        }
    }
    false
}

#[derive(Default)]
struct WsSync {
    tick1_fills_done: Notify,
    snapshots_queued: Notify,
    places_done: Notify,
    post_placed_ticks_remaining: AtomicUsize,
    post_placed_tick_done: Notify,
    fills_calls: AtomicUsize,
    placed_survived: AtomicBool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CompoundReplayOutcome {
    schedule: CompoundFaultSchedule,
    journal_bytes: Vec<u8>,
    event_trace: Vec<String>,
    halt_error: String,
    restart_barrier_blocked: bool,
    final_clock_ms: u64,
    daily_loss_state_json: Value,
    placed_delta_survived_without_stream_loss: bool,
    cancel_all_calls: usize,
    emergency_open_order_reads: usize,
}

struct SeededFaultApi {
    inner: HttpFakeVenueApi<VirtualClock>,
    server_state: Arc<Mutex<FakeVenueState>>,
    clock: VirtualClock,
    schedule: CompoundFaultSchedule,
    trace: Arc<Mutex<Vec<String>>>,
    sync: Arc<WsSync>,
    place_calls: AtomicUsize,
    in_emergency_cancel_phase: AtomicBool,
    emergency_open_order_reads: AtomicUsize,
}

impl SeededFaultApi {
    async fn push_trace(&self, entry: String) {
        self.trace.lock().await.push(entry);
    }
}

#[async_trait]
impl CanaryVenueApi for SeededFaultApi {
    fn arcus_account(&self) -> &ArcusAccount {
        self.inner.arcus_account()
    }
    fn arcus_market_id(&self) -> u16 {
        self.inner.arcus_market_id()
    }
    async fn arcus_open_orders(&self) -> Result<Vec<ArcusOrderSnap>> {
        if !self.in_emergency_cancel_phase.load(Ordering::SeqCst) {
            return self.inner.arcus_open_orders().await;
        }
        self.clock.advance_ms(self.schedule.read_lag_step_ms);
        let res = self.inner.arcus_open_orders().await;
        self.emergency_open_order_reads
            .fetch_add(1, Ordering::SeqCst);
        if let Ok(ref rows) = res {
            let t = self.clock.now_unix_ms();
            self.push_trace(format!(
                "EMERGENCY_OPEN_ORDERS_POLL(remaining={}, t_ms={t})",
                rows.len()
            ))
            .await;
        }
        res
    }
    async fn arcus_order(&self, id: &str) -> Result<Option<ArcusOrderSnap>> {
        self.inner.arcus_order(id).await
    }
    async fn arcus_order_history(&self, from_us: u64) -> Result<Vec<ArcusOrderSnap>> {
        self.inner.arcus_order_history(from_us).await
    }
    async fn arcus_fills(&self, window: &HistoryWindow) -> Result<Vec<ArcusFillSnap>> {
        let call_num = self.sync.fills_calls.fetch_add(1, Ordering::SeqCst) + 1;
        if call_num == 1 {
            let res = self.inner.arcus_fills(window).await;
            let t = self.clock.now_unix_ms();
            self.push_trace(format!("PRE_WS_FILLS_POLL(t_ms={t})"))
                .await;
            self.sync.tick1_fills_done.notify_one();
            self.sync.snapshots_queued.notified().await;
            return res;
        }
        if call_num == 2 {
            self.clock.advance_ms(self.schedule.stream_loss_advance_ms);
            let retry_ms = self.schedule.fills_429_retry_after_ms;
            self.server_state.lock().await.next_fills_status = Some((
                429,
                json!({ "error": "rate_limited", "reason": "ip", "retryAfterMs": retry_ms }),
            ));
            let t = self.clock.now_unix_ms();
            self.push_trace(format!(
                "LBUG014_FILLS_429(retry_after_ms={retry_ms}, t_ms={t})"
            ))
            .await;
        }
        self.inner.arcus_fills(window).await
    }
    async fn arcus_positions(&self) -> Result<f64> {
        self.inner.arcus_positions().await
    }
    async fn arcus_account_equity(&self) -> Result<f64> {
        self.inner.arcus_account_equity().await
    }
    async fn arcus_place_alo(
        &self,
        side: OrderSide,
        qty: Decimal,
        price: Decimal,
        reduce_only: bool,
        client_id: &str,
    ) -> Result<ArcusPlaceSnap> {
        let res = self
            .inner
            .arcus_place_alo(side, qty, price, reduce_only, client_id)
            .await;
        if res.is_ok() {
            let count = self.place_calls.fetch_add(1, Ordering::SeqCst) + 1;
            let t = self.clock.now_unix_ms();
            self.push_trace(format!(
                "PLACE_ALO(side={side:?}, client_id={client_id}, t_ms={t})"
            ))
            .await;
            if count == 2 {
                let s = &self.schedule;
                self.push_trace(format!(
                    "LBUG015_WS_TRIGGER(placed_seq={}, snapshot_seq={}, regress_seq={})",
                    s.placed_seq(),
                    s.post_placed_snapshot_seq(),
                    s.regress_snapshot_seq()
                ))
                .await;
                self.sync.places_done.notify_one();
            }
        }
        res
    }
    async fn arcus_cancel_by_client_id(&self, cid: &str) -> CancelRpcOutcome {
        self.inner.arcus_cancel_by_client_id(cid).await
    }
    async fn arcus_cancel_by_order_id(&self, oid: &str) -> CancelRpcOutcome {
        self.inner.arcus_cancel_by_order_id(oid).await
    }
    async fn arcus_cancel_all(&self) -> Result<()> {
        self.clock.advance_ms(self.schedule.cancel_all_advance_ms);
        let now_us = self.clock.now_unix_ms() * 1_000;
        let lag = self.schedule.cancel_read_lag_polls;
        {
            let mut st = self.server_state.lock().await;
            st.arcus_open_orders = st
                .seen_arcus_places
                .iter()
                .map(|r| {
                    let cid = r["clientId"].as_str().unwrap_or("cid");
                    let (side, px, qty) = (
                        r["side"].as_str().unwrap_or("BUY"),
                        r["price"].as_str().unwrap_or("99.98"),
                        r["quantity"].as_str().unwrap_or("1.0"),
                    );
                    order_row(&format!("oid-{cid}"), cid, side, "OPEN", px, qty, now_us)
                })
                .collect();
            st.open_orders_reads = 0;
            st.clear_open_orders_after_reads = Some(lag);
            st.next_cancel_all_responses
                .push_back((202, json!({ "status": "CANCEL_ALL_ACKNOWLEDGED" })));
        }
        self.in_emergency_cancel_phase.store(true, Ordering::SeqCst);
        let t = self.clock.now_unix_ms();
        self.push_trace(format!("LBUG013_CANCEL_ALL_202(lag_polls={lag}, t_ms={t})"))
            .await;
        self.inner.arcus_cancel_all().await
    }
    async fn arcus_renew_cancel_lease(&self, lease: &mut CancelLease) -> Result<()> {
        let res = self.inner.arcus_renew_cancel_lease(lease).await;
        if res.is_ok() {
            let t = self.clock.now_unix_ms();
            self.push_trace(format!("ARM_CANCEL_LEASE(t_ms={t})")).await;
        }
        res
    }
    async fn arcus_disarm_cancel_lease(&self) -> Result<()> {
        self.inner.arcus_disarm_cancel_lease().await
    }
    async fn rh_active_orders_count(&self) -> Result<usize> {
        self.inner.rh_active_orders_count().await
    }
    async fn rh_position_and_equity(&self, include_equity: bool) -> Result<RhAccountSnap> {
        self.inner.rh_position_and_equity(include_equity).await
    }
    async fn rh_place_ioc_hedge(
        &self,
        side: OrderSide,
        qty: f64,
        limit_price: f64,
        on_signed: &mut (dyn FnMut(i64) -> Result<()> + Send),
    ) -> Result<i64> {
        self.inner
            .rh_place_ioc_hedge(side, qty, limit_price, on_signed)
            .await
    }
    async fn rh_terminal_order(&self, coi: i64, market: i64) -> Result<Option<HistoricalOrder>> {
        self.inner.rh_terminal_order(coi, market).await
    }
    fn rh_set_max_worst_case_position(&self, max_pos: f64) {
        self.inner.rh_set_max_worst_case_position(max_pos);
        if self.sync.post_placed_ticks_remaining.try_update(
            Ordering::SeqCst,
            Ordering::SeqCst,
            |v| v.checked_sub(1),
        ) == Ok(1)
        {
            self.sync.post_placed_tick_done.notify_one();
        }
    }
}

async fn spawn_lbug015_ws_server(
    schedule: CompoundFaultSchedule,
    sync: Arc<WsSync>,
) -> (String, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ws_url = format!("ws://{}", listener.local_addr().unwrap());

    let handle = tokio::spawn(async move {
        let Ok((stream, _)) = listener.accept().await else {
            return;
        };
        let mut ws = accept_async(stream).await.unwrap();
        let conn = format!(
            r#"{{"type":"connected","connection_id":"conn-seed-{:016x}"}}"#,
            schedule.seed
        );
        let _ = ws.send(Message::Text(conn.into())).await;

        let mut channels = Vec::with_capacity(4);
        for _ in 0..4 {
            if let Some(Ok(Message::Text(txt))) = ws.next().await {
                let v: Value = serde_json::from_str(&txt).unwrap_or_default();
                channels.push(v["channel"].as_str().unwrap_or("").to_owned());
            }
        }

        sync.tick1_fills_done.notified().await;
        for ch in channels {
            let ack = subscribed_ack_text(&ch, schedule.ws_base_seq);
            let _ = ws.send(Message::Text(ack.into())).await;
        }
        let _ = ws_ping_barrier(&mut ws, b"snaps").await;
        sync.snapshots_queued.notify_one();

        sync.places_done.notified().await;
        let placed_delta = format!(
            r#"{{"type":"channel_data","channel":"account","id":"{ARCUS_TEST_ADDR}","accountIndex":0,"contents":{{"type":"PLACED","id":"{BUY_OID_TICK2}","clientId":"{BUY_CID_TICK2}","marketDisplayName":"NVDA-USD","marketId":1,"side":"BUY","price":"99.98","originalSize":"1.0","remainingSize":"1.0","timeInForce":"ALO","sequenceNumber":{},"orderState":"OPEN","netQuoteBalance":"250.0","reduceOnly":false}}}}"#,
            schedule.placed_seq()
        );
        let order_open = format!(
            r#"{{"type":"channel_data","channel":"orders","isSnapshot":false,"contents":[{{"orderId":"{BUY_OID_TICK2}","clientId":"{BUY_CID_TICK2}","marketId":1,"side":"BUY","status":"OPEN","timeInForce":"ALO","price":"99.98","originalSize":"1.0","remainingSize":"1.0","sequenceNumber":{}}}]}}"#,
            schedule.ws_base_seq + 1
        );
        for frame in [
            placed_delta,
            account_snapshot_text(schedule.post_placed_snapshot_seq()),
            order_open,
        ] {
            let _ = ws.send(Message::Text(frame.into())).await;
        }
        let pong_ok = ws_ping_barrier(&mut ws, b"lbug015").await;
        // Wait for 2 post-barrier ticks so >= 1 full `sync_ws_and_rest_fills` drains `PLACED`.
        sync.post_placed_ticks_remaining.store(2, Ordering::SeqCst);
        sync.post_placed_tick_done.notified().await;
        sync.placed_survived.store(
            pong_ok && sync.fills_calls.load(Ordering::SeqCst) == 1,
            Ordering::SeqCst,
        );

        let regress = account_snapshot_text(schedule.regress_snapshot_seq());
        let _ = ws.send(Message::Text(regress.into())).await;
        while ws.next().await.is_some() {}
    });

    (ws_url, handle)
}

async fn replay_compound_wave3_incident(seed: u64) -> CompoundReplayOutcome {
    let schedule = CompoundFaultSchedule::from_seed(seed);
    let clock = VirtualClock::new(schedule.base_unix_ms);
    let dir = test_dir(&format!("dst_wave3_{seed:x}"));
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
    let mut cfg = base_live_test_cfg(&dir, &shm_path);
    cfg.poll_interval_ms = 20;

    let server = spawn_fake_venue(FakeVenueState {
        arcus_equity: 250.0,
        rh_equity: 250.0,
        rh_tx_time: 100,
        ..Default::default()
    })
    .await;

    let trace = Arc::new(Mutex::new(Vec::new()));
    let sync = Arc::new(WsSync::default());
    let (ws_url, ws_handle) = spawn_lbug015_ws_server(schedule.clone(), sync.clone()).await;
    let api = SeededFaultApi {
        inner: HttpFakeVenueApi::with_clock(server.base_url.clone(), clock.clone()),
        server_state: server.state.clone(),
        clock: clock.clone(),
        schedule: schedule.clone(),
        trace: trace.clone(),
        sync: sync.clone(),
        place_calls: AtomicUsize::new(0),
        in_emergency_cancel_phase: AtomicBool::new(false),
        emergency_open_order_reads: AtomicUsize::new(0),
    };

    let halt_error = run_canary_live_with_api(
        &cfg,
        true,
        &api,
        std::future::pending::<&'static str>(),
        CanaryLoopOptions {
            fills_min_interval_ms: 60_000,
            max_ticks: Some(200),
            private_ws_enabled: true,
            private_ws_url_override: Some(ws_url),
            ..Default::default()
        },
        &clock,
    )
    .await
    .expect_err("LBUG-014 /v1/fills 429 backfill must halt live canary")
    .to_string();
    ws_handle.abort();
    let _ = ws_handle.await;

    let journal_bytes = fs::read(&cfg.journal_path).unwrap();
    let journal_text = String::from_utf8(journal_bytes.clone()).unwrap();
    assert!(journal_text.contains("\"event\":\"shutdown_unverified\""));
    assert!(journal_text.contains("\"open_orders_arcus\":0"));
    ExecutionJournal::check_clean_restart(&cfg.journal_path).unwrap_err();
    let scan = crate::runtime::RecoveryJournal::inspect_recovery(&cfg.journal_path).unwrap();
    assert_eq!(scan.unresolved.len(), 2);
    let pending = [BUY_CID_TICK2, "a-0001-000000000004"];
    assert!(pending.iter().all(|id| scan.unresolved.contains_key(*id)));

    let prior_req_count = server.state.lock().await.seen_paths.len();
    let final_clock_ms = clock.now_unix_ms();
    clock.advance_ms(schedule.restart_barrier_advance_ms);
    let raw_restart_err = run_canary_live_with_api(
        &cfg,
        true,
        &api,
        std::future::pending::<&'static str>(),
        CanaryLoopOptions {
            max_ticks: Some(1),
            private_ws_enabled: false,
            ..Default::default()
        },
        &clock,
    )
    .await
    .expect_err("dirty journal must block restart even across UTC day rollover")
    .to_string();
    let restart_barrier_blocked = raw_restart_err.contains("dirty journal")
        && raw_restart_err.contains("unresolved intents (2)")
        && pending.iter().all(|id| !raw_restart_err.contains(id));
    assert!(restart_barrier_blocked, "raw_restart_err={raw_restart_err}");
    assert_eq!(server.state.lock().await.seen_paths.len(), prior_req_count);
    assert_eq!(fs::read(&cfg.journal_path).unwrap(), journal_bytes);

    let daily_loss_state_json: Value =
        serde_json::from_slice(&fs::read(&cfg.daily_loss_state_path).unwrap()).unwrap();
    let cancel_all_calls = server.state.lock().await.cancel_all_calls;
    let emergency_open_order_reads = api.emergency_open_order_reads.load(Ordering::SeqCst);
    let event_trace = trace.lock().await.clone();
    let _ = fs::remove_dir_all(&dir);

    CompoundReplayOutcome {
        schedule,
        journal_bytes,
        event_trace,
        halt_error,
        restart_barrier_blocked,
        final_clock_ms,
        daily_loss_state_json,
        placed_delta_survived_without_stream_loss: sync.placed_survived.load(Ordering::SeqCst),
        cancel_all_calls,
        emergency_open_order_reads,
    }
}

fn assert_compound_invariants(out: &CompoundReplayOutcome) {
    assert!(out.placed_delta_survived_without_stream_loss);
    assert!(out.restart_barrier_blocked);
    assert!(out.halt_error.contains("429"));
    assert!(
        out.halt_error
            .contains(&out.schedule.fills_429_retry_after_ms.to_string())
    );
    assert_eq!(out.cancel_all_calls, 1);
    let lag_reads = out.schedule.cancel_read_lag_polls + 1;
    assert_eq!(out.emergency_open_order_reads, lag_reads);
    let expected_clock_ms = out.schedule.base_unix_ms
        + out.schedule.stream_loss_advance_ms
        + out.schedule.cancel_all_advance_ms
        + u64::try_from(lag_reads).unwrap() * out.schedule.read_lag_step_ms;
    assert_eq!(out.final_clock_ms, expected_clock_ms);
    assert_eq!(out.daily_loss_state_json["utc_day"], 738_886);
}

#[tokio::test]
async fn seeded_compound_wave3_fault_replay_positive_and_negative_determinism() {
    let run_a1 = replay_compound_wave3_incident(SEED_PRIMARY).await;
    let run_a2 = replay_compound_wave3_incident(SEED_PRIMARY).await;
    assert_compound_invariants(&run_a1);
    assert_compound_invariants(&run_a2);

    // Positive determinism: identical seed reproduces byte-identical journal, trace, and state.
    assert_eq!(run_a1.journal_bytes, run_a2.journal_bytes);
    assert_eq!(run_a1.event_trace, run_a2.event_trace);
    assert_eq!(run_a1, run_a2);

    // Negative determinism: distinct seed alters the injected fault schedule, journal, and traces.
    let run_b1 = replay_compound_wave3_incident(SEED_ALTERNATE).await;
    let run_b2 = replay_compound_wave3_incident(SEED_ALTERNATE).await;
    assert_compound_invariants(&run_b1);
    assert_eq!(run_b1, run_b2);
    assert_ne!(run_a1.schedule, run_b1.schedule);
    assert_ne!(run_a1.journal_bytes, run_b1.journal_bytes);
    assert_ne!(run_a1.event_trace, run_b1.event_trace);
    assert_ne!(run_a1.halt_error, run_b1.halt_error);
    assert_ne!(run_a1.final_clock_ms, run_b1.final_clock_ms);
}

struct LeaseTestHarness {
    cfg: ArcusRhTurnoverConfig,
    ip_bucket: IpReadBucketGuard,
    rh_budget: LighterStandardBudget,
    oms: ArcusMakerOms,
    journal: ExecutionJournal,
    daily_loss: DailyLossGuard,
    cursor: FillsCursorState,
    prev_tx: Option<u64>,
    obs_eq: f64,
    pnl_ref: f64,
}

impl LeaseTestHarness {
    async fn recover(
        &mut self,
        api: &dyn CanaryVenueApi,
        engine: &mut ArcusRhTurnoverEngine,
        clock: &VirtualClock,
    ) -> Result<CancelLease> {
        let mut lctx = LeaseRecoveryCtx {
            api,
            cfg: &self.cfg,
            ip_bucket: &mut self.ip_bucket,
            rh_budget: &mut self.rh_budget,
            engine,
            oms: &mut self.oms,
            journal: &mut self.journal,
            daily_loss: &mut self.daily_loss,
            cursor: &mut self.cursor,
            prev_rh_tx_time: &mut self.prev_tx,
            observed_dual_eq: &mut self.obs_eq,
            pnl_at_last_refresh: &mut self.pnl_ref,
        };
        recover_cancel_lease(&mut lctx, clock).await
    }
}

fn fake_202_lag_state(resting: Value, lag_polls: usize, rh_tx_time: u64) -> FakeVenueState {
    let mut state = FakeVenueState {
        arcus_equity: 250.0,
        rh_equity: 250.0,
        rh_tx_time,
        arcus_open_orders: vec![resting],
        clear_open_orders_after_reads: Some(lag_polls),
        ..Default::default()
    };
    state
        .next_cancel_all_responses
        .push_back((202, json!({ "status": "CANCEL_ALL_ACKNOWLEDGED" })));
    state
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct LeaseLagReplayOutcome {
    journal_bytes: Vec<u8>,
    phase1_err: String,
    phase1_cooldown_ms: u64,
    phase1_open_order_reads: usize,
    phase2_open_order_reads: usize,
    phase2_final_clock_ms: u64,
}

async fn replay_lease_202_lag_and_429_recovery(seed: u64) -> LeaseLagReplayOutcome {
    let s = CompoundFaultSchedule::from_seed(seed);
    let clock = VirtualClock::new(s.base_unix_ms);
    let dir = test_dir(&format!("dst_lease_lag_{seed:x}"));
    let cfg = base_live_test_cfg(&dir, &dir.join("bbo.shm"));
    let (cid, oid) = ("a-0001-000000000001", "oid-a-0001-000000000001");
    let now_us = clock.now_unix_ms() * 1_000;
    let resting = order_row(oid, cid, "BUY", "OPEN", "99.98", "1.0", now_us);
    let canceled = order_row(oid, cid, "BUY", "CANCELED", "99.98", "1.0", now_us + 1_000);
    let day = utc_day_from_ms(clock.now_unix_ms());
    let mut h = LeaseTestHarness {
        journal: ExecutionJournal::open_and_check_restart(&cfg.journal_path).unwrap(),
        ip_bucket: IpReadBucketGuard::new(1_500, 25, 10_000, 2).unwrap(),
        rh_budget: LighterStandardBudget::default(),
        oms: ArcusMakerOms::new(),
        daily_loss: DailyLossGuard::open(None, cfg.daily_loss_limit_pct, 500.0, day).unwrap(),
        cursor: FillsCursorState {
            last_fill_ts_us: now_us,
            ..Default::default()
        },
        prev_tx: Some(100),
        obs_eq: 500.0,
        pnl_ref: 0.0,
        cfg,
    };

    // Phase 1: 202 CANCEL_ALL_ACKNOWLEDGED + openOrders read lag -> /v1/fills 429 backoff.
    let mut state1 = fake_202_lag_state(resting.clone(), s.lease_recovery_lag_polls, 120);
    state1.next_fills_status = Some((
        429,
        json!({ "error": "rate_limited", "reason": "ip",
            "retryAfterMs": s.fills_429_retry_after_ms }),
    ));
    let srv1 = spawn_fake_venue(state1).await;
    let api1 = HttpFakeVenueApi::with_clock(srv1.base_url.clone(), clock.clone());
    let mut engine1 = ArcusRhTurnoverEngine::new(h.cfg.clone()).unwrap();
    let Err(err) = h.recover(&api1, &mut engine1, &clock).await else {
        panic!("LBUG-014 /v1/fills 429 must abort CancelLease recovery");
    };
    let phase1_err = err.to_string();
    assert!(engine1.is_halted());
    assert_eq!(srv1.state.lock().await.arm_calls, 0);
    let phase1_open_order_reads = srv1.state.lock().await.open_orders_reads;
    assert_eq!(phase1_open_order_reads, s.lease_recovery_lag_polls + 1);
    let phase1_cooldown_ms = h
        .ip_bucket
        .ms_until_acquirable(clock.now_unix_ms(), 1)
        .expect("429 cooldown must remain recoverable before halt threshold");
    assert_eq!(phase1_cooldown_ms, s.fills_429_retry_after_ms);

    clock.advance_ms(s.fills_429_retry_after_ms + 1_000);
    assert_eq!(
        h.ip_bucket.ms_until_acquirable(clock.now_unix_ms(), 1),
        Some(0)
    );

    // Phase 2: 202 CANCEL_ALL_ACKNOWLEDGED + openOrders lag + order-lookup lag -> clean re-arm.
    let open_rec = turnover_intent_open_record(TurnoverIntentOpenInput {
        intent_id: cid,
        venue: ARCUS_JOURNAL_VENUE,
        market_id: 1,
        kind: "arcus_alo_maker",
        side: OrderSide::Buy,
        qty: 1.0,
        price: 99.98,
        journal_ms: clock.now_unix_ms(),
    })
    .unwrap();
    h.journal.append(&open_rec).unwrap();
    h.oms.on_place_submit(MakerPlaceSubmit {
        order_seq: 1,
        side: OrderSide::Buy,
        client_id: cid.to_owned(),
        intent_id: cid.to_owned(),
        price: 99.98,
        qty: 1.0,
        now_ms: clock.now_unix_ms(),
    });
    h.oms.on_place_receipt(1, 200, Some(oid.to_owned()), "OPEN");

    let mut lookup_seq = vec![(200, resting.clone()); s.order_lookup_lag_polls];
    lookup_seq.push((200, canceled));
    let mut state2 = fake_202_lag_state(resting, s.lease_recovery_lag_polls, 130);
    state2.arcus_order_lookup.insert(oid.to_owned(), lookup_seq);
    let srv2 = spawn_fake_venue(state2).await;
    let api2 = HttpFakeVenueApi::with_clock(srv2.base_url.clone(), clock.clone());
    let mut engine2 = ArcusRhTurnoverEngine::new(h.cfg.clone()).unwrap();
    let lease = h
        .recover(&api2, &mut engine2, &clock)
        .await
        .expect("CancelLease recovery must succeed after cooldown and transient read lag");
    assert!(lease.allows_new_exposure(clock_to_monotonic_instant(&clock)));
    assert!(h.oms.is_empty());
    assert_eq!(h.journal.unresolved_count(), 0);
    assert_eq!(srv2.state.lock().await.arm_calls, 1);
    let phase2_open_order_reads = srv2.state.lock().await.open_orders_reads;
    assert_eq!(
        phase2_open_order_reads,
        s.lease_recovery_lag_polls + 1 + s.order_lookup_lag_polls + 1
    );

    let journal_bytes = fs::read(&h.cfg.journal_path).unwrap();
    let phase2_final_clock_ms = clock.now_unix_ms();
    let _ = fs::remove_dir_all(&dir);
    LeaseLagReplayOutcome {
        journal_bytes,
        phase1_err,
        phase1_cooldown_ms,
        phase1_open_order_reads,
        phase2_open_order_reads,
        phase2_final_clock_ms,
    }
}

#[tokio::test]
async fn seeded_cancel_lease_202_read_lag_and_429_recovery_is_deterministic() {
    let a1 = replay_lease_202_lag_and_429_recovery(SEED_PRIMARY).await;
    let a2 = replay_lease_202_lag_and_429_recovery(SEED_PRIMARY).await;
    assert_eq!(a1, a2);
    assert_eq!(a1.journal_bytes, a2.journal_bytes);

    let b1 = replay_lease_202_lag_and_429_recovery(SEED_ALTERNATE).await;
    assert_ne!(a1.phase1_cooldown_ms, b1.phase1_cooldown_ms);
    assert_ne!(a1.phase1_err, b1.phase1_err);
    assert_ne!(a1.journal_bytes, b1.journal_bytes);
}
