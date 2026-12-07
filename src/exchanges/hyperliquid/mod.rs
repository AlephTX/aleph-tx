//! Hyperliquid native and HIP-3 perpetual API adapter.
//!
//! Public info reads and explicit signed order/cancel submission. No strategy is
//! started by this module. Trading uses an approved agent key supplied by the
//! caller; account reads always require the actual account address, not that key's
//! address. HIP-3 IDs are resolved from perpDexs and namespaced metadata; spot is not implemented.

mod client;
mod model;
pub mod private_ws;
mod signing;
pub mod ws_codec;

pub use client::{
    AccountState, AssetPosition, HyperliquidInfo, HyperliquidTrading, LocatedOrder, MarginSummary,
    OpenOrder, OrderLookup, Position, SharedNoncePool, SpotBalance, SpotClearinghouseState,
    UserFill, aggregate_multi_dex_equity, aggregate_multi_dex_equity_with_unified_spot,
    aggregate_multi_dex_margin_used,
};
pub use model::*;
pub use private_ws::{
    DEFAULT_HL_FILL_DEDUP_CAPACITY, DEFAULT_HL_IDLE_PING_INTERVAL,
    DEFAULT_HL_SUBSCRIBE_ACK_TIMEOUT, HyperliquidCoinFilter, HyperliquidPrivateChannel,
    HyperliquidPrivateWs, HyperliquidPrivateWsConfig, HyperliquidPrivateWsEvent,
    HyperliquidPrivateWsMetrics,
};
pub use signing::{HyperliquidSigner, L1Signature, action_hash};
pub use ws_codec::{
    HyperliquidSignedAction, HyperliquidWsCodec, HyperliquidWsOp, ModifyAction,
    classify_ws_response, hyperliquid_ws_url,
};

#[cfg(test)]
mod tests;
