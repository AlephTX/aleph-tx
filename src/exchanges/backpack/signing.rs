//! Official Backpack Ed25519 request and WebSocket subscription signing.
//!
//! Canonical signing string:
//! `instruction=<op>&<sorted_k=v>&timestamp=<ms>&window=<ms>` (or
//! `instruction=<op>&timestamp=<ms>&window=<ms>` when params are empty).
//! Secret key bytes are zeroized immediately after constructing `SigningKey`.

use anyhow::{Context, Result, anyhow, ensure};
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use ed25519_dalek::{Signer as _, SigningKey};
use k256::elliptic_curve::zeroize::Zeroizing;
use serde_json::Value;
use std::{collections::BTreeMap, fmt};

pub const DEFAULT_WINDOW_MS: u64 = 5_000;

/// Largest `X-Window` the venue accepts: "The default is 5000 and the maximum is 600000"
/// (<https://docs.backpack.exchange>, "Authentication"). The signer never exceeds it.
pub const BACKPACK_VENUE_MAX_WINDOW_MS: u64 = 600_000;

/// Largest window this client configures. Stricter than the venue maximum on purpose: a
/// signed request can be replayed by anyone holding it, and the venue can still execute a
/// delayed order, until `timestamp + window`. One minute is far above normal request
/// latency while bounding that exposure to 1/10 of the venue maximum.
pub const MAX_WINDOW_MS: u64 = 60_000;

/// Validate a configured signature window: `1..=MAX_WINDOW_MS`.
pub fn validate_window_ms(window_ms: u64) -> Result<()> {
    ensure!(
        (1..=MAX_WINDOW_MS).contains(&window_ms),
        "Backpack window_ms must be in 1..={MAX_WINDOW_MS}, got {window_ms}"
    );
    Ok(())
}

/// Validate a signed query parameter so the signed text equals the text on the wire.
///
/// The docs say "Each query parameter must have a value" and "sign the exact string you
/// send", but do not state whether percent-encoded or decoded values are signed. `reqwest`
/// form-encodes query values, which leaves only ASCII alphanumerics and `-._*` unchanged.
/// Restricting keys and values to `[A-Za-z0-9._-]` makes both readings identical, so the
/// ambiguity cannot cause a signature mismatch. Anything else is refused before sending.
pub fn validate_signed_query_param(key: &str, value: &str) -> Result<()> {
    let wire_safe = |s: &str| {
        s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    };
    ensure!(
        !key.is_empty() && key.len() <= 64 && wire_safe(key),
        "Backpack query key is empty or not URL-safe"
    );
    ensure!(
        !value.is_empty(),
        "Backpack query parameter {key:?} must have a value"
    );
    ensure!(
        value.len() <= 256 && wire_safe(value),
        "Backpack query parameter {key:?} has characters that URL encoding would change"
    );
    Ok(())
}

/// HTTP authentication headers required by Backpack private endpoints.
///
/// `Debug` redacts `api_key` and `signature`: a signature over a request is replayable
/// within its window, and the API key identifies the account.
#[derive(Clone, PartialEq, Eq)]
pub struct BackpackAuthHeaders {
    pub api_key: String,
    pub timestamp: String,
    pub window: String,
    pub signature: String,
}

impl fmt::Debug for BackpackAuthHeaders {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BackpackAuthHeaders")
            .field("api_key", &"<redacted>")
            .field("timestamp", &self.timestamp)
            .field("window", &self.window)
            .field("signature", &"<redacted>")
            .finish()
    }
}

/// WebSocket `signature` tuple `[apiKey, base64Signature, timestampMs, windowMs]`.
/// `Debug` redacts `api_key` and `signature`.
#[derive(Clone, PartialEq, Eq)]
pub struct BackpackWsAuth {
    pub api_key: String,
    pub signature: String,
    pub timestamp: String,
    pub window: String,
}

impl fmt::Debug for BackpackWsAuth {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BackpackWsAuth")
            .field("api_key", &"<redacted>")
            .field("signature", &"<redacted>")
            .field("timestamp", &self.timestamp)
            .field("window", &self.window)
            .finish()
    }
}

impl BackpackWsAuth {
    pub fn into_array(self) -> [String; 4] {
        [self.api_key, self.signature, self.timestamp, self.window]
    }
}

/// Ed25519 signer for Backpack Exchange REST and WebSocket requests.
#[derive(Clone)]
pub struct BackpackSigner {
    api_key: String,
    signing_key: SigningKey,
}

impl fmt::Debug for BackpackSigner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BackpackSigner")
            .field("api_key", &"<redacted>")
            .field("signing_key", &"<redacted>")
            .finish()
    }
}

impl BackpackSigner {
    /// Construct from an explicit `SigningKey`, verifying optional base64 `api_key` matches.
    pub fn from_signing_key(api_key: Option<&str>, signing_key: SigningKey) -> Result<Self> {
        let derived_b64 = BASE64.encode(signing_key.verifying_key().as_bytes());
        if let Some(provided) = api_key {
            let provided_trimmed = provided.trim();
            ensure!(!provided_trimmed.is_empty(), "Backpack API key is empty");
            let provided_bytes = BASE64
                .decode(provided_trimmed)
                .context("Invalid base64 Backpack API key")?;
            ensure!(
                provided_bytes.as_slice() == signing_key.verifying_key().as_bytes(),
                "Backpack API key does not match Ed25519 signing key"
            );
            return Ok(Self {
                api_key: provided_trimmed.to_owned(),
                signing_key,
            });
        }
        Ok(Self {
            api_key: derived_b64,
            signing_key,
        })
    }

    /// Construct from a base64-encoded 32-byte Ed25519 seed or 64-byte expanded keypair.
    /// Zeroizes all decoded secret buffers on return/drop.
    pub fn from_base64(api_key: Option<&str>, secret_b64: &str) -> Result<Self> {
        let secret_bytes = Zeroizing::new(
            BASE64
                .decode(secret_b64.trim())
                .context("Invalid base64 Backpack secret key")?,
        );
        let mut seed = Zeroizing::new([0_u8; 32]);
        match secret_bytes.len() {
            32 => seed.copy_from_slice(&secret_bytes),
            64 => {
                seed.copy_from_slice(&secret_bytes[..32]);
                let candidate = SigningKey::from_bytes(&seed);
                ensure!(
                    candidate.verifying_key().as_bytes() == &secret_bytes[32..64],
                    "Expanded 64-byte Backpack secret key public suffix mismatch"
                );
            }
            len => {
                return Err(anyhow!(
                    "Backpack secret key must decode to 32 or 64 bytes, got {len}"
                ));
            }
        }
        let signing_key = SigningKey::from_bytes(&seed);
        Self::from_signing_key(api_key, signing_key)
    }

    pub fn api_key(&self) -> &str {
        &self.api_key
    }

    pub fn sign_rest(
        &self,
        instruction: &str,
        params: &BTreeMap<String, String>,
        timestamp_ms: u64,
        window_ms: u64,
    ) -> Result<BackpackAuthHeaders> {
        let payload =
            build_canonical_signing_payload(instruction, params, timestamp_ms, window_ms)?;
        let sig = self.signing_key.sign(payload.as_bytes());
        Ok(BackpackAuthHeaders {
            api_key: self.api_key.clone(),
            timestamp: timestamp_ms.to_string(),
            window: window_ms.to_string(),
            signature: BASE64.encode(sig.to_bytes()),
        })
    }

    pub fn sign_json_map(
        &self,
        instruction: &str,
        params: &serde_json::Map<String, Value>,
        timestamp_ms: u64,
        window_ms: u64,
    ) -> Result<BackpackAuthHeaders> {
        let string_params = json_map_to_sorted_params(params)?;
        self.sign_rest(instruction, &string_params, timestamp_ms, window_ms)
    }

    pub fn sign_ws_subscribe(&self, timestamp_ms: u64, window_ms: u64) -> Result<BackpackWsAuth> {
        let empty = BTreeMap::new();
        let payload =
            build_canonical_signing_payload("subscribe", &empty, timestamp_ms, window_ms)?;
        let sig = self.signing_key.sign(payload.as_bytes());
        Ok(BackpackWsAuth {
            api_key: self.api_key.clone(),
            signature: BASE64.encode(sig.to_bytes()),
            timestamp: timestamp_ms.to_string(),
            window: window_ms.to_string(),
        })
    }
}

/// Build the canonical Backpack signing payload:
/// `instruction=<op>&<sorted_k=v>&timestamp=<ms>&window=<ms>`.
pub fn build_canonical_signing_payload(
    instruction: &str,
    params: &BTreeMap<String, String>,
    timestamp_ms: u64,
    window_ms: u64,
) -> Result<String> {
    ensure!(
        !instruction.trim().is_empty(),
        "instruction must not be empty"
    );
    ensure!(
        (1..=BACKPACK_VENUE_MAX_WINDOW_MS).contains(&window_ms),
        "window_ms must be in 1..={BACKPACK_VENUE_MAX_WINDOW_MS}"
    );

    let mut parts = Vec::with_capacity(params.len() + 3);
    parts.push(format!("instruction={instruction}"));
    for (k, v) in params {
        ensure!(
            !matches!(k.as_str(), "instruction" | "timestamp" | "window"),
            "reserved signing key {k:?} cannot appear in params"
        );
        parts.push(format!("{k}={v}"));
    }
    parts.push(format!("timestamp={timestamp_ms}"));
    parts.push(format!("window={window_ms}"));
    Ok(parts.join("&"))
}

/// Convert a JSON request body into the signed `key=value` set.
///
/// Per the official signing rules (<https://docs.backpack.exchange>, "Build the signing
/// string"): "Leave out fields that are absent or `null`, and fields that hold an object or
/// an array." Booleans sign as `true`/`false`; decimals must already be strings so the
/// signed text equals the sent text. Numbers are accepted only as integers (for example a
/// `u32` `clientId`); a float would risk a formatting mismatch and is refused.
pub(crate) fn json_map_to_sorted_params(
    map: &serde_json::Map<String, Value>,
) -> Result<BTreeMap<String, String>> {
    let mut out = BTreeMap::new();
    for (k, v) in map {
        let formatted = match v {
            Value::Null | Value::Object(_) | Value::Array(_) => continue,
            Value::String(s) => s.clone(),
            Value::Bool(b) => b.to_string(),
            Value::Number(n) if n.is_u64() || n.is_i64() => n.to_string(),
            Value::Number(_) => {
                return Err(anyhow!(
                    "Backpack parameter {k:?} must be sent as a decimal string, not a float"
                ));
            }
        };
        out.insert(k.clone(), formatted);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::{Signature, Verifier};

    #[test]
    fn canonical_signing_matches_ed25519_verification_and_sorts_keys() {
        let key = SigningKey::from_bytes(&[11_u8; 32]);
        let verifying = key.verifying_key();
        let signer = BackpackSigner::from_signing_key(None, key).unwrap();

        let mut params = BTreeMap::new();
        params.insert("symbol".into(), "SOL_USDC_PERP".into());
        params.insert("side".into(), "Bid".into());
        params.insert("price".into(), "142.50".into());
        params.insert("quantity".into(), "2.0".into());
        params.insert("orderType".into(), "Limit".into());
        params.insert("postOnly".into(), "true".into());

        let expected_payload = "instruction=orderExecute&orderType=Limit&postOnly=true&price=142.50&quantity=2.0&side=Bid&symbol=SOL_USDC_PERP&timestamp=1794325133000&window=5000";
        let built =
            build_canonical_signing_payload("orderExecute", &params, 1_794_325_133_000, 5_000)
                .unwrap();
        assert_eq!(built, expected_payload);

        let headers = signer
            .sign_rest(
                "orderExecute",
                &params,
                1_794_325_133_000,
                DEFAULT_WINDOW_MS,
            )
            .unwrap();
        assert_eq!(headers.timestamp, "1794325133000");
        assert_eq!(headers.window, "5000");

        let sig_bytes = BASE64.decode(&headers.signature).unwrap();
        let sig = Signature::from_slice(&sig_bytes).unwrap();
        verifying.verify(expected_payload.as_bytes(), &sig).unwrap();

        // Debug representation must never leak key material, the API key, or signatures.
        let dbg = format!("{signer:?}");
        assert!(dbg.contains("<redacted>"));
        assert!(!dbg.contains(signer.api_key()));
        let dbg_headers = format!("{headers:?}");
        assert!(!dbg_headers.contains(&headers.signature));
        assert!(!dbg_headers.contains(&headers.api_key));
        let ws = signer.sign_ws_subscribe(1_794_325_133_000, 5_000).unwrap();
        let dbg_ws = format!("{ws:?}");
        assert!(!dbg_ws.contains(&ws.signature) && !dbg_ws.contains(&ws.api_key));
    }

    #[test]
    fn json_params_follow_documented_omission_rules() {
        let body = serde_json::json!({
            "symbol": "SOL_USDC",
            "orderId": "28",
            "clientId": 7,
            "postOnly": true,
            "absent": null,
            "nested": {"a": 1},
            "list": [1, 2]
        });
        let params = json_map_to_sorted_params(body.as_object().unwrap()).unwrap();
        // Doc example: instruction=orderCancel&orderId=28&symbol=SOL_USDC&timestamp=...&window=5000
        let payload =
            build_canonical_signing_payload("orderCancel", &params, 1_614_550_000_000, 5_000)
                .unwrap();
        assert_eq!(
            payload,
            "instruction=orderCancel&clientId=7&orderId=28&postOnly=true&symbol=SOL_USDC&timestamp=1614550000000&window=5000"
        );
        let float = serde_json::json!({"price": 1.5});
        assert!(json_map_to_sorted_params(float.as_object().unwrap()).is_err());
    }

    #[test]
    fn window_and_query_params_are_bounded_and_wire_safe() {
        assert!(validate_window_ms(0).is_err());
        assert!(validate_window_ms(1).is_ok());
        assert!(validate_window_ms(MAX_WINDOW_MS).is_ok());
        assert!(validate_window_ms(MAX_WINDOW_MS + 1).is_err());
        // The signer itself never exceeds the venue maximum, whatever the caller passes.
        let empty = BTreeMap::new();
        assert!(
            build_canonical_signing_payload("x", &empty, 1, BACKPACK_VENUE_MAX_WINDOW_MS).is_ok()
        );
        assert!(
            build_canonical_signing_payload("x", &empty, 1, BACKPACK_VENUE_MAX_WINDOW_MS + 1)
                .is_err()
        );

        assert!(validate_signed_query_param("symbol", "SOL_USDC_PERP").is_ok());
        assert!(validate_signed_query_param("from", "1794325133000").is_ok());
        assert!(validate_signed_query_param("price", "-1.5").is_ok());
        for bad in ["", "a b", "a/b", "a&b=c", "a+b", "%41", "~x", "\u{e9}"] {
            assert!(
                validate_signed_query_param("symbol", bad).is_err(),
                "{bad:?}"
            );
        }
        assert!(validate_signed_query_param("", "x").is_err());
        assert!(validate_signed_query_param("a=b", "x").is_err());
    }

    #[test]
    fn base64_32_and_64_byte_keys_and_ws_subscribe_signature_verify() {
        let key = SigningKey::from_bytes(&[23_u8; 32]);
        let seed_b64 = BASE64.encode(key.to_bytes());
        let pub_b64 = BASE64.encode(key.verifying_key().as_bytes());

        let mut expanded = [0_u8; 64];
        expanded[..32].copy_from_slice(&key.to_bytes());
        expanded[32..].copy_from_slice(key.verifying_key().as_bytes());
        let expanded_b64 = BASE64.encode(expanded);

        let s1 = BackpackSigner::from_base64(Some(&pub_b64), &seed_b64).unwrap();
        let s2 = BackpackSigner::from_base64(None, &expanded_b64).unwrap();
        assert_eq!(s1.api_key(), pub_b64);
        assert_eq!(s2.api_key(), pub_b64);

        let ws_auth = s1.sign_ws_subscribe(1_794_325_134_000, 5_000).unwrap();
        let arr = ws_auth.into_array();
        assert_eq!(arr[0], pub_b64);
        assert_eq!(arr[2], "1794325134000");
        assert_eq!(arr[3], "5000");

        let sig_bytes = BASE64.decode(&arr[1]).unwrap();
        let sig = Signature::from_slice(&sig_bytes).unwrap();
        key.verifying_key()
            .verify(
                b"instruction=subscribe&timestamp=1794325134000&window=5000",
                &sig,
            )
            .unwrap();

        // Mismatched public key must fail closed.
        let wrong_pub = BASE64.encode([99_u8; 32]);
        assert!(BackpackSigner::from_base64(Some(&wrong_pub), &seed_b64).is_err());
    }
}
