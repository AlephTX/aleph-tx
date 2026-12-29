//! Unified cross-route POSIX `flock` account, API-key, signer, and market locks.
//!
//! Supports both [`LockMode::Shared`] (for sibling multi-market runners safely sharing a
//! Lighter subaccount with distinct API keys and markets) and [`LockMode::Exclusive`]
//! (for full-account owners, API-key nonce domains, signers, and single-market ownership).
//! Scopes are always deduplicated (`Exclusive` overrides `Shared`) and acquired in strict
//! lexicographical order to prevent cross-process AB/BA deadlocks.

use super::app_harness::ProcessLockGuard;
use anyhow::{Result, ensure};
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, path::Path};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LockMode {
    Shared,
    Exclusive,
}

impl LockMode {
    fn merge(self, other: Self) -> Self {
        match (self, other) {
            (Self::Exclusive, _) | (_, Self::Exclusive) => Self::Exclusive,
            (Self::Shared, Self::Shared) => Self::Shared,
        }
    }
}

fn digest(scope: String) -> String {
    hex::encode(Sha256::digest(scope.as_bytes()))
}

fn canonical_lighter_domain(domain: &str) -> String {
    let lowered = domain.trim().to_ascii_lowercase();
    match lowered.as_str() {
        "core" | "coremainnet" | "core_mainnet" | "mainnet" => "core_mainnet".to_owned(),
        "robinhood" | "rh" | "robinhoodmainnet" | "robinhood_mainnet" => {
            "robinhood_mainnet".to_owned()
        }
        "testnet" | "coretestnet" | "core_testnet" => "core_testnet".to_owned(),
        _ => lowered,
    }
}

pub fn arcus_account_scope(network: &str, address: &str, index: u8) -> String {
    digest(format!(
        "{network}/arcus/{}/{index}",
        address.trim().to_ascii_lowercase()
    ))
}

pub fn arcus_market_scope(network: &str, address: &str, index: u8, market_id: u16) -> String {
    digest(format!(
        "{network}/arcus_mkt/{}/{index}/{market_id}",
        address.trim().to_ascii_lowercase()
    ))
}

pub fn hl_account_scope(network: &str, account: &str) -> String {
    digest(format!(
        "{network}/hl/{}",
        account.trim().to_ascii_lowercase()
    ))
}

pub fn hl_signer_scope(network: &str, signer: &str) -> String {
    digest(format!(
        "{network}/hl_signer/{}",
        signer.trim().to_ascii_lowercase()
    ))
}

pub fn hl_market_scope(network: &str, account: &str, coin: &str) -> String {
    digest(format!(
        "{network}/hl_mkt/{}/{}",
        account.trim().to_ascii_lowercase(),
        coin.trim().to_ascii_lowercase()
    ))
}

pub fn bulk_account_scope(network: &str, pubkey: &str) -> String {
    digest(format!("{network}/bulk/{}", pubkey.trim()))
}

pub fn lighter_account_scope(domain: &str, account_idx: i64) -> String {
    digest(format!(
        "{}/lighter_acct/{account_idx}",
        canonical_lighter_domain(domain)
    ))
}

pub fn lighter_key_scope(domain: &str, account_idx: i64, api_key_idx: i32) -> String {
    digest(format!(
        "{}/lighter_key/{account_idx}/{api_key_idx}",
        canonical_lighter_domain(domain)
    ))
}

pub fn lighter_market_scope(domain: &str, account_idx: i64, market_id: i32) -> String {
    digest(format!(
        "{}/lighter_mkt/{account_idx}/{market_id}",
        canonical_lighter_domain(domain)
    ))
}

/// Build cross-route lock specs for a Lighter single-market runner (`Shared` subaccount +
/// `Exclusive` API-key nonce lanes + `Exclusive` market).
#[must_use]
pub fn lighter_market_lock_specs(
    domain: &str,
    account_idx: i64,
    api_key_indices: &[i32],
    market_id: i32,
) -> Vec<(String, LockMode)> {
    let mut specs = Vec::with_capacity(2 + api_key_indices.len());
    specs.push((lighter_account_scope(domain, account_idx), LockMode::Shared));
    for &key_idx in api_key_indices {
        specs.push((
            lighter_key_scope(domain, account_idx, key_idx),
            LockMode::Exclusive,
        ));
    }
    specs.push((
        lighter_market_scope(domain, account_idx, market_id),
        LockMode::Exclusive,
    ));
    specs
}

/// Build cross-route lock specs for an `Arcus <-> Lighter` route (`Exclusive` Arcus subaccount +
/// `Shared` Lighter subaccount + `Exclusive` Lighter API-key lanes & market).
#[must_use]
pub fn arcus_lighter_lock_specs(
    arcus_network: &str,
    arcus_address: &str,
    arcus_index: u8,
    lighter_domain: &str,
    lighter_account_idx: i64,
    lighter_api_keys: &[i32],
    lighter_market_id: i32,
) -> Vec<(String, LockMode)> {
    let mut specs = lighter_market_lock_specs(
        lighter_domain,
        lighter_account_idx,
        lighter_api_keys,
        lighter_market_id,
    );
    specs.push((
        arcus_account_scope(arcus_network, arcus_address, arcus_index),
        LockMode::Exclusive,
    ));
    specs
}

/// Build cross-route lock specs for a `Hyperliquid/Entropy <-> Lighter` route (`Exclusive` HL
/// account & optional signer + `Shared` Lighter subaccount + `Exclusive` Lighter API-key lanes & market).
#[must_use]
pub fn hl_lighter_lock_specs(
    hl_network: &str,
    hl_account: &str,
    hl_signer: Option<&str>,
    lighter_domain: &str,
    lighter_account_idx: i64,
    lighter_api_keys: &[i32],
    lighter_market_id: i32,
) -> Vec<(String, LockMode)> {
    let mut specs = lighter_market_lock_specs(
        lighter_domain,
        lighter_account_idx,
        lighter_api_keys,
        lighter_market_id,
    );
    specs.push((
        hl_account_scope(hl_network, hl_account),
        LockMode::Exclusive,
    ));
    if let Some(signer) = hl_signer.filter(|s| !s.trim().is_empty()) {
        specs.push((hl_signer_scope(hl_network, signer), LockMode::Exclusive));
    }
    specs
}

/// Acquire ordered cross-route locks under `/var/lib/aleph-tx/locks` on Linux
/// (strictly fail-closed on production hosts), or `$ALEPH_ACCOUNT_LOCK_DIR` on non-Linux hosts
/// when configured (returns `Ok(vec![])` on non-Linux dev hosts if unset).
pub fn lock_specs_for_live_host(
    specs: impl IntoIterator<Item = (String, LockMode)>,
) -> Result<Vec<ProcessLockGuard>> {
    #[cfg(target_os = "linux")]
    {
        lock_specs(specs)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let Some(configured) = std::env::var_os("ALEPH_ACCOUNT_LOCK_DIR").filter(|v| !v.is_empty())
        else {
            return Ok(Vec::new());
        };
        lock_specs_at(Path::new(&configured), specs)
    }
}

pub fn lock_lighter_market_live(
    domain: &str,
    account_idx: i64,
    api_key_indices: &[i32],
    market_id: i32,
) -> Result<Vec<ProcessLockGuard>> {
    lock_specs_for_live_host(lighter_market_lock_specs(
        domain,
        account_idx,
        api_key_indices,
        market_id,
    ))
}

pub fn lock_arcus_lighter_live(
    arcus_network: &str,
    arcus_address: &str,
    arcus_index: u8,
    lighter_domain: &str,
    lighter_account_idx: i64,
    lighter_api_keys: &[i32],
    lighter_market_id: i32,
) -> Result<Vec<ProcessLockGuard>> {
    lock_specs_for_live_host(arcus_lighter_lock_specs(
        arcus_network,
        arcus_address,
        arcus_index,
        lighter_domain,
        lighter_account_idx,
        lighter_api_keys,
        lighter_market_id,
    ))
}

pub fn lock_hl_lighter_live(
    hl_network: &str,
    hl_account: &str,
    hl_signer: Option<&str>,
    lighter_domain: &str,
    lighter_account_idx: i64,
    lighter_api_keys: &[i32],
    lighter_market_id: i32,
) -> Result<Vec<ProcessLockGuard>> {
    lock_specs_for_live_host(hl_lighter_lock_specs(
        hl_network,
        hl_account,
        hl_signer,
        lighter_domain,
        lighter_account_idx,
        lighter_api_keys,
        lighter_market_id,
    ))
}

/// Acquire ordered cross-route locks under `/var/lib/aleph-tx/locks` on Linux
/// (or `$ALEPH_ACCOUNT_LOCK_DIR` on non-Linux hosts).
pub fn lock_specs(
    specs: impl IntoIterator<Item = (String, LockMode)>,
) -> Result<Vec<ProcessLockGuard>> {
    #[cfg(target_os = "linux")]
    let root = Path::new("/var/lib/aleph-tx/locks");
    #[cfg(not(target_os = "linux"))]
    let configured = std::env::var_os("ALEPH_ACCOUNT_LOCK_DIR")
        .ok_or_else(|| anyhow::anyhow!("non-Linux account locks require ALEPH_ACCOUNT_LOCK_DIR"))?;
    #[cfg(not(target_os = "linux"))]
    let root = Path::new(&configured);
    lock_specs_at(root, specs)
}

pub fn lock_specs_at(
    root: &Path,
    specs: impl IntoIterator<Item = (String, LockMode)>,
) -> Result<Vec<ProcessLockGuard>> {
    let meta = root.symlink_metadata()?;
    ensure!(
        meta.is_dir() && root.is_absolute() && root.canonicalize()?.as_os_str() == root.as_os_str(),
        "shared trading locks require a canonical directory without symlinks"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        ensure!(
            meta.permissions().mode() & 0o7777 == 0o700,
            "shared trading lock directory must have mode 0700"
        );
    }
    let mut merged: BTreeMap<String, LockMode> = BTreeMap::new();
    for (key, mode) in specs {
        merged
            .entry(key)
            .and_modify(|prev| *prev = prev.merge(mode))
            .or_insert(mode);
    }
    merged
        .into_iter()
        .map(|(key, mode)| {
            ensure!(
                key.len() == 64 && key.bytes().all(|b| b.is_ascii_hexdigit()),
                "invalid account lock scope"
            );
            let path = root.join(key);
            ensure!(!path.is_symlink(), "symlinked account lock");
            match mode {
                LockMode::Exclusive => ProcessLockGuard::acquire(path),
                LockMode::Shared => ProcessLockGuard::acquire_shared(path),
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_lock_root() -> std::path::PathBuf {
        let root = std::env::temp_dir()
            .canonicalize()
            .unwrap()
            .join(format!("acct-lock-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&root).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        root
    }

    #[test]
    fn shared_and_exclusive_modes_allow_sibling_markets_but_block_conflicts() {
        let root = mk_lock_root();
        let acct = lighter_account_scope("core", 42);
        let key1 = lighter_key_scope("core", 42, 1);
        let key2 = lighter_key_scope("core", 42, 2);
        let mkt_mu = lighter_market_scope("core", 42, 10);
        let mkt_nvda = lighter_market_scope("core", 42, 11);

        // Runner A holds Shared account + Exclusive key1 + Exclusive MU.
        let runner_a = lock_specs_at(
            &root,
            [
                (acct.clone(), LockMode::Shared),
                (key1.clone(), LockMode::Exclusive),
                (mkt_mu.clone(), LockMode::Exclusive),
            ],
        )
        .unwrap();

        // Runner B on same subaccount with distinct key2 + NVDA coexists cleanly.
        let runner_b = lock_specs_at(
            &root,
            [
                (acct.clone(), LockMode::Shared),
                (key2.clone(), LockMode::Exclusive),
                (mkt_nvda.clone(), LockMode::Exclusive),
            ],
        )
        .unwrap();

        // Full-account Exclusive runner MUST be rejected while Shared holders exist.
        assert!(lock_specs_at(&root, [(acct.clone(), LockMode::Exclusive)]).is_err());

        // Same API key or same market MUST be rejected even with Shared account.
        assert!(
            lock_specs_at(
                &root,
                [
                    (acct.clone(), LockMode::Shared),
                    (key1.clone(), LockMode::Exclusive),
                ],
            )
            .is_err()
        );
        assert!(
            lock_specs_at(
                &root,
                [
                    (acct.clone(), LockMode::Shared),
                    (mkt_mu.clone(), LockMode::Exclusive),
                ],
            )
            .is_err()
        );

        drop(runner_a);
        drop(runner_b);

        // Once both Shared holders drop, Exclusive upgrade succeeds and blocks new Shared holders.
        let full = lock_specs_at(
            &root,
            [
                (acct.clone(), LockMode::Shared),
                (acct.clone(), LockMode::Exclusive),
            ],
        )
        .unwrap();
        assert_eq!(full.len(), 1);
        assert!(lock_specs_at(&root, [(acct.clone(), LockMode::Shared)]).is_err());
        drop(full);

        // Distinct scope domains never alias.
        assert_ne!(
            arcus_account_scope("mainnet", "0xABC", 0),
            arcus_market_scope("mainnet", "0xabc", 0, 0)
        );
        assert_ne!(
            hl_account_scope("mainnet", "0xABC"),
            hl_signer_scope("mainnet", "0xabc")
        );
        assert_ne!(
            hl_account_scope("mainnet", "0xABC"),
            hl_market_scope("mainnet", "0xabc", "xyz:NVDA")
        );
        assert_eq!(
            bulk_account_scope("mainnet", "PubKey1"),
            bulk_account_scope("mainnet", "PubKey1")
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn cross_route_canonical_domains_and_pair_basis_exclusivity() {
        let root = mk_lock_root();
        assert_eq!(
            lighter_account_scope("core", 42),
            lighter_account_scope("Mainnet", 42)
        );
        assert_eq!(
            lighter_account_scope("robinhood", 42),
            lighter_account_scope("Robinhood", 42)
        );
        assert_eq!(
            lighter_account_scope("testnet", 42),
            lighter_account_scope("Testnet", 42)
        );
        assert_eq!(
            arcus_account_scope("mainnet", "0xABC", 1),
            crate::runtime::pair_basis_locks::arcus_scope("mainnet", "0xabc", 1)
        );
        assert_eq!(
            hl_account_scope("mainnet", "0xDEF"),
            crate::runtime::pair_basis_locks::hl_scope("mainnet", "0xdef")
        );

        let q_mu =
            lock_specs_at(&root, lighter_market_lock_specs("Mainnet", 42, &[1, 2], 10)).unwrap();
        let mm_nvda =
            lock_specs_at(&root, lighter_market_lock_specs("core", 42, &[3], 11)).unwrap();
        assert!(lock_specs_at(&root, lighter_market_lock_specs("core", 42, &[2], 12)).is_err());
        assert!(
            lock_specs_at(
                &root,
                [(lighter_account_scope("core", 42), LockMode::Exclusive)]
            )
            .is_err()
        );

        let arc_rh = lock_specs_at(
            &root,
            arcus_lighter_lock_specs("mainnet", "0xAAA", 0, "Robinhood", 99, &[4], 15),
        )
        .unwrap();
        assert!(
            lock_specs_at(
                &root,
                [(
                    crate::runtime::pair_basis_locks::arcus_scope("mainnet", "0xaaa", 0),
                    LockMode::Exclusive
                )]
            )
            .is_err()
        );

        let ent_lt = lock_specs_at(
            &root,
            hl_lighter_lock_specs("mainnet", "0xBBB", Some("0xCCC"), "Mainnet", 42, &[5], 13),
        )
        .unwrap();
        assert!(
            lock_specs_at(
                &root,
                [(
                    crate::runtime::pair_basis_locks::hl_scope("mainnet", "0xbbb"),
                    LockMode::Exclusive
                )]
            )
            .is_err()
        );

        drop((q_mu, mm_nvda, arc_rh, ent_lt));
        std::fs::remove_dir_all(root).unwrap();
    }
}
