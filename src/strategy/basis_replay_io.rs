//! Shared generic offline artifact I/O, canonical digest validation, and CLI flag parsing
//! helpers reused across all `basis_replay_*` governance & research modules (`Milestone 41C`).

use super::ablation::guard::{
    validate_unsealed_identifier, validate_unsealed_path, write_artifact_file,
};
use super::dossier::{
    MAX_DOSSIER_JSON_BYTES, hex_lower, reject_symlink_and_check_regular_file,
    stabilize_json_value_floats,
};
use anyhow::{Context, Result, ensure};
use serde::Serialize;
use serde::de::DeserializeOwned;
use sha2::{Digest, Sha256};
use std::fs;
use std::path::{Path, PathBuf};
use std::str::FromStr;

/// Canonical maximum byte size for offline JSON governance artifacts (`64 MiB`).
pub(super) const MAX_ARTIFACT_JSON_BYTES: u64 = MAX_DOSSIER_JSON_BYTES;

/// Canonical finite floating-point closeness check (`1e-9` absolute/relative floor) shared across
/// all offline audit, replay verification, and promotion governance modules (`Milestone 42C`).
#[inline]
pub(super) fn f64_close(a: f64, b: f64) -> bool {
    a.is_finite() && b.is_finite() && (a - b).abs() <= 1e-9_f64.max(1e-9 * a.abs().max(b.abs()))
}

/// Optional [`f64_close`] helper (`None == None`, `Some(x) == Some(y)` via `f64_close`).
#[inline]
pub(super) fn opt_f64_close(a: Option<f64>, b: Option<f64>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(x), Some(y)) => f64_close(x, y),
        _ => false,
    }
}

/// Compute the canonical lowercase hex SHA-256 digest of a serializable governance artifact after
/// clearing its embedded digest field via `clear_digest`.
pub(super) fn compute_canonical_json_sha256<T: Serialize + Clone>(
    value: &T,
    clear_digest: impl FnOnce(&mut T),
    label: &str,
) -> Result<String> {
    let mut canonical = value.clone();
    clear_digest(&mut canonical);
    let bytes =
        serde_json::to_vec(&canonical).with_context(|| format!("serialize canonical {label}"))?;
    Ok(hex_lower(&Sha256::digest(&bytes)))
}

/// Stabilize every finite `f64` inside a governance artifact to its `serde_json` decimal fixed
/// point and verify deterministic JSON round-trip equality.
pub(super) fn stabilize_json_roundtrip<T: Serialize + DeserializeOwned + PartialEq>(
    value: &mut T,
    label: &str,
) -> Result<()> {
    let mut val = serde_json::to_value(&*value)
        .with_context(|| format!("serialize {label} for stabilization"))?;
    stabilize_json_value_floats(&mut val);
    *value =
        serde_json::from_value(val).with_context(|| format!("deserialize stabilized {label}"))?;
    let bytes =
        serde_json::to_vec(&*value).with_context(|| format!("re-serialize stabilized {label}"))?;
    let reparsed: T =
        serde_json::from_slice(&bytes).with_context(|| format!("re-parse stabilized {label}"))?;
    ensure!(
        reparsed == *value,
        "{label} failed deterministic JSON round-trip stabilization"
    );
    Ok(())
}

/// Validate a canonical 64-character lowercase hexadecimal SHA-256 digest.
pub(super) fn validate_canonical_lower_sha256(field: &str, value: &str) -> Result<()> {
    ensure!(
        value.len() == 64
            && value
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')),
        "{field} must be a canonical 64-character lowercase hex SHA-256 digest"
    );
    Ok(())
}

/// Validate a non-empty, already-trimmed identifier free of sealed holdout tokens.
pub(super) fn validate_trimmed_unsealed_id(field: &str, value: &str) -> Result<()> {
    ensure!(
        !value.trim().is_empty() && value == value.trim(),
        "{field} must be non-empty and trimmed"
    );
    validate_unsealed_identifier(field, value)
}

/// Enforce `lstat` non-symlink, regular-file, optional byte cap, and canonicalized unsealed-path
/// guards on an offline input file, returning its canonical path and verified byte length.
pub(super) fn check_regular_non_symlink_input_with_len(
    path: &Path,
    label: &str,
    max_bytes: Option<u64>,
) -> Result<(PathBuf, u64)> {
    validate_unsealed_path(label, path)?;
    let byte_len = reject_symlink_and_check_regular_file(path, label)?;
    if let Some(cap) = max_bytes {
        ensure!(
            byte_len <= cap,
            "{label} '{}' exceeds maximum allowed size ({byte_len} > {cap} bytes)",
            path.display()
        );
    }
    let canon = fs::canonicalize(path)
        .with_context(|| format!("canonicalize {label} '{}'", path.display()))?;
    validate_unsealed_path(&format!("{label}_canonical"), &canon)?;
    Ok((canon, byte_len))
}

/// Enforce `lstat` non-symlink, regular-file, optional byte cap, and canonicalized unsealed-path
/// guards on an offline input file, returning its canonical path.
pub(super) fn check_regular_non_symlink_input(
    path: &Path,
    label: &str,
    max_bytes: Option<u64>,
) -> Result<PathBuf> {
    Ok(check_regular_non_symlink_input_with_len(path, label, max_bytes)?.0)
}

/// Load and deserialize a bounded non-symlink regular JSON artifact from an unsealed path.
pub(super) fn load_regular_json_file<T: DeserializeOwned>(path: &Path, label: &str) -> Result<T> {
    let (canon, _) =
        check_regular_non_symlink_input_with_len(path, label, Some(MAX_ARTIFACT_JSON_BYTES))?;
    let raw = fs::read_to_string(&canon)
        .with_context(|| format!("read {label} '{}'", canon.display()))?;
    serde_json::from_str(&raw).with_context(|| format!("parse {label} '{}'", path.display()))
}

/// Serialize an artifact to pretty JSON with trailing newline via fail-closed `write_artifact_file`.
pub(super) fn write_pretty_json_artifact<T: Serialize>(
    path: &Path,
    value: &T,
    label: &str,
) -> Result<()> {
    let mut pretty = serde_json::to_string_pretty(value)?;
    pretty.push('\n');
    write_artifact_file(path, &pretty, label)
}

/// Parse an optional single-use path flag (`--flag=PATH` or `--flag PATH`), rejecting duplicates
/// and empty paths.
pub(super) fn take_opt_path_flag(
    slot: &mut Option<PathBuf>,
    flag: &str,
    args: &[String],
    idx: &mut usize,
    usage: &str,
) -> Result<bool> {
    let arg = args[*idx].as_str();
    let eq = format!("{flag}=");
    if let Some(raw) = arg.strip_prefix(&eq) {
        ensure!(slot.is_none(), "duplicate {flag} flag");
        ensure!(!raw.trim().is_empty(), "{flag} path cannot be empty");
        *slot = Some(PathBuf::from(raw));
        *idx += 1;
        return Ok(true);
    }
    if arg == flag {
        ensure!(slot.is_none(), "duplicate {flag} flag");
        let raw = args
            .get(*idx + 1)
            .with_context(|| format!("{flag} requires a path; {usage}"))?;
        ensure!(!raw.trim().is_empty(), "{flag} path cannot be empty");
        *slot = Some(PathBuf::from(raw));
        *idx += 2;
        return Ok(true);
    }
    Ok(false)
}

/// Parse an optional single-use string flag (`--flag=VAL` or `--flag VAL`), optionally rejecting
/// blank/whitespace values.
pub(super) fn take_opt_string_flag(
    slot: &mut Option<String>,
    flag: &str,
    type_hint: &str,
    args: &[String],
    idx: &mut usize,
    usage: &str,
    reject_blank: bool,
) -> Result<bool> {
    let arg = args[*idx].as_str();
    let eq = format!("{flag}=");
    if let Some(raw) = arg.strip_prefix(&eq) {
        ensure!(slot.is_none(), "duplicate {flag} flag");
        if reject_blank {
            ensure!(!raw.trim().is_empty(), "{flag} value cannot be empty");
        }
        *slot = Some(raw.to_owned());
        *idx += 1;
        return Ok(true);
    }
    if arg == flag {
        ensure!(slot.is_none(), "duplicate {flag} flag");
        let raw = args
            .get(*idx + 1)
            .with_context(|| format!("{flag} requires {type_hint}; {usage}"))?;
        if reject_blank {
            ensure!(!raw.trim().is_empty(), "{flag} value cannot be empty");
        }
        *slot = Some(raw.clone());
        *idx += 2;
        return Ok(true);
    }
    Ok(false)
}

/// Parse an optional single-use typed flag (`--flag=VAL` or `--flag VAL`) via `FromStr`.
pub(super) fn take_opt_parsed_flag<T: FromStr>(
    slot: &mut Option<T>,
    flag: &str,
    type_hint: &str,
    args: &[String],
    idx: &mut usize,
    usage: &str,
) -> Result<bool>
where
    T::Err: std::error::Error + Send + Sync + 'static,
{
    let arg = args[*idx].as_str();
    let eq = format!("{flag}=");
    if let Some(raw) = arg.strip_prefix(&eq) {
        ensure!(slot.is_none(), "duplicate {flag} flag");
        *slot = Some(
            raw.parse::<T>()
                .with_context(|| format!("invalid {flag} '{raw}'"))?,
        );
        *idx += 1;
        return Ok(true);
    }
    if arg == flag {
        ensure!(slot.is_none(), "duplicate {flag} flag");
        let raw = args
            .get(*idx + 1)
            .with_context(|| format!("{flag} requires {type_hint}; {usage}"))?;
        *slot = Some(
            raw.parse::<T>()
                .with_context(|| format!("invalid {flag} '{raw}'"))?,
        );
        *idx += 2;
        return Ok(true);
    }
    Ok(false)
}
