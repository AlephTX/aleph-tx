//! Structured single-symbol basis replay report types and terminal mark-to-market aggregation.

use super::*;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BasisReplayReport {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decision_interval_ms: Option<std::num::NonZeroU64>,
    pub eval_duration_ms: u64,
    pub observed_eval_span_ms: u64,
    pub max_eval_gap_ms: u64,
    pub is_full_10h_continuous: bool,
    pub warmup_ticks: u64,
    pub eval_ticks: u64,
    pub drain_ticks: u64,
    pub entries_filled: u64,
    pub exits_filled: u64,
    pub primary_adl_reduce_only_fills: u64,
    pub hedge_residual_fills: u64,
    pub non_reduce_only_residual_orders: u64,
    pub adl_halt_count: u64,
    pub oracle_blocked_ticks: u64,
    pub max_unplanned_residual_ms: u64,
    pub realized_pnl_usd: f64,
    pub fees_usd: f64,
    pub net_cash_usd: f64,
    pub peak_gross_notional_usd: f64,
    pub terminal_inv_primary: f64,
    pub terminal_inv_hedge: f64,
    pub daily_loss_risk_scale_end: f64,
    #[serde(default)]
    pub traded_notional_usd: f64,
    #[serde(default)]
    pub net_per_roundtrip_usd: Option<f64>,
    #[serde(default)]
    pub net_to_fee_ratio: Option<f64>,
    #[serde(default)]
    pub net_per_notional_bps: Option<f64>,
    #[serde(default)]
    pub rate_limit_blocked_entries: u64,
    #[serde(default)]
    pub latency_blocked_entries: u64,
    #[serde(default)]
    pub delayed_order_misses: u64,
    #[serde(default)]
    pub single_leg_orphans: u64,
    #[serde(default)]
    pub orphan_unwind_fills: u64,
    #[serde(default)]
    pub orphan_unwind_pnl_usd: f64,
    #[serde(default)]
    pub orphan_max_hold_ms: u64,
    #[serde(default)]
    pub cancel_in_flight_toxic_fills: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub passive_leg1: Option<same_kernel_passive::PassiveLeg1Attribution>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub episode_ledger: Option<same_kernel_episodes::EpisodeLedger>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cycle_ledger: Option<same_kernel_cycles::CycleLedger>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminal_drain_verified: Option<bool>,
    #[serde(default)]
    pub residual_reserve_blocked_entries: u64,
    #[serde(default)]
    pub drain_flatten_fills: u64,
    #[serde(default)]
    pub terminal_avg_cost_primary: f64,
    #[serde(default)]
    pub terminal_avg_cost_hedge: f64,
    #[serde(default)]
    pub terminal_mtm_unrealized_usd: f64,
    #[serde(default)]
    pub terminal_net_equity_delta_usd: f64,
    #[serde(default)]
    pub terminal_closable_l1: bool,
    #[serde(default)]
    pub toxicity_blocked_entries: u64,
    #[serde(default)]
    pub track02_depth_clipped_entries: u64,
    #[serde(default)]
    pub track02_hybrid_hedge_plans: u64,
    #[serde(default)]
    pub track02_carry_holds: u64,
    #[serde(default)]
    pub track02_carry_urgent_flattens: u64,
    #[serde(default)]
    pub imminent_funding_exits_emitted: u64,
    #[serde(default)]
    pub imminent_funding_passive_preempts: u64,
    #[serde(default)]
    pub cap_rotation_exits_emitted: u64,
    #[serde(default)]
    pub cap_rotation_passive_preempts: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub funding_attribution: Option<funding::FundingTimelineAttribution>,
    /// True only if all held intervals had a known funding clock and all exposed slots reconciled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub funding_evidence_complete: Option<bool>,
    #[serde(default)]
    pub fx_blocked_entries: u64,
}

pub(super) struct FinalizeReportInput<'a> {
    pub(super) cfg: &'a BasisReplayConfig,
    pub(super) frame_count: usize,
    pub(super) warmup_ticks: u64,
    pub(super) eval_ticks: u64,
    pub(super) drain_ticks: u64,
    pub(super) first_eval_ms: Option<u64>,
    pub(super) last_eval_ms: Option<u64>,
    pub(super) max_eval_gap_ms: u64,
    pub(super) max_unplanned_residual_ms: u64,
    pub(super) peak_gross_notional_usd: f64,
    pub(super) dust: Decimal,
    pub(super) inv_primary: Decimal,
    pub(super) inv_hedge: Decimal,
    pub(super) primary_cost: Decimal,
    pub(super) hedge_cost: Decimal,
    pub(super) ledger: &'a ReplayCashLedger,
    pub(super) daily_loss: &'a DailyLossGuard,
    pub(super) depletion: Option<&'a mut BookDepletionState>,
    pub(super) last_primary: Option<&'a NormalizedLegBook>,
    pub(super) last_hedge: Option<&'a NormalizedLegBook>,
    pub(super) entries_filled: u64,
    pub(super) exits_filled: u64,
    pub(super) primary_adl_reduce_only_fills: u64,
    pub(super) hedge_residual_fills: u64,
    pub(super) non_reduce_only_residual_orders: u64,
    pub(super) adl_halt_count: u64,
    pub(super) oracle_blocked_ticks: u64,
    pub(super) rate_limit_blocked_entries: u64,
    pub(super) latency_blocked_entries: u64,
    pub(super) delayed_order_misses: u64,
    pub(super) single_leg_orphans: u64,
    pub(super) orphan_unwind_fills: u64,
    pub(super) orphan_unwind_pnl_usd: f64,
    pub(super) orphan_max_hold_ms: u64,
    pub(super) cancel_in_flight_toxic_fills: u64,
    pub(super) passive_leg1: Option<same_kernel_passive::PassiveLeg1Attribution>,
    pub(super) terminal_drain_verified: Option<bool>,
    pub(super) residual_reserve_blocked_entries: u64,
    pub(super) drain_flatten_fills: u64,
    pub(super) toxicity_blocked_entries: u64,
    pub(super) track02_depth_clipped_entries: u64,
    pub(super) track02_hybrid_hedge_plans: u64,
    pub(super) track02_carry_holds: u64,
    pub(super) track02_carry_urgent_flattens: u64,
    pub(super) imminent_funding_exits_emitted: u64,
    pub(super) imminent_funding_passive_preempts: u64,
    pub(super) cap_rotation_exits_emitted: u64,
    pub(super) cap_rotation_passive_preempts: u64,
    pub(super) funding_attribution: Option<FundingTimelineAttribution>,
    pub(super) funding_evidence_complete: Option<bool>,
    pub(super) fx_blocked_entries: u64,
    pub(super) primary_terminal_fx: crate::strategy::pair_basis::FxScaleTriple,
}

pub(super) fn build_basis_replay_report(inp: FinalizeReportInput<'_>) -> Result<BasisReplayReport> {
    ensure!(inp.frame_count > 0, "basis replay frames must not be empty");
    let (observed_eval_span_ms, effective_max_eval_gap_ms) =
        if let (Some(first), Some(last)) = (inp.first_eval_ms, inp.last_eval_ms) {
            let lead_gap = first.saturating_sub(inp.cfg.window.eval_start_ms);
            let tail_gap = inp.cfg.window.eval_end_ms.saturating_sub(last);
            (
                last.saturating_sub(first),
                inp.max_eval_gap_ms.max(lead_gap).max(tail_gap),
            )
        } else {
            (0, inp.cfg.window.eval_duration_ms())
        };
    let is_full_10h_continuous = inp.cfg.window.is_full_10h_continuous()
        && inp.eval_ticks >= 2
        && observed_eval_span_ms >= FULL_10H_CONTINUOUS_MS
        && effective_max_eval_gap_ms <= DEFAULT_MAX_CONTINUOUS_EVAL_GAP_MS;

    let net_cash_usd = inp.ledger.realized_pnl_usd - inp.ledger.fees_usd;
    let net_per_roundtrip_usd =
        (inp.exits_filled > 0).then(|| net_cash_usd / (inp.exits_filled as f64));
    let net_to_fee_ratio = (inp.ledger.fees_usd > 0.0).then(|| net_cash_usd / inp.ledger.fees_usd);
    let net_per_notional_bps = (inp.ledger.traded_notional_usd > 0.0)
        .then(|| (net_cash_usd / inp.ledger.traded_notional_usd) * 10_000.0);

    let last_primary = inp.last_primary.expect("frames checked non-empty");
    let last_hedge = inp.last_hedge.expect("frames checked non-empty");
    let mut dep_opt = inp.depletion;
    let mut eval_terminal_leg = |leg: PairedLeg,
                                 inv: Decimal,
                                 avg_cost: Decimal,
                                 raw_book: &NormalizedLegBook,
                                 fee_bps: f64|
     -> (f64, bool) {
        if inv.abs() <= inp.dust {
            return (0.0, true);
        }
        let eff_book = dep_opt
            .as_deref_mut()
            .map(|d| d.materialized_book(leg, raw_book, false))
            .unwrap_or_else(|| raw_book.clone());
        let inv_abs = inv.abs();
        let (raw_close_px, avail_sz, close_sign) = if inv > Decimal::ZERO {
            (eff_book.bid_px, eff_book.bid_sz, Decimal::ONE)
        } else {
            (eff_book.ask_px, eff_book.ask_sz, -Decimal::ONE)
        };
        let close_scale = if leg == PairedLeg::Primary {
            inp.primary_terminal_fx
                .for_primary_side(inv < Decimal::ZERO)
        } else {
            Decimal::ONE
        };
        let close_px = raw_close_px * close_scale;
        let closable = avail_sz + inp.dust >= inv_abs;
        let gross = (inv_abs * (close_px - avg_cost) * close_sign)
            .to_f64()
            .unwrap_or(0.0);
        let close_ntl = (inv_abs * close_px).to_f64().unwrap_or(0.0);
        let exit_fee = close_ntl * (fee_bps / 10_000.0);
        (gross - exit_fee, closable)
    };
    let (mtm_p, closable_p) = eval_terminal_leg(
        PairedLeg::Primary,
        inp.inv_primary,
        inp.primary_cost,
        last_primary,
        inp.cfg.primary_taker_fee_bps,
    );
    let (mtm_h, closable_h) = eval_terminal_leg(
        PairedLeg::Hedge,
        inp.inv_hedge,
        inp.hedge_cost,
        last_hedge,
        inp.cfg.hedge_taker_fee_bps,
    );
    let terminal_mtm_unrealized_usd = mtm_p + mtm_h;
    let terminal_net_equity_delta_usd = net_cash_usd + terminal_mtm_unrealized_usd;
    let terminal_closable_l1 = closable_p && closable_h;

    Ok(BasisReplayReport {
        decision_interval_ms: inp.cfg.execution_latency.decision_interval_ms,
        eval_duration_ms: inp.cfg.window.eval_duration_ms(),
        observed_eval_span_ms,
        max_eval_gap_ms: effective_max_eval_gap_ms,
        is_full_10h_continuous,
        warmup_ticks: inp.warmup_ticks,
        eval_ticks: inp.eval_ticks,
        drain_ticks: inp.drain_ticks,
        entries_filled: inp.entries_filled,
        exits_filled: inp.exits_filled,
        primary_adl_reduce_only_fills: inp.primary_adl_reduce_only_fills,
        hedge_residual_fills: inp.hedge_residual_fills,
        non_reduce_only_residual_orders: inp.non_reduce_only_residual_orders,
        adl_halt_count: inp.adl_halt_count,
        oracle_blocked_ticks: inp.oracle_blocked_ticks,
        max_unplanned_residual_ms: inp.max_unplanned_residual_ms,
        realized_pnl_usd: inp.ledger.realized_pnl_usd,
        fees_usd: inp.ledger.fees_usd,
        net_cash_usd,
        peak_gross_notional_usd: inp.peak_gross_notional_usd,
        terminal_inv_primary: inp.inv_primary.to_f64().unwrap_or(0.0),
        terminal_inv_hedge: inp.inv_hedge.to_f64().unwrap_or(0.0),
        daily_loss_risk_scale_end: inp.daily_loss.risk_scale(),
        traded_notional_usd: inp.ledger.traded_notional_usd,
        net_per_roundtrip_usd,
        net_to_fee_ratio,
        net_per_notional_bps,
        rate_limit_blocked_entries: inp.rate_limit_blocked_entries,
        latency_blocked_entries: inp.latency_blocked_entries,
        delayed_order_misses: inp.delayed_order_misses,
        single_leg_orphans: inp.single_leg_orphans,
        orphan_unwind_fills: inp.orphan_unwind_fills,
        orphan_unwind_pnl_usd: inp.orphan_unwind_pnl_usd,
        orphan_max_hold_ms: inp.orphan_max_hold_ms,
        cancel_in_flight_toxic_fills: inp.cancel_in_flight_toxic_fills,
        passive_leg1: inp.passive_leg1,
        episode_ledger: None,
        cycle_ledger: None,
        terminal_drain_verified: inp.terminal_drain_verified,
        residual_reserve_blocked_entries: inp.residual_reserve_blocked_entries,
        drain_flatten_fills: inp.drain_flatten_fills,
        terminal_avg_cost_primary: inp.primary_cost.to_f64().unwrap_or(0.0),
        terminal_avg_cost_hedge: inp.hedge_cost.to_f64().unwrap_or(0.0),
        terminal_mtm_unrealized_usd,
        terminal_net_equity_delta_usd,
        terminal_closable_l1,
        toxicity_blocked_entries: inp.toxicity_blocked_entries,
        track02_depth_clipped_entries: inp.track02_depth_clipped_entries,
        track02_hybrid_hedge_plans: inp.track02_hybrid_hedge_plans,
        track02_carry_holds: inp.track02_carry_holds,
        track02_carry_urgent_flattens: inp.track02_carry_urgent_flattens,
        imminent_funding_exits_emitted: inp.imminent_funding_exits_emitted,
        imminent_funding_passive_preempts: inp.imminent_funding_passive_preempts,
        cap_rotation_exits_emitted: inp.cap_rotation_exits_emitted,
        cap_rotation_passive_preempts: inp.cap_rotation_passive_preempts,
        funding_attribution: inp.funding_attribution,
        funding_evidence_complete: inp.funding_evidence_complete,
        fx_blocked_entries: inp.fx_blocked_entries,
    })
}
