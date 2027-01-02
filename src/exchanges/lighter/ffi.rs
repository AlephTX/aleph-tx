//! Feature and platform gate for the pinned Linux x86-64 Lighter signer.
//!
//! When built with `--no-default-features` (without `venue-lighter`) or on
//! non-Linux/non-x86-64 hosts, `aleph-lighter-ffi` is not linked (zero Go
//! runtime / zero `lighter-signer-linux-amd64.so` `DT_NEEDED`), and signing
//! fails closed with a clear runtime error.

#[cfg(feature = "venue-lighter")]
pub use aleph_lighter_ffi::SignedTransaction;

#[cfg(not(feature = "venue-lighter"))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignedTransaction {
    pub tx_type: u8,
    pub tx_info: String,
    pub tx_hash: String,
}

#[cfg(test)]
mod test_mock {
    use super::SignedTransaction;
    use crate::exchanges::lighter::valid_market_id;

    #[allow(clippy::too_many_arguments)]
    pub(super) fn create_order(
        api_key_index: i64,
        account_index: i64,
        market_index: i64,
        client_order_index: i64,
        base_amount: i64,
        price: u32,
        is_ask: bool,
        order_type: u8,
        time_in_force: u8,
        reduce_only: bool,
        trigger_price: u32,
        order_expiry: i64,
        nonce: i64,
    ) -> Result<SignedTransaction, String> {
        std::ffi::c_int::try_from(price)
            .map_err(|_| "Lighter order price exceeds C int range (i32::MAX)".to_string())?;
        std::ffi::c_int::try_from(trigger_price)
            .map_err(|_| "Lighter trigger price exceeds C int range (i32::MAX)".to_string())?;
        if !valid_market_id(market_index) {
            return Err("Invalid Lighter market ID".into());
        }
        let tx_info = serde_json::json!({
            "AccountIndex": account_index,
            "ApiKeyIndex": api_key_index,
            "MarketIndex": market_index,
            "ClientOrderIndex": client_order_index,
            "BaseAmount": base_amount,
            "Price": price,
            "IsAsk": u8::from(is_ask),
            "Type": order_type,
            "TimeInForce": time_in_force,
            "ReduceOnly": u8::from(reduce_only),
            "OrderExpiry": order_expiry,
            "Nonce": nonce,
        })
        .to_string();
        Ok(SignedTransaction {
            tx_type: 14,
            tx_info,
            tx_hash: format!("mock-create-{api_key_index}-{nonce}-{client_order_index}"),
        })
    }

    pub(super) fn cancel_order(
        api_key_index: i64,
        account_index: i64,
        market_index: i64,
        order_index: i64,
        nonce: i64,
    ) -> Result<SignedTransaction, String> {
        if !valid_market_id(market_index) {
            return Err("Invalid Lighter market ID".into());
        }
        let tx_info = serde_json::json!({
            "AccountIndex": account_index,
            "ApiKeyIndex": api_key_index,
            "MarketIndex": market_index,
            "Index": order_index,
            "Nonce": nonce,
        })
        .to_string();
        Ok(SignedTransaction {
            tx_type: 15,
            tx_info,
            tx_hash: format!("mock-cancel-{api_key_index}-{nonce}-{order_index}"),
        })
    }

    pub(super) fn auth_token(api_key_index: i64, account_index: i64, deadline_secs: i64) -> String {
        format!("{deadline_secs}:{account_index}:{api_key_index}:mock")
    }
}

#[cfg(all(
    feature = "venue-lighter",
    target_os = "linux",
    target_arch = "x86_64",
    not(test)
))]
pub use aleph_lighter_ffi::LighterSigner;

#[cfg(all(
    feature = "venue-lighter",
    target_os = "linux",
    target_arch = "x86_64",
    test
))]
mod native_test_shim {
    use super::SignedTransaction;

    const OFFLINE_ERROR: &str = "Lighter native signer is uninitialized (offline_for_test)";

    enum SignerKind {
        Native(aleph_lighter_ffi::LighterSigner),
        Offline,
        Mock {
            api_key_index: i64,
            account_index: i64,
        },
    }

    pub struct LighterSigner(SignerKind);

    impl LighterSigner {
        pub(crate) fn offline_for_test() -> Self {
            Self(SignerKind::Offline)
        }

        pub(crate) fn mock_for_test(api_key_index: i64, account_index: i64) -> Self {
            Self(SignerKind::Mock {
                api_key_index,
                account_index,
            })
        }

        pub fn new(
            base_url: &str,
            private_key: &str,
            chain_id: i32,
            api_key_index: i64,
            account_index: i64,
        ) -> Result<Self, String> {
            aleph_lighter_ffi::LighterSigner::new(
                base_url,
                private_key,
                chain_id,
                api_key_index,
                account_index,
            )
            .map(SignerKind::Native)
            .map(Self)
        }

        #[allow(clippy::too_many_arguments)]
        pub fn sign_create_order(
            &self,
            market_index: impl Into<i64>,
            client_order_index: i64,
            base_amount: i64,
            price: u32,
            is_ask: bool,
            order_type: u8,
            time_in_force: u8,
            reduce_only: bool,
            trigger_price: u32,
            order_expiry: i64,
            nonce: i64,
        ) -> Result<SignedTransaction, String> {
            match &self.0 {
                SignerKind::Native(inner) => inner.sign_create_order(
                    market_index,
                    client_order_index,
                    base_amount,
                    price,
                    is_ask,
                    order_type,
                    time_in_force,
                    reduce_only,
                    trigger_price,
                    order_expiry,
                    nonce,
                ),
                SignerKind::Offline => Err(OFFLINE_ERROR.into()),
                SignerKind::Mock {
                    api_key_index,
                    account_index,
                } => super::test_mock::create_order(
                    *api_key_index,
                    *account_index,
                    market_index.into(),
                    client_order_index,
                    base_amount,
                    price,
                    is_ask,
                    order_type,
                    time_in_force,
                    reduce_only,
                    trigger_price,
                    order_expiry,
                    nonce,
                ),
            }
        }

        pub fn sign_cancel_order(
            &self,
            market_index: impl Into<i64>,
            order_index: i64,
            nonce: i64,
        ) -> Result<SignedTransaction, String> {
            match &self.0 {
                SignerKind::Native(inner) => {
                    inner.sign_cancel_order(market_index, order_index, nonce)
                }
                SignerKind::Offline => Err(OFFLINE_ERROR.into()),
                SignerKind::Mock {
                    api_key_index,
                    account_index,
                } => super::test_mock::cancel_order(
                    *api_key_index,
                    *account_index,
                    market_index.into(),
                    order_index,
                    nonce,
                ),
            }
        }

        pub fn create_auth_token(&self, deadline_secs: i64) -> Result<String, String> {
            match &self.0 {
                SignerKind::Native(inner) => inner.create_auth_token(deadline_secs),
                SignerKind::Offline => Err(OFFLINE_ERROR.into()),
                SignerKind::Mock {
                    api_key_index,
                    account_index,
                } => Ok(super::test_mock::auth_token(
                    *api_key_index,
                    *account_index,
                    deadline_secs,
                )),
            }
        }
    }
}
#[cfg(all(
    feature = "venue-lighter",
    target_os = "linux",
    target_arch = "x86_64",
    test
))]
pub use native_test_shim::*;

#[cfg(not(all(feature = "venue-lighter", target_os = "linux", target_arch = "x86_64")))]
mod unavailable {
    use super::SignedTransaction;

    const ERROR: &str = "Lighter signing requires the venue-lighter feature and the pinned Linux x86-64 signer; this build supports offline or non-Lighter execution only";

    pub struct LighterSigner {
        #[cfg(test)]
        mock_identity: Option<(i64, i64)>,
    }

    impl LighterSigner {
        #[cfg(test)]
        pub(crate) fn offline_for_test() -> Self {
            Self {
                mock_identity: None,
            }
        }

        #[cfg(test)]
        pub(crate) fn mock_for_test(api_key_index: i64, account_index: i64) -> Self {
            Self {
                mock_identity: Some((api_key_index, account_index)),
            }
        }

        pub fn new(_: &str, _: &str, _: i32, _: i64, _: i64) -> Result<Self, String> {
            Err(ERROR.into())
        }

        #[allow(clippy::too_many_arguments)]
        pub fn sign_create_order(
            &self,
            market_index: impl Into<i64>,
            client_order_index: i64,
            base_amount: i64,
            price: u32,
            is_ask: bool,
            order_type: u8,
            time_in_force: u8,
            reduce_only: bool,
            trigger_price: u32,
            order_expiry: i64,
            nonce: i64,
        ) -> Result<SignedTransaction, String> {
            std::ffi::c_int::try_from(price)
                .map_err(|_| "Lighter order price exceeds C int range (i32::MAX)".to_string())?;
            std::ffi::c_int::try_from(trigger_price)
                .map_err(|_| "Lighter trigger price exceeds C int range (i32::MAX)".to_string())?;
            #[cfg(test)]
            if let Some((api_key_index, account_index)) = self.mock_identity {
                return super::test_mock::create_order(
                    api_key_index,
                    account_index,
                    market_index.into(),
                    client_order_index,
                    base_amount,
                    price,
                    is_ask,
                    order_type,
                    time_in_force,
                    reduce_only,
                    trigger_price,
                    order_expiry,
                    nonce,
                );
            }
            let _ = (
                market_index,
                client_order_index,
                base_amount,
                price,
                is_ask,
                order_type,
                time_in_force,
                reduce_only,
                trigger_price,
                order_expiry,
                nonce,
            );
            Err(ERROR.into())
        }

        pub fn sign_cancel_order(
            &self,
            market_index: impl Into<i64>,
            order_index: i64,
            nonce: i64,
        ) -> Result<SignedTransaction, String> {
            #[cfg(test)]
            if let Some((api_key_index, account_index)) = self.mock_identity {
                return super::test_mock::cancel_order(
                    api_key_index,
                    account_index,
                    market_index.into(),
                    order_index,
                    nonce,
                );
            }
            let _ = (market_index, order_index, nonce);
            Err(ERROR.into())
        }

        pub fn create_auth_token(&self, deadline_secs: i64) -> Result<String, String> {
            #[cfg(test)]
            if let Some((api_key_index, account_index)) = self.mock_identity {
                return Ok(super::test_mock::auth_token(
                    api_key_index,
                    account_index,
                    deadline_secs,
                ));
            }
            let _ = deadline_secs;
            Err(ERROR.into())
        }
    }

    #[test]
    fn unsupported_platform_or_feature_fails_closed() {
        assert!(LighterSigner::new("", "", 304, 0, 0).is_err());
    }
}
#[cfg(not(all(feature = "venue-lighter", target_os = "linux", target_arch = "x86_64")))]
pub use unavailable::*;
