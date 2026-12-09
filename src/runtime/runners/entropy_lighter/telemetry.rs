//! Low-overhead execution latency and zero-REST SHM post-fill markout telemetry.

use crate::strategy::basis_core::NormalizedLegBook;
use crate::strategy::sequential_basis::{EntropyLighterConfig, SequentialLeg};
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
const MARKOUT_MAX_OVERSHOOT_MS: [u64; 3] = [250, 500, 1000];
const MARKOUT_EXPIRY_MS: u64 = 5_000;

pub(in crate::runtime::runners) struct OrderLatencyLog<'a> {
    pub(in crate::runtime::runners) venue: &'a str,
    pub(in crate::runtime::runners) network: &'a str,
    pub(in crate::runtime::runners) transport: &'a str,
    pub(in crate::runtime::runners) tif: OmsTimeInForce,
    pub(in crate::runtime::runners) reduce_only: bool,
    pub(in crate::runtime::runners) is_buy: bool,
    pub(in crate::runtime::runners) trace: &'a LatencyTrace,
    pub(in crate::runtime::runners) ack_to_terminal_ns: Option<u64>,
    pub(in crate::runtime::runners) terminal_proven: bool,
}

pub(in crate::runtime::runners) fn emit_order_latency(log: OrderLatencyLog<'_>) {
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
pub(in crate::runtime::runners) fn emit_canary_heartbeat(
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

/// Derive a per-symbol markout path alongside `is_telemetry_path` so concurrent multi-symbol
/// runners writing into one state directory never interleave rows into a shared file.
pub(in crate::runtime::runners) fn markout_telemetry_path(
    is_path: Option<&PathBuf>,
) -> Option<PathBuf> {
    let p = is_path?;
    let name = p.file_name().and_then(|s| s.to_str()).unwrap_or("");
    if name == "is_telemetry.ndjson" {
        return Some(p.with_file_name("markout_telemetry.ndjson"));
    }
    let stem = p
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("telemetry");
    let base = stem.strip_suffix("_is").unwrap_or(stem);
    let ext = p.extension().and_then(|s| s.to_str()).unwrap_or("ndjson");
    Some(p.with_file_name(format!("{base}_markout.{ext}")))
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
    pub(crate) hl_coin: String,
    pub(crate) lighter_market_id: i64,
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
    pub(crate) hl_sample_ages_ms: [Option<u64>; 3],
    pub(crate) lt_sample_ages_ms: [Option<u64>; 3],
    pub(crate) expired_incomplete: bool,
}

#[derive(Debug, Clone)]
struct PendingMarkout {
    rec: PostFillMarkoutRecord,
    hl_done: [bool; 3],
    lt_done: [bool; 3],
}

impl PendingMarkout {
    fn is_complete(&self) -> bool {
        self.hl_done.iter().all(|&d| d) && self.lt_done.iter().all(|&d| d)
    }
}

#[derive(Debug, Default)]
pub(in crate::runtime::runners) struct PostFillMarkoutTracker {
    pending: VecDeque<PendingMarkout>,
}

pub(crate) struct FillMarkoutSeed<'a> {
    pub(crate) hl_coin: &'a str,
    pub(crate) lighter_market_id: i64,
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
    pub(in crate::runtime::runners) fn new() -> Self {
        Self {
            pending: VecDeque::with_capacity(MAX_PENDING_MARKOUTS),
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(in crate::runtime::runners) fn record_if_filled(
        &mut self,
        cfg: &EntropyLighterConfig,
        client_id: &str,
        leg: SequentialLeg,
        is_buy: bool,
        reduce_only: bool,
        fill_ms: u64,
        filled_qty: Decimal,
        avg_px: Decimal,
        e_book: &NormalizedLegBook,
        l_book: &NormalizedLegBook,
        path: Option<&PathBuf>,
    ) {
        if filled_qty > Decimal::ZERO && avg_px > Decimal::ZERO {
            self.record_fill(
                FillMarkoutSeed {
                    hl_coin: &cfg.hl_coin,
                    lighter_market_id: cfg.lighter_market_id,
                    client_id,
                    leg,
                    is_buy,
                    reduce_only,
                    fill_ms,
                    fill_px: avg_px,
                    decision_mid_e: book_mid(e_book),
                    decision_mid_l: book_mid(l_book),
                },
                path,
            );
        }
    }

    pub(crate) fn record_fill(&mut self, seed: FillMarkoutSeed<'_>, path: Option<&PathBuf>) {
        if seed.fill_px <= Decimal::ZERO {
            return;
        }
        if self.pending.len() >= MAX_PENDING_MARKOUTS
            && let Some(mut evicted) = self.pending.pop_front()
        {
            evicted.rec.expired_incomplete = !evicted.is_complete();
            emit_markout_record(path.map(PathBuf::as_path), &evicted.rec);
        }
        let dec_mid = match seed.leg {
            SequentialLeg::Entropy => seed.decision_mid_e,
            SequentialLeg::Lighter => seed.decision_mid_l,
        };
        let slip = signed_slip_vs_mid_bps(seed.is_buy, dec_mid, seed.fill_px);
        self.pending.push_back(PendingMarkout {
            rec: PostFillMarkoutRecord {
                hl_coin: seed.hl_coin.to_owned(),
                lighter_market_id: seed.lighter_market_id,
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
                hl_sample_ages_ms: [None; 3],
                lt_sample_ages_ms: [None; 3],
                expired_incomplete: false,
            },
            hl_done: [false; 3],
            lt_done: [false; 3],
        });
    }

    pub(in crate::runtime::runners) fn poll_and_emit(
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
            for (idx, &horizon_ms) in MARKOUT_HORIZONS_MS.iter().enumerate() {
                let target_ms = item.rec.fill_ms.saturating_add(horizon_ms);
                let max_ok_ms = target_ms.saturating_add(MARKOUT_MAX_OVERSHOOT_MS[idx]);
                if !item.hl_done[idx]
                    && e_book.receipt_ms >= target_ms
                    && e_book.receipt_ms <= max_ok_ms
                {
                    item.hl_done[idx] = true;
                    item.rec.hl_sample_ages_ms[idx] =
                        Some(e_book.receipt_ms.saturating_sub(item.rec.fill_ms));
                    let hl_mk = signed_markout_bps(item.rec.is_buy, item.rec.fill_px, hl_mid);
                    item.rec.hl_drift_from_decision_bps[idx] =
                        signed_markout_bps(item.rec.is_buy, item.rec.decision_mid_e, hl_mid);
                    match idx {
                        0 => item.rec.hl_markout_250ms_bps = hl_mk,
                        1 => item.rec.hl_markout_500ms_bps = hl_mk,
                        _ => item.rec.hl_markout_1000ms_bps = hl_mk,
                    }
                }
                if !item.lt_done[idx]
                    && l_book.receipt_ms >= target_ms
                    && l_book.receipt_ms <= max_ok_ms
                {
                    item.lt_done[idx] = true;
                    item.rec.lt_sample_ages_ms[idx] =
                        Some(l_book.receipt_ms.saturating_sub(item.rec.fill_ms));
                    let lt_mk = signed_markout_bps(item.rec.is_buy, item.rec.fill_px, lt_mid);
                    match idx {
                        0 => item.rec.lt_markout_250ms_bps = lt_mk,
                        1 => item.rec.lt_markout_500ms_bps = lt_mk,
                        _ => item.rec.lt_markout_1000ms_bps = lt_mk,
                    }
                }
            }
            let complete = item.is_complete();
            let elapsed = now_ms.saturating_sub(item.rec.fill_ms);
            if complete || elapsed >= MARKOUT_EXPIRY_MS {
                item.rec.expired_incomplete = !complete;
                emit_markout_record(path.map(PathBuf::as_path), &item.rec);
            } else {
                remaining.push_back(item);
            }
        }
        self.pending = remaining;
    }

    pub(in crate::runtime::runners) fn flush_all(&mut self, path: Option<&PathBuf>) {
        while let Some(mut item) = self.pending.pop_front() {
            item.rec.expired_incomplete = !item.is_complete();
            emit_markout_record(path.map(PathBuf::as_path), &item.rec);
        }
    }

    #[cfg(test)]
    pub(crate) fn pending_len(&self) -> usize {
        self.pending.len()
    }
}

fn emit_markout_record(path: Option<&Path>, rec: &PostFillMarkoutRecord) {
    tracing::info!(
        hl_coin = %rec.hl_coin,
        lighter_market_id = rec.lighter_market_id,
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
    fn markout_telemetry_path_preserves_multi_symbol_stems() {
        assert_eq!(
            markout_telemetry_path(Some(&PathBuf::from("/var/lib/is_telemetry.ndjson"))),
            Some(PathBuf::from("/var/lib/markout_telemetry.ndjson"))
        );
        assert_eq!(
            markout_telemetry_path(Some(&PathBuf::from("state/xyz_nvda_is.ndjson"))),
            Some(PathBuf::from("state/xyz_nvda_markout.ndjson"))
        );
        assert_eq!(
            markout_telemetry_path(Some(&PathBuf::from("state/xyz_meta_is.ndjson"))),
            Some(PathBuf::from("state/xyz_meta_markout.ndjson"))
        );
        assert_eq!(
            markout_telemetry_path(Some(&PathBuf::from("state/custom.jsonl"))),
            Some(PathBuf::from("state/custom_markout.jsonl"))
        );
        assert_eq!(markout_telemetry_path(None), None);
    }

    #[test]
    fn markout_tracker_captures_horizons_and_writes_stem_ndjson() {
        let dir = std::env::temp_dir().join(format!("aleph-el-mk-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let is_path = dir.join("xyz_nvda_is.ndjson");
        let mk_path = markout_telemetry_path(Some(&is_path)).unwrap();
        assert_eq!(mk_path, dir.join("xyz_nvda_markout.ndjson"));

        let mut tracker = PostFillMarkoutTracker::new();
        tracker.record_fill(
            FillMarkoutSeed {
                hl_coin: "xyz:NVDA",
                lighter_market_id: 110,
                client_id: "0x0001",
                leg: SequentialLeg::Entropy,
                is_buy: true,
                reduce_only: true,
                fill_ms: 10_000,
                fill_px: Decimal::new(10_000, 2),
                decision_mid_e: Decimal::new(9_995, 2),
                decision_mid_l: Decimal::new(10_000, 2),
            },
            Some(&mk_path),
        );
        assert_eq!(tracker.pending_len(), 1);

        // Stale SHM (receipt_ms < fill_ms + 250) must NOT pollute +250ms bucket.
        tracker.poll_and_emit(
            10_260,
            &mk_book(10_050, 10_052, 2, 10_100),
            &mk_book(10_050, 10_052, 2, 10_100),
            Some(&mk_path),
        );
        assert_eq!(tracker.pending_len(), 1);

        // +250ms fresh receipt: HL mid 100.10 (+10 bps), LT mid 100.05 (+5 bps)
        tracker.poll_and_emit(
            10_260,
            &mk_book(10_009, 10_011, 2, 10_250),
            &mk_book(10_004, 10_006, 2, 10_255),
            Some(&mk_path),
        );
        tracker.poll_and_emit(
            10_520,
            &mk_book(9_989, 9_991, 2, 10_520),
            &mk_book(9_999, 10_001, 2, 10_520),
            Some(&mk_path),
        );
        tracker.poll_and_emit(
            11_010,
            &mk_book(10_019, 10_021, 2, 11_010),
            &mk_book(10_019, 10_021, 2, 11_010),
            Some(&mk_path),
        );
        assert_eq!(tracker.pending_len(), 0);

        let raw = fs::read_to_string(&mk_path).unwrap();
        let val: serde_json::Value = serde_json::from_str(raw.trim()).unwrap();
        assert_eq!(val["hl_coin"], "xyz:NVDA");
        assert_eq!(val["lighter_market_id"], 110);
        assert_eq!(val["client_id"], "0x0001");
        assert_eq!(val["expired_incomplete"], false);
        assert!((val["hl_markout_250ms_bps"].as_f64().unwrap() - 10.0).abs() < 1e-6);
        assert!((val["hl_markout_500ms_bps"].as_f64().unwrap() + 10.0).abs() < 1e-6);
        assert!((val["hl_markout_1000ms_bps"].as_f64().unwrap() - 20.0).abs() < 1e-6);
        assert!((val["slip_vs_decision_mid_bps"].as_f64().unwrap() - 5.00250125).abs() < 1e-4);
        assert_eq!(val["hl_sample_ages_ms"][0], 250);
        assert_eq!(val["lt_sample_ages_ms"][0], 255);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn markout_tracker_stale_expiry_eviction_and_shutdown_flush_emit_incomplete() {
        let dir = std::env::temp_dir().join(format!("aleph-el-mk-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let mk_path = dir.join("markout_telemetry.ndjson");
        let mut tracker = PostFillMarkoutTracker::new();

        for idx in 0..(MAX_PENDING_MARKOUTS + 2) {
            tracker.record_fill(
                FillMarkoutSeed {
                    hl_coin: "xyz:NVDA",
                    lighter_market_id: 110,
                    client_id: &format!("cid-{idx}"),
                    leg: SequentialLeg::Entropy,
                    is_buy: false,
                    reduce_only: true,
                    fill_ms: 1_000,
                    fill_px: Decimal::new(9_990, 2),
                    decision_mid_e: Decimal::new(10_000, 2),
                    decision_mid_l: Decimal::new(10_000, 2),
                },
                Some(&mk_path),
            );
        }
        assert_eq!(tracker.pending_len(), MAX_PENDING_MARKOUTS);

        // Frozen SHM books (receipt_ms=1050 < 1250) past MARKOUT_EXPIRY_MS flush incomplete.
        tracker.poll_and_emit(
            6_000,
            &mk_book(9_979, 9_981, 2, 1_050),
            &mk_book(9_979, 9_981, 2, 1_050),
            Some(&mk_path),
        );
        assert_eq!(tracker.pending_len(), 0);

        // Overshoot guard: a single jump to fill_ms+1500 fills only +1000ms, never +250/+500ms,
        // and shutdown flush_all emits the remaining pending entry as incomplete.
        tracker.record_fill(
            FillMarkoutSeed {
                hl_coin: "xyz:META",
                lighter_market_id: 117,
                client_id: "cid-late",
                leg: SequentialLeg::Lighter,
                is_buy: true,
                reduce_only: false,
                fill_ms: 10_000,
                fill_px: Decimal::new(50_000, 2),
                decision_mid_e: Decimal::new(50_000, 2),
                decision_mid_l: Decimal::new(50_000, 2),
            },
            Some(&mk_path),
        );
        tracker.poll_and_emit(
            11_500,
            &mk_book(50_009, 50_011, 2, 11_500),
            &mk_book(50_009, 50_011, 2, 11_500),
            Some(&mk_path),
        );
        assert_eq!(tracker.pending_len(), 1);
        tracker.flush_all(Some(&mk_path));
        assert_eq!(tracker.pending_len(), 0);

        let lines: Vec<serde_json::Value> = fs::read_to_string(&mk_path)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines.len(), MAX_PENDING_MARKOUTS + 3);
        assert_eq!(lines[0]["client_id"], "cid-0");
        assert_eq!(lines[0]["expired_incomplete"], true);
        let frozen = &lines[2];
        assert_eq!(frozen["expired_incomplete"], true);
        assert!(frozen["hl_markout_250ms_bps"].is_null());
        assert!(frozen["hl_markout_1000ms_bps"].is_null());
        let late = lines.last().unwrap();
        assert_eq!(late["hl_coin"], "xyz:META");
        assert_eq!(late["expired_incomplete"], true);
        assert!(late["hl_markout_250ms_bps"].is_null());
        assert!(late["hl_markout_500ms_bps"].is_null());
        assert!((late["hl_markout_1000ms_bps"].as_f64().unwrap() - 2.0).abs() < 1e-6);
        let _ = fs::remove_dir_all(&dir);
    }
}
