use super::super::live_ops::{
    CanaryLoopOptions, HedgeOrderSpec, HedgeVerifyCtx, HedgeVerifyState, verify_rh_hedge_fill,
};
use super::super::venues::{
    ArcusFillSnap, ArcusOrderSnap, ArcusPlaceSnap, CanaryVenueApi, RhAccountSnap,
};
use super::fake_api::HttpFakeVenueApi;
use super::fake_server::{FakeVenueState, spawn_fake_venue};
use super::{base_live_test_cfg, due_books, test_dir};
use crate::exchanges::arcus::{Account as ArcusAccount, CancelLease, HistoryWindow};
use crate::exchanges::lighter::trading::recovery::HistoricalOrder;
use crate::execution::ExecutionJournal;
use crate::order_budget::LighterStandardBudget;
use crate::runtime::live_gateway::LiveVenueGateway;
use crate::strategy::arcus_rh_turnover::{ArcusRhTurnoverEngine, CancelRpcOutcome, OrderSide};
use aleph_domain::SystemClock;
use anyhow::Result;
use async_trait::async_trait;
use rust_decimal::Decimal;
use std::fs;

#[tokio::test]
async fn zero_fill_ioc_accepts_older_position_watermark_and_arms_recheck() {
    let clock = SystemClock;
    let dir = test_dir("rh_zero_fill_older_ts");
    let mut cfg = base_live_test_cfg(&dir, &dir.join("book"));
    cfg.hedge_delay_ms = 20;
    let srv = spawn_fake_venue(FakeVenueState {
        rh_tx_time: 100,
        rh_order_tx_time: Some(250),
        rh_fill_qty_on_send: 0.0,
        advance_rh_tx_on_send: false,
        ..Default::default()
    })
    .await;
    let api = HttpFakeVenueApi::new(srv.base_url.clone());
    let mut journal = ExecutionJournal::open_and_check_restart(&cfg.journal_path).unwrap();
    let mut engine = ArcusRhTurnoverEngine::new_live(cfg.clone()).unwrap();
    engine
        .on_passive_fill(1_000, OrderSide::Buy, None, 1.0, 100.0)
        .unwrap();
    let (a, r) = due_books(1_500);
    let dispatch = engine.on_book(1_500, a, r).unwrap().hedge_dispatch.unwrap();
    let mut budget = LighterStandardBudget::default();
    let opts = CanaryLoopOptions {
        hedge_verify_initial_delay_ms: Some(0),
        hedge_verify_max_attempts: 2,
        hedge_verify_retry_ms: 5,
        ..Default::default()
    };
    let mut prev_pos = 0.0;
    let mut prev_tx = Some(100);
    let mut unverified_zero = false;
    let mut recheck_at = None;
    {
        let mut hctx = HedgeVerifyCtx {
            api: &api,
            cfg: &cfg,
            rh_budget: &mut budget,
            engine: &mut engine,
            journal: &mut journal,
            gateway: None::<&LiveVenueGateway<SystemClock>>,
            opts: &opts,
        };
        let mut hstate = HedgeVerifyState {
            prev_rh_pos: &mut prev_pos,
            prev_rh_tx_time: &mut prev_tx,
            rh_unverified_zero_fill_pending: &mut unverified_zero,
            rh_zero_fill_recheck_at_ms: &mut recheck_at,
        };
        verify_rh_hedge_fill(
            &mut hctx,
            HedgeOrderSpec {
                dispatch,
                qty: 1.0,
                px: 99.95,
                intent_id: "rh-zero-older-ts".to_owned(),
            },
            &mut hstate,
            &clock,
        )
        .await
        .expect("zero-fill IOC must succeed when order_tx > stale position_tx");
    }
    assert_eq!(prev_tx, Some(100));
    assert!(unverified_zero);
    assert!(recheck_at.is_some());
    assert_eq!(engine.metrics().orphan_retries, 1);
    let _ = fs::remove_dir_all(dir);
}

#[tokio::test]
async fn zero_fill_ioc_accepts_none_position_watermark_without_dropping_prev() {
    struct NullPosTxApi {
        inner: HttpFakeVenueApi<SystemClock>,
    }
    #[async_trait]
    impl CanaryVenueApi for NullPosTxApi {
        fn arcus_account(&self) -> &ArcusAccount {
            self.inner.arcus_account()
        }
        fn arcus_market_id(&self) -> u16 {
            self.inner.arcus_market_id()
        }
        async fn arcus_open_orders(&self) -> Result<Vec<ArcusOrderSnap>> {
            self.inner.arcus_open_orders().await
        }
        async fn arcus_order(&self, id: &str) -> Result<Option<ArcusOrderSnap>> {
            self.inner.arcus_order(id).await
        }
        async fn arcus_order_history(&self, from_us: u64) -> Result<Vec<ArcusOrderSnap>> {
            self.inner.arcus_order_history(from_us).await
        }
        async fn arcus_fills(&self, w: &HistoryWindow) -> Result<Vec<ArcusFillSnap>> {
            self.inner.arcus_fills(w).await
        }
        async fn arcus_positions(&self) -> Result<f64> {
            self.inner.arcus_positions().await
        }
        async fn arcus_account_equity(&self) -> Result<f64> {
            self.inner.arcus_account_equity().await
        }
        async fn arcus_place_alo(
            &self,
            side: OrderSide,
            qty: Decimal,
            price: Decimal,
            reduce_only: bool,
            client_id: &str,
        ) -> Result<ArcusPlaceSnap> {
            self.inner
                .arcus_place_alo(side, qty, price, reduce_only, client_id)
                .await
        }
        async fn arcus_cancel_by_client_id(&self, client_id: &str) -> CancelRpcOutcome {
            self.inner.arcus_cancel_by_client_id(client_id).await
        }
        async fn arcus_cancel_by_order_id(&self, order_id: &str) -> CancelRpcOutcome {
            self.inner.arcus_cancel_by_order_id(order_id).await
        }
        async fn arcus_cancel_all(&self) -> Result<()> {
            self.inner.arcus_cancel_all().await
        }
        async fn arcus_renew_cancel_lease(&self, lease: &mut CancelLease) -> Result<()> {
            self.inner.arcus_renew_cancel_lease(lease).await
        }
        async fn arcus_disarm_cancel_lease(&self) -> Result<()> {
            self.inner.arcus_disarm_cancel_lease().await
        }
        async fn rh_active_orders_count(&self) -> Result<usize> {
            self.inner.rh_active_orders_count().await
        }
        async fn rh_position_and_equity(&self, include_equity: bool) -> Result<RhAccountSnap> {
            let mut snap = self.inner.rh_position_and_equity(include_equity).await?;
            snap.transaction_time = None;
            Ok(snap)
        }
        async fn rh_place_ioc_hedge(
            &self,
            side: OrderSide,
            qty: f64,
            limit_price: f64,
            on_signed: &mut (dyn FnMut(i64) -> Result<()> + Send),
        ) -> Result<i64> {
            self.inner
                .rh_place_ioc_hedge(side, qty, limit_price, on_signed)
                .await
        }
        async fn rh_terminal_order(
            &self,
            coi: i64,
            market: i64,
        ) -> Result<Option<HistoricalOrder>> {
            self.inner.rh_terminal_order(coi, market).await
        }
        fn rh_set_max_worst_case_position(&self, max_pos: f64) {
            self.inner.rh_set_max_worst_case_position(max_pos)
        }
    }

    let clock = SystemClock;
    let dir = test_dir("rh_zero_fill_none_ts");
    let mut cfg = base_live_test_cfg(&dir, &dir.join("book"));
    cfg.hedge_delay_ms = 20;
    let srv = spawn_fake_venue(FakeVenueState {
        rh_tx_time: 100,
        rh_order_tx_time: Some(250),
        rh_fill_qty_on_send: 0.0,
        ..Default::default()
    })
    .await;
    let api = NullPosTxApi {
        inner: HttpFakeVenueApi::new(srv.base_url.clone()),
    };
    let mut journal = ExecutionJournal::open_and_check_restart(&cfg.journal_path).unwrap();
    let mut engine = ArcusRhTurnoverEngine::new_live(cfg.clone()).unwrap();
    engine
        .on_passive_fill(1_000, OrderSide::Buy, None, 1.0, 100.0)
        .unwrap();
    let (a, r) = due_books(1_500);
    let dispatch = engine.on_book(1_500, a, r).unwrap().hedge_dispatch.unwrap();
    let mut budget = LighterStandardBudget::default();
    let opts = CanaryLoopOptions {
        hedge_verify_initial_delay_ms: Some(0),
        hedge_verify_max_attempts: 2,
        hedge_verify_retry_ms: 5,
        ..Default::default()
    };
    let mut prev_pos = 0.0;
    let mut prev_tx = Some(100);
    let mut unverified_zero = false;
    let mut recheck_at = None;
    {
        let mut hctx = HedgeVerifyCtx {
            api: &api,
            cfg: &cfg,
            rh_budget: &mut budget,
            engine: &mut engine,
            journal: &mut journal,
            gateway: None::<&LiveVenueGateway<SystemClock>>,
            opts: &opts,
        };
        let mut hstate = HedgeVerifyState {
            prev_rh_pos: &mut prev_pos,
            prev_rh_tx_time: &mut prev_tx,
            rh_unverified_zero_fill_pending: &mut unverified_zero,
            rh_zero_fill_recheck_at_ms: &mut recheck_at,
        };
        verify_rh_hedge_fill(
            &mut hctx,
            HedgeOrderSpec {
                dispatch,
                qty: 1.0,
                px: 99.95,
                intent_id: "rh-zero-none-ts".to_owned(),
            },
            &mut hstate,
            &clock,
        )
        .await
        .expect("zero-fill IOC after rollover (None ts) must succeed cleanly");
    }
    assert_eq!(prev_tx, Some(100));
    assert!(unverified_zero);
    assert!(recheck_at.is_some());
    assert_eq!(engine.metrics().orphan_retries, 1);
    let _ = fs::remove_dir_all(dir);
}
