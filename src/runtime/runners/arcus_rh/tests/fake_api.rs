use super::super::build_http_client;
use super::super::venues::{
    ArcusFillSnap, ArcusOrderSnap, ArcusPlaceSnap, CanaryVenueApi, RhAccountSnap, RhAccountsResp,
    parse_rh_equity,
};
use crate::exchanges::arcus::{
    self, Account as ArcusAccount, ArcusSigner, CancelLease, ExecutionError, HistoryWindow,
    Order as ArcusOrder, Side as ArcusSide,
};
use crate::runtime::app_harness::clock_to_monotonic_instant;
use crate::strategy::arcus_rh_turnover::{CancelRpcOutcome, OrderSide};
use aleph_domain::{Clock, SystemClock};
use anyhow::{Context, Result, bail, ensure};
use async_trait::async_trait;
use ed25519_dalek::SigningKey;
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;
use serde_json::json;
use std::collections::BTreeMap;

pub(super) struct HttpFakeVenueApi<C: Clock = SystemClock> {
    pub(super) base_url: String,
    pub(super) http: reqwest::Client,
    pub(super) arc_account: ArcusAccount,
    pub(super) arc_signer: ArcusSigner,
    pub(super) market_id: u16,
    pub(super) clock: C,
    next_coi: std::sync::atomic::AtomicI64,
}

impl HttpFakeVenueApi<SystemClock> {
    pub(super) fn new(base_url: String) -> Self {
        Self::with_clock(base_url, SystemClock)
    }
}

impl<C: Clock> HttpFakeVenueApi<C> {
    pub(super) fn with_clock(base_url: String, clock: C) -> Self {
        let addr = "0x1111111111111111111111111111111111111111";
        let key = SigningKey::from_bytes(&[7_u8; 32]);
        Self {
            base_url,
            http: build_http_client().unwrap(),
            arc_account: ArcusAccount::new(addr, 0).unwrap(),
            arc_signer: ArcusSigner::new(key, addr, 0).unwrap(),
            market_id: 1,
            next_coi: std::sync::atomic::AtomicI64::new(101),
            clock,
        }
    }
}

#[async_trait]
impl<C: Clock + 'static> CanaryVenueApi for HttpFakeVenueApi<C> {
    fn arcus_account(&self) -> &ArcusAccount {
        &self.arc_account
    }

    fn arcus_market_id(&self) -> u16 {
        self.market_id
    }

    async fn arcus_open_orders(&self) -> Result<Vec<ArcusOrderSnap>> {
        let resp = self
            .http
            .get(format!("{}/v1/openOrders", self.base_url))
            .send()
            .await?;
        let status = resp.status();
        let v: serde_json::Value = resp.json().await?;
        if !status.is_success() {
            bail!("HTTP {}: {}", status.as_u16(), v);
        }
        let orders: Vec<ArcusOrder> = serde_json::from_value(v["orders"].clone())?;
        Ok(orders.into_iter().map(ArcusOrderSnap::from_arcus).collect())
    }

    async fn arcus_order(&self, order_id: &str) -> Result<Option<ArcusOrderSnap>> {
        let resp = self
            .http
            .get(format!("{}/v1/order/{order_id}", self.base_url))
            .send()
            .await?;
        let status = resp.status();
        if status.as_u16() == 404 {
            return Ok(None);
        }
        let v: serde_json::Value = resp.json().await?;
        if !status.is_success() {
            bail!("HTTP {}: {}", status.as_u16(), v);
        }
        let ord: ArcusOrder = serde_json::from_value(v)?;
        Ok(Some(ArcusOrderSnap::from_arcus(ord)))
    }

    async fn arcus_order_history(&self, from_us: u64) -> Result<Vec<ArcusOrderSnap>> {
        let resp = self
            .http
            .get(format!("{}/v1/orders", self.base_url))
            .query(&[("from", from_us)])
            .send()
            .await?;
        let status = resp.status();
        let v: serde_json::Value = resp.json().await?;
        if !status.is_success() {
            bail!("HTTP {}: {}", status.as_u16(), v);
        }
        let orders: Vec<ArcusOrder> = serde_json::from_value(v["orders"].clone())?;
        Ok(orders.into_iter().map(ArcusOrderSnap::from_arcus).collect())
    }

    async fn arcus_fills(&self, window: &HistoryWindow) -> Result<Vec<ArcusFillSnap>> {
        let resp = self
            .http
            .get(format!("{}/v1/fills", self.base_url))
            .query(window)
            .send()
            .await?;
        let status = resp.status();
        let v: serde_json::Value = resp.json().await?;
        if !status.is_success() {
            bail!("HTTP {}: {}", status.as_u16(), v);
        }
        let fills: Vec<arcus::Fill> = serde_json::from_value(v["fills"].clone())?;
        Ok(fills
            .into_iter()
            .map(|f| ArcusFillSnap {
                trade_id: f.trade_id,
                order_id: f.order_id,
                client_id: f.client_id,
                market_id: f.market_id,
                side: match f.side {
                    ArcusSide::Buy => OrderSide::Buy,
                    ArcusSide::Sell => OrderSide::Sell,
                },
                qty: f.size.to_f64().unwrap_or(f64::NAN),
                price: f.price.to_f64().unwrap_or(f64::NAN),
                fee_usd: f.fee.to_f64(),
                created_at_us: f.created_at,
            })
            .collect())
    }

    async fn arcus_positions(&self) -> Result<f64> {
        let resp = self
            .http
            .get(format!("{}/v1/positions", self.base_url))
            .send()
            .await?;
        let status = resp.status();
        let v: serde_json::Value = resp.json().await?;
        if !status.is_success() {
            bail!("HTTP {}: {}", status.as_u16(), v);
        }
        let map: BTreeMap<u16, arcus::Position> = serde_json::from_value(v["positions"].clone())?;
        Ok(map
            .get(&self.market_id)
            .map(|p| p.size.to_f64().unwrap_or(0.0))
            .unwrap_or(0.0))
    }

    async fn arcus_account_equity(&self) -> Result<f64> {
        let resp = self
            .http
            .get(format!("{}/v1/account", self.base_url))
            .send()
            .await?;
        let status = resp.status();
        let v: serde_json::Value = resp.json().await?;
        if !status.is_success() {
            bail!("HTTP {}: {}", status.as_u16(), v);
        }
        let sum: arcus::AccountSummary = serde_json::from_value(v)?;
        Ok(sum.equity.to_f64().unwrap_or(0.0))
    }

    async fn arcus_place_alo(
        &self,
        side: OrderSide,
        qty: Decimal,
        price: Decimal,
        reduce_only: bool,
        client_id: &str,
    ) -> Result<ArcusPlaceSnap> {
        let resp = self
            .http
            .post(format!("{}/v1/placeOrder", self.base_url))
            .json(&json!({
                "side": match side { OrderSide::Buy => "BUY", OrderSide::Sell => "SELL" },
                "quantity": qty.to_string(),
                "price": price.to_string(),
                "reduceOnly": reduce_only,
                "clientId": client_id,
            }))
            .send()
            .await?;
        let code = resp.status().as_u16();
        let v: serde_json::Value = resp.json().await?;
        if code == 429 || code == 405 {
            bail!("HTTP {code}: {v}");
        }
        if code == 400 || code == 401 || code == 403 {
            return Err(ExecutionError::Rejected {
                path: "/v1/placeOrder",
                status: reqwest::StatusCode::from_u16(code).unwrap(),
                message: v["error"].as_str().unwrap_or("rejected").to_owned(),
            }
            .into());
        }
        if code != 200 && code != 202 {
            return Err(ExecutionError::Uncertain {
                path: "/v1/placeOrder",
                message: format!("HTTP {code}: {v}"),
            }
            .into());
        }
        Ok(ArcusPlaceSnap {
            http_status: code,
            status: v["status"].as_str().unwrap_or("").to_owned(),
            order_id: v["orderId"].as_str().map(str::to_owned),
            rejection_reason: v["rejectionReason"].as_str().map(str::to_owned),
        })
    }

    async fn arcus_cancel_by_client_id(&self, client_id: &str) -> CancelRpcOutcome {
        let resp = self
            .http
            .post(format!("{}/v1/cancelOrder", self.base_url))
            .json(&json!({ "kind": "clientId", "clientId": client_id }))
            .send()
            .await;
        let Ok(resp) = resp else {
            return CancelRpcOutcome::Uncertain {
                message: "transport error".to_owned(),
            };
        };
        let code = resp.status().as_u16();
        let v: serde_json::Value = resp.json().await.unwrap_or_else(|_| json!({}));
        if code == 429 {
            return CancelRpcOutcome::Uncertain {
                message: format!("HTTP 429: {v}"),
            };
        }
        if code == 202 {
            return CancelRpcOutcome::Accepted202;
        }
        if code == 200 {
            return CancelRpcOutcome::GatewayTerminal {
                status: v["status"].as_str().unwrap_or("canceled").to_owned(),
            };
        }
        let err_msg = v["error"].as_str().unwrap_or("");
        if err_msg.to_ascii_uppercase().contains("ORDER_NOT_FOUND") {
            return CancelRpcOutcome::OrderNotFound;
        }
        CancelRpcOutcome::Uncertain {
            message: format!("HTTP {code}: {v}"),
        }
    }

    async fn arcus_cancel_by_order_id(&self, order_id: &str) -> CancelRpcOutcome {
        let resp = self
            .http
            .post(format!("{}/v1/cancelOrder", self.base_url))
            .json(&json!({ "kind": "orderId", "orderId": order_id }))
            .send()
            .await;
        let Ok(resp) = resp else {
            return CancelRpcOutcome::Uncertain {
                message: "transport error".to_owned(),
            };
        };
        let code = resp.status().as_u16();
        let v: serde_json::Value = resp.json().await.unwrap_or_else(|_| json!({}));
        if code == 429 {
            return CancelRpcOutcome::Uncertain {
                message: format!("HTTP 429: {v}"),
            };
        }
        if code == 202 {
            return CancelRpcOutcome::Accepted202;
        }
        if code == 200 {
            return CancelRpcOutcome::GatewayTerminal {
                status: v["status"].as_str().unwrap_or("canceled").to_owned(),
            };
        }
        let err_msg = v["error"].as_str().unwrap_or("");
        if err_msg.to_ascii_uppercase().contains("ORDER_NOT_FOUND") {
            return CancelRpcOutcome::OrderNotFound;
        }
        CancelRpcOutcome::Uncertain {
            message: format!("HTTP {code}: {v}"),
        }
    }

    async fn arcus_cancel_all(&self) -> Result<()> {
        let resp = self
            .http
            .post(format!("{}/v1/cancelAllOrders", self.base_url))
            .json(&json!({ "marketId": self.market_id }))
            .send()
            .await?;
        let status = resp.status();
        let v: serde_json::Value = resp.json().await?;
        if !status.is_success() {
            bail!("HTTP {}: {}", status.as_u16(), v);
        }
        Ok(())
    }

    async fn arcus_renew_cancel_lease(&self, lease: &mut CancelLease) -> Result<()> {
        let sent_mono = clock_to_monotonic_instant(&self.clock);
        let wall_ns = self.clock.now_unix_ns();
        let req = lease.begin_renewal(wall_ns, sent_mono)?;
        let signed =
            self.arc_signer
                .schedule_cancel(req.market_id(), Some(req.deadline_us()), wall_ns)?;
        let resp = self
            .http
            .post(format!("{}/v1/scheduleCancel", self.base_url))
            .json(&signed.body)
            .send()
            .await?;
        let status = resp.status();
        let v: serde_json::Value = resp.json().await?;
        if !status.is_success() {
            bail!("HTTP {}: {}", status.as_u16(), v);
        }
        let receipt: arcus::ScheduledCancelReceipt = serde_json::from_value(v)?;
        let recv_ns = self.clock.now_unix_ns();
        lease.confirm_renewal(&receipt, recv_ns, clock_to_monotonic_instant(&self.clock))?;
        Ok(())
    }

    async fn arcus_disarm_cancel_lease(&self) -> Result<()> {
        let wall_ns = self.clock.now_unix_ns();
        let signed = self
            .arc_signer
            .schedule_cancel(Some(self.market_id), None, wall_ns)?;
        let resp = self
            .http
            .post(format!("{}/v1/scheduleCancel", self.base_url))
            .json(&signed.body)
            .send()
            .await?;
        let status = resp.status();
        let v: serde_json::Value = resp.json().await?;
        if !status.is_success() {
            bail!("HTTP {}: {}", status.as_u16(), v);
        }
        ensure!(
            v["status"] == "disarmed" && v["time"].is_null(),
            "unexpected disarm receipt: {v}"
        );
        Ok(())
    }

    async fn rh_active_orders_count(&self) -> Result<usize> {
        let resp = self
            .http
            .get(format!("{}/api/v1/accountActiveOrders", self.base_url))
            .send()
            .await?;
        let status = resp.status();
        let v: serde_json::Value = resp.json().await?;
        if !status.is_success() {
            bail!("get_active_orders HTTP {}: {}", status.as_u16(), v);
        }
        Ok(v["orders"].as_array().map_or(0, Vec::len))
    }

    async fn rh_position_and_equity(&self, include_equity: bool) -> Result<RhAccountSnap> {
        let resp = self
            .http
            .get(format!("{}/api/v1/account", self.base_url))
            .send()
            .await?;
        let status = resp.status();
        let v: serde_json::Value = resp.json().await?;
        if !status.is_success() {
            bail!("get_position HTTP {}: {}", status.as_u16(), v);
        }
        let parsed: RhAccountsResp = serde_json::from_value(v)?;
        let acct = parsed
            .accounts
            .into_iter()
            .next()
            .context("missing fake RH account")?;
        let pos = acct
            .positions
            .iter()
            .find(|p| p.market_id == 15)
            .map(|p| p.position.parse::<f64>().unwrap_or(0.0) * f64::from(p.sign))
            .unwrap_or(0.0);
        let (equity_usd, account_type) = if include_equity {
            (Some(parse_rh_equity(&acct)?), acct.account_type)
        } else {
            (None, None)
        };
        Ok(RhAccountSnap {
            position: pos,
            transaction_time: (acct.transaction_time > 0).then_some(acct.transaction_time),
            equity_usd,
            account_type,
        })
    }

    async fn rh_terminal_order(
        &self,
        coi: i64,
        market: i64,
    ) -> Result<Option<crate::exchanges::lighter::trading::recovery::HistoricalOrder>> {
        use crate::exchanges::lighter::trading::recovery::{
            HistoricalOrder, OrderState, order_state,
        };
        let v: Vec<HistoricalOrder> = self
            .http
            .get(format!("{}/api/v1/accountOrders", self.base_url))
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        Ok(match order_state(&v, coi, 1, market)? {
            OrderState::Terminal { order, .. } => Some(order.clone()),
            _ => None,
        })
    }
    async fn rh_place_ioc_hedge(
        &self,
        side: OrderSide,
        qty: f64,
        limit_price: f64,
        on_signed: &mut (dyn FnMut(i64) -> Result<()> + Send),
    ) -> Result<i64> {
        let coi = self
            .next_coi
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        on_signed(coi)?;
        let resp = self
            .http
            .post(format!("{}/api/v1/sendTx", self.base_url))
            .json(&json!({
                "side": match side { OrderSide::Buy => "buy", OrderSide::Sell => "sell" },
                "qty": qty, "coi": coi,
                "price": limit_price,
            }))
            .send()
            .await?;
        let status = resp.status();
        let v: serde_json::Value = resp.json().await?;
        if !status.is_success() {
            bail!("sendTx HTTP {}: {}", status.as_u16(), v);
        }
        Ok(coi)
    }

    fn rh_set_max_worst_case_position(&self, _max_pos: f64) {}
}
