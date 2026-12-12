use crate::strategy::basis_core::NormalizedLegBook;
use crate::strategy::sequential_basis::{ImplementationShortfallRecord, SequentialLeg};
use anyhow::{Result, bail, ensure};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

/// Default passive cancel-in-flight latency (ms) when `ConservativeQueuePassive` is enabled.
pub const DEFAULT_PASSIVE_CANCEL_LATENCY_MS: u64 = 300;

/// Execution fill model separating single-frame pipeline wiring checks from
/// conservative multi-frame passive queue-fill simulation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ShadowFillModel {
    /// Exercises the full 2-leg FSM + OMS + shortfall/summary pipeline on a single
    /// book snapshot. Explicitly tagged in output so it is never confused with passive PnL.
    #[default]
    WiringDiagnostic,
    /// Conservative resting-order model for passive Leg 1 evaluation:
    /// - Never grants a post-only fill on the entry frame alone.
    /// - Initializes FIFO `queue_ahead` from same-side touch depth and advances only on
    ///   subsequent trade prints or strict book trade-throughs.
    /// - Models `PendingCancel` / cancel-in-flight windows (`cancel_effective_ms`): trades
    ///   arriving before cancel completion are absorbed and hedged (never dropped).
    ConservativeQueuePassive,
}

impl ShadowFillModel {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::WiringDiagnostic => "wiring_diagnostic",
            Self::ConservativeQueuePassive => "conservative_queue_passive",
        }
    }

    pub const fn contract_label(self) -> &'static str {
        match self {
            Self::WiringDiagnostic => "wiring_diagnostic_not_passive_pnl",
            Self::ConservativeQueuePassive => "conservative_queue_passive_trade_through",
        }
    }

    pub fn parse_cli(raw: &str) -> Result<Self> {
        match raw.trim() {
            "wiring_diagnostic" => Ok(Self::WiringDiagnostic),
            "conservative_queue_passive" => Ok(Self::ConservativeQueuePassive),
            other => bail!(
                "unknown --fill-model '{other}'; expected 'wiring_diagnostic' or 'conservative_queue_passive'"
            ),
        }
    }
}

/// Public trade print fed into [`super::ArcusShadowRunner::on_passive_trade_print`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ShadowTradePrint {
    pub ts_ms: u64,
    pub is_buy_aggressor: bool,
    pub price: Decimal,
    pub qty: Decimal,
}

pub(super) struct Leg1Settlement<'a> {
    pub(super) leg: SequentialLeg,
    pub(super) client_id: &'a str,
    pub(super) reduce_only: bool,
    pub(super) time_in_force: aleph_exec::OmsTimeInForce,
    pub(super) fill_qty: Decimal,
    pub(super) fill_px: Decimal,
    pub(super) status: &'a str,
    pub(super) step_ts: u64,
    pub(super) step_mono: u64,
}

#[derive(Debug, Clone)]
pub(super) struct RestingPassiveLeg1 {
    pub(super) leg: SequentialLeg,
    pub(super) client_id: String,
    pub(super) is_buy: bool,
    pub(super) remaining: Decimal,
    pub(super) filled_qty: Decimal,
    pub(super) limit_price: Decimal,
    pub(super) reduce_only: bool,
    pub(super) time_in_force: aleph_exec::OmsTimeInForce,
    pub(super) posted_ms: u64,
    pub(super) posted_mono_ns: u64,
    pub(super) wait_deadline_ms: u64,
    pub(super) queue_ahead: Decimal,
    pub(super) cancel_effective_ms: Option<u64>,
    pub(super) had_cif_fill: bool,
}

impl RestingPassiveLeg1 {
    pub(super) fn is_valid_book(book: &NormalizedLegBook) -> bool {
        book.bid_px > Decimal::ZERO
            && book.ask_px > book.bid_px
            && book.bid_sz > Decimal::ZERO
            && book.ask_sz > Decimal::ZERO
    }

    pub(super) fn crosses_book(
        is_buy: bool,
        limit_price: Decimal,
        book: &NormalizedLegBook,
    ) -> bool {
        (is_buy && limit_price >= book.ask_px) || (!is_buy && limit_price <= book.bid_px)
    }

    pub(super) fn initial_queue_ahead(
        is_buy: bool,
        limit_price: Decimal,
        book: &NormalizedLegBook,
    ) -> Decimal {
        if is_buy {
            if limit_price <= book.bid_px {
                book.bid_sz
            } else {
                Decimal::ZERO
            }
        } else if limit_price >= book.ask_px {
            book.ask_sz
        } else {
            Decimal::ZERO
        }
    }

    pub(super) fn apply_trade_print(&mut self, trade: ShadowTradePrint) -> Decimal {
        let opposing_aggressor = if self.is_buy {
            !trade.is_buy_aggressor
        } else {
            trade.is_buy_aggressor
        };
        if !opposing_aggressor {
            return Decimal::ZERO;
        }
        let strict_through = if self.is_buy {
            trade.price < self.limit_price
        } else {
            trade.price > self.limit_price
        };
        let fill_delta = if strict_through {
            self.remaining.min(trade.qty)
        } else if trade.price == self.limit_price {
            if trade.qty > self.queue_ahead {
                let overflow = trade.qty - self.queue_ahead;
                self.queue_ahead = Decimal::ZERO;
                self.remaining.min(overflow)
            } else {
                self.queue_ahead -= trade.qty;
                Decimal::ZERO
            }
        } else {
            Decimal::ZERO
        };
        if fill_delta > Decimal::ZERO {
            if self
                .cancel_effective_ms
                .is_some_and(|cancel_at| trade.ts_ms < cancel_at)
            {
                self.had_cif_fill = true;
            }
            self.filled_qty += fill_delta;
            self.remaining -= fill_delta;
        }
        fill_delta
    }
}

pub(crate) struct ShadowOutputs {
    shortfall: Option<File>,
    summary: Option<File>,
}

impl ShadowOutputs {
    pub(crate) fn open(shortfall_path: Option<&Path>, summary_path: Option<&Path>) -> Result<Self> {
        fn open_file(path: &Path, append: bool) -> Result<File> {
            if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
                fs::create_dir_all(parent)?;
            }
            Ok(OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(false)
                .append(append)
                .open(path)?)
        }
        let shortfall = shortfall_path.map(|p| open_file(p, true)).transpose()?;
        let summary = summary_path.map(|p| open_file(p, false)).transpose()?;
        if let (Some(records), Some(report)) = (&shortfall, &summary) {
            let records = records.metadata()?;
            let report = report.metadata()?;
            ensure!(
                (records.dev(), records.ino()) != (report.dev(), report.ino()),
                "--telemetry-out and is_telemetry_path must name distinct files"
            );
        }
        Ok(Self { shortfall, summary })
    }

    pub(crate) fn record(&mut self, record: &ImplementationShortfallRecord) -> Result<()> {
        if let Some(file) = self.shortfall.as_mut() {
            let mut line = record.to_log_json();
            line.push('\n');
            file.write_all(line.as_bytes())?;
        }
        Ok(())
    }

    pub(crate) fn write_summary(&mut self, summary: &serde_json::Value) -> Result<()> {
        if let Some(mut file) = self.summary.take() {
            let bytes = serde_json::to_vec_pretty(summary)?;
            file.write_all(&bytes)?;
            file.set_len(bytes.len() as u64)?;
        }
        Ok(())
    }
}
