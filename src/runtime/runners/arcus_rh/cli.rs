use super::live::run_canary_live;
use super::preflight::{load_config, run_canary_preflight, run_check};
use super::venues::{fetch_rh_bbo, fetch_rh_market_detail};
use super::{
    USAGE, arcus_network, build_http_client, latency_stats_ms, lighter_hedge_base_url,
    read_shm_books_raw, to_arcus_venue_book,
};
use crate::daily_loss::{DailyLossGuard, utc_day_from_ms};
use crate::exchanges::arcus::{ArcusInfo, Network as ArcusNetwork};
use crate::exchanges::lighter::trading::LighterDomain;
use crate::runtime::app_harness::{
    ShutdownLatch, await_shutdown_signal, lock_current_memory, pin_current_thread_core,
};
use crate::shm_reader::{NUM_SYMBOLS, ShmReader};
use crate::strategy::arcus_rh_turnover::{
    ArcusRhTurnoverConfig, ArcusRhTurnoverEngine, QuoteActionKind, TurnoverReplayEvent, VenueBook,
    run_deterministic_replay,
};
use aleph_domain::{Clock, SystemClock};
use anyhow::{Context, Result, bail, ensure};
use serde_json::json;
use std::fs;
use std::future::Future;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::time::Duration;

#[derive(Debug, PartialEq)]
pub enum Command {
    Check {
        config: PathBuf,
    },
    ProbePublic {
        samples: usize,
        arcus_symbol: String,
        rh_market_id: i64,
    },
    Replay {
        config: PathBuf,
        tape: PathBuf,
        strict_through_prob: f64,
    },
    Shadow {
        config: PathBuf,
        duration_secs: u64,
    },
    CanaryPreflight {
        config: PathBuf,
        env_path: PathBuf,
    },
    CanaryLive {
        config: PathBuf,
        env_path: PathBuf,
        confirm_live_canary: bool,
    },
    FlattenOnce {
        config: PathBuf,
        env_path: PathBuf,
        confirm_live_canary: bool,
    },
}

pub fn parse_command(args: &[String]) -> Result<Command> {
    let Some(first) = args.first().map(String::as_str) else {
        bail!("{USAGE}");
    };
    match first {
        "--check" => {
            if args.len() == 2 {
                Ok(Command::Check {
                    config: PathBuf::from(&args[1]),
                })
            } else if args.len() == 3 && args[1] == "--config" {
                Ok(Command::Check {
                    config: PathBuf::from(&args[2]),
                })
            } else {
                bail!("{USAGE}");
            }
        }
        "--probe-public" => parse_probe_public(args),
        "--replay" => parse_replay(args),
        "--shadow" => parse_shadow(args),
        "--canary-preflight" => parse_canary(args, CanaryAction::Preflight),
        "--canary" => parse_canary(args, CanaryAction::Live),
        "--flatten-once" => parse_canary(args, CanaryAction::FlattenOnce),
        _ => bail!("{USAGE}"),
    }
}

fn parse_probe_public(args: &[String]) -> Result<Command> {
    let mut samples = 5_usize;
    let mut arcus_symbol = String::from("NVDA-USD");
    let mut rh_market_id = 15_i64;
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--samples" => {
                i += 1;
                samples = args.get(i).context("missing --samples value")?.parse()?;
                ensure!((1..=50).contains(&samples), "--samples must be in 1..=50");
            }
            "--arcus-symbol" => {
                i += 1;
                arcus_symbol = args.get(i).context("missing --arcus-symbol")?.clone();
            }
            "--rh-market-id" => {
                i += 1;
                rh_market_id = args.get(i).context("missing --rh-market-id")?.parse()?;
            }
            other => bail!("unknown flag {other}\n{USAGE}"),
        }
        i += 1;
    }
    Ok(Command::ProbePublic {
        samples,
        arcus_symbol,
        rh_market_id,
    })
}

fn parse_replay(args: &[String]) -> Result<Command> {
    ensure!(args.len() >= 2, "{USAGE}");
    let config = PathBuf::from(&args[1]);
    let mut tape: Option<PathBuf> = None;
    let mut strict_through_prob = 0.0_f64;
    let mut i = 2;
    while i < args.len() {
        match args[i].as_str() {
            "--tape" => {
                i += 1;
                tape = Some(PathBuf::from(args.get(i).context("missing --tape path")?));
            }
            "--strict-through-prob" => {
                i += 1;
                strict_through_prob = args
                    .get(i)
                    .context("missing --strict-through-prob value")?
                    .parse()?;
            }
            other => bail!("unknown flag {other}\n{USAGE}"),
        }
        i += 1;
    }
    Ok(Command::Replay {
        config,
        tape: tape.context("--tape <jsonl> is required with --replay")?,
        strict_through_prob,
    })
}

fn parse_shadow(args: &[String]) -> Result<Command> {
    ensure!(args.len() >= 2, "{USAGE}");
    let config = PathBuf::from(&args[1]);
    let mut duration_secs = 0_u64;
    let mut i = 2;
    while i < args.len() {
        match args[i].as_str() {
            "--duration-secs" => {
                i += 1;
                duration_secs = args
                    .get(i)
                    .context("missing --duration-secs value")?
                    .parse()?;
            }
            other => bail!("unknown flag {other}\n{USAGE}"),
        }
        i += 1;
    }
    Ok(Command::Shadow {
        config,
        duration_secs,
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CanaryAction {
    Preflight,
    Live,
    FlattenOnce,
}

fn parse_canary(args: &[String], action: CanaryAction) -> Result<Command> {
    ensure!(args.len() >= 2, "{USAGE}");
    let config = PathBuf::from(&args[1]);
    let mut env_path: Option<PathBuf> = None;
    let mut confirm_live_canary = false;
    let mut i = 2;
    while i < args.len() {
        match args[i].as_str() {
            "--env" => {
                i += 1;
                env_path = Some(PathBuf::from(args.get(i).context("missing --env path")?));
            }
            "--confirm-live-canary" => confirm_live_canary = true,
            other => bail!("unknown flag {other}\n{USAGE}"),
        }
        i += 1;
    }
    let env_path = env_path.context("--env <file> is required")?;
    match action {
        CanaryAction::Live => {
            ensure!(
                confirm_live_canary,
                "--canary requires explicit --confirm-live-canary authorization flag"
            );
            Ok(Command::CanaryLive {
                config,
                env_path,
                confirm_live_canary,
            })
        }
        CanaryAction::FlattenOnce => {
            ensure!(
                confirm_live_canary,
                "--flatten-once requires explicit --confirm-live-canary authorization flag"
            );
            Ok(Command::FlattenOnce {
                config,
                env_path,
                confirm_live_canary,
            })
        }
        CanaryAction::Preflight => Ok(Command::CanaryPreflight { config, env_path }),
    }
}

pub(crate) async fn run_probe_public<C: Clock>(
    samples: usize,
    arcus_symbol: &str,
    rh_market_id: i64,
    clock: &C,
) -> Result<()> {
    let arc_info = ArcusInfo::new(ArcusNetwork::Mainnet)?;
    let http = build_http_client()?;
    let rh_url = LighterDomain::RobinhoodMainnet.rest_url();

    let arc_markets = arc_info.markets().await?;
    let arc_market = arc_markets
        .iter()
        .find(|m| m.market_display_name.eq_ignore_ascii_case(arcus_symbol))
        .with_context(|| format!("unknown Arcus market {arcus_symbol}"))?;
    let rh_market = fetch_rh_market_detail(&http, rh_url, rh_market_id, None, 0).await?;

    let mut arc_rtts = Vec::with_capacity(samples);
    let mut rh_rtts = Vec::with_capacity(samples);
    let mut last_arc: Option<VenueBook> = None;
    let mut last_rh: Option<VenueBook> = None;

    for _ in 0..samples {
        let t0 = clock.now_monotonic_ns();
        let b = arc_info.bbo(&arc_market.market_display_name).await?;
        let arc_elapsed_ns = clock.now_monotonic_ns().0.saturating_sub(t0.0);
        arc_rtts.push(arc_elapsed_ns as f64 / 1_000_000.0);
        last_arc = Some(to_arcus_venue_book(&b, clock.now_unix_ms())?);

        let t1 = clock.now_monotonic_ns();
        let rh = fetch_rh_bbo(&http, rh_url, rh_market_id, None, 0, clock).await?;
        let rh_elapsed_ns = clock.now_monotonic_ns().0.saturating_sub(t1.0);
        rh_rtts.push(rh_elapsed_ns as f64 / 1_000_000.0);
        last_rh = Some(rh);
    }

    let arc = last_arc.context("no Arcus sample")?;
    let rh = last_rh.context("no Lighter-RH sample")?;
    let (arc_min, arc_p50, arc_p95) = latency_stats_ms(arc_rtts);
    let (rh_min, rh_p50, rh_p95) = latency_stats_ms(rh_rtts);

    println!(
        "{}",
        serde_json::to_string_pretty(&json!({
            "probe": "arcus_rh_turnover_public_read_only",
            "samples": samples,
            "arcus": {
                "symbol": arc_market.market_display_name,
                "market_id": arc_market.market_id,
                "status": arc_market.status,
                "tick_size": arc_market.tick_size.to_string(),
                "step_size": arc_market.step_size.to_string(),
                "min_order_notional": arc_market.min_order_notional.to_string(),
                "bid": arc.bid_px,
                "ask": arc.ask_px,
                "bid_sz": arc.bid_sz,
                "ask_sz": arc.ask_sz,
                "spread_bps": (arc.ask_px - arc.bid_px) / arc.mid() * 10_000.0,
                "rtt_ms": { "min": arc_min, "p50": arc_p50, "p95": arc_p95 },
            },
            "lighter_robinhood": {
                "symbol": rh_market.symbol,
                "market_id": rh_market.market_id,
                "price_decimals": rh_market.price_decimals,
                "size_decimals": rh_market.size_decimals,
                "bid": rh.bid_px,
                "ask": rh.ask_px,
                "bid_sz": rh.bid_sz,
                "ask_sz": rh.ask_sz,
                "spread_bps": (rh.ask_px - rh.bid_px) / rh.mid() * 10_000.0,
                "rtt_ms": { "min": rh_min, "p50": rh_p50, "p95": rh_p95 },
            },
            "mid_basis_bps": (arc.mid() / rh.mid() - 1.0) * 10_000.0,
        }))?
    );
    Ok(())
}

pub(crate) fn read_tape(path: &Path) -> Result<Vec<TurnoverReplayEvent>> {
    let file = fs::File::open(path).with_context(|| format!("open tape {}", path.display()))?;
    let reader = BufReader::new(file);
    let mut out = Vec::new();
    for (idx, line) in reader.lines().enumerate() {
        let line = line.with_context(|| format!("read {}:{}", path.display(), idx + 1))?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let ev: TurnoverReplayEvent = serde_json::from_str(trimmed)
            .with_context(|| format!("parse {}:{}", path.display(), idx + 1))?;
        out.push(ev);
    }
    Ok(out)
}

pub(crate) fn run_replay(
    config_path: &Path,
    tape_path: &Path,
    strict_through_prob: f64,
) -> Result<()> {
    let cfg = load_config(config_path)?;
    let events = read_tape(tape_path)?;
    let report = run_deterministic_replay(cfg, &events, strict_through_prob)?;
    println!("{}", serde_json::to_string_pretty(&report)?);
    Ok(())
}

pub(crate) async fn run_shadow_loop<C: Clock>(
    cfg: &ArcusRhTurnoverConfig,
    shm_reader: &mut ShmReader,
    duration_secs: u64,
    shutdown: impl Future<Output = &'static str>,
    clock: &C,
) -> Result<(
    u64,
    u64,
    crate::strategy::arcus_rh_turnover::EngineMetricsSnapshot,
)> {
    cfg.validate_shm_required()?;
    let mut engine = ArcusRhTurnoverEngine::new(cfg.clone())?;
    let _guard = DailyLossGuard::open(
        None,
        cfg.daily_loss_limit_pct,
        cfg.allocated_capital_usd,
        utc_day_from_ms(clock.now_unix_ms()),
    )?;

    let start_mono_ns = clock.now_monotonic_ns().0;
    let deadline_ns = (duration_secs > 0)
        .then(|| u64::try_from(Duration::from_secs(duration_secs).as_nanos()).unwrap_or(u64::MAX));
    tokio::pin!(shutdown);
    let mut polls = 0_u64;
    let mut quotes_emitted = 0_u64;

    loop {
        let now_ms = clock.now_unix_ms();
        // Mandatory dual-leg SHM BBO: never fall back to REST.
        // Missing/invalid/stale SHM books trigger `engine.on_book` defensive cancel & block new entries.
        let (arc_book, rh_book) = read_shm_books_raw(shm_reader, cfg, now_ms);
        polls += 1;
        let step = engine.on_book(now_ms, arc_book, rh_book)?;
        for act in step.quote_slice().iter().flatten() {
            quotes_emitted += 1;
            if let QuoteActionKind::Cancel { side, order_seq } = *act {
                // Shadow never posts live orders; acknowledge simulated cancels immediately.
                engine.on_cancel_ack(clock.now_unix_ms(), side, Some(order_seq))?;
            }
        }
        if deadline_ns
            .is_some_and(|d| clock.now_monotonic_ns().0.saturating_sub(start_mono_ns) >= d)
        {
            break;
        }
        tokio::select! {
            biased;
            _ = &mut shutdown => break,
            _ = tokio::time::sleep(Duration::from_millis(cfg.poll_interval_ms)) => {}
        }
    }
    Ok((polls, quotes_emitted, engine.metrics()))
}

pub(crate) fn spawn_shutdown_bridge() -> Result<(ShutdownLatch, impl Future<Output = &'static str>)>
{
    let latch = ShutdownLatch::new();
    let (sig_tx, sig_rx) = tokio::sync::oneshot::channel();
    let sig_fut = await_shutdown_signal()?;
    let latch_clone = latch.clone();
    tokio::spawn(async move {
        let sig = sig_fut.await;
        latch_clone.trigger();
        let _ = sig_tx.send(sig);
    });
    let shutdown = async move { sig_rx.await.unwrap_or("SIGINT") };
    Ok((latch, shutdown))
}

pub(crate) async fn run_shadow(config_path: &Path, duration_secs: u64) -> Result<()> {
    let cfg = load_config(config_path)?;
    cfg.validate_shm_required()?;
    let pin_core = std::env::var("ALEPH_PIN_CORE")
        .ok()
        .and_then(|v| v.parse::<usize>().ok());
    if let Err(err) = pin_current_thread_core(pin_core) {
        tracing::warn!(error = %err, "core affinity pinning skipped in shadow runner");
    }
    if let Err(err) = lock_current_memory() {
        tracing::warn!(error = %err, "mlockall(MCL_CURRENT) skipped in shadow runner");
    }

    let arc_net = arcus_network(&cfg.network)?;
    let rh_url = lighter_hedge_base_url(&cfg.network, &cfg.lighter_domain)?;
    let arc_info = ArcusInfo::new(arc_net)?;
    let http = build_http_client()?;

    let arc_markets = arc_info.markets().await?;
    let _arc_market = arc_markets
        .iter()
        .find(|m| {
            m.market_display_name
                .eq_ignore_ascii_case(&cfg.arcus_symbol)
        })
        .with_context(|| format!("unknown Arcus market {}", cfg.arcus_symbol))?;
    let _rh_market =
        super::lighter_ws::resolve_rh_market_detail(&http, rh_url, &cfg, None, 0).await?;

    let mut shm_reader = ShmReader::open(&cfg.bbo_shm_path, NUM_SYMBOLS)
        .with_context(|| format!("--shadow requires BBO SHM at {}", cfg.bbo_shm_path))?;
    let (_latch, shutdown) = spawn_shutdown_bridge()?;
    let clock = SystemClock;
    let (polls, quotes_emitted, metrics) =
        run_shadow_loop(&cfg, &mut shm_reader, duration_secs, shutdown, &clock).await?;

    println!(
        "{}",
        serde_json::to_string_pretty(&json!({
            "mode": "shadow_summary",
            "symbol": cfg.symbol,
            "arcus_symbol": cfg.arcus_symbol,
            "shm_enabled": cfg.shm_enabled,
            "polls": polls,
            "quotes_emitted": quotes_emitted,
            "metrics": metrics,
        }))?
    );
    Ok(())
}

/// Async CLI entrypoint for `arcus_rh_turnover`.
pub async fn run_cli(args: &[String]) -> Result<()> {
    let clock = SystemClock;
    match parse_command(args)? {
        Command::Check { config } => {
            let out = run_check(&config)?;
            println!("{}", serde_json::to_string_pretty(&out)?);
            Ok(())
        }
        Command::ProbePublic {
            samples,
            arcus_symbol,
            rh_market_id,
        } => run_probe_public(samples, &arcus_symbol, rh_market_id, &clock).await,
        Command::Replay {
            config,
            tape,
            strict_through_prob,
        } => run_replay(&config, &tape, strict_through_prob),
        Command::Shadow {
            config,
            duration_secs,
        } => run_shadow(&config, duration_secs).await,
        Command::CanaryPreflight { config, env_path } => {
            run_canary_preflight(&config, &env_path).await
        }
        Command::CanaryLive {
            config,
            env_path,
            confirm_live_canary,
        } => run_canary_live(&config, &env_path, confirm_live_canary).await,
        Command::FlattenOnce {
            config,
            env_path,
            confirm_live_canary,
        } => super::live::run_flatten_once(&config, &env_path, confirm_live_canary).await,
    }
}
