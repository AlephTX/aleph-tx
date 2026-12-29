//! Read-only shadow and JSONL replay runner for Track 01 (`01_quant_profit`),
//! Track 02 (`02_hedge_arbitrage`), and Track 03 (`03_incentive_turnover`).

pub(crate) mod depth;
#[cfg(test)]
mod ledger_tests;
mod replay;
mod shm;
#[cfg(test)]
mod tests;

use crate::shm_reader::{NUM_EXCHANGES, NUM_SYMBOLS, ShmBboMessage, ShmReader};
use crate::strategy::track_shadow::{
    Track01ShadowConfig, Track01ShadowReport, Track02ShadowConfig, Track02ShadowReport,
    Track03ShadowConfig, Track03ShadowReport, utc_day_from_ms,
};
use aleph_domain::SystemClock;
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

pub use replay::{run_replay, run_replay_with_ledger};
pub use shm::{run_shm, run_shm_with_clock};

const USAGE: &str = "Usage: track01_track02_shadow --track <1|2|3> --config <path.toml> (--check | --replay <events.jsonl> [--ledger-out <path.ndjson>] | --shm-path <path> --duration-secs <u64> [--num-symbols <usize>])";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrackKind {
    Track01,
    Track02,
    Track03,
}

#[derive(Debug, PartialEq, Eq)]
pub enum RunMode {
    Check,
    Replay {
        path: PathBuf,
        ledger_out: Option<PathBuf>,
    },
    Shm {
        path: String,
        duration_secs: u64,
        num_symbols: usize,
    },
}

#[derive(Debug, PartialEq, Eq)]
pub struct CliArgs {
    pub track: TrackKind,
    pub config: PathBuf,
    pub mode: RunMode,
}

/// Parse CLI flags for `track01_track02_shadow`.
pub fn parse_args(args: &[String]) -> Result<CliArgs> {
    let mut track: Option<TrackKind> = None;
    let mut config: Option<PathBuf> = None;
    let mut check = false;
    let mut replay: Option<PathBuf> = None;
    let mut ledger_out: Option<PathBuf> = None;
    let mut shm_path: Option<String> = None;
    let mut duration_secs: Option<u64> = None;
    let mut num_symbols: usize = NUM_SYMBOLS;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--track" => {
                i += 1;
                let val = args.get(i).context("missing --track value")?;
                track = Some(match val.as_str() {
                    "1" => TrackKind::Track01,
                    "2" => TrackKind::Track02,
                    "3" => TrackKind::Track03,
                    other => bail!("invalid --track '{other}', expected 1, 2, or 3\n{USAGE}"),
                });
            }
            "--config" => {
                i += 1;
                let val = args.get(i).context("missing --config path")?;
                config = Some(PathBuf::from(val));
            }
            "--check" => {
                check = true;
            }
            "--replay" => {
                i += 1;
                let val = args.get(i).context("missing --replay path")?;
                replay = Some(PathBuf::from(val));
            }
            "--ledger-out" => {
                i += 1;
                let val = args.get(i).context("missing --ledger-out path")?;
                ledger_out = Some(PathBuf::from(val));
            }
            "--shm-path" => {
                i += 1;
                let val = args.get(i).context("missing --shm-path value")?;
                shm_path = Some(val.clone());
            }
            "--duration-secs" => {
                i += 1;
                let val = args.get(i).context("missing --duration-secs value")?;
                duration_secs = Some(val.parse().context("invalid --duration-secs")?);
            }
            "--num-symbols" => {
                i += 1;
                let val = args.get(i).context("missing --num-symbols value")?;
                num_symbols = val.parse().context("invalid --num-symbols")?;
            }
            other => bail!("unknown flag '{other}'\n{USAGE}"),
        }
        i += 1;
    }

    let track = track.with_context(|| format!("--track is required\n{USAGE}"))?;
    let config = config.with_context(|| format!("--config is required\n{USAGE}"))?;
    let mode_count =
        usize::from(check) + usize::from(replay.is_some()) + usize::from(shm_path.is_some());
    ensure!(
        mode_count == 1,
        "specify exactly one of --check, --replay, or --shm-path\n{USAGE}"
    );
    ensure!(
        (1..=NUM_SYMBOLS).contains(&num_symbols),
        "--num-symbols must be in 1..={NUM_SYMBOLS}"
    );

    let mode = if check {
        ensure!(
            duration_secs.is_none(),
            "--duration-secs is only valid with --shm-path"
        );
        ensure!(
            ledger_out.is_none(),
            "--ledger-out is only valid with --track 1 --replay"
        );
        RunMode::Check
    } else if let Some(path) = replay {
        ensure!(
            duration_secs.is_none(),
            "--duration-secs is only valid with --shm-path"
        );
        ensure!(
            ledger_out.is_none() || track == TrackKind::Track01,
            "--ledger-out is only supported with --track 1 --replay"
        );
        RunMode::Replay { path, ledger_out }
    } else {
        let path = shm_path.expect("checked above");
        let dur = duration_secs
            .with_context(|| format!("--duration-secs is required with --shm-path\n{USAGE}"))?;
        ensure!(dur > 0, "--duration-secs must be > 0");
        ensure!(
            ledger_out.is_none(),
            "--ledger-out is only valid with --track 1 --replay"
        );
        RunMode::Shm {
            path,
            duration_secs: dur,
            num_symbols,
        }
    };

    Ok(CliArgs {
        track,
        config,
        mode,
    })
}

/// JSONL event schema for offline deterministic Track 01 / Track 02 / Track 03 shadow replay.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ReplayEvent {
    #[serde(alias = "bbo_pair")]
    Track1Bbo {
        symbol_id: u16,
        now_ms: u64,
        ref_bid: f64,
        ref_ask: f64,
        ref_recv_ms: u64,
        #[serde(default)]
        confirm_bid: Option<f64>,
        #[serde(default)]
        confirm_ask: Option<f64>,
        #[serde(default)]
        confirm_recv_ms: Option<u64>,
        tgt_bid: f64,
        tgt_ask: f64,
        tgt_recv_ms: u64,
        tgt_bid_sz: f64,
        tgt_ask_sz: f64,
        #[serde(default)]
        utc_day: Option<i32>,
    },
    Track2Ref {
        symbol_id: u16,
        now_ms: u64,
        ref_mid: f64,
    },
    Track2Pair {
        symbol_id: u16,
        now_ms: u64,
        maker_bid: f64,
        maker_ask: f64,
        maker_recv_ms: u64,
        hedge_bid: f64,
        hedge_ask: f64,
        hedge_recv_ms: u64,
        #[serde(default)]
        hedge_bid_sz: Option<f64>,
        #[serde(default)]
        hedge_ask_sz: Option<f64>,
        #[serde(default)]
        utc_day: Option<i32>,
    },
    Track2Print {
        symbol_id: u16,
        now_ms: u64,
        trade_px: f64,
        trade_sz: f64,
        is_buy_aggressor: bool,
        hedge_bid: f64,
        hedge_ask: f64,
        hedge_recv_ms: u64,
        #[serde(default)]
        utc_day: Option<i32>,
    },
    Track3Ref {
        symbol_id: u16,
        exchange_id: u8,
        now_ms: u64,
        bid: f64,
        ask: f64,
        #[serde(default)]
        bid_sz: Option<f64>,
        #[serde(default)]
        ask_sz: Option<f64>,
        #[serde(default)]
        recv_ms: Option<u64>,
    },
    Track3Bbo {
        symbol_id: u16,
        now_ms: u64,
        bid: f64,
        ask: f64,
        bid_sz: f64,
        ask_sz: f64,
        recv_ms: u64,
        #[serde(default)]
        bids: Option<Vec<(f64, f64)>>,
        #[serde(default)]
        asks: Option<Vec<(f64, f64)>>,
        #[serde(default)]
        utc_day: Option<i32>,
    },
    Track3Print {
        symbol_id: u16,
        now_ms: u64,
        price: f64,
        size: f64,
        is_buy_aggressor: bool,
        #[serde(default)]
        recv_ms: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        venue_clock: Option<Track03PrintVenueClock>,
        #[serde(default)]
        utc_day: Option<i32>,
        #[serde(default)]
        exchange_id: Option<u8>,
    },
    /// Feed disconnect / sequence-gap / clock-refresh lifecycle barrier retiring resting quotes.
    Track3Barrier {
        symbol_id: u16,
        now_ms: u64,
        #[serde(default)]
        exchange_id: Option<u8>,
        #[serde(default)]
        reason: Option<String>,
    },
}

/// Venue execution time and a separately evidenced projection onto the collector clock.
#[derive(Debug, Clone, Copy, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Track03PrintVenueClock {
    source_ms: u64,
    collector_minus_venue_ms: i64,
}

impl Track03PrintVenueClock {
    fn aligned_ms(self, recv_ms: Option<u64>, now_ms: u64) -> Result<u64> {
        let recv_ms = recv_ms.context("venue_clock requires an explicit print recv_ms")?;
        let aligned_ms = self
            .source_ms
            .checked_add_signed(self.collector_minus_venue_ms)
            .context("venue_clock timestamp projection overflowed")?;
        ensure!(
            self.source_ms > 0 && aligned_ms > 0 && aligned_ms <= recv_ms && recv_ms <= now_ms,
            "expected positive venue source and 0 < aligned venue time <= recv_ms <= now_ms"
        );
        Ok(aligned_ms)
    }
}

impl ReplayEvent {
    fn dispatch_ms(&self) -> u64 {
        match *self {
            Self::Track1Bbo { now_ms, .. }
            | Self::Track2Ref { now_ms, .. }
            | Self::Track2Pair { now_ms, .. }
            | Self::Track2Print { now_ms, .. }
            | Self::Track3Bbo { now_ms, .. }
            | Self::Track3Ref { now_ms, .. }
            | Self::Track3Print { now_ms, .. }
            | Self::Track3Barrier { now_ms, .. } => now_ms,
        }
    }

    pub(crate) fn initial_utc_day(&self) -> i32 {
        match *self {
            Self::Track1Bbo {
                now_ms, utc_day, ..
            }
            | Self::Track2Pair {
                now_ms, utc_day, ..
            }
            | Self::Track2Print {
                now_ms, utc_day, ..
            }
            | Self::Track3Bbo {
                now_ms, utc_day, ..
            }
            | Self::Track3Print {
                now_ms, utc_day, ..
            } => utc_day.unwrap_or_else(|| utc_day_from_ms(now_ms)),
            Self::Track2Ref { now_ms, .. }
            | Self::Track3Ref { now_ms, .. }
            | Self::Track3Barrier { now_ms, .. } => utc_day_from_ms(now_ms),
        }
    }
}

#[derive(Debug, Serialize)]
#[serde(untagged)]
#[allow(clippy::large_enum_variant)]
pub enum ShadowOutput {
    Track01(Track01ShadowReport),
    Track02(Track02ShadowReport),
    Track03(Track03ShadowReport),
}

pub(crate) fn load_toml<T: for<'de> Deserialize<'de>>(path: &Path) -> Result<T> {
    let raw =
        fs::read_to_string(path).with_context(|| format!("read config {}", path.display()))?;
    toml::from_str(&raw).with_context(|| format!("parse TOML {}", path.display()))
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ShmSlotData {
    pub bid: f64,
    pub ask: f64,
    pub bid_sz: f64,
    pub ask_sz: f64,
    pub recv_ms: u64,
    pub feeder_receipt_ms: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ShmSlotDecode {
    Empty,
    InvalidOrCrossed,
    Valid(ShmSlotData),
}

pub fn decode_shm_message(
    slot: Option<ShmBboMessage>,
    exchange_id: u8,
    symbol_id: u16,
) -> ShmSlotDecode {
    let Some(slot) = slot else {
        return ShmSlotDecode::Empty;
    };
    if slot.timestamp_ns == 0
        || slot.msg_type != 1
        || slot.exchange_id != exchange_id
        || slot.symbol_id != symbol_id
    {
        return ShmSlotDecode::Empty;
    }
    let recv_ms = slot.timestamp_ns / 1_000_000;
    if recv_ms == 0
        || !slot.bid_price.is_finite()
        || !slot.ask_price.is_finite()
        || !slot.bid_size.is_finite()
        || !slot.ask_size.is_finite()
        || slot.bid_price <= 0.0
        || slot.ask_price <= slot.bid_price
        || slot.bid_size <= 0.0
        || slot.ask_size <= 0.0
    {
        return ShmSlotDecode::InvalidOrCrossed;
    }
    ShmSlotDecode::Valid(ShmSlotData {
        bid: slot.bid_price,
        ask: slot.ask_price,
        bid_sz: slot.bid_size,
        ask_sz: slot.ask_size,
        recv_ms,
        feeder_receipt_ms: slot.feeder_receipt_ms(),
    })
}

/// Capture each requested BBO slot once before sampling the decision clock.
pub(crate) fn read_shm_slots(
    reader: &mut ShmReader,
    symbol_id: u16,
    exchange_ids: impl IntoIterator<Item = u8>,
) -> [(u8, ShmBboMessage); NUM_EXCHANGES] {
    let mut slots = [(0, ShmBboMessage::default()); NUM_EXCHANGES];
    let mut seen = [false; NUM_EXCHANGES];
    for exchange_id in exchange_ids {
        let index = usize::from(exchange_id);
        let Some(slot) = slots.get_mut(index) else {
            continue;
        };
        if !seen[index] {
            *slot = (
                exchange_id,
                reader.read_slot(symbol_id, exchange_id).unwrap_or_default(),
            );
            seen[index] = true;
        }
    }
    slots
}

pub fn decode_shm_slot(
    slots: &[(u8, ShmBboMessage); NUM_EXCHANGES],
    exchange_id: u8,
    symbol_id: u16,
) -> ShmSlotDecode {
    decode_shm_message(
        slots.get(usize::from(exchange_id)).map(|&(_, slot)| slot),
        exchange_id,
        symbol_id,
    )
}

pub fn run_check(track: TrackKind, config_path: &Path) -> Result<serde_json::Value> {
    match track {
        TrackKind::Track01 => {
            let cfg: Track01ShadowConfig = load_toml(config_path)?;
            cfg.validate()?;
            Ok(serde_json::json!({
                "status": "Configuration OK",
                "track": "01_quant_profit",
                "capital_usd": cfg.capital_usd,
                "daily_loss_limit_pct": cfg.daily_loss_limit_pct,
                "allowlisted_symbols": cfg.allowlisted_symbols,
                "arms": cfg.arms.len(),
                "defense_enabled": cfg.defense.is_some(),
            }))
        }
        TrackKind::Track02 => {
            let cfg: Track02ShadowConfig = load_toml(config_path)?;
            cfg.validate()?;
            Ok(serde_json::json!({
                "status": "Configuration OK",
                "track": "02_hedge_arbitrage",
                "capital_usd": cfg.capital_usd,
                "daily_loss_limit_pct": cfg.daily_loss_limit_pct,
                "pairs": cfg.pairs.len(),
                "defense_enabled": cfg.defense.is_some(),
            }))
        }
        TrackKind::Track03 => {
            let cfg: Track03ShadowConfig = load_toml(config_path)?;
            cfg.validate()?;
            for arm in &cfg.arms {
                if arm.ioc_exit_delay_ms == 0 {
                    bail!(
                        "Track 03 arm '{}' has ioc_exit_delay_ms = 0 (instantaneous taker exit is rejected by --check; configure venue-realistic exit latency such as 330 ms for Lighter Standard or 140 ms for Lighter Premium)",
                        arm.symbol
                    );
                }
            }
            let arm_ioc_exit_delay_ms: Vec<u64> =
                cfg.arms.iter().map(|arm| arm.ioc_exit_delay_ms).collect();
            Ok(serde_json::json!({
                "status": "Configuration OK",
                "track": "03_incentive_turnover",
                "capital_usd": cfg.capital_usd,
                "daily_loss_limit_pct": cfg.daily_loss_limit_pct,
                "allowlisted_symbols": cfg.allowlisted_symbols,
                "arms": cfg.arms.len(),
                "arm_ioc_exit_delay_ms": arm_ioc_exit_delay_ms,
                "arm_maker_activation_delay_ms": cfg.arms.iter().map(|arm| arm.effective_maker_activation_delay_ms()).collect::<Vec<_>>(),
                "arm_cancel_delay_ms": cfg.arms.iter().map(|arm| arm.cancel_delay_ms).collect::<Vec<_>>(),
                "defense_enabled": cfg.defense.is_some(),
                "declared_end_ms": cfg.declared_end_ms,
                "terminal_drain_ms": cfg.terminal_drain_ms,
            }))
        }
    }
}

/// Format a [`ShadowOutput`] report as JSON, optionally annotating `"m_cum_trials_applied"`.
pub fn format_replay_report_json(
    report: &ShadowOutput,
    m_cum: Option<u64>,
) -> Result<serde_json::Value> {
    let val = serde_json::to_value(report)?;
    Ok(crate::strategy::basis_replay::attach_mcum_trials_json(
        val, m_cum,
    ))
}

/// Entrypoint called by the thin `track01_track02_shadow` binary.
pub fn run_cli(args: &[String]) -> Result<()> {
    let cli = parse_args(args)?;
    match cli.mode {
        RunMode::Check => {
            let summary = run_check(cli.track, &cli.config)?;
            println!("{}", serde_json::to_string_pretty(&summary)?);
        }
        RunMode::Replay { path, ledger_out } => {
            let report = run_replay_with_ledger(
                cli.track,
                &cli.config,
                &path,
                &SystemClock,
                ledger_out.as_deref(),
            )?;
            let m_cum = crate::strategy::basis_replay::read_mcum_trials_env();
            let val = format_replay_report_json(&report, m_cum)?;
            println!("{}", serde_json::to_string_pretty(&val)?);
        }
        RunMode::Shm {
            path,
            duration_secs,
            num_symbols,
        } => {
            let report = run_shm(cli.track, &cli.config, &path, duration_secs, num_symbols)?;
            println!("{}", serde_json::to_string_pretty(&report)?);
        }
    }
    Ok(())
}
