use super::live_exec::estimate_leg_fee_usd;
use super::venues::{
    fetch_lighter_book_waf_aware, hl_validated_to_normalized, parse_networks,
    resolve_lighter_market_detail,
};
use super::{ShmBookFeed, append_is_record, build_http_client, check_kill_switch, load_config};
use crate::daily_loss::{DailyLossGuard, utc_day_now};
use crate::exchanges::hyperliquid::HyperliquidInfo;
use crate::exchanges::lighter::rest_guard::RestWafCircuitBreaker;
use crate::runtime::app_harness::{ShutdownLatch, lock_current_memory, pin_current_thread_core};
use crate::strategy::basis_core::{BasisMarketContext, NormalizedLegBook};
use crate::strategy::sequential_basis::{
    EntropyLighterConfig, SequentialAction, SequentialBasisEngine, SequentialBooksInput,
    SequentialLeg, SequentialLegConstraints, SequentialLegTerminalInput,
    validate_entropy_market_preflight,
};
use aleph_domain::Clock;
use anyhow::{Context, Result, ensure};
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Offline / shadow state wrapper exercising `SequentialBasisEngine` + `DailyLossGuard` + IS logging.
pub struct ShadowRunner {
    pub(crate) cfg: EntropyLighterConfig,
    pub(crate) engine: SequentialBasisEngine,
    pub(crate) daily_loss: DailyLossGuard,
    pub(crate) sim_fills: u64,
}

fn validate_shadow_execution(cfg: &EntropyLighterConfig) -> Result<()> {
    ensure!(
        !cfg.track02_extensions
            .is_some_and(|extensions| extensions.passive_leg1_enabled()),
        "passive Leg 1 requires basis-portfolio-replay; the shadow runner has no resting-order model"
    );
    Ok(())
}

impl ShadowRunner {
    pub fn new(
        cfg: EntropyLighterConfig,
        constraints: SequentialLegConstraints,
        entropy_asset_id: u32,
        daily_loss_path: Option<PathBuf>,
    ) -> Result<Self> {
        validate_shadow_execution(&cfg)?;
        let engine = SequentialBasisEngine::new(cfg.clone(), constraints, entropy_asset_id, 1)?;
        let daily_loss = DailyLossGuard::open(
            daily_loss_path,
            cfg.daily_loss_limit_pct,
            cfg.allocated_capital_usd,
            utc_day_now(),
        )?;
        Ok(Self {
            cfg,
            engine,
            daily_loss,
            sim_fills: 0,
        })
    }

    fn drive_orphan_unwind(
        &mut self,
        mut follow: SequentialAction,
        mut step_ts: u64,
        mut step_mono: u64,
        entropy_book: &NormalizedLegBook,
        lighter_book: &NormalizedLegBook,
    ) -> Result<()> {
        for _ in 0..=self.cfg.orphan_unwind.max_retries + 1 {
            let SequentialAction::DispatchOrphanUnwind {
                leg: uw_leg,
                client_id: uw_cid,
                is_buy: uw_buy,
                qty: uw_qty,
                limit_price: uw_px,
                reduce_only: uw_ro,
                time_in_force: uw_tif,
                ..
            } = follow
            else {
                break;
            };
            let book_uw = match uw_leg {
                SequentialLeg::Entropy => entropy_book,
                SequentialLeg::Lighter => lighter_book,
            };
            let touch_uw = if uw_buy {
                book_uw.ask_px
            } else {
                book_uw.bid_px
            };
            let fill_uw = if (uw_buy && uw_px >= touch_uw) || (!uw_buy && uw_px <= touch_uw) {
                uw_qty.min(if uw_buy {
                    book_uw.ask_sz
                } else {
                    book_uw.bid_sz
                })
            } else {
                Decimal::ZERO
            };
            if fill_uw > Decimal::ZERO {
                self.sim_fills += 1;
            }
            let fee_uw = estimate_leg_fee_usd(&self.cfg, uw_leg, uw_ro, uw_tif, fill_uw, touch_uw);
            follow = self
                .engine
                .on_orphan_unwind_terminal(SequentialLegTerminalInput {
                    now_ms: step_ts,
                    mono_ns: step_mono,
                    client_id: &uw_cid,
                    venue_order_id: Some("sim-uw"),
                    filled_qty: fill_uw,
                    avg_fill_px: touch_uw,
                    fee_usd: fee_uw,
                    status_label: if fill_uw > Decimal::ZERO {
                        "filled"
                    } else {
                        "canceled"
                    },
                    entropy_book,
                    lighter_book,
                    daily_loss: &self.daily_loss,
                })?;
            step_ts += self.cfg.orphan_unwind.unwind_delay_ms.max(5);
            step_mono += 5_000_000;
        }
        Ok(())
    }

    pub fn step_books(
        &mut self,
        now_ms: u64,
        mono_ns: u64,
        entropy_book: &NormalizedLegBook,
        lighter_book: &NormalizedLegBook,
        oracle_px: Option<Decimal>,
    ) -> Result<SequentialAction> {
        let action = self.engine.on_books_with_context(
            SequentialBooksInput {
                now_ms,
                mono_ns,
                entropy_book,
                lighter_book,
                daily_loss: &self.daily_loss,
                reference_oracle_px: oracle_px,
            },
            BasisMarketContext::default(),
        );
        match action.clone() {
            SequentialAction::DispatchLeg1 {
                leg,
                client_id,
                is_buy,
                qty,
                limit_price,
                ..
            } => {
                let book1 = match leg {
                    SequentialLeg::Entropy => entropy_book,
                    SequentialLeg::Lighter => lighter_book,
                };
                let touch1 = if is_buy { book1.ask_px } else { book1.bid_px };
                let avail1 = if is_buy { book1.ask_sz } else { book1.bid_sz };
                let fill1 =
                    if (is_buy && limit_price >= touch1) || (!is_buy && limit_price <= touch1) {
                        qty.min(avail1)
                    } else {
                        Decimal::ZERO
                    };
                let fee_rate1 = match leg {
                    SequentialLeg::Entropy => self.cfg.entropy_entry_fee_bps / 10_000.0,
                    SequentialLeg::Lighter => self.cfg.lighter_entry_fee_bps / 10_000.0,
                };
                let fee1_usd = (fill1 * touch1).to_f64().unwrap_or(0.0) * fee_rate1;
                let act2 = self.engine.on_leg1_terminal(SequentialLegTerminalInput {
                    now_ms: now_ms + 5,
                    mono_ns: mono_ns + 5_000_000,
                    client_id: &client_id,
                    venue_order_id: Some("sim-l1"),
                    filled_qty: fill1,
                    avg_fill_px: touch1,
                    fee_usd: fee1_usd,
                    status_label: if fill1 > Decimal::ZERO {
                        "filled"
                    } else {
                        "canceled"
                    },
                    entropy_book,
                    lighter_book,
                    daily_loss: &self.daily_loss,
                })?;
                if fill1 > Decimal::ZERO {
                    self.sim_fills += 1;
                }
                if let SequentialAction::DispatchLeg2 {
                    leg: leg2,
                    client_id: cid2,
                    is_buy: is_buy2,
                    qty: qty2,
                    limit_price: px2,
                    ..
                } = act2
                {
                    let book2 = match leg2 {
                        SequentialLeg::Entropy => entropy_book,
                        SequentialLeg::Lighter => lighter_book,
                    };
                    let touch2 = if is_buy2 { book2.ask_px } else { book2.bid_px };
                    let avail2 = if is_buy2 { book2.ask_sz } else { book2.bid_sz };
                    let fill2 = if (is_buy2 && px2 >= touch2) || (!is_buy2 && px2 <= touch2) {
                        qty2.min(avail2)
                    } else {
                        Decimal::ZERO
                    };
                    let fee_rate2 = match leg2 {
                        SequentialLeg::Entropy => self.cfg.entropy_exit_fee_bps / 10_000.0,
                        SequentialLeg::Lighter => self.cfg.lighter_exit_fee_bps / 10_000.0,
                    };
                    let fee2_usd = (fill2 * touch2).to_f64().unwrap_or(0.0) * fee_rate2;
                    if fill2 > Decimal::ZERO {
                        self.sim_fills += 1;
                    }
                    let uw_follow = self.engine.on_leg2_terminal(SequentialLegTerminalInput {
                        now_ms: now_ms + 10,
                        mono_ns: mono_ns + 10_000_000,
                        client_id: &cid2,
                        venue_order_id: Some("sim-l2"),
                        filled_qty: fill2,
                        avg_fill_px: touch2,
                        fee_usd: fee2_usd,
                        status_label: if fill2 > Decimal::ZERO {
                            "filled"
                        } else {
                            "canceled"
                        },
                        entropy_book,
                        lighter_book,
                        daily_loss: &self.daily_loss,
                    })?;
                    self.drive_orphan_unwind(
                        uw_follow,
                        now_ms + 15,
                        mono_ns + 15_000_000,
                        entropy_book,
                        lighter_book,
                    )?;
                }
            }
            act @ SequentialAction::DispatchOrphanUnwind { .. } => {
                self.drive_orphan_unwind(
                    act.clone(),
                    now_ms + 5,
                    mono_ns + 5_000_000,
                    entropy_book,
                    lighter_book,
                )?;
            }
            _ => {}
        }
        for rec in self.engine.drain_is_records() {
            append_is_record(self.cfg.is_telemetry_path.as_ref(), &rec);
        }
        Ok(action)
    }
}

/// Maximum number of samples retained per shadow diagnostic metric (32 KiB per tracker).
pub(crate) const MAX_SHADOW_SAMPLES: usize = 4_096;

/// Fixed-capacity reservoir tracker (Algorithm R) with exact observation count and exact max.
///
/// Guarantees O(1) memory upper bound (`<= capacity` floats) during indefinite `--duration-secs 0`
/// shadow sessions while preserving exact percentiles whenever `count <= capacity` and never
/// dropping an extreme peak from `max`.
#[derive(Debug, Clone)]
pub(crate) struct BoundedSampleStats {
    capacity: usize,
    samples: Vec<f64>,
    count: u64,
    exact_max: Option<f64>,
    rng_state: u64,
}

impl BoundedSampleStats {
    #[cfg(test)]
    pub(crate) fn new(capacity: usize) -> Self {
        Self::with_seed(capacity, 0xA1E9_7754_5EAD_0001)
    }

    pub(crate) fn with_seed(capacity: usize, seed: u64) -> Self {
        Self {
            capacity: capacity.max(1),
            samples: Vec::new(),
            count: 0,
            exact_max: None,
            rng_state: seed,
        }
    }

    #[inline]
    pub(crate) fn capacity(&self) -> usize {
        self.capacity
    }

    #[inline]
    pub(crate) fn count(&self) -> u64 {
        self.count
    }

    #[cfg(test)]
    pub(crate) fn retained_len(&self) -> usize {
        self.samples.len()
    }

    #[cfg(test)]
    pub(crate) fn retained_capacity(&self) -> usize {
        self.samples.capacity()
    }

    #[inline]
    fn next_u64(&mut self) -> u64 {
        self.rng_state = self.rng_state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.rng_state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    pub(crate) fn record(&mut self, value: f64) {
        if !value.is_finite() {
            return;
        }
        let value = if value == 0.0 { 0.0 } else { value };
        self.exact_max = Some(self.exact_max.map_or(value, |cur| cur.max(value)));
        self.count = self.count.saturating_add(1);
        if self.samples.len() < self.capacity {
            if self.samples.len() == self.samples.capacity() {
                let remaining = self.capacity - self.samples.len();
                let grow = self.samples.len().max(64).min(remaining);
                self.samples.reserve_exact(grow);
            }
            self.samples.push(value);
        } else {
            // Unbiased Lemire multiply-high in [0, count) without division.
            let idx = ((u128::from(self.next_u64()) * u128::from(self.count)) >> 64) as u64;
            if let Ok(slot) = usize::try_from(idx)
                && slot < self.capacity
            {
                self.samples[slot] = value;
            }
        }
    }

    pub(crate) fn into_percentiles(mut self) -> (Option<f64>, Option<f64>, Option<f64>) {
        if self.samples.is_empty() {
            return (None, None, None);
        }
        self.samples.sort_by(f64::total_cmp);
        let len = self.samples.len();
        let idx50 = (len * 50).saturating_sub(1) / 100;
        let idx95 = (len * 95).saturating_sub(1) / 100;
        (
            self.samples.get(idx50).copied(),
            self.samples.get(idx95).copied(),
            self.exact_max,
        )
    }
}

/// Bounded per-session diagnostics separating SHM and REST poll counts & latencies.
#[derive(Debug, Clone)]
pub(crate) struct ShadowDiagnostics {
    pub(crate) polls: u64,
    pub(crate) shm_polls: u64,
    pub(crate) rest_polls: u64,
    pub(crate) fetch_errs: u64,
    pub(crate) fetch_rtt_ms: BoundedSampleStats,
    pub(crate) shm_fetch_rtt_ms: BoundedSampleStats,
    pub(crate) rest_fetch_rtt_ms: BoundedSampleStats,
    pub(crate) primary_age_ms: BoundedSampleStats,
    pub(crate) hedge_age_ms: BoundedSampleStats,
    pub(crate) combined_spread_bps: BoundedSampleStats,
    pub(crate) max_abs_basis_bps: f64,
    pub(crate) hold_reasons: BTreeMap<&'static str, u64>,
}

impl ShadowDiagnostics {
    pub(crate) fn with_capacity(capacity: usize) -> Self {
        Self {
            polls: 0,
            shm_polls: 0,
            rest_polls: 0,
            fetch_errs: 0,
            fetch_rtt_ms: BoundedSampleStats::with_seed(capacity, 0xA1E9_7754_5EAD_0001),
            shm_fetch_rtt_ms: BoundedSampleStats::with_seed(capacity, 0xA1E9_7754_5EAD_0002),
            rest_fetch_rtt_ms: BoundedSampleStats::with_seed(capacity, 0xA1E9_7754_5EAD_0003),
            primary_age_ms: BoundedSampleStats::with_seed(capacity, 0xA1E9_7754_5EAD_0004),
            hedge_age_ms: BoundedSampleStats::with_seed(capacity, 0xA1E9_7754_5EAD_0005),
            combined_spread_bps: BoundedSampleStats::with_seed(capacity, 0xA1E9_7754_5EAD_0006),
            max_abs_basis_bps: 0.0,
            hold_reasons: BTreeMap::new(),
        }
    }

    pub(crate) fn record_poll_source(&mut self, used_shm: bool) {
        self.polls = self.polls.saturating_add(1);
        if used_shm {
            self.shm_polls = self.shm_polls.saturating_add(1);
        } else {
            self.rest_polls = self.rest_polls.saturating_add(1);
        }
    }

    pub(crate) fn record_fetch_ok(
        &mut self,
        used_shm: bool,
        elapsed_ms: f64,
        primary_age_ms: f64,
        hedge_age_ms: f64,
        combined_spread_bps: Option<f64>,
        raw_basis_bps: Option<f64>,
    ) {
        self.fetch_rtt_ms.record(elapsed_ms);
        if used_shm {
            self.shm_fetch_rtt_ms.record(elapsed_ms);
        } else {
            self.rest_fetch_rtt_ms.record(elapsed_ms);
        }
        self.primary_age_ms.record(primary_age_ms);
        self.hedge_age_ms.record(hedge_age_ms);
        if let Some(cspread) = combined_spread_bps {
            self.combined_spread_bps.record(cspread);
        }
        if let Some(basis) = raw_basis_bps
            && basis.is_finite()
        {
            self.max_abs_basis_bps = self.max_abs_basis_bps.max(basis);
        }
    }

    pub(crate) fn record_fetch_err(&mut self) {
        self.fetch_errs = self.fetch_errs.saturating_add(1);
    }

    pub(crate) fn record_hold(&mut self, reason: &'static str) {
        *self.hold_reasons.entry(reason).or_insert(0) += 1;
    }

    pub(crate) fn into_summary_json(
        self,
        symbol: &str,
        lighter_market_id: i64,
        sim_fills: u64,
        counters: Value,
        kill_switch_triggered: bool,
    ) -> Value {
        let sample_cap = self.fetch_rtt_ms.capacity();
        let shm_rtt_count = self.shm_fetch_rtt_ms.count();
        let rest_rtt_count = self.rest_fetch_rtt_ms.count();
        let (rtt_p50, rtt_p95, rtt_max) = self.fetch_rtt_ms.into_percentiles();
        let (shm_p50, shm_p95, shm_max) = self.shm_fetch_rtt_ms.into_percentiles();
        let (rest_p50, rest_p95, rest_max) = self.rest_fetch_rtt_ms.into_percentiles();
        let (p_age_p50, p_age_p95, p_age_max) = self.primary_age_ms.into_percentiles();
        let (h_age_p50, h_age_p95, h_age_max) = self.hedge_age_ms.into_percentiles();
        let (sp_p50, sp_p95, sp_max) = self.combined_spread_bps.into_percentiles();
        json!({
            "mode": "shadow_summary",
            "symbol": symbol,
            "lighter_market_id": lighter_market_id,
            "polls": self.polls,
            "shm_polls": self.shm_polls,
            "rest_polls": self.rest_polls,
            "fetch_errors": self.fetch_errs,
            "sim_fills": sim_fills,
            "counters": counters,
            "sample_cap": sample_cap,
            "fetch_rtt_ms": {"p50": rtt_p50, "p95": rtt_p95, "max": rtt_max},
            "shm_fetch_rtt_ms": {"count": shm_rtt_count, "p50": shm_p50, "p95": shm_p95, "max": shm_max},
            "rest_fetch_rtt_ms": {"count": rest_rtt_count, "p50": rest_p50, "p95": rest_p95, "max": rest_max},
            "primary_age_ms": {"p50": p_age_p50, "p95": p_age_p95, "max": p_age_max},
            "hedge_age_ms": {"p50": h_age_p50, "p95": h_age_p95, "max": h_age_max},
            "combined_spread_bps": {"p50": sp_p50, "p95": sp_p95, "max": sp_max},
            "max_abs_basis_bps": self.max_abs_basis_bps,
            "hold_reasons": self.hold_reasons,
            "kill_switch_triggered": kill_switch_triggered,
        })
    }
}

pub async fn run_shadow<C: Clock>(
    config_path: &Path,
    duration_secs: u64,
    _env: Option<&Path>,
    telemetry_out: Option<&Path>,
    clock: &C,
) -> Result<()> {
    let pin_core = std::env::var("ALEPH_PIN_CORE")
        .ok()
        .and_then(|v| v.parse::<usize>().ok());
    if let Err(err) = pin_current_thread_core(pin_core) {
        tracing::warn!(error = %err, "core affinity pinning skipped in shadow runner");
    }
    if let Err(err) = lock_current_memory() {
        tracing::warn!(error = %err, "mlockall(MCL_CURRENT) skipped in shadow runner");
    }

    let cfg = load_config(config_path)?;
    validate_shadow_execution(&cfg)?;
    let (hl_net, lighter_domain) = parse_networks(&cfg.network)?;
    let hl_info = HyperliquidInfo::new(hl_net)?;
    let http = build_http_client()?;
    let waf_breaker = RestWafCircuitBreaker::new();

    let (hl_markets, lighter_detail) = tokio::try_join!(
        hl_info.perpetual_markets(Some(&cfg.hl_dex)),
        resolve_lighter_market_detail(
            &http,
            lighter_domain.rest_url(),
            &cfg,
            Some(&waf_breaker),
            clock.now_unix_ms()
        ),
    )?;
    let hl_market = hl_markets
        .into_iter()
        .find(|m| m.asset.name == cfg.hl_coin)
        .with_context(|| format!("unknown Entropy market {}", cfg.hl_coin))?;
    validate_entropy_market_preflight(&hl_market, &cfg)?;

    let constraints = SequentialLegConstraints::from_markets(
        &hl_market.asset,
        lighter_detail.size_decimals,
        lighter_detail.price_decimals,
    )?;
    let shadow_dl = cfg.daily_loss_state_path.with_extension("shadow.json");
    let mut runner = ShadowRunner::new(
        cfg.clone(),
        constraints,
        hl_market.asset_id,
        Some(shadow_dl),
    )?;
    runner.engine.update_entropy_market_policy(Some(&hl_market));

    let mut shm_feed = ShmBookFeed::open_required(&cfg).unwrap_or(None);
    let started_mono_ns = clock.now_monotonic_ns().0;
    let deadline_ns = (duration_secs > 0)
        .then(|| u64::try_from(Duration::from_secs(duration_secs).as_nanos()).unwrap_or(u64::MAX));
    let latch = ShutdownLatch::new();
    let _sig_task = latch.install_signal_handlers()?;

    let mut diag = ShadowDiagnostics::with_capacity(MAX_SHADOW_SAMPLES);
    let mut kill_switch_triggered = false;

    while !latch.is_triggered() {
        if let Some(ks_path) = check_kill_switch(cfg.kill_switch_path.as_deref()) {
            kill_switch_triggered = true;
            println!(
                "{}",
                json!({
                    "mode": "shadow",
                    "event": "kill_switch_triggered",
                    "path": ks_path.display().to_string(),
                })
            );
            break;
        }
        let fetch_t0_ns = clock.now_monotonic_ns().0;
        let poll_now_ms = clock.now_unix_ms();
        let poll_mono_ns = fetch_t0_ns.saturating_sub(started_mono_ns);
        let books_opt = shm_feed
            .as_mut()
            .and_then(|f| f.read_books(&cfg, poll_now_ms));
        let used_shm = books_opt.is_some();
        let (e_book_res, l_book_res) = if let Some((eb, lb)) = books_opt {
            (Ok(eb), Ok(lb))
        } else {
            let (hl_res, lt_res) = tokio::join!(
                async {
                    let b = hl_info.l2_book(&cfg.hl_coin).await?;
                    Ok::<_, anyhow::Error>(hl_validated_to_normalized(&b, clock.now_unix_ms()))
                },
                fetch_lighter_book_waf_aware(
                    &http,
                    lighter_domain.rest_url(),
                    cfg.lighter_market_id,
                    Some(&waf_breaker),
                    poll_now_ms,
                    clock,
                ),
            );
            (hl_res, lt_res)
        };
        let elapsed_ms =
            clock.now_monotonic_ns().0.saturating_sub(fetch_t0_ns) as f64 / 1_000_000.0;
        diag.record_poll_source(used_shm);
        if let (Ok(e_book), Ok(l_book)) = (e_book_res, l_book_res) {
            let (mut eval_now_ms, eval_mono_ns) = if used_shm {
                (poll_now_ms, poll_mono_ns)
            } else {
                (
                    clock.now_unix_ms(),
                    clock.now_monotonic_ns().0.saturating_sub(started_mono_ns),
                )
            };
            if !used_shm
                && e_book.receipt_ms.saturating_sub(eval_now_ms) <= 5
                && l_book.receipt_ms.saturating_sub(eval_now_ms) <= 5
            {
                eval_now_ms = eval_now_ms.max(e_book.receipt_ms).max(l_book.receipt_ms);
            }
            let (cspread_opt, raw_basis_opt) = if let (Some(eb), Some(ea), Some(lb), Some(la)) = (
                e_book.bid_px.to_f64(),
                e_book.ask_px.to_f64(),
                l_book.bid_px.to_f64(),
                l_book.ask_px.to_f64(),
            ) && eb > 0.0
                && lb > 0.0
            {
                let em = 0.5 * (eb + ea);
                let lm = 0.5 * (lb + la);
                let cspread = (((ea - eb) / em + (la - lb) / lm) * 1e4).max(0.0);
                let raw_pos = (lb / ea - 1.0) * 1e4;
                let raw_neg = (eb / la - 1.0) * 1e4;
                (Some(cspread), Some(raw_pos.max(raw_neg)))
            } else {
                (None, None)
            };
            diag.record_fetch_ok(
                used_shm,
                elapsed_ms,
                eval_now_ms.saturating_sub(e_book.receipt_ms) as f64,
                eval_now_ms.saturating_sub(l_book.receipt_ms) as f64,
                cspread_opt,
                raw_basis_opt,
            );
            let act = runner.step_books(
                eval_now_ms,
                eval_mono_ns,
                &e_book,
                &l_book,
                Some(hl_market.oracle_price),
            )?;
            if let SequentialAction::Hold { reason } = &act {
                diag.record_hold(reason);
            }
            if diag.polls == 1
                || !matches!(
                    act,
                    SequentialAction::Hold {
                        reason: "below_entry_threshold"
                    }
                )
            {
                println!(
                    "{}",
                    json!({
                        "mode": "shadow",
                        "poll": diag.polls,
                        "ms": eval_now_ms,
                        "used_shm": used_shm,
                        "fetch_ms": (elapsed_ms * 100.0).round() / 100.0,
                        "sim_fills": runner.sim_fills,
                        "action": format!("{act:?}"),
                    })
                );
            }
        } else {
            diag.record_fetch_err();
        }
        if deadline_ns
            .is_some_and(|d| clock.now_monotonic_ns().0.saturating_sub(started_mono_ns) >= d)
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(cfg.poll_interval_ms)).await;
    }

    let summary = diag.into_summary_json(
        &cfg.hl_coin,
        cfg.lighter_market_id,
        runner.sim_fills,
        json!(runner.engine.counters),
        kill_switch_triggered,
    );
    if let Some(out_path) = telemetry_out {
        if let Some(parent) = out_path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)?;
        }
        fs::write(out_path, serde_json::to_string_pretty(&summary)? + "\n")?;
    }
    println!("{summary}");
    Ok(())
}

#[cfg(test)]
#[path = "shadow_tests.rs"]
mod shadow_tests;
