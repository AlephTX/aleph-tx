//! Official BULK Exchange canonical binary (bincode/wincode) Ed25519 signer and REST client.
//!
//! Wire format and golden cryptographic vectors match `Bulk-trade/bulk-keychain` bit-for-bit:
//! - Limit order action (`TxAction::LimitOrder`, discriminant `1u32 LE`, `1e8` fixed-point `u64 LE`)
//! - Cancel order action (`TxAction::Cancel`, discriminant `3u32 LE`)
//! - Cancel-all action (`TxAction::CancelAll`, discriminant `4u32 LE`)
//! - Signing message: `bincode(actions) || nonce (u64 LE) || account_pubkey (32B) || domain (u8)`
//! - Order ID: `SHA256(seqno (u32 LE) || bincode(TxOrderHashLimitOrder) || account (32B) || nonce (u64 LE))`

#[cfg(test)]
#[path = "bulk_trading_tests.rs"]
mod tests;

use super::{BulkFullAccount, fetch_full_account, parse_decimal_val};
use anyhow::{Context, Result, bail, ensure};
use ed25519_dalek::{Signer as DalekSigner, SigningKey};
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const B58_ALPHABET: &[u8; 58] = b"123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz";
const SCALE_1E8: u64 = 100_000_000;

/// Encode arbitrary bytes into Bitcoin/Solana Base58.
pub fn encode_base58(input: &[u8]) -> String {
    if input.is_empty() {
        return String::new();
    }
    let zeros = input.iter().take_while(|&&b| b == 0).count();
    let mut digits: Vec<u8> = Vec::with_capacity(input.len() * 138 / 100 + 1);
    for &byte in input {
        let mut carry = u32::from(byte);
        for d in &mut digits {
            carry += u32::from(*d) << 8;
            *d = (carry % 58) as u8;
            carry /= 58;
        }
        while carry > 0 {
            digits.push((carry % 58) as u8);
            carry /= 58;
        }
    }
    let mut out = String::with_capacity(zeros + digits.len());
    for _ in 0..zeros {
        out.push('1');
    }
    for &d in digits.iter().rev() {
        out.push(B58_ALPHABET[usize::from(d)] as char);
    }
    out
}

/// Decode a Bitcoin/Solana Base58 string into raw bytes.
pub fn decode_base58(raw: &str) -> Result<Vec<u8>> {
    ensure!(!raw.is_empty(), "empty base58 string");
    let zeros = raw.bytes().take_while(|&b| b == b'1').count();
    let mut bytes: Vec<u8> = Vec::with_capacity(raw.len() * 733 / 1000 + 1);
    for b in raw.bytes() {
        let val = B58_ALPHABET
            .iter()
            .position(|&c| c == b)
            .with_context(|| format!("invalid base58 character: '{}'", b as char))?
            as u32;
        let mut carry = val;
        for out in &mut bytes {
            carry += u32::from(*out) * 58;
            *out = (carry & 0xff) as u8;
            carry >>= 8;
        }
        while carry > 0 {
            bytes.push((carry & 0xff) as u8);
            carry >>= 8;
        }
    }
    let mut result = vec![0u8; zeros];
    result.extend(bytes.into_iter().rev());
    Ok(result)
}

pub fn decode_base58_32(raw: &str) -> Result<[u8; 32]> {
    let decoded = decode_base58(raw)?;
    ensure!(
        decoded.len() == 32,
        "expected 32-byte base58 key/hash, got {} bytes",
        decoded.len()
    );
    let mut out = [0u8; 32];
    out.copy_from_slice(&decoded);
    Ok(out)
}

/// Network identity committed into every BULK Ed25519 transaction signature.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BulkNetwork {
    Mainnet = 1,
    Testnet = 2,
    Devnet = 3,
}

impl BulkNetwork {
    pub const fn api_base_url(self) -> &'static str {
        match self {
            Self::Mainnet => "https://mainnet-api1.bulk.trade/api/v1",
            Self::Testnet => "https://exchange-api.bulk.trade/api/v1",
            Self::Devnet => "https://devnet-api.bulk.trade/api/v1",
        }
    }

    pub const fn domain_byte(self) -> u8 {
        self as u8
    }
}

/// Time-in-force matching BULK Exchange API (`GTC`, `IOC`, `ALO`, `ALO_SLIDE`, `ALO_JOIN`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum BulkTimeInForce {
    Gtc,
    Ioc,
    Alo,
    #[serde(rename = "ALO_SLIDE")]
    AloSlide,
    #[serde(rename = "ALO_JOIN")]
    AloJoin,
}

impl BulkTimeInForce {
    pub const fn discriminant(self) -> u32 {
        match self {
            Self::Gtc => 0,
            Self::Ioc => 1,
            Self::Alo => 2,
            Self::AloSlide => 3,
            Self::AloJoin => 4,
        }
    }

    pub const fn as_wire_str(self) -> &'static str {
        match self {
            Self::Gtc => "GTC",
            Self::Ioc => "IOC",
            Self::Alo => "ALO",
            Self::AloSlide => "ALO_SLIDE",
            Self::AloJoin => "ALO_JOIN",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct BulkLimitOrder {
    pub symbol: String,
    pub is_buy: bool,
    pub price: Decimal,
    pub size: Decimal,
    pub tif: BulkTimeInForce,
    pub reduce_only: bool,
    pub iso: bool,
}

fn decimal_to_scaled_1e8(val: Decimal) -> Result<u64> {
    ensure!(val > Decimal::ZERO, "BULK price/size must be > 0");
    let scaled = (val * Decimal::from(SCALE_1E8)).round();
    ensure!(
        scaled >= Decimal::ONE,
        "BULK value {val} rounds below 1e-8 fixed-point unit"
    );
    scaled
        .to_u64()
        .with_context(|| format!("BULK value {val} overflows u64 fixed-point range"))
}

fn push_bincode_str(buf: &mut Vec<u8>, s: &str) {
    buf.extend_from_slice(&(s.len() as u64).to_le_bytes());
    buf.extend_from_slice(s.as_bytes());
}

/// Serialize a single limit-order transaction into BULK's canonical Legacy bincode signing bytes.
pub fn serialize_limit_order_signing_bytes(
    order: &BulkLimitOrder,
    nonce: u64,
    account_pubkey: &[u8; 32],
    network: BulkNetwork,
) -> Result<Vec<u8>> {
    ensure!(!order.symbol.trim().is_empty(), "empty BULK symbol");
    let px_units = decimal_to_scaled_1e8(order.price)?;
    let sz_units = decimal_to_scaled_1e8(order.size)?;

    let mut out = Vec::with_capacity(96 + order.symbol.len());
    out.extend_from_slice(&1u64.to_le_bytes()); // actions vec len = 1
    out.extend_from_slice(&1u32.to_le_bytes()); // TxAction::LimitOrder discriminant = 1
    push_bincode_str(&mut out, &order.symbol);
    out.push(u8::from(order.is_buy));
    out.extend_from_slice(&px_units.to_le_bytes());
    out.extend_from_slice(&sz_units.to_le_bytes());
    out.extend_from_slice(&order.tif.discriminant().to_le_bytes());
    out.push(u8::from(order.reduce_only));
    out.push(u8::from(order.iso));
    out.extend_from_slice(&nonce.to_le_bytes());
    out.extend_from_slice(account_pubkey);
    out.push(network.domain_byte());
    Ok(out)
}

/// Serialize a single `cx` cancel action into BULK's canonical bincode signing bytes.
pub fn serialize_cancel_signing_bytes(
    symbol: &str,
    oid: &[u8; 32],
    nonce: u64,
    account_pubkey: &[u8; 32],
    network: BulkNetwork,
) -> Result<Vec<u8>> {
    ensure!(
        !symbol.trim().is_empty() && symbol != "*",
        "BULK single cancel requires concrete market symbol"
    );
    let mut out = Vec::with_capacity(96 + symbol.len());
    out.extend_from_slice(&1u64.to_le_bytes()); // actions vec len = 1
    out.extend_from_slice(&3u32.to_le_bytes()); // TxAction::Cancel discriminant = 3
    push_bincode_str(&mut out, symbol);
    out.extend_from_slice(oid);
    out.extend_from_slice(&nonce.to_le_bytes());
    out.extend_from_slice(account_pubkey);
    out.push(network.domain_byte());
    Ok(out)
}

/// Serialize a `cxa` cancel-all action into BULK's canonical bincode signing bytes.
pub fn serialize_cancel_all_signing_bytes(
    symbols: &[String],
    nonce: u64,
    account_pubkey: &[u8; 32],
    network: BulkNetwork,
) -> Result<Vec<u8>> {
    ensure!(
        !symbols.iter().any(|s| s == "*"),
        "BULK cancel-all uses empty symbol list for all markets, not '*'"
    );
    let mut out = Vec::with_capacity(64 + symbols.len() * 16);
    out.extend_from_slice(&1u64.to_le_bytes()); // actions vec len = 1
    out.extend_from_slice(&4u32.to_le_bytes()); // TxAction::CancelAll discriminant = 4
    out.extend_from_slice(&(symbols.len() as u64).to_le_bytes());
    for sym in symbols {
        push_bincode_str(&mut out, sym);
    }
    out.extend_from_slice(&nonce.to_le_bytes());
    out.extend_from_slice(account_pubkey);
    out.push(network.domain_byte());
    Ok(out)
}

/// Compute BULK's deterministic Base58 Order ID (`SHA256(seqno || bincode(action) || account || nonce)`).
pub fn predict_limit_order_id(
    order: &BulkLimitOrder,
    seqno: u32,
    nonce: u64,
    account_pubkey: &[u8; 32],
) -> Result<String> {
    let px_units = decimal_to_scaled_1e8(order.price)?;
    let sz_units = decimal_to_scaled_1e8(order.size)?;
    let mut action_bytes = Vec::with_capacity(48 + order.symbol.len());
    action_bytes.extend_from_slice(&1u32.to_le_bytes()); // TxOrderHashAction::LimitOrder = 1
    push_bincode_str(&mut action_bytes, &order.symbol);
    action_bytes.push(u8::from(order.is_buy));
    action_bytes.extend_from_slice(&px_units.to_le_bytes());
    action_bytes.extend_from_slice(&sz_units.to_le_bytes());
    action_bytes.extend_from_slice(&order.tif.discriminant().to_le_bytes());
    action_bytes.push(u8::from(order.reduce_only));
    action_bytes.push(u8::from(order.iso));

    let mut hasher = Sha256::new();
    hasher.update(seqno.to_le_bytes());
    hasher.update(&action_bytes);
    hasher.update(account_pubkey);
    hasher.update(nonce.to_le_bytes());
    let digest: [u8; 32] = hasher.finalize().into();
    Ok(encode_base58(&digest))
}

/// Ed25519 signer for BULK Exchange supporting master or authorized agent wallets.
/// Custom `Debug` omits secret key bytes.
#[derive(Clone)]
pub struct BulkSigner {
    signing_key: SigningKey,
    signer_pubkey_bytes: [u8; 32],
    signer_pubkey_b58: String,
    network: BulkNetwork,
}

impl fmt::Debug for BulkSigner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BulkSigner")
            .field("signer_pubkey", &self.signer_pubkey_b58)
            .field("network", &self.network)
            .finish()
    }
}

impl BulkSigner {
    pub fn from_seed_bytes(seed: [u8; 32], network: BulkNetwork) -> Self {
        let signing_key = SigningKey::from_bytes(&seed);
        let pub_bytes = signing_key.verifying_key().to_bytes();
        let pub_b58 = encode_base58(&pub_bytes);
        Self {
            signing_key,
            signer_pubkey_bytes: pub_bytes,
            signer_pubkey_b58: pub_b58,
            network,
        }
    }

    /// Parse a BULK private key in Base58 (32-byte seed or 64-byte Solana keypair) or 64-char hex.
    pub fn from_encoded(raw: &str, network: BulkNetwork) -> Result<Self> {
        let trimmed = raw.trim();
        let trimmed_hex = trimmed
            .strip_prefix("0x")
            .or_else(|| trimmed.strip_prefix("0X"));
        let raw_bytes = if let Some(h) = trimmed_hex {
            hex::decode(h).context("invalid hex BULK private key")?
        } else if trimmed.len() == 64 && trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
            hex::decode(trimmed).context("invalid hex BULK private key")?
        } else {
            decode_base58(trimmed).context("invalid base58 BULK private key")?
        };
        let mut seed = [0u8; 32];
        match raw_bytes.len() {
            32 => seed.copy_from_slice(&raw_bytes),
            64 => {
                seed.copy_from_slice(&raw_bytes[..32]);
                let expected_pub = SigningKey::from_bytes(&seed).verifying_key().to_bytes();
                ensure!(
                    expected_pub == raw_bytes[32..64],
                    "64-byte Solana/BULK keypair pubkey suffix does not match seed"
                );
            }
            n => bail!("unsupported BULK key length {n} (expected 32 or 64 bytes)"),
        }
        Ok(Self::from_seed_bytes(seed, network))
    }

    pub fn pubkey_base58(&self) -> &str {
        &self.signer_pubkey_b58
    }

    pub fn pubkey_bytes(&self) -> &[u8; 32] {
        &self.signer_pubkey_bytes
    }

    pub fn network(&self) -> BulkNetwork {
        self.network
    }

    pub fn sign_raw_bytes(&self, msg: &[u8]) -> String {
        let sig = self.signing_key.sign(msg);
        encode_base58(&sig.to_bytes())
    }

    pub fn build_signed_limit_payload(
        &self,
        order: &BulkLimitOrder,
        account_pubkey_b58: &str,
        nonce: u64,
    ) -> Result<(Value, String)> {
        let account_bytes = decode_base58_32(account_pubkey_b58)?;
        let msg = serialize_limit_order_signing_bytes(order, nonce, &account_bytes, self.network)?;
        let signature = self.sign_raw_bytes(&msg);
        let oid = predict_limit_order_id(order, 0, nonce, &account_bytes)?;
        let px_num = order.price.to_f64().context("BULK price to f64")?;
        let sz_num = order.size.to_f64().context("BULK size to f64")?;
        let payload = json!({
            "actions": [{
                "l": {
                    "c": order.symbol,
                    "b": order.is_buy,
                    "px": px_num,
                    "sz": sz_num,
                    "tif": order.tif.as_wire_str(),
                    "r": order.reduce_only,
                    "i": order.iso
                }
            }],
            "nonce": nonce,
            "account": account_pubkey_b58,
            "signer": self.signer_pubkey_b58,
            "signature": signature
        });
        Ok((payload, oid))
    }

    pub fn build_signed_cancel_all_payload(
        &self,
        symbols: &[String],
        account_pubkey_b58: &str,
        nonce: u64,
    ) -> Result<Value> {
        let account_bytes = decode_base58_32(account_pubkey_b58)?;
        let msg = serialize_cancel_all_signing_bytes(symbols, nonce, &account_bytes, self.network)?;
        let signature = self.sign_raw_bytes(&msg);
        Ok(json!({
            "actions": [{
                "cxa": {
                    "c": symbols
                }
            }],
            "nonce": nonce,
            "account": account_pubkey_b58,
            "signer": self.signer_pubkey_b58,
            "signature": signature
        }))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BulkOrderStatus {
    Filled,
    Resting,
    Rejected,
    Uncertain,
}

#[derive(Debug, Clone, PartialEq)]
pub struct BulkOrderReceipt {
    /// Exchange-reported ID, or an explicitly prefixed local recovery blocker.
    /// A locally predicted hash by itself is never an exchange acknowledgement.
    pub order_id: Option<String>,
    pub status: BulkOrderStatus,
    pub filled_qty: Decimal,
    pub avg_price: Option<Decimal>,
    pub reason: Option<String>,
}

/// Signed BULK Exchange HTTP execution client.
pub struct BulkTrading {
    client: reqwest::Client,
    api_base: String,
    account_pubkey: String,
    signer: BulkSigner,
    last_nonce: AtomicU64,
}

impl fmt::Debug for BulkTrading {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BulkTrading")
            .field("api_base", &self.api_base)
            .field("account_pubkey", &self.account_pubkey)
            .field("signer", &self.signer)
            .finish()
    }
}

impl BulkTrading {
    pub fn new(
        account_pubkey: String,
        signer: BulkSigner,
        api_base_override: Option<String>,
    ) -> Result<Self> {
        let _ = decode_base58_32(&account_pubkey)?;
        let api_base = api_base_override
            .map(|u| u.trim().trim_end_matches('/').to_owned())
            .filter(|u| !u.is_empty())
            .unwrap_or_else(|| signer.network().api_base_url().to_owned());
        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(10))
            .redirect(reqwest::redirect::Policy::none())
            .user_agent("AlephTX/BULK")
            .build()?;
        Ok(Self {
            client,
            api_base,
            account_pubkey,
            signer,
            last_nonce: AtomicU64::new(0),
        })
    }

    pub fn account_pubkey(&self) -> &str {
        &self.account_pubkey
    }

    pub fn signer_pubkey(&self) -> &str {
        self.signer.pubkey_base58()
    }

    pub fn next_nonce(&self) -> u64 {
        let now_ns = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(1);
        loop {
            let prev = self.last_nonce.load(Ordering::Relaxed);
            let next = now_ns.max(prev.saturating_add(1));
            if self
                .last_nonce
                .compare_exchange(prev, next, Ordering::SeqCst, Ordering::Relaxed)
                .is_ok()
            {
                return next;
            }
        }
    }

    pub async fn full_account(&self) -> Result<BulkFullAccount> {
        fetch_full_account(&self.client, &self.api_base, &self.account_pubkey).await
    }

    /// Verify that the signer is either the master account or listed in `authorizedAgentWallets`.
    pub async fn verify_signer_authorized(&self) -> Result<BulkFullAccount> {
        let acct = self.full_account().await?;
        let is_master = self.account_pubkey == self.signer.pubkey_base58();
        let is_agent = acct
            .authorized_agent_wallets
            .iter()
            .any(|w| w == self.signer.pubkey_base58());
        ensure!(
            is_master || is_agent,
            "BULK signer {} is neither master account {} nor in authorizedAgentWallets",
            self.signer.pubkey_base58(),
            self.account_pubkey
        );
        Ok(acct)
    }

    pub async fn place_limit_order(&self, order: &BulkLimitOrder) -> Result<BulkOrderReceipt> {
        let nonce = self.next_nonce();
        let (payload, predicted_oid) =
            self.signer
                .build_signed_limit_payload(order, &self.account_pubkey, nonce)?;
        let resp = match self
            .client
            .post(format!("{}/order", self.api_base))
            .json(&payload)
            .send()
            .await
        {
            Ok(r) => r,
            Err(_) => return Ok(uncertain(None, "transport_uncertain")),
        };
        let status_code = resp.status();
        let bytes = resp.bytes().await.ok();
        Ok(classify_response_bytes(
            status_code,
            predicted_oid,
            bytes.as_deref(),
        ))
    }

    pub async fn cancel_all(&self, symbols: &[String]) -> Result<()> {
        let nonce = self.next_nonce();
        let payload =
            self.signer
                .build_signed_cancel_all_payload(symbols, &self.account_pubkey, nonce)?;
        let resp = self
            .client
            .post(format!("{}/order", self.api_base))
            .json(&payload)
            .send()
            .await?
            .error_for_status()?;
        let body: Value = resp
            .json()
            .await
            .context("parsing BULK cancelAll response")?;
        confirm_cancel_ack(&body)
    }
}

/// An explicit gateway ACK is necessary. Only a later account read can establish
/// that the selected market has no open orders.
fn confirm_cancel_ack(body: &Value) -> Result<()> {
    ensure!(
        body.get("status").and_then(Value::as_str) == Some("ok")
            && body.get("error").is_none()
            && body.pointer("/response/error").is_none(),
        "BULK cancelAll lacks a successful acknowledgement"
    );
    // As with order responses, action errors may be nested inside an OK envelope.
    for statuses in [
        body.pointer("/response/data/statuses"),
        body.get("statuses"),
    ]
    .into_iter()
    .flatten()
    {
        ensure!(
            statuses
                .as_array()
                .is_some_and(|rows| !rows.is_empty()
                    && rows.iter().all(|row| row.as_str() == Some("success"))),
            "BULK cancelAll contains a missing or rejected action"
        );
    }
    Ok(())
}

/// Keep the exchange identity even if the status itself is unknown. A malformed
/// or conflicting identity cannot be treated as an IOC with no observed OID.
fn response_oid(body: &Value) -> Result<Option<String>, ()> {
    fn visit(value: &Value, found: &mut Option<String>) -> Result<(), ()> {
        match value {
            Value::Object(map) => {
                for (key, child) in map {
                    if matches!(key.as_str(), "oid" | "orderId" | "order_id") {
                        let id = child
                            .as_str()
                            .filter(|id| {
                                !id.is_empty()
                                    && id.len() <= 128
                                    && id
                                        .bytes()
                                        .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))
                            })
                            .ok_or(())?;
                        if found.as_deref().is_some_and(|prior| prior != id) {
                            return Err(());
                        }
                        *found = Some(id.to_owned());
                    } else {
                        visit(child, found)?;
                    }
                }
            }
            Value::Array(rows) => {
                for row in rows {
                    visit(row, found)?;
                }
            }
            _ => (),
        }
        Ok(())
    }
    let mut found = None;
    visit(body, &mut found)?;
    Ok(found)
}

fn local_blocker(prediction: &str) -> String {
    // Not Base58. A contradictory response must never be eligible for a no-OID attestation.
    format!("bulk-local-unverified:{prediction}")
}

fn classify_response_bytes(
    status: reqwest::StatusCode,
    prediction: String,
    bytes: Option<&[u8]>,
) -> BulkOrderReceipt {
    // A failed body read can conceal an OID. Only a complete empty response or
    // a recognizable proxy error page is evidence that no OID was returned.
    if let Some(raw) = bytes {
        if let Ok(body) = serde_json::from_slice(raw) {
            return if status.is_success() {
                parse_order_response(&body, prediction)
            } else {
                classify_http_error_status(status, prediction, &body)
            };
        }
        if matches!(status.as_u16(), 502 | 429)
            && let Ok(text) = std::str::from_utf8(raw)
        {
            let page = text.trim().to_ascii_lowercase();
            let title = status.to_string().to_ascii_lowercase();
            if page.is_empty()
                || ((page.starts_with("<html>") || page.starts_with("<!doctype html>"))
                    && page.ends_with("</html>")
                    && page.contains(&title)
                    && !["oid", "order", "filled", "resting", "{", "<script"]
                        .iter()
                        .any(|s| page.contains(s)))
            {
                return uncertain(None, "bulk_gateway_no_receipt");
            }
        }
    }
    uncertain(Some(local_blocker(&prediction)), "bulk_response_unreadable")
}

fn uncertain(order_id: Option<String>, reason: &str) -> BulkOrderReceipt {
    BulkOrderReceipt {
        order_id,
        status: BulkOrderStatus::Uncertain,
        filled_qty: Decimal::ZERO,
        avg_price: None,
        reason: Some(reason.to_owned()),
    }
}

/// Only deterministic client failures can be rejected without reconciliation.
pub(crate) fn classify_http_error_status(
    status_code: reqwest::StatusCode,
    predicted_oid: String,
    body: &Value,
) -> BulkOrderReceipt {
    let code = status_code.as_u16();
    let oid = match response_oid(body) {
        Ok(None)
            if body.get("statuses").is_some()
                || body.pointer("/response/data/statuses").is_some()
                || body.get("filled").is_some()
                || body.get("resting").is_some() =>
        {
            Some(local_blocker(&predicted_oid))
        }
        Ok(id) => id,
        Err(()) => Some(local_blocker(&predicted_oid)),
    };
    let mut receipt = uncertain(oid, &format!("http_{code}"));
    if status_code.is_client_error() && !matches!(code, 408 | 429) && receipt.order_id.is_none() {
        receipt.status = BulkOrderStatus::Rejected;
    }
    receipt
}

fn parse_order_response(body: &Value, predicted_oid: String) -> BulkOrderReceipt {
    let Ok(oid) = response_oid(body) else {
        return uncertain(Some(local_blocker(&predicted_oid)), "conflicting_bulk_oid");
    };
    let nested = body.pointer("/response/data/statuses");
    let direct = body.get("statuses");
    if body == &json!({"status":"ok"}) {
        return uncertain(oid, "ok_without_status_detail");
    }
    let blocked = || {
        uncertain(
            oid.clone().or_else(|| Some(local_blocker(&predicted_oid))),
            "unverified_bulk_response",
        )
    };
    let Some([st]) = nested
        .or(direct)
        .and_then(Value::as_array)
        .map(Vec::as_slice)
    else {
        return blocked();
    };
    if nested.is_some() && direct.is_some()
        || body.get("status").is_some_and(|s| s != "ok")
        || !st.as_object().is_some_and(|row| row.len() == 1)
    {
        return blocked();
    }
    if st
        .get("error")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.trim().is_empty())
        && oid.is_none()
    {
        return BulkOrderReceipt {
            order_id: None,
            status: BulkOrderStatus::Rejected,
            filled_qty: Decimal::ZERO,
            avg_price: None,
            reason: Some("bulk_action_rejected".into()),
        };
    }
    if let Some(filled) = st.get("filled") {
        let qty = filled
            .get("totalSz")
            .or_else(|| filled.get("sz"))
            .and_then(parse_decimal_val)
            .unwrap_or(Decimal::ZERO);
        let avg_price = filled
            .get("avgPx")
            .or_else(|| filled.get("px"))
            .and_then(parse_decimal_val);
        if qty <= Decimal::ZERO || filled.get("oid").is_none() {
            return blocked();
        }
        return BulkOrderReceipt {
            order_id: oid,
            status: BulkOrderStatus::Filled,
            filled_qty: qty,
            avg_price,
            reason: None,
        };
    }
    if st.get("resting").and_then(|r| r.get("oid")).is_some() {
        return BulkOrderReceipt {
            order_id: oid,
            status: BulkOrderStatus::Resting,
            filled_qty: Decimal::ZERO,
            avg_price: None,
            reason: None,
        };
    }
    blocked()
}
