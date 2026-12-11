//! Live execution gateway implementing [`aleph_exec::VenueGateway`] on top of
//! [`crate::transport::dual_exec::DualExecutionTransport`] and [`LatencyHistogram6`].

mod evidence;

use crate::runtime::live_dispatch::{price_ticks_to_decimal, size_lots_to_decimal};
use crate::transport::{
    PriorityLane,
    dual_exec::{
        DualDispatchOutcome, DualExecConfig, DualExecEvent, DualExecutionTransport, DualOpMeta,
        HttpFallbackExecutor, TraitOpInspector, TransportChannel, TransportMode,
    },
    http_rest::RestOutcome,
    ws_exec::{PostOutcome, WsExecEvent, WsExecutionTransport},
};
use aleph_domain::{
    Clock, LatencyHistogram6, LatencyTrace, PriceTicks, RejectEffect, VenueId, VenueMarketId,
};
use aleph_exec::{
    CancelAck, CancelledOrRejected, DispatchedOrder, GatewayError, JournaledIntent, OmsFill,
    OmsTimeInForce, OrderSubmitAck, OrderSubmitRequest, ReconcileSnapshot, SimRestingOrder,
    VenueGateway,
};
use anyhow::Result;
use async_trait::async_trait;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use tokio::runtime::{Builder as RuntimeBuilder, Handle, Runtime, RuntimeFlavor};
use tokio::sync::mpsc;

/// Operation envelope routed through [`DualExecutionTransport`] by [`LiveVenueGateway`].
#[derive(Debug, Clone)]
pub enum LiveGatewayOp {
    SubmitQuote(OrderSubmitRequest),
    CancelOrder {
        market_id: VenueMarketId,
        client_id: String,
        order_id: Option<String>,
    },
}

impl DualOpMeta for LiveGatewayOp {
    fn lane(&self) -> PriorityLane {
        match self {
            Self::SubmitQuote(_) => PriorityLane::Lane1Normal,
            Self::CancelOrder { .. } => PriorityLane::Lane0High,
        }
    }

    fn is_idempotent_fallback_safe(&self) -> bool {
        matches!(self, Self::CancelOrder { .. })
    }

    fn client_id(&self) -> Option<&str> {
        match self {
            Self::SubmitQuote(req) => Some(&req.client_id),
            Self::CancelOrder { client_id, .. } => Some(client_id),
        }
    }
}

/// Canonical JSON payload returned in `RestOutcome::Confirmed200` / `Accepted202` for quote submission.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LiveSubmitPayload {
    pub order_id: String,
    #[serde(default)]
    pub fills: Vec<LiveFillPayload>,
}

/// Canonical JSON fill entry inside [`LiveSubmitPayload`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LiveFillPayload {
    pub trade_id: String,
    #[serde(default)]
    pub order_id: Option<String>,
    #[serde(with = "rust_decimal::serde::str")]
    pub fill_qty: Decimal,
    #[serde(with = "rust_decimal::serde::str")]
    pub fill_price: Decimal,
    #[serde(with = "rust_decimal::serde::str")]
    pub fee: Decimal,
    pub timestamp_ns: u64,
}

/// Canonical JSON payload returned in `RestOutcome::Confirmed200` / `Accepted202` for order cancellation.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LiveCancelPayload {
    #[serde(default)]
    pub order_id: Option<String>,
    #[serde(with = "rust_decimal::serde::str")]
    pub venue_filled_qty: Decimal,
}

/// Async venue adapter backing [`LiveVenueGateway`]'s HTTP fallback and open-order reconciliation.
#[async_trait]
pub trait LiveGatewayBackend: Send + Sync + 'static {
    async fn execute_http_op(&self, op: &LiveGatewayOp, trace: [u64; 7]) -> RestOutcome;

    /// Return a complete venue snapshot for this market, with the time through which fills
    /// are accounted for. A backend lacking authoritative order or fill data must return Err.
    async fn reconcile_open_orders(
        &self,
        market_id: VenueMarketId,
    ) -> Result<ReconcileSnapshot, GatewayError>;
}

/// Routes whose orders and reconciliation run through direct leg executors use this backend.
pub(crate) struct DirectLegGatewayBackend;

#[async_trait]
impl LiveGatewayBackend for DirectLegGatewayBackend {
    async fn execute_http_op(&self, _op: &LiveGatewayOp, _trace: [u64; 7]) -> RestOutcome {
        RestOutcome::Rejected {
            status: 501,
            message: "direct leg executors handle REST dispatch".into(),
        }
    }

    async fn reconcile_open_orders(
        &self,
        _market_id: VenueMarketId,
    ) -> Result<ReconcileSnapshot, GatewayError> {
        Err(GatewayError::Rejected { effect: RejectEffect::Unknown,
            reason: "authoritative order and fill reconciliation is unavailable on the direct leg gateway".into() })
    }
}

struct BackendHttpExecutor {
    backend: Arc<dyn LiveGatewayBackend>,
}

#[async_trait]
impl HttpFallbackExecutor<LiveGatewayOp> for BackendHttpExecutor {
    async fn execute_http(&self, op: &LiveGatewayOp, trace: [u64; 7]) -> RestOutcome {
        self.backend.execute_http_op(op, trace).await
    }
}

/// Production [`VenueGateway<C>`] backed by [`DualExecutionTransport`], runtime open-order state,
/// and a 6-stage lock-free [`LatencyHistogram6`].
pub struct LiveVenueGateway<C: Clock + 'static> {
    venue_id: VenueId,
    clock: C,
    transport: Option<DualExecutionTransport<LiveGatewayOp>>,
    event_rx: mpsc::Receiver<DualExecEvent>,
    backend: Arc<dyn LiveGatewayBackend>,
    latency: Arc<LatencyHistogram6>,
    last_hedge_rtt_ns: AtomicU64,
    open_orders: BTreeMap<String, SimRestingOrder>,
    market_fill_watermarks: BTreeMap<VenueMarketId, u64>,
    market_snapshot_times: BTreeMap<VenueMarketId, u64>,
    next_post_id: u64,
    pending_evidence: VecDeque<(VenueMarketId, DualExecEvent)>,
    overflowed_markets: BTreeMap<VenueMarketId, u64>,
    seen_transport_drops: u64,
    seen_overflow_latch: bool,
    global_overflow_at_ns: Option<u64>,
    reconciled_after_global_overflow: BTreeSet<VenueMarketId>,
    deferred_tags: BTreeSet<String>,
    evidence_capacity: usize,
    ws_outcome_timeout: Duration,
    _owned_runtime: Option<Arc<Runtime>>,
    runtime_handle: Handle,
}

impl<C: Clock + 'static> LiveVenueGateway<C> {
    /// Construct a [`LiveVenueGateway`] wrapping an optional WS transport and HTTP fallback backend.
    pub fn new(
        venue_id: VenueId,
        clock: C,
        cfg: DualExecConfig,
        ws: Option<(
            WsExecutionTransport<LiveGatewayOp>,
            mpsc::Receiver<WsExecEvent>,
        )>,
        backend: Arc<dyn LiveGatewayBackend>,
    ) -> Result<Self> {
        let (_owned_runtime, runtime_handle) = match Handle::try_current() {
            Ok(h) => (None, h),
            Err(_) => {
                let rt = Arc::new(RuntimeBuilder::new_multi_thread().enable_all().build()?);
                let h = rt.handle().clone();
                (Some(rt), h)
            }
        };
        let http_executor: Arc<dyn HttpFallbackExecutor<LiveGatewayOp>> =
            Arc::new(BackendHttpExecutor {
                backend: Arc::clone(&backend),
            });
        let _guard = runtime_handle.enter();
        let evidence_capacity = cfg.event_channel_capacity.max(1);
        let (transport, event_rx) = DualExecutionTransport::with_clock(
            cfg,
            ws,
            http_executor,
            Arc::new(TraitOpInspector),
            clock.clone(),
        )?;
        Ok(Self {
            venue_id,
            clock,
            transport: Some(transport),
            event_rx,
            backend,
            latency: Arc::new(LatencyHistogram6::new()),
            last_hedge_rtt_ns: AtomicU64::new(0),
            open_orders: BTreeMap::new(),
            market_fill_watermarks: BTreeMap::new(),
            market_snapshot_times: BTreeMap::new(),
            ws_outcome_timeout: Duration::from_secs(5),
            next_post_id: 0,
            pending_evidence: VecDeque::new(),
            overflowed_markets: BTreeMap::new(),
            seen_transport_drops: 0,
            seen_overflow_latch: false,
            global_overflow_at_ns: None,
            reconciled_after_global_overflow: BTreeSet::new(),
            deferred_tags: BTreeSet::new(),
            evidence_capacity,
            _owned_runtime,
            runtime_handle,
        })
    }

    /// Construct an HTTP-only [`LiveVenueGateway`] using [`DualExecConfig::new(TransportMode::HttpOnly)`].
    pub fn http_only(
        venue_id: VenueId,
        clock: C,
        backend: Arc<dyn LiveGatewayBackend>,
    ) -> Result<Self> {
        Self::new(
            venue_id,
            clock,
            DualExecConfig::new(TransportMode::HttpOnly),
            None,
            backend,
        )
    }

    /// Access the 6-stage pipeline latency histogram.
    #[must_use]
    pub fn latency_histogram(&self) -> &LatencyHistogram6 {
        &self.latency
    }

    /// Record an external multi-stage [`LatencyTrace`] into the gateway's [`LatencyHistogram6`].
    pub fn record_stage_trace(&self, trace: &LatencyTrace) {
        self.latency.record_trace(trace);
    }

    /// Record an external hedge-leg [`LatencyTrace`] and cache its venue-acked RTT for strategy admission.
    pub fn record_hedge_stage_trace(&self, trace: &LatencyTrace) {
        self.record_stage_trace(trace);
        if let Some(rtt_ns) = trace
            .stage_delta_ns(
                aleph_domain::LatencyStage::WireSent,
                aleph_domain::LatencyStage::VenueAck,
            )
            .or_else(|| {
                trace.stage_delta_ns(
                    aleph_domain::LatencyStage::StrategyDecision,
                    aleph_domain::LatencyStage::VenueAck,
                )
            })
            .filter(|&ns| ns > 0)
        {
            self.last_hedge_rtt_ns.store(rtt_ns, Ordering::Release);
        }
    }

    /// Consume at most one newly observed hedge RTT sample in milliseconds.
    #[must_use]
    pub fn take_last_hedge_rtt_ms(&self) -> Option<f64> {
        let ns = self.last_hedge_rtt_ns.swap(0, Ordering::AcqRel);
        (ns > 0).then(|| ns as f64 / 1_000_000.0)
    }

    /// Number of currently cached resting orders.
    #[must_use]
    pub fn open_order_count(&self) -> usize {
        self.open_orders.len()
    }

    /// Wait up to `timeout` for the underlying WS transport to emit `WsConnected`.
    pub async fn wait_ws_connected(&mut self, timeout: Duration) -> bool {
        if self
            .transport
            .as_ref()
            .is_some_and(DualExecutionTransport::is_ws_healthy)
        {
            return true;
        }
        let wait = async {
            while let Some(ev) = self.event_rx.recv().await {
                if matches!(ev, DualExecEvent::WsConnected { .. }) {
                    return true;
                }
                self.remember(ev);
            }
            false
        };
        tokio::time::timeout(timeout, wait).await.unwrap_or(false)
    }

    /// Whether the underlying [`DualExecutionTransport`] is currently in shared IP 429 cooldown.
    #[must_use]
    pub fn is_in_ip_cooldown(&self) -> bool {
        self.transport
            .as_ref()
            .is_some_and(DualExecutionTransport::is_in_ip_cooldown)
    }

    /// Stamp initial `domain_trace` (`MonotonicNs`) alongside `transport_trace` (Unix wall-clock
    /// ns deltas from `now_unix_ns`) for simultaneous cross-domain transport/execution tracing.
    fn build_initial_trace(&self) -> (LatencyTrace, [u64; 7]) {
        let mono = self.clock.now_monotonic_ns();
        let unix = self.clock.now_unix_ns();
        let mut domain_trace = LatencyTrace::new();
        domain_trace.set_strategy_decision(mono);
        domain_trace.set_risk_admitted(mono);

        let mut transport_trace = [0_u64; 7];
        transport_trace[..3].fill(unix);
        (domain_trace, transport_trace)
    }

    async fn await_ws_outcome(
        &mut self,
        request_tag: &str,
        domain: &mut LatencyTrace,
    ) -> Result<Option<RestOutcome>, GatewayError> {
        let timeout = self.ws_outcome_timeout;
        let wait = async {
            while let Some(ev) = self.event_rx.recv().await {
                match ev {
                    DualExecEvent::WsPostSent {
                        client_id,
                        written_at,
                        ..
                    } if client_id.as_deref() == Some(request_tag) => {
                        if let Some(wire) = self.clock.monotonic_at(written_at) {
                            domain.set_wire_sent(wire);
                        }
                    }
                    DualExecEvent::WsOutcome {
                        client_id,
                        outcome,
                        reply_at,
                        ..
                    } if client_id.as_deref() == Some(request_tag) => {
                        if outcome.has_venue_ack()
                            && let Some(at) = reply_at.and_then(|at| self.clock.monotonic_at(at))
                        {
                            domain.set_venue_ack(at);
                        }
                        return Ok(Some(map_post_outcome_to_rest(outcome)));
                    }
                    DualExecEvent::CancelledLocally { client_id, .. }
                        if client_id == request_tag =>
                    {
                        return Ok(None);
                    }
                    DualExecEvent::UncertainNeedsReconcile {
                        channel: TransportChannel::Ws,
                        client_id,
                        ..
                    } if client_id.as_deref() == Some(request_tag) => {
                        return Err(GatewayError::UncertainTimeout);
                    }
                    DualExecEvent::RateLimitedCooldown {
                        channel: TransportChannel::Ws,
                        client_id,
                        reply_at: Some(reply_at),
                        retry_after_ms,
                        ..
                    } if client_id.as_deref() == Some(request_tag) => {
                        if let Some(at) = self.clock.monotonic_at(reply_at) {
                            domain.set_venue_ack(at);
                        }
                        return Err(GatewayError::RateLimited { retry_after_ms });
                    }
                    other => self.remember(other),
                }
            }
            Err(GatewayError::UncertainTimeout)
        };
        tokio::time::timeout(timeout, wait)
            .await
            .unwrap_or(Err(GatewayError::UncertainTimeout))
    }

    async fn resolve_dispatch_outcome(
        &mut self,
        outcome: DualDispatchOutcome,
        request_tag: &str,
        mut domain_trace: LatencyTrace,
    ) -> Result<Option<String>, GatewayError> {
        let res = match outcome {
            DualDispatchOutcome::CoalescedLocally => Ok(None),
            DualDispatchOutcome::ExecutedHttp(rest) => {
                self.collect_available();
                if rest.has_venue_ack() {
                    domain_trace.set_venue_ack(self.clock.now_monotonic_ns());
                }
                map_rest_error(rest).map(Some)
            }
            DualDispatchOutcome::DispatchedWs => self
                .await_ws_outcome(request_tag, &mut domain_trace)
                .await
                .and_then(|rest| rest.map(map_rest_error).transpose()),
            DualDispatchOutcome::DeferredByIpCooldown { retry_after_ms, .. } => {
                self.deferred_tags.insert(request_tag.to_owned());
                Err(GatewayError::RateLimited { retry_after_ms })
            }
            DualDispatchOutcome::BlockedByIpCooldown { retry_after_ms, .. } => {
                Err(GatewayError::RateLimited { retry_after_ms })
            }
            DualDispatchOutcome::NotSentEvictionUnconfirmed => Err(GatewayError::UncertainTimeout),
        };
        self.latency.record_trace(&domain_trace);
        res
    }

    /// Async quote submission through [`DualExecutionTransport`].
    pub async fn submit_quote_async(
        &mut self,
        req: &OrderSubmitRequest,
    ) -> Result<OrderSubmitAck, GatewayError> {
        let request_tag = self.next_request_tag(&req.client_id, req.market_id)?;
        if !req.reduce_only && self.market_overflow_gap(req.market_id).is_some() {
            self.reconcile_open_orders_async(req.market_id).await?;
        }
        let (domain_trace, transport_trace) = self.build_initial_trace();
        let transport = self
            .transport
            .as_ref()
            .ok_or(GatewayError::UncertainTimeout)?;
        let outcome = transport
            .submit_tagged(
                LiveGatewayOp::SubmitQuote(req.clone()),
                transport_trace,
                Some(request_tag.clone()),
            )
            .await
            .map_err(|e| GatewayError::Rejected {
                effect: RejectEffect::OriginalSurvives,
                reason: e.to_string(),
            })?;
        let Some(body) = self
            .resolve_dispatch_outcome(outcome, &request_tag, domain_trace)
            .await?
        else {
            return Err(GatewayError::UncertainTimeout);
        };
        let payload: LiveSubmitPayload =
            serde_json::from_str(&body).unwrap_or_else(|_| LiveSubmitPayload {
                order_id: format!("live-{}", req.client_id),
                fills: Vec::new(),
            });
        let fills = payload
            .fills
            .into_iter()
            .map(|f| {
                // Keep fill watermarks in the gateway's local clock epoch so a slightly ahead
                // venue clock cannot make ReconcileSnapshot.fill_watermark_unix_ns <= observed_unix_ns
                // unsatisfiable.
                let watermark = self
                    .market_fill_watermarks
                    .entry(req.market_id)
                    .or_default();
                let bounded_ts = f.timestamp_ns.min(self.clock.now_unix_ns());
                *watermark = (*watermark).max(bounded_ts);
                OmsFill {
                    trade_id: f.trade_id,
                    order_id: f.order_id.or_else(|| Some(payload.order_id.clone())),
                    client_id: Some(req.client_id.clone()),
                    venue_id: self.venue_id,
                    market_id: req.market_id,
                    side: req.side,
                    fill_qty: f.fill_qty,
                    fill_price: f.fill_price,
                    fee: f.fee,
                    timestamp_ns: f.timestamp_ns,
                }
            })
            .collect::<Vec<_>>();

        let filled_sum: Decimal = fills.iter().map(|f| f.fill_qty).sum();
        if !matches!(req.time_in_force, OmsTimeInForce::Ioc | OmsTimeInForce::Fok)
            && filled_sum < req.qty
        {
            self.open_orders.insert(
                req.client_id.clone(),
                SimRestingOrder {
                    client_id: req.client_id.clone(),
                    order_id: payload.order_id.clone(),
                    market_id: req.market_id,
                    side: req.side,
                    price: req.price,
                    original_qty: req.qty,
                    filled_qty: filled_sum,
                },
            );
        }

        Ok(OrderSubmitAck {
            client_id: req.client_id.clone(),
            order_id: payload.order_id,
            ack_mono_ns: self.clock.now_monotonic_ns(),
            ack_unix_ns: self.clock.now_unix_ns(),
            fills,
        })
    }

    /// Submit a consuming [`JournaledIntent`] converting typed [`PriceTicks`]/[`SizeLots`] to
    /// [`OrderSubmitRequest`], guaranteeing RAII [`ReleaseGuard`] rollback on transport/reject/timeout.
    pub async fn submit_journaled_intent_async(
        &mut self,
        intent: JournaledIntent,
        price_ticks: PriceTicks,
        tick_size: Decimal,
        lot_size: Decimal,
        time_in_force: OmsTimeInForce,
        post_only: bool,
    ) -> std::result::Result<(DispatchedOrder, OrderSubmitAck), (CancelledOrRejected, GatewayError)>
    {
        if post_only && matches!(time_in_force, OmsTimeInForce::Ioc | OmsTimeInForce::Fok) {
            let reason = "post_only cannot be combined with IOC/FOK time_in_force".to_owned();
            let cancelled = intent.rollback(reason.clone());
            return Err((
                cancelled,
                GatewayError::Rejected {
                    effect: RejectEffect::OriginalSurvives,
                    reason,
                },
            ));
        }
        let price = match price_ticks_to_decimal(price_ticks, tick_size) {
            Ok(p) => p,
            Err(err) => {
                let reason = format!("invalid_price_ticks:{err}");
                let cancelled = intent.rollback(reason.clone());
                return Err((
                    cancelled,
                    GatewayError::Rejected {
                        effect: RejectEffect::OriginalSurvives,
                        reason,
                    },
                ));
            }
        };
        let qty = match size_lots_to_decimal(intent.draft().lots, lot_size) {
            Ok(q) => q,
            Err(err) => {
                let reason = format!("invalid_size_lots:{err}");
                let cancelled = intent.rollback(reason.clone());
                return Err((
                    cancelled,
                    GatewayError::Rejected {
                        effect: RejectEffect::OriginalSurvives,
                        reason,
                    },
                ));
            }
        };
        let req = {
            let draft = intent.draft();
            OrderSubmitRequest {
                client_id: draft.client_id.clone(),
                market_id: draft.market_id,
                side: draft.side,
                time_in_force: if post_only {
                    OmsTimeInForce::Alo
                } else {
                    time_in_force
                },
                reduce_only: draft.reduce_only,
                price,
                qty,
            }
        };
        match self.submit_quote_async(&req).await {
            Ok(ack) => Ok((intent.into_dispatched(self.clock.now_monotonic_ns()), ack)),
            Err(err) => {
                let cancelled = intent.rollback(format!("gateway_submit_failed:{err}"));
                Err((cancelled, err))
            }
        }
    }

    /// Async order cancellation through [`DualExecutionTransport`] (Lane 0 preemptive).
    pub async fn cancel_order_async(
        &mut self,
        market_id: VenueMarketId,
        client_id: &str,
        order_id: Option<&str>,
    ) -> Result<CancelAck, GatewayError> {
        let request_tag = self.next_request_tag(client_id, market_id)?;
        let (domain_trace, transport_trace) = self.build_initial_trace();
        let transport = self
            .transport
            .as_ref()
            .ok_or(GatewayError::UncertainTimeout)?;
        let op = LiveGatewayOp::CancelOrder {
            market_id,
            client_id: client_id.to_owned(),
            order_id: order_id.map(str::to_owned),
        };
        let outcome = transport
            .submit_tagged(op, transport_trace, Some(request_tag.clone()))
            .await
            .map_err(|e| GatewayError::Rejected {
                effect: RejectEffect::Unknown,
                reason: e.to_string(),
            })?;
        let body_opt = self
            .resolve_dispatch_outcome(outcome, &request_tag, domain_trace)
            .await?;
        let (order_id_out, filled_qty) = match body_opt {
            None => (order_id.map(str::to_owned), Decimal::ZERO),
            Some(body) => {
                let payload: LiveCancelPayload =
                    serde_json::from_str(&body).unwrap_or_else(|_| LiveCancelPayload {
                        order_id: order_id.map(str::to_owned),
                        venue_filled_qty: Decimal::ZERO,
                    });
                (payload.order_id, payload.venue_filled_qty)
            }
        };
        let removed = self.open_orders.remove(client_id);
        Ok(CancelAck {
            client_id: client_id.to_owned(),
            order_id: order_id_out.or_else(|| removed.map(|o| o.order_id)),
            cancel_mono_ns: self.clock.now_monotonic_ns(),
            venue_filled_qty: filled_qty,
        })
    }

    /// Async open-orders reconciliation refreshing cached resting orders.
    pub async fn reconcile_open_orders_async(
        &mut self,
        market_id: VenueMarketId,
    ) -> Result<ReconcileSnapshot, GatewayError> {
        self.collect_available();
        let snap = self.backend.reconcile_open_orders(market_id).await?;
        self.apply_snapshot(market_id, &snap)?;
        Ok(snap)
    }

    /// Gracefully shut down the wrapped [`DualExecutionTransport`].
    pub async fn shutdown(self) {
        let Self {
            mut transport,
            event_rx,
            ..
        } = self;
        drop(event_rx);
        if let Some(transport) = transport.take() {
            transport.shutdown().await;
        }
    }
}

fn run_sync<F: std::future::Future>(handle: &Handle, fut: F) -> F::Output {
    match Handle::try_current() {
        Ok(curr) if curr.runtime_flavor() == RuntimeFlavor::MultiThread => {
            tokio::task::block_in_place(|| handle.block_on(fut))
        }
        Ok(_) | Err(_) => handle.block_on(fut),
    }
}

impl<C: Clock + 'static> VenueGateway<C> for LiveVenueGateway<C> {
    fn venue_id(&self) -> VenueId {
        self.venue_id
    }

    fn clock(&self) -> &C {
        &self.clock
    }

    fn submit_quote(&mut self, req: &OrderSubmitRequest) -> Result<OrderSubmitAck, GatewayError> {
        let handle = self.runtime_handle.clone();
        run_sync(&handle, self.submit_quote_async(req))
    }

    fn cancel_order(
        &mut self,
        market_id: VenueMarketId,
        client_id: &str,
        order_id: Option<&str>,
    ) -> Result<CancelAck, GatewayError> {
        let handle = self.runtime_handle.clone();
        run_sync(
            &handle,
            self.cancel_order_async(market_id, client_id, order_id),
        )
    }

    fn reconcile_open_orders(
        &mut self,
        market_id: VenueMarketId,
    ) -> Result<ReconcileSnapshot, GatewayError> {
        let handle = self.runtime_handle.clone();
        run_sync(&handle, self.reconcile_open_orders_async(market_id))
    }
}

fn map_post_outcome_to_rest(outcome: PostOutcome) -> RestOutcome {
    match outcome {
        PostOutcome::Confirmed200 { order_id, client_id, status } => RestOutcome::Confirmed200 {
            body: serde_json::json!({ "order_id": order_id.or(client_id).unwrap_or_default(), "status": status, "fills": [] }).to_string(),
        },
        PostOutcome::Accepted202 { order_id, client_id } => RestOutcome::Accepted202 {
            body: serde_json::json!({ "order_id": order_id.or(client_id).unwrap_or_default(), "fills": [] }).to_string(),
        },
        PostOutcome::TransmissionFailed { message } => RestOutcome::TransmissionFailed { message },
        PostOutcome::RateLimited429 { reason, retry_after_ms, message } => {
            RestOutcome::RateLimited429 { reason, retry_after_ms, message }
        }
        PostOutcome::OrderNotFound { message, .. } => RestOutcome::Rejected { status: 404, message },
        PostOutcome::Rejected { status, message, .. } => RestOutcome::Rejected { status: status.unwrap_or(400), message },
        PostOutcome::Uncertain { status, message } => RestOutcome::Uncertain { status, message },
    }
}

fn map_rest_error(rest: RestOutcome) -> Result<String, GatewayError> {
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
            Err(GatewayError::Rejected {
                effect: RejectEffect::OriginalSurvives,
                reason: format!("HTTP {status}: {message}"),
            })
        }
    }
}

#[cfg(test)]
#[path = "live_gateway_tests.rs"]
mod tests;
