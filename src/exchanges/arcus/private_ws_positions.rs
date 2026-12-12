//! Strict Arcus private WebSocket `positions` parser with raw-JSON duplicate-key rejection.
//!
//! Pre-validates raw WS text frames using a streaming `serde::de::Visitor` (`MapAccess`)
//! BEFORE `serde_json::Value` deserialization so duplicate outer JSON keys (e.g. two `"15"`
//! entries in `{"positions":{"15":{...},"15":{...}}}`) cannot silently overwrite earlier
//! positions. Also rejects duplicate `marketId` entries in array frames and stray sibling
//! keys in single-object position frames.

use super::ArcusWsPosition;
use anyhow::{Context, Result, bail, ensure};
use serde::de::{self, DeserializeSeed, Deserializer, MapAccess, SeqAccess, Visitor};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fmt;

const SINGLE_POSITION_ALLOWED_KEYS: &[&str] = &[
    "marketId",
    "marketDisplayName",
    "side",
    "size",
    "entryPrice",
    "unrealizedPnl",
    "sequenceNumber",
];

struct NoDuplicateKeysSeed;

impl<'de> DeserializeSeed<'de> for NoDuplicateKeysSeed {
    type Value = ();

    fn deserialize<D>(self, deserializer: D) -> std::result::Result<(), D::Error>
    where
        D: Deserializer<'de>,
    {
        deserializer.deserialize_any(NoDuplicateKeysVisitor)
    }
}

struct NoDuplicateKeysVisitor;

impl<'de> Visitor<'de> for NoDuplicateKeysVisitor {
    type Value = ();

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("any valid JSON value without duplicate object keys")
    }

    fn visit_bool<E: de::Error>(self, _v: bool) -> std::result::Result<(), E> {
        Ok(())
    }
    fn visit_i64<E: de::Error>(self, _v: i64) -> std::result::Result<(), E> {
        Ok(())
    }
    fn visit_u64<E: de::Error>(self, _v: u64) -> std::result::Result<(), E> {
        Ok(())
    }
    fn visit_f64<E: de::Error>(self, _v: f64) -> std::result::Result<(), E> {
        Ok(())
    }
    fn visit_str<E: de::Error>(self, _v: &str) -> std::result::Result<(), E> {
        Ok(())
    }
    fn visit_none<E: de::Error>(self) -> std::result::Result<(), E> {
        Ok(())
    }
    fn visit_unit<E: de::Error>(self) -> std::result::Result<(), E> {
        Ok(())
    }

    fn visit_seq<A>(self, mut seq: A) -> std::result::Result<(), A::Error>
    where
        A: SeqAccess<'de>,
    {
        while seq.next_element_seed(NoDuplicateKeysSeed)?.is_some() {}
        Ok(())
    }

    fn visit_map<A>(self, mut map: A) -> std::result::Result<(), A::Error>
    where
        A: MapAccess<'de>,
    {
        let mut seen: HashSet<String> = HashSet::new();
        while let Some(key) = map.next_key::<String>()? {
            if !seen.insert(key.clone()) {
                return Err(de::Error::custom(format!(
                    "duplicate JSON key '{key}' in Arcus WS positions frame"
                )));
            }
            map.next_value_seed(NoDuplicateKeysSeed)?;
        }
        Ok(())
    }
}

/// Stream-scan raw JSON text and fail closed if any JSON object contains duplicate keys.
pub fn validate_no_duplicate_json_keys(raw: &str) -> Result<()> {
    let mut de = serde_json::Deserializer::from_str(raw);
    NoDuplicateKeysSeed
        .deserialize(&mut de)
        .context("Arcus WS positions raw JSON failed duplicate-key validation")?;
    de.end()
        .context("trailing data in Arcus WS positions JSON frame")?;
    Ok(())
}

/// Parse a raw JSON `positions` payload string with streaming duplicate-key rejection
/// BEFORE `serde_json::Value` map materialization.
pub fn parse_positions_from_str(raw: &str) -> Result<(Vec<ArcusWsPosition>, Option<u64>)> {
    validate_no_duplicate_json_keys(raw)?;
    let contents: serde_json::Value =
        serde_json::from_str(raw).context("invalid JSON in Arcus WS positions payload")?;
    parse_positions(&contents)
}

/// Parse `positions` payload supporting snapshot Map (`{"15": {...}}`), live delta Array
/// (`[{...}]`), and strict single-position objects.
pub fn parse_positions(
    contents: &serde_json::Value,
) -> Result<(Vec<ArcusWsPosition>, Option<u64>)> {
    let seq = contents.get("sequenceNumber").and_then(|v| v.as_u64());
    let inner = contents.get("positions").unwrap_or(contents);

    if inner.is_array() {
        let list: Vec<ArcusWsPosition> = serde_json::from_value(inner.clone())?;
        let mut seen_markets = BTreeSet::new();
        for pos in &list {
            ensure!(
                seen_markets.insert(pos.market_id),
                "duplicate Arcus WS position marketId {} in array payload",
                pos.market_id
            );
        }
        let seq = seq.or_else(|| list.iter().filter_map(|p| p.sequence_number).max());
        return Ok((list, seq));
    }

    if let Some(obj) = inner.as_object() {
        // Distinguish a single position object vs a map keyed by canonical u16 string marketId.
        if obj.contains_key("marketId") {
            for key in obj.keys() {
                ensure!(
                    SINGLE_POSITION_ALLOWED_KEYS.contains(&key.as_str()),
                    "unexpected sibling key '{key}' in single-object Arcus WS position payload"
                );
            }
            let single: ArcusWsPosition = serde_json::from_value(inner.clone())?;
            let s = seq.or(single.sequence_number);
            return Ok((vec![single], s));
        }
        let mut keyed: BTreeMap<u16, ArcusWsPosition> = BTreeMap::new();
        for (raw_key, val) in obj {
            let key_id: u16 = raw_key
                .parse()
                .ok()
                .filter(|id: &u16| id.to_string() == *raw_key)
                .with_context(|| format!("invalid Arcus WS position marketId key '{raw_key}'"))?;
            let pos: ArcusWsPosition = serde_json::from_value(val.clone())?;
            ensure!(
                key_id == pos.market_id,
                "Arcus WS position marketId mismatch: key {key_id} != payload {}",
                pos.market_id
            );
            keyed.insert(key_id, pos);
        }
        let list: Vec<ArcusWsPosition> = keyed.into_values().collect();
        let s = seq.or_else(|| list.iter().filter_map(|p| p.sequence_number).max());
        return Ok((list, s));
    }

    bail!("unexpected positions payload shape")
}
