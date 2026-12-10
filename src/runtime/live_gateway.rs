//! Live execution gateway implementing [`aleph_exec::VenueGateway`] on top of
//! [`crate::transport::dual_exec::DualExecutionTransport`] and [`LatencyHistogram6`].

use crate::runtime::live_dispatch::{price_ticks_to_decimal, size_lots_to_decimal};
use crate::transport::{
    LatencyTrace as TransportTrace, PriorityLane,
    dual_exec::{
        DualDispatchOutcome, DualExecConfig, DualExecEvent, DualExecutionTransport, DualOpMeta,
        HttpFallbackExecutor, TraitOpInspector, TransportMode,
    },
    http_rest::RestOutcome,
    ws_exec::{PostOutcome, WsExecEvent, WsExecutionTransport},
};
use aleph_domain::{
    Clock, LatencyHistogram6, LatencyStage, LatencyTrace, MonotonicNs, PriceTicks, RejectEffect,
    VenueId, VenueMarketId,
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
use std::collections::BTreeMap;
use std::sync::Arc;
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

    async fn reconcile_open_orders(
        &self,
        market_id: VenueMarketId,
    ) -> Result<ReconcileSnapshot, GatewayError>;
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
    open_orders: BTreeMap<String, SimRestingOrder>,
    fill_watermark_unix_ns: u64,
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
            open_orders: BTreeMap::new(),
            fill_watermark_unix_ns: 0,
            ws_outcome_timeout: Duration::from_secs(5),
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

    /// Bridge `transport_trace` Unix-ns (`STAGE_ACK - STAGE_WRITE`) into `domain_trace`'s monotonic
    /// `WireToAck` stage (`MonotonicNs`) so downstream histograms match monotonic units.
    fn finish_latency_trace(&self, mut domain_trace: LatencyTrace, transport_trace: [u64; 7]) {
        let ack_mono = self.clock.now_monotonic_ns();
        let wire = transport_trace[TransportTrace::STAGE_WRITE];
        let ack = transport_trace[TransportTrace::STAGE_ACK];
        if wire > 0 && ack >= wire {
            let wire_to_ack_ns = ack - wire;
            let decision_mono = domain_trace.get(LatencyStage::StrategyDecision);
            let wire_mono = ack_mono.0.saturating_sub(wire_to_ack_ns).max(decision_mono);
            domain_trace.set_wire_sent(MonotonicNs(wire_mono));
        }
        domain_trace.set_venue_ack(ack_mono);
        self.latency.record_trace(&domain_trace);
    }

    async fn await_ws_outcome(&mut self, target_cid: &str) -> Result<RestOutcome, GatewayError> {
        let wait = async {
            while let Some(ev) = self.event_rx.recv().await {
                match ev {
                    DualExecEvent::WsOutcome {
                        client_id, outcome, ..
                    } if client_id.as_deref() == Some(target_cid) => {
                        return Ok(map_post_outcome_to_rest(outcome));
                    }
                    DualExecEvent::CancelledLocally { client_id, .. }
                        if client_id == target_cid =>
                    {
                        return Ok(RestOutcome::Confirmed200 {
                            body: String::new(),
                        });
                    }
                    DualExecEvent::UncertainNeedsReconcile { client_id, .. }
                        if client_id.as_deref() == Some(target_cid) =>
                    {
                        return Err(GatewayError::UncertainTimeout);
                    }
                    DualExecEvent::RateLimitedCooldown { retry_after_ms, .. } => {
                        return Err(GatewayError::RateLimited { retry_after_ms });
                    }
                    _ => {}
                }
            }
            Err(GatewayError::UncertainTimeout)
        };
        tokio::time::timeout(self.ws_outcome_timeout, wait)
            .await
            .unwrap_or(Err(GatewayError::UncertainTimeout))
    }

    async fn resolve_dispatch_outcome(
        &mut self,
        outcome: DualDispatchOutcome,
        target_cid: &str,
        domain_trace: LatencyTrace,
        transport_trace: [u64; 7],
    ) -> Result<Option<String>, GatewayError> {
        let res = match outcome {
            DualDispatchOutcome::CoalescedLocally => Ok(None),
            DualDispatchOutcome::ExecutedHttp(rest) => map_rest_error(rest).map(Some),
            DualDispatchOutcome::DispatchedWs => {
                let rest = self.await_ws_outcome(target_cid).await?;
                map_rest_error(rest).map(Some)
            }
            DualDispatchOutcome::DeferredByIpCooldown { retry_after_ms, .. }
            | DualDispatchOutcome::BlockedByIpCooldown { retry_after_ms, .. } => {
                Err(GatewayError::RateLimited { retry_after_ms })
            }
            DualDispatchOutcome::NotSentEvictionUnconfirmed => Err(GatewayError::UncertainTimeout),
        };
        self.finish_latency_trace(domain_trace, transport_trace);
        res
    }

    /// Async quote submission through [`DualExecutionTransport`].
    pub async fn submit_quote_async(
        &mut self,
        req: &OrderSubmitRequest,
    ) -> Result<OrderSubmitAck, GatewayError> {
        let (domain_trace, transport_trace) = self.build_initial_trace();
        let transport = self
            .transport
            .as_ref()
            .ok_or(GatewayError::UncertainTimeout)?;
        let outcome = transport
            .submit(LiveGatewayOp::SubmitQuote(req.clone()), transport_trace)
            .await
            .map_err(|e| GatewayError::Rejected {
                effect: RejectEffect::OriginalSurvives,
                reason: e.to_string(),
            })?;
        let Some(body) = self
            .resolve_dispatch_outcome(outcome, &req.client_id, domain_trace, transport_trace)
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
                self.fill_watermark_unix_ns = self.fill_watermark_unix_ns.max(f.timestamp_ns);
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
        let outcome =
            transport
                .submit(op, transport_trace)
                .await
                .map_err(|e| GatewayError::Rejected {
                    effect: RejectEffect::Unknown,
                    reason: e.to_string(),
                })?;
        let body_opt = self
            .resolve_dispatch_outcome(outcome, client_id, domain_trace, transport_trace)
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
        let snap = self.backend.reconcile_open_orders(market_id).await?;
        self.open_orders
            .retain(|_, order| order.market_id != market_id);
        for order in &snap.open_orders {
            self.open_orders
                .insert(order.client_id.clone(), order.clone());
        }
        self.fill_watermark_unix_ns = self.fill_watermark_unix_ns.max(snap.fill_watermark_unix_ns);
        Ok(snap)
    }

    /// Gracefully shut down the wrapped [`DualExecutionTransport`].
    pub async fn shutdown(mut self) {
        if let Some(transport) = self.transport.take() {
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
