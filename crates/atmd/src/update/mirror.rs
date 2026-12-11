//! The updater's own bare repository: main, as fetched from the owner's checkout.
//!
//! Agents can write the checkout, so git is never run inside it and nothing in it is taken on trust. Main is
//! fetched from it through a `file://` address into this repository, which only the owner can write: the
//! receiving side names every object by what it holds, so a commit id read here names that commit's content or
//! nothing. Both the updater and the daemon read main here and nowhere else.
//!
//! The fetch does run git's serving side (`upload-pack`) in the checkout, with the checkout's own settings.
//! git serves any repository that way without trusting it: the setting that names a command for it to run
//! (`uploadpack.packObjectsHook`) is read only from the user's and the system's settings, never from the
//! repository's. The git here reads no user settings at all: its home is the updater's own folder, and
//! because the code of a commit that was built can have written there, it is told to read none
//! (`GIT_CONFIG_GLOBAL`). The system's settings are root's.

use super::Layout;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Main of the checkout, as last fetched.
pub(crate) const MAIN: &str = "refs/update/main";

pub(crate) struct Mirror {
    git: PathBuf,
    /// The `PATH` git itself runs with.
    path: OsString,
    layout: Layout,
}

impl Mirror {
    pub fn new(git: PathBuf, path: OsString, layout: Layout) -> Self {
        Self { git, path, layout }
    }

    /// With the git found on `path`. `None`: there is none.
    pub fn find(path: &OsStr, layout: &Layout) -> Option<Self> {
        Some(Self::new(
            on_path(path, "git")?,
            path.to_owned(),
            layout.clone(),
        ))
    }

    /// Git, never inside the checkout, never asking for a password, and with no user's git settings: not the
    /// owner's, and not what a built commit's code may have left in the home it is given.
    fn plain(&self) -> Command {
        let mut git = Command::new(&self.git);
        git.current_dir(self.layout.dir())
            .env_clear()
            .env("HOME", self.layout.home())
            .env("PATH", &self.path)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_TERMINAL_PROMPT", "0");
        git
    }

    /// Git on this repository.
    pub fn git(&self) -> Command {
        let mut dir = OsString::from("--git-dir=");
        dir.push(self.layout.repo());
        let mut git = self.plain();
        git.arg(dir);
        git
    }

    /// The command that makes this repository. `None`: it is there.
    pub fn init(&self) -> Option<Command> {
        let repo = self.layout.repo();
        if repo.join("HEAD").is_file() {
            return None;
        }
        let mut init = self.plain();
        init.args(["init", "--quiet", "--bare"]).arg(repo);
        Some(init)
    }

    /// The command that fetches main of `checkout` to [`MAIN`], wherever main has moved to.
    pub fn fetch(&self, checkout: &Path) -> Command {
        let mut fetch = self.git();
        fetch
            .args(["fetch", "--quiet", "--no-tags", "--force"])
            .arg(file_url(checkout))
            .arg(format!("+refs/heads/main:{MAIN}"));
        fetch
    }
}

/// The first executable file called `name` in the folders of `path`.
pub(crate) fn on_path(path: &OsStr, name: &str) -> Option<PathBuf> {
    std::env::split_paths(path)
        .map(|dir| dir.join(name))
        .find(|file| {
            file.is_absolute()
                && fs::metadata(file)
                    .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        })
}

/// `path` as a `file://` address, which git treats as a remote like any other: the objects come through its
/// transfer and are named by what they hold on arrival, whatever the checkout's own store borrows or points
/// to. git reads `%41` in such an address as `A`, so every byte that is not plainly part of a path is written
/// that way.
fn file_url(path: &Path) -> OsString {
    let mut url = String::from("file://");
    for &byte in path.as_os_str().as_bytes() {
        if byte.is_ascii_alphanumeric() || b"/-._~".contains(&byte) {
            url.push(char::from(byte));
        } else {
            url.push_str(&format!("%{byte:02X}"));
        }
    }
    url.into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_checkout_is_named_as_an_address_git_reads_back_as_the_same_path() {
        assert_eq!(
            file_url(Path::new("/home/ada/check out%41/a-b_c.d~")),
            "file:///home/ada/check%20out%2541/a-b_c.d~"
        );
    }
}
