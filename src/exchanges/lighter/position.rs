//! Lighter position evidence shared by the execution adapters.
//! The caller owns the reconciliation deadline and route-specific release checks.

use super::trading::PositionEvidence;
use super::ws_session::LighterWsSession;
use anyhow::{Context, Result};
use std::time::{Duration, Instant};

/// Prefer a ready private snapshot. Callers retain their own freshness and fill-watermark checks.
pub(crate) async fn position_ws_or_rest(
    session: Option<&tokio::sync::Mutex<LighterWsSession>>,
    waf_breaker: &super::rest_guard::RestWafCircuitBreaker,
    lt: &super::trading::LighterTrading,
    now_ms: u64,
) -> anyhow::Result<PositionEvidence> {
    if let Some(ws_mutex) = session {
        let mut ws = ws_mutex.lock().await;
        let _ = ws.drain_events(now_ms);
        if ws.is_ws_ready()
            && let Some(ev) = ws.position_evidence()
        {
            return Ok(ev);
        }
    }
    waf_breaker.ensure_rest_allowed()?;
    match lt.position_evidence().await {
        Ok(ev) => Ok(ev),
        Err(err) => {
            waf_breaker.observe_error(&err, now_ms);
            Err(err)
        }
    }
}

// The two supported epoch precisions are also used by LighterWsSession.
// Compare watermarks at their native precision. Only clock-skew checks use ms.
fn transaction_time_divisor(raw: u64) -> Option<u64> {
    match raw {
        1_000_000_000_000..10_000_000_000_000 => Some(1),
        1_000_000_000_000_000..10_000_000_000_000_000 => Some(1_000),
        _ => None,
    }
}

pub(crate) fn transaction_time_ms(raw: u64) -> Option<u64> {
    Some(raw / transaction_time_divisor(raw)?)
}

#[derive(Debug, thiserror::Error)]
#[error("REST position behind the observed venue watermark")]
pub(crate) struct PositionBehindWatermark;

#[derive(Default)]
pub(crate) struct PositionCache {
    current: Option<PositionEvidence>,
    from_ws: bool,
    // Keep the venue watermark even when a local proof expires or a stream is lost.
    watermark: u64,
    // A fresh REST read cannot prove it covers an incomparable WS watermark.
    time_conflict: bool,
    ws_after: Option<Instant>,
}

impl PositionCache {
    pub(crate) fn time_conflict(&self) -> bool {
        self.time_conflict
    }

    #[cfg(test)]
    pub(crate) fn test_current(&mut self) -> &mut Option<PositionEvidence> {
        &mut self.current
    }

    #[cfg(test)]
    pub(crate) fn test_watermark(&mut self, watermark: u64) {
        self.watermark = watermark;
    }

    pub(crate) fn observe_ws(
        &mut self,
        ws: &LighterWsSession,
        gap: bool,
        now: Instant,
        max_age: Duration,
    ) -> Option<PositionEvidence> {
        let frame = ws.position_evidence();
        for time in [
            ws.fill_transaction_time(),
            ws.position_transaction_time(),
            frame.and_then(|ev| ev.transaction_time),
        ]
        .into_iter()
        .flatten()
        {
            if !self.accepts_time(Some(time)) {
                return None;
            }
            self.watermark = self.watermark.max(time);
        }
        // Even a partial snapshot can contradict REST. It cannot certify a
        // position until the private session is ready and past the last gap.
        if let (Some(rest), Some(ev)) = (self.current, frame)
            && !self.from_ws
            && rest.position != ev.position
            && (ev.transaction_time.is_none() || ev.transaction_time == rest.transaction_time)
        {
            self.current = None;
            self.ws_after = Some(now);
            return None;
        }
        let gap = gap || ws.has_pending_position_gap();
        if gap || !ws.is_ws_ready() {
            self.ws_after = Some(now);
            if gap || self.from_ws {
                self.current = None;
            }
            return None;
        }
        let ev = frame?;
        if self.ws_after.is_some_and(|limit| ev.received_at <= limit) {
            return None;
        }
        self.record(ev, true, now, max_age)
    }

    fn accepts_time(&mut self, time: Option<u64>) -> bool {
        if let Some(time) = time {
            let unit = transaction_time_divisor(time);
            if unit.is_none()
                || (self.watermark != 0 && transaction_time_divisor(self.watermark) != unit)
            {
                self.time_conflict = true;
                self.current = None;
            }
        }
        !self.time_conflict
    }

    pub(crate) fn record(
        &mut self,
        ev: PositionEvidence,
        from_ws: bool,
        now: Instant,
        max_age: Duration,
    ) -> Option<PositionEvidence> {
        if !self.accepts_time(ev.transaction_time) {
            return None;
        }
        if let Some(old) = self.current {
            if ev.requested_at < old.requested_at {
                return None;
            }
            // A delayed private frame is neither a new position nor a reason to
            // discard an independently verified REST read that still covers all fills.
            if from_ws
                && !self.from_ws
                && ev.account_index == old.account_index
                && ev.market_id == old.market_id
                && matches!((ev.transaction_time, old.transaction_time), (Some(frame), Some(rest)) if frame < rest)
                && self.fresh(now, max_age).is_some()
            {
                return None;
            }
            // Re-draining the same WS frame must never refresh its age or replace REST.
            if from_ws && ev.transaction_time == old.transaction_time && ev.position == old.position
            {
                return self.fresh(now, max_age).filter(|_| self.from_ws);
            }
            if ev.transaction_time.is_some()
                && ev.transaction_time == old.transaction_time
                && ev.position != old.position
            {
                self.current = None;
                self.ws_after = Some(now);
                return None;
            }
        }
        if ev.age(now) > max_age
            || !ev.covers(self.watermark)
            || (from_ws && ev.transaction_time.is_none())
        {
            self.current = None;
            return None;
        }
        // REST can omit transaction_time only before we have a watermark to cover.
        self.watermark = ev.transaction_time.unwrap_or_default();
        self.current = Some(ev);
        self.from_ws = from_ws;
        Some(ev)
    }

    pub(crate) fn record_rest(
        &mut self,
        position: PositionEvidence,
        now: Instant,
        max_age: Duration,
    ) -> Result<PositionEvidence> {
        let proof = self.record(position, false, now, max_age);
        if !self.time_conflict
            && position.age(now) <= max_age
            && position
                .transaction_time
                .is_some_and(|t| t < self.watermark)
        {
            return Err(PositionBehindWatermark.into());
        }
        proof.context("Lighter REST position is stale or conflicts with newer venue evidence")
    }

    pub(crate) fn fresh(&self, now: Instant, max_age: Duration) -> Option<PositionEvidence> {
        self.current
            .filter(|ev| ev.covers(self.watermark) && ev.age(now) <= max_age)
    }
}
