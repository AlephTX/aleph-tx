//! Explicit offline WP2 entry point. No publication received after drain is a replay input.
use super::*;
use crate::strategy::relative_value::{MarketTerms, OracleMode};

const HOUR: u64 = 3_600_000;

#[derive(Serialize)]
pub struct Exposure {
    pub at_ms: u64,
    /// Quantities are already in base units after conversion. Never multiply a second time.
    pub signed_base: [String; 2],
}

#[derive(Serialize)]
pub struct Replay {
    pub eval_start_ms: u64,
    pub eval_end_ms: u64,
    pub drain_end_ms: u64,
    pub markets: [String; 2],
    pub settlement: [String; 2],
    pub decision_blocked: u64,
    pub held_without_funding_clock: bool,
    pub slots: Vec<Exposure>,
    pub report: BasisReplayReport,
}

fn eligible(now: u64, oracle: u64, observed: u64, payment: u64) -> bool {
    oracle > 0
        && observed > 0
        && now.checked_sub(oracle).is_some_and(|dt| dt <= 7000)
        && now.checked_sub(observed).is_some_and(|dt| dt <= 8000)
        && now.checked_add(HOUR - now % HOUR) == Some(payment)
}

#[derive(Clone, Copy)]
struct LegFreshness {
    oracle_mode: OracleMode,
    oracle_px: Decimal,
    oracle_ts_ms: u64,
    forecast: Option<(u64, Decimal, Decimal, u64)>,
}

#[derive(Clone, Copy)]
struct StrategyInputs {
    legs: [LegFreshness; 2],
    funding_clock: Option<FundingClockSample>,
    reference_oracle_px: Option<Decimal>,
}

fn capture_strategy_inputs(raw: &PerpFrame, frame: &BasisReplayFrame) -> StrategyInputs {
    StrategyInputs {
        legs: std::array::from_fn(|idx| {
            let leg = &raw.legs[idx];
            let forecast = leg.forecast.as_ref().and_then(|f| {
                let [pt] = f.payments.as_slice() else {
                    return None;
                };
                Some((f.observed_at_ms, pt.oracle_price, pt.rate, pt.at_ms))
            });
            LegFreshness {
                oracle_mode: leg.oracle.mode,
                oracle_px: leg.oracle.price,
                oracle_ts_ms: leg.oracle.timestamp_ms,
                forecast,
            }
        }),
        funding_clock: frame.funding_clock,
        reference_oracle_px: frame.reference_oracle_px,
    }
}

fn inputs_ready_at(now_ms: u64, inp: &StrategyInputs) -> bool {
    inp.funding_clock.is_some()
        && inp.legs.iter().all(|leg| {
            let Some((observed, pt_oracle_px, rate, payment_at)) = leg.forecast else {
                return false;
            };
            leg.oracle_mode == OracleMode::LiveExternal
                && leg.oracle_px > Decimal::ZERO
                && pt_oracle_px > Decimal::ZERO
                && rate.abs() <= Decimal::ONE
                && eligible(now_ms, leg.oracle_ts_ms, observed, payment_at)
        })
}

struct InputDelayBuffer {
    delay_ms: u64,
    queue: VecDeque<(u64, StrategyInputs)>,
    latest: Option<StrategyInputs>,
}

impl InputDelayBuffer {
    fn new(delay_ms: u64) -> Self {
        Self {
            delay_ms,
            queue: VecDeque::new(),
            latest: None,
        }
    }

    fn push_and_advance(&mut self, now_ms: u64, inputs: StrategyInputs) -> Option<StrategyInputs> {
        if self.delay_ms == 0 {
            self.latest = Some(inputs);
            return self.latest;
        }
        self.queue
            .push_back((now_ms.saturating_add(self.delay_ms), inputs));
        while let Some(&(avail_ms, _)) = self.queue.front() {
            if avail_ms <= now_ms {
                let (_, item) = self.queue.pop_front().expect("checked front");
                self.latest = Some(item);
            } else {
                break;
            }
        }
        self.latest
    }
}

fn check_terms(cfg: &BasisReplayConfig, legs: &[MarketTerms; 2]) -> Result<()> {
    let [p, h] = legs;
    ensure!(
        matches!(p.venue.as_str(), "trade_xyz" | "entropy")
            && h.venue == "lighter"
            && cfg.core.primary_venue_id == p.venue
            && cfg.core.hedge_venue_id == h.venue
            && !p.underlying_id.trim().is_empty()
            && p.underlying_id == h.underlying_id
            && p.payoff_id == h.payoff_id
            && !p.payoff_id.is_empty()
            && !p.payoff_id.to_uppercase().contains("ASSUMPTION")
            && !h.market.is_empty()
            && p.market
                .split_once(':')
                .is_some_and(|(dex, s)| s == h.market
                    && matches!(
                        (dex, p.venue.as_str()),
                        ("xyz", "trade_xyz") | ("io", "entropy")
                    )),
        "unbound WP2 contract"
    );
    let c = &cfg.constraints;
    for (leg, step, min, notional, fee) in [
        (
            p,
            c.primary_step_size,
            c.primary_min_order_size,
            c.primary_min_order_notional_usd,
            cfg.primary_taker_fee_bps,
        ),
        (
            h,
            c.hedge_step_size,
            c.hedge_min_order_size,
            c.hedge_min_order_notional_usd,
            cfg.hedge_taker_fee_bps,
        ),
    ] {
        ensure!(
            leg.settlement == "USDC"
                && leg.quote == "USDC"
                && leg.funding.interval_ms == HOUR
                && leg.funding.offset_ms == 0
                && leg.min_notional >= Decimal::ZERO
                && leg.min_notional.to_f64() == Some(notional)
                && leg.taker_fee_bps.to_f64() == Some(fee)
                && leg.tick > Decimal::ZERO
                && leg.lot > Decimal::ZERO
                && leg.min_contracts > Decimal::ZERO
                && leg.base_per_contract > Decimal::ZERO
                && leg.lot.checked_mul(leg.base_per_contract) == Some(step)
                && leg.min_contracts.checked_mul(leg.base_per_contract) == Some(min),
            "unverified WP2 terms"
        );
    }
    Ok(())
}

fn depth(book: &crate::strategy::relative_value::Book, leg: &MarketTerms, now: u64) -> bool {
    book.market == leg.market
        && book.tradable
        && book.timestamp_ms > 0
        && book
            .receipt_ms
            .is_some_and(|r| book.timestamp_ms <= r && r <= now)
        && [&book.bids, &book.asks].into_iter().all(|side| {
            side.len() >= 2
                && side.iter().all(|l| {
                    l.price > Decimal::ZERO
                        && l.contracts > Decimal::ZERO
                        && l.price.checked_rem(leg.tick) == Some(Decimal::ZERO)
                        && l.contracts.checked_rem(leg.lot) == Some(Decimal::ZERO)
                        && l.contracts
                            .checked_mul(leg.base_per_contract)
                            .is_some_and(|q| q > Decimal::ZERO)
                })
        })
        && book.bids.windows(2).all(|ab| ab[0].price > ab[1].price)
        && book.asks.windows(2).all(|ab| ab[0].price < ab[1].price)
        && book.bids[0].price < book.asks[0].price
}

fn exposure(tracker: &funding::FundingTimelineTracker, at_ms: u64) -> Exposure {
    let (p, h) = tracker.inv_at_settlement(at_ms, Decimal::ZERO, Decimal::ZERO);
    Exposure {
        at_ms,
        signed_base: [p.to_string(), h.to_string()],
    }
}

/// Feed only the pre-registered, identity-checked native stream, including warmup and drain.
/// A missing execution frame is an error. Do not fill books or invent a payment to bridge it.
pub fn replay(
    cfg: &BasisReplayConfig,
    legs: &[MarketTerms; 2],
    core_market_id: std::num::NonZeroU16,
    frames: impl IntoIterator<Item = Result<PerpFrame>>,
) -> Result<Replay> {
    cfg.validate()?;
    let w = &cfg.window;
    ensure!(
        w.eval_start_ms - w.warmup_start_ms == 60_000
            && w.eval_end_ms - w.eval_start_ms == FULL_10H_CONTINUOUS_MS
            && w.drain_end_ms - w.eval_end_ms == 60_000
            && cfg
                .execution_latency
                .decision_interval_ms
                .is_some_and(|x| x.get() == 250)
            && matches!(
                cfg.execution_latency.execution_mode,
                ReplayExecutionMode::SequentialBounded
            ),
        "invalid WP2 timing or mode"
    );
    check_terms(cfg, legs)?;
    let l = &cfg.execution_latency;
    ensure!(
        matches!(
            (
                l.primary_feed_delay_ms,
                l.hedge_feed_delay_ms,
                l.primary_order_delay_ms,
                l.hedge_order_delay_ms,
                l.cancel_delay_ms
            ),
            (0, 0, 10, 330, 100) | (250, 250, 310, 330, 330)
        ),
        "unregistered WP2 clock profile"
    );
    let conv = PerpFrameConvertCfg {
        primary_leg: 0,
        primary_base_per_contract: legs[0].base_per_contract,
        hedge_base_per_contract: legs[1].base_per_contract,
        default_regime: cfg.tape_session_regime,
        use_dynamic_session_regime: cfg.use_dynamic_session_regime,
    };
    let mut cursor = PerpFrameCursor::new(w.warmup_start_ms, w.drain_end_ms);
    let mut delayed_inputs = InputDelayBuffer::new(l.primary_feed_delay_ms);
    let mut s = same_kernel::SameKernelSession::new_with_budgets(cfg, None, 0)?;
    let mut decision_blocked = 0;
    let mut last = None;
    for (i, raw) in frames.into_iter().enumerate() {
        let raw = raw?;
        let t = raw.now_ms;
        ensure!(
            t <= w.drain_end_ms && t.checked_sub(w.warmup_start_ms) == Some(i as u64 * 10),
            "WP2 incomplete grid"
        );
        for (leg, terms) in raw.legs.iter().zip(legs) {
            ensure!(
                depth(&leg.book, terms, t),
                "invalid WP2 depth or market at {t}"
            );
            ensure!(
                leg.settled.is_empty()
                    && leg
                        .witnessed_settlements
                        .iter()
                        .all(|z| z.at_ms <= z.exchange_time_ms
                            && z.available_at_ms
                                .is_some_and(|a| z.exchange_time_ms <= a && a <= t)),
                "unwitnessed or premature payment"
            );
        }
        let frame = perp_frame_to_basis_frame(&raw, i, &mut cursor, conv, ["USDC"; 2], None)?
            .context("WP2 paired book unavailable")?;
        let visible = delayed_inputs.push_and_advance(t, capture_strategy_inputs(&raw, &frame));
        s.entry_inputs_fresh = visible.is_some_and(|inp| inputs_ready_at(t, &inp));
        s.decision_feed_override = Some(visible.map_or((None, None), |inp| {
            (inp.reference_oracle_px, inp.funding_clock)
        }));
        if (w.eval_start_ms..=w.eval_end_ms).contains(&t)
            && (t - w.eval_start_ms).is_multiple_of(250)
            && !s.entry_inputs_fresh
        {
            decision_blocked += 1;
        }
        s.step_frame_with_gate(&frame, None)?;
        last = Some(t);
    }
    ensure!(last == Some(w.drain_end_ms), "WP2 truncated drain");
    cursor.require_delivered()?;
    let first = w.eval_start_ms + (HOUR - w.eval_start_ms % HOUR);
    let slots = (first..=w.drain_end_ms)
        .step_by(HOUR as usize)
        .map(|t| exposure(&s.funding_tracker, t))
        .collect();
    let held_without_funding_clock = s.funding_tracker.has_clock_gap();
    let (report, _) = s.finalize_with_portfolio_stats()?;
    ensure!(
        report.terminal_drain_verified == Some(true),
        "unverified terminal drain"
    );
    Ok(Replay {
        eval_start_ms: w.eval_start_ms,
        eval_end_ms: w.eval_end_ms,
        drain_end_ms: w.drain_end_ms,
        markets: [legs[0].market.clone(), core_market_id.to_string()],
        settlement: legs.each_ref().map(|leg| leg.settlement.clone()),
        decision_blocked,
        held_without_funding_clock,
        slots,
        report,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn strict_entry_boundaries() {
        assert!(eligible(10_000, 3_000, 2_000, HOUR));
        for (oracle, observed, next) in [
            (2999, 2000, HOUR),
            (3000, 1999, HOUR),
            (10001, 3000, HOUR),
            (3000, 10001, HOUR),
            (3000, 3000, 10000),
            (3000, 3000, HOUR * 2),
        ] {
            assert!(!eligible(10000, oracle, observed, next));
        }
    }
    #[test]
    fn same_frame_close_retains_cash_obligation() {
        let mut t = funding::FundingTimelineTracker::new(None);
        t.on_frame_post_action(HOUR - 10, Decimal::ONE, -Decimal::ONE);
        t.on_frame_post_action(HOUR, Decimal::ZERO, Decimal::ZERO);
        assert_eq!(exposure(&t, HOUR).signed_base, ["1", "-1"]);
        assert_eq!(exposure(&t, HOUR * 2).signed_base, ["0", "0"]);
    }

    #[test]
    fn passive_hidden_fill_clock_gap_is_reported_by_has_clock_gap() {
        let ext = Some(Track02ExtensionsConfig {
            leg1_passive_wait_ms: 500,
            ..Default::default()
        });
        let clock = |next_settlement_ms: u64| FundingClockSample {
            next_settlement_ms,
            primary_funding_bps_per_period: 1.0,
            hedge_funding_bps_per_period: 1.0,
            ..Default::default()
        };
        for (next_clock_seen, expect_gap) in [(HOUR, false), (HOUR + 10, true)] {
            let mut trk = funding::FundingTimelineTracker::new(ext);
            trk.on_frame_pre_action(
                HOUR - 100,
                Some(clock(HOUR)),
                &Default::default(),
                Decimal::ZERO,
                Decimal::ZERO,
                100.0,
                100.0,
            );
            trk.on_frame_pre_action(
                HOUR,
                (next_clock_seen == HOUR).then(|| clock(HOUR * 2)),
                &Default::default(),
                Decimal::ZERO,
                Decimal::ZERO,
                100.0,
                100.0,
            );
            if next_clock_seen > HOUR {
                trk.on_frame_pre_action(
                    next_clock_seen,
                    Some(clock(HOUR * 2)),
                    &Default::default(),
                    Decimal::ZERO,
                    Decimal::ZERO,
                    100.0,
                    100.0,
                );
            }
            trk.observe_passive_fill(HOUR - 10, HOUR + 100, Decimal::ONE);
            trk.on_frame_post_action(HOUR + 100, Decimal::ONE, Decimal::ZERO);
            assert_eq!(trk.has_clock_gap(), expect_gap);
        }
    }

    #[test]
    fn stress_delay_buffer_blocks_future_freshness_recovery_until_delay_elapses() {
        let mk_inputs = |oracle_ts_ms: u64, obs_ms: u64, oracle_px: i64, has_clock: bool| {
            let leg = LegFreshness {
                oracle_mode: OracleMode::LiveExternal,
                oracle_px: Decimal::from(oracle_px),
                oracle_ts_ms,
                forecast: Some((obs_ms, Decimal::from(oracle_px), Decimal::new(1, 4), HOUR)),
            };
            StrategyInputs {
                legs: [leg, leg],
                funding_clock: has_clock.then_some(FundingClockSample {
                    next_settlement_ms: HOUR,
                    primary_funding_bps_per_period: 1.0,
                    hedge_funding_bps_per_period: 2.0,
                    ..Default::default()
                }),
                reference_oracle_px: Some(Decimal::from(oracle_px)),
            }
        };
        let mut buf_a = InputDelayBuffer::new(250);
        let mut buf_b = InputDelayBuffer::new(250);
        // At t=10_000, inputs are stale (age > 7_000 at t=10_250) and missing clock.
        assert!(
            buf_a
                .push_and_advance(10_000, mk_inputs(3_000, 2_000, 100, false))
                .is_none()
        );
        assert!(
            buf_b
                .push_and_advance(10_000, mk_inputs(3_000, 2_000, 100, false))
                .is_none()
        );
        // At t=10_240, stream A recovers while stream B remains stale; at t=10_250 neither may peek.
        let _ = buf_a.push_and_advance(10_240, mk_inputs(10_240, 10_240, 105, true));
        let _ = buf_b.push_and_advance(10_240, mk_inputs(3_000, 2_000, 100, false));
        let vis_a = buf_a
            .push_and_advance(10_250, mk_inputs(10_250, 10_250, 110, true))
            .unwrap();
        let vis_b = buf_b
            .push_and_advance(10_250, mk_inputs(3_000, 2_000, 100, false))
            .unwrap();
        assert!(!inputs_ready_at(10_250, &vis_a));
        assert!(!inputs_ready_at(10_250, &vis_b));
        assert_eq!(vis_a.reference_oracle_px, Some(Decimal::from(100)));
        assert_eq!(vis_a.reference_oracle_px, vis_b.reference_oracle_px);
        assert_eq!(vis_a.funding_clock, None);
        // Only once the 250ms feed delay elapses (10_240 + 250 = 10_490) does recovery unblock entry.
        let vis_at_480 = buf_a
            .push_and_advance(10_480, mk_inputs(10_480, 10_480, 110, true))
            .unwrap();
        assert!(!inputs_ready_at(10_480, &vis_at_480));
        let vis_at_490 = buf_a
            .push_and_advance(10_490, mk_inputs(10_490, 10_490, 110, true))
            .unwrap();
        assert!(inputs_ready_at(10_490, &vis_at_490));
        assert_eq!(vis_at_490.reference_oracle_px, Some(Decimal::from(105)));
        assert!(vis_at_490.funding_clock.is_some());
    }

    #[test]
    fn same_kernel_decision_feed_override_delays_oracle_without_delaying_funding_truth() {
        let mut cfg = super::super::causality_tests::base_same_kernel_cfg(1_000, 2_000);
        cfg.core.require_reference_oracle_for_entry = true;
        cfg.core.max_oracle_divergence_bps = 10.0;
        let mut s = same_kernel::SameKernelSession::new_with_budgets(&cfg, None, 0).unwrap();
        let mut frame =
            super::super::causality_tests::mk_frame(1_000, "99.99", "100.00", "100.20", "100.21");
        frame.reference_oracle_px = Some(Decimal::from(100));
        frame.funding_clock = Some(FundingClockSample {
            next_settlement_ms: HOUR,
            primary_funding_bps_per_period: 1.0,
            hedge_funding_bps_per_period: 2.0,
            ..Default::default()
        });
        // Delayed decision view still sees a divergent oracle (120) and no funding clock,
        // while the exchange frame carries a fresh oracle (100) and live funding schedule.
        s.decision_feed_override = Some((Some(Decimal::from(120)), None));
        s.step_frame_with_gate(&frame, None).unwrap();
        assert_eq!(s.st.oracle_blocked_ticks, 1);
        assert_eq!(s.st.entries_filled, 0);
        assert!(!s.funding_tracker.has_clock_gap());
        // Once the delayed view catches up to oracle=100, entry proceeds normally.
        let mut frame2 =
            super::super::causality_tests::mk_frame(1_100, "99.99", "100.00", "100.20", "100.21");
        frame2.reference_oracle_px = Some(Decimal::from(100));
        frame2.funding_clock = frame.funding_clock;
        s.decision_feed_override = Some((frame2.reference_oracle_px, frame2.funding_clock));
        s.step_frame_with_gate(&frame2, None).unwrap();
        assert_eq!(s.st.entries_filled, 1);
        assert!(!s.funding_tracker.has_clock_gap());
    }
}
