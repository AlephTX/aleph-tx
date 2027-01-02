//! Common account locks across pair_basis and arcus_xyz. Independent of journal roots.
#[cfg(feature = "venue-bulk")]
use super::account_locks::bulk_account_scope;
#[cfg(feature = "venue-lighter")]
use super::account_locks::lighter_account_scope;
use super::{
    account_locks::{LockMode, arcus_account_scope, hl_account_scope, lock_specs},
    app_harness::ProcessLockGuard,
    venue_port::live::LiveVenuePort,
};
use anyhow::{Result, ensure};
use std::path::Path;

/// Changing the state root resets both the order epochs and the daily loss baseline.
pub(crate) fn check_live_state_dir(dir: &Path) -> Result<()> {
    check_state_root(dir, Path::new("/var/lib/aleph-tx-pair-basis"))
}

fn check_state_root(dir: &Path, expected: &Path) -> Result<()> {
    ensure!(
        dir.as_os_str() == expected.as_os_str(),
        "live pair state requires --state-dir {}",
        expected.display()
    );
    ensure!(
        dir.symlink_metadata()?.is_dir() && dir.canonicalize()? == expected,
        "live pair state must be a real directory without symlinked components"
    );
    Ok(())
}

pub(crate) fn arcus_scope(network: &str, address: &str, index: u8) -> String {
    arcus_account_scope(network, address, index)
}
pub(crate) fn hl_scope(network: &str, account: &str) -> String {
    hl_account_scope(network, account)
}

pub(crate) fn lock_live<'a>(
    ports: impl IntoIterator<Item = &'a LiveVenuePort>,
) -> Result<Vec<ProcessLockGuard>> {
    lock_scopes(ports.into_iter().map(live_scope))
}

pub(crate) fn live_scope(p: &LiveVenuePort) -> String {
    match p {
        LiveVenuePort::Hyperliquid(hl) => hl_scope("mainnet", hl.account_address()),
        LiveVenuePort::Arcus(arc) => {
            let (address, index) = arc.account_key();
            arcus_scope("mainnet", address, index)
        }
        #[cfg(feature = "venue-bulk")]
        LiveVenuePort::Bulk(bulk) => bulk_account_scope("mainnet", bulk.account_pubkey()),
        #[cfg(feature = "venue-lighter")]
        LiveVenuePort::Lighter(lt) => lighter_account_scope(lt.domain_label(), lt.account_index()),
    }
}

pub(crate) fn lock_scopes(
    scopes: impl IntoIterator<Item = String>,
) -> Result<Vec<ProcessLockGuard>> {
    lock_specs(scopes.into_iter().map(|s| (s, LockMode::Exclusive)))
}

#[cfg(test)]
fn lock_at(root: &Path, scopes: impl IntoIterator<Item = String>) -> Result<Vec<ProcessLockGuard>> {
    super::account_locks::lock_specs_at(root, scopes.into_iter().map(|s| (s, LockMode::Exclusive)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn live_state_requires_the_existing_canonical_directory_without_creating_it() -> Result<()> {
        let root = std::env::temp_dir()
            .canonicalize()?
            .join(format!("pb-state-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&root)?;
        let expected = root.join("state");
        assert!(check_state_root(&expected, &expected).is_err());
        assert!(!expected.exists());
        std::fs::create_dir(&expected)?;
        check_state_root(&expected, &expected)?;
        assert!(check_state_root(&root, &expected).is_err());
        assert!(check_state_root(&expected.join("."), &expected).is_err());
        assert!(check_state_root(&expected.join("../state"), &expected).is_err());
        assert!(std::fs::read_dir(&expected)?.next().is_none());
        let file = root.join("file");
        std::fs::write(&file, b"synthetic")?;
        assert!(check_state_root(&file, &file).is_err());
        #[cfg(unix)]
        {
            let link = root.join("alias");
            std::os::unix::fs::symlink(&expected, &link)?;
            assert!(check_state_root(&link, &expected).is_err());
            assert!(check_state_root(&link, &link).is_err());
            std::fs::create_dir(expected.join("child"))?;
            let child = link.join("child");
            assert!(check_state_root(&child, &child).is_err());
        }
        std::fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    #[cfg(unix)]
    fn account_lock_root_requires_a_real_private_directory() -> Result<()> {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let dir = std::env::temp_dir()
            .canonicalize()?
            .join(format!("pb-lock-test-{}", uuid::Uuid::new_v4()));
        let root = dir.join("locks");
        let key = "c".repeat(64);
        assert!(lock_at(&root, [key.clone()]).is_err());
        assert!(!dir.exists());
        std::fs::create_dir_all(&root)?;
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o750))?;
        assert!(lock_at(&root, [key.clone()]).is_err());
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700))?;
        let alias = dir.join("alias");
        symlink(&dir, &alias)?;
        assert!(lock_at(&alias.join("locks"), [key.clone()]).is_err());
        assert!(std::fs::read_dir(&root)?.next().is_none());
        let target = dir.join("target");
        symlink(&target, root.join(&key))?;
        assert!(lock_at(&root, [key]).is_err());
        assert!(!target.exists());
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[test]
    fn account_locks_deduplicate_and_unwind_partial_acquisition() {
        let root = std::env::temp_dir()
            .canonicalize()
            .unwrap()
            .join(format!("pb-lock-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&root).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        let a = "a".repeat(64);
        let b = "b".repeat(64);
        let held = lock_at(&root, [b.clone(), b.clone()]).unwrap();
        assert_eq!(held.len(), 1);
        assert!(lock_at(&root, [b.clone(), a.clone()]).is_err());
        drop(lock_at(&root, [a.clone()]).unwrap());
        drop(held);
        drop(lock_at(&root, [a, b]).unwrap());
        assert_eq!(hl_scope("mainnet", "MOCK"), hl_scope("mainnet", "mock"));
        assert_ne!(
            arcus_scope("mainnet", "mock", 1),
            arcus_scope("mainnet", "mock", 2)
        );
        std::fs::remove_dir_all(root).unwrap();
    }
}
