use super::ShmBookFeed;
use crate::exchanges::arcus::{
    self, Account as ArcusAccount, ArcusInfo, ArcusTrading, Market as ArcusMarket,
    Network as ArcusNetwork, Position as ArcusPosition,
    private_ws::{ArcusPrivateWs, ArcusPrivateWsConfig, ArcusWsOrder, PrivateWsEvent},
};
use crate::exchanges::lighter::rest_guard::{RestWafCircuitBreaker, get_json_waf_aware};
use crate::exchanges::lighter::trading::{
    LighterCredentials, LighterDomain, LighterTrading, PositionEvidence,
};
use crate::exchanges::lighter::ws_session::LighterWsSession;
use crate::order_tracker::OrderTracker;
use crate::runtime::app_harness::ShutdownLatch;
use crate::runtime::panic_guard::{SupervisedTask, spawn_supervised};
use crate::runtime::runners::entropy_lighter::venues::{
    FetchedBooks, L1IsolationCheck, LighterAccountsResp, fetch_lighter_book_waf_aware,
    is_fresh_leg_book, parse_lighter_equity,
};
use crate::runtime::runners::entropy_lighter::ws_state::EntropyLighterWsBundle;
use crate::strategy::arcus_rh_turnover::is_terminal_order_status;
use crate::strategy::basis_core::NormalizedLegBook;
use crate::strategy::sequential_basis::{EntropyLighterConfig, SequentialLegConstraints};
use aleph_domain::Clock;
use anyhow::{Context, Result, bail, ensure};
use ed25519_dalek::SigningKey;
use parking_lot::Mutex as SyncMutex;
use rust_decimal::Decimal;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::Arc;
use tokio::sync::{Mutex as AsyncMutex, Notify};

const MAX_ARCUS_WS_ORDERS: usize = 4_096;

#[derive(Default)]
struct ArcusWsCacheInner {
    ready: bool,
    orders_by_cid: HashMap<String, ArcusWsOrder>,
    orders_by_oid: HashMap<String, ArcusWsOrder>,
    fifo_cids: VecDeque<String>,
    fifo_oids: VecDeque<String>,
}

/// Event-driven Arcus private WS cache for instant ALO order lifecycle notification.
pub(crate) struct ArcusWsOrderCache {
    cache: Arc<SyncMutex<ArcusWsCacheInner>>,
    notify: Arc<Notify>,
    _ws: ArcusPrivateWs,
    task: SupervisedTask,
}

impl ArcusWsOrderCache {
    pub(crate) fn spawn(
        arc_net: ArcusNetwork,
        account: &ArcusAccount,
        market: &str,
        market_id: u16,
    ) -> Result<Self> {
        let mut ws_cfg = ArcusPrivateWsConfig::new(
            ArcusPrivateWsConfig::default_ws_url(arc_net),
            account.address(),
            account.index(),
        )?;
        ws_cfg.market = Some(market.to_owned());
        ws_cfg.fills_snapshot = false;
        let (ws, mut rx) = ArcusPrivateWs::spawn(ws_cfg)?;
        let cache = Arc::new(SyncMutex::new(ArcusWsCacheInner::default()));
        let notify = Arc::new(Notify::new());
        let cache_bg = Arc::clone(&cache);
        let notify_bg = Arc::clone(&notify);
        let market_owned = market.to_owned();
        let task = spawn_supervised("arcus_private_ws", ShutdownLatch::new(), async move {
            while let Some(ev) = rx.recv().await {
                let mut g = cache_bg.lock();
                match ev {
                    PrivateWsEvent::OrdersSnapshot {
                        open_orders,
                        recent_closed_orders,
                        ..
                    }
                    | PrivateWsEvent::OrdersReconciled {
                        open_orders,
                        recent_closed_orders,
                        ..
                    } => {
                        g.ready = true;
                        for ord in recent_closed_orders.into_iter().chain(open_orders) {
                            if ord.market_id == market_id {
                                Self::insert_order(&mut g, ord);
                            }
                        }
                    }
                    PrivateWsEvent::OrderUpdates { orders, .. } => {
                        for ord in orders {
                            if ord.market_id == market_id {
                                Self::insert_order(&mut g, ord);
                            }
                        }
                    }
                    PrivateWsEvent::StreamLost { reason, .. } => {
                        g.ready = false;
                        tracing::warn!(
                            market = market_owned.as_str(),
                            %reason,
                            "Arcus private WS stream lost; passive monitor falling back to REST"
                        );
                    }
                    PrivateWsEvent::Connected { .. }
                    | PrivateWsEvent::GracefulReconnect { .. }
                    | PrivateWsEvent::ReconciliationRequested { .. }
                    | PrivateWsEvent::FillsSnapshot { .. }
                    | PrivateWsEvent::FillUpdates { .. }
                    | PrivateWsEvent::PositionsUpdate { .. }
                    | PrivateWsEvent::AccountSnapshot(_)
                    | PrivateWsEvent::AccountNoActivity { .. } => {}
                }
                drop(g);
                notify_bg.notify_waiters();
            }
        });
        Ok(Self {
            cache,
            notify,
            _ws: ws,
            task,
        })
    }

    fn insert_order(g: &mut ArcusWsCacheInner, ord: ArcusWsOrder) {
        if let Some(ref cid) = ord.client_id {
            if !g.orders_by_cid.contains_key(cid) {
                while g.fifo_cids.len() >= MAX_ARCUS_WS_ORDERS {
                    if let Some(old) = g.fifo_cids.pop_front() {
                        g.orders_by_cid.remove(&old);
                    }
                }
                g.fifo_cids.push_back(cid.clone());
            }
            g.orders_by_cid.insert(cid.clone(), ord.clone());
        }
        let oid = ord.order_id.clone();
        if !g.orders_by_oid.contains_key(&oid) {
            while g.fifo_oids.len() >= MAX_ARCUS_WS_ORDERS {
                if let Some(old) = g.fifo_oids.pop_front() {
                    g.orders_by_oid.remove(&old);
                }
            }
            g.fifo_oids.push_back(oid.clone());
        }
        g.orders_by_oid.insert(oid, ord);
    }

    pub(crate) fn notified(&self) -> tokio::sync::futures::Notified<'_> {
        self.notify.notified()
    }

    pub(crate) fn is_terminal(&self, client_id: &str, order_id: Option<&str>) -> bool {
        let g = self.cache.lock();
        let ord = g
            .orders_by_cid
            .get(client_id)
            .or_else(|| order_id.and_then(|oid| g.orders_by_oid.get(oid)));
        ord.is_some_and(|o| {
            o.cancel_reason.as_deref() != Some("MODIFY_CANCELED")
                && is_terminal_order_status(&o.status)
        })
    }

    pub(crate) fn attach_shutdown_latch(&self, latch: ShutdownLatch) {
        self.task.attach_latch(latch);
    }

    pub(crate) fn task_panic(&self) -> Option<String> {
        self.task.panic_reason()
    }
}

pub(crate) struct ArcusLighterHandles {
    pub(crate) cfg: EntropyLighterConfig,
    pub(crate) arc_account: ArcusAccount,
    pub(crate) arc_info: ArcusInfo,
    pub(crate) arc_trading: Option<ArcusTrading>,
    pub(crate) arc_market: ArcusMarket,
    pub(crate) lighter_domain: LighterDomain,
    pub(crate) lighter_creds: LighterCredentials,
    pub(crate) lighter_trading: Option<LighterTrading>,
    pub(crate) lighter_tracker: Arc<OrderTracker>,
    pub(crate) http: reqwest::Client,
    pub(crate) constraints: SequentialLegConstraints,
    pub(crate) l1_isolation: L1IsolationCheck,
    pub(crate) arc_equity_usd: f64,
    pub(crate) lighter_equity_usd: f64,
    pub(crate) lighter_transaction_time: u64,
    pub(crate) arc_sequence_number: u64,
    pub(crate) shm_verified: bool,
    pub(crate) flat_start_verified: bool,
    pub(crate) arc_ws: Option<ArcusWsOrderCache>,
    pub(crate) lt_ws: EntropyLighterWsBundle,
}

pub(crate) fn parse_networks(network: &str) -> Result<(ArcusNetwork, LighterDomain)> {
    match network {
        "mainnet" => Ok((ArcusNetwork::Mainnet, LighterDomain::CoreMainnet)),
        "testnet" => Ok((ArcusNetwork::Testnet, LighterDomain::CoreTestnet)),
        other => bail!("unsupported network '{other}'"),
    }
}

pub(crate) fn parse_arcus_creds(
    env_map: &HashMap<String, String>,
) -> Result<(ArcusAccount, SigningKey)> {
    let addr = env_map
        .get("ARCUS_ACCOUNT_ADDRESS")
        .map(String::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .context("missing ARCUS_ACCOUNT_ADDRESS")?;
    let idx: u8 = env_map
        .get("ARCUS_ACCOUNT_INDEX")
        .map(String::as_str)
        .unwrap_or("0")
        .trim()
        .parse()
        .context("invalid ARCUS_ACCOUNT_INDEX")?;
    let key_hex = env_map
        .get("ARCUS_API_PRIVATE_KEY")
        .map(String::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .context("missing ARCUS_API_PRIVATE_KEY")?;
    let raw = hex::decode(key_hex.strip_prefix("0x").unwrap_or(key_hex))
        .context("ARCUS_API_PRIVATE_KEY must be hex")?;
    let key_arr: [u8; 32] = raw
        .try_into()
        .map_err(|_| anyhow::anyhow!("ARCUS_API_PRIVATE_KEY must be 32 bytes"))?;
    let account = ArcusAccount::new(addr, idx)?;
    let signing_key = SigningKey::from_bytes(&key_arr);
    Ok((account, signing_key))
}

pub(crate) fn spawn_lighter_ws_bundle(
    cfg: &EntropyLighterConfig,
    lighter_domain: LighterDomain,
    account_index: i64,
    lighter_trading: &LighterTrading,
    waf_breaker: Arc<RestWafCircuitBreaker>,
) -> Result<EntropyLighterWsBundle> {
    if !cfg.ws_first_execution {
        return Ok(EntropyLighterWsBundle::disabled_with_breaker(waf_breaker));
    }
    let lighter_ws = LighterWsSession::spawn(
        lighter_domain,
        None,
        account_index,
        cfg.lighter_market_id,
        lighter_trading.ws_auth_provider(),
        Arc::clone(&waf_breaker),
    )?;
    Ok(EntropyLighterWsBundle {
        waf_breaker,
        hl_ws: None,
        hl_exec_ws: None,
        lighter_ws: Some(Arc::new(AsyncMutex::new(lighter_ws))),
    })
}

pub(crate) fn parse_arcus_position(
    positions: &BTreeMap<u16, ArcusPosition>,
    market_id: u16,
) -> Decimal {
    positions.get(&market_id).map_or(Decimal::ZERO, |p| p.size)
}

pub(crate) fn arcus_bbo_to_normalized(
    book: &arcus::Book,
    receipt_ms: u64,
) -> Result<NormalizedLegBook> {
    let bid = book.best_bid.as_ref().context("Arcus missing best_bid")?;
    let ask = book.best_ask.as_ref().context("Arcus missing best_ask")?;
    ensure!(
        bid.price > Decimal::ZERO
            && ask.price > bid.price
            && bid.size > Decimal::ZERO
            && ask.size > Decimal::ZERO,
        "invalid Arcus BBO ({} / {})",
        bid.price,
        ask.price
    );
    Ok(NormalizedLegBook {
        source_ms: book.timestamp / 1_000,
        receipt_ms,
        bid_px: bid.price,
        bid_sz: bid.size,
        ask_px: ask.price,
        ask_sz: ask.size,
        bids: vec![(bid.price, bid.size)],
        asks: vec![(ask.price, ask.size)],
    })
}

pub(crate) async fn fetch_live_books<C: Clock>(
    shm_feed: &mut Option<ShmBookFeed>,
    handles: &ArcusLighterHandles,
    cfg: &EntropyLighterConfig,
    now_ms: u64,
    clock: &C,
) -> Result<FetchedBooks> {
    if let Some(feed) = shm_feed.as_mut() {
        if let Some((eb, lb)) = feed.read_books(cfg, now_ms) {
            return Ok(FetchedBooks {
                books: (eb, lb),
                lighter_has_source_time: true,
            });
        }
        if let Some((eb, lb)) = feed.read_books_raw() {
            return Ok(FetchedBooks {
                books: (eb, lb),
                lighter_has_source_time: true,
            });
        }
    }
    let lighter_base = handles.lighter_domain.rest_url();
    let (arc_b, lt_b) = tokio::try_join!(
        async {
            let b = handles.arc_info.bbo(&cfg.hl_coin).await?;
            arcus_bbo_to_normalized(&b, clock.now_unix_ms())
        },
        fetch_lighter_book_waf_aware(
            &handles.http,
            lighter_base,
            cfg.lighter_market_id,
            Some(&handles.lt_ws.waf_breaker),
            now_ms,
            clock,
        ),
    )?;
    Ok(FetchedBooks {
        books: (arc_b, lt_b),
        lighter_has_source_time: false,
    })
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn fetch_fresh_books_for_shutdown<C: Clock>(
    shm_feed: &mut Option<ShmBookFeed>,
    handles: &ArcusLighterHandles,
    cfg: &EntropyLighterConfig,
    now_ms: u64,
    need_arcus: bool,
    need_lighter: bool,
    clock: &C,
) -> (
    Option<Result<NormalizedLegBook>>,
    Option<Result<NormalizedLegBook>>,
) {
    let raw_shm = shm_feed.as_mut().and_then(ShmBookFeed::read_books_raw);
    let core_cfg = cfg.to_basis_core_config();
    let fresh_arc = if need_arcus {
        raw_shm
            .as_ref()
            .map(|(ab, _)| ab)
            .filter(|b| {
                is_fresh_leg_book(
                    b,
                    now_ms,
                    core_cfg.max_primary_book_age_ms,
                    core_cfg.max_venue_clock_skew_ms,
                )
            })
            .cloned()
    } else {
        None
    };
    let fresh_lt = if need_lighter {
        raw_shm
            .as_ref()
            .map(|(_, lb)| lb)
            .filter(|b| {
                is_fresh_leg_book(
                    b,
                    now_ms,
                    core_cfg.max_hedge_book_age_ms,
                    core_cfg.max_venue_clock_skew_ms,
                )
            })
            .cloned()
    } else {
        None
    };

    let resolve_arc = async {
        if !need_arcus {
            return None;
        }
        if let Some(book) = fresh_arc {
            return Some(Ok(book));
        }
        Some(match handles.arc_info.bbo(&cfg.hl_coin).await {
            Ok(b) => arcus_bbo_to_normalized(&b, clock.now_unix_ms()),
            Err(err) => Err(err),
        })
    };
    let resolve_lt = async {
        if !need_lighter {
            return None;
        }
        if let Some(book) = fresh_lt {
            return Some(Ok(book));
        }
        Some(
            fetch_lighter_book_waf_aware(
                &handles.http,
                handles.lighter_domain.rest_url(),
                cfg.lighter_market_id,
                Some(&handles.lt_ws.waf_breaker),
                now_ms,
                clock,
            )
            .await,
        )
    };
    tokio::join!(resolve_arc, resolve_lt)
}

pub(crate) struct ArcusLighterRefreshSnapshot {
    pub(crate) inv_arc: Decimal,
    pub(crate) arc_equity_usd: f64,
    pub(crate) arc_sequence_number: u64,
    pub(crate) lt_pos: PositionEvidence,
    pub(crate) lt_equity_usd: f64,
    pub(crate) lt_equity_fresh: bool,
}

pub(crate) async fn fetch_live_refresh_snapshot(
    handles: &ArcusLighterHandles,
    lighter_trading: &LighterTrading,
    now_ms: u64,
    fallback_lt_equity_usd: f64,
    refresh_lt_equity_rest: bool,
) -> Result<ArcusLighterRefreshSnapshot> {
    let lt_acct_url = format!(
        "{}/api/v1/account?by=index&value={}",
        handles.lighter_domain.rest_url(),
        handles.lighter_creds.account_index()
    );
    let lt_acct_fut = async {
        if !refresh_lt_equity_rest || handles.lt_ws.waf_breaker.is_tripped() {
            return Ok::<_, anyhow::Error>(None);
        }
        match get_json_waf_aware::<LighterAccountsResp>(
            &handles.http,
            &lt_acct_url,
            &[("cache-control", "no-cache")],
            Some(&handles.lt_ws.waf_breaker),
            now_ms,
        )
        .await
        {
            Ok(resp) => Ok(Some(resp)),
            Err(err) if handles.lt_ws.waf_breaker.observe_error(&err, now_ms) => Ok(None),
            Err(err) => Err(err),
        }
    };
    let (arc_pos_vec, arc_acct, lt_pos, lt_acct_opt) = tokio::try_join!(
        handles.arc_info.positions(&handles.arc_account),
        handles.arc_info.account(&handles.arc_account),
        handles
            .lt_ws
            .lighter_position_ws_or_rest(lighter_trading, now_ms),
        lt_acct_fut,
    )?;
    let inv_arc = parse_arcus_position(&arc_pos_vec, handles.arc_market.market_id);
    let arc_equity_usd = arc_acct.equity.to_string().parse::<f64>().unwrap_or(0.0);
    let arc_sequence_number = arc_acct.sequence_number;
    let (lt_equity_usd, lt_equity_fresh) = if let Some(lt_acct) = lt_acct_opt {
        let entry = lt_acct.account(handles.lighter_creds.account_index())?;
        (parse_lighter_equity(&entry)?, true)
    } else {
        (fallback_lt_equity_usd, false)
    };
    Ok(ArcusLighterRefreshSnapshot {
        inv_arc,
        arc_equity_usd,
        arc_sequence_number,
        lt_pos,
        lt_equity_usd,
        lt_equity_fresh,
    })
}
