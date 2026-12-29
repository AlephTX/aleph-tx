use super::{ArcusFill, ArcusLegIntent, ArcusOrder, ArcusSide, arcus_sides_match};
use anyhow::{Context, Result, ensure};
use rust_decimal::Decimal;
use std::collections::HashMap;

pub(super) fn order_fill_totals(
    intent: &ArcusLegIntent,
    order: &ArcusOrder,
    fills: &[ArcusFill],
) -> Result<(Decimal, Decimal, Decimal)> {
    let mut seen_trade_ids: HashMap<&str, &ArcusFill> = HashMap::new();
    let mut fills_qty = Decimal::ZERO;
    let mut fills_notional = Decimal::ZERO;
    let mut fee_quote = Decimal::ZERO;
    for fill in fills {
        let matches = fill.order_id == order.order_id
            || fill.client_id.as_deref() == Some(intent.client_id.as_str());
        if !matches {
            continue;
        }
        ensure!(
            !fill.trade_id.trim().is_empty(),
            "Arcus fill for order {} has empty trade_id",
            order.order_id
        );
        ensure!(
            fill.market_id == intent.market_id,
            "Arcus fill {} disagrees with market_id",
            fill.trade_id
        );
        ensure!(
            fill.order_id == order.order_id && arcus_sides_match(fill.side, intent.side),
            "Arcus fill {} disagrees with order/side",
            fill.trade_id
        );
        ensure!(
            fill.client_id
                .as_deref()
                .is_none_or(|client_id| client_id == intent.client_id),
            "Arcus fill client ID differs from the journaled intent"
        );
        ensure!(
            fill.size > Decimal::ZERO && fill.price > Decimal::ZERO,
            "Arcus fill {} has non-positive size/price",
            fill.trade_id
        );
        let within_limit = match intent.side {
            ArcusSide::Buy => fill.price <= intent.limit_price,
            ArcusSide::Sell => fill.price >= intent.limit_price,
        };
        ensure!(
            within_limit,
            "Arcus fill {} exceeded the journaled IOC limit",
            fill.trade_id
        );
        if let Some(prev) = seen_trade_ids.insert(&fill.trade_id, fill) {
            ensure!(
                (prev.size, prev.price, prev.fee, prev.created_at)
                    == (fill.size, fill.price, fill.fee, fill.created_at),
                "Arcus duplicate trade_id {} disagrees on size/price, fee or timestamp",
                fill.trade_id
            );
            continue;
        }
        fills_qty = fills_qty
            .checked_add(fill.size)
            .context("Arcus fill quantity overflow")?;
        let notional = fill
            .size
            .checked_mul(fill.price)
            .context("Arcus fill notional overflow")?;
        fills_notional = fills_notional
            .checked_add(notional)
            .context("Arcus aggregate notional overflow")?;
        fee_quote = fee_quote
            .checked_add(fill.fee)
            .context("Arcus aggregate fee overflow")?;
    }
    Ok((fills_qty, fills_notional, fee_quote))
}

#[cfg(test)]
mod tests {
    use super::super::{ArcusLegPnlTracker, ArcusSubmitOutcome, verify_arcus_leg_terminal};
    use super::*;
    use crate::daily_loss::DailyLossGuard;
    use serde_json::json;

    #[test]
    fn verified_trade_fees_survive_restart_and_drive_the_usd_loss_guard() {
        let intent = ArcusLegIntent {
            market_id: 7,
            client_id: "syn-client".into(),
            side: ArcusSide::Buy,
            qty: Decimal::TWO,
            limit_price: Decimal::from(100),
            sent_at_us: 10_000_000,
            prev_inv_arc: Decimal::ZERO,
        };
        let order = ArcusOrder {
            order_id: "syn-order".into(),
            client_id: Some(intent.client_id.clone()),
            market_id: 7,
            side: intent.side,
            status: "filled".into(),
            price: intent.limit_price,
            cancel_reason: None,
            original_size: intent.qty,
            remaining_size: Decimal::ZERO,
            created_at: Some(intent.sent_at_us),
            updated_at: intent.sent_at_us + 2,
        };
        let trade = |id: &str, fee, time| ArcusFill {
            trade_id: id.into(),
            order_id: order.order_id.clone(),
            client_id: Some(intent.client_id.clone()),
            market_id: 7,
            side: intent.side,
            size: Decimal::ONE,
            price: intent.limit_price,
            fee,
            role: "maker".into(),
            created_at: time,
        };
        let charge = || trade("syn-a", Decimal::new(125, 2), order.updated_at - 1);
        let rebate = || trade("syn-b", Decimal::new(-25, 2), order.updated_at);
        let submit = ArcusSubmitOutcome::Ambiguous {
            reason: "synthetic missing acknowledgement".into(),
        };
        let verify = |rows: &[ArcusFill]| {
            verify_arcus_leg_terminal(
                &intent,
                &submit,
                None,
                &[],
                std::slice::from_ref(&order),
                rows,
                intent.qty,
            )
        };
        let rows = [charge(), rebate(), charge()];
        let proof = verify(&rows).unwrap().unwrap();
        assert_eq!(proof.arcus_fee_quote, Some(Decimal::ONE));
        assert!(verify(&rows[..1]).unwrap().is_none());
        let corrupt_inventory = ArcusLegIntent {
            prev_inv_arc: Decimal::MIN,
            ..intent.clone()
        };
        assert!(
            verify_arcus_leg_terminal(
                &corrupt_inventory,
                &submit,
                None,
                &[],
                std::slice::from_ref(&order),
                &rows,
                Decimal::MAX,
            )
            .unwrap_err()
            .to_string()
            .contains("inventory delta overflow")
        );
        assert!(
            verify(&[ArcusFill {
                size: Decimal::MAX,
                ..charge()
            }])
            .is_err()
        );
        for contradictory in [
            ArcusFill {
                fee: Decimal::ZERO,
                ..charge()
            },
            ArcusFill {
                created_at: order.updated_at,
                ..charge()
            },
        ] {
            assert!(verify(&[charge(), rebate(), contradictory]).is_err());
        }

        let mut ledger = ArcusLegPnlTracker::new(Decimal::ZERO, None);
        assert!(
            ledger
                .record_verified_fill(intent.side, &proof, "USDC")
                .is_err()
        );
        assert_eq!(ledger.position(), Decimal::ZERO);
        ledger
            .record_verified_fill(intent.side, &proof, "USD")
            .unwrap();
        let checkpoint = serde_json::to_value(&ledger).unwrap();
        // Older binaries read this same number when restoring the risk ledger.
        assert_eq!(checkpoint["estimated_fees_usd"].as_f64(), Some(1.0));
        let restored: ArcusLegPnlTracker = serde_json::from_value(checkpoint).unwrap();
        assert_eq!(restored.estimated_total_pnl_usd(100.0), Some(-1.0));
        let mut guard = DailyLossGuard::open(None, 0.009, 100.0, 1).unwrap();
        let mut model = ArcusLegPnlTracker::new(Decimal::ZERO, None);
        model.record_fill(true, intent.qty, intent.limit_price, 0.001);
        assert!(
            guard
                .check(100.0 + model.estimated_total_pnl_usd(100.0).unwrap(), 1)
                .is_ok()
        );
        assert!(
            guard
                .check(100.0 + restored.estimated_total_pnl_usd(100.0).unwrap(), 1)
                .is_err()
        );

        let mut legacy: ArcusLegPnlTracker = serde_json::from_value(json!({
            "position":"0", "avg_cost":"0", "realized_pnl_usd":5.0, "estimated_fees_usd":2.0, "resynced":false
        })).unwrap();
        assert_eq!(legacy.estimated_total_pnl_usd(100.0), Some(3.0));
        legacy
            .record_verified_fill(intent.side, &proof, "USD")
            .unwrap();
        assert_eq!(legacy.estimated_total_pnl_usd(100.0), Some(2.0));
    }
}
