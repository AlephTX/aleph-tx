use super::test_support::fake_driver;
use super::tests::{FakeCodec, FakeOp, base_cfg, next_conn, next_event, start_connected};
use super::*;
use std::sync::Arc;
use tokio::sync::Semaphore;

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
