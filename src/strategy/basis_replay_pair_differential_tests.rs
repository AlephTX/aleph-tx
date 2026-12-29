//! Synthetic, event-time comparison of two distinct execution policies on the same books.
//! Never replace an order in either engine with the other engine's order.
use super::*;
use crate::runtime::{
    pair_basis_portfolio::PairPortfolioConfig,
    venue_port::{
        LegRole, OrderTimeInForce, VenueAccountState, VenueMarketSpec, VenueOrderReq,
        VenueOrderResult, VenuePort,
        adapters::{SimOrderOutcome, SimVenuePort},
    },
};
use crate::strategy::{
    pair_basis::{
        FxQuote, PairBasisConfig, PairBasisCoordinator, PairStepOutcome, scale_book_prices,
    },
    sequential_basis::SequentialLeg,
};
use async_trait::async_trait;
use parking_lot::Mutex;
use std::{num::NonZeroU64, sync::Arc};

const T: u64 = 1_797_609_600_000;
const DECISION: u64 = T + 300;
const DELAY: u64 = 10;
const FIRST: u64 = DECISION + DELAY;
const SECOND: u64 = FIRST + DELAY;
const RECOVERY: u64 = SECOND + DELAY;

fn example() -> PairBasisConfig {
    let cfg: PairPortfolioConfig = toml::from_str(include_str!(
        "../../config.pair_basis.multivenue_portfolio.example.toml"
    ))
    .expect("parse multivenue example");
    let (mut c, _) = cfg
        .expand_and_validate()
        .expect("validate fixture pairs")
        .into_iter()
        .find(|(c, _)| c.pair_id == "arcus_xyz_coin")
        .expect("Arcus/TradeXYZ fixture");
    assert!(c.dry_run);
    assert_eq!(c.first_leg_override, Some(LegRole::Hedge));
    assert_eq!(c.leg1_edge_bounded_min_net_bps, Some(1.0));
    assert_eq!(
        (c.primary.taker_fee_bps, c.hedge.taker_fee_bps),
        (2.25, 0.90)
    );
    // Only the in-memory venues below receive orders.
    c.dry_run = false;
    c
}

fn tape(primary_buy: bool) -> Vec<BasisReplayFrame> {
    [T, DECISION, FIRST, SECOND, RECOVERY]
        .into_iter()
        .map(|ms| {
            let mut f = mk_frame(ms, "99.99", "100", "100.20", "100.21");
            if !primary_buy {
                std::mem::swap(&mut f.primary, &mut f.hedge);
            }
            f.regime = session_regime_at(ms);
            f
        })
        .collect()
}

#[derive(Debug)]
struct Match {
    at: u64,
    leg: LegRole,
    req: VenueOrderReq,
    qty: Decimal,
    px: Option<Decimal>,
}

/// The generic fault-injection simulator defaults to unconditional fills. Restrict it here
/// to the executable quantity at arrival, after the journal callback and the wire delay.
#[derive(Clone)]
struct IocPort {
    inner: SimVenuePort,
    leg: LegRole,
    clock: VirtualClock,
    frames: Arc<[BasisReplayFrame]>,
    matched: Arc<Mutex<Vec<Match>>>,
}

impl IocPort {
    fn book(&self, ms: u64) -> NormalizedLegBook {
        let frame = self
            .frames
            .iter()
            .find(|f| f.now_ms == ms)
            .unwrap_or_else(|| panic!("missing synthetic arrival at {ms}"));
        match self.leg {
            LegRole::Primary => frame.primary.clone(),
            LegRole::Hedge => frame.hedge.clone(),
        }
    }
}

#[async_trait]
impl VenuePort for IocPort {
    fn spec(&self) -> &VenueMarketSpec {
        self.inner.spec()
    }
    fn price_tick_at(&self, px: Decimal) -> Option<Decimal> {
        self.inner.price_tick_at(px)
    }
    fn has_price_quantizer(&self) -> bool {
        self.inner.has_price_quantizer()
    }
    async fn fetch_account(&self, ms: u64) -> Result<VenueAccountState> {
        self.inner.fetch_account(ms).await
    }
    async fn cancel_all(&self) -> Result<usize> {
        self.inner.cancel_all().await
    }
    async fn fetch_book(&self, ms: u64) -> Result<NormalizedLegBook> {
        assert_eq!(ms, self.clock.now_unix_ms());
        Ok(self.book(ms))
    }
    async fn submit_order(&self, req: &VenueOrderReq) -> Result<VenueOrderResult> {
        assert_eq!(req.tif, OrderTimeInForce::Ioc);
        assert_eq!(
            self.quantize_limit_price(req.limit_price, req.is_buy),
            Some(req.limit_price)
        );
        self.clock.advance_ms(DELAY);
        let at = self.clock.now_unix_ms();
        let book = self.book(at);
        let available = book.visible_size_within_limit(req.is_buy, req.limit_price);
        if req.reduce_only {
            let pos = self.inner.position();
            assert!(req.qty <= pos.abs() && req.is_buy == pos.is_sign_negative());
        }
        let qty = if available.is_zero() {
            Decimal::ZERO
        } else {
            quantize_step_qty(available.min(req.qty), self.spec().step_size)?
        };
        let px = book.vwap_within_limit(req.is_buy, req.limit_price, qty);
        assert_eq!(px.is_some(), qty > Decimal::ZERO);
        self.inner.set_book(book);
        self.inner
            .push_outcome(SimOrderOutcome::FillRatio(qty / req.qty));
        let mut result = self.inner.submit_order(req).await?;
        assert_eq!(result.filled_qty, qty);
        // SimVenuePort accounts for quantity at touch. Return actual depth-weighted evidence.
        result.avg_fill_price = px;
        self.matched.lock().push(Match {
            at,
            leg: self.leg,
            req: req.clone(),
            qty,
            px,
        });
        Ok(result)
    }
}

#[derive(Debug)]
struct Trace {
    inv: [Decimal; 2],
    trade_cash: f64, // buys/sells minus actual taker fees; open inventory is not PnL
    fees: f64,
    funding: Option<f64>,
    first_limit: Option<Decimal>,
    second_limit: Option<Decimal>,
    orders: usize,
    pending_at_end: usize,
}

fn check_close(a: f64, b: f64) {
    assert!((a - b).abs() < 1e-9, "{a} vs {b}");
}

async fn run_pair(
    cfg: &PairBasisConfig,
    tape: &[BasisReplayFrame],
    fx: f64,
) -> Result<(Trace, Vec<Match>, PairStepOutcome)> {
    let clock = VirtualClock::new(T);
    let frames: Arc<[BasisReplayFrame]> = tape.to_vec().into();
    let matched = Arc::new(Mutex::new(Vec::new()));
    let make = |leg, spec| -> Result<IocPort> {
        let inner = SimVenuePort::new(spec, 500.)?;
        inner.set_tick_size(dec("0.01"));
        Ok(IocPort {
            inner,
            leg,
            clock: clock.clone(),
            frames: frames.clone(),
            matched: matched.clone(),
        })
    };
    let p = make(LegRole::Primary, cfg.primary.clone())?;
    let h = make(LegRole::Hedge, cfg.hedge.clone())?;
    let mut c = PairBasisCoordinator::new(
        cfg.clone(),
        p.clone(),
        h.clone(),
        1000.,
        utc_day_from_ms(T),
        None,
    )?;
    let quote = |_: &str, _: &str, ts| Some(FxQuote::new(fx, 1., ts));
    c.step_live(&clock, quote, |_| None).await?;
    assert!(
        matched.lock().is_empty(),
        "persistence must precede dispatch"
    );
    clock.set_ms(DECISION);
    let out = c.step_live(&clock, quote, |_| None).await?;
    let fills = std::mem::take(&mut *matched.lock());
    let mut inv = [Decimal::ZERO; 2];
    let mut cash = 0.;
    let mut fees = 0.;
    let mut funding = Some(0.);
    let mut due = None;
    for f in tape {
        // Settlement is on inventory *before* any same-timestamp fill.
        for (i, leg) in f.leg_settlements.iter().enumerate() {
            if !inv[i].is_zero()
                && due.is_none_or(|ms| ms < f.now_ms || (ms == f.now_ms && leg.is_empty()))
            {
                funding = None;
            }
            for s in leg {
                assert_eq!(s.at_ms, f.now_ms);
                let amount = (inv[i] * s.rate * s.oracle_price)
                    .to_f64()
                    .context("fixture amount overflow")?;
                funding = funding.map(|v| v - amount);
            }
        }
        due = f.funding_clock.map(|clock| clock.next_settlement_ms);
        for m in fills.iter().filter(|m| m.at == f.now_ms) {
            let (i, scale, fee) = if m.leg == LegRole::Primary {
                (0, fx, cfg.primary.taker_fee_bps)
            } else {
                (1, 1., cfg.hedge.taker_fee_bps)
            };
            let notional = (m.qty * m.px.unwrap_or_default())
                .to_f64()
                .context("fixture amount overflow")?
                * scale;
            fees += notional * fee / 10_000.;
            cash += if m.req.is_buy { -notional } else { notional };
            inv[i] += if m.req.is_buy { m.qty } else { -m.qty };
        }
    }
    assert_eq!(inv, [p.inner.position(), h.inner.position()]);
    match &out {
        PairStepOutcome::PairedExecuted {
            cash: evidence,
            residual,
            ..
        } => {
            assert_eq!(evidence.fx_basis, "decision_quote");
            assert_eq!(evidence.unwind_avg_px, fills.get(2).and_then(|m| m.px));
            assert_eq!(*residual, (inv[0] + inv[1]).abs());
            check_close(
                evidence
                    .trade_cash_usd
                    .context("missing trade cash")?
                    .to_f64()
                    .context("fixture amount overflow")?,
                cash,
            );
            check_close(
                evidence
                    .est_fee_usd
                    .context("missing fee")?
                    .to_f64()
                    .context("fixture amount overflow")?,
                fees,
            );
            check_close(
                evidence
                    .est_net_cash_usd
                    .context("missing net cash")?
                    .to_f64()
                    .context("fixture amount overflow")?,
                cash - fees,
            );
        }
        PairStepOutcome::Hold { .. } => assert!(fills.iter().all(|m| m.qty.is_zero())),
        _ => panic!("unexpected execution outcome {out:?}"),
    }
    let trace = Trace {
        inv,
        trade_cash: cash - fees,
        fees,
        funding,
        first_limit: fills.first().map(|m| m.req.limit_price),
        second_limit: fills.get(1).map(|m| m.req.limit_price),
        orders: fills.len(),
        pending_at_end: 0, // the coordinator awaited the terminal result of each IOC
    };
    Ok((trace, fills, out))
}

fn run_sequential(cfg: &PairBasisConfig, tape: &[BasisReplayFrame], fx: f64) -> Result<Trace> {
    let mut replay = base_same_kernel_cfg(T, T + 2000);
    replay.core = cfg.to_basis_core_config();
    replay.constraints = cfg.to_leg_constraints()?;
    replay.primary_taker_fee_bps = cfg.primary.taker_fee_bps;
    replay.hedge_taker_fee_bps = cfg.hedge.taker_fee_bps;
    let primary_first = cfg.first_leg_override == Some(LegRole::Primary);
    let latency = &mut replay.execution_latency;
    latency.sequential_first_leg = if primary_first {
        PairedLeg::Primary
    } else {
        PairedLeg::Hedge
    };
    latency.hedge_order_delay_ms = DELAY;
    latency.primary_order_delay_ms = DELAY;
    latency.decision_interval_ms = NonZeroU64::new(DECISION - T);
    let mut s = same_kernel::SameKernelSession::new_with_budgets(&replay, None, 0)?;
    let mut limits = Vec::new();
    for f in tape {
        let mut normalized = f.clone();
        // SequentialBasisEngine accepts already normalized quotes. Preserve its own
        // sizing, tick rules, pending orders, recovery decisions and accounting.
        normalized.primary = scale_book_prices(
            &f.primary,
            Decimal::from_f64_retain(fx).context("invalid FX")?,
        )?;
        s.step_frame_with_gate(&normalized, None)?;
        assert!(s.pending_orders.len() <= 1);
        if let Some(order) = s.pending_orders.first() {
            let is_p = order.leg == SequentialLeg::Entropy;
            if limits.is_empty() {
                assert_eq!((is_p, order.exec_at_ms), (primary_first, FIRST));
            }
            assert_eq!(order.exec_at_ms, f.now_ms + DELAY);
            limits.push(order.limit_price);
        }
    }
    Ok(Trace {
        inv: [s.inv_primary, s.inv_hedge],
        trade_cash: s.ledger.cash_usd - replay.initial_capital_usd,
        fees: s.ledger.fees_usd,
        funding: s
            .funding_tracker
            .evidence_complete()
            .then(|| s.funding_tracker.realized_funding_net_usd()),
        first_limit: limits.first().copied(),
        second_limit: limits.get(1).copied(),
        orders: limits.len(),
        pending_at_end: s.pending_orders.len(),
    })
}

fn compare(a: &Trace, b: &Trace) {
    assert_eq!((a.pending_at_end, b.pending_at_end), (0, 0));
    assert_eq!((a.inv, a.orders), (b.inv, b.orders), "{a:?} vs {b:?}");
    check_close(a.trade_cash, b.trade_cash);
    check_close(a.fees, b.fees);
    match (a.funding, b.funding) {
        (Some(x), Some(y)) => check_close(x, y),
        (None, None) => {}
        _ => panic!("funding coverage differs: {a:?} vs {b:?}"),
    }
}

#[tokio::test]
async fn static_books_both_roles_sides_and_fx() -> Result<()> {
    let mut cfg = example();
    for role in [LegRole::Primary, LegRole::Hedge] {
        cfg.first_leg_override = Some(role);
        for buy_p in [true, false] {
            let frames = tape(buy_p);
            for fx in [0.9997, 1., 1.0003] {
                for floor in [None, Some(1.)] {
                    cfg.leg1_edge_bounded_min_net_bps = floor;
                    let (pair, orders, outcome) = run_pair(&cfg, &frames, fx).await?;
                    let seq = run_sequential(&cfg, &frames, fx)?;
                    assert!(
                        matches!(
                            outcome,
                            PairStepOutcome::PairedExecuted { kind: "enter", .. }
                        ),
                        "{outcome:?}"
                    );
                    compare(&pair, &seq);
                    assert_eq!(orders.len(), 2);
                    assert_eq!(
                        (orders[0].leg, orders[0].at, orders[1].at),
                        (role, FIRST, SECOND)
                    );
                    let (p, h) = if role == LegRole::Primary {
                        (&orders[0], &orders[1])
                    } else {
                        (&orders[1], &orders[0])
                    };
                    assert_eq!((p.req.is_buy, h.req.is_buy), (buy_p, !buy_p));
                    let p_lim = p
                        .req
                        .limit_price
                        .to_f64()
                        .context("fixture amount overflow")?
                        * fx;
                    let h_lim = h
                        .req
                        .limit_price
                        .to_f64()
                        .context("fixture amount overflow")?;
                    let (buy, sell) = if buy_p {
                        (p_lim, h_lim)
                    } else {
                        (h_lim, p_lim)
                    };
                    let worst_cash = sell - buy - 2. * (p_lim * 2.25 + h_lim * 0.90) / 10_000.;
                    if let Some(minimum) = floor {
                        assert!(
                            worst_cash / buy * 10_000. >= minimum - 1e-9,
                            "{role:?} {buy_p} {fx} {orders:?}"
                        );
                    } else {
                        // The disabled route retains its static 8 bp native limits.
                        assert_eq!(
                            if buy_p {
                                (p.req.limit_price, h.req.limit_price)
                            } else {
                                (h.req.limit_price, p.req.limit_price)
                            },
                            (dec("100.08"), dec("100.12"))
                        );
                    }
                    assert!(
                        pair.funding.is_none(),
                        "missing funding cannot be credited as zero"
                    );
                }
            }
        }
    }
    Ok(())
}

#[tokio::test]
async fn visible_edge_does_not_imply_two_marketable_protected_limits() -> Result<()> {
    let mut cfg = example();
    let mut frames = tape(true);
    for f in &mut frames {
        f.hedge = mk_book(f.now_ms, "100.13", "100.14");
    }
    let (guarded, _, outcome) = run_pair(&cfg, &frames, 1.).await?;
    assert!(matches!(outcome, PairStepOutcome::Hold { .. }));
    assert_eq!(guarded.orders, 0);
    let seq = run_sequential(&cfg, &frames, 1.)?;
    assert!(seq.inv[0] > Decimal::ZERO && seq.inv[0] == -seq.inv[1]);
    cfg.leg1_edge_bounded_min_net_bps = None;
    let (off, _, _) = run_pair(&cfg, &frames, 1.).await?;
    compare(&off, &seq);
    Ok(())
}

#[tokio::test]
async fn delayed_first_arrival_distinguishes_wire_limits_and_fill_outcomes() -> Result<()> {
    let mut cfg = example();
    for (bid, ask) in [
        ("100.08", "100.09"),
        ("100.14", "100.15"),
        ("100.16", "100.17"),
    ] {
        let mut frames = tape(true);
        for f in &mut frames[2..] {
            f.hedge = mk_book(f.now_ms, bid, ask);
            f.primary = mk_book(f.now_ms, "100.07", "100.08");
        }
        cfg.leg1_edge_bounded_min_net_bps = Some(1.);
        let (pair, fills, _) = run_pair(&cfg, &frames, 1.).await?;
        let seq = run_sequential(&cfg, &frames, 1.)?;
        assert_eq!(pair.first_limit, Some(dec("100.16")));
        assert!(
            seq.first_limit
                .is_some_and(|p| p > dec("100.08") && p <= dec("100.14"))
        );
        assert_eq!(pair.orders, if bid == "100.16" { 2 } else { 1 });
        assert_eq!(seq.orders, if bid == "100.08" { 1 } else { 2 });
        if pair.orders == 2 {
            assert_eq!(pair.second_limit, Some(dec("100.08")));
            assert!(fills.iter().all(|m| m.px == Some(m.req.limit_price)));
        } else {
            assert_eq!(pair.inv, [Decimal::ZERO; 2]);
            assert_eq!(pair.fees, 0.);
        }
        if bid == "100.14" {
            assert!(seq.inv[0] > Decimal::ZERO);
        } else {
            compare(&pair, &seq);
        }
        cfg.leg1_edge_bounded_min_net_bps = None;
        let (off, _, _) = run_pair(&cfg, &frames, 1.).await?;
        assert_eq!(off.first_limit, Some(dec("100.12")));
        compare(&off, &seq);
    }
    Ok(())
}

// Authoritative synthetic cash on the pre-fill position. A forecast alone does not settle it.
fn add_funding(tape: &mut [BasisReplayFrame]) {
    for f in tape {
        f.funding_clock = Some(FundingClockSample {
            next_settlement_ms: if f.now_ms < SECOND {
                SECOND
            } else if f.now_ms < RECOVERY {
                RECOVERY
            } else {
                RECOVERY + 3600000
            },
            primary_funding_bps_per_period: 7.,
            hedge_funding_bps_per_period: 9.,
            primary_daily_carry_bps: None,
            hedge_daily_carry_bps: None,
            carry_rates_synchronous: true,
        });
        if f.now_ms >= SECOND {
            for (i, rate) in ["0.0001", "0.0003"].into_iter().enumerate() {
                f.leg_settlements[i].push(LegSettledFunding {
                    at_ms: f.now_ms,
                    rate: dec(rate),
                    oracle_price: dec("100"),
                    settlement_currency: "USD".into(),
                    pricing_basis: "settled_oracle".into(),
                    witness: None,
                });
            }
        }
    }
}

fn depth_case() -> (PairBasisConfig, Vec<BasisReplayFrame>) {
    let mut cfg = example();
    cfg.first_leg_override = Some(LegRole::Primary);
    cfg.clip_usd = 110.;
    cfg.max_order_usd = 200.;
    cfg.max_total_notional_usd = 200.;
    cfg.max_notional_usd = 200.;
    let mut frames = tape(true);
    for f in &mut frames[..2] {
        f.primary.ask_sz = Decimal::ONE;
        f.primary.asks = vec![(dec("100"), Decimal::ONE)];
    }
    let p = &mut frames[2].primary;
    p.ask_sz = dec("0.25");
    p.asks = vec![
        (dec("100"), dec("0.25")),
        (dec("100.01"), dec("0.25")),
        (dec("101"), dec("1")),
    ];
    for f in &mut frames[3..] {
        // Adverse repricing forces immediate risk reduction on an incompletely hedged buy.
        f.primary = mk_book(f.now_ms, "99", "99.01");
        f.hedge.bid_sz = dec("0.25");
        f.hedge.bids = vec![(dec("100.20"), dec("0.25")), (dec("99"), dec("1"))];
    }
    add_funding(&mut frames);
    (cfg, frames)
}

#[tokio::test]
async fn depth_loss_recovers_unpaired_quantity_and_settles_pre_action_inventory() -> Result<()> {
    let (cfg, frames) = depth_case();
    let (pair, fills, outcome) = run_pair(&cfg, &frames, 1.).await?;
    let seq = run_sequential(&cfg, &frames, 1.)?;
    assert_eq!(fills.len(), 3, "{fills:?} {outcome:?}");
    assert_eq!(
        (fills[0].req.qty, fills[0].qty, fills[0].px),
        (dec("1"), dec("0.5"), Some(dec("100.005")))
    );
    assert_eq!((fills[1].req.qty, fills[1].qty), (dec("0.5"), dec("0.25")));
    assert!(fills[2].req.reduce_only && !fills[2].req.is_buy);
    assert_eq!(
        (fills[2].leg, fills[2].qty, fills[2].px),
        (LegRole::Primary, dec("0.25"), Some(dec("99")))
    );
    assert_eq!(pair.inv, [dec("0.25"), dec("-0.25")]);
    // Both boundaries debit the long 0.5, only the second credits the short 0.25.
    check_close(
        pair.funding.context("missing synthetic settlement")?,
        -0.0025,
    );
    check_close(pair.fees, (50.0025 + 24.75) * 0.000225 + 25.05 * 0.00009);
    check_close(pair.trade_cash, 25.05 + 24.75 - 50.0025 - pair.fees);
    compare(&pair, &seq);
    Ok(())
}

#[tokio::test]
async fn missing_settlement_and_missed_unwind_remain_unresolved() -> Result<()> {
    let (cfg, mut frames) = depth_case();
    frames[4].leg_settlements[1].clear();
    frames[4].primary = mk_book(RECOVERY, "98", "98.01");
    let (pair, fills, _) = run_pair(&cfg, &frames, 1.).await?;
    let seq = run_sequential(&cfg, &frames, 1.)?;
    assert!(fills[2].req.reduce_only && fills[2].qty.is_zero());
    assert_eq!(pair.inv, [dec("0.5"), dec("-0.25")]);
    assert_eq!(pair.funding, None);
    // The observation window ends at the first missed recovery. SequentialBasisEngine
    // immediately submits another IOC for +340 ms; do not invent its terminal result.
    assert_eq!((pair.orders, pair.pending_at_end), (3, 0));
    assert_eq!((seq.orders, seq.pending_at_end), (4, 1));
    assert_eq!(seq.inv, pair.inv);
    assert_eq!(seq.funding, None);
    check_close(seq.trade_cash, pair.trade_cash);
    check_close(seq.fees, pair.fees);
    Ok(())
}

#[tokio::test]
async fn leg_two_repricing_differs_from_the_fixed_pair_limit() -> Result<()> {
    let (cfg, mut frames) = depth_case();
    frames[2].hedge = mk_book(FIRST, "100.13", "100.14");
    frames[3].hedge = mk_book(SECOND, "100.10", "100.11");
    let (pair, orders, _) = run_pair(&cfg, &frames, 1.).await?;
    let seq = run_sequential(&cfg, &frames, 1.)?;
    assert_eq!(pair.second_limit, Some(dec("100.12")));
    assert_eq!(orders[1].qty, Decimal::ZERO);
    assert!(orders[2].req.reduce_only && orders[2].qty == orders[0].qty);
    assert_eq!(pair.inv, [Decimal::ZERO; 2]);
    assert!(pair.trade_cash < -0.5);
    assert!(seq.second_limit.is_some_and(|v| v <= dec("100.10")));
    assert_eq!(seq.inv, [dec("0.5"), dec("-0.5")]);
    check_close(pair.funding.context("missing synthetic settlement")?, -0.01);
    check_close(seq.funding.context("missing synthetic settlement")?, 0.005);
    Ok(())
}
