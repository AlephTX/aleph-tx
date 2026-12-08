use super::model::*;
use super::signing::{HyperliquidSigner, L1Signature};
use super::ws_codec::HyperliquidWsOp;
use anyhow::{Context, Result, ensure};
use reqwest::Client;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::json;
use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::Mutex;

#[derive(Clone)]
pub struct HyperliquidInfo {
    client: Client,
    network: Network,
    base_url: String,
}

impl HyperliquidInfo {
    pub fn new(network: Network) -> Result<Self> {
        Ok(Self {
            client: Client::builder()
                .connect_timeout(Duration::from_secs(5))
                .timeout(Duration::from_secs(10))
                .redirect(reqwest::redirect::Policy::none())
                .retry(reqwest::retry::never())
                .user_agent("AlephTX/Hyperliquid")
                .build()?,
            network,
            base_url: network.base_url().to_owned(),
        })
    }

    #[cfg(test)]
    pub(crate) fn with_test_url(mut self, base_url: String) -> Self {
        self.client = Client::builder()
            .no_proxy()
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(10))
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .build()
            .expect("test hyperliquid no_proxy client");
        self.base_url = base_url;
        self
    }

    pub(crate) async fn info<T: DeserializeOwned>(&self, query: serde_json::Value) -> Result<T> {
        Ok(self
            .info_request(query)
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?)
    }

    pub(crate) fn info_request(&self, query: serde_json::Value) -> reqwest::RequestBuilder {
        self.client
            .post(format!("{}/info", self.base_url))
            .json(&query)
    }

    pub async fn perpetual_dexs(&self) -> Result<Vec<Option<PerpDex>>> {
        self.info(json!({"type": "perpDexs"})).await
    }

    /// Native core or a named HIP-3 deployer (e.g. Entropy's `io`).
    pub async fn perpetual_markets(&self, dex: Option<&str>) -> Result<Vec<PerpMarket>> {
        let dex = dex.unwrap_or("");
        let offset = if dex.is_empty() {
            0
        } else {
            resolve_perp_offset(dex, &self.perpetual_dexs().await?)?
        };
        let (meta, contexts): (PerpMeta, Vec<AssetContext>) = self
            .info(json!({"type": "metaAndAssetCtxs", "dex": dex}))
            .await?;
        parse_markets_for_dex(meta, contexts, dex, offset)
    }

    pub async fn l2_book(&self, coin: &str) -> Result<ValidatedBook> {
        ensure!(!coin.is_empty(), "Coin must not be empty");
        let book: L2Book = self.info(json!({"type": "l2Book", "coin": coin})).await?;
        ensure!(
            book.coin == coin,
            "Returned book belongs to a different coin"
        );
        book.validated_book()
    }

    pub async fn bbo(&self, coin: &str) -> Result<BestBidAsk> {
        Ok(self.l2_book(coin).await?.bbo)
    }

    /// Lightweight read to keep the HTTP/TLS connection pool warm across sparse opportunities.
    pub async fn warm_http(&self) -> Result<()> {
        let _status: serde_json::Value = self.info(json!({"type": "exchangeStatus"})).await?;
        Ok(())
    }

    /// Master/subaccount address, never substitute an approved agent's address.
    pub async fn account_state(&self, account_address: &str) -> Result<AccountState> {
        self.account_state_for_dex(account_address, "").await
    }

    pub async fn validate_agent(&self, signer: &HyperliquidSigner, account: &str) -> Result<()> {
        validate_hex(account, 20)?;
        let role: serde_json::Value = self
            .info(json!({"type": "userRole", "user": signer.address()}))
            .await?;
        ensure!(
            role["role"] == "agent"
                && role["data"]["user"]
                    .as_str()
                    .is_some_and(|user| user.eq_ignore_ascii_case(account)),
            "Hyperliquid signing key is not an approved agent for the configured account"
        );
        Ok(())
    }

    pub async fn account_state_for_dex(
        &self,
        account_address: &str,
        dex: &str,
    ) -> Result<AccountState> {
        validate_hex(account_address, 20)?;
        self.info(json!({"type": "clearinghouseState", "user": account_address, "dex": dex}))
            .await
    }

    pub async fn open_orders(&self, account_address: &str) -> Result<Vec<OpenOrder>> {
        self.open_orders_for_dex(account_address, "").await
    }

    pub async fn open_orders_for_dex(
        &self,
        account_address: &str,
        dex: &str,
    ) -> Result<Vec<OpenOrder>> {
        validate_hex(account_address, 20)?;
        self.info(json!({"type": "openOrders", "user": account_address, "dex": dex}))
            .await
    }

    /// Stable client IDs allow lookup after a response timeout without resubmission.
    pub async fn order_by_client_id(
        &self,
        account_address: &str,
        client_order_id: &str,
    ) -> Result<OrderLookup> {
        validate_hex(account_address, 20)?;
        validate_hex(client_order_id, 16)?;
        let response: serde_json::Value = self
            .info(json!({"type": "orderStatus", "user": account_address, "oid": client_order_id}))
            .await?;
        OrderLookup::from_response(response)
    }

    pub async fn spot_clearinghouse_state(
        &self,
        account_address: &str,
    ) -> Result<SpotClearinghouseState> {
        validate_hex(account_address, 20)?;
        self.info(json!({"type": "spotClearinghouseState", "user": account_address}))
            .await
    }

    pub async fn user_abstraction(&self, account_address: &str) -> Result<String> {
        validate_hex(account_address, 20)?;
        self.info(json!({"type": "userAbstraction", "user": account_address}))
            .await
    }

    pub async fn user_fills_by_time(
        &self,
        account_address: &str,
        start_time_ms: u64,
        end_time_ms: Option<u64>,
    ) -> Result<Vec<UserFill>> {
        validate_hex(account_address, 20)?;
        let mut query = json!({
            "type": "userFillsByTime",
            "user": account_address,
            "startTime": start_time_ms,
            "aggregateByTime": false
        });
        if let Some(end_ms) = end_time_ms {
            query["endTime"] = json!(end_ms);
        }
        self.info(query).await
    }
}

impl OrderLookup {
    /// Interpret a raw `orderStatus` info response. Shared by the live client
    /// and offline evidence files so both read the same wire format.
    pub fn from_response(response: serde_json::Value) -> Result<Self> {
        let response: OrderLookupResponse = serde_json::from_value(response)?;
        match response.status.as_str() {
            "unknownOid" => Ok(Self::Unknown),
            "order" => Ok(Self::Found(
                response.order.context("Missing order lookup data")?,
            )),
            _ => anyhow::bail!("Unrecognized order lookup response"),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountState {
    pub margin_summary: MarginSummary,
    pub asset_positions: Vec<AssetPosition>,
    pub withdrawable: String,
    pub time: u64,
}
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MarginSummary {
    pub account_value: String,
    pub total_ntl_pos: String,
    pub total_margin_used: String,
}
#[derive(Debug, Clone, Deserialize)]
pub struct AssetPosition {
    pub position: Position,
}
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SpotBalance {
    pub coin: String,
    pub token: u32,
    pub total: String,
    pub hold: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SpotClearinghouseState {
    pub balances: Vec<SpotBalance>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UserFill {
    pub coin: String,
    pub px: String,
    pub sz: String,
    pub side: String,
    pub time: u64,
    pub oid: u64,
    pub tid: u64,
    pub fee: String,
    #[serde(default)]
    pub fee_token: Option<String>,
    #[serde(default)]
    pub crossed: bool,
    #[serde(default)]
    pub cloid: Option<String>,
    #[serde(default)]
    pub closed_pnl: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Position {
    pub coin: String,
    pub szi: String,
    pub entry_px: Option<String>,
    pub unrealized_pnl: String,
    #[serde(default)]
    pub liquidation_px: Option<String>,
}
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OpenOrder {
    pub coin: String,
    pub side: String,
    pub limit_px: String,
    pub sz: String,
    pub oid: u64,
    pub timestamp: u64,
    #[serde(default)]
    pub cloid: Option<String>,
    #[serde(default, rename = "origSz")]
    pub original_size: Option<String>,
}
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LocatedOrder {
    pub order: OpenOrder,
    pub status: String,
    pub status_timestamp: u64,
}
#[derive(Debug, Clone)]
pub enum OrderLookup {
    Unknown,
    Found(LocatedOrder),
}
#[derive(Deserialize)]
struct OrderLookupResponse {
    status: String,
    order: Option<LocatedOrder>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SignedRequest<'a, T> {
    action: &'a T,
    nonce: u64,
    signature: L1Signature,
    #[serde(skip_serializing_if = "Option::is_none")]
    vault_address: Option<&'a str>,
    expires_after: u64,
}

/// Shared monotonic nonce and submission serializer for a single agent signing
/// key used across multiple Hyperliquid DEXes (e.g. native core, `io`, `xyz`).
#[derive(Clone, Default)]
pub struct SharedNoncePool {
    nonce: Arc<AtomicU64>,
    submission: Arc<Mutex<()>>,
}

impl SharedNoncePool {
    pub fn next_nonce_now(&self, now_ms: u64) -> Result<u64> {
        next_nonce(&self.nonce, now_ms)
    }
}

fn aggregate_multi_dex_summary_field(
    core_state: &AccountState,
    dex_states: &[(&str, &AccountState)],
    select: impl Fn(&MarginSummary) -> &str,
) -> Result<Decimal> {
    let mut total: Decimal = select(&core_state.margin_summary).parse()?;
    let mut seen = HashSet::new();
    for (dex, state) in dex_states {
        let key = dex.trim().to_ascii_lowercase();
        if key.is_empty() || key == "core" || !seen.insert(key) {
            continue;
        }
        total += select(&state.margin_summary).parse::<Decimal>()?;
    }
    Ok(total)
}

/// Deduplicates Core collateral when aggregating isolated HIP-3 DEX states.
pub fn aggregate_multi_dex_equity(
    core_state: &AccountState,
    dex_states: &[(&str, &AccountState)],
) -> Result<Decimal> {
    aggregate_multi_dex_summary_field(core_state, dex_states, |m| &m.account_value)
}

/// Aggregates Core + HIP-3 perp equity, or Spot stablecoin equity for unified HL accounts
/// (`unifiedAccount` / `portfolioMargin`) where perp `accountValue` reflects margin/uPnL subsets
/// and Spot stablecoin `total` already represents real-time mark-to-market equity.
pub fn aggregate_multi_dex_equity_with_unified_spot(
    core_state: &AccountState,
    dex_states: &[(&str, &AccountState)],
    spot_state: Option<&SpotClearinghouseState>,
    user_abstraction: Option<&str>,
) -> Result<Decimal> {
    if matches!(user_abstraction, Some("unifiedAccount" | "portfolioMargin")) {
        let spot = spot_state
            .context("spotClearinghouseState is required for unified Hyperliquid equity")?;
        let mut spot_total = Decimal::ZERO;
        for bal in &spot.balances {
            if matches!(bal.coin.as_str(), "USDC" | "USDH" | "USDT0") {
                spot_total += bal.total.parse::<Decimal>()?;
            }
        }
        return Ok(spot_total);
    }
    aggregate_multi_dex_equity(core_state, dex_states)
}

/// Deduplicates Core margin usage when aggregating isolated HIP-3 DEX states.
pub fn aggregate_multi_dex_margin_used(
    core_state: &AccountState,
    dex_states: &[(&str, &AccountState)],
) -> Result<Decimal> {
    aggregate_multi_dex_summary_field(core_state, dex_states, |m| &m.total_margin_used)
}

/// A client instance owns or shares one approved API key's nonce sequence. Do
/// not share the same key with external processes; Hyperliquid tracks nonce
/// usage by signer. Requests are never retried automatically, including
/// transport failures.
pub struct HyperliquidTrading {
    info: HyperliquidInfo,
    signer: ActionSigner,
    vault_address: Option<String>,
    nonce_pool: SharedNoncePool,
    expires_after_rejects: Arc<AtomicU64>,
}

/// A serialized, locally signed request. The nonce lane remains reserved until
/// the venue responds or the caller discards this unsubmitted request.
pub struct PreparedSubmission<'a> {
    client: &'a HyperliquidTrading,
    request: reqwest::Request,
    response_type: &'static str,
    expected: usize,
    _lane: tokio::sync::MutexGuard<'a, ()>,
}

/// Locally signed Hyperliquid WS `post` operation holding the nonce-lane lock until WS submission completes.
pub struct PreparedWsOp<'a> {
    op: HyperliquidWsOp,
    _lane: tokio::sync::MutexGuard<'a, ()>,
}

impl<'a> PreparedWsOp<'a> {
    pub fn op(&self) -> &HyperliquidWsOp {
        &self.op
    }

    pub(crate) fn into_parts(self) -> (HyperliquidWsOp, tokio::sync::MutexGuard<'a, ()>) {
        (self.op, self._lane)
    }
}

/// Production always signs; the unsigned variant exists only in test builds.
enum ActionSigner {
    Key(HyperliquidSigner),
    #[cfg(test)]
    UnsignedTest,
}

impl HyperliquidTrading {
    pub fn new(
        info: HyperliquidInfo,
        signer: HyperliquidSigner,
        vault_address: Option<String>,
    ) -> Result<Self> {
        Self::with_shared_nonce(info, signer, vault_address, SharedNoncePool::default())
    }

    pub fn with_shared_nonce(
        info: HyperliquidInfo,
        signer: HyperliquidSigner,
        vault_address: Option<String>,
        nonce_pool: SharedNoncePool,
    ) -> Result<Self> {
        if let Some(address) = &vault_address {
            validate_hex(address, 20)?;
        }
        Ok(Self {
            info,
            signer: ActionSigner::Key(signer),
            vault_address,
            nonce_pool,
            expires_after_rejects: Arc::new(AtomicU64::new(0)),
        })
    }

    pub fn expires_after_reject_count(&self) -> u64 {
        self.expires_after_rejects.load(Ordering::Relaxed)
    }

    /// Test client that skips only the L1 signature (a fixed placeholder is
    /// sent); validation, nonce, journaling callers and response parsing run
    /// as in production. Never constructible outside tests.
    #[cfg(test)]
    pub(crate) fn unsigned_for_test(info: HyperliquidInfo) -> Self {
        Self {
            info,
            signer: ActionSigner::UnsignedTest,
            vault_address: None,
            nonce_pool: SharedNoncePool::default(),
            expires_after_rejects: Arc::new(AtomicU64::new(0)),
        }
    }

    /// Caller must durably reserve exposure and persist IDs before awaiting this.
    /// A partial batch is represented by one status for each input order.
    pub async fn submit_orders(&self, action: &OrderAction) -> Result<Vec<ExecutionStatus>> {
        self.submit_orders_with_expiry(action, None).await
    }

    /// Submit orders with an explicit caller-journaled `expiresAfter` deadline (ms).
    pub async fn submit_orders_with_expiry(
        &self,
        action: &OrderAction,
        explicit_expires_after: Option<u64>,
    ) -> Result<Vec<ExecutionStatus>> {
        self.prepare_orders(action, explicit_expires_after)
            .await?
            .send()
            .await
    }

    fn validate_order_batch(action: &OrderAction) -> Result<()> {
        ensure!(
            !action.orders.is_empty() && action.orders.len() <= 100,
            "Order batch must contain 1..=100 orders"
        );
        ensure!(
            action.orders.iter().all(|order| order.c.is_some()),
            "Live submission requires a persistent client order ID for every order"
        );
        let ids: std::collections::HashSet<_> = action
            .orders
            .iter()
            .filter_map(|order| order.c.as_deref())
            .collect();
        ensure!(
            ids.len() == action.orders.len(),
            "Duplicate client order ID within batch"
        );
        Ok(())
    }

    pub async fn prepare_orders(
        &self,
        action: &OrderAction,
        explicit_expires_after: Option<u64>,
    ) -> Result<PreparedSubmission<'_>> {
        Self::validate_order_batch(action)?;
        self.prepare(action, "order", action.orders.len(), explicit_expires_after)
            .await
    }

    /// Sign an `OrderAction` and keep the nonce lane reserved until WS submission finishes.
    pub async fn sign_order_ws_op(
        &self,
        action: &OrderAction,
        explicit_expires_after: Option<u64>,
    ) -> Result<PreparedWsOp<'_>> {
        Self::validate_order_batch(action)?;
        let (lane, nonce, expires_after, signature) = self
            .allocate_and_sign(action, explicit_expires_after)
            .await?;
        let op = HyperliquidWsOp::from_signed_order(
            action,
            nonce,
            signature,
            self.vault_address.as_deref(),
            Some(expires_after),
        )?;
        Ok(PreparedWsOp { op, _lane: lane })
    }

    /// Sign a `CancelAction` and keep the nonce lane reserved until WS submission finishes.
    pub async fn sign_cancel_ws_op(&self, action: &CancelAction) -> Result<PreparedWsOp<'_>> {
        ensure!(
            !action.cancels.is_empty() && action.cancels.len() <= 100,
            "Cancel batch must contain 1..=100 orders"
        );
        let (lane, nonce, expires_after, signature) = self.allocate_and_sign(action, None).await?;
        let op = HyperliquidWsOp::from_signed_cancel(
            action,
            nonce,
            signature,
            self.vault_address.as_deref(),
            Some(expires_after),
        )?;
        Ok(PreparedWsOp { op, _lane: lane })
    }

    /// Sign a `CancelByCloidAction` and keep the nonce lane reserved until WS submission finishes.
    pub async fn sign_cancel_by_cloid_ws_op(
        &self,
        action: &CancelByCloidAction,
    ) -> Result<PreparedWsOp<'_>> {
        ensure!(
            !action.cancels.is_empty() && action.cancels.len() <= 100,
            "Cancel-by-cloid batch must contain 1..=100 orders"
        );
        let (lane, nonce, expires_after, signature) = self.allocate_and_sign(action, None).await?;
        let op = HyperliquidWsOp::from_signed_cancel_by_cloid(
            action,
            nonce,
            signature,
            self.vault_address.as_deref(),
            Some(expires_after),
        )?;
        Ok(PreparedWsOp { op, _lane: lane })
    }

    pub async fn cancel_orders(&self, action: &CancelAction) -> Result<Vec<ExecutionStatus>> {
        ensure!(
            !action.cancels.is_empty() && action.cancels.len() <= 100,
            "Cancel batch must contain 1..=100 orders"
        );
        self.prepare(action, "cancel", action.cancels.len(), None)
            .await?
            .send()
            .await
    }

    pub async fn cancel_by_cloid(
        &self,
        action: &CancelByCloidAction,
    ) -> Result<Vec<ExecutionStatus>> {
        ensure!(
            !action.cancels.is_empty() && action.cancels.len() <= 100,
            "Cancel-by-cloid batch must contain 1..=100 orders"
        );
        self.prepare(action, "cancelByCloid", action.cancels.len(), None)
            .await?
            .send()
            .await
    }

    pub async fn batch_modify(&self, action: &BatchModifyAction) -> Result<Vec<ExecutionStatus>> {
        ensure!(
            !action.modifies.is_empty() && action.modifies.len() <= 100,
            "Modify batch must contain 1..=100 orders"
        );
        crate::exchanges::hyperliquid::model::validate_batch_modify_cloids(&action.modifies)?;
        self.prepare(action, "batchModify", action.modifies.len(), None)
            .await?
            .send()
            .await
    }

    pub async fn schedule_cancel(&self, time_ms: Option<u64>) -> Result<()> {
        let action = ScheduleCancelAction::new(time_ms);
        let prepared = self.prepare(&action, "default", 0, None).await?;
        let response = prepared
            .client
            .info
            .client
            .execute(prepared.request)
            .await
            .map_err(|err| SubmissionError::Uncertain(err.to_string()))?;
        let status = response.status();
        let body = response
            .text()
            .await
            .map_err(|err| SubmissionError::Uncertain(err.to_string()))?;
        if !status.is_success() {
            return Err(SubmissionError::Uncertain(format!("HTTP {status}")).into());
        }
        let value: serde_json::Value = serde_json::from_str(&body)
            .map_err(|_| SubmissionError::Uncertain("Invalid JSON response".to_owned()))?;
        if value["status"] == "err" {
            return Err(SubmissionError::Rejected(
                value["response"]
                    .as_str()
                    .unwrap_or("Unspecified error")
                    .to_owned(),
            )
            .into());
        }
        let resp_type = value["response"]["type"].as_str().unwrap_or("");
        if value["status"] != "ok" || !matches!(resp_type, "default" | "scheduleCancel") {
            return Err(SubmissionError::Uncertain(
                "Unexpected scheduleCancel envelope".to_owned(),
            )
            .into());
        }
        Ok(())
    }

    async fn allocate_and_sign<T: Serialize>(
        &self,
        action: &T,
        explicit_expires_after: Option<u64>,
    ) -> Result<(tokio::sync::MutexGuard<'_, ()>, u64, u64, L1Signature)> {
        let lane = self.nonce_pool.submission.lock().await;
        let now = unix_ms()?;
        let nonce = self.nonce_pool.next_nonce_now(now)?;
        let expires_after = match explicit_expires_after {
            Some(exp) => exp,
            None => now.checked_add(5_000).context("Expiry overflow")?,
        };
        // Guard against runaway local nonce generation or clock rollback.
        ensure!(
            nonce < expires_after,
            "Nonce clock drift exceeds request lifetime"
        );
        let signature = match &self.signer {
            ActionSigner::Key(signer) => signer.sign_action(
                action,
                self.info.network,
                nonce,
                self.vault_address.as_deref(),
                Some(expires_after),
            )?,
            #[cfg(test)]
            ActionSigner::UnsignedTest => super::signing::L1Signature {
                r: "0x0".into(),
                s: "0x0".into(),
                v: 0,
            },
        };
        Ok((lane, nonce, expires_after, signature))
    }

    async fn prepare<T: Serialize>(
        &self,
        action: &T,
        response_type: &'static str,
        expected: usize,
        explicit_expires_after: Option<u64>,
    ) -> Result<PreparedSubmission<'_>> {
        let (lane, nonce, expires_after, signature) = self
            .allocate_and_sign(action, explicit_expires_after)
            .await?;
        let request = SignedRequest {
            action,
            nonce,
            signature,
            vault_address: self.vault_address.as_deref(),
            expires_after,
        };
        let request = self
            .info
            .client
            .post(format!("{}/exchange", self.info.base_url))
            .json(&request)
            .build()?;
        Ok(PreparedSubmission {
            client: self,
            request,
            response_type,
            expected,
            _lane: lane,
        })
    }

    pub(crate) fn parse_execution_response_with_expiry(
        &self,
        body: &str,
        response_type: &'static str,
        expected: usize,
    ) -> Result<Vec<ExecutionStatus>> {
        let is_exp = |s: &str| s.to_ascii_lowercase().contains("expire");
        match parse_execution_response(body, response_type, expected) {
            Ok(statuses) => {
                if statuses
                    .iter()
                    .any(|s| matches!(s, ExecutionStatus::Rejected { reason } if is_exp(reason)))
                {
                    self.expires_after_rejects.fetch_add(1, Ordering::Relaxed);
                }
                Ok(statuses)
            }
            Err(err) => {
                if let SubmissionError::Rejected(reason) = &err
                    && is_exp(reason)
                {
                    self.expires_after_rejects.fetch_add(1, Ordering::Relaxed);
                }
                Err(err.into())
            }
        }
    }
}

impl PreparedSubmission<'_> {
    pub async fn send(self) -> Result<Vec<ExecutionStatus>> {
        let response = self
            .client
            .info
            .client
            .execute(self.request)
            .await
            .map_err(|err| SubmissionError::Uncertain(err.to_string()))?;
        let status = response.status();
        let body = response
            .text()
            .await
            .map_err(|err| SubmissionError::Uncertain(err.to_string()))?;
        // Non-2xx proxies/server responses cannot reliably prove a transaction was rejected.
        if !status.is_success() {
            return Err(SubmissionError::Uncertain(format!("HTTP {status}")).into());
        }
        self.client
            .parse_execution_response_with_expiry(&body, self.response_type, self.expected)
    }
}

fn unix_ms() -> Result<u64> {
    Ok(u64::try_from(
        SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis(),
    )?)
}

pub(super) fn next_nonce(counter: &AtomicU64, now: u64) -> Result<u64> {
    loop {
        let previous = counter.load(Ordering::Acquire);
        let nonce = now.max(previous.checked_add(1).context("Nonce exhausted")?);
        if counter
            .compare_exchange_weak(previous, nonce, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            return Ok(nonce);
        }
    }
}
