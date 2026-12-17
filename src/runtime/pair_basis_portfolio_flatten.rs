//! Single-pair and portfolio flatten with fail-closed journal recovery
//! across ANY [`VenuePort`] combination (`Arcus`, `TradeXYZ`, `Entropy`, `BULK`, `Hyperliquid`).

use super::config::{PairPortfolioConfig, sanitize_id};
use super::recovery::{self, Attempt, Prior, Proof};
use super::telemetry::{PortfolioTelemetry, looks_like_rate_limit};
use super::{connect_live_pair, load_env_files};
use crate::runtime::venue_port::{
    OrderTimeInForce, VenueAccountState, VenueOrderReq, VenuePort, verification_error,
};
use crate::strategy::basis_core::quantize_step_qty;
use crate::strategy::pair_basis::{OrderIdentityScope, dispatch::submit_journaled};
use crate::strategy::pair_basis::{PairBasisConfig, PairBasisCoordinator, protective_unwind_price};
use aleph_domain::{Clock, SystemClock};
use anyhow::{Context, Result, ensure};
use rust_decimal::Decimal;
use serde::Serialize;
use std::collections::BTreeSet;
use std::fs;
use std::path::PathBuf;
use std::time::{Duration, Instant};

const MIN_FLATTEN_SLIPPAGE_BPS: f64 = 30.0;
const VERIFY_POLL_ROUNDS: usize = 6;
const VERIFY_POLL_DELAY_MS: u64 = 300;

/// Reconcile every portfolio slot once per sweep while deduplicating failed venues so a single
/// transient 429 on a shared venue (e.g. `trade_xyz` across 38 slots) never amplifies into an
/// `N`-slot REST storm while unrelated healthy venues continue reconciling cleanly.
#[cfg(test)]
pub(super) async fn reconcile_portfolio_sweep<P: VenuePort, H: VenuePort>(
    coords: &mut [PairBasisCoordinator<P, H>],
    telemetry: &mut PortfolioTelemetry,
    rec_now: u64,
) -> (Option<String>, bool) {
    let (err, rl, _) = reconcile_portfolio_sweep_sampled(coords, telemetry, || rec_now).await;
    (err, rl)
}

/// Live-clock reconcile sweep returning `(first_err, rate_limited, urgent_imbalance)`.
/// Breaks immediately once any slot confirms an unplanned residual so the priority tick loop
/// dispatches `EmergencyReduceLeg` before remaining slots consume the `200 ms` ADL SLA.
pub(super) async fn reconcile_portfolio_sweep_sampled<
    P: VenuePort,
    H: VenuePort,
    F: FnMut() -> u64,
>(
    coords: &mut [PairBasisCoordinator<P, H>],
    telemetry: &mut PortfolioTelemetry,
    mut sample_now: F,
) -> (Option<String>, bool, bool) {
    let mut rec_err = None;
    let mut rec_rate_limited = false;
    let mut urgent_imbalance = false;
    let mut failed_venues: BTreeSet<&'static str> = BTreeSet::new();
    for c in coords.iter_mut() {
        let (pv, hv) = (
            c.config().primary.venue.as_str(),
            c.config().hedge.venue.as_str(),
        );
        if failed_venues.contains(pv) || failed_venues.contains(hv) {
            continue;
        }
        match c.reconcile_from_venues_sampled(&mut sample_now).await {
            Ok((p_acct, h_acct)) => {
                let slot_now = sample_now();
                telemetry.record_venue_account(pv, &p_acct);
                telemetry.record_venue_account(hv, &h_acct);
                telemetry.record_venue_healthy(pv, slot_now);
                telemetry.record_venue_healthy(hv, slot_now);
                if c.core().unplanned_residual_since_ms().is_some() {
                    urgent_imbalance = true;
                    break;
                }
            }
            Err(err) => {
                let slot_now = sample_now();
                let detail = format!("{err:#}");
                let lower = detail.to_ascii_lowercase();
                rec_rate_limited |= looks_like_rate_limit(&lower);
                let _ = telemetry.record_pair_error(pv, hv, &detail, slot_now);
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
    (rec_err, rec_rate_limited, urgent_imbalance)
}

/// Operator options for [`run_portfolio_flatten_once`] and [`run_portfolio_flatten_with_ports`].
#[derive(Debug, Clone)]
pub struct PairPortfolioFlattenOptions {
    pub env_files: Vec<String>,
    pub state_dir: PathBuf,
    pub confirm_live_canary: bool,
    pub reconcile_journal: bool,
    pub attestation: Option<(BTreeSet<String>, String)>,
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
            attestation: None,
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
    pub manual_attestations: usize,
    pub pending_journals: usize,
    pub slots: Vec<FlattenSlotReport>,
}

async fn reduce_leg(
    port: &dyn VenuePort,
    canceled: usize,
    init: VenueAccountState,
    order: Option<(&Attempt, usize)>,
    step_size: Decimal,
    slippage_bps: f64,
) -> Result<FlattenLegReport> {
    let spec = port.spec();
    ensure!(
        init.is_authoritative && init.open_orders_count == 0,
        "initial scoped cancel unverified"
    );
    let mut status = None;
    let mut filled = Decimal::ZERO;
    if !init.position_qty.is_zero() {
        let qty = quantize_step_qty(init.position_qty.abs(), step_size)?;
        ensure!(
            qty > Decimal::ZERO,
            "{} nonzero residual below reduction step",
            spec.venue
        );
        let (attempt, index) =
            order.context("pending recovery requires verification before another reduction")?;
        let now = SystemClock.now_unix_ms();
        let book = port.fetch_book(now).await?;
        let is_buy = init.position_qty < Decimal::ZERO;
        let req = VenueOrderReq {
            client_order_id: attempt.ids[index].clone(),
            is_buy,
            qty,
            limit_price: protective_unwind_price(
                &book,
                is_buy,
                slippage_bps.max(MIN_FLATTEN_SLIPPAGE_BPS),
            )?,
            tif: OrderTimeInForce::Ioc,
            reduce_only: true,
        };
        let result = submit_journaled(port, &req, SystemClock.now_unix_ms(), |record| {
            attempt.append(record)
        })
        .await?;
        status = Some(format!("{:?}", result.status));
        filled = result.filled_qty;
    }
    Ok(FlattenLegReport {
        venue: spec.venue.as_str().to_owned(),
        market: spec.market.clone(),
        canceled_open_orders: canceled,
        initial_position: init.position_qty.to_string(),
        flatten_attempted: status.is_some(),
        order_status: status,
        filled_qty: filled.to_string(),
        final_position: init.position_qty.to_string(),
        final_open_orders: init.open_orders_count,
        verified_flat: false,
    })
}

fn verify_leg(report: &mut FlattenLegReport, snap: VenueAccountState) {
    report.final_position = snap.position_qty.to_string();
    report.final_open_orders = snap.open_orders_count;
    report.verified_flat =
        snap.is_authoritative && snap.open_orders_count == 0 && snap.position_qty.is_zero();
}

fn check_attestation(opts: &PairPortfolioFlattenOptions, prior: &[[Prior; 2]]) -> Result<()> {
    if let Some((ids, ticket)) = &opts.attestation {
        ensure!(
            opts.reconcile_journal
                && opts.verify_rounds >= 2
                && (1..=64).contains(&ticket.len())
                && ticket
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"_-.".contains(&b)),
            "manual attestation requires reconciliation, two verification rounds and a ticket ID"
        );
        ensure!(!ids.is_empty(), "empty attestation selection");
        for id in ids {
            let mut candidates = prior
                .iter()
                .flatten()
                .filter_map(|p| p.scan.unresolved.get(id));
            let item = candidates.next().context("unknown attestation ID")?;
            ensure!(
                candidates.next().is_none() && item.order_id.is_none() && !item.conflicting,
                "attestation requires a unique unresolved intent without an order ID"
            );
        }
    }
    Ok(())
}

/// All market-scoped cancels precede the read barrier. All IOC submissions
/// precede the first verification round. No venue writes occur in verification.
pub async fn run_portfolio_flatten_with_ports<P: VenuePort, H: VenuePort>(
    portfolio_id: &str,
    slots: Vec<(PairBasisConfig, P, H)>,
    opts: &PairPortfolioFlattenOptions,
) -> Result<PortfolioFlattenReport> {
    run_scoped_flatten(Some(portfolio_id), slots, opts).await
}

pub(super) async fn run_scoped_flatten<P: VenuePort, H: VenuePort>(
    portfolio_id: Option<&str>,
    slots: Vec<(PairBasisConfig, P, H)>,
    opts: &PairPortfolioFlattenOptions,
) -> Result<PortfolioFlattenReport> {
    ensure!(
        opts.confirm_live_canary,
        "refusing flatten without --confirm-live-canary"
    );
    ensure!(!slots.is_empty(), "portfolio must have at least 1 slot");
    let (safe_portfolio, scope) = match portfolio_id {
        Some(id) => (sanitize_id(id)?, OrderIdentityScope::portfolio(id)),
        None => {
            ensure!(
                slots.len() == 1 && !slots[0].0.dry_run,
                "single recovery needs one live pair"
            );
            (
                sanitize_id(&slots[0].0.pair_id)?,
                OrderIdentityScope::single(),
            )
        }
    };
    scope.check_slots(slots.iter().map(|s| &s.0))?;
    let ids = slots
        .iter()
        .map(|s| sanitize_id(&s.0.pair_id))
        .collect::<Result<Vec<_>>>()?;
    fs::create_dir_all(&opts.state_dir)?;
    let _locks = super::lock_journals(
        &opts.state_dir,
        &safe_portfolio,
        ids.iter().map(String::as_str),
    )?;
    recovery::check_directory(&opts.state_dir, &ids)?;
    let mut prior = Vec::new();
    let mut sizing = Vec::new();
    let mut prepared = Vec::new();
    for ((cfg, p, h), id) in slots.iter().zip(&ids) {
        let constraints = cfg.to_leg_constraints()?;
        let ps = constraints.primary_step_size.max(p.spec().step_size);
        let hs = constraints.hedge_step_size.max(h.spec().step_size);
        sizing.push((ps, hs));
        for (spec, port) in [(&cfg.primary, p.spec()), (&cfg.hedge, h.spec())] {
            ensure!(
                spec.venue == port.venue && spec.market == port.market,
                "flatten port does not match configured market"
            );
        }
        let main = Prior::inspect(opts.state_dir.join(format!("{id}.journal.jsonl")), false)?;
        let emergency = Prior::inspect(
            opts.state_dir.join(format!("{id}.flatten.journal.jsonl")),
            true,
        )?;
        let venue = scope.namespace(cfg).session_venue([p, h]);
        main.check_scope(cfg, scope, &venue)?;
        emergency.check_scope(cfg, scope, &venue)?;
        // Validate once before any cancellation. Never allocate an epoch for a pure check.
        prepared.push(
            if emergency.scan.dirty_epoch.is_none() && opts.attestation.is_none() {
                Some(Attempt::prepare(
                    emergency.path.clone(),
                    &cfg.pair_id,
                    scope.namespace(cfg),
                    [p, h],
                )?)
            } else {
                None
            },
        );
        prior.push([main, emergency]);
    }
    check_attestation(opts, &prior)?;
    let cancel_fence = Instant::now();
    let mut cancels = Vec::new();
    for (_, p, h) in &slots {
        let now = SystemClock.now_unix_ms();
        cancels.push(tokio::join!(
            p.cancel_all_since(now, cancel_fence),
            h.cancel_all_since(now, cancel_fence)
        ));
    }
    let initial_fence = Instant::now();
    ensure!(
        initial_fence > cancel_fence,
        "post-cancel clock did not advance"
    );
    let mut initial = Vec::new();
    for ((_, p, h), (pc, hc)) in slots.iter().zip(cancels) {
        let now = SystemClock.now_unix_ms();
        let (pa, ha) = tokio::join!(
            p.fetch_account_since(now, initial_fence),
            h.fetch_account_since(now, initial_fence)
        );
        initial.push((
            pc.and_then(|c| {
                pa.map(|a| (c, a))
                    .map_err(|err| anyhow::Error::msg(verification_error(&err)))
            }),
            hc.and_then(|c| {
                ha.map(|a| (c, a))
                    .map_err(|err| anyhow::Error::msg(verification_error(&err)))
            }),
        ));
    }
    let mut reports = Vec::new();
    let mut errors = Vec::new();
    let mut attempts = Vec::new();
    let mut pending = Vec::new();
    for (idx, (((cfg, p, h), (pa, ha)), [main, old])) in
        slots.iter().zip(initial).zip(prior).enumerate()
    {
        let (ps, hs) = sizing[idx];
        let path = old.path.clone();
        let namespace = scope.namespace(cfg);
        let residual = [pa.as_ref().ok(), ha.as_ref().ok()]
            .into_iter()
            .flatten()
            .any(|(_, a)| a.is_authoritative && !a.position_qty.is_zero());
        let both_checked = [&pa, &ha].iter().all(|r| {
            r.as_ref()
                .is_ok_and(|(_, a)| a.is_authoritative && a.open_orders_count == 0)
        });
        let mut attempt = prepared[idx].take();
        if old.scan.dirty_epoch.is_some() {
            if residual && both_checked && opts.reconcile_journal && opts.attestation.is_none() {
                // A previous attempt can be complete while the position is not flat.
                // Close only that attempt, never the main journal, before another epoch.
                let proof = old.collect(cfg, scope, [p, h], opts, 0).await;
                match proof
                    .and_then(Proof::commit)
                    .and_then(|()| Attempt::prepare(path, &cfg.pair_id, namespace, [p, h]))
                {
                    Ok(next) => attempt = Some(next),
                    Err(err) => errors.push(format!("previous attempt {}: {err:#}", cfg.pair_id)),
                }
            } else {
                pending.push((idx, old));
            }
        }
        if main.scan.dirty_epoch.is_some() {
            pending.push((idx, main));
        }
        let slip = cfg.orphan_unwind_slippage_bps;
        let (a, b) = tokio::join!(
            async {
                let (c, acct) = pa?;
                reduce_leg(p, c, acct, attempt.as_ref().map(|a| (a, 0)), ps, slip).await
            },
            async {
                let (c, acct) = ha?;
                reduce_leg(h, c, acct, attempt.as_ref().map(|a| (a, 1)), hs, slip).await
            }
        );
        attempts.push(attempt);
        match (a, b) {
            (Ok(primary), Ok(hedge)) => reports.push(Some(FlattenSlotReport {
                pair_id: cfg.pair_id.clone(),
                primary,
                hedge,
                verified_flat: false,
                journal_reconciled: false,
            })),
            (a, b) => {
                for err in [a.err(), b.err()].into_iter().flatten() {
                    errors.push(format!("{}: {err:#}", cfg.pair_id));
                }
                reports.push(None);
            }
        }
    }
    if opts.attestation.is_some() {
        ensure!(
            errors.is_empty(),
            "attestation precheck failed: {}",
            errors.join("; ")
        );
        // Only wait once all scoped cancellations succeeded and every leg was
        // observed flat. Neither of the required proof rounds may predate this wait.
        tokio::time::sleep(Duration::from_secs(60)).await;
    }
    let mut consecutive = 0;
    let required = if opts.attestation.is_some() { 2 } else { 1 };
    let mut fence = initial_fence;
    let rounds = opts.verify_rounds.max(1);
    for round in 0..rounds {
        if round > 0 {
            tokio::time::sleep(Duration::from_millis(opts.verify_delay_ms)).await;
        }
        let next = Instant::now();
        ensure!(next > fence, "verification clock did not advance");
        fence = next;
        let mut flat = true;
        for (idx, (_, p, h)) in slots.iter().enumerate() {
            let Some(r) = &mut reports[idx] else { continue };
            let now = SystemClock.now_unix_ms();
            let (pa, ha) = tokio::join!(
                p.fetch_account_since(now, fence),
                h.fetch_account_since(now, fence)
            );
            match (pa, ha) {
                (Ok(a), Ok(b)) => {
                    let (ps, hs) = sizing[idx];
                    for (leg, snap, step) in [(&mut r.primary, a, ps), (&mut r.hedge, b, hs)] {
                        if round + 1 == rounds
                            && snap.is_authoritative
                            && !snap.position_qty.is_zero()
                            && snap.position_qty.abs() < step
                        {
                            errors.push(format!(
                                "{} {} nonzero residual below reduction step",
                                r.pair_id, leg.venue
                            ));
                        }
                        verify_leg(leg, snap);
                    }
                    r.verified_flat = r.primary.verified_flat && r.hedge.verified_flat;
                }
                (pa, ha) => {
                    r.verified_flat = false;
                    for err in [pa.err(), ha.err()].into_iter().flatten() {
                        let message = format!("{}: {}", r.pair_id, verification_error(&err));
                        if !errors.contains(&message) {
                            errors.push(message);
                        }
                    }
                }
            }
            flat &= r.verified_flat;
        }
        if flat {
            consecutive += 1;
        } else {
            consecutive = 0;
        }
        if consecutive >= required {
            break;
        }
    }
    for (attempt, report) in attempts.iter().zip(&reports) {
        if let Some(a) = attempt
            && let Err(e) = a.finish(report.as_ref().is_some_and(|r| r.verified_flat))
        {
            errors.push(e.to_string());
        }
    }
    ensure!(
        errors.is_empty(),
        "pair_basis portfolio {} flatten encountered slot errors: {}",
        safe_portfolio,
        errors.join("; ")
    );
    ensure!(
        consecutive >= required,
        "pair_basis portfolio {} flatten incomplete",
        safe_portfolio
    );
    let mut reports = reports.into_iter().flatten().collect::<Vec<_>>();
    let pending_count = pending.len();
    let mut reconciled = 0;
    let mut attested = 0;
    if opts.reconcile_journal {
        let mut proofs = Vec::new();
        for (idx, old) in pending {
            let (cfg, p, h) = &slots[idx];
            let main = !old.emergency;
            let proof = old.collect(cfg, scope, [p, h], opts, consecutive).await?;
            attested += proof.attested;
            proofs.push((idx, main, proof));
        }
        ensure!(
            attested == opts.attestation.as_ref().map_or(0, |(ids, _)| ids.len()),
            "operator attestation did not match an eligible outcome"
        );
        for (idx, main, proof) in proofs {
            proof.commit()?;
            if main {
                reports[idx].journal_reconciled = true;
                reconciled += 1;
            }
        }
    }
    if opts.reconcile_journal || pending_count == 0 {
        recovery::check_directory(&opts.state_dir, &[])?;
    }
    Ok(PortfolioFlattenReport {
        status: if opts.reconcile_journal || pending_count == 0 {
            "VERIFIED_FLAT"
        } else {
            "FLAT_RECONCILIATION_REQUIRED"
        }
        .to_owned(),
        portfolio_id: safe_portfolio,
        pair_count: reports.len(),
        all_verified_flat: true,
        journals_reconciled: reconciled,
        slots: reports,
        manual_attestations: attested,
        pending_journals: if opts.reconcile_journal {
            0
        } else {
            pending_count
        },
    })
}
/// Connect live exchange-backed [`VenuePort`]s for a [`PairPortfolioConfig`] and run one-shot
/// fail-closed flatten + optional journal reconciliation.
pub async fn run_portfolio_flatten_once(
    cfg: &PairPortfolioConfig,
    opts: &PairPortfolioFlattenOptions,
) -> Result<PortfolioFlattenReport> {
    let configs = cfg.expand_and_validate()?.into_iter().map(|(cfg, _)| cfg);
    connect_and_flatten(Some(&cfg.portfolio_id), configs, opts).await
}

/// Recover only a bound single-pair session using its original account and markets.
pub async fn run_single_flatten_once(
    cfg: &PairBasisConfig,
    opts: &PairPortfolioFlattenOptions,
) -> Result<PortfolioFlattenReport> {
    ensure!(
        !cfg.dry_run,
        "single recovery refuses a dry-run configuration"
    );
    cfg.validate()?;
    sanitize_id(&cfg.pair_id)?;
    connect_and_flatten(None, std::iter::once(cfg.clone()), opts).await
}

async fn connect_and_flatten(
    portfolio_id: Option<&str>,
    configs: impl ExactSizeIterator<Item = PairBasisConfig>,
    opts: &PairPortfolioFlattenOptions,
) -> Result<PortfolioFlattenReport> {
    ensure!(
        opts.confirm_live_canary,
        "refusing flatten without --confirm-live-canary"
    );
    crate::runtime::pair_basis_locks::check_live_state_dir(&opts.state_dir)?;
    let env_map = load_env_files(&opts.env_files)?;
    let mut connected = Vec::with_capacity(configs.len());
    for pcfg in configs {
        let (p_port, h_port) = connect_live_pair(&pcfg, &env_map, true).await?;
        connected.push((pcfg, p_port, h_port));
    }
    let _accounts =
        crate::runtime::pair_basis_locks::lock_live(connected.iter().flat_map(|(_, p, h)| [p, h]))?;
    run_scoped_flatten(portfolio_id, connected, opts).await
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
            ensure!(!self.fail_book, "slot0 book offline");
            self.inner.fetch_book(now_ms).await
        }
        async fn fetch_account(&self, now_ms: u64) -> Result<VenueAccountState> {
            let mut account = self.inner.fetch_account(now_ms).await?;
            if self.spec().market == "xyz:NVDA" && self.inner.account_queries() == 2 {
                account.position_qty = Decimal::new(2, 1);
            }
            Ok(account)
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
            verify_rounds: 3,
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
        assert_eq!(
            p1.inner.account_queries(),
            3,
            "initial read plus two rounds"
        );
        assert!(
            aleph_exec::ExecutionJournal::check_clean_restart(
                &dir.join("slot1_ok.flatten.journal.jsonl")
            )
            .is_ok()
        );
        assert!(
            aleph_exec::ExecutionJournal::check_clean_restart(
                &dir.join("slot0_err.flatten.journal.jsonl")
            )
            .is_err()
        );
        assert!(h0.fetch_account(now).await.unwrap().position_qty.is_zero());
        assert!(p1.fetch_account(now).await.unwrap().position_qty.is_zero());
        assert!(h1.fetch_account(now).await.unwrap().position_qty.is_zero());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
