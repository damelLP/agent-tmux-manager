//! Stamps the build with the commit it was made from, when the builder names one.
//!
//! The commit comes only from `ATM_BUILD_COMMIT`, never from a look at the source folder: a checkout can hold
//! changes its `HEAD` does not, and a stamp that can be wrong proves nothing. A build that names no commit says so.

use std::process::ExitCode;

fn main() -> ExitCode {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed=ATM_BUILD_COMMIT");
    let commit = std::env::var("ATM_BUILD_COMMIT").unwrap_or_default();
    let full_id = commit.len() == 40
        && commit
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
    if !commit.is_empty() && !full_id {
        eprintln!("ATM_BUILD_COMMIT must be a full commit id: forty lowercase hex digits");
        return ExitCode::FAILURE;
    }
    println!("cargo:rustc-env=ATM_BUILD_COMMIT_STAMP={commit}");
    ExitCode::SUCCESS
}
