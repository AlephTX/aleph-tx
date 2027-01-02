#[cfg(feature = "legacy-routes")]
pub mod account_stats_reader;
#[cfg(all(feature = "legacy-routes", feature = "venue-bulk"))]
pub mod capture;
mod checkpoint;
#[cfg(feature = "legacy-routes")]
pub mod config;
pub mod daily_loss;
pub mod env_file;
#[cfg(feature = "venue-lighter")]
pub mod error;
#[cfg(feature = "venue-lighter")]
#[cfg_attr(not(feature = "legacy-routes"), allow(dead_code))]
pub mod exchange;
pub mod exchanges;
#[cfg(feature = "legacy-routes")]
pub mod execution;
#[cfg(feature = "legacy-routes")]
pub mod funding_evidence;
#[cfg(feature = "legacy-routes")]
pub mod hedging;
#[cfg(feature = "legacy-routes")]
pub mod live_hedge;
pub mod order_budget;
#[cfg(feature = "venue-lighter")]
#[cfg_attr(not(feature = "legacy-routes"), allow(dead_code))]
pub mod order_tracker;
pub mod runtime;
pub mod shm_book;
pub mod shm_depth_reader;
pub mod shm_event_reader;
pub mod shm_path;
pub mod shm_reader;
pub mod strategy;
#[cfg(feature = "legacy-routes")]
pub mod telemetry;
pub mod telemetry_sink;
pub use aleph_transport as transport;
pub mod types;
pub mod venues;

#[cfg(feature = "venue-lighter")]
pub use exchanges::lighter::trading as lighter_trading;
