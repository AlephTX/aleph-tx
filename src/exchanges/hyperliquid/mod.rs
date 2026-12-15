//! Hyperliquid native and HIP-3 perpetual API adapter.
//!
//! Public info reads and explicit signed order/cancel submission. No strategy is
//! started by this module. Trading uses an approved agent key supplied by the
//! caller; account reads always require the actual account address, not that key's
//! address. HIP-3 IDs are resolved from perpDexs and namespaced metadata; spot is not implemented.

mod abstraction;
mod client;
pub mod dms;
mod model;
pub mod private_ws;
mod signing;
pub mod ws_codec;
pub mod ws_exec;

pub use abstraction::{
    AgentSetAbstractionAction, HyperliquidAbstractionMode, UpdateIsolatedMarginAction,
    UpdateLeverageAction,
};
pub use client::{
    AccountState, AssetPosition, HyperliquidInfo, HyperliquidTrading, LocatedOrder, MarginSummary,
    OpenOrder, OrderLookup, Position, PreparedWsOp, SharedNoncePool, SpotBalance,
    SpotClearinghouseState, UserFill, aggregate_multi_dex_equity,
    aggregate_multi_dex_equity_with_unified_spot, aggregate_multi_dex_margin_used,
};
pub use dms::{
    HL_MAX_FIRES_PER_UTC_DAY, HlCancelLeaseConfig, HlCancelLeaseSupervisor, HlScheduleCancelClient,
    MIN_HL_SCHEDULE_CANCEL_LEAD_MS, clamp_hl_lead_time_ms, validate_hl_lead_time_ms,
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
pub use ws_exec::{
    HlOrderDispatchError, HlWsSubmitError, HyperliquidWsExecSession, cancel_hl_by_cloid_ws_or_rest,
    cancel_hl_by_cloid_ws_or_rest_traced, submit_hl_orders_ws_or_rest,
};

/// Return the optional vault passed into signing and the account used for private reads.
/// Agent authorization remains tied to the master, even when a vault is selected.
pub(crate) fn resolve_hl_trading_account(
    master_account: &str,
    vault_address: Option<&str>,
) -> (Option<String>, String) {
    let vault = vault_address.map(str::trim).filter(|v| !v.is_empty());
    (
        vault.map(str::to_owned),
        vault.unwrap_or_else(|| master_account.trim()).to_owned(),
    )
}

#[cfg(test)]
mod fast_cancel_tests;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod ws_exec_tests;
