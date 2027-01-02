//! Structured telemetry export for remote monitoring.
//!
//! The strategy hands `Copy` records to a bounded channel with `try_send`, so
//! the trading path never blocks or allocates. A background thread serializes
//! records as JSON lines into `<dir>/<session_id>.jsonl`. When the channel is
//! full, records are dropped and counted; the count is reported in snapshots.

use crate::types::events::{EventType, ShmPrivateEventV2};
use serde::Serialize;
use std::fs::OpenOptions;
use std::io::{BufWriter, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, Sender, SyncSender, TrySendError, channel, sync_channel};
use std::time::{SystemTime, UNIX_EPOCH};

#[cfg(feature = "legacy-routes")]
pub(crate) mod basis;

/// Environment variable that enables telemetry export.
pub const TELEMETRY_DIR_ENV: &str = "ALEPH_TELEMETRY_DIR";
const CHANNEL_CAPACITY: usize = 8192;

/// Short Git commit hash embedded at compile time (`ALEPH_GIT_COMMIT`).
pub fn build_git_commit() -> &'static str {
    env!("ALEPH_GIT_COMMIT")
}

/// Cargo build profile embedded at compile time (`ALEPH_BUILD_PROFILE`).
pub fn build_profile() -> &'static str {
    env!("ALEPH_BUILD_PROFILE")
}

/// Compile-time build provenance `(git_commit, build_profile)`.
pub fn build_provenance() -> (&'static str, &'static str) {
    (build_git_commit(), build_profile())
}

/// Session metadata written once when the sink opens.
#[derive(Debug, Clone, Serialize)]
pub struct SessionInfo {
    pub session_id: String,
    pub network: String,
    pub exchange: String,
    pub symbol: String,
    pub market_id: u64,
    pub account: i64,
    pub hedge_account: Option<String>,
}

/// Periodic account and strategy state.
#[derive(Debug, Clone, Copy, Default, Serialize)]
pub struct StrategySnapshot {
    pub equity: f64,
    pub session_start_equity: f64,
    #[serde(flatten, skip_serializing_if = "Option::is_none")]
    pub daily_loss: Option<crate::daily_loss::DailyLossSnapshot>,
    pub available_balance: f64,
    pub margin_usage: f64,
    pub exchange_position: f64,
    pub quote_position: f64,
    pub confirmed_position: f64,
    pub pending_exposure: f64,
    pub worst_case_long: f64,
    pub worst_case_short: f64,
    /// Latest accepted price sample (0 if none); repeated snapshots re-export it.
    pub mid: f64,
    pub mark_source: Option<&'static str>,
    pub mark_sampled_ms: Option<u64>,
    pub mark_feed_ms: Option<u64>,
    pub spread_bps: f64,
    pub adverse_selection: f64,
    /// Signed trade cash flow less fees since session start.
    pub trade_cash_flow: f64,
    pub total_fees: f64,
    pub fill_count: u64,
    pub orders_placed: u64,
    pub orders_rejected: u64,
    pub active_orders: u32,
    /// Fill markout accounting (observational; see strategy markout module).
    pub markout_marked: u64,
    pub markout_expired: u64,
    pub markout_overwritten: u64,
    pub markout_missed: u64,
    pub markout_last_delay_ms: f64,
    /// Bias-corrected EWMA markout in bps; null until warm.
    pub markout_ewma_bps: Option<f64>,
    /// Remaining venue volume quota reported by execution responses (`OPT-05`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub volume_quota_remaining: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub defense_regime: Option<&'static str>,
}

/// One private order or fill event, copied from the V2 ring.
#[derive(Debug, Clone, Copy, Serialize)]
pub struct OrderEventRecord {
    pub kind: &'static str,
    pub sequence: u64,
    pub exchange_ts_ns: u64,
    pub client_order_id: i64,
    pub order_index: i64,
    pub side: &'static str,
    pub price: f64,
    pub size: f64,
    pub remaining: f64,
    pub fill_price: f64,
    pub fill_size: f64,
    pub fee: f64,
    pub trade_id: u64,
    /// Fills only: where `fee` came from (`rate_derived`, `explicit_zero`,
    /// `missing`, `invalid`, `role_unknown` or `unknown` for an older
    /// feeder). `fee` keeps its value; a `missing` fill's 0 is not a known
    /// zero.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fee_source: Option<&'static str>,
}

impl OrderEventRecord {
    pub fn from_event(event: &ShmPrivateEventV2) -> Self {
        let kind = match event.event_type() {
            Some(EventType::OrderCreated) => "created",
            Some(EventType::OrderFilled) => "filled",
            Some(EventType::OrderCanceled) => "canceled",
            Some(EventType::OrderRejected) => "rejected",
            Some(EventType::PrivateStreamLost) => "stream_lost",
            None => "unknown",
        };
        Self {
            kind,
            sequence: event.sequence,
            exchange_ts_ns: event.timestamp_ns,
            client_order_id: event.client_order_id,
            order_index: event.order_index,
            side: if event.is_ask == 1 { "sell" } else { "buy" },
            price: event.order_price,
            size: event.original_size,
            remaining: event.remaining_size,
            fill_price: event.fill_price,
            fill_size: event.fill_size,
            fee: event.fee_paid,
            trade_id: event.trade_id,
            fee_source: (event.event_type() == Some(EventType::OrderFilled))
                .then(|| event.fee_source().as_str()),
        }
    }
}

/// A reconciled hedge IOC fill on the hedge venue. Emitted from the hedge
/// poll path (about 1 Hz, already journaling), not the quoting hot path.
#[derive(Debug, Clone, Serialize)]
pub struct HedgeFillRecord {
    pub venue: &'static str,
    pub client_order_id: String,
    pub side: &'static str,
    pub size: f64,
    pub price: f64,
    /// `fill` when the venue reported the average price, otherwise `limit`
    /// (the journaled worst-case IOC price, a conservative bound).
    pub price_source: &'static str,
    /// Taker fee. Hyperliquid's IOC response does not report the charged
    /// fee, so this is `size * price * configured rate`.
    pub fee: f64,
    /// Always `configured_rate` today: an estimate, not the venue charge.
    pub fee_source: &'static str,
    pub position_after: f64,
}

/// Fixed-capacity inline UTF-8 label (`Copy`, zero heap allocation) for bounded-channel
/// telemetry snapshots such as `worst_residual_pair_id` and `step_size_drift_warning`.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct InlineLabel {
    buf: [u8; 128],
    len: u8,
}

impl Default for InlineLabel {
    fn default() -> Self {
        Self {
            buf: [0; 128],
            len: 0,
        }
    }
}

impl InlineLabel {
    /// Copy `text` into an inline stack buffer, truncating cleanly on a UTF-8 char boundary.
    pub fn from_str_trunc(text: &str) -> Self {
        let mut buf = [0_u8; 128];
        let mut n = text.len().min(buf.len());
        while n > 0 && !text.is_char_boundary(n) {
            n -= 1;
        }
        buf[..n].copy_from_slice(&text.as_bytes()[..n]);
        Self { buf, len: n as u8 }
    }

    pub fn as_str(&self) -> &str {
        let n = usize::from(self.len).min(self.buf.len());
        std::str::from_utf8(&self.buf[..n]).unwrap_or("")
    }
}

impl std::fmt::Debug for InlineLabel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Debug::fmt(self.as_str(), f)
    }
}

impl Serialize for InlineLabel {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

/// Strictly additive M51 portfolio observability fields flattened onto `type = "snapshot"`
/// lines without changing the `StrategySnapshot` layout used by frozen strategies.
#[derive(Debug, Clone, Copy, Default, Serialize)]
pub struct PairBasisSnapshotExt {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub halt_state: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unhedged_residual_usd: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub worst_residual_pair_id: Option<InlineLabel>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub residual_progress_resets: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub arrival_rtt_ms: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub step_size_drift_count: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub step_size_drift_warning: Option<InlineLabel>,
}

#[derive(Debug, Clone, Copy, Serialize)]
struct EnrichedStrategySnapshot {
    #[serde(flatten)]
    base: StrategySnapshot,
    #[serde(flatten)]
    ext: PairBasisSnapshotExt,
}

/// Structured completed pair-basis cycle exported as `type = "pair_basis_cycle"`.
#[derive(Debug, Clone, Serialize)]
pub struct PairBasisCycleRecord {
    pub pair_id: String,
    pub direction: &'static str,
    pub qty: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub realized_edge_bps: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub net_edge_bps: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub est_net_cash_usd: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub first_avg_px: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub second_avg_px: Option<f64>,
    pub exec_ms: u64,
    pub orphan_unwound: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub second_filled: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub residual: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub est_trade_cash_usd: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub est_fee_usd: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gross_notional_usd: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub first_leg: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub first_leg_passive: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cash_fx_basis: Option<&'static str>,
}

#[derive(Debug)]
enum Record {
    Order(OrderEventRecord),
    HedgeFill(HedgeFillRecord),
    Snapshot(StrategySnapshot),
    PairBasisSnapshot(Box<EnrichedStrategySnapshot>),
    PairBasisCycle(PairBasisCycleRecord),
    #[cfg(feature = "legacy-routes")]
    BasisSnapshot(basis::BasisSnapshot),
    #[cfg(feature = "legacy-routes")]
    BasisFills {
        fills: Vec<basis::fills::BasisFill>,
        _slots: tokio::sync::OwnedSemaphorePermit,
    },
    Stopped(Sender<std::io::Result<()>>, serde_json::Value),
}

#[derive(Serialize)]
struct Line<'a, T: Serialize> {
    #[serde(rename = "type")]
    kind: &'a str,
    ts_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    dropped: Option<u64>,
    #[serde(flatten)]
    body: T,
}

fn session_body_with_provenance(
    session: &impl Serialize,
) -> std::io::Result<serde_json::Map<String, serde_json::Value>> {
    let invalid = |msg: String| std::io::Error::new(std::io::ErrorKind::InvalidData, msg);
    let mut map = match serde_json::to_value(session).map_err(|e| invalid(e.to_string()))? {
        serde_json::Value::Object(map) => map,
        _ => {
            return Err(invalid(
                "telemetry session must serialize as a JSON object".into(),
            ));
        }
    };
    for k in ["type", "ts_ms", "dropped", "git_commit", "build_profile"] {
        map.remove(k);
    }
    map.insert("git_commit".into(), build_git_commit().into());
    map.insert("build_profile".into(), build_profile().into());
    Ok(map)
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Cloneable handle; sending never blocks.
#[derive(Clone)]
pub struct TelemetrySink {
    tx: SyncSender<Record>,
    dropped: Arc<AtomicU64>,
    #[cfg(feature = "legacy-routes")]
    fill_slots: Arc<tokio::sync::Semaphore>,
}

impl TelemetrySink {
    /// Open `<dir>/<session_id>.jsonl` (mode 0640) and start the writer thread.
    pub fn open(dir: &Path, session: &SessionInfo) -> std::io::Result<Self> {
        Self::open_record(dir, &session.session_id, session)
    }

    pub(crate) fn open_record(
        dir: &Path,
        session_id: &str,
        session: &impl Serialize,
    ) -> std::io::Result<Self> {
        let session_body = session_body_with_provenance(session)?;
        std::fs::create_dir_all(dir)?;
        let path = dir.join(format!("{session_id}.jsonl"));
        let file = OpenOptions::new()
            .create_new(true)
            .append(true)
            .mode(0o640)
            .open(&path)?;
        let mut out = BufWriter::new(file);
        write_line(&mut out, "session", None, session_body)?;
        out.flush()?;
        let (tx, rx) = sync_channel(CHANNEL_CAPACITY);
        let dropped = Arc::new(AtomicU64::new(0));
        let writer_dropped = Arc::clone(&dropped);
        std::thread::Builder::new()
            .name("telemetry-sink".into())
            .spawn(move || writer_loop(rx, out, path, writer_dropped))?;
        Ok(Self {
            tx,
            dropped,
            #[cfg(feature = "legacy-routes")]
            fill_slots: Arc::new(tokio::sync::Semaphore::new(CHANNEL_CAPACITY)),
        })
    }

    /// Open from `ALEPH_TELEMETRY_DIR`; returns `None` when unset or on error.
    pub fn from_env(session: &SessionInfo) -> Option<Self> {
        Self::from_env_record(&session.session_id, session)
    }

    pub(crate) fn from_env_record(session_id: &str, session: &impl Serialize) -> Option<Self> {
        let dir = std::env::var_os(TELEMETRY_DIR_ENV)?;
        match Self::open_record(Path::new(&dir), session_id, session) {
            Ok(sink) => Some(sink),
            Err(error) => {
                tracing::warn!(%error, "Telemetry export disabled");
                None
            }
        }
    }

    fn send(&self, record: Record) -> bool {
        match self.tx.try_send(record) {
            Ok(()) => true,
            Err(TrySendError::Full(record) | TrySendError::Disconnected(record)) => {
                let count = match record {
                    #[cfg(feature = "legacy-routes")]
                    Record::BasisFills { fills, .. } => fills.len() as u64,
                    _ => 1,
                };
                self.dropped.fetch_add(count, Ordering::Relaxed);
                false
            }
        }
    }

    // One queue entry per verified order, with a separate bound on queued trade rows.
    #[cfg(feature = "legacy-routes")]
    fn send_basis_fills(&self, fills: Vec<basis::fills::BasisFill>) -> bool {
        if fills.is_empty() {
            return false;
        }
        let slots = u32::try_from(fills.len()).ok().and_then(|count| {
            Arc::clone(&self.fill_slots)
                .try_acquire_many_owned(count)
                .ok()
        });
        let Some(slots) = slots else {
            self.dropped
                .fetch_add(fills.len() as u64, Ordering::Relaxed);
            return false;
        };
        self.send(Record::BasisFills {
            fills,
            _slots: slots,
        })
    }

    pub fn order_event(&self, event: &ShmPrivateEventV2) {
        self.send(Record::Order(OrderEventRecord::from_event(event)));
    }

    pub fn hedge_fill(&self, fill: HedgeFillRecord) {
        self.send(Record::HedgeFill(fill));
    }

    pub fn snapshot(&self, snapshot: StrategySnapshot) {
        self.send(Record::Snapshot(snapshot));
    }

    /// Emit a `type = "snapshot"` line with additive M51 pair-basis portfolio fields.
    pub fn pair_basis_snapshot(&self, snapshot: StrategySnapshot, ext: PairBasisSnapshotExt) {
        self.send(Record::PairBasisSnapshot(Box::new(
            EnrichedStrategySnapshot {
                base: snapshot,
                ext,
            },
        )));
    }

    /// Emit a `type = "pair_basis_cycle"` line for a completed paired execution step.
    pub fn pair_basis_cycle(&self, cycle: PairBasisCycleRecord) {
        self.send(Record::PairBasisCycle(cycle));
    }

    /// Drain queued records and persist the final marker before shutdown.
    /// Only shutdown may wait for queue capacity; trading sends remain nonblocking.
    pub async fn stopped(&self) -> std::io::Result<()> {
        self.stopped_with(serde_json::json!({})).await
    }

    async fn stopped_with(&self, details: serde_json::Value) -> std::io::Result<()> {
        let tx = self.tx.clone();
        tokio::task::spawn_blocking(move || {
            let (done, completed) = channel();
            let disconnected =
                || std::io::Error::new(std::io::ErrorKind::BrokenPipe, "Telemetry writer stopped");
            tx.send(Record::Stopped(done, details))
                .map_err(|_| disconnected())?;
            completed.recv().map_err(|_| disconnected())?
        })
        .await
        .map_err(std::io::Error::other)?
    }

    pub fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }
}

fn write_line<T: Serialize>(
    out: &mut impl Write,
    kind: &str,
    dropped: Option<u64>,
    body: T,
) -> std::io::Result<()> {
    serde_json::to_writer(
        &mut *out,
        &Line {
            kind,
            ts_ms: now_ms(),
            dropped,
            body,
        },
    )?;
    out.write_all(b"\n")
}

fn writer_loop(
    rx: Receiver<Record>,
    mut out: BufWriter<std::fs::File>,
    path: PathBuf,
    dropped: Arc<AtomicU64>,
) {
    // Fills and lifecycle events are flushed immediately so a remote reader
    // sees them within one poll; snapshots ride along with the next flush.
    while let Ok(record) = rx.recv() {
        let result = match record {
            Record::Order(event) => {
                write_line(&mut out, "order", None, event).and_then(|()| out.flush())
            }
            Record::HedgeFill(fill) => {
                write_line(&mut out, "hedge_fill", None, fill).and_then(|()| out.flush())
            }
            Record::Snapshot(snapshot) => write_line(
                &mut out,
                "snapshot",
                Some(dropped.load(Ordering::Relaxed)),
                snapshot,
            )
            .and_then(|()| out.flush()),
            Record::PairBasisSnapshot(snapshot) => write_line(
                &mut out,
                "snapshot",
                Some(dropped.load(Ordering::Relaxed)),
                snapshot,
            )
            .and_then(|()| out.flush()),
            Record::PairBasisCycle(cycle) => {
                write_line(&mut out, "pair_basis_cycle", None, cycle).and_then(|()| out.flush())
            }
            #[cfg(feature = "legacy-routes")]
            Record::BasisFills { fills, _slots } => fills
                .into_iter()
                .try_for_each(|fill| write_line(&mut out, "basis_fill", None, fill))
                .and_then(|()| out.flush()),
            #[cfg(feature = "legacy-routes")]
            Record::BasisSnapshot(snapshot) => write_line(
                &mut out,
                "basis_snapshot",
                Some(dropped.load(Ordering::Relaxed)),
                snapshot,
            )
            .and_then(|()| out.flush()),
            Record::Stopped(done, details) => {
                let result = write_line(&mut out, "stopped", None, details)
                    .and_then(|()| out.flush())
                    .and_then(|()| out.get_ref().sync_data());
                let _ = done.send(result);
                return;
            }
        };
        if let Err(error) = result {
            tracing::warn!(path=%path.display(), %error, "Telemetry write failed; export stopped");
            break;
        }
    }
    let _ = out.get_ref().sync_data();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session(id: &str) -> SessionInfo {
        SessionInfo {
            session_id: id.into(),
            network: "Testnet".into(),
            exchange: "lighter".into(),
            symbol: "ETH".into(),
            market_id: 0,
            account: 7,
            hedge_account: None,
        }
    }

    fn wait_for_lines(path: &Path, n: usize) -> Vec<serde_json::Value> {
        for _ in 0..200 {
            let text = std::fs::read_to_string(path).unwrap_or_default();
            let lines: Vec<_> = text
                .lines()
                .map(|l| serde_json::from_str(l).unwrap())
                .collect();
            if lines.len() >= n {
                return lines;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        panic!("timed out waiting for {n} telemetry lines");
    }

    #[tokio::test]
    async fn writes_session_order_snapshot_and_stop_lines() {
        let dir = std::env::temp_dir().join(format!("aleph-telemetry-{}", uuid::Uuid::new_v4()));
        let sink = TelemetrySink::open(&dir, &session("s1")).unwrap();
        let fill = ShmPrivateEventV2::order_filled_with(crate::types::OrderFilledV2Params {
            sequence: 9,
            exchange_id: 2,
            symbol_id: 1,
            exchange_order_id: 55,
            client_order_id: 1001,
            order_index: 77,
            fill_price: 2500.5,
            fill_size: 0.02,
            remaining_size: 0.0,
            fee_paid: -0.001,
            is_ask: true,
            timestamp_ns: 123,
            trade_id: 4242,
        });
        sink.order_event(&fill);
        sink.snapshot(StrategySnapshot {
            equity: 1000.0,
            fill_count: 1,
            ..Default::default()
        });
        sink.hedge_fill(HedgeFillRecord {
            venue: "hyperliquid",
            client_order_id: "0xabc".into(),
            side: "buy",
            size: 0.02,
            price: 2501.0,
            price_source: "fill",
            fee: 0.0225,
            fee_source: "configured_rate",
            position_after: 0.02,
        });
        sink.stopped().await.unwrap();
        let lines = wait_for_lines(&dir.join("s1.jsonl"), 5);
        assert_eq!(lines[0]["type"], "session");
        assert_eq!(lines[0]["symbol"], "ETH");
        assert_eq!(lines[1]["type"], "order");
        assert_eq!(lines[1]["kind"], "filled");
        assert_eq!(lines[1]["side"], "sell");
        assert_eq!(lines[1]["trade_id"], 4242);
        assert_eq!(lines[1]["fill_price"], 2500.5);
        assert_eq!(lines[2]["type"], "snapshot");
        assert_eq!(lines[2]["equity"], 1000.0);
        assert_eq!(lines[2]["dropped"], 0);
        assert_eq!(lines[3]["type"], "hedge_fill");
        assert_eq!(lines[3]["venue"], "hyperliquid");
        assert_eq!(lines[3]["side"], "buy");
        assert_eq!(lines[3]["price_source"], "fill");
        assert_eq!(lines[3]["fee_source"], "configured_rate");
        assert_eq!(lines[4]["type"], "stopped");
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// The cost fixture ingested by deploy/oasis/test_telemetry_store.py is
    /// produced by this writer, so both sides share one record format. Set
    /// ALEPH_WRITE_COST_FIXTURE=1 to regenerate it after a format change.
    #[tokio::test]
    async fn cost_fixture_matches_the_writer() {
        let dir = std::env::temp_dir().join(format!("aleph-cost-{}", uuid::Uuid::new_v4()));
        let mut info = session("cost");
        info.hedge_account = Some("0x00000000000000000000000000000000000000aa".into());
        let sink = TelemetrySink::open(&dir, &info).unwrap();
        // Lighter buys 0.1 @ 2000 and sells it @ 2010 (maker rebate), each
        // labeled as a current feeder labels an explicit rate.
        for (seq, is_ask, price, trade) in [(1, false, 2000.0, 11), (2, true, 2010.0, 12)] {
            sink.order_event(
                &ShmPrivateEventV2::order_filled_with(crate::types::OrderFilledV2Params {
                    sequence: seq,
                    exchange_id: 2,
                    symbol_id: 1,
                    exchange_order_id: 50 + seq,
                    client_order_id: 100 + seq as i64,
                    order_index: 7,
                    fill_price: price,
                    fill_size: 0.1,
                    remaining_size: 0.0,
                    fee_paid: -0.002,
                    is_ask,
                    timestamp_ns: 0,
                    trade_id: trade,
                })
                .with_fee_source(crate::types::events::FeeSource::RateDerived),
            );
        }
        // Hedge: sell 0.1 with a reported fill price, buy back at the IOC
        // limit bound, then open 0.05 that stays unmarked.
        for (cloid, side, price, source, size, after) in [
            ("0x01", "sell", 2001.0, "fill", 0.1, -0.1),
            ("0x02", "buy", 2012.0, "limit", 0.1, 0.0),
            ("0x03", "sell", 2009.0, "fill", 0.05, -0.05),
        ] {
            sink.hedge_fill(HedgeFillRecord {
                venue: "hyperliquid",
                client_order_id: cloid.into(),
                side,
                size,
                price,
                price_source: source,
                fee: size * price * 4.5 / 10_000.0,
                fee_source: "configured_rate",
                position_after: after,
            });
        }
        // No valid price sample yet: exported mid is 0, not a placeholder.
        sink.snapshot(StrategySnapshot {
            equity: 1000.0,
            session_start_equity: 1000.0,
            ..Default::default()
        });
        sink.stopped().await.unwrap();
        check_fixture(&dir, "cost", "cost_session.jsonl");
    }

    /// An open Lighter position marked by one external sample, re-exported
    /// by a later snapshot: the evidence fields must not move.
    #[tokio::test]
    async fn mark_fixture_matches_the_writer() {
        let dir = std::env::temp_dir().join(format!("aleph-mark-{}", uuid::Uuid::new_v4()));
        let sink = TelemetrySink::open(&dir, &session("mark")).unwrap();
        sink.order_event(
            &ShmPrivateEventV2::order_filled_with(crate::types::OrderFilledV2Params {
                sequence: 1,
                exchange_id: 2,
                symbol_id: 1,
                exchange_order_id: 51,
                client_order_id: 101,
                order_index: 7,
                fill_price: 2000.0,
                fill_size: 0.1,
                remaining_size: 0.0,
                fee_paid: -0.002,
                is_ask: false,
                timestamp_ns: 0,
                trade_id: 11,
            })
            .with_fee_source(crate::types::events::FeeSource::RateDerived),
        );
        let marked = StrategySnapshot {
            equity: 1000.0,
            session_start_equity: 1000.0,
            exchange_position: 0.1,
            mid: 2005.0,
            mark_source: Some("external_median"),
            mark_sampled_ms: Some(1_500),
            mark_feed_ms: Some(1_400),
            ..Default::default()
        };
        sink.snapshot(marked);
        sink.snapshot(marked);
        sink.stopped().await.unwrap();
        check_fixture(&dir, "mark", "mark_session.jsonl");
    }

    #[tokio::test]
    async fn restarted_daily_loss_fixture_matches_the_writer() {
        use crate::daily_loss::DailyLossGuard;
        use chrono::Datelike;

        let dir = std::env::temp_dir().join(format!("aleph-daily-{}", uuid::Uuid::new_v4()));
        let state = dir.join("daily-loss.json");
        let day = chrono::DateTime::UNIX_EPOCH.date_naive().num_days_from_ce() + 20_000;
        let mut first = DailyLossGuard::open(Some(state.clone()), 0.047, 1000.0, day).unwrap();
        first.check(968.0, day).unwrap();
        drop(first);

        let mut restarted = DailyLossGuard::open(Some(state), 0.047, 968.0, day).unwrap();
        let sink = TelemetrySink::open(&dir, &session("restarted_daily_loss")).unwrap();
        for equity in [968.0, 957.0] {
            restarted.check(equity, day).unwrap();
            sink.snapshot(StrategySnapshot {
                equity,
                session_start_equity: 968.0,
                daily_loss: Some(restarted.snapshot()),
                ..Default::default()
            });
        }
        sink.stopped().await.unwrap();
        check_fixture(&dir, "restarted_daily_loss", "restarted_daily_loss.jsonl");
    }

    /// The Go feeder's own V2 bytes (feeder/exchanges
    /// TestPrivateTradeFeeSourceRingFixture), read by the production ring
    /// reader and exported by the sink. The JSONL is the store's input
    /// fixture, so the chain Go writer -> Rust reader -> JSONL -> SQLite is
    /// checked end to end on recorded bytes.
    #[tokio::test]
    async fn v2_fee_source_fixture_matches_the_feeder() {
        use crate::shm_event_reader::ShmEventReaderV2;
        use crate::types::events::FeeSource;
        let slots = std::fs::read(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("src/types/events/v2_fee_sources.bin"),
        )
        .unwrap();
        assert_eq!(slots.len(), 8 * 128);
        // A ring file as the feeder maps it: write_idx 8, generation even.
        let ring = std::env::temp_dir().join(format!("aleph-v2-{}", uuid::Uuid::new_v4()));
        let mut bytes = vec![0u8; 64 + 1024 * 128];
        bytes[..8].copy_from_slice(&8u64.to_le_bytes());
        bytes[64..64 + slots.len()].copy_from_slice(&slots);
        std::fs::write(&ring, &bytes).unwrap();
        let mut reader = ShmEventReaderV2::new(&ring).unwrap();
        let events: Vec<_> = std::iter::from_fn(|| reader.try_read()).collect();
        std::fs::remove_file(&ring).unwrap();
        assert!(!reader.take_integrity_loss());
        let sources: Vec<_> = events.iter().map(|e| e.fee_source()).collect();
        assert_eq!(
            sources,
            [
                FeeSource::RateDerived,
                FeeSource::RateDerived,
                FeeSource::ExplicitZero,
                FeeSource::RateDerived,
                FeeSource::Missing,
                FeeSource::Invalid,
                FeeSource::RoleUnknown,
                FeeSource::Unknown,
            ]
        );
        // fee_paid keeps the feeder's numbers: maker 20 ppm, taker 400 ppm
        // on 0.01 @ 2000.5; zero, missing and the older writer read as 0.
        const WANT: [f64; 8] = [
            0.0004001,
            0.008002,
            0.0,
            -0.000500125,
            0.0,
            0.00005001250000000001,
            0.0004001,
            0.0,
        ];
        let fees: Vec<_> = events.iter().map(|e| e.fee_paid).collect();
        for (fee, want) in fees.iter().zip(WANT) {
            assert!((fee - want).abs() < 1e-15, "{fees:?}");
        }
        let dir = std::env::temp_dir().join(format!("aleph-v2fee-{}", uuid::Uuid::new_v4()));
        let sink = TelemetrySink::open(&dir, &session("fee_sources")).unwrap();
        for event in &events {
            sink.order_event(event);
        }
        sink.stopped().await.unwrap();
        check_fixture(&dir, "fee_sources", "fee_source_session.jsonl");
    }

    /// Compare a writer-produced session with its checked-in fixture.
    /// Normalization rule: record `ts_ms` (wall write time) becomes
    /// 1000 * (line number); every other field, including mark evidence
    /// times, is kept as written. `ALEPH_WRITE_FIXTURES=1` regenerates.
    fn check_fixture(dir: &Path, session_id: &str, fixture: &str) {
        let produced = std::fs::read_to_string(dir.join(format!("{session_id}.jsonl"))).unwrap();
        std::fs::remove_dir_all(dir).unwrap();
        let normalize = |text: &str| -> Vec<serde_json::Value> {
            text.lines()
                .enumerate()
                .map(|(i, line)| {
                    let mut value: serde_json::Value = serde_json::from_str(line).unwrap();
                    value["ts_ms"] = (1_000 * (i as u64 + 1)).into();
                    if value.get("type").and_then(serde_json::Value::as_str) == Some("session")
                        && let Some(obj) = value.as_object_mut()
                    {
                        obj.remove("git_commit");
                        obj.remove("build_profile");
                    }
                    value
                })
                .collect()
        };
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("deploy/oasis/fixtures")
            .join(fixture);
        if std::env::var_os("ALEPH_WRITE_FIXTURES").is_some() {
            let lines: Vec<String> = normalize(&produced)
                .iter()
                .map(|value| serde_json::to_string(value).unwrap())
                .collect();
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, lines.join("\n") + "\n").unwrap();
        }
        let expected = std::fs::read_to_string(&path).expect("writer fixture missing");
        // Expected lines already carry normalized ts_ms; normalizing again is
        // idempotent.
        assert_eq!(normalize(&produced), normalize(&expected));
    }

    #[tokio::test]
    async fn shutdown_drains_a_full_queue_before_acknowledging_persistence() {
        let path = std::env::temp_dir().join(format!("aleph-drain-{}", uuid::Uuid::new_v4()));
        let file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&path)
            .unwrap();
        let (tx, rx) = sync_channel(1);
        let dropped = Arc::new(AtomicU64::new(0));
        let sink = TelemetrySink {
            tx,
            dropped: Arc::clone(&dropped),
            #[cfg(feature = "legacy-routes")]
            fill_slots: Arc::new(tokio::sync::Semaphore::new(CHANNEL_CAPACITY)),
        };
        sink.snapshot(StrategySnapshot {
            equity: 123.0,
            ..Default::default()
        });
        let shutdown = tokio::spawn(async move { sink.stopped().await });
        tokio::task::yield_now().await;
        assert!(!shutdown.is_finished());
        let writer_path = path.clone();
        let writer_dropped = Arc::clone(&dropped);
        let writer = std::thread::spawn(move || {
            writer_loop(rx, BufWriter::new(file), writer_path, writer_dropped);
        });
        shutdown.await.unwrap().unwrap();
        // No polling: a successful shutdown must make both records readable.
        let text = std::fs::read_to_string(&path).unwrap();
        let lines: Vec<serde_json::Value> = text
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0]["equity"], 123.0);
        assert_eq!(lines[1]["type"], "stopped");
        assert_eq!(dropped.load(Ordering::Relaxed), 0);
        writer.join().unwrap();
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn refuses_to_overwrite_existing_session_file() {
        let dir = std::env::temp_dir().join(format!("aleph-telemetry-{}", uuid::Uuid::new_v4()));
        let _first = TelemetrySink::open(&dir, &session("dup")).unwrap();
        assert!(TelemetrySink::open(&dir, &session("dup")).is_err());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn writes_additive_pair_basis_cycle_and_m51_snapshot_without_legacy_drift() {
        let dir = std::env::temp_dir().join(format!("aleph-m51-tel-{}", uuid::Uuid::new_v4()));
        let mut info = session("m51");
        info.exchange = "pair_basis_portfolio".into();
        info.symbol = "multivenue_34sym".into();
        info.hedge_account = Some("multi_venue".into());
        let sink = TelemetrySink::open(&dir, &info).unwrap();

        // Legacy snapshot must NOT emit any M51 keys (strict backward compatibility).
        sink.snapshot(StrategySnapshot {
            equity: 1000.0,
            session_start_equity: 1000.0,
            defense_regime: Some("normal"),
            ..Default::default()
        });

        // Structured pair_basis_cycle line with all required fields.
        sink.pair_basis_cycle(PairBasisCycleRecord {
            pair_id: "xyz_io_nvda".into(),
            direction: "enter_long_primary",
            qty: 0.5,
            realized_edge_bps: Some(12.5),
            net_edge_bps: Some(8.9),
            est_net_cash_usd: Some(0.089),
            first_avg_px: Some(100.0),
            second_avg_px: Some(100.125),
            exec_ms: 42,
            orphan_unwound: 0.0,
            kind: Some("enter"),
            second_filled: Some(0.5),
            residual: Some(0.0),
            est_trade_cash_usd: Some(0.125),
            est_fee_usd: Some(0.036),
            gross_notional_usd: Some(100.0625),
            first_leg: Some("hedge"),
            first_leg_passive: Some(false),
            cash_fx_basis: Some("same_settlement_at_par"),
        });

        // Enriched M51 portfolio snapshot preserves all legacy snapshot fields + additive M51 keys.
        sink.pair_basis_snapshot(
            StrategySnapshot {
                equity: 1000.089,
                session_start_equity: 1000.0,
                confirmed_position: 0.25,
                pending_exposure: 50.0,
                defense_regime: Some("halt"),
                ..Default::default()
            },
            PairBasisSnapshotExt {
                halt_state: Some("uncertain_fail_closed"),
                unhedged_residual_usd: Some(37.5),
                worst_residual_pair_id: Some(InlineLabel::from_str_trunc("arcus_xyz_wdc")),
                residual_progress_resets: Some(2),
                arrival_rtt_ms: Some(18.75),
                step_size_drift_count: Some(1),
                step_size_drift_warning: Some(InlineLabel::from_str_trunc(
                    "arcus_xyz_wdc:primary 0.001->0.0000001",
                )),
            },
        );
        sink.stopped().await.unwrap();

        let lines = wait_for_lines(&dir.join("m51.jsonl"), 5);
        assert_eq!(lines[0]["type"], "session");

        // Legacy snapshot has zero M51 keys.
        assert_eq!(lines[1]["type"], "snapshot");
        assert!(lines[1].get("halt_state").is_none());
        assert!(lines[1].get("unhedged_residual_usd").is_none());
        assert!(lines[1].get("worst_residual_pair_id").is_none());

        // Structured cycle line.
        assert_eq!(lines[2]["type"], "pair_basis_cycle");
        assert_eq!(lines[2]["pair_id"], "xyz_io_nvda");
        assert_eq!(lines[2]["direction"], "enter_long_primary");
        assert_eq!(lines[2]["qty"], 0.5);
        assert_eq!(lines[2]["realized_edge_bps"], 12.5);
        assert_eq!(lines[2]["net_edge_bps"], 8.9);
        assert_eq!(lines[2]["est_net_cash_usd"], 0.089);
        assert_eq!(lines[2]["first_avg_px"], 100.0);
        assert_eq!(lines[2]["second_avg_px"], 100.125);
        assert_eq!(lines[2]["exec_ms"], 42);
        assert_eq!(lines[2]["orphan_unwound"], 0.0);
        assert_eq!(lines[2]["gross_notional_usd"], 100.0625);

        // Enriched M51 snapshot line.
        assert_eq!(lines[3]["type"], "snapshot");
        assert_eq!(lines[3]["dropped"], 0);
        assert_eq!(lines[3]["defense_regime"], "halt");
        assert_eq!(lines[3]["confirmed_position"], 0.25);
        assert_eq!(lines[3]["halt_state"], "uncertain_fail_closed");
        assert_eq!(lines[3]["unhedged_residual_usd"], 37.5);
        assert_eq!(lines[3]["worst_residual_pair_id"], "arcus_xyz_wdc");
        assert_eq!(lines[3]["residual_progress_resets"], 2);
        assert_eq!(lines[3]["arrival_rtt_ms"], 18.75);
        assert_eq!(lines[3]["step_size_drift_count"], 1);
        assert_eq!(
            lines[3]["step_size_drift_warning"],
            "arcus_xyz_wdc:primary 0.001->0.0000001"
        );
        assert_eq!(lines[4]["type"], "stopped");
        std::fs::remove_dir_all(dir).unwrap();
    }
}

#[cfg(test)]
#[path = "telemetry_sink_provenance_tests.rs"]
mod provenance_tests;
