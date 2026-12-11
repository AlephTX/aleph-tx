//! Reconcile overlapping account_market and account_all_trades deliveries before publication.
use super::{LighterWatermarkTracker, LighterWsFill, MAX_SEEN_TRADE_IDS, advance_watermark};
use anyhow::{Result, bail};
use std::collections::{BTreeMap, HashMap, VecDeque};

type TradeKey = (i64, i64, i64); // account, market, venue trade ID

#[derive(Debug)]
enum Evidence {
    Verified(Box<LighterWsFill>),
    Disputed(u64), // exclusive REST cursor preceding the earliest disputed trade time
}

#[derive(Default, Debug)]
pub(super) struct FillCache {
    entries: HashMap<TradeKey, Evidence>,
    // Maintain FIFO eviction per (account, market) so multi-market account_all_trades
    // traffic cannot evict a market's fills out of sync with per-market sessions.
    orders: HashMap<(i64, i64), VecDeque<TradeKey>>,
}

impl FillCache {
    fn insert(&mut self, key: TradeKey, value: Evidence) {
        if self.entries.insert(key, value).is_none() {
            let order = self
                .orders
                .entry((key.0, key.1))
                .or_insert_with(|| VecDeque::with_capacity(MAX_SEEN_TRADE_IDS.min(256)));
            order.push_back(key);
            if order.len() > MAX_SEEN_TRADE_IDS
                && let Some(old) = order.pop_front()
            {
                self.entries.remove(&old);
            }
        }
    }
}

#[derive(Debug, thiserror::Error)]
#[error("conflicting Lighter fill evidence; account trades backfill required")]
pub(crate) struct FillConflict(pub BTreeMap<(i64, i64), u64>);

#[derive(Default)]
pub(crate) struct FillBatch {
    pub(crate) new: Vec<LighterWsFill>,
    pub(crate) enriched: Vec<LighterWsFill>,
    pub(crate) watermarks: BTreeMap<i64, u64>,
    pub(super) block_height: Option<i64>,
}

fn merge_optional<T: Eq>(known: &mut Option<T>, incoming: Option<T>) -> bool {
    match (&*known, incoming) {
        (Some(a), Some(b)) => a == &b,
        (None, value) => {
            *known = value;
            true
        }
        _ => true,
    }
}

impl LighterWsFill {
    pub(crate) fn client_id_for_account(&self, account: i64) -> Option<i64> {
        if self.order_is_ask_for_account(account)? {
            self.ask_client_id
        } else {
            self.bid_client_id
        }
    }

    // Both channels describe the same trade. Missing optional evidence is compatible
    // in either direction, including rebates and explicit zero fees.
    fn merge_delivery(&mut self, other: Self) -> bool {
        let timestamp_matches =
            self.timestamp == 0 || other.timestamp == 0 || self.timestamp == other.timestamp;
        if self.timestamp == 0 {
            self.timestamp = other.timestamp;
        }
        self.size == other.size
            && self.price == other.price
            && self.ask_id == other.ask_id
            && self.bid_id == other.bid_id
            && self.is_maker_ask == other.is_maker_ask
            && timestamp_matches
            && merge_optional(&mut self.ask_account_id, other.ask_account_id)
            && merge_optional(&mut self.bid_account_id, other.bid_account_id)
            && merge_optional(&mut self.ask_client_id, other.ask_client_id)
            && merge_optional(&mut self.bid_client_id, other.bid_client_id)
            && merge_optional(&mut self.maker_fee, other.maker_fee)
            && merge_optional(&mut self.taker_fee, other.taker_fee)
            && merge_optional(&mut self.usd_amount, other.usd_amount)
            && merge_optional(&mut self.transaction_time, other.transaction_time)
            && merge_optional(&mut self.block_height, other.block_height)
            && merge_optional(&mut self.tx_hash, other.tx_hash)
            && merge_optional(&mut self.trade_type, other.trade_type)
    }
}

impl LighterWatermarkTracker {
    // Stage only this frame. No accepted row, clock or block height is visible until
    // the entire batch has passed; a rejected batch only invalidates disputed keys.
    pub(crate) fn plan_fills(
        &mut self,
        account: i64,
        fills: Vec<LighterWsFill>,
        envelope: Option<u64>,
    ) -> Result<FillBatch> {
        let mut batch = FillBatch::default();
        let mut staged: HashMap<TradeKey, LighterWsFill> = HashMap::new();
        let mut ordered = Vec::new();
        let mut conflicts = BTreeMap::new();
        if let Some(bad) = fills.iter().find(|f| f.trade_id <= 0) {
            bail!(
                "Lighter fill with invalid trade_id {} on market {}",
                bad.trade_id,
                bad.market_id
            );
        }
        for mut fill in fills {
            fill.transaction_time = fill.transaction_time.filter(|&t| t > 0);
            let key = (account, fill.market_id, fill.trade_id);
            let trade_time = fill.transaction_time;
            let cached = self.fill_cache.entries.get(&key);
            if let Some(Evidence::Disputed(from)) = cached {
                let from = (*from).min(trade_time.unwrap_or(0).saturating_sub(1));
                conflicts
                    .entry((key.1, key.2))
                    .and_modify(|v| *v = from.min(*v))
                    .or_insert(from);
                continue;
            }
            let known = staged.get(&key).or(match cached {
                Some(Evidence::Verified(old)) => Some(old.as_ref()),
                _ => None,
            });
            let merged = if let Some(old) = known {
                let mut merged = old.clone();
                if !merged.merge_delivery(fill) {
                    // A frame time can postdate an execution; only per-trade times bound
                    // its backfill. Absent one, request the full available history.
                    let from = old
                        .transaction_time
                        .unwrap_or(0)
                        .min(trade_time.unwrap_or(0))
                        .saturating_sub(1);
                    conflicts
                        .entry((key.1, key.2))
                        .and_modify(|v| *v = from.min(*v))
                        .or_insert(from);
                    continue;
                }
                merged
            } else {
                fill
            };
            if staged.insert(key, merged).is_none() {
                ordered.push(key);
            }
        }
        if !conflicts.is_empty() {
            self.quarantine_fills(account, &conflicts);
            return Err(FillConflict(conflicts).into());
        }
        for key in ordered {
            let fill = staged.remove(&key).expect("staged trade in arrival order");
            if let Some(time) = fill.transaction_time.or(envelope).filter(|&t| t > 0) {
                advance_watermark(batch.watermarks.entry(fill.market_id).or_default(), time);
            }
            batch.block_height = batch.block_height.max(fill.block_height);
            match self.fill_cache.entries.get(&key) {
                None => batch.new.push(fill),
                Some(Evidence::Verified(old)) if old.as_ref() != &fill => batch.enriched.push(fill),
                _ => {}
            }
        }
        Ok(batch)
    }

    pub(crate) fn accept_fills(&mut self, account: i64, batch: &FillBatch) {
        for fill in batch.enriched.iter().chain(&batch.new) {
            self.fill_cache.insert(
                (account, fill.market_id, fill.trade_id),
                Evidence::Verified(Box::new(fill.clone())),
            );
        }
        self.high_water_block_height = self.high_water_block_height.max(batch.block_height);
        for (&market, &time) in &batch.watermarks {
            self.advance_fill_cursor(account, market, time);
        }
    }

    pub(crate) fn advance_fill_cursor(&mut self, account: i64, market: i64, time: u64) {
        advance_watermark(
            self.fill_tx_times.entry((account, market)).or_default(),
            time,
        );
    }

    pub(crate) fn quarantine_fills(&mut self, account: i64, conflicts: &BTreeMap<(i64, i64), u64>) {
        for (&(market, id), &from) in conflicts {
            self.fill_cache
                .insert((account, market, id), Evidence::Disputed(from));
        }
    }

    pub(super) fn cap_backfill_cursors(&self, account: i64, cursors: &mut BTreeMap<i64, u64>) {
        for (&(acct, market, _), evidence) in &self.fill_cache.entries {
            if acct == account
                && let Evidence::Disputed(from) = evidence
            {
                let cursor = cursors.entry(market).or_insert(*from);
                *cursor = (*cursor).min(*from);
            }
        }
    }

    pub(crate) fn verified_fills(
        &self,
        account: i64,
        market: i64,
    ) -> impl Iterator<Item = &LighterWsFill> {
        self.fill_cache
            .orders
            .get(&(account, market))
            .into_iter()
            .flat_map(|order| order.iter())
            .filter_map(|key| match self.fill_cache.entries.get(key) {
                Some(Evidence::Verified(fill)) => Some(fill.as_ref()),
                _ => None,
            })
    }
}
