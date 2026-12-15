//! Common account locks across pair_basis and arcus_xyz. Independent of journal roots.
use super::{app_harness::ProcessLockGuard, venue_port::live::LiveVenuePort};
use anyhow::{Result, ensure};
use sha2::{Digest, Sha256};
use std::{collections::BTreeSet, path::Path};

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
    digest(format!(
        "{network}/arcus/{}/{index}",
        address.to_ascii_lowercase()
    ))
}
pub(crate) fn hl_scope(network: &str, account: &str) -> String {
    digest(format!("{network}/hl/{}", account.to_ascii_lowercase()))
}
fn digest(scope: String) -> String {
    hex::encode(Sha256::digest(scope.as_bytes()))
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
        LiveVenuePort::Bulk(bulk) => digest(format!("mainnet/bulk/{}", bulk.account_pubkey())),
    }
}

pub(crate) fn lock_scopes(
    scopes: impl IntoIterator<Item = String>,
) -> Result<Vec<ProcessLockGuard>> {
    // A per-process override would defeat cross-route mutual exclusion on Oasis.
    #[cfg(target_os = "linux")]
    let root = Path::new("/var/lib/aleph-tx/locks");
    #[cfg(not(target_os = "linux"))]
    let configured = std::env::var_os("ALEPH_ACCOUNT_LOCK_DIR")
        .ok_or_else(|| anyhow::anyhow!("non-Linux account locks require ALEPH_ACCOUNT_LOCK_DIR"))?;
    #[cfg(not(target_os = "linux"))]
    let root = Path::new(&configured);
    lock_at(root, scopes)
}

fn lock_at(root: &Path, scopes: impl IntoIterator<Item = String>) -> Result<Vec<ProcessLockGuard>> {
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
    scopes
        .into_iter()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .map(|key| {
            ensure!(
                key.len() == 64 && key.bytes().all(|b| b.is_ascii_hexdigit()),
                "invalid account lock scope"
            );
            let path = root.join(key);
            ensure!(!path.is_symlink(), "symlinked account lock");
            ProcessLockGuard::acquire(path)
        })
        .collect()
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
