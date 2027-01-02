use super::*;

/// Translate one WS event into its dual event, applying shared-state side effects
/// (health flag, IP cooldown latch, latency, uncertainty counter) immediately.
pub(super) fn map_ws_event<Op: Send + Sync + 'static>(
    ev: WsExecEvent,
    shared: &SharedState<Op>,
) -> DualExecEvent {
    match ev {
        WsExecEvent::Connected { connection_epoch } => {
            shared.ws_connected.store(true, Ordering::Release);
            DualExecEvent::WsConnected { connection_epoch }
        }
        WsExecEvent::GracefulRollover {
            connection_epoch,
            reason,
        } => {
            shared.ws_connected.store(false, Ordering::Release);
            DualExecEvent::WsGracefulRollover {
                connection_epoch,
                reason,
            }
        }
        WsExecEvent::StreamLost {
            connection_epoch,
            reason,
        } => {
            shared.ws_connected.store(false, Ordering::Release);
            DualExecEvent::WsStreamLost {
                connection_epoch,
                reason,
            }
        }
        WsExecEvent::ConnectFailed {
            last_connection_epoch,
            reason,
        } => {
            shared.ws_connected.store(false, Ordering::Release);
            DualExecEvent::WsConnectFailed {
                last_connection_epoch,
                reason,
            }
        }
        WsExecEvent::CancelledLocally { client_id, trace } => {
            DualExecEvent::CancelledLocally { client_id, trace }
        }
        WsExecEvent::PostSent {
            connection_epoch,
            id,
            client_id,
            lane,
            trace,
            written_at,
        } => DualExecEvent::WsPostSent {
            written_at,
            connection_epoch,
            id,
            client_id,
            lane,
            trace,
        },
        WsExecEvent::PostOutcome {
            connection_epoch,
            id,
            client_id,
            outcome,
            trace,
            reply_at,
        } => match outcome {
            PostOutcome::Uncertain { status, message } => {
                // NEVER auto-replay an already-dispatched order over HTTP.
                shared
                    .metrics
                    .uncertain_reconcile_count
                    .fetch_add(1, Ordering::Relaxed);
                DualExecEvent::UncertainNeedsReconcile {
                    reply_at,
                    channel: TransportChannel::Ws,
                    connection_epoch,
                    id,
                    client_id,
                    status,
                    message,
                    trace,
                }
            }
            PostOutcome::RateLimited429 {
                reason: RateLimitReason::Ip,
                retry_after_ms,
                message,
            } => {
                shared.ws_latency.record_trace(trace);
                let until = shared.latch_ip_cooldown(retry_after_ms);
                DualExecEvent::RateLimitedCooldown {
                    reply_at,
                    channel: TransportChannel::Ws,
                    connection_epoch,
                    id,
                    client_id,
                    retry_after_ms,
                    cooldown_until_ns: until,
                    message,
                }
            }
            other => {
                if other.has_venue_ack() {
                    shared.ws_latency.record_trace(trace);
                }
                DualExecEvent::WsOutcome {
                    reply_at,
                    connection_epoch,
                    id,
                    client_id,
                    outcome: other,
                    trace,
                }
            }
        },
        WsExecEvent::LatePostOutcome {
            connection_epoch,
            id,
            client_id,
            outcome,
            trace,
        } => {
            if let PostOutcome::RateLimited429 {
                reason: RateLimitReason::Ip,
                retry_after_ms,
                ..
            } = &outcome
            {
                shared.latch_ip_cooldown(*retry_after_ms);
            }
            DualExecEvent::WsLateOutcome {
                connection_epoch,
                id,
                client_id,
                outcome,
                trace,
            }
        }
        WsExecEvent::UnmatchedProtocolError {
            connection_epoch,
            message,
        } => DualExecEvent::WsUnmatchedProtocolError {
            connection_epoch,
            message,
        },
    }
}
