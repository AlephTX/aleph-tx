use anyhow::{Context, Result};
use serde::Serialize;
use std::fs::{self, File};
use std::io::{self, BufWriter, Write};
use std::path::Path;

use super::LeadLagTouch;
use crate::strategy::lead_lag_taker::LeadLagSide;

/// Execution path of an individual Track 01 exit fill slice.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Track01ExitKind {
    Ioc,
    PassiveMaker,
    PassiveFallbackIoc,
}

/// Per-intent attribution ledger event emitted when `--ledger-out` is enabled on Track 01 replay.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum Track01LedgerEvent {
    EntrySignal {
        intent_id: u64,
        tape_event_index: usize,
        symbol_id: u16,
        symbol: String,
        side: &'static str,
        now_ms: u64,
        ref_mid: f64,
        tgt_mid: f64,
        tgt_bid: f64,
        tgt_ask: f64,
        requested_notional_usd: f64,
        admitted: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        reason: Option<&'static str>,
    },
    EntryFill {
        intent_id: u64,
        signal_tape_event_index: usize,
        fill_tape_event_index: usize,
        symbol_id: u16,
        symbol: String,
        side: &'static str,
        fill_ms: u64,
        entry_px: f64,
        entry_mid: f64,
        filled_qty: f64,
        filled_notional_usd: f64,
        entry_fee_usd: f64,
    },
    EntrySkipped {
        intent_id: u64,
        signal_tape_event_index: usize,
        tape_event_index: usize,
        symbol_id: u16,
        symbol: String,
        side: &'static str,
        now_ms: u64,
        reason: &'static str,
    },
    ExitSlice {
        intent_id: u64,
        signal_tape_event_index: usize,
        exit_tape_event_index: usize,
        symbol_id: u16,
        symbol: String,
        side: &'static str,
        exit_kind: Track01ExitKind,
        exit_ms: u64,
        exit_px: f64,
        exit_mid: f64,
        entry_px: f64,
        entry_mid: f64,
        exec_qty: f64,
        exit_notional_usd: f64,
        entry_fee_share_usd: f64,
        exit_fee_usd: f64,
        mid_move_usd: f64,
        entry_spread_cost_usd: f64,
        exit_spread_cost_usd: f64,
        net_slice_pnl_usd: f64,
        closed_round_trip: bool,
    },
    TerminalResidual {
        intent_id: u64,
        signal_tape_event_index: usize,
        tape_event_index: usize,
        symbol_id: u16,
        symbol: String,
        side: &'static str,
        remaining_qty: f64,
        mark_exit_px: f64,
        unamortized_entry_fee_usd: f64,
        open_mtm_usd: f64,
    },
}

pub(super) const fn side_label(side: LeadLagSide) -> &'static str {
    match side {
        LeadLagSide::Long => "long",
        LeadLagSide::Short => "short",
    }
}

pub(super) struct EntrySignalParams<'a> {
    pub(super) tape_event_index: usize,
    pub(super) symbol_id: u16,
    pub(super) symbol: &'a str,
    pub(super) side: LeadLagSide,
    pub(super) now_ms: u64,
    pub(super) ref_mid: f64,
    pub(super) tgt_touch: LeadLagTouch,
    pub(super) requested_notional_usd: f64,
    pub(super) admitted: bool,
    pub(super) reason: Option<&'static str>,
}

pub(super) struct ExitSliceParams<'a> {
    pub(super) intent_id: u64,
    pub(super) signal_tape_event_index: usize,
    pub(super) exit_tape_event_index: usize,
    pub(super) symbol_id: u16,
    pub(super) symbol: &'a str,
    pub(super) side: LeadLagSide,
    pub(super) exit_kind: Track01ExitKind,
    pub(super) exit_ms: u64,
    pub(super) exit_px: f64,
    pub(super) exit_mid: f64,
    pub(super) entry_px: f64,
    pub(super) entry_mid: f64,
    pub(super) exec_qty: f64,
    pub(super) exit_notional_usd: f64,
    pub(super) entry_fee_share_usd: f64,
    pub(super) exit_fee_usd: f64,
    pub(super) net_slice_pnl_usd: f64,
    pub(super) closed_round_trip: bool,
}

/// NDJSON writer tracking sequential intent IDs and first I/O failure (surfaced on `flush`).
pub(super) struct Track01LedgerRecorder {
    writer: BufWriter<File>,
    next_intent_id: u64,
    residuals_emitted: bool,
    io_error: Option<io::Error>,
}

impl Track01LedgerRecorder {
    pub(super) fn create(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            fs::create_dir_all(parent)
                .with_context(|| format!("create ledger dir {}", parent.display()))?;
        }
        let file =
            File::create(path).with_context(|| format!("create ledger {}", path.display()))?;
        Ok(Self {
            writer: BufWriter::new(file),
            next_intent_id: 1,
            residuals_emitted: false,
            io_error: None,
        })
    }

    pub(super) fn begin_terminal_flush(&mut self) -> bool {
        if self.residuals_emitted {
            return false;
        }
        self.residuals_emitted = true;
        true
    }

    pub(super) fn alloc_intent_id(&mut self) -> u64 {
        let id = self.next_intent_id;
        self.next_intent_id = self.next_intent_id.saturating_add(1);
        id
    }

    pub(super) fn record_entry_signal(&mut self, p: EntrySignalParams<'_>) -> u64 {
        let intent_id = self.alloc_intent_id();
        self.write_event(&Track01LedgerEvent::EntrySignal {
            intent_id,
            tape_event_index: p.tape_event_index,
            symbol_id: p.symbol_id,
            symbol: p.symbol.to_owned(),
            side: side_label(p.side),
            now_ms: p.now_ms,
            ref_mid: p.ref_mid,
            tgt_mid: 0.5 * (p.tgt_touch.bid + p.tgt_touch.ask),
            tgt_bid: p.tgt_touch.bid,
            tgt_ask: p.tgt_touch.ask,
            requested_notional_usd: p.requested_notional_usd,
            admitted: p.admitted,
            reason: p.reason,
        });
        intent_id
    }

    pub(super) fn write_event(&mut self, ev: &Track01LedgerEvent) {
        if self.io_error.is_some() {
            return;
        }
        let line = match serde_json::to_string(ev) {
            Ok(s) => s,
            Err(err) => {
                self.io_error = Some(io::Error::other(err));
                return;
            }
        };
        if let Err(err) = self
            .writer
            .write_all(line.as_bytes())
            .and_then(|()| self.writer.write_all(b"\n"))
        {
            self.io_error = Some(err);
        }
    }

    pub(super) fn record_exit_slice(&mut self, p: ExitSliceParams<'_>) {
        let sign = p.side.sign();
        let mid_move_usd = sign * (p.exit_mid - p.entry_mid) * p.exec_qty;
        let entry_spread_cost_usd = sign * (p.entry_px - p.entry_mid) * p.exec_qty;
        let exit_spread_cost_usd = sign * (p.exit_mid - p.exit_px) * p.exec_qty;
        self.write_event(&Track01LedgerEvent::ExitSlice {
            intent_id: p.intent_id,
            signal_tape_event_index: p.signal_tape_event_index,
            exit_tape_event_index: p.exit_tape_event_index,
            symbol_id: p.symbol_id,
            symbol: p.symbol.to_owned(),
            side: side_label(p.side),
            exit_kind: p.exit_kind,
            exit_ms: p.exit_ms,
            exit_px: p.exit_px,
            exit_mid: p.exit_mid,
            entry_px: p.entry_px,
            entry_mid: p.entry_mid,
            exec_qty: p.exec_qty,
            exit_notional_usd: p.exit_notional_usd,
            entry_fee_share_usd: p.entry_fee_share_usd,
            exit_fee_usd: p.exit_fee_usd,
            mid_move_usd,
            entry_spread_cost_usd,
            exit_spread_cost_usd,
            net_slice_pnl_usd: p.net_slice_pnl_usd,
            closed_round_trip: p.closed_round_trip,
        });
    }

    pub(super) fn flush(&mut self) -> Result<()> {
        if let Some(err) = self.io_error.take() {
            return Err(err).context("write Track 01 attribution ledger");
        }
        self.writer
            .flush()
            .context("flush Track 01 attribution ledger")
    }
}
