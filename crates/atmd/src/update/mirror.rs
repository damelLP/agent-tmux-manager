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
//! (`GIT_CONFIG_GLOBAL`). The system's settings are root's. The same goes for the attributes git reads from a
//! user's folder, which could change the files a commit is written out as: none are read.
//!
//! What the checkout's settings can still do is make the serving side work hard: many threads, a wide search for
//! similar files, large files held in memory. The settings that matter are given on the command line, which
//! git puts above the repository's own, and every git started here has a limit on its memory and on the size
//! of a file it writes, which what it starts inherits. What a fetch that was killed left half-written is
//! removed ([`Mirror::sweep`]).

use super::Layout;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Main of the checkout, as last fetched.
pub(crate) const MAIN: &str = "refs/update/main";

/// The most address space one git process may have, and the largest file it may write: far more than a
/// checkout of atm needs, and little enough that one made to be heavy fails instead of filling the machine.
const MEMORY: libc::rlim_t = 4 << 30;
const FILE: libc::rlim_t = 2 << 30;

/// The settings the serving side in the checkout runs with, whatever the checkout's own say: one thread, no
/// search for similar files, and large files passed through instead of held in memory.
const SERVING: [&str; 5] = [
    "pack.threads=1",
    "pack.window=0",
    "pack.windowMemory=64m",
    "core.bigFileThreshold=16m",
    "core.deltaBaseCacheLimit=96m",
];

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
            .env("GIT_TERMINAL_PROMPT", "0")
            .args(["-c", "core.attributesFile=/dev/null"]);
        // SAFETY: between fork and exec the closure only calls getrlimit and setrlimit, which may be called
        // there, and touches no memory but its own.
        unsafe { git.pre_exec(limit) };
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
            .arg(self.serving())
            .arg(file_url(checkout))
            .arg(format!("+refs/heads/main:{MAIN}"));
        fetch
    }

    /// The option that names the serving side: this same git, with [`SERVING`]. git hands the words to a
    /// shell, with the checkout after them.
    fn serving(&self) -> OsString {
        let mut option = OsString::from("--upload-pack='");
        // A quote in the path ends the quoted word, stands for itself, and opens the next.
        for &byte in self.git.as_os_str().as_bytes() {
            match byte {
                b'\'' => option.push("'\\''"),
                byte => option.push(OsStr::from_bytes(&[byte])),
            }
        }
        option.push("'");
        for setting in SERVING {
            option.push(" -c ");
            option.push(setting);
        }
        option.push(" upload-pack");
        option
    }

    /// Removes what a fetch that did not end left behind: the pack or the object it was receiving, and the
    /// locks it held on main and on the packed names, which would refuse every later fetch. Nothing else
    /// writes this repository while its caller holds the update's lock.
    pub fn sweep(&self) {
        let repo = self.layout.repo();
        for lock in [format!("{MAIN}.lock"), "packed-refs.lock".to_owned()] {
            let _ = fs::remove_file(repo.join(lock));
        }
        let objects = repo.join("objects");
        let Ok(folders) = fs::read_dir(&objects) else {
            return;
        };
        for folder in folders.flatten() {
            let Ok(files) = fs::read_dir(folder.path()) else {
                continue;
            };
            for file in files.flatten() {
                if file.file_name().as_bytes().starts_with(b"tmp_") {
                    let _ = fs::remove_file(file.path());
                }
            }
        }
    }
}

/// Lowers this process's limits to [`MEMORY`] and [`FILE`]; a limit that is lower already stays.
fn limit() -> io::Result<()> {
    for (what, most) in [(libc::RLIMIT_AS, MEMORY), (libc::RLIMIT_FSIZE, FILE)] {
        let mut now = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        // SAFETY: both calls take a number and a pointer to a value that lives for the call.
        if unsafe { libc::getrlimit(what, &mut now) } != 0 {
            return Err(io::Error::last_os_error());
        }
        let lower = libc::rlimit {
            rlim_cur: most.min(now.rlim_cur),
            rlim_max: most.min(now.rlim_max),
        };
        // SAFETY: as above.
        if unsafe { libc::setrlimit(what, &lower) } != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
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
    use std::process::Stdio;

    fn private_layout(dir: &Path) -> Layout {
        let layout = Layout::new(&dir.join("state"));
        layout.create().unwrap();
        layout
    }

    fn real_git() -> PathBuf {
        on_path(&std::env::var_os("PATH").unwrap(), "git").unwrap()
    }

    /// Runs a git command of the mirror's to its end; what it printed.
    fn done(mut git: Command) -> String {
        let out = git.stdin(Stdio::null()).output().unwrap();
        assert!(out.status.success(), "{git:?}: {out:?}");
        String::from_utf8(out.stdout).unwrap()
    }

    #[test]
    fn the_serving_side_is_this_git_with_settings_the_checkout_cannot_change() {
        let dir = tempfile::tempdir().unwrap();
        let layout = private_layout(dir.path());
        let mirror = Mirror::new("/opt/it's here/git".into(), "/usr/bin".into(), layout);
        let serving = "--upload-pack='/opt/it'\\''s here/git' -c pack.threads=1 -c pack.window=0 \
                       -c pack.windowMemory=64m -c core.bigFileThreshold=16m \
                       -c core.deltaBaseCacheLimit=96m upload-pack";
        assert_eq!(mirror.serving(), serving);
        let fetch = mirror.fetch(Path::new("/checkout"));
        let args: Vec<_> = fetch.get_args().collect();
        assert!(args.contains(&OsStr::new(serving)), "{args:?}");
    }

    /// Each git the mirror starts, and so what that git starts, can have only so much memory and write
    /// only so large a file.
    #[test]
    fn every_git_started_here_has_a_limit_on_memory_and_on_file_size() {
        let dir = tempfile::tempdir().unwrap();
        let layout = private_layout(dir.path());
        let stand_in = dir.path().join("git");
        fs::write(&stand_in, "#!/bin/sh\nexec cat /proc/self/limits\n").unwrap();
        fs::set_permissions(&stand_in, fs::Permissions::from_mode(0o755)).unwrap();
        let path = std::env::var_os("PATH").unwrap();
        let limits = done(Mirror::new(stand_in, path, layout).git());
        let of = |name: &str| -> Vec<String> {
            let line = limits.lines().find(|line| line.starts_with(name)).unwrap();
            let rest = line.strip_prefix(name).unwrap();
            rest.split_whitespace().take(2).map(str::to_owned).collect()
        };
        let most = |what, most: libc::rlim_t| {
            let mut now = libc::rlimit {
                rlim_cur: 0,
                rlim_max: 0,
            };
            assert_eq!(unsafe { libc::getrlimit(what, &mut now) }, 0);
            [most.min(now.rlim_cur), most.min(now.rlim_max)].map(|limit| limit.to_string())
        };
        assert_eq!(of("Max address space"), most(libc::RLIMIT_AS, 4 << 30));
        assert_eq!(of("Max file size"), most(libc::RLIMIT_FSIZE, 2 << 30));
        assert_eq!(most(libc::RLIMIT_AS, 4 << 30)[0], "4294967296");
    }

    #[test]
    fn what_a_fetch_that_was_killed_left_behind_is_removed() {
        let dir = tempfile::tempdir().unwrap();
        let layout = private_layout(dir.path());
        let repo = layout.repo();
        let files = [
            "objects/pack/tmp_pack_Ab12",
            "objects/pack/tmp_idx_Cd34",
            "objects/ab/tmp_obj_Ef56",
            "refs/update/main.lock",
            "packed-refs.lock",
        ];
        let kept = [
            "objects/pack/pack-1.pack",
            "objects/pack/pack-1.idx",
            "objects/ab/cdef",
            "objects/info/packs",
            "refs/update/main",
            "packed-refs",
        ];
        for file in files.iter().chain(&kept) {
            let file = repo.join(file);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, "x").unwrap();
        }
        let mirror = Mirror::new("/usr/bin/git".into(), "/usr/bin".into(), layout);
        mirror.sweep();
        for file in files {
            assert!(!repo.join(file).exists(), "{file}");
        }
        for file in kept {
            assert!(repo.join(file).exists(), "{file}");
        }
    }

    /// With the real git, found in a folder whose name a shell would split: main is fetched through the
    /// serving side named above, and written out byte for byte, whatever attributes a built commit's code
    /// may have left for the user this git runs as.
    #[test]
    fn a_commit_is_fetched_and_written_out_as_it_is() {
        let dir = tempfile::tempdir().unwrap();
        let layout = private_layout(dir.path());
        let odd = dir.path().join("it's here");
        fs::create_dir(&odd).unwrap();
        std::os::unix::fs::symlink(real_git(), odd.join("git")).unwrap();
        let path = std::env::var_os("PATH").unwrap();
        let mirror = Mirror::new(odd.join("git"), path, layout.clone());

        let checkout = dir.path().join("checkout");
        fs::create_dir(&checkout).unwrap();
        let author = |args: &[&str]| {
            let mut git = Command::new(real_git());
            git.current_dir(&checkout)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .args(["-c", "user.name=Ada", "-c", "user.email=ada@example.test"])
                .args(args);
            done(git)
        };
        author(&["init", "--quiet", "--initial-branch=main"]);
        fs::write(checkout.join("file"), "one\ntwo\n").unwrap();
        author(&["add", "."]);
        author(&["commit", "--quiet", "-m", "one"]);
        let commit = author(&["rev-parse", "HEAD"]);

        let attributes = layout.home().join(".config/git/attributes");
        fs::create_dir_all(attributes.parent().unwrap()).unwrap();
        fs::write(&attributes, "* text eol=crlf\n").unwrap();

        done(mirror.init().unwrap());
        done(mirror.fetch(&checkout));
        let mut read = mirror.git();
        read.args(["rev-parse", "--verify", MAIN]);
        assert_eq!(done(read), commit);
        let src = dir.path().join("src");
        fs::create_dir(&src).unwrap();
        let mut work_tree = OsString::from("--work-tree=");
        work_tree.push(&src);
        let mut export = mirror.git();
        export
            .arg(work_tree)
            .args(["checkout", "--quiet", "--force", commit.trim(), "--", "."]);
        done(export);
        assert_eq!(fs::read_to_string(src.join("file")).unwrap(), "one\ntwo\n");
    }

    #[test]
    fn a_checkout_is_named_as_an_address_git_reads_back_as_the_same_path() {
        assert_eq!(
            file_url(Path::new("/home/ada/check out%41/a-b_c.d~")),
            "file:///home/ada/check%20out%2541/a-b_c.d~"
        );
    }
}
