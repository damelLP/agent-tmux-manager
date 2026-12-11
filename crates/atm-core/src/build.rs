//! What this binary was built from: the version, and the commit when the build named one.
//!
//! The version alone cannot tell two builds of one release apart. A build made with `ATM_BUILD_COMMIT` set to a
//! full commit id carries that id, so a running `atmd` can say exactly which commit it is.

/// The crate version, the same for every crate of the workspace.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// The commit id the build named, or empty.
const STAMP: &str = env!("ATM_BUILD_COMMIT_STAMP");

/// The full id of the commit this binary was built from. `None` when the build named none.
pub fn commit() -> Option<&'static str> {
    (!STAMP.is_empty()).then_some(STAMP)
}

/// The version and, when known, the commit: `0.9.0 (<commit>)`, or `0.9.0` alone.
pub fn describe(version: &str, commit: Option<&str>) -> String {
    match commit {
        Some(commit) => format!("{version} ({commit})"),
        None => version.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_commit_follows_the_version_only_when_known() {
        assert_eq!(describe("1.2.3", Some("abc")), "1.2.3 (abc)");
        assert_eq!(describe("1.2.3", None), "1.2.3");
    }

    #[test]
    fn a_stamp_is_a_full_commit_id() {
        // The build script refuses anything else, so a stamp that is present can be compared with a commit id.
        if let Some(commit) = commit() {
            assert_eq!(commit.len(), 40);
            assert!(commit.bytes().all(|b| b.is_ascii_hexdigit()));
        }
    }
}
