pub(super) mod fills;
mod lighter_pending;
use super::{Record, TelemetrySink};
use crate::daily_loss::{DailyLossGuard, DailyLossSnapshot};
use crate::strategy::sequential_basis::EntropyLighterConfig;
#[cfg(test)]
pub(crate) use fills::MAX_PENDING_HL_FILLS;
pub(crate) use fills::PendingHlFill;
pub(crate) use lighter_pending::{PendingLighterFills, SettledLighterFill};
use rust_decimal::Decimal;
use serde::Serialize;

#[derive(Debug, Serialize)]
pub(super) struct BasisSnapshot {
    observed_ms: u64,
    exchange_position: Decimal,
    hedge_exchange_position: Decimal,
    confirmed_position: Option<Decimal>,
    primary_equity: f64,
    hedge_equity: Option<f64>,
    equity: Option<f64>,
    session_start_equity: f64,
    #[serde(flatten)]
    daily_loss: DailyLossSnapshot,
}

pub(crate) struct BasisTelemetry {
    sink: TelemetrySink,
    session_id: String,
    primary_venue: &'static str,
    primary_account: Option<u8>,
    primary_account_id: Option<String>,
    primary_market: u32,
    hedge_account: i64,
    hedge_market: i64,
    start_equity: f64,
    last_snapshot_ms: Option<u64>,
    last_pair_ms: Option<u64>,
    pending_hl_fills: std::sync::Mutex<std::collections::VecDeque<fills::PendingHlFill>>,
    pub(crate) pending_lighter: parking_lot::Mutex<PendingLighterFills>,
}

fn route(dex: &str) -> Option<(&'static str, &'static str, Option<&'static str>)> {
    match dex {
        "arcus" => Some((
            "arcus_lighter_basis",
            "arcus",
            Some("aleph-tx-arcus-core-mu"),
        )),
        "xyz" => Some((
            "trade_xyz_lighter_basis",
            "trade_xyz",
            Some("aleph-tx-xyz-lighter"),
        )),
        "io" => Some(("entropy_lighter_basis", "entropy", None)),
        _ => None,
    }
}

fn canonical_hl_account(addr: &str) -> Option<String> {
    let trimmed = addr.trim();
    let hex = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))?;
    (hex.len() == 40 && hex.bytes().all(|b| b.is_ascii_hexdigit()))
        .then(|| format!("0x{}", hex.to_ascii_lowercase()))
}

fn owned_unit<'a>(expected: Option<&'a str>, cgroups: &str) -> Option<&'a str> {
    let unit = expected?;
    cgroups
        .lines()
        .filter_map(|line| line.splitn(3, ':').nth(2))
        .flat_map(|path| path.split('/'))
        .any(|component| component.strip_suffix(".service") == Some(unit))
        .then_some(unit)
}

impl BasisTelemetry {
    pub(crate) fn from_env(
        cfg: &EntropyLighterConfig,
        primary_market: u32,
        primary_account: Option<u8>,
        lighter_account: i64,
        start_equity: f64,
    ) -> Option<Self> {
        let dir = std::env::var_os(super::TELEMETRY_DIR_ENV)?;
        Self::open(
            std::path::Path::new(&dir),
            cfg,
            primary_market,
            primary_account,
            lighter_account,
            start_equity,
        )
    }

    pub(crate) fn from_env_with_primary_account_id(
        cfg: &EntropyLighterConfig,
        primary_market: u32,
        primary_account_id: Option<&str>,
        lighter_account: i64,
        start_equity: f64,
    ) -> Option<Self> {
        let dir = std::env::var_os(super::TELEMETRY_DIR_ENV)?;
        Self::open_with_primary_account_id(
            std::path::Path::new(&dir),
            cfg,
            primary_market,
            primary_account_id,
            lighter_account,
            start_equity,
        )
    }

    pub(crate) fn open(
        dir: &std::path::Path,
        cfg: &EntropyLighterConfig,
        primary_market: u32,
        primary_account: Option<u8>,
        lighter_account: i64,
        start_equity: f64,
    ) -> Option<Self> {
        let primary_account_id = primary_account.map(|account| account.to_string());
        Self::open_with_ids(
            dir,
            cfg,
            primary_market,
            primary_account,
            primary_account_id,
            lighter_account,
            start_equity,
        )
    }

    pub(crate) fn open_with_primary_account_id(
        dir: &std::path::Path,
        cfg: &EntropyLighterConfig,
        primary_market: u32,
        primary_account_id: Option<&str>,
        lighter_account: i64,
        start_equity: f64,
    ) -> Option<Self> {
        let (_, venue, _) = route(&cfg.hl_dex)?;
        let (primary_account, normalized_id) = if venue == "arcus" {
            let parsed = primary_account_id.and_then(|raw| raw.trim().parse::<u8>().ok());
            (parsed, parsed.map(|id| id.to_string()))
        } else {
            (None, primary_account_id.and_then(canonical_hl_account))
        };
        Self::open_with_ids(
            dir,
            cfg,
            primary_market,
            primary_account,
            normalized_id,
            lighter_account,
            start_equity,
        )
    }

    fn open_with_ids(
        dir: &std::path::Path,
        cfg: &EntropyLighterConfig,
        primary_market: u32,
        primary_account: Option<u8>,
        primary_account_id: Option<String>,
        lighter_account: i64,
        start_equity: f64,
    ) -> Option<Self> {
        let (exchange, primary_venue, expected_unit) = route(&cfg.hl_dex)?;
        let cgroups = std::fs::read_to_string("/proc/self/cgroup").unwrap_or_default();
        let id = uuid::Uuid::new_v4().to_string();
        let meta = serde_json::json!({
            "session_id": id, "exchange": exchange, "network": cfg.network,
            "symbol": cfg.hl_coin, "market_id": primary_market, "account": primary_account,
            "primary_account_id": primary_account_id.as_deref(),
            "primary_market_id": primary_market.to_string(), "hedge_market_id": cfg.lighter_market_id.to_string(),
            "hedge_account": lighter_account.to_string(), "systemd_unit": owned_unit(expected_unit, &cgroups),
        });
        Some(Self {
            sink: TelemetrySink::open_record(dir, &id, &meta)
                .inspect_err(|error| tracing::warn!(%error, "Basis telemetry export disabled"))
                .ok()?,
            session_id: id,
            primary_venue,
            primary_account,
            primary_account_id,
            primary_market,
            hedge_account: lighter_account,
            hedge_market: cfg.lighter_market_id,
            start_equity,
            last_snapshot_ms: None,
            last_pair_ms: None,
            pending_hl_fills: std::sync::Mutex::new(std::collections::VecDeque::new()),
            pending_lighter: Default::default(),
        })
    }

    /// Only called after the account watermark and owned-position checks accept both legs.
    pub(crate) fn observe(
        &mut self,
        now_ms: u64,
        primary_position: Decimal,
        hedge_position: Decimal,
        primary_equity: f64,
        fresh_hedge_equity: Option<f64>,
        daily_loss: &DailyLossGuard,
    ) {
        let recent = |last: Option<u64>| last.is_some_and(|t| now_ms >= t && now_ms - t < 5_000);
        if recent(self.last_snapshot_ms)
            && (fresh_hedge_equity.is_none() || recent(self.last_pair_ms))
        {
            return;
        }
        self.last_snapshot_ms = Some(now_ms);
        if fresh_hedge_equity.is_some() {
            self.last_pair_ms = Some(now_ms);
        }
        self.sink.send(Record::BasisSnapshot(BasisSnapshot {
            observed_ms: now_ms,
            exchange_position: primary_position,
            hedge_exchange_position: hedge_position,
            confirmed_position: primary_position.checked_add(hedge_position),
            primary_equity,
            hedge_equity: fresh_hedge_equity,
            equity: fresh_hedge_equity.map(|hedge| hedge + primary_equity),
            session_start_equity: self.start_equity,
            daily_loss: daily_loss.snapshot(),
        }));
    }

    pub(crate) async fn stopped(self) {
        let coverage = self.pending_lighter.into_inner().stopped_record();
        if let Err(error) = self.sink.stopped_with(coverage).await {
            tracing::warn!(%error, "Unable to flush final basis telemetry");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn route_and_systemd_owner_are_independent_evidence() {
        let cgroup = "0::/system.slice/aleph-tx-xyz-lighter.service\n";
        for (dex, name, expected_owner) in [
            (
                "xyz",
                "trade_xyz_lighter_basis",
                Some("aleph-tx-xyz-lighter"),
            ),
            ("io", "entropy_lighter_basis", None),
            ("arcus", "arcus_lighter_basis", None),
        ] {
            let (exchange, _, unit) = route(dex).unwrap();
            assert_eq!(exchange, name);
            assert_eq!(owned_unit(unit, cgroup), expected_owner);
            assert_eq!(owned_unit(unit, "0::/user.slice/session-1.scope"), None);
        }
        assert!(route("unknown").is_none());
    }

    #[tokio::test]
    async fn records_only_accepted_positions_and_fresh_equity_pairs() {
        let dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        let meta = serde_json::json!({"exchange":"trade_xyz_lighter_basis"});
        let mut telemetry = BasisTelemetry {
            sink: TelemetrySink::open_record(&dir, "fixture", &meta).unwrap(),
            session_id: "fixture".to_owned(),
            primary_venue: "trade_xyz",
            primary_account: None,
            primary_account_id: None,
            primary_market: 42,
            hedge_account: 7,
            hedge_market: 9,
            start_equity: 150.0,
            last_snapshot_ms: None,
            last_pair_ms: None,
            pending_hl_fills: std::sync::Mutex::new(std::collections::VecDeque::new()),
            pending_lighter: Default::default(),
        };
        let loss = DailyLossGuard::open(None, 0.05, 150.0, 730120).unwrap();
        for (t, hedge_equity) in [
            (1000, None),
            (1100, Some(50.0)),
            (1150, Some(50.0)),
            (7000, None),
        ] {
            telemetry.observe(t, Decimal::ONE, -Decimal::ONE, 100.0, hedge_equity, &loss);
        }
        telemetry.stopped().await;
        let lines: Vec<serde_json::Value> = std::fs::read_to_string(dir.join("fixture.jsonl"))
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(
            lines
                .iter()
                .map(|l| l["type"].as_str().unwrap())
                .collect::<Vec<_>>(),
            [
                "session",
                "basis_snapshot",
                "basis_snapshot",
                "basis_snapshot",
                "stopped"
            ]
        );
        assert_eq!(lines[1]["observed_ms"], 1000);
        assert!(lines[1]["equity"].is_null());
        assert_eq!(lines[2]["equity"], 150.0);
        assert_eq!(lines[2]["exchange_position"], 1.0);
        assert_eq!(lines[2]["hedge_exchange_position"], -1.0);
        assert_eq!(lines[2]["confirmed_position"], 0.0);
        assert!(lines[3]["hedge_equity"].is_null());
        assert!(lines[3].get("fills").is_none());
        std::fs::remove_dir_all(dir).unwrap();
    }
}

#[cfg(test)]
#[path = "basis/fill_queue_tests.rs"]
mod fill_queue_tests;
