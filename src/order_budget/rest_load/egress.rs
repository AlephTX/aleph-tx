//! Optional same-host diagnostics. Loss must never stall a trading request.
//! Wire format and independent process attribution: scripts/pair_basis_egress.py.
#[repr(u8)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    HlRead = 1,
    HlAction = 2,
    HlUnknown = 3,
    ArcusRead = 4,
    ArcusBound = 5,
    ArcusAction = 6,
    ArcusUnknown = 7,
    ArcusOrderPool = 12,
    ArcusCancelPool = 13,
    ArcusCancelAllPool = 14,
    ArcusSchedulePool = 15,
}

#[derive(Clone, Copy)]
pub(super) struct Attempt {
    pub seq: u64,
    pub ns: u64,
    pub kind: Kind,
}

struct Producer {
    stop: std::sync::mpsc::Sender<bool>,
    worker: Option<std::thread::JoinHandle<()>>,
}

impl Drop for Producer {
    fn drop(&mut self) {
        // The process entry point owns this guard *outside* the trading runtime.
        // Only at process teardown do we wait for the non-blocking final send.
        let _ = self.stop.send(!std::thread::panicking());
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

/// Hold outside the runtime so a final AE45 cannot precede background requests.
/// An absent channel or failed worker leaves no usable boundary evidence.
#[must_use = "retain the producer guard until after all request tasks have stopped"]
pub fn start_e4_producer() -> Option<impl Drop> {
    #[cfg(all(
        any(target_os = "linux", target_os = "macos"),
        target_pointer_width = "64"
    ))]
    {
        transport::start_producer()
    }
    #[cfg(not(all(
        any(target_os = "linux", target_os = "macos"),
        target_pointer_width = "64"
    )))]
    {
        None::<Producer>
    }
}

#[cfg(all(
    any(target_os = "linux", target_os = "macos"),
    target_pointer_width = "64"
))]
mod transport {
    use super::{Attempt, Kind, Producer};
    use parking_lot::Mutex;
    use std::ffi::{c_int, c_long};
    use std::os::unix::net::UnixDatagram;
    use std::path::{Component, Path, PathBuf};
    use std::sync::{LazyLock, OnceLock, mpsc};
    use std::time::Duration;

    #[cfg(target_os = "linux")]
    const CLOCK_MONOTONIC: c_int = 1;
    #[cfg(target_os = "macos")]
    const CLOCK_MONOTONIC: c_int = 6;

    #[repr(C)]
    struct Timespec {
        tv_sec: c_long,
        tv_nsec: c_long,
    }

    unsafe extern "C" {
        fn clock_gettime(clk_id: c_int, tp: *mut Timespec) -> c_int;
    }

    pub(super) fn monotonic_ns() -> Option<u64> {
        let mut ts = Timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: `ts` is writable and properly aligned for the duration of the FFI call.
        if unsafe { clock_gettime(CLOCK_MONOTONIC, &mut ts) } != 0 {
            return None;
        }
        let sec = u64::try_from(ts.tv_sec).ok()?;
        let nsec = u64::try_from(ts.tv_nsec).ok()?;
        sec.checked_mul(1_000_000_000)?.checked_add(nsec)
    }

    #[derive(Default)]
    struct Counters {
        last_seq: u64,
        failures: u64,
    }

    pub(super) struct Sender {
        socket: UnixDatagram,
        path: PathBuf,
        order_path: Option<PathBuf>,
        // Serialize sequence allocation, monotonic clock sampling, and non-blocking
        // datagram emission so concurrent tasks cannot invert (seq, ns) order.
        counters: Mutex<Counters>,
    }

    fn valid_socket_path(path: &Path) -> bool {
        path.is_absolute() && !path.components().any(|c| c == Component::ParentDir)
    }

    static SENDER: LazyLock<Option<Sender>> = LazyLock::new(|| {
        let path = std::env::var_os("ALEPH_E4_SOCKET")?;
        let mut sender = Sender::new(Path::new(&path))?;
        sender.order_path = std::env::var_os("ALEPH_E4_ORDER_SOCKET")
            .map(PathBuf::from)
            .filter(|p| valid_socket_path(p) && p != &sender.path);
        Some(sender)
    });

    pub(super) fn start_producer() -> Option<Producer> {
        static STARTED: OnceLock<()> = OnceLock::new();
        let path = PathBuf::from(std::env::var_os("ALEPH_E4_BOUNDARY_SOCKET")?);
        let sender = SENDER.as_ref()?;
        if !sender.distinct_boundary(&path) {
            return None;
        }
        STARTED.set(()).ok()?;
        broadcast(Duration::from_secs(1), move |phase| {
            sender.send_boundary(&path, phase)
        })
    }

    fn broadcast(period: Duration, emit: impl Fn(u8) + Send + 'static) -> Option<Producer> {
        let (stop, rx) = mpsc::channel();
        emit(1);
        let worker = std::thread::Builder::new()
            .name("e4-snapshot".into())
            .spawn(move || {
                loop {
                    match rx.recv_timeout(period) {
                        Err(mpsc::RecvTimeoutError::Timeout) => emit(1),
                        Ok(true) => {
                            emit(2);
                            break;
                        }
                        _ => break,
                    }
                }
            })
            .ok()?;
        Some(Producer {
            stop,
            worker: Some(worker),
        })
    }

    #[cfg(test)]
    tokio::task_local! { static TEST_SENDER: Sender; }

    #[cfg(test)]
    pub(crate) async fn with_test_sender<F: Future>(
        attempts: &Path,
        events: &Path,
        run: F,
    ) -> F::Output {
        let mut sender = Sender::new(attempts).expect("local meter");
        sender.order_path = Some(events.to_owned());
        TEST_SENDER.scope(sender, run).await
    }

    pub(super) fn with_sender<T>(f: impl Fn(&Sender) -> T) -> Option<T> {
        #[cfg(test)]
        if let Ok(result) = TEST_SENDER.try_with(&f) {
            return Some(result);
        }
        SENDER.as_ref().map(f)
    }

    impl Sender {
        fn new(path: &Path) -> Option<Self> {
            if !valid_socket_path(path) {
                return None;
            }
            let socket = UnixDatagram::unbound().ok()?;
            socket.set_nonblocking(true).ok()?;
            Some(Self {
                socket,
                path: path.to_owned(),
                order_path: None,
                counters: Mutex::default(),
            })
        }

        pub(super) fn send(&self, kind: Kind, weight: u32) -> Option<Attempt> {
            let mut counters = self.counters.lock();
            let result = counters.last_seq.checked_add(1).and_then(|seq| {
                counters.last_seq = seq;
                self.try_send(seq, kind, weight)
            });
            if result.is_none() {
                counters.failures = counters.failures.saturating_add(1);
            }
            result
        }

        fn try_send(&self, seq: u64, kind: Kind, weight: u32) -> Option<Attempt> {
            let ns = monotonic_ns()?;
            let mut frame = [0u8; 25];
            frame[..4].copy_from_slice(b"AE41");
            frame[4..12].copy_from_slice(&seq.to_be_bytes());
            frame[12..20].copy_from_slice(&ns.to_be_bytes());
            frame[20] = kind as u8;
            frame[21..].copy_from_slice(&weight.to_be_bytes());
            let size = self.socket.send_to(&frame, &self.path).ok()?;
            (size == frame.len()).then_some(Attempt { seq, ns, kind })
        }

        fn distinct_boundary(&self, path: &Path) -> bool {
            valid_socket_path(path) && path != self.path && self.order_path.as_deref() != Some(path)
        }

        fn send_boundary(&self, path: &Path, phase: u8) {
            let (ns, last_seq, failures) = {
                let counters = self.counters.lock();
                let Some(ns) = monotonic_ns() else { return };
                (ns, counters.last_seq, counters.failures)
            };
            // Rust emits no history attempts (codes 8/10) or AE42 receipts.
            // Pending is therefore zero. Unknown and bounded requests remain
            // blocked by the AE41 classifier, irrespective of these counters.
            let mut frame = [0u8; 37];
            frame[..4].copy_from_slice(b"AE45");
            frame[4] = phase;
            frame[5..13].copy_from_slice(&ns.to_be_bytes());
            frame[13..21].copy_from_slice(&last_seq.to_be_bytes());
            frame[21..29].copy_from_slice(&failures.to_be_bytes());
            // No AE41 sequence credit or failure charge for a lost heartbeat.
            // The receiver must observe the actual opening and closing frames.
            let _ = self.socket.send_to(&frame, path);
        }

        pub(super) fn orders_enabled(&self) -> bool {
            self.order_path.is_some()
        }

        pub(super) fn send_order_event(&self, frame: &[u8]) -> bool {
            self.order_path
                .as_ref()
                .is_some_and(|path| self.socket.send_to(frame, path).ok() == Some(frame.len()))
        }
    }

    #[cfg(test)]
    #[test]
    fn e4_producer_idle_snapshots_and_exit_cover_failed_and_successful_attempts() {
        use std::sync::Arc;

        let path = PathBuf::from(format!("/tmp/aleph-e4-{}.sock", uuid::Uuid::new_v4()));
        let boundary = path.with_extension("boundary");
        let mut meter = Sender::new(&path).unwrap();
        meter.order_path = Some(path.with_extension("events"));
        assert!(!meter.distinct_boundary(&path));
        assert!(!meter.distinct_boundary(Path::new("relative")));
        assert!(!meter.distinct_boundary(Path::new("/tmp/../tmp/e4.boundary")));
        assert!(Sender::new(Path::new("/tmp/../tmp/e4.sock")).is_none());
        assert!(!meter.distinct_boundary(&path.with_extension("events")));
        assert!(meter.distinct_boundary(&boundary));
        // A dropped boundary itself never consumes an AE41 seq or failure.
        meter.send_boundary(&boundary, 1);
        let receiver = UnixDatagram::bind(&boundary).unwrap();
        receiver
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let meter = Arc::new(meter);
        let mut last = 0;
        let mut receive = || {
            let mut buf = [0; 38];
            assert_eq!(receiver.recv(&mut buf).unwrap(), 37);
            assert_eq!(&buf[..4], b"AE45");
            let value = |i: usize| u64::from_be_bytes(buf[i..i + 8].try_into().unwrap());
            let ns = value(5);
            assert!(ns >= last && ns > 0 && ns <= monotonic_ns().unwrap());
            last = ns;
            (buf[4], value(13), value(21), value(29))
        };
        let producer = broadcast(Duration::from_millis(100), {
            let meter = meter.clone();
            let boundary = boundary.clone();
            move |phase| meter.send_boundary(&boundary, phase)
        })
        .unwrap();
        assert_eq!(receive(), (1, 0, 0, 0));
        assert_eq!(receive(), (1, 0, 0, 0));
        assert!(meter.send(Kind::HlRead, 2).is_none());
        let _requests = UnixDatagram::bind(&path).unwrap();
        assert_eq!(meter.send(Kind::ArcusRead, 3).unwrap().seq, 2);
        drop(producer);
        loop {
            match receive() {
                (2, 2, 1, 0) => break,
                (1, 0, 0, 0) | (1, 1..=2, 1, 0) => (),
                other => panic!("inconsistent producer snapshot {other:?}"),
            }
        }
        receiver.set_nonblocking(true).unwrap();
        assert_eq!(
            receiver.recv(&mut [0; 38]).unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
        std::fs::remove_file(path).unwrap();
        std::fs::remove_file(boundary).unwrap();
    }

    #[cfg(test)]
    #[test]
    fn egress_drop_is_visible_on_reconnect_and_frame_has_no_payload() {
        use std::time::Duration;
        let path = PathBuf::from(format!("/tmp/aleph-e4-{}.sock", uuid::Uuid::new_v4()));
        assert!(Sender::new(Path::new("relative")).is_none());
        let sender = Sender::new(&path).expect("sender");
        assert!(sender.send(Kind::HlAction, 1).is_none());
        let reader = UnixDatagram::bind(&path).expect("receiver");
        reader
            .set_read_timeout(Some(Duration::from_secs(1)))
            .expect("timeout");
        let stamp = sender.send(Kind::ArcusBound, 40).expect("sent");
        let mut buf = [0u8; 26];
        let size = reader.recv(&mut buf);
        std::fs::remove_file(path).expect("cleanup");
        assert_eq!(size.expect("one frame"), 25);
        assert_eq!(&buf[..4], b"AE41");
        assert_eq!(&buf[4..12], &2_u64.to_be_bytes());
        assert_eq!(&buf[4..12], &stamp.seq.to_be_bytes());
        assert_eq!(&buf[12..20], &stamp.ns.to_be_bytes());
        assert_ne!(&buf[12..20], &[0; 8]);
        assert_eq!(&buf[20..25], &[5, 0, 0, 0, 40]);
    }

    #[cfg(test)]
    #[test]
    fn concurrent_egress_senders_preserve_monotonic_sequence_and_timestamp() {
        use std::sync::Arc;
        use std::time::Duration;
        let path = PathBuf::from(format!("/tmp/aleph-e4-conc-{}.sock", uuid::Uuid::new_v4()));
        let reader = UnixDatagram::bind(&path).expect("receiver");
        reader
            .set_read_timeout(Some(Duration::from_secs(2)))
            .expect("timeout");
        let sender = Arc::new(Sender::new(&path).expect("sender"));
        let threads: Vec<_> = (0..4)
            .map(|_| {
                let sender = Arc::clone(&sender);
                std::thread::spawn(move || {
                    for _ in 0..16 {
                        let _ = sender.send(Kind::HlRead, 2);
                    }
                })
            })
            .collect();
        for handle in threads {
            handle.join().expect("sender thread");
        }
        let mut last_seq = 0u64;
        let mut last_ns = 0u64;
        let mut received = 0usize;
        let mut buf = [0u8; 26];
        while let Ok(size) = reader.recv(&mut buf) {
            assert_eq!(size, 25);
            assert_eq!(&buf[..4], b"AE41");
            let seq = u64::from_be_bytes(buf[4..12].try_into().unwrap());
            let ns = u64::from_be_bytes(buf[12..20].try_into().unwrap());
            assert!(seq > last_seq, "out-of-order seq {seq} <= {last_seq}");
            assert!(ns >= last_ns, "timestamp regression {ns} < {last_ns}");
            last_seq = seq;
            last_ns = ns;
            received += 1;
            if received == 64 {
                break;
            }
        }
        std::fs::remove_file(path).expect("cleanup");
        assert!(received > 0);
    }
}

#[cfg(all(
    test,
    any(target_os = "linux", target_os = "macos"),
    target_pointer_width = "64"
))]
pub(crate) use transport::with_test_sender;

#[cfg(all(
    any(target_os = "linux", target_os = "macos"),
    target_pointer_width = "64"
))]
pub(super) fn send(kind: Kind, weight: u32) -> Option<Attempt> {
    transport::with_sender(|s| s.send(kind, weight))?
}

#[cfg(not(all(
    any(target_os = "linux", target_os = "macos"),
    target_pointer_width = "64"
)))]
pub(super) fn send(_: Kind, _: u32) -> Option<Attempt> {
    None
}

pub(super) fn emit(kind: Kind, weight: u32) {
    let _ = send(kind, weight);
}

pub(super) fn orders_enabled() -> bool {
    #[cfg(all(
        any(target_os = "linux", target_os = "macos"),
        target_pointer_width = "64"
    ))]
    return transport::with_sender(transport::Sender::orders_enabled).unwrap_or(false);
    #[cfg(not(all(
        any(target_os = "linux", target_os = "macos"),
        target_pointer_width = "64"
    )))]
    false
}

pub(super) fn send_order_event(frame: &[u8]) -> bool {
    #[cfg(all(
        any(target_os = "linux", target_os = "macos"),
        target_pointer_width = "64"
    ))]
    return transport::with_sender(|s| s.send_order_event(frame)).unwrap_or(false);
    #[cfg(not(all(
        any(target_os = "linux", target_os = "macos"),
        target_pointer_width = "64"
    )))]
    {
        let _ = frame;
        false
    }
}

pub(super) fn monotonic_ns() -> Option<u64> {
    #[cfg(all(
        any(target_os = "linux", target_os = "macos"),
        target_pointer_width = "64"
    ))]
    return transport::monotonic_ns();
    #[cfg(not(all(
        any(target_os = "linux", target_os = "macos"),
        target_pointer_width = "64"
    )))]
    None
}
