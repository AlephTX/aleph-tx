//! Pins the bundled Lighter signer to a known digest, links it, and embeds
//! compile-time build provenance (`ALEPH_GIT_COMMIT`, `ALEPH_BUILD_PROFILE`).

use sha2::{Digest, Sha256};
use std::path::Path;
use std::process::Command;
use std::{env, fs};

const SIGNER_FILE: &str = "lighter-signer-linux-amd64.so";
const SIGNER_SHA256: &str = "e4f0355e499c8608db4eae26824b81105b0d6a9fb91374661e61c1b4c70cc72c";

fn main() {
    println!("cargo::rerun-if-changed=src/native/{SIGNER_FILE}");
    println!("cargo::rerun-if-env-changed=ALEPH_PORTABLE_RELEASE");
    emit_build_provenance();
    if let Err(message) = link_signer() {
        println!("cargo::error={message}");
    }
}

fn emit_build_provenance() {
    println!("cargo::rerun-if-env-changed=ALEPH_BUILD_GIT_COMMIT");
    println!("cargo::rerun-if-env-changed=PROFILE");

    let manifest_dir = env::var_os("CARGO_MANIFEST_DIR");
    if let Some(dir) = manifest_dir.as_deref() {
        let git_head = Path::new(dir).join(".git/HEAD");
        if git_head.is_file() {
            println!("cargo::rerun-if-changed=.git/HEAD");
        }
    }

    let git_commit = resolve_git_commit(manifest_dir.as_deref().map(Path::new));
    let build_profile = env::var("PROFILE")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "unknown".to_string());

    println!("cargo::rustc-env=ALEPH_GIT_COMMIT={git_commit}");
    println!("cargo::rustc-env=ALEPH_BUILD_PROFILE={build_profile}");
}

fn resolve_git_commit(manifest_dir: Option<&Path>) -> String {
    if let Ok(raw) = env::var("ALEPH_BUILD_GIT_COMMIT") {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            if trimmed.len() > 12 && trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
                return trimmed[..12].to_string();
            }
            return trimmed.to_string();
        }
    }

    let mut cmd = Command::new("git");
    cmd.args(["rev-parse", "--short=12", "HEAD"]);
    if let Some(dir) = manifest_dir {
        cmd.current_dir(dir);
    }
    if let Ok(output) = cmd.output()
        && output.status.success()
        && let Ok(text) = String::from_utf8(output.stdout)
    {
        let trimmed = text.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }

    "unknown".to_string()
}

fn link_signer() -> Result<(), String> {
    let manifest_dir = env::var_os("CARGO_MANIFEST_DIR").ok_or("CARGO_MANIFEST_DIR is not set")?;
    let native_dir = Path::new(&manifest_dir).join("src/native");
    verify_signer(&native_dir.join(SIGNER_FILE))?;

    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("linux")
        || env::var("CARGO_CFG_TARGET_ARCH").as_deref() != Ok("x86_64")
    {
        return Ok(());
    }
    println!("cargo::rustc-link-search=native={}", native_dir.display());
    println!("cargo::rustc-link-lib=dylib:+verbatim={SIGNER_FILE}");
    if env::var("ALEPH_PORTABLE_RELEASE").as_deref() == Ok("1") {
        println!("cargo::rustc-link-arg=-Wl,-rpath,$ORIGIN/../lib");
    } else {
        println!("cargo::rustc-link-arg=-Wl,-rpath,{}", native_dir.display());
    }
    Ok(())
}

fn verify_signer(path: &Path) -> Result<(), String> {
    let bytes = fs::read(path).map_err(|err| {
        format!(
            "cannot read bundled native signer {}: {err}",
            path.display()
        )
    })?;
    let actual = hex::encode(Sha256::digest(&bytes));
    if actual == SIGNER_SHA256 {
        return Ok(());
    }
    Err(format!(
        "native signer SHA-256 mismatch at {}: expected {SIGNER_SHA256}, got {actual}",
        path.display()
    ))
}
