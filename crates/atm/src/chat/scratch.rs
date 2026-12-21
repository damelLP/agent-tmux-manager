//! This part's private scratch space for pictures, recordings and popups.

use std::fs;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

static FOLDER: OnceLock<Option<PathBuf>> = OnceLock::new();

/// Made on first use, owned by and accessible only to this part's user. Popup workers take this path
/// before they start, so the part can remove their files at shutdown without joining the workers.
pub fn folder() -> Result<&'static Path, String> {
    FOLDER
        .get_or_init(|| {
            let runtime = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from);
            create_folder(runtime.as_deref(), &std::env::temp_dir())
        })
        .as_deref()
        .ok_or_else(|| "cannot make a private folder for chat files".to_owned())
}

fn create_folder(runtime: Option<&Path>, temp: &Path) -> Option<PathBuf> {
    let under = |base: &Path| {
        // Only a folder this part made itself is used: one already there may be someone else's.
        (0..100).find_map(|n| {
            let dir = base.join(format!("atm-chat-{}-{n}", std::process::id()));
            fs::DirBuilder::new()
                .mode(0o700)
                .create(&dir)
                .ok()
                .map(|()| dir)
        })
    };
    runtime
        .filter(|base| base.is_absolute())
        .and_then(under)
        .or_else(|| under(temp))
}

pub fn clear() {
    if let Some(Some(dir)) = FOLDER.get() {
        let _ = fs::remove_dir_all(dir);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn creates_a_private_folder_under_the_first_usable_base() {
        let runtime = tempfile::tempdir().unwrap();
        let temp = tempfile::tempdir().unwrap();
        let existing = runtime
            .path()
            .join(format!("atm-chat-{}-0", std::process::id()));
        fs::create_dir(&existing).unwrap();
        let first = create_folder(Some(runtime.path()), temp.path()).unwrap();
        assert_eq!(first.parent(), Some(runtime.path()));
        assert_ne!(first, existing, "never use a directory we did not create");
        assert_eq!(
            first.metadata().unwrap().permissions().mode() & 0o777,
            0o700
        );

        let missing = runtime.path().join("missing-base");
        let fallback =
            create_folder(Some(&missing), temp.path()).expect("fall back to the second base");
        assert_eq!(fallback.parent(), Some(temp.path()));
        assert_eq!(
            fallback.metadata().unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert!(!missing.exists());

        let parents = ["", "."].map(|base| {
            let dir = create_folder(Some(Path::new(base)), temp.path()).unwrap();
            // Clean up even if a regression put the scratch directory in the current directory.
            fs::remove_dir(&dir).unwrap();
            dir.parent().map(Path::to_path_buf)
        });
        assert_eq!(
            parents,
            [Some(temp.path().to_owned()), Some(temp.path().to_owned())],
            "empty and relative runtime bases must not create scratch in the current directory"
        );
    }
}
