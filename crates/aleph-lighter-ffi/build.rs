//! Pins the bundled Lighter signer `.so` to a known SHA-256 digest and emits
//! Linux x86-64 link directives plus `DEP_LIGHTER_SIGNER_RPATH` metadata for
//! downstream binaries (so zero-Lighter builds omit this crate and link zero Go runtime).

use sha2::{Digest, Sha256};
use std::path::Path;
use std::{env, fs};

const SIGNER_FILE: &str = "lighter-signer-linux-amd64.so";
const SIGNER_SHA256: &str = "e4f0355e499c8608db4eae26824b81105b0d6a9fb91374661e61c1b4c70cc72c";

fn main() {
    println!("cargo::rerun-if-changed=../../src/native/{SIGNER_FILE}");
    println!("cargo::rerun-if-env-changed=ALEPH_PORTABLE_RELEASE");
    if let Err(message) = link_signer() {
        println!("cargo::error={message}");
    }
}

fn link_signer() -> Result<(), String> {
    let manifest_dir = env::var_os("CARGO_MANIFEST_DIR").ok_or("CARGO_MANIFEST_DIR is not set")?;
    let raw_native_dir = Path::new(&manifest_dir).join("../../src/native");
    let native_dir = fs::canonicalize(&raw_native_dir).unwrap_or(raw_native_dir);
    verify_signer(&native_dir.join(SIGNER_FILE))?;

    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("linux")
        || env::var("CARGO_CFG_TARGET_ARCH").as_deref() != Ok("x86_64")
    {
        return Ok(());
    }

    println!("cargo::rustc-link-search=native={}", native_dir.display());
    println!("cargo::rustc-link-lib=dylib:+verbatim={SIGNER_FILE}");
    let rpath = if env::var("ALEPH_PORTABLE_RELEASE").as_deref() == Ok("1") {
        "$ORIGIN/../lib".to_string()
    } else {
        native_dir.display().to_string()
    };
    println!("cargo::rustc-link-arg=-Wl,-rpath,{rpath}");
    println!("cargo::metadata=rpath={rpath}");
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
