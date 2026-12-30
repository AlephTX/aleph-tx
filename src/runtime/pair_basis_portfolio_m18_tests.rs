//! Milestone 18 Pillar 18B tests: live & shadow intra-sweep dynamic flat-slot re-ranking,
//! L2-VWAP post-downsize leapfrogging, exit-release capital routing, and opt-in
//! `MarginEfficiency` ranking + post-trade margin caps.

use super::*;
use crate::daily_loss::{DailyLossGuard, utc_day_from_ms};
use crate::runtime::app_harness::ShutdownLatch;
use crate::runtime::pair_basis_portfolio::{
    PairPortfolioConfig, PairPortfolioSlotOverride, PortfolioFlatRankingMode, PortfolioLoopPolicy,
    PortfolioNotionalCapBasis, PortfolioRiskCaps, run_guarded_portfolio_loop_with_policy,
};
use crate::runtime::pair_basis_runner::PairBasisRunOptions;
use crate::runtime::venue_port::{
    VenueAccountState, VenueKind, VenueMarketSpec, VenueOrderReq, VenueOrderResult,
    adapters::{SimOrderOutcome, SimVenuePort},
};
use crate::strategy::basis_core::NormalizedLegBook;
use crate::strategy::pair_basis::{
    EntryGateDecision, PairBasisConfig, PairBasisCoordinator, PairStepOutcome, SlotValuation,
    test_support::{HookedPort, SimPortDelegate, test_cfg, test_spec},
};
use aleph_domain::{Clock, SystemClock};
use anyhow::Result;
use async_trait::async_trait;
use rust_decimal::Decimal;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

#[derive(Clone)]
struct FixedClock(u64);
impl Clock for FixedClock {
    fn now_unix_ms(&self) -> u64 {
        self.0
    }
    fn now_unix_ns(&self) -> u64 {
        self.0.saturating_mul(1_000_000)
    }
    fn now_monotonic_ns(&self) -> aleph_domain::MonotonicNs {
        aleph_domain::MonotonicNs(self.0.saturating_mul(1_000_000))
    }
}

fn dec(s: &str) -> Decimal {
    s.parse().expect("valid decimal")
}

fn spec(venue: VenueKind, market: &str, min_notional: f64) -> VenueMarketSpec {
    let mut s = test_spec(venue, market);
    s.settlement_currency = Some("USDC".to_owned());
    s.taker_fee_bps = 1.0;
    s.maker_fee_bps = 0.0;
    s.step_size = dec("0.01");
    s.min_order_size = dec("0.01");
    s.min_order_notional_usd = min_notional;
    s
}

fn set_acct(tele: &mut PortfolioTelemetry, venue: &'static str, equity_usd: f64, avail_usd: f64) {
    tele.record_venue_account(
        venue,
        &VenueAccountState {
            equity_usd,
            available_margin_usd: avail_usd,
            position_qty: Decimal::ZERO,
            open_orders_count: 0,
            is_authoritative: true,
            observed_at_ms: 1_798_470_000_000,
        },
    );
}

fn flat_book(now_ms: u64, bid: &str, ask: &str, sz: &str) -> NormalizedLegBook {
    let (b, a, s) = (dec(bid), dec(ask), dec(sz));
    NormalizedLegBook {
        source_ms: now_ms,
        receipt_ms: now_ms,
        bid_px: b,
        bid_sz: s,
        ask_px: a,
        ask_sz: s,
        bids: vec![(b, s)],
        asks: vec![(a, s)],
    }
}

fn l2_book(now_ms: u64, bids: &[(&str, &str)], asks: &[(&str, &str)]) -> NormalizedLegBook {
    let bids: Vec<(Decimal, Decimal)> = bids.iter().map(|(p, s)| (dec(p), dec(s))).collect();
    let asks: Vec<(Decimal, Decimal)> = asks.iter().map(|(p, s)| (dec(p), dec(s))).collect();
    NormalizedLegBook {
        source_ms: now_ms,
        receipt_ms: now_ms,
        bid_px: bids[0].0,
        bid_sz: bids[0].1,
        ask_px: asks[0].0,
        ask_sz: asks[0].1,
        bids,
        asks,
    }
}

fn mk_cfg(
    pair_id: &str,
    p_venue: VenueKind,
    p_mkt: &str,
    h_venue: VenueKind,
    h_mkt: &str,
    clip_usd: f64,
    dry_run: bool,
) -> PairBasisConfig {
    let mut cfg = test_cfg(
        pair_id,
        spec(p_venue, p_mkt, 10.0),
        spec(h_venue, h_mkt, 10.0),
    );
    cfg.entry_bp = 5.0;
    cfg.exit_bp = 2.0;
    cfg.max_entry_bp = 500.0;
    cfg.clip_usd = clip_usd;
    cfg.max_order_usd = clip_usd;
    cfg.max_notional_usd = clip_usd * 2.0;
    cfg.max_total_notional_usd = clip_usd * 2.0;
    cfg.slippage_bps = 15.0;
    cfg.dry_run = dry_run;
    cfg
}

fn mk_sim(
    spec: VenueMarketSpec,
    equity_usd: f64,
    book: NormalizedLegBook,
    fills: usize,
) -> SimVenuePort {
    let p = SimVenuePort::new(spec, equity_usd).expect("sim port");
    p.set_fast_book_max_age_ms(Some(5_000));
    p.set_book(book);
    for _ in 0..fills {
        p.push_outcome(SimOrderOutcome::FillRatio(Decimal::ONE));
    }
    p
}

fn mk_coord(
    cfg: PairBasisConfig,
    p_eq: f64,
    h_eq: f64,
    pb: NormalizedLegBook,
    hb: NormalizedLegBook,
    today: i32,
) -> PairBasisCoordinator<SimVenuePort, SimVenuePort> {
    let p = mk_sim(cfg.primary.clone(), p_eq, pb, 0);
    let h = mk_sim(cfg.hedge.clone(), h_eq, hb, 0);
    PairBasisCoordinator::new(cfg, p, h, p_eq.min(h_eq), today, None).expect("coord")
}

#[derive(Clone)]
struct RecordingDelegate {
    sim: SimVenuePort,
    label: String,
    log: Arc<Mutex<Vec<String>>>,
    on_submit: Option<Arc<dyn Fn() + Send + Sync>>,
}

#[async_trait]
impl SimPortDelegate for RecordingDelegate {
    fn sim(&self) -> &SimVenuePort {
        &self.sim
    }
    async fn submit_order(&self, req: &VenueOrderReq) -> Result<VenueOrderResult> {
        self.log.lock().expect("log").push(self.label.clone());
        let res = self.sim.submit_order(req).await;
        if let Some(cb) = &self.on_submit {
            cb();
        }
        res
    }
}

fn temp_state_dir(tag: &str) -> std::path::PathBuf {
    let ns = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    std::env::temp_dir().join(format!("aleph_m18_{tag}_{}_{ns}", std::process::id()))
}

async fn run_shadow_once(
    coords: &mut [PairBasisCoordinator<SimVenuePort, SimVenuePort>],
    telemetry: &PortfolioTelemetry,
    dl: &DailyLossGuard,
    caps: PortfolioRiskCaps,
    now_ms: u64,
) -> Vec<(usize, PairStepOutcome)> {
    let clock = FixedClock(now_ms);
    let (pass, retry) = (SlotPass::new(coords.len()), vec![0_u64; coords.len()]);
    let (mut fx_b, mut last_fx, mut bud_b) = (
        vec![BTreeMap::new(); coords.len()],
        vec![None; coords.len()],
        vec![BTreeMap::new(); coords.len()],
    );
    let mut fx = |_: &str, _: &str, _: u64| None;
    step_portfolio_shadow_tick(
        coords,
        &pass,
        telemetry,
        dl,
        caps,
        PortfolioNotionalCapBasis::LegacyOneSide,
        &retry,
        &clock,
        &mut fx,
        &mut fx_b,
        &mut last_fx,
        &mut bud_b,
    )
    .await
    .expect("shadow tick")
}

#[tokio::test]
async fn m18_shadow_intra_sweep_dynamic_rerank_after_virtual_signal_exhausts_venue() {
    // 3 flat slots in ONE shadow sweep:
    // - S0 (TradeXyz<->Entropy, $20, +26bp): exhausts TradeXyz ($25 cap)!
    // - S1 (TradeXyz<->Entropy, $20, +21bp): BLOCKED once S0 signals!
    // - S2 (Arcus<->Entropy,    $20, +12bp): uncapped Arcus -> MUST LEAPFROG S1!
    let now_ms = 1_798_470_000_000_u64;
    let today = utc_day_from_ms(now_ms);
    let p_base = flat_book(now_ms, "99.98", "100.00", "5");
    let mut coords = vec![
        mk_coord(
            mk_cfg(
                "s0_xyz",
                VenueKind::TradeXyz,
                "xyz:NVDA",
                VenueKind::Entropy,
                "io:NVDA",
                20.0,
                true,
            ),
            100.0,
            1_000.0,
            p_base.clone(),
            flat_book(now_ms, "100.30", "100.32", "5"),
            today,
        ),
        mk_coord(
            mk_cfg(
                "s1_xyz",
                VenueKind::TradeXyz,
                "xyz:TSLA",
                VenueKind::Entropy,
                "io:TSLA",
                20.0,
                true,
            ),
            100.0,
            1_000.0,
            p_base.clone(),
            flat_book(now_ms, "100.25", "100.27", "5"),
            today,
        ),
        mk_coord(
            mk_cfg(
                "s2_arc",
                VenueKind::Arcus,
                "PLTR-USD",
                VenueKind::Entropy,
                "io:PLTR",
                20.0,
                true,
            ),
            1_000.0,
            1_000.0,
            p_base,
            flat_book(now_ms, "100.16", "100.18", "5"),
            today,
        ),
    ];
    let caps = PortfolioRiskCaps {
        portfolio_max_notional_usd: 100.0,
        max_venue_margin_util: 0.90,
        max_venue_leverage: 0.25, // TradeXyz=$25 cap; Arcus/Entropy=$250!
    };
    let mut telemetry = PortfolioTelemetry::new_shadow(&coords, caps, now_ms);
    set_acct(&mut telemetry, "trade_xyz", 100.0, 100.0);
    set_acct(&mut telemetry, "arcus", 1_000.0, 1_000.0);
    set_acct(&mut telemetry, "entropy", 1_000.0, 1_000.0);
    let dl = DailyLossGuard::open(None, 0.50, 2_100.0, today).expect("dl");
    let outcomes = run_shadow_once(&mut coords, &telemetry, &dl, caps, now_ms).await;

    assert_eq!(
        outcomes.iter().map(|(i, _)| *i).collect::<Vec<_>>(),
        vec![0, 2, 1]
    );
    assert!(matches!(
        outcomes[0].1,
        PairStepOutcome::ShadowSignal {
            action_kind: "enter_pair_ioc",
            ..
        }
    ));
    assert!(matches!(
        outcomes[1].1,
        PairStepOutcome::ShadowSignal {
            action_kind: "enter_pair_ioc",
            ..
        }
    ));
    assert!(
        matches!(outcomes[2].1, PairStepOutcome::Hold { ref reason } if reason == "portfolio_notional_cap")
    );
}

#[tokio::test]
async fn m18_shadow_intra_sweep_rerank_recomputes_downsized_l2_vwap() {
    // Portfolio cap=$60 (LegacyOneSide), clip=$40:
    // - S0 (+30bp): consumes $40 -> leaves $20 headroom!
    // - S1 (steep L2: 0.20 @ 100.00 [+24bp], rest @ 100.18 [+6bp] -> $40 VWAP=+15bp, $20 VWAP=+24bp!).
    // - S2 (flat L2: +18bp at any size).
    // Initial order: [0, 2, 1]. After S0 shrinks headroom to $20, S1 (+24bp) LEAPFROGS S2 (+18bp)!
    let now_ms = 1_798_470_000_000_u64;
    let today = utc_day_from_ms(now_ms);
    let mut coords = vec![
        mk_coord(
            mk_cfg(
                "s0_top",
                VenueKind::TradeXyz,
                "xyz:NVDA",
                VenueKind::Entropy,
                "io:NVDA",
                40.0,
                true,
            ),
            1_000.0,
            1_000.0,
            flat_book(now_ms, "99.98", "100.00", "5"),
            flat_book(now_ms, "100.34", "100.36", "5"),
            today,
        ),
        mk_coord(
            mk_cfg(
                "s1_steep",
                VenueKind::TradeXyz,
                "xyz:AMD",
                VenueKind::Entropy,
                "io:AMD",
                40.0,
                true,
            ),
            1_000.0,
            1_000.0,
            l2_book(
                now_ms,
                &[("99.98", "5")],
                &[("100.00", "0.20"), ("100.14", "5")],
            ),
            flat_book(now_ms, "100.28", "100.30", "5"),
            today,
        ),
        mk_coord(
            mk_cfg(
                "s2_flat",
                VenueKind::TradeXyz,
                "xyz:META",
                VenueKind::Entropy,
                "io:META",
                40.0,
                true,
            ),
            1_000.0,
            1_000.0,
            flat_book(now_ms, "99.98", "100.00", "5"),
            flat_book(now_ms, "100.22", "100.24", "5"),
            today,
        ),
    ];
    let caps = PortfolioRiskCaps {
        portfolio_max_notional_usd: 60.0,
        max_venue_margin_util: 0.90,
        max_venue_leverage: 5.0,
    };
    let mut telemetry = PortfolioTelemetry::new_shadow(&coords, caps, now_ms);
    set_acct(&mut telemetry, "trade_xyz", 1_000.0, 1_000.0);
    set_acct(&mut telemetry, "entropy", 1_000.0, 1_000.0);
    let dl = DailyLossGuard::open(None, 0.50, 2_000.0, today).expect("dl");
    let (pass, retry) = (SlotPass::new(3), vec![0_u64; 3]);
    let mut fx = |_: &str, _: &str, _: u64| None;
    let init_b = telemetry.ranking_budget(
        &coords,
        &dl,
        caps,
        PortfolioNotionalCapBasis::LegacyOneSide,
        &retry,
    );
    assert_eq!(
        pass.order_with_budget(&coords, now_ms, &mut fx, Some(init_b)),
        vec![0, 2, 1]
    );

    let outcomes = run_shadow_once(&mut coords, &telemetry, &dl, caps, now_ms).await;
    assert_eq!(
        outcomes.iter().map(|(i, _)| *i).collect::<Vec<_>>(),
        vec![0, 1, 2]
    );
    assert!(matches!(
        outcomes[0].1,
        PairStepOutcome::ShadowSignal {
            action_kind: "enter_pair_ioc",
            ..
        }
    ));
    assert!(matches!(
        outcomes[1].1,
        PairStepOutcome::ShadowSignal {
            action_kind: "enter_pair_ioc",
            ..
        }
    ));
    assert!(
        matches!(outcomes[2].1, PairStepOutcome::Hold { ref reason } if reason == "portfolio_notional_cap")
    );
}

#[tokio::test]
async fn m18_live_loop_intra_sweep_rerank_on_exit_release_routes_to_best_alpha() {
    // Cap=$45. All 3 slots start flat:
    // - Tick 1: only open_0 has entry edge -> opens $40 (leaving $5 < $10 min). Once its hedge
    //   leg fills, books flip: open_0 shows an exit signal while BOTH flat_lo (+10bp, idx 1) and
    //   flat_hi (+28bp, idx 2) light up!
    // - Tick 2: at sweep start, only $5 (<$10 min) remains -> both flat slots score None -> config
    //   order [0, 1, 2]. When open_0 EXITS at pos=0, dynamic tail re-ranking re-scores [1, 2]
    //   against the newly freed $45 -> flat_hi (idx 2) LEAPFROGS flat_lo (idx 1) in the SAME sweep!
    let now_ms = SystemClock.now_unix_ms();
    let state_dir = temp_state_dir("live_exit_rerank");
    let c0 = mk_cfg(
        "open_0",
        VenueKind::TradeXyz,
        "xyz:NVDA",
        VenueKind::Entropy,
        "io:NVDA",
        30.0,
        false,
    );
    let c1 = mk_cfg(
        "flat_lo",
        VenueKind::TradeXyz,
        "xyz:AMD",
        VenueKind::Entropy,
        "io:AMD",
        30.0,
        false,
    );
    let c2 = mk_cfg(
        "flat_hi",
        VenueKind::TradeXyz,
        "xyz:PLTR",
        VenueKind::Entropy,
        "io:PLTR",
        30.0,
        false,
    );

    let flat = flat_book(now_ms, "99.99", "100.01", "5");
    let p0 = mk_sim(
        c0.primary.clone(),
        500.0,
        flat_book(now_ms, "99.98", "100.00", "5"),
        4,
    );
    let h0 = mk_sim(
        c0.hedge.clone(),
        500.0,
        flat_book(now_ms, "100.32", "100.34", "5"),
        4,
    );
    let p1 = mk_sim(c1.primary.clone(), 500.0, flat.clone(), 4);
    let h1 = mk_sim(c1.hedge.clone(), 500.0, flat.clone(), 4);
    let p2 = mk_sim(c2.primary.clone(), 500.0, flat.clone(), 4);
    let h2 = mk_sim(c2.hedge.clone(), 500.0, flat, 4);

    let flipped = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (p0_c, h0_c, p1_c, h1_c, p2_c, h2_c) = (
        p0.clone(),
        h0.clone(),
        p1.clone(),
        h1.clone(),
        p2.clone(),
        h2.clone(),
    );
    let flip_cb: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
        if !flipped.swap(true, std::sync::atomic::Ordering::SeqCst) {
            let ts = SystemClock.now_unix_ms() + 1;
            p0_c.set_book(flat_book(ts, "100.05", "100.07", "5"));
            h0_c.set_book(flat_book(ts, "99.98", "100.00", "5"));
            p1_c.set_book(flat_book(ts, "99.98", "100.00", "5"));
            h1_c.set_book(flat_book(ts, "100.14", "100.16", "5"));
            p2_c.set_book(flat_book(ts, "99.98", "100.00", "5"));
            h2_c.set_book(flat_book(ts, "100.32", "100.34", "5"));
        }
    });
    let log = Arc::new(Mutex::new(Vec::<String>::new()));
    let wrap = |sim: SimVenuePort, lbl: &str, cb: Option<Arc<dyn Fn() + Send + Sync>>| {
        HookedPort(RecordingDelegate {
            sim,
            label: lbl.to_owned(),
            log: log.clone(),
            on_submit: cb,
        })
    };
    let slots = vec![
        (
            c0,
            wrap(p0, "open_0", None),
            wrap(h0, "open_0", Some(flip_cb)),
        ),
        (c1, wrap(p1, "flat_lo", None), wrap(h1, "flat_lo", None)),
        (c2, wrap(p2, "flat_hi", None), wrap(h2, "flat_hi", None)),
    ];
    let opts = PairBasisRunOptions {
        state_dir: state_dir.clone(),
        poll_ms: 15,
        reconcile_interval_ms: 10_000,
        max_duration_secs: None,
        confirm_live_canary: true,
        env_files: Vec::new(),
    };
    let latch = ShutdownLatch::new();
    let latch_bg = latch.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(80)).await;
        latch_bg.trigger();
    });
    let rep = run_guarded_portfolio_loop_with_policy(
        "m18_live_exit_rerank",
        PortfolioRiskCaps {
            portfolio_max_notional_usd: 35.0,
            max_venue_margin_util: 0.90,
            max_venue_leverage: 5.0,
        },
        PortfolioLoopPolicy::default(),
        slots,
        &opts,
        latch,
        ShutdownLatch::new(),
        |_, _, _| None,
    )
    .await
    .expect("live loop");
    let _ = std::fs::remove_dir_all(&state_dir);

    assert_eq!(rep.pairs[0].metrics.executed_exits, 1);
    assert_eq!(rep.pairs[2].metrics.executed_entries, 1);
    assert_eq!(rep.pairs[1].metrics.executed_entries, 0);
    let submits = log.lock().expect("log");
    assert!(submits.iter().any(|s| s == "flat_hi"));
    assert!(
        !submits.iter().any(|s| s == "flat_lo"),
        "unexpected submit log: {submits:?}"
    );
}

#[test]
fn m18_margin_efficiency_ranking_rth_vs_off_hours_post_trade_cap_and_validation() {
    let rth_ms = 1_798_470_000_000_u64; // 2026-12-28 15:00 UTC = US RTH
    let off_ms = 1_798_513_200_000_u64; // 2026-12-29 03:00 UTC = OffHours
    let today = utc_day_from_ms(rth_ms);

    let mut c_btc = mk_cfg(
        "btc_247",
        VenueKind::TradeXyz,
        "xyz:BTC",
        VenueKind::Entropy,
        "io:BTC",
        20.0,
        true,
    );
    c_btc.base_imr_fraction = Some(0.10);
    c_btc.off_hours_imr_multiplier = Some(1.0); // 12bp / 0.10 = 120 in RTH & OffHours
    let mut c_nvda = mk_cfg(
        "nvda_rwa",
        VenueKind::TradeXyz,
        "xyz:NVDA",
        VenueKind::Entropy,
        "io:NVDA",
        20.0,
        true,
    );
    c_nvda.base_imr_fraction = Some(0.10); // inherits 2.0 off-hours -> RTH=150, OffHours=75!
    let mut c_neg1 = mk_cfg(
        "neg_1bp",
        VenueKind::TradeXyz,
        "xyz:AAPL",
        VenueKind::Entropy,
        "io:AAPL",
        20.0,
        true,
    );
    c_neg1.base_imr_fraction = Some(0.05);
    let mut c_neg2 = mk_cfg(
        "neg_2bp",
        VenueKind::TradeXyz,
        "xyz:MSFT",
        VenueKind::Entropy,
        "io:MSFT",
        20.0,
        true,
    );
    c_neg2.base_imr_fraction = Some(0.50);

    let build = |ts: u64| {
        let p = flat_book(ts, "99.98", "100.00", "5");
        vec![
            mk_coord(
                c_btc.clone(),
                1_000.0,
                1_000.0,
                p.clone(),
                flat_book(ts, "100.16", "100.18", "5"),
                today,
            ),
            mk_coord(
                c_nvda.clone(),
                1_000.0,
                1_000.0,
                p.clone(),
                flat_book(ts, "100.19", "100.21", "5"),
                today,
            ),
            mk_coord(
                c_neg1.clone(),
                1_000.0,
                1_000.0,
                p.clone(),
                flat_book(ts, "100.03", "100.05", "5"),
                today,
            ),
            mk_coord(
                c_neg2.clone(),
                1_000.0,
                1_000.0,
                p,
                flat_book(ts, "100.02", "100.04", "5"),
                today,
            ),
        ]
    };
    let caps = PortfolioRiskCaps {
        portfolio_max_notional_usd: 500.0,
        max_venue_margin_util: 0.90,
        max_venue_leverage: 5.0,
    };
    let (retry, pass) = (vec![0_u64; 4], SlotPass::new(4));
    let dl = DailyLossGuard::open(None, 0.50, 2_000.0, today).expect("dl");
    let me_pol = PortfolioLoopPolicy {
        notional_cap_basis: PortfolioNotionalCapBasis::LegacyOneSide,
        flat_ranking_mode: PortfolioFlatRankingMode::MarginEfficiency {
            default_off_hours_imr_multiplier: 2.0,
        },
    };
    let mut fx = |_: &str, _: &str, _: u64| None;

    let rth_c = build(rth_ms);
    let rth_t = PortfolioTelemetry::new_shadow(&rth_c, caps, rth_ms);
    let rth_b = rth_t.ranking_budget_with_policy(&rth_c, &dl, caps, me_pol, &retry, None);
    assert_eq!(
        pass.order_with_budget(&rth_c, rth_ms, &mut fx, Some(rth_b)),
        vec![1, 0, 2, 3]
    );

    let off_c = build(off_ms);
    let off_t = PortfolioTelemetry::new_shadow(&off_c, caps, off_ms);
    let off_me_b = off_t.ranking_budget_with_policy(&off_c, &dl, caps, me_pol, &retry, None);
    assert_eq!(
        pass.order_with_budget(&off_c, off_ms, &mut fx, Some(off_me_b)),
        vec![0, 1, 2, 3]
    );
    let off_raw_b = off_t.ranking_budget_with_policy(
        &off_c,
        &dl,
        caps,
        PortfolioLoopPolicy::default(),
        &retry,
        None,
    );
    assert_eq!(
        pass.order_with_budget(&off_c, off_ms, &mut fx, Some(off_raw_b)),
        vec![1, 0, 2, 3]
    );

    // Post-trade margin-utilization cap in MarginEfficiency mode:
    // equity=$100, avail=$60 (used=$40), max_margin_util=0.50 -> $10 margin left -> $50 @ 0.20 IMR ($25 same-venue)!
    let mut tele_cap = PortfolioTelemetry::from_env("m18_mgn_cap", rth_ms);
    set_acct(&mut tele_cap, "trade_xyz", 100.0, 60.0);
    set_acct(&mut tele_cap, "entropy", 1_000.0, 1_000.0);
    let empty_sib = SiblingBudgetSnapshot {
        pending_position_confirmation: false,
        confirmed_unplanned_residual: false,
        valuation_window: Some((0, u64::MAX)),
        agg_notional: 0.0,
        primary_venue_open: 0.0,
        hedge_venue_open: 0.0,
    };
    let flat_slot = SlotValuation {
        open_notional_usd: 0.0,
        valid_window: Some((0, u64::MAX)),
    };
    let tight = PortfolioRiskCaps {
        portfolio_max_notional_usd: 500.0,
        max_venue_margin_util: 0.50,
        max_venue_leverage: 5.0,
    };
    let eval = |tele: &PortfolioTelemetry, vs: (&'static str, &'static str), pol| {
        tele.resolve_entry_budget_with_policy(
            empty_sib,
            flat_slot,
            rth_ms,
            80.0,
            10.0,
            vs,
            (0.0, 0.0),
            tight,
            pol,
            Some(0.20),
        )
    };
    assert_eq!(
        eval(
            &tele_cap,
            ("trade_xyz", "entropy"),
            PortfolioLoopPolicy::default()
        ),
        EntryGateDecision::Allow
    );
    assert_eq!(
        eval(&tele_cap, ("trade_xyz", "entropy"), me_pol),
        EntryGateDecision::AllowCapped(50.0)
    );
    assert_eq!(
        eval(&tele_cap, ("trade_xyz", "trade_xyz"), me_pol),
        EntryGateDecision::AllowCapped(25.0)
    );
    set_acct(&mut tele_cap, "trade_xyz", 100.0, 51.0); // $1 margin left -> $5 < $10 min
    assert_eq!(
        eval(&tele_cap, ("trade_xyz", "entropy"), me_pol),
        EntryGateDecision::Block("portfolio_notional_cap")
    );

    // Config validation & serde roundtrip:
    assert!(
        PortfolioFlatRankingMode::MarginEfficiency {
            default_off_hours_imr_multiplier: 0.9
        }
        .validate()
        .is_err()
    );
    assert!(
        PortfolioFlatRankingMode::MarginEfficiency {
            default_off_hours_imr_multiplier: f64::NAN
        }
        .validate()
        .is_err()
    );
    let mut bad = c_btc.clone();
    bad.base_imr_fraction = Some(0.0);
    assert!(bad.validate().is_err());
    bad.base_imr_fraction = Some(1.5);
    assert!(bad.validate().is_err());
    bad.base_imr_fraction = Some(0.15);
    bad.off_hours_imr_multiplier = Some(0.5);
    assert!(bad.validate().is_err());

    let pcfg = PairPortfolioConfig {
        portfolio_id: "m18_val".to_owned(),
        portfolio_max_notional_usd: 100.0,
        notional_cap_basis: PortfolioNotionalCapBasis::TwoLegGross,
        flat_ranking_mode: me_pol.flat_ranking_mode,
        risk_cap_plan: None,
        max_venue_margin_util: 0.70,
        max_venue_leverage: 1.5,
        non_blocking_passive_supervision: false,
        base: c_btc,
        pairs: vec![PairPortfolioSlotOverride {
            pair_id: "slot_a".to_owned(),
            primary_market: "xyz:BTC".to_owned(),
            hedge_market: "io:BTC".to_owned(),
            base_imr_fraction: Some(0.15),
            off_hours_imr_multiplier: Some(1.25),
            ..Default::default()
        }],
    };
    let exp = pcfg.expand_and_validate().expect("valid portfolio");
    assert_eq!(exp[0].0.base_imr_fraction, Some(0.15));
    assert_eq!(exp[0].0.off_hours_imr_multiplier, Some(1.25));
    let json = serde_json::to_string(&pcfg.flat_ranking_mode).expect("ser");
    assert_eq!(
        serde_json::from_str::<PortfolioFlatRankingMode>(&json).expect("de"),
        pcfg.flat_ranking_mode
    );
}
