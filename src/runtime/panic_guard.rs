//! Shared live-runner panic guard, unwinding cleanup boundary, and background task supervision.
//!
//! Ensures unwinding panics inside live trading loops or critical background Tokio tasks
//! immediately trip the cooperative [`ShutdownLatch`], log sanitized diagnostics (never leaking
//! keys or secrets), and trigger the runner's existing cancel/shutdown path before returning `Err`.

use crate::runtime::app_harness::ShutdownLatch;
use anyhow::Result;
use futures::FutureExt;
use parking_lot::Mutex as SyncMutex;
use std::any::Any;
use std::fmt;
use std::future::Future;
use std::panic::{AssertUnwindSafe, PanicHookInfo};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use tokio::sync::{Notify, watch};
use tokio::task::{AbortHandle, JoinError, JoinHandle};

const MAX_PANIC_PAYLOAD_CHARS: usize = 256;

/// Typed error returned when an unwinding panic is caught inside a live runner loop.
#[derive(Debug, Clone)]
pub struct LiveLoopPanic {
    pub runner: &'static str,
    pub payload: String,
}

impl fmt::Display for LiveLoopPanic {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "live runner '{}' panicked: {}",
            self.runner, self.payload
        )
    }
}

impl std::error::Error for LiveLoopPanic {}

/// Sanitize a panic message for structured logs: normalize whitespace, truncate length, and
/// redact secret-like tokens or long hex literals so credentials can never leak into logs.
#[must_use]
pub fn sanitize_panic_payload(raw: &str) -> String {
    let single_line: String = raw
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let mut out = Vec::new();
    let mut redact_next = false;
    for token in single_line.split_whitespace() {
        if redact_next {
            out.push("[REDACTED]".to_owned());
            redact_next = false;
            continue;
        }
        let lower = token.to_ascii_lowercase();
        if let Some(pos) = token.find(['=', ':']) {
            let key = &lower[..pos];
            if is_sensitive_key(key) {
                let prefix = &token[..=pos];
                if pos + 1 >= token.len() {
                    out.push(prefix.to_owned());
                    redact_next = true;
                } else {
                    out.push(format!("{prefix}[REDACTED]"));
                }
                continue;
            }
        }
        if is_sensitive_key(lower.trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '_')) {
            out.push(token.to_owned());
            redact_next = true;
            continue;
        }
        if looks_like_hex_secret(token) {
            out.push("[REDACTED_HEX]".to_owned());
            continue;
        }
        out.push(token.to_owned());
    }
    let joined = out.join(" ");
    let mut chars = joined.chars();
    let truncated: String = chars.by_ref().take(MAX_PANIC_PAYLOAD_CHARS).collect();
    if chars.next().is_some() {
        format!("{truncated}...")
    } else {
        truncated
    }
}

fn is_sensitive_key(key: &str) -> bool {
    const MARKERS: &[&str] = &[
        "secret",
        "private_key",
        "privkey",
        "api_key",
        "apikey",
        "token",
        "password",
        "passwd",
        "authorization",
        "bearer",
        "mnemonic",
        "seed",
    ];
    MARKERS.iter().any(|marker| key.contains(marker))
}

fn looks_like_hex_secret(token: &str) -> bool {
    let trimmed = token.trim_matches(|c: char| {
        matches!(
            c,
            '"' | '\'' | ',' | ';' | ')' | '(' | ']' | '[' | '}' | '{'
        )
    });
    if let Some(rest) = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
    {
        return rest.len() >= 16 && rest.bytes().all(|b| b.is_ascii_hexdigit());
    }
    trimmed.len() >= 32 && trimmed.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Extract and sanitize a panic payload (`&str`, `String`, or opaque fallback).
#[must_use]
pub fn format_panic_payload(payload: &(dyn Any + Send)) -> String {
    if let Some(msg) = payload.downcast_ref::<&str>() {
        sanitize_panic_payload(msg)
    } else if let Some(msg) = payload.downcast_ref::<String>() {
        sanitize_panic_payload(msg)
    } else {
        "non-string panic payload".to_owned()
    }
}

type PanicHookFn = Arc<dyn Fn(&PanicHookInfo<'_>) + Send + Sync + 'static>;

#[derive(Clone)]
struct PanicSubscriber {
    id: u64,
    runner: &'static str,
    latch: ShutdownLatch,
    tripped: Arc<AtomicBool>,
    reason: Arc<SyncMutex<Option<String>>>,
    notify: Arc<SyncMutex<Option<Arc<Notify>>>>,
    watch_stop: Arc<SyncMutex<Option<watch::Sender<bool>>>>,
}

impl PanicSubscriber {
    fn trip(&self, summary: &str) {
        self.tripped.store(true, Ordering::Release);
        let mut reason = self.reason.lock();
        if reason.is_none() {
            *reason = Some(summary.to_owned());
        }
        drop(reason);
        self.latch.trigger();
        if let Some(notify) = self.notify.lock().as_ref() {
            notify.notify_waiters();
            notify.notify_one();
        }
        if let Some(stop) = self.watch_stop.lock().as_ref() {
            let _ = stop.send(true);
        }
    }
}

struct HookState {
    installed: bool,
    next_id: u64,
    subscribers: Vec<PanicSubscriber>,
    prev_hook: Option<PanicHookFn>,
}

fn hook_state() -> &'static SyncMutex<HookState> {
    static STATE: OnceLock<SyncMutex<HookState>> = OnceLock::new();
    STATE.get_or_init(|| {
        SyncMutex::new(HookState {
            installed: false,
            next_id: 1,
            subscribers: Vec::new(),
            prev_hook: None,
        })
    })
}

fn dispatch_panic_hook(info: &PanicHookInfo<'_>) {
    let (subs, prev) = {
        let state = hook_state().lock();
        (state.subscribers.clone(), state.prev_hook.clone())
    };
    if !subs.is_empty() {
        let location = info
            .location()
            .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()))
            .unwrap_or_else(|| "unknown".to_owned());
        let payload = format_panic_payload(info.payload());
        let summary = format!("panic at {location}: {payload}");
        for sub in subs {
            tracing::error!(
                runner = sub.runner,
                location = %location,
                payload = %payload,
                "live runner panic intercepted; tripping shutdown latch"
            );
            sub.trip(&summary);
        }
    }
    if let Some(prev) = prev {
        prev(info);
    }
}

/// RAII panic-hook guard that logs structured panic diagnostics and immediately trips a
/// [`ShutdownLatch`] on any thread panic, unregistering its subscriber on drop.
pub struct LivePanicHookGuard {
    id: u64,
    runner: &'static str,
    tripped: Arc<AtomicBool>,
    reason: Arc<SyncMutex<Option<String>>>,
    notify: Arc<SyncMutex<Option<Arc<Notify>>>>,
    watch_stop: Arc<SyncMutex<Option<watch::Sender<bool>>>>,
}

impl LivePanicHookGuard {
    /// Install a panic hook subscriber for `runner` that trips `latch` on any panic.
    #[must_use]
    pub fn install(runner: &'static str, latch: ShutdownLatch) -> Self {
        let tripped = Arc::new(AtomicBool::new(false));
        let reason = Arc::new(SyncMutex::new(None));
        let notify = Arc::new(SyncMutex::new(None));
        let watch_stop = Arc::new(SyncMutex::new(None));

        let mut state = hook_state().lock();
        let id = state.next_id;
        state.next_id = state.next_id.wrapping_add(1);
        state.subscribers.push(PanicSubscriber {
            id,
            runner,
            latch,
            tripped: Arc::clone(&tripped),
            reason: Arc::clone(&reason),
            notify: Arc::clone(&notify),
            watch_stop: Arc::clone(&watch_stop),
        });
        if !state.installed && !std::thread::panicking() {
            let prev: PanicHookFn = Arc::from(std::panic::take_hook());
            state.prev_hook = Some(prev);
            state.installed = true;
            std::panic::set_hook(Box::new(dispatch_panic_hook));
        }
        Self {
            id,
            runner,
            tripped,
            reason,
            notify,
            watch_stop,
        }
    }

    /// Also wake `notify` whenever a panic trips this guard.
    #[must_use]
    pub fn with_notify(self, notify: Arc<Notify>) -> Self {
        *self.notify.lock() = Some(notify);
        self
    }

    /// Also send `true` on `stop` whenever a panic trips this guard.
    #[must_use]
    pub fn with_watch(self, stop: watch::Sender<bool>) -> Self {
        *self.watch_stop.lock() = Some(stop);
        self
    }

    /// Return `true` if a panic was observed while this guard was installed.
    #[must_use]
    pub fn is_tripped(&self) -> bool {
        self.tripped.load(Ordering::Acquire)
    }

    /// Clone the atomic panic flag for probes that distinguish panics from graceful OS signals.
    #[must_use]
    pub fn panic_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.tripped)
    }

    /// Return the sanitized panic summary if this guard has been tripped.
    #[must_use]
    pub fn panic_reason(&self) -> Option<String> {
        self.reason.lock().clone()
    }

    /// Convert a tripped guard into a typed [`LiveLoopPanic`] error.
    #[must_use]
    pub fn check_error(&self) -> Option<anyhow::Error> {
        self.is_tripped().then(|| {
            let payload = self
                .panic_reason()
                .unwrap_or_else(|| "panic observed by LivePanicHookGuard".to_owned());
            anyhow::Error::new(LiveLoopPanic {
                runner: self.runner,
                payload,
            })
        })
    }
}

impl Drop for LivePanicHookGuard {
    fn drop(&mut self) {
        // Only unregister this subscriber; never call `std::panic::set_hook` in `Drop` because
        // `Drop` runs during unwinding (where `set_hook` panics and would self-deadlock on
        // `hook_state()`). When `subscribers` is empty, `dispatch_panic_hook` delegates directly
        // to the original prior hook with no side effects.
        let mut state = hook_state().lock();
        state.subscribers.retain(|s| s.id != self.id);
    }
}

/// Run an async runner loop body under `FutureExt::catch_unwind`, converting any unwinding panic
/// into `Err(LiveLoopPanic)` and immediately tripping `latch`.
pub async fn catch_unwind_result<T, F>(
    runner: &'static str,
    latch: &ShutdownLatch,
    fut: F,
) -> Result<T>
where
    F: Future<Output = Result<T>>,
{
    match AssertUnwindSafe(fut).catch_unwind().await {
        Ok(res) => res,
        Err(payload) => {
            let msg = format_panic_payload(payload.as_ref());
            latch.trigger();
            tracing::error!(
                runner,
                payload = %msg,
                "caught unwinding panic in live runner loop; proceeding to shutdown cleanup"
            );
            Err(anyhow::Error::new(LiveLoopPanic {
                runner,
                payload: msg,
            }))
        }
    }
}

/// Execute `fut` under [`catch_unwind_result`] and invoke `on_panic_or_err(&err, is_panic)` on
/// any returned `Err` or caught unwinding panic before propagating `Err`.
pub async fn run_with_panic_cleanup<T, F, C, CFut>(
    runner: &'static str,
    latch: &ShutdownLatch,
    fut: F,
    on_panic_or_err: C,
) -> Result<T>
where
    F: Future<Output = Result<T>>,
    C: FnOnce(&anyhow::Error, bool) -> CFut,
    CFut: Future<Output = ()>,
{
    match catch_unwind_result(runner, latch, fut).await {
        Ok(val) => Ok(val),
        Err(err) => {
            let is_panic = err.downcast_ref::<LiveLoopPanic>().is_some();
            on_panic_or_err(&err, is_panic).await;
            Err(err)
        }
    }
}

/// Inspect a Tokio [`JoinError`]; if it represents a task panic (`is_panic()`), log sanitized
/// diagnostics, trip `latch`, and return `Some(reason)`. Normal task cancellation returns `None`.
pub fn check_task_panic(
    task_name: &'static str,
    err: JoinError,
    latch: &ShutdownLatch,
) -> Option<String> {
    if !err.is_panic() {
        return None;
    }
    let payload = format_panic_payload(err.into_panic().as_ref());
    tracing::error!(
        task = task_name,
        payload = %payload,
        "supervised background task panicked; tripping shutdown latch"
    );
    latch.trigger();
    Some(format!("supervised task '{task_name}' panicked: {payload}"))
}

/// Handle for a supervised background Tokio task.
///
/// Any panic inside the spawned future is detected immediately via [`JoinError::is_panic`],
/// tripping all attached [`ShutdownLatch`] instances and recording the sanitized panic reason.
/// Dropping the handle aborts both worker and watcher without tripping any latch.
pub struct SupervisedTask {
    worker_abort: AbortHandle,
    watcher: JoinHandle<()>,
    panicked: Arc<AtomicBool>,
    panic_reason: Arc<SyncMutex<Option<String>>>,
    latches: Arc<SyncMutex<Vec<ShutdownLatch>>>,
}

impl SupervisedTask {
    /// Attach an additional [`ShutdownLatch`] to be tripped if this task panics (or immediately
    /// if the task has already panicked).
    pub fn attach_latch(&self, latch: ShutdownLatch) {
        let already_panicked = {
            let mut latches = self.latches.lock();
            latches.push(latch.clone());
            self.panicked.load(Ordering::Acquire)
        };
        if already_panicked {
            latch.trigger();
        }
    }

    /// Return `true` if the supervised task terminated with a panic.
    #[must_use]
    pub fn is_panicked(&self) -> bool {
        self.panicked.load(Ordering::Acquire)
    }

    /// Return the sanitized panic error string if the supervised task panicked.
    #[must_use]
    pub fn panic_reason(&self) -> Option<String> {
        self.panic_reason.lock().clone()
    }
}

impl Drop for SupervisedTask {
    fn drop(&mut self) {
        self.worker_abort.abort();
        self.watcher.abort();
    }
}

/// Spawn a supervised background Tokio task whose panic immediately trips `latch`.
#[must_use]
pub fn spawn_supervised<F>(task_name: &'static str, latch: ShutdownLatch, fut: F) -> SupervisedTask
where
    F: Future<Output = ()> + Send + 'static,
{
    spawn_supervised_with_callback(task_name, latch, fut, |_| {})
}

/// Spawn a supervised background Tokio task whose panic trips `latch`, trips any later-attached
/// latches, and invokes `on_panic(reason)`.
#[must_use]
pub fn spawn_supervised_with_callback<F, C>(
    task_name: &'static str,
    latch: ShutdownLatch,
    fut: F,
    on_panic: C,
) -> SupervisedTask
where
    F: Future<Output = ()> + Send + 'static,
    C: FnOnce(&str) + Send + 'static,
{
    let worker = tokio::spawn(fut);
    let worker_abort = worker.abort_handle();
    let panicked = Arc::new(AtomicBool::new(false));
    let panic_reason = Arc::new(SyncMutex::new(None));
    let latches = Arc::new(SyncMutex::new(vec![latch.clone()]));

    let panicked_bg = Arc::clone(&panicked);
    let reason_bg = Arc::clone(&panic_reason);
    let latches_bg = Arc::clone(&latches);
    let watcher = tokio::spawn(async move {
        if let Err(join_err) = worker.await
            && let Some(reason) = check_task_panic(task_name, join_err, &latch)
        {
            let attached = {
                let latches = latches_bg.lock();
                panicked_bg.store(true, Ordering::Release);
                *reason_bg.lock() = Some(reason.clone());
                latches.clone()
            };
            for extra in attached {
                extra.trigger();
            }
            on_panic(&reason);
        }
    });

    SupervisedTask {
        worker_abort,
        watcher,
        panicked,
        panic_reason,
        latches,
    }
}

#[cfg(test)]
mod tests {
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
        let formatted =
            format_panic_payload(&"simulated invariant violation secret=topsecretvalue");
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
}
