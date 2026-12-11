use super::{print, read_replay};
use aleph_tx::{
    capture::CaptureConfig,
    funding_evidence::{self as hyperliquid, lighter, publication::Publication},
    strategy::relative_value::WitnessedSettlement,
};
use anyhow::{Context, Result, ensure};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

#[derive(Deserialize)]
struct ArchivedProof<P, R> {
    policy: P,
    raw: R,
    publication: Option<Publication>,
}

type HyperliquidProof = ArchivedProof<hyperliquid::Policy, hyperliquid::RawEvidence>;
type LighterProof = ArchivedProof<lighter::Policy, lighter::RawEvidence>;

fn parse_archives<P: serde::de::DeserializeOwned>(
    raw: &serde_json::value::RawValue,
) -> Result<(bool, Vec<P>)> {
    let trimmed = raw.get().trim_start();
    if trimmed.starts_with('[') {
        let proofs: Vec<P> = serde_json::from_str(trimmed)?;
        ensure!(!proofs.is_empty(), "funding publication batch is empty");
        Ok((true, proofs))
    } else {
        Ok((false, vec![serde_json::from_str(trimmed)?]))
    }
}

fn read_archives<P: serde::de::DeserializeOwned>(path: &str) -> Result<(bool, Vec<P>)> {
    let raw: Box<serde_json::value::RawValue> = read_replay(path)?;
    parse_archives(&raw)
}

pub(super) async fn collect(
    venue: &str,
    policy: &str,
    first: u64,
    last: u64,
    observe: bool,
) -> Result<()> {
    match (venue, observe) {
        ("lighter", true) => print(&lighter::observe(&read_replay(policy)?, first).await?),
        ("lighter", false) => print(&lighter::collect(&read_replay(policy)?, first, last).await?),
        ("hyperliquid", true) => print(&hyperliquid::observe(&read_replay(policy)?, first).await?),
        ("hyperliquid", false) => {
            print(&hyperliquid::collect(&read_replay(policy)?, first, last).await?)
        }
        _ => anyhow::bail!("funding proofs support lighter and hyperliquid"),
    }
}

pub(super) fn audit(venue: &str, file: &str) -> Result<()> {
    match venue {
        "lighter" => print(&audit_lighter(&read_replay(file)?, false)?),
        "hyperliquid" => print(&audit_hyperliquid(&read_replay(file)?, false)?),
        _ => anyhow::bail!("funding audits support lighter and hyperliquid"),
    }
}

fn set_availability<T: Serialize>(
    witnesses: &mut [WitnessedSettlement],
    publication: Option<&Publication>,
    raw: &T,
    slots: (u64, u64),
    market_identity: bool,
    ledger_responses: usize,
    require_publication: bool,
) -> Result<()> {
    let Some(publication) = publication else {
        ensure!(
            !require_publication,
            "funding batch lacks a prospective publication receipt"
        );
        return Ok(());
    };
    let available =
        publication.availability_ms(raw, slots.0, slots.1, market_identity, ledger_responses)?;
    for witness in witnesses {
        ensure!(
            witness.at_ms == slots.0 && available >= witness.exchange_time_ms,
            "publication receipt precedes settlement or belongs to another slot"
        );
        witness.available_at_ms = Some(available);
    }
    Ok(())
}

fn audit_lighter(archive: &LighterProof, prospective: bool) -> Result<hyperliquid::Audit> {
    let mut audit = lighter::reconcile(&archive.policy, &archive.raw)?;
    let raw = &archive.raw;
    set_availability(
        &mut audit.witnessed_settlements,
        archive.publication.as_ref(),
        raw,
        (raw.first_slot_ms, raw.last_slot_ms),
        true,
        raw.public_ledger.len(),
        prospective,
    )?;
    Ok(audit)
}

fn audit_hyperliquid(archive: &HyperliquidProof, prospective: bool) -> Result<hyperliquid::Audit> {
    let mut audit = hyperliquid::reconcile(&archive.policy, &archive.raw)?;
    let raw = &archive.raw;
    set_availability(
        &mut audit.witnessed_settlements,
        archive.publication.as_ref(),
        raw,
        (raw.first_slot_ms, raw.last_slot_ms),
        false,
        raw.public_ledger.len(),
        prospective,
    )?;
    Ok(audit)
}

pub(super) fn attach(
    config: &mut CaptureConfig,
    lighter_path: &str,
    hyperliquid_path: &str,
) -> Result<()> {
    if lighter_path != "-" {
        let (prospective, proofs) = read_archives::<LighterProof>(lighter_path)?;
        let i = config
            .pair
            .legs
            .iter()
            .position(|leg| leg.venue == "lighter")
            .context("capture has no Lighter leg")?;
        let leg = &config.pair.legs[i];
        let witnesses = &mut config.witnessed_settlements[i];
        ensure!(witnesses.is_empty(), "Lighter witnesses already configured");
        for archive in proofs {
            ensure!(
                config.legs[i].lighter_market_id == Some(archive.policy.market_id)
                    && leg.market == archive.policy.symbol
                    && leg.funding.interval_ms == 3_600_000
                    && leg.funding.offset_ms == 0
                    && leg.base_per_contract == Decimal::ONE
                    && leg.settlement == "USDC",
                "Lighter proof does not match the replay contract or schedule"
            );
            witnesses.extend(audit_lighter(&archive, prospective)?.witnessed_settlements);
            config.funding_guard_ms = config.funding_guard_ms.max(archive.policy.funding_guard_ms);
        }
        validate_attached(witnesses, prospective)?;
    }
    if hyperliquid_path != "-" {
        let (prospective, proofs) = read_archives::<HyperliquidProof>(hyperliquid_path)?;
        let market = &proofs[0].policy.coin;
        let venue_id = proofs[0].policy.venue_id()?;
        let i = config
            .pair
            .legs
            .iter()
            .position(|leg| leg.venue == venue_id && &leg.market == market)
            .context("capture has no matching Hyperliquid funding venue and coin")?;
        let leg = &config.pair.legs[i];
        let witnesses = &mut config.witnessed_settlements[i];
        ensure!(
            witnesses.is_empty(),
            "Hyperliquid witnesses already configured"
        );
        for archive in proofs {
            ensure!(
                leg.market == archive.policy.coin
                    && leg.funding.interval_ms == archive.policy.schedule.interval_ms
                    && leg.funding.offset_ms == archive.policy.schedule.offset_ms
                    && leg.base_per_contract == Decimal::ONE
                    && leg.settlement == "USDC",
                "Hyperliquid proof does not match the replay contract or schedule"
            );
            witnesses.extend(audit_hyperliquid(&archive, prospective)?.witnessed_settlements);
            config.funding_guard_ms = config.funding_guard_ms.max(archive.policy.funding_guard_ms);
        }
        validate_attached(witnesses, prospective)?;
    }
    Ok(())
}

fn validate_attached(witnesses: &mut [WitnessedSettlement], prospective: bool) -> Result<()> {
    ensure!(
        prospective || !witnesses.is_empty(),
        "no audited funding settlement to attach"
    );
    witnesses.sort_by_key(|witness| witness.at_ms);
    ensure!(
        witnesses
            .windows(2)
            .all(|pair| pair[0].at_ms < pair[1].at_ms),
        "duplicate audited funding settlement in batch"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json, value::RawValue};

    fn lighter_proof_json(first_slot_ms: u64) -> Value {
        json!({
            "policy": {
                "market_id": 1,
                "symbol": "ETH",
                "funding_guard_ms": 5_000,
                "cash_tolerance_quote": "0.01",
                "market_value_tolerance_per_base": "0.0001",
                "public_pool_indices": [281474976710654_u64]
            },
            "raw": {
                "first_slot_ms": first_slot_ms,
                "last_slot_ms": first_slot_ms,
                "market_id": 1,
                "symbol": "ETH",
                "market_history": {
                    "code": 200,
                    "resolution": "1h",
                    "fundings": []
                },
                "public_ledger": {
                    "281474976710654": {
                        "code": 200,
                        "position_fundings": [],
                        "next_cursor": null
                    }
                }
            },
            "publication": null
        })
    }

    #[test]
    fn read_archives_handles_lighter_public_ledger_single_and_batch() {
        let single_raw: Box<RawValue> =
            serde_json::from_str(&lighter_proof_json(10_000).to_string()).unwrap();
        let (prospective, single) = parse_archives::<LighterProof>(&single_raw).unwrap();
        assert!(!prospective);
        assert_eq!(single.len(), 1);
        assert!(single[0].raw.public_ledger.contains_key(&281474976710654));

        let batch_text = format!(
            "  \n{}",
            serde_json::to_string(&vec![
                lighter_proof_json(10_000),
                lighter_proof_json(13_600_000),
            ])
            .unwrap()
        );
        let dir = std::env::temp_dir().join(format!(
            "aleph_funding_cli_batch_{}_{}",
            std::process::id(),
            1u64
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let batch_path = dir.join("lighter_batch.json");
        std::fs::write(&batch_path, batch_text).unwrap();
        let (prospective, batch) =
            read_archives::<LighterProof>(batch_path.to_str().unwrap()).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(prospective);
        assert_eq!(batch.len(), 2);
        assert_eq!(batch[1].raw.first_slot_ms, 13_600_000);
        assert!(batch[1].raw.public_ledger.contains_key(&281474976710654));

        let empty_raw: Box<RawValue> = serde_json::from_str(" [] ").unwrap();
        let err = parse_archives::<LighterProof>(&empty_raw)
            .err()
            .expect("empty batch must fail");
        assert!(
            err.to_string()
                .contains("funding publication batch is empty")
        );

        for invalid_root in ["null", "123"] {
            let raw: Box<RawValue> = serde_json::from_str(invalid_root).unwrap();
            assert!(parse_archives::<LighterProof>(&raw).is_err());
        }
    }
}
