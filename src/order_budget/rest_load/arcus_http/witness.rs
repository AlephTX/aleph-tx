//! Independent header witness. Classify the request handed to reqwest, not the
//! submitter's intended path, AE46's endpoint, status, bytes or send result.
use super::{Attempt, Placement};
use crate::order_budget::rest_load::stop_order;
use reqwest::Method;

pub(super) struct Request {
    method: u8,
    endpoint: u8,
    binding: Option<(u64, u8, u8)>,
}

impl Request {
    pub(super) fn observe(
        attempt: Attempt,
        request: &reqwest::Request,
        reduce_ioc: impl FnOnce() -> bool,
    ) -> Option<Self> {
        if !enabled() {
            return None;
        }
        let url = request.url();
        let mut parts = url.path_segments()?;
        let route = (parts.next(), parts.next(), parts.next(), parts.next());
        let (method, endpoint, binding) = match (request.method(), route) {
            (&Method::POST, (Some("v1"), Some("placeOrder"), None, None)) => {
                let binding = if reduce_ioc() {
                    stop_order::arcus_binding(attempt, None)
                } else {
                    None
                };
                (2, 1, binding)
            }
            (&Method::GET, (Some("v1"), Some("order"), Some(oid), None)) if !oid.is_empty() => {
                (1, 2, receipt_binding(attempt, url, oid))
            }
            (&Method::GET, (Some("v1"), Some("rateLimit"), None, None)) => (1, 5, None),
            (&Method::GET, _) => (1, 3, None),
            (&Method::POST, _) => (2, 4, None),
            _ => return None,
        };
        Some(Self {
            method,
            endpoint,
            binding,
        })
    }

    pub(super) fn received(
        self,
        attempt: Attempt,
        observed_ns: u64,
        response: &reqwest::Response,
    ) -> Option<Placement> {
        let status = response.status().as_u16();
        if !(100..=599).contains(&status) {
            return None;
        }
        let (parent, scope, slot, leg) = match self.binding {
            Some((seq, slot, leg)) => (seq, self.endpoint, slot, leg),
            None => (0, 0, u8::MAX, u8::MAX),
        };
        // Network order !4sQQQQBBBBBBH. No raw URL, account, ID or body.
        let mut frame = [0; 44];
        frame[..4].copy_from_slice(b"AE47");
        frame[4..12].copy_from_slice(&attempt.seq.to_be_bytes());
        frame[12..20].copy_from_slice(&attempt.ns.to_be_bytes());
        frame[20..28].copy_from_slice(&observed_ns.to_be_bytes());
        frame[28..36].copy_from_slice(&parent.to_be_bytes());
        frame[36..42].copy_from_slice(&[
            attempt.kind as u8,
            self.method,
            self.endpoint,
            scope,
            slot,
            leg,
        ]);
        frame[42..].copy_from_slice(&status.to_be_bytes());
        #[cfg(all(
            any(target_os = "linux", target_os = "macos"),
            target_pointer_width = "64"
        ))]
        super::transport::send_witness(&frame);
        (scope == 1 && matches!(status, 200 | 202)).then_some(Placement(attempt))
    }
}

fn enabled() -> bool {
    #[cfg(all(
        any(target_os = "linux", target_os = "macos"),
        target_pointer_width = "64"
    ))]
    return super::transport::witness_enabled();
    #[cfg(not(all(
        any(target_os = "linux", target_os = "macos"),
        target_pointer_width = "64"
    )))]
    false
}

fn receipt_binding(attempt: Attempt, url: &reqwest::Url, oid: &str) -> Option<(u64, u8, u8)> {
    let mut params = url.query_pairs();
    let (first, address) = params.next()?;
    let (second, index) = params.next()?;
    if first != "address" || second != "accountIndex" || params.next().is_some() {
        return None;
    }
    stop_order::arcus_binding(attempt, Some((&address, index.parse().ok()?, oid)))
}
