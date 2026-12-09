//! Low-overhead execution latency and zero-REST SHM post-fill markout telemetry.

use crate::strategy::basis_core::NormalizedLegBook;
use crate::strategy::sequential_basis::SequentialLeg;
use aleph_domain::{LatencyStage, LatencyTrace};
use aleph_exec::OmsTimeInForce;
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;
use serde::Serialize;
use std::collections::VecDeque;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

const MAX_PENDING_MARKOUTS: usize = 64;
const MARKOUT_HORIZONS_MS: [u64; 3] = [250, 500, 1000];
const MARKOUT_EXPIRY_MS: u64 = 5_000;

pub(crate) struct OrderLatencyLog<'a> {
    pub(crate) venue: &'a str,
    pub(crate) network: &'a str,
    pub(crate) transport: &'a str,
    pub(crate) tif: OmsTimeInForce,
    pub(crate) reduce_only: bool,
    pub(crate) is_buy: bool,
    pub(crate) trace: &'a LatencyTrace,
    pub(crate) ack_to_terminal_ns: Option<u64>,
    pub(crate) terminal_proven: bool,
}

pub(crate) fn emit_order_latency(log: OrderLatencyLog<'_>) {
    tracing::info!(
        venue = log.venue,
        network = log.network,
        transport = log.transport,
        tif = ?log.tif,
        reduce_only = log.reduce_only,
        is_buy = log.is_buy,
        risk_to_signed_ns = log
            .trace
            .stage_delta_ns(LatencyStage::RiskAdmitted, LatencyStage::Signed),
        signed_to_submit_ns = log
            .trace
            .stage_delta_ns(LatencyStage::Signed, LatencyStage::WireSent),
        submit_to_ack_ns = log
            .trace
            .stage_delta_ns(LatencyStage::WireSent, LatencyStage::VenueAck),
        ack_to_terminal_ns = log.ack_to_terminal_ns,
        terminal_proven = log.terminal_proven,
        "track02_order_latency"
    );
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn emit_canary_heartbeat(
    hl_coin: &str,
    hl_eq: f64,
    lt_eq: f64,
    inv_entropy: Decimal,
    inv_lighter: Decimal,
    e_bid: Decimal,
    e_ask: Decimal,
    l_bid: Decimal,
    l_ask: Decimal,
    shm_verified: bool,
) {
    tracing::info!(
        hl_coin,
        hl_eq,
        lt_eq,
        inv_entropy = %inv_entropy,
        inv_lighter = %inv_lighter,
        e_bid = %e_bid,
        e_ask = %e_ask,
        l_bid = %l_bid,
        l_ask = %l_ask,
        shm_verified,
        "live canary heartbeat"
    );
}

pub(crate) fn markout_telemetry_path(is_path: Option<&PathBuf>) -> Option<PathBuf> {
    is_path.map(|p| p.with_file_name("markout_telemetry.ndjson"))
}

pub(crate) fn book_mid(book: &NormalizedLegBook) -> Decimal {
    (book.bid_px + book.ask_px) * Decimal::new(5, 1)
}

/// Signed relative price change `(target - ref) / ref` in bps aligned with `is_buy`
/// (`+` means `target > ref` for buys, `target < ref` for sells).
pub(crate) fn signed_markout_bps(is_buy: bool, ref_px: Decimal, target_px: Decimal) -> Option<f64> {
    if ref_px <= Decimal::ZERO || target_px <= Decimal::ZERO {
        return None;
    }
    let raw = ((target_px - ref_px) / ref_px) * Decimal::from(10_000);
    let bps = raw.to_f64().filter(|v| v.is_finite())?;
    Some(if is_buy { bps } else { -bps })
}

/// Signed execution slippage vs decision mid: positive means filled at a worse price than
/// `decision_mid` (higher for buys, lower for sells).
fn signed_slip_vs_mid_bps(is_buy: bool, decision_mid: Decimal, fill_px: Decimal) -> Option<f64> {
    signed_markout_bps(is_buy, decision_mid, fill_px)
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct PostFillMarkoutRecord {
    pub(crate) client_id: String,
    pub(crate) leg: SequentialLeg,
    pub(crate) is_buy: bool,
    pub(crate) reduce_only: bool,
    pub(crate) fill_ms: u64,
    #[serde(with = "rust_decimal::serde::str")]
    pub(crate) fill_px: Decimal,
    #[serde(with = "rust_decimal::serde::str")]
    pub(crate) decision_mid_e: Decimal,
    #[serde(with = "rust_decimal::serde::str")]
    pub(crate) decision_mid_l: Decimal,
    pub(crate) slip_vs_decision_mid_bps: Option<f64>,
    pub(crate) hl_markout_250ms_bps: Option<f64>,
    pub(crate) hl_markout_500ms_bps: Option<f64>,
    pub(crate) hl_markout_1000ms_bps: Option<f64>,
    pub(crate) lt_markout_250ms_bps: Option<f64>,
    pub(crate) lt_markout_500ms_bps: Option<f64>,
    pub(crate) lt_markout_1000ms_bps: Option<f64>,
    pub(crate) hl_drift_from_decision_bps: [Option<f64>; 3],
    pub(crate) sample_ages_ms: [Option<u64>; 3],
    pub(crate) expired_incomplete: bool,
}

#[derive(Debug, Clone)]
struct PendingMarkout {
    rec: PostFillMarkoutRecord,
    done: [bool; 3],
}

#[derive(Debug, Default)]
pub(crate) struct PostFillMarkoutTracker {
    pending: VecDeque<PendingMarkout>,
}

pub(crate) struct FillMarkoutSeed<'a> {
    pub(crate) client_id: &'a str,
    pub(crate) leg: SequentialLeg,
    pub(crate) is_buy: bool,
    pub(crate) reduce_only: bool,
    pub(crate) fill_ms: u64,
    pub(crate) fill_px: Decimal,
    pub(crate) decision_mid_e: Decimal,
    pub(crate) decision_mid_l: Decimal,
}

impl PostFillMarkoutTracker {
    pub(crate) fn new() -> Self {
        Self {
            pending: VecDeque::with_capacity(MAX_PENDING_MARKOUTS),
        }
    }

    pub(crate) fn record_fill(&mut self, seed: FillMarkoutSeed<'_>) {
        if seed.fill_px <= Decimal::ZERO {
            return;
        }
        if self.pending.len() >= MAX_PENDING_MARKOUTS {
            self.pending.pop_front();
        }
        let dec_mid = match seed.leg {
            SequentialLeg::Entropy => seed.decision_mid_e,
            SequentialLeg::Lighter => seed.decision_mid_l,
        };
        let slip = signed_slip_vs_mid_bps(seed.is_buy, dec_mid, seed.fill_px);
        self.pending.push_back(PendingMarkout {
            rec: PostFillMarkoutRecord {
                client_id: seed.client_id.to_owned(),
                leg: seed.leg,
                is_buy: seed.is_buy,
                reduce_only: seed.reduce_only,
                fill_ms: seed.fill_ms,
                fill_px: seed.fill_px,
                decision_mid_e: seed.decision_mid_e,
                decision_mid_l: seed.decision_mid_l,
                slip_vs_decision_mid_bps: slip,
                hl_markout_250ms_bps: None,
                hl_markout_500ms_bps: None,
                hl_markout_1000ms_bps: None,
                lt_markout_250ms_bps: None,
                lt_markout_500ms_bps: None,
                lt_markout_1000ms_bps: None,
                hl_drift_from_decision_bps: [None; 3],
                sample_ages_ms: [None; 3],
                expired_incomplete: false,
            },
            done: [false; 3],
        });
    }

    pub(crate) fn poll_and_emit(
        &mut self,
        now_ms: u64,
        e_book: &NormalizedLegBook,
        l_book: &NormalizedLegBook,
        path: Option<&PathBuf>,
    ) {
        if self.pending.is_empty() {
            return;
        }
        let hl_mid = book_mid(e_book);
        let lt_mid = book_mid(l_book);
        let mut remaining = VecDeque::with_capacity(self.pending.len());
        while let Some(mut item) = self.pending.pop_front() {
            let elapsed = now_ms.saturating_sub(item.rec.fill_ms);
            for (idx, horizon_ms) in MARKOUT_HORIZONS_MS.iter().enumerate() {
                if !item.done[idx] && elapsed >= *horizon_ms {
                    item.done[idx] = true;
                    item.rec.sample_ages_ms[idx] = Some(elapsed);
                    let hl_mk = signed_markout_bps(item.rec.is_buy, item.rec.fill_px, hl_mid);
                    let lt_mk = signed_markout_bps(item.rec.is_buy, item.rec.fill_px, lt_mid);
                    item.rec.hl_drift_from_decision_bps[idx] =
                        signed_markout_bps(item.rec.is_buy, item.rec.decision_mid_e, hl_mid);
                    match idx {
                        0 => {
                            item.rec.hl_markout_250ms_bps = hl_mk;
                            item.rec.lt_markout_250ms_bps = lt_mk;
                        }
                        1 => {
                            item.rec.hl_markout_500ms_bps = hl_mk;
                            item.rec.lt_markout_500ms_bps = lt_mk;
                        }
                        _ => {
                            item.rec.hl_markout_1000ms_bps = hl_mk;
                            item.rec.lt_markout_1000ms_bps = lt_mk;
                        }
                    }
                }
            }
            if item.done[2] || elapsed >= MARKOUT_EXPIRY_MS {
                item.rec.expired_incomplete = !item.done[2];
                emit_markout_record(path.map(PathBuf::as_path), &item.rec);
            } else {
                remaining.push_back(item);
            }
        }
        self.pending = remaining;
    }

    #[cfg(test)]
    pub(crate) fn pending_len(&self) -> usize {
        self.pending.len()
    }
}

fn emit_markout_record(path: Option<&Path>, rec: &PostFillMarkoutRecord) {
    tracing::info!(
        client_id = %rec.client_id,
        leg = ?rec.leg,
        is_buy = rec.is_buy,
        reduce_only = rec.reduce_only,
        slip_vs_decision_mid_bps = ?rec.slip_vs_decision_mid_bps,
        hl_mk_250_bps = ?rec.hl_markout_250ms_bps,
        hl_mk_500_bps = ?rec.hl_markout_500ms_bps,
        hl_mk_1000_bps = ?rec.hl_markout_1000ms_bps,
        expired_incomplete = rec.expired_incomplete,
        "track02_post_fill_markout"
    );
    let Some(p) = path else {
        return;
    };
    if let Some(parent) = p.parent().filter(|d| !d.as_os_str().is_empty()) {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(line) = serde_json::to_string(rec)
        && let Ok(mut f) = OpenOptions::new().create(true).append(true).open(p)
    {
        let _ = writeln!(f, "{line}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_book(bid: i64, ask: i64, scale: u32, ts_ms: u64) -> NormalizedLegBook {
        let bid_px = Decimal::new(bid, scale);
        let ask_px = Decimal::new(ask, scale);
        NormalizedLegBook {
            source_ms: ts_ms,
            receipt_ms: ts_ms,
            bid_px,
            bid_sz: Decimal::new(1, 0),
            ask_px,
            ask_sz: Decimal::new(1, 0),
            bids: vec![(bid_px, Decimal::new(1, 0))],
            asks: vec![(ask_px, Decimal::new(1, 0))],
        }
    }

    #[test]
    fn markout_tracker_captures_horizons_and_writes_sibling_ndjson() {
        let dir = std::env::temp_dir().join(format!("aleph-el-mk-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let is_path = dir.join("is_telemetry.ndjson");
        let mk_path = markout_telemetry_path(Some(&is_path)).unwrap();
        assert_eq!(mk_path, dir.join("markout_telemetry.ndjson"));

        let mut tracker = PostFillMarkoutTracker::new();
        tracker.record_fill(FillMarkoutSeed {
            client_id: "0x0001",
            leg: SequentialLeg::Entropy,
            is_buy: true,
            reduce_only: true,
            fill_ms: 10_000,
            fill_px: Decimal::new(10_000, 2),        // 100.00
            decision_mid_e: Decimal::new(9_995, 2),  // 99.95 -> +5.0025bp slip vs mid
            decision_mid_l: Decimal::new(10_000, 2), // 100.00
        });
        assert_eq!(tracker.pending_len(), 1);

        // +250ms: HL mid 100.10 (+10 bps favorable), LT mid 100.05 (+5 bps)
        tracker.poll_and_emit(
            10_250,
            &mk_book(10_009, 10_011, 2, 10_250),
            &mk_book(10_004, 10_006, 2, 10_250),
            Some(&mk_path),
        );
        assert_eq!(tracker.pending_len(), 1);
        assert!(!mk_path.exists());

        // +500ms: HL mid 99.90 (-10 bps adverse)
        tracker.poll_and_emit(
            10_520,
            &mk_book(9_989, 9_991, 2, 10_520),
            &mk_book(9_999, 10_001, 2, 10_520),
            Some(&mk_path),
        );
        assert_eq!(tracker.pending_len(), 1);

        // +1000ms: HL mid 100.20 (+20 bps favorable) -> emits & removes
        tracker.poll_and_emit(
            11_010,
            &mk_book(10_019, 10_021, 2, 11_010),
            &mk_book(10_019, 10_021, 2, 11_010),
            Some(&mk_path),
        );
        assert_eq!(tracker.pending_len(), 0);

        let raw = fs::read_to_string(&mk_path).unwrap();
        let val: serde_json::Value = serde_json::from_str(raw.trim()).unwrap();
        assert_eq!(val["client_id"], "0x0001");
        assert_eq!(val["expired_incomplete"], false);
        assert!((val["hl_markout_250ms_bps"].as_f64().unwrap() - 10.0).abs() < 1e-6);
        assert!((val["hl_markout_500ms_bps"].as_f64().unwrap() + 10.0).abs() < 1e-6);
        assert!((val["hl_markout_1000ms_bps"].as_f64().unwrap() - 20.0).abs() < 1e-6);
        assert!((val["slip_vs_decision_mid_bps"].as_f64().unwrap() - 5.00250125).abs() < 1e-4);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn markout_tracker_bounds_queue_and_flushes_expired_records() {
        let dir = std::env::temp_dir().join(format!("aleph-el-mk-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let mk_path = dir.join("markout_telemetry.ndjson");
        let mut tracker = PostFillMarkoutTracker::new();
        for idx in 0..(MAX_PENDING_MARKOUTS + 5) {
            tracker.record_fill(FillMarkoutSeed {
                client_id: &format!("cid-{idx}"),
                leg: SequentialLeg::Entropy,
                is_buy: false,
                reduce_only: true,
                fill_ms: 1_000,
                fill_px: Decimal::new(9_990, 2),
                decision_mid_e: Decimal::new(10_000, 2),
                decision_mid_l: Decimal::new(10_000, 2),
            });
        }
        assert_eq!(tracker.pending_len(), MAX_PENDING_MARKOUTS);

        // Jump straight past 5_000ms expiry: flushes everything with expired_incomplete = false
        // because all 3 horizons <= elapsed are also populated on the same poll.
        tracker.poll_and_emit(
            7_000,
            &mk_book(9_979, 9_981, 2, 7_000),
            &mk_book(9_979, 9_981, 2, 7_000),
            Some(&mk_path),
        );
        assert_eq!(tracker.pending_len(), 0);
        let lines = fs::read_to_string(&mk_path).unwrap();
        assert_eq!(lines.lines().count(), MAX_PENDING_MARKOUTS);
        let first: serde_json::Value = serde_json::from_str(lines.lines().next().unwrap()).unwrap();
        // Sell fill @ 99.90 vs decision mid 100.00 => +10.0 bps adverse slip
        assert!((first["slip_vs_decision_mid_bps"].as_f64().unwrap() - 10.0).abs() < 1e-6);
        // Market moved from 99.90 down to 99.80 => +10.01 bps favorable markout
        assert!((first["hl_markout_1000ms_bps"].as_f64().unwrap() - 10.01001).abs() < 1e-3);
        let _ = fs::remove_dir_all(&dir);
    }
}
