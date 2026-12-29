//! Arcus WebSocket execution codec (`ArcusGatewayWsCodec`) and HTTP/reconciliation
//! backend (`ArcusLiveGatewayBackend`) connecting [`crate::exchanges::arcus::ws_codec::ArcusWsCodec`]
//! and [`crate::exchanges::arcus::ArcusTrading`] to [`crate::runtime::live_gateway::LiveVenueGateway`].
//!
//! Safety invariants:
//! - WS `202` / `CancelAck` is NEVER treated as a terminal fill proof; fills remain owned by
//!   `ArcusPrivateWs` and authoritative REST backfill.
//! - `SubmitQuote` has `is_idempotent_fallback_safe() == false`, so WS disconnect/timeout never
//!   replays a quote onto HTTP without reconciliation.
//! - `ORDER_NOT_FOUND` on cancel returns `RestOutcome::Rejected { status: 404, .. }` so
//!   exposure reservations are not prematurely released before authoritative terminal evidence.

use crate::exchanges::arcus::{
    ArcusTrading, ExecutionError as ArcusExecErr, LimitOrder as ArcusLimitOrder,
    Market as ArcusMarket, Side as ArcusSide, TimeInForce as ArcusTif, ws_codec::ArcusWsCodec,
};
use crate::runtime::live_gateway::{
    LiveCancelPayload, LiveGatewayBackend, LiveGatewayOp, LiveSubmitPayload, LiveVenueGateway,
};
use crate::transport::{
    PriorityLane,
    dual_exec::{DualExecConfig, DualOpMeta, TransportMode},
    http_rest::{RateLimitReason, RestOutcome},
    ws_exec::{WsExecutionConfig, WsExecutionTransport, WsPostCodec, WsRpcReply},
};
use aleph_domain::{Clock, RejectEffect, VenueId, VenueMarketId};
use aleph_exec::{
    GatewayError, OmsSide, OmsTimeInForce, OrderSubmitRequest, ReconcileSnapshot, SimRestingOrder,
};
use anyhow::{Context, Result};
use async_trait::async_trait;
use rust_decimal::Decimal;
use std::collections::BTreeMap;
use std::sync::Arc;

fn to_arcus_side(side: OmsSide) -> ArcusSide {
    match side {
        OmsSide::Buy => ArcusSide::Buy,
        OmsSide::Sell => ArcusSide::Sell,
    }
}

fn from_arcus_side(side: ArcusSide) -> OmsSide {
    match side {
        ArcusSide::Buy => OmsSide::Buy,
        ArcusSide::Sell => OmsSide::Sell,
    }
}

fn to_arcus_tif(tif: OmsTimeInForce) -> ArcusTif {
    match tif {
        OmsTimeInForce::Alo => ArcusTif::Alo,
        OmsTimeInForce::Ioc => ArcusTif::Ioc,
        OmsTimeInForce::Fok => ArcusTif::Fok,
        OmsTimeInForce::Gtt => ArcusTif::Gtt,
    }
}

fn map_arcus_error(err: anyhow::Error) -> RestOutcome {
    if let Some(exec_err) = err.downcast_ref::<ArcusExecErr>() {
        return match exec_err {
            ArcusExecErr::RateLimited {
                reason,
                retry_after_ms,
                message,
                ..
            } => RestOutcome::RateLimited429 {
                reason: RateLimitReason::parse(Some(reason.as_str())),
                retry_after_ms: retry_after_ms.unwrap_or(1_000),
                message: message.clone(),
            },
            ArcusExecErr::Rejected {
                status, message, ..
            } => RestOutcome::Rejected {
                status: status.as_u16(),
                message: message.clone(),
            },
            ArcusExecErr::TransmissionFailed { message, .. } => RestOutcome::TransmissionFailed {
                message: message.clone(),
            },
            ArcusExecErr::Uncertain { message, .. } => RestOutcome::Uncertain {
                status: None,
                message: message.clone(),
            },
        };
    }
    RestOutcome::Uncertain {
        status: None,
        message: err.to_string(),
    }
}

/// [`WsPostCodec`] translating [`LiveGatewayOp`] into signed Arcus WebSocket `"post"` frames
/// and delegating response classification to [`ArcusWsCodec`].
pub struct ArcusGatewayWsCodec {
    trading: Arc<ArcusTrading>,
    markets: BTreeMap<u16, ArcusMarket>,
}

impl ArcusGatewayWsCodec {
    pub fn new(trading: Arc<ArcusTrading>, markets: BTreeMap<u16, ArcusMarket>) -> Self {
        Self { trading, markets }
    }

    fn resolve_market(&self, market_id: VenueMarketId) -> Result<&ArcusMarket> {
        let id = u16::try_from(market_id.0).context("Arcus market_id out of u16 range")?;
        self.markets
            .get(&id)
            .with_context(|| format!("unknown Arcus market_id {id}"))
    }
}

impl WsPostCodec<LiveGatewayOp> for ArcusGatewayWsCodec {
    fn encode_post(&self, id: u64, op: &LiveGatewayOp) -> Result<String> {
        let signed = match op {
            LiveGatewayOp::SubmitQuote(req) => {
                let market = self.resolve_market(req.market_id)?;
                self.trading.prepare_limit_ws_post(
                    market,
                    ArcusLimitOrder {
                        side: to_arcus_side(req.side),
                        quantity: req.qty,
                        price: req.price,
                        time_in_force: to_arcus_tif(req.time_in_force),
                        reduce_only: req.reduce_only,
                        client_id: &req.client_id,
                    },
                )?
            }
            LiveGatewayOp::CancelOrder {
                market_id,
                client_id,
                order_id,
            } => {
                let id_u16 = u16::try_from(market_id.0)
                    .context("Arcus cancel market_id out of u16 range")?;
                self.trading
                    .prepare_cancel_ws_post(id_u16, client_id, order_id.as_deref())?
            }
        };
        signed.encode_envelope(id)
    }

    fn classify_response(&self, frame_text: &str) -> WsRpcReply {
        ArcusWsCodec.classify_response(frame_text)
    }

    fn is_place_for(&self, op: &LiveGatewayOp, client_id: &str) -> bool {
        matches!(op, LiveGatewayOp::SubmitQuote(req) if req.client_id == client_id)
    }

    fn is_cancel_for<'a>(&self, op: &'a LiveGatewayOp) -> Option<&'a str> {
        match op {
            LiveGatewayOp::CancelOrder { client_id, .. } => Some(client_id.as_str()),
            LiveGatewayOp::SubmitQuote(_) => None,
        }
    }

    fn lane_of(&self, op: &LiveGatewayOp) -> PriorityLane {
        op.lane()
    }

    fn client_id_of<'a>(&self, op: &'a LiveGatewayOp) -> Option<&'a str> {
        op.client_id()
    }
}

/// Authoritative Arcus HTTP fallback and open-order reconciliation backend for [`LiveVenueGateway`].
pub struct ArcusLiveGatewayBackend {
    trading: Arc<ArcusTrading>,
    markets: BTreeMap<u16, ArcusMarket>,
}

impl ArcusLiveGatewayBackend {
    pub fn new(trading: Arc<ArcusTrading>, markets: BTreeMap<u16, ArcusMarket>) -> Self {
        Self { trading, markets }
    }

    async fn execute_submit(&self, req: &OrderSubmitRequest) -> RestOutcome {
        let Ok(id_u16) = u16::try_from(req.market_id.0) else {
            return RestOutcome::Rejected {
                status: 400,
                message: format!("Arcus market_id {} out of u16 range", req.market_id.0),
            };
        };
        let Some(market) = self.markets.get(&id_u16) else {
            return RestOutcome::Rejected {
                status: 400,
                message: format!("unknown Arcus market_id {id_u16}"),
            };
        };
        let receipt = match self
            .trading
            .place_limit(
                market,
                ArcusLimitOrder {
                    side: to_arcus_side(req.side),
                    quantity: req.qty,
                    price: req.price,
                    time_in_force: to_arcus_tif(req.time_in_force),
                    reduce_only: req.reduce_only,
                    client_id: &req.client_id,
                },
            )
            .await
        {
            Ok(r) => r,
            Err(err) => return map_arcus_error(err),
        };
        if let Some(reason) = receipt.rejection_reason {
            return RestOutcome::Rejected {
                status: receipt.http_status,
                message: reason,
            };
        }
        let body = serde_json::to_string(&LiveSubmitPayload {
            order_id: receipt.order_id.unwrap_or_default(),
            fills: Vec::new(),
        })
        .unwrap_or_default();
        if receipt.http_status == 202 {
            RestOutcome::Accepted202 { body }
        } else {
            RestOutcome::Confirmed200 { body }
        }
    }

    async fn execute_cancel(
        &self,
        market_id: VenueMarketId,
        client_id: &str,
        order_id: Option<&str>,
    ) -> RestOutcome {
        let Ok(id_u16) = u16::try_from(market_id.0) else {
            return RestOutcome::Rejected {
                status: 400,
                message: format!("Arcus market_id {} out of u16 range", market_id.0),
            };
        };
        let res = if let Some(oid) = order_id {
            self.trading.cancel_by_order_id(id_u16, oid).await
        } else {
            self.trading.cancel_by_client_id(id_u16, client_id).await
        };
        let receipt = match res {
            Ok(r) => r,
            Err(err) => return map_arcus_error(err),
        };
        if let Some(reason) = receipt.rejection_reason {
            let status = if reason.to_ascii_uppercase().contains("ORDER_NOT_FOUND") {
                404
            } else {
                receipt.http_status
            };
            return RestOutcome::Rejected {
                status,
                message: reason,
            };
        }
        let body = serde_json::to_string(&LiveCancelPayload {
            order_id: receipt.order_id,
            venue_filled_qty: Decimal::ZERO,
        })
        .unwrap_or_default();
        if receipt.http_status == 202 {
            RestOutcome::Accepted202 { body }
        } else {
            RestOutcome::Confirmed200 { body }
        }
    }
}

#[async_trait]
impl LiveGatewayBackend for ArcusLiveGatewayBackend {
    async fn execute_http_op(&self, op: &LiveGatewayOp, _trace: [u64; 7]) -> RestOutcome {
        match op {
            LiveGatewayOp::SubmitQuote(req) => self.execute_submit(req).await,
            LiveGatewayOp::CancelOrder {
                market_id,
                client_id,
                order_id,
            } => {
                self.execute_cancel(*market_id, client_id, order_id.as_deref())
                    .await
            }
        }
    }

    async fn reconcile_open_orders(
        &self,
        market_id: VenueMarketId,
    ) -> Result<ReconcileSnapshot, GatewayError> {
        let id_u16 = u16::try_from(market_id.0).map_err(|_| GatewayError::Rejected {
            effect: RejectEffect::OriginalSurvives,
            reason: format!("Arcus market_id {} out of u16 range", market_id.0),
        })?;
        let orders = self
            .trading
            .info()
            .complete_market_open_orders(self.trading.account(), id_u16, 1_000)
            .await
            .map_err(|err| GatewayError::Rejected {
                effect: RejectEffect::Unknown,
                reason: format!("Arcus reconcile_open_orders failed: {err:#}"),
            })?;
        let mut latest_us = 0_u64;
        let open_orders = orders
            .into_iter()
            .map(|o| {
                latest_us = latest_us.max(o.updated_at);
                let filled_qty = (o.original_size - o.remaining_size).max(Decimal::ZERO);
                SimRestingOrder {
                    client_id: o.client_id.unwrap_or_else(|| o.order_id.clone()),
                    order_id: o.order_id,
                    market_id,
                    side: from_arcus_side(o.side),
                    price: o.price,
                    original_qty: o.original_size,
                    filled_qty,
                }
            })
            .collect();
        let observed_unix_ns = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos() as u64);
        Ok(ReconcileSnapshot {
            venue_id: VenueId::ARCUS,
            market_id,
            observed_unix_ns,
            open_orders,
            fill_watermark_unix_ns: latest_us.saturating_mul(1_000),
        })
    }
}

/// Normalized place acknowledgement returned by [`dispatch_arcus_alo_via_gateway`].
#[derive(Debug, Clone)]
pub struct ArcusGatewayPlaceReceipt {
    pub http_status: u16,
    pub status: String,
    pub order_id: Option<String>,
    pub rejection_reason: Option<String>,
}

/// Dispatch a journaled Arcus Post-Only (`ALO`) order through [`LiveVenueGateway`] (`WsPreferred`
/// or `HttpOnly`), preserving the armed [`aleph_exec::DispatchedOrder`] guard across uncertain outcomes.
#[allow(clippy::too_many_arguments)]
pub async fn dispatch_arcus_alo_via_gateway<C: Clock + 'static>(
    gateway: &mut LiveVenueGateway<C>,
    intent: aleph_exec::JournaledIntent,
    market_id: u16,
    side: OmsSide,
    qty: Decimal,
    price: Decimal,
    reduce_only: bool,
    client_id: &str,
    clock: &C,
) -> (
    aleph_exec::DispatchedOrder,
    Result<ArcusGatewayPlaceReceipt>,
) {
    let req = OrderSubmitRequest {
        client_id: client_id.to_owned(),
        market_id: VenueMarketId(u32::from(market_id)),
        side,
        time_in_force: OmsTimeInForce::Alo,
        reduce_only,
        price,
        qty,
    };
    let mapped = match gateway.submit_quote_async(&req).await {
        Ok(ack) => Ok(ArcusGatewayPlaceReceipt {
            http_status: 202,
            status: "ACCEPTED".to_owned(),
            order_id: Some(ack.order_id),
            rejection_reason: None,
        }),
        Err(GatewayError::Rejected {
            effect: RejectEffect::OriginalSurvives,
            reason,
        }) => Err(anyhow::Error::new(ArcusExecErr::Rejected {
            path: "/v1/placeOrder",
            status: reqwest::StatusCode::BAD_REQUEST,
            message: reason,
        })),
        Err(GatewayError::RateLimited { retry_after_ms }) => {
            Err(anyhow::Error::new(ArcusExecErr::RateLimited {
                path: "/v1/placeOrder",
                reason: "rate_limited".to_owned(),
                retry_after_ms: Some(retry_after_ms),
                client_id: Some(client_id.to_owned()),
                client_ids: Vec::new(),
                message: format!("Arcus WS/HTTP gateway rate-limited ({retry_after_ms}ms)"),
            }))
        }
        Err(other) => Err(anyhow::Error::new(ArcusExecErr::Uncertain {
            path: "/v1/placeOrder",
            message: other.to_string(),
        })),
    };
    (intent.into_dispatched(clock.now_monotonic_ns()), mapped)
}

/// Dispatch an Arcus cancel through [`LiveVenueGateway`] (Lane 0 preemptive WS with idempotent HTTP
/// fallback), returning a [`crate::strategy::arcus_rh_turnover::CancelRpcOutcome`].
pub async fn dispatch_arcus_cancel_via_gateway<C: Clock + 'static>(
    gateway: &mut LiveVenueGateway<C>,
    market_id: u16,
    client_id: &str,
    order_id: Option<&str>,
) -> crate::strategy::arcus_rh_turnover::CancelRpcOutcome {
    use crate::strategy::arcus_rh_turnover::CancelRpcOutcome;
    match gateway
        .cancel_order_async(VenueMarketId(u32::from(market_id)), client_id, order_id)
        .await
    {
        Ok(_) => CancelRpcOutcome::Accepted202,
        Err(GatewayError::Rejected { reason, .. })
            if reason.to_ascii_uppercase().contains("ORDER_NOT_FOUND") =>
        {
            CancelRpcOutcome::OrderNotFound
        }
        Err(GatewayError::RateLimited { retry_after_ms }) => CancelRpcOutcome::RateLimited {
            retry_after_ms: Some(retry_after_ms),
            message: format!("Arcus WS/HTTP cancel rate-limited ({retry_after_ms}ms)"),
        },
        Err(err) => CancelRpcOutcome::Uncertain {
            message: err.to_string(),
        },
    }
}

/// Build an Arcus [`LiveVenueGateway`] in `WsPreferred` mode when `ws_url` is provided,
/// or `HttpOnly` mode when `ws_url` is `None`.
pub fn build_arcus_live_gateway<C: Clock + 'static>(
    clock: C,
    trading: Arc<ArcusTrading>,
    markets: BTreeMap<u16, ArcusMarket>,
    ws_url: Option<String>,
) -> Result<LiveVenueGateway<C>> {
    let backend = Arc::new(ArcusLiveGatewayBackend::new(
        Arc::clone(&trading),
        markets.clone(),
    ));
    if let Some(url) = ws_url {
        let codec = ArcusGatewayWsCodec::new(trading, markets);
        let ws = WsExecutionTransport::spawn(WsExecutionConfig::new(url), codec)?;
        LiveVenueGateway::new(
            VenueId::ARCUS,
            clock,
            DualExecConfig::new(TransportMode::WsPreferred),
            Some(ws),
            backend,
        )
    } else {
        LiveVenueGateway::http_only(VenueId::ARCUS, clock, backend)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::exchanges::arcus::{ArcusSigner, Network};
    use crate::transport::ws_exec::PostOutcome;
    use ed25519_dalek::SigningKey;

    fn test_market() -> ArcusMarket {
        serde_json::from_value(serde_json::json!({
            "marketId": 7,
            "marketDisplayName": "NVDA-USD",
            "status": "ONLINE",
            "type": "PERPETUAL",
            "baseAsset": "NVDA",
            "quoteAsset": "USD",
            "tickSize": "0.01",
            "stepSize": "0.01",
            "minOrderSize": "0.01",
            "maxOrderSize": "1000",
            "minOrderNotional": "5"
        }))
        .unwrap()
    }

    fn test_trading() -> Arc<ArcusTrading> {
        let key = SigningKey::from_bytes(&[7u8; 32]);
        let signer =
            ArcusSigner::new(key, "0x1111111111111111111111111111111111111111", 0).unwrap();
        Arc::new(ArcusTrading::new(Network::Mainnet, signer).unwrap())
    }

    #[test]
    fn arcus_gateway_ws_codec_encodes_signed_submit_cancel_and_classifies_replies() {
        let mut markets = BTreeMap::new();
        markets.insert(7, test_market());
        let codec = ArcusGatewayWsCodec::new(test_trading(), markets);

        let submit = LiveGatewayOp::SubmitQuote(OrderSubmitRequest {
            client_id: "cid-1".to_owned(),
            market_id: VenueMarketId(7),
            side: OmsSide::Buy,
            time_in_force: OmsTimeInForce::Alo,
            reduce_only: false,
            price: Decimal::new(14500, 2),
            qty: Decimal::new(100, 2),
        });
        assert!(!submit.is_idempotent_fallback_safe());
        assert!(codec.is_place_for(&submit, "cid-1"));
        assert_eq!(codec.lane_of(&submit), PriorityLane::Lane1Normal);
        let submit_json = codec.encode_post(1, &submit).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&submit_json).unwrap();
        assert_eq!(parsed["type"], "post");
        assert_eq!(parsed["id"], 1);
        assert_eq!(parsed["request"]["type"], "placeOrder");
        assert_eq!(parsed["request"]["payload"]["clientId"], "cid-1");

        let cancel = LiveGatewayOp::CancelOrder {
            market_id: VenueMarketId(7),
            client_id: "cid-1".to_owned(),
            order_id: Some("ord-9".to_owned()),
        };
        assert!(cancel.is_idempotent_fallback_safe());
        assert_eq!(codec.is_cancel_for(&cancel), Some("cid-1"));
        assert_eq!(codec.lane_of(&cancel), PriorityLane::Lane0High);
        let cancel_json = codec.encode_post(2, &cancel).unwrap();
        let c_parsed: serde_json::Value = serde_json::from_str(&cancel_json).unwrap();
        assert_eq!(c_parsed["request"]["type"], "cancelOrder");
        assert_eq!(c_parsed["request"]["payload"]["orderId"], "ord-9");

        let reply = codec.classify_response(
            r#"{"method":"placeOrder","id":1,"status":202,"result":{"status":"ACCEPTED","orderId":"ord-9","clientId":"cid-1"}}"#,
        );
        assert!(matches!(
            reply,
            WsRpcReply::Outcome {
                id: Some(1),
                outcome: PostOutcome::Accepted202 { .. }
            }
        ));
    }

    #[tokio::test]
    async fn arcus_live_gateway_dispatches_signed_ws_place_and_cancel_frames() {
        use aleph_domain::SystemClock;
        use futures::{SinkExt, StreamExt};
        use tokio::net::TcpListener;
        use tokio_tungstenite::tungstenite::Message;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let seen_srv = std::sync::Arc::clone(&seen);
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            while let Some(Ok(msg)) = ws.next().await {
                let Message::Text(txt) = msg else { continue };
                let parsed: serde_json::Value = serde_json::from_str(&txt).unwrap();
                let id = parsed["id"].as_u64().unwrap();
                let req_type = parsed["request"]["type"].as_str().unwrap().to_owned();
                seen_srv.lock().unwrap().push(req_type.clone());
                let reply = if req_type == "placeOrder" {
                    serde_json::json!({
                        "method": "placeOrder",
                        "id": id,
                        "status": 202,
                        "result": {"status": "ACCEPTED", "orderId": "ws-ord-42", "clientId": "cid-ws-1"}
                    })
                } else {
                    serde_json::json!({
                        "method": "cancelOrder",
                        "id": id,
                        "status": 202,
                        "result": {"status": "CANCEL_ACKNOWLEDGED", "orderId": "ws-ord-42"}
                    })
                };
                ws.send(Message::Text(reply.to_string().into()))
                    .await
                    .unwrap();
            }
        });

        let mut markets = BTreeMap::new();
        markets.insert(7, test_market());
        let mut gw = build_arcus_live_gateway(
            SystemClock,
            test_trading(),
            markets,
            Some(format!("ws://{addr}")),
        )
        .unwrap();
        assert!(
            gw.wait_ws_connected(std::time::Duration::from_secs(2))
                .await
        );

        let ack = gw
            .submit_quote_async(&OrderSubmitRequest {
                client_id: "cid-ws-1".to_owned(),
                market_id: VenueMarketId(7),
                side: OmsSide::Buy,
                time_in_force: OmsTimeInForce::Alo,
                reduce_only: false,
                price: Decimal::new(14500, 2),
                qty: Decimal::new(100, 2),
            })
            .await
            .unwrap();
        assert_eq!(ack.order_id, "ws-ord-42");

        let cancel =
            dispatch_arcus_cancel_via_gateway(&mut gw, 7, "cid-ws-1", Some("ws-ord-42")).await;
        assert!(matches!(
            cancel,
            crate::strategy::arcus_rh_turnover::CancelRpcOutcome::Accepted202
        ));
        assert_eq!(
            seen.lock().unwrap().as_slice(),
            ["placeOrder", "cancelOrder"]
        );
        gw.shutdown().await;
        server.abort();
    }
}
