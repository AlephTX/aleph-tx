use super::{DstConfig, DstRng};
use crate::risk_pipeline::{
    ExecutionIntentKind, PreTradeRiskPipeline, RiskBlockReason, RiskCheckInput, RiskVerdict,
};
use aleph_domain::{MonotonicNs, VirtualClock};

pub(super) const DAY_MS: u64 = 86_400_000;
const BASE_START_MS: u64 = 1_700_000_000_000;
/// 1.5 seconds before UTC day 19676 (`1_700_006_400_000` ms) so runs >= 150 steps always cross UTC midnight.
pub(super) const DEFAULT_PRE_MIDNIGHT_MS: u64 = 1_700_006_398_500;
const DMS_LEASE_MS: u64 = 1_200;
const DMS_REFRESH_MARGIN_MS: u64 = 300;
const MAX_DAILY_DMS_FIRES: u32 = 2;

#[derive(Debug, Clone, Copy, Default)]
pub(super) struct RolloverStepEffects {
    pub dms_fired: bool,
    pub force_reconcile: bool,
}

#[derive(Debug, Clone)]
pub(super) struct RolloverChaos {
    rng: DstRng,
    current_utc_day: i32,
    utc_day_rollovers: u64,
    dms_armed_until_ms: Option<u64>,
    dms_faulted: bool,
    dms_daily_fires: u32,
    dms_blocks: u64,
    daily_loss_breached: bool,
    daily_loss_blocks: u64,
    ws_rollover_until_ms: u64,
    ws_graceful_rollovers: u64,
    pre_midnight_loss_fired: bool,
}

impl RolloverChaos {
    pub(super) fn init_clock(cfg: &DstConfig) -> (VirtualClock, Option<Self>) {
        let start_ms = cfg.start_unix_ms.unwrap_or(if cfg.cross_day_rollover {
            DEFAULT_PRE_MIDNIGHT_MS
        } else {
            BASE_START_MS
        });
        (
            VirtualClock::new(start_ms),
            cfg.cross_day_rollover
                .then(|| Self::new(cfg.seed, start_ms)),
        )
    }

    pub(super) fn new(seed: u64, start_unix_ms: u64) -> Self {
        Self {
            rng: DstRng::new(seed ^ 0x524f_4c4c_4f56_4552),
            current_utc_day: (start_unix_ms / DAY_MS) as i32,
            utc_day_rollovers: 0,
            dms_armed_until_ms: Some(start_unix_ms.saturating_add(DMS_LEASE_MS)),
            dms_faulted: false,
            dms_daily_fires: 0,
            dms_blocks: 0,
            daily_loss_breached: false,
            daily_loss_blocks: 0,
            ws_rollover_until_ms: 0,
            ws_graceful_rollovers: 0,
            pre_midnight_loss_fired: false,
        }
    }

    pub(super) fn on_step(
        &mut self,
        step: usize,
        total_steps: usize,
        now_ms: u64,
        force_all: bool,
        fault_scale_bps: u64,
    ) -> RolloverStepEffects {
        let mut effects = RolloverStepEffects::default();
        let day = (now_ms / DAY_MS) as i32;
        if day > self.current_utc_day {
            self.utc_day_rollovers += 1;
            self.current_utc_day = day;
            self.dms_daily_fires = 0;
            self.daily_loss_breached = false;
            effects.force_reconcile = true;
        }

        let scale = |bps: u64| bps.saturating_mul(fault_scale_bps) / 10_000;
        let ws_roll = self.rng.bps(scale(250));
        let dms_roll = self.rng.bps(scale(120));
        let forced_env = force_all && total_steps >= 60;

        if ws_roll || (forced_env && (step == 2 || step == total_steps / 2)) {
            self.ws_graceful_rollovers += 1;
            let dur = if forced_env && step == 2 { 100 } else { 200 };
            self.ws_rollover_until_ms = self.ws_rollover_until_ms.max(now_ms.saturating_add(dur));
            effects.force_reconcile = true;
        }

        let force_dms_1 = forced_env && step == 5 && self.dms_daily_fires == 0;
        let force_dms_2 =
            forced_env && step == 8 && self.utc_day_rollovers == 0 && self.dms_daily_fires < 2;
        let force_dms_fallback = forced_env
            && step == (total_steps * 3) / 4
            && self.dms_blocks == 0
            && !self.daily_loss_breached;
        if dms_roll || force_dms_1 || force_dms_2 || force_dms_fallback {
            self.dms_faulted = true;
            self.dms_armed_until_ms = None;
            self.dms_daily_fires = self.dms_daily_fires.saturating_add(1);
            effects.dms_fired = true;
            if force_dms_1 {
                effects.force_reconcile = true;
            }
        } else if self
            .dms_armed_until_ms
            .is_some_and(|exp| now_ms >= exp && !self.dms_faulted)
        {
            // Lease expired without renewal -> exchange fires DMS.
            self.dms_faulted = true;
            self.dms_armed_until_ms = None;
            self.dms_daily_fires = self.dms_daily_fires.saturating_add(1);
            effects.dms_fired = true;
        }

        if forced_env && step == 22 && self.utc_day_rollovers == 0 && !self.pre_midnight_loss_fired
        {
            self.daily_loss_breached = true;
            self.pre_midnight_loss_fired = true;
        }

        if !self.dms_faulted
            && self.dms_daily_fires < MAX_DAILY_DMS_FIRES
            && self
                .dms_armed_until_ms
                .is_some_and(|exp| now_ms.saturating_add(DMS_REFRESH_MARGIN_MS) >= exp)
        {
            self.dms_armed_until_ms = Some(now_ms.saturating_add(DMS_LEASE_MS));
        }

        effects
    }

    pub(super) fn on_reconciled(&mut self, now_ms: u64) {
        if self.dms_daily_fires < MAX_DAILY_DMS_FIRES {
            self.dms_faulted = false;
            self.dms_armed_until_ms = Some(now_ms.saturating_add(DMS_LEASE_MS));
        }
    }

    pub(super) fn dms_valid(&self, now_ms: u64) -> bool {
        !self.dms_faulted
            && self.dms_daily_fires < MAX_DAILY_DMS_FIRES
            && self.dms_armed_until_ms.is_some_and(|exp| now_ms < exp)
    }

    pub(super) fn daily_loss_breached(&self) -> bool {
        self.daily_loss_breached
    }

    pub(super) fn ws_rollover_active(&self, now_ms: u64) -> bool {
        now_ms < self.ws_rollover_until_ms
    }

    pub(super) fn record_dms_block(&mut self) {
        self.dms_blocks += 1;
    }

    pub(super) fn record_daily_loss_block(&mut self) {
        self.daily_loss_blocks += 1;
    }

    pub(super) fn summary(&self) -> [u64; 4] {
        [
            self.utc_day_rollovers,
            self.dms_blocks,
            self.daily_loss_blocks,
            self.ws_graceful_rollovers,
        ]
    }

    pub(super) fn eval_risk(
        rollover: &mut Option<Self>,
        risk: &mut PreTradeRiskPipeline,
        intent: ExecutionIntentKind,
        mono_ns: MonotonicNs,
        now_ms: u64,
        projected_exposure_usd: f64,
        rate_budget_allowed: bool,
    ) -> bool {
        let (dms_valid, daily_loss_breached, ws_rollover) = match rollover.as_ref() {
            Some(r) => (
                r.dms_valid(now_ms),
                r.daily_loss_breached(),
                r.ws_rollover_active(now_ms),
            ),
            None => (true, false, false),
        };
        if !intent.is_exempt() && ws_rollover {
            return false;
        }
        let verdict = risk.evaluate(&RiskCheckInput {
            intent,
            monotonic_ns: mono_ns,
            projected_exposure_usd,
            daily_loss_breached,
            dms_valid,
            rate_budget_allowed,
        });
        if let Some(r) = rollover.as_mut() {
            match verdict {
                RiskVerdict::Blocked(RiskBlockReason::DailyLossBreached) => {
                    r.record_daily_loss_block();
                }
                RiskVerdict::Blocked(RiskBlockReason::DmsInvalid) => r.record_dms_block(),
                _ => {}
            }
        }
        verdict == RiskVerdict::Allowed
    }
}
