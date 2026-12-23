//! Reconstruct price levels for sequenced Lighter and Extended feeds.
use super::{Change, LEVELS, LighterDepth, LighterUpdate, MAX_LIGHTER_LEVELS, parse_level};
use crate::strategy::relative_value::Level;
use anyhow::{Result, ensure};

impl LighterDepth {
    /// Like the feeder, reject crossed Lighter publications. The compiler
    /// clears the depth and requires a new snapshot after rejection.
    pub(super) fn check_lighter_touch(&self) -> Result<()> {
        if let (Some((bid, _)), Some((ask, _))) = (
            self.sides[0].last_key_value(),
            self.sides[1].first_key_value(),
        ) {
            ensure!(bid < ask, "crossed Lighter book");
        }
        Ok(())
    }

    pub(super) fn apply(
        &mut self,
        time: u64,
        update: LighterUpdate,
        snapshot: bool,
    ) -> Result<Change> {
        ensure!(update.nonce > 0, "invalid Lighter nonce");
        if !snapshot {
            if self.nonce.is_none() {
                return Ok(Change::Other);
            }
            if self.nonce.is_some_and(|nonce| update.nonce <= nonce) {
                return Ok(Change::Other);
            }
            if self.nonce != Some(update.begin_nonce) || time < self.time {
                *self = Self::default();
                return Ok(Change::Gap);
            }
        } else {
            *self = Self::default();
        }
        for (side, levels) in self.sides.iter_mut().zip([update.bids, update.asks]) {
            for raw in levels {
                let level = parse_level(&raw.price, &raw.size, true)?;
                if level.contracts.is_zero() {
                    side.remove(&level.price);
                } else {
                    side.insert(level.price, level.contracts);
                }
            }
            ensure!(
                side.len() <= MAX_LIGHTER_LEVELS,
                "Lighter reconstructed depth exceeds limit"
            );
        }
        self.nonce = Some(update.nonce);
        self.time = time;
        Ok(Change::Book)
    }

    pub(super) fn levels(&self) -> [Vec<Level>; 2] {
        let to_level = |(&price, &contracts)| Level { price, contracts };
        [
            self.sides[0]
                .iter()
                .rev()
                .take(LEVELS)
                .map(to_level)
                .collect(),
            self.sides[1].iter().take(LEVELS).map(to_level).collect(),
        ]
    }
}
