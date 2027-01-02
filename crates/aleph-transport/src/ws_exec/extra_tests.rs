use super::test_support::fake_driver;
use super::tests::{
    FakeCodec, FakeOp, base_cfg, next_conn, next_event, next_non_sent, start_connected,
};
use super::*;
use std::sync::Arc;
use tokio::sync::Semaphore;

#[tokio::test(start_paused = true)]
async fn encode_error_is_reported_as_unsent_not_as_venue_reject() {
    let (driver, conns) = fake_driver();
    let (exec, mut erx, _conns, mut c1) = start_connected(base_cfg(), driver, conns).await;
    exec.submit(FakeOp::Unencodable("bad"), [0; 7])
        .await
        .unwrap();
    match next_event(&mut erx).await {
        WsExecEvent::PostOutcome {
            id: 0,
            client_id,
            outcome: PostOutcome::TransmissionFailed { message },
            ..
        } => {
            assert_eq!(client_id.as_deref(), Some("bad"));
            assert!(message.contains("encode"), "{message}");
        }
        other => panic!("expected TransmissionFailed, got {other:?}"),
    }
    // The id was not consumed and nothing reached the wire.
    exec.submit(FakeOp::Place("ok"), [0; 7]).await.unwrap();
    assert_eq!(c1.recv().await, "1:place:ok");
    exec.shutdown().await;
}

#[tokio::test(start_paused = true)]
async fn slow_writes_cannot_mask_overdue_first_ack_as_timely() {
    let (mut driver, conns) = fake_driver();
    let gate = Arc::new(Semaphore::new(1));
    driver.write_gate = Some(Arc::clone(&gate));
    let mut cfg = base_cfg();
    cfg.ack_timeout = Duration::from_secs(10);
    cfg.write_timeout = Duration::from_secs(5);
    let (exec, mut erx, _conns, mut c1) = start_connected(cfg, driver, conns).await;

    for cid in ["first", "two", "three", "four"] {
        exec.submit(FakeOp::Place(cid), [0; 7]).await.unwrap();
    }
    assert_eq!(c1.recv().await, "1:place:first");
    assert_eq!(c1.recv().await, "2:place:two");
    tokio::time::advance(Duration::from_secs(4)).await;
    gate.add_permits(1);
    assert_eq!(c1.recv().await, "3:place:three");
    tokio::time::advance(Duration::from_secs(4)).await;
    gate.add_permits(1);
    assert_eq!(c1.recv().await, "4:place:four");
    tokio::time::advance(Duration::from_secs(3)).await;
    // At t=11s (past the 10s ACK deadline), server finally sends R:1.
    c1.reply("R:1");
    tokio::time::advance(Duration::from_millis(500)).await;
    gate.add_permits(1);

    let mut saw_uncertain_first = false;
    let mut saw_late_reply = false;
    while !(saw_uncertain_first && saw_late_reply) {
        match next_non_sent(&mut erx).await {
            WsExecEvent::PostOutcome {
                id: 1,
                outcome: PostOutcome::Uncertain { .. },
                ..
            } => {
                assert!(
                    !saw_late_reply,
                    "Uncertain must precede LatePostOutcome for id=1"
                );
                saw_uncertain_first = true;
            }
            WsExecEvent::PostOutcome {
                id: 1,
                outcome: PostOutcome::Accepted202 { .. },
                ..
            } => {
                panic!("overdue reply for id=1 must never be classified as timely Accepted202");
            }
            WsExecEvent::LatePostOutcome {
                id: 1,
                outcome: PostOutcome::Accepted202 { .. },
                ..
            } => {
                assert!(
                    saw_uncertain_first,
                    "LatePostOutcome arrived before Uncertain"
                );
                saw_late_reply = true;
            }
            _ => {}
        }
    }
    assert_eq!(exec.metrics().late_replies.load(Ordering::Relaxed), 1);
    exec.shutdown().await;
}

#[tokio::test(start_paused = true)]
async fn connect_failure_reports_connect_failed_without_advancing_epoch() {
    let (driver, mut conns) = fake_driver();
    driver.fail_connects.store(2, Ordering::SeqCst);
    let mut cfg = base_cfg();
    cfg.auto_reconnect = true;
    cfg.reconnect_backoff = Duration::from_millis(10);
    cfg.reconnect_backoff_max = Duration::from_millis(10);
    let (exec, mut erx) = WsExecutionTransport::spawn_with_driver(cfg, FakeCodec, driver).unwrap();
    for _ in 0..2 {
        match next_event(&mut erx).await {
            WsExecEvent::ConnectFailed {
                last_connection_epoch: 0,
                reason,
            } => assert!(reason.contains("connect error"), "{reason}"),
            other => panic!("expected ConnectFailed, got {other:?}"),
        }
    }
    // Old behaviour: each failure bumped the epoch and emitted StreamLost for it.
    assert!(matches!(
        next_event(&mut erx).await,
        WsExecEvent::Connected {
            connection_epoch: 1
        }
    ));
    let _c1 = next_conn(&mut conns).await;
    assert_eq!(exec.metrics().connect_failures.load(Ordering::Relaxed), 2);
    assert_eq!(exec.metrics().stream_lost_count.load(Ordering::Relaxed), 0);
    exec.shutdown().await;
}

#[tokio::test(start_paused = true)]
async fn stalled_order_write_times_out_as_uncertain_and_drops_stream() {
    let (mut driver, conns) = fake_driver();
    driver.write_gate = Some(Arc::new(Semaphore::new(0)));
    let mut cfg = base_cfg();
    cfg.write_timeout = Duration::from_millis(200);
    let (exec, mut erx, _conns, mut c1) = start_connected(cfg, driver, conns).await;

    exec.submit(FakeOp::Place("stuck"), [0; 7]).await.unwrap();
    assert_eq!(c1.recv().await, "1:place:stuck");
    exec.submit(FakeOp::Place("queued"), [0; 7]).await.unwrap();

    tokio::time::advance(Duration::from_millis(250)).await;
    match next_event(&mut erx).await {
        WsExecEvent::PostOutcome {
            id: 1,
            client_id,
            outcome: PostOutcome::Uncertain { message, .. },
            ..
        } => {
            assert_eq!(client_id.as_deref(), Some("stuck"));
            assert!(message.contains("socket write timeout"), "{message}");
        }
        other => panic!("expected Uncertain for stalled write, got {other:?}"),
    }
    match next_event(&mut erx).await {
        WsExecEvent::PostOutcome {
            id: 0,
            client_id,
            outcome: PostOutcome::TransmissionFailed { message },
            ..
        } => {
            assert_eq!(client_id.as_deref(), Some("queued"));
            assert!(message.contains("socket write timeout"), "{message}");
        }
        other => panic!("expected TransmissionFailed for queued op, got {other:?}"),
    }
    match next_event(&mut erx).await {
        WsExecEvent::StreamLost {
            connection_epoch: 1,
            reason,
        } => assert!(reason.contains("socket write timeout"), "{reason}"),
        other => panic!("expected StreamLost, got {other:?}"),
    }
    exec.shutdown().await;
}

#[tokio::test(start_paused = true)]
async fn stalled_ping_write_times_out_and_drops_stream() {
    let (mut driver, conns) = fake_driver();
    driver.ping_gate = Some(Arc::new(Semaphore::new(0)));
    let mut cfg = base_cfg();
    cfg.ping_interval = Duration::from_millis(100);
    cfg.liveness_timeout = Duration::from_secs(60);
    cfg.write_timeout = Duration::from_millis(200);
    let (exec, mut erx, _conns, _c1) = start_connected(cfg, driver, conns).await;

    tokio::time::advance(Duration::from_millis(350)).await;
    match next_event(&mut erx).await {
        WsExecEvent::StreamLost {
            connection_epoch: 1,
            reason,
        } => assert!(reason.contains("ping write timeout"), "{reason}"),
        other => panic!("expected StreamLost on ping write timeout, got {other:?}"),
    }
    exec.shutdown().await;
}

#[tokio::test(start_paused = true)]
async fn slow_write_batch_yield_resumes_queued_cancel_without_waiting_for_ack_timeout() {
    let (mut driver, conns) = fake_driver();
    let gate = Arc::new(Semaphore::new(0));
    driver.write_gate = Some(Arc::clone(&gate));
    let mut cfg = base_cfg();
    cfg.write_timeout = Duration::from_secs(5);
    cfg.ack_timeout = Duration::from_secs(10);
    cfg.ping_interval = Duration::from_secs(15);
    cfg.liveness_timeout = Duration::from_secs(60);
    let (exec, _erx, _conns, mut c1) = start_connected(cfg, driver, conns).await;

    exec.submit(FakeOp::Cancel("c1"), [0; 7]).await.unwrap();
    exec.submit(FakeOp::Cancel("c2"), [0; 7]).await.unwrap();
    exec.submit(FakeOp::Cancel("c3"), [0; 7]).await.unwrap();

    // First two writes take 3s each -> total 6s >= write_timeout (5s), forcing dispatch() to yield
    // while `c3` is still queued in state.lane0 and cmd_rx is empty.
    assert_eq!(c1.recv().await, "1:cancel:c1");
    tokio::time::advance(Duration::from_secs(3)).await;
    gate.add_permits(1);
    assert_eq!(c1.recv().await, "2:cancel:c2");
    tokio::time::advance(Duration::from_secs(3)).await;
    gate.add_permits(2);

    // Without the yield_now arm, `c3` would stay stranded until ack_timeout (t=10s).
    let third = tokio::time::timeout(Duration::from_millis(500), c1.recv())
        .await
        .expect("queued Lane 0 cancel must resume immediately after batch yield");
    assert_eq!(third, "3:cancel:c3");
    exec.shutdown().await;
}

// Connect and a buffered command can become ready in the same poll. The
// biased select chooses connect, even if submit happened while offline.
struct HeldReconnect {
    driver: super::test_support::FakeDriver,
    attempts: AtomicUsize,
    waiting: Arc<tokio::sync::Notify>,
    resume: Arc<Semaphore>,
}

#[async_trait]
impl WsFramingDriver for HeldReconnect {
    async fn connect(&self, url: &str) -> Result<Box<dyn WsFrameStream>> {
        if self.attempts.fetch_add(1, Ordering::Relaxed) > 0 {
            self.waiting.notify_one();
            self.resume.acquire().await.unwrap().forget();
        }
        self.driver.connect(url).await
    }
}

#[tokio::test(start_paused = true)]
async fn reconnect_cannot_revive_offline_commands_when_connect_and_receive_are_both_ready() {
    for failed_connect in [false, true] {
        let (driver, mut conns) = fake_driver();
        driver
            .fail_connects
            .store(usize::from(failed_connect), Ordering::Relaxed);
        let waiting = Arc::new(tokio::sync::Notify::new());
        let resume = Arc::new(Semaphore::new(0));
        let mut cfg = base_cfg();
        cfg.auto_reconnect = true;
        let (exec, mut rx) = WsExecutionTransport::spawn_with_driver(
            cfg,
            FakeCodec,
            HeldReconnect {
                driver,
                attempts: AtomicUsize::new(0),
                waiting: Arc::clone(&waiting),
                resume: Arc::clone(&resume),
            },
        )
        .unwrap();
        if failed_connect {
            assert!(matches!(
                next_event(&mut rx).await,
                WsExecEvent::ConnectFailed { .. }
            ));
        } else {
            assert!(matches!(
                next_event(&mut rx).await,
                WsExecEvent::Connected { .. }
            ));
            drop(next_conn(&mut conns).await);
            assert!(matches!(
                next_event(&mut rx).await,
                WsExecEvent::StreamLost { .. }
            ));
        }
        waiting.notified().await;
        let mut trace = [0; 7];
        trace[0] = 22;
        exec.try_submit(FakeOp::Place("stale"), trace).unwrap();
        exec.submitter()
            .submit_tagged(FakeOp::Cancel("old"), trace, Some("cancel-tag".into()))
            .await
            .unwrap();
        resume.add_permits(1);
        let mut fresh = next_conn(&mut conns).await;
        assert!(matches!(
            next_event(&mut rx).await,
            WsExecEvent::Connected { .. }
        ));
        for tag in ["stale", "cancel-tag"] {
            let event = next_event(&mut rx).await;
            assert!(
                matches!(&event, WsExecEvent::PostOutcome {
                id: 0, client_id: Some(cid), reply_at: None, trace,
                outcome: PostOutcome::TransmissionFailed { .. }, ..
            } if cid == tag && trace[0] == 22 && trace[LatencyTrace::STAGE_WRITE] == 0),
                "unexpected {event:?}"
            );
        }
        assert_eq!(exec.metrics().frames_sent.load(Ordering::Relaxed), 0);
        exec.submit(FakeOp::Place("fresh"), [0; 7]).await.unwrap();
        assert_eq!(fresh.recv().await, "1:place:fresh");
        exec.shutdown().await;
    }
}

#[tokio::test(start_paused = true)]
async fn abnormal_worker_exit_latches_missing_evidence_even_if_no_events_are_buffered() {
    let (driver, conns) = fake_driver();
    let (mut exec, mut rx, _conns, mut server) = start_connected(base_cfg(), driver, conns).await;
    exec.submit(FakeOp::Place("orphan"), [0; 7]).await.unwrap();
    assert_eq!(server.recv().await, "1:place:orphan");
    let task = exec.worker.take().unwrap();
    task.abort();
    while rx.recv().await.is_some() {}
    assert!(exec.metrics().event_overflow.load(Ordering::Acquire));
    assert!(exec.metrics().worker_aborted.load(Ordering::Acquire));
    assert_eq!(exec.metrics().events_dropped.load(Ordering::Relaxed), 0);
    assert!(task.await.unwrap_err().is_cancelled());
}

#[tokio::test(start_paused = true)]
async fn a_capacity_waiter_cannot_cross_a_disconnect_even_if_published_after_recovery() {
    let metrics = Arc::new(WsExecMetrics::default());
    let fence = Arc::new(AdmissionFence::default());
    let (cmd_tx, mut cmds) = mpsc::channel(1);
    let submitter = WsExecSubmitter {
        cmd_tx,
        metrics: Arc::clone(&metrics),
        fence: Arc::clone(&fence),
    };
    let (events, mut rx) = mpsc::channel(4);
    let mut state = TransportState::new(
        2,
        4,
        QueueLimits { lane0: 2, lane1: 2 },
        events,
        metrics,
        Arc::clone(&fence),
    );
    submitter
        .try_submit(FakeOp::Place("buffered"), [0; 7])
        .unwrap();
    let pending = submitter.submit(FakeOp::Place("blocked"), [0; 7]);
    tokio::pin!(pending);
    assert!(futures::poll!(&mut pending).is_pending());
    state.fail_disconnect_barrier(&FakeCodec, &mut cmds, "synthetic".to_owned());
    fence.connected();
    pending.await.unwrap();
    state.drain_cmd_channel(&FakeCodec, &mut cmds);
    for tag in ["buffered", "blocked"] {
        assert!(
            matches!(next_event(&mut rx).await, WsExecEvent::PostOutcome {
            id:0, client_id: Some(cid), outcome:PostOutcome::TransmissionFailed {..}, ..
        } if cid == tag)
        );
        if tag == "buffered" {
            assert!(matches!(
                next_event(&mut rx).await,
                WsExecEvent::StreamLost { .. }
            ));
        }
    }
    assert!(state.lane1.is_empty());
}

#[tokio::test(start_paused = true)]
async fn dispatch_clock_separates_command_backpressure_lane_wait_and_frame_write() {
    let (mut driver, conns) = fake_driver();
    let gate = Arc::new(Semaphore::new(0));
    driver.write_gate = Some(Arc::clone(&gate));
    let mut cfg = base_cfg();
    cfg.command_channel_capacity = 1;
    cfg.max_in_flight = 1;
    let (exec, mut rx, _conns, mut server) = start_connected(cfg, driver, conns).await;
    exec.submit(FakeOp::Place("first"), [0; 7]).await.unwrap();
    assert_eq!(server.recv().await, "1:place:first");
    exec.try_submit(FakeOp::Place("normal"), [0; 7]).unwrap();
    {
        let cancel = exec.submit(FakeOp::Cancel("other"), [0; 7]);
        tokio::pin!(cancel);
        assert!(futures::poll!(&mut cancel).is_pending());
        tokio::time::advance(Duration::from_millis(7)).await;
        gate.add_permits(3);
        cancel.await.unwrap();
    }
    assert!(matches!(
        next_event(&mut rx).await,
        WsExecEvent::PostSent { id: 1, .. }
    ));
    tokio::task::yield_now().await;
    tokio::time::advance(Duration::from_millis(5)).await;
    server.reply("R:1");
    assert_eq!(server.recv().await, "2:cancel:other");
    server.reply("R:2");
    assert_eq!(server.recv().await, "3:place:normal");
    server.reply("R:3");
    while !matches!(
        next_event(&mut rx).await,
        WsExecEvent::PostOutcome { id: 3, .. }
    ) {}
    let m = exec.submitter().metrics_arc();
    let normal = &m.lane1_dispatch;
    let high = &m.lane0_dispatch;
    assert_eq!(normal.frames.load(Ordering::Relaxed), 2);
    assert_eq!(high.frames.load(Ordering::Relaxed), 1);
    assert_eq!(
        normal.max_encode_write_ns.load(Ordering::Relaxed),
        7_000_000
    );
    assert_eq!(
        normal.max_command_wait_ns.load(Ordering::Relaxed),
        7_000_000
    );
    assert_eq!(normal.max_lane_wait_ns.load(Ordering::Relaxed), 5_000_000);
    assert_eq!(normal.max_capacity_wait_ns.load(Ordering::Relaxed), 0);
    assert_eq!(high.max_capacity_wait_ns.load(Ordering::Relaxed), 7_000_000);
    assert_eq!(high.max_command_wait_ns.load(Ordering::Relaxed), 0);
    assert_eq!(high.max_lane_wait_ns.load(Ordering::Relaxed), 5_000_000);
    assert_eq!(high.max_encode_write_ns.load(Ordering::Relaxed), 0);
    exec.shutdown().await;
    assert!(!m.worker_aborted.load(Ordering::Acquire));
    assert!(!m.take_event_overflow());
}

#[tokio::test(start_paused = true)]
async fn shutdown_accounts_for_a_permit_granted_before_channel_close() {
    let (driver, conns) = fake_driver();
    let (exec, mut rx, _conns, _server) = start_connected(base_cfg(), driver, conns).await;
    let handle = exec.submitter();
    let ticket = handle.fence.ticket();
    let permit = handle.cmd_tx.reserve().await.unwrap();
    let shutdown = tokio::spawn(exec.shutdown());
    handle.cmd_tx.closed().await;
    let now = Instant::now();
    permit.send(TransportCmd::Submit {
        submission: Submission {
            ticket,
            requested: now,
            enqueued: now,
        },
        op: FakeOp::Place("last"),
        trace: [0; 7],
        tag: None,
    });
    shutdown.await.unwrap();
    let mut unsent = 0;
    while let Some(ev) = rx.recv().await {
        match ev {
            WsExecEvent::StreamLost { .. } => {}
            WsExecEvent::PostOutcome {
                id: 0,
                client_id: Some(cid),
                outcome: PostOutcome::TransmissionFailed { .. },
                ..
            } if cid == "last" => unsent += 1,
            other => panic!("unexpected {other:?}"),
        }
    }
    assert_eq!(unsent, 1);
    assert!(!handle.metrics.worker_aborted.load(Ordering::Acquire));
}
