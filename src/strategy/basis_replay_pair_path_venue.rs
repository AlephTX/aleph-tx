//! Test-only public-book venue. Emits no live orders. A passive fill needs a qualifying print.
use super::*;
use aleph_domain::MonotonicNs;
use async_trait::async_trait;
use parking_lot::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use tokio::time::Instant;

const DELAY: u64 = 250;

#[derive(Clone)]
pub(super) struct Time {
    origin: Instant,
    base: Arc<AtomicU64>,
}
impl Time {
    pub fn new(ms: u64) -> Self {
        Self {
            origin: Instant::now(),
            base: Arc::new(AtomicU64::new(ms)),
        }
    }
    pub fn advance(&self, ms: u64) {
        self.base.fetch_add(ms, Ordering::Relaxed);
    }
}
impl Clock for Time {
    fn now_monotonic_ns(&self) -> MonotonicNs {
        MonotonicNs(self.now_unix_ns())
    }
    fn now_unix_ns(&self) -> u64 {
        self.base.load(Ordering::Relaxed) * 1_000_000 + self.origin.elapsed().as_nanos() as u64
    }
}

pub(super) struct Print {
    at: u64,
    src: u64,
    side: i8,
    px: Decimal,
    qty: Decimal,
}

pub(super) fn prints(text: &str) -> Result<Vec<Print>> {
    let mut last = 0;
    text.lines()
        .map(|line| {
            let fields: Vec<_> = line.split_whitespace().collect();
            ensure!(fields.len() == 5, "invalid print row");
            let q = Print {
                at: fields[0].parse()?,
                src: fields[1].parse()?,
                side: fields[2].parse()?,
                px: fields[3].parse()?,
                qty: fields[4].parse()?,
            };
            ensure!(
                q.at >= last
                    && ((q.src == 0
                        && q.side == 0
                        && (q.px == Decimal::ZERO || q.px == Decimal::ONE))
                        || (q.src > 0
                            && matches!(q.side, -1 | 1)
                            && q.px > Decimal::ZERO
                            && q.qty > Decimal::ZERO)),
                "invalid print timestamp or status"
            );
            last = q.at;
            Ok(q)
        })
        .collect()
}

#[derive(Serialize)]
pub(super) struct Order {
    pub leg: &'static str,
    pub tif: OrderTimeInForce,
    pub buy: bool,
    pub reduce_only: bool,
    pub qty: Decimal,
    pub limit: Decimal,
    pub sent_ms: u64,
    pub arrival_ms: u64,
    pub terminal_ms: u64,
    pub filled: Decimal,
    pub avg_px: Option<Decimal>,
    pub fills: Vec<(u64, Decimal, Decimal)>,
    pub status: &'static str,
}
impl Order {
    fn new(leg: &'static str, r: &VenueOrderReq, at: u64) -> Self {
        Self {
            leg,
            tif: r.tif,
            buy: r.is_buy,
            reduce_only: r.reduce_only,
            qty: r.qty,
            limit: r.limit_price,
            sent_ms: at - DELAY,
            arrival_ms: at,
            terminal_ms: at,
            filled: Decimal::ZERO,
            avg_px: None,
            fills: vec![],
            status: "unfilled",
        }
    }
    fn result(&self, id: &str, status: VenueOrderStatus) -> VenueOrderResult {
        VenueOrderResult {
            client_order_id: id.to_owned(),
            exchange_order_id: Some("synthetic".to_owned()),
            status,
            filled_qty: self.filled,
            avg_fill_price: self.avg_px,
            reason: None,
        }
    }
}

struct Rest {
    order: Order,
    next: usize,
    ahead: Decimal,
    candidate: Decimal,
    cancel_at: Option<u64>,
}

pub(super) struct Port {
    pub spec: VenueMarketSpec,
    pub primary: bool,
    snapshot: bool,
    pub book: Mutex<v3::Cursor>,
    pub time: Time,
    pub end: u64,
    pub logs: Arc<Mutex<Vec<Order>>>,
    pub pos: Mutex<Decimal>,
    pub prints: Arc<Vec<Print>>,
    pub visible: bool,
    pub wait: u64,
    rest: Mutex<Option<Rest>>,
    pub malformed: Arc<Mutex<bool>>,
}

impl Port {
    pub fn new(
        cfg: &PairBasisConfig,
        primary: bool,
        input: &Input,
        time: Time,
        logs: Arc<Mutex<Vec<Order>>>,
        visible: bool,
    ) -> Self {
        let spec = if primary {
            cfg.primary.clone()
        } else {
            cfg.hedge.clone()
        };
        Self {
            spec,
            primary,
            snapshot: cfg.primary.step_size == Decimal::new(1, 7),
            book: Mutex::new(input.tapes[usize::from(!primary)].cursor(primary)),
            time,
            end: input.window.end_ms,
            logs,
            pos: Mutex::new(Decimal::ZERO),
            prints: input.trades.clone(),
            visible,
            wait: cfg.passive_exit_wait_ms,
            rest: Mutex::new(None),
            malformed: Arc::new(Mutex::new(false)),
        }
    }
    fn read(&self, ms: u64) -> Option<NormalizedLegBook> {
        if ms > self.end {
            return None;
        }
        match self.book.lock().read(ms) {
            Ok(b) => b,
            Err(_) => {
                *self.malformed.lock() = true;
                None
            }
        }
    }
    fn finish(&self, mut order: Order, id: &str, status: &'static str) -> VenueOrderResult {
        order.terminal_ms = self.time.now_unix_ms();
        order.status = status;
        let code = if status == "unknown" {
            VenueOrderStatus::UncertainTimeout
        } else if order.filled == order.qty {
            VenueOrderStatus::Filled
        } else if order.filled > Decimal::ZERO {
            VenueOrderStatus::PartialFill
        } else {
            VenueOrderStatus::Rejected
        };
        *self.pos.lock() += if order.buy {
            order.filled
        } else {
            -order.filled
        };
        let res = order.result(id, code);
        self.logs.lock().push(order);
        res
    }
    fn post(&self, order: Order, id: &str, b: &NormalizedLegBook) -> VenueOrderResult {
        if (order.buy && order.limit >= b.ask_px) || (!order.buy && order.limit <= b.bid_px) {
            return self.finish(order, id, "post_cross");
        }
        let next = self.prints.partition_point(|x| x.at < order.arrival_ms);
        let active = self.prints[..next]
            .iter()
            .rev()
            .find(|p| p.side == 0)
            .is_some_and(|p| p.px == Decimal::ONE);
        if !active {
            return self.finish(order, id, "unknown");
        }
        let levels = if order.buy { &b.bids } else { &b.asks };
        let mut ahead = Decimal::ZERO;
        if self.visible {
            if levels.last().is_none_or(|&(p, _)| {
                if order.buy {
                    order.limit < p
                } else {
                    order.limit > p
                }
            }) {
                return self.finish(order, id, "unknown");
            }
            ahead = levels
                .iter()
                .find(|&&(p, _)| p == order.limit)
                .map_or(Decimal::ZERO, |&(_, q)| q);
        }
        let initial = order.result(id, VenueOrderStatus::Resting);
        *self.rest.lock() = Some(Rest {
            order,
            next,
            ahead,
            candidate: Decimal::ZERO,
            cancel_at: None,
        });
        initial
    }
    fn poll(&self, id: &str) -> Option<VenueOrderResult> {
        let mut slot = self.rest.lock();
        let r = slot.as_mut()?;
        let now = self.time.now_unix_ms();
        let o = &mut r.order;
        let deadline = r
            .cancel_at
            .unwrap_or(o.arrival_ms + self.wait)
            .min(o.arrival_ms + self.wait);
        let mut gap = now > self.end;
        while let Some(p) = self
            .prints
            .get(r.next)
            .filter(|p| p.at <= now.min(self.end))
        {
            r.next += 1;
            if p.side == 0 {
                if p.px.is_zero() {
                    gap = true;
                    break;
                }
                continue;
            }
            if p.src < o.arrival_ms
                || p.src > deadline
                || p.src > now
                || (o.buy && (p.side != -1 || p.px > o.limit))
                || (!o.buy && (p.side != 1 || p.px < o.limit))
            {
                continue;
            }
            let debit = if p.px == o.limit {
                p.qty.min(r.ahead)
            } else {
                Decimal::ZERO
            };
            r.ahead -= debit;
            r.candidate += p.qty - debit;
            let qty = (r.candidate / self.spec.step_size).floor() * self.spec.step_size;
            let delta = qty.min(o.qty) - o.filled;
            if delta > Decimal::ZERO {
                o.filled += delta;
                o.avg_px = Some(o.limit);
                o.fills.push((p.at, delta, o.limit));
            }
            if o.filled == o.qty {
                break;
            }
        }
        let status = if gap {
            "unknown"
        } else if o.filled == o.qty {
            "filled"
        } else if r.cancel_at.is_some() {
            "cancelled"
        } else {
            return None;
        };
        Some(self.finish(slot.take()?.order, id, status))
    }
}

#[async_trait]
impl VenuePort for Port {
    fn spec(&self) -> &VenueMarketSpec {
        &self.spec
    }
    async fn fetch_book(&self, ms: u64) -> Result<NormalizedLegBook> {
        self.read(ms).context("no_asof_quote")
    }
    fn has_fast_book_feed(&self) -> bool {
        true
    }
    fn try_read_fast_book(&self, ms: u64) -> Option<NormalizedLegBook> {
        self.read(ms)
    }
    fn has_fast_terminal_feed(&self) -> bool {
        true
    }
    fn try_poll_order_terminal_fast(&self, id: &str, _: Option<&str>) -> Option<VenueOrderResult> {
        self.poll(id)
    }
    async fn query_order_terminal(
        &self,
        id: &str,
        _: Option<&str>,
    ) -> Result<Option<VenueOrderResult>> {
        Ok(self.poll(id))
    }
    async fn cancel_all(&self) -> Result<usize> {
        if let Some(rest) = self.rest.lock().as_mut() {
            rest.cancel_at = Some(self.time.now_unix_ms());
            self.time.advance(DELAY);
            return Ok(1);
        }
        Ok(0)
    }
    async fn fetch_account(&self, ms: u64) -> Result<VenueAccountState> {
        Ok(VenueAccountState {
            position_qty: *self.pos.lock(),
            equity_usd: 500.,
            available_margin_usd: 500.,
            open_orders_count: usize::from(self.rest.lock().is_some()),
            observed_at_ms: ms,
            is_authoritative: true,
        })
    }
    fn price_tick_at(&self, px: Decimal) -> Option<Decimal> {
        let digits = px
            .trunc()
            .normalize()
            .mantissa()
            .unsigned_abs()
            .to_string()
            .len() as u32;
        Some(if self.primary {
            let tier = if self.spec.market == "MSTR-USD" {
                500
            } else {
                5000
            };
            Decimal::new(
                if self.snapshot && px >= Decimal::from(tier) {
                    2
                } else {
                    1
                },
                2,
            )
        } else {
            Decimal::new(
                1,
                5u32.saturating_sub(digits)
                    .min(if self.snapshot { 3 } else { 4 }),
            )
        })
    }
    fn has_price_quantizer(&self) -> bool {
        true
    }
    async fn submit_order(&self, r: &VenueOrderReq) -> Result<VenueOrderResult> {
        let id = &r.client_order_id;
        if r.reduce_only {
            let pos = *self.pos.lock();
            ensure!(
                pos.abs() >= r.qty && pos.is_sign_negative() == r.is_buy,
                "order increases exposure"
            );
        }
        self.time.advance(DELAY);
        let at = self.time.now_unix_ms();
        let mut o = Order::new(if self.primary { "primary" } else { "hedge" }, r, at);
        let Some(b) = self.read(at).filter(|b| {
            at.saturating_sub(b.receipt_ms) <= 5000 && at.saturating_sub(b.source_ms) <= 10000
        }) else {
            return Ok(self.finish(o, id, "unknown"));
        };
        if r.tif == OrderTimeInForce::PostOnly {
            return Ok(self.post(o, id, &b));
        }
        ensure!(r.tif == OrderTimeInForce::Ioc, "unexpected order type");
        let visible = b
            .visible_size_within_limit(r.is_buy, r.limit_price)
            .min(r.qty);
        if visible > Decimal::ZERO {
            let qty = (visible / self.spec.step_size).floor() * self.spec.step_size;
            if qty > Decimal::ZERO {
                let px = b
                    .vwap_within_limit(r.is_buy, r.limit_price, qty)
                    .context("IOC VWAP missing")?;
                o.filled = qty;
                o.avg_px = Some(px);
                o.fills.push((at, qty, px));
            }
        }
        let status = if o.filled == r.qty {
            "filled"
        } else if o.filled.is_zero() {
            "miss"
        } else {
            "partial"
        };
        Ok(self.finish(o, id, status))
    }
}
