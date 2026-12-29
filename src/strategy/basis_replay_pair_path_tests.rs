//! Opt-in synthetic / frozen development replay. Both arms drive the actual coordinator.
//! The market adapter, FX availability and order model are research assumptions.
use super::{Clock, Decimal, NormalizedLegBook, utc_day_from_ms};
use crate::runtime::{
    pair_basis_portfolio::PairPortfolioConfig,
    venue_port::{
        OrderTimeInForce, VenueAccountState, VenueMarketSpec, VenueOrderReq, VenueOrderResult,
        VenueOrderStatus, VenuePort,
    },
};
use crate::strategy::pair_basis::{
    FxQuote, PairBasisConfig, PairBasisCoordinator, PairStepOutcome,
};
use anyhow::{Context, Result, ensure};
use parking_lot::Mutex;
use serde::Serialize;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    env, fs,
    path::PathBuf,
    sync::Arc,
};
#[path = "basis_replay_pair_path_v3.rs"]
mod v3;
#[path = "basis_replay_pair_path_venue.rs"]
mod venue;
use v3::{Fx, Tape, Window};
use venue::{Order, Port, Time};

struct Input {
    window: Window,
    cfg: PairBasisConfig,
    template: bool,
    tapes: [Tape; 2],
    trades: Arc<Vec<venue::Print>>,
}
fn config(sym: &str, terms: &str) -> Result<(PairBasisConfig, bool)> {
    let file: PairPortfolioConfig = toml::from_str(include_str!(
        "../../config.pair_basis.multivenue_portfolio.example.toml"
    ))?;
    let pairs = file.expand_and_validate()?;
    let id = format!("arcus_xyz_{}", sym.to_ascii_lowercase());
    let orig = pairs.iter().find(|(c, _)| c.pair_id == id);
    let mut c = orig
        .or_else(|| pairs.iter().find(|(c, _)| c.pair_id == "arcus_xyz_coin"))
        .context("missing example")?
        .0
        .clone();
    ensure!(
        c.dry_run
            && c.slippage_bps == 8.
            && c.leg1_edge_bounded_min_net_bps == Some(1.)
            && c.clip_usd == 20.
            && file.portfolio_max_notional_usd == 100.
            && !c.passive_exit_disable_during_us_rth,
        "unfrozen entry or exit policy"
    );
    c.pair_id = id;
    c.primary.market = format!("{sym}-USD");
    c.hedge.market = format!("xyz:{sym}");
    c.dry_run = false;
    c.shm_bbo_path = None;
    c.shm_depth_path = None;
    for leg in [&mut c.primary, &mut c.hedge] {
        leg.step_size = Decimal::new(1, if matches!(sym, "HOOD" | "PLTR") { 2 } else { 3 });
        leg.min_order_size = leg.step_size;
        leg.min_order_notional_usd = 10.;
    }
    if terms != "v3" {
        c.primary.step_size = Decimal::new(1, 7);
        c.primary.min_order_size = Decimal::new(
            1,
            match sym {
                "HOOD" => 1,
                "META" => 3,
                _ => 2,
            },
        );
        c.primary.min_order_notional_usd = 5.;
        c.hedge.step_size = Decimal::new(1, 3);
        c.hedge.min_order_size = c.hedge.step_size;
        if terms == "snapshot_mstr_high" && sym == "MSTR" {
            c.hedge.taker_fee_bps = 9.;
            c.hedge.maker_fee_bps = 3.;
        }
    }
    ensure!(
        c.validate()?.requires_cross_stablecoin_peg,
        "expected USDG/USDC guard"
    );
    Ok((c, orig.is_none()))
}

struct Slot {
    c: PairBasisCoordinator<Port, Port>,
    logs: Arc<Mutex<Vec<Order>>>,
    unavailable: [Arc<Mutex<bool>>; 2],
    holds: BTreeMap<String, u64>,
    stop: Option<&'static str>,
}
fn slot(input: &Input, time: &Time, b: bool, visible: bool) -> Result<Slot> {
    let mut cfg = input.cfg.clone();
    cfg.passive_exit_disable_during_us_rth = b;
    let logs = Arc::new(Mutex::new(vec![]));
    let p = Port::new(&cfg, true, input, time.clone(), logs.clone(), visible);
    let h = Port::new(&cfg, false, input, time.clone(), logs.clone(), visible);
    let unavailable = [p.malformed.clone(), h.malformed.clone()];
    let c = PairBasisCoordinator::new(
        cfg,
        p,
        h,
        1000.,
        utc_day_from_ms(input.window.rth_start),
        None,
    )?;
    Ok(Slot {
        c,
        logs,
        unavailable,
        holds: BTreeMap::new(),
        stop: None,
    })
}

fn asof(feed: &[Fx], at: u64) -> Option<FxQuote> {
    let i = feed.partition_point(|x| x.available_ms <= at);
    let q = feed.get(i.checked_sub(1)?)?;
    if q.worst_depeg_bps.is_some_and(|x| !x.is_finite() || x < 0.)
        || q.primary_usd <= 0.
        || q.hedge_usd <= 0.
    {
        return None;
    }
    Some(FxQuote {
        worst_depeg_bps: q.worst_depeg_bps,
        ..FxQuote::new(q.primary_usd, q.hedge_usd, q.observed_ms)
    })
}

async fn replay(input: &[Input], feed: &[Fx], b: bool, visible: bool) -> Result<Value> {
    let w = input[0].window;
    let time = Time::new(w.rth_start);
    let mut slots: Vec<Slot> = input
        .iter()
        .map(|i| slot(i, &time, b, visible))
        .collect::<Result<_>>()?;
    let mut events = vec![];
    let mut t = w.rth_start;
    let mut polls = 0u64;
    let mut no_fx = 0u64;
    let mut stop = None;
    let mut order_count = 0;
    'session: while t < w.end_ms {
        time.advance(t - time.now_unix_ms());
        polls += 1;
        let fx = asof(feed, t);
        if slots[0]
            .c
            .config()
            .resolve_fx_scale(true, fx, t)?
            .1
            .is_some()
        {
            no_fx += 1;
        }
        let mut open = 0.;
        let mut stale = false;
        for priority in [true, false] {
            for s in &mut slots {
                if s.c.has_open_position() != priority {
                    continue;
                }
                let state =
                    s.c.step_live_with_valuation(
                        &time,
                        |_, _, ms| asof(feed, ms),
                        |_, here| {
                            if t >= w.rth_close.saturating_sub(3_600_000) {
                                Some("entry_cutoff")
                            } else if priority {
                                Some("v3_one_position_per_slot")
                            } else if stale || open + here.open_notional_usd + 20. > 100. {
                                Some("portfolio_notional_cap")
                            } else {
                                None
                            }
                        },
                    )
                    .await?;
                ensure!(
                    s.unavailable.iter().all(|m| !*m.lock()),
                    "malformed v3 event"
                );
                if priority {
                    open += s.c.open_notional_usd();
                    stale |=
                        !s.c.open_valuation_valid_window()
                            .is_some_and(|(lo, hi)| lo <= t && t <= hi);
                }
                let orders = std::mem::take(&mut *s.logs.lock());
                let reason = match &state {
                    PairStepOutcome::Hold { reason } => {
                        *s.holds.entry(reason.clone()).or_default() += 1;
                        reason.as_str()
                    }
                    PairStepOutcome::PairedExecuted { kind, residual, .. } => {
                        if !residual.is_zero() {
                            s.stop = Some("unresolved_residual");
                        }
                        kind
                    }
                    PairStepOutcome::SingleLegReduced { .. } => "single_leg_reduced",
                    PairStepOutcome::HaltedRisk { .. } => {
                        s.stop = Some("halted_risk");
                        "halted_risk"
                    }
                    PairStepOutcome::HaltedUncertain { .. } => {
                        s.stop = Some("unknown_execution");
                        "unknown_execution"
                    }
                    PairStepOutcome::ShadowSignal { .. } => anyhow::bail!("unexpected shadow path"),
                };
                if orders.iter().any(|o| o.status == "unknown") {
                    s.stop = Some("unknown_execution");
                }
                if !orders.is_empty() || s.stop.is_some() {
                    order_count += orders.len();
                    events.push(json!({"decision_ms":t,"end_ms":time.now_unix_ms(),
                        "pair_id":s.c.config().pair_id,"decision_fx":fx,
                        "outcome":reason,"orders":orders,"positions":[s.c.core().inv_primary(),s.c.core().inv_hedge()]}));
                    if s.stop.is_some() {
                        stop = s.stop;
                        break 'session;
                    }
                }
                if time.now_unix_ms() > t {
                    break;
                }
            }
            if time.now_unix_ms() > t {
                break;
            }
        }
        t = (t + 100).max(time.now_unix_ms().div_ceil(100) * 100);
    }
    ensure!(
        !feed.is_empty() || order_count == 0,
        "missing FX allowed a new order"
    );
    let reports: Vec<_> = slots
        .iter()
        .zip(input)
        .map(|(s, i)| {
            json!({
                "pair_id":i.cfg.pair_id,"uses_coin_template":i.template,
                "positions":[s.c.core().inv_primary(),s.c.core().inv_hedge()],
                "holds":s.holds,"metrics":s.c.metrics(),"stop":s.stop,
            })
        })
        .collect();
    Ok(
        json!({"polls":polls,"polls_no_valid_fx":no_fx,"orders":order_count,
        "end_ms":time.now_unix_ms(),"stop":stop,"events":events,"slots":reports,
        "disable_rth_passive_exit":b,"scorable":false}),
    )
}

#[tokio::test(start_paused = true)]
#[ignore = "explicitly selected frozen development inputs only"]
async fn replay_frozen_pair_paths() -> Result<()> {
    let root = PathBuf::from(env::var("ALEPH_RYVEN_V3_ROOT")?).canonicalize()?;
    let mode = env::var("ALEPH_RYVEN_FX").unwrap_or_else(|_| "strict".into());
    let queue = env::var("ALEPH_RYVEN_QUEUE").unwrap_or_else(|_| "visible".into());
    ensure!(
        matches!(mode.as_str(), "proxy" | "strict" | "dual")
            && matches!(queue.as_str(), "visible" | "zero"),
        "invalid mode"
    );
    let terms = env::var("ALEPH_RYVEN_TERMS").unwrap_or_else(|_| "v3".into());
    ensure!(
        matches!(terms.as_str(), "v3" | "snapshot" | "snapshot_mstr_high"),
        "unknown market terms"
    );
    let selected = env::var("ALEPH_RYVEN_DAYS").unwrap_or_else(|_| v3::DAYS.join(","));
    let days: BTreeSet<_> = selected.split(',').collect();
    ensure!(
        days.iter().all(|d| v3::DAYS.contains(d)),
        "only frozen development dates allowed"
    );
    let manifest: BTreeMap<String, Window> =
        serde_json::from_slice(&fs::read(root.join("dev.json"))?)?;
    let mut base = PathBuf::from(".agent-state/ryven_replay_20261226/path");
    if terms != "v3" {
        base.push(&terms);
    }
    let out = base.join(&mode).join(&queue);
    fs::create_dir_all(&out)?;
    for day in days {
        let w = *manifest.get(day).context("missing manifest day")?;
        let dir = root.join(day);
        v3::verify_window(&dir, day, w)?;
        let feed = if mode != "strict" {
            v3::load_fx(&dir, mode == "dual")?
        } else {
            vec![]
        };
        let mut inputs = vec![];
        let mut counts = vec![];
        for (j, sym) in v3::SYMBOLS.iter().enumerate() {
            let (cfg, template) = config(sym, &terms)?;
            let idx = j + 6;
            let tapes = [
                Tape::new(fs::read(dir.join(format!("{idx}.0.bin")))?)?,
                Tape::new(fs::read(dir.join(format!("{idx}.1.bin")))?)?,
            ];
            let path = dir.join(format!("{idx}.tr"));
            let trades = if mode != "strict" && path.try_exists()? {
                venue::prints(&fs::read_to_string(path)?)?
            } else {
                vec![]
            };
            counts.push(json!({"pair_id":cfg.pair_id,"rows":[tapes[0].count(),tapes[1].count()],"trade_rows":trades.len()}));
            inputs.push(Input {
                window: w,
                cfg,
                template,
                tapes,
                trades: Arc::new(trades),
            });
        }
        let a = replay(&inputs, &feed, false, queue == "visible").await?;
        let b = replay(&inputs, &feed, true, queue == "visible").await?;
        let mut result = json!({"date":day,"fx_mode":mode,"queue":queue,
            "fx_rows":feed.len(),"data":counts,"A":a,"B":b,"live_authorized":false,"scorable":false,
            "evidence":if feed.is_empty(){"MISSING_FX"}else{"EXPLORATORY_PROXY_ONLY"}});
        if terms != "v3" {
            result["terms"] = json!(terms);
        }
        let file = out.join(format!("{day}.json"));
        let temp = file.with_extension(format!("{}.tmp", std::process::id()));
        fs::write(&temp, serde_json::to_vec(&result)?)?;
        fs::rename(temp, &file)?;
        println!(
            "date={day} mode={mode} queue={queue} A={} B={}",
            a["orders"], b["orders"]
        );
    }
    Ok(())
}

#[cfg(test)]
mod synthetic {
    use super::*;
    const T: u64 = 1_797_609_600_000;
    fn row(t: u64, bid: f64, ask: f64) -> [f64; 28] {
        let mut v = [0.; 28];
        v[0] = t as f64;
        v[1] = t as f64;
        v[24] = t as f64;
        v[2] = bid;
        v[3] = 1.;
        v[4] = ask;
        v[5] = 1.;
        v
    }
    fn tape(rows: Vec<[f64; 28]>) -> Result<Tape> {
        Tape::new(
            rows.into_iter()
                .flatten()
                .flat_map(|x| x.to_le_bytes())
                .collect(),
        )
    }
    fn fixture(t: u64) -> Result<Input> {
        let (cfg, template) = config("COIN", "v3")?;
        let p = tape(vec![
            row(t, 99.99, 100.),
            row(t + 300, 99.99, 100.),
            row(t + 900, 100.01, 100.02),
        ])?;
        let h = tape(vec![
            row(t, 100.20, 100.21),
            row(t + 300, 100.20, 100.21),
            row(t + 900, 99.99, 100.),
        ])?;
        let prints = format!("{t} 0 0 1 0\n{} {} -1 99.99 1.5\n", t + 1240, t + 1230);
        Ok(Input {
            cfg,
            template,
            window: Window {
                rth_start: t,
                rth_close: t + 7_200_000,
                end_ms: t + 6000,
            },
            tapes: [p, h],
            trades: Arc::new(venue::prints(&prints)?),
        })
    }
    fn proxy(t: u64) -> Fx {
        Fx {
            available_ms: t,
            observed_ms: t - 1000,
            primary_usd: 1.,
            hedge_usd: 1.,
            worst_depeg_bps: Some(0.),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn no_fx_no_entry_and_proxy_rth_routes_only_exits() -> Result<()> {
        let i = [fixture(T)?];
        for fx in [
            vec![],
            vec![proxy(T + 60_000)],
            vec![proxy(T - 70_000)],
            vec![Fx {
                worst_depeg_bps: Some(31.),
                ..proxy(T)
            }],
        ] {
            for b in [false, true] {
                let r = replay(&i, &fx, b, true).await?;
                assert_eq!(r["orders"], 0, "{r}");
                assert_eq!(r["polls_no_valid_fx"], r["polls"]);
                assert!(
                    r["slots"][0]["metrics"]["fx_blocks"]
                        .as_u64()
                        .is_some_and(|v| v > 0)
                );
            }
        }
        let a = replay(&i, &[proxy(T)], false, true).await?;
        let b = replay(&i, &[proxy(T)], true, true).await?;
        assert_eq!(a["orders"], 4, "{a}");
        assert_eq!(b["orders"], 4, "{b}");
        assert_eq!(a["events"][0], b["events"][0]);
        let orders = &a["events"][0]["orders"];
        assert_eq!(orders[0]["limit"], 100.16);
        assert_eq!(orders[1]["limit"], 100.08);
        assert_eq!(orders[0]["arrival_ms"], T + 550);
        assert_eq!(orders[1]["arrival_ms"], T + 800);
        let alo = &a["events"][1]["orders"][0];
        assert_eq!(alo["tif"], json!(OrderTimeInForce::PostOnly));
        assert_eq!(alo["fills"][0][0], T + 1240);
        assert_eq!(
            b["events"][1]["orders"][0]["tif"],
            json!(OrderTimeInForce::Ioc)
        );
        assert_eq!(a["events"][1]["positions"], json!([0., 0.]));
        assert_eq!(a["events"][1]["positions"], b["events"][1]["positions"]);
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn frozen_snapshot_terms_and_mstr_sensitivity_are_isolated() -> Result<()> {
        let mut i = fixture(T)?;
        let clock = Time::new(T);
        for sym in v3::SYMBOLS {
            let (c, _) = config(sym, "snapshot")?;
            assert_eq!(c.primary.step_size, Decimal::new(1, 7));
            assert_eq!(
                c.primary.min_order_size,
                Decimal::new(
                    1,
                    match sym {
                        "HOOD" => 1,
                        "META" => 3,
                        _ => 2,
                    }
                )
            );
            assert_eq!(c.primary.min_order_notional_usd, 5.);
            assert_eq!(c.hedge.min_order_notional_usd, 10.);
            assert!(
                c.primary
                    .venue
                    .supports_reduce_only_sub_min_size_full_close()
            );
            assert_eq!(c.hedge.step_size, Decimal::new(1, 3));
            let p = Port::new(&c, true, &i, clock.clone(), Default::default(), true);
            let h = Port::new(&c, false, &i, clock.clone(), Default::default(), true);
            let limit = Decimal::from(if sym == "MSTR" { 500 } else { 5000 });
            assert_eq!(
                p.price_tick_at(limit - Decimal::ONE),
                Some(Decimal::new(1, 2))
            );
            assert_eq!(p.price_tick_at(limit), Some(Decimal::new(2, 2)));
            assert_eq!(
                h.price_tick_at(Decimal::from(100)),
                Some(Decimal::new(1, 2))
            );
            assert_eq!(h.price_tick_at(Decimal::ONE), Some(Decimal::new(1, 3)));
            let (higher, _) = config(sym, "snapshot_mstr_high")?;
            assert_eq!(
                (higher.hedge.taker_fee_bps, higher.hedge.maker_fee_bps),
                if sym == "MSTR" { (9., 3.) } else { (0.9, 0.3) }
            );
        }
        i.cfg = config("MSTR", "snapshot")?.0;
        let r = replay(std::slice::from_ref(&i), &[proxy(T)], true, true).await?;
        assert_eq!(r["orders"], 4, "{r}");
        i.cfg = config("MSTR", "snapshot_mstr_high")?.0;
        let r = replay(&[i], &[proxy(T)], true, true).await?;
        assert_eq!(r["orders"], 0, "20 bp raw is below the higher fee hurdle");
        assert_eq!(
            config("HOOD", "v3")?.0.primary.step_size,
            Decimal::new(1, 2)
        );
        Ok(())
    }

    #[test]
    fn asof_reset_and_depth_expiry_do_not_refresh_the_bbo() -> Result<()> {
        let mut first = row(T, 99., 100.);
        first[1] = (T - 50) as f64;
        first[24] = (T - 25) as f64;
        first[26] = 1.;
        first[6] = T as f64;
        first[7] = T as f64;
        first[8..12].copy_from_slice(&[98., 2., 101., 2.]);
        let mut gap = row(T + 300, 0., 0.);
        gap[26] = -1.;
        let mut c = tape(vec![first, gap])?.cursor(true);
        assert!(c.read(T - 1)?.is_none());
        let b = c.read(T)?.context("missing available book")?;
        assert_eq!(
            (b.source_ms, b.receipt_ms, b.bids.len()),
            (T - 50, T - 25, 2)
        );
        assert_eq!(c.read(T + 251)?.context("missing L1")?.asks.len(), 1);
        assert!(c.read(T + 300)?.is_none());
        assert!(c.read(T + 299).is_err());
        assert!(Tape::new(vec![0; 223]).is_err());
        Ok(())
    }
}
