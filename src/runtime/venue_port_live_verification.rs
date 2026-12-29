//! Coalesce authoritative, post-write account reads without using the trading TTL cache.

use super::super::{VenuePort, looks_like_transient_outage, outage_backoff_ms, verification_error};
use crate::strategy::basis_core::NormalizedLegBook;
use anyhow::{Result, bail, ensure};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const REST_BOOK_BACKOFF_CAP_MS: u64 = 15_000;
const REST_BOOK_QUIET_DECAY: Duration = Duration::from_secs(60);
const REST_BOOK_BURST_TOKENS: f64 = 12.0;
const REST_BOOK_REFILL_PER_SEC: f64 = 2.0;
const CONTROL_RATE_BUDGET_RETRY_DELAY: Duration = Duration::from_millis(200);
const CONTROL_RATE_BUDGET_MAX_RETRIES: usize = 10;

pub(crate) const REST_BOOK_RATE_BUDGET_ERR: &str = "REST book fallback cooling down (rate budget)";

pub(super) static SHARED_REST_BOOK_GUARD: RestBookFallbackGuard = RestBookFallbackGuard::new();

/// Fetch a book for non-hot-path control operations (`--portfolio-preflight`,
/// `--portfolio-flatten-once`, graceful shutdown flatten), pacing cleanly past local
/// [`RestBookFallbackGuard`] rate-budget throttles without ever bypassing real endpoint outage
/// cooldowns (5xx / 429 / in-flight probes).
pub(crate) async fn fetch_book_paced_with_clock<V: VenuePort + ?Sized>(
    port: &V,
    mut sample_now: impl FnMut() -> u64,
) -> Result<NormalizedLegBook> {
    for attempt in 0..=CONTROL_RATE_BUDGET_MAX_RETRIES {
        let now_ms = sample_now();
        match port.fetch_book(now_ms).await {
            Ok(book) => return Ok(book),
            Err(err)
                if attempt < CONTROL_RATE_BUDGET_MAX_RETRIES
                    && format!("{err:#}").contains(REST_BOOK_RATE_BUDGET_ERR) =>
            {
                tokio::time::sleep(CONTROL_RATE_BUDGET_RETRY_DELAY).await;
            }
            Err(err) => return Err(err),
        }
    }
    unreachable!("loop returns on final attempt")
}

fn is_rest_book_outage_error(err: &anyhow::Error) -> bool {
    if let Some(http) = err.downcast_ref::<reqwest::Error>() {
        if let Some(status) = http.status() {
            return status == reqwest::StatusCode::TOO_MANY_REQUESTS
                || status == reqwest::StatusCode::REQUEST_TIMEOUT
                || status.is_server_error();
        }
        return http.is_timeout() || http.is_connect() || http.is_request() || http.is_body();
    }
    looks_like_transient_outage(&format!("{err:#}"))
}

struct RestBookBackoff {
    consecutive_failures: u32,
    cooldown_until: Option<Instant>,
    last_failure_at: Option<Instant>,
    probe_in_flight: bool,
    tokens: f64,
    tokens_updated_at: Instant,
}

impl RestBookBackoff {
    fn new(now: Instant) -> Self {
        Self {
            consecutive_failures: 0,
            cooldown_until: None,
            last_failure_at: None,
            probe_in_flight: false,
            tokens: REST_BOOK_BURST_TOKENS,
            tokens_updated_at: now,
        }
    }

    fn refill(&mut self, now: Instant) {
        let elapsed = now.saturating_duration_since(self.tokens_updated_at);
        if !elapsed.is_zero() {
            self.tokens = (self.tokens + elapsed.as_secs_f64() * REST_BOOK_REFILL_PER_SEC)
                .min(REST_BOOK_BURST_TOKENS);
            self.tokens_updated_at = now;
        }
    }

    fn decay_stale_failures(&mut self, now: Instant) {
        if !self.probe_in_flight
            && self
                .last_failure_at
                .is_some_and(|prev| now.saturating_duration_since(prev) >= REST_BOOK_QUIET_DECAY)
        {
            self.consecutive_failures = 0;
            self.cooldown_until = None;
            self.last_failure_at = None;
        }
    }
}

/// Shared endpoint-level circuit breaker and token bucket for public REST `fetch_book` fallbacks
/// when SHM is unavailable (e.g. feeder reconnecting during or after a Hyperliquid 502/429 outage).
///
/// Prevents `N` portfolio slots from blasting unthrottled REST book requests per tick into a
/// degraded or recovering endpoint and exhausting the IP rate-limit bucket needed by
/// reconciliation, cancels, and execution. Never runs on the SHM hit path.
pub(super) struct RestBookFallbackGuard {
    endpoints: Mutex<BTreeMap<String, RestBookBackoff>>,
}

struct ProbeInFlightGuard<'a> {
    guard: &'a RestBookFallbackGuard,
    endpoint: String,
    armed: bool,
}

impl Drop for ProbeInFlightGuard<'_> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let now = Instant::now();
        let mut map = self
            .guard
            .endpoints
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = map.get_mut(&self.endpoint) {
            entry.probe_in_flight = false;
            entry.decay_stale_failures(now);
            entry.consecutive_failures = entry.consecutive_failures.saturating_add(1);
            let bo_ms = outage_backoff_ms(entry.consecutive_failures).min(REST_BOOK_BACKOFF_CAP_MS);
            entry.cooldown_until = Some(now + Duration::from_millis(bo_ms));
            entry.last_failure_at = Some(now);
        }
    }
}

impl RestBookFallbackGuard {
    pub(super) const fn new() -> Self {
        Self {
            endpoints: Mutex::new(BTreeMap::new()),
        }
    }

    pub(super) async fn fetch_book<T, F, Fut>(&self, endpoint: &str, fetch: F) -> Result<T>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<T>>,
    {
        let now = Instant::now();
        let mut acquired_probe = false;
        {
            let mut map = self.endpoints.lock().unwrap_or_else(|e| e.into_inner());
            let entry = map
                .entry(endpoint.to_owned())
                .or_insert_with(|| RestBookBackoff::new(now));
            entry.refill(now);
            entry.decay_stale_failures(now);
            if entry.probe_in_flight {
                bail!("REST book fallback cooling down (probe in flight)");
            }
            if let Some(until) = entry.cooldown_until
                && now < until
            {
                let rem_ms = until.saturating_duration_since(now).as_millis();
                bail!("REST book fallback cooling down ({rem_ms}ms remaining)");
            }
            if entry.tokens < 1.0 {
                bail!("{REST_BOOK_RATE_BUDGET_ERR}");
            }
            entry.tokens -= 1.0;
            if entry.consecutive_failures > 0 {
                entry.probe_in_flight = true;
                acquired_probe = true;
            }
        }
        let mut drop_guard = ProbeInFlightGuard {
            guard: self,
            endpoint: endpoint.to_owned(),
            armed: acquired_probe,
        };
        let res = fetch().await;
        drop_guard.armed = false;
        let done_at = Instant::now();
        let mut map = self.endpoints.lock().unwrap_or_else(|e| e.into_inner());
        match res {
            Ok(val) => {
                if let Some(entry) = map.get_mut(endpoint) {
                    entry.refill(done_at);
                    entry.consecutive_failures = 0;
                    entry.cooldown_until = None;
                    entry.last_failure_at = None;
                    entry.probe_in_flight = false;
                    if entry.tokens >= REST_BOOK_BURST_TOKENS - 1e-9 {
                        map.remove(endpoint);
                    }
                }
                Ok(val)
            }
            Err(err) => {
                if is_rest_book_outage_error(&err) {
                    let entry = map
                        .entry(endpoint.to_owned())
                        .or_insert_with(|| RestBookBackoff::new(done_at));
                    entry.probe_in_flight = false;
                    entry.decay_stale_failures(done_at);
                    entry.consecutive_failures = entry.consecutive_failures.saturating_add(1);
                    let bo_ms =
                        outage_backoff_ms(entry.consecutive_failures).min(REST_BOOK_BACKOFF_CAP_MS);
                    entry.cooldown_until = Some(done_at + Duration::from_millis(bo_ms));
                    entry.last_failure_at = Some(done_at);
                } else if let Some(entry) = map.get_mut(endpoint) {
                    entry.probe_in_flight = false;
                }
                Err(err)
            }
        }
    }
}

struct TtlEntry<T> {
    generation: u64,
    snapshot: Option<(Instant, Arc<T>)>,
    fetch_lock: Arc<tokio::sync::Mutex<()>>,
}

impl<T> Default for TtlEntry<T> {
    fn default() -> Self {
        Self {
            generation: 0,
            snapshot: None,
            fetch_lock: Arc::new(tokio::sync::Mutex::new(())),
        }
    }
}

/// Per-key TTL snapshot cache with synchronous, non-blocking invalidation and generation fencing.
///
/// Network fetches serialize only per key (so distinct DEXs/accounts run concurrently) and never
/// hold the outer map mutex across `.await`, so `invalidate()` never stalls on a slow HTTP call
/// and an in-flight pre-order fetch can never repopulate the cache after invalidation.
pub(super) struct TtlAccountCache<K, T> {
    entries: Mutex<BTreeMap<K, TtlEntry<T>>>,
}

impl<K: Ord + Clone, T> TtlAccountCache<K, T> {
    pub(super) const fn new() -> Self {
        Self {
            entries: Mutex::new(BTreeMap::new()),
        }
    }

    pub(super) fn invalidate(&self, key: &K) {
        let mut g = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        let entry = g.entry(key.clone()).or_default();
        entry.generation = entry.generation.wrapping_add(1);
        entry.snapshot = None;
    }

    pub(super) async fn get_or_fetch(
        &self,
        key: K,
        ttl: Duration,
        fetch: impl Future<Output = Result<T>>,
    ) -> Result<Arc<T>> {
        let fetch_lock = {
            let mut g = self.entries.lock().unwrap_or_else(|e| e.into_inner());
            let entry = g.entry(key.clone()).or_default();
            if let Some((ts, snap)) = &entry.snapshot
                && ts.elapsed() < ttl
            {
                return Ok(Arc::clone(snap));
            }
            Arc::clone(&entry.fetch_lock)
        };
        let _guard = fetch_lock.lock().await;
        let gen_before = {
            let mut g = self.entries.lock().unwrap_or_else(|e| e.into_inner());
            let entry = g.entry(key.clone()).or_default();
            if let Some((ts, snap)) = &entry.snapshot
                && ts.elapsed() < ttl
            {
                return Ok(Arc::clone(snap));
            }
            entry.generation
        };
        let value = Arc::new(
            fetch
                .await
                .map_err(|err| anyhow::Error::msg(verification_error(&err)))?,
        );
        let mut g = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        let entry = g.entry(key).or_default();
        if entry.generation == gen_before {
            entry.snapshot = Some((Instant::now(), Arc::clone(&value)));
        }
        Ok(value)
    }

    #[cfg(test)]
    pub(super) fn seed_cached_arc(&self, key: K, snap: Arc<T>) {
        let mut g = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        let entry = g.entry(key).or_default();
        entry.snapshot = Some((Instant::now(), snap));
    }

    #[cfg(test)]
    pub(super) fn get_cached(&self, key: &K) -> Option<Arc<T>> {
        let g = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        g.get(key)
            .and_then(|entry| entry.snapshot.as_ref().map(|(_, s)| Arc::clone(s)))
    }
}

type RoundResult<T> = Result<(u64, Arc<T>), String>;
type RoundCell<T> = Arc<tokio::sync::Mutex<Option<RoundResult<T>>>>;

/// The latest verification round per scope, independent of the trading TTL caches.
/// Only waiters on the same key and fence share a read, even across failures.
pub(super) struct VerificationReads<K, T> {
    latest: Mutex<BTreeMap<K, (Instant, RoundCell<T>)>>,
}

impl<K: Ord, T> VerificationReads<K, T> {
    pub(super) const fn new() -> Self {
        Self {
            latest: Mutex::new(BTreeMap::new()),
        }
    }

    /// Peek only. A busy, interrupted, failed or superseded round is missing.
    /// Never create a cache entry or start the request on a miss.
    pub(super) fn completed(&self, key: &K, fence: Instant) -> Option<(u64, Arc<T>)> {
        let cell = {
            let latest = self.latest.lock().unwrap_or_else(|e| e.into_inner());
            let (current, cell) = latest.get(key)?;
            if *current != fence {
                return None;
            }
            Arc::clone(cell)
        };
        let result = cell.try_lock().ok()?;
        result.as_ref()?.as_ref().ok().cloned()
    }

    pub(super) async fn read(
        &self,
        key: K,
        now_ms: u64,
        fence: Instant,
        request: impl Future<Output = Result<T>>,
    ) -> Result<(u64, Arc<T>)> {
        ensure!(
            Instant::now() >= fence,
            "account verification fence is in the future"
        );
        let cell = {
            let mut latest = self.latest.lock().unwrap_or_else(|e| e.into_inner());
            let (current, slot) = latest.entry(key).or_insert_with(|| (fence, Arc::default()));
            ensure!(fence >= *current, "account verification round superseded");
            if fence > *current {
                *current = fence;
                *slot = Arc::default();
            }
            Arc::clone(slot)
        };
        let mut state = cell.lock().await;
        if let Some(previous) = &*state {
            return previous.clone().map_err(anyhow::Error::msg);
        }
        // Cancellation after the first poll must not turn a waiter into a retry.
        *state = Some(Err("account verification interrupted".into()));
        let result = request
            .await
            .map(|value| (now_ms, Arc::new(value)))
            .map_err(|err| verification_error(&err));
        *state = Some(result.clone());
        result.map_err(anyhow::Error::msg)
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use serde_json::Value;
    use std::time::Duration;
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

    /// Loopback-only exchange. No runtime files, proxy, live endpoints or private WebSockets.
    pub(in super::super) async fn mock_exchange(
        handler: impl Fn(&str, Value) -> Value + Send + 'static,
    ) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            loop {
                let (socket, _) = listener.accept().await.unwrap();
                let mut reader = BufReader::new(socket);
                let mut request = String::new();
                reader.read_line(&mut request).await.unwrap();
                let path = request
                    .split_whitespace()
                    .nth(1)
                    .unwrap()
                    .split('?')
                    .next()
                    .unwrap();
                let mut length = 0;
                loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).await.unwrap();
                    if line.trim().is_empty() {
                        break;
                    }
                    if let Some(raw) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        length = raw.trim().parse().unwrap();
                    }
                }
                let mut body = vec![0; length];
                reader.read_exact(&mut body).await.unwrap();
                let data = if body.is_empty() {
                    Value::Null
                } else {
                    serde_json::from_slice(&body).unwrap()
                };
                let reply = handler(path, data).to_string();
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                    reply.len()
                );
                reader
                    .get_mut()
                    .write_all(response.as_bytes())
                    .await
                    .unwrap();
            }
        });
        url
    }

    #[tokio::test]
    async fn pair_basis_verification_shares_retry_signals_without_upstream_text() {
        let cache = VerificationReads::<u8, u8>::new();
        for (i, (error, category)) in [
            (
                anyhow::anyhow!("HTTP 429 /synthetic").context("port"),
                "429",
            ),
            (anyhow::anyhow!("rate_limit /synthetic"), "429"),
            (anyhow::anyhow!("HTTP 502: /synthetic"), "502"),
            (anyhow::anyhow!("request timed out /synthetic"), "timeout"),
            (
                serde_json::from_str::<Value>("{").unwrap_err().into(),
                "JSON",
            ),
            (anyhow::anyhow!("/synthetic"), "failed"),
        ]
        .into_iter()
        .enumerate()
        {
            let key = i as u8;
            let fence = Instant::now();
            let first = cache
                .read(key, 1, fence, async { Err(error) })
                .await
                .unwrap_err();
            let shared = cache
                .read(key, 2, fence, async { panic!("unwanted retry") })
                .await
                .unwrap_err();
            assert_eq!(first.to_string(), shared.to_string());
            assert!(first.to_string().contains(category));
            assert!(!format!("{first:#}").contains("synthetic"));
        }
    }

    #[tokio::test]
    async fn pair_basis_late_response_cannot_overwrite_a_newer_round() {
        let cache = VerificationReads::new();
        let first = Instant::now() - Duration::from_secs(1);
        let (send, wait) = tokio::sync::oneshot::channel();
        let slow = cache.read(1, 10, first, async {
            wait.await?;
            Ok(1)
        });
        tokio::pin!(slow);
        assert!(futures::poll!(&mut slow).is_pending());
        let next = Instant::now();
        let (_, latest) = cache.read(1, 20, next, async { Ok(2) }).await.unwrap();
        assert_eq!(*latest, 2);
        send.send(()).unwrap();
        assert_eq!(*slow.await.unwrap().1, 1);
        let no_retry = || async { panic!("unexpected duplicate read") };
        let (ts, current) = cache.read(1, 30, next, no_retry()).await.unwrap();
        assert_eq!((ts, *current), (20, 2));
        assert!(cache.read(1, 40, first, no_retry()).await.is_err());
        assert!(
            cache
                .read(1, 50, next + Duration::from_secs(3600), no_retry())
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn pair_basis_interrupted_verification_fails_for_every_waiter_in_round() {
        let cache = VerificationReads::<u8, u8>::new();
        let fence = Instant::now() - Duration::from_secs(1);
        {
            let interrupted = cache.read(1, 10, fence, std::future::pending());
            tokio::pin!(interrupted);
            assert!(futures::poll!(&mut interrupted).is_pending());
        }
        assert!(
            cache
                .read(1, 11, fence, async { panic!("unexpected retry") })
                .await
                .is_err()
        );
        assert!(cache.read(2, 12, fence, async { Ok(1) }).await.is_ok());
        assert!(
            cache
                .read(1, 13, Instant::now(), async { Ok(1) })
                .await
                .is_ok()
        );
    }

    #[tokio::test]
    async fn rest_book_fallback_guard_blocks_outage_stampede_isolates_endpoints_and_recovers() {
        let guard = RestBookFallbackGuard::new();
        let hits_a = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hits_b = Arc::new(std::sync::atomic::AtomicUsize::new(0));

        // 1. Transient HTTP 502 trips endpoint A cooldown; sibling callers fast-fail with 0 hits.
        let h_a = Arc::clone(&hits_a);
        let err1 = guard
            .fetch_book("https://hl.example", || async move {
                h_a.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Err::<u8, _>(anyhow::anyhow!("HTTP 502 Bad Gateway"))
            })
            .await
            .unwrap_err();
        assert!(format!("{err1:#}").contains("502"));
        assert_eq!(hits_a.load(std::sync::atomic::Ordering::SeqCst), 1);

        for _ in 0..10 {
            let h_a = Arc::clone(&hits_a);
            let cooled = guard
                .fetch_book("https://hl.example", || async move {
                    h_a.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    Ok::<u8, _>(1)
                })
                .await
                .unwrap_err();
            assert!(format!("{cooled:#}").contains("REST book fallback cooling down"));
        }
        assert_eq!(hits_a.load(std::sync::atomic::Ordering::SeqCst), 1);

        // 2. Endpoint B stays unaffected; non-outage single-market errors do NOT trip B cooldown.
        for _ in 0..3 {
            let h_b = Arc::clone(&hits_b);
            let err = guard
                .fetch_book("https://arcus.example", || async move {
                    h_b.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    Err::<u8, _>(anyhow::anyhow!("Arcus BBO missing bid"))
                })
                .await
                .unwrap_err();
            assert!(format!("{err:#}").contains("missing bid"));
        }
        assert_eq!(hits_b.load(std::sync::atomic::Ordering::SeqCst), 3);

        // 3. Cancelled in-flight probe cleans up probe_in_flight and backs off instead of locking.
        {
            let mut map = guard.endpoints.lock().unwrap();
            let entry = map.get_mut("https://hl.example").unwrap();
            entry.cooldown_until = Some(Instant::now() - Duration::from_millis(1));
        }
        {
            let pending_probe = guard.fetch_book("https://hl.example", || async {
                std::future::pending::<Result<u8>>().await
            });
            tokio::pin!(pending_probe);
            assert!(futures::poll!(&mut pending_probe).is_pending());
            let concurrent_err = guard
                .fetch_book("https://hl.example", || async { Ok::<u8, _>(9) })
                .await
                .unwrap_err();
            assert!(format!("{concurrent_err:#}").contains("probe in flight"));
        }
        // After dropping cancelled probe, cooldown is re-armed (probe_in_flight cleared).
        let after_drop = guard
            .fetch_book("https://hl.example", || async { Ok::<u8, _>(9) })
            .await
            .unwrap_err();
        assert!(format!("{after_drop:#}").contains("ms remaining"));

        // 4. Once cooldown expires, successful fetch clears failure state while preserving
        //    token-bucket pacing so sibling markets cannot stampede 200 OK REST calls.
        {
            let mut map = guard.endpoints.lock().unwrap();
            let entry = map.get_mut("https://hl.example").unwrap();
            entry.cooldown_until = Some(Instant::now() - Duration::from_millis(1));
            entry.tokens = REST_BOOK_BURST_TOKENS;
        }
        for i in 0..12 {
            let ok = guard
                .fetch_book("https://hl.example", || async move { Ok::<u8, _>(40 + i) })
                .await
                .unwrap();
            assert_eq!(ok, 40 + i);
        }
        let paced = guard
            .fetch_book("https://hl.example", || async { Ok::<u8, _>(99) })
            .await
            .unwrap_err();
        assert!(format!("{paced:#}").contains("rate budget"), "{paced:#}");
        {
            let map = guard.endpoints.lock().unwrap();
            let entry = map.get("https://hl.example").unwrap();
            assert_eq!(entry.consecutive_failures, 0);
            assert!(entry.cooldown_until.is_none());
            assert!(!entry.probe_in_flight);
        }

        // 5. Real reqwest HTTP 404 / JSON decode errors must NOT trip venue-wide cooldown,
        //    whereas HTTP 502 MUST trip it.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            for reply in [
                "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 4\r\nConnection: close\r\n\r\nnull",
                "HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            ] {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = [0_u8; 512];
                let _ = sock.read(&mut buf).await;
                let _ = sock.write_all(reply.as_bytes()).await;
            }
        });
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let base = format!("http://{addr}");
        let r404 = guard
            .fetch_book(&base, || async {
                client
                    .get(format!("{base}/missing"))
                    .send()
                    .await?
                    .error_for_status()?;
                Ok::<u8, anyhow::Error>(1)
            })
            .await;
        assert!(r404.is_err());
        assert_eq!(
            guard
                .endpoints
                .lock()
                .unwrap()
                .get(&base)
                .unwrap()
                .consecutive_failures,
            0,
            "single-market HTTP 404 must not trip endpoint breaker"
        );
        let r_decode = guard
            .fetch_book(&base, || async {
                let _parsed: u64 = client
                    .get(format!("{base}/null"))
                    .send()
                    .await?
                    .json()
                    .await?;
                Ok::<u8, anyhow::Error>(1)
            })
            .await;
        assert!(r_decode.is_err());
        assert_eq!(
            guard
                .endpoints
                .lock()
                .unwrap()
                .get(&base)
                .unwrap()
                .consecutive_failures,
            0,
            "single-market JSON decode error must not trip endpoint breaker"
        );
        let r502 = guard
            .fetch_book(&base, || async {
                client
                    .get(format!("{base}/down"))
                    .send()
                    .await?
                    .error_for_status()?;
                Ok::<u8, anyhow::Error>(1)
            })
            .await;
        assert!(r502.is_err());
        assert_eq!(
            guard
                .endpoints
                .lock()
                .unwrap()
                .get(&base)
                .unwrap()
                .consecutive_failures,
            1,
            "HTTP 502 must trip endpoint breaker"
        );

        // 6. Quiet decay resets stale failure count on cancelled probe drop.
        {
            let mut map = guard.endpoints.lock().unwrap();
            let entry = map.get_mut(&base).unwrap();
            entry.consecutive_failures = 4;
            entry.last_failure_at =
                Some(Instant::now() - REST_BOOK_QUIET_DECAY - Duration::from_secs(1));
            entry.cooldown_until = Some(Instant::now() - Duration::from_secs(1));
            entry.tokens = REST_BOOK_BURST_TOKENS;
            entry.probe_in_flight = false;
        }
        {
            let mut guard_drop = ProbeInFlightGuard {
                guard: &guard,
                endpoint: base.clone(),
                armed: true,
            };
            guard_drop.armed = true;
        }
        assert_eq!(
            guard
                .endpoints
                .lock()
                .unwrap()
                .get(&base)
                .unwrap()
                .consecutive_failures,
            1,
            "stale failure streak >60s must decay before incrementing on probe cancel"
        );
    }

    #[tokio::test]
    async fn ttl_account_cache_redacts_account_urls_while_preserving_outage_categories() {
        let cache = TtlAccountCache::<u8, u8>::new();
        let cases = [
            (
                anyhow::anyhow!(
                    "error sending request for url (https://api.arcus.xyz/v1/positions?address=0xdeadbeef1234&accountIndex=0): http2 error: connection error received: not a result of an error"
                ),
                "connection failed",
                true,
            ),
            (
                anyhow::anyhow!(
                    "HTTP status client error (429 Too Many Requests) for url (https://api.arcus.xyz/v1/positions?address=0xdeadbeef1234&accountIndex=0)"
                ),
                "429",
                true,
            ),
            (
                anyhow::anyhow!(
                    "HTTP 502 Bad Gateway for https://api.arcus.xyz/v1/positions?address=0xdeadbeef1234&accountIndex=0"
                ),
                "HTTP 502",
                true,
            ),
            (
                anyhow::anyhow!(
                    "HTTP 401 Unauthorized for https://api.arcus.xyz/v1/account?address=0xdeadbeef1234&accountIndex=0"
                ),
                "HTTP 401",
                false,
            ),
        ];
        for (i, (raw_err, expected_cat, expected_transient)) in cases.into_iter().enumerate() {
            let err = cache
                .get_or_fetch(i as u8, Duration::from_secs(5), async { Err(raw_err) })
                .await
                .unwrap_err();
            let rendered = format!("{err:#}");
            assert!(rendered.contains(expected_cat), "got: {rendered}");
            assert!(
                !rendered.contains("0xdeadbeef1234") && !rendered.contains("accountIndex"),
                "leaked private account URL: {rendered}"
            );
            assert_eq!(
                looks_like_transient_outage(&rendered),
                expected_transient,
                "outage classification mismatch for {rendered}"
            );
        }
    }
}
