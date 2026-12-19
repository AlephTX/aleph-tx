//! Coalesce authoritative, post-write account reads without using the trading TTL cache.

use super::super::verification_error;
use anyhow::{Result, ensure};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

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
        let value = Arc::new(fetch.await?);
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
}
