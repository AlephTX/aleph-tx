//! Bind a command to the session *before* waiting for channel capacity.
//! Only the socket worker advances the fence. Startup and a planned
//! rollover keep their queues. A failed connection invalidates both the
//! accepted queue and any producers still waiting to enter that queue.

use super::*;

#[derive(Default)]
pub(super) struct AdmissionFence(AtomicU64);

impl AdmissionFence {
    pub(super) fn ticket(&self) -> u64 {
        self.0.load(Ordering::Acquire)
    }

    pub(super) fn accepts(&self, ticket: u64) -> bool {
        ticket & 1 == 0 && ticket == self.ticket()
    }

    pub(super) fn disconnect(&self) {
        self.0.fetch_or(1, Ordering::Release);
    }

    pub(super) fn connected(&self) {
        let old = self.ticket();
        if old & 1 != 0 {
            // Never recycle an earlier generation, even on exhaustion.
            self.0.store(old.saturating_add(1), Ordering::Release);
        }
    }
}

/// If the worker unwinds or is cancelled, its final disconnect barrier
/// may never deliver outcomes. Require the same reconciliation as a lost
/// event, without inventing a drop count or a rejection for any order.
pub(super) struct WorkerGuard {
    metrics: Option<Arc<WsExecMetrics>>,
    // A receiver that sees EOF must already be able to see the alarm,
    // regardless of the drop order of the worker future's other fields.
    _events: mpsc::Sender<WsExecEvent>,
}

impl WorkerGuard {
    pub(super) fn new(metrics: Arc<WsExecMetrics>, events: mpsc::Sender<WsExecEvent>) -> Self {
        Self {
            metrics: Some(metrics),
            _events: events,
        }
    }

    pub(super) fn disarm(mut self) {
        self.metrics = None;
    }
}

impl Drop for WorkerGuard {
    fn drop(&mut self) {
        if let Some(metrics) = &self.metrics {
            metrics.worker_aborted.store(true, Ordering::Release);
            metrics.event_overflow.store(true, Ordering::Release);
        }
    }
}

/// Submission spans two queues separated by the worker's receive operation.
/// Keep these clocks local to the command. Never join by a reusable order ID.
pub(super) struct Submission {
    pub(super) ticket: u64,
    pub(super) requested: Instant,
    pub(super) enqueued: Instant,
}

pub(super) struct WorkerReceipt {
    pub(super) submission: Submission,
    pub(super) received: Instant,
}

/// High-water marks for completed WS frame writes in one priority lane.
/// Each maximum is independent. Do not sum peaks across different frames.
#[derive(Debug, Default)]
pub struct WsDispatchMetrics {
    pub frames: AtomicU64,
    pub max_capacity_wait_ns: AtomicU64,
    pub max_command_wait_ns: AtomicU64,
    pub max_lane_wait_ns: AtomicU64,
    pub max_encode_write_ns: AtomicU64,
}

impl WorkerReceipt {
    pub(super) fn record(
        self,
        metrics: &WsExecMetrics,
        lane: PriorityLane,
        dispatch: Instant,
        written: Instant,
    ) {
        let nanos = |a: Instant, b: Instant| {
            u64::try_from(b.duration_since(a).as_nanos()).unwrap_or(u64::MAX)
        };
        let capacity_wait_ns = nanos(self.submission.requested, self.submission.enqueued);
        let command_wait_ns = nanos(self.submission.enqueued, self.received);
        let lane_wait_ns = nanos(self.received, dispatch);
        let encode_write_ns = nanos(dispatch, written);
        let m = match lane {
            PriorityLane::Lane0High => &metrics.lane0_dispatch,
            PriorityLane::Lane1Normal => &metrics.lane1_dispatch,
        };
        m.max_capacity_wait_ns
            .fetch_max(capacity_wait_ns, Ordering::Relaxed);
        m.max_command_wait_ns
            .fetch_max(command_wait_ns, Ordering::Relaxed);
        m.max_lane_wait_ns
            .fetch_max(lane_wait_ns, Ordering::Relaxed);
        m.max_encode_write_ns
            .fetch_max(encode_write_ns, Ordering::Relaxed);
        m.frames.fetch_add(1, Ordering::Relaxed);
        tracing::trace!(
            ?lane,
            capacity_wait_ns,
            command_wait_ns,
            lane_wait_ns,
            encode_write_ns,
            "ws_frame_dispatch"
        );
    }
}

impl<Op: Send + 'static> TransportState<Op> {
    pub(super) fn handle_cmd<C: WsPostCodec<Op>>(&mut self, codec: &C, cmd: TransportCmd<Op>) {
        match cmd {
            TransportCmd::Submit {
                op,
                trace,
                tag,
                submission,
            } => {
                let received = Instant::now();
                if !self.fence.accepts(submission.ticket) {
                    let cid = tag.or_else(|| codec.client_id_of(&op).map(str::to_owned));
                    self.fail_unsent(cid, trace, "unsent: WS execution disconnected".to_owned());
                } else {
                    self.enqueue_with_coalescing(
                        codec,
                        QueuedOp {
                            op,
                            trace,
                            tag,
                            receipt: WorkerReceipt {
                                submission,
                                received,
                            },
                        },
                    );
                }
            }
            TransportCmd::Evict { client_id, reply } => {
                let evicted = self.evict_unsent_place(codec, &client_id);
                let _ = reply.send(evicted);
            }
            TransportCmd::Shutdown => self.shutdown = true,
        }
    }

    fn enqueue_with_coalescing<C: WsPostCodec<Op>>(&mut self, codec: &C, item: QueuedOp<Op>) {
        if let Some(cancel_cid) = codec.is_cancel_for(&item.op) {
            let pos = self
                .lane1
                .iter()
                .position(|q| codec.is_place_for(&q.op, cancel_cid));
            if let Some(pos) = pos {
                let evicted = self.lane1.remove(pos).expect("position exists");
                // Also drop any unsent modify for the same never-sent client_id if queued behind it.
                self.remove_coalesced_followers(codec, cancel_cid);
                self.metrics
                    .coalesced_locally
                    .fetch_add(1, Ordering::Relaxed);
                self.sync_queue_metrics();
                if let Some(place_tag) = evicted.tag {
                    self.emit(WsExecEvent::CancelledLocally {
                        client_id: place_tag,
                        trace: evicted.trace,
                    });
                }
                let client_id = item.tag.unwrap_or_else(|| cancel_cid.to_owned());
                self.emit(WsExecEvent::CancelledLocally {
                    client_id,
                    trace: item.trace,
                });
                return;
            }
        }
        // Each lane has its own cap, so a full Lane 1 never refuses a Lane-0 cancel. Overflow
        // is failed as unsent (never silently dropped) so the caller keeps the risk.
        let lane = codec.lane_of(&item.op);
        let (queue, cap) = match lane {
            PriorityLane::Lane0High => (&mut self.lane0, self.queue_limits.lane0),
            PriorityLane::Lane1Normal => (&mut self.lane1, self.queue_limits.lane1),
        };
        if queue.len() >= cap {
            self.metrics
                .lane_queue_overflow
                .fetch_add(1, Ordering::Relaxed);
            let cid = item
                .tag
                .or_else(|| codec.client_id_of(&item.op).map(str::to_owned));
            let message = match lane {
                PriorityLane::Lane0High => "unsent: Lane-0 queue full",
                PriorityLane::Lane1Normal => "unsent: Lane-1 queue full",
            };
            self.fail_unsent(cid, item.trace, message.to_owned());
            return;
        }
        queue.push_back(item);
        self.sync_queue_metrics();
    }
}
