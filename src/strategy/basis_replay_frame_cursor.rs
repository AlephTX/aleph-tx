use super::*;

/// Keep once-published cash evidence across untradable frames until the next
/// paired update. Market-data outages must not manufacture execution events.
pub(super) struct PerpFrameCursor {
    previous_ms: u64,
    window: std::ops::RangeInclusive<u64>,
    settlements: [Vec<funding::LegSettledFunding>; 2],
}

impl PerpFrameCursor {
    pub(super) fn new(start: u64, end: u64) -> Self {
        Self {
            previous_ms: 0,
            window: start..=end,
            settlements: Default::default(),
        }
    }

    pub(super) fn observe(
        &mut self,
        frame: &PerpFrame,
        idx: usize,
        primary_leg: usize,
        currencies: [&str; 2],
    ) -> Result<bool> {
        ensure!(
            frame.now_ms > self.previous_ms,
            "frame {idx}: zero or non-increasing timestamp"
        );
        self.previous_ms = frame.now_ms;
        if !self.window.contains(&frame.now_ms) {
            if frame.now_ms > *self.window.end() {
                self.require_delivered()?;
            }
            return Ok(false);
        }
        let observed =
            same_kernel_helpers::build_leg_settled_funding(frame, primary_leg, currencies);
        for (pending, current) in self.settlements.iter_mut().zip(observed) {
            pending.extend(current);
        }
        Ok(true)
    }

    pub(super) fn take_settlements(&mut self) -> [Vec<funding::LegSettledFunding>; 2] {
        std::mem::take(&mut self.settlements)
    }

    pub(super) fn require_delivered(&self) -> Result<()> {
        ensure!(
            self.settlements.iter().all(Vec::is_empty),
            "funding evidence has no subsequent tradable paired frame within the replay window"
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::strategy::relative_value::{PaperScenario, WitnessedSettlement};

    fn gap_frames() -> Vec<PerpFrame> {
        let scenario: PaperScenario =
            serde_json::from_str(include_str!("../../examples/crypto_funding_paper.json")).unwrap();
        let mut frames = scenario.frames[6..=8].to_vec();
        let payment = frames[1].legs[1].settled.pop().unwrap();
        frames[1].legs[1]
            .witnessed_settlements
            .push(WitnessedSettlement {
                at_ms: payment.at_ms,
                exchange_time_ms: payment.at_ms,
                available_at_ms: None,
                rate: payment.rate,
                long_cash_low_per_base: Decimal::from(-3),
                long_cash_high_per_base: Decimal::from(-2),
            });
        frames[1].legs[0].book.tradable = false;
        frames
    }

    #[test]
    fn untradable_funding_frame_delivers_only_on_next_paired_update_in_both_readers() {
        let frames = gap_frames();
        let at = frames[1].now_ms;
        let recovery = frames[2].now_ms;
        let cfg = parity_base_config(frames[0].now_ms, recovery);
        let path =
            std::env::temp_dir().join(format!("aleph-funding-gap-{}.ndjson", uuid::Uuid::new_v4()));
        let rows: Vec<_> = frames
            .iter()
            .map(|frame| serde_json::to_string(frame).unwrap())
            .collect();
        fs::write(&path, rows.join("\n")).unwrap();
        let mut stream =
            BasisTapeStream::open(&path, &cfg, ["UNKNOWN".to_owned(), "UNKNOWN".to_owned()])
                .unwrap();
        fs::remove_file(&path).unwrap();
        let mut streamed = Vec::new();
        while let Some(frame) = stream.next_frame().unwrap() {
            streamed.push(frame);
        }
        let memory = basis_frames_from_perp_frames(
            &frames,
            0,
            Decimal::ONE,
            Decimal::ONE,
            SessionRegime::OffHours,
        )
        .unwrap();
        for paired in [memory, streamed] {
            assert_eq!(paired.len(), 2);
            assert!(paired[0].leg_settlements.iter().all(Vec::is_empty));
            assert_eq!(paired[1].now_ms, recovery);
            assert_eq!(paired[1].leg_settlements[0].len(), 1);
            assert_eq!(paired[1].leg_settlements[0][0].at_ms, at);
            assert_eq!(paired[1].leg_settlements[1].len(), 1);
            assert_eq!(paired[1].leg_settlements[1][0].witness.unwrap().at_ms, at);
        }
    }

    #[test]
    fn cash_on_last_untradable_frame_fails_closed_and_cannot_cross_window_end() {
        let frames = gap_frames();
        let cfg = PerpFrameConvertCfg {
            primary_leg: 0,
            primary_base_per_contract: Decimal::ONE,
            hedge_base_per_contract: Decimal::ONE,
            default_regime: SessionRegime::OffHours,
            use_dynamic_session_regime: false,
        };
        for input in [&frames[..2], &frames[..]] {
            let err = convert_perp_frames(
                input,
                cfg,
                PerpFrameCursor::new(frames[0].now_ms, frames[1].now_ms),
                ["UNKNOWN"; 2],
            )
            .unwrap_err();
            assert!(
                err.to_string()
                    .contains("no subsequent tradable paired frame")
            );
        }
        let after_gap = convert_perp_frames(
            &frames,
            cfg,
            PerpFrameCursor::new(frames[2].now_ms, u64::MAX),
            ["UNKNOWN"; 2],
        )
        .unwrap();
        assert!(after_gap[0].leg_settlements.iter().all(Vec::is_empty));
    }
}
