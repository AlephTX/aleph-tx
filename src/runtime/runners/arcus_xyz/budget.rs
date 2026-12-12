use super::venues::BudgetVenue;
use crate::exchanges::arcus::OrderReceipt as ArcusOrderReceipt;
use crate::exchanges::hyperliquid::ExecutionStatus as HlExecutionStatus;
use crate::execution::{
    DefensiveMode, ExecutionIntentKind, MonotonicNs, PreTradeRiskPipeline, RiskCheckInput,
    RiskVerdict,
};
use crate::order_budget::{
    BudgetDecision, BudgetPool, DEFAULT_SHARED_QUOTA_CAPACITY, LinkedLimitWeightPair,
    MultiBucketOrderBudget, OrderIntentClass, SharedQuotaBacking, VenueOrderBudget,
    looks_like_rate_limit_error,
};
use crate::runtime::live_dispatch::conservative_projected_exposure_usd;
use crate::strategy::arcus_xyz_basis::{
    ArcusSubmitOutcome, ArcusXyzBasisConfig, BasisAction, ImplementationShortfallRecord,
};
use crate::strategy::oneleg::BasisVenue;
use anyhow::Result;
use rust_decimal::Decimal;
use serde_json::json;
use std::collections::VecDeque;
use std::time::Duration;

pub(crate) fn classify_intent(action: &BasisAction) -> Option<OrderIntentClass> {
    match action {
        BasisAction::Hold { .. } | BasisAction::HaltAndFlatten { .. } => None,
        BasisAction::EnterPairIoc { .. } => Some(OrderIntentClass::RiskIncreasingEntry),
        BasisAction::ExitPairIoc { .. } => Some(OrderIntentClass::ReduceOnlyExit),
        BasisAction::HedgeResidualXyz { .. } | BasisAction::EmergencyReduceArcus { .. } => {
            Some(OrderIntentClass::EmergencyHedge)
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DualBudgetOutcome {
    Allow,
    SkipEntry {
        venue: &'static str,
        decision: BudgetDecision,
    },
    HaltRequired {
        venue: &'static str,
    },
}

#[cfg(test)]
pub(crate) fn admit_dual_venue_intent(
    arcus_budget: &mut VenueOrderBudget,
    hl_budget: &mut VenueOrderBudget,
    now_ms: u64,
    class: OrderIntentClass,
) -> DualBudgetOutcome {
    let arc_dec = arcus_budget.admit(now_ms, class, 1);
    let hl_dec = hl_budget.admit(now_ms, class, 1);
    if arc_dec.is_halted() {
        return DualBudgetOutcome::HaltRequired { venue: "arcus" };
    }
    if hl_dec.is_halted() {
        return DualBudgetOutcome::HaltRequired { venue: "hl" };
    }
    if !arc_dec.is_allowed() {
        return DualBudgetOutcome::SkipEntry {
            venue: "arcus",
            decision: arc_dec,
        };
    }
    if !hl_dec.is_allowed() {
        return DualBudgetOutcome::SkipEntry {
            venue: "hl",
            decision: hl_dec,
        };
    }
    DualBudgetOutcome::Allow
}

pub(crate) fn is_arcus_rate_limit(
    res: &Result<ArcusOrderReceipt>,
    outcome: &ArcusSubmitOutcome,
) -> bool {
    let err_matches = res
        .as_ref()
        .err()
        .is_some_and(|err| looks_like_rate_limit_error(&format!("{err:#}")));
    let outcome_matches = match outcome {
        ArcusSubmitOutcome::GatewayRejected { reason, .. }
        | ArcusSubmitOutcome::HardRejected { reason }
        | ArcusSubmitOutcome::Ambiguous { reason } => looks_like_rate_limit_error(reason),
        ArcusSubmitOutcome::GatewayAccepted { .. } => false,
    };
    err_matches || outcome_matches
}

pub(crate) fn is_hl_rate_limit(
    res: &Result<Vec<HlExecutionStatus>>,
    outcome: &HlSubmitOutcomeAdapter<'_>,
) -> bool {
    let err_matches = res
        .as_ref()
        .err()
        .is_some_and(|err| looks_like_rate_limit_error(&format!("{err:#}")));
    let outcome_matches = match outcome.0 {
        crate::strategy::arcus_xyz_basis::HlSubmitOutcome::DefinitiveRejected { reason }
        | crate::strategy::arcus_xyz_basis::HlSubmitOutcome::Ambiguous { reason } => {
            looks_like_rate_limit_error(reason)
        }
        crate::strategy::arcus_xyz_basis::HlSubmitOutcome::FilledAck { .. }
        | crate::strategy::arcus_xyz_basis::HlSubmitOutcome::CanceledAck
        | crate::strategy::arcus_xyz_basis::HlSubmitOutcome::UnexpectedResting { .. } => false,
    };
    err_matches || outcome_matches
}

pub(crate) struct HlSubmitOutcomeAdapter<'a>(
    pub(crate) &'a crate::strategy::arcus_xyz_basis::HlSubmitOutcome,
);

pub(crate) fn build_multi_bucket_order_budget(
    cfg: &ArcusXyzBasisConfig,
) -> Result<MultiBucketOrderBudget> {
    let cap = cfg
        .shared_quota
        .capacity
        .unwrap_or(DEFAULT_SHARED_QUOTA_CAPACITY);
    let mut arcus_budget = VenueOrderBudget::new(cfg.order_budget)?;
    if let Some(ref path) = cfg.shared_quota.arcus_ledger_path {
        arcus_budget = arcus_budget.with_shared_backing(SharedQuotaBacking::open(path, cap)?);
    }
    let mut hl_budget = VenueOrderBudget::new(cfg.order_budget)?;
    if let Some(ref path) = cfg.shared_quota.hl_ledger_path {
        hl_budget = hl_budget.with_shared_backing(SharedQuotaBacking::open(path, cap)?);
    }
    Ok(MultiBucketOrderBudget::new()
        .with_pool("arcus", BudgetPool::SlidingWindow(arcus_budget))
        .with_pool("hl", BudgetPool::SlidingWindow(hl_budget)))
}

pub(crate) fn linked_pairs_for_action(action: &BasisAction) -> Vec<LinkedLimitWeightPair> {
    match action {
        BasisAction::EnterPairIoc { .. } | BasisAction::ExitPairIoc { .. } => vec![
            LinkedLimitWeightPair::unit("arcus"),
            LinkedLimitWeightPair::unit("hl"),
        ],
        BasisAction::EmergencyReduceArcus { .. } => {
            vec![LinkedLimitWeightPair::unit("arcus")]
        }
        BasisAction::HedgeResidualXyz { .. } => {
            vec![LinkedLimitWeightPair::unit("hl")]
        }
        BasisAction::Hold { .. } | BasisAction::HaltAndFlatten { .. } => Vec::new(),
    }
}

pub(crate) fn admit_multi_bucket_intent(
    budget: &mut MultiBucketOrderBudget,
    now_ms: u64,
    class: OrderIntentClass,
    pairs: &[LinkedLimitWeightPair],
) -> DualBudgetOutcome {
    let decision = budget.admit_linked(now_ms, class, pairs);
    if class.is_exempt() {
        return DualBudgetOutcome::Allow;
    }
    for pair in pairs {
        if budget
            .pool(&pair.limit_id)
            .is_some_and(BudgetPool::is_halted)
        {
            let venue = if pair.limit_id == "arcus" {
                "arcus"
            } else {
                "hl"
            };
            return DualBudgetOutcome::HaltRequired { venue };
        }
    }
    if decision.is_halted() {
        return DualBudgetOutcome::HaltRequired { venue: "arcus" };
    }
    if !decision.is_allowed() {
        let mut blocking_venue = "arcus";
        for pair in pairs {
            if let Some(pool) = budget.pool_mut(&pair.limit_id)
                && !pool.admit(now_ms, class, pair.weight).is_allowed()
            {
                blocking_venue = if pair.limit_id == "arcus" {
                    "arcus"
                } else {
                    "hl"
                };
                break;
            }
        }
        return DualBudgetOutcome::SkipEntry {
            venue: blocking_venue,
            decision,
        };
    }
    DualBudgetOutcome::Allow
}

fn budget_pool_id(venue: BudgetVenue) -> &'static str {
    match venue {
        BudgetVenue::Arcus => "arcus",
        BudgetVenue::Hl => "hl",
    }
}

pub(crate) fn record_multi_bucket_rate_limit(
    venue: BudgetVenue,
    source: &'static str,
    now_ms: u64,
    budget: &mut MultiBucketOrderBudget,
) -> bool {
    let halted = budget
        .record_rate_limit(now_ms, budget_pool_id(venue), None)
        .unwrap_or(true);
    eprintln!(
        "{}",
        json!({
            "mode": if halted { "canary_error" } else { "canary_warn" },
            "event": venue.label(),
            "source": source,
            "ms": now_ms,
            "halted": halted,
        })
    );
    halted
}

pub(crate) struct SubmitBudgetUpdate<'a> {
    pub(crate) venue: BudgetVenue,
    pub(crate) source: &'static str,
    pub(crate) now_ms: u64,
    pub(crate) submit_ok: bool,
    pub(crate) rate_limited: bool,
    pub(crate) order_rate_limited_flag: &'a mut bool,
}

pub(crate) fn update_multi_bucket_submit_budget(
    upd: SubmitBudgetUpdate<'_>,
    budget: &mut MultiBucketOrderBudget,
) -> bool {
    if upd.rate_limited {
        *upd.order_rate_limited_flag = true;
        record_multi_bucket_rate_limit(upd.venue, upd.source, upd.now_ms, budget)
    } else {
        if upd.submit_ok {
            *upd.order_rate_limited_flag = false;
            let _ = budget.record_success(budget_pool_id(upd.venue));
        }
        false
    }
}

pub(crate) fn action_to_risk_intent(action: &BasisAction) -> Option<ExecutionIntentKind> {
    match action {
        BasisAction::Hold { .. } | BasisAction::HaltAndFlatten { .. } => None,
        BasisAction::EnterPairIoc { .. } => Some(ExecutionIntentKind::RiskIncreasingEntry),
        BasisAction::ExitPairIoc { .. } => Some(ExecutionIntentKind::ReduceOnlyExit),
        BasisAction::HedgeResidualXyz { .. } | BasisAction::EmergencyReduceArcus { .. } => {
            Some(ExecutionIntentKind::EmergencyHedge)
        }
    }
}

pub(crate) struct PreTradeRiskEvalInput<'a> {
    pub(crate) action: &'a BasisAction,
    pub(crate) inv_arc: Decimal,
    pub(crate) inv_xyz: Decimal,
    pub(crate) ref_px: Decimal,
    pub(crate) since_start: Duration,
    pub(crate) daily_loss_breached: bool,
    pub(crate) dms_valid: bool,
    pub(crate) rate_budget_allowed: bool,
    pub(crate) reduce_only_active: bool,
}

pub(crate) fn evaluate_pretrade_risk_for_action(
    pipeline: &mut PreTradeRiskPipeline,
    input: &PreTradeRiskEvalInput<'_>,
) -> RiskVerdict {
    if input.reduce_only_active {
        pipeline.set_defensive_mode(DefensiveMode::ReduceOnly);
    } else if pipeline.defensive_mode() == DefensiveMode::ReduceOnly {
        pipeline.reset_defensive_mode_if_unfaulted(DefensiveMode::Normal);
    }
    let Some(intent) = action_to_risk_intent(input.action) else {
        return RiskVerdict::Allowed;
    };
    let max_inv = input.inv_arc.abs().max(input.inv_xyz.abs());
    let projected_exposure_usd = match input.action {
        BasisAction::EnterPairIoc {
            qty,
            arcus_limit_px,
            xyz_limit_px,
            ..
        }
        | BasisAction::ExitPairIoc {
            qty,
            arcus_limit_px,
            xyz_limit_px,
            ..
        } => conservative_projected_exposure_usd(
            max_inv,
            *qty,
            (*arcus_limit_px).max(*xyz_limit_px),
            input.ref_px,
        ),
        BasisAction::EmergencyReduceArcus {
            qty, limit_price, ..
        }
        | BasisAction::HedgeResidualXyz {
            qty, limit_price, ..
        } => conservative_projected_exposure_usd(max_inv, *qty, *limit_price, input.ref_px),
        BasisAction::Hold { .. } | BasisAction::HaltAndFlatten { .. } => 0.0,
    };
    pipeline.evaluate(&RiskCheckInput {
        intent,
        monotonic_ns: MonotonicNs(u64::try_from(input.since_start.as_nanos()).unwrap_or(u64::MAX)),
        projected_exposure_usd,
        daily_loss_breached: input.daily_loss_breached,
        dms_valid: input.dms_valid,
        rate_budget_allowed: input.rate_budget_allowed,
    })
}

#[derive(Debug, Clone)]
pub(crate) struct PendingMarkoutRecord {
    pub(crate) record: ImplementationShortfallRecord,
    pub(crate) leg1_is_buy: bool,
    pub(crate) leg1_fill_px: Option<Decimal>,
    pub(crate) leg2_fill_px: Option<Decimal>,
    pub(crate) fill_ms: u64,
}

pub(crate) fn emit_is_record(record: &ImplementationShortfallRecord) {
    println!(
        "{}",
        json!({
            "mode": "cycle_is",
            "event": "implementation_shortfall",
            "shortfall": record,
        })
    );
}

pub(crate) fn flush_due_markouts(
    pending: &mut VecDeque<PendingMarkoutRecord>,
    now_ms: u64,
    arc_mid: Decimal,
    hl_mid: Decimal,
) {
    let mut keep = VecDeque::new();
    while let Some(mut item) = pending.pop_front() {
        let elapsed = now_ms.saturating_sub(item.fill_ms);
        let (l1_mid, l2_mid) = match item.record.leg1_venue {
            BasisVenue::Arcus => (arc_mid, hl_mid),
            BasisVenue::Hyperliquid => (hl_mid, arc_mid),
        };
        if elapsed >= 100 && item.record.markout_100ms_bps.is_none() {
            item.record.record_markout(
                100,
                item.leg1_is_buy,
                item.leg1_fill_px,
                item.leg2_fill_px,
                l1_mid,
                l2_mid,
            );
        }
        if elapsed >= 500 && item.record.markout_500ms_bps.is_none() {
            item.record.record_markout(
                500,
                item.leg1_is_buy,
                item.leg1_fill_px,
                item.leg2_fill_px,
                l1_mid,
                l2_mid,
            );
        }
        if elapsed >= 5_000 {
            if item.record.markout_5000ms_bps.is_none() {
                item.record.record_markout(
                    5_000,
                    item.leg1_is_buy,
                    item.leg1_fill_px,
                    item.leg2_fill_px,
                    l1_mid,
                    l2_mid,
                );
            }
            println!(
                "{}",
                json!({
                    "mode": "cycle_is",
                    "event": "implementation_shortfall_markout",
                    "intent_id": item.record.intent_id,
                    "markout_100ms_bps": item.record.markout_100ms_bps,
                    "markout_500ms_bps": item.record.markout_500ms_bps,
                    "markout_5000ms_bps": item.record.markout_5000ms_bps,
                    "total_shortfall_bps": item.record.total_shortfall_bps,
                })
            );
        } else {
            keep.push_back(item);
        }
    }
    *pending = keep;
}
