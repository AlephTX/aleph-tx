//! Explicit operator exchange-agnostic `--portfolio-flatten-once` + fail-closed journal recovery
//! across ANY [`VenuePort`] combination (`Arcus`, `TradeXYZ`, `Entropy`, `BULK`, `Hyperliquid`).

use super::config::{PairPortfolioConfig, sanitize_id};
use super::telemetry::{PortfolioTelemetry, looks_like_rate_limit};
use super::{build_shm_ports, connect_live_port, load_env_files};
use crate::runtime::app_harness::ProcessLockGuard;
use crate::runtime::venue_port::{OrderTimeInForce, VenueOrderReq, VenueOrderStatus, VenuePort};
use crate::strategy::basis_core::quantize_step_qty;
use crate::strategy::pair_basis::{PairBasisConfig, PairBasisCoordinator, protective_unwind_price};
use aleph_domain::{Clock, JournalNs, SystemClock};
use aleph_exec::journal::{ExecutionJournal, ExecutionJournalRecord, ReconciledRecovery};
use anyhow::{Context, Result, bail, ensure};
use rust_decimal::Decimal;
use serde::Serialize;
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

const MIN_FLATTEN_SLIPPAGE_BPS: f64 = 30.0;
const VERIFY_POLL_ROUNDS: usize = 6;
const VERIFY_POLL_DELAY_MS: u64 = 300;

/// Reconcile every portfolio slot once per sweep while deduplicating failed venues so a single
/// transient 429 on a shared venue (e.g. `trade_xyz` across 38 slots) never amplifies into an
/// `N`-slot REST storm while unrelated healthy venues continue reconciling cleanly.
pub(super) async fn reconcile_portfolio_sweep<P: VenuePort, H: VenuePort>(
    coords: &mut [PairBasisCoordinator<P, H>],
    telemetry: &mut PortfolioTelemetry,
    rec_now: u64,
) -> (Option<String>, bool) {
    let mut rec_err = None;
    let mut rec_rate_limited = false;
    let mut failed_venues: BTreeSet<&'static str> = BTreeSet::new();
    for c in coords.iter_mut() {
        let (pv, hv) = (
            c.config().primary.venue.as_str(),
            c.config().hedge.venue.as_str(),
        );
        if failed_venues.contains(pv) || failed_venues.contains(hv) {
            continue;
        }
        match c.reconcile_from_venues(rec_now).await {
            Ok((p_acct, h_acct)) => {
                telemetry.record_venue_account(pv, &p_acct);
                telemetry.record_venue_account(hv, &h_acct);
                telemetry.record_venue_healthy(pv, rec_now);
                telemetry.record_venue_healthy(hv, rec_now);
            }
            Err(err) => {
                let detail = format!("{err:#}");
                let lower = detail.to_ascii_lowercase();
                rec_rate_limited |= looks_like_rate_limit(&lower);
                let _ = telemetry.record_pair_error(pv, hv, &detail, rec_now);
                let p_hit = lower.contains(pv) || lower.contains("primary");
                let h_hit = lower.contains(hv) || lower.contains("hedge");
                match (p_hit, h_hit) {
                    (true, false) => {
                        failed_venues.insert(pv);
                    }
                    (false, true) => {
                        failed_venues.insert(hv);
                    }
                    _ => {
                        failed_venues.insert(pv);
                        failed_venues.insert(hv);
                    }
                }
                if rec_err.is_none() {
                    rec_err = Some(format!("{}:{detail}", c.config().pair_id));
                }
            }
        }
    }
    (rec_err, rec_rate_limited)
}

/// Operator options for [`run_portfolio_flatten_once`] and [`run_portfolio_flatten_with_ports`].
#[derive(Debug, Clone)]
pub struct PairPortfolioFlattenOptions {
    pub env_files: Vec<String>,
    pub state_dir: PathBuf,
    pub confirm_live_canary: bool,
    pub reconcile_journal: bool,
    pub verify_rounds: usize,
    pub verify_delay_ms: u64,
}

impl Default for PairPortfolioFlattenOptions {
    fn default() -> Self {
        Self {
            env_files: Vec::new(),
            state_dir: PathBuf::from(".agent-state/pair_basis_portfolio"),
            confirm_live_canary: false,
            reconcile_journal: false,
            verify_rounds: VERIFY_POLL_ROUNDS,
            verify_delay_ms: VERIFY_POLL_DELAY_MS,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct FlattenLegReport {
    pub venue: String,
    pub market: String,
    pub canceled_open_orders: usize,
    pub initial_position: String,
    pub flatten_attempted: bool,
    pub order_status: Option<String>,
    pub filled_qty: String,
    pub final_position: String,
    pub final_open_orders: usize,
    pub verified_flat: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct FlattenSlotReport {
    pub pair_id: String,
    pub primary: FlattenLegReport,
    pub hedge: FlattenLegReport,
    pub verified_flat: bool,
    pub journal_reconciled: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct PortfolioFlattenReport {
    pub status: String,
    pub portfolio_id: String,
    pub pair_count: usize,
    pub all_verified_flat: bool,
    pub journals_reconciled: usize,
    pub slots: Vec<FlattenSlotReport>,
}

fn scan_dirty_journal_state(path: &Path) -> Result<Option<(u16, Vec<String>)>> {
    if !path.is_file() {
        return Ok(None);
    }
    let raw = fs::read_to_string(path)
        .with_context(|| format!("read dirty journal {}", path.display()))?;
    let mut max_epoch = 0_u16;
    let mut open_epoch: Option<u16> = None;
    let mut blocking_unverified: Option<u16> = None;
    let mut unresolved: BTreeSet<String> = BTreeSet::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let rec: ExecutionJournalRecord = serde_json::from_str(trimmed)
            .with_context(|| format!("parse journal record in {}", path.display()))?;
        match rec {
            ExecutionJournalRecord::SessionStart { session_epoch, .. } => {
                max_epoch = max_epoch.max(session_epoch);
                open_epoch = Some(session_epoch);
            }
            ExecutionJournalRecord::IntentPendingCreate { client_id, .. }
            | ExecutionJournalRecord::IntentAccepted202 { client_id, .. } => {
                unresolved.insert(client_id);
            }
            ExecutionJournalRecord::IntentCancelledLocally { client_id, .. }
            | ExecutionJournalRecord::IntentTerminal { client_id, .. } => {
                unresolved.remove(&client_id);
            }
            ExecutionJournalRecord::CleanShutdown { session_epoch, .. } => {
                if open_epoch == Some(session_epoch) {
                    open_epoch = None;
                }
            }
            ExecutionJournalRecord::ShutdownUnverified { session_epoch, .. } => {
                if open_epoch == Some(session_epoch) {
                    open_epoch = None;
                }
                blocking_unverified = Some(session_epoch);
            }
            ExecutionJournalRecord::RecoveryReconciled {
                recovered_epoch,
                resolved_client_ids,
                ..
            } => {
                for cid in resolved_client_ids {
                    unresolved.remove(&cid);
                }
                if blocking_unverified == Some(recovered_epoch) {
                    blocking_unverified = None;
                }
                if open_epoch == Some(recovered_epoch) {
                    open_epoch = None;
                }
            }
        }
    }
    let dirty_epoch = blocking_unverified
        .or(open_epoch)
        .or((!unresolved.is_empty()).then_some(max_epoch));
    Ok(dirty_epoch.map(|e| (e, unresolved.into_iter().collect())))
}

async fn flatten_single_leg<V: VenuePort>(
    port: &V,
    pair_id: &str,
    step_size: Decimal,
    dust_qty: Decimal,
    slippage_bps: f64,
    verify_rounds: usize,
    verify_delay_ms: u64,
) -> Result<FlattenLegReport> {
    let spec = port.spec();
    let canceled = port.cancel_all().await?;
    let now_ms = SystemClock.now_unix_ms();
    let init = port.fetch_account(now_ms).await?;
    ensure!(
        init.is_authoritative,
        "non-authoritative account on {}:{}",
        spec.venue,
        spec.market
    );
    let mut attempted = false;
    let mut order_status = None;
    let mut filled_qty = Decimal::ZERO;
    if init.position_qty.abs() > dust_qty {
        let qty = quantize_step_qty(init.position_qty.abs(), step_size)?;
        if qty > Decimal::ZERO {
            let book = port.fetch_book(now_ms).await?;
            let is_buy = init.position_qty < Decimal::ZERO;
            let limit_px =
                protective_unwind_price(&book, is_buy, slippage_bps.max(MIN_FLATTEN_SLIPPAGE_BPS))?;
            let cid = format!("pb-flat-{pair_id}-{}-{now_ms}", spec.venue.as_str());
            let res = port
                .submit_order(&VenueOrderReq {
                    client_order_id: cid,
                    is_buy,
                    qty,
                    limit_price: limit_px,
                    tif: OrderTimeInForce::Ioc,
                    reduce_only: true,
                })
                .await?;
            attempted = true;
            filled_qty = res.filled_qty;
            order_status = Some(format!("{:?}", res.status));
            // Never double-submit on UncertainTimeout or stale lag: fall directly into read-only polling.
            if res.status == VenueOrderStatus::UncertainTimeout {
                tracing::warn!(
                    pair_id,
                    venue = %spec.venue,
                    market = %spec.market,
                    "flatten order uncertain; switching strictly to read-only verification"
                );
            }
        }
    }

    let rounds = verify_rounds.max(1);
    let mut final_acct = init;
    let mut verified_flat = false;
    for round in 0..rounds {
        let _ = port.cancel_all().await;
        let check = port.fetch_account(SystemClock.now_unix_ms()).await?;
        let flat = check.is_authoritative
            && check.open_orders_count == 0
            && check.position_qty.abs() <= dust_qty;
        final_acct = check;
        if flat {
            verified_flat = true;
            break;
        }
        if round + 1 < rounds && verify_delay_ms > 0 {
            tokio::time::sleep(Duration::from_millis(verify_delay_ms)).await;
        }
    }
    Ok(FlattenLegReport {
        venue: spec.venue.as_str().to_owned(),
        market: spec.market.clone(),
        canceled_open_orders: canceled,
        initial_position: init.position_qty.to_string(),
        flatten_attempted: attempted,
        order_status,
        filled_qty: filled_qty.to_string(),
        final_position: final_acct.position_qty.to_string(),
        final_open_orders: final_acct.open_orders_count,
        verified_flat,
    })
}

/// Flatten and verify flat across arbitrary [`VenuePort`] slots, reconciling dirty journals ONLY
/// after EVERY slot proves authoritative zero open orders and zero position on BOTH venues.
pub async fn run_portfolio_flatten_with_ports<P: VenuePort, H: VenuePort>(
    portfolio_id: &str,
    slots: Vec<(PairBasisConfig, P, H)>,
    opts: &PairPortfolioFlattenOptions,
) -> Result<PortfolioFlattenReport> {
    let safe_portfolio = sanitize_id(portfolio_id)?;
    ensure!(
        opts.confirm_live_canary,
        "refusing --portfolio-flatten-once without --confirm-live-canary"
    );
    ensure!(!slots.is_empty(), "portfolio must have at least 1 slot");
    fs::create_dir_all(&opts.state_dir)
        .with_context(|| format!("creating state_dir {}", opts.state_dir.display()))?;
    let lock_path = opts.state_dir.join(format!("{safe_portfolio}.lock"));
    let _lock = ProcessLockGuard::acquire(&lock_path)?;

    let mut reports = Vec::with_capacity(slots.len());
    let mut slot_errors: Vec<String> = Vec::new();
    let mut all_verified_flat = true;
    for (cfg, p_port, h_port) in &slots {
        let constraints = match cfg.to_leg_constraints() {
            Ok(c) => c,
            Err(err) => {
                all_verified_flat = false;
                slot_errors.push(format!("constraints failed for {}: {err:#}", cfg.pair_id));
                continue;
            }
        };
        let primary_step = constraints.primary_step_size.max(p_port.spec().step_size);
        let hedge_step = constraints.hedge_step_size.max(h_port.spec().step_size);
        let dust_qty = primary_step.min(hedge_step) * Decimal::new(5, 1);
        let slip = cfg.orphan_unwind_slippage_bps.max(MIN_FLATTEN_SLIPPAGE_BPS);
        // A sibling may already have sent its reduce-only order when the other leg fails.
        // Keep the portfolio lock until both legs have completed verification or errored,
        // and continue flattening all remaining open slots before failing closed.
        let (primary, hedge) = tokio::join!(
            flatten_single_leg(
                p_port,
                &cfg.pair_id,
                primary_step,
                dust_qty,
                slip,
                opts.verify_rounds,
                opts.verify_delay_ms,
            ),
            flatten_single_leg(
                h_port,
                &cfg.pair_id,
                hedge_step,
                dust_qty,
                slip,
                opts.verify_rounds,
                opts.verify_delay_ms,
            ),
        );
        match (primary, hedge) {
            (Ok(p_rep), Ok(h_rep)) => {
                let slot_flat = p_rep.verified_flat && h_rep.verified_flat;
                all_verified_flat &= slot_flat;
                reports.push(FlattenSlotReport {
                    pair_id: cfg.pair_id.clone(),
                    primary: p_rep,
                    hedge: h_rep,
                    verified_flat: slot_flat,
                    journal_reconciled: false,
                });
            }
            (p_res, h_res) => {
                all_verified_flat = false;
                if let Err(err) = p_res {
                    slot_errors.push(format!(
                        "primary flatten failed for {}: {err:#}",
                        cfg.pair_id
                    ));
                }
                if let Err(err) = h_res {
                    slot_errors.push(format!("hedge flatten failed for {}: {err:#}", cfg.pair_id));
                }
            }
        }
    }
    if !slot_errors.is_empty() {
        bail!(
            "pair_basis portfolio {} flatten encountered slot errors (journals untouched): {}",
            safe_portfolio,
            slot_errors.join("; ")
        );
    }

    let mut journals_reconciled = 0_usize;
    if opts.reconcile_journal && all_verified_flat {
        let now_ns = JournalNs(SystemClock.now_unix_ms().saturating_mul(1_000_000));
        for (idx, (cfg, _, _)) in slots.iter().enumerate() {
            let safe_pair = sanitize_id(&cfg.pair_id)?;
            let jpath = opts.state_dir.join(format!("{safe_pair}.journal.jsonl"));
            if let Some((dirty_epoch, unresolved)) = scan_dirty_journal_state(&jpath)? {
                let proof = ReconciledRecovery {
                    recovered_epoch: dirty_epoch,
                    resolved_client_ids: unresolved,
                    venues: vec![
                        format!("{}:{}", cfg.primary.venue.as_str(), cfg.primary.market),
                        format!("{}:{}", cfg.hedge.venue.as_str(), cfg.hedge.market),
                    ],
                    evidence: format!(
                        "pair_basis portfolio_flatten_once verified_flat portfolio={safe_portfolio} pair={safe_pair}"
                    ),
                };
                ExecutionJournal::record_reconciled_recovery(&jpath, &proof, now_ns)?;
                reports[idx].journal_reconciled = true;
                journals_reconciled += 1;
            }
        }
    }

    let report = PortfolioFlattenReport {
        status: if all_verified_flat {
            "VERIFIED_FLAT".to_owned()
        } else {
            "FLATTEN_INCOMPLETE".to_owned()
        },
        portfolio_id: safe_portfolio,
        pair_count: reports.len(),
        all_verified_flat,
        journals_reconciled,
        slots: reports,
    };
    if !all_verified_flat {
        bail!(
            "pair_basis portfolio {} flatten incomplete (journals untouched): {}",
            report.portfolio_id,
            serde_json::to_string(&report).unwrap_or_default()
        );
    }
    Ok(report)
}

/// Connect live exchange-backed [`VenuePort`]s for a [`PairPortfolioConfig`] and run one-shot
/// fail-closed flatten + optional journal reconciliation.
pub async fn run_portfolio_flatten_once(
    cfg: &PairPortfolioConfig,
    opts: &PairPortfolioFlattenOptions,
) -> Result<PortfolioFlattenReport> {
    ensure!(
        opts.confirm_live_canary,
        "refusing --portfolio-flatten-once without --confirm-live-canary"
    );
    let expanded = cfg.expand_and_validate()?;
    let env_map = load_env_files(&opts.env_files)?;
    let mut connected = Vec::with_capacity(expanded.len());
    for (pcfg, _audit) in expanded {
        let (p_shm, h_shm) = build_shm_ports(&pcfg);
        let (p_port, h_port) = tokio::try_join!(
            connect_live_port(
                pcfg.primary.clone(),
                &env_map,
                p_shm,
                pcfg.max_book_age_ms,
                true
            ),
            connect_live_port(
                pcfg.hedge.clone(),
                &env_map,
                h_shm,
                pcfg.max_book_age_ms,
                true
            ),
        )?;
        connected.push((pcfg, p_port, h_port));
    }
    run_portfolio_flatten_with_ports(&cfg.portfolio_id, connected, opts).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::venue_port::adapters::{SimOrderOutcome, SimVenuePort};
    use crate::runtime::venue_port::{VenueKind, VenueMarketSpec};
    use crate::strategy::basis_core::NormalizedLegBook;
    use async_trait::async_trait;

    #[derive(Clone)]
    struct FaultyBookPort {
        inner: SimVenuePort,
        fail_book: bool,
    }

    #[async_trait]
    impl VenuePort for FaultyBookPort {
        fn spec(&self) -> &VenueMarketSpec {
            self.inner.spec()
        }
        async fn fetch_book(&self, now_ms: u64) -> Result<NormalizedLegBook> {
            if self.fail_book {
                bail!("slot0 book offline");
            }
            self.inner.fetch_book(now_ms).await
        }
        async fn fetch_account(
            &self,
            now_ms: u64,
        ) -> Result<crate::runtime::venue_port::VenueAccountState> {
            self.inner.fetch_account(now_ms).await
        }
        async fn submit_order(
            &self,
            req: &VenueOrderReq,
        ) -> Result<crate::runtime::venue_port::VenueOrderResult> {
            self.inner.submit_order(req).await
        }
        async fn cancel_all(&self) -> Result<usize> {
            self.inner.cancel_all().await
        }
    }

    #[tokio::test]
    async fn multi_slot_flatten_continues_remaining_slots_when_earlier_slot_errors() {
        let mk_spec = |v: VenueKind, m: &str| VenueMarketSpec {
            venue: v,
            market: m.to_owned(),
            asset_class: "equity".to_owned(),
            tier: "growth_mode".to_owned(),
            settlement_currency: Some("USDC".to_owned()),
            maker_fee_bps: 0.30,
            taker_fee_bps: 0.90,
            maker_delay_ms: 0,
            taker_delay_ms: 0,
            step_size: Decimal::new(1, 3),
            min_order_size: Decimal::new(1, 3),
            min_order_notional_usd: 10.0,
            shm_exchange_id: None,
            shm_symbol_id: None,
        };
        let mk_cfg = |id: &str, pm: &str, hm: &str| PairBasisConfig {
            pair_id: id.to_owned(),
            primary: mk_spec(VenueKind::TradeXyz, pm),
            hedge: mk_spec(VenueKind::Entropy, hm),
            entry_bp: 6.0,
            exit_bp: 0.0,
            max_entry_bp: 80.0,
            persist_ms: 0,
            post_trade_refresh_lock: false,
            clip_usd: 20.0,
            max_notional_usd: 40.0,
            max_order_usd: 20.0,
            max_total_notional_usd: 40.0,
            max_hold_ms: 3_600_000,
            max_book_age_ms: 5_000,
            max_venue_clock_skew_ms: 5_000,
            slippage_bps: 8.0,
            orphan_unwind_slippage_bps: 25.0,
            daily_loss_limit_pct: 0.05,
            first_leg_override: None,
            dual_taker_required: true,
            cross_stablecoin_max_depeg_bps: 30.0,
            cross_stablecoin_max_fx_age_ms: 60_000,
            dry_run: false,
            shm_bbo_path: None,
            shm_depth_path: None,
            leg1_edge_bounded_min_net_bps: None,
            passive_exit_wait_ms: 0,
            passive_exit_improve_inside_spread: false,
            passive_exit_cancel_edge_floor_bps: 0.5,
            passive_exit_ioc_bypass_edge_bp: None,
            orphan_unwind_cooldown_ms: 0,
            exit_taper_start_ms: None,
            exit_taper_floor_bp: None,
            timeout_exit_min_edge_bp: None,
            spread_cost_entry_coeff: 0.0,
            toxicity_guard: Default::default(),
        };
        let now = SystemClock.now_unix_ms();
        let b = NormalizedLegBook::from_l1(
            now,
            now,
            Decimal::from(100),
            Decimal::from(10),
            Decimal::new(10002, 2),
            Decimal::from(10),
        )
        .unwrap();
        let seed_port = |spec: VenueMarketSpec,
                         book: NormalizedLegBook,
                         is_buy: bool,
                         fail_book: bool| async move {
            let sim = SimVenuePort::new(spec, 100.0).unwrap();
            sim.set_book(book);
            sim.push_outcome(SimOrderOutcome::FillRatio(Decimal::ONE));
            let _ = sim
                .submit_order(&VenueOrderReq {
                    client_order_id: "seed".to_owned(),
                    is_buy,
                    qty: Decimal::new(2, 1),
                    limit_price: Decimal::from(100),
                    tif: OrderTimeInForce::Ioc,
                    reduce_only: false,
                })
                .await
                .unwrap();
            sim.push_outcome(SimOrderOutcome::FillRatio(Decimal::ONE));
            FaultyBookPort {
                inner: sim,
                fail_book,
            }
        };

        let c0 = mk_cfg("slot0_err", "xyz:MU", "io:MU");
        let c1 = mk_cfg("slot1_ok", "xyz:NVDA", "io:NVDA");
        let p0 = seed_port(c0.primary.clone(), b.clone(), true, true).await;
        let h0 = seed_port(c0.hedge.clone(), b.clone(), false, false).await;
        let p1 = seed_port(c1.primary.clone(), b.clone(), true, false).await;
        let h1 = seed_port(c1.hedge.clone(), b, false, false).await;

        let dir = std::env::temp_dir().join(format!("pb-multi-flat-{}", uuid::Uuid::new_v4()));
        let opts = PairPortfolioFlattenOptions {
            state_dir: dir.clone(),
            confirm_live_canary: true,
            reconcile_journal: true,
            verify_rounds: 1,
            verify_delay_ms: 0,
            ..Default::default()
        };
        let err = run_portfolio_flatten_with_ports(
            "multi_err",
            vec![(c0, p0, h0.clone()), (c1, p1.clone(), h1.clone())],
            &opts,
        )
        .await
        .expect_err("slot0 error must fail closed overall");
        assert!(err.to_string().contains("slot0 book offline"));
        // Slot 0's healthy hedge leg AND BOTH legs of Slot 1 MUST still have flattened cleanly!
        assert!(h0.fetch_account(now).await.unwrap().position_qty.is_zero());
        assert!(p1.fetch_account(now).await.unwrap().position_qty.is_zero());
        assert!(h1.fetch_account(now).await.unwrap().position_qty.is_zero());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
