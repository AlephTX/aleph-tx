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
        if frame
            .legs
            .iter()
            .any(|l| !l.witnessed_settlements.is_empty() || !l.settled.is_empty())
        {
            let observed =
                same_kernel_helpers::build_leg_settled_funding(frame, primary_leg, currencies);
            for (pending, current) in self.settlements.iter_mut().zip(observed) {
                pending.extend(current);
            }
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

fn perp_book_to_leg_book(
    now_ms: u64,
    book: &crate::strategy::relative_value::Book,
    base_per_contract: Decimal,
) -> Option<NormalizedLegBook> {
    let receipt_ms = book.receipt_ms.unwrap_or(book.timestamp_ms);
    if !book.tradable
        || book.timestamp_ms == 0
        || !(book.timestamp_ms..=now_ms).contains(&receipt_ms)
    {
        return None;
    }
    let mut bids = Vec::with_capacity(book.bids.len());
    for lvl in &book.bids {
        let sz = lvl.contracts * base_per_contract;
        if lvl.price > Decimal::ZERO && sz > Decimal::ZERO {
            bids.push((lvl.price, sz));
        }
    }
    let mut asks = Vec::with_capacity(book.asks.len());
    for lvl in &book.asks {
        let sz = lvl.contracts * base_per_contract;
        if lvl.price > Decimal::ZERO && sz > Decimal::ZERO {
            asks.push((lvl.price, sz));
        }
    }
    let (bid_px, bid_sz) = *bids.first()?;
    let (ask_px, ask_sz) = *asks.first()?;
    if ask_px <= bid_px {
        return None;
    }
    Some(NormalizedLegBook {
        source_ms: book.timestamp_ms,
        receipt_ms,
        bid_px,
        bid_sz,
        ask_px,
        ask_sz,
        bids,
        asks,
    })
}

#[derive(Clone, Copy)]
pub(super) struct PerpFrameConvertCfg {
    pub(super) primary_leg: usize,
    pub(super) primary_base_per_contract: Decimal,
    pub(super) hedge_base_per_contract: Decimal,
    pub(super) default_regime: SessionRegime,
    pub(super) use_dynamic_session_regime: bool,
}

pub(super) fn perp_frame_to_basis_frame(
    frame: &PerpFrame,
    idx: usize,
    cursor: &mut PerpFrameCursor,
    cfg: PerpFrameConvertCfg,
    leg_currencies: [&str; 2],
    fx_quote: Option<crate::strategy::pair_basis::FxQuote>,
) -> Result<Option<BasisReplayFrame>> {
    let PerpFrameConvertCfg {
        primary_leg,
        primary_base_per_contract,
        hedge_base_per_contract,
        default_regime,
        use_dynamic_session_regime,
    } = cfg;
    let hedge_leg = 1 - primary_leg;
    if !cursor.observe(frame, idx, primary_leg, leg_currencies)? {
        return Ok(None);
    }
    let Some(primary) = perp_book_to_leg_book(
        frame.now_ms,
        &frame.legs[primary_leg].book,
        primary_base_per_contract,
    ) else {
        return Ok(None);
    };
    let Some(hedge) = perp_book_to_leg_book(
        frame.now_ms,
        &frame.legs[hedge_leg].book,
        hedge_base_per_contract,
    ) else {
        return Ok(None);
    };
    let oracle_px = [
        frame.reference,
        frame.legs[hedge_leg].oracle,
        frame.legs[primary_leg].oracle,
    ]
    .into_iter()
    .find_map(|o| {
        (o.timestamp_ms > 0 && o.timestamp_ms <= frame.now_ms && o.price > Decimal::ZERO)
            .then_some(o.price)
    });
    let funding_clock = same_kernel_helpers::build_funding_clock_sample(frame, primary_leg);
    let regime = if use_dynamic_session_regime {
        crate::strategy::basis_core::session_regime_at(frame.now_ms)
    } else {
        default_regime
    };
    Ok(Some(BasisReplayFrame {
        now_ms: frame.now_ms,
        primary,
        hedge,
        reference_oracle_px: oracle_px,
        regime,
        primary_lease_ok: true,
        adl_shock: None,
        funding_clock,
        hedge_rtt_ms: None,
        realized_vol_bps_per_sqrt_s: None,
        leg_settlements: cursor.take_settlements(),
        fx_quote,
    }))
}

pub(super) fn convert_perp_frames(
    frames: &[PerpFrame],
    conv_cfg: PerpFrameConvertCfg,
    mut cursor: PerpFrameCursor,
    currencies: [&str; 2],
) -> Result<Vec<BasisReplayFrame>> {
    let mut out = Vec::with_capacity(frames.len());
    for (idx, frame) in frames.iter().enumerate() {
        if let Some(bf) =
            perp_frame_to_basis_frame(frame, idx, &mut cursor, conv_cfg, currencies, None)?
        {
            out.push(bf);
        }
    }
    cursor.require_delivered()?;
    ensure!(
        !out.is_empty(),
        "no tradable paired basis frames converted from perp frames"
    );
    Ok(out)
}

pub(super) fn convert_perp_frames_with_fx(
    frames: &[(PerpFrame, Option<crate::strategy::pair_basis::FxQuote>)],
    conv_cfg: PerpFrameConvertCfg,
    mut cursor: PerpFrameCursor,
    currencies: [&str; 2],
) -> Result<Vec<BasisReplayFrame>> {
    let mut out = Vec::with_capacity(frames.len());
    for (idx, (frame, fx_quote)) in frames.iter().enumerate() {
        if let Some(bf) =
            perp_frame_to_basis_frame(frame, idx, &mut cursor, conv_cfg, currencies, *fx_quote)?
        {
            out.push(bf);
        }
    }
    cursor.require_delivered()?;
    ensure!(
        !out.is_empty(),
        "no tradable paired basis frames converted from perp frames"
    );
    Ok(out)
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
            streamed.push(frame.into_owned());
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
