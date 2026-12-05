use super::*;

pub(super) fn validate_passive_replay_config(cfg: &BasisReplayConfig) -> Result<()> {
    ensure!(
        cfg.primary_maker_fee_bps
            .is_none_or(|f| f.is_finite() && f >= 0.0),
        "primary_maker_fee_bps must be finite and >= 0"
    );
    ensure!(
        cfg.track02_extensions.is_none_or(|e| e.valid_passive_entry(
            cfg.execution_latency.execution_mode == ReplayExecutionMode::SequentialBounded
                && cfg.execution_latency.sequential_first_leg == PairedLeg::Primary,
            cfg.core.max_hold_ms,
        )),
        "passive Leg 1 requires same-kernel sequential mode, the primary venue first, a wait within max_hold_ms, and an optional finite edge floor only when active"
    );
    Ok(())
}

pub(super) fn require_legacy_compatible(cfg: &BasisReplayConfig) -> Result<()> {
    ensure!(
        !cfg.execution_latency.episode_ledger,
        "episode_ledger requires the same-kernel evaluator"
    );
    ensure!(
        cfg.track02_extensions
            .is_none_or(|ext| ext.leg1_passive_wait_ms == 0),
        "passive Leg 1 requires the same-kernel evaluator"
    );
    Ok(())
}

use crate::strategy::sequential_basis::SequentialLeg;

pub(super) fn compute_visible_pair_edge_bps(
    cfg: &BasisReplayConfig,
    vis_p: &NormalizedLegBook,
    vis_h: &NormalizedLegBook,
) -> f64 {
    let pa = vis_p.ask_px.to_f64().unwrap_or(0.0);
    let pb = vis_p.bid_px.to_f64().unwrap_or(0.0);
    let ha = vis_h.ask_px.to_f64().unwrap_or(0.0);
    let hb = vis_h.bid_px.to_f64().unwrap_or(0.0);
    if pa > 0.0 && ha > 0.0 {
        let fee = effective_core_with_roundtrip_fee_gate(cfg).total_roundtrip_fee_bps();
        ((hb / pa - 1.0).max(pb / ha - 1.0) * 1e4 - fee).max(0.0)
    } else {
        0.0
    }
}

pub(super) fn session_is_off_hours_at(cfg: &BasisReplayConfig, now_ms: u64) -> bool {
    let regime = if cfg.use_dynamic_session_regime {
        session_regime_at(now_ms)
    } else {
        cfg.tape_session_regime
    };
    regime != SessionRegime::UsRth
}

pub(super) fn build_same_kernel_budgets(
    cfg: &BasisReplayConfig,
    shared_hedge_budget: Option<SharedBudgetHandle>,
) -> Result<(Option<SharedBudgetHandle>, Option<SharedBudgetHandle>)> {
    let primary_cfg = cfg.execution_latency.primary_order_budget.or_else(|| {
        cfg.execution_latency
            .order_budget
            .map(ReplayLegBudgetConfig::SlidingWindow)
    });
    let primary_budget = primary_cfg
        .map(|c| ReplayLegBudget::from_config(c).map(|b| Rc::new(RefCell::new(b))))
        .transpose()?;
    let hedge_budget = if let Some(shared) = shared_hedge_budget {
        Some(shared)
    } else {
        let hedge_cfg = cfg.execution_latency.hedge_order_budget.or_else(|| {
            cfg.execution_latency
                .order_budget
                .map(ReplayLegBudgetConfig::SlidingWindow)
        });
        match hedge_cfg {
            Some(c @ ReplayLegBudgetConfig::SlidingWindow(_)) => {
                Some(Rc::new(RefCell::new(ReplayLegBudget::from_config(c)?)))
            }
            Some(c @ ReplayLegBudgetConfig::LighterStandard(lb))
                if lb.window_ms != LighterStandardBudget::WINDOW_MS
                    || lb.max_creates_per_window
                        != LighterStandardBudget::TX_TYPE_HARD_CAP_PER_MIN
                    || lb.max_cancels_per_window
                        != LighterStandardBudget::TX_TYPE_HARD_CAP_PER_MIN
                    || lb.max_rest_per_window != LighterStandardBudget::HARD_CAP_PER_MIN =>
            {
                Some(Rc::new(RefCell::new(ReplayLegBudget::from_config(c)?)))
            }
            Some(ReplayLegBudgetConfig::LighterStandard(_)) | None => None,
        }
    };
    Ok((primary_budget, hedge_budget))
}

impl<'a> ReplaySession<'a> {
    pub(super) fn delayed_books_at(
        &mut self,
        now_ms: u64,
    ) -> Option<(NormalizedLegBook, NormalizedLegBook)> {
        let vp = self.runner.primary_feed.advance_to(now_ms)?;
        let vh = self.runner.hedge_feed.advance_to(now_ms)?;
        let vis_p = if self.cfg.execution_latency.primary_feed_delay_ms == 0
            && let Some(dep) = self.runner.depletion.as_mut()
        {
            dep.materialized_book(PairedLeg::Primary, &vp, true)
        } else {
            vp
        };
        let vis_h = if self.cfg.execution_latency.hedge_feed_delay_ms == 0
            && let Some(dep) = self.runner.depletion.as_mut()
        {
            dep.materialized_book(PairedLeg::Hedge, &vh, true)
        } else {
            vh
        };
        Some((vis_p, vis_h))
    }
}

impl<'a> same_kernel::SameKernelSession<'a> {
    pub(super) fn delayed_books_at(
        &mut self,
        now_ms: u64,
    ) -> Option<(NormalizedLegBook, NormalizedLegBook)> {
        let vp = self.primary_feed.advance_to(now_ms)?;
        let vh = self.hedge_feed.advance_to(now_ms)?;
        Some((
            self.vis_book(
                PairedLeg::Primary,
                self.cfg.execution_latency.primary_feed_delay_ms,
                vp,
            ),
            self.vis_book(
                PairedLeg::Hedge,
                self.cfg.execution_latency.hedge_feed_delay_ms,
                vh,
            ),
        ))
    }

    pub(super) fn process_pending_cancels(&mut self, frame: &BasisReplayFrame) -> Result<()> {
        if self.pending_cancels.is_empty() {
            return Ok(());
        }
        let now_ms = frame.now_ms;
        let drained = std::mem::take(&mut self.pending_cancels);
        let mut still = Vec::with_capacity(drained.len());
        for mut pc in drained {
            if now_ms >= pc.ack_ms {
                self.st.needs_reconcile = true;
                continue;
            }
            if now_ms < pc.sent_ms || now_ms < pc.active_from_ms {
                still.push(pc);
                continue;
            }
            let (raw_book, step_size, fee_bps, leg_pos, leg_cost) = match pc.leg {
                PairedLeg::Primary => (
                    &frame.primary,
                    self.cfg.constraints.primary_step_size,
                    self.cfg.primary_taker_fee_bps,
                    &mut self.inv_primary,
                    &mut self.primary_cost,
                ),
                PairedLeg::Hedge => (
                    &frame.hedge,
                    self.cfg.constraints.hedge_step_size,
                    self.cfg.hedge_taker_fee_bps,
                    &mut self.inv_hedge,
                    &mut self.hedge_cost,
                ),
            };
            let (filled, _vwap, _fee_usd, _realized_usd) = execute_leg_with_depletion_vwap(
                pc.leg,
                raw_book,
                self.depletion.as_mut(),
                BookExecParams {
                    step_size,
                    fee_bps,
                    is_buy: pc.is_buy,
                    qty: pc.qty,
                    limit_price: pc.limit_price,
                    reduce_only: pc.reduce_only,
                },
                leg_pos,
                leg_cost,
                &mut self.ledger,
            )?;
            if filled > Decimal::ZERO {
                self.st.cancel_in_flight_toxic_fills += 1;
                self.st.needs_reconcile = true;
                if pc.leg == PairedLeg::Hedge {
                    self.st.hedge_residual_fills += 1;
                }
                let rem = pc.qty - filled;
                if rem > self.dust {
                    pc.qty = rem;
                    still.push(pc);
                }
            } else {
                still.push(pc);
            }
        }
        self.pending_cancels = still;
        Ok(())
    }
}

fn infer_leg_period_ms(payments: &[crate::strategy::relative_value::FundingPoint]) -> Option<u64> {
    let mut times: Vec<u64> = payments
        .iter()
        .filter(|pt| pt.at_ms > 0)
        .map(|pt| pt.at_ms)
        .collect();
    times.sort_unstable();
    times.dedup();
    times
        .windows(2)
        .filter_map(|w| {
            let dt = w[1].saturating_sub(w[0]);
            (60_000..=86_400_000).contains(&dt).then_some(dt)
        })
        .next()
}

pub(super) fn build_funding_clock_sample(
    frame: &PerpFrame,
    primary_leg: usize,
) -> Option<FundingClockSample> {
    let hedge_leg = 1 - primary_leg;
    let p_fc = frame.legs[primary_leg].forecast.as_ref()?;
    let h_fc = frame.legs[hedge_leg].forecast.as_ref()?;
    if p_fc.observed_at_ms == 0
        || p_fc.observed_at_ms > frame.now_ms
        || h_fc.observed_at_ms == 0
        || h_fc.observed_at_ms > frame.now_ms
    {
        return None;
    }
    let p_pt = p_fc
        .payments
        .iter()
        .filter(|pt| pt.at_ms >= frame.now_ms)
        .min_by_key(|pt| pt.at_ms)?;
    let h_pt = h_fc
        .payments
        .iter()
        .filter(|pt| pt.at_ms >= frame.now_ms)
        .min_by_key(|pt| pt.at_ms)?;
    let p_bps = p_pt.rate.to_f64()? * 10_000.0;
    let h_bps = h_pt.rate.to_f64()? * 10_000.0;
    if !p_bps.is_finite() || !h_bps.is_finite() || p_bps.abs() > 500.0 || h_bps.abs() > 500.0 {
        return None;
    }
    let next_settlement_ms = p_pt.at_ms.min(h_pt.at_ms);
    let primary_daily_carry_bps =
        infer_leg_period_ms(&p_fc.payments).map(|ms| p_bps * (86_400_000.0 / (ms as f64)));
    let hedge_daily_carry_bps =
        infer_leg_period_ms(&h_fc.payments).map(|ms| h_bps * (86_400_000.0 / (ms as f64)));
    Some(FundingClockSample {
        next_settlement_ms,
        primary_funding_bps_per_period: if p_pt.at_ms == next_settlement_ms {
            p_bps
        } else {
            0.0
        },
        hedge_funding_bps_per_period: if h_pt.at_ms == next_settlement_ms {
            h_bps
        } else {
            0.0
        },
        primary_daily_carry_bps,
        hedge_daily_carry_bps,
        carry_rates_synchronous: p_pt.at_ms == h_pt.at_ms,
    })
}

pub(super) fn resolve_venue_settlement_currency(venue: &str) -> &'static str {
    let raw = venue.trim().to_ascii_lowercase();
    let canonical = match raw.as_str() {
        "lighter_core" | "lighter-core" | "lighter" => "lighter",
        "lighter_rh" | "lighter-rh" | "lighter:robinhood" | "lighter_robinhood" => {
            "lighter_robinhood"
        }
        "xyz" | "hyperliquid:xyz" | "trade_xyz" => "trade_xyz",
        "io" | "hyperliquid:io" | "entropy" => "entropy",
        "hl" | "hyperliquid:core" | "hyperliquid" => "hyperliquid",
        other => other,
    };
    crate::venues::audited_onboarding_profiles()
        .into_iter()
        .find(|p| p.venue_id == canonical)
        .map_or("UNKNOWN", |p| p.settlement_currency)
}

pub(super) fn settlement_currencies_from_venue_pair(venue_pair: &str) -> [String; 2] {
    let split = venue_pair
        .split_once("_x_")
        .or_else(|| venue_pair.split_once('-'));
    match split {
        Some((p, h)) => [
            resolve_venue_settlement_currency(p).to_owned(),
            resolve_venue_settlement_currency(h).to_owned(),
        ],
        None => ["UNKNOWN".to_owned(), "UNKNOWN".to_owned()],
    }
}

pub(super) fn extract_pair_header_settlement_currencies(
    val: &serde_json::Value,
) -> Option<[String; 2]> {
    let legs = val.get("pair")?.get("legs")?.as_array()?;
    if legs.len() != 2 {
        return None;
    }
    let parse_leg = |leg: &serde_json::Value| -> String {
        if let Some(s) = leg
            .get("settlement")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("UNKNOWN"))
        {
            return s.to_owned();
        }
        let venue = leg.get("venue").and_then(|v| v.as_str()).unwrap_or("");
        resolve_venue_settlement_currency(venue).to_owned()
    };
    Some([parse_leg(&legs[0]), parse_leg(&legs[1])])
}

pub(super) fn extract_tape_settlement_currencies(path: &Path) -> [String; 2] {
    let mut out = ["UNKNOWN".to_owned(), "UNKNOWN".to_owned()];
    if !path.is_file() {
        return out;
    }
    if path.extension().and_then(|e| e.to_str()) == Some("json") {
        if let Ok(raw) = std::fs::read_to_string(path)
            && let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw)
            && let Some(ccy) = extract_pair_header_settlement_currencies(&val)
        {
            out = ccy;
        }
        return out;
    }
    if let Ok(file) = File::open(path) {
        let mut reader = BufReader::new(file);
        let mut line = String::new();
        while let Ok(bytes) = reader.read_line(&mut line) {
            if bytes == 0 {
                break;
            }
            let trimmed = line.trim();
            if trimmed.is_empty() {
                line.clear();
                continue;
            }
            if let Ok(val) = serde_json::from_str::<serde_json::Value>(trimmed)
                && let Some(ccy) = extract_pair_header_settlement_currencies(&val)
            {
                out = ccy;
            }
            break;
        }
    }
    out
}

pub(super) fn str_pair_refs(pair: &[String; 2]) -> [&str; 2] {
    [pair[0].as_str(), pair[1].as_str()]
}

pub(super) fn extract_tape_currencies_with_fallback(
    path: &Path,
    fallback: &[String; 2],
) -> [String; 2] {
    let mut ccy = extract_tape_settlement_currencies(path);
    for (dst, fb) in ccy.iter_mut().zip(fallback.iter()) {
        if *dst == "UNKNOWN" {
            *dst = fb.clone();
        }
    }
    ccy
}

pub(super) fn merge_pair_header_currencies(val: &serde_json::Value, cur: &mut [String; 2]) {
    if let Some(ccy) = extract_pair_header_settlement_currencies(val) {
        for (dst, src) in cur.iter_mut().zip(ccy) {
            if src != "UNKNOWN" {
                *dst = src;
            }
        }
    }
}

pub(super) fn load_and_filter_basis_frames(
    tape_path: &Path,
    cfg: &BasisReplayConfig,
    fallback_currencies: &[String; 2],
) -> Result<Vec<BasisReplayFrame>> {
    let perp_frames = load_perp_frames_from_path(tape_path)?;
    let ccy = extract_tape_currencies_with_fallback(tape_path, fallback_currencies);
    convert_perp_frames(
        &perp_frames,
        PerpFrameConvertCfg {
            primary_leg: 0,
            primary_base_per_contract: Decimal::ONE,
            hedge_base_per_contract: Decimal::ONE,
            default_regime: cfg.tape_session_regime,
            use_dynamic_session_regime: cfg.use_dynamic_session_regime,
        },
        PerpFrameCursor::new(cfg.window.warmup_start_ms, cfg.window.drain_end_ms),
        str_pair_refs(&ccy),
    )
    .with_context(|| {
        format!(
            "converting paired basis frames for '{}'",
            tape_path.display()
        )
    })
}

fn collect_leg_settlements(
    leg: &crate::strategy::relative_value::MarketFrame,
    now_ms: u64,
    settlement_currency: &str,
) -> Vec<super::funding::LegSettledFunding> {
    let ccy = if settlement_currency.trim().is_empty() {
        "UNKNOWN"
    } else {
        settlement_currency.trim()
    };
    let mut seen_at_ms = std::collections::BTreeSet::new();
    let mut out = Vec::new();
    for w in &leg.witnessed_settlements {
        if w.at_ms > 0
            && w.at_ms <= now_ms
            && (w.exchange_time_ms..=now_ms).contains(&w.observable_at_ms())
            && w.exchange_time_ms >= w.at_ms
            && w.valid_cash_bounds()
            && seen_at_ms.insert(w.at_ms)
        {
            out.push(super::funding::LegSettledFunding {
                at_ms: w.at_ms,
                rate: w.rate,
                oracle_price: leg.oracle.price,
                settlement_currency: ccy.to_owned(),
                pricing_basis: "witnessed_cash".to_owned(),
                witness: Some(*w),
            });
        }
    }
    for s in &leg.settled {
        if s.at_ms > 0
            && s.at_ms <= now_ms
            && s.rate.abs() <= Decimal::ONE
            && s.oracle_price > Decimal::ZERO
            && seen_at_ms.insert(s.at_ms)
        {
            out.push(super::funding::LegSettledFunding {
                at_ms: s.at_ms,
                rate: s.rate,
                oracle_price: s.oracle_price,
                settlement_currency: ccy.to_owned(),
                pricing_basis: "settled_oracle".to_owned(),
                witness: None,
            });
        }
    }
    out.sort_by_key(|s| s.at_ms);
    out
}

pub(super) fn build_leg_settled_funding(
    frame: &PerpFrame,
    primary_leg: usize,
    leg_currencies: [&str; 2],
) -> [Vec<super::funding::LegSettledFunding>; 2] {
    let hedge_leg = 1 - primary_leg;
    [
        collect_leg_settlements(
            &frame.legs[primary_leg],
            frame.now_ms,
            leg_currencies[primary_leg],
        ),
        collect_leg_settlements(
            &frame.legs[hedge_leg],
            frame.now_ms,
            leg_currencies[hedge_leg],
        ),
    ]
}

impl<'a> same_kernel::SameKernelSession<'a> {
    pub(super) fn dispatch_flatten_leg(
        &mut self,
        leg: SequentialLeg,
        frame: &BasisReplayFrame,
        slip_bps: f64,
        count_as_drain: bool,
    ) -> Result<()> {
        let (pos, step, book) = match leg {
            SequentialLeg::Entropy => (
                self.inv_primary,
                self.cfg.constraints.primary_step_size,
                &frame.primary,
            ),
            SequentialLeg::Lighter => (
                self.inv_hedge,
                self.cfg.constraints.hedge_step_size,
                &frame.hedge,
            ),
        };
        if pos.abs() <= self.dust {
            return Ok(());
        }
        let is_buy = pos < Decimal::ZERO;
        let qty = quantize_step_qty(pos.abs(), step).unwrap_or(Decimal::ZERO);
        let touch = if is_buy { book.ask_px } else { book.bid_px };
        if qty > Decimal::ZERO
            && let Some(limit_price) = replay_protective_limit(touch, is_buy, slip_bps)
        {
            let client_id = self.engine.allocate_client_id(leg);
            let _ = self.submit_and_dispatch(
                SameKernelSubmitReq {
                    kind: SameKernelOrderKind::Flatten { count_as_drain },
                    leg,
                    client_id,
                    is_buy,
                    qty,
                    limit_price,
                    time_in_force: OmsTimeInForce::Ioc,
                    reduce_only: true,
                },
                frame,
            )?;
        }
        Ok(())
    }
}

#[inline]
fn to_depth_levels(
    levels: &[(Decimal, Decimal)],
) -> Vec<crate::strategy::track02_allocator::DepthLevel> {
    levels
        .iter()
        .filter_map(|(p, s)| {
            Some(crate::strategy::track02_allocator::DepthLevel {
                price: p.to_f64()?,
                base_size: s.to_f64()?,
            })
        })
        .collect()
}

pub(super) struct LegacyL2DepthClipInput<'a> {
    pub(super) ext: crate::strategy::track02_allocator::Track02ExtensionsConfig,
    pub(super) constraints: BasisLegConstraints,
    pub(super) direction_primary_buy: bool,
    pub(super) primary_book: &'a NormalizedLegBook,
    pub(super) hedge_book: &'a NormalizedLegBook,
    pub(super) primary_limit_px: Decimal,
    pub(super) hedge_limit_px: Decimal,
    pub(super) qty: Decimal,
}

pub(super) fn apply_legacy_l2_depth_clip(
    inp: LegacyL2DepthClipInput<'_>,
    depth_clipped_counter: &mut u64,
) -> Option<Decimal> {
    let LegacyL2DepthClipInput {
        ext,
        constraints,
        direction_primary_buy,
        primary_book,
        hedge_book,
        primary_limit_px,
        hedge_limit_px,
        qty,
    } = inp;
    let Some(depth_cfg) = ext.l2_depth_clip else {
        return Some(qty);
    };
    let p_lvls = to_depth_levels(if direction_primary_buy {
        &primary_book.asks
    } else {
        &primary_book.bids
    });
    let h_lvls = to_depth_levels(if !direction_primary_buy {
        &hedge_book.asks
    } else {
        &hedge_book.bids
    });
    let ref_px = primary_limit_px.max(hedge_limit_px).to_f64().unwrap_or(0.0);
    let desired_usd = qty.to_f64().unwrap_or(0.0) * ref_px;
    let capped_usd = crate::strategy::track02_allocator::cap_paired_clip_notional(
        depth_cfg,
        desired_usd,
        &p_lvls,
        &h_lvls,
    );
    if capped_usd + 1e-9 < desired_usd && ref_px > 0.0 {
        *depth_clipped_counter += 1;
        let capped_dec = Decimal::from_f64_retain(capped_usd / ref_px).unwrap_or(Decimal::ZERO);
        let q = if capped_dec > Decimal::ZERO {
            quantize_shared_step_qty(
                capped_dec,
                constraints.primary_step_size,
                constraints.hedge_step_size,
            )
            .unwrap_or(Decimal::ZERO)
        } else {
            Decimal::ZERO
        };
        if q <= Decimal::ZERO {
            return None;
        }
        return Some(q);
    }
    Some(qty)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn apply_legacy_carry_exit(
    ext: crate::strategy::track02_allocator::Track02ExtensionsConfig,
    inv_primary: Decimal,
    funding_clock: Option<FundingClockSample>,
    primary_book: &NormalizedLegBook,
    hedge_book: &NormalizedLegBook,
    now_ms: u64,
    position_opened_ms: Option<u64>,
    flatten_slippage_bps: f64,
    direction_primary_buy: bool,
    primary_limit_px: Decimal,
    hedge_limit_px: Decimal,
    timed_out: bool,
    carry_holds: &mut u64,
    carry_urgent_flattens: &mut u64,
) -> Option<(Decimal, Decimal)> {
    use crate::strategy::track02_allocator::{
        FundingCarryExitDecision, evaluate_track02_carry_exit_from_clock,
    };
    let e_mid = (primary_book.bid_px + primary_book.ask_px) * Decimal::new(5, 1);
    let l_mid = (hedge_book.bid_px + hedge_book.ask_px) * Decimal::new(5, 1);
    let rem_bps = if e_mid > Decimal::ZERO && l_mid > Decimal::ZERO {
        (((l_mid - e_mid) / e_mid).to_f64().unwrap_or(0.0) * 10_000.0).abs()
    } else {
        0.0
    };
    let held_ms = now_ms.saturating_sub(position_opened_ms.unwrap_or(now_ms));
    match evaluate_track02_carry_exit_from_clock(
        &ext,
        funding_clock,
        inv_primary >= Decimal::ZERO,
        rem_bps,
        held_ms,
    ) {
        Some(FundingCarryExitDecision::HoldForCarry) if !timed_out => {
            *carry_holds += 1;
            None
        }
        Some(FundingCarryExitDecision::UrgentFlatten) => {
            *carry_urgent_flattens += 1;
            let slip =
                Decimal::from_f64_retain(flatten_slippage_bps / 10_000.0).unwrap_or(Decimal::ZERO);
            let p_px = if direction_primary_buy {
                primary_book.ask_px * (Decimal::ONE + slip)
            } else {
                primary_book.bid_px * (Decimal::ONE - slip)
            };
            let h_px = if !direction_primary_buy {
                hedge_book.ask_px * (Decimal::ONE + slip)
            } else {
                hedge_book.bid_px * (Decimal::ONE - slip)
            };
            Some((p_px, h_px))
        }
        Some(FundingCarryExitDecision::HoldForCarry)
        | Some(FundingCarryExitDecision::PassiveUnwind)
        | None => Some((primary_limit_px, hedge_limit_px)),
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn evaluate_legacy_independent_carry_urgent_exit(
    ext: Option<crate::strategy::track02_allocator::Track02ExtensionsConfig>,
    constraints: BasisLegConstraints,
    inv_primary: Decimal,
    inv_hedge: Decimal,
    funding_clock: Option<FundingClockSample>,
    primary_book: &NormalizedLegBook,
    hedge_book: &NormalizedLegBook,
    now_ms: u64,
    position_opened_ms: Option<u64>,
    flatten_slippage_bps: f64,
) -> Option<(bool, Decimal, Decimal, Decimal)> {
    use crate::strategy::track02_allocator::{
        FundingCarryExitDecision, evaluate_track02_carry_exit_from_clock,
    };
    let ext = ext?;
    let dust = constraints
        .primary_step_size
        .min(constraints.hedge_step_size)
        * Decimal::new(5, 1);
    if inv_primary.abs() <= dust || inv_hedge.abs() <= dust {
        return None;
    }
    let direction_primary_buy = inv_primary < Decimal::ZERO;
    let close_cap = inv_primary.abs().min(inv_hedge.abs());
    let qty = quantize_shared_step_qty(
        close_cap,
        constraints.primary_step_size,
        constraints.hedge_step_size,
    )
    .ok()
    .filter(|q| *q > Decimal::ZERO)?;
    let e_mid = (primary_book.bid_px + primary_book.ask_px) * Decimal::new(5, 1);
    let l_mid = (hedge_book.bid_px + hedge_book.ask_px) * Decimal::new(5, 1);
    let rem_bps = if e_mid > Decimal::ZERO && l_mid > Decimal::ZERO {
        (((l_mid - e_mid) / e_mid).to_f64().unwrap_or(0.0) * 10_000.0).abs()
    } else {
        0.0
    };
    let held_ms = now_ms.saturating_sub(position_opened_ms.unwrap_or(now_ms));
    let dec = evaluate_track02_carry_exit_from_clock(
        &ext,
        funding_clock,
        inv_primary >= Decimal::ZERO,
        rem_bps,
        held_ms,
    )?;
    if dec != FundingCarryExitDecision::UrgentFlatten {
        return None;
    }
    let slip = Decimal::from_f64_retain(flatten_slippage_bps / 10_000.0).unwrap_or(Decimal::ZERO);
    let p_px = if direction_primary_buy {
        primary_book.ask_px * (Decimal::ONE + slip)
    } else {
        primary_book.bid_px * (Decimal::ONE - slip)
    };
    let h_px = if !direction_primary_buy {
        hedge_book.ask_px * (Decimal::ONE + slip)
    } else {
        hedge_book.bid_px * (Decimal::ONE - slip)
    };
    Some((direction_primary_buy, qty, p_px, h_px))
}

#[allow(clippy::too_many_arguments)]
pub(super) fn apply_legacy_hybrid_hedge(
    ext: Option<crate::strategy::track02_allocator::Track02ExtensionsConfig>,
    book: &NormalizedLegBook,
    step_size: Decimal,
    is_buy: bool,
    qty: Decimal,
    elapsed_ms: u64,
    default_limit_px: Decimal,
    hybrid_plans: &mut u64,
) -> (Decimal, Decimal, bool) {
    let Some(planner) = ext.and_then(|e| e.hybrid_hedge) else {
        return (qty, default_limit_px, false);
    };
    let max_wait = ext.map_or(500, |e| e.hybrid_max_passive_wait_ms.max(1));
    let sp_bps = if book.bid_px > Decimal::ZERO {
        ((book.ask_px - book.bid_px) / book.bid_px * Decimal::new(10_000, 0))
            .to_f64()
            .unwrap_or(0.0)
    } else {
        0.0
    };
    let split = planner.plan(qty.to_f64().unwrap_or(0.0), sp_bps, elapsed_ms, max_wait);
    *hybrid_plans += 1;
    if split.passive_post_only_base <= 1e-12 {
        return (qty, default_limit_px, false);
    }
    let urgent_raw = format!("{:.12}", split.urgent_ioc_base.max(0.0))
        .parse::<Decimal>()
        .unwrap_or(Decimal::ZERO)
        .min(qty);
    let urgent_q = quantize_step_qty(urgent_raw, step_size).unwrap_or(Decimal::ZERO);
    if urgent_q > Decimal::ZERO {
        return (urgent_q, default_limit_px, false);
    }
    let passive_px = if is_buy { book.bid_px } else { book.ask_px };
    (qty, passive_px, true)
}
