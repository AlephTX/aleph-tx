use super::{ArcusMakerOms, ArcusOrderSnap, OrderIdentityLookup};
use anyhow::{Result, ensure};

/// REST list rows can name a client ID, a venue ID, or both. A conflicting
/// candidate invalidates the list evidence even when another row would match.
pub(super) fn matching_order_row<'a>(
    rows: &'a [ArcusOrderSnap],
    oms: &mut ArcusMakerOms,
    seq: u64,
    cid: &str,
    bound_oid: Option<&str>,
) -> Result<Option<&'a ArcusOrderSnap>> {
    let expected_oid = bound_oid.or_else(|| {
        rows.iter()
            .find(|row| row.client_id.as_deref() == Some(cid))
            .map(|row| row.order_id.as_str())
    });
    let Some(expected) = expected_oid else {
        return Ok(None);
    };
    let mut matched: Option<&ArcusOrderSnap> = None;
    for row in rows {
        if row.client_id.as_deref() != Some(cid) && row.order_id != expected {
            continue;
        }
        let identity =
            oms.lookup_order_identity(row.client_id.as_deref().or(Some(cid)), Some(&row.order_id));
        if let OrderIdentityLookup::Conflict {
            by_client_id,
            by_order_id,
        } = identity
        {
            oms.mark_identity_conflict(by_client_id, by_order_id);
        }
        ensure!(
            !expected.trim().is_empty()
                && row.order_id == expected
                && row.client_id.as_deref().is_none_or(|id| id == cid)
                && identity == OrderIdentityLookup::Matched(seq),
            "conflicting Arcus order identity in reconciliation list"
        );
        ensure!(
            matched.is_none_or(|prev| prev.status.eq_ignore_ascii_case(&row.status)
                && prev.remaining_qty == row.remaining_qty
                && prev.filled_qty == row.filled_qty),
            "conflicting Arcus order state in reconciliation list"
        );
        matched.get_or_insert(row);
    }
    Ok(matched)
}
