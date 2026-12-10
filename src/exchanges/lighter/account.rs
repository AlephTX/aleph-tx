use anyhow::{Context, Result, ensure};
use rust_decimal::Decimal;
use serde::Deserialize;

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct AccountPosition {
    pub(crate) market_id: i64,
    pub(crate) symbol: String,
    pub(crate) sign: i8,
    pub(crate) position: String,
    #[serde(default)]
    pub(crate) unrealized_pnl: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct AccountSummary {
    pub(crate) index: i64,
    #[serde(default)]
    pub(crate) account_type: Option<i64>,
    #[serde(default)]
    pub(crate) collateral: Option<String>,
    #[serde(default)]
    pub(crate) available_balance: Option<String>,
    #[serde(default)]
    pub(crate) total_asset_value: Option<String>,
    pub(crate) positions: Vec<AccountPosition>,
    #[serde(default)]
    pub(crate) transaction_time: u64,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct AccountSummaries {
    pub(crate) code: i32,
    pub(crate) accounts: Vec<AccountSummary>,
}

impl AccountSummaries {
    pub(crate) fn account(self, index: i64) -> Result<AccountSummary> {
        ensure!(
            self.code == 200,
            "Lighter account response code {}",
            self.code
        );
        let mut rows = self.accounts.into_iter().filter(|row| row.index == index);
        let account = rows.next().context("missing requested Lighter account")?;
        ensure!(rows.next().is_none(), "duplicate Lighter account");
        Ok(account)
    }
}

impl AccountSummary {
    pub(crate) fn market_position(&self, market_id: i64, symbol: &str) -> Result<Decimal> {
        let mut rows = self.positions.iter().filter(|p| p.market_id == market_id);
        let Some(row) = rows.next() else {
            return Ok(Decimal::ZERO);
        };
        ensure!(rows.next().is_none(), "duplicate Lighter market position");
        signed_position(&row.position, row.sign, &row.symbol, symbol)
    }

    /// A reported total includes unrealized PnL. Collateral cannot override it.
    pub(crate) fn reported_equity(&self) -> Result<Option<f64>> {
        self.total_asset_value
            .as_deref()
            .map(|raw| {
                let total: f64 = raw.parse().context("invalid Lighter total_asset_value")?;
                ensure!(
                    total.is_finite() && total > 0.0,
                    "non-positive or non-finite Lighter equity"
                );
                Ok(total)
            })
            .transpose()
    }
}

pub(super) fn signed_position(
    raw: &str,
    sign: i8,
    symbol: &str,
    expected: &str,
) -> Result<Decimal> {
    let size = Decimal::from_str_exact(raw)?;
    ensure!(
        symbol == expected
            && size >= Decimal::ZERO
            && (matches!(sign, -1 | 1) || (sign == 0 && size.is_zero())),
        "Invalid Lighter position snapshot"
    );
    Ok(size * Decimal::from(sign))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn account_requires_unique_identity_and_explicit_positions() {
        let row = json!({"index": 9, "positions": []});
        for rows in [
            json!([]),
            json!([row.clone(), row.clone()]),
            json!([{"index":8,"positions":[]}]),
        ] {
            let response: AccountSummaries =
                serde_json::from_value(json!({"code":200,"accounts":rows})).unwrap();
            assert!(response.account(9).is_err());
        }
        assert!(serde_json::from_value::<AccountSummary>(json!({"index":9})).is_err());
        let pos = json!({"market_id":4,"sign":1,"position":"1","symbol":"SYNTH"});
        let acct: AccountSummary =
            serde_json::from_value(json!({"index":9,"positions":[pos.clone(),pos]})).unwrap();
        assert!(acct.market_position(4, "SYNTH").is_err());
        assert_eq!(acct.market_position(5, "OTHER").unwrap(), Decimal::ZERO);
    }

    #[test]
    fn reported_total_cannot_be_replaced_with_positive_collateral() {
        let value = json!({"index":9,"positions":[],"collateral":"100"});
        for raw in ["0", "-1", "NaN", "inf", "invalid", ""] {
            let mut row = value.clone();
            row["total_asset_value"] = json!(raw);
            let acct: AccountSummary = serde_json::from_value(row).unwrap();
            assert!(acct.reported_equity().is_err());
        }
        let acct: AccountSummary = serde_json::from_value(value).unwrap();
        assert_eq!(acct.reported_equity().unwrap(), None);
    }
}
