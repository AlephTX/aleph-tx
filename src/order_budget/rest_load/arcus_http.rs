//! Optional physical response diagnostics. A token lives on the stack of
//! exactly one request. A timeout, disconnect or cancelled future with no
//! response headers cannot produce a status or borrow a later retry's stamp.
use super::egress::{self, Attempt};
mod witness;

#[repr(u8)]
#[derive(Clone, Copy)]
enum Endpoint {
    Placement = 1,
    OrderLookup = 2,
    OtherRead = 3,
    OtherAction = 4,
    Pool = 5,
}

#[derive(Default)]
pub(crate) struct ArcusHttp(Option<(Attempt, Endpoint)>, Option<witness::Request>);

pub(crate) struct Placement(Attempt);

impl Placement {
    // The adapter calls this only after validating the successful response
    // against the signed request, never at the sight of a 2xx header alone.
    pub(crate) fn confirm(self, address: &str, index: u8, oid: &str) {
        super::stop_order::confirm_arcus_receipt(self.0, (address, index, oid));
    }
}

impl ArcusHttp {
    pub(crate) fn read(request: &reqwest::Request, weight: u32, paged: bool) -> Self {
        if request.url().scheme() == "https" {
            super::observe(0, weight);
        } else if !test_transport() {
            return Self::default();
        }
        let (kind, weight) = super::classify_arcus_read(weight, paged);
        let attempt = egress::send(kind, weight);
        if request.method() != reqwest::Method::GET {
            return Self::default();
        }
        let endpoint = match request.url().path() {
            "/v1/rateLimit" => Endpoint::Pool,
            path if path
                .strip_prefix("/v1/order/")
                .is_some_and(|id| !id.is_empty() && !id.contains('/')) =>
            {
                Endpoint::OrderLookup
            }
            _ => Endpoint::OtherRead,
        };
        let witness = attempt.and_then(|a| witness::Request::observe(a, request, || false));
        Self(attempt.map(|a| (a, endpoint)), witness)
    }

    pub(crate) fn post(https: bool, path: &str) -> Self {
        if https || test_transport() {
            super::arcus_action(path)
        } else {
            Self::default()
        }
    }

    pub(super) fn action(attempt: Option<Attempt>, path: &str) -> Self {
        let endpoint = if path == "/v1/placeOrder" {
            Endpoint::Placement
        } else {
            Endpoint::OtherAction
        };
        Self(attempt.map(|a| (a, endpoint)), None)
    }

    pub(crate) async fn send(
        &mut self,
        builder: reqwest::RequestBuilder,
        reduce_ioc: impl FnOnce() -> bool,
    ) -> reqwest::Result<reqwest::Response> {
        let Some((attempt, _)) = self.0 else {
            return builder.send().await;
        };
        let (client, request) = builder.build_split();
        let request = request?;
        self.1 = witness::Request::observe(attempt, &request, reduce_ioc);
        client.execute(request).await
    }

    /// Consume before decoding the body or applying error_for_status. No
    /// matching on transport errors, response text or engine messages.
    pub(crate) fn received(self, response: &reqwest::Response) -> Option<Placement> {
        // Sample the header boundary once, before either channel can send.
        let observed = self.0.and_then(|_| egress::monotonic_ns());
        // Latch the physical header before any body decoding or cache await.
        // Neither a failed AE41 send nor disabled diagnostics can suppress it.
        if response.status() == reqwest::StatusCode::TOO_MANY_REQUESTS {
            super::stop_order::arcus_limited();
        }
        let (attempt, endpoint) = self.0?;
        let ns = observed.filter(|&ns| ns >= attempt.ns)?;
        let placement = self
            .1
            .and_then(|witness| witness.received(attempt, ns, response));
        let status = response.status().as_u16();
        if !(100..=599).contains(&status) {
            return None;
        }
        #[cfg(all(
            any(target_os = "linux", target_os = "macos"),
            target_pointer_width = "64"
        ))]
        transport::send(attempt, endpoint, status, ns);
        #[cfg(not(all(
            any(target_os = "linux", target_os = "macos"),
            target_pointer_width = "64"
        )))]
        let _ = (attempt, endpoint);
        placement
    }
}

fn test_transport() -> bool {
    #[cfg(all(
        test,
        any(target_os = "linux", target_os = "macos"),
        target_pointer_width = "64"
    ))]
    return transport::TEST_HTTP.try_with(|_| true).unwrap_or(false);
    #[cfg(not(all(
        test,
        any(target_os = "linux", target_os = "macos"),
        target_pointer_width = "64"
    )))]
    false
}

#[cfg(all(
    test,
    any(target_os = "linux", target_os = "macos"),
    target_pointer_width = "64"
))]
pub(crate) use transport::{with_test_http, with_test_witness};

#[cfg(all(
    any(target_os = "linux", target_os = "macos"),
    target_pointer_width = "64"
))]
mod transport {
    use super::*;
    use std::os::unix::net::UnixDatagram;
    #[cfg(test)]
    use std::path::Path;
    use std::path::{Component, PathBuf};
    use std::sync::LazyLock;

    pub(super) struct Channel {
        socket: UnixDatagram,
        path: PathBuf,
    }

    impl Channel {
        fn new(path: PathBuf, others: &[PathBuf]) -> Option<Self> {
            if !path.is_absolute()
                || path.components().any(|c| c == Component::ParentDir)
                || others.contains(&path)
            {
                return None;
            }
            let socket = UnixDatagram::unbound().ok()?;
            socket.set_nonblocking(true).ok()?;
            Some(Self { socket, path })
        }
    }

    #[test]
    fn e4_http_channel_refuses_relative_or_shared_destinations() {
        let other = PathBuf::from("/tmp/e4-meter");
        for path in [
            "relative",
            "/tmp/../tmp/e4-meter",
            "/tmp/./e4-meter",
            "/tmp/e4-meter",
        ] {
            assert!(Channel::new(PathBuf::from(path), std::slice::from_ref(&other)).is_none());
        }
    }

    static HTTP: LazyLock<Option<Channel>> = LazyLock::new(|| {
        let path = PathBuf::from(std::env::var_os("ALEPH_E4_HTTP_SOCKET")?);
        let others = [
            "ALEPH_E4_SOCKET",
            "ALEPH_E4_ORDER_SOCKET",
            "ALEPH_E4_BOUNDARY_SOCKET",
        ]
        .into_iter()
        .filter_map(std::env::var_os)
        .map(PathBuf::from)
        .collect::<Vec<_>>();
        Channel::new(path, &others)
    });

    static WITNESS: LazyLock<Option<Channel>> = LazyLock::new(|| {
        let path = PathBuf::from(std::env::var_os("ALEPH_E4_WITNESS_SOCKET")?);
        let others = [
            "ALEPH_E4_SOCKET",
            "ALEPH_E4_ORDER_SOCKET",
            "ALEPH_E4_BOUNDARY_SOCKET",
            "ALEPH_E4_HTTP_SOCKET",
        ]
        .into_iter()
        .filter_map(std::env::var_os)
        .map(PathBuf::from)
        .collect::<Vec<_>>();
        Channel::new(path, &others)
    });

    #[cfg(test)]
    tokio::task_local! { pub(super) static TEST_HTTP: Channel; }

    #[cfg(test)]
    tokio::task_local! { static TEST_WITNESS: Channel; }

    #[cfg(test)]
    pub(crate) async fn with_test_witness<F: Future>(path: &Path, run: F) -> F::Output {
        TEST_WITNESS
            .scope(Channel::new(path.to_owned(), &[]).unwrap(), run)
            .await
    }

    pub(super) fn witness_enabled() -> bool {
        #[cfg(test)]
        if TEST_WITNESS.try_with(|_| ()).is_ok() {
            return true;
        }
        WITNESS.is_some()
    }

    pub(super) fn send_witness(frame: &[u8; 44]) {
        let emit = |channel: &Channel| {
            let _ = channel.socket.send_to(frame, &channel.path);
        };
        #[cfg(test)]
        if TEST_WITNESS.try_with(emit).is_ok() {
            return;
        }
        if let Some(channel) = WITNESS.as_ref() {
            emit(channel);
        }
    }

    #[cfg(test)]
    pub(crate) async fn with_test_http<F: Future>(
        attempts: &Path,
        events: &Path,
        path: &Path,
        run: F,
    ) -> F::Output {
        let channel =
            Channel::new(path.to_owned(), &[attempts.to_owned(), events.to_owned()]).unwrap();
        TEST_HTTP
            .scope(channel, egress::with_test_sender(attempts, events, run))
            .await
    }

    pub(super) fn send(attempt: Attempt, endpoint: Endpoint, status: u16, ns: u64) {
        // Network order !4sQQQBBH. Independent nonblocking fd, no AE41
        // lock, sequence, or failure charge. The receiver needs actual bytes.
        let emit = |channel: &Channel| {
            let mut frame = [0u8; 32];
            frame[..4].copy_from_slice(b"AE46");
            frame[4..12].copy_from_slice(&attempt.seq.to_be_bytes());
            frame[12..20].copy_from_slice(&attempt.ns.to_be_bytes());
            frame[20..28].copy_from_slice(&ns.to_be_bytes());
            frame[28] = attempt.kind as u8;
            frame[29] = endpoint as u8;
            frame[30..].copy_from_slice(&status.to_be_bytes());
            let _ = channel.socket.send_to(&frame, &channel.path);
        };
        #[cfg(test)]
        if TEST_HTTP.try_with(emit).is_ok() {
            return;
        }
        if let Some(channel) = HTTP.as_ref() {
            emit(channel);
        }
    }
}
