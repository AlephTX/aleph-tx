use super::private_ws::{LighterWsFill, LighterWsOrder};
use super::rest_guard::RestWafCircuitBreaker;
use super::trading::{OrderDetail, recovery::HistoricalOrder};
use crate::transport::{RejectEffect, http_rest::RateLimitReason, ws_exec::PostOutcome};
use rust_decimal::Decimal;

/// Per-API-key-lane monotonic nonce state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LaneNonceState {
    Ready,
    Reconciling { ambiguous_nonce: i64, since_ms: u64 },
}

/// Result of submitting a single transaction via [`super::ws_session::LighterWsSession::submit_single_tx`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LighterWsTxOutcome {
    Confirmed {
        tx_hash_or_id: Option<String>,
    },
    DefinitiveRejectedUnconsumed {
        code: Option<i32>,
        message: String,
    },
    RateLimited {
        retry_after_ms: u64,
        message: String,
    },
    Ambiguous {
        reason: String,
    },
}

/// Late reconciliation reply received for an already timed-out `jsonapi/sendtx` request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LighterWsLateOutcome {
    pub connection_epoch: u64,
    pub id: u64,
    pub client_id: Option<String>,
    pub outcome: PostOutcome,
}

/// Summary returned by [`super::ws_session::LighterWsSession::drain_events`].
#[derive(Debug, Clone, Default)]
pub struct LighterWsDrainSummary {
    pub events_processed: usize,
    pub new_fills: Vec<LighterWsFill>,
    pub stream_lost_events: usize,
    pub connected_events: usize,
    pub unmatched_protocol_errors: usize,
    pub late_post_outcomes: Vec<LighterWsLateOutcome>,
    pub entry_blocked: bool,
}

pub(super) fn classify_post_outcome(
    outcome: PostOutcome,
    waf_breaker: &RestWafCircuitBreaker,
    now_ms: u64,
) -> (LighterWsTxOutcome, bool) {
    match outcome {
        PostOutcome::Confirmed200 { order_id, .. } | PostOutcome::Accepted202 { order_id, .. } => (
            LighterWsTxOutcome::Confirmed {
                tx_hash_or_id: order_id,
            },
            false,
        ),
        PostOutcome::TransmissionFailed { message } => (
            LighterWsTxOutcome::DefinitiveRejectedUnconsumed {
                code: None,
                message,
            },
            false,
        ),
        PostOutcome::RateLimited429 {
            reason,
            retry_after_ms,
            message,
        } => {
            if matches!(reason, RateLimitReason::Unknown(ref r) if r == "http_405")
                || RestWafCircuitBreaker::is_waf_or_405(None, &message)
            {
                waf_breaker.trip(format!("Lighter WS returned status 405: {message}"), now_ms);
            }
            (
                LighterWsTxOutcome::RateLimited {
                    retry_after_ms,
                    message,
                },
                false,
            )
        }
        PostOutcome::Rejected {
            code,
            message,
            effect,
            status,
        } => {
            if status == Some(405) {
                waf_breaker.trip(format!("Lighter WS returned status 405: {message}"), now_ms);
            }
            let code_num = code.as_deref().and_then(|s| s.parse::<i32>().ok());
            let pre_seq = matches!(effect, RejectEffect::OriginalSurvives)
                || code_num.is_some_and(|c| {
                    [
                        21104, 21108, 21109, 21110, 21120, 21711, 21301, 21706, 21739, 23000,
                    ]
                    .contains(&c)
                });
            if pre_seq {
                (
                    LighterWsTxOutcome::DefinitiveRejectedUnconsumed {
                        code: code_num,
                        message,
                    },
                    false,
                )
            } else {
                (LighterWsTxOutcome::Ambiguous { reason: message }, true)
            }
        }
        PostOutcome::OrderNotFound { message, .. } => (
            LighterWsTxOutcome::DefinitiveRejectedUnconsumed {
                code: None,
                message,
            },
            false,
        ),
        PostOutcome::Uncertain { message, .. } => {
            (LighterWsTxOutcome::Ambiguous { reason: message }, true)
        }
    }
}

pub(super) fn is_terminal_ws_status(status: &str) -> bool {
    matches!(status, "filled" | "canceled" | "rejected" | "expired")
        || status.starts_with("canceled-")
}

pub(super) fn ws_order_to_detail(o: &LighterWsOrder, fallback_acct: i64) -> OrderDetail {
    let filled_base = o
        .filled_base_amount
        .unwrap_or_else(|| (o.initial_base_amount - o.remaining_base_amount).max(Decimal::ZERO));
    let filled_quote = o.filled_quote_amount.unwrap_or(Decimal::ZERO);
    let side = o
        .side
        .clone()
        .unwrap_or_else(|| if o.is_ask { "sell" } else { "buy" }.to_owned());
    OrderDetail {
        order_index: o.order_index,
        client_order_index: o.client_order_index,
        order_id: if o.order_id.is_empty() {
            o.order_index.to_string()
        } else {
            o.order_id.clone()
        },
        market_index: o.market_index,
        owner_account_index: o.owner_account_index.unwrap_or(fallback_acct),
        initial_base_amount: o.initial_base_amount.normalize().to_string(),
        price: o.price.normalize().to_string(),
        nonce: o.nonce.unwrap_or(0),
        remaining_base_amount: o.remaining_base_amount.normalize().to_string(),
        is_ask: o.is_ask,
        base_size: 0,
        base_price: 0,
        filled_base_amount: filled_base.normalize().to_string(),
        filled_quote_amount: filled_quote.normalize().to_string(),
        side,
        order_type: o.order_type.clone().unwrap_or_else(|| "limit".to_owned()),
        time_in_force: o
            .time_in_force
            .clone()
            .unwrap_or_else(|| "good-till-time".to_owned()),
        reduce_only: o.reduce_only.unwrap_or(false),
        trigger_price: "0".to_owned(),
        order_expiry: 0,
        status: o.status.clone(),
        trigger_status: "na".to_owned(),
        block_height: 0,
        timestamp: i64::try_from(o.timestamp.unwrap_or(0)).unwrap_or(0),
        created_at: i64::try_from(o.created_at.unwrap_or(0)).unwrap_or(0),
        updated_at: i64::try_from(o.updated_at.unwrap_or(0)).unwrap_or(0),
    }
}

pub(super) fn ws_order_to_historical(
    o: &LighterWsOrder,
    fallback_acct: i64,
    frame_tx_time: Option<u64>,
) -> HistoricalOrder {
    let filled = o
        .filled_base_amount
        .unwrap_or_else(|| (o.initial_base_amount - o.remaining_base_amount).max(Decimal::ZERO));
    HistoricalOrder {
        client_order_index: o.client_order_index,
        market_index: o.market_index,
        owner_account_index: o.owner_account_index.unwrap_or(fallback_acct),
        status: o.status.clone(),
        filled_base_amount: filled,
        filled_quote_amount: o.filled_quote_amount,
        transaction_time: o.transaction_time.or(frame_tx_time).unwrap_or(0),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::exchanges::lighter::ws_codec::LighterWsCodec;
    use crate::transport::ws_exec::{WsPostCodec, WsRpcReply};

    #[test]
    fn ws_405_rate_limit_and_codec_reason_always_trip_waf_breaker() {
        let breaker = RestWafCircuitBreaker::new();
        let (out, amb) = classify_post_outcome(
            PostOutcome::RateLimited429 {
                reason: RateLimitReason::Unknown("http_405".to_owned()),
                retry_after_ms: 5_000,
                message: "request blocked".to_owned(),
            },
            &breaker,
            1_000,
        );
        assert!(!amb);
        assert!(matches!(out, LighterWsTxOutcome::RateLimited { .. }));
        assert!(breaker.is_tripped());

        let codec = LighterWsCodec::new();
        for frame in [
            r#"{"id":"1","code":405,"reason":"edge blocked"}"#,
            r#"{"id":"2","code":405,"reason":"edge blocked","message":"error 405"}"#,
        ] {
            let breaker2 = RestWafCircuitBreaker::new();
            match codec.classify_response(frame) {
                WsRpcReply::Outcome { outcome, .. } => {
                    match &outcome {
                        PostOutcome::RateLimited429 { message, .. } => {
                            assert!(message.contains("405"), "expected 405 tag in {message}");
                        }
                        other => panic!("expected 405 RateLimited429, got {other:?}"),
                    }
                    let (out2, amb2) = classify_post_outcome(outcome, &breaker2, 2_000);
                    assert!(!amb2);
                    assert!(matches!(out2, LighterWsTxOutcome::RateLimited { .. }));
                    assert!(breaker2.is_tripped(), "breaker did not trip for {frame}");
                }
                other => panic!("expected Outcome, got {other:?}"),
            }
        }
    }
}
