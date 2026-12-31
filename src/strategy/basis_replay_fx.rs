//! Cross-stablecoin sided-FX tape plumbing, decision normalization, native limit unscaling,
//! and settlement-FX accounting for `research-replay` (`SameKernelSession`, legacy
//! `ReplaySession`, and multi-symbol portfolio `EdgePerQuotaAllocator` gating).

pub(crate) use super::header::{
    PairHeaderProbe, parse_json_pair_header_file, parse_ndjson_pair_header_line,
    parse_pair_header_line,
};
use super::*;
use crate::strategy::pair_basis::{
    FxQuote, FxScaleTriple, resolve_fx_with_bounds, scale_book_prices_sided,
};
use crate::strategy::sequential_basis::{
    SequentialAction, SequentialBooksInput, SequentialEntryGate, SequentialLeg,
    SequentialLegTerminalInput, SequentialState,
};

const DEFAULT_REPLAY_MAX_FX_AGE_MS: u64 = 10_000;
const DEFAULT_REPLAY_MAX_DEPEG_BPS: f64 = 15.0;
const MAX_TRUSTED_DEPEG_BPS: f64 = 5_000.0;

/// Opt-in cross-stablecoin FX policy for `research-replay` (`USDT` vs `USDC`/`USDH`).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ReplayCrossStablecoinFxConfig {
    pub enabled: bool,
    /// Maximum allowed age of `FxQuote.observed_at_ms` relative to `now_ms` (`ms`, default `10_000`).
    pub max_fx_age_ms: u64,
    /// Maximum allowed absolute stablecoin depeg (bps) before blocking new entries (default `15.0`).
    pub max_depeg_bps: f64,
}

impl Default for ReplayCrossStablecoinFxConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            max_fx_age_ms: DEFAULT_REPLAY_MAX_FX_AGE_MS,
            max_depeg_bps: DEFAULT_REPLAY_MAX_DEPEG_BPS,
        }
    }
}

impl ReplayCrossStablecoinFxConfig {
    pub fn validate(&self) -> Result<()> {
        if !self.enabled {
            return Ok(());
        }
        ensure!(
            self.max_fx_age_ms > 0,
            "cross_stablecoin_fx.max_fx_age_ms must be > 0 when enabled"
        );
        ensure!(
            self.max_depeg_bps.is_finite()
                && self.max_depeg_bps >= 0.0
                && self.max_depeg_bps <= MAX_TRUSTED_DEPEG_BPS,
            "cross_stablecoin_fx.max_depeg_bps must be finite and in [0, {MAX_TRUSTED_DEPEG_BPS}]"
        );
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct ReplayFxResolution {
    pub(super) scales: FxScaleTriple,
    pub(super) entry_block_reason: Option<&'static str>,
    pub(super) block_voluntary_exit: bool,
    pub(super) corrupt_fx_fallback: bool,
    pub(super) parity_fallback: bool,
}

impl ReplayFxResolution {
    pub(super) const fn same_currency() -> Self {
        Self {
            scales: FxScaleTriple::PARITY,
            entry_block_reason: None,
            block_voluntary_exit: false,
            corrupt_fx_fallback: false,
            parity_fallback: false,
        }
    }
}

/// Resolve frame-time cross-stablecoin FX using live [`resolve_fx_with_bounds`].
pub(super) fn resolve_frame_fx(
    cfg: &BasisReplayConfig,
    fx_quote: Option<FxQuote>,
    now_ms: u64,
) -> ReplayFxResolution {
    let Some(fx_cfg) = cfg.cross_stablecoin_fx.filter(|c| c.enabled) else {
        return ReplayFxResolution::same_currency();
    };
    match resolve_fx_with_bounds(
        true,
        fx_quote,
        now_ms,
        cfg.core.max_venue_clock_skew_ms,
        fx_cfg.max_fx_age_ms,
        fx_cfg.max_depeg_bps,
    ) {
        Ok(res) => ReplayFxResolution {
            scales: res.scales,
            entry_block_reason: (res.parity_fallback || res.entry_block_reason.is_some())
                .then_some("cross_stablecoin_fx_blocked"),
            block_voluntary_exit: res.parity_fallback,
            corrupt_fx_fallback: false,
            parity_fallback: res.parity_fallback,
        },
        Err(_) => ReplayFxResolution {
            scales: FxScaleTriple::PARITY,
            entry_block_reason: Some("cross_stablecoin_fx_blocked"),
            block_voluntary_exit: true,
            corrupt_fx_fallback: true,
            parity_fallback: true,
        },
    }
}

/// Scale primary book prices by sided `FxScaleTriple`, failing closed to `corrupt_fx_fallback`.
/// Returns `Cow::Borrowed(vis_p)` on exact `FxScaleTriple::PARITY` (zero allocation).
pub(super) fn scale_replay_primary_book<'a>(
    vis_p: &'a NormalizedLegBook,
    res: &mut ReplayFxResolution,
) -> std::borrow::Cow<'a, NormalizedLegBook> {
    if res.scales == FxScaleTriple::PARITY {
        return std::borrow::Cow::Borrowed(vis_p);
    }
    match scale_book_prices_sided(vis_p, res.scales) {
        Ok(scaled) => std::borrow::Cow::Owned(scaled),
        Err(_) => {
            res.scales = FxScaleTriple::PARITY;
            res.entry_block_reason = Some("cross_stablecoin_fx_blocked");
            res.block_voluntary_exit = true;
            res.corrupt_fx_fallback = true;
            res.parity_fallback = true;
            std::borrow::Cow::Borrowed(vis_p)
        }
    }
}

/// Unscale a hedge-normalized primary limit price back to native primary settlement currency.
pub(super) fn unscale_replay_primary_limit(
    raw_p: &NormalizedLegBook,
    limit_price: Decimal,
    scale: Decimal,
    is_reduce_only: bool,
) -> Option<Decimal> {
    if limit_price <= Decimal::ZERO || scale <= Decimal::ZERO {
        return None;
    }
    if scale == Decimal::ONE {
        return Some(limit_price);
    }
    let native = limit_price.checked_div(scale)?;
    if native <= Decimal::ZERO || native.checked_mul(scale).is_none() {
        return None;
    }
    if !is_reduce_only && (raw_p.bid_px <= Decimal::ZERO || raw_p.ask_px <= raw_p.bid_px) {
        return None;
    }
    Some(native)
}

/// Resolve a sibling competitor's sided FX scales for `evaluate_portfolio_entry_gate`.
/// Returns `Ok(None)` when disabled, `Ok(Some(scales))` when healthy, and `Err(())` when blocked.
pub(super) fn resolve_sibling_fx_scales(
    cfg: &BasisReplayConfig,
    fx_quote: Option<FxQuote>,
    now_ms: u64,
) -> std::result::Result<Option<FxScaleTriple>, ()> {
    if !cfg.cross_stablecoin_fx.is_some_and(|c| c.enabled) {
        return Ok(None);
    }
    let res = resolve_frame_fx(cfg, fx_quote, now_ms);
    if res.parity_fallback || res.corrupt_fx_fallback || res.entry_block_reason.is_some() {
        Err(())
    } else {
        Ok(Some(res.scales))
    }
}

/// Zero-DOM single-pass deserialization wire format matching [`PerpFrame`]'s exact fields and
/// `#[serde(deny_unknown_fields)]` semantics while accepting an optional `"fx_quote"` field
/// without allocating an intermediate `serde_json::Value` tree.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PerpFrameWithFxWire {
    now_ms: u64,
    reference: crate::strategy::relative_value::Oracle,
    equity_session: Option<crate::strategy::relative_value::EquitySession>,
    legs: [crate::strategy::relative_value::MarketFrame; 2],
    #[serde(default)]
    fx_quote: Option<FxQuote>,
}

impl PerpFrameWithFxWire {
    #[inline]
    fn into_pair(self) -> (PerpFrame, Option<FxQuote>) {
        (
            PerpFrame {
                now_ms: self.now_ms,
                reference: self.reference,
                equity_session: self.equity_session,
                legs: self.legs,
            },
            self.fx_quote,
        )
    }
}

#[derive(Deserialize)]
struct FramesEnvelopeWire {
    frames: Vec<PerpFrameWithFxWire>,
}

/// Parse one NDJSON tape line into `(PerpFrame, Option<FxQuote>)` in a single zero-DOM pass
/// while preserving `PerpFrame`'s strict `#[serde(deny_unknown_fields)]` validation.
pub(super) fn parse_ndjson_perp_line(trimmed: &str) -> Result<(PerpFrame, Option<FxQuote>)> {
    let wire: PerpFrameWithFxWire = serde_json::from_str(trimmed)?;
    Ok(wire.into_pair())
}

/// Load a `.json` `PaperScenario`/array, `.ndjson` tape, or stdin (`-`) NDJSON stream,
/// preserving optional per-frame `"fx_quote"` while retaining strict `PerpFrame` validation.
pub(super) fn load_json_perp_frames_with_fx(
    path: &Path,
) -> Result<Vec<(PerpFrame, Option<FxQuote>)>> {
    let is_stdin = path == Path::new("-");
    if !is_stdin
        && path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("json"))
    {
        let raw = fs::read_to_string(path)
            .with_context(|| format!("read JSON tape '{}'", path.display()))?;
        let trimmed = raw.trim_start();
        let wires: Vec<PerpFrameWithFxWire> = if trimmed.starts_with('[') {
            serde_json::from_str(trimmed)
                .with_context(|| format!("parse JSON frame array '{}'", path.display()))?
        } else {
            let env: FramesEnvelopeWire = serde_json::from_str(trimmed)
                .with_context(|| format!("parse JSON tape '{}'", path.display()))?;
            env.frames
        };
        return Ok(wires
            .into_iter()
            .map(PerpFrameWithFxWire::into_pair)
            .collect());
    }

    let mut reader: Box<dyn BufRead> = if is_stdin {
        Box::new(BufReader::with_capacity(64 * 1024, std::io::stdin().lock()))
    } else {
        let file =
            File::open(path).with_context(|| format!("open NDJSON tape '{}'", path.display()))?;
        Box::new(BufReader::with_capacity(64 * 1024, file))
    };
    let mut line = String::new();
    let mut line_no = 0_usize;
    let mut seen_non_empty = false;
    let mut out = Vec::new();
    loop {
        line.clear();
        let bytes = reader
            .read_line(&mut line)
            .with_context(|| format!("read line {} of '{}'", line_no + 1, path.display()))?;
        if bytes == 0 {
            break;
        }
        line_no += 1;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let is_first_non_empty = !seen_non_empty;
        seen_non_empty = true;
        if is_first_non_empty && parse_ndjson_pair_header_line(trimmed).is_some() {
            continue;
        }
        let parsed = parse_ndjson_perp_line(trimmed).with_context(|| {
            format!("parse PerpFrame on line {line_no} of '{}'", path.display())
        })?;
        out.push(parsed);
    }
    ensure!(
        !out.is_empty(),
        "NDJSON tape '{}' contains zero frames",
        path.display()
    );
    Ok(out)
}

pub(super) fn effective_valuation_fx(
    cfg: &BasisReplayConfig,
    cur: &ReplayFxResolution,
    last_valid: Option<FxScaleTriple>,
) -> FxScaleTriple {
    if !cfg.cross_stablecoin_fx.is_some_and(|c| c.enabled) {
        FxScaleTriple::PARITY
    } else if !cur.parity_fallback && !cur.corrupt_fx_fallback {
        cur.scales
    } else {
        last_valid.unwrap_or(FxScaleTriple::PARITY)
    }
}

impl same_kernel::SameKernelSession<'_> {
    pub(super) fn fx_enabled(&self) -> bool {
        self.cfg.cross_stablecoin_fx.is_some_and(|c| c.enabled)
    }

    pub(super) fn observe_frame_fx(&mut self, frame: &BasisReplayFrame) -> ReplayFxResolution {
        let res = resolve_frame_fx(self.cfg, frame.fx_quote, frame.now_ms);
        if self.fx_enabled() && !res.parity_fallback && !res.corrupt_fx_fallback {
            self.st.last_valid_fx_scales = Some(res.scales);
        }
        self.st.current_eval_fx_scales = Some(res.scales);
        self.st.current_fx_entry_blocked = res.entry_block_reason.is_some();
        self.st.current_fx_voluntary_exit_blocked = res.block_voluntary_exit;
        self.st.current_valuation_fx_scales = Some(effective_valuation_fx(
            self.cfg,
            &res,
            self.st.last_valid_fx_scales,
        ));
        res
    }

    pub(super) fn primary_mtm_scale(&self) -> Decimal {
        if self.fx_enabled() {
            self.st
                .current_valuation_fx_scales
                .unwrap_or(FxScaleTriple::PARITY)
                .mid
        } else {
            Decimal::ONE
        }
    }

    pub(super) fn order_settle_scale(
        &self,
        leg: SequentialLeg,
        frame: &BasisReplayFrame,
        is_buy: bool,
    ) -> Decimal {
        if matches!(leg, SequentialLeg::Entropy) {
            self.primary_fill_settle_scale(frame, is_buy)
        } else {
            Decimal::ONE
        }
    }

    pub(super) fn primary_fill_settle_scale(
        &self,
        frame: &BasisReplayFrame,
        is_buy: bool,
    ) -> Decimal {
        if !self.fx_enabled() {
            return Decimal::ONE;
        }
        let res = resolve_frame_fx(self.cfg, frame.fx_quote, frame.now_ms);
        effective_valuation_fx(self.cfg, &res, self.st.last_valid_fx_scales)
            .for_primary_side(is_buy)
    }

    pub(super) fn eval_primary_book<'b>(
        &mut self,
        raw_p: &'b NormalizedLegBook,
        res: &mut ReplayFxResolution,
    ) -> Option<std::borrow::Cow<'b, NormalizedLegBook>> {
        if self.fx_enabled()
            && matches!(self.engine.state(), SequentialState::OrphanUnwindActive(_))
            && (res.parity_fallback || res.corrupt_fx_fallback)
        {
            let val_scales = self
                .st
                .current_valuation_fx_scales
                .unwrap_or(FxScaleTriple::PARITY);
            let scaled = if val_scales == FxScaleTriple::PARITY {
                std::borrow::Cow::Borrowed(raw_p)
            } else {
                std::borrow::Cow::Owned(scale_book_prices_sided(raw_p, val_scales).ok()?)
            };
            self.st.current_eval_fx_scales = Some(val_scales);
            return Some(scaled);
        }
        let scaled = scale_replay_primary_book(raw_p, res);
        self.st.current_eval_fx_scales = Some(res.scales);
        Some(scaled)
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn evaluate_books_with_fx(
        &mut self,
        frame: &BasisReplayFrame,
        vis_p: &NormalizedLegBook,
        vis_h: &NormalizedLegBook,
        decision_oracle_px: Option<Decimal>,
        decision_funding_clock: Option<FundingClockSample>,
        fx_res: &mut ReplayFxResolution,
        gate: SequentialEntryGate<'_>,
    ) -> SequentialAction {
        let latched_rot = self.latched_passive_rotation_override.take();
        let Some(eval_p) = self.eval_primary_book(vis_p, fx_res) else {
            return SequentialAction::Hold {
                reason: "orphan_fx_scale_overflow",
            };
        };
        let rot_ov = if frame.now_ms <= self.cfg.window.eval_end_ms {
            self.pending_rotation_exit_override.or(latched_rot)
        } else {
            None
        };
        self.engine.on_books_with_portfolio_gate(
            SequentialBooksInput {
                now_ms: frame.now_ms,
                mono_ns: self.clock.now_monotonic_ns().0,
                entropy_book: &eval_p,
                lighter_book: vis_h,
                daily_loss: &self.daily_loss,
                reference_oracle_px: decision_oracle_px,
            },
            BasisMarketContext {
                funding_clock: decision_funding_clock,
                hedge_rtt_ms: frame.hedge_rtt_ms,
                realized_vol_bps_per_sqrt_s: frame.realized_vol_bps_per_sqrt_s,
                session_regime_override: (!self.cfg.use_dynamic_session_regime)
                    .then_some(frame.regime),
                entry_block_reason: fx_res.entry_block_reason,
                corrupt_fx_fallback: fx_res.corrupt_fx_fallback,
                block_voluntary_exit: fx_res.block_voluntary_exit,
                rotation_exit_override: rot_ov,
                ..BasisMarketContext::default()
            },
            gate,
        )
    }

    pub(super) fn eval_last_visible_primary_for_terminal(
        &mut self,
        frame: &BasisReplayFrame,
    ) -> NormalizedLegBook {
        let raw_vis = self
            .last_visible_primary
            .as_ref()
            .unwrap_or(&frame.primary)
            .clone();
        if !self.fx_enabled() {
            return raw_vis;
        }
        let res = resolve_frame_fx(self.cfg, frame.fx_quote, frame.now_ms);
        let eff_scales = effective_valuation_fx(self.cfg, &res, self.st.last_valid_fx_scales);
        let (scaled, applied) = match scale_book_prices_sided(&raw_vis, eff_scales) {
            Ok(s) => (s, eff_scales),
            Err(_) => (raw_vis, FxScaleTriple::PARITY),
        };
        self.st.current_eval_fx_scales = Some(applied);
        if let Some(old_scales) = self.st.leg1_eval_fx_scales {
            self.engine
                .rebase_pending_leg2_primary_limit_fx(old_scales, applied);
            self.st.leg1_eval_fx_scales = Some(applied);
        }
        scaled
    }

    pub(super) fn unscale_submit_req_if_primary(
        &mut self,
        req: &mut SameKernelSubmitReq,
        frame: &BasisReplayFrame,
    ) -> bool {
        if !self.fx_enabled() {
            return true;
        }
        let cur_eval = self
            .st
            .current_eval_fx_scales
            .unwrap_or(FxScaleTriple::PARITY);
        if matches!(req.kind, SameKernelOrderKind::Leg1 { .. }) {
            self.st.leg1_eval_fx_scales = Some(cur_eval);
        }
        if req.leg != SequentialLeg::Entropy
            || matches!(req.kind, SameKernelOrderKind::Flatten { .. })
        {
            return true;
        }
        let s = if req.time_in_force.is_post_only() {
            // Post-only Buy rests on `eval_p.bid_px` (scaled by `sell_primary`);
            // post-only Sell rests on `eval_p.ask_px` (scaled by `buy_primary`).
            cur_eval.for_primary_side(!req.is_buy)
        } else {
            cur_eval.for_primary_side(req.is_buy)
        };
        let Some(native) =
            unscale_replay_primary_limit(&frame.primary, req.limit_price, s, req.reduce_only)
        else {
            return false;
        };
        req.limit_price = native;
        true
    }

    pub(super) fn reject_unscaled_submit_req(
        &mut self,
        req: SameKernelSubmitReq,
        frame: &BasisReplayFrame,
    ) -> Result<Option<SequentialAction>> {
        self.clock.advance_ns(100_000);
        let mono_ns = self.clock.now_monotonic_ns().0;
        let vis_primary = self.eval_last_visible_primary_for_terminal(frame);
        let vis_hedge = self.last_visible_hedge.as_ref().unwrap_or(&frame.hedge);
        let term_inp = SequentialLegTerminalInput {
            now_ms: frame.now_ms,
            mono_ns,
            client_id: &req.client_id,
            venue_order_id: None,
            filled_qty: Decimal::ZERO,
            avg_fill_px: Decimal::ZERO,
            fee_usd: 0.0,
            status_label: "rejected",
            entropy_book: &vis_primary,
            lighter_book: vis_hedge,
            daily_loss: &self.daily_loss,
        };
        match req.kind {
            SameKernelOrderKind::Leg1 { .. } => Ok(Some(self.engine.on_leg1_terminal(term_inp)?)),
            SameKernelOrderKind::Leg2 { .. } => {
                let next = self.engine.on_leg2_terminal(term_inp)?;
                if matches!(self.engine.state(), SequentialState::OrphanUnwindActive(_)) {
                    self.st.orphan_detected_ms.get_or_insert(frame.now_ms);
                }
                Ok(Some(next))
            }
            SameKernelOrderKind::OrphanUnwind => {
                if let Some(det) = self.st.orphan_detected_ms {
                    self.st.orphan_max_hold_ms = self
                        .st
                        .orphan_max_hold_ms
                        .max(frame.now_ms.saturating_sub(det));
                }
                let next = self.engine.on_orphan_unwind_terminal(term_inp)?;
                if !matches!(self.engine.state(), SequentialState::OrphanUnwindActive(_)) {
                    self.st.orphan_detected_ms = None;
                }
                Ok(Some(next))
            }
            SameKernelOrderKind::EmergencyReduce { .. } | SameKernelOrderKind::Flatten { .. } => {
                self.st.needs_reconcile = true;
                Ok(None)
            }
        }
    }
}

impl ReplayRunner<'_> {
    pub(super) fn fx_enabled(&self) -> bool {
        self.cfg.cross_stablecoin_fx.is_some_and(|c| c.enabled)
    }

    pub(super) fn observe_frame_fx(&mut self, frame: &BasisReplayFrame) -> ReplayFxResolution {
        let res = resolve_frame_fx(self.cfg, frame.fx_quote, frame.now_ms);
        if self.fx_enabled() && !res.parity_fallback && !res.corrupt_fx_fallback {
            self.last_valid_fx_scales = Some(res.scales);
        }
        self.current_eval_fx_scales = res.scales;
        self.current_valuation_fx_scales =
            effective_valuation_fx(self.cfg, &res, self.last_valid_fx_scales);
        res
    }

    pub(super) fn eval_primary_book<'b>(
        &mut self,
        raw_p: &'b NormalizedLegBook,
        res: &mut ReplayFxResolution,
    ) -> std::borrow::Cow<'b, NormalizedLegBook> {
        let scaled = scale_replay_primary_book(raw_p, res);
        self.current_eval_fx_scales = res.scales;
        scaled
    }

    pub(super) fn primary_mtm_scale(&self) -> Decimal {
        if self.fx_enabled() {
            self.current_valuation_fx_scales.mid
        } else {
            Decimal::ONE
        }
    }

    pub(super) fn primary_fill_settle_scale(
        &self,
        frame: &BasisReplayFrame,
        is_buy: bool,
    ) -> Decimal {
        if !self.fx_enabled() {
            return Decimal::ONE;
        }
        let res = resolve_frame_fx(self.cfg, frame.fx_quote, frame.now_ms);
        effective_valuation_fx(self.cfg, &res, self.last_valid_fx_scales).for_primary_side(is_buy)
    }

    pub(super) fn unscale_primary_action_limit(
        &self,
        raw_p: &NormalizedLegBook,
        is_buy: bool,
        limit_price: Decimal,
        is_reduce_only: bool,
    ) -> Option<Decimal> {
        if !self.fx_enabled() {
            return Some(limit_price);
        }
        let s = self.current_eval_fx_scales.for_primary_side(is_buy);
        unscale_replay_primary_limit(raw_p, limit_price, s, is_reduce_only)
    }
}

#[cfg(test)]
#[path = "basis_replay_fx_tests.rs"]
mod fx_tests;
