//! Lighter inventory market maker and supervised trading entry point.

#[path = "lighter_inventory_mm/clock_preflight.rs"]
mod clock_preflight;
#[path = "lighter_inventory_mm/owner_fd.rs"]
mod owner_fd;
#[path = "lighter_inventory_mm/session.rs"]
mod session;

use aleph_tx::account_stats_reader::AccountStatsReader;
use aleph_tx::config::InventoryNeutralMMConfig;
use aleph_tx::exchange::{Exchange, ShadowExchange};
use aleph_tx::exchanges::hyperliquid::Network;
use aleph_tx::lighter_trading::{LighterDomain, LighterTrading};
use aleph_tx::order_tracker::OrderTracker;
use aleph_tx::runtime::app_harness::ShutdownLatch;
use aleph_tx::runtime::panic_guard::{
    LiveLoopPanic, LivePanicHookGuard, SupervisedTask, catch_unwind_result,
    spawn_supervised_with_callback,
};
use aleph_tx::shm_depth_reader::ShmDepthReader;
use aleph_tx::shm_event_reader::ShmEventReaderV2;
use aleph_tx::shm_path::shm_dir;
use aleph_tx::shm_reader::ShmReader;
use aleph_tx::strategy::inventory_neutral_mm::InventoryNeutralMM;
use aleph_tx::telemetry_sink::{SessionInfo, TelemetrySink};
use aleph_tx::types::events::EventType;
use anyhow::{Context, Result, bail};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::watch;
use tracing_subscriber::EnvFilter;

const PRIVATE_EVENT_BACKOFF_MIN: Duration = Duration::from_micros(100);
const PRIVATE_EVENT_BACKOFF_MAX: Duration = Duration::from_millis(1);

/// Nominal adaptive idle backoff (`100 µs -> 1 ms`) for the private V2 event ring consumer
/// (`P0-B` / `T1`). Tokio's ~1 ms timer wheel rounds sub-millisecond requests to the next tick,
/// replacing the legacy 10 ms sleep ceiling with ~1 ms cadence when idle.
fn next_private_event_backoff(current: Duration, processed: bool) -> Duration {
    if processed {
        PRIVATE_EVENT_BACKOFF_MIN
    } else {
        current
            .saturating_mul(2)
            .clamp(PRIVATE_EVENT_BACKOFF_MIN, PRIVATE_EVENT_BACKOFF_MAX)
    }
}

async fn wait_for_resource<T>(path: &Path, open: impl Fn(&str) -> Result<T>) -> Result<T> {
    let start = std::time::Instant::now();
    let path = path.to_str().context("Shared-memory path must be UTF-8")?;
    loop {
        match open(path) {
            Ok(value) => return Ok(value),
            Err(error) if start.elapsed() >= Duration::from_secs(15) => {
                return Err(error.context(format!("Timed out waiting for {path}")));
            }
            Err(_) => tokio::time::sleep(Duration::from_millis(250)).await,
        }
    }
}

pub(crate) struct LiveEventSupervision {
    panic_guard: LivePanicHookGuard,
    latch: ShutdownLatch,
    event_task: SupervisedTask,
}

async fn run_guarded_with_cancel<F, C, CFut>(
    latch: &ShutdownLatch,
    panic_guard: &LivePanicHookGuard,
    event_task: &SupervisedTask,
    body: F,
    cancel_all: C,
) -> Result<()>
where
    F: std::future::Future<Output = Result<()>>,
    C: FnOnce() -> CFut,
    CFut: std::future::Future<Output = Result<()>>,
{
    let run_res = catch_unwind_result("lighter_inventory_mm", latch, body).await;
    let is_panic = run_res
        .as_ref()
        .err()
        .is_some_and(|e| e.downcast_ref::<LiveLoopPanic>().is_some());
    let bg_panic_err = event_task
        .panic_reason()
        .map(|reason| anyhow::anyhow!("{reason}"))
        .or_else(|| panic_guard.check_error());
    if (is_panic || bg_panic_err.is_some())
        && let Err(cancel_err) = cancel_all().await
    {
        tracing::error!(
            error = %cancel_err,
            "emergency Lighter cancel_all failed after strategy or background panic"
        );
    }
    run_res?;
    if let Some(err) = bg_panic_err {
        return Err(err);
    }
    Ok(())
}

async fn run_strategy_guarded(
    strategy: &mut InventoryNeutralMM,
    shutdown: watch::Receiver<bool>,
    trading: &Arc<LighterTrading>,
    sup: &LiveEventSupervision,
) -> Result<()> {
    let cancel_trading = Arc::clone(trading);
    run_guarded_with_cancel(
        &sup.latch,
        &sup.panic_guard,
        &sup.event_task,
        strategy.run(Some(shutdown)),
        move || async move { cancel_trading.cancel_all().await.map(|_| ()) },
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn connect_strategy(
    config: InventoryNeutralMMConfig,
    mut trading: LighterTrading,
    domain: LighterDomain,
    ipc: &Path,
    session_id: uuid::Uuid,
    symbol: &str,
    hedge_account: Option<&str>,
    stop: watch::Sender<bool>,
) -> Result<(
    InventoryNeutralMM,
    Arc<LighterTrading>,
    LiveEventSupervision,
)> {
    let network = domain.network();
    let telemetry = TelemetrySink::from_env(&SessionInfo {
        session_id: session_id.to_string(),
        network: format!("{network:?}"),
        exchange: domain.telemetry_exchange().into(),
        symbol: symbol.into(),
        market_id: config.market_id as u64,
        account: trading.account_index(),
        hedge_account: hedge_account.map(str::to_owned),
    });
    let daily_loss_state = PathBuf::from(format!(
        "pids/daily-loss-{}-{}-{}.json",
        domain.lock_slug(),
        trading.account_index(),
        config.market_id
    ));
    let events = ipc.join("aleph-events-v2");
    let market = ipc.join("aleph-matrix");
    let stats = ipc.join("aleph-account-stats");
    let depth = ipc.join("aleph-depth");
    let (mut event_reader, shm_reader, account_reader, depth_reader) = tokio::try_join!(
        wait_for_resource(&events, |path| Ok(ShmEventReaderV2::new(path)?)),
        wait_for_resource(&market, |path| ShmReader::open(path, 2048)),
        wait_for_resource(&stats, |path| Ok(AccountStatsReader::open(path)?)),
        async {
            if config.use_depth_pricing {
                Ok(Some(
                    wait_for_resource(&depth, |path| Ok(ShmDepthReader::open(path, 2048)?)).await?,
                ))
            } else {
                Ok(None)
            }
        },
    )?;
    event_reader.skip_to_end();
    let latch = ShutdownLatch::new();
    let panic_guard =
        LivePanicHookGuard::install("lighter_inventory_mm", latch.clone()).with_watch(stop.clone());
    let tracker = Arc::new(OrderTracker::new());
    let event_tracker = Arc::clone(&tracker);
    let panic_tracker = Arc::clone(&tracker);
    let event_sink = telemetry.clone();
    let (exchange_id, symbol_id) = (config.exchange_id, config.symbol_id);
    let event_task = spawn_supervised_with_callback(
        "lighter_private_events",
        latch.clone(),
        async move {
            let mut idle_backoff = PRIVATE_EVENT_BACKOFF_MIN;
            loop {
                if event_reader.write_idx() < event_reader.local_read_idx() {
                    event_reader.skip_to_end();
                    event_tracker.reset_event_sequence();
                }
                let mut processed = false;
                while let Some(event) = event_reader.try_read() {
                    processed = true;
                    if event.exchange_id != exchange_id
                        || (event.symbol_id != symbol_id
                            && event.event_type() != Some(EventType::PrivateStreamLost))
                    {
                        event_tracker.require_reconciliation();
                        tracing::error!(
                            sequence = event.sequence,
                            "Private event market does not match the strategy"
                        );
                        continue;
                    }
                    if let Some(sink) = &event_sink {
                        sink.order_event(&event);
                    }
                    if let Err(error) = event_tracker.apply_event(&event) {
                        // apply_event already marks the reconciliation epoch.
                        tracing::warn!(sequence=event.sequence, %error, "Failed to apply private event");
                    }
                }
                if event_reader.take_integrity_loss() {
                    event_tracker.require_reconciliation();
                }
                if processed {
                    idle_backoff = next_private_event_backoff(idle_backoff, true);
                } else {
                    tokio::time::sleep(idle_backoff).await;
                    idle_backoff = next_private_event_backoff(idle_backoff, false);
                }
            }
        },
        move |_reason| {
            panic_tracker.require_reconciliation();
            let _ = stop.send(true);
        },
    );
    trading.set_order_tracker(Arc::clone(&tracker));
    trading.set_post_only(config.use_post_only);
    let trading = Arc::new(trading);
    let mut strategy = InventoryNeutralMM::with_data_sources(
        config,
        Arc::clone(&trading) as _,
        tracker,
        shm_reader,
        account_reader,
        depth_reader,
    )
    .with_daily_loss_state(daily_loss_state);
    if let Some(sink) = telemetry {
        strategy = strategy.with_telemetry_sink(sink);
    }
    if network == Network::Testnet {
        // Testnet matching engines can have unrelated price levels.
        strategy.use_local_fair_value();
    }
    Ok((
        strategy,
        trading,
        LiveEventSupervision {
            panic_guard,
            latch,
            event_task,
        },
    ))
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();
    let args = std::env::args().skip(1).collect::<Vec<_>>();
    match args.as_slice() {
        [flag, path] if flag == "--check" => {
            let profile = session::Profile::load(Path::new(path))?;
            let scenario = profile
                .deployment()
                .map_or("unspecified", |d| d.scenario.as_str());
            println!(
                "Configuration OK: {} Lighter {} market {}, strategy_mode={}, scenario={}",
                profile.domain.lock_slug(),
                profile.symbol,
                profile.strategy.market_id,
                profile.strategy_mode(),
                scenario
            );
            Ok(())
        }
        [flag, paths @ ..] if flag == "--check" && paths.len() >= 2 => {
            let mut loaded = Vec::with_capacity(paths.len());
            for path in paths {
                let profile = session::Profile::load(Path::new(path))?;
                loaded.push((path.as_str(), profile));
            }
            session::Profile::validate_isolation(&loaded)?;
            for (path, profile) in &loaded {
                let scenario = profile
                    .deployment()
                    .map_or("unspecified", |d| d.scenario.as_str());
                let l1 = profile
                    .deployment()
                    .map_or("default_l1", |d| d.l1_group.as_str());
                println!(
                    "Configuration OK: {path} -> {} Lighter {} market {}, strategy_mode={}, scenario={}, l1_group={}",
                    profile.domain.lock_slug(),
                    profile.symbol,
                    profile.strategy.market_id,
                    profile.strategy_mode(),
                    scenario,
                    l1
                );
            }
            println!(
                "Fleet isolation OK: {} profiles verified (zero cross-subaccount STP or hedge slot collisions)",
                loaded.len()
            );
            Ok(())
        }
        [flag, path] if flag == "--shadow" => run_shadow_feeder(Path::new(path)).await,
        [flag, path, dotenv, feeder] if matches!(flag.as_str(), "--live" | "--testnet") => {
            let profile = session::Profile::load(Path::new(path))?;
            let network = if flag == "--testnet" {
                Network::Testnet
            } else {
                Network::Mainnet
            };
            session::launch(profile, network, Path::new(dotenv), Path::new(feeder)).await
        }
        _ => bail!(
            "Usage: lighter_inventory_mm --check CONFIG [CONFIG2 ...] | --shadow CONFIG | (--live | --testnet) CONFIG DOTENV FEEDER"
        ),
    }
}

struct TempShadowStatsFile(Option<PathBuf>);

impl Drop for TempShadowStatsFile {
    fn drop(&mut self) {
        if let Some(path) = self.0.take() {
            let _ = std::fs::remove_file(path);
        }
    }
}

fn write_synthetic_account_stats_at(
    path: &Path,
    equity_usd: f64,
    now_ns: u64,
    seq: u64,
) -> Result<()> {
    use std::fs::OpenOptions;
    use std::os::unix::fs::{FileExt, OpenOptionsExt};
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .mode(0o600)
        .open(path)
        .with_context(|| format!("Open synthetic shadow account stats {}", path.display()))?;
    if file.metadata()?.len() != 128 {
        file.set_len(128)?;
        let zero = [0u8; 128];
        file.write_all_at(&zero, 0)?;
    }
    let odd = seq * 2 + 1;
    let even = odd + 1;
    file.write_all_at(&odd.to_le_bytes(), 0)?;
    for (offset, val) in [
        (8u64, equity_usd),
        (16, equity_usd),
        (24, 0.0),
        (32, equity_usd),
        (40, 0.0),
        (48, equity_usd),
        (64, 0.0),
    ] {
        file.write_all_at(&val.to_le_bytes(), offset)?;
    }
    file.write_all_at(&now_ns.to_le_bytes(), 56)?;
    file.write_all_at(&now_ns.to_le_bytes(), 72)?;
    file.write_all_at(&even.to_le_bytes(), 0)?;
    Ok(())
}

/// Zero-credential read-only shadow runner (`--shadow CONFIG`): connects to live SHM
/// BBO/depth streams and drives the full strategy + defense FSM + telemetry sink
/// against [`ShadowExchange`], with zero network dispatch or signing keys.
async fn run_shadow_feeder(config_path: &Path) -> Result<()> {
    let profile = session::Profile::load(config_path)?;
    anyhow::ensure!(
        !profile.has_hedge(),
        "--shadow currently observes a single-venue profile; omit [inventory_hedge]"
    );
    let domain = profile.domain;
    let network = domain.network();
    let symbol = profile.symbol.clone();
    let config = profile.strategy;
    let initial_equity = config.reference_portfolio_value.max(50_000.0);
    let ipc = shm_dir();
    let market_path = ipc.join("aleph-matrix");
    let depth_path = ipc.join("aleph-depth");
    let live_stats_path = ipc.join("aleph-account-stats");

    let mut _temp_stats_guard = TempShadowStatsFile(None);
    let mut heartbeat_handle = None;
    let stats_path = if live_stats_path.exists() {
        live_stats_path
    } else {
        let synthetic =
            std::env::temp_dir().join(format!("aleph-shadow-stats-{}.shm", std::process::id()));
        let now_ns = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos() as u64;
        write_synthetic_account_stats_at(&synthetic, initial_equity, now_ns, 1)?;
        _temp_stats_guard = TempShadowStatsFile(Some(synthetic.clone()));
        let hb_path = synthetic.clone();
        heartbeat_handle = Some(tokio::spawn(async move {
            let mut seq = 2u64;
            loop {
                tokio::time::sleep(Duration::from_millis(500)).await;
                let ts_ns = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_nanos() as u64;
                if write_synthetic_account_stats_at(&hb_path, initial_equity, ts_ns, seq).is_err() {
                    break;
                }
                seq = seq.saturating_add(1);
            }
        }));
        synthetic
    };

    let (shm_reader, account_reader, depth_reader) = tokio::try_join!(
        wait_for_resource(&market_path, |p| ShmReader::open(p, 2048)),
        wait_for_resource(&stats_path, |p| Ok(AccountStatsReader::open(p)?)),
        async {
            if config.use_depth_pricing && depth_path.exists() {
                Ok(Some(
                    wait_for_resource(&depth_path, |p| Ok(ShmDepthReader::open(p, 2048)?)).await?,
                ))
            } else {
                Ok(None)
            }
        },
    )?;

    let mut sigint = signal(SignalKind::interrupt())?;
    let mut sigterm = signal(SignalKind::terminate())?;
    let (stop, shutdown) = watch::channel(false);
    let _shadow_panic_guard =
        LivePanicHookGuard::install("lighter_inventory_mm_shadow", ShutdownLatch::new())
            .with_watch(stop.clone());
    tokio::spawn(async move {
        tokio::select! { _ = sigint.recv() => {}, _ = sigterm.recv() => {} }
        let _ = stop.send(true);
    });

    let tracker = Arc::new(OrderTracker::new());
    let shadow = Arc::new(ShadowExchange::new(
        domain.telemetry_exchange(),
        Arc::clone(&tracker),
        config.exchange_id,
        config.symbol_id,
        config.use_post_only,
        initial_equity,
    ));
    let telemetry = TelemetrySink::from_env(&SessionInfo {
        session_id: uuid::Uuid::new_v4().to_string(),
        network: format!("{network:?}"),
        exchange: format!("{}_shadow", domain.telemetry_exchange()),
        symbol,
        market_id: config.market_id as u64,
        account: 0,
        hedge_account: None,
    });
    let exchange_arc: Arc<dyn Exchange> = Arc::clone(&shadow) as Arc<dyn Exchange>;
    let mut strategy = InventoryNeutralMM::with_data_sources(
        config,
        exchange_arc,
        tracker,
        shm_reader,
        account_reader,
        depth_reader,
    );
    if let Some(sink) = telemetry {
        strategy = strategy.with_telemetry_sink(sink);
    }
    if network == Network::Testnet {
        strategy.use_local_fair_value();
    }
    tracing::info!(
        venue = domain.telemetry_exchange(),
        equity = initial_equity,
        "Starting zero-credential read-only shadow runner"
    );
    let res = strategy.run(Some(shutdown)).await;
    if let Some(handle) = heartbeat_handle {
        handle.abort();
    }
    let stats = shadow.stats();
    tracing::info!(?stats, "Shadow runner finished cleanly");
    res
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn private_event_backoff_scales_and_resets_within_bounds() {
        let mut backoff = next_private_event_backoff(Duration::ZERO, false);
        assert_eq!(backoff, PRIVATE_EVENT_BACKOFF_MIN);

        let expected = [
            Duration::from_micros(200),
            Duration::from_micros(400),
            Duration::from_micros(800),
            PRIVATE_EVENT_BACKOFF_MAX,
            PRIVATE_EVENT_BACKOFF_MAX,
        ];
        for want in expected {
            backoff = next_private_event_backoff(backoff, false);
            assert_eq!(backoff, want);
        }

        assert_eq!(
            next_private_event_backoff(backoff, true),
            PRIVATE_EVENT_BACKOFF_MIN
        );
    }

    #[tokio::test]
    async fn supervised_private_event_panic_trips_shutdown_watch_and_reconcile() {
        let latch = ShutdownLatch::new();
        let (stop, stop_rx) = watch::channel(false);
        let tracker = Arc::new(OrderTracker::new());
        let before_epoch = tracker.reconciliation_epoch();
        let panic_tracker = Arc::clone(&tracker);
        let task = spawn_supervised_with_callback(
            "lighter_private_events",
            latch.clone(),
            async {
                panic!("simulated private event ring decode panic");
            },
            move |_reason| {
                panic_tracker.require_reconciliation();
                let _ = stop.send(true);
            },
        );
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while !*stop_rx.borrow() && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(latch.is_triggered());
        assert!(*stop_rx.borrow());
        assert!(task.is_panicked());
        assert!(tracker.reconciliation_epoch() > before_epoch);
    }

    #[tokio::test]
    async fn run_guarded_with_cancel_runs_cancel_all_on_bg_panic_for_both_ok_and_err_exits() {
        use aleph_tx::runtime::panic_guard::spawn_supervised;
        use std::sync::atomic::{AtomicUsize, Ordering};
        for body_is_ok in [true, false] {
            let latch = ShutdownLatch::new();
            let panic_guard = LivePanicHookGuard::install("lighter_mm_test", latch.clone());
            let event_task = spawn_supervised("lighter_private_events", latch.clone(), async {
                panic!("bg private event task panic");
            });
            let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
            while !event_task.is_panicked() && tokio::time::Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            let cancels = Arc::new(AtomicUsize::new(0));
            let c = Arc::clone(&cancels);
            let res = run_guarded_with_cancel(
                &latch,
                &panic_guard,
                &event_task,
                async move {
                    if body_is_ok {
                        Ok(())
                    } else {
                        bail!("reconcile failed after bg panic")
                    }
                },
                move || async move {
                    c.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                },
            )
            .await;
            assert!(res.is_err(), "body_is_ok={body_is_ok} must return Err");
            assert_eq!(
                cancels.load(Ordering::SeqCst),
                1,
                "body_is_ok={body_is_ok} must invoke emergency cancel_all"
            );
        }
    }
}
