use super::*;
use crate::exchanges::lighter::ws_session_helpers::classify_post_outcome;
use aleph_domain::{Clock, LatencyTrace, SystemClock};
use serde_json::Value;

impl LighterWsSession {
    pub(super) fn buffer_drain_summary(&mut self, summary: LighterWsDrainSummary) {
        self.pending_fills.extend(summary.new_fills);
        self.pending_stream_lost = self
            .pending_stream_lost
            .saturating_add(summary.stream_lost_events);
        self.pending_late_outcomes
            .extend(summary.late_post_outcomes);
    }

    /// Refresh internal WS session state without discarding fills, stream-loss counts, or
    /// late post outcomes; buffered events are returned on the next `drain_events()` call.
    pub fn drain_events_buffered(&mut self, now_ms: u64) {
        let summary = self.drain_events(now_ms);
        self.buffer_drain_summary(summary);
    }

    /// Submit one signed `jsonapi/sendtx` frame over `WsExecutionTransport`.
    #[allow(clippy::too_many_arguments)]
    pub async fn submit_single_tx(
        &mut self,
        api_key_index: i64,
        nonce: i64,
        tx_type: u8,
        tx_info_json: String,
        is_cancel: bool,
        client_order_index: Option<i64>,
        now_ms: u64,
    ) -> Result<LighterWsTxOutcome> {
        self.submit_single_tx_traced(
            api_key_index,
            nonce,
            tx_type,
            tx_info_json,
            is_cancel,
            client_order_index,
            now_ms,
            None,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn submit_single_tx_traced(
        &mut self,
        api_key_index: i64,
        nonce: i64,
        tx_type: u8,
        tx_info_json: String,
        is_cancel: bool,
        client_order_index: Option<i64>,
        now_ms: u64,
        mut trace: Option<&mut LatencyTrace>,
    ) -> Result<LighterWsTxOutcome> {
        if !is_cancel
            && matches!(
                self.lane_state(api_key_index),
                LaneNonceState::Reconciling { .. }
            )
        {
            return Ok(LighterWsTxOutcome::Ambiguous {
                reason: format!("lane {api_key_index} is Reconciling"),
            });
        }
        if self.exec_ws.is_none() {
            return Ok(LighterWsTxOutcome::Ambiguous {
                reason: "WS execution transport not initialized".to_owned(),
            });
        }
        let tx_val: Value =
            serde_json::from_str(&tx_info_json).context("invalid signed Lighter tx_info JSON")?;
        let tag = format!("sendtx/{}", self.next_request_seq);
        self.next_request_seq = self
            .next_request_seq
            .checked_add(1)
            .context("WS request tag overflow")?;
        let op = LighterWsOp::send_tx_with_tag(
            tx_type,
            tx_val,
            client_order_index,
            is_cancel,
            Some(tag.clone()),
        )?;

        self.drain_events_buffered(now_ms);
        let exec_ws = self
            .exec_ws
            .as_ref()
            .context("WS execution transport not initialized")?;
        if let Err(err) = exec_ws.submit(op, [0_u64; 7]).await {
            self.exec_stream_healthy = false;
            self.recompute_entry_blocked();
            return Ok(LighterWsTxOutcome::DefinitiveRejectedUnconsumed {
                code: None,
                message: format!("WS submit queue failed: {err:#}"),
            });
        }

        let deadline = tokio::time::Instant::now() + self.ws_submit_timeout;
        loop {
            let now = tokio::time::Instant::now();
            if now >= deadline {
                let reason = "WS sendtx reply timeout".to_owned();
                self.mark_lane_ambiguous(api_key_index, nonce, now_ms);
                return Ok(LighterWsTxOutcome::Ambiguous { reason });
            }
            tokio::select! {
                ev_opt = self.exec_rx.recv() => {
                    let Some(ev) = ev_opt else {
                        let reason = "WS exec event channel closed".to_owned();
                        self.exec_stream_healthy = false;
                        self.mark_lane_ambiguous(api_key_index, nonce, now_ms);
                        return Ok(LighterWsTxOutcome::Ambiguous { reason });
                    };
                    match ev {
                        WsExecEvent::PostSent { client_id, written_at, .. } => {
                            if client_id.as_deref() == Some(tag.as_str())
                                && let Some(t) = trace.as_deref_mut()
                                && let Some(ns) = SystemClock.monotonic_at(written_at) {
                                t.set_wire_sent(ns);
                            }
                        }
                        WsExecEvent::PostOutcome { connection_epoch, id, client_id, outcome, reply_at, .. } => {
                            if client_id.as_deref() == Some(tag.as_str()) {
                                let has_ack = outcome.has_venue_ack();
                                let classified = self.classify_ws_outcome(
                                    api_key_index,
                                    nonce,
                                    now_ms,
                                    outcome,
                                );
                                if has_ack
                                    && !matches!(classified, LighterWsTxOutcome::Ambiguous { .. })
                                    && let (Some(t), Some(at)) = (trace.as_deref_mut(), reply_at)
                                    && let Some(ns) = SystemClock.monotonic_at(at)
                                {
                                    t.set_venue_ack(ns);
                                }
                                return Ok(classified);
                            }
                            self.record_late_post_outcome(
                                LighterWsLateOutcome {
                                    connection_epoch,
                                    id,
                                    client_id,
                                    outcome,
                                },
                                None,
                            );
                        }
                        WsExecEvent::StreamLost { reason, .. } => {
                            self.exec_stream_healthy = false;
                            self.mark_lane_ambiguous(api_key_index, nonce, now_ms);
                            return Ok(LighterWsTxOutcome::Ambiguous {
                                reason: format!("WS stream lost during sendtx: {reason}"),
                            });
                        }
                        WsExecEvent::ConnectFailed { reason, .. } => {
                            self.exec_stream_healthy = false;
                            self.mark_lane_ambiguous(api_key_index, nonce, now_ms);
                            return Ok(LighterWsTxOutcome::Ambiguous {
                                reason: format!("WS connect failed during sendtx: {reason}"),
                            });
                        }
                        WsExecEvent::UnmatchedProtocolError { message, .. } => {
                            self.mark_lane_ambiguous(api_key_index, nonce, now_ms);
                            return Ok(LighterWsTxOutcome::Ambiguous { reason: message });
                        }
                        WsExecEvent::Connected { .. } => {
                            self.exec_stream_healthy = true;
                            self.recompute_entry_blocked();
                        }
                        WsExecEvent::LatePostOutcome {
                            connection_epoch,
                            id,
                            client_id,
                            outcome,
                            ..
                        } => {
                            self.record_late_post_outcome(
                                LighterWsLateOutcome {
                                    connection_epoch,
                                    id,
                                    client_id,
                                    outcome,
                                },
                                None,
                            );
                        }
                        WsExecEvent::GracefulRollover { .. } => {
                            self.exec_stream_healthy = false;
                            self.recompute_entry_blocked();
                        }
                        WsExecEvent::CancelledLocally { .. } => {}
                    }
                }
                _ = tokio::time::sleep(deadline - now) => {
                    let reason = "WS sendtx reply timeout".to_owned();
                    self.mark_lane_ambiguous(api_key_index, nonce, now_ms);
                    return Ok(LighterWsTxOutcome::Ambiguous { reason });
                }
            }
        }
    }

    fn classify_ws_outcome(
        &mut self,
        api_key_index: i64,
        nonce: i64,
        now_ms: u64,
        outcome: crate::transport::ws_exec::PostOutcome,
    ) -> LighterWsTxOutcome {
        let (classified, ambiguous) = classify_post_outcome(outcome, &self.waf_breaker, now_ms);
        if ambiguous {
            self.mark_lane_ambiguous(api_key_index, nonce, now_ms);
        }
        classified
    }
}
