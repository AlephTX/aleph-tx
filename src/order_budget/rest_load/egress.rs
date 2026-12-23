//! Optional same-host diagnostics. Loss must never stall a trading request.
//! Wire format and independent process attribution: scripts/pair_basis_egress.py.
#[repr(u8)]
#[derive(Clone, Copy)]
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

#[cfg(all(
    any(target_os = "linux", target_os = "macos"),
    target_pointer_width = "64"
))]
mod transport {
    use super::Kind;
    use parking_lot::Mutex;
    use std::ffi::{c_int, c_long};
    use std::os::unix::net::UnixDatagram;
    use std::path::{Path, PathBuf};
    use std::sync::LazyLock;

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

    fn monotonic_ns() -> Option<u64> {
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

    pub(super) struct Sender {
        socket: UnixDatagram,
        path: PathBuf,
        // Serialize sequence allocation, monotonic clock sampling, and non-blocking
        // datagram emission so concurrent tasks cannot invert (seq, ns) order.
        sequence: Mutex<u64>,
    }

    pub(super) static SENDER: LazyLock<Option<Sender>> = LazyLock::new(|| {
        let path = std::env::var_os("ALEPH_E4_SOCKET")?;
        Sender::new(Path::new(&path))
    });

    impl Sender {
        fn new(path: &Path) -> Option<Self> {
            if !path.is_absolute() {
                return None;
            }
            let socket = UnixDatagram::unbound().ok()?;
            socket.set_nonblocking(true).ok()?;
            Some(Self {
                socket,
                path: path.to_owned(),
                sequence: Mutex::new(0),
            })
        }

        pub(super) fn send(&self, kind: Kind, weight: u32) {
            let mut guard = self.sequence.lock();
            let Some(ns) = monotonic_ns() else {
                return;
            };
            *guard += 1;
            let seq = *guard;
            let mut frame = [0u8; 25];
            frame[..4].copy_from_slice(b"AE41");
            frame[4..12].copy_from_slice(&seq.to_be_bytes());
            frame[12..20].copy_from_slice(&ns.to_be_bytes());
            frame[20] = kind as u8;
            frame[21..].copy_from_slice(&weight.to_be_bytes());
            let _ = self.socket.send_to(&frame, &self.path);
        }
    }

    #[cfg(test)]
    #[test]
    fn egress_drop_is_visible_on_reconnect_and_frame_has_no_payload() {
        use std::time::Duration;
        let path = PathBuf::from(format!("/tmp/aleph-e4-{}.sock", uuid::Uuid::new_v4()));
        assert!(Sender::new(Path::new("relative")).is_none());
        let sender = Sender::new(&path).expect("sender");
        sender.send(Kind::HlAction, 1);
        let reader = UnixDatagram::bind(&path).expect("receiver");
        reader
            .set_read_timeout(Some(Duration::from_secs(1)))
            .expect("timeout");
        sender.send(Kind::ArcusBound, 40);
        let mut buf = [0u8; 26];
        let size = reader.recv(&mut buf);
        std::fs::remove_file(path).expect("cleanup");
        assert_eq!(size.expect("one frame"), 25);
        assert_eq!(&buf[..4], b"AE41");
        assert_eq!(&buf[4..12], &2_u64.to_be_bytes());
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
                        sender.send(Kind::HlRead, 2);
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

pub(super) fn emit(kind: Kind, weight: u32) {
    #[cfg(all(
        any(target_os = "linux", target_os = "macos"),
        target_pointer_width = "64"
    ))]
    if let Some(sender) = transport::SENDER.as_ref() {
        sender.send(kind, weight);
    }
    #[cfg(not(all(
        any(target_os = "linux", target_os = "macos"),
        target_pointer_width = "64"
    )))]
    let _ = (kind, weight);
}
