//! Backpack Exchange REST execution and authenticated WebSocket client.
//!
//! - Signing: Ed25519 over canonical `instruction=<op>&sorted_k=v&timestamp=<ms>&window=<ms>`.
//! - REST: `https://api.backpack.exchange` via shared [`crate::transport::http_rest`] classification.
//! - WebSocket: `wss://ws.backpack.exchange` public `bookTicker`/`depth` and authenticated `account.orderUpdate`.
//! - Depth: align `depth.<symbol>` deltas with a REST snapshot via [`BackpackDepthSync`];
//!   backfill fills missed during a stream loss with one time-range
//!   [`BackpackRestClient::backfill_fills`] call (history endpoints share 60 requests per
//!   2 minutes per IP), not per-order queries.
//! - Readiness: [`BackpackWsEvent::Connected`] is emitted only after the venue acknowledges
//!   the `SUBSCRIBE` request id.

pub mod private_ws;
pub mod rest;
pub mod signing;

pub use private_ws::{
    BACKPACK_MAINNET_WS_URL, BackpackBookTicker, BackpackDepthSync, BackpackDepthUpdate,
    BackpackWsClient, BackpackWsConfig, BackpackWsEvent, BackpackWsMetrics, BackpackWsOrderUpdate,
    BackpackWsStream, DEFAULT_DEPTH_SYNC_BUFFER, build_subscribe_message,
};
pub use rest::{
    BACKPACK_MAINNET_REST_URL, BackpackCancelAllRequest, BackpackCancelOrderRequest,
    BackpackClientId, BackpackDepthSnapshot, BackpackFill, BackpackFillBackfill,
    BackpackFillHistoryQuery, BackpackMarket, BackpackOrder, BackpackOrderRequest,
    BackpackOrderType, BackpackPosition, BackpackRestClient, BackpackRestError, BackpackSide,
    BackpackTimeInForce, BackpackWriteOutcome, MAX_BACKFILL_PAGES,
};
pub use signing::{
    BACKPACK_VENUE_MAX_WINDOW_MS, BackpackAuthHeaders, BackpackSigner, BackpackWsAuth,
    DEFAULT_WINDOW_MS, MAX_WINDOW_MS, build_canonical_signing_payload, validate_signed_query_param,
    validate_window_ms,
};
