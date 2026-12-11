use super::{LighterErrorCode, NonceReuseWatchdog, SigningLane, SubmissionFailure, TradingError};
use crate::exchanges::lighter::ws_session::{LighterWsSession, LighterWsTxOutcome};
use anyhow::Result;

#[derive(Debug)]
pub(super) struct PendingNonce {
    pub(super) digest: [u8; 32],
    pub(super) submitted: bool,
}

impl NonceReuseWatchdog {
    pub(super) fn ws_candidate_floor(nonce: i64, ws_high_water: Option<i64>) -> i64 {
        ws_high_water.map_or(nonce, |high| high.saturating_add(1))
    }

    /// Record the contemporaneous WS candidate floor for an active REST 21104 rejection
    /// so key-scoped WS advancement can still recover without requiring REST `/nextNonce`.
    pub(super) fn attach_ws_candidate_floor(&mut self, nonce: i64, ws_high_water: Option<i64>) {
        if let Some(rejected) = self.rejected_nonce.as_mut()
            && rejected.nonce == nonce
            && rejected.ws_candidate_floor.is_none()
        {
            rejected.ws_candidate_floor = Some(Self::ws_candidate_floor(nonce, ws_high_water));
        }
    }

    fn begin_send(&mut self, nonce: i64) -> bool {
        self.pending
            .get_mut(&nonce)
            .is_some_and(|pending| std::mem::replace(&mut pending.submitted, true))
    }

    pub(super) fn release_if_never_submitted(&mut self, nonce: i64) {
        if self
            .pending
            .get(&nonce)
            .is_some_and(|pending| !pending.submitted)
        {
            self.release_definitively_unconsumed(nonce);
        }
    }
}

impl SigningLane {
    // Mark the signed nonce before the first transport await, including cancellation of the future.
    pub(super) fn begin_single_send(&self, nonce: Option<i64>) -> Result<bool> {
        let mut watchdog = self.lock_watchdog()?;
        Ok(nonce.is_some_and(|n| watchdog.begin_send(n)))
    }

    pub(super) fn begin_batch_send(&self, base: i64, count: usize) -> Result<()> {
        let mut watchdog = self.lock_watchdog()?;
        for offset in 0..count {
            watchdog.begin_send(
                base.checked_add(i64::try_from(offset)?)
                    .ok_or_else(|| anyhow::anyhow!("batch nonce overflow"))?,
            );
        }
        Ok(())
    }

    pub(super) fn single_rest_rejection(
        &self,
        nonce: Option<i64>,
        previous_send: bool,
        failure: SubmissionFailure,
    ) -> Result<anyhow::Error> {
        let invalid = matches!(&failure, SubmissionFailure::Rejected(rej) if rej.error_code == LighterErrorCode::InvalidNonce);
        if let Some(n) = nonce {
            let mut watchdog = self.lock_watchdog()?;
            if invalid {
                watchdog.note_invalid_nonce(n, None);
            }
            if !previous_send && (invalid || failure.preserves_unconsumed_single_tx_nonce()) {
                watchdog.release_definitively_unconsumed(n);
            }
        }
        if previous_send && !matches!(failure, SubmissionFailure::Uncertain(_)) {
            return Ok(TradingError::SubmissionUncertain(format!(
                "retry rejected with unresolved prior submission: {}",
                failure.into_error()
            ))
            .into());
        }
        Ok(failure.into_error())
    }

    pub(super) fn single_ws_reply(
        &self,
        nonce: i64,
        previous_send: bool,
        reply: Result<LighterWsTxOutcome>,
        ws: &mut LighterWsSession,
        now_ms: u64,
    ) -> Result<LighterWsTxOutcome> {
        // submit_single_tx_traced returns Err only for validation and construction before enqueue.
        // Everything after enqueue has a typed outcome, including lost replies.
        let outcome =
            reply.unwrap_or_else(|err| LighterWsTxOutcome::DefinitiveRejectedUnconsumed {
                code: None,
                message: format!("WS submission failed before enqueue: {err}"),
            });
        if matches!(
            outcome,
            LighterWsTxOutcome::DefinitiveRejectedUnconsumed { .. }
                | LighterWsTxOutcome::RateLimited { .. }
        ) {
            if previous_send {
                ws.mark_lane_ambiguous(self.api_key_index, nonce, now_ms);
                return Ok(LighterWsTxOutcome::Ambiguous {
                    reason: "retry rejected with unresolved prior submission".into(),
                });
            }
            self.lock_watchdog()?.release_definitively_unconsumed(nonce);
        }
        Ok(outcome)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn local_failure_cannot_release_an_earlier_possible_submission() {
        let mut wd = NonceReuseWatchdog::new("synthetic", 7);
        wd.guard_before_sign(5, [1; 32]).unwrap();
        assert!(!wd.begin_send(5));
        wd.guard_before_sign(5, [1; 32]).unwrap();
        wd.release_if_never_submitted(5);
        assert!(wd.guard_before_sign(5, [2; 32]).is_err());
        assert!(wd.begin_send(5));
        wd.guard_before_sign(6, [3; 32]).unwrap();
        wd.release_if_never_submitted(6);
        assert!(wd.guard_before_sign(6, [4; 32]).is_ok());
    }
    #[tokio::test]
    async fn ws_pre_enqueue_error_releases_only_the_first_attempt() {
        use super::super::{LighterDomain, LighterTrading};
        use crate::exchanges::lighter::{
            rest_guard::RestWafCircuitBreaker, ws_codec::LighterWsCodec,
        };
        use crate::transport::ws_exec::{WsExecutionConfig, WsExecutionTransport};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (transport, exec_rx) = WsExecutionTransport::spawn(
            WsExecutionConfig::new(format!("ws://{address}")),
            LighterWsCodec::new(),
        )
        .unwrap();
        let (_private_tx, private_rx) = tokio::sync::mpsc::channel(4);
        let mut ws = LighterWsSession::from_parts(
            LighterDomain::CoreMainnet,
            7,
            10,
            None,
            private_rx,
            Some(transport),
            exec_rx,
            RestWafCircuitBreaker::new(),
        );
        let trading = LighterTrading::mock_multi_lane_test_client(
            &format!("http://{address}"),
            10,
            7,
            None,
            None,
        );
        let lane = &trading.maker_lane;
        for (nonce, had_prior_send) in [(5, false), (6, true)] {
            lane.guard_before_sign(nonce, [1; 32]).unwrap();
            if had_prior_send {
                assert!(!lane.begin_single_send(Some(nonce)).unwrap());
                lane.guard_before_sign(nonce, [1; 32]).unwrap();
            }
            let prior = lane.begin_single_send(Some(nonce)).unwrap();
            assert_eq!(prior, had_prior_send);
            let raw = ws
                .submit_single_tx(7, nonce, 14, "{".into(), true, None, 1000)
                .await;
            assert!(
                raw.as_ref()
                    .unwrap_err()
                    .to_string()
                    .contains("invalid signed Lighter tx_info JSON")
            );
            let outcome = lane
                .single_ws_reply(nonce, prior, raw, &mut ws, 1000)
                .unwrap();
            if had_prior_send {
                assert!(matches!(outcome, LighterWsTxOutcome::Ambiguous { .. }));
                assert!(lane.guard_before_sign(nonce, [2; 32]).is_err());
            } else {
                assert!(matches!(
                    outcome,
                    LighterWsTxOutcome::DefinitiveRejectedUnconsumed { code: None, .. }
                ));
                assert!(lane.guard_before_sign(nonce, [2; 32]).is_ok());
            }
            assert_eq!(ws.any_lane_reconciling(), had_prior_send);
        }
    }
}
