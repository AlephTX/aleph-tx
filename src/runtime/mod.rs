//! Shared runtime application harness, live venue gateway, and runner modules.

pub mod account_guard;
pub mod account_locks;
pub mod app_harness;
pub mod arcus_gateway;
pub mod clock_guard;
pub mod live_dispatch;
pub mod live_gateway;
pub mod own_order_book;
pub(crate) mod pair_basis_locks;
pub mod pair_basis_portfolio;
pub mod pair_basis_runner;
pub mod panic_guard;
pub mod reconcile_lag;
pub mod runners;
pub mod venue_port;

/// Both routes must use the same digest for inspection and journal commit.
pub(crate) type RecoveryJournal = aleph_exec::journal::JournalRecovery<JournalSha256>;

#[derive(Default)]
pub(crate) struct JournalSha256(sha2::Sha256);

impl aleph_exec::journal::JournalDigest for JournalSha256 {
    fn update(&mut self, bytes: &[u8]) {
        sha2::Digest::update(&mut self.0, bytes);
    }

    fn finish(self) -> [u8; 32] {
        sha2::Digest::finalize(self.0).into()
    }
}
