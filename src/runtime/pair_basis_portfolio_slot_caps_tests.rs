//! Unit, ranking, shadow, cap-rotation, and live-loop regression tests for
//! [`super::PortfolioSlotCaps`] (`max_open_pairs` & `max_open_slots_per_venue`).

use super::*;
use crate::daily_loss::{DailyLossGuard, utc_day_from_ms};
use crate::runtime::app_harness::ShutdownLatch;
use crate::runtime::pair_basis_portfolio::shadow::step_portfolio_shadow_tick_with_rotation;
use crate::runtime::pair_basis_portfolio::telemetry::{
    PortfolioRotationState, PortfolioTelemetry, SlotPass,
};
use crate::runtime::pair_basis_portfolio::{
    PairPortfolioConfig, PortfolioLoopPolicy, PortfolioNotionalCapBasis, PortfolioRiskCaps,
    run_guarded_portfolio_loop_with_policy,
};
use crate::runtime::pair_basis_runner::PairBasisRunOptions;
use crate::runtime::venue_port::{
    VenueAccountState, VenueKind, VenueMarketSpec,
    adapters::{SimOrderOutcome, SimVenuePort},
};
use crate::strategy::basis_core::NormalizedLegBook;
use crate::strategy::basis_rotation::CapRotationConfig;
use crate::strategy::pair_basis::{
    EntryGateDecision, FxQuote, OrderIdentityScope, PairBasisConfig, PairBasisCoordinator,
    PairStepOutcome, SlotValuation,
    test_support::{test_cfg, test_spec},
};
use aleph_domain::Clock;
use rust_decimal::Decimal;
use std::collections::BTreeMap;
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};

#[derive(Clone)]
struct StepClock(Arc<AtomicU64>);
impl StepClock {
    fn new(ms: u64) -> Self {
        Self(Arc::new(AtomicU64::new(ms)))
    }
}
impl Clock for StepClock {
    fn now_unix_ms(&self) -> u64 {
        self.0.load(Ordering::SeqCst)
    }
    fn now_unix_ns(&self) -> u64 {
        self.now_unix_ms().saturating_mul(1_000_000)
    }
    fn now_monotonic_ns(&self) -> aleph_domain::MonotonicNs {
        aleph_domain::MonotonicNs(self.now_unix_ns())
    }
}

fn dec(s: &str) -> Decimal {
    s.parse().expect("valid decimal")
}

fn spec(venue: VenueKind, market: &str, ccy: &str) -> VenueMarketSpec {
    let mut s = test_spec(venue, market);
    s.settlement_currency = Some(ccy.to_owned());
    s.taker_fee_bps = 0.0;
    s.maker_fee_bps = 0.0;
    s.step_size = dec("0.01");
    s.min_order_size = dec("0.01");
    s.min_order_notional_usd = 10.0;
    s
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

fn mk_cfg(
    pair_id: &str,
    p: (VenueKind, &str, &str),
    h: (VenueKind, &str, &str),
    clip_usd: f64,
    max_notional_usd: f64,
    dry_run: bool,
) -> PairBasisConfig {
    let mut cfg = test_cfg(pair_id, spec(p.0, p.1, p.2), spec(h.0, h.1, h.2));
    cfg.entry_bp = 5.0;
    cfg.exit_bp = 2.0;
    cfg.max_entry_bp = 500.0;
    cfg.clip_usd = clip_usd;
    cfg.max_order_usd = max_notional_usd;
    cfg.max_notional_usd = max_notional_usd;
    cfg.max_total_notional_usd = max_notional_usd;
    cfg.slippage_bps = 25.0;
    cfg.dry_run = dry_run;
    cfg
}

fn mk_sim(s: VenueMarketSpec, eq: f64, book: NormalizedLegBook, fills: usize) -> SimVenuePort {
    let p = SimVenuePort::new(s, eq).expect("sim port");
    p.set_fast_book_max_age_ms(Some(5_000));
    p.set_book(book);
    for _ in 0..fills {
        p.push_outcome(SimOrderOutcome::FillRatio(Decimal::ONE));
    }
    p
}

fn set_acct(tel: &mut PortfolioTelemetry, venue: &'static str, eq: f64, now_ms: u64) {
    tel.record_venue_account(
        venue,
        &VenueAccountState {
            equity_usd: eq,
            available_margin_usd: eq,
            position_qty: Decimal::ZERO,
            open_orders_count: 0,
            is_authoritative: true,
            observed_at_ms: now_ms,
        },
    );
}

#[test]
fn config_toml_parses_slot_caps_and_rejects_zero_or_unknown_venues() {
    let base_toml = r#"
portfolio_id = "slot_cap_test"
portfolio_max_notional_usd = 200.0
max_open_pairs = 4
max_open_slots_per_venue = { arcus = 2, trade_xyz = 4 }

[base]
pair_id = "base"
entry_bp = 3.0
exit_bp = 0.0
max_entry_bp = 80.0
persist_ms = 250
post_trade_refresh_lock = true
clip_usd = 20.0
max_order_usd = 50.0
max_notional_usd = 40.0
max_total_notional_usd = 40.0
max_hold_ms = 60_000
max_book_age_ms = 5_000
max_venue_clock_skew_ms = 5_000
slippage_bps = 8.0
orphan_unwind_slippage_bps = 25.0
daily_loss_limit_pct = 0.05
dual_taker_required = true
cross_stablecoin_max_depeg_bps = 30.0
cross_stablecoin_max_fx_age_ms = 60_000
dry_run = true

[base.primary]
venue = "trade_xyz"
market = "xyz:MU"
asset_class = "equity"
tier = "growth_mode"
settlement_currency = "USDC"
maker_fee_bps = 0.0
taker_fee_bps = 0.0
maker_delay_ms = 0
taker_delay_ms = 0
step_size = "0.01"
min_order_size = "0.01"
min_order_notional_usd = 10.0

[base.hedge]
venue = "entropy"
market = "io:MU"
asset_class = "equity"
tier = "growth_mode"
settlement_currency = "USDC"
maker_fee_bps = 0.0
taker_fee_bps = 0.0
maker_delay_ms = 0
taker_delay_ms = 0
step_size = "0.01"
min_order_size = "0.01"
min_order_notional_usd = 10.0

[[pairs]]
pair_id = "xyz_io_mu"
primary_market = "xyz:MU"
hedge_market = "io:MU"
"#;
    let cfg: PairPortfolioConfig = toml::from_str(base_toml).expect("valid toml");
    assert!(cfg.expand_and_validate().is_ok());
    let sc = cfg.slot_caps();
    assert!(!sc.is_empty());
    assert_eq!(sc.max_open_pairs, Some(4));
    assert_eq!(sc.venue_cap(VenueKind::Arcus), Some(2));
    assert_eq!(sc.venue_cap(VenueKind::TradeXyz), Some(4));
    assert_eq!(sc.venue_cap(VenueKind::Entropy), None);

    // Omitted slot caps remain backwards-compatible and empty.
    let omitted = base_toml.replace("max_open_pairs = 4\n", "").replace(
        "max_open_slots_per_venue = { arcus = 2, trade_xyz = 4 }\n",
        "",
    );
    let cfg_default: PairPortfolioConfig = toml::from_str(&omitted).expect("omitted toml");
    assert!(cfg_default.expand_and_validate().is_ok());
    assert!(cfg_default.slot_caps().is_empty());

    // Zero limits must fail closed.
    let zero_pairs: PairPortfolioConfig =
        toml::from_str(&base_toml.replace("max_open_pairs = 4", "max_open_pairs = 0")).unwrap();
    let err = format!("{:#}", zero_pairs.expand_and_validate().unwrap_err());
    assert!(err.contains("max_open_pairs"), "{err}");

    let zero_venue: PairPortfolioConfig =
        toml::from_str(&base_toml.replace("arcus = 2", "arcus = 0")).unwrap();
    let err = format!("{:#}", zero_venue.expand_and_validate().unwrap_err());
    assert!(err.contains("max_open_slots_per_venue"), "{err}");

    // Unknown venue key must be rejected at parse time.
    assert!(
        toml::from_str::<PairPortfolioConfig>(&base_toml.replace("arcus = 2", "not_a_venue = 2"))
            .is_err()
    );
}

#[test]
fn entry_gate_enforces_slot_caps_for_flat_and_overcap_while_allowing_in_cap_scale_in() {
    let now_ms = 1_798_500_000_000_u64;
    let mut tel = PortfolioTelemetry::from_env("slot_cap_unit", now_ms);
    set_acct(&mut tel, "arcus", 1_000.0, now_ms);
    set_acct(&mut tel, "trade_xyz", 1_000.0, now_ms);
    set_acct(&mut tel, "entropy", 1_000.0, now_ms);

    let caps = PortfolioRiskCaps {
        portfolio_max_notional_usd: 500.0,
        max_venue_margin_util: 0.90,
        max_venue_leverage: 5.0,
    };
    let policy = PortfolioLoopPolicy {
        notional_cap_basis: PortfolioNotionalCapBasis::TwoLegGross,
        slot_caps: PortfolioSlotCaps::default()
            .with_max_open_pairs(3)
            .with_venue_cap(VenueKind::Arcus, 2),
        ..PortfolioLoopPolicy::default()
    };

    // 1 open Arcus sibling -> 2nd Arcus slot (or scale-in on already-open Arcus slot) allowed.
    let sib_1_arcus = SiblingBudgetSnapshot {
        valuation_window: Some((0, u64::MAX)),
        open_pairs: 1,
        primary_venue_open_slots: 1,
        hedge_venue_open_slots: 1,
        ..SiblingBudgetSnapshot::default()
    };
    assert_eq!(
        tel.resolve_entry_budget_with_policy(
            sib_1_arcus,
            SlotValuation::new(20.0, Some((0, u64::MAX))),
            now_ms,
            20.0,
            10.0,
            ("arcus", "trade_xyz"),
            (0.0, 0.0),
            caps,
            policy,
            None,
        ),
        EntryGateDecision::Allow
    );

    // 2 open Arcus siblings -> 3rd Arcus slot blocked with `venue_max_open_slots`!
    let sib_2_arcus = SiblingBudgetSnapshot {
        valuation_window: Some((0, u64::MAX)),
        open_pairs: 2,
        primary_venue_open_slots: 2,
        hedge_venue_open_slots: 2,
        ..SiblingBudgetSnapshot::default()
    };
    assert_eq!(
        tel.resolve_entry_budget_with_policy(
            sib_2_arcus,
            SlotValuation::new(0.0, Some((0, u64::MAX))),
            now_ms,
            20.0,
            10.0,
            ("arcus", "trade_xyz"),
            (0.0, 0.0),
            caps,
            policy,
            None,
        ),
        EntryGateDecision::Block("venue_max_open_slots")
    );

    // Same 2 open Arcus siblings -> disjoint HL-only slot (`trade_xyz` <-> `entropy`) is ALLOWED!
    let sib_for_hl = SiblingBudgetSnapshot {
        valuation_window: Some((0, u64::MAX)),
        open_pairs: 2,
        primary_venue_open_slots: 2,
        hedge_venue_open_slots: 0,
        ..SiblingBudgetSnapshot::default()
    };
    assert_eq!(
        tel.resolve_entry_budget_with_policy(
            sib_for_hl,
            SlotValuation::new(0.0, Some((0, u64::MAX))),
            now_ms,
            20.0,
            10.0,
            ("trade_xyz", "entropy"),
            (0.0, 0.0),
            caps,
            policy,
            None,
        ),
        EntryGateDecision::Allow
    );

    // 3 open pairs across portfolio -> HL-only slot blocked by `portfolio_max_open_pairs`!
    let sib_3_total = SiblingBudgetSnapshot {
        open_pairs: 3,
        ..sib_for_hl
    };
    assert_eq!(
        tel.resolve_entry_budget_with_policy(
            sib_3_total,
            SlotValuation::new(0.0, Some((0, u64::MAX))),
            now_ms,
            20.0,
            10.0,
            ("trade_xyz", "entropy"),
            (0.0, 0.0),
            caps,
            policy,
            None,
        ),
        EntryGateDecision::Block("portfolio_max_open_pairs")
    );
}

#[tokio::test]
async fn shadow_sweep_and_ranking_respect_venue_and_portfolio_slot_caps() {
    let now_ms = 1_798_500_000_000_u64;
    let clock = StepClock::new(now_ms);
    let today = utc_day_from_ms(now_ms);
    let scope = OrderIdentityScope::portfolio("slot_cap_shadow");

    // 3 Arcus<->TradeXYZ slots (50bp, 30bp, 25bp) + 1 HL-only slot (15bp).
    // With `max_open_slots_per_venue = { arcus = 1 }`, ONLY the 50bp Arcus slot and the 15bp
    // HL-only slot may enter on the sweep; the 30bp & 25bp Arcus peers MUST block with
    // `venue_max_open_slots`!
    let c0 = mk_cfg(
        "arc_a",
        (VenueKind::Arcus, "RKLB-USD", "USDG"),
        (VenueKind::TradeXyz, "xyz:RKLB", "USDC"),
        20.0,
        20.0,
        true,
    );
    let c1 = mk_cfg(
        "arc_b",
        (VenueKind::Arcus, "WDC-USD", "USDG"),
        (VenueKind::TradeXyz, "xyz:WDC", "USDC"),
        20.0,
        20.0,
        true,
    );
    let c2 = mk_cfg(
        "arc_c",
        (VenueKind::Arcus, "PLTR-USD", "USDG"),
        (VenueKind::TradeXyz, "xyz:PLTR", "USDC"),
        20.0,
        20.0,
        true,
    );
    let c3 = mk_cfg(
        "hl_d",
        (VenueKind::TradeXyz, "xyz:MU", "USDC"),
        (VenueKind::Entropy, "io:MU", "USDC"),
        20.0,
        20.0,
        true,
    );
    let mk_coord = |cfg: PairBasisConfig, h_bid: &str, h_ask: &str| {
        let p = mk_sim(
            cfg.primary.clone(),
            1_000.0,
            flat_book(now_ms, "99.99", "100.00", "50"),
            0,
        );
        let h = mk_sim(
            cfg.hedge.clone(),
            1_000.0,
            flat_book(now_ms, h_bid, h_ask, "50"),
            0,
        );
        PairBasisCoordinator::new_for_portfolio(cfg, p, h, 2_000.0, today, None, scope).unwrap()
    };
    let mut coords = vec![
        mk_coord(c0, "100.50", "100.51"), // +50 bp
        mk_coord(c1, "100.30", "100.31"), // +30 bp
        mk_coord(c2, "100.25", "100.26"), // +25 bp
        mk_coord(c3, "100.15", "100.16"), // +15 bp (disjoint HL-only)
    ];

    let caps = PortfolioRiskCaps {
        portfolio_max_notional_usd: 500.0,
        max_venue_margin_util: 0.90,
        max_venue_leverage: 5.0,
    };
    let policy = PortfolioLoopPolicy {
        notional_cap_basis: PortfolioNotionalCapBasis::TwoLegGross,
        slot_caps: PortfolioSlotCaps::default().with_venue_cap(VenueKind::Arcus, 1),
        ..PortfolioLoopPolicy::default()
    };
    let tel = PortfolioTelemetry::new_shadow(&coords, caps, now_ms);
    let dl = DailyLossGuard::open(None, 0.05, tel.total_equity_usd(), today).unwrap();
    let pass = SlotPass::new(coords.len());
    let retry = vec![0_u64; coords.len()];
    let mut rot_state = PortfolioRotationState::new(coords.len());
    let mut fx = |_: &str, _: &str, ts: u64| Some(FxQuote::new(1.0, 1.0, ts));
    let mut fx_blocks = vec![BTreeMap::new(); coords.len()];
    let mut last_fx = vec![None; coords.len()];
    let mut budget_blocks = vec![BTreeMap::new(); coords.len()];

    let outcomes = step_portfolio_shadow_tick_with_rotation(
        &mut coords,
        &pass,
        &tel,
        &dl,
        caps,
        policy,
        &retry,
        &mut rot_state,
        &clock,
        &mut fx,
        &mut fx_blocks,
        &mut last_fx,
        &mut budget_blocks,
    )
    .await
    .unwrap();

    let entered: Vec<usize> = outcomes
        .iter()
        .filter_map(|(i, o)| {
            matches!(
                o,
                PairStepOutcome::ShadowSignal {
                    action_kind: "enter_pair_ioc",
                    ..
                }
            )
            .then_some(*i)
        })
        .collect();
    assert_eq!(
        entered,
        vec![0, 3],
        "only top Arcus slot + HL-only slot may enter"
    );
    assert_eq!(budget_blocks[1].get("venue_max_open_slots"), Some(&1));
    assert_eq!(budget_blocks[2].get("venue_max_open_slots"), Some(&1));
    assert!(budget_blocks[3].is_empty());
}

#[tokio::test]
async fn live_loop_enforces_arcus_slot_cap_exempts_exits_and_unblocks_after_close() {
    let now_ms = aleph_domain::SystemClock.now_unix_ms();
    let mut c0 = mk_cfg(
        "arc_1",
        (VenueKind::Arcus, "RKLB-USD", "USDG"),
        (VenueKind::TradeXyz, "xyz:RKLB", "USDC"),
        20.0,
        20.0,
        false,
    );
    let mut c1 = mk_cfg(
        "arc_2",
        (VenueKind::Arcus, "WDC-USD", "USDG"),
        (VenueKind::TradeXyz, "xyz:WDC", "USDC"),
        20.0,
        20.0,
        false,
    );
    let mut c2 = mk_cfg(
        "hl_1",
        (VenueKind::TradeXyz, "xyz:MU", "USDC"),
        (VenueKind::Entropy, "io:MU", "USDC"),
        20.0,
        20.0,
        false,
    );
    for c in [&mut c0, &mut c1, &mut c2] {
        c.max_book_age_ms = 60_000;
        c.persist_ms = 0;
        c.entry_bp = 5.0;
        c.exit_bp = 0.0;
    }

    let p0 = mk_sim(
        c0.primary.clone(),
        500.0,
        flat_book(now_ms, "99.99", "100.00", "50"),
        8,
    );
    let h0 = mk_sim(
        c0.hedge.clone(),
        500.0,
        flat_book(now_ms, "100.40", "100.41", "50"),
        8,
    );
    let p1 = mk_sim(
        c1.primary.clone(),
        500.0,
        flat_book(now_ms, "99.99", "100.00", "50"),
        8,
    );
    let h1 = mk_sim(
        c1.hedge.clone(),
        500.0,
        flat_book(now_ms, "100.25", "100.26", "50"),
        8,
    );
    let p2 = mk_sim(
        c2.primary.clone(),
        500.0,
        flat_book(now_ms, "99.99", "100.00", "50"),
        8,
    );
    let h2 = mk_sim(
        c2.hedge.clone(),
        500.0,
        flat_book(now_ms, "100.20", "100.21", "50"),
        8,
    );

    let (p0_ref, h0_ref) = (p0.clone(), h0.clone());
    let (p1_ref, h1_ref) = (p1.clone(), h1.clone());
    let (p2_ref, h2_ref) = (p2.clone(), h2.clone());

    let state_dir = std::env::temp_dir().join(format!(
        "alephtx-slot-caps-test-{}-{}",
        std::process::id(),
        now_ms
    ));
    let _ = std::fs::remove_dir_all(&state_dir);
    std::fs::create_dir_all(&state_dir).unwrap();
    let opts = PairBasisRunOptions {
        env_files: vec![],
        state_dir: state_dir.clone(),
        confirm_live_canary: true,
        poll_ms: 15,
        reconcile_interval_ms: 60_000,
        max_duration_secs: Some(5),
    };
    let shutdown = ShutdownLatch::new();
    let shutdown_bg = shutdown.clone();
    let caps = PortfolioRiskCaps {
        portfolio_max_notional_usd: 500.0,
        max_venue_margin_util: 0.90,
        max_venue_leverage: 5.0,
    };
    let policy = PortfolioLoopPolicy {
        notional_cap_basis: PortfolioNotionalCapBasis::TwoLegGross,
        slot_caps: PortfolioSlotCaps::default().with_venue_cap(VenueKind::Arcus, 1),
        ..PortfolioLoopPolicy::default()
    };

    let driver = tokio::spawn(async move {
        // Wait until slot 0 (arc_1) and slot 2 (hl_1) both open while slot 1 (arc_2) stays flat.
        for _ in 0..80 {
            if !p0_ref.position().is_zero() && !p2_ref.position().is_zero() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(!p0_ref.position().is_zero(), "top Arcus slot must enter");
        assert!(!p2_ref.position().is_zero(), "disjoint HL slot must enter");
        assert!(
            p1_ref.position().is_zero(),
            "second Arcus slot MUST remain blocked while arc_1 is open"
        );

        // Flip arc_1 book to exit edge (+10 bp close) while keeping arc_2 strong entry edge.
        // Exit on arc_1 MUST NOT be blocked by the cap, and once arc_1 closes, arc_2 MUST open!
        let ts = aleph_domain::SystemClock.now_unix_ms();
        p0_ref.set_book(flat_book(ts, "100.30", "100.31", "50"));
        h0_ref.set_book(flat_book(ts, "100.00", "100.01", "50"));
        p1_ref.set_book(flat_book(ts, "99.99", "100.00", "50"));
        h1_ref.set_book(flat_book(ts, "100.35", "100.36", "50"));
        p2_ref.set_book(flat_book(ts, "100.00", "100.01", "50"));
        h2_ref.set_book(flat_book(ts, "100.00", "100.01", "50"));

        for _ in 0..80 {
            if p0_ref.position().is_zero() && !p1_ref.position().is_zero() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(
            p0_ref.position().is_zero(),
            "arc_1 exit must execute unimpeded"
        );
        assert!(
            !p1_ref.position().is_zero(),
            "arc_2 must unblock and enter once arc_1 closes"
        );
        shutdown_bg.trigger();
    });

    let report = run_guarded_portfolio_loop_with_policy(
        "slot_cap_live_e2e",
        caps,
        policy,
        vec![(c0, p0, h0), (c1, p1, h1), (c2, p2, h2)],
        &opts,
        shutdown,
        ShutdownLatch::new(),
        move |_, _, _| Some(FxQuote::new(1.0, 1.0, now_ms)),
    )
    .await
    .unwrap();
    driver.await.unwrap();
    let _ = std::fs::remove_dir_all(&state_dir);
    assert!(report.all_clean_shutdown_verified);
    assert!(report.pairs[0].metrics.executed_exits >= 1);
    assert!(report.pairs[1].metrics.executed_entries >= 1);
    assert!(report.pairs[2].metrics.executed_entries >= 1);
}

#[tokio::test]
async fn cap_rotation_requires_full_close_of_same_venue_incumbent_under_venue_slot_cap() {
    let now_ms = 1_798_500_000_000_u64;
    let clock = StepClock::new(now_ms);
    let today = utc_day_from_ms(now_ms);
    let scope = OrderIdentityScope::portfolio("slot_cap_rot");

    // Incumbent 0: Arcus<->TradeXYZ open ($40, 2x $20 clip -> eligible for partial tranche if notional-capped)
    // Incumbent 1: TradeXYZ<->Entropy open ($40, cheaper to exit, wrong venue for Arcus slot cap!)
    // Challenger 2: Arcus<->TradeXYZ flat (+80 bp edge, blocked ONLY by `arcus = 1` slot cap).
    let c0 = mk_cfg(
        "inc_arc",
        (VenueKind::Arcus, "RKLB-USD", "USDG"),
        (VenueKind::TradeXyz, "xyz:RKLB", "USDC"),
        20.0,
        40.0,
        false,
    );
    let c1 = mk_cfg(
        "inc_hl",
        (VenueKind::TradeXyz, "xyz:MU", "USDC"),
        (VenueKind::Entropy, "io:MU", "USDC"),
        20.0,
        40.0,
        false,
    );
    let c2 = mk_cfg(
        "chal_arc",
        (VenueKind::Arcus, "WDC-USD", "USDG"),
        (VenueKind::TradeXyz, "xyz:WDC", "USDC"),
        20.0,
        40.0,
        false,
    );

    let p0 = mk_sim(
        c0.primary.clone(),
        1_000.0,
        flat_book(now_ms, "99.99", "100.00", "50"),
        4,
    );
    let h0 = mk_sim(
        c0.hedge.clone(),
        1_000.0,
        flat_book(now_ms, "100.20", "100.21", "50"),
        4,
    );
    let p1 = mk_sim(
        c1.primary.clone(),
        1_000.0,
        flat_book(now_ms, "99.99", "100.00", "50"),
        4,
    );
    let h1 = mk_sim(
        c1.hedge.clone(),
        1_000.0,
        flat_book(now_ms, "100.20", "100.21", "50"),
        4,
    );
    let p2 = mk_sim(
        c2.primary.clone(),
        1_000.0,
        flat_book(now_ms, "99.99", "100.00", "50"),
        4,
    );
    let h2 = mk_sim(
        c2.hedge.clone(),
        1_000.0,
        flat_book(now_ms, "100.80", "100.81", "50"),
        4,
    );

    let mut coord0 = PairBasisCoordinator::new_for_portfolio(
        c0,
        p0.clone(),
        h0.clone(),
        2_000.0,
        today,
        None,
        scope,
    )
    .unwrap();
    let mut coord1 = PairBasisCoordinator::new_for_portfolio(
        c1,
        p1.clone(),
        h1.clone(),
        2_000.0,
        today,
        None,
        scope,
    )
    .unwrap();
    let coord2 =
        PairBasisCoordinator::new_for_portfolio(c2, p2, h2, 2_000.0, today, None, scope).unwrap();

    let mut fx = |_: &str, _: &str, ts: u64| Some(FxQuote::new(1.0, 1.0, ts));
    // Open two $20 clips ($40 total) on both incumbents so partial tranche (0.5) is feasible.
    for _ in 0..2 {
        let _ = coord0.step_live(&clock, &mut fx, |_| None).await.unwrap();
        let _ = coord1.step_live(&clock, &mut fx, |_| None).await.unwrap();
    }
    assert!(coord0.open_notional_usd() > 35.0);
    assert!(coord1.open_notional_usd() > 35.0);

    // Advance past min_hold_ms and make both incumbents flat-edge (0 bp close).
    let t_rot = now_ms + 60_000;
    clock.0.store(t_rot, Ordering::SeqCst);
    p0.set_book(flat_book(t_rot, "100.00", "100.01", "50"));
    h0.set_book(flat_book(t_rot, "100.00", "100.01", "50"));
    p1.set_book(flat_book(t_rot, "100.00", "100.01", "50"));
    h1.set_book(flat_book(t_rot, "100.00", "100.01", "50"));
    coord2
        .primary_port()
        .set_book(flat_book(t_rot, "99.99", "100.00", "50"));
    coord2
        .hedge_port()
        .set_book(flat_book(t_rot, "100.80", "100.81", "50"));
    // Refresh incumbent valuation timestamps.
    let _ = coord0
        .step_live(&clock, &mut fx, |_| Some("hold"))
        .await
        .unwrap();
    let _ = coord1
        .step_live(&clock, &mut fx, |_| Some("hold"))
        .await
        .unwrap();

    let coords = vec![coord0, coord1, coord2];
    let mut tel = PortfolioTelemetry::from_env("slot_cap_rot", t_rot);
    set_acct(&mut tel, "arcus", 1_000.0, t_rot);
    set_acct(&mut tel, "trade_xyz", 1_000.0, t_rot);
    set_acct(&mut tel, "entropy", 1_000.0, t_rot);
    let dl = DailyLossGuard::open(None, 0.05, tel.total_equity_usd(), today).unwrap();
    let caps = PortfolioRiskCaps {
        portfolio_max_notional_usd: 500.0,
        max_venue_margin_util: 0.90,
        max_venue_leverage: 5.0,
    };
    let policy = PortfolioLoopPolicy {
        notional_cap_basis: PortfolioNotionalCapBasis::TwoLegGross,
        cap_rotation: CapRotationConfig {
            enabled: true,
            min_net_rotation_gain_bps: 5.0,
            min_hold_dwell_ms: 1_000,
            allow_partial_tranche: true,
            ..CapRotationConfig::default()
        },
        slot_caps: PortfolioSlotCaps::default().with_venue_cap(VenueKind::Arcus, 1),
        ..PortfolioLoopPolicy::default()
    };
    let rot_state = PortfolioRotationState::new(coords.len());
    let retry = vec![0_u64; coords.len()];
    let plan = rot_state
        .plan_tick_plan(&coords, &tel, &dl, caps, policy, &retry, t_rot, &mut fx)
        .expect("must plan rotation of Arcus incumbent to unlock Arcus slot cap");
    let dec = plan.into_single().expect("single incumbent rotation");
    assert_eq!(
        dec.incumbent_slot_idx, 0,
        "MUST rotate Arcus incumbent, NOT HL-only incumbent"
    );
    assert_eq!(dec.challenger_slot_idx, 2);
    assert!(
        dec.max_close_qty.is_none(),
        "MUST require FULL close (max_close_qty=None); partial trim cannot free an Arcus slot"
    );
}
