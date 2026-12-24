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
