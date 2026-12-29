//! Live background strictly-passive Arcus Private WS witness shared per account.

use super::{ArcusPassiveWsLedger, PassiveOrderQuery, PassiveTerminalOutcome};
use crate::exchanges::arcus::private_ws::{ArcusPrivateWs, ArcusPrivateWsConfig, PrivateChannel};
use anyhow::Result;
use rust_decimal::Decimal;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::Notify;

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

/// Live background strictly-passive Arcus Private WS order/fill witness shared per account.
pub struct ArcusPassiveWsWitness {
    ledger: Arc<StdMutex<ArcusPassiveWsLedger>>,
    notify: Arc<Notify>,
    _client: ArcusPrivateWs,
    consumer: tokio::task::JoinHandle<()>,
}

impl Drop for ArcusPassiveWsWitness {
    fn drop(&mut self) {
        self.consumer.abort();
    }
}

impl ArcusPassiveWsWitness {
    /// Spawn a strictly-passive (`passive_only = true`) witness subscribed to `orders` + `userFills`.
    pub fn spawn_with_url(
        endpoint_url: impl Into<String>,
        address: &str,
        account_index: u8,
    ) -> Result<Self> {
        let mut cfg = ArcusPrivateWsConfig::new(endpoint_url, address, account_index)?;
        cfg.channels = vec![PrivateChannel::Orders, PrivateChannel::UserFills];
        cfg.passive_only = true;
        cfg.fills_snapshot = true;
        let (client, mut rx) = ArcusPrivateWs::spawn(cfg)?;
        let ledger = Arc::new(StdMutex::new(ArcusPassiveWsLedger::new(
            address,
            account_index,
        )));
        let notify = Arc::new(Notify::new());
        let (ledger_bg, notify_bg) = (Arc::clone(&ledger), Arc::clone(&notify));
        let consumer = tokio::spawn(async move {
            while let Some(ev) = rx.recv().await {
                let (now_ms, now_instant) = (now_unix_ms(), Instant::now());
                ledger_bg
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .on_event(ev, now_ms, now_instant);
                notify_bg.notify_waiters();
            }
            ledger_bg
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .mark_closed();
            notify_bg.notify_waiters();
        });
        Ok(Self {
            ledger,
            notify,
            _client: client,
            consumer,
        })
    }

    pub(crate) fn lineage_clear(&self, market: u16, oid: Option<&str>, cid: Option<&str>) -> bool {
        self.ledger
            .lock()
            .is_ok_and(|v| !v.conflicts.blocks(market, oid, cid))
    }

    pub(crate) fn permits_negative_lookup(&self, market: u16, cid: &str) -> bool {
        self.ledger
            .lock()
            .is_ok_and(|v| v.permits_negative_lookup(market, cid))
    }

    pub(crate) fn bind_receipt(&self, market: u16, cid: &str, oid: &str) -> bool {
        self.ledger
            .lock()
            .is_ok_and(|mut v| v.bind_order(market, cid, oid))
    }

    pub(crate) fn observe_rest(&self, order: &crate::exchanges::arcus::Order, cid: &str) -> bool {
        self.ledger
            .lock()
            .is_ok_and(|mut v| v.observe_rest(order, cid))
    }

    pub(crate) fn confirm_result(&self, market: u16, result: &super::VenueOrderResult) -> bool {
        self.ledger
            .lock()
            .is_ok_and(|mut v| v.confirm_result(market, result))
    }

    pub(crate) fn allows_submission(&self, market: u16, wire: &super::VenueOrderReq) -> bool {
        self.ledger
            .lock()
            .is_ok_and(|v| v.allows_submission(market, wire))
    }

    pub fn is_continuous(&self) -> bool {
        self.ledger
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_continuous()
    }

    pub fn discontinuities(&self) -> u64 {
        self.ledger
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .discontinuities()
    }

    pub async fn wait_continuous(&self, timeout: Duration) -> bool {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let notified = self.notify.notified();
            if self.is_continuous() {
                return true;
            }
            if tokio::time::timeout_at(deadline, notified).await.is_err() {
                return self.is_continuous();
            }
        }
    }

    pub fn lookup_order(
        &self,
        expected_address: &str,
        expected_account_index: u8,
        q: PassiveOrderQuery<'_>,
    ) -> PassiveTerminalOutcome {
        self.ledger
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .lookup_order(expected_address, expected_account_index, q)
    }

    pub(crate) fn record_submission(
        &self,
        market_id: u16,
        wire: &super::VenueOrderReq,
        submitted_at: Instant,
    ) -> bool {
        self.ledger
            .lock()
            .is_ok_and(|mut v| v.record_submission(market_id, wire, submitted_at))
    }

    pub fn recorded_submission(&self, market_id: u16, client_order_id: &str) -> Option<Instant> {
        self.ledger
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .recorded_submission(market_id, client_order_id)
    }

    pub fn lookup_recorded_order_fast(
        &self,
        expected_address: &str,
        expected_account_index: u8,
        market_id: u16,
        client_order_id: &str,
        expected_order_id: Option<&str>,
        require_complete_fills: bool,
    ) -> PassiveTerminalOutcome {
        self.ledger
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .lookup_recorded_order_fast(
                expected_address,
                expected_account_index,
                market_id,
                client_order_id,
                expected_order_id,
                require_complete_fills,
            )
    }

    pub fn lookup_recorded_fill_vwap(
        &self,
        expected_address: &str,
        expected_account_index: u8,
        market_id: u16,
        order_id: &str,
        expected_filled: Decimal,
    ) -> Option<Decimal> {
        self.ledger
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .lookup_recorded_fill_vwap(
                expected_address,
                expected_account_index,
                market_id,
                order_id,
                expected_filled,
            )
    }

    pub async fn wait_for_outcome(
        &self,
        expected_address: &str,
        expected_account_index: u8,
        q: PassiveOrderQuery<'_>,
        timeout: Duration,
    ) -> PassiveTerminalOutcome {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let notified = self.notify.notified();
            let outcome = self.lookup_order(expected_address, expected_account_index, q);
            if !matches!(outcome, PassiveTerminalOutcome::NotReady) {
                return outcome;
            }
            if tokio::time::timeout_at(deadline, notified).await.is_err() {
                return self.lookup_order(expected_address, expected_account_index, q);
            }
        }
    }
}
