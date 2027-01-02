//! Consolidated root integration test binary (7 interference-free suites).
//!
//! `tests/zero_alloc_hotpath.rs` (`#[global_allocator]` TLS interceptor) and
//! `tests/dst_chaos_sim.rs` (`FORK_FLOCK_GUARD` WAL flock isolation, zero `aleph_tx` dep)
//! intentionally remain standalone integration test binaries.

#[cfg(feature = "legacy-routes")]
mod ghost_wiring_e2e;
mod order_budget_ledger;
#[cfg(feature = "legacy-routes")]
mod portfolio_replay_parity;
#[cfg(all(feature = "legacy-routes", feature = "venue-bulk"))]
mod same_kernel_golden_parity;
#[cfg(feature = "legacy-routes")]
mod shadow_shm_clock_order;
#[cfg(feature = "legacy-routes")]
mod track03_wire_shield_parity;
mod ws_codec_fuzz;
