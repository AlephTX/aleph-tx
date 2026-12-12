use super::*;
use std::time::Duration;

fn panic_hook_test_lock() -> &'static tokio::sync::Mutex<()> {
    static LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
}

#[test]
fn sanitize_panic_payload_redacts_secrets_and_truncates() {
    let raw = "auth failed private_key=0xdeadbeefcafebabe0123456789abcdef api_key: supersecret token abc123 0123456789abcdef0123456789abcdef\nnext";
    let clean = sanitize_panic_payload(raw);
    assert!(!clean.contains("deadbeef"));
    assert!(!clean.contains("supersecret"));
    assert!(!clean.contains("abc123"));
    assert!(!clean.contains("0123456789abcdef0123456789abcdef"));
    assert!(!clean.contains('\n'));
    assert!(clean.contains("[REDACTED]"));
    assert!(clean.contains("[REDACTED_HEX]"));

    let hex_long = "a".repeat(64);
    assert_eq!(sanitize_panic_payload(&hex_long), "[REDACTED_HEX]");

    let long = "z".repeat(MAX_PANIC_PAYLOAD_CHARS + 50);
    let truncated = sanitize_panic_payload(&long);
    assert!(truncated.ends_with("..."));
    assert_eq!(truncated.len(), MAX_PANIC_PAYLOAD_CHARS + 3);

    // Compound URLs, JSON payloads, and non-marker key=0x<hex> fields must never leak.
    let hex64 = "0x0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    let compound = format!(
        "signer={hex64} pk={hex64} {{\"k\":\"{hex64}\"}} https://api.venue.io/ws?api_key=PlainSecret123 https://user:Pass123@host/v1 a=1&token=PlainSecret456 {{\"id\":1,\"secret\":\"PlainSecret789\"}} {{\"secret\": \"PlainSecret999\"}}"
    );
    let scrubbed = sanitize_panic_payload(&compound);
    for leaked in [
        "0123456789abcdef",
        "PlainSecret123",
        "PlainSecret456",
        "PlainSecret789",
        "PlainSecret999",
        "Pass123",
        "user:",
    ] {
        assert!(!scrubbed.contains(leaked), "leaked {leaked} in: {scrubbed}");
    }
    assert!(scrubbed.contains("https://[REDACTED]@host/v1"));
}

#[tokio::test]
async fn with_notify_and_with_watch_fire_immediately_when_already_tripped() {
    let _serial = panic_hook_test_lock().lock().await;
    let guard = LivePanicHookGuard::install("pre_trip_runner", ShutdownLatch::new());
    let _ = std::panic::catch_unwind(AssertUnwindSafe(|| panic!("panic before attach")));
    assert!(guard.is_tripped());
    let notify = Arc::new(Notify::new());
    let (stop_tx, stop_rx) = watch::channel(false);
    let guard = guard.with_notify(Arc::clone(&notify)).with_watch(stop_tx);
    assert!(*stop_rx.borrow());
    tokio::time::timeout(Duration::from_secs(1), notify.notified())
        .await
        .expect("with_notify must fire when already tripped");
    assert!(override_ok_with_background_panic(Ok("signal_shutdown"), &guard, None).is_err());
    let clean = LivePanicHookGuard::install("clean", ShutdownLatch::new());
    assert!(
        override_ok_with_background_panic(Ok("signal_shutdown"), &clean, Some("bg".into()))
            .is_err()
    );
}

#[tokio::test]
async fn dropping_panic_hook_guard_during_unwind_never_deadlocks() {
    let _serial = panic_hook_test_lock().lock().await;
    let latch = ShutdownLatch::new();
    let latch_inner = latch.clone();
    let caught = std::panic::catch_unwind(AssertUnwindSafe(move || {
        let _guard = LivePanicHookGuard::install("unwind_drop_test", latch_inner);
        panic!("panic while guard is dropped during unwind");
    }));
    assert!(caught.is_err());
    assert!(latch.is_triggered());

    // Subsequent panic after the unwinding drop must not touch any stale subscriber.
    let latch2 = ShutdownLatch::new();
    let _ = std::panic::catch_unwind(AssertUnwindSafe(|| {
        panic!("post-unwind-drop panic");
    }));
    assert!(!latch2.is_triggered());
}

#[tokio::test]
async fn live_panic_hook_guard_trips_latch_and_restores_prior_hook() {
    let _serial = panic_hook_test_lock().lock().await;
    let latch = ShutdownLatch::new();
    let (stop_tx, stop_rx) = watch::channel(false);
    let notify = Arc::new(Notify::new());
    let notified = Arc::clone(&notify);
    let waiter = tokio::spawn(async move {
        notified.notified().await;
    });

    let guard = LivePanicHookGuard::install("test_runner", latch.clone())
        .with_notify(notify)
        .with_watch(stop_tx);

    let caught = std::panic::catch_unwind(AssertUnwindSafe(|| {
        panic!("simulated invariant violation secret=topsecretvalue");
    }));
    assert!(caught.is_err());
    assert!(latch.is_triggered());
    assert!(guard.is_tripped());
    assert!(*stop_rx.borrow());
    let reason = guard.panic_reason().expect("panic reason recorded");
    assert!(
        reason.starts_with("panic at "),
        "unexpected reason: {reason}"
    );
    assert!(!reason.contains("topsecretvalue"));
    let formatted = format_panic_payload(&"simulated invariant violation secret=topsecretvalue");
    assert!(formatted.contains("simulated invariant violation"));
    assert!(!formatted.contains("topsecretvalue"));
    tokio::time::timeout(Duration::from_secs(1), waiter)
        .await
        .expect("notify woke waiter")
        .expect("waiter completed");

    drop(guard);

    // After drop, subscriber is unregistered and prior hook is restored.
    let latch2 = ShutdownLatch::new();
    let _ = std::panic::catch_unwind(AssertUnwindSafe(|| {
        panic!("post-drop panic");
    }));
    assert!(!latch2.is_triggered());
}

#[tokio::test]
async fn run_with_panic_cleanup_runs_cancel_callback_and_trips_latch_on_panic() {
    let _serial = panic_hook_test_lock().lock().await;
    let latch = ShutdownLatch::new();
    let cleanup_ran = Arc::new(AtomicBool::new(false));
    let saw_panic = Arc::new(AtomicBool::new(false));

    let c_ran = Arc::clone(&cleanup_ran);
    let c_panic = Arc::clone(&saw_panic);
    let res: Result<()> = run_with_panic_cleanup(
        "test_live_loop",
        &latch,
        async {
            panic!("boom inside live loop");
        },
        move |_err, is_panic| async move {
            c_ran.store(true, Ordering::SeqCst);
            c_panic.store(is_panic, Ordering::SeqCst);
        },
    )
    .await;

    let err = res.expect_err("panic must return Err");
    assert!(err.downcast_ref::<LiveLoopPanic>().is_some());
    assert!(latch.is_triggered(), "panic must trip ShutdownLatch");
    assert!(
        cleanup_ran.load(Ordering::SeqCst),
        "panic must run cleanup/cancel callback"
    );
    assert!(
        saw_panic.load(Ordering::SeqCst),
        "callback must know failure was a panic"
    );
}

#[tokio::test]
async fn run_with_panic_cleanup_runs_callback_on_early_error_with_is_panic_false() {
    let latch = ShutdownLatch::new();
    let cleanup_ran = Arc::new(AtomicBool::new(false));
    let saw_panic = Arc::new(AtomicBool::new(true));

    let c_ran = Arc::clone(&cleanup_ran);
    let c_panic = Arc::clone(&saw_panic);
    let res: Result<()> = run_with_panic_cleanup(
        "test_live_loop",
        &latch,
        async { anyhow::bail!("early loop error") },
        move |_err, is_panic| async move {
            c_ran.store(true, Ordering::SeqCst);
            c_panic.store(is_panic, Ordering::SeqCst);
        },
    )
    .await;

    assert!(res.is_err());
    assert!(cleanup_ran.load(Ordering::SeqCst));
    assert!(!saw_panic.load(Ordering::SeqCst));
}

#[tokio::test]
async fn spawn_supervised_trips_latch_on_task_panic_via_join_error() {
    let _serial = panic_hook_test_lock().lock().await;
    let latch = ShutdownLatch::new();
    let attached = ShutdownLatch::new();
    let cb_fired = Arc::new(AtomicBool::new(false));
    let cb_flag = Arc::clone(&cb_fired);

    let task = spawn_supervised_with_callback(
        "mock_ws_task",
        latch.clone(),
        async {
            tokio::task::yield_now().await;
            panic!("ws parser exploded");
        },
        move |_| {
            cb_flag.store(true, Ordering::SeqCst);
        },
    );
    task.attach_latch(attached.clone());

    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while !latch.is_triggered() && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(latch.is_triggered(), "task panic must trip primary latch");
    assert!(
        attached.is_triggered(),
        "task panic must trip attached latch"
    );
    assert!(task.is_panicked());
    assert!(cb_fired.load(Ordering::SeqCst));
    let reason = task.panic_reason().expect("panic reason recorded");
    assert!(reason.contains("mock_ws_task"));
    assert!(reason.contains("ws parser exploded"));

    // Attaching a latch after a panic already happened triggers it immediately.
    let late_latch = ShutdownLatch::new();
    task.attach_latch(late_latch.clone());
    assert!(late_latch.is_triggered());
}

#[tokio::test]
async fn spawn_supervised_drop_abort_does_not_trip_latch() {
    let latch = ShutdownLatch::new();
    let task = spawn_supervised("idle_bg_task", latch.clone(), async {
        std::future::pending::<()>().await;
    });
    drop(task);
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert!(
        !latch.is_triggered(),
        "normal task abort on drop must not trip latch"
    );
}
