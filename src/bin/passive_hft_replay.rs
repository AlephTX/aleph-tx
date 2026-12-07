//! Offline causal CSV replay CLI for AlephTX 3.0 Five-Venue Neutral HFT (`P1-HFT Step B`).
//!
//! Reads sanitized [`PassiveSimConfig`] JSON and synchronized 15-column L1 frames from a file or
//! stdin (`--frames -`), runs [`run_passive_internalize_sim`], and emits JSON [`PassiveSimReport`].

use aleph_tx::strategy::basis_core::NormalizedLegBook;
use aleph_tx::strategy::defense_fsm::DefenseState;
use aleph_tx::strategy::passive_internalize_sim::{
    PassiveSimConfig, PassiveSimFrame, PassiveSimReport, run_passive_internalize_sim,
};
use aleph_tx::strategy::single_venue_rh_sim::{SingleVenueRhConfig, run_single_venue_rh_sim};
use anyhow::{Context, Result, bail, ensure};
use rust_decimal::Decimal;
use std::env;
use std::fs::File;
use std::io::{self, BufRead, BufReader};
use std::path::PathBuf;

#[derive(Clone, Copy, PartialEq, Eq)]
enum ReplayMode {
    TwoLeg,
    SingleVenue,
}

struct CliArgs {
    config_path: PathBuf,
    frames_path: String,
    extra_fee_bps: f64,
    mode: ReplayMode,
}

fn parse_cli_args<I>(args: I) -> Result<CliArgs>
where
    I: IntoIterator<Item = String>,
{
    let mut config_path: Option<PathBuf> = None;
    let mut frames_path = "-".to_owned();
    let mut extra_fee_bps = 0.0_f64;
    let mut mode = ReplayMode::TwoLeg;

    let mut it = args.into_iter().skip(1);
    while let Some(flag) = it.next() {
        match flag.as_str() {
            "--config" => {
                let v = it.next().context("--config requires a path")?;
                config_path = Some(PathBuf::from(v));
            }
            "--frames" => {
                frames_path = it.next().context("--frames requires a path or '-'")?;
            }
            "--extra-fee-bps" => {
                let v = it
                    .next()
                    .context("--extra-fee-bps requires a float value")?;
                extra_fee_bps = v.parse().context("invalid --extra-fee-bps float")?;
            }
            "--mode" => {
                let v = it
                    .next()
                    .context("--mode requires two-leg or single-venue")?;
                mode = match v.as_str() {
                    "two-leg" => ReplayMode::TwoLeg,
                    "single-venue" => ReplayMode::SingleVenue,
                    _ => bail!("invalid --mode {v}, expected two-leg or single-venue"),
                };
            }
            other => bail!("unknown argument: {other}"),
        }
    }

    ensure!(
        extra_fee_bps.is_finite() && extra_fee_bps >= 0.0,
        "--extra-fee-bps must be finite and >= 0"
    );
    Ok(CliArgs {
        config_path: config_path.context("missing required --config <json_path>")?,
        frames_path,
        extra_fee_bps,
        mode,
    })
}

fn parse_frames_csv<R: BufRead>(reader: R) -> Result<Vec<PassiveSimFrame>> {
    let mut frames = Vec::new();
    let mut prev_ms = 0_u64;

    for (line_idx, raw_line) in reader.lines().enumerate() {
        let line = raw_line.with_context(|| format!("reading CSV line {}", line_idx + 1))?;
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with("now_ms") {
            continue;
        }
        let cols: Vec<&str> = trimmed.split(',').collect();
        ensure!(
            cols.len() == 15,
            "line {}: expected 15 CSV columns, got {}",
            line_idx + 1,
            cols.len()
        );
        let now_ms: u64 = cols[0].parse().context("invalid now_ms")?;
        ensure!(
            now_ms > prev_ms,
            "line {}: non-monotonic now_ms {} <= {}",
            line_idx + 1,
            now_ms,
            prev_ms
        );
        prev_ms = now_ms;

        let p_src: u64 = cols[1].parse().context("invalid p_src_ms")?;
        let p_rcpt: u64 = cols[2].parse().context("invalid p_rcpt_ms")?;
        let p_bid: Decimal = cols[3].parse().context("invalid p_bid")?;
        let p_bsz: Decimal = cols[4].parse().context("invalid p_bsz")?;
        let p_ask: Decimal = cols[5].parse().context("invalid p_ask")?;
        let p_asz: Decimal = cols[6].parse().context("invalid p_asz")?;

        let h_src: u64 = cols[7].parse().context("invalid h_src_ms")?;
        let h_rcpt: u64 = cols[8].parse().context("invalid h_rcpt_ms")?;
        let h_bid: Decimal = cols[9].parse().context("invalid h_bid")?;
        let h_bsz: Decimal = cols[10].parse().context("invalid h_bsz")?;
        let h_ask: Decimal = cols[11].parse().context("invalid h_ask")?;
        let h_asz: Decimal = cols[12].parse().context("invalid h_asz")?;

        let fast_mid: f64 = cols[13].parse().context("invalid fast_mid")?;
        let mlofi_signed: f64 = cols[14].parse().context("invalid mlofi_signed")?;

        let primary = NormalizedLegBook::from_l1(p_src, p_rcpt, p_bid, p_bsz, p_ask, p_asz)?;
        let hedge = NormalizedLegBook::from_l1(h_src, h_rcpt, h_bid, h_bsz, h_ask, h_asz)?;
        frames.push(PassiveSimFrame {
            now_ms,
            primary,
            hedge,
            fast_mid,
            mlofi_signed,
            defense_state: DefenseState::Normal,
        });
    }
    ensure!(!frames.is_empty(), "CSV input produced zero valid frames");
    Ok(frames)
}

fn execute_replay<R: BufRead>(
    mut cfg: PassiveSimConfig,
    extra_fee_bps: f64,
    frames_reader: R,
) -> Result<PassiveSimReport> {
    ensure!(
        extra_fee_bps.is_finite() && extra_fee_bps >= 0.0,
        "extra_fee_bps must be finite and >= 0"
    );
    cfg.primary_leg.maker_fee_bps += extra_fee_bps;
    cfg.primary_leg.taker_fee_bps += extra_fee_bps;
    cfg.hedge_leg.maker_fee_bps += extra_fee_bps;
    cfg.hedge_leg.taker_fee_bps += extra_fee_bps;

    let frames = parse_frames_csv(frames_reader)?;
    if cfg.drain_start_ms == 0
        && let Some(last) = frames.last()
    {
        cfg.drain_start_ms = last.now_ms.saturating_sub(60_000);
    }
    run_passive_internalize_sim(&cfg, &frames)
}

fn execute_single_venue<R: BufRead>(
    mut cfg: SingleVenueRhConfig,
    extra_fee_bps: f64,
    frames_reader: R,
) -> Result<PassiveSimReport> {
    ensure!(
        extra_fee_bps.is_finite() && extra_fee_bps >= 0.0,
        "extra_fee_bps must be finite and >= 0"
    );
    cfg.leg.maker_fee_bps += extra_fee_bps;
    cfg.leg.taker_fee_bps += extra_fee_bps;

    let frames = parse_frames_csv(frames_reader)?;
    if cfg.drain_start_ms == 0
        && let Some(last) = frames.last()
    {
        cfg.drain_start_ms = last.now_ms.saturating_sub(60_000);
    }
    run_single_venue_rh_sim(&cfg, &frames)
}

fn main() -> Result<()> {
    let args = parse_cli_args(env::args())?;
    let cfg_file = File::open(&args.config_path)
        .with_context(|| format!("opening config {}", args.config_path.display()))?;
    let cfg_reader = BufReader::new(cfg_file);

    let report = match args.mode {
        ReplayMode::TwoLeg => {
            let cfg: PassiveSimConfig =
                serde_json::from_reader(cfg_reader).context("parsing PassiveSimConfig")?;
            if args.frames_path == "-" {
                execute_replay(cfg, args.extra_fee_bps, BufReader::new(io::stdin().lock()))?
            } else {
                let f = File::open(&args.frames_path)
                    .with_context(|| format!("opening frames {}", args.frames_path))?;
                execute_replay(cfg, args.extra_fee_bps, BufReader::new(f))?
            }
        }
        ReplayMode::SingleVenue => {
            let cfg: SingleVenueRhConfig =
                serde_json::from_reader(cfg_reader).context("parsing SingleVenueRhConfig")?;
            if args.frames_path == "-" {
                execute_single_venue(cfg, args.extra_fee_bps, BufReader::new(io::stdin().lock()))?
            } else {
                let f = File::open(&args.frames_path)
                    .with_context(|| format!("opening frames {}", args.frames_path))?;
                execute_single_venue(cfg, args.extra_fee_bps, BufReader::new(f))?
            }
        }
    };

    println!("{}", serde_json::to_string(&report)?);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use aleph_tx::strategy::passive_internalize::{
        AssetRegime, HftTenDofConfig, Hip3GrowthModeGuard, MarketPairSpec, SettlementDomain,
    };
    use std::io::Cursor;

    fn sample_cfg() -> PassiveSimConfig {
        PassiveSimConfig {
            strategy: HftTenDofConfig::rwa_usdc_default(),
            spec: MarketPairSpec {
                regime: AssetRegime::Rwa,
                primary_domain: SettlementDomain::Usdc,
                hedge_domain: SettlementDomain::Usdc,
                allow_cross_domain: false,
                primary_tick_size: 0.01,
                hedge_tick_size: 0.01,
                clip_notional_usd: 200.0,
                max_book_age_ms: 2_500,
            },
            growth_guard: Hip3GrowthModeGuard {
                venue_is_hip3: true,
                growth_mode_enabled: true,
                deployer_fee_scale: 1.0,
                is_delisted: false,
            },
            primary_leg: aleph_tx::strategy::passive_internalize_sim::SimLegSpec {
                order_delay_ms: 25,
                cancel_delay_ms: 10,
                maker_fee_bps: 0.30,
                taker_fee_bps: 0.90,
                lot_step_qty: 0.01,
            },
            hedge_leg: aleph_tx::strategy::passive_internalize_sim::SimLegSpec {
                order_delay_ms: 25,
                cancel_delay_ms: 300,
                maker_fee_bps: 0.0,
                taker_fee_bps: 0.0,
                lot_step_qty: 0.01,
            },
            initial_capital_usd: 5_000.0,
            lighter_soft_cap_per_min: 40,
            hip3_growth_req_cap_per_min: 60,
            drain_start_ms: 0,
        }
    }

    #[test]
    fn parses_csv_stream_and_applies_extra_fee_stress() {
        let csv = "\
now_ms,p_src_ms,p_rcpt_ms,p_bid,p_bsz,p_ask,p_asz,h_src_ms,h_rcpt_ms,h_bid,h_bsz,h_ask,h_asz,fast_mid,mlofi_signed
1000,1000,1000,99.90,1.0,100.10,1.0,1000,1000,99.98,1.0,100.02,1.0,100.0,0.0
1200,1200,1200,99.90,1.0,100.10,1.0,1200,1200,99.98,1.0,100.02,1.0,100.0,0.0
1500,1500,1500,99.75,1.0,99.80,3.5,1500,1500,99.97,5.0,100.02,5.0,100.0,0.0
95000,95000,95000,99.90,5.0,100.10,5.0,95000,95000,99.97,5.0,100.02,5.0,100.0,0.0
";
        let rep_base = execute_replay(sample_cfg(), 0.0, Cursor::new(csv)).unwrap();
        let rep_stress = execute_replay(sample_cfg(), 0.25, Cursor::new(csv)).unwrap();
        assert_eq!(rep_base.frames_processed, 4);
        assert!(rep_stress.fees_usd >= rep_base.fees_usd);
        assert!(rep_stress.unhedged_end_qty < 1e-9);
    }

    #[test]
    fn rejects_non_monotonic_timestamps_or_negative_extra_fee() {
        let bad_csv = "\
1000,1000,1000,99.90,1.0,100.10,1.0,1000,1000,99.98,1.0,100.02,1.0,100.0,0.0
999,999,999,99.90,1.0,100.10,1.0,999,999,99.98,1.0,100.02,1.0,100.0,0.0
";
        assert!(parse_frames_csv(Cursor::new(bad_csv)).is_err());
        assert!(
            parse_cli_args(vec![
                "passive_hft_replay".into(),
                "--config".into(),
                "x.json".into(),
                "--extra-fee-bps".into(),
                "-0.1".into(),
            ])
            .is_err()
        );
    }

    #[test]
    fn single_venue_cli_mode_replays_frames_and_drains() {
        let csv = "\
now_ms,p_src_ms,p_rcpt_ms,p_bid,p_bsz,p_ask,p_asz,h_src_ms,h_rcpt_ms,h_bid,h_bsz,h_ask,h_asz,fast_mid,mlofi_signed
1000,1000,1000,99.98,1.0,100.02,1.0,1000,1000,99.98,1.0,100.02,1.0,100.0,0.0
1500,1500,1500,99.98,5.0,100.02,5.0,1500,1500,99.98,5.0,100.02,5.0,100.0,0.0
";
        let cfg = SingleVenueRhConfig {
            shield_theta_bps: 2.0,
            shield_lookback_ms: 500,
            cancel_gate_bps: 0.35,
            skew_bps_per_clip: 0.50,
            clip_notional_usd: 200.0,
            q_max_usd: 400.0,
            max_hold_ms: 60_000,
            hazard_ioc_pnl_bps: -10.0,
            tick_size: 0.001,
            max_book_age_ms: 2_500,
            leg: aleph_tx::strategy::passive_internalize_sim::SimLegSpec {
                order_delay_ms: 30,
                cancel_delay_ms: 30,
                maker_fee_bps: 0.0,
                taker_fee_bps: 0.0,
                lot_step_qty: 0.001,
            },
            taker_delay_ms: 30,
            initial_capital_usd: 5_000.0,
            enforce_lighter_budget: true,
            lighter_soft_cap_per_min: 30,
            drain_start_ms: 0,
        };
        let rep = execute_single_venue(cfg, 0.25, Cursor::new(csv)).unwrap();
        assert_eq!(rep.frames_processed, 2);
        assert!(rep.terminal_drain_verified);
    }
}
