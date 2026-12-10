use super::LighterWsOp;
use anyhow::Result;

impl LighterWsOp {
    /// Construct and validate a single `jsonapi/sendtx` operation.
    pub fn send_tx(
        tx_type: u8,
        tx_info: serde_json::Value,
        client_order_index: Option<i64>,
        is_cancel: bool,
    ) -> Result<Self> {
        Self::send_tx_with_tag(tx_type, tx_info, client_order_index, is_cancel, None)
    }

    /// The transport echoes this process-local tag on every outcome, including unsent failures.
    pub(in crate::exchanges::lighter) fn send_tx_with_tag(
        tx_type: u8,
        tx_info: serde_json::Value,
        client_order_index: Option<i64>,
        is_cancel: bool,
        local_request_tag: Option<String>,
    ) -> Result<Self> {
        let op = Self::SendTx {
            tx_type,
            tx_info,
            client_order_index,
            local_request_tag,
            is_cancel,
        };
        op.validate()?;
        Ok(op)
    }

    /// Construct and validate a batched `jsonapi/sendtxbatch` operation (1..=50 transactions).
    pub fn send_tx_batch(
        tx_types: Vec<u8>,
        tx_infos: Vec<serde_json::Value>,
        is_cancel: bool,
    ) -> Result<Self> {
        let op = Self::SendTxBatch {
            tx_types,
            tx_infos,
            is_cancel,
        };
        op.validate()?;
        Ok(op)
    }
}
