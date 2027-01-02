//! Embeds compile-time build provenance (`ALEPH_GIT_COMMIT`, `ALEPH_BUILD_PROFILE`)
//! and forwards the pinned Lighter signer RPATH when the optional `venue-lighter`
//! feature links `aleph-lighter-ffi` on Linux x86-64.

use std::env;

fn main() {
    emit_build_provenance();
    forward_lighter_signer_rpath();
}

fn emit_build_provenance() {
    println!("cargo::rerun-if-env-changed=ALEPH_BUILD_GIT_COMMIT");
    println!("cargo::rerun-if-env-changed=PROFILE");

    let git_commit = resolve_git_commit();
    let build_profile = env::var("PROFILE")
        .ok()
        .and_then(|s| sanitize_provenance_token(&s))
        .unwrap_or_else(|| "unknown".to_string());

    println!("cargo::rustc-env=ALEPH_GIT_COMMIT={git_commit}");
    println!("cargo::rustc-env=ALEPH_BUILD_PROFILE={build_profile}");
}

fn forward_lighter_signer_rpath() {
    println!("cargo::rerun-if-env-changed=ALEPH_PORTABLE_RELEASE");
    if let Ok(rpath) = env::var("DEP_LIGHTER_SIGNER_RPATH")
        && !rpath.is_empty()
    {
        println!("cargo::rustc-link-arg=-Wl,-rpath,{rpath}");
    }
}

fn sanitize_provenance_token(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || !trimmed.bytes().all(|b| b.is_ascii_graphic()) {
        return None;
    }
    Some(trimmed.to_string())
}

fn resolve_git_commit() -> String {
    if let Ok(raw) = env::var("ALEPH_BUILD_GIT_COMMIT")
        && let Some(clean) = sanitize_provenance_token(&raw)
    {
        if clean.len() > 12 && clean.bytes().all(|b| b.is_ascii_hexdigit()) {
            return clean[..12].to_string();
        }
        return clean;
    }

    // Default to a constant token for local/CI incremental builds so `.git/HEAD`
    // churn never invalidates the workspace cache. Release builds (`Makefile` /
    // `deploy/oasis`) inject the exact 12-char commit via `ALEPH_BUILD_GIT_COMMIT`.
    "dev".to_string()
}
