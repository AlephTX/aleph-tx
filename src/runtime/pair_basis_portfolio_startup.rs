//! No slot is eligible to dispatch until every SessionStart has been synced.

use super::config::shm_config;
use super::*;
use crate::runtime::app_harness::ProcessLockGuard;
use crate::runtime::venue_port::VenueAccountState;
use crate::runtime::venue_port::adapters::{HybridBookPort, SharedShmFeedHandle, ShmBookPort};
use crate::runtime::venue_port::live::{
    LiveVenuePort, connect_live_port, load_env_files, validate_live_ports_hl_safety,
};
use crate::strategy::basis_core::NormalizedLegBook;
use aleph_exec::ExecutionJournalRecord;
use aleph_exec::journal::ExecutionJournal;
use std::{collections::BTreeMap, path::Path};

pub(crate) fn build_shm_ports(cfg: &PairBasisConfig) -> (Option<ShmBookPort>, Option<ShmBookPort>) {
    let Some(shm_cfg) = shm_config(cfg) else {
        return (None, None);
    };
    let (p_ex, h_ex) = (shm_cfg.primary_exchange_id, shm_cfg.hedge_exchange_id);
    let Ok(Some(feed)) = SharedShmFeedHandle::open(&shm_cfg) else {
        return (None, None);
    };
    let p = ShmBookPort::from_shared_feed(cfg.primary.clone(), p_ex, feed.clone())
        .ok()
        .map(|s| s.with_freshness(cfg.max_book_age_ms, cfg.max_venue_clock_skew_ms));
    let h = ShmBookPort::from_shared_feed(cfg.hedge.clone(), h_ex, feed)
        .ok()
        .map(|s| s.with_freshness(cfg.max_book_age_ms, cfg.max_venue_clock_skew_ms));
    (p, h)
}

/// Build SHM-first + public-REST fallback book ports using the single shared SHM initializer.
pub(crate) fn build_hybrid_book_ports(
    cfg: &PairBasisConfig,
) -> Result<(HybridBookPort, HybridBookPort)> {
    let (p_shm, h_shm) = build_shm_ports(cfg);
    let p_port = HybridBookPort::new(cfg.primary.clone(), p_shm, cfg.max_book_age_ms)?;
    let h_port = HybridBookPort::new(cfg.hedge.clone(), h_shm, cfg.max_book_age_ms)?;
    Ok((p_port, h_port))
}

pub(crate) async fn connect_live_pair(
    cfg: &PairBasisConfig,
    env: &std::collections::BTreeMap<String, String>,
    require_signer: bool,
) -> Result<(LiveVenuePort, LiveVenuePort)> {
    let (p, h) = build_shm_ports(cfg);
    let age = cfg.max_book_age_ms;
    tokio::try_join!(
        connect_live_port(cfg.primary.clone(), env, p, age, require_signer),
        connect_live_port(cfg.hedge.clone(), env, h, age, require_signer),
    )
}

/// Main and emergency journals share the pair name across portfolios, even
/// with different accounts. Hold the single-pair lock for each slot as well.
pub(crate) fn lock_journals<'a>(
    root: &std::path::Path,
    route: &str,
    pairs: impl Iterator<Item = &'a str>,
) -> Result<Vec<ProcessLockGuard>> {
    let mut ids = std::collections::BTreeSet::from([sanitize_id(route)?]);
    for pair in pairs {
        ids.insert(sanitize_id(pair)?);
    }
    ids.into_iter()
        .map(|id| {
            let path = root.join(format!("{id}.lock"));
            ensure!(!path.is_symlink(), "symlinked pair lock");
            ProcessLockGuard::acquire(path)
        })
        .collect()
}

/// Fetch a book for non-hot-path control operations (`--portfolio-preflight`,
/// `--portfolio-flatten-once`), pacing cleanly past local `RestBookFallbackGuard` rate-budget
/// throttles without ever bypassing real endpoint outage cooldowns (5xx / 429).
pub(super) async fn fetch_book_paced<V: VenuePort + ?Sized>(port: &V) -> Result<NormalizedLegBook> {
    crate::runtime::venue_port::live::fetch_book_paced_with_clock(port, || {
        SystemClock.now_unix_ms()
    })
    .await
}

pub(super) async fn flat_accounts<P: VenuePort, H: VenuePort>(
    cfg: &PairBasisConfig,
    primary: &P,
    hedge: &H,
    fence: Instant,
) -> Result<(VenueAccountState, VenueAccountState)> {
    let now_ms = SystemClock.now_unix_ms();
    let (p, h) = tokio::try_join!(
        primary.fetch_account_since(now_ms, fence),
        hedge.fetch_account_since(now_ms, fence)
    )
    .with_context(|| format!("initial account preflight failed for {}", cfg.pair_id))?;
    ensure!(
        p.is_authoritative && h.is_authoritative,
        "non-authoritative startup account for {}",
        cfg.pair_id
    );
    ensure!(
        p.open_orders_count == 0 && h.open_orders_count == 0,
        "refusing startup with open orders on {}",
        cfg.pair_id
    );
    ensure!(
        p.position_qty.is_zero() && h.position_qty.is_zero(),
        "refusing non-flat startup on {}",
        cfg.pair_id
    );
    let equity = p.equity_usd + h.equity_usd;
    ensure!(
        equity.is_finite()
            && equity > 0.0
            && p.available_margin_usd.is_finite()
            && h.available_margin_usd.is_finite(),
        "invalid initial equity or margin for {}",
        cfg.pair_id
    );
    Ok((p, h))
}

/// Build all portfolio slot coordinators, attach crash-durable cash-guard state, verify
/// journal account/market bindings, and clear persisted intra-window reserves only once every
/// slot passes startup checks.
pub(super) fn build_portfolio_coordinators<P: VenuePort, H: VenuePort>(
    ready: Vec<(
        PairBasisConfig,
        P,
        H,
        VenueAccountState,
        VenueAccountState,
        std::path::PathBuf,
    )>,
    state_dir: &Path,
    history: &StartupHistory,
    telemetry: &telemetry::PortfolioTelemetry,
    today: i32,
    scope: OrderIdentityScope<'_>,
) -> Result<Vec<PairBasisCoordinator<P, H>>> {
    let mut cash_paths = Vec::with_capacity(ready.len());
    for (cfg, _, _, _, _, _) in &ready {
        let safe_pair = sanitize_id(&cfg.pair_id)?;
        let cash_guard_path = state_dir.join(format!("{safe_pair}.cash_guard.json"));
        PairBasisCoordinator::<P, H>::check_cash_guard_startup(&cash_guard_path, today)?;
        cash_paths.push(cash_guard_path);
    }
    let mut coords = Vec::with_capacity(ready.len());
    for (cfg, primary, hedge, p, h, journal_path) in ready {
        let journal = ExecutionJournal::open_and_check_restart(&journal_path)?;
        coords.push(PairBasisCoordinator::new_for_portfolio(
            cfg,
            primary,
            hedge,
            p.equity_usd + h.equity_usd,
            today,
            Some(journal),
            scope,
        )?);
    }
    for coord in &coords {
        history.check_venue(coord.config(), &coord.session_venue())?;
    }
    for (coord, cash_guard_path) in coords.iter_mut().zip(cash_paths) {
        coord.attach_cash_guard_path(cash_guard_path, today)?;
    }
    telemetry.clear_reconciled_unpriced_reserves(&mut coords);
    Ok(coords)
}

pub(super) async fn start_sessions<P: VenuePort, H: VenuePort>(
    coords: &mut [PairBasisCoordinator<P, H>],
    shutdown: &ShutdownLatch,
    drain: &ShutdownLatch,
) -> Result<()> {
    commit_sessions(coords, shutdown, drain, |_, journal, record| {
        journal.append(record)
    })
    .await
}

async fn commit_sessions<P: VenuePort, H: VenuePort>(
    coords: &mut [PairBasisCoordinator<P, H>],
    shutdown: &ShutdownLatch,
    drain: &ShutdownLatch,
    mut append: impl FnMut(usize, &mut ExecutionJournal, &ExecutionJournalRecord) -> Result<()>,
) -> Result<()> {
    for (index, coord) in coords.iter_mut().enumerate() {
        let venue = coord.session_venue();
        let result = coord.undispatched_journal().and_then(|(cfg, journal)| {
            ensure!(
                !shutdown.is_triggered() && !drain.is_triggered(),
                "stop signal during portfolio startup"
            );
            let start = ExecutionJournalRecord::SessionStart {
                session_epoch: journal.session_epoch(),
                venue,
                track: OrderIdentityScope::PORTFOLIO_TRACK.to_owned(),
                symbol: cfg.pair_id.clone(),
                journal_ns: JournalNs(SystemClock.now_unix_ns()),
                context: None,
            };
            append(index, journal, &start)
        });
        let Err(err) = result else { continue };

        // Only the successful prefix is known to be durable. The failed write
        // may have reached disk, so never append to it or truncate any bytes.
        let mut blocked = Vec::new();
        let failed_at = Instant::now();
        for (prior, slot) in coords[..index].iter_mut().enumerate() {
            // verify_clean_shutdown also cancels orders. There is no authority
            // to trade or cancel while aborting a never-dispatched session.
            let result = flat_accounts(
                slot.config(),
                slot.primary_port(),
                slot.hedge_port(),
                failed_at,
            )
            .await
            .and_then(|_| slot.undispatched_journal())
            .and_then(|(_, journal)| {
                let end = ExecutionJournalRecord::CleanShutdown {
                    session_epoch: journal.session_epoch(),
                    journal_ns: JournalNs(SystemClock.now_unix_ns()),
                };
                append(prior, journal, &end)
            });
            if result.is_err() {
                blocked.push(prior + 1);
            }
        }
        let failed_slot = index + 1;
        tracing::warn!(failed_slot, ?blocked, "startup_aborted_before_dispatch");
        return Err(err.context(format!(
            "startup_aborted_before_dispatch at slot {failed_slot}; unverified earlier slots {blocked:?}"
        )));
    }
    Ok(())
}

/// Check the entire state root without creating files or allocating a session.
pub fn check_pair_state_dir(root: &std::path::Path) -> Result<()> {
    recovery::check_directory(root, &[])
}

/// With the original config, require positive evidence for every legacy slot.
/// A fresh installation may start empty, but it cannot pass this upgrade check.
pub fn verify_legacy_cutover(cfg: &PairPortfolioConfig, root: &std::path::Path) -> Result<usize> {
    let slots = cfg.expand_and_validate()?;
    Ok(read_history(
        root,
        OrderIdentityScope::portfolio(&cfg.portfolio_id),
        slots.iter().map(|s| &s.0),
        true,
    )?
    .legacy_slots)
}

/// Check the local inventory before making any preflight network request.
/// Compare the stored fingerprints to the effective accounts once connected.
#[must_use]
pub(crate) struct StartupHistory {
    bindings: BTreeMap<String, String>,
    legacy_slots: usize,
}

impl StartupHistory {
    pub(crate) fn check_venue(&self, cfg: &PairBasisConfig, expected: &str) -> Result<()> {
        if let Some(venue) = self.bindings.get(&cfg.pair_id) {
            ensure!(
                venue == expected,
                "journal account or market mismatch for {}",
                cfg.pair_id
            );
        }
        Ok(())
    }
}

pub(crate) fn read_history<'a>(
    root: &Path,
    scope: OrderIdentityScope<'_>,
    slots: impl Iterator<Item = &'a PairBasisConfig>,
    require_legacy: bool,
) -> Result<StartupHistory> {
    use recovery::{Binding, Prior};
    let mut configured = BTreeMap::new();
    for cfg in slots {
        ensure!(
            configured.insert(sanitize_id(&cfg.pair_id)?, cfg).is_none(),
            "duplicate journal name"
        );
    }
    let expected = configured.len();
    let mut legacy = 0;
    let mut bound_main = 0;
    let mut bindings = BTreeMap::new();
    // Count from disk as well as the config. Deleting a slot in TOML must
    // never shrink the evidence required for an in-place legacy upgrade.
    for base in recovery::journal_bases(root)? {
        let pair = base.strip_suffix(".flatten");
        let path = root.join(format!("{base}.journal.jsonl"));
        let scan = crate::runtime::RecoveryJournal::inspect_clean_restart(&path)?;
        let Some(cfg) = configured.get(pair.unwrap_or(&base)) else {
            if pair.is_none()
                && scope.main_track() == OrderIdentityScope::PORTFOLIO_TRACK
                && let Some(ExecutionJournalRecord::SessionStart { venue, track, .. }) =
                    scan.last_session
            {
                ensure!(
                    track != scope.main_track() || (!require_legacy && venue.contains("@v1-")),
                    "portfolio slot omitted, verify the original config and state directory"
                );
            }
            continue;
        };
        let emergency = pair.is_some();
        let prior = Prior {
            path,
            scan,
            emergency,
        };
        match prior.binding(cfg, scope)? {
            Binding::Absent => {}
            Binding::Legacy => legacy += 1,
            Binding::Bound(venue) => {
                bound_main += usize::from(!emergency);
                let previous = bindings.insert(cfg.pair_id.clone(), venue.to_owned());
                ensure!(
                    previous.is_none_or(|v| v == venue),
                    "main and flatten journals disagree on account or market"
                );
            }
        }
    }
    ensure!(
        if require_legacy {
            legacy == expected && expected > 0 && bindings.is_empty()
        } else {
            legacy == 0 || legacy + bound_main == expected
        },
        "incomplete legacy cutover ({legacy}/{expected} clean legacy slots), verify the original config and state directory"
    );
    Ok(StartupHistory {
        bindings,
        legacy_slots: legacy,
    })
}

const PREFLIGHT_ACCOUNT_MAX_AGE_MS: u64 = 15_000;

pub(super) fn preflight_account_snapshot_fresh(age_ms: u64) -> bool {
    age_ms <= PREFLIGHT_ACCOUNT_MAX_AGE_MS
}

/// Live preflight across all slots in a [`PairPortfolioConfig`] (read-only).
pub async fn run_portfolio_preflight(
    cfg: &PairPortfolioConfig,
    env_files: &[String],
    state_dir: Option<&Path>,
) -> Result<serde_json::Value> {
    let expanded = cfg.expand_and_validate()?;
    let scope = OrderIdentityScope::portfolio(&cfg.portfolio_id);
    let history = state_dir
        .map(|root| read_history(root, scope, expanded.iter().map(|s| &s.0), false))
        .transpose()?;
    let env_map = load_env_files(env_files)?;
    let mut rows = Vec::with_capacity(expanded.len());
    let mut venue_equities = std::collections::BTreeMap::new();
    let mut connected_ports = Vec::with_capacity(expanded.len());
    let mut all_ready = true;
    // Phase 1: connect all pairs and check journal/HL safety before reading accounts so
    // the 1.5s account snapshot cache is not expired mid-connect across 38 slots.
    for (pcfg, audit) in expanded {
        let (p_port, h_port) = connect_live_pair(&pcfg, &env_map, false).await?;
        if let Some(history) = &history {
            history.check_venue(
                &pcfg,
                &scope.namespace(&pcfg).session_venue([&p_port, &h_port]),
            )?;
        }
        connected_ports.push((pcfg, audit, p_port, h_port));
    }
    let port_refs: Vec<_> = connected_ports
        .iter()
        .flat_map(|(pcfg, _, p, h)| [(&pcfg.primary, p), (&pcfg.hedge, h)])
        .collect();
    validate_live_ports_hl_safety(&port_refs)?;
    // Run paced HL entry-leverage verification BEFORE account snapshots so long
    // pacing waits (e.g. 26+ isolated HIP-3 markets) never age the flat-proof snapshot.
    let leverage_error = crate::runtime::venue_port::live::validate_hl_entry_leverage(&port_refs)
        .await
        .err()
        .map(|_| "HL entry leverage unverified");
    // Phase 2a: book reads (SHM fast-path or paced REST fallback) before final account proof.
    let mut books = Vec::with_capacity(connected_ports.len());
    for (_, _, p_port, h_port) in &connected_ports {
        let (p_book, h_book) =
            tokio::try_join!(fetch_book_paced(p_port), fetch_book_paced(h_port))?;
        books.push((p_book, h_book));
    }
    // Phase 2b: tight account-only read pass AFTER leverage/book pacing so flat-proof
    // snapshots remain fresh and share one 1.5s DEX/Arcus TTL cache across 38 slots.
    let account_fence = Instant::now();
    let mut accounts = Vec::with_capacity(connected_ports.len());
    for (_, _, p_port, h_port) in &connected_ports {
        let slot_now = SystemClock.now_unix_ms();
        let (p_acct, h_acct) = tokio::try_join!(
            p_port.fetch_account_since(slot_now, account_fence),
            h_port.fetch_account_since(slot_now, account_fence)
        )?;
        accounts.push((p_acct, h_acct));
    }
    let account_snapshot_age_ms =
        u64::try_from(account_fence.elapsed().as_millis()).unwrap_or(u64::MAX);
    let account_snapshot_fresh = preflight_account_snapshot_fresh(account_snapshot_age_ms);
    for (((pcfg, audit, p_port, h_port), (p_book, h_book)), (p_acct, h_acct)) in
        connected_ports.iter().zip(books).zip(accounts)
    {
        venue_equities.insert(
            pcfg.primary.venue.as_str(),
            serde_json::json!({
                "equity_usd": p_acct.equity_usd,
                "available_margin_usd": p_acct.available_margin_usd,
                "max_notional_usd": p_acct.equity_usd * cfg.max_venue_leverage,
            }),
        );
        venue_equities.insert(
            pcfg.hedge.venue.as_str(),
            serde_json::json!({
                "equity_usd": h_acct.equity_usd,
                "available_margin_usd": h_acct.available_margin_usd,
                "max_notional_usd": h_acct.equity_usd * cfg.max_venue_leverage,
            }),
        );
        let p_mid =
            rust_decimal::prelude::ToPrimitive::to_f64(&p_book.mid_px_upper()).unwrap_or(0.0);
        let h_mid =
            rust_decimal::prelude::ToPrimitive::to_f64(&h_book.mid_px_upper()).unwrap_or(0.0);
        let hydrate_preflight_spec = |port: &dyn VenuePort| {
            let mut sp = port.spec().clone();
            if let Some(auth_step) = port
                .authoritative_step_size()
                .filter(|s| *s > Decimal::ZERO)
            {
                sp.step_size = auth_step;
            }
            if let Some(auth_min) = port
                .authoritative_min_order_size()
                .filter(|s| *s > Decimal::ZERO)
            {
                sp.min_order_size = auth_min;
            }
            sp.min_order_size = sp.min_order_size.max(sp.step_size);
            sp
        };
        let p_spec = hydrate_preflight_spec(p_port);
        let h_spec = hydrate_preflight_spec(h_port);
        let clip_quant_err = check_slot_clip_quantization_with_slippage(
            pcfg.clip_usd,
            p_mid,
            h_mid,
            pcfg.max_effective_slippage_bps(),
            &p_spec,
            &h_spec,
        );
        let ready = p_port.has_signer()
            && h_port.has_signer()
            && p_acct.open_orders_count == 0
            && h_acct.open_orders_count == 0
            && p_acct.position_qty.is_zero()
            && h_acct.position_qty.is_zero()
            && clip_quant_err.is_none();
        all_ready &= ready;
        rows.push(serde_json::json!({
            "pair_id": pcfg.pair_id,
            "primary": format!("{}:{}", pcfg.primary.venue, pcfg.primary.market),
            "hedge": format!("{}:{}", pcfg.hedge.venue, pcfg.hedge.market),
            "rt_taker_fee_bps": audit.roundtrip_taker_fee_bps,
            "primary_step_size": p_spec.step_size.to_string(),
            "hedge_step_size": h_spec.step_size.to_string(),
            "primary_equity_usd": p_acct.equity_usd,
            "hedge_equity_usd": h_acct.equity_usd,
            "primary_pos": p_acct.position_qty.to_string(),
            "hedge_pos": h_acct.position_qty.to_string(),
            "primary_bid": p_book.bid_px.to_string(),
            "primary_ask": p_book.ask_px.to_string(),
            "hedge_bid": h_book.bid_px.to_string(),
            "hedge_ask": h_book.ask_px.to_string(),
            "clip_quantization_ok": clip_quant_err.is_none(),
            "clip_quantization_error": clip_quant_err,
            "ready": ready,
        }));
    }
    all_ready &= leverage_error.is_none() && account_snapshot_fresh;
    Ok(serde_json::json!({
        "hl_entry_leverage_error": leverage_error,
        "account_snapshot_age_ms": account_snapshot_age_ms,
        "account_snapshot_max_age_ms": PREFLIGHT_ACCOUNT_MAX_AGE_MS,
        "account_snapshot_fresh": account_snapshot_fresh,
        "preflight": if all_ready { "OK" } else { "NOT_READY" },
        "portfolio_id": cfg.portfolio_id,
        "pair_count": rows.len(),
        "portfolio_max_notional_usd": cfg.portfolio_max_notional_usd,
        "max_open_pairs": cfg.max_open_pairs,
        "max_open_slots_per_venue": cfg.max_open_slots_per_venue,
        "max_venue_margin_util": cfg.max_venue_margin_util,
        "max_venue_leverage": cfg.max_venue_leverage,
        "venue_equities": venue_equities,
        "ready_for_live_execution": all_ready,
        "pairs": rows,
    }))
}

/// Verify `clip_usd` quantizes onto the shared step grid above BOTH legs' venue minimums
/// evaluated at each leg's own live mid price (fails closed on invalid inputs or Decimal overflow).
#[cfg(test)]
pub(crate) fn check_slot_clip_quantization(
    clip_usd: f64,
    p_mid_usd: f64,
    h_mid_usd: f64,
    primary: &crate::runtime::venue_port::VenueMarketSpec,
    hedge: &crate::runtime::venue_port::VenueMarketSpec,
) -> Option<String> {
    check_slot_clip_quantization_with_slippage(clip_usd, p_mid_usd, h_mid_usd, 0.0, primary, hedge)
}

/// Slippage-aware preflight check matching `BasisCoreEngine`'s worst-case entry sizing:
/// caps quantity using `max(p_mid, h_mid) * (1 + max_slippage_bps / 10_000)` and verifies
/// each leg's worst-case sell limit `q * mid * (1 - max_slippage_bps / 10_000)` still clears
/// `min_order_notional_usd`.
pub(crate) fn check_slot_clip_quantization_with_slippage(
    clip_usd: f64,
    p_mid_usd: f64,
    h_mid_usd: f64,
    max_slippage_bps: f64,
    primary: &crate::runtime::venue_port::VenueMarketSpec,
    hedge: &crate::runtime::venue_port::VenueMarketSpec,
) -> Option<String> {
    if !clip_usd.is_finite()
        || clip_usd <= 0.0
        || !p_mid_usd.is_finite()
        || p_mid_usd <= 0.0
        || !h_mid_usd.is_finite()
        || h_mid_usd <= 0.0
        || !max_slippage_bps.is_finite()
        || !(0.0..10_000.0).contains(&max_slippage_bps)
    {
        return Some("invalid_clip_or_mid_price".to_owned());
    }
    let slip = max_slippage_bps / 10_000.0;
    let ref_mid_upper = p_mid_usd.max(h_mid_usd) * (1.0 + slip);
    let Some(raw_qty) = Decimal::from_f64_retain(clip_usd / ref_mid_upper) else {
        return Some("clip_qty_decimal_overflow".to_owned());
    };
    let Ok(q) = crate::strategy::basis_core::quantize_shared_step_qty(
        raw_qty,
        primary.step_size,
        hedge.step_size,
    ) else {
        return Some("shared_step_quantization_failed".to_owned());
    };
    let q_f64 = rust_decimal::prelude::ToPrimitive::to_f64(&q).unwrap_or(0.0);
    let p_ntl = q_f64 * p_mid_usd * (1.0 - slip);
    let h_ntl = q_f64 * h_mid_usd * (1.0 - slip);
    if q < primary.min_order_size
        || q < hedge.min_order_size
        || p_ntl + 1e-6 < primary.min_order_notional_usd
        || h_ntl + 1e-6 < hedge.min_order_notional_usd
    {
        return Some(format!(
            "clip_usd={clip_usd:.2} (slip={max_slippage_bps:.1}bp) quantizes to qty={q} (p=${p_ntl:.2}/min=${:.2}, h=${h_ntl:.2}/min=${:.2})",
            primary.min_order_notional_usd, hedge.min_order_notional_usd
        ));
    }
    None
}

/// RAII guard aborting a background signal-handler task when startup exits early.
pub(super) struct AbortGuard(pub(super) tokio::task::JoinHandle<()>);
impl Drop for AbortGuard {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Clean exit-0 report when `SIGTERM`/`SIGINT`/`SIGUSR1` arrives during startup before
/// any journal session or risk exposure has been opened. Explicitly marks
/// `session_started = false` and `all_clean_shutdown_verified = false` so pre-session
/// cancellation can never be misread as a verified full-portfolio flat proof.
pub(super) fn pre_session_exit_report(
    cfg: &PairPortfolioConfig,
    expected_pair_count: usize,
    require_signer: bool,
    shutdown_triggered: bool,
) -> super::PortfolioLiveSessionReport {
    super::PortfolioLiveSessionReport {
        portfolio_id: cfg.portfolio_id.clone(),
        dry_run: !require_signer,
        expected_pair_count,
        pair_count: 0,
        session_started: false,
        portfolio_max_notional_usd: cfg.portfolio_max_notional_usd,
        stop_reason: if shutdown_triggered {
            "startup_cancelled_shutdown"
        } else {
            "startup_cancelled_drain"
        }
        .to_owned(),
        all_clean_shutdown_verified: false,
        full_portfolio_flat_verified: false,
        rotation_attribution: None,
        pairs: Vec::new(),
    }
}

/// Connect live exchange-backed [`VenuePort`] pairs and run the guarded portfolio canary loop.
pub async fn run_portfolio_live_canary(
    cfg: &PairPortfolioConfig,
    opts: PairBasisRunOptions,
) -> Result<PortfolioLiveSessionReport> {
    let expanded = cfg.expand_and_validate()?;
    let require_signer = expanded.iter().any(|(c, _)| !c.dry_run);
    if require_signer {
        ensure!(
            opts.confirm_live_canary,
            "refusing live portfolio canary without --confirm-live-canary"
        );
        crate::runtime::pair_basis_locks::check_live_state_dir(&opts.state_dir)?;
    }
    let safe_portfolio = sanitize_id(&cfg.portfolio_id)?;
    let scope = OrderIdentityScope::portfolio(&safe_portfolio);
    let pre_history = opts
        .state_dir
        .exists()
        .then(|| read_history(&opts.state_dir, scope, expanded.iter().map(|s| &s.0), false))
        .transpose()?;
    let env_map = load_env_files(&opts.env_files)?;
    let any_cross_peg = expanded
        .iter()
        .any(|(_, a)| a.requires_cross_stablecoin_peg);
    let expected_pair_count = expanded.len();
    let mut connected = Vec::with_capacity(expected_pair_count);
    for (pcfg, _audit) in expanded {
        let (p_port, h_port) = connect_live_pair(&pcfg, &env_map, require_signer).await?;
        if let Some(history) = &pre_history {
            history.check_venue(
                &pcfg,
                &scope.namespace(&pcfg).session_venue([&p_port, &h_port]),
            )?;
        }
        connected.push((pcfg, p_port, h_port));
    }
    let port_refs: Vec<_> = connected
        .iter()
        .flat_map(|(pcfg, p, h)| [(&pcfg.primary, p), (&pcfg.hedge, h)])
        .collect();
    validate_live_ports_hl_safety(&port_refs)?;
    let shutdown = ShutdownLatch::new();
    let drain = ShutdownLatch::new();
    let _panic_guard = LivePanicHookGuard::install("pair_basis_portfolio", shutdown.clone());
    let _sig = AbortGuard(shutdown.install_signal_handlers_with(move || {
        if require_signer {
            crate::order_budget::rest_load::e4_boundary(1);
        }
    })?);
    let _usr1 = AbortGuard(drain.install_usr1_handler()?);
    let _accounts = if require_signer {
        let guards =
            crate::runtime::pair_basis_locks::lock_live(port_refs.iter().map(|(_, p)| *p))?;
        match crate::runtime::venue_port::live::validate_hl_entry_leverage_cancelable(
            &port_refs,
            &[&shutdown, &drain],
        )
        .await
        {
            Ok(()) => Some(guards),
            Err(err) if err.is::<crate::runtime::venue_port::live::HlLeverageCheckCanceled>() => {
                return Ok(pre_session_exit_report(
                    cfg,
                    expected_pair_count,
                    require_signer,
                    shutdown.is_triggered(),
                ));
            }
            Err(err) => return Err(err),
        }
    } else {
        None
    };
    if shutdown.is_triggered() || drain.is_triggered() {
        return Ok(pre_session_exit_report(
            cfg,
            expected_pair_count,
            require_signer,
            shutdown.is_triggered(),
        ));
    }
    let peg_rx = if any_cross_peg {
        let Some(initial_res) = ShutdownLatch::run_cancelable(
            &[&shutdown, &drain],
            pegs::probe_once(true, PEG_MAX_FUTURE_SKEW_MS, &SystemClock),
        )
        .await
        else {
            return Ok(pre_session_exit_report(
                cfg,
                expected_pair_count,
                require_signer,
                shutdown.is_triggered(),
            ));
        };
        let initial = initial_res?;
        Some(pegs::start_feed_seeded(
            initial,
            PEG_MAX_FUTURE_SKEW_MS,
            SystemClock,
        )?)
    } else {
        None
    };
    let max_fx_age = cfg.base.cross_stablecoin_max_fx_age_ms;
    run_guarded_portfolio_loop_with_policy(
        &cfg.portfolio_id,
        PortfolioRiskCaps {
            portfolio_max_notional_usd: cfg.portfolio_max_notional_usd,
            max_venue_margin_util: cfg.max_venue_margin_util,
            max_venue_leverage: cfg.max_venue_leverage,
        },
        super::PortfolioLoopPolicy {
            notional_cap_basis: cfg.notional_cap_basis,
            flat_ranking_mode: cfg.flat_ranking_mode,
            funding_carry_ranking: cfg.funding_carry_ranking,
            cap_rotation: cfg.cap_rotation,
            slot_caps: cfg.slot_caps(),
        },
        connected,
        &opts,
        shutdown,
        drain,
        move |p_ccy, h_ccy, now_ms| {
            pegs::current_fx_quote(
                peg_rx.as_ref()?,
                p_ccy,
                h_ccy,
                now_ms,
                max_fx_age,
                PEG_MAX_FUTURE_SKEW_MS,
            )
        },
    )
    .await
}

#[cfg(test)]
#[path = "pair_basis_portfolio_startup_tests.rs"]
mod tests;
