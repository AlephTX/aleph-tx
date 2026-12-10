use super::*;
use crate::strategy::lead_lag_taker::LeadLagExitMode;

/// Target-venue execution assumptions for a passive Track 01 shadow exit.
#[derive(Debug, Clone, Copy, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Track01PassiveExitConfig {
    /// Time from shadow order request to modeled venue admission.
    pub maker_delay_ms: u64,
    /// Time from shadow cancel request to modeled venue effectiveness.
    pub cancel_delay_ms: u64,
    /// Fee on maker-filled notional in basis points. A negative value is a rebate.
    pub maker_fee_bps: f64,
}

/// Passive exit execution diagnostics for one arm.
///
/// Receipt-clock BBO replay approximates arrival and requires a subsequent strict
/// trade-through. A fresh quote first observed after cancel effectiveness cannot
/// backfill an exit. Venue event ordering and queue position are unavailable.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize)]
pub struct Track01PassiveExitReport {
    /// Model identifier for the timing and fill evidence used in this report.
    pub fill_model: &'static str,
    pub requests: u64,
    pub admitted: u64,
    pub rejected_marketable: u64,
    pub cancels: u64,
    pub fill_events: u64,
    pub cancel_in_flight_fill_events: u64,
    pub maker_filled_notional_usd: f64,
    pub maker_fees_usd: f64,
}

impl Track01ShadowConfig {
    /// Validate capital, loss limits, allowlist membership, unique symbol IDs, and arm strategies.
    pub fn validate(&self) -> Result<()> {
        if let Some(window) = self.replay_window {
            ensure!(
                window.decision_end_ms > 0 && window.drain_end_ms > window.decision_end_ms,
                "Track 01 replay requires 0 < decision_end_ms < drain_end_ms"
            );
        }
        if let Some(ref defense_cfg) = self.defense {
            defense_cfg.validate()?;
        }
        ensure!(
            self.capital_usd.is_finite() && self.capital_usd > 0.0,
            "capital_usd must be finite and > 0"
        );
        ensure!(
            self.daily_loss_limit_pct.is_finite()
                && self.daily_loss_limit_pct > 0.0
                && self.daily_loss_limit_pct < 1.0,
            "daily_loss_limit_pct must be finite and in (0, 1)"
        );
        ensure!(
            !self.allowlisted_symbols.is_empty(),
            "allowlisted_symbols must be non-empty"
        );
        for sym in &self.allowlisted_symbols {
            ensure!(
                !sym.trim().is_empty(),
                "allowlisted_symbols must not contain blank entries"
            );
        }
        ensure!(!self.arms.is_empty(), "arms must be non-empty");

        let mut seen_symbol_ids = HashSet::with_capacity(self.arms.len());
        for arm in &self.arms {
            ensure!(
                !arm.symbol.trim().is_empty(),
                "arm.symbol must be non-empty"
            );
            ensure!(
                self.allowlisted_symbols.iter().any(|s| s == &arm.symbol),
                "arm symbol '{}' is not in allowlisted_symbols",
                arm.symbol
            );
            ensure!(
                seen_symbol_ids.insert(arm.symbol_id),
                "duplicate arm symbol_id {}",
                arm.symbol_id
            );
            ensure!(
                arm.ref_exchange_id != arm.tgt_exchange_id,
                "arm '{}' ref_exchange_id and tgt_exchange_id must differ",
                arm.symbol
            );
            if let Some(confirm_id) = arm.confirm_ref_exchange_id {
                ensure!(
                    confirm_id != arm.tgt_exchange_id && confirm_id != arm.ref_exchange_id,
                    "arm '{}' confirm_ref_exchange_id must differ from ref_exchange_id and tgt_exchange_id",
                    arm.symbol
                );
            }
            ensure!(
                arm.clip_usd.is_finite() && arm.clip_usd > 0.0,
                "arm '{}' clip_usd must be finite and > 0",
                arm.symbol
            );
            ensure!(
                arm.max_l1_depth_fraction.is_finite()
                    && arm.max_l1_depth_fraction > 0.0
                    && arm.max_l1_depth_fraction <= 1.0,
                "arm '{}' max_l1_depth_fraction must be in (0, 1]",
                arm.symbol
            );
            ensure!(
                arm.taker_fee_bps.is_finite() && arm.taker_fee_bps >= 0.0,
                "arm '{}' taker_fee_bps must be finite and >= 0",
                arm.symbol
            );
            if matches!(
                arm.strategy.exit_mode,
                LeadLagExitMode::PassiveTouchThenTaker { .. }
            ) {
                ensure!(
                    arm.passive_exit
                        .is_some_and(|passive| passive.maker_fee_bps.is_finite()),
                    "arm '{}' passive exit requires explicit maker/cancel delays and a finite maker fee",
                    arm.symbol
                );
            }
            arm.strategy.validate()?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub(super) struct Track01BookConsumption {
    recv_ms: u64,
    bid_bits: u64,
    ask_bits: u64,
    bid_sz_bits: u64,
    ask_sz_bits: u64,
    bid_consumed_qty: f64,
    ask_consumed_qty: f64,
}

impl Track01BookConsumption {
    fn sync_snapshot(&mut self, touch: LeadLagTouch, bid_sz: f64, ask_sz: f64) {
        let sig = (
            touch.recv_ms,
            touch.bid.to_bits(),
            touch.ask.to_bits(),
            bid_sz.to_bits(),
            ask_sz.to_bits(),
        );
        let cur = (
            self.recv_ms,
            self.bid_bits,
            self.ask_bits,
            self.bid_sz_bits,
            self.ask_sz_bits,
        );
        if sig != cur {
            (
                self.recv_ms,
                self.bid_bits,
                self.ask_bits,
                self.bid_sz_bits,
                self.ask_sz_bits,
            ) = sig;
            self.bid_consumed_qty = 0.0;
            self.ask_consumed_qty = 0.0;
        }
    }

    pub(super) fn available_qty(
        &mut self,
        touch: LeadLagTouch,
        bid_sz: f64,
        ask_sz: f64,
        buy_aggressor: bool,
        max_frac: f64,
    ) -> f64 {
        self.sync_snapshot(touch, bid_sz, ask_sz);
        let (raw_sz, consumed) = if buy_aggressor {
            (ask_sz, self.ask_consumed_qty)
        } else {
            (bid_sz, self.bid_consumed_qty)
        };
        if !(raw_sz.is_finite() && raw_sz > 0.0 && max_frac.is_finite() && max_frac > 0.0) {
            return 0.0;
        }
        (max_frac * raw_sz - consumed).max(0.0)
    }

    pub(super) fn consume(
        &mut self,
        touch: LeadLagTouch,
        bid_sz: f64,
        ask_sz: f64,
        buy_aggressor: bool,
        qty: f64,
    ) {
        self.sync_snapshot(touch, bid_sz, ask_sz);
        if !(qty.is_finite() && qty > 0.0) {
            return;
        }
        if buy_aggressor {
            self.ask_consumed_qty += qty;
        } else {
            self.bid_consumed_qty += qty;
        }
    }
}
