use super::{
    LighterErrorCode, NonceReuseWatchdog, RejectedLaneNonce, SigningLane, SubmissionFailure,
    TradingError,
};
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

    pub(super) fn has_matching_pending_digest(&self, nonce: i64, digest: [u8; 32]) -> bool {
        self.pending.get(&nonce).is_some_and(|p| p.digest == digest)
    }

    pub(super) fn note_invalid_nonce(&mut self, nonce: i64, ws_candidate_floor: Option<i64>) {
        self.rejected_nonce = Some(RejectedLaneNonce {
            nonce,
            ws_candidate_floor,
        });
    }

    pub(super) fn validate_ws_nonce(&self, nonce: i64) -> Result<()> {
        if let Some(rejected) = &self.rejected_nonce {
            anyhow::ensure!(
                rejected
                    .ws_candidate_floor
                    .is_some_and(|floor| nonce > floor)
                    && nonce > rejected.nonce,
                "WS next nonce {nonce} lacks new evidence after rejection on key {}",
                self.api_key_index
            );
        }
        self.validate_server_nonce(nonce)
    }
}

impl SigningLane {
    pub(super) fn matches_pending_digest(&self, nonce: i64, digest: [u8; 32]) -> Result<bool> {
        Ok(self
            .lock_watchdog()?
            .has_matching_pending_digest(nonce, digest))
    }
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

    #[tokio::test]
    async fn reconciling_cancel_allows_idempotent_rest_retry_and_clears_lane_while_blocking_conflicting_payloads()
     {
        use crate::exchange::{OrderParams, OrderType, Side};
        use crate::exchanges::lighter::private_ws::LighterPrivateWsEvent;
        use crate::exchanges::lighter::rest_guard::RestWafCircuitBreaker;
        use crate::exchanges::lighter::trading::{
            LighterDomain, LighterTrading, ws_ext::LighterLaneKind,
        };
        use crate::exchanges::lighter::ws_codec::LighterWsCodec;
        use crate::exchanges::lighter::ws_session::{LaneNonceState, LighterWsSession};
        use crate::transport::ws_exec::{WsExecutionConfig, WsExecutionTransport};
        use futures::StreamExt;
        use std::sync::{
            Arc,
            atomic::{AtomicI64, AtomicUsize, Ordering},
        };
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio_tungstenite::accept_async;

        let next_nonce = Arc::new(AtomicI64::new(5));
        let send_tx_hits = Arc::new(AtomicUsize::new(0));
        let next_nonce_bg = Arc::clone(&next_nonce);
        let send_tx_hits_bg = Arc::clone(&send_tx_hits);
        let http_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let http_addr = http_listener.local_addr().unwrap();
        let http_srv = tokio::spawn(async move {
            while let Ok((mut sock, _)) = http_listener.accept().await {
                let mut buf = [0_u8; 4096];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let body = if req.contains("POST /api/v1/sendTx") {
                    let hits = send_tx_hits_bg.fetch_add(1, Ordering::SeqCst);
                    if hits == 0 {
                        next_nonce_bg.store(6, Ordering::SeqCst);
                    } else {
                        next_nonce_bg.fetch_add(1, Ordering::SeqCst);
                    }
                    r#"{"code":200,"tx_hash":"0xrestcancelok"}"#.to_owned()
                } else {
                    let cur = next_nonce_bg.load(Ordering::SeqCst);
                    format!(r#"{{"code":200,"nonce":{cur}}}"#)
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });

        let ws_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ws_addr = ws_listener.local_addr().unwrap();
        let ws_srv = tokio::spawn(async move {
            while let Ok((stream, _)) = ws_listener.accept().await {
                let ws = accept_async(stream).await.unwrap();
                let (_write, mut read) = ws.split();
                tokio::spawn(async move { while read.next().await.is_some() {} });
            }
        });

        let mut exec_cfg = WsExecutionConfig::new(format!("ws://{ws_addr}"));
        exec_cfg.ack_timeout = std::time::Duration::from_millis(80);
        let (exec_ws, exec_rx) =
            WsExecutionTransport::spawn(exec_cfg, LighterWsCodec::new()).unwrap();
        let (priv_tx, priv_rx) = tokio::sync::mpsc::channel(16);
        let mut ws = LighterWsSession::from_parts(
            LighterDomain::RobinhoodMainnet,
            42,
            13,
            None,
            priv_rx,
            Some(exec_ws),
            exec_rx,
            RestWafCircuitBreaker::new(),
        );
        ws.set_ws_submit_timeout(std::time::Duration::from_millis(150));
        for ev in [
            LighterPrivateWsEvent::Orders {
                domain: LighterDomain::RobinhoodMainnet,
                channel: "account_all_orders/42".to_owned(),
                is_snapshot: true,
                orders: vec![],
                transaction_time: Some(1_000),
            },
            LighterPrivateWsEvent::Positions {
                domain: LighterDomain::RobinhoodMainnet,
                channel: "account_all_positions/42".to_owned(),
                is_snapshot: true,
                positions: vec![],
                transaction_time: Some(1_000),
            },
            LighterPrivateWsEvent::Connected {
                domain: LighterDomain::RobinhoodMainnet,
                connection_epoch: 1,
            },
        ] {
            priv_tx.send(ev).await.unwrap();
        }
        assert!(
            ws.wait_until_ready(std::time::Duration::from_secs(2))
                .await
                .unwrap()
        );

        let trading = LighterTrading::mock_multi_lane_test_client(
            &format!("http://{http_addr}"),
            13,
            4,
            None,
            None,
        );

        // 1. WS cancel times out -> lane 4 enters Reconciling at nonce 5, zero REST sendTx.
        let err1 = trading
            .cancel_order_ws_preferred(77, Some(&mut ws), 1_000)
            .await
            .unwrap_err();
        assert!(err1.to_string().contains("ack_timeout"), "{err1:#}");
        assert!(matches!(
            ws.lane_state(4),
            LaneNonceState::Reconciling {
                ambiguous_nonce: 5,
                ..
            }
        ));
        assert_eq!(send_tx_hits.load(Ordering::SeqCst), 0);

        // 2. Opening entry remains strictly blocked while Reconciling.
        let entry_err = trading
            .place_order_ws_preferred(
                OrderParams {
                    size: 0.04,
                    price: 690.0,
                    side: Side::Buy,
                    order_type: OrderType::PostOnly,
                    reduce_only: false,
                },
                Some(&mut ws),
                1_010,
                |_| Ok(()),
            )
            .await
            .unwrap_err();
        assert!(
            format!("{entry_err:?}").contains("Reconciling"),
            "{entry_err:?}"
        );
        assert_eq!(send_tx_hits.load(Ordering::SeqCst), 0);

        // 3. Conflicting cancel on different order (88) must still fail closed.
        let conflict_err = trading
            .cancel_order_ws_preferred(88, Some(&mut ws), 1_020)
            .await
            .unwrap_err();
        assert!(
            conflict_err
                .to_string()
                .contains("did not advance past ambiguous_nonce 5"),
            "{conflict_err:#}"
        );
        assert_eq!(send_tx_hits.load(Ordering::SeqCst), 0);

        // 4. Exact idempotent retry of cancel(77) re-submits over REST at nonce 5 and clears Reconciling.
        trading
            .cancel_order_ws_preferred(77, Some(&mut ws), 1_030)
            .await
            .expect("idempotent cancel REST retry must succeed and clear Reconciling");
        assert_eq!(send_tx_hits.load(Ordering::SeqCst), 1);
        assert!(!ws.any_lane_reconciling());

        // 5. Follow-up cancel(88) now observes advanced nonce 6 and executes cleanly.
        assert_eq!(
            trading
                .sync_lane_nonce_from_ws_or_rest(LighterLaneKind::Cancel, Some(&mut ws), 1_040)
                .await
                .unwrap(),
            6
        );
        trading
            .cancel_order_ws_preferred(88, None, 1_040)
            .await
            .expect("follow-up cancel after clearing Reconciling must succeed");
        assert_eq!(send_tx_hits.load(Ordering::SeqCst), 2);

        http_srv.abort();
        ws_srv.abort();
    }
}
