use super::super::cli::{Command, parse_command};
use super::super::emergency::{emergency_fail_safe_with_delays, flatten_both_legs_once};
use super::super::venues::{
    ArcusFillSnap, ArcusOrderSnap, ArcusPlaceSnap, CanaryVenueApi, RhAccountSnap,
};
use super::{base_live_test_cfg, test_dir, write_test_shm_file};
use crate::exchanges::arcus::{Account as ArcusAccount, CancelLease, HistoryWindow};
use crate::exchanges::lighter::trading::recovery::HistoricalOrder;
use crate::strategy::arcus_rh_turnover::{CancelRpcOutcome, OrderSide, VenueBook};
use aleph_domain::{Clock, SystemClock};
use anyhow::{Result, bail};
use async_trait::async_trait;
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;
use std::fs;
use std::path::PathBuf;
use std::sync::Mutex;

#[derive(Default)]
struct EmergencyMockState {
    arc_pos: f64,
    rh_pos: f64,
    arc_open_orders: usize,
    rh_active_orders: usize,
    fail_arc_pos: bool,
    fail_rh_pos: bool,
    fail_rh_bbo: bool,
    arc_ioc_orders: Vec<(OrderSide, f64, f64, bool)>,
    rh_ioc_orders: Vec<(OrderSide, f64, f64)>,
    cancel_all_calls: usize,
}

struct EmergencyMockApi {
    account: ArcusAccount,
    state: Mutex<EmergencyMockState>,
}

impl EmergencyMockApi {
    fn new(state: EmergencyMockState) -> Self {
        Self {
            account: ArcusAccount::new("0x1111111111111111111111111111111111111111", 0).unwrap(),
            state: Mutex::new(state),
        }
    }
}

#[async_trait]
impl CanaryVenueApi for EmergencyMockApi {
    fn arcus_account(&self) -> &ArcusAccount {
        &self.account
    }
    fn arcus_market_id(&self) -> u16 {
        1
    }
    async fn arcus_open_orders(&self) -> Result<Vec<ArcusOrderSnap>> {
        let n = self.state.lock().unwrap().arc_open_orders;
        Ok((0..n)
            .map(|i| ArcusOrderSnap {
                order_id: format!("oid-{i}"),
                client_id: Some(format!("cid-{i}")),
                status: "OPEN".to_owned(),
                remaining_qty: 0.01,
                filled_qty: Some(0.0),
            })
            .collect())
    }
    async fn arcus_order(&self, _id: &str) -> Result<Option<ArcusOrderSnap>> {
        Ok(None)
    }
    async fn arcus_order_history(&self, _from_us: u64) -> Result<Vec<ArcusOrderSnap>> {
        Ok(vec![])
    }
    async fn arcus_fills(&self, _w: &HistoryWindow) -> Result<Vec<ArcusFillSnap>> {
        Ok(vec![])
    }
    async fn arcus_positions(&self) -> Result<f64> {
        let st = self.state.lock().unwrap();
        if st.fail_arc_pos {
            bail!("arc pos unavailable");
        }
        Ok(st.arc_pos)
    }
    async fn arcus_account_equity(&self) -> Result<f64> {
        Ok(100.0)
    }
    async fn arcus_bbo(&self) -> Result<VenueBook> {
        Ok(VenueBook {
            bid_px: 699.90,
            ask_px: 700.10,
            bid_sz: 5.0,
            ask_sz: 5.0,
            source_ms: 1_000,
            receipt_ms: 1_000,
        })
    }
    async fn arcus_place_alo(
        &self,
        _side: OrderSide,
        _qty: Decimal,
        _price: Decimal,
        _reduce_only: bool,
        _client_id: &str,
    ) -> Result<ArcusPlaceSnap> {
        unreachable!()
    }
    async fn arcus_place_ioc(
        &self,
        side: OrderSide,
        qty: Decimal,
        price: Decimal,
        reduce_only: bool,
        _client_id: &str,
    ) -> Result<ArcusPlaceSnap> {
        let mut st = self.state.lock().unwrap();
        let q = qty.to_f64().unwrap();
        let px = price.to_f64().unwrap();
        st.arc_ioc_orders.push((side, q, px, reduce_only));
        assert!(reduce_only, "emergency IOC must always be reduce_only");
        let delta = side.sign() * q;
        st.arc_pos = if st.arc_pos + delta == 0.0 || (st.arc_pos * (st.arc_pos + delta)) <= 0.0 {
            0.0
        } else {
            st.arc_pos + delta
        };
        Ok(ArcusPlaceSnap {
            http_status: 202,
            status: "FILLED".to_owned(),
            order_id: Some("ioc-1".to_owned()),
            rejection_reason: None,
        })
    }
    async fn arcus_cancel_by_client_id(&self, _cid: &str) -> CancelRpcOutcome {
        CancelRpcOutcome::Accepted202
    }
    async fn arcus_cancel_by_order_id(&self, _oid: &str) -> CancelRpcOutcome {
        CancelRpcOutcome::Accepted202
    }
    async fn arcus_cancel_all(&self) -> Result<()> {
        let mut st = self.state.lock().unwrap();
        st.cancel_all_calls += 1;
        st.arc_open_orders = 0;
        Ok(())
    }
    async fn arcus_renew_cancel_lease(&self, _lease: &mut CancelLease) -> Result<()> {
        Ok(())
    }
    async fn arcus_disarm_cancel_lease(&self) -> Result<()> {
        Ok(())
    }
    async fn rh_bbo(&self, _market_id: i64) -> Result<VenueBook> {
        if self.state.lock().unwrap().fail_rh_bbo {
            bail!("rh REST BBO WAF-gated");
        }
        Ok(VenueBook {
            bid_px: 699.80,
            ask_px: 700.20,
            bid_sz: 5.0,
            ask_sz: 5.0,
            source_ms: 1_000,
            receipt_ms: 1_000,
        })
    }
    async fn rh_active_orders_count(&self) -> Result<usize> {
        Ok(self.state.lock().unwrap().rh_active_orders)
    }
    async fn rh_position_and_equity(&self, _include_equity: bool) -> Result<RhAccountSnap> {
        let st = self.state.lock().unwrap();
        if st.fail_rh_pos {
            bail!("rh pos unavailable");
        }
        Ok(RhAccountSnap {
            position: st.rh_pos,
            transaction_time: Some(1_000),
            equity_usd: None,
            account_type: Some(0),
        })
    }
    async fn rh_place_ioc_hedge(
        &self,
        _side: OrderSide,
        _qty: f64,
        _limit_price: f64,
        _on_signed: &mut (dyn FnMut(i64) -> Result<()> + Send),
    ) -> Result<i64> {
        unreachable!()
    }
    async fn rh_place_ioc_reduce_only(
        &self,
        side: OrderSide,
        qty: f64,
        limit_price: f64,
        _on_signed: &mut (dyn FnMut(i64) -> Result<()> + Send),
    ) -> Result<i64> {
        let mut st = self.state.lock().unwrap();
        st.rh_ioc_orders.push((side, qty, limit_price));
        let delta = side.sign() * qty;
        st.rh_pos = if (st.rh_pos * (st.rh_pos + delta)) <= 0.0 {
            0.0
        } else {
            st.rh_pos + delta
        };
        Ok(777)
    }
    async fn rh_terminal_order(&self, _coi: i64, _market: i64) -> Result<Option<HistoricalOrder>> {
        Ok(None)
    }
    fn rh_set_max_worst_case_position(&self, _max_pos: f64) {}
}

#[tokio::test]
async fn emergency_fail_safe_flattens_verified_unhedged_arcus_long() {
    let dir = test_dir("emergency_arcus_unhedged");
    let cfg = base_live_test_cfg(&dir, &dir.join("book"));
    let api = EmergencyMockApi::new(EmergencyMockState {
        arc_pos: 0.02,
        rh_pos: 0.0,
        arc_open_orders: 1,
        ..Default::default()
    });
    let audit = emergency_fail_safe_with_delays(&cfg, &api, &SystemClock, 0, 0).await;
    assert_eq!(audit.arc_pos, Some(0.0));
    assert_eq!(audit.rh_pos, Some(0.0));
    assert!((audit.flattened_qty - 0.02).abs() < 1e-9);
    let st = api.state.lock().unwrap();
    assert_eq!(st.cancel_all_calls, 1);
    assert_eq!(st.arc_ioc_orders.len(), 1);
    assert_eq!(st.arc_ioc_orders[0].0, OrderSide::Sell);
    assert!(st.arc_ioc_orders[0].3);
    assert!(st.rh_ioc_orders.is_empty());
    let _ = fs::remove_dir_all(dir);
}

#[tokio::test]
async fn emergency_fail_safe_flattens_verified_unhedged_rh_short() {
    let dir = test_dir("emergency_rh_unhedged");
    let cfg = base_live_test_cfg(&dir, &dir.join("book"));
    let api = EmergencyMockApi::new(EmergencyMockState {
        arc_pos: 0.0,
        rh_pos: -0.02,
        ..Default::default()
    });
    let audit = emergency_fail_safe_with_delays(&cfg, &api, &SystemClock, 0, 0).await;
    assert_eq!(audit.arc_pos, Some(0.0));
    assert_eq!(audit.rh_pos, Some(0.0));
    let st = api.state.lock().unwrap();
    assert!(st.arc_ioc_orders.is_empty());
    assert_eq!(st.rh_ioc_orders.len(), 1);
    assert_eq!(st.rh_ioc_orders[0].0, OrderSide::Buy);
    assert!((st.rh_ioc_orders[0].1 - 0.02).abs() < 1e-9);
    let _ = fs::remove_dir_all(dir);
}

#[tokio::test]
async fn emergency_fail_safe_preserves_delta_neutral_pair_and_skips_ambiguous_state() {
    let dir = test_dir("emergency_neutral_and_ambiguous");
    let cfg = base_live_test_cfg(&dir, &dir.join("book"));

    // Case B: Delta-neutral pair (+0.02 Arcus, -0.02 Lighter) must NEVER be broken.
    let neutral_api = EmergencyMockApi::new(EmergencyMockState {
        arc_pos: 0.02,
        rh_pos: -0.02,
        ..Default::default()
    });
    let neutral_audit =
        emergency_fail_safe_with_delays(&cfg, &neutral_api, &SystemClock, 0, 0).await;
    assert_eq!(neutral_audit.arc_pos, Some(0.02));
    assert_eq!(neutral_audit.rh_pos, Some(-0.02));
    assert_eq!(neutral_audit.flattened_qty, 0.0);
    {
        let st = neutral_api.state.lock().unwrap();
        assert!(st.arc_ioc_orders.is_empty());
        assert!(st.rh_ioc_orders.is_empty());
    }

    // Case C: Unreadable leg position must fail closed without sending blind IOCs.
    let ambiguous_api = EmergencyMockApi::new(EmergencyMockState {
        arc_pos: 0.02,
        fail_rh_pos: true,
        ..Default::default()
    });
    let amb_audit = emergency_fail_safe_with_delays(&cfg, &ambiguous_api, &SystemClock, 0, 0).await;
    assert_eq!(amb_audit.rh_pos, None);
    assert_eq!(amb_audit.flattened_qty, 0.0);
    assert!(
        ambiguous_api
            .state
            .lock()
            .unwrap()
            .arc_ioc_orders
            .is_empty()
    );
    let _ = fs::remove_dir_all(dir);
}

#[tokio::test]
async fn flatten_once_cli_and_dual_leg_closure() {
    let err = parse_command(&[
        "--flatten-once".to_owned(),
        "cfg.toml".to_owned(),
        "--env".to_owned(),
        "live.env".to_owned(),
    ])
    .unwrap_err();
    assert!(err.to_string().contains("--confirm-live-canary"));

    let cmd = parse_command(&[
        "--flatten-once".to_owned(),
        "cfg.toml".to_owned(),
        "--env".to_owned(),
        "live.env".to_owned(),
        "--confirm-live-canary".to_owned(),
    ])
    .unwrap();
    assert_eq!(
        cmd,
        Command::FlattenOnce {
            config: PathBuf::from("cfg.toml"),
            env_path: PathBuf::from("live.env"),
            confirm_live_canary: true,
        }
    );

    let dir = test_dir("flatten_both_legs");
    let cfg = base_live_test_cfg(&dir, &dir.join("book"));
    let api = EmergencyMockApi::new(EmergencyMockState {
        arc_pos: 0.02,
        rh_pos: -0.02,
        arc_open_orders: 1,
        ..Default::default()
    });
    let audit = flatten_both_legs_once(&cfg, &api, &SystemClock, 0, 0)
        .await
        .unwrap();
    assert_eq!(audit.arc_pos, Some(0.0));
    assert_eq!(audit.rh_pos, Some(0.0));
    assert!((audit.flattened_qty - 0.04).abs() < 1e-9);
    let _ = fs::remove_dir_all(dir);
}

#[tokio::test]
async fn emergency_fail_safe_uses_fresh_shm_bbo_when_rh_rest_bbo_fails() {
    let clock = SystemClock;
    let dir = test_dir("emergency_shm_bbo");
    let shm_path = dir.join("bbo.shm");
    let now_ns = clock.now_unix_ns();
    write_test_shm_file(
        &shm_path,
        1005,
        7,
        8,
        Some((699.90, 700.10, 5.0, 5.0, now_ns)),
        Some((699.85, 700.15, 5.0, 5.0, now_ns)),
    );
    let cfg = base_live_test_cfg(&dir, &shm_path);
    let api = EmergencyMockApi::new(EmergencyMockState {
        arc_pos: 0.0,
        rh_pos: -0.02,
        fail_rh_bbo: true,
        ..Default::default()
    });
    let audit = emergency_fail_safe_with_delays(&cfg, &api, &clock, 0, 0).await;
    assert_eq!(audit.arc_pos, Some(0.0));
    assert_eq!(audit.rh_pos, Some(0.0));
    assert!((audit.flattened_qty - 0.02).abs() < 1e-9);
    let st = api.state.lock().unwrap();
    assert_eq!(st.rh_ioc_orders.len(), 1);
    assert_eq!(st.rh_ioc_orders[0].0, OrderSide::Buy);
    assert!(st.rh_ioc_orders[0].2 >= 700.15);
    let _ = fs::remove_dir_all(dir);
}
