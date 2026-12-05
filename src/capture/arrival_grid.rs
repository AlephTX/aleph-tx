use super::Compiler;
use anyhow::{Result, ensure};
use serde::Deserialize;
use std::io::Write;

pub(super) const ARRIVAL_TICK_MS: u64 = 10;
const MAX_GRID_FRAMES: usize = 4_000_000;

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArrivalGrid {
    pub start_ms: u64,
    pub end_ms: u64,
}

impl ArrivalGrid {
    pub(super) fn validate(self) -> Result<()> {
        ensure!(
            self.start_ms > 0
                && self.start_ms < self.end_ms
                && self.start_ms.is_multiple_of(ARRIVAL_TICK_MS)
                && self.end_ms.is_multiple_of(ARRIVAL_TICK_MS)
                && (self.end_ms - self.start_ms) / ARRIVAL_TICK_MS < MAX_GRID_FRAMES as u64,
            "invalid 10 ms arrival grid bounds or frame count"
        );
        Ok(())
    }

    pub(super) fn emit_through(
        self,
        through_ms: u64,
        compiler: &mut Compiler<'_>,
        output: &mut impl Write,
    ) -> Result<()> {
        let end = self.end_ms.min(through_ms);
        let mut tick = compiler
            .last_frame_ms
            .map_or(self.start_ms, |last| last.saturating_add(ARRIVAL_TICK_MS));
        while tick <= end {
            compiler.emit(tick, output, true)?;
            if tick == self.end_ms {
                break;
            }
            tick += ARRIVAL_TICK_MS;
        }
        Ok(())
    }
}
