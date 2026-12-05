//! Receipt-time evidence for a prospective public funding proof.

use anyhow::{Context, Result, ensure};
use reqwest::RequestBuilder;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use sha2::{Digest, Sha256};
use std::{
    sync::Mutex,
    time::{Instant, SystemTime, UNIX_EPOCH},
};

const MAX_OBSERVATION_DELAY_MS: u64 = 10 * 60 * 1_000;
const MAX_CLOCK_DIVERGENCE_MS: u64 = 1_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Endpoint {
    MarketIdentity,
    MarketHistory,
    PublicLedger,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Response {
    endpoint: Endpoint,
    sent_at_ms: u64,
    received_at_ms: u64,
    sent_mono_us: u64,
    received_mono_us: u64,
    bytes: usize,
    sha256: String,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Publication {
    slot_ms: u64,
    started_at_ms: u64,
    raw_evidence_sha256: String,
    responses: Vec<Response>,
}

pub(super) struct Recorder {
    slot_ms: u64,
    started_at_ms: u64,
    start: Instant,
    responses: Mutex<Vec<Response>>,
}

fn wall_ms() -> Result<u64> {
    Ok(SystemTime::now()
        .duration_since(UNIX_EPOCH)?
        .as_millis()
        .try_into()?)
}

fn digest(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

fn valid_digest(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

impl Recorder {
    pub(super) fn start(first: u64, last: u64) -> Result<Self> {
        let start = Instant::now();
        let started_at_ms = wall_ms()?;
        ensure!(
            first == last
                && (first..=first.saturating_add(MAX_OBSERVATION_DELAY_MS))
                    .contains(&started_at_ms),
            "publication capture must start near one just-settled slot"
        );
        Ok(Self {
            slot_ms: first,
            started_at_ms,
            start,
            responses: Mutex::new(Vec::new()),
        })
    }

    fn mono_us(&self) -> Result<u64> {
        Ok(self.start.elapsed().as_micros().try_into()?)
    }

    pub(super) fn finish<T: Serialize>(self, raw: &T) -> Result<Publication> {
        let mut responses = self
            .responses
            .into_inner()
            .map_err(|_| anyhow::anyhow!("publication recorder poisoned"))?;
        responses.sort_by_key(|response| response.received_mono_us);
        Ok(Publication {
            slot_ms: self.slot_ms,
            started_at_ms: self.started_at_ms,
            raw_evidence_sha256: digest(&serde_json::to_vec(raw)?),
            responses,
        })
    }
}

pub(super) async fn read_json<T: DeserializeOwned>(
    request: RequestBuilder,
    endpoint: Endpoint,
    recorder: Option<&Recorder>,
) -> Result<T> {
    let Some(recorder) = recorder else {
        return Ok(request.send().await?.error_for_status()?.json().await?);
    };
    let sent_at_ms = wall_ms()?;
    let sent_mono_us = recorder.mono_us()?;
    let body = request.send().await?.error_for_status()?.bytes().await?;
    // A complete response cannot be visible on a frame before its final byte.
    let received_at_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)?
        .as_nanos()
        .div_ceil(1_000_000)
        .try_into()?;
    let received_mono_us = recorder.mono_us()?;
    let decoded =
        serde_json::from_slice(&body).context("decode observed public funding response")?;
    recorder
        .responses
        .lock()
        .map_err(|_| anyhow::anyhow!("publication recorder poisoned"))?
        .push(Response {
            endpoint,
            sent_at_ms,
            received_at_ms,
            sent_mono_us,
            received_mono_us,
            bytes: body.len(),
            sha256: digest(&body),
        });
    Ok(decoded)
}

impl Publication {
    /// Time at which all corroborating responses had finished arriving at this observer.
    pub fn availability_ms<T: Serialize>(
        &self,
        raw: &T,
        first: u64,
        last: u64,
        require_market_identity: bool,
        ledger_responses: usize,
    ) -> Result<u64> {
        let deadline = self.slot_ms.saturating_add(MAX_OBSERVATION_DELAY_MS);
        ensure!(
            first == last
                && first == self.slot_ms
                && (first..=deadline).contains(&self.started_at_ms)
                && self.raw_evidence_sha256 == digest(&serde_json::to_vec(raw)?),
            "publication receipt does not bind the proof and prospective slot"
        );
        let mut counts = [0; 3];
        let mut available = 0;
        ensure!(
            self.responses
                .windows(2)
                .all(|w| w[0].received_mono_us <= w[1].received_mono_us),
            "funding publication monotonic receipt order regressed"
        );
        for response in &self.responses {
            counts[response.endpoint as usize] += 1;
            ensure!(
                self.started_at_ms <= response.sent_at_ms
                    && response.sent_at_ms <= response.received_at_ms
                    && response.received_at_ms <= deadline
                    && response.sent_mono_us <= response.received_mono_us
                    && response.sent_at_ms.abs_diff(
                        self.started_at_ms
                            .saturating_add(response.sent_mono_us / 1_000)
                    ) <= MAX_CLOCK_DIVERGENCE_MS
                    && response.received_at_ms.abs_diff(
                        self.started_at_ms
                            .saturating_add(response.received_mono_us / 1_000)
                    ) <= MAX_CLOCK_DIVERGENCE_MS
                    && response.bytes > 0
                    && valid_digest(&response.sha256),
                "funding publication clock or response identity is invalid"
            );
            available = available.max(response.received_at_ms);
        }
        ensure!(
            counts == [usize::from(require_market_identity), 1, ledger_responses]
                && ledger_responses > 0,
            "funding publication lacks the required market and public ledger responses"
        );
        Ok(available)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::io::{Read, Write};

    #[tokio::test]
    async fn hashes_exact_public_body_before_parsing_and_rejects_relabelled_evidence() {
        const BODY: &[u8] = b"{ \"settled\": true }\n";
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            for _ in 0..2 {
                let (mut client, _) = listener.accept().unwrap();
                let mut request = [0; 2048];
                assert!(client.read(&mut request).unwrap() > 0);
                write!(
                    client,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    BODY.len()
                )
                .unwrap();
                client.write_all(BODY).unwrap();
            }
        });
        let slot = wall_ms().unwrap();
        let recorder = Recorder::start(slot, slot).unwrap();
        let http = reqwest::Client::builder().no_proxy().build().unwrap();
        for endpoint in [Endpoint::MarketHistory, Endpoint::PublicLedger] {
            let response: serde_json::Value = read_json(
                http.get(format!("http://{address}")),
                endpoint,
                Some(&recorder),
            )
            .await
            .unwrap();
            assert_eq!(response, json!({"settled": true}));
        }
        server.join().unwrap();
        let raw = json!({"fixture": 1});
        let mut publication = recorder.finish(&raw).unwrap();
        assert!(
            publication
                .responses
                .iter()
                .all(|response| response.sha256 == digest(BODY))
        );
        assert!(
            publication
                .availability_ms(&raw, slot, slot, false, 1)
                .unwrap()
                >= slot
        );
        assert!(
            publication
                .availability_ms(&json!({"fixture": 2}), slot, slot, false, 1)
                .is_err()
        );
        publication.responses[0].received_at_ms = slot - 1;
        assert!(
            publication
                .availability_ms(&raw, slot, slot, false, 1)
                .is_err()
        );
    }

    #[test]
    fn historical_and_multislot_requests_cannot_be_labelled_prospective() {
        let now = wall_ms().unwrap();
        assert!(
            Recorder::start(
                now - MAX_OBSERVATION_DELAY_MS - 1,
                now - MAX_OBSERVATION_DELAY_MS - 1
            )
            .is_err()
        );
        assert!(Recorder::start(now, now + 1).is_err());
    }
}
