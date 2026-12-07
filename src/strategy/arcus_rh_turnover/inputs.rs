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
