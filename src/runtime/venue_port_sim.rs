//! Deterministic fault-injecting in-memory [`VenuePort`] for offline strategy & safety tests.

use super::super::{
    VenueAccountState, VenueLegFundingSample, VenueMarketSpec, VenueOrderReq, VenueOrderResult,
    VenueOrderStatus, VenuePort,
};
use crate::strategy::basis_core::NormalizedLegBook;
use crate::strategy::venue_guards::ReferenceOracleSample;
use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use parking_lot::Mutex;
use rust_decimal::Decimal;
use std::collections::VecDeque;
use std::sync::Arc;

/// Scripted order outcome for deterministic fault-injection testing with [`SimVenuePort`].
#[derive(Debug, Clone)]
pub enum SimOrderOutcome {
    FillFull,
    FillRatio(Decimal),
    Reject(String),
    /// Injected transport / HTTP error (e.g. HTTP 429) returned as `Err(anyhow!(...))`.
    SubmitError(String),
    UncertainTimeout,
    /// Rests on the book, then fills passively after `after_polls` terminal-status queries.
    RestThenFill {
        after_polls: usize,
    },
    /// Rests until `cancel_order` is invoked, then settles with `fill_on_cancel_ratio` filled
    /// (`0` = clean cancel zero fill; `1` = cancel-race full fill).
    RestUntilCanceled {
        fill_on_cancel_ratio: Decimal,
    },
    /// Rests until canceled, after which terminal lookup stays ambiguous (`None`) to test fail-closed halt.
    RestUncertainAfterCancel,
}

#[derive(Debug, Clone)]
struct SimRestingOrder {
    client_order_id: String,
    exchange_order_id: String,
    is_buy: bool,
    qty: Decimal,
    limit_price: Decimal,
    polls_remaining: Option<usize>,
    fill_on_cancel_ratio: Decimal,
    uncertain_after_cancel: bool,
    canceled: bool,
    settled: Option<VenueOrderResult>,
}

#[cfg(test)]
struct SubmitHook(Box<dyn FnOnce() + Send>);

#[cfg(test)]
impl std::fmt::Debug for SubmitHook {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SubmitHook(..)")
    }
}

#[derive(Debug)]
struct SimInner {
    book: Option<NormalizedLegBook>,
    tick_size: Option<Decimal>,
    equity_usd: f64,
    position_qty: Decimal,
    open_orders_count: usize,
    authoritative_account: bool,
    fail_next_account_queries: usize,
    outcomes: VecDeque<SimOrderOutcome>,
    submitted: Vec<VenueOrderReq>,
    #[cfg(test)]
    recovery: Option<super::super::RecoveryLookup>,
    #[cfg(test)]
    account_scope: String,
    #[cfg(test)]
    on_next_submit: Option<SubmitHook>,
    #[cfg(test)]
    cancel_polls_remaining: usize,
    resting: Option<SimRestingOrder>,
    cancel_calls: usize,
    account_queries: usize,
    terminal_queries: usize,
    book_queries: usize,
    last_book_now_ms: Option<u64>,
    max_fast_book_age_ms: Option<u64>,
    fast_terminal_push: bool,
    funding_sample: Option<VenueLegFundingSample>,
    oracle_sample: Option<ReferenceOracleSample>,
}

/// Deterministic fault-injecting in-memory [`VenuePort`] for offline strategy & safety verification.
#[derive(Debug, Clone)]
pub struct SimVenuePort {
    spec: VenueMarketSpec,
    inner: Arc<Mutex<SimInner>>,
}

impl SimVenuePort {
    pub fn new(spec: VenueMarketSpec, initial_equity_usd: f64) -> Result<Self> {
        spec.validate()?;
        Ok(Self {
            spec,
            inner: Arc::new(Mutex::new(SimInner {
                book: None,
                tick_size: None,
                equity_usd: initial_equity_usd,
                position_qty: Decimal::ZERO,
                open_orders_count: 0,
                authoritative_account: true,
                fail_next_account_queries: 0,
                outcomes: VecDeque::new(),
                submitted: Vec::new(),
                #[cfg(test)]
                recovery: None,
                #[cfg(test)]
                account_scope: "synthetic".into(),
                #[cfg(test)]
                on_next_submit: None,
                #[cfg(test)]
                cancel_polls_remaining: 0,
                resting: None,
                cancel_calls: 0,
                account_queries: 0,
                terminal_queries: 0,
                book_queries: 0,
                last_book_now_ms: None,
                max_fast_book_age_ms: None,
                fast_terminal_push: false,
                funding_sample: None,
                oracle_sample: None,
            })),
        })
    }

    pub fn set_book(&self, book: NormalizedLegBook) {
        self.inner.lock().book = Some(book);
    }

    pub fn clear_book(&self) {
        self.inner.lock().book = None;
    }

    pub fn set_funding_sample(&self, sample: Option<VenueLegFundingSample>) {
        self.inner.lock().funding_sample = sample;
    }

    pub fn set_oracle_sample(&self, sample: Option<ReferenceOracleSample>) {
        self.inner.lock().oracle_sample = sample;
    }

    pub fn set_tick_size(&self, tick: Decimal) {
        self.inner.lock().tick_size = Some(tick);
    }

    #[cfg(test)]
    pub(crate) fn set_account_scope(&self, scope: &str) {
        self.inner.lock().account_scope = scope.to_owned();
    }

    #[cfg(test)]
    pub(crate) fn set_recovery_lookup(&self, lookup: super::super::RecoveryLookup) {
        self.inner.lock().recovery = Some(lookup);
    }

    /// Run a one-shot test hook immediately after the next `submit_order` completes (with lock
    /// released), enabling realistic post-Leg-1 book/clock mutations during Leg-1 RTT.
    #[cfg(test)]
    pub(crate) fn on_next_submit(&self, hook: impl FnOnce() + Send + 'static) {
        self.inner.lock().on_next_submit = Some(SubmitHook(Box::new(hook)));
    }
    #[cfg(test)]
    pub(crate) fn set_cancel_settle_delay_polls(&self, polls: usize) {
        self.inner.lock().cancel_polls_remaining = polls;
    }
    pub fn set_position(&self, qty: Decimal) {
        self.inner.lock().position_qty = qty;
    }

    pub fn set_open_orders(&self, count: usize) {
        self.inner.lock().open_orders_count = count;
    }

    pub fn set_equity(&self, equity_usd: f64) {
        self.inner.lock().equity_usd = equity_usd;
    }

    pub fn set_authoritative_account(&self, authoritative: bool) {
        self.inner.lock().authoritative_account = authoritative;
    }

    pub fn fail_next_account_queries(&self, n: usize) {
        self.inner.lock().fail_next_account_queries = n;
    }

    pub fn push_outcome(&self, outcome: SimOrderOutcome) {
        self.inner.lock().outcomes.push_back(outcome);
    }

    pub fn position(&self) -> Decimal {
        self.inner.lock().position_qty
    }

    pub fn submitted_orders(&self) -> Vec<VenueOrderReq> {
        self.inner.lock().submitted.clone()
    }

    pub fn cancel_calls(&self) -> usize {
        self.inner.lock().cancel_calls
    }

    pub fn account_queries(&self) -> usize {
        self.inner.lock().account_queries
    }

    pub fn terminal_queries(&self) -> usize {
        self.inner.lock().terminal_queries
    }

    pub fn book_queries(&self) -> usize {
        self.inner.lock().book_queries
    }

    pub fn last_book_now_ms(&self) -> Option<u64> {
        self.inner.lock().last_book_now_ms
    }

    pub fn set_fast_book_max_age_ms(&self, max_age_ms: Option<u64>) {
        self.inner.lock().max_fast_book_age_ms = max_age_ms;
    }

    pub fn set_fast_terminal_push(&self, enabled: bool) {
        self.inner.lock().fast_terminal_push = enabled;
    }
}

impl SimVenuePort {
    fn poll_resting_locked(g: &mut SimInner, client_order_id: &str) -> Option<VenueOrderResult> {
        let r = g.resting.as_mut()?;
        if r.client_order_id != client_order_id {
            return None;
        }
        if let Some(done) = r.settled.clone() {
            return Some(done);
        }
        if let Some(rem) = r.polls_remaining.as_mut() {
            if *rem > 0 {
                *rem -= 1;
                return None;
            }
            let filled = r.qty;
            let is_buy = r.is_buy;
            let res = VenueOrderResult {
                client_order_id: r.client_order_id.clone(),
                exchange_order_id: Some(r.exchange_order_id.clone()),
                status: VenueOrderStatus::Filled,
                filled_qty: filled,
                avg_fill_price: Some(r.limit_price),
                reason: None,
            };
            r.settled = Some(res.clone());
            g.open_orders_count = g.open_orders_count.saturating_sub(1);
            if is_buy {
                g.position_qty += filled;
            } else {
                g.position_qty -= filled;
            }
            return Some(res);
        }
        if r.canceled {
            if r.uncertain_after_cancel {
                return None;
            }
            #[cfg(test)]
            if g.cancel_polls_remaining > 0 {
                g.cancel_polls_remaining -= 1;
                return None;
            }
            let filled = (r.qty * r.fill_on_cancel_ratio)
                .max(Decimal::ZERO)
                .min(r.qty);
            let is_buy = r.is_buy;
            let status = if filled == r.qty {
                VenueOrderStatus::Filled
            } else if filled > Decimal::ZERO {
                VenueOrderStatus::PartialFill
            } else {
                VenueOrderStatus::Rejected
            };
            let res = VenueOrderResult {
                client_order_id: r.client_order_id.clone(),
                exchange_order_id: Some(r.exchange_order_id.clone()),
                status,
                filled_qty: filled,
                avg_fill_price: (filled > Decimal::ZERO).then_some(r.limit_price),
                reason: (filled < r.qty).then(|| "canceled".to_owned()),
            };
            r.settled = Some(res.clone());
            if filled > Decimal::ZERO {
                if is_buy {
                    g.position_qty += filled;
                } else {
                    g.position_qty -= filled;
                }
            }
            return Some(res);
        }
        None
    }
}

#[async_trait]
impl VenuePort for SimVenuePort {
    #[cfg(test)]
    fn recovery_scope(&self) -> Option<String> {
        Some(self.inner.lock().account_scope.clone())
    }
    #[cfg(test)]
    async fn recovery_lookup(
        &self,
        _: &VenueOrderReq,
        _: Option<&str>,
        _: u32,
        _: aleph_domain::JournalNs,
    ) -> Result<super::super::RecoveryLookup> {
        Ok(self
            .inner
            .lock()
            .recovery
            .clone()
            .unwrap_or(super::super::RecoveryLookup::Inconclusive))
    }

    fn spec(&self) -> &VenueMarketSpec {
        &self.spec
    }

    async fn fetch_book(&self, now_ms: u64) -> Result<NormalizedLegBook> {
        let mut g = self.inner.lock();
        g.book_queries += 1;
        g.last_book_now_ms = Some(now_ms);
        g.book
            .clone()
            .with_context(|| format!("SimVenuePort {} has no book loaded", self.spec.venue))
    }

    fn has_fast_book_feed(&self) -> bool {
        self.inner.lock().max_fast_book_age_ms.is_some()
    }

    fn try_read_fast_book(&self, now_ms: u64) -> Option<NormalizedLegBook> {
        let mut g = self.inner.lock();
        let max_age = g.max_fast_book_age_ms?;
        g.last_book_now_ms = Some(now_ms);
        let book = g.book.clone()?;
        (now_ms.saturating_sub(book.receipt_ms) <= max_age).then_some(book)
    }

    fn try_read_local_book_nonblocking(&self, now_ms: u64) -> Option<NormalizedLegBook> {
        let mut g = self.inner.lock();
        if let Some(max_age) = g.max_fast_book_age_ms {
            g.last_book_now_ms = Some(now_ms);
            let book = g.book.clone()?;
            return (now_ms.saturating_sub(book.receipt_ms) <= max_age).then_some(book);
        }
        let book = g.book.clone()?;
        g.book_queries += 1;
        g.last_book_now_ms = Some(now_ms);
        Some(book)
    }

    fn has_fast_terminal_feed(&self) -> bool {
        self.inner.lock().fast_terminal_push
    }

    fn try_poll_order_terminal_fast(
        &self,
        client_order_id: &str,
        _exchange_order_id: Option<&str>,
    ) -> Option<VenueOrderResult> {
        let mut g = self.inner.lock();
        if !g.fast_terminal_push {
            return None;
        }
        Self::poll_resting_locked(&mut g, client_order_id)
    }

    async fn fetch_account(&self, now_ms: u64) -> Result<VenueAccountState> {
        let mut g = self.inner.lock();
        g.account_queries += 1;
        if g.fail_next_account_queries > 0 {
            g.fail_next_account_queries -= 1;
            bail!("injected account query failure on {}", self.spec.venue);
        }
        Ok(VenueAccountState {
            equity_usd: g.equity_usd,
            available_margin_usd: g.equity_usd,
            position_qty: g.position_qty,
            open_orders_count: g.open_orders_count,
            observed_at_ms: now_ms,
            is_authoritative: g.authoritative_account,
        })
    }

    async fn submit_order(&self, req: &VenueOrderReq) -> Result<VenueOrderResult> {
        let mut g = self.inner.lock();
        g.submitted.push(req.clone());
        let outcome = g.outcomes.pop_front().unwrap_or(SimOrderOutcome::FillFull);
        let fill_px = g
            .book
            .as_ref()
            .map(|b| if req.is_buy { b.ask_px } else { b.bid_px })
            .unwrap_or(req.limit_price);
        let seq = g.submitted.len();
        let result = match outcome {
            SimOrderOutcome::FillFull => {
                if req.is_buy {
                    g.position_qty += req.qty;
                } else {
                    g.position_qty -= req.qty;
                }
                Ok(VenueOrderResult {
                    client_order_id: req.client_order_id.clone(),
                    exchange_order_id: Some(format!("sim-{}-{seq}", self.spec.venue)),
                    status: VenueOrderStatus::Filled,
                    filled_qty: req.qty,
                    avg_fill_price: Some(fill_px),
                    reason: None,
                })
            }
            SimOrderOutcome::FillRatio(ratio) => {
                let filled = (req.qty * ratio).max(Decimal::ZERO).min(req.qty);
                if req.is_buy {
                    g.position_qty += filled;
                } else {
                    g.position_qty -= filled;
                }
                let status = if filled == req.qty {
                    VenueOrderStatus::Filled
                } else if filled > Decimal::ZERO {
                    VenueOrderStatus::PartialFill
                } else {
                    VenueOrderStatus::Rejected
                };
                Ok(VenueOrderResult {
                    client_order_id: req.client_order_id.clone(),
                    exchange_order_id: Some(format!("sim-{}-{seq}", self.spec.venue)),
                    status,
                    filled_qty: filled,
                    avg_fill_price: (filled > Decimal::ZERO).then_some(fill_px),
                    reason: (filled < req.qty).then(|| "partial_fill".to_owned()),
                })
            }
            SimOrderOutcome::Reject(msg) => Ok(VenueOrderResult {
                client_order_id: req.client_order_id.clone(),
                exchange_order_id: None,
                status: VenueOrderStatus::Rejected,
                filled_qty: Decimal::ZERO,
                avg_fill_price: None,
                reason: Some(msg),
            }),
            SimOrderOutcome::SubmitError(msg) => Err(anyhow::anyhow!("{msg}")),
            SimOrderOutcome::UncertainTimeout => Ok(VenueOrderResult {
                client_order_id: req.client_order_id.clone(),
                exchange_order_id: None,
                status: VenueOrderStatus::UncertainTimeout,
                filled_qty: Decimal::ZERO,
                avg_fill_price: None,
                reason: Some("timeout_receipt_uncertain".to_owned()),
            }),
            SimOrderOutcome::RestThenFill { after_polls } => {
                let oid = format!("sim-rest-{}-{seq}", self.spec.venue);
                g.open_orders_count += 1;
                g.resting = Some(SimRestingOrder {
                    client_order_id: req.client_order_id.clone(),
                    exchange_order_id: oid.clone(),
                    is_buy: req.is_buy,
                    qty: req.qty,
                    limit_price: req.limit_price,
                    polls_remaining: Some(after_polls),
                    fill_on_cancel_ratio: Decimal::ZERO,
                    uncertain_after_cancel: false,
                    canceled: false,
                    settled: None,
                });
                Ok(VenueOrderResult {
                    client_order_id: req.client_order_id.clone(),
                    exchange_order_id: Some(oid),
                    status: VenueOrderStatus::Resting,
                    filled_qty: Decimal::ZERO,
                    avg_fill_price: None,
                    reason: None,
                })
            }
            SimOrderOutcome::RestUntilCanceled {
                fill_on_cancel_ratio,
            } => {
                let oid = format!("sim-rest-{}-{seq}", self.spec.venue);
                g.open_orders_count += 1;
                g.resting = Some(SimRestingOrder {
                    client_order_id: req.client_order_id.clone(),
                    exchange_order_id: oid.clone(),
                    is_buy: req.is_buy,
                    qty: req.qty,
                    limit_price: req.limit_price,
                    polls_remaining: None,
                    fill_on_cancel_ratio,
                    uncertain_after_cancel: false,
                    canceled: false,
                    settled: None,
                });
                Ok(VenueOrderResult {
                    client_order_id: req.client_order_id.clone(),
                    exchange_order_id: Some(oid),
                    status: VenueOrderStatus::Resting,
                    filled_qty: Decimal::ZERO,
                    avg_fill_price: None,
                    reason: None,
                })
            }
            SimOrderOutcome::RestUncertainAfterCancel => {
                let oid = format!("sim-rest-{}-{seq}", self.spec.venue);
                g.open_orders_count += 1;
                g.resting = Some(SimRestingOrder {
                    client_order_id: req.client_order_id.clone(),
                    exchange_order_id: oid.clone(),
                    is_buy: req.is_buy,
                    qty: req.qty,
                    limit_price: req.limit_price,
                    polls_remaining: None,
                    fill_on_cancel_ratio: Decimal::ZERO,
                    uncertain_after_cancel: true,
                    canceled: false,
                    settled: None,
                });
                Ok(VenueOrderResult {
                    client_order_id: req.client_order_id.clone(),
                    exchange_order_id: Some(oid),
                    status: VenueOrderStatus::Resting,
                    filled_qty: Decimal::ZERO,
                    avg_fill_price: None,
                    reason: None,
                })
            }
        };
        #[cfg(test)]
        let post_submit = g.on_next_submit.take();
        drop(g);
        #[cfg(test)]
        if let Some(hook) = post_submit {
            (hook.0)();
        }
        result
    }

    async fn cancel_all(&self) -> Result<usize> {
        let mut g = self.inner.lock();
        g.cancel_calls += 1;
        let canceled = g.open_orders_count;
        g.open_orders_count = 0;
        if let Some(r) = g.resting.as_mut() {
            r.canceled = true;
        }
        Ok(canceled)
    }

    fn has_price_quantizer(&self) -> bool {
        self.inner.lock().tick_size.is_some()
    }

    fn price_tick_at(&self, _price: Decimal) -> Option<Decimal> {
        self.inner.lock().tick_size
    }

    async fn cancel_order(
        &self,
        client_order_id: &str,
        _exchange_order_id: Option<&str>,
    ) -> Result<()> {
        let mut g = self.inner.lock();
        g.cancel_calls += 1;
        if let Some(r) = g.resting.as_mut()
            && r.client_order_id == client_order_id
        {
            r.canceled = true;
            g.open_orders_count = g.open_orders_count.saturating_sub(1);
        }
        Ok(())
    }

    async fn query_order_terminal(
        &self,
        client_order_id: &str,
        _exchange_order_id: Option<&str>,
    ) -> Result<Option<VenueOrderResult>> {
        let mut g = self.inner.lock();
        g.terminal_queries += 1;
        Ok(Self::poll_resting_locked(&mut g, client_order_id))
    }

    fn try_read_funding_sample(&self, _now_ms: u64) -> Option<VenueLegFundingSample> {
        self.inner.lock().funding_sample
    }

    fn try_read_oracle_sample(&self, _now_ms: u64) -> Option<ReferenceOracleSample> {
        self.inner.lock().oracle_sample.clone()
    }
}
