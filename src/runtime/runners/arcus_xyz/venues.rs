use super::preflight::{LiveHandles, ensure_account_time, to_arcus_snapshot};
use super::{retry_with_backoff, utc_day_from_clock};
use crate::exchanges::hyperliquid::{
    self, PerpMarket, aggregate_multi_dex_equity, aggregate_multi_dex_margin_used,
};
use crate::execution::CancelLeaseSupervisor;
use crate::runtime::app_harness::clock_to_monotonic_instant;
use crate::shm_book::{GenericShmBookFeed, NormalizedBookSnapshot, ShmPairFeedConfig};
use crate::strategy::arcus_xyz_basis::{
    ArcusBookSnapshot, ArcusXyzBasisConfig, ArcusXyzBasisEngine, BasisAction, BasisJournal,
    BasisJournalEvent, HlLegIntent, HlSubmitOutcome, evaluate_oracle_divergence_bps,
    parse_hl_market_liquidation_px, parse_hl_market_position, validate_hl_market_preflight,
};
use crate::strategy::tail_risk::{AdlDeltaAction, TailRiskAction};
use aleph_domain::Clock;
use anyhow::{Result, bail, ensure};
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;

pub(crate) const RECONCILE_MAX_ATTEMPTS: usize = 16;
pub(crate) const RECONCILE_BASE_BACKOFF_MS: u64 = 200;
pub(crate) const RECONCILE_MAX_BACKOFF_MS: u64 = 1_500;
pub(crate) const ARCUS_DMS_TRACK_ID: &str = "arcus_xyz_basis";

pub(crate) fn reconcile_backoff_ms(attempt: usize, is_rate_limit: bool) -> u64 {
    let shift = u32::try_from(attempt.min(5)).unwrap_or(5);
    let mut delay_ms = RECONCILE_BASE_BACKOFF_MS
        .saturating_mul(1_u64 << shift)
        .min(RECONCILE_MAX_BACKOFF_MS);
    if is_rate_limit {
        delay_ms = delay_ms.max(2_000);
    }
    delay_ms
}

/// Queries Hyperliquid `orderStatus` (falling back to numeric `oid` when `cloid` is unindexed)
/// alongside DEX-scoped `openOrders`.
pub(crate) async fn query_hl_order_evidence(
    handles: &LiveHandles,
    cfg: &ArcusXyzBasisConfig,
    hl_intent: &HlLegIntent,
    hl_submit: &HlSubmitOutcome,
) -> Result<(hyperliquid::OrderLookup, Vec<hyperliquid::OpenOrder>)> {
    let (mut lookup, hl_open) = tokio::try_join!(
        handles
            .hl_info
            .order_by_client_id(&handles.hl_account, &hl_intent.cloid),
        handles
            .hl_info
            .open_orders_for_dex(&handles.hl_account, &cfg.hl_dex),
    )?;
    if matches!(lookup, hyperliquid::OrderLookup::Unknown)
        && let Some(oid) = match hl_submit {
            HlSubmitOutcome::FilledAck { order_id, .. }
            | HlSubmitOutcome::UnexpectedResting { order_id } => Some(*order_id),
            _ => None,
        }
    {
        lookup = handles
            .hl_info
            .order_by_oid(&handles.hl_account, oid)
            .await?;
    }
    Ok((lookup, hl_open))
}

pub(crate) fn adl_delta_blocks_action(action: &BasisAction, adl: &AdlDeltaAction) -> bool {
    if !matches!(adl, AdlDeltaAction::EmergencyReduceLeg { .. }) {
        return false;
    }
    match action {
        BasisAction::EnterPairIoc { .. } => true,
        BasisAction::HedgeResidualXyz { reduce_only, .. }
        | BasisAction::EmergencyReduceArcus { reduce_only, .. } => !reduce_only,
        _ => false,
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum OracleGateOutcome {
    Allow,
    BlockEntryMissingOracle,
    BlockEntryStaleOracle { age_ms: u64 },
    BlockEntryDiverged { divergence_bps: f64 },
    InvalidOracle { error: String },
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct OracleFreshness {
    pub(crate) source_ms: u64,
    pub(crate) now_ms: u64,
    pub(crate) max_age_ms: u64,
    pub(crate) max_future_skew_ms: u64,
}

impl OracleFreshness {
    pub(crate) fn age_ms(&self) -> u64 {
        self.now_ms.saturating_sub(self.source_ms)
    }

    fn is_future_skewed(&self) -> bool {
        self.source_ms > self.now_ms.saturating_add(self.max_future_skew_ms)
    }

    pub(crate) fn is_stale(&self) -> bool {
        self.source_ms == 0
            || self.now_ms == 0
            || self.is_future_skewed()
            || self.age_ms() > self.max_age_ms
    }
}

pub(crate) fn evaluate_action_oracle_gate(
    action: &BasisAction,
    reference_mid: Decimal,
    hl_oracle_px: Option<Decimal>,
    max_oracle_divergence_bps: f64,
    freshness: OracleFreshness,
) -> OracleGateOutcome {
    if matches!(action, BasisAction::Hold { .. }) {
        return OracleGateOutcome::Allow;
    }
    let is_new_entry = matches!(action, BasisAction::EnterPairIoc { .. });
    match hl_oracle_px {
        None => {
            if is_new_entry {
                OracleGateOutcome::BlockEntryMissingOracle
            } else {
                OracleGateOutcome::Allow
            }
        }
        Some(oracle_px) => {
            if is_new_entry && freshness.is_stale() {
                return OracleGateOutcome::BlockEntryStaleOracle {
                    age_ms: freshness.age_ms(),
                };
            }
            match evaluate_oracle_divergence_bps(
                reference_mid,
                oracle_px,
                max_oracle_divergence_bps,
            ) {
                Err(err) => OracleGateOutcome::InvalidOracle {
                    error: err.to_string(),
                },
                Ok((div_bps, TailRiskAction::ReduceOnly)) if is_new_entry => {
                    OracleGateOutcome::BlockEntryDiverged {
                        divergence_bps: div_bps,
                    }
                }
                Ok(_) => OracleGateOutcome::Allow,
            }
        }
    }
}

/// Thin venue adapter over the venue-agnostic [`GenericShmBookFeed`].
pub(crate) struct ShmBookFeed {
    pub(crate) inner: GenericShmBookFeed,
    hl_coin: String,
}

pub(crate) fn convert_normalized_shm_pair(
    cfg: &ArcusXyzBasisConfig,
    hl_coin: &str,
    now_ms: u64,
    arc_norm: NormalizedBookSnapshot,
    hl_norm: NormalizedBookSnapshot,
) -> Option<(ArcusBookSnapshot, hyperliquid::ValidatedBook, u64)> {
    let arc_rx_ms = arc_norm.feeder_receipt_ms?;
    let hl_rx_ms = hl_norm.feeder_receipt_ms?;
    let arc_snap = ArcusBookSnapshot {
        source_ms: arc_norm.source_ms,
        receipt_ms: arc_rx_ms,
        bid_px: arc_norm.bid_px,
        bid_sz: arc_norm.bid_sz,
        ask_px: arc_norm.ask_px,
        ask_sz: arc_norm.ask_sz,
    };
    let hl_bbo = hyperliquid::BestBidAsk {
        coin: hl_coin.to_owned(),
        timestamp_ms: hl_norm.source_ms,
        bid: hl_norm.bid_px,
        bid_size: hl_norm.bid_sz,
        ask: hl_norm.ask_px,
        ask_size: hl_norm.ask_sz,
    };
    let hl_book = hyperliquid::ValidatedBook {
        bbo: hl_bbo,
        bids: hl_norm.bids.to_vec(),
        asks: hl_norm.asks.to_vec(),
    };
    if cfg
        .book_problem(now_ms, &arc_snap, &hl_book, hl_rx_ms)
        .is_some()
    {
        return None;
    }
    Some((arc_snap, hl_book, hl_rx_ms))
}

impl ShmBookFeed {
    pub(crate) fn try_open(cfg: &ArcusXyzBasisConfig) -> Option<Self> {
        let pair_cfg = ShmPairFeedConfig {
            enabled: cfg.shm_book_feed.enabled,
            bbo_shm_path: cfg.shm_book_feed.bbo_shm_path.clone(),
            depth_shm_path: cfg.shm_book_feed.depth_shm_path.clone(),
            symbol_id: cfg.shm_book_feed.symbol_id,
            primary_exchange_id: cfg.shm_book_feed.arcus_exchange_id,
            hedge_exchange_id: cfg.shm_book_feed.hl_exchange_id,
        };
        match GenericShmBookFeed::open(&pair_cfg) {
            Ok(Some(inner)) => Some(Self {
                inner,
                hl_coin: cfg.hl_coin.clone(),
            }),
            Ok(None) => None,
            Err(err) => {
                eprintln!(
                    "shm_book_feed unavailable at {} ({err}); falling back to REST",
                    cfg.shm_book_feed.bbo_shm_path
                );
                None
            }
        }
    }

    pub(crate) fn read_books(
        &mut self,
        cfg: &ArcusXyzBasisConfig,
        now_ms: u64,
    ) -> Option<(ArcusBookSnapshot, hyperliquid::ValidatedBook, u64)> {
        let (arc_norm, hl_norm) = self.inner.read_pair()?;
        convert_normalized_shm_pair(cfg, &self.hl_coin, now_ms, arc_norm, hl_norm)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RuntimeHlMarketStatus {
    Normal,
    ReduceOnly { reason: String },
    HaltAndFlatten { reason: String },
}

pub(crate) fn evaluate_runtime_hl_market_policy(
    hl_market: Option<&PerpMarket>,
    cfg: &ArcusXyzBasisConfig,
) -> RuntimeHlMarketStatus {
    let Some(market) = hl_market else {
        return RuntimeHlMarketStatus::ReduceOnly {
            reason: format!("missing runtime HL market metadata for {}", cfg.hl_coin),
        };
    };
    if market.asset.is_delisted {
        return RuntimeHlMarketStatus::HaltAndFlatten {
            reason: format!("HL market {} is delisted at runtime", cfg.hl_coin),
        };
    }
    match validate_hl_market_preflight(market, cfg) {
        Ok(()) => RuntimeHlMarketStatus::Normal,
        Err(err) => RuntimeHlMarketStatus::ReduceOnly {
            reason: format!("{err:#}"),
        },
    }
}

#[derive(Clone)]
pub(crate) struct VenueSnapshot {
    pub(crate) core_time: u64,
    pub(crate) inv_arc: Decimal,
    pub(crate) inv_xyz: Decimal,
    pub(crate) hl_equity: Decimal,
    pub(crate) arc_equity: Decimal,
    pub(crate) arc_margin_used: Decimal,
    pub(crate) hl_margin_used: Decimal,
    pub(crate) hl_liq_px: Option<Decimal>,
    pub(crate) hl_oracle_px: Option<Decimal>,
    pub(crate) hl_oracle_request_ms: Option<u64>,
    pub(crate) hl_market: Option<PerpMarket>,
    pub(crate) hl_account_time_ms: u64,
}

impl VenueSnapshot {
    pub(crate) fn leg_equities_usd(&self) -> (f64, f64) {
        (
            self.arc_equity.to_f64().unwrap_or(0.0),
            self.hl_equity.to_f64().unwrap_or(0.0),
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BudgetVenue {
    Arcus,
    Hl,
}

impl BudgetVenue {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Arcus => "arcus_rate_limited",
            Self::Hl => "hl_rate_limited",
        }
    }
}

#[derive(Debug)]
struct VenueTaggedError {
    venue: BudgetVenue,
    source: anyhow::Error,
}

impl std::fmt::Display for VenueTaggedError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(&self.source, f)
    }
}

impl std::error::Error for VenueTaggedError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.source.as_ref())
    }
}

pub(crate) fn tag_venue_err(venue: BudgetVenue, err: anyhow::Error) -> anyhow::Error {
    anyhow::Error::new(VenueTaggedError { venue, source: err })
}

pub(crate) fn venue_from_error(err: &anyhow::Error) -> Option<BudgetVenue> {
    err.chain()
        .find_map(|cause| cause.downcast_ref::<VenueTaggedError>().map(|t| t.venue))
}

/// Reconcile authoritative positions, equities, and margins without fetching HL `metaAndAssetCtxs`
/// (HL `/info` weight 4 instead of 24). Market metadata remains unobserved on this route.
pub(crate) async fn reconcile_both_venues_positions(
    handles: &LiveHandles,
    cfg: &ArcusXyzBasisConfig,
) -> Result<VenueSnapshot> {
    let (arc_res, arc_acct_res, core_res, dex_res) = tokio::join!(
        handles.arc_info.positions(&handles.arc_account),
        handles.arc_info.account(&handles.arc_account),
        handles.hl_info.account_state(&handles.hl_account),
        handles
            .hl_info
            .account_state_for_dex(&handles.hl_account, &cfg.hl_dex),
    );
    let arc_positions = arc_res.map_err(|e| tag_venue_err(BudgetVenue::Arcus, e))?;
    let arc_acct = arc_acct_res.map_err(|e| tag_venue_err(BudgetVenue::Arcus, e))?;
    let arc_equity = arc_acct.equity;
    let arc_margin_used = (arc_acct.equity - arc_acct.free_collateral).max(Decimal::ZERO);
    let core_state = core_res.map_err(|e| tag_venue_err(BudgetVenue::Hl, e))?;
    let dex_state = dex_res.map_err(|e| tag_venue_err(BudgetVenue::Hl, e))?;
    let inv_arc = arc_positions
        .get(&handles.arc_market.market_id)
        .map(|p| p.size)
        .unwrap_or(Decimal::ZERO);
    let inv_xyz = parse_hl_market_position(&dex_state, &cfg.hl_coin)?;
    let hl_equity = aggregate_multi_dex_equity(&core_state, &[(&cfg.hl_dex, &dex_state)])?;
    let hl_margin_used =
        aggregate_multi_dex_margin_used(&core_state, &[(&cfg.hl_dex, &dex_state)])?;
    let hl_liq_px = parse_hl_market_liquidation_px(&dex_state, &cfg.hl_coin)?;
    Ok(VenueSnapshot {
        core_time: core_state.time,
        inv_arc,
        inv_xyz,
        hl_equity,
        arc_equity,
        arc_margin_used,
        hl_margin_used,
        hl_liq_px,
        hl_oracle_px: None,
        hl_oracle_request_ms: None,
        hl_market: None,
        hl_account_time_ms: dex_state.time,
    })
}

pub(crate) async fn reconcile_both_venues<C: Clock>(
    handles: &LiveHandles,
    cfg: &ArcusXyzBasisConfig,
    clock: &C,
) -> Result<VenueSnapshot> {
    let oracle_request_ms = clock.now_unix_ms();
    let (pos_res, markets_res) = tokio::join!(
        reconcile_both_venues_positions(handles, cfg),
        handles
            .hl_info
            .perpetual_markets((!cfg.hl_dex.is_empty()).then_some(cfg.hl_dex.as_str())),
    );
    let mut snap = pos_res?;
    let hl_market = markets_res
        .map_err(|e| tag_venue_err(BudgetVenue::Hl, e))?
        .into_iter()
        .find(|m| m.asset.name == cfg.hl_coin);
    snap.hl_oracle_px = hl_market.as_ref().map(|m| m.oracle_price);
    snap.hl_oracle_request_ms = hl_market.as_ref().map(|_| oracle_request_ms);
    snap.hl_market = hl_market;
    Ok(snap)
}

pub(crate) async fn reconcile_both_venues_positions_with_retry(
    handles: &LiveHandles,
    cfg: &ArcusXyzBasisConfig,
) -> Result<VenueSnapshot> {
    retry_with_backoff(RECONCILE_MAX_ATTEMPTS, RECONCILE_BASE_BACKOFF_MS, || {
        reconcile_both_venues_positions(handles, cfg)
    })
    .await
}

pub(crate) struct AdmitJournalCtx<'a, C: Clock> {
    pub(crate) cfg: &'a ArcusXyzBasisConfig,
    pub(crate) exposure_lease: Option<&'a CancelLeaseSupervisor>,
    pub(crate) stopping: bool,
    pub(crate) journal: &'a BasisJournal,
    pub(crate) intent_id: &'a str,
    pub(crate) clock: &'a C,
}

pub(crate) struct Valuation {
    pub(crate) sampled_mono_ns: u64,
    pub(crate) sampled_ms: u64,
    pub(crate) arc: ArcusBookSnapshot,
    pub(crate) hl: hyperliquid::ValidatedBook,
    pub(crate) hl_rx: u64,
    pub(crate) account: VenueSnapshot,
}

impl Valuation {
    pub(crate) fn fresh(&self, cfg: &ArcusXyzBasisConfig, now: u64) -> Result<()> {
        if let Some(reason) = cfg.book_problem(now, &self.arc, &self.hl, self.hl_rx) {
            bail!("{reason}");
        }
        let stamps = [
            self.arc.source_ms,
            self.hl.bbo.timestamp_ms,
            self.account.core_time,
            self.account.hl_account_time_ms,
        ];
        let (Some(&max_ts), Some(&min_ts)) = (stamps.iter().max(), stamps.iter().min()) else {
            bail!("missing valuation timestamps");
        };
        let spread = max_ts.saturating_sub(min_ts);
        ensure!(
            spread
                <= cfg
                    .max_arcus_book_age_ms
                    .min(cfg.max_hl_book_age_ms)
                    .saturating_add(cfg.max_venue_clock_skew_ms),
            "legs and account valuation times are too far apart"
        );
        ensure_account_time(
            cfg,
            now,
            self.account.core_time,
            self.account.hl_account_time_ms,
        )
    }

    pub(crate) fn admits(
        &self,
        cfg: &ArcusXyzBasisConfig,
        now_ms: u64,
        now_mono_ns: u64,
        lease_ok: bool,
        stopping: bool,
    ) -> bool {
        let elapsed_ms = now_mono_ns.saturating_sub(self.sampled_mono_ns) / 1_000_000;
        !stopping
            && lease_ok
            && self
                .fresh(cfg, now_ms.max(self.sampled_ms.saturating_add(elapsed_ms)))
                .is_ok()
    }

    pub(crate) fn admit_journaled<C: Clock>(
        &self,
        ctx: &AdmitJournalCtx<'_, C>,
        engine: &mut ArcusXyzBasisEngine,
    ) -> Result<bool> {
        let now_ms = ctx.clock.now_unix_ms();
        let now_mono_ns = ctx.clock.now_monotonic_ns().0;
        let mono_instant = clock_to_monotonic_instant(ctx.clock);
        let today = utc_day_from_clock(ctx.clock);
        let lease_ok = ctx
            .exposure_lease
            .is_none_or(|sup| sup.allows_new_exposure(ARCUS_DMS_TRACK_ID, mono_instant, today));
        if self.admits(ctx.cfg, now_ms, now_mono_ns, lease_ok, ctx.stopping) {
            return Ok(true);
        }
        ctx.journal.append(&BasisJournalEvent::IntentNotSent {
            intent_id: ctx.intent_id.into(),
            journal_ms: now_ms,
        })?;
        engine.reconcile_positions(
            self.account.inv_arc,
            self.account.inv_xyz,
            self.arc.receipt_ms,
            self.hl_rx,
            now_ms,
        );
        Ok(false)
    }

    pub(crate) fn mid(&self) -> Decimal {
        (self.arc.bid_px + self.arc.ask_px) * Decimal::new(5, 1)
    }

    pub(crate) fn verify_positions(&self, arc: Decimal, hl: Decimal) -> Result<()> {
        ensure!(
            self.account.inv_arc == arc && self.account.inv_xyz == hl,
            "positions differ from reconciled inventory"
        );
        Ok(())
    }
}

pub(crate) const KNOWN_POLL_REASONS: &[&str] = &[
    "invalid_eval_time",
    "stale_arcus_book",
    "stale_xyz_book",
    "stale_arcus_source_book",
    "stale_xyz_source_book",
    "invalid_arcus_book",
    "invalid_arcus_receipt_time",
    "invalid_xyz_receipt_time",
    "invalid_arcus_source_time",
    "invalid_xyz_source_time",
    "legs and account valuation times are too far apart",
    "stale or invalid HL account valuation",
];

pub(crate) fn should_refresh_account(
    last_refresh_mono_ns: Option<u64>,
    now_mono_ns: u64,
    interval_ms: u64,
) -> bool {
    let interval_ns = interval_ms.saturating_mul(1_000_000);
    last_refresh_mono_ns.is_none_or(|prev| now_mono_ns.saturating_sub(prev) >= interval_ns)
}

pub(crate) fn classify_poll_error(err: &anyhow::Error) -> &'static str {
    for cause in err.chain() {
        let msg = cause.to_string();
        for &reason in KNOWN_POLL_REASONS {
            if msg.contains(reason) {
                return reason;
            }
        }
    }
    "poll_failed"
}

pub(crate) async fn fetch_arcus_book<C: Clock>(
    handles: &LiveHandles,
    cfg: &ArcusXyzBasisConfig,
    clock: &C,
) -> Result<ArcusBookSnapshot> {
    let bbo = handles
        .arc_info
        .bbo(&cfg.arcus_symbol)
        .await
        .map_err(|e| tag_venue_err(BudgetVenue::Arcus, e))?;
    to_arcus_snapshot(&bbo, clock.now_unix_ms())
}

pub(crate) async fn fetch_hl_book<C: Clock>(
    handles: &LiveHandles,
    cfg: &ArcusXyzBasisConfig,
    clock: &C,
) -> Result<(hyperliquid::ValidatedBook, u64)> {
    let book = handles
        .hl_info
        .l2_book(&cfg.hl_coin)
        .await
        .map_err(|e| tag_venue_err(BudgetVenue::Hl, e))?;
    Ok((book, clock.now_unix_ms()))
}

pub(crate) async fn fetch_rest_books<C: Clock>(
    handles: &LiveHandles,
    cfg: &ArcusXyzBasisConfig,
    clock: &C,
) -> Result<(ArcusBookSnapshot, hyperliquid::ValidatedBook, u64)> {
    let (arc_res, hl_res) = tokio::join!(
        fetch_arcus_book(handles, cfg, clock),
        fetch_hl_book(handles, cfg, clock)
    );
    let arc = arc_res?;
    let (hl, hl_rx) = hl_res?;
    Ok((arc, hl, hl_rx))
}

pub(crate) async fn valuation<C: Clock>(
    handles: &LiveHandles,
    cfg: &ArcusXyzBasisConfig,
    clock: &C,
) -> Result<Valuation> {
    valuation_with_shm(handles, cfg, None, clock).await
}

pub(crate) async fn valuation_with_shm<C: Clock>(
    handles: &LiveHandles,
    cfg: &ArcusXyzBasisConfig,
    shm_feed: Option<&mut ShmBookFeed>,
    clock: &C,
) -> Result<Valuation> {
    let (arc, hl, hl_rx, account) = if let Some(feed) = shm_feed {
        let account = reconcile_both_venues(handles, cfg, clock).await?;
        let now_ms = clock.now_unix_ms();
        let (arc, hl, hl_rx) = match feed.read_books(cfg, now_ms) {
            Some(books) => books,
            None => fetch_rest_books(handles, cfg, clock).await?,
        };
        (arc, hl, hl_rx, account)
    } else {
        let (books_res, account_res) = tokio::join!(
            fetch_rest_books(handles, cfg, clock),
            reconcile_both_venues(handles, cfg, clock),
        );
        let (arc, hl, hl_rx) = books_res?;
        let account = account_res?;
        (arc, hl, hl_rx, account)
    };
    let v = Valuation {
        sampled_mono_ns: clock.now_monotonic_ns().0,
        sampled_ms: clock.now_unix_ms(),
        arc,
        hl,
        hl_rx,
        account,
    };
    v.fresh(cfg, clock.now_unix_ms())?;
    Ok(v)
}

pub(crate) async fn poll_valuation<C: Clock>(
    handles: &LiveHandles,
    cfg: &ArcusXyzBasisConfig,
    cached_account: &mut Option<(VenueSnapshot, u64)>,
    mut shm_feed: Option<&mut ShmBookFeed>,
    clock: &C,
) -> Result<(Valuation, bool)> {
    let now_mono_ns = clock.now_monotonic_ns().0;
    let last_refresh = cached_account.as_ref().map(|(_, t)| *t);
    if !should_refresh_account(last_refresh, now_mono_ns, cfg.account_refresh_interval_ms)
        && let Some((cached, _)) = cached_account.as_ref()
    {
        let cached_snap = cached.clone();
        let now_ms = clock.now_unix_ms();
        let (arc, hl, hl_rx) = if let Some(books) = shm_feed
            .as_deref_mut()
            .and_then(|feed| feed.read_books(cfg, now_ms))
        {
            books
        } else {
            fetch_rest_books(handles, cfg, clock).await?
        };
        let sampled_ms = clock.now_unix_ms();
        let v = Valuation {
            sampled_mono_ns: clock.now_monotonic_ns().0,
            sampled_ms,
            arc,
            hl,
            hl_rx,
            account: cached_snap,
        };
        match v.fresh(cfg, clock.now_unix_ms()) {
            Ok(()) => return Ok((v, false)),
            Err(err)
                if matches!(
                    classify_poll_error(&err),
                    "legs and account valuation times are too far apart"
                        | "stale or invalid HL account valuation"
                ) => {}
            Err(err) => return Err(err),
        }
    }
    *cached_account = None;
    let v = valuation_with_shm(handles, cfg, shm_feed, clock).await?;
    *cached_account = Some((v.account.clone(), v.sampled_mono_ns));
    Ok((v, true))
}
