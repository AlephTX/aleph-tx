//! Exchange-agnostic multi-venue basis CLI (`--check`, `--probe`, `--shadow`, `--canary-preflight`, `--canary`, `--flatten-once`, `--matrix`).
//!
//! Operates on ANY `(Primary, Hedge)` venue pair via [`VenuePort`] and [`PairBasisCoordinator`]
//! without exchange-specific branching.

use aleph_tx::runtime::pair_basis_portfolio::{
    PairPortfolioConfig, PairPortfolioFlattenOptions, ShadowOptions, run_portfolio_flatten_once,
    run_portfolio_live_canary, run_portfolio_preflight, run_portfolio_shadow_with_options,
    run_single_flatten_once, run_single_shadow_with_options,
};
use aleph_tx::runtime::pair_basis_runner::{
    PairBasisRunOptions, run_canary_preflight, run_live_canary,
};
use aleph_tx::runtime::venue_port::adapters::PublicRestBookPort;
use aleph_tx::runtime::venue_port::{
    VenueKind, VenueMarketSpec, VenuePort, audit_pair_capabilities,
};
use aleph_tx::strategy::pair_basis::PairBasisConfig;
use anyhow::{Context, Result, bail, ensure};
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;
use serde::Serialize;
use std::collections::BTreeSet;
use std::path::PathBuf;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tracing_subscriber::EnvFilter;

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn collect_env_files(args: &[String]) -> Result<Vec<String>> {
    let mut env_files = Vec::new();
    for w in args.windows(2) {
        if w[0] == "--env" {
            env_files.push(w[1].clone());
        } else if w[0] == "--env-optional" {
            match std::fs::metadata(&w[1]) {
                Ok(_) => env_files.push(w[1].clone()),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => {
                    return Err(err)
                        .with_context(|| format!("checking optional env file {}", w[1]));
                }
            }
        }
    }
    Ok(env_files)
}

fn required_state_dir(args: &[String]) -> Result<PathBuf> {
    let mut dir = None;
    for (i, flag) in args.iter().enumerate().skip(3) {
        ensure!(!flag.starts_with("--state-dir="), "use --state-dir DIR");
        if flag == "--state-dir" {
            ensure!(dir.is_none(), "duplicate --state-dir");
            let value = args.get(i + 1).context("missing --state-dir value")?;
            ensure!(
                !value.is_empty()
                    && value == value.trim()
                    && !value.starts_with('-')
                    && !value.contains(char::is_control),
                "invalid --state-dir value"
            );
            dir = Some(PathBuf::from(value));
        }
    }
    let dir = dir.context("explicit --state-dir DIR required")?;
    if let Some(root) = std::env::var_os("STATE_DIRECTORY") {
        ensure!(
            dir.canonicalize()? == PathBuf::from(root).canonicalize()?,
            "--state-dir differs from systemd StateDirectory"
        );
    }
    Ok(dir)
}

fn flatten_options(args: &[String]) -> Result<Option<PairPortfolioFlattenOptions>> {
    if !matches!(
        args.get(1).map(String::as_str),
        Some("--flatten-once" | "--portfolio-flatten-once")
    ) {
        ensure!(
            !args.iter().skip(2).any(|flag| {
                [
                    "--flatten-once",
                    "--portfolio-flatten-once",
                    "--reconcile-journal",
                    "--attest",
                    "--reason",
                ]
                .iter()
                .any(|name| flag.starts_with(name))
            }),
            "recovery options require --flatten-once or --portfolio-flatten-once"
        );
        return Ok(None);
    }
    ensure!(
        args.get(2)
            .is_some_and(|path| !path.trim().is_empty() && !path.starts_with('-')),
        "missing recovery config path"
    );
    let mut opts = PairPortfolioFlattenOptions {
        state_dir: required_state_dir(args)?,
        ..Default::default()
    };
    let mut targets = BTreeSet::new();
    let mut ticket = None;
    let mut flags = args.iter().skip(3);
    while let Some(flag) = flags.next() {
        match flag.as_str() {
            "--confirm-live-canary" => {
                ensure!(!opts.confirm_live_canary, "duplicate live confirmation");
                opts.confirm_live_canary = true;
            }
            "--reconcile-journal" => {
                ensure!(!opts.reconcile_journal, "duplicate --reconcile-journal");
                opts.reconcile_journal = true;
            }
            "--env"
            | "--env-optional"
            | "--state-dir"
            | "--attest-unwitnessed-terminal"
            | "--reason" => {
                let value = flags
                    .next()
                    .with_context(|| format!("missing value for {flag}"))?;
                ensure!(
                    !value.trim().is_empty() && !value.starts_with('-'),
                    "invalid value for {flag}"
                );
                if flag == "--reason" {
                    ensure!(ticket.replace(value.clone()).is_none(), "duplicate ticket");
                } else if flag == "--attest-unwitnessed-terminal" {
                    ensure!(targets.insert(value.clone()), "duplicate attestation ID");
                }
            }
            _ => bail!("unexpected recovery argument"),
        }
    }
    ensure!(
        opts.confirm_live_canary,
        "recovery requires --confirm-live-canary"
    );
    opts.attestation = match (targets.is_empty(), ticket) {
        (true, None) => None,
        (false, Some(ticket)) if opts.reconcile_journal => Some((targets, ticket)),
        _ => bail!("manual attestation requires --reconcile-journal, a client ID and a ticket"),
    };
    opts.env_files = collect_env_files(args)?;
    Ok(Some(opts))
}

fn validate_shadow_only_flags(args: &[String]) -> Result<()> {
    let cmd = args.get(1).map(String::as_str);
    let is_shadow = matches!(cmd, Some("--shadow" | "--portfolio-shadow"));
    let mut parity_count = 0usize;
    for flag in args.iter().skip(1) {
        if flag.starts_with("--assume-fx-parity=") {
            bail!("--assume-fx-parity takes no value");
        }
        if flag == "--assume-fx-parity" {
            ensure!(
                is_shadow,
                "--assume-fx-parity is only allowed with --shadow or --portfolio-shadow"
            );
            parity_count += 1;
        }
    }
    ensure!(parity_count <= 1, "duplicate --assume-fx-parity");
    Ok(())
}

fn parse_shadow_args(
    args: &[String],
    default_duration_secs: u64,
    default_poll_ms: u64,
) -> Result<(String, ShadowOptions)> {
    validate_shadow_only_flags(args)?;
    let cmd = args.get(1).map(String::as_str);
    ensure!(
        matches!(cmd, Some("--shadow" | "--portfolio-shadow")),
        "expected --shadow or --portfolio-shadow"
    );
    let path = args
        .get(2)
        .filter(|p| !p.trim().is_empty() && !p.starts_with('-'))
        .context("missing shadow config path")?
        .clone();
    let mut duration_secs: Option<u64> = None;
    let mut poll_ms: Option<u64> = None;
    let mut assume_fx_parity = false;
    let mut flags = args.iter().skip(3);
    while let Some(flag) = flags.next() {
        match flag.as_str() {
            "--assume-fx-parity" => {
                ensure!(!assume_fx_parity, "duplicate --assume-fx-parity");
                assume_fx_parity = true;
            }
            "--duration-secs" => {
                ensure!(duration_secs.is_none(), "duplicate --duration-secs");
                let raw = flags.next().context("missing value for --duration-secs")?;
                duration_secs = Some(
                    raw.parse::<u64>()
                        .context("invalid --duration-secs value")?,
                );
            }
            "--poll-ms" => {
                ensure!(poll_ms.is_none(), "duplicate --poll-ms");
                let raw = flags.next().context("missing value for --poll-ms")?;
                let parsed = raw.parse::<u64>().context("invalid --poll-ms value")?;
                ensure!(parsed > 0, "--poll-ms must be > 0");
                poll_ms = Some(parsed);
            }
            _ => bail!("unexpected shadow argument: {flag}"),
        }
    }
    Ok((
        path,
        ShadowOptions {
            duration_secs: duration_secs.unwrap_or(default_duration_secs),
            poll_ms: poll_ms.unwrap_or(default_poll_ms),
            assume_fx_parity,
        },
    ))
}

fn load_config(path: &str) -> Result<PairBasisConfig> {
    let raw = std::fs::read_to_string(path).with_context(|| format!("reading {path}"))?;
    let cfg: PairBasisConfig = toml::from_str(&raw).with_context(|| format!("parsing {path}"))?;
    cfg.validate()?;
    Ok(cfg)
}

fn load_portfolio_config(path: &str) -> Result<PairPortfolioConfig> {
    let raw = std::fs::read_to_string(path).with_context(|| format!("reading {path}"))?;
    let cfg: PairPortfolioConfig =
        toml::from_str(&raw).with_context(|| format!("parsing {path}"))?;
    cfg.expand_and_validate()?;
    Ok(cfg)
}

#[derive(Debug, Serialize)]
struct MatrixRow {
    pair_id: String,
    primary: String,
    hedge: String,
    settlement: String,
    topology: String,
    rt_taker_fee_bps: f64,
    rt_maker_p_fee_bps: f64,
    ok_samples: usize,
    total_samples: usize,
    primary_spread_bps: Option<f64>,
    hedge_spread_bps: Option<f64>,
    best_long_primary_bp: Option<f64>,
    best_short_primary_bp: Option<f64>,
    best_net_taker_bp: Option<f64>,
    best_net_maker_p_bp: Option<f64>,
    p50_rtt_ms: Option<f64>,
    last_error: Option<String>,
}

fn spec(
    venue: VenueKind,
    market: &str,
    asset_class: &str,
    maker_fee_bps: f64,
    taker_fee_bps: f64,
    taker_delay_ms: u64,
) -> VenueMarketSpec {
    VenueMarketSpec {
        venue,
        market: market.to_owned(),
        asset_class: asset_class.to_owned(),
        tier: "default".to_owned(),
        settlement_currency: None,
        maker_fee_bps,
        taker_fee_bps,
        maker_delay_ms: 0,
        taker_delay_ms,
        step_size: Decimal::new(1, 3),
        min_order_size: Decimal::new(1, 3),
        min_order_notional_usd: 10.0,
        shm_exchange_id: None,
        shm_symbol_id: None,
    }
}

fn default_matrix_catalog() -> Vec<(String, VenueMarketSpec, VenueMarketSpec)> {
    vec![
        (
            "arcus_xyz_nvda".into(),
            spec(VenueKind::Arcus, "NVDA-USD", "equity", 0.0, 2.25, 0),
            spec(VenueKind::TradeXyz, "xyz:NVDA", "equity", 0.30, 0.90, 0),
        ),
        (
            "arcus_xyz_mu".into(),
            spec(VenueKind::Arcus, "MU-USD", "equity", 0.0, 2.25, 0),
            spec(VenueKind::TradeXyz, "xyz:MU", "equity", 0.30, 0.90, 0),
        ),
        (
            "arcus_xyz_meta".into(),
            spec(VenueKind::Arcus, "META-USD", "equity", 0.0, 2.25, 0),
            spec(VenueKind::TradeXyz, "xyz:META", "equity", 0.30, 0.90, 0),
        ),
        (
            "xyz_entropy_nvda".into(),
            spec(VenueKind::TradeXyz, "xyz:NVDA", "equity", 0.30, 0.90, 0),
            spec(VenueKind::Entropy, "io:NVDA", "equity", 0.30, 0.90, 0),
        ),
        (
            "xyz_entropy_aapl".into(),
            spec(VenueKind::TradeXyz, "xyz:AAPL", "equity", 0.30, 0.90, 0),
            spec(VenueKind::Entropy, "io:AAPL", "equity", 0.30, 0.90, 0),
        ),
        #[cfg(feature = "venue-bulk")]
        (
            "bulk_hl_btc".into(),
            spec(VenueKind::Bulk, "BTC-USD", "crypto", 0.0, 3.50, 0),
            spec(VenueKind::Hyperliquid, "BTC", "crypto", 1.50, 4.50, 0),
        ),
        #[cfg(feature = "venue-bulk")]
        (
            "bulk_hl_eth".into(),
            spec(VenueKind::Bulk, "ETH-USD", "crypto", 0.0, 3.50, 0),
            spec(VenueKind::Hyperliquid, "ETH", "crypto", 1.50, 4.50, 0),
        ),
        #[cfg(feature = "venue-bulk")]
        (
            "bulk_hl_sol".into(),
            spec(VenueKind::Bulk, "SOL-USD", "crypto", 0.0, 3.50, 0),
            spec(VenueKind::Hyperliquid, "SOL", "crypto", 1.50, 4.50, 0),
        ),
        #[cfg(feature = "venue-bulk")]
        (
            "bulk_xyz_nvda".into(),
            spec(VenueKind::Bulk, "NVDA-USD", "equity", 0.0, 3.50, 0),
            spec(VenueKind::TradeXyz, "xyz:NVDA", "equity", 0.30, 0.90, 0),
        ),
        #[cfg(feature = "venue-bulk")]
        (
            "bulk_xyz_mu".into(),
            spec(VenueKind::Bulk, "MU-USD", "equity", 0.0, 3.50, 0),
            spec(VenueKind::TradeXyz, "xyz:MU", "equity", 0.30, 0.90, 0),
        ),
        (
            "arcus_hl_btc".into(),
            spec(VenueKind::Arcus, "BTC-USD", "crypto", 1.50, 4.50, 0),
            spec(VenueKind::Hyperliquid, "BTC", "crypto", 1.50, 4.50, 0),
        ),
        #[cfg(feature = "venue-lighter")]
        (
            "xyz_lighter_nvda".into(),
            spec(VenueKind::TradeXyz, "xyz:NVDA", "equity", 0.30, 0.90, 0),
            spec(VenueKind::Lighter, "110", "equity", 0.0, 0.0, 300),
        ),
    ]
}

async fn probe_pair_row(
    pair_id: String,
    primary_spec: VenueMarketSpec,
    hedge_spec: VenueMarketSpec,
    samples: usize,
) -> Result<MatrixRow> {
    let audit = audit_pair_capabilities(&primary_spec, &hedge_spec, false)?;
    let p_port = PublicRestBookPort::new(primary_spec.clone())?;
    let h_port = PublicRestBookPort::new(hedge_spec.clone())?;

    let mut rtts_ms: Vec<f64> = Vec::new();
    let mut p_spreads: Vec<f64> = Vec::new();
    let mut h_spreads: Vec<f64> = Vec::new();
    let mut best_lp: Option<f64> = None;
    let mut best_sp: Option<f64> = None;
    let mut last_error: Option<String> = None;
    let mut ok = 0usize;

    for idx in 0..samples {
        let t0 = Instant::now();
        let now_ms = now_unix_ms();
        let (pr, hr) = tokio::join!(p_port.fetch_book(now_ms), h_port.fetch_book(now_ms));
        let elapsed_ms = t0.elapsed().as_secs_f64() * 1_000.0;
        match (pr, hr) {
            (Ok(pb), Ok(hb)) => {
                ok += 1;
                rtts_ms.push(elapsed_ms);
                if let (Some(pb_bid), Some(pb_ask), Some(hb_bid), Some(hb_ask)) = (
                    pb.bid_px.to_f64(),
                    pb.ask_px.to_f64(),
                    hb.bid_px.to_f64(),
                    hb.ask_px.to_f64(),
                ) && pb_bid > 0.0
                    && hb_bid > 0.0
                {
                    let p_mid = 0.5 * (pb_bid + pb_ask);
                    let h_mid = 0.5 * (hb_bid + hb_ask);
                    p_spreads.push(((pb_ask - pb_bid) / p_mid) * 10_000.0);
                    h_spreads.push(((hb_ask - hb_bid) / h_mid) * 10_000.0);
                    let lp = ((hb_bid - pb_ask) / pb_ask) * 10_000.0;
                    let sp = ((pb_bid - hb_ask) / hb_ask) * 10_000.0;
                    best_lp = Some(best_lp.map_or(lp, |cur| cur.max(lp)));
                    best_sp = Some(best_sp.map_or(sp, |cur| cur.max(sp)));
                }
            }
            (Err(e), _) => last_error = Some(format!("primary:{e}")),
            (_, Err(e)) => last_error = Some(format!("hedge:{e}")),
        }
        if idx + 1 < samples {
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }

    rtts_ms.sort_by(|a, b| a.total_cmp(b));
    let p50_rtt = (!rtts_ms.is_empty()).then(|| rtts_ms[rtts_ms.len() / 2]);
    let mean = |xs: &[f64]| (!xs.is_empty()).then(|| xs.iter().sum::<f64>() / xs.len() as f64);
    let best_raw = match (best_lp, best_sp) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (a, b) => a.or(b),
    };
    let one_side_taker = primary_spec.taker_fee_bps + hedge_spec.taker_fee_bps;
    let one_side_maker_p = primary_spec.maker_fee_bps + hedge_spec.taker_fee_bps;

    Ok(MatrixRow {
        pair_id,
        primary: format!("{}:{}", primary_spec.venue, primary_spec.market),
        hedge: format!("{}:{}", hedge_spec.venue, hedge_spec.market),
        settlement: format!("{}/{}", audit.primary_settlement, audit.hedge_settlement),
        topology: format!("{:?}", audit.recommended_topology),
        rt_taker_fee_bps: audit.roundtrip_taker_fee_bps,
        rt_maker_p_fee_bps: audit.roundtrip_maker_primary_fee_bps,
        ok_samples: ok,
        total_samples: samples,
        primary_spread_bps: mean(&p_spreads),
        hedge_spread_bps: mean(&h_spreads),
        best_long_primary_bp: best_lp,
        best_short_primary_bp: best_sp,
        best_net_taker_bp: best_raw.map(|r| r - one_side_taker),
        best_net_maker_p_bp: best_raw.map(|r| r - one_side_maker_p),
        p50_rtt_ms: p50_rtt,
        last_error,
    })
}

async fn run_shadow(cfg: PairBasisConfig, opts: ShadowOptions) -> Result<()> {
    let summary = run_single_shadow_with_options(cfg, opts).await?;
    println!("{}", serde_json::to_string_pretty(&summary)?);
    Ok(())
}

const USAGE: &str = "Usage:\n  pair_basis --help\n  pair_basis --check <config.toml>\n  pair_basis --probe <config.toml> [--samples N]\n  pair_basis --shadow <config.toml> [--duration-secs N] [--poll-ms MS] [--assume-fx-parity]\n  pair_basis --canary-preflight <config.toml> --env <file> [--env <file2>] [--state-dir DIR]\n  pair_basis --canary <config.toml> --env <file> [--env <file2>] --state-dir DIR [--poll-ms MS] [--reconcile-ms MS] [--duration-secs N] [--confirm-live-canary]\n  pair_basis --flatten-once <config.toml> --env <file> [--env <file2>] --state-dir DIR --confirm-live-canary [--reconcile-journal [--attest-unwitnessed-terminal CID --reason TICKET]]\n  pair_basis --portfolio-check <portfolio.toml> [--state-dir ORIGINAL_DIR]\n  pair_basis --portfolio-shadow <portfolio.toml> [--duration-secs N] [--poll-ms MS] [--assume-fx-parity]\n  pair_basis --portfolio-preflight <portfolio.toml> --env <file> [--env <file2>] [--state-dir DIR]\n  pair_basis --portfolio-canary <portfolio.toml> --env <file> [--env <file2>] --state-dir DIR [--poll-ms MS] [--reconcile-ms MS] [--duration-secs N] [--confirm-live-canary]\n  pair_basis --portfolio-flatten-once <portfolio.toml> --env <file> [--env <file2>] --state-dir DIR --confirm-live-canary [--reconcile-journal [--attest-unwitnessed-terminal CID --reason TICKET]]\n  pair_basis --matrix [--samples N]";

fn is_help_flag(cmd: Option<&std::ffi::OsStr>) -> bool {
    cmd.is_some_and(|c| c == "--help" || c == "-h")
}

fn should_start_e4_producer(cmd: Option<&std::ffi::OsStr>) -> bool {
    cmd.is_some_and(|c| c != "--help" && c != "-h" && c != "--portfolio-check" && c != "--check")
}

fn ensure_compiled_live_venue(pair_id: &str, leg: &str, venue: VenueKind) -> Result<()> {
    match venue {
        VenueKind::Lighter | VenueKind::LighterRobinhood if !cfg!(feature = "venue-lighter") => {
            bail!(
                "pair '{pair_id}' {leg} venue is {venue}, which is not compiled into this binary (rebuild with --features venue-lighter)"
            )
        }
        VenueKind::Bulk if !cfg!(feature = "venue-bulk") => bail!(
            "pair '{pair_id}' {leg} venue is {venue}, which is not compiled into this binary (rebuild with --features venue-bulk)"
        ),
        _ => Ok(()),
    }
}

fn ensure_compiled_venues_for_pair(cfg: &PairBasisConfig) -> Result<()> {
    ensure_compiled_live_venue(&cfg.pair_id, "primary", cfg.primary.venue)?;
    ensure_compiled_live_venue(&cfg.pair_id, "hedge", cfg.hedge.venue)?;
    Ok(())
}

fn main() -> Result<()> {
    let first_arg = std::env::args_os().nth(1);
    if is_help_flag(first_arg.as_deref()) {
        println!("{USAGE}");
        return Ok(());
    }
    // Config-only ExecStartPre runs under a different PID in the same unit.
    // Retain the producer until the entire request runtime has shut down.
    let _producer = should_start_e4_producer(first_arg.as_deref())
        .then(aleph_tx::order_budget::start_e4_producer)
        .flatten();
    run_cli()
}

#[tokio::main]
async fn run_cli() -> Result<()> {
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();
    let args: Vec<String> = std::env::args().collect();
    let Some(cmd) = args.get(1).map(String::as_str) else {
        bail!("{USAGE}");
    };
    if matches!(cmd, "--help" | "-h") {
        println!("{USAGE}");
        return Ok(());
    }
    validate_shadow_only_flags(&args)?;
    if let Some(opts) = flatten_options(&args)? {
        let path = &args[2];
        let report = if cmd == "--flatten-once" {
            run_single_flatten_once(&load_config(path)?, &opts).await?
        } else {
            run_portfolio_flatten_once(&load_portfolio_config(path)?, &opts).await?
        };
        println!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(());
    }
    let preflight_dir = || {
        args.iter()
            .any(|a| a.starts_with("--state-dir"))
            .then(|| required_state_dir(&args))
            .transpose()
    };
    match cmd {
        "--check" => {
            let path = args.get(2).context("missing config path")?;
            let cfg = load_config(path)?;
            let audit = cfg.validate()?;
            ensure_compiled_venues_for_pair(&cfg)?;
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({
                    "status": "ok",
                    "pair_id": cfg.pair_id,
                    "audit": audit,
                }))?
            );
            Ok(())
        }
        "--probe" => {
            let path = args.get(2).context("missing config path")?;
            let samples = args
                .windows(2)
                .find(|w| w[0] == "--samples")
                .and_then(|w| w[1].parse::<usize>().ok())
                .unwrap_or(5);
            let cfg = load_config(path)?;
            let row = probe_pair_row(cfg.pair_id, cfg.primary, cfg.hedge, samples).await?;
            println!("{}", serde_json::to_string_pretty(&row)?);
            Ok(())
        }
        "--shadow" => {
            let (path, opts) = parse_shadow_args(&args, 15, 200)?;
            let cfg = load_config(&path)?;
            run_shadow(cfg, opts).await
        }
        "--canary-preflight" => {
            let path = args.get(2).context("missing config path")?;
            let env_files = collect_env_files(&args)?;
            let cfg = load_config(path)?;
            let report = run_canary_preflight(cfg, &env_files, preflight_dir()?.as_deref()).await?;
            println!("{}", serde_json::to_string_pretty(&report)?);
            Ok(())
        }
        "--canary" => {
            let path = args.get(2).context("missing config path")?;
            let env_files = collect_env_files(&args)?;
            let state_dir = required_state_dir(&args)?;
            let poll_ms = args
                .windows(2)
                .find(|w| w[0] == "--poll-ms")
                .and_then(|w| w[1].parse::<u64>().ok())
                .unwrap_or(100);
            let reconcile_interval_ms = args
                .windows(2)
                .find(|w| w[0] == "--reconcile-ms")
                .and_then(|w| w[1].parse::<u64>().ok())
                .unwrap_or(30_000);
            let max_duration_secs = args
                .windows(2)
                .find(|w| w[0] == "--duration-secs")
                .and_then(|w| w[1].parse::<u64>().ok());
            let confirm_live_canary = args.iter().any(|a| a == "--confirm-live-canary");
            let cfg = load_config(path)?;
            let opts = PairBasisRunOptions {
                env_files,
                state_dir,
                confirm_live_canary,
                poll_ms,
                reconcile_interval_ms,
                max_duration_secs,
            };
            let report = run_live_canary(cfg, opts).await?;
            println!("{}", serde_json::to_string_pretty(&report)?);
            Ok(())
        }
        "--portfolio-check" => {
            let path = args.get(2).context("missing portfolio config path")?;
            let cfg = load_portfolio_config(path)?;
            let verified_legacy_slots = if args.iter().any(|a| a.starts_with("--state-dir")) {
                Some(
                    aleph_tx::runtime::pair_basis_portfolio::verify_legacy_cutover(
                        &cfg,
                        &required_state_dir(&args)?,
                    )?,
                )
            } else {
                None
            };
            let expanded = cfg.expand_and_validate()?;
            for (c, _) in &expanded {
                ensure_compiled_venues_for_pair(c)?;
            }
            let pairs: Vec<_> = expanded
                .into_iter()
                .map(|(c, a)| {
                    serde_json::json!({
                        "pair_id": c.pair_id,
                        "primary": format!("{}:{}", c.primary.venue, c.primary.market),
                        "hedge": format!("{}:{}", c.hedge.venue, c.hedge.market),
                        "rt_taker_fee_bps": a.roundtrip_taker_fee_bps,
                        "topology": format!("{:?}", a.recommended_topology),
                    })
                })
                .collect();
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({
                    "status": "ok",
                    "portfolio_id": cfg.portfolio_id,
                    "portfolio_max_notional_usd": cfg.portfolio_max_notional_usd,
                    "max_open_pairs": cfg.max_open_pairs,
                    "max_open_slots_per_venue": cfg.max_open_slots_per_venue,
                    "pair_count": pairs.len(),
                    "verified_legacy_slots": verified_legacy_slots,
                    "pairs": pairs,
                }))?
            );
            Ok(())
        }
        "--portfolio-shadow" => {
            let (path, opts) = parse_shadow_args(&args, 20, 50)?;
            let cfg = load_portfolio_config(&path)?;
            let report = run_portfolio_shadow_with_options(&cfg, opts).await?;
            println!("{}", serde_json::to_string_pretty(&report)?);
            Ok(())
        }
        "--portfolio-preflight" => {
            let path = args.get(2).context("missing portfolio config path")?;
            let env_files = collect_env_files(&args)?;
            let cfg = load_portfolio_config(path)?;
            let report =
                run_portfolio_preflight(&cfg, &env_files, preflight_dir()?.as_deref()).await?;
            println!("{}", serde_json::to_string_pretty(&report)?);
            Ok(())
        }
        "--portfolio-canary" => {
            let path = args.get(2).context("missing portfolio config path")?;
            let env_files = collect_env_files(&args)?;
            let state_dir = required_state_dir(&args)?;
            let poll_ms = args
                .windows(2)
                .find(|w| w[0] == "--poll-ms")
                .and_then(|w| w[1].parse::<u64>().ok())
                .unwrap_or(100);
            let reconcile_interval_ms = args
                .windows(2)
                .find(|w| w[0] == "--reconcile-ms")
                .and_then(|w| w[1].parse::<u64>().ok())
                .unwrap_or(30_000);
            let max_duration_secs = args
                .windows(2)
                .find(|w| w[0] == "--duration-secs")
                .and_then(|w| w[1].parse::<u64>().ok());
            let confirm_live_canary = args.iter().any(|a| a == "--confirm-live-canary");
            let cfg = load_portfolio_config(path)?;
            let opts = PairBasisRunOptions {
                env_files,
                state_dir,
                confirm_live_canary,
                poll_ms,
                reconcile_interval_ms,
                max_duration_secs,
            };
            let report = run_portfolio_live_canary(&cfg, opts).await?;
            println!("{}", serde_json::to_string_pretty(&report)?);
            Ok(())
        }
        "--matrix" => {
            let samples = args
                .windows(2)
                .find(|w| w[0] == "--samples")
                .and_then(|w| w[1].parse::<usize>().ok())
                .unwrap_or(5);
            let futs = default_matrix_catalog()
                .into_iter()
                .map(|(id, p, h)| probe_pair_row(id, p, h, samples));
            let results = futures::future::join_all(futs).await;
            let mut rows = Vec::new();
            for item in results {
                rows.push(item?);
            }
            println!("{}", serde_json::to_string_pretty(&rows)?);
            Ok(())
        }
        _ => bail!("{USAGE}"),
    }
}

#[cfg(test)]
#[path = "pair_basis/tests.rs"]
mod tests;
