//! Account-level passive Dead Man's Switch (DMS) supervision shared across live
//! Hyperliquid (Core/TradeXYZ/Entropy) and Arcus ports on the same trading account.
//!
//! Guarantees at most ONE exchange-side `scheduleCancel` lease per account across a
//! multi-slot portfolio and enforces fail-closed disarm refusal unless `clean_flat_verified`.

use crate::daily_loss::utc_day_from_ms;
use crate::exchanges::arcus::{
    Account as ArcusAccount, ArcusTrading, CancelLease, CancelLeasePolicy,
};
use crate::exchanges::hyperliquid::{
    HlCancelLeaseConfig, HlCancelLeaseSupervisor, HlScheduleCancelClient, HyperliquidTrading,
};
use anyhow::{Result, bail};
use std::collections::BTreeMap;
use std::sync::OnceLock;
use std::time::{Duration, Instant};
use tokio::sync::Mutex as AsyncMutex;

static SHARED_HL_DMS: OnceLock<AsyncMutex<BTreeMap<String, HlCancelLeaseSupervisor>>> =
    OnceLock::new();
static SHARED_ARCUS_DMS: OnceLock<AsyncMutex<BTreeMap<(String, u8), CancelLease>>> =
    OnceLock::new();

fn lease_may_exist<K: Ord, V>(registry: &OnceLock<AsyncMutex<BTreeMap<K, V>>>, key: K) -> bool {
    registry
        .get()
        .is_some_and(|leases| leases.try_lock().map_or(true, |map| map.contains_key(&key)))
}

pub(super) fn hl_lease_may_exist(address: &str) -> bool {
    lease_may_exist(&SHARED_HL_DMS, address.to_ascii_lowercase())
}

pub(super) fn arcus_lease_may_exist(account: &ArcusAccount) -> bool {
    lease_may_exist(
        &SHARED_ARCUS_DMS,
        (account.address().to_ascii_lowercase(), account.index()),
    )
}

fn default_arcus_dms_policy() -> CancelLeasePolicy {
    CancelLeasePolicy {
        lifetime: Duration::from_secs(60),
        refresh_after: Duration::from_secs(20),
        stop_before_expiry: Duration::from_secs(15),
        max_clock_step: Duration::from_secs(5),
    }
}

async fn ensure_hl_dms_in_map(
    map: &mut BTreeMap<String, HlCancelLeaseSupervisor>,
    account_address: &str,
    client: &impl HlScheduleCancelClient,
    now_ms: u64,
    now_mono: Instant,
) -> Result<()> {
    let key = account_address.to_ascii_lowercase();
    let today = utc_day_from_ms(now_ms);
    let sup = match map.get_mut(&key) {
        Some(existing) => existing,
        None => {
            let cfg = HlCancelLeaseConfig::high_safety(format!("pair_basis_hl:{key}"), 0);
            let created = HlCancelLeaseSupervisor::new(cfg, today)?;
            map.entry(key).or_insert(created)
        }
    };
    if !sup.allows_new_exposure(now_mono, today) || sup.needs_renewal(now_mono) {
        sup.arm_or_renew(client, now_ms, now_mono, today).await?;
    }
    Ok(())
}

async fn disarm_hl_dms_in_map(
    map: &mut BTreeMap<String, HlCancelLeaseSupervisor>,
    account_address: &str,
    client: &impl HlScheduleCancelClient,
    clean_flat_verified: bool,
) -> Result<()> {
    let key = account_address.to_ascii_lowercase();
    let Some(sup) = map.get_mut(&key) else {
        if !clean_flat_verified {
            bail!(
                "refusing to disarm Hyperliquid passive DMS for {key}: clean_flat_verified=false"
            );
        }
        return Ok(());
    };
    sup.disarm_after_clean_shutdown(client, clean_flat_verified)
        .await?;
    map.remove(&key);
    Ok(())
}

pub(super) async fn ensure_hl_passive_dms_armed(
    account_address: &str,
    trading: &HyperliquidTrading,
    now_ms: u64,
) -> Result<()> {
    let registry = SHARED_HL_DMS.get_or_init(|| AsyncMutex::new(BTreeMap::new()));
    let mut map = registry.lock().await;
    ensure_hl_dms_in_map(&mut map, account_address, trading, now_ms, Instant::now()).await
}

pub(super) async fn disarm_hl_passive_dms_after_clean_shutdown(
    account_address: &str,
    trading: &HyperliquidTrading,
    clean_flat_verified: bool,
) -> Result<()> {
    let registry = SHARED_HL_DMS.get_or_init(|| AsyncMutex::new(BTreeMap::new()));
    let mut map = registry.lock().await;
    disarm_hl_dms_in_map(&mut map, account_address, trading, clean_flat_verified).await
}

pub(super) async fn ensure_arcus_passive_dms_armed(
    account: &ArcusAccount,
    trading: &ArcusTrading,
) -> Result<()> {
    let key = (account.address().to_ascii_lowercase(), account.index());
    let registry = SHARED_ARCUS_DMS.get_or_init(|| AsyncMutex::new(BTreeMap::new()));
    let mut map = registry.lock().await;
    let lease = match map.get_mut(&key) {
        Some(existing) => existing,
        None => {
            let created = CancelLease::new(account.clone(), None, default_arcus_dms_policy())?;
            map.entry(key).or_insert(created)
        }
    };
    let now_mono = Instant::now();
    if lease.requires_reconciliation(now_mono) {
        bail!("Arcus passive DMS lease requires reconciliation before placing resting orders");
    }
    if !lease.allows_new_exposure(now_mono) || lease.needs_renewal(now_mono) {
        trading.renew_cancel_lease(lease).await?;
    }
    Ok(())
}

pub(super) async fn disarm_arcus_passive_dms_after_clean_shutdown(
    account: &ArcusAccount,
    trading: &ArcusTrading,
    clean_flat_verified: bool,
) -> Result<()> {
    if !clean_flat_verified {
        bail!(
            "refusing to disarm Arcus passive DMS for {}:{} when clean_flat_verified=false",
            account.address(),
            account.index()
        );
    }
    let key = (account.address().to_ascii_lowercase(), account.index());
    let registry = SHARED_ARCUS_DMS.get_or_init(|| AsyncMutex::new(BTreeMap::new()));
    let mut map = registry.lock().await;
    if map.contains_key(&key) {
        trading.schedule_cancel(None, None).await?;
        map.remove(&key);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use std::sync::Mutex;

    #[derive(Default)]
    struct MockHlDmsClient {
        calls: Mutex<Vec<Option<u64>>>,
    }

    #[async_trait]
    impl HlScheduleCancelClient for MockHlDmsClient {
        async fn schedule_cancel(&self, time_ms: Option<u64>) -> Result<()> {
            self.calls.lock().unwrap().push(time_ms);
            Ok(())
        }
    }

    #[test]
    fn disarm_gate_distinguishes_absent_lease_from_busy_registry() {
        let registry = OnceLock::<AsyncMutex<BTreeMap<u8, ()>>>::new();
        assert!(!lease_may_exist(&registry, 1));
        let map = registry.get_or_init(|| AsyncMutex::new(BTreeMap::new()));
        let mut guard = map.try_lock().unwrap();
        assert!(lease_may_exist(&registry, 1));
        guard.insert(1, ());
        drop(guard);
        assert!(lease_may_exist(&registry, 1));
        assert!(!lease_may_exist(&registry, 2));
    }

    #[tokio::test]
    async fn hl_account_dms_shares_one_lease_and_refuses_dirty_disarm() {
        let client = MockHlDmsClient::default();
        let mut map = BTreeMap::new();
        let now_ms = 1_750_000_000_000_u64;
        let t0 = Instant::now();
        ensure_hl_dms_in_map(&mut map, "0xAbCd", &client, now_ms, t0)
            .await
            .unwrap();
        // Second slot on the same account (case-insensitive) reuses the active lease with zero extra RPCs.
        ensure_hl_dms_in_map(
            &mut map,
            "0xabcd",
            &client,
            now_ms + 1_000,
            t0 + Duration::from_secs(1),
        )
        .await
        .unwrap();
        assert_eq!(client.calls.lock().unwrap().len(), 1);
        assert!(client.calls.lock().unwrap()[0].is_some());

        // Dirty shutdown MUST refuse disarm and leave exchange-side DMS armed.
        assert!(
            disarm_hl_dms_in_map(&mut map, "0xabcd", &client, false)
                .await
                .is_err()
        );
        assert_eq!(client.calls.lock().unwrap().len(), 1);

        // Verified clean shutdown sends schedule_cancel(None) once; duplicate slot disarm is a no-op.
        disarm_hl_dms_in_map(&mut map, "0xabcd", &client, true)
            .await
            .unwrap();
        disarm_hl_dms_in_map(&mut map, "0xABCD", &client, true)
            .await
            .unwrap();
        let calls = client.calls.lock().unwrap();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[1], None);
    }

    #[test]
    fn default_arcus_dms_policy_is_valid() {
        default_arcus_dms_policy().validate().unwrap();
    }
}
