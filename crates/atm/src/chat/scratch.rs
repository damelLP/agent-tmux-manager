//! This part's private scratch space for pictures and recordings.

use std::fs;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

static FOLDER: OnceLock<Option<PathBuf>> = OnceLock::new();

/// Made on first use, owned by and accessible only to this part's user.
pub fn folder() -> Result<&'static Path, String> {
    FOLDER
        .get_or_init(|| {
            let base =
                std::env::var_os("XDG_RUNTIME_DIR").map_or_else(std::env::temp_dir, PathBuf::from);
            // Only a folder this part made itself is used: one already there may be someone else's.
            (0..100).find_map(|n| {
                let dir = base.join(format!("atm-chat-{}-{n}", std::process::id()));
                fs::DirBuilder::new()
                    .mode(0o700)
                    .create(&dir)
                    .ok()
                    .map(|()| dir)
            })
        })
        .as_deref()
        .ok_or_else(|| "cannot make a private folder for chat files".to_owned())
}

pub fn clear() {
    if let Some(Some(dir)) = FOLDER.get() {
        let _ = fs::remove_dir_all(dir);
    }
}
