use super::*;

impl<C: Clock + 'static> LiveVenueGateway<C> {
    /// Drain late / deferred evidence. A capacity overflow requests an authoritative market
    /// snapshot before the next risk-increasing quote and never blocks cancellation.
    pub fn take_reconciliation_events(&mut self) -> VecDeque<DualExecEvent> {
        self.collect_available();
        self.pending_evidence
            .drain(..)
            .map(|(_, event)| event)
            .collect()
    }

    pub(super) fn remember(&mut self, event: DualExecEvent) {
        let tag = match &event {
            DualExecEvent::HttpOutcome {
                client_id: Some(tag),
                ..
            }
            | DualExecEvent::UncertainNeedsReconcile {
                channel: TransportChannel::Http,
                client_id: Some(tag),
                ..
            }
            | DualExecEvent::DeferredNotSent {
                client_id: Some(tag),
                ..
            } => {
                // Immediate HTTP calls have already returned the same outcome, even if their
                // duplicate event is delivered after the caller has started another operation.
                if !self.deferred_tags.remove(tag) {
                    return;
                }
                tag
            }
            DualExecEvent::WsPostSent {
                client_id: Some(tag),
                ..
            } => tag,
            DualExecEvent::WsOutcome {
                client_id: Some(tag),
                ..
            }
            | DualExecEvent::WsLateOutcome {
                client_id: Some(tag),
                ..
            }
            | DualExecEvent::CancelledLocally { client_id: tag, .. }
            | DualExecEvent::UncertainNeedsReconcile {
                channel: TransportChannel::Ws,
                client_id: Some(tag),
                ..
            }
            | DualExecEvent::RateLimitedCooldown {
                channel: TransportChannel::Ws,
                reply_at: Some(_),
                client_id: Some(tag),
                ..
            } => {
                self.deferred_tags.remove(tag);
                tag
            }
            _ => return,
        };
        let Some(market) = tag
            .split_once('/')
            .and_then(|(m, _)| m.parse::<u32>().ok())
            .map(VenueMarketId)
        else {
            return;
        };
        if self.pending_evidence.len() == self.evidence_capacity {
            // A reply is stronger than a previous write notification for the same attempt.
            if let Some(i) = self.pending_evidence.iter().position(|(_, e)| {
                matches!(e,
                DualExecEvent::WsPostSent {client_id:Some(id), ..} if id == tag)
            }) {
                self.pending_evidence.remove(i);
            } else if let Some((old_market, _)) = self.pending_evidence.pop_front() {
                let now = self.clock.now_unix_ns();
                let gap = self.overflowed_markets.entry(old_market).or_default();
                *gap = (*gap).max(now);
            }
        }
        self.pending_evidence.push_back((market, event));
    }

    pub(super) fn market_overflow_gap(&self, market: VenueMarketId) -> Option<u64> {
        let local = self.overflowed_markets.get(&market).copied();
        let global = self
            .global_overflow_at_ns
            .filter(|_| !self.reconciled_after_global_overflow.contains(&market));
        match (local, global) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (a, b) => a.or(b),
        }
    }

    pub(super) fn sync_transport_overflow(&mut self) {
        let Some(m) = self.transport.as_ref().map(DualExecutionTransport::metrics) else {
            return;
        };
        let drops = m.events_dropped.load(Ordering::Acquire).saturating_add(
            m.ws_metrics()
                .map_or(0, |w| w.events_dropped.load(Ordering::Acquire)),
        );
        let overflowed = m.any_event_overflow();
        // A dead worker can leave a second gap after an earlier overflow
        // was reconciled. It cannot know the number of undelivered events.
        let aborted = m
            .ws_metrics()
            .is_some_and(|w| w.worker_aborted.load(Ordering::Acquire));
        if drops > self.seen_transport_drops
            || (overflowed && !self.seen_overflow_latch)
            || (aborted && !self.seen_worker_abort)
        {
            self.seen_worker_abort |= aborted;
            self.seen_transport_drops = drops;
            self.seen_overflow_latch = overflowed;
            let now = self.clock.now_unix_ns();
            let gap = self.global_overflow_at_ns.unwrap_or(0).max(now);
            self.global_overflow_at_ns = Some(gap);
            self.reconciled_after_global_overflow.clear();
            let known_markets: Vec<_> = self.open_orders.values().map(|o| o.market_id).collect();
            for market in known_markets {
                let entry = self.overflowed_markets.entry(market).or_default();
                *entry = (*entry).max(gap);
            }
        }
    }

    pub(super) fn collect_available(&mut self) {
        self.sync_transport_overflow();
        for _ in 0..self.event_rx.len() {
            let Ok(event) = self.event_rx.try_recv() else {
                break;
            };
            self.remember(event);
        }
    }

    pub(super) fn next_request_tag(
        &mut self,
        cid: &str,
        market: VenueMarketId,
    ) -> Result<String, GatewayError> {
        self.collect_available();
        self.next_post_id = self
            .next_post_id
            .checked_add(1)
            .ok_or(GatewayError::UncertainTimeout)?;
        Ok(format!("{}/{}/{cid}", market.0, self.next_post_id))
    }

    pub(super) fn apply_snapshot(
        &mut self,
        market: VenueMarketId,
        snap: &ReconcileSnapshot,
    ) -> Result<(), GatewayError> {
        let last_observed = self
            .market_snapshot_times
            .get(&market)
            .copied()
            .unwrap_or(0);
        let last_fill = self
            .market_fill_watermarks
            .get(&market)
            .copied()
            .unwrap_or(0);
        let gap = self.market_overflow_gap(market);
        let valid_identity = snap.venue_id == self.venue_id
            && snap.market_id == market
            && snap
                .open_orders
                .iter()
                .all(|order| order.market_id == market);
        let valid_time = snap.observed_unix_ns > 0
            && snap.observed_unix_ns >= last_observed
            && snap.observed_unix_ns >= gap.unwrap_or(0)
            && snap.observed_unix_ns <= self.clock.now_unix_ns()
            && snap.fill_watermark_unix_ns >= last_fill
            && snap.fill_watermark_unix_ns <= snap.observed_unix_ns;
        if !valid_identity || !valid_time {
            return Err(GatewayError::Rejected {
                effect: RejectEffect::Unknown,
                reason: "invalid reconciliation snapshot identity or time watermark".into(),
            });
        }
        if let Some(lost_at) = gap {
            // A complete snapshot can be flat. Its fill ledger must cover the lost window.
            if snap.fill_watermark_unix_ns < lost_at {
                return Err(GatewayError::Rejected {
                    effect: RejectEffect::Unknown,
                    reason: "execution evidence gap requires current open-order and fill evidence"
                        .into(),
                });
            }
            // During recovery merge positive observations only. A missing order has no
            // evidenced terminal status and could have filled while the reply was lost.
        } else {
            self.open_orders
                .retain(|_, order| order.market_id != market);
        }
        for order in &snap.open_orders {
            self.open_orders
                .insert(order.client_id.clone(), order.clone());
        }
        self.market_snapshot_times
            .insert(market, snap.observed_unix_ns);
        self.market_fill_watermarks
            .insert(market, snap.fill_watermark_unix_ns);
        self.overflowed_markets.remove(&market);
        if self.global_overflow_at_ns.is_some() {
            self.reconciled_after_global_overflow.insert(market);
        }
        Ok(())
    }
}

#[inline]
const fn is_ambiguous_http_status(status: u16) -> bool {
    status >= 500 || matches!(status, 408 | 425 | 499)
}

pub(super) fn is_confirmed_pre_exposure_reject(err: &GatewayError) -> bool {
    matches!(
        err,
        GatewayError::Rejected {
            effect: RejectEffect::OriginalSurvives,
            ..
        } | GatewayError::RateLimited { .. }
    )
}

pub(super) fn map_post_outcome_to_body(outcome: PostOutcome) -> Result<String, GatewayError> {
    match outcome {
        PostOutcome::Confirmed200 {
            order_id,
            client_id,
            status,
        } => Ok(serde_json::json!({
            "order_id": order_id.or(client_id).unwrap_or_default(),
            "status": status,
            "fills": []
        })
        .to_string()),
        PostOutcome::Accepted202 {
            order_id,
            client_id,
        } => Ok(serde_json::json!({
            "order_id": order_id.or(client_id).unwrap_or_default(),
            "fills": []
        })
        .to_string()),
        PostOutcome::TransmissionFailed { message } => Err(GatewayError::Rejected {
            effect: RejectEffect::OriginalSurvives,
            reason: message,
        }),
        PostOutcome::RateLimited429 { retry_after_ms, .. } => {
            Err(GatewayError::RateLimited { retry_after_ms })
        }
        PostOutcome::OrderNotFound { message, .. } => Err(GatewayError::OrderNotFound(message)),
        PostOutcome::Rejected {
            status,
            message,
            effect,
            ..
        } => {
            let resolved_effect = if status.is_some_and(is_ambiguous_http_status) {
                RejectEffect::Unknown
            } else {
                effect
            };
            Err(GatewayError::Rejected {
                effect: resolved_effect,
                reason: format!("HTTP {}: {message}", status.unwrap_or(400)),
            })
        }
        PostOutcome::Uncertain { .. } => Err(GatewayError::UncertainTimeout),
    }
}

pub(super) fn map_rest_error(rest: RestOutcome) -> Result<String, GatewayError> {
    match rest {
        RestOutcome::Confirmed200 { body } | RestOutcome::Accepted202 { body } => Ok(body),
        RestOutcome::RateLimited429 { retry_after_ms, .. } => {
            Err(GatewayError::RateLimited { retry_after_ms })
        }
        RestOutcome::Uncertain { .. } => Err(GatewayError::UncertainTimeout),
        RestOutcome::TransmissionFailed { message } => Err(GatewayError::Rejected {
            effect: RejectEffect::OriginalSurvives,
            reason: message,
        }),
        RestOutcome::Rejected { status, message } => {
            if status == 404 || message.to_ascii_uppercase().contains("ORDER_NOT_FOUND") {
                return Err(GatewayError::OrderNotFound(message));
            }
            let effect = if (400..500).contains(&status) && !is_ambiguous_http_status(status) {
                RejectEffect::OriginalSurvives
            } else {
                RejectEffect::Unknown
            };
            Err(GatewayError::Rejected {
                effect,
                reason: format!("HTTP {status}: {message}"),
            })
        }
    }
}
