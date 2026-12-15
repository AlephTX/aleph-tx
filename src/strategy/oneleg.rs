//! WP3 anti-orphan single-leg recovery guardrails, hedge-leg fee selection,
//! and implementation-shortfall breakdown logging.

use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;
use serde::{Deserialize, Serialize};

/// Venue identifier for two-leg basis execution ordering.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BasisVenue {
    Arcus,
    Hyperliquid,
}

/// Ordered leg plan preferring to keep Arcus off the urgent taker hedge leg.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LegOrderPlan {
    pub first_leg: BasisVenue,
    pub hedge_leg: BasisVenue,
    pub first_leg_is_buy: bool,
    pub hedge_leg_is_buy: bool,
    pub hedge_fee_bps: f64,
    pub avoided_arcus_taker_on_hedge: bool,
    pub rationale: String,
}

/// Choose first-leg vs hedge-leg ordering so the urgent hedge leg prefers avoiding
/// Arcus's 2.25 bp taker fee unless fees reverse that preference.
pub fn select_first_and_hedge_legs(
    direction_arcus_buy: bool,
    arcus_taker_fee_bps: f64,
    hl_taker_fee_bps: f64,
    prefer_avoid_arcus_taker_on_hedge: bool,
) -> LegOrderPlan {
    let hedge_on_hl =
        if prefer_avoid_arcus_taker_on_hedge && hl_taker_fee_bps <= arcus_taker_fee_bps {
            true
        } else {
            hl_taker_fee_bps < arcus_taker_fee_bps
        };
    if hedge_on_hl {
        LegOrderPlan {
            first_leg: BasisVenue::Arcus,
            hedge_leg: BasisVenue::Hyperliquid,
            first_leg_is_buy: direction_arcus_buy,
            hedge_leg_is_buy: !direction_arcus_buy,
            hedge_fee_bps: hl_taker_fee_bps,
            avoided_arcus_taker_on_hedge: true,
            rationale: format!(
                "hedge_on_hl_avoids_arcus_taker(hl={hl_taker_fee_bps:.2}bp<=arc={arcus_taker_fee_bps:.2}bp)"
            ),
        }
    } else {
        LegOrderPlan {
            first_leg: BasisVenue::Hyperliquid,
            hedge_leg: BasisVenue::Arcus,
            first_leg_is_buy: !direction_arcus_buy,
            hedge_leg_is_buy: direction_arcus_buy,
            hedge_fee_bps: arcus_taker_fee_bps,
            avoided_arcus_taker_on_hedge: false,
            rationale: format!(
                "hedge_on_arcus(arc={arcus_taker_fee_bps:.2}bp<hl={hl_taker_fee_bps:.2}bp)"
            ),
        }
    }
}

/// Choose first-leg vs hedge-leg ordering, honoring an explicit slow-leg-first override
/// when configured (e.g. TradeXYZ `~375 ms` first -> Arcus `~15 ms` hedge for zero orphans).
pub fn select_leg_plan_for_config(
    direction_arcus_buy: bool,
    arcus_taker_fee_bps: f64,
    hl_taker_fee_bps: f64,
    cfg: &OneLegRecoveryConfig,
) -> LegOrderPlan {
    match cfg.first_leg_override {
        Some(BasisVenue::Hyperliquid) => LegOrderPlan {
            first_leg: BasisVenue::Hyperliquid,
            hedge_leg: BasisVenue::Arcus,
            first_leg_is_buy: !direction_arcus_buy,
            hedge_leg_is_buy: direction_arcus_buy,
            hedge_fee_bps: arcus_taker_fee_bps,
            avoided_arcus_taker_on_hedge: false,
            rationale: "explicit_first_leg_override(hyperliquid_first_arcus_hedge)".to_owned(),
        },
        Some(BasisVenue::Arcus) => LegOrderPlan {
            first_leg: BasisVenue::Arcus,
            hedge_leg: BasisVenue::Hyperliquid,
            first_leg_is_buy: direction_arcus_buy,
            hedge_leg_is_buy: !direction_arcus_buy,
            hedge_fee_bps: hl_taker_fee_bps,
            avoided_arcus_taker_on_hedge: true,
            rationale: "explicit_first_leg_override(arcus_first_hyperliquid_hedge)".to_owned(),
        },
        None => select_first_and_hedge_legs(
            direction_arcus_buy,
            arcus_taker_fee_bps,
            hl_taker_fee_bps,
            cfg.prefer_avoid_arcus_taker_on_hedge,
        ),
    }
}

/// Configuration for WP3 P&L-bounded single-leg recovery and early adverse-move abort.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct OneLegRecoveryConfig {
    /// Maximum acceptable net loss (bps, after entry+hedge fees) when completing the orphan hedge.
    pub max_recovery_loss_bps: f64,
    /// Adverse price move on the filled first leg's own venue (bps) triggering immediate flatten/abort.
    pub first_leg_adverse_abort_bps: f64,
    /// Extra slippage cushion (bps) used when sending a protective flatten IOC on the first-leg venue.
    pub flatten_slippage_bps: f64,
    /// Maximum elapsed ms since first-leg fill before forcing abort & flatten.
    pub max_recovery_window_ms: i64,
    /// Prefer avoiding Arcus 2.25 bp taker on the hedge leg when choosing sequential leg order.
    pub prefer_avoid_arcus_taker_on_hedge: bool,
    /// Optional explicit first-leg override (`"hyperliquid"` or `"arcus"`) for slow-leg-first sequencing.
    pub first_leg_override: Option<BasisVenue>,
    /// Optional resting wait budget (ms) for Hyperliquid ALO (Post-Only) Leg-1 orders in
    /// `SequentialBounded` mode (`0` keeps legacy HL IOC Leg-1 behavior).
    pub hl_leg1_passive_wait_ms: u64,
    /// When `true` (default) and `hl_leg1_passive_wait_ms > 0`, use HL ALO (Post-Only) for
    /// entries (`reduce_only = false`). Set `false` with `hl_leg1_passive_exit_enabled = true`
    /// to enable Exit-Only HL ALO (keeping instant IOC on entries while earning spread + maker
    /// fees on normal convergence exits).
    pub hl_leg1_passive_entry_enabled: bool,
    /// When `true` and `hl_leg1_passive_wait_ms > 0`, also use HL ALO (Post-Only) for normal
    /// convergence `reduce_only` exits (`exit_pair`). Urgent/time-stop and emergency flattens stay IOC.
    pub hl_leg1_passive_exit_enabled: bool,
    /// Minimum live net edge (bps, against Arcus touch) required to keep a resting HL ALO order
    /// alive before fast-canceling it (`default 0.5 bp`).
    pub hl_leg1_passive_cancel_edge_floor_bps: f64,
    /// When `true`, step HL ALO quotes inside wide HL spreads up to `1 tick` shy of the opposite
    /// HL touch (strictly non-crossing and bounded by Arcus hedge edge) for `#1` queue priority.
    pub hl_leg1_passive_improve_inside_spread: bool,
    /// Optional live crossing exit edge threshold (bps, gross before fees) above which normal
    /// convergence exits bypass HL ALO waiting and cross immediately via IOC to lock in deep
    /// convergence profit and recycle capital (`None` keeps pure ALO waiting).
    pub hl_leg1_passive_exit_ioc_bypass_edge_bps: Option<f64>,
    /// Optional economic profit floor (bps, net after 4-leg roundtrip fees against Leg-2 touch)
    /// for Leg-1 IOC entries. When `Some(min_net_bps)`, dynamically adjusts the Leg-1 IOC limit
    /// to the exact break-even + `min_net_bps` price (capped at 35 bp from touch), capturing
    /// large spikes (`+20..+30 bp`) while refusing sub-floor fills on marginal signals.
    pub leg1_edge_bounded_min_net_bps: Option<f64>,
}

/// Hard safety cap (bps from Leg-1 touch) for dynamic edge-bounded Leg-1 IOC limits.
pub const MAX_EDGE_BOUNDED_LEG1_SLIP_BPS: f64 = 35.0;
/// Maximum adverse slip (bps beyond configured `exit_bp`) allowed on non-timed-out Leg-1 IOC exits
/// when dynamic edge-bounded limits are enabled.
pub const EXIT_EDGE_TOLERANCE_BPS: f64 = 2.0;

impl OneLegRecoveryConfig {
    /// Whether `SequentialBounded` HL-first dispatch should attempt a passive `HlTif::Alo`
    /// quote before falling back/hedging on Arcus.
    #[must_use]
    pub fn use_hl_leg1_passive(&self, reduce_only: bool) -> bool {
        self.hl_leg1_passive_wait_ms > 0
            && if reduce_only {
                self.hl_leg1_passive_exit_enabled
            } else {
                self.hl_leg1_passive_entry_enabled
            }
    }

    /// Whether a deep live crossing exit edge should bypass passive `PostOnly` waiting and cross
    /// immediately via IOC to bank realized convergence profit and recycle capital.
    #[must_use]
    pub fn should_bypass_passive_exit_to_ioc(&self, ioc_exit_edge_bps: Option<f64>) -> bool {
        let Some(threshold) = self
            .hl_leg1_passive_exit_ioc_bypass_edge_bps
            .filter(|v| v.is_finite())
        else {
            return false;
        };
        ioc_exit_edge_bps.is_some_and(|edge| edge.is_finite() && edge >= threshold)
    }

    /// Compute the economic edge-bounded Leg-1 IOC limit price when `leg1_edge_bounded_min_net_bps`
    /// is configured, guaranteeing at least `min_net_bps` net edge against `hedge_touch` while
    /// capping slippage from `leg1_touch` at `MAX_EDGE_BOUNDED_LEG1_SLIP_BPS`.
    #[must_use]
    pub fn edge_bounded_leg1_ioc_limit(
        &self,
        leg1_is_buy: bool,
        leg1_touch: Decimal,
        hedge_touch: Decimal,
        roundtrip_fee_bps: f64,
        fallback_limit: Decimal,
    ) -> Decimal {
        let Some(min_net_bps) = self.leg1_edge_bounded_min_net_bps else {
            return fallback_limit;
        };
        if !min_net_bps.is_finite()
            || !roundtrip_fee_bps.is_finite()
            || leg1_touch <= Decimal::ZERO
            || hedge_touch <= Decimal::ZERO
        {
            return fallback_limit;
        }
        let hurdle = (roundtrip_fee_bps + min_net_bps).max(0.0) / 10_000.0;
        let max_slip = MAX_EDGE_BOUNDED_LEG1_SLIP_BPS / 10_000.0;
        let Some(hurdle_d) = Decimal::from_f64_retain(hurdle) else {
            return fallback_limit;
        };
        let Some(max_slip_d) = Decimal::from_f64_retain(max_slip) else {
            return fallback_limit;
        };
        if leg1_is_buy {
            let econ_ceil = (hedge_touch * (Decimal::ONE - hurdle_d)).max(Decimal::ZERO);
            let slip_ceil = leg1_touch * (Decimal::ONE + max_slip_d);
            let bounded = econ_ceil.min(slip_ceil);
            if bounded > Decimal::ZERO {
                bounded.normalize()
            } else {
                fallback_limit
            }
        } else {
            let econ_floor = hedge_touch * (Decimal::ONE + hurdle_d);
            let slip_floor = (leg1_touch * (Decimal::ONE - max_slip_d)).max(Decimal::ZERO);
            let bounded = econ_floor.max(slip_floor);
            bounded.normalize()
        }
    }

    /// Compute the edge-bounded Leg-1 IOC limit for a **non-timed-out** `exit_pair` order when
    /// `leg1_edge_bounded_min_net_bps` is configured, preventing wide static `slippage_bps` fills
    /// during HL speedbump jumps while never loosening past `fallback_limit`.
    #[must_use]
    pub fn edge_bounded_leg1_exit_ioc_limit(
        &self,
        leg1_is_buy: bool,
        leg1_touch: Decimal,
        hedge_touch: Decimal,
        exit_bp: f64,
        fallback_limit: Decimal,
    ) -> Decimal {
        if self.leg1_edge_bounded_min_net_bps.is_none()
            || !exit_bp.is_finite()
            || leg1_touch <= Decimal::ZERO
            || hedge_touch <= Decimal::ZERO
            || fallback_limit <= Decimal::ZERO
        {
            return fallback_limit;
        }
        let floor_bps = (exit_bp - EXIT_EDGE_TOLERANCE_BPS) / 10_000.0;
        let Some(floor_d) = Decimal::from_f64_retain(floor_bps) else {
            return fallback_limit;
        };
        if leg1_is_buy {
            let econ_ceil = (hedge_touch * (Decimal::ONE - floor_d)).max(Decimal::ZERO);
            let bounded = econ_ceil.min(fallback_limit);
            if bounded > Decimal::ZERO {
                bounded.normalize()
            } else {
                fallback_limit
            }
        } else {
            let econ_floor = (hedge_touch * (Decimal::ONE + floor_d)).max(Decimal::ZERO);
            let bounded = econ_floor.max(fallback_limit);
            if bounded > Decimal::ZERO {
                bounded.normalize()
            } else {
                fallback_limit
            }
        }
    }
}

impl Default for OneLegRecoveryConfig {
    fn default() -> Self {
        Self {
            max_recovery_loss_bps: 3.0,
            first_leg_adverse_abort_bps: 8.0,
            flatten_slippage_bps: 15.0,
            max_recovery_window_ms: 1_500,
            prefer_avoid_arcus_taker_on_hedge: true,
            first_leg_override: None,
            hl_leg1_passive_wait_ms: 0,
            hl_leg1_passive_entry_enabled: true,
            hl_leg1_passive_exit_enabled: false,
            hl_leg1_passive_cancel_edge_floor_bps: 0.5,
            hl_leg1_passive_improve_inside_spread: false,
            hl_leg1_passive_exit_ioc_bypass_edge_bps: None,
            leg1_edge_bounded_min_net_bps: None,
        }
    }
}

/// Decision for recovering or aborting/flattening a single-leg (orphan) fill.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "decision", rename_all = "snake_case")]
pub enum OneLegRecoveryDecision {
    PlaceBoundedHedge {
        hedge_venue: BasisVenue,
        hedge_is_buy: bool,
        hedge_limit_px: Decimal,
        projected_net_bps: f64,
    },
    AbortAndFlattenFirstLeg {
        first_leg_venue: BasisVenue,
        flatten_is_buy: bool,
        flatten_limit_px: Decimal,
        adverse_move_bps: f64,
        projected_hedge_net_bps: f64,
        reason: String,
    },
}

/// Input evidence for evaluating an unmatched first-leg fill.
#[derive(Debug, Clone, Copy)]
pub struct OneLegRecoveryInput {
    pub first_leg_venue: BasisVenue,
    pub first_leg_is_buy: bool,
    pub first_leg_fill_px: Decimal,
    pub first_leg_current_bid: Decimal,
    pub first_leg_current_ask: Decimal,
    pub hedge_venue_touch_px: Decimal,
    pub roundtrip_fee_bps: f64,
    pub elapsed_ms: i64,
}

/// Evaluate whether an unmatched first-leg fill can still be hedged within the P&L bound
/// derived from its actual fill price, or must be aborted & flattened on the first-leg venue.
pub fn evaluate_oneleg_recovery(
    cfg: &OneLegRecoveryConfig,
    input: &OneLegRecoveryInput,
) -> OneLegRecoveryDecision {
    let hedge_venue = match input.first_leg_venue {
        BasisVenue::Arcus => BasisVenue::Hyperliquid,
        BasisVenue::Hyperliquid => BasisVenue::Arcus,
    };
    let fill_f64 = input.first_leg_fill_px.to_f64().unwrap_or(0.0);
    let first_current_mark = if input.first_leg_is_buy {
        input.first_leg_current_bid
    } else {
        input.first_leg_current_ask
    };
    let mark_f64 = first_current_mark.to_f64().unwrap_or(fill_f64);
    let touch_f64 = input.hedge_venue_touch_px.to_f64().unwrap_or(0.0);

    let adverse_move_bps = if fill_f64 > 0.0 && mark_f64 > 0.0 {
        if input.first_leg_is_buy {
            ((fill_f64 - mark_f64) / fill_f64) * 10_000.0
        } else {
            ((mark_f64 - fill_f64) / fill_f64) * 10_000.0
        }
    } else {
        f64::INFINITY
    };

    // If first leg is BUY, hedge leg is SELL; net bps = (hedge - fill) / fill * 10000 - roundtrip_fee.
    // Bounded hedge requires hedge >= fill * (1 + (roundtrip_fee - max_loss)/10000).
    let projected_hedge_net_bps = if fill_f64 > 0.0 && touch_f64 > 0.0 {
        let gross_bps = if input.first_leg_is_buy {
            ((touch_f64 - fill_f64) / fill_f64) * 10_000.0
        } else {
            ((fill_f64 - touch_f64) / fill_f64) * 10_000.0
        };
        gross_bps - input.roundtrip_fee_bps
    } else {
        f64::NEG_INFINITY
    };

    let flatten_slip = cfg.flatten_slippage_bps.max(0.0) / 10_000.0;
    let flatten_mult = if input.first_leg_is_buy {
        Decimal::from_f64_retain(1.0 - flatten_slip).unwrap_or(Decimal::ONE)
    } else {
        Decimal::from_f64_retain(1.0 + flatten_slip).unwrap_or(Decimal::ONE)
    };
    let flatten_limit_px = (first_current_mark * flatten_mult).max(Decimal::ZERO);

    let abort_reason = if input.elapsed_ms > cfg.max_recovery_window_ms {
        Some("oneleg_recovery_window_expired")
    } else if adverse_move_bps >= cfg.first_leg_adverse_abort_bps {
        Some("first_leg_adverse_move_exceeded")
    } else if touch_f64 <= 0.0 {
        Some("hedge_touch_unavailable")
    } else if projected_hedge_net_bps < -cfg.max_recovery_loss_bps {
        Some("hedge_outside_pnl_recovery_bound")
    } else {
        None
    };

    if let Some(reason) = abort_reason {
        return OneLegRecoveryDecision::AbortAndFlattenFirstLeg {
            first_leg_venue: input.first_leg_venue,
            flatten_is_buy: !input.first_leg_is_buy,
            flatten_limit_px,
            adverse_move_bps,
            projected_hedge_net_bps,
            reason: reason.to_string(),
        };
    }

    let bound_shift = (input.roundtrip_fee_bps - cfg.max_recovery_loss_bps) / 10_000.0;
    let shift_dec = Decimal::new((bound_shift * 1e8).round() as i64, 8);
    let hedge_limit_mult = if input.first_leg_is_buy {
        (Decimal::ONE + shift_dec).max(Decimal::new(1, 4))
    } else {
        (Decimal::ONE - shift_dec).max(Decimal::new(1, 4))
    };
    let hedge_limit_px = (input.first_leg_fill_px * hedge_limit_mult).normalize();

    OneLegRecoveryDecision::PlaceBoundedHedge {
        hedge_venue,
        hedge_is_buy: !input.first_leg_is_buy,
        hedge_limit_px,
        projected_net_bps: projected_hedge_net_bps,
    }
}

/// Terminal outcome of an orphan leg recovery or flatten cycle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OrphanOutcome {
    RecoveredWithinBound,
    AbortedAndFlattened,
    UnhedgedExposureRemaining,
}

/// Implementation-shortfall attribution breakdown for orphan legs.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OrphanImplementationShortfall {
    pub intent_id: String,
    pub first_leg_venue: BasisVenue,
    pub recovery_venue: BasisVenue,
    pub qty: Decimal,
    pub expected_paired_edge_bps: f64,
    pub first_leg_slippage_bps: f64,
    pub adverse_drift_bps: f64,
    pub hedge_or_flatten_slippage_bps: f64,
    pub fees_paid_bps: f64,
    pub total_shortfall_bps: f64,
    pub shortfall_usd: f64,
    pub outcome: OrphanOutcome,
}

/// Inputs for computing [`OrphanImplementationShortfall`].
#[derive(Debug, Clone, Copy)]
pub struct OrphanShortfallInput<'a> {
    pub intent_id: &'a str,
    pub first_leg_venue: BasisVenue,
    pub recovery_venue: BasisVenue,
    pub first_leg_is_buy: bool,
    pub qty: Decimal,
    pub decision_first_px: Decimal,
    pub actual_first_fill_px: Decimal,
    pub decision_hedge_px: Decimal,
    pub actual_recovery_px: Decimal,
    pub expected_paired_edge_bps: f64,
    pub fees_paid_bps: f64,
    pub outcome: OrphanOutcome,
}

impl OrphanImplementationShortfall {
    pub fn compute(inp: OrphanShortfallInput<'_>) -> Self {
        let OrphanShortfallInput {
            intent_id,
            first_leg_venue,
            recovery_venue,
            first_leg_is_buy,
            qty,
            decision_first_px,
            actual_first_fill_px,
            decision_hedge_px,
            actual_recovery_px,
            expected_paired_edge_bps,
            fees_paid_bps,
            outcome,
        } = inp;
        let df = decision_first_px.to_f64().unwrap_or(0.0);
        let af = actual_first_fill_px.to_f64().unwrap_or(df);
        let dh = decision_hedge_px.to_f64().unwrap_or(df);
        let ar = actual_recovery_px.to_f64().unwrap_or(dh);
        let sign = if first_leg_is_buy { 1.0 } else { -1.0 };

        let first_leg_slippage_bps = if df > 0.0 {
            sign * ((af - df) / df) * 10_000.0
        } else {
            0.0
        };
        let (adverse_drift_bps, hedge_or_flatten_slippage_bps) = match outcome {
            OrphanOutcome::RecoveredWithinBound => {
                // Recovery leg runs opposite to first leg; worse price means positive shortfall.
                let recovery_slip = if dh > 0.0 {
                    sign * ((dh - ar) / dh) * 10_000.0
                } else {
                    0.0
                };
                (0.0, recovery_slip)
            }
            OrphanOutcome::AbortedAndFlattened | OrphanOutcome::UnhedgedExposureRemaining => {
                // Flatten runs on first venue against the entry price.
                let drift = if af > 0.0 {
                    sign * ((af - ar) / af) * 10_000.0
                } else {
                    0.0
                };
                (drift, 0.0)
            }
        };
        let realized_net_bps = match outcome {
            OrphanOutcome::RecoveredWithinBound if af > 0.0 => {
                sign * ((ar - af) / af) * 10_000.0 - fees_paid_bps
            }
            OrphanOutcome::AbortedAndFlattened if af > 0.0 => {
                sign * ((ar - af) / af) * 10_000.0 - fees_paid_bps
            }
            _ => -fees_paid_bps,
        };
        let total_shortfall_bps = expected_paired_edge_bps - realized_net_bps;
        let notional_usd = qty.to_f64().unwrap_or(0.0) * af.max(df);
        let shortfall_usd = notional_usd * (total_shortfall_bps / 10_000.0);

        Self {
            intent_id: intent_id.to_owned(),
            first_leg_venue,
            recovery_venue,
            qty,
            expected_paired_edge_bps,
            first_leg_slippage_bps,
            adverse_drift_bps,
            hedge_or_flatten_slippage_bps,
            fees_paid_bps,
            total_shortfall_bps,
            shortfall_usd,
            outcome,
        }
    }

    pub fn to_log_json(&self) -> String {
        serde_json::to_string(self).unwrap_or_else(|_| {
            format!(
                "{{\"intent_id\":\"{}\",\"total_shortfall_bps\":{:.4}}}",
                self.intent_id, self.total_shortfall_bps
            )
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(s: &str) -> Decimal {
        s.parse().unwrap()
    }

    #[test]
    fn select_legs_prefers_avoiding_arcus_taker_on_hedge() {
        let plan = select_first_and_hedge_legs(true, 2.25, 0.90, true);
        assert_eq!(plan.first_leg, BasisVenue::Arcus);
        assert_eq!(plan.hedge_leg, BasisVenue::Hyperliquid);
        assert!(plan.avoided_arcus_taker_on_hedge);
        assert!((plan.hedge_fee_bps - 0.90).abs() < 1e-9);
    }

    #[test]
    fn oneleg_recovery_places_bounded_hedge_or_aborts_on_adverse_move() {
        let cfg = OneLegRecoveryConfig {
            max_recovery_loss_bps: 3.0,
            first_leg_adverse_abort_bps: 8.0,
            flatten_slippage_bps: 15.0,
            max_recovery_window_ms: 1_500,
            prefer_avoid_arcus_taker_on_hedge: true,
            first_leg_override: None,
            ..Default::default()
        };
        // Arcus bought at 100.00; HL bid is 100.04 (+4 bp gross vs 3.15 bp fees -> +0.85 bp net)
        let bounded = evaluate_oneleg_recovery(
            &cfg,
            &OneLegRecoveryInput {
                first_leg_venue: BasisVenue::Arcus,
                first_leg_is_buy: true,
                first_leg_fill_px: d("100.00"),
                first_leg_current_bid: d("99.98"),
                first_leg_current_ask: d("100.00"),
                hedge_venue_touch_px: d("100.04"),
                roundtrip_fee_bps: 3.15,
                elapsed_ms: 120,
            },
        );
        match bounded {
            OneLegRecoveryDecision::PlaceBoundedHedge {
                hedge_venue,
                hedge_is_buy,
                hedge_limit_px,
                projected_net_bps,
            } => {
                assert_eq!(hedge_venue, BasisVenue::Hyperliquid);
                assert!(!hedge_is_buy);
                // 100.00 * (1 + (3.15 - 3.0)/10000) = 100.0015
                assert_eq!(hedge_limit_px, d("100.0015"));
                assert!(projected_net_bps > 0.0);
            }
            other => panic!("expected PlaceBoundedHedge, got {other:?}"),
        }

        // First leg moved adversely by 10 bp (100.00 -> 99.90) -> immediate abort & flatten!
        let aborted = evaluate_oneleg_recovery(
            &cfg,
            &OneLegRecoveryInput {
                first_leg_venue: BasisVenue::Arcus,
                first_leg_is_buy: true,
                first_leg_fill_px: d("100.00"),
                first_leg_current_bid: d("99.90"),
                first_leg_current_ask: d("99.92"),
                hedge_venue_touch_px: d("100.04"),
                roundtrip_fee_bps: 3.15,
                elapsed_ms: 200,
            },
        );
        match aborted {
            OneLegRecoveryDecision::AbortAndFlattenFirstLeg {
                flatten_is_buy,
                reason,
                adverse_move_bps,
                ..
            } => {
                assert!(!flatten_is_buy);
                assert_eq!(reason, "first_leg_adverse_move_exceeded");
                assert!(adverse_move_bps >= 8.0);
            }
            other => panic!("expected AbortAndFlattenFirstLeg, got {other:?}"),
        }
    }

    #[test]
    fn implementation_shortfall_accounts_slippage_drift_and_fees() {
        let report = OrphanImplementationShortfall::compute(OrphanShortfallInput {
            intent_id: "pair-1",
            first_leg_venue: BasisVenue::Arcus,
            recovery_venue: BasisVenue::Arcus,
            first_leg_is_buy: true,
            qty: d("2.0"),
            decision_first_px: d("100.00"),
            actual_first_fill_px: d("100.02"),
            decision_hedge_px: d("100.08"),
            actual_recovery_px: d("99.90"),
            expected_paired_edge_bps: 4.85,
            fees_paid_bps: 4.50,
            outcome: OrphanOutcome::AbortedAndFlattened,
        });
        assert!(report.first_leg_slippage_bps > 1.9);
        assert!(report.adverse_drift_bps > 11.5);
        assert!(report.total_shortfall_bps > 20.0);
        assert!(report.shortfall_usd > 0.4);
        assert!(report.to_log_json().contains("aborted_and_flattened"));
    }

    #[test]
    fn explicit_first_leg_override_routes_slow_hyperliquid_leg_first() {
        let mut cfg = OneLegRecoveryConfig::default();
        let default_plan = select_leg_plan_for_config(true, 2.25, 0.90, &cfg);
        assert_eq!(default_plan.first_leg, BasisVenue::Arcus);
        assert_eq!(default_plan.hedge_leg, BasisVenue::Hyperliquid);

        cfg.first_leg_override = Some(BasisVenue::Hyperliquid);
        let hl_first = select_leg_plan_for_config(true, 2.25, 0.90, &cfg);
        assert_eq!(hl_first.first_leg, BasisVenue::Hyperliquid);
        assert_eq!(hl_first.hedge_leg, BasisVenue::Arcus);
        assert!(!hl_first.first_leg_is_buy);
        assert!(hl_first.hedge_leg_is_buy);
        assert!((hl_first.hedge_fee_bps - 2.25).abs() < 1e-12);
    }

    #[test]
    fn edge_bounded_leg1_ioc_limit_widens_on_large_spike_and_protects_small_edge() {
        let cfg = OneLegRecoveryConfig {
            leg1_edge_bounded_min_net_bps: Some(2.0),
            ..Default::default()
        };
        // Sell HL on +27 bp spike (Arcus ask = 230.00, HL bid = 230.622, 6.30 bp roundtrip fees).
        let sell_spike =
            cfg.edge_bounded_leg1_ioc_limit(false, d("230.622"), d("230.00"), 6.30, d("230.391"));
        assert!(sell_spike < d("230.25") && sell_spike >= d("230.19"));

        // Sell HL on smaller +14 bp edge: tighter than static 10 bp so net profit >= +2.0 bp.
        let sell_small =
            cfg.edge_bounded_leg1_ioc_limit(false, d("230.322"), d("230.00"), 6.30, d("230.091"));
        assert!(sell_small >= d("230.19") && sell_small > d("230.091"));

        // Buy HL on +27 bp spike (HL ask = 230.00, Arcus bid = 230.622): sweeps up to ~230.43.
        let buy_spike =
            cfg.edge_bounded_leg1_ioc_limit(true, d("230.00"), d("230.622"), 6.30, d("230.23"));
        assert!(buy_spike > d("230.40") && buy_spike <= d("230.44"));

        // Huge +80 bp spike is clamped at MAX_EDGE_BOUNDED_LEG1_SLIP_BPS (35 bp from touch).
        let sell_clamped =
            cfg.edge_bounded_leg1_ioc_limit(false, d("231.84"), d("230.00"), 6.30, d("231.60"));
        let expected_cap = d("231.84") * (Decimal::ONE - d("0.0035"));
        assert!((sell_clamped - expected_cap).abs() < d("0.001"));

        // Narrowed spread below hurdle MUST keep non-crossing economic bound instead of falling
        // back to the more aggressive static IOC limit (buy <= econ_ceil, sell >= econ_floor).
        let buy_narrow =
            cfg.edge_bounded_leg1_ioc_limit(true, d("230.00"), d("230.12"), 6.30, d("230.25"));
        assert!(
            buy_narrow < d("230.00") && buy_narrow < d("230.25"),
            "buy narrowed spread must stay below touch ({buy_narrow})"
        );
        let sell_narrow =
            cfg.edge_bounded_leg1_ioc_limit(false, d("230.05"), d("230.00"), 6.30, d("229.80"));
        assert!(
            sell_narrow > d("230.05") && sell_narrow > d("229.80"),
            "sell narrowed spread must stay above touch ({sell_narrow})"
        );
    }

    #[test]
    fn edge_bounded_leg1_exit_ioc_limit_caps_adverse_exit_slippage() {
        let cfg = OneLegRecoveryConfig {
            leg1_edge_bounded_min_net_bps: Some(2.0),
            ..Default::default()
        };
        // Live NBIS 19:02:04Z case: HL ask=86.370, Arcus bid=86.390, static 12 bp limit=86.473.
        // Non-timed-out exit caps buy at arc_bid * (1 + 2bp) = 86.407278 instead of 86.473!
        let buy_exit =
            cfg.edge_bounded_leg1_exit_ioc_limit(true, d("86.370"), d("86.390"), 0.0, d("86.473"));
        assert!(
            buy_exit > d("86.40") && buy_exit < d("86.41"),
            "expected bounded buy exit ~86.407, got {buy_exit}"
        );
        // Never loosens past static fallback_limit when exit edge is already huge (+20 bp).
        let buy_wide =
            cfg.edge_bounded_leg1_exit_ioc_limit(true, d("100.00"), d("100.20"), 0.0, d("100.12"));
        assert_eq!(buy_wide, d("100.12"));

        // Sell HL exit (closing Arcus short / HL long): Arcus ask=100.00, HL bid=100.02,
        // static 12 bp limit=99.90 -> floored at 100.00 * (1 - 2bp) = 99.98!
        let sell_exit =
            cfg.edge_bounded_leg1_exit_ioc_limit(false, d("100.02"), d("100.00"), 0.0, d("99.90"));
        assert!(
            (sell_exit - d("99.98")).abs() < d("0.0001"),
            "expected bounded sell exit ~99.98, got {sell_exit}"
        );

        // Disabled when `leg1_edge_bounded_min_net_bps` is None -> returns fallback unchanged.
        let disabled = OneLegRecoveryConfig::default();
        assert_eq!(
            disabled.edge_bounded_leg1_exit_ioc_limit(
                true,
                d("86.370"),
                d("86.390"),
                0.0,
                d("86.473")
            ),
            d("86.473")
        );
    }

    #[test]
    fn hl_leg1_passive_supports_exit_only_and_backward_compatible_defaults() {
        // Legacy JSON omitting `hl_leg1_passive_entry_enabled` keeps entries enabled when wait_ms > 0.
        let legacy: OneLegRecoveryConfig =
            serde_json::from_str(r#"{"hl_leg1_passive_wait_ms": 1200}"#).unwrap();
        assert!(legacy.hl_leg1_passive_entry_enabled);
        assert!(legacy.use_hl_leg1_passive(false));
        assert!(!legacy.use_hl_leg1_passive(true));

        // Exit-only mode: IOC entries, ALO normal exits.
        let exit_only = OneLegRecoveryConfig {
            hl_leg1_passive_wait_ms: 1200,
            hl_leg1_passive_entry_enabled: false,
            hl_leg1_passive_exit_enabled: true,
            ..Default::default()
        };
        assert!(!exit_only.use_hl_leg1_passive(false));
        assert!(exit_only.use_hl_leg1_passive(true));

        // Disabled when wait_ms == 0 regardless of booleans.
        let off = OneLegRecoveryConfig {
            hl_leg1_passive_wait_ms: 0,
            hl_leg1_passive_entry_enabled: true,
            hl_leg1_passive_exit_enabled: true,
            ..Default::default()
        };
        assert!(!off.use_hl_leg1_passive(false));
        assert!(!off.use_hl_leg1_passive(true));
        assert!(!off.should_bypass_passive_exit_to_ioc(Some(10.0)));
        let bypass = OneLegRecoveryConfig {
            hl_leg1_passive_exit_ioc_bypass_edge_bps: Some(2.5),
            ..Default::default()
        };
        assert!(!bypass.should_bypass_passive_exit_to_ioc(Some(2.49)));
        assert!(bypass.should_bypass_passive_exit_to_ioc(Some(2.5)));
        assert!(bypass.should_bypass_passive_exit_to_ioc(Some(3.5)));
        assert!(!bypass.should_bypass_passive_exit_to_ioc(Some(f64::NAN)));
        assert!(!bypass.should_bypass_passive_exit_to_ioc(None));
    }
}
