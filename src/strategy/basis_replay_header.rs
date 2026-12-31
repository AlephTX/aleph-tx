//! Zero-DOM streaming probe for optional NDJSON line-1 and `.json` `"pair"` scenario headers
//! (`Milestone 44A`).
//!
//! Replaces 4 separate `serde_json::Value` DOM header parsers (including full-file `.json` DOM
//! reads) while preserving exact `val.get("pair").is_some() && val.get("legs").is_none()` and
//! lenient subfield semantics across malformed or arbitrarily large `"frames"` payloads.

use super::same_kernel_helpers::resolve_venue_settlement_currency;
use serde::Deserialize;
use serde::de::{self, Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor};
use std::fmt;
use std::fs::File;
use std::io::BufReader;
use std::path::Path;

/// Extracted metadata for one leg inside an optional tape/scenario `"pair"` header.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct PairHeaderLegMeta {
    pub(crate) settlement: Option<String>,
    pub(crate) venue: Option<String>,
    pub(crate) funding_interval_ms: Option<u64>,
}

/// Zero-DOM streaming probe of an optional NDJSON line-1 or `.json` `"pair"` header.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct PairHeaderProbe {
    pub(crate) has_pair: bool,
    pub(crate) has_legs: bool,
    pub(crate) pair_legs: Option<[PairHeaderLegMeta; 2]>,
}

impl PairHeaderProbe {
    #[inline]
    pub(crate) fn is_ndjson_header(&self) -> bool {
        self.has_pair && !self.has_legs
    }

    pub(crate) fn funding_intervals_ms(&self) -> Option<[u64; 2]> {
        let [l0, l1] = self.pair_legs.as_ref()?;
        Some([l0.funding_interval_ms?, l1.funding_interval_ms?])
    }

    pub(crate) fn settlement_currencies(&self) -> Option<[String; 2]> {
        let [l0, l1] = self.pair_legs.as_ref()?;
        let resolve = |leg: &PairHeaderLegMeta| -> String {
            if let Some(s) = leg
                .settlement
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("UNKNOWN"))
            {
                return s.to_owned();
            }
            let venue = leg.venue.as_deref().unwrap_or("");
            resolve_venue_settlement_currency(venue).to_owned()
        };
        Some([resolve(l0), resolve(l1)])
    }
}

fn drain_seq<'de, A: SeqAccess<'de>>(mut seq: A) -> std::result::Result<(), A::Error> {
    while seq.next_element::<IgnoredAny>()?.is_some() {}
    Ok(())
}

fn drain_map<'de, A: MapAccess<'de>>(mut map: A) -> std::result::Result<(), A::Error> {
    while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
    Ok(())
}

macro_rules! ignore_json_kinds {
    ($d:expr $(,)?) => {};
    ($d:expr, bool $(, $rest:ident)*) => {
        fn visit_bool<E: de::Error>(self, _: bool) -> std::result::Result<Self::Value, E> { Ok($d) }
        ignore_json_kinds!($d $(, $rest)*);
    };
    ($d:expr, i64 $(, $rest:ident)*) => {
        fn visit_i64<E: de::Error>(self, _: i64) -> std::result::Result<Self::Value, E> { Ok($d) }
        ignore_json_kinds!($d $(, $rest)*);
    };
    ($d:expr, u64 $(, $rest:ident)*) => {
        fn visit_u64<E: de::Error>(self, _: u64) -> std::result::Result<Self::Value, E> { Ok($d) }
        ignore_json_kinds!($d $(, $rest)*);
    };
    ($d:expr, f64 $(, $rest:ident)*) => {
        fn visit_f64<E: de::Error>(self, _: f64) -> std::result::Result<Self::Value, E> { Ok($d) }
        ignore_json_kinds!($d $(, $rest)*);
    };
    ($d:expr, str $(, $rest:ident)*) => {
        fn visit_str<E: de::Error>(self, _: &str) -> std::result::Result<Self::Value, E> { Ok($d) }
        ignore_json_kinds!($d $(, $rest)*);
    };
    ($d:expr, unit $(, $rest:ident)*) => {
        fn visit_unit<E: de::Error>(self) -> std::result::Result<Self::Value, E> { Ok($d) }
        ignore_json_kinds!($d $(, $rest)*);
    };
    ($d:expr, seq $(, $rest:ident)*) => {
        fn visit_seq<A: SeqAccess<'de>>(self, s: A) -> std::result::Result<Self::Value, A::Error> { drain_seq(s)?; Ok($d) }
        ignore_json_kinds!($d $(, $rest)*);
    };
    ($d:expr, map $(, $rest:ident)*) => {
        fn visit_map<A: MapAccess<'de>>(self, m: A) -> std::result::Result<Self::Value, A::Error> { drain_map(m)?; Ok($d) }
        ignore_json_kinds!($d $(, $rest)*);
    };
}

macro_rules! lenient_de {
    ($name:ident($inner:ty), $d:expr, [$($skip:ident),*], { $($body:tt)* }) => {
        struct $name($inner);
        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D: Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
                struct V;
                impl<'de> Visitor<'de> for V {
                    type Value = $name;
                    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result { f.write_str("json") }
                    $($body)*
                    ignore_json_kinds!($name($d), $($skip),*);
                }
                d.deserialize_any(V)
            }
        }
    };
}

#[derive(Deserialize)]
#[serde(field_identifier, rename_all = "snake_case")]
enum HeaderFieldKey {
    Pair,
    Legs,
    Settlement,
    Venue,
    Funding,
    IntervalMs,
    #[serde(other)]
    Other,
}

lenient_de!(
    LenientOptString(Option<String>),
    None,
    [bool, i64, u64, f64, unit, seq, map],
    {
        fn visit_str<E: de::Error>(self, v: &str) -> std::result::Result<Self::Value, E> {
            Ok(LenientOptString(Some(v.to_owned())))
        }
        fn visit_string<E: de::Error>(self, v: String) -> std::result::Result<Self::Value, E> {
            Ok(LenientOptString(Some(v)))
        }
    }
);

lenient_de!(
    LenientOptU64(Option<u64>),
    None,
    [bool, f64, str, unit, seq, map],
    {
        fn visit_u64<E: de::Error>(self, v: u64) -> std::result::Result<Self::Value, E> {
            Ok(LenientOptU64(Some(v)))
        }
        fn visit_i64<E: de::Error>(self, v: i64) -> std::result::Result<Self::Value, E> {
            Ok(LenientOptU64(u64::try_from(v).ok()))
        }
    }
);

lenient_de!(
    LenientFundingInterval(Option<u64>),
    None,
    [bool, i64, u64, f64, str, unit, seq],
    {
        fn visit_map<A: MapAccess<'de>>(
            self,
            mut map: A,
        ) -> std::result::Result<Self::Value, A::Error> {
            let mut interval_ms = None;
            while let Some(k) = map.next_key::<HeaderFieldKey>()? {
                if matches!(k, HeaderFieldKey::IntervalMs) {
                    interval_ms = map.next_value::<LenientOptU64>()?.0;
                } else {
                    let _ = map.next_value::<IgnoredAny>()?;
                }
            }
            Ok(LenientFundingInterval(interval_ms))
        }
    }
);

lenient_de!(
    LenientLegMeta(PairHeaderLegMeta),
    PairHeaderLegMeta::default(),
    [bool, i64, u64, f64, str, unit, seq],
    {
        fn visit_map<A: MapAccess<'de>>(
            self,
            mut map: A,
        ) -> std::result::Result<Self::Value, A::Error> {
            let mut meta = PairHeaderLegMeta::default();
            while let Some(k) = map.next_key::<HeaderFieldKey>()? {
                match k {
                    HeaderFieldKey::Settlement => {
                        meta.settlement = map.next_value::<LenientOptString>()?.0
                    }
                    HeaderFieldKey::Venue => meta.venue = map.next_value::<LenientOptString>()?.0,
                    HeaderFieldKey::Funding => {
                        meta.funding_interval_ms = map.next_value::<LenientFundingInterval>()?.0
                    }
                    _ => {
                        let _ = map.next_value::<IgnoredAny>()?;
                    }
                }
            }
            Ok(LenientLegMeta(meta))
        }
    }
);

lenient_de!(
    LenientLegPair(Option<[PairHeaderLegMeta; 2]>),
    None,
    [bool, i64, u64, f64, str, unit, map],
    {
        fn visit_seq<A: SeqAccess<'de>>(
            self,
            mut seq: A,
        ) -> std::result::Result<Self::Value, A::Error> {
            let Some(l0) = seq.next_element::<LenientLegMeta>()? else {
                return Ok(LenientLegPair(None));
            };
            let Some(l1) = seq.next_element::<LenientLegMeta>()? else {
                return Ok(LenientLegPair(None));
            };
            if seq.next_element::<IgnoredAny>()?.is_some() {
                drain_seq(seq)?;
                return Ok(LenientLegPair(None));
            }
            Ok(LenientLegPair(Some([l0.0, l1.0])))
        }
    }
);

lenient_de!(
    LenientPairBody(Option<[PairHeaderLegMeta; 2]>),
    None,
    [bool, i64, u64, f64, str, unit, seq],
    {
        fn visit_map<A: MapAccess<'de>>(
            self,
            mut map: A,
        ) -> std::result::Result<Self::Value, A::Error> {
            let mut legs = None;
            while let Some(k) = map.next_key::<HeaderFieldKey>()? {
                if matches!(k, HeaderFieldKey::Legs) {
                    legs = map.next_value::<LenientLegPair>()?.0;
                } else {
                    let _ = map.next_value::<IgnoredAny>()?;
                }
            }
            Ok(LenientPairBody(legs))
        }
    }
);

impl<'de> Deserialize<'de> for PairHeaderProbe {
    fn deserialize<D: Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = PairHeaderProbe;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("JSON object")
            }
            fn visit_map<A: MapAccess<'de>>(
                self,
                mut map: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                let mut probe = PairHeaderProbe::default();
                while let Some(k) = map.next_key::<HeaderFieldKey>()? {
                    match k {
                        HeaderFieldKey::Pair => {
                            probe.has_pair = true;
                            probe.pair_legs = map.next_value::<LenientPairBody>()?.0;
                        }
                        HeaderFieldKey::Legs => {
                            probe.has_legs = true;
                            let _ = map.next_value::<IgnoredAny>()?;
                        }
                        _ => {
                            let _ = map.next_value::<IgnoredAny>()?;
                        }
                    }
                }
                Ok(probe)
            }
        }
        d.deserialize_map(V)
    }
}

/// Zero-DOM probe of a single JSON object line for optional `"pair"` / `"legs"` header fields.
pub(crate) fn parse_pair_header_line(trimmed: &str) -> Option<PairHeaderProbe> {
    serde_json::from_str::<PairHeaderProbe>(trimmed).ok()
}

/// Zero-DOM probe matching NDJSON line-1 scenario headers (`"pair"` present and `"legs"` absent).
pub(crate) fn parse_ndjson_pair_header_line(trimmed: &str) -> Option<PairHeaderProbe> {
    parse_pair_header_line(trimmed).filter(PairHeaderProbe::is_ndjson_header)
}

/// Streaming zero-DOM probe of a `.json` tape/scenario file's top-level `"pair"` header
/// (rejects top-level arrays on byte 0 and skips `"frames"` via `IgnoredAny`).
pub(crate) fn parse_json_pair_header_file(path: &Path) -> Option<PairHeaderProbe> {
    let file = File::open(path).ok()?;
    let reader = BufReader::with_capacity(64 * 1024, file);
    serde_json::from_reader::<_, PairHeaderProbe>(reader).ok()
}
