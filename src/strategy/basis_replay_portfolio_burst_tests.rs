use super::*;
use crate::order_budget::OrderBudgetConfig;

struct EmptyTolerantKernel<'a, K> {
    inner: K,
    cfg: &'a BasisReplayConfig,
    saw_frames: bool,
}

impl<'a, K: PortfolioKernel<'a>> PortfolioKernel<'a> for EmptyTolerantKernel<'a, K> {
    fn open(
        cfg: &'a BasisReplayConfig,
        shared: Option<SharedBudgetHandle>,
        index: usize,
    ) -> Result<Self> {
        Ok(Self {
            inner: K::open(cfg, shared, index)?,
            cfg,
            saw_frames: false,
        })
    }
    fn bursts(&mut self) -> &mut VecDeque<SyntheticRateLimitBurst> {
        self.inner.bursts()
    }
    fn refuse(&mut self, burst: SyntheticRateLimitBurst) {
        self.inner.refuse(burst);
    }
    fn balanced_primary(&self) -> Option<Decimal> {
        self.inner.balanced_primary()
    }
    fn pending_rotation_qty(&self) -> Option<Decimal> {
        self.inner.pending_rotation_qty()
    }
    fn is_open_or_active(&self) -> bool {
        self.inner.is_open_or_active()
    }
    fn is_entry_persistence_armed(&self) -> bool {
        self.inner.is_entry_persistence_armed()
    }
    fn visible_books(&mut self, at: u64) -> Option<(NormalizedLegBook, NormalizedLegBook)> {
        self.inner.visible_books(at)
    }
    fn set_rotation_exit_override(
        &mut self,
        ov: Option<crate::strategy::basis_rotation::RotationExitOverride>,
    ) {
        self.inner.set_rotation_exit_override(ov);
    }
    fn cap_rotation_exits_emitted(&self) -> u64 {
        self.inner.cap_rotation_exits_emitted()
    }
    fn open_incumbent_snapshot(
        &self,
        now_ms: u64,
        vis_p: &NormalizedLegBook,
        vis_h: &NormalizedLegBook,
        regime: SessionRegime,
        allow_resting_passive: bool,
        revalidate_canceling: bool,
    ) -> Option<rotation::ReplayIncumbentState> {
        self.inner.open_incumbent_snapshot(
            now_ms,
            vis_p,
            vis_h,
            regime,
            allow_resting_passive,
            revalidate_canceling,
        )
    }
    fn competitor_state(
        &self,
        now_ms: u64,
        vis_p: &NormalizedLegBook,
        vis_h: &NormalizedLegBook,
        regime: SessionRegime,
    ) -> Option<same_kernel_portfolio::ReplayCompetitorState> {
        self.inner.competitor_state(now_ms, vis_p, vis_h, regime)
    }
    fn advance(
        &mut self,
        frame: &BasisReplayFrame,
        gate: &dyn Fn(PortfolioEntryCandidate<'_>) -> PortfolioEntryGateDecision,
    ) -> Result<()> {
        self.saw_frames = true;
        self.inner.advance(frame, gate)
    }
    fn metrics(&self) -> Metrics {
        self.inner.metrics()
    }
    fn finish(
        self,
    ) -> Result<(
        BasisReplayReport,
        same_kernel_portfolio::PortfolioSymbolFinishStats,
    )> {
        if self.saw_frames {
            self.inner.finish()
        } else {
            let dummy = flat_frame(self.cfg.window.warmup_start_ms);
            let rep = run_continuous_basis_replay(self.cfg, &[dummy])?;
            Ok((
                rep,
                same_kernel_portfolio::PortfolioSymbolFinishStats::default(),
            ))
        }
    }
}

fn dec(s: &str) -> Decimal {
    s.parse().expect("valid decimal")
}

fn book(now_ms: u64, bid: (&str, &str), ask: (&str, &str)) -> NormalizedLegBook {
    NormalizedLegBook {
        source_ms: now_ms,
        receipt_ms: now_ms,
        bid_px: dec(bid.0),
        bid_sz: dec(bid.1),
        ask_px: dec(ask.0),
        ask_sz: dec(ask.1),
        bids: vec![(dec(bid.0), dec(bid.1))],
        asks: vec![(dec(ask.0), dec(ask.1))],
    }
}

fn mk_frame(
    now_ms: u64,
    p_bid: (&str, &str),
    p_ask: (&str, &str),
    h_bid: (&str, &str),
    h_ask: (&str, &str),
) -> BasisReplayFrame {
    BasisReplayFrame {
        now_ms,
        primary: book(now_ms, p_bid, p_ask),
        hedge: book(now_ms, h_bid, h_ask),
        reference_oracle_px: Some(dec("100.05")),
        regime: session_regime_at(now_ms),
        primary_lease_ok: true,
        adl_shock: None,
        funding_clock: None,
        hedge_rtt_ms: None,
        realized_vol_bps_per_sqrt_s: None,
        leg_settlements: Default::default(),
        fx_quote: None,
    }
}

fn flat_frame(at: u64) -> BasisReplayFrame {
    mk_frame(
        at,
        ("99.99", "2"),
        ("100", "2"),
        ("100", "2"),
        ("100.01", "2"),
    )
}

fn entry_frame(at: u64) -> BasisReplayFrame {
    mk_frame(
        at,
        ("99.98", "2"),
        ("100", "2"),
        ("100.14", "2"),
        ("100.16", "2"),
    )
}

fn exit_frame(at: u64) -> BasisReplayFrame {
    mk_frame(
        at,
        ("100.05", "2"),
        ("100.07", "2"),
        ("100", "2"),
        ("100.02", "2"),
    )
}

fn test_cfg(window: ReplayWindowSpec) -> BasisReplayConfig {
    BasisReplayConfig {
        core: BasisCoreConfig {
            primary_venue_id: "entropy".into(),
            hedge_venue_id: "lighter".into(),
            entry_bp: 6.0,
            exit_bp: 0.0,
            max_entry_bp: 45.0,
            persist_ms: 0,
            post_trade_refresh_lock: false,
            clip_usd: 80.0,
            max_notional_usd: 160.0,
            max_order_usd: 80.0,
            max_total_notional_usd: 160.0,
            ladder_floor_frac: 0.25,
            ladder_scale_bps: 0.0,
            ladder_convex_power: 1.0,
            max_hold_ms: 86_400_000,
            max_primary_book_age_ms: 5_000,
            max_hedge_book_age_ms: 5_000,
            max_venue_clock_skew_ms: 5_000,
            slippage_bps: 15.0,
            max_oracle_divergence_bps: 60.0,
            require_reference_oracle_for_entry: false,
            residual_policy: ResidualRecoveryPolicy::PreferReduceOnlySurvivingLeg,
            adl_delta_breaker: AdlDeltaBreakerConfig::default(),
            kalman_basis: None,
            funding_settlement: Default::default(),
            multi_oracle: None,
            latency_budget: Default::default(),
            spread_cost_entry_coeff: 0.0,
            primary_entry_fee_bps: 0.90,
            primary_exit_fee_bps: 0.90,
            hedge_entry_fee_bps: 0.0,
            hedge_exit_fee_bps: 0.0,
            fee_rebate_bps: 0.0,
            take_fraction: 1.0,
            session_bands: None,
            toxicity_guard: Default::default(),
        },
        constraints: BasisLegConstraints::default(),
        window,
        initial_capital_usd: 1_000.0,
        daily_loss_limit_pct: 0.05,
        primary_taker_fee_bps: 0.90,
        hedge_taker_fee_bps: 0.0,
        primary_maker_fee_bps: None,
        tape_session_regime: SessionRegime::OffHours,
        use_dynamic_session_regime: true,
        execution_latency: ReplayExecutionLatencyConfig {
            execution_mode: ReplayExecutionMode::SequentialBounded,
            sequential_first_leg: PairedLeg::Primary,
            enforce_roundtrip_fee_gate: true,
            drain_flatten_positions: true,
            ..ReplayExecutionLatencyConfig::default()
        },
        track02_extensions: None,
        slow_band: None,
        cross_stablecoin_fx: None,
    }
}

#[test]
fn empty_stream_symbol_shared_hedge_burst_blocks_sibling_in_both_kernels() {
    let window = ReplayWindowSpec {
        warmup_start_ms: 1_000,
        eval_start_ms: 2_000,
        eval_end_ms: 10_000,
        drain_end_ms: 11_000,
    };
    let frames_b = vec![
        flat_frame(1_000),
        entry_frame(3_200),
        flat_frame(3_210),
        exit_frame(3_400),
        flat_frame(3_410),
        entry_frame(4_000),
        flat_frame(4_010),
        exit_frame(4_200),
        flat_frame(4_210),
        flat_frame(10_000),
        flat_frame(11_000),
    ];
    for (label, trigger_at_ms, retry_after_ms) in [
        ("explicit trigger_at_ms > 0", 3_000_u64, Some(1_000_u64)),
        ("anchored trigger_at_ms == 0", 0_u64, Some(3_000_u64)),
    ] {
        let mut configs = vec![test_cfg(window); 2];
        configs[0]
            .execution_latency
            .synthetic_rate_limit_bursts
            .push(SyntheticRateLimitBurst {
                trigger_at_ms,
                leg: PairedLeg::Hedge,
                retry_after_ms,
            });
        let manifest = PortfolioReplayManifest {
            entries: ["A", "B"]
                .map(|symbol| PortfolioSymbolSpec {
                    symbol: symbol.into(),
                    venue_pair: "entropy-lighter".into(),
                    ..Default::default()
                })
                .into(),
            shared_hedge_budget: Some(ReplayLegBudgetConfig::SlidingWindow(OrderBudgetConfig {
                cooldown_ms_on_rate_limit: 100,
                max_consecutive_rate_limits_before_halt: 2,
                ..Default::default()
            })),
            ..Default::default()
        };
        let mut legacy_streams = vec![
            BasisTapeStream::VecFrames {
                frames: Vec::new().into_iter(),
            },
            BasisTapeStream::VecFrames {
                frames: frames_b.clone().into_iter(),
            },
        ];
        let mut same_streams = vec![
            BasisTapeStream::VecFrames {
                frames: Vec::new().into_iter(),
            },
            BasisTapeStream::VecFrames {
                frames: frames_b.clone().into_iter(),
            },
        ];
        let legacy =
            run::<EmptyTolerantKernel<ReplaySession>>(&manifest, &configs, &mut legacy_streams)
                .expect("legacy");
        let same = run::<EmptyTolerantKernel<same_kernel::SameKernelSession>>(
            &manifest,
            &configs,
            &mut same_streams,
        )
        .expect("same-kernel");
        assert_eq!(
            legacy.symbols[1].report.rate_limit_blocked_entries, 1,
            "{label}: legacy sibling B must be blocked"
        );
        assert_eq!(
            same.symbols[1].report.rate_limit_blocked_entries, 1,
            "{label}: same-kernel sibling B must be blocked"
        );
        assert_eq!(
            legacy.symbols[1].report.entries_filled, 1,
            "{label}: legacy sibling B must recover at 4_000"
        );
        assert_eq!(
            same.symbols[1].report.entries_filled, 1,
            "{label}: same-kernel sibling B must recover at 4_000"
        );
        assert_eq!(
            same.symbols[1].report.exits_filled, legacy.symbols[1].report.exits_filled,
            "{label}"
        );
    }
}

#[test]
fn same_kernel_trigger_rate_limit_skips_engine_budget_when_shared_hedge_budget_active() {
    let window = ReplayWindowSpec {
        warmup_start_ms: 1_000,
        eval_start_ms: 2_000,
        eval_end_ms: 70_000,
        drain_end_ms: 71_000,
    };
    let cfg = test_cfg(window);
    for (label, retry_after_ms, blocked_at, recovered_at) in [
        ("retry_after=Some(100)", Some(100_u64), 3_650_u64, 3_700_u64),
        ("retry_after=None", None, 63_599_u64, 63_600_u64),
    ] {
        let shared = Rc::new(RefCell::new(
            ReplayLegBudget::from_config(ReplayLegBudgetConfig::SlidingWindow(OrderBudgetConfig {
                cooldown_ms_on_rate_limit: 100,
                max_consecutive_rate_limits_before_halt: 5,
                ..Default::default()
            }))
            .expect("shared budget"),
        ));
        let mut session =
            same_kernel::SameKernelSession::new_with_budgets(&cfg, Some(shared.clone()), 0)
                .expect("same-kernel session");
        // Trigger 4 refusals (exceeding engine's default 3-halt threshold, below shared's 5).
        for i in 0..4_u64 {
            session.trigger_rate_limit(SyntheticRateLimitBurst {
                trigger_at_ms: 3_000 + i * 200,
                leg: PairedLeg::Hedge,
                retry_after_ms,
            });
        }
        assert!(
            !session.engine.budget().is_any_halted(),
            "{label}: internal engine budget must not be double-charged when shared_hedge_budget is active"
        );
        assert!(
            !session.admit_external_budget(blocked_at),
            "{label}: shared cooldown must block at {blocked_at}"
        );
        assert!(
            session.admit_external_budget(recovered_at),
            "{label}: shared cooldown must recover at {recovered_at}"
        );
    }
}
