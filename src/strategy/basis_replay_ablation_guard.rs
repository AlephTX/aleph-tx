//! Sealed-holdout cohort governance guard (`W22`, `W28`, `W41–W46`) for offline ablation
//! matrices (`Milestone 25B + Round 10 P1-3`).
//!
//! Enforces fail-closed rejection across cohort labels, symbol names, raw paths, and
//! canonicalized ancestor paths (catching symlinks even for unmaterialized target files).

use super::super::{PortfolioReplayManifest, resolve_manifest_path};
use anyhow::{Context, Result, ensure};
use std::fs;
use std::path::Path;

const SEALED_HOLDOUT_WINDOWS: [u32; 8] = [22, 28, 41, 42, 43, 44, 45, 46];

fn is_sealed_window(n: u32) -> bool {
    SEALED_HOLDOUT_WINDOWS.contains(&n)
}

fn parse_u32_prefix(bytes: &[u8], start: usize) -> Option<(u32, usize)> {
    let mut i = start;
    let mut val: u32 = 0;
    let mut digits = 0_usize;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        val = val
            .saturating_mul(10)
            .saturating_add(u32::from(bytes[i] - b'0'));
        i += 1;
        digits += 1;
    }
    (digits > 0).then_some((val, i))
}

/// Match case-insensitive `week`, `wk`, or `w` followed by an optional `_` or `-` separator.
fn parse_week_label_prefix(bytes: &[u8], start: usize) -> Option<usize> {
    let rest = bytes.get(start..)?;
    let prefix_len = if rest.len() >= 4 && rest[..4].eq_ignore_ascii_case(b"week") {
        4
    } else if rest.len() >= 2 && rest[..2].eq_ignore_ascii_case(b"wk") {
        2
    } else if matches!(rest.first(), Some(b'w' | b'W')) {
        1
    } else {
        return None;
    };
    let mut next = start + prefix_len;
    if prefix_len >= 2 {
        if matches!(bytes.get(next), Some(b'_' | b'-' | b' ')) {
            next += 1;
        }
    } else if matches!(bytes.get(next), Some(b'_' | b'-')) {
        next += 1;
    }
    Some(next)
}

#[derive(Clone, Copy)]
enum ContKind {
    Range,
    List,
}

/// Match range (`..=`, `..`, `-`, `~`, en/em-dash, optional `_`/`-`/` `-padded `to`) or comma list.
fn parse_continuation(bytes: &[u8], pos: usize) -> Option<(ContKind, usize)> {
    let mut p = pos;
    while matches!(bytes.get(p), Some(b' ')) {
        p += 1;
    }
    if bytes.get(p) == Some(&b',') {
        let mut after = p + 1;
        while matches!(bytes.get(after), Some(b' ')) {
            after += 1;
        }
        return Some((ContKind::List, after));
    }
    if bytes.get(p..p + 3) == Some(b"..=")
        || bytes.get(p..p + 3) == Some(&[0xE2, 0x80, 0x93])
        || bytes.get(p..p + 3) == Some(&[0xE2, 0x80, 0x94])
    {
        let mut after = p + 3;
        while matches!(bytes.get(after), Some(b' ')) {
            after += 1;
        }
        return Some((ContKind::Range, after));
    }
    if bytes.get(p..p + 2) == Some(b"..") {
        let mut after = p + 2;
        while matches!(bytes.get(after), Some(b' ')) {
            after += 1;
        }
        return Some((ContKind::Range, after));
    }
    // Check optional `_`/`-`/space-padded `to` BEFORE bare `-` so `W40-to-42` consumes full connector.
    let mut t = p;
    if matches!(bytes.get(t), Some(b'_' | b'-')) {
        t += 1;
    }
    if bytes
        .get(t..t + 2)
        .is_some_and(|s| s.eq_ignore_ascii_case(b"to"))
    {
        let mut after = t + 2;
        if matches!(bytes.get(after), Some(b'_' | b'-' | b' ')) {
            after += 1;
        }
        while matches!(bytes.get(after), Some(b' ')) {
            after += 1;
        }
        return Some((ContKind::Range, after));
    }
    if matches!(bytes.get(p), Some(b'-' | b'~')) {
        let mut after = p + 1;
        while matches!(bytes.get(after), Some(b' ')) {
            after += 1;
        }
        return Some((ContKind::Range, after));
    }
    None
}

fn find_sealed_holdout_token(text: &str) -> Option<u32> {
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let boundary_before = i == 0 || !bytes[i - 1].is_ascii_alphanumeric();
        if boundary_before
            && let Some(num_start) = parse_week_label_prefix(bytes, i)
            && let Some((start_w, mut cur_end)) = parse_u32_prefix(bytes, num_start)
            && (cur_end == bytes.len() || !bytes[cur_end].is_ascii_digit())
        {
            if is_sealed_window(start_w) {
                return Some(start_w);
            }
            let mut prev_w = start_w;
            while let Some((kind, rhs_start)) = parse_continuation(bytes, cur_end) {
                let rhs_num = parse_week_label_prefix(bytes, rhs_start).unwrap_or(rhs_start);
                let Some((end_w, rhs_end)) = parse_u32_prefix(bytes, rhs_num) else {
                    break;
                };
                if rhs_end < bytes.len() && bytes[rhs_end].is_ascii_digit() {
                    break;
                }
                match kind {
                    ContKind::Range => {
                        let lo = prev_w.min(end_w);
                        let hi = prev_w.max(end_w);
                        if let Some(&hit) =
                            SEALED_HOLDOUT_WINDOWS.iter().find(|&&w| w >= lo && w <= hi)
                        {
                            return Some(hit);
                        }
                    }
                    ContKind::List => {
                        if is_sealed_window(end_w) {
                            return Some(end_w);
                        }
                    }
                }
                prev_w = end_w;
                cur_end = rhs_end;
            }
            i = cur_end;
            continue;
        }
        i += 1;
    }
    None
}

/// Reject any cohort label or path referencing sealed holdout windows (`W22`, `W28`, `W41–W46`).
pub fn validate_unsealed_identifier(kind: &str, text: &str) -> Result<()> {
    ensure!(!text.trim().is_empty(), "{kind} must be non-empty");
    if let Some(w) = find_sealed_holdout_token(text) {
        anyhow::bail!(
            "refusing sealed holdout window W{w} in {kind} '{text}' (W22, W28, W41-W46 are strictly sealed)"
        );
    }
    Ok(())
}

pub(crate) fn validate_unsealed_path(kind: &str, path: &Path) -> Result<()> {
    validate_unsealed_path_depth(kind, path, 0)
}

fn validate_unsealed_path_depth(kind: &str, path: &Path, depth: usize) -> Result<()> {
    ensure!(
        depth <= 16,
        "symlink nesting depth exceeded for {kind} '{}'",
        path.display()
    );
    let raw = path.to_string_lossy();
    if !raw.trim().is_empty() {
        validate_unsealed_identifier(kind, &raw)?;
    }
    // Inspect symlink ancestors (including dangling leaf symlinks where `exists() == false`) so
    // a symlink pointing into an unmaterialized sealed holdout path cannot bypass the guard.
    for anc in path.ancestors() {
        if anc.as_os_str().is_empty() {
            continue;
        }
        if let Ok(meta) = fs::symlink_metadata(anc)
            && meta.file_type().is_symlink()
        {
            let link_target = fs::read_link(anc)
                .with_context(|| format!("read_link {kind} '{}'", anc.display()))?;
            let resolved_target = if link_target.is_absolute() {
                link_target
            } else {
                anc.parent()
                    .map_or_else(|| link_target.clone(), |p| p.join(&link_target))
            };
            validate_unsealed_path_depth(kind, &resolved_target, depth + 1)?;
            if let Ok(rel) = path.strip_prefix(anc)
                && !rel.as_os_str().is_empty()
            {
                let combined = resolved_target.join(rel);
                validate_unsealed_path_depth(kind, &combined, depth + 1)?;
            }
        }
    }
    // Canonicalize the path itself if materialized, or the nearest existing ancestor so symlinks
    // pointing into sealed holdout directories cannot bypass the guard on unmaterialized targets.
    for anc in path.ancestors() {
        if anc.as_os_str().is_empty() || !anc.exists() {
            continue;
        }
        let canon = fs::canonicalize(anc)
            .with_context(|| format!("canonicalize {kind} '{}'", anc.display()))?;
        validate_unsealed_identifier(kind, &canon.to_string_lossy())?;
        if let Ok(rel) = path.strip_prefix(anc)
            && !rel.as_os_str().is_empty()
        {
            let combined = canon.join(rel);
            validate_unsealed_identifier(kind, &combined.to_string_lossy())?;
        }
        break;
    }
    Ok(())
}

/// Enforce unsealed-cohort governance across `cohort_label` and all manifest symbol/config/tape paths.
pub fn validate_unsealed_manifest(
    cohort_label: &str,
    manifest: &PortfolioReplayManifest,
    base_dir: Option<&Path>,
) -> Result<()> {
    validate_unsealed_identifier("cohort_label", cohort_label)?;
    for entry in &manifest.entries {
        validate_unsealed_identifier("manifest symbol", &entry.symbol)?;
        if !entry.config_path.as_os_str().is_empty() {
            let resolved = resolve_manifest_path(base_dir, &entry.config_path);
            validate_unsealed_path("manifest config_path", &resolved)?;
        }
        if !entry.tape_path.as_os_str().is_empty() {
            let resolved = resolve_manifest_path(base_dir, &entry.tape_path);
            validate_unsealed_path("manifest tape_path", &resolved)?;
        }
    }
    Ok(())
}

/// Write a UTF-8 artifact file while refusing leaf/ancestor symlinks and sealed holdout paths.
pub(crate) fn write_artifact_file(path: &Path, content: &str, label: &str) -> Result<()> {
    ensure!(
        !path
            .symlink_metadata()
            .is_ok_and(|m| m.file_type().is_symlink()),
        "refusing to write {label} through symlink '{}'",
        path.display()
    );
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)
            .with_context(|| format!("create parent dir for {label} '{}'", path.display()))?;
        let canon_parent = fs::canonicalize(parent)
            .with_context(|| format!("canonicalize {label} parent '{}'", parent.display()))?;
        validate_unsealed_path(label, &canon_parent)?;
        if let Some(leaf) = path.file_name() {
            validate_unsealed_path(label, &canon_parent.join(leaf))?;
        }
    }
    validate_unsealed_path(label, path)?;
    ensure!(
        !path
            .symlink_metadata()
            .is_ok_and(|m| m.file_type().is_symlink()),
        "refusing to write {label} through symlink '{}'",
        path.display()
    );
    fs::write(path, content).with_context(|| format!("write {label} '{}'", path.display()))
}
