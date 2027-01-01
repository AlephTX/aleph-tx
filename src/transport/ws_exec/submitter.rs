use super::*;

impl<Op> Clone for WsExecSubmitter<Op> {
    fn clone(&self) -> Self {
        Self {
            cmd_tx: self.cmd_tx.clone(),
            fence: Arc::clone(&self.fence),
            metrics: Arc::clone(&self.metrics),
        }
    }
}

impl<Op: Send + 'static> WsExecSubmitter<Op> {
    /// Enqueue an operation, waiting for command-channel capacity.
    pub async fn submit(&self, op: Op, trace: [u64; 7]) -> Result<()> {
        self.submit_tagged(op, trace, None).await
    }

    pub(crate) async fn submit_tagged(
        &self,
        op: Op,
        trace: [u64; 7],
        tag: Option<String>,
    ) -> Result<()> {
        let ticket = self.fence.ticket();
        let requested = Instant::now();
        let permit = self
            .cmd_tx
            .reserve()
            .await
            .map_err(|_| anyhow!("WS execution transport closed"))?;
        Self::publish(permit, ticket, requested, op, trace, tag);
        Ok(())
    }

    pub fn try_submit(&self, op: Op, trace: [u64; 7]) -> Result<()> {
        self.try_submit_or_return(op, trace)
            .map_err(|_| anyhow!("WS execution transport command queue full/closed"))
    }

    /// Like [`Self::try_submit`] but hands the operation back when it was not accepted, so
    /// callers can route it elsewhere without cloning.
    pub fn try_submit_or_return(&self, op: Op, trace: [u64; 7]) -> std::result::Result<(), Op> {
        self.try_submit_tagged(op, trace, None)
    }

    pub(crate) fn try_submit_tagged(
        &self,
        op: Op,
        trace: [u64; 7],
        tag: Option<String>,
    ) -> std::result::Result<(), Op> {
        let ticket = self.fence.ticket();
        let requested = Instant::now();
        let Ok(permit) = self.cmd_tx.try_reserve() else {
            return Err(op);
        };
        Self::publish(permit, ticket, requested, op, trace, tag);
        Ok(())
    }

    fn publish(
        permit: mpsc::Permit<'_, TransportCmd<Op>>,
        ticket: u64,
        requested: Instant,
        op: Op,
        mut trace: [u64; 7],
        tag: Option<String>,
    ) {
        let submission = Submission {
            ticket,
            requested,
            enqueued: Instant::now(),
        };
        trace[LatencyTrace::STAGE_ENQUEUE] = now_unix_ns();
        permit.send(TransportCmd::Submit {
            op,
            trace,
            tag,
            submission,
        });
    }

    /// Ask the worker to drop any queued, never-written place for `client_id`.
    ///
    /// Commands are processed in order, so a place submitted before this call is either
    /// still queued (evicted) or already written (`NotQueued`). Use before cancelling the
    /// same client id over another channel.
    pub async fn evict_unsent(&self, client_id: &str, timeout: Duration) -> EvictOutcome {
        let (reply, rx) = oneshot::channel();
        let cmd = TransportCmd::Evict {
            client_id: client_id.to_owned(),
            reply,
        };
        let res = tokio::time::timeout(timeout, async {
            if self.cmd_tx.send(cmd).await.is_err() {
                // Worker gone: nothing queued can ever be written.
                return Some(false);
            }
            rx.await.ok()
        })
        .await;
        match res {
            Ok(Some(true)) => EvictOutcome::Evicted,
            Ok(Some(false)) => EvictOutcome::NotQueued,
            Ok(None) | Err(_) => EvictOutcome::NoReply,
        }
    }

    pub fn metrics(&self) -> &WsExecMetrics {
        &self.metrics
    }

    /// Shared handle to the metrics, for owners that outlive a borrow (dual router).
    pub fn metrics_arc(&self) -> Arc<WsExecMetrics> {
        Arc::clone(&self.metrics)
    }
}
