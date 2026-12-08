//! Shared Lighter WS execution & private-stream session adapter for
//! `arcus_rh_turnover` across both `"robinhood"` and `"core"` domains.

use super::venues::RhMarketDetail;
use super::{build_http_client, to_lighter_side};
use crate::exchange::{OrderParams as LighterOrderParams, OrderType as LighterOrderType};
use crate::exchanges::lighter::rest_guard::{LighterMarketPrecision, RestWafCircuitBreaker};
use crate::exchanges::lighter::trading::recovery::{HistoricalOrder, OrderState, order_state};
use crate::exchanges::lighter::trading::{
    LighterDomain, LighterTrading, PositionEvidence, pre_send::PlaceOrderPreSendError,
};
use crate::exchanges::lighter::ws_session::LighterWsSession;
use crate::strategy::arcus_rh_turnover::{ArcusRhTurnoverConfig, OrderSide};
use anyhow::{Result, bail};
use std::sync::Arc;
use tokio::sync::Mutex as AsyncMutex;

/// Shared Lighter WebSocket handle + sticky HTTP 405/WAF REST breaker.
pub(crate) struct ArcusLighterWs {
    session: Option<Arc<AsyncMutex<LighterWsSession>>>,
    waf_breaker: Arc<RestWafCircuitBreaker>,
}

impl ArcusLighterWs {
    #[cfg(test)]
    pub(crate) fn disabled() -> Self {
        Self::disabled_with_breaker(RestWafCircuitBreaker::new())
    }

    pub(crate) fn disabled_with_breaker(waf_breaker: Arc<RestWafCircuitBreaker>) -> Self {
        Self {
            session: None,
            waf_breaker,
        }
    }

    pub(crate) fn resolve_lighter_domain(
        network: &str,
        lighter_domain: &str,
    ) -> Result<LighterDomain> {
        match (network, lighter_domain) {
            ("mainnet", "robinhood") => Ok(LighterDomain::RobinhoodMainnet),
            ("mainnet", "core") => Ok(LighterDomain::CoreMainnet),
            ("testnet", "robinhood" | "core") => Ok(LighterDomain::CoreTestnet),
            _ => bail!("unsupported network/lighter_domain '{network}/{lighter_domain}'"),
        }
    }

    pub(crate) fn spawn_for_live(
        domain: LighterDomain,
        account_index: i64,
        market_id: i64,
        trading: &LighterTrading,
        enabled: bool,
        waf_breaker: Arc<RestWafCircuitBreaker>,
    ) -> Result<Self> {
        if !enabled {
            return Ok(Self::disabled_with_breaker(waf_breaker));
        }
        let session = LighterWsSession::spawn(
            domain,
            None,
            account_index,
            market_id,
            trading.ws_auth_provider(),
            Arc::clone(&waf_breaker),
        )?;
        Ok(Self {
            session: Some(Arc::new(AsyncMutex::new(session))),
            waf_breaker,
        })
    }

    pub(crate) fn waf_breaker(&self) -> &Arc<RestWafCircuitBreaker> {
        &self.waf_breaker
    }

    pub(crate) async fn drain_and_is_entry_blocked(&self, now_ms: u64) -> bool {
        match self.session {
            Some(ref ws_arc) => {
                let mut ws = ws_arc.lock().await;
                ws.drain_events(now_ms).entry_blocked
            }
            None => self.waf_breaker.is_tripped(),
        }
    }

    pub(crate) async fn active_orders_count(
        &self,
        lt: &LighterTrading,
        now_ms: u64,
    ) -> Result<usize> {
        if let Some(ref ws_arc) = self.session {
            let mut ws = ws_arc.lock().await;
            let _ = ws.drain_events(now_ms);
            if ws.is_ws_ready() {
                return Ok(ws.active_orders_detail().len());
            }
        }
        self.waf_breaker.ensure_rest_allowed()?;
        match lt.get_active_orders().await {
            Ok(orders) => Ok(orders.len()),
            Err(err) => {
                self.waf_breaker.observe_error(&err, now_ms);
                Err(err)
            }
        }
    }

    pub(crate) async fn position_evidence(
        &self,
        lt: &LighterTrading,
        now_ms: u64,
    ) -> Result<PositionEvidence> {
        if let Some(ref ws_arc) = self.session {
            let mut ws = ws_arc.lock().await;
            let _ = ws.drain_events(now_ms);
            if ws.is_ws_ready()
                && let Some(ev) = ws.position_evidence()
            {
                return Ok(ev);
            }
        }
        self.waf_breaker.ensure_rest_allowed()?;
        match lt.position_evidence().await {
            Ok(ev) => Ok(ev),
            Err(err) => {
                self.waf_breaker.observe_error(&err, now_ms);
                Err(err)
            }
        }
    }

    pub(crate) async fn terminal_order(
        &self,
        lt: &LighterTrading,
        coi: i64,
        account_idx: i64,
        market_id: i64,
        now_ms: u64,
    ) -> Result<Option<HistoricalOrder>> {
        if let Some(ref ws_arc) = self.session {
            let mut ws = ws_arc.lock().await;
            let _ = ws.drain_events(now_ms);
            if ws.is_ws_ready() {
                return Ok(ws.terminal_historical_order(coi));
            }
        }
        self.waf_breaker.ensure_rest_allowed()?;
        let records = match lt.account_orders_by_client_ids(&[coi]).await {
            Ok(r) => r,
            Err(err) => {
                self.waf_breaker.observe_error(&err, now_ms);
                return Err(err);
            }
        };
        Ok(match order_state(&records, coi, account_idx, market_id)? {
            OrderState::Terminal { order, .. } => Some(order.clone()),
            _ => None,
        })
    }

    pub(crate) async fn place_ioc_hedge(
        &self,
        lt: &LighterTrading,
        side: OrderSide,
        qty: f64,
        limit_price: f64,
        now_ms: u64,
        on_signed: &mut (dyn FnMut(i64) -> Result<()> + Send),
    ) -> Result<i64> {
        self.place_ioc_order(
            lt,
            LighterOrderParams {
                side: to_lighter_side(side),
                size: qty,
                price: limit_price,
                order_type: LighterOrderType::Ioc,
                reduce_only: false,
            },
            now_ms,
            on_signed,
        )
        .await
    }

    pub(crate) async fn place_ioc_reduce_only(
        &self,
        lt: &LighterTrading,
        side: OrderSide,
        qty: f64,
        limit_price: f64,
        now_ms: u64,
        on_signed: &mut (dyn FnMut(i64) -> Result<()> + Send),
    ) -> Result<i64> {
        self.place_ioc_order(
            lt,
            LighterOrderParams {
                side: to_lighter_side(side),
                size: qty,
                price: limit_price,
                order_type: LighterOrderType::Ioc,
                reduce_only: true,
            },
            now_ms,
            on_signed,
        )
        .await
    }

    async fn place_ioc_order(
        &self,
        lt: &LighterTrading,
        params: LighterOrderParams,
        now_ms: u64,
        on_signed: &mut (dyn FnMut(i64) -> Result<()> + Send),
    ) -> Result<i64> {
        if let Some(ref ws_arc) = self.session {
            let mut ws = ws_arc.lock().await;
            let res = lt
                .place_order_ws_preferred(params, Some(&mut *ws), now_ms, |id| {
                    on_signed(id.client_order_index)
                })
                .await;
            return match res {
                Ok(ok) => Ok(ok.client_order_index),
                Err(PlaceOrderPreSendError::PreSubmit(err))
                | Err(PlaceOrderPreSendError::PostSign { err, .. }) => {
                    self.waf_breaker.observe_error(&err, now_ms);
                    Err(err)
                }
            };
        }
        self.waf_breaker.ensure_rest_allowed()?;
        match lt
            .place_order_with_pre_send_hook(params, |id| on_signed(id.client_order_index))
            .await
        {
            Ok(ok) => Ok(ok.client_order_index),
            Err(PlaceOrderPreSendError::PreSubmit(err))
            | Err(PlaceOrderPreSendError::PostSign { err, .. }) => {
                self.waf_breaker.observe_error(&err, now_ms);
                Err(err)
            }
        }
    }
}

/// Resolve Lighter market metadata from `lighter_static_precision` when configured
/// (zero REST call) or fall back to `/api/v1/orderBookDetails` when permitted.
pub(crate) async fn resolve_rh_market_detail(
    client: &reqwest::Client,
    base_url: &str,
    cfg: &ArcusRhTurnoverConfig,
    waf_breaker: Option<&RestWafCircuitBreaker>,
    now_ms: u64,
) -> Result<RhMarketDetail> {
    if let Some(ref prec) = cfg.lighter_static_precision {
        LighterMarketPrecision::validate(prec, Some(&cfg.symbol))?;
        return Ok(RhMarketDetail {
            market_id: cfg.lighter_rh_market_id,
            symbol: prec.symbol.clone(),
            market_type: "perp".to_owned(),
            status: "active".to_owned(),
            size_decimals: prec.size_decimals,
            price_decimals: prec.price_decimals,
        });
    }
    if let Some(breaker) = waf_breaker {
        breaker.ensure_rest_allowed()?;
    }
    let _ = build_http_client;
    super::venues::fetch_rh_market_detail(client, base_url, cfg.lighter_rh_market_id)
        .await
        .inspect_err(|err| {
            if let Some(breaker) = waf_breaker {
                breaker.observe_error(err, now_ms);
            }
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::exchanges::lighter::private_ws::{
        LighterPrivateWsEvent, LighterRestFallbackHint, LighterWsPosition,
    };
    use crate::exchanges::lighter::ws_codec::{LighterWsCodec, LighterWsOp};
    use crate::transport::ws_exec::{WsExecutionConfig, WsExecutionTransport};
    use rust_decimal::Decimal;
    use std::collections::BTreeMap;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio::sync::mpsc;

    fn make_session(
        domain: LighterDomain,
        market_id: i64,
        waf_breaker: Arc<RestWafCircuitBreaker>,
    ) -> (mpsc::Sender<LighterPrivateWsEvent>, LighterWsSession) {
        let (_exec_ws, exec_rx) = WsExecutionTransport::<LighterWsOp>::spawn(
            WsExecutionConfig::new("ws://127.0.0.1:9"),
            LighterWsCodec::new(),
        )
        .unwrap();
        let (priv_tx, priv_rx) = mpsc::channel(32);
        let session = LighterWsSession::from_parts(
            domain,
            42,
            market_id,
            None,
            priv_rx,
            None,
            exec_rx,
            waf_breaker,
        );
        (priv_tx, session)
    }

    #[tokio::test]
    async fn robinhood_and_core_domains_gate_entries_identically_across_stream_lost() {
        assert_eq!(
            ArcusLighterWs::resolve_lighter_domain("mainnet", "robinhood").unwrap(),
            LighterDomain::RobinhoodMainnet
        );
        assert_eq!(
            ArcusLighterWs::resolve_lighter_domain("mainnet", "core").unwrap(),
            LighterDomain::CoreMainnet
        );
        assert!(ArcusLighterWs::resolve_lighter_domain("mainnet", "unknown").is_err());

        for domain in [LighterDomain::RobinhoodMainnet, LighterDomain::CoreMainnet] {
            let breaker = RestWafCircuitBreaker::new();
            let (priv_tx, session) = make_session(domain, 15, Arc::clone(&breaker));
            let ws = ArcusLighterWs {
                session: Some(Arc::new(AsyncMutex::new(session))),
                waf_breaker: breaker,
            };
            assert!(ws.drain_and_is_entry_blocked(1_000).await);

            priv_tx
                .send(LighterPrivateWsEvent::Orders {
                    domain,
                    channel: "account_all_orders/42".to_owned(),
                    is_snapshot: true,
                    orders: vec![],
                    transaction_time: Some(1_000),
                })
                .await
                .unwrap();
            priv_tx
                .send(LighterPrivateWsEvent::Positions {
                    domain,
                    channel: "account_all_positions/42".to_owned(),
                    is_snapshot: true,
                    positions: vec![LighterWsPosition {
                        market_id: 15,
                        symbol: "NVDA".to_owned(),
                        sign: 0,
                        size: Decimal::ZERO,
                        signed_position: Decimal::ZERO,
                        avg_entry_price: None,
                        position_value: None,
                        unrealized_pnl: None,
                        realized_pnl: None,
                        liquidation_price: None,
                        transaction_time: Some(1_000),
                    }],
                    transaction_time: Some(1_000),
                })
                .await
                .unwrap();
            priv_tx
                .send(LighterPrivateWsEvent::Connected {
                    domain,
                    connection_epoch: 1,
                })
                .await
                .unwrap();
            assert!(!ws.drain_and_is_entry_blocked(1_010).await);

            priv_tx
                .send(LighterPrivateWsEvent::StreamLost {
                    domain,
                    connection_epoch: 1,
                    reason: "eof".to_owned(),
                    fallback_hint: LighterRestFallbackHint {
                        domain,
                        account_index: 42,
                        requires_get_active_orders: true,
                        requires_position_evidence: true,
                        requires_trades_backfill: true,
                        use_http_send_tx: true,
                        trades_backfill_from_transaction_time: None,
                        fill_watermarks: BTreeMap::new(),
                        position_watermarks: BTreeMap::new(),
                        all_markets_position_watermark: None,
                        high_water_nonces: BTreeMap::new(),
                        high_water_block_height: None,
                    },
                })
                .await
                .unwrap();
            assert!(ws.drain_and_is_entry_blocked(1_020).await);
        }
    }

    #[test]
    fn arcus_rh_config_validates_lighter_static_precision_and_defaults_ws_first() {
        let mut cfg = ArcusRhTurnoverConfig::default();
        assert!(cfg.ws_first_execution);
        assert!(cfg.validate().is_ok());

        cfg.lighter_static_precision = Some(LighterMarketPrecision {
            symbol: "NVDA".to_owned(),
            size_decimals: 4,
            price_decimals: 2,
        });
        assert!(cfg.validate().is_ok());

        cfg.lighter_static_precision = Some(LighterMarketPrecision {
            symbol: "TSLA".to_owned(),
            size_decimals: 4,
            price_decimals: 2,
        });
        assert!(cfg.validate().is_err());
    }

    #[tokio::test]
    async fn waf_405_on_arcus_lighter_rest_fallback_trips_breaker_with_zero_extra_hits() {
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_bg = Arc::clone(&hits);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                hits_bg.fetch_add(1, Ordering::SeqCst);
                let mut buf = [0_u8; 1024];
                let _ = sock.read(&mut buf).await;
                let body = "<html>AwsWafIntegration captcha.awswaf.com</html>";
                let resp = format!(
                    "HTTP/1.1 405 Method Not Allowed\r\nContent-Length: {}\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });

        let lt = LighterTrading::mock_multi_lane_test_client(
            &format!("http://{addr}"),
            15,
            4,
            None,
            None,
        );
        let ws = ArcusLighterWs::disabled();
        let err1 = ws.active_orders_count(&lt, 1_000).await.unwrap_err();
        assert!(ws.waf_breaker().is_tripped());
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        assert!(RestWafCircuitBreaker::is_waf_or_405(
            None,
            &format!("{err1:#}")
        ));

        let err2 = ws.position_evidence(&lt, 1_050).await.unwrap_err();
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        assert!(format!("{err2:#}").contains("circuit breaker"));
    }

    #[tokio::test]
    async fn terminal_order_stays_ws_only_when_ready_and_in_flight() {
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_bg = Arc::clone(&hits);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                hits_bg.fetch_add(1, Ordering::SeqCst);
                let mut buf = [0_u8; 512];
                let _ = sock.read(&mut buf).await;
                let _ = sock
                    .write_all(b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\n\r\n")
                    .await;
            }
        });

        let lt = LighterTrading::mock_multi_lane_test_client(
            &format!("http://{addr}"),
            110,
            4,
            Some(5),
            Some(6),
        );
        let breaker = RestWafCircuitBreaker::new();
        let (priv_tx, session) =
            make_session(LighterDomain::CoreMainnet, 110, Arc::clone(&breaker));
        let ws = ArcusLighterWs {
            session: Some(Arc::new(AsyncMutex::new(session))),
            waf_breaker: Arc::clone(&breaker),
        };

        priv_tx
            .send(LighterPrivateWsEvent::Orders {
                domain: LighterDomain::CoreMainnet,
                channel: "account_all_orders/42".to_owned(),
                is_snapshot: true,
                orders: vec![],
                transaction_time: Some(1_000),
            })
            .await
            .unwrap();
        priv_tx
            .send(LighterPrivateWsEvent::Positions {
                domain: LighterDomain::CoreMainnet,
                channel: "account_all_positions/42".to_owned(),
                is_snapshot: true,
                positions: vec![LighterWsPosition {
                    market_id: 110,
                    symbol: "NVDA".to_owned(),
                    sign: 0,
                    size: Decimal::ZERO,
                    signed_position: Decimal::ZERO,
                    avg_entry_price: None,
                    position_value: None,
                    unrealized_pnl: None,
                    realized_pnl: None,
                    liquidation_price: None,
                    transaction_time: Some(1_000),
                }],
                transaction_time: Some(1_000),
            })
            .await
            .unwrap();
        priv_tx
            .send(LighterPrivateWsEvent::Connected {
                domain: LighterDomain::CoreMainnet,
                connection_epoch: 1,
            })
            .await
            .unwrap();

        assert!(!ws.drain_and_is_entry_blocked(1_005).await);
        // Even with the REST WAF breaker tripped, in-flight WS lookup must return Ok(None) with zero REST calls.
        breaker.trip("405 test", 1_006);
        let pending = ws.terminal_order(&lt, 777, 42, 110, 1_010).await.unwrap();
        assert!(pending.is_none());
        assert_eq!(hits.load(Ordering::SeqCst), 0);

        priv_tx
            .send(LighterPrivateWsEvent::Orders {
                domain: LighterDomain::CoreMainnet,
                channel: "account_all_orders/42".to_owned(),
                is_snapshot: false,
                orders: vec![crate::exchanges::lighter::private_ws::LighterWsOrder {
                    order_index: 901,
                    client_order_index: 777,
                    order_id: "901".to_owned(),
                    market_index: 110,
                    owner_account_index: Some(42),
                    initial_base_amount: Decimal::new(1, 1),
                    price: Decimal::new(130, 0),
                    remaining_base_amount: Decimal::ZERO,
                    filled_base_amount: Some(Decimal::new(1, 1)),
                    filled_quote_amount: Some(Decimal::new(13, 0)),
                    is_ask: true,
                    side: Some("sell".to_owned()),
                    order_type: Some("limit".to_owned()),
                    time_in_force: Some("immediate-or-cancel".to_owned()),
                    reduce_only: Some(false),
                    status: "filled".to_owned(),
                    nonce: Some(1),
                    api_key_index: Some(6),
                    timestamp: Some(1_020),
                    created_at: Some(1_020),
                    updated_at: Some(1_020),
                    transaction_time: Some(1_020),
                }],
                transaction_time: Some(1_020),
            })
            .await
            .unwrap();

        let confirmed = ws
            .terminal_order(&lt, 777, 42, 110, 1_025)
            .await
            .unwrap()
            .expect("terminal fill must resolve via WS");
        assert_eq!(confirmed.client_order_index, 777);
        assert_eq!(confirmed.filled_base_amount, Decimal::new(1, 1));
        assert_eq!(hits.load(Ordering::SeqCst), 0);
    }
}
