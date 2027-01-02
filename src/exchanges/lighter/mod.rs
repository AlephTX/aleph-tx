pub(crate) mod account;
pub mod error;
pub mod ffi;
pub(crate) mod position;
pub mod private_ws;
pub mod public_trades_ws;
pub mod rest_guard;
#[cfg(test)]
mod rest_nonce_tests;
pub mod risk;
pub mod trading;
pub mod ws_codec;
#[cfg(test)]
mod ws_ext_tests;
pub mod ws_session;
mod ws_session_helpers;
#[cfg(test)]
mod ws_session_rollover_tests;
#[cfg(test)]
mod ws_session_tests;

pub(crate) fn valid_market_id(id: i64) -> bool {
    // v1.0.12 reserves 255 as the null market index.
    (0..(1 << 48)).contains(&id) && id != 255
}
