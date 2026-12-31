//! Cross-venue replay, market discovery, and explicit Arcus REST operations.
#[path = "cross_venue/arcus_cli.rs"]
mod arcus_cli;
#[path = "cross_venue/basis_cli.rs"]
mod basis_cli;
#[path = "cross_venue/dst_cli.rs"]
mod dst_cli;
#[path = "cross_venue/funding_cli.rs"]
mod funding_cli;
use aleph_tx::{
    capture::{CaptureConfig, compile_with_options as compile_capture},
    exchanges::{arcus, bulk, hyperliquid, variational},
    hedging::{HedgeAction, HedgeMachine, HedgePlan, OrderUpdate},
    strategy::basis_replay::run_basis_benchmark,
    strategy::cross_venue::{
        PlanKind, PlanRejection, PlannerConfig, TradePlan, VenueSnapshot, evaluate_pair,
    },
    strategy::cross_venue_router::simulate_midflight_jump_comparison,
    strategy::glft::run_glft_benchmark,
    strategy::matched_settlement::MatchedSettlement,
    strategy::multiday_carry::{
        MultiDayCarryPortfolioRequest, MultiDayCarryScenario, evaluate_multiday_carry_portfolio,
    },
    strategy::multiday_carry_v2::MultiDayCarryV2Scenario,
    strategy::pipeline_driver::run_pipeline_benchmark,
    strategy::pipeline_tape::run_pipeline_tape_file,
    strategy::portfolio_risk::{
        BasisPortfolioCapRequest, PortfolioRiskScenario, allocate_basis_portfolio_caps,
        evaluate_portfolio_risk_scenario,
    },
    strategy::relative_value::{
        Frame as PerpFrame, MakerFirstConfig, MakerFirstEvent, PairConfig, PaperReport,
        PaperScenario, PaperWindow, run_maker_first, run_paper, run_paper_frames_with_window,
    },
    venues::{VenueRegistry, audited_execution_capabilities},
};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::json;
use std::{
    collections::HashSet,
    fs::{self, File},
    io::{BufRead, BufReader, BufWriter, Read},
    path::Path,
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Replay {
    #[serde(default)]
    config: PlannerConfig,
    frames: Vec<Frame>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Frame {
    now_ms: u64,
    snapshots: Vec<VenueSnapshot>,
}

#[derive(Serialize)]
struct Candidate {
    buy: String,
    sell: String,
    kind: PlanKind,
    shares_risk_domain: bool,
    result: std::result::Result<TradePlan, PlanRejection>,
}

fn evaluate(
    frame: &Frame,
    config: &PlannerConfig,
    registry: &VenueRegistry,
) -> Result<Vec<Candidate>> {
    ensure!(
        (2..=32).contains(&frame.snapshots.len()),
        "Each frame needs 2 to 32 snapshots"
    );
    let mut identities = HashSet::new();
    let venues = frame
        .snapshots
        .iter()
        .map(|snapshot| {
            ensure!(
                identities.insert((&snapshot.venue, &snapshot.instrument.base)),
                "Duplicate venue/base in replay frame"
            );
            registry.validate_snapshot(snapshot)
        })
        .collect::<Result<Vec<_>>>()?;
    let mut candidates = Vec::new();
    for (i, buy) in frame.snapshots.iter().enumerate() {
        for (j, sell) in frame.snapshots.iter().enumerate() {
            if i == j {
                continue;
            }
            for kind in [PlanKind::SpreadCapture, PlanKind::FundingCarry] {
                candidates.push(Candidate {
                    buy: buy.venue.clone(),
                    sell: sell.venue.clone(),
                    kind,
                    shares_risk_domain: venues[i].risk_domain == venues[j].risk_domain,
                    result: evaluate_pair(buy, sell, config, frame.now_ms, kind),
                });
            }
        }
    }
    Ok(candidates)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct HedgeReplay {
    plan: HedgePlan,
    #[serde(default)]
    allow_shared_risk_domain: bool,
    events: Vec<HedgeEvent>,
}

#[derive(Deserialize)]
struct HedgeEvent {
    now_ms: u64,
    #[serde(flatten)]
    event: Event,
}

#[derive(Deserialize)]
#[serde(tag = "event", rename_all = "snake_case", deny_unknown_fields)]
enum Event {
    Poll,
    Update { update: OrderUpdate },
    Uncertain { client_order_id: String },
    Reconcile { update: OrderUpdate },
}

fn replay_hedge(replay: HedgeReplay, registry: &VenueRegistry) -> Result<serde_json::Value> {
    let primary = registry.get(&replay.plan.primary.venue)?;
    let hedge = registry.get(&replay.plan.hedge.venue)?;
    ensure!(
        primary.liquidity_domain != hedge.liquidity_domain,
        "Hedge legs share a book"
    );
    ensure!(
        replay.allow_shared_risk_domain || primary.risk_domain != hedge.risk_domain,
        "Hedge legs share an infrastructure risk domain"
    );
    for venue in [primary, hedge] {
        ensure!(
            venue.has_order_book(),
            "{} has no limit order book",
            venue.id
        );
    }
    ensure!(!replay.events.is_empty(), "Hedge replay is empty");
    let mut machine = HedgeMachine::new(replay.plan)?;
    let mut now = 0;
    let mut actions: Vec<HedgeAction> = Vec::new();
    for (index, frame) in replay.events.into_iter().enumerate() {
        ensure!(
            frame.now_ms >= now && frame.now_ms > 0,
            "Hedge event times must be positive and monotonic"
        );
        now = frame.now_ms;
        let result = match frame.event {
            Event::Poll => machine.next_action(now).map(|action| actions.push(action)),
            Event::Update { update } => machine.apply_update(update).map(|_| ()),
            Event::Uncertain { client_order_id } => machine.mark_uncertain(&client_order_id),
            Event::Reconcile { update } => machine.reconcile_order(update).map(|_| ()),
        };
        result.with_context(|| format!("Hedge event {}", index + 1))?;
    }
    Ok(json!({
        "mode": "offline",
        "actions": actions,
        "residual_base": machine.residual_base()?.to_string(),
        "checkpoint": machine.snapshot(),
    }))
}

fn read_replay<T: DeserializeOwned>(path: &str) -> Result<T> {
    const LIMIT: u64 = 16 * 1024 * 1024;
    let mut bytes = Vec::new();
    File::open(path)?.take(LIMIT + 1).read_to_end(&mut bytes)?;
    ensure!(bytes.len() as u64 <= LIMIT, "Replay exceeds 16 MiB");
    Ok(serde_json::from_slice(&bytes)?)
}

fn stream_paper(mut reader: impl BufRead, registry: &VenueRegistry) -> Result<PaperReport> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Header {
        pair: PairConfig,
        one_way_latency_ms: u64,
        trade_from_ms: Option<u64>,
        trade_until_ms: Option<u64>,
        drain_until_ms: Option<u64>,
        #[serde(default)]
        funding_guard_ms: u64,
    }
    let mut bytes = Vec::new();
    let header: Header =
        read_record(&mut reader, &mut bytes)?.context("Missing paper replay header")?;
    let mut line = 1;
    let frames = std::iter::from_fn(|| {
        line += 1;
        read_record::<PerpFrame>(&mut reader, &mut bytes)
            .with_context(|| format!("Invalid replay frame on line {line}"))
            .transpose()
    });
    run_paper_frames_with_window(
        &header.pair,
        header.one_way_latency_ms,
        header.trade_from_ms,
        header.funding_guard_ms,
        PaperWindow::from_bounds(header.trade_until_ms, header.drain_until_ms)?,
        frames,
        registry,
    )
}

fn read_record<T: DeserializeOwned>(
    reader: &mut impl BufRead,
    bytes: &mut Vec<u8>,
) -> Result<Option<T>> {
    const LIMIT: u64 = 1024 * 1024;
    bytes.clear();
    if reader.take(LIMIT + 1).read_until(b'\n', bytes)? == 0 {
        return Ok(None);
    }
    ensure!(bytes.len() as u64 <= LIMIT, "Replay record exceeds 1 MiB");
    Ok(Some(serde_json::from_slice(bytes)?))
}

fn print(value: &impl Serialize) -> Result<()> {
    serde_json::to_writer_pretty(std::io::stdout().lock(), value)?;
    println!();
    Ok(())
}

fn run_basis_portfolio_caps(
    file: &str,
) -> Result<aleph_tx::strategy::portfolio_risk::BasisPortfolioCapPlan> {
    let req: BasisPortfolioCapRequest = read_replay(file)?;
    Ok(allocate_basis_portfolio_caps(&req)?)
}

fn export_venues_json(registry: &VenueRegistry) -> Result<String> {
    let venues: Vec<_> = registry.iter().collect();
    Ok(serde_json::to_string_pretty(&venues)?)
}

fn export_capabilities_json() -> Result<String> {
    let mut caps = audited_execution_capabilities();
    caps.sort_by(|a, b| {
        (
            a.venue_id,
            a.tier,
            format!("{:?}", a.asset_scope),
            a.liquidity_domain,
        )
            .cmp(&(
                b.venue_id,
                b.tier,
                format!("{:?}", b.asset_scope),
                b.liquidity_domain,
            ))
    });
    Ok(serde_json::to_string_pretty(&caps)?)
}

fn open_capture_stream(input: &str) -> Result<Box<dyn BufRead>> {
    if input == "-" || input == "/dev/stdin" {
        return Ok(Box::new(BufReader::with_capacity(
            1024 * 1024,
            std::io::stdin(),
        )));
    }
    let parts: Vec<&str> = input.split(',').filter(|s| !s.is_empty()).collect();
    ensure!(!parts.is_empty(), "capture input path is empty");
    let mut reader: Box<dyn Read> = Box::new(File::open(parts[0])?);
    for part in &parts[1..] {
        reader = Box::new(reader.chain(File::open(part)?));
    }
    Ok(Box::new(BufReader::with_capacity(1024 * 1024, reader)))
}

fn capture_to_replay(
    config: &CaptureConfig,
    precise_times: bool,
    input: &str,
    output: &str,
    registry: &VenueRegistry,
) -> Result<()> {
    let input = open_capture_stream(input)?;
    let output = Path::new(output);
    ensure!(
        output.extension().is_some_and(|suffix| suffix == "ndjson"),
        "output must have the .ndjson extension"
    );
    let temporary = output.with_extension(format!("{}.partial", uuid::Uuid::new_v4()));
    let result: Result<_> = (|| {
        let file = File::create_new(&temporary)?;
        let coverage = compile_capture(
            config,
            config.precise_times || precise_times,
            input,
            BufWriter::with_capacity(1024 * 1024, &file),
            registry,
        )?;
        file.sync_all()?;
        // Publish a complete replay and never overwrite an earlier dataset.
        fs::hard_link(&temporary, output).context("publish replay without overwriting")?;
        Ok(coverage)
    })();
    if temporary.exists() {
        fs::remove_file(&temporary)?;
    }
    print(&result?)
}

#[tokio::main]
async fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let registry = VenueRegistry::default();
    match args.as_slice() {
        [venue, network, command @ ..] if venue == "arcus" => {
            arcus_cli::run(network, command).await
        }
        [command, rest @ ..] if command == "dst-sim" => dst_cli::run(rest),
        [command] if command == "venues" => {
            println!("{}", export_venues_json(&registry)?);
            Ok(())
        }
        [command] if command == "capabilities" => {
            println!("{}", export_capabilities_json()?);
            Ok(())
        }
        [command] if command == "router-fault-bench" => {
            print(&simulate_midflight_jump_comparison()?)
        }
        [command] if command == "glft-bench" => print(&run_glft_benchmark()?),
        [command] if command == "pipeline-bench" => print(&run_pipeline_benchmark()?),
        [command] if command == "basis-bench" => print(&run_basis_benchmark()?),
        [command, config, tape] if command == "pipeline-replay" => {
            println!(
                "{}",
                serde_json::to_string_pretty(&run_pipeline_tape_file(
                    Path::new(config),
                    Path::new(tape),
                )?)?
            );
            Ok(())
        }
        [command, rest @ ..] if basis_cli::handles(command) => {
            print(&basis_cli::run(command, rest)?)
        }
        [command, venue, tier, asset_class] if command == "capability-check" => {
            print(&registry.resolve_execution_capability(venue, tier, asset_class)?)
        }
        [command, journal, evidence @ ..]
            if command == "hedge-journal-audit" && evidence.len() <= 1 =>
        {
            // Offline and read-only: no client, credential or network access.
            let report = aleph_tx::live_hedge::audit::audit_files(
                Path::new(journal),
                evidence.first().map(Path::new),
            )?;
            print(&report)?;
            std::process::exit(report.status.exit_code());
        }
        [command, journal, evidence, telemetry, cloid] if command == "hedge-fee-view" => {
            // Offline and read-only, like hedge-journal-audit.
            let view = aleph_tx::live_hedge::fee_view::view_files(
                Path::new(journal),
                Path::new(evidence),
                Path::new(telemetry),
                cloid,
            )?;
            print(&view)?;
            std::process::exit(view.status.exit_code());
        }
        [command, journal, evidence, telemetry] if command == "hedge-fee-coverage" => {
            // Offline and read-only: every journaled IOC from one read of each file.
            let report = aleph_tx::live_hedge::fee_view::coverage::coverage_files(
                Path::new(journal),
                Path::new(evidence),
                Path::new(telemetry),
            )?;
            print(&report)?;
            std::process::exit(report.status.exit_code());
        }
        [command, file] if command == "matched-settlement" => {
            print(&read_replay::<MatchedSettlement>(file)?.evaluate()?)
        }
        [command, file] if command == "multiday-carry" => {
            print(&read_replay::<MultiDayCarryScenario>(file)?.evaluate()?)
        }
        [command, file] if command == "multiday-carry-v2" => {
            print(&read_replay::<MultiDayCarryV2Scenario>(file)?.evaluate()?)
        }
        [command, file] if command == "multiday-carry-portfolio" => {
            print(&evaluate_multiday_carry_portfolio(&read_replay::<
                MultiDayCarryPortfolioRequest,
            >(file)?)?)
        }
        [command, file] if command == "portfolio-risk" => {
            print(&evaluate_portfolio_risk_scenario(&read_replay::<
                PortfolioRiskScenario,
            >(file)?)?)
        }
        [command, file] if command == "basis-portfolio-caps" => {
            print(&run_basis_portfolio_caps(file)?)
        }
        [command] if command == "track02-parity" => {
            print(&aleph_tx::strategy::basis_replay::run_track02_same_event_parity()?)
        }
        [command, config, file] if command == "maker-first-replay" => {
            let config: MakerFirstConfig = read_replay(config)?;
            let mut reader = BufReader::new(File::open(file)?);
            let mut bytes = Vec::new();
            let mut line = 0;
            let events = std::iter::from_fn(|| {
                line += 1;
                read_record::<MakerFirstEvent>(&mut reader, &mut bytes)
                    .with_context(|| format!("Invalid maker-first event on line {line}"))
                    .transpose()
            });
            print(&run_maker_first(&config, events, &registry)?)
        }
        [command, file] if command == "replay" => {
            let replay: Replay = read_replay(file)?;
            replay.config.validate()?;
            ensure!(!replay.frames.is_empty(), "Market replay is empty");
            let mut now = 0;
            // Stream one JSON record per frame so long replays need no result buffer.
            for frame in replay.frames {
                ensure!(frame.now_ms > now, "Replay frame timestamps must increase");
                now = frame.now_ms;
                println!(
                    "{}",
                    serde_json::to_string(&json!({
                        "mode": "offline",
                        "now_ms": now,
                        "candidates": evaluate(&frame, &replay.config, &registry)?,
                    }))?
                );
            }
            Ok(())
        }
        [command, file] if command == "hedge-replay" => {
            print(&replay_hedge(read_replay(file)?, &registry)?)
        }
        [command, file] if command == "perp-replay" => {
            let report = if file.ends_with(".ndjson") {
                stream_paper(BufReader::new(File::open(file)?), &registry)?
            } else {
                let scenario: PaperScenario = read_replay(file)?;
                run_paper(&scenario, &registry)?
            };
            print(&report)
        }
        [command, file] if command == "maker-first-preflight" => {
            let config: MakerFirstConfig = read_replay(file)?;
            print(&config.preflight(&registry)?)
        }
        [command, config, input, output] if command == "perp-compile" => {
            capture_to_replay(&read_replay(config)?, false, input, output, &registry)
        }
        [command, flag, config, input, output]
            if command == "perp-compile" && flag == "--precise-times" =>
        {
            capture_to_replay(&read_replay(config)?, true, input, output, &registry)
        }
        [command, config, input, output, lighter, hyperliquid] if command == "perp-compile" => {
            let mut config = read_replay(config)?;
            funding_cli::attach(&mut config, lighter, hyperliquid)?;
            capture_to_replay(&config, false, input, output, &registry)
        }
        [command, flag, config, input, output, lighter, hyperliquid]
            if command == "perp-compile" && flag == "--precise-times" =>
        {
            let mut config = read_replay(config)?;
            funding_cli::attach(&mut config, lighter, hyperliquid)?;
            capture_to_replay(&config, true, input, output, &registry)
        }
        [command, venue, policy, first, last] if command == "perp-funding-proof" => {
            funding_cli::collect(venue, policy, first.parse()?, last.parse()?, false).await
        }
        [command, venue, policy, slot] if command == "perp-funding-observe" => {
            let slot = slot.parse()?;
            funding_cli::collect(venue, policy, slot, slot, true).await
        }
        [command, venue, file] if command == "perp-funding-audit" => {
            funding_cli::audit(venue, file)
        }
        [command, venue, market] if command == "bbo" => match venue.as_str() {
            "arcus" => print(
                &arcus::ArcusInfo::new(arcus::Network::Mainnet)?
                    .bbo(market)
                    .await?,
            ),
            "bulk" => print(&bulk::BulkInfo::new()?.bbo(market).await?),
            "hyperliquid" | "entropy" | "trade_xyz" => {
                let prefix = registry
                    .get(venue)?
                    .hyperliquid_dex
                    .as_deref()
                    .unwrap_or_default();
                if prefix.is_empty() {
                    ensure!(
                        !market.contains(':'),
                        "Use the named HIP-3 venue for namespaced coins"
                    );
                } else {
                    ensure!(
                        market
                            .split_once(':')
                            .is_some_and(|(dex, coin)| dex == prefix && !coin.is_empty()),
                        "Coin must use the {prefix}: namespace"
                    );
                }
                let book = hyperliquid::HyperliquidInfo::new(hyperliquid::Network::Mainnet)?
                    .bbo(market)
                    .await?;
                print(&json!({
                    "coin": book.coin, "timestamp_ms": book.timestamp_ms,
                    "bid": book.bid.to_string(), "ask": book.ask.to_string(),
                    "bid_size": book.bid_size.to_string(), "ask_size": book.ask_size.to_string(),
                }))
            }
            _ => anyhow::bail!(
                "Public BBO available for arcus, bulk, hyperliquid, entropy and trade_xyz"
            ),
        },
        [command, venue] if command == "markets" => match registry.get(venue)? {
            venue if venue.hyperliquid_dex.is_some() => {
                let info = hyperliquid::HyperliquidInfo::new(hyperliquid::Network::Mainnet)?;
                let markets = info
                    .perpetual_markets(venue.hyperliquid_dex.as_deref())
                    .await?;
                let rows: Vec<_> = markets
                    .iter()
                    .map(|m| {
                        json!({
                            "coin": m.asset.name,
                            "asset_id": m.asset_id,
                            "size_decimals": m.asset.sz_decimals,
                            "is_delisted": m.asset.is_delisted,
                            "growth_mode": m.asset.growth_mode,
                            "deployer_fee_scale": m.asset.deployer_fee_scale,
                            "collateral_token": m.collateral_token,
                            "oracle_price": m.oracle_price.to_string(),
                            "hourly_funding": m.hourly_funding.to_string(),
                        })
                    })
                    .collect();
                print(&rows)
            }
            venue if venue.id == "arcus" => print(
                &arcus::ArcusInfo::new(arcus::Network::Mainnet)?
                    .markets()
                    .await?,
            ),
            venue if venue.id == "bulk" => print(&bulk::BulkInfo::new()?.markets().await?),
            venue if venue.id == "variational" => {
                print(&variational::VariationalInfo::new()?.stats().await?)
            }
            _ => {
                anyhow::bail!("Lighter discovery is provided by the existing feeder configuration")
            }
        },
        _ => anyhow::bail!(
            "Usage: cross_venue venues | capabilities | capability-check VENUE TIER ASSET_CLASS | dst-sim (--seed SEED | --seeds START..=END [--threads N]) [--steps N] | router-fault-bench | glft-bench | pipeline-bench | basis-bench | track02-parity | pipeline-replay CONFIG TAPE | basis-replay [--legacy-replay] CONFIG TAPE | basis-portfolio-replay [--legacy-replay] MANIFEST | basis-portfolio-ablation --cohort LABEL [--markdown-out PATH] [--json-out PATH] [--strict-parity] [--include-pair-rotation] [--ablate-risk-cap-plan] MANIFEST | basis-portfolio-calibrate-risk --cohort LABEL --total-cap-usd USD --min-symbol-cap-usd USD --max-symbol-cap-usd USD [--clip-fraction F] [--stress-rho-floor F] [--bucket-ms MS] [--min-samples N] [--min-sigma-bps F] [--calibration-end-ms MS] [--json-out PATH] MANIFEST | basis-portfolio-walkforward --cohort LABEL [--markdown-out PATH] [--json-out PATH] [--strict-parity] [--include-pair-rotation] [--evaluate-promotion] [--max-pbo FLOAT] [--pbo-embargo USIZE] [--max-top-window-share FLOAT] [--max-top-symbol-share FLOAT] [--max-by-fdr-q FLOAT] [--max-holm-fwer-p FLOAT] [--require-positive-late-half] [--max-trailing-losing-windows USIZE] [--max-fee-to-gross-edge-ratio FLOAT] [--min-net-edge-bps FLOAT] [--min-window-profit-factor FLOAT] [--max-delayed-miss-rate FLOAT] [--max-window-cvar95-loss-usd FLOAT] [--max-ulcer-index-usd FLOAT] [--max-drawdown-duration-windows USIZE] [--require-both-regimes-positive] [--max-regime-dominance-share FLOAT] WALKFORWARD_SPEC | basis-portfolio-stress --cohort LABEL [--markdown-out PATH] [--json-out PATH] [--strict-parity] [--require-survival] [--include-pair-rotation] [--evaluate-promotion] [--max-pbo FLOAT] [--pbo-embargo USIZE] [--max-top-window-share FLOAT] [--max-top-symbol-share FLOAT] [--max-by-fdr-q FLOAT] [--max-holm-fwer-p FLOAT] [--require-positive-late-half] [--max-trailing-losing-windows USIZE] [--max-fee-to-gross-edge-ratio FLOAT] [--min-net-edge-bps FLOAT] [--min-window-profit-factor FLOAT] [--max-delayed-miss-rate FLOAT] [--max-window-cvar95-loss-usd FLOAT] [--max-ulcer-index-usd FLOAT] [--max-drawdown-duration-windows USIZE] [--require-both-regimes-positive] [--max-regime-dominance-share FLOAT] [--min-stress-equity-retention FLOAT] [--max-stress-drawdown-amplification FLOAT] STRESS_SPEC | basis-portfolio-dossier --cohort LABEL [--markdown-out PATH] [--json-out PATH] [--strict-parity] [--require-retain] [--include-pair-rotation] [--max-pbo FLOAT] [--pbo-embargo USIZE] [--max-top-window-share FLOAT] [--max-top-symbol-share FLOAT] [--max-by-fdr-q FLOAT] [--max-holm-fwer-p FLOAT] [--require-positive-late-half] [--max-trailing-losing-windows USIZE] [--max-fee-to-gross-edge-ratio FLOAT] [--min-net-edge-bps FLOAT] [--min-window-profit-factor FLOAT] [--max-delayed-miss-rate FLOAT] [--max-window-cvar95-loss-usd FLOAT] [--max-ulcer-index-usd FLOAT] [--max-drawdown-duration-windows USIZE] [--require-both-regimes-positive] [--max-regime-dominance-share FLOAT] [--min-stress-equity-retention FLOAT] [--max-stress-drawdown-amplification FLOAT] STRESS_SPEC | basis-portfolio-verify-dossier [--expected-dossier-sha256 HEX64] [--expected-inputs-sha256 HEX64] [--verify-spec-inputs STRESS_SPEC] [--require-retain] DOSSIER_JSON | basis-portfolio-compare-dossiers --champion DOSSIER_JSON --challenger DOSSIER_JSON [--expected-champion-sha256 HEX64] [--expected-challenger-sha256 HEX64] [--require-identical-inputs] [--require-challenger-retain] [--forbid-orphan-regression] [--min-equity-delta-usd FLOAT] [--max-drawdown-regression-usd FLOAT] [--min-prob-beat-champion FLOAT] [--bootstrap-samples USIZE] [--bootstrap-block-len USIZE] [--bootstrap-seed U64] [--json-out PATH] [--markdown-out PATH] | basis-portfolio-export-risk-caps [--expected-dossier-sha256 HEX64] [--expected-inputs-sha256 HEX64] [--verify-spec-inputs STRESS_SPEC] [--allow-non-retain] [--out PATCH_JSON] DOSSIER_JSON | basis-portfolio-verify-risk-caps [--expected-patch-sha256 HEX64] [--verify-dossier DOSSIER_JSON] [--verify-spec-inputs STRESS_SPEC] [--require-retain] [--preview-manifest MANIFEST_JSON] [--use-conservative-envelope] [--markdown-out PATH] PATCH_JSON | basis-portfolio-audit-bundle --dossier DOSSIER_JSON --risk-patch PATCH_JSON [--verify-spec-inputs STRESS_SPEC] [--preview-manifest MANIFEST_JSON] [--use-conservative-envelope] [--expected-dossier-sha256 HEX64] [--expected-inputs-sha256 HEX64] [--expected-patch-sha256 HEX64] [--min-trials U64] [--require-retain] [--json-out PATH] [--markdown-out PATH] | basis-portfolio-audit-ledger [--min-cohorts USIZE] [--min-retain-cohorts USIZE] [--min-retain-rate FLOAT] [--forbid-overlapping-windows] [--require-non-decreasing-trials] [--require-all-stress-survived] [--max-total-orphans U64] [--min-aggregate-equity-usd FLOAT] [--require-target-arm ARM] [--expected-dossier-sha256 HEX64...] [--json-out PATH] [--markdown-out PATH] DOSSIER_JSON... | basis-portfolio-verify-packet [--bundle BUNDLE_JSON] [--comparison COMPARISON_JSON] [--ledger LEDGER_JSON] [--expected-bundle-sha256 HEX64] [--expected-comparison-sha256 HEX64] [--expected-ledger-sha256 HEX64] [--require-all-three] [--require-ready] [--json-out PATH] [--markdown-out PATH] | basis-portfolio-lint-spec [--cohort LABEL] [--strict] [--require-all-sha256-pins] [--require-evaluator-sha256] [--verify-evaluator-binary PATH] [--min-trials U64] [--min-windows USIZE] [--require-attack5-coverage] [--require-promotion-gates] [--require-elasticity-gates] [--expected-spec-sha256 HEX64] [--expected-inputs-sha256 HEX64] [--verify-lint LINT_JSON] [--expected-lint-sha256 HEX64] [--require-ready] [--json-out PATH] [--markdown-out PATH] [STRESS_SPEC] | basis-portfolio-freeze-spec (--out-dir DIR STRESS_SPEC | --verify-receipt RECEIPT_JSON [--verify-frozen-dir DIR] [--expected-receipt-sha256 HEX64]) [--cohort LABEL] [--evaluator-binary PATH] [--min-trials U64] [--strict] [--require-ready] [--markdown-out PATH] | multiday-carry FILE | multiday-carry-portfolio FILE | portfolio-risk FILE | basis-portfolio-caps CONFIG_JSON | hedge-journal-audit JOURNAL [EVIDENCE] | hedge-fee-view JOURNAL EVIDENCE TELEMETRY CLOID | hedge-fee-coverage JOURNAL EVIDENCE TELEMETRY | replay FILE | hedge-replay FILE | perp-replay FILE | matched-settlement FILE | maker-first-preflight CONFIG | maker-first-replay CONFIG TAPE | perp-compile CONFIG INPUT OUTPUT [LIGHTER_PROOF HYPERLIQUID_PROOF] | perp-funding-proof VENUE POLICY FIRST_SLOT_MS LAST_SLOT_MS | perp-funding-observe VENUE POLICY SLOT_MS | perp-funding-audit VENUE PROOF | markets VENUE | bbo VENUE MARKET | arcus <testnet|mainnet> COMMAND"
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aleph_tx::hedging::Leg;
    use rust_decimal::Decimal;

    #[test]
    fn streamed_perp_recording_has_the_same_pnl_as_the_json_fixture() {
        let fixture = include_str!("../../examples/crypto_funding_paper.json");
        let mut header: serde_json::Value = serde_json::from_str(fixture).unwrap();
        let frames = header.as_object_mut().unwrap().remove("frames").unwrap();
        let mut ndjson = format!("{header}\n");
        for frame in frames.as_array().unwrap() {
            ndjson.push_str(&format!("{frame}\n"));
        }
        let registry = VenueRegistry::default();
        let streamed = stream_paper(std::io::Cursor::new(ndjson), &registry).unwrap();
        let batch = run_paper(&serde_json::from_str(fixture).unwrap(), &registry).unwrap();
        assert_eq!(
            serde_json::to_value(streamed).unwrap(),
            serde_json::to_value(batch).unwrap()
        );
    }

    #[test]
    fn streamed_terminal_drain_preserves_batch_accounting() {
        let mut fixture: serde_json::Value =
            serde_json::from_str(include_str!("../../examples/equity_basis_paper.json")).unwrap();
        let start = fixture["frames"][0]["now_ms"].as_u64().unwrap();
        fixture["trade_until_ms"] = json!(start + 600);
        fixture["drain_until_ms"] = json!(start + 1100);
        let mut boundary = fixture["frames"]
            .as_array()
            .unwrap()
            .last()
            .unwrap()
            .clone();
        boundary["now_ms"] = json!(start + 1100);
        fixture["frames"].as_array_mut().unwrap().push(boundary);
        let registry = VenueRegistry::default();
        let batch =
            run_paper(&serde_json::from_value(fixture.clone()).unwrap(), &registry).unwrap();
        assert!(batch.terminal_drain.as_ref().unwrap().complete);
        let frames = fixture.as_object_mut().unwrap().remove("frames").unwrap();
        let mut ndjson = format!("{fixture}\n");
        for frame in frames.as_array().unwrap() {
            ndjson.push_str(&format!("{frame}\n"));
        }
        let streamed = stream_paper(std::io::Cursor::new(ndjson), &registry).unwrap();
        assert_eq!(
            serde_json::to_value(streamed).unwrap(),
            serde_json::to_value(batch).unwrap()
        );
    }

    #[test]
    fn replay_finds_only_the_fresh_net_profitable_executable_pair() {
        let replay: Replay =
            serde_json::from_str(include_str!("../../examples/cross_venue_replay.json")).unwrap();
        let registry = VenueRegistry::default();
        let result =
            |index: usize| evaluate(&replay.frames[index], &replay.config, &registry).unwrap();
        let fresh = result(0);
        let spread: Vec<_> = fresh
            .iter()
            .filter_map(|c| c.result.as_ref().ok())
            .filter(|p| p.kind == PlanKind::SpreadCapture)
            .collect();
        assert_eq!(spread.len(), 1);
        let plan = spread[0];
        assert_eq!(
            (&*plan.buy.venue, &*plan.sell.venue),
            ("lighter", "hyperliquid")
        );
        assert_eq!(plan.base_quantity, 0.02);
        assert!(plan.net_edge_usd > 0.0 && plan.entry_cost_usd > 0.0 && plan.exit_cost_usd > 0.0);
        assert!(
            fresh
                .iter()
                .any(|c| c.result == Err(PlanRejection::IndicativeQuote))
        );
        assert!(
            result(1)
                .iter()
                .all(|c| c.result == Err(PlanRejection::InsufficientEdge))
        );
        assert!(
            result(2)
                .iter()
                .all(|c| c.result == Err(PlanRejection::StaleQuotes))
        );
    }

    #[test]
    fn replay_reconciles_an_uncertain_partial_hedge_and_finishes_flat() {
        let replay: HedgeReplay =
            serde_json::from_str(include_str!("../../examples/hedge_replay.json")).unwrap();
        let market_replay: Replay =
            serde_json::from_str(include_str!("../../examples/cross_venue_replay.json")).unwrap();
        let registry = VenueRegistry::default();
        let candidates =
            evaluate(&market_replay.frames[0], &market_replay.config, &registry).unwrap();
        let spread = candidates
            .iter()
            .find_map(|c| {
                c.result
                    .as_ref()
                    .ok()
                    .filter(|p| p.kind == PlanKind::SpreadCapture)
            })
            .unwrap();
        assert_eq!(
            replay.plan.target_base,
            spread.base_quantity.to_string().parse::<Decimal>().unwrap()
        );
        assert_eq!(
            replay.plan.primary.limit_price,
            spread
                .buy
                .limit_price
                .to_string()
                .parse::<Decimal>()
                .unwrap()
        );
        assert_eq!(
            replay.plan.hedge.limit_price,
            spread
                .sell
                .limit_price
                .to_string()
                .parse::<Decimal>()
                .unwrap()
        );

        let report = replay_hedge(replay, &registry).unwrap();
        let actions: Vec<HedgeAction> = serde_json::from_value(report["actions"].clone()).unwrap();
        assert!(matches!(&actions[1], HedgeAction::Await { .. }));
        assert!(
            matches!(&actions[2], HedgeAction::Submit { order } if order.leg == Leg::Hedge && order.base_quantity == Decimal::new(8, 3))
        );
        assert!(
            matches!(&actions[3], HedgeAction::Reconcile { client_order_ids } if client_order_ids == &["replay-eth:hedge:1"])
        );
        assert_eq!(actions.last(), Some(&HedgeAction::Complete));
        assert_eq!(
            report["residual_base"]
                .as_str()
                .unwrap()
                .parse::<Decimal>()
                .unwrap(),
            Decimal::ZERO
        );
    }

    #[test]
    fn capability_check_admits_audited_tiers_and_rejects_unverified_venues() {
        let registry = VenueRegistry::default();
        assert!(!audited_execution_capabilities().is_empty());
        assert!(
            registry
                .resolve_execution_capability("lighter", "standard", "crypto")
                .is_ok()
        );
        assert!(
            registry
                .resolve_execution_capability("entropy", "base", "equity")
                .is_err()
        );
    }

    #[test]
    fn portfolio_risk_example_fixture_evaluates_and_invalid_corr_fails_closed() {
        let scenario: PortfolioRiskScenario =
            serde_json::from_str(include_str!("../../examples/portfolio_risk_budget.json"))
                .expect("parse portfolio_risk_budget.json");
        let eval = evaluate_portfolio_risk_scenario(&scenario).expect("evaluate portfolio risk");
        assert_eq!(eval.allocation.weights.len(), 3);
        assert!(eval.allocation.allocated_gross_notional_usd > 0.0);
        assert!(
            eval.allocation.allocated_gross_notional_usd <= scenario.config.max_gross_notional_usd
        );
        assert!(eval.allocation.effective_scale <= 1.0);
        assert!(eval.stress_on_allocated_notional.is_some());

        let mut asymmetric_corr = scenario.clone();
        asymmetric_corr.corr[0][1] = 0.99;
        asymmetric_corr.corr[1][0] = 0.0;
        assert!(evaluate_portfolio_risk_scenario(&asymmetric_corr).is_err());

        let mut non_unit_diag = scenario;
        non_unit_diag.corr[0][0] = 0.8;
        assert!(evaluate_portfolio_risk_scenario(&non_unit_diag).is_err());
    }

    #[test]
    fn router_fault_bench_matches_causal_protection_invariants() {
        use aleph_tx::venues::ExecutionTopology;

        let cmp = simulate_midflight_jump_comparison().unwrap();
        assert_eq!(
            cmp.naive_topology,
            ExecutionTopology::ConcurrentProtectedIoc
        );
        assert_eq!(
            cmp.router_maker_topology,
            ExecutionTopology::MakerFirst {
                maker_leg: 1,
                hedge_leg: 0,
            }
        );
        assert_eq!(
            cmp.router_dual_taker_topology,
            ExecutionTopology::SlowLegFirst {
                first_leg: 1,
                second_leg: 0,
            }
        );
        assert_eq!(cmp.naive_hl_fill_base, Decimal::from(5));
        assert_eq!(cmp.naive_lighter_fill_base, Decimal::ZERO);
        assert!(cmp.naive_legged_out_pnl_usd < Decimal::ZERO);
        assert_eq!(cmp.router_maker_legged_out_pnl_usd, Decimal::ZERO);
        assert_eq!(cmp.router_dual_taker_legged_out_pnl_usd, Decimal::ZERO);
    }

    #[test]
    fn glft_bench_matches_barbell_formula_and_shallow_calibration() {
        let report = run_glft_benchmark().unwrap();
        assert!((report.reference_2_2.c1_bps - 1.124).abs() < 0.001);
        assert!((report.reference_2_2.c2 - 0.212).abs() < 0.001);
        assert!((report.reference_2_2.raw_half_spread_bps - 1.266).abs() < 0.001);
        assert!((report.reference_2_2.skew_per_unit_bps - 0.283).abs() < 0.001);
        assert!(!report.reference_2_2.clamped_by_fee_floor);
        assert!(report.clamping_trap_demo.clamped_by_fee_floor);
        assert!(!report.shallow_calibration.used_fallback);
        assert_eq!(report.shallow_calibration.discarded_deep_buckets, 3);
        assert!((report.shallow_calibration.intensity_a - 2.98).abs() < 1e-6);
        assert!((report.shallow_calibration.decay_k - 0.85).abs() < 1e-6);
    }

    #[test]
    fn pipeline_bench_and_basis_bench_contracts_hold() {
        let pipe = run_pipeline_benchmark().unwrap();
        assert_eq!(pipe.disclaimer, "synthetic_diagnostic_not_10h_oos_evidence");
        assert!(!pipe.naive_reprice_arm.is_full_10h_continuous);
        assert!(!pipe.shielded_hybrid_arm.is_full_10h_continuous);
        assert!(pipe.cancel_reduction_count > 0);
        assert!(pipe.net_cash_improvement_usd > 0.0);
        assert!(
            pipe.shielded_hybrid_arm.toxic_sweep_hits <= pipe.naive_reprice_arm.toxic_sweep_hits
        );

        let basis = run_basis_benchmark().unwrap();
        assert_eq!(
            basis.disclaimer,
            "synthetic_diagnostic_not_10h_oos_evidence"
        );
        assert!(!basis.adl_shielded_arm.is_full_10h_continuous);
        assert_eq!(basis.adl_shielded_arm.non_reduce_only_residual_orders, 0);
        assert!(basis.adl_shielded_arm.primary_adl_reduce_only_fills > 0);
        assert!(basis.adl_shielded_arm.oracle_blocked_ticks > 0);
        assert!(basis.classic_hedge_arm.non_reduce_only_residual_orders > 0);
    }

    #[test]
    fn venues_and_capabilities_export_deterministic_python_consumable_json_snapshot() {
        let registry = VenueRegistry::default();
        let v1 = export_venues_json(&registry).unwrap();
        let v2 = export_venues_json(&registry).unwrap();
        assert_eq!(v1, v2);
        let venues_val: serde_json::Value = serde_json::from_str(&v1).unwrap();
        let venues_arr = venues_val.as_array().unwrap();
        assert!(venues_arr.iter().any(|v| v["id"] == "lighter"));
        assert!(venues_arr.iter().any(|v| v["id"] == "arcus"));
        assert!(venues_arr.iter().any(|v| v["id"] == "trade_xyz"));

        let c1 = export_capabilities_json().unwrap();
        let c2 = export_capabilities_json().unwrap();
        assert_eq!(c1, c2);
        let caps_val: serde_json::Value = serde_json::from_str(&c1).unwrap();
        let caps_arr = caps_val.as_array().unwrap();
        let lighter_std = caps_arr
            .iter()
            .find(|c| c["venue_id"] == "lighter" && c["tier"] == "standard")
            .unwrap();
        assert_eq!(lighter_std["maker_post_only_delay_ms"], 0);
        assert_eq!(lighter_std["cancel_delay_ms"], 300);
        assert_eq!(lighter_std["taker_delay_ms"], 300);
        assert_eq!(lighter_std["maker_fee_bps"], "0");
        assert_eq!(lighter_std["taker_fee_bps"], "0");
        let arcus_eq = caps_arr
            .iter()
            .find(|c| {
                c["venue_id"] == "arcus" && c["tier"] == "level_0" && c["asset_scope"] == "equity"
            })
            .unwrap();
        assert_eq!(arcus_eq["maker_fee_bps"], "0.00");
        assert_eq!(arcus_eq["taker_fee_bps"], "2.25");
    }

    #[test]
    fn basis_portfolio_caps_cli_json_roundtrip_and_invalid_inputs() {
        use aleph_tx::strategy::portfolio_risk::BasisPortfolioCapPlan;

        let dir = std::env::temp_dir().join(format!("cv_basis_caps_{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let valid_path = dir.join("valid.json");
        let valid_json = r#"{
            "total_cap_usd": 500.0,
            "min_symbol_cap_usd": 50.0,
            "max_symbol_cap_usd": 250.0,
            "clip_fraction": 0.5,
            "stress_rho_floor": 0.7,
            "symbols": [
                { "symbol": "NVDA", "sigma_bps": 12.0 },
                { "symbol": "AAPL", "sigma_bps": 18.0 },
                { "symbol": "MSFT", "sigma_bps": 24.0 }
            ],
            "corr": [
                [1.0, 0.2, 0.1],
                [0.2, 1.0, 0.3],
                [0.1, 0.3, 1.0]
            ]
        }"#;
        fs::write(&valid_path, valid_json).unwrap();

        let plan = run_basis_portfolio_caps(valid_path.to_str().unwrap()).unwrap();
        let pretty = serde_json::to_string_pretty(&plan).unwrap();
        let roundtrip: BasisPortfolioCapPlan = serde_json::from_str(&pretty).unwrap();
        assert_eq!(roundtrip.allocations.len(), plan.allocations.len());
        assert!((roundtrip.total_cap_usd - plan.total_cap_usd).abs() <= 1e-12);
        assert!((roundtrip.allocated_total_usd - plan.allocated_total_usd).abs() <= 1e-12);
        assert!((roundtrip.vol_stress_multiplier - plan.vol_stress_multiplier).abs() <= 1e-12);
        for (a, b) in roundtrip.allocations.iter().zip(plan.allocations.iter()) {
            assert_eq!(a.symbol, b.symbol);
            assert!((a.max_notional_usd - b.max_notional_usd).abs() <= 1e-12);
            assert!((a.clip_usd - b.clip_usd).abs() <= 1e-12);
        }
        assert!(plan.allocated_total_usd <= 500.0);
        assert!((plan.allocated_total_usd - 500.0).abs() <= 1e-9);
        assert_eq!(plan.allocations.len(), 3);
        assert!(plan.vol_stress_multiplier > 1.0);
        for alloc in &plan.allocations {
            assert!(alloc.max_notional_usd >= 50.0 - 1e-12);
            assert!(alloc.max_notional_usd <= 250.0 + 1e-12);
            assert!((alloc.clip_usd - alloc.max_notional_usd * 0.5).abs() <= 1e-12);
        }

        // Unknown field fails closed.
        let unknown_path = dir.join("unknown.json");
        fs::write(&unknown_path, r#"{"total_cap_usd": 500.0, "extra": 1}"#).unwrap();
        assert!(run_basis_portfolio_caps(unknown_path.to_str().unwrap()).is_err());

        // Asymmetric correlation fails closed.
        let bad_corr_path = dir.join("bad_corr.json");
        fs::write(
            &bad_corr_path,
            r#"{
                "total_cap_usd": 500.0,
                "max_symbol_cap_usd": 300.0,
                "symbols": [
                    { "symbol": "NVDA", "sigma_bps": 10.0 },
                    { "symbol": "AAPL", "sigma_bps": 20.0 }
                ],
                "corr": [[1.0, 0.8], [0.1, 1.0]]
            }"#,
        )
        .unwrap();
        assert!(run_basis_portfolio_caps(bad_corr_path.to_str().unwrap()).is_err());

        // Empty symbols fails closed.
        let empty_path = dir.join("empty.json");
        fs::write(
            &empty_path,
            r#"{"total_cap_usd": 500.0, "max_symbol_cap_usd": 250.0, "symbols": [], "corr": []}"#,
        )
        .unwrap();
        assert!(run_basis_portfolio_caps(empty_path.to_str().unwrap()).is_err());

        let _ = fs::remove_dir_all(&dir);
    }
}
