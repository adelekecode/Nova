//! Embeds build metadata (git commit and rustc version) into `nova-server` at compile time.
//!
//! Both lookups degrade to `"unknown"` on failure (for example, when building from a source
//! archive with no `.git` directory) rather than failing the build. A build that has no `.git`
//! directory but knows its commit, such as that of the container image, passes it in
//! `NOVA_COMMIT`.
//!
//! It also says whether the build has a sanitizer, which keeps the system's allocator. See `src/heaps.rs`.

use std::{env, process::Command};

/// How much of a commit's hash is shown.
const SHA_LENGTH: usize = 8;

fn main() {
    println!("cargo:rustc-env=NOVA_BUILD_GIT_SHA={}", git_sha());
    println!(
        "cargo:rustc-env=NOVA_BUILD_RUSTC_VERSION={}",
        rustc_version()
    );
    println!("cargo:rustc-check-cfg=cfg(sanitized)");
    // rustc sets `sanitize` for a build with `-Zsanitizer`, but only a nightly compiler can read it.
    if env::var_os("CARGO_CFG_SANITIZE").is_some() {
        println!("cargo:rustc-cfg=sanitized");
    }
    println!("cargo:rerun-if-env-changed=NOVA_COMMIT");
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=../../.git/HEAD");
    // HEAD itself only changes on a branch switch, while its log also changes on every commit.
    println!("cargo:rerun-if-changed=../../.git/logs/HEAD");
}

fn git_sha() -> String {
    given_sha().unwrap_or_else(checked_out_sha)
}

/// The commit in `NOVA_COMMIT`. Empty means not given, so that callers can always pass it on.
///
/// Anything but a hash fails the build: a wrong commit is worse than none.
fn given_sha() -> Option<String> {
    let commit = env::var("NOVA_COMMIT")
        .ok()
        .filter(|commit| !commit.is_empty())?;
    assert!(
        commit.len() >= SHA_LENGTH && commit.bytes().all(|byte| byte.is_ascii_hexdigit()),
        "NOVA_COMMIT has to be a commit hash of at least {SHA_LENGTH} digits, not {commit:?}"
    );
    Some(commit[..SHA_LENGTH].to_ascii_lowercase())
}

fn checked_out_sha() -> String {
    Command::new("git")
        .args(["rev-parse", &format!("--short={SHA_LENGTH}"), "HEAD"])
        .output()
        .ok()
        .filter(|output| output.status.success())
        .and_then(|output| String::from_utf8(output.stdout).ok())
        .map_or_else(|| "unknown".to_owned(), |sha| sha.trim().to_owned())
}

fn rustc_version() -> String {
    let rustc = env::var("RUSTC").unwrap_or_else(|_| "rustc".to_owned());
    Command::new(rustc)
        .arg("--version")
        .output()
        .ok()
        .filter(|output| output.status.success())
        .and_then(|output| String::from_utf8(output.stdout).ok())
        .and_then(|full| full.split_whitespace().nth(1).map(str::to_owned))
        .unwrap_or_else(|| "unknown".to_owned())
}
