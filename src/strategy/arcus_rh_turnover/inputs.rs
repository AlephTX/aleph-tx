//! Parameter structs for [`super::ArcusMakerOms`] and turnover journal record builders.

use super::OrderSide;

/// Input parameters for [`super::ArcusMakerOms::on_place_submit`].
#[derive(Debug, Clone)]
pub struct MakerPlaceSubmit {
    pub order_seq: u64,
    pub side: OrderSide,
    pub client_id: String,
    pub intent_id: String,
    pub price: f64,
    pub qty: f64,
    pub now_ms: u64,
}

/// Input parameters for [`super::turnover_intent_open_record`].
#[derive(Debug, Clone, Copy)]
pub struct TurnoverIntentOpenInput<'a> {
    pub intent_id: &'a str,
    pub venue: &'a str,
    pub market_id: u32,
    pub kind: &'a str,
    pub side: OrderSide,
    pub qty: f64,
    pub price: f64,
    pub journal_ms: u64,
}

/// Input parameters for [`super::turnover_intent_terminal_record`].
#[derive(Debug, Clone)]
pub struct TurnoverIntentTerminalInput<'a> {
    pub intent_id: &'a str,
    pub order_id: Option<String>,
    pub status: &'a str,
    pub filled_qty: f64,
    pub avg_px: f64,
    pub arc_pos: f64,
    pub rh_pos: f64,
    pub journal_ms: u64,
}

pub(crate) fn default_lighter_domain() -> String {
    "robinhood".to_owned()
}

pub(crate) fn validate_network_and_domain(
    network: &str,
    lighter_domain: &str,
) -> anyhow::Result<()> {
    anyhow::ensure!(
        matches!(network, "mainnet" | "testnet"),
        "network must be 'mainnet' or 'testnet'"
    );
    anyhow::ensure!(
        matches!(lighter_domain, "robinhood" | "core"),
        "lighter_domain must be 'robinhood' or 'core'"
    );
    Ok(())
}

pub(crate) fn validate_static_precision(
    prec: Option<&crate::exchanges::lighter::rest_guard::LighterMarketPrecision>,
    expected_symbol: &str,
) -> anyhow::Result<()> {
    if let Some(p) = prec {
        p.validate(Some(expected_symbol))?;
    }
    Ok(())
}

pub(crate) fn default_network() -> String {
    "mainnet".to_owned()
}
pub(crate) fn default_symbol() -> String {
    "NVDA".to_owned()
}
pub(crate) fn default_arcus_symbol() -> String {
    "NVDA-USD".to_owned()
}
pub(crate) fn default_lighter_rh_market_id() -> i64 {
    15
}
pub(crate) fn default_symbol_id() -> u16 {
    1005
}
pub(crate) fn default_arcus_exchange_id() -> u8 {
    7
}
pub(crate) fn default_lighter_rh_exchange_id() -> u8 {
    8
}
pub(crate) fn default_true() -> bool {
    true
}
pub(crate) fn default_tick_size() -> f64 {
    0.01
}
pub(crate) fn default_lot_size() -> f64 {
    0.01
}
pub(crate) fn default_min_order_size() -> f64 {
    0.01
}
pub(crate) fn default_min_notional_usd() -> f64 {
    10.0
}
pub(crate) fn default_inventory_skew_bps() -> f64 {
    1.5
}
pub(crate) fn default_max_improve_ticks() -> u32 {
    1
}
pub(crate) fn default_requote_threshold_ticks() -> u32 {
    1
}

/// Evaluates whether an active resting Arcus quote should be canceled due to symmetric target
/// drift or (when configured) tighter adverse-selection drift toward immediate fill.
pub(crate) fn should_requote_active_slot(
    side: OrderSide,
    slot_price: f64,
    target_px: f64,
    tick_size: f64,
    requote_threshold_ticks: u32,
    adverse_requote_threshold_ticks: Option<u32>,
) -> bool {
    let drift_ticks = ((slot_price - target_px).abs() / tick_size).round();
    if drift_ticks > f64::from(requote_threshold_ticks) {
        return true;
    }
    adverse_requote_threshold_ticks.is_some_and(|adverse_lim| {
        let adverse_ticks = match side {
            OrderSide::Buy => ((slot_price - target_px) / tick_size).round(),
            OrderSide::Sell => ((target_px - slot_price) / tick_size).round(),
        };
        adverse_ticks > f64::from(adverse_lim)
    })
}
