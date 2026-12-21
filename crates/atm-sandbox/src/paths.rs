//! `~/` expansion, canonicalization, forbidden-root checks and symlink target chains (Task s2).

use crate::SandboxError;
use atm_core::paths::{expand_tilde, Paths};
use std::collections::VecDeque;
use std::ffi::OsString;
use std::fs;
use std::os::unix::{ffi::OsStrExt, fs::PermissionsExt};
use std::path::{Component, Path, PathBuf};

const MAX_SYMLINK_HOPS: usize = 16;

/// Toolchain directories the box already gets read-only at their named paths.
pub(crate) const TOOL_TREES: [&str; 2] = [".rustup", ".nvm"];

/// Host folders a mount may never be, sit inside, or contain.
const SENSITIVE: [&str; 16] = [
    ".ssh",
    ".gnupg",
    ".aws",
    ".config/gh",
    ".kube",
    ".cargo",
    ".rustup",
    ".nvm",
    ".local/state",
    ".docker",
    ".password-store",
    ".local/share/keyrings",
    ".mozilla",
    ".thunderbird",
    ".config/chromium",
    ".config/google-chrome",
];

/// The small credential trees in `SENSITIVE` whose nested links we check as well.
const NESTED_SENSITIVE: [&str; 8] = [
    ".ssh",
    ".gnupg",
    ".aws",
    ".config/gh",
    ".kube",
    ".docker",
    ".password-store",
    ".local/share/keyrings",
];
const MAX_SENSITIVE_ENTRIES: usize = 512;

/// Where harness logins live by default (under home), with atm's shared box logins: sign-ins, transcripts, and for
/// Freehand a local server's token. A box gets the one it runs on through its login mount and no other, so no other
/// may come in as a binary's package folder. `.gemini` whole: agy's login is a folder in it and its config beside
/// that.
const LOGINS: [&str; 6] = [
    ".claude",
    ".pi",
    ".codex",
    ".gemini",
    ".freehand",
    ".local/share/atm-sandbox/shared",
];

/// What a checked folder will be mounted as.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Mountable {
    /// `dir`, an `ro` / `rw` grant, or a worktree's common git dir: no `~/.*` folder at all.
    Grant,
    /// A harness `auth_dir`: a `~/.*` folder is fine unless it is, holds or sits in a [`SENSITIVE`] one.
    Login,
    /// A default harness login checked for `seat.choices`: same full forbidden-root policy as
    /// [`Mountable::Login`], with the test-sandbox exception that a canonical path strictly inside
    /// a `/tmp`-hosted `host_home` is allowed (still forbidding `/tmp`, outside-home `/tmp` paths,
    /// `host_home`, state/config, `/`, `/var/tmp`, and every [`SENSITIVE`] folder).
    DefaultChoicesLogin,
    /// A binary's package folder, read-only: as `Login`, but a folder under `/tmp` is fine (wrappers may live there).
    Package,
}

/// Expands `~`, canonicalizes an existing directory and refuses forbidden roots for a grant.
///
/// Refuses `/`, any folder that is or holds `host_home`, any folder that is, holds or sits under atm state or
/// config, any `<host_home>/.*` dot path, any folder overlapping a sensitive folder (including its resolved target),
/// and `/var/tmp` and `/tmp` including their subpaths. It also checks shallow symlink targets in small credential trees.
///
/// **Test exception:** when `host_home` itself lives strictly inside `/tmp` (e.g. `tempfile::tempdir()`
/// test harnesses), subpaths strictly under `/tmp` that pass the other checks are allowed so temporary test
/// workspaces work; `/tmp` itself and `/var/tmp` remain refused.
pub fn check_grant_dir(
    raw: &Path,
    host_home: &Path,
    paths: &Paths,
) -> Result<PathBuf, SandboxError> {
    let dir = existing_dir(&expand_tilde(raw, host_home))?;
    check_grant_location(&dir, host_home, paths)?;
    Ok(dir)
}

/// Checks the forbidden roots for an already canonical grant path. The path need
/// not exist; callers must resolve existing symlinks and normalize the path first.
/// This is not enough to mount a directory: use [`check_grant_dir`] for that.
pub fn check_grant_location(
    canonical: &Path,
    host_home: &Path,
    paths: &Paths,
) -> Result<(), SandboxError> {
    if let Some(why) = forbidden_root(canonical, host_home, &paths.root, Mountable::Grant) {
        return Err(forbidden(canonical, why));
    }
    check_config_dir(canonical, paths)
}

/// Expands `~`, canonicalizes an existing directory and refuses it as a login folder (`auth_dir`): it must be absolute
/// (or start with `~/`) and may not be, hold or sit under the home folder root, atm state, atm config or a sensitive
/// dot-folder, or lie in a shared temp folder (no test exception).
pub fn check_login_dir(
    raw: &Path,
    host_home: &Path,
    paths: &Paths,
) -> Result<PathBuf, SandboxError> {
    let expanded = expand_tilde(raw, host_home);
    if !expanded.is_absolute() {
        return Err(forbidden(raw, "auth_dir must be absolute or start with ~/"));
    }
    let dir = existing_dir(&expanded)?;
    check_config_dir(&dir, paths)?;
    match forbidden_root(&dir, host_home, &paths.root, Mountable::Login) {
        Some(why) => Err(forbidden(&dir, why)),
        None => Ok(dir),
    }
}

/// Which login root `seat.choices` is validating.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChoicesLoginRoot<'a> {
    /// No recorded active login and no configured login: resolve the harness default login dir.
    Default,
    /// A configured login path or recorded custom active login: full [`Mountable::Login`] policy.
    Configured(&'a Path),
    /// A running seat's recorded `active_login` from a default-login start: validate this exact
    /// path directly (without re-resolving the default alias) under the full default-choices policy.
    RecordedDefault(&'a Path),
}

/// Canonicalizes and validates a login root for `seat.choices` discovery, applying the full
/// forbidden-root policy (`check_config_dir` + `forbidden_root`) to every root including the
/// default login and a running seat's recorded `active_login`. Does not affect boxed starts.
pub fn check_choices_login_dir(
    kind: crate::HarnessKind,
    host_home: &Path,
    root: ChoicesLoginRoot<'_>,
    paths: &Paths,
) -> Result<PathBuf, SandboxError> {
    match root {
        ChoicesLoginRoot::Configured(raw) => check_login_dir(raw, host_home, paths),
        ChoicesLoginRoot::Default => {
            let dir = crate::harness::default_auth_dir(kind, host_home)?;
            check_default_choices_dir(&dir, host_home, paths)?;
            Ok(dir)
        }
        ChoicesLoginRoot::RecordedDefault(raw) => {
            let expanded = expand_tilde(raw, host_home);
            if !expanded.is_absolute() {
                return Err(forbidden(raw, "auth_dir must be absolute or start with ~/"));
            }
            let dir = existing_dir(&expanded)?;
            check_default_choices_dir(&dir, host_home, paths)?;
            Ok(dir)
        }
    }
}

fn check_default_choices_dir(
    dir: &Path,
    host_home: &Path,
    paths: &Paths,
) -> Result<(), SandboxError> {
    check_config_dir(dir, paths)?;
    match forbidden_root(dir, host_home, &paths.root, Mountable::DefaultChoicesLogin) {
        Some(why) => Err(forbidden(dir, why)),
        None => Ok(()),
    }
}

fn existing_dir(path: &Path) -> Result<PathBuf, SandboxError> {
    let canonical = fs::canonicalize(path).map_err(|e| missing_dir(path, e))?;
    let meta = fs::metadata(&canonical).map_err(|e| missing_dir(&canonical, e))?;
    if !meta.is_dir() {
        return Err(missing_dir(&canonical, "not a directory"));
    }
    Ok(canonical)
}

/// Protect the preferred settings folder even before it exists, and the current settings if they live elsewhere.
pub(crate) fn check_config_dir(canonical: &Path, paths: &Paths) -> Result<(), SandboxError> {
    for config in [paths.preferred_config(), paths.config()] {
        let folder_overlaps = config.parent().is_some_and(|folder| {
            folder.is_absolute() && overlaps(canonical, folder)
                || canonical_prefix(folder).is_some_and(|resolved| overlaps(canonical, &resolved))
        });
        let target_overlaps = fs::canonicalize(config).is_ok_and(|target| {
            target
                .parent()
                .is_some_and(|folder| overlaps(canonical, folder))
        });
        if folder_overlaps || target_overlaps {
            return Err(forbidden(
                canonical,
                "the atm config folder, or a folder in or holding it, cannot be mounted",
            ));
        }
    }
    Ok(())
}

/// Resolve symlinks in the existing part of a path whose final directory might not yet exist.
fn canonical_prefix(path: &Path) -> Option<PathBuf> {
    path.ancestors().find_map(|prefix| {
        let tail = path.strip_prefix(prefix).ok()?;
        let base = if prefix.as_os_str().is_empty() {
            Path::new(".")
        } else {
            prefix
        };
        fs::canonicalize(base).ok().map(|p| p.join(tail))
    })
}

/// Why `canonical` may not be mounted as `usage`, if it may not.
fn forbidden_root(
    canonical: &Path,
    host_home: &Path,
    state_root: &Path,
    usage: Mountable,
) -> Option<String> {
    if canonical == Path::new("/") {
        return Some("filesystem root '/' cannot be mounted".into());
    }

    let canonical_home = fs::canonicalize(host_home).unwrap_or_else(|_| host_home.to_path_buf());
    if [host_home, &canonical_home]
        .iter()
        .any(|home| home.starts_with(canonical))
    {
        return Some("the home folder or a folder holding it cannot be mounted".into());
    }

    let states = [
        Some(expand_tilde(state_root, host_home)),
        Some(expand_tilde(state_root, &canonical_home)),
        fs::canonicalize(state_root).ok(),
    ];
    if states
        .iter()
        .flatten()
        .any(|state| state.starts_with(canonical) || canonical.starts_with(state))
    {
        return Some(
            "the atm state folder, or a folder in or holding it, cannot be mounted".into(),
        );
    }

    if is_same_or_under(canonical, Path::new("/var/tmp")) {
        return Some("/var/tmp cannot be mounted".into());
    }

    let tmp_root = Path::new("/tmp");
    if is_same_or_under(canonical, tmp_root) {
        let is_tmp_root =
            canonical == tmp_root || fs::canonicalize(tmp_root).is_ok_and(|c| canonical == c);
        // Test exception: allow tempdir workspaces under `/tmp` only when `host_home` itself lives
        // strictly inside `/tmp` (still refusing `/tmp` itself and `state_root` checked above).
        let allow_tmp_subpaths = usage == Mountable::Package
            || (usage == Mountable::Grant && is_strictly_under(&canonical_home, tmp_root))
            || (usage == Mountable::DefaultChoicesLogin
                && is_strictly_under(&canonical_home, tmp_root)
                && is_strictly_under(canonical, &canonical_home));
        if is_tmp_root || !allow_tmp_subpaths {
            return Some("/tmp cannot be mounted".into());
        }
    }

    if usage == Mountable::Grant
        && canonical.strip_prefix(&canonical_home).is_ok_and(|rel| {
            matches!(rel.components().next(), Some(Component::Normal(first)) if first.as_bytes().starts_with(b"."))
        })
    {
        return Some("dot-directories inside home cannot be mounted".into());
    }

    let sensitive = SENSITIVE.iter().find(|name| {
        let path = canonical_home.join(name);
        overlaps(canonical, &path)
            || overlaps(canonical, &host_home.join(name))
            || fs::canonicalize(path).is_ok_and(|target| {
                // A launch through a relocated tool tree also needs its package at the real path.
                // Do not exempt grants, logins, or a package that would expose the tree's parent.
                let tool_package = usage == Mountable::Package
                    && TOOL_TREES.contains(name)
                    && canonical.starts_with(&target)
                    && target.is_dir();
                (overlaps(canonical, &target) && !tool_package)
                    || (NESTED_SENSITIVE.contains(name)
                        && overlaps_nested_target(canonical, &target))
            })
    })?;
    Some(format!("sensitive folder ~/{sensitive}"))
}

/// Inspect at most two levels, direct entries first. Follow links to check their targets, not to
/// walk them. Missing or unreadable entries are best-effort so they do not block unrelated mounts.
fn overlaps_nested_target(canonical: &Path, root: &Path) -> bool {
    let mut dirs = VecDeque::from([(root.to_path_buf(), true)]);
    let mut remaining = MAX_SENSITIVE_ENTRIES;
    while let Some((dir, descend)) = dirs.pop_front() {
        let Ok(entries) = fs::read_dir(dir) else {
            continue;
        };
        for entry in entries.take(remaining) {
            remaining -= 1;
            let Ok(entry) = entry else { continue };
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_symlink()
                && fs::canonicalize(entry.path()).is_ok_and(|target| overlaps(canonical, &target))
            {
                return true;
            }
            if descend && kind.is_dir() {
                dirs.push_back((entry.path(), false));
            }
        }
        if remaining == 0 {
            break;
        }
    }
    false
}

fn missing_dir(path: &Path, why: impl ToString) -> SandboxError {
    SandboxError::MissingDir {
        path: path.to_path_buf(),
        why: why.to_string(),
    }
}

fn missing_bin(path: &Path, why: impl ToString) -> SandboxError {
    SandboxError::MissingBinary {
        path: path.to_path_buf(),
        why: why.to_string(),
    }
}

fn forbidden(path: &Path, why: impl Into<String>) -> SandboxError {
    SandboxError::ForbiddenPath {
        path: path.to_path_buf(),
        why: why.into(),
    }
}

pub(crate) fn overlaps(a: &Path, b: &Path) -> bool {
    a.starts_with(b) || b.starts_with(a)
}

fn is_same_or_under(canonical_path: &Path, root: &Path) -> bool {
    canonical_path.starts_with(root)
        || fs::canonicalize(root).is_ok_and(|c| canonical_path.starts_with(&c))
}

fn is_strictly_under(path: &Path, root: &Path) -> bool {
    (path != root && path.starts_with(root))
        || fs::canonicalize(root).is_ok_and(|c| path != c && path.starts_with(&c))
}

/// A binary's or config file's symlink hops and where they end.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct LinkChain {
    /// File links in canonical parent directories, and their literal values for `--symlink`.
    pub hops: Vec<(PathBuf, PathBuf)>,
    /// Directory links followed along the way, including those in other links' targets.
    pub folder_hops: Vec<(PathBuf, PathBuf)>,
    /// The canonical file the last hop leads to.
    pub target: PathBuf,
}

impl LinkChain {
    pub(crate) fn link_paths(&self) -> impl Iterator<Item = &Path> {
        self.hops
            .iter()
            .chain(&self.folder_hops)
            .map(|(link, _)| link.as_path())
    }
}

/// Follows `path` hop by hop, at most [`MAX_SYMLINK_HOPS`].
///
/// Captured: bwrap 0.13.1, 2026-12-02 — `--ro-bind <link> <link>` makes the link a plain file in the box, so pi's
/// `~/.local/bin/pi -> .../node_modules/.../cli.js` ran with its own path and could not find its modules; `--symlink`
/// creates the missing folders above the link.
pub(crate) fn link_chain(path: &Path) -> Result<LinkChain, SandboxError> {
    inspect_link_chain(path, |_, _| ())
}

/// Like `link_chain`, but also visits each path before following a potential link, with
/// the still-unresolved suffix. The suffix matters when a directory link will disappear.
pub(crate) fn inspect_link_chain(
    path: &Path,
    mut visit: impl FnMut(&Path, &VecDeque<OsString>),
) -> Result<LinkChain, SandboxError> {
    let mut hops = Vec::new();
    let mut folder_hops = Vec::new();
    let mut next: VecDeque<_> = path
        .components()
        .map(|part| part.as_os_str().to_owned())
        .collect();
    let mut target = if path.is_absolute() {
        PathBuf::from("/")
    } else {
        std::env::current_dir().map_err(|e| missing_bin(path, e))?
    };
    while let Some(part) = next.pop_front() {
        match part.as_bytes() {
            b"/" => target = PathBuf::from("/"),
            b"." => (),
            b".." => {
                target.pop();
            }
            _ => {
                target.push(&part);
                visit(&target, &next);
                let meta = fs::symlink_metadata(&target).map_err(|e| missing_bin(path, e))?;
                if meta.file_type().is_symlink() {
                    if hops.len() + folder_hops.len() >= MAX_SYMLINK_HOPS {
                        return Err(missing_bin(
                            path,
                            format!("exceeded {MAX_SYMLINK_HOPS} symlink hops"),
                        ));
                    }
                    let value = fs::read_link(&target).map_err(|e| missing_bin(path, e))?;
                    let links = if next.is_empty() {
                        &mut hops
                    } else {
                        &mut folder_hops
                    };
                    for part in value.components().rev() {
                        next.push_front(part.as_os_str().to_owned());
                    }
                    links.push((target.clone(), value));
                    target.pop();
                } else if !next.is_empty() && !meta.is_dir() {
                    return Err(missing_bin(path, "a parent is not a directory"));
                }
            }
        }
    }
    // Validate the walk against the kernel (e.g. a trailing slash on a file is invalid). The policy uses only
    // the links from the walk that selected `target`, never a second traversal to decide whether they are writable.
    if fs::canonicalize(path).map_err(|e| missing_bin(path, e))? != target {
        return Err(missing_bin(path, "changed while resolving links"));
    }
    Ok(LinkChain {
        hops,
        folder_hops,
        target,
    })
}

/// The folder a binary needs beside it (chief m691039): the one holding the topmost `node_modules` in `target`, else
/// `target`'s own folder.
/// Captured: pi 1.6.1 and codex installed by npm under nvm, 2026-12-02 — each loads modules relative to its script.
pub(crate) fn package_dir(target: &Path) -> PathBuf {
    let mut above = PathBuf::new();
    for part in target.components() {
        if part.as_os_str() == "node_modules" {
            return above;
        }
        above.push(part);
    }
    target.parent().unwrap_or(target).to_path_buf()
}

/// The Python virtual environment `target` is a script of: the folder holding `pyvenv.cfg`, when `target` sits in its
/// `bin/`. The script names the venv's own `bin/python` and loads its modules from the venv's `lib/`, so the whole
/// venv is its package.
/// Captured: uv 0.13.12, 2026-12-11 — `uv tool install` puts `~/.local/bin/<tool>`, a link, in front of
/// `<tools>/<package>/bin/<tool>`, which begins `#!<tools>/<package>/bin/python`.
pub(crate) fn venv_root(target: &Path) -> Option<PathBuf> {
    let bin = target.parent()?;
    let root = bin.parent()?;
    (bin.file_name()? == "bin" && root.join("pyvenv.cfg").is_file()).then(|| root.to_path_buf())
}

/// The install folder of the interpreter a venv's `bin/python` leads to: the folder above the `bin/` holding it,
/// where its standard library sits beside it.
/// Captured: uv 0.13.12, 2026-12-11 — with no system Python of the version asked for, the venv's `python` links to
/// `<uv python dir>/cpython-3.12.16-linux-x86_64-gnu/bin/python3.12`, with `lib/python3.12/` next to that `bin/`.
pub(crate) fn interpreter_dir(python: &Path) -> PathBuf {
    let bin = python.parent().unwrap_or(python);
    match bin.parent() {
        Some(root) if bin.file_name().is_some_and(|name| name == "bin") => root.to_path_buf(),
        _ => bin.to_path_buf(),
    }
}

/// Only use a Python installation as the source of an extra interpreter bind. System interpreters
/// already visible through the root bind do not need this check (or another mount).
pub(crate) fn check_interpreter_dir(
    python: &Path,
    root: &Path,
    host_home: &Path,
) -> Result<(), SandboxError> {
    let executable = python.file_name().is_some_and(|name| {
        name.as_bytes().starts_with(b"python") || name.as_bytes().starts_with(b"pypy")
    }) && fs::symlink_metadata(python)
        .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0);
    let not_a_venv = fs::symlink_metadata(root.join("pyvenv.cfg"))
        .is_err_and(|err| err.kind() == std::io::ErrorKind::NotFound);
    let managed_by_uv = root.parent() == Some(host_home.join(".local/share/uv/python").as_path());
    let lib = root.join("lib");
    let has_stdlib = || {
        // A link to an unrelated library does not make its parent a Python installation.
        fs::symlink_metadata(&lib).is_ok_and(|meta| meta.is_dir())
            && fs::read_dir(&lib).is_ok_and(|mut entries| {
                entries.any(|entry| {
                    entry.is_ok_and(|entry| {
                        let name = entry.file_name();
                        name.to_str()
                            .and_then(|name| {
                                name.strip_prefix("python3.")
                                    .or_else(|| name.strip_prefix("pypy3."))
                            })
                            .map(|minor| minor.strip_suffix('t').unwrap_or(minor))
                            .is_some_and(|minor| {
                                !minor.is_empty() && minor.bytes().all(|c| c.is_ascii_digit())
                            })
                            && entry.file_type().is_ok_and(|kind| kind.is_dir())
                    })
                })
            })
    };
    if executable
        && not_a_venv
        && python.parent() == Some(root.join("bin").as_path())
        && (managed_by_uv || has_stdlib())
    {
        Ok(())
    } else {
        Err(forbidden(root, "not a Python interpreter installation"))
    }
}

/// Refuses `canonical` as a binary's package folder, mounted read-only: `/`, `/tmp`, `/var/tmp` or anything under it,
/// a folder that is or holds home, that is, holds or sits in atm state, atm config or a sensitive dot-folder
/// (`~/.cargo` holds cargo's credentials; `atm` itself is mounted there as one file, never by its folder), or one
/// that is, holds or sits in a default ([`LOGINS`]) or otherwise known harness login folder.
/// A launch link, or a venv's `python`, that leads into a login folder would otherwise have it mounted as the
/// binary's package: readable in a box that was never given that login. `own_login`, the login folder this box is
/// given, is the exception: a harness installed inside it (Claude Code's old local install is `~/.claude/local`) must
/// still start, and its box has that folder anyway.
pub(crate) fn check_package_dir(
    canonical: &Path,
    host_home: &Path,
    paths: &Paths,
    own_login: Option<&Path>,
    known_logins: &[PathBuf],
) -> Result<(), SandboxError> {
    check_config_dir(canonical, paths)?;
    let in_own_login = own_login.is_some_and(|own| canonical.starts_with(own));
    let why = forbidden_root(canonical, host_home, &paths.root, Mountable::Package)
        .or_else(|| {
            if in_own_login {
                return None;
            }
            let canonical_home =
                fs::canonicalize(host_home).unwrap_or_else(|_| host_home.to_path_buf());
            let login = LOGINS.iter().find(|name| {
                [host_home, &canonical_home].iter().any(|home| {
                    let login = home.join(name);
                    overlaps(canonical, &login)
                        || fs::canonicalize(&login).is_ok_and(|real| overlaps(canonical, &real))
                })
            })?;
            Some(format!("harness login folder ~/{login}"))
        })
        .or_else(|| {
            known_logins
                .iter()
                .any(|raw| {
                    let login = expand_tilde(raw, host_home);
                    if !login.is_absolute() {
                        return false;
                    }
                    let real = canonical_prefix(&login);
                    if in_own_login && own_login == Some(real.as_deref().unwrap_or(&login)) {
                        return false;
                    }
                    overlaps(canonical, &login)
                        || real.is_some_and(|real| overlaps(canonical, &real))
                })
                .then(|| "overlaps a known harness login folder".into())
        });
    match why {
        Some(why) => Err(forbidden(
            canonical,
            format!("binary package folder: {why}"),
        )),
        None => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::symlink;

    #[test]
    fn grant_refuses_root_home_dotdirs_tmp_and_state() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let state = tmp.path().join("state");
        let paths = Paths::at(&state);
        let work = tmp.path().join("work");
        fs::create_dir_all(home.join(".ssh")).unwrap();
        fs::create_dir_all(home.join(".gnupg")).unwrap();
        fs::create_dir_all(home.join(".local/bin")).unwrap();
        fs::create_dir_all(home.join("projects/repo/.worktrees/s2")).unwrap();
        fs::create_dir_all(state.join("agents")).unwrap();
        fs::create_dir_all(&work).unwrap();
        fs::write(work.join("plain-file"), b"hi").unwrap();

        let gnupg_link = work.join("work-to-gnupg");
        symlink(home.join(".gnupg"), &gnupg_link).unwrap();
        let state_link = work.join("work-to-state");
        symlink(state.join("agents"), &state_link).unwrap();

        for forbidden in [
            PathBuf::from("/"),
            home.clone(),
            PathBuf::from("~"),
            home.join(".ssh"),
            PathBuf::from("~/.ssh"),
            home.join(".local/bin"),
            gnupg_link,
            PathBuf::from("/tmp"),
            PathBuf::from("/var/tmp"),
            state.clone(),
            state.join("agents"),
            state_link,
            tmp.path().to_path_buf(),
        ] {
            let err = check_grant_dir(&forbidden, &home, &paths).unwrap_err();
            assert!(
                matches!(err, SandboxError::ForbiddenPath { .. }),
                "expected ForbiddenPath for {}, got {err:?}",
                forbidden.display()
            );
        }

        // Outside the test exception (host_home not under /tmp), /tmp subpaths are refused too.
        let real_style_home = Path::new("/home/atm-nonexistent-test-user");
        let err = check_grant_dir(&work, real_style_home, &paths).unwrap_err();
        assert!(
            matches!(err, SandboxError::ForbiddenPath { .. }),
            "expected ForbiddenPath for /tmp subpath with non-/tmp home, got {err:?}"
        );

        // Missing path and regular file both fail with MissingDir.
        assert!(matches!(
            check_grant_dir(&work.join("does-not-exist"), &home, &paths),
            Err(SandboxError::MissingDir { .. })
        ));
        assert!(matches!(
            check_grant_dir(&work.join("plain-file"), &home, &paths),
            Err(SandboxError::MissingDir { .. })
        ));

        // Valid grants succeed and return canonical paths.
        assert_eq!(
            check_grant_dir(Path::new("~/projects/repo"), &home, &paths).unwrap(),
            fs::canonicalize(home.join("projects/repo")).unwrap()
        );
        assert_eq!(
            check_grant_dir(&home.join("projects/repo/.worktrees/s2"), &home, &paths).unwrap(),
            fs::canonicalize(home.join("projects/repo/.worktrees/s2")).unwrap()
        );
        assert_eq!(
            check_grant_dir(&work, &home, &paths).unwrap(),
            fs::canonicalize(&work).unwrap()
        );
    }

    #[test]
    fn login_refuses_atm_config_folder_parent_and_child() {
        // Login validation disallows shared temp folders; use a private fixture in the checkout.
        let temp = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        let home = temp.path().join("home");
        let paths = Paths::resolve(None, Some(home.clone().into()), None);
        let config = paths.preferred_config();
        let dir = config.parent().unwrap();
        let child = dir.join("child");
        fs::create_dir_all(&child).unwrap();
        for login in [dir, dir.parent().unwrap(), &child] {
            let err = check_login_dir(login, &home, &paths).unwrap_err();
            assert!(err.to_string().contains("atm config folder"), "{err}");
        }
    }

    #[test]
    fn login_refuses_additional_credential_stores() {
        let temp = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        let home = temp.path().join("home");
        let paths = Paths::at(temp.path().join("state"));
        for name in [
            ".docker",
            ".password-store",
            ".local/share/keyrings",
            ".mozilla",
            ".thunderbird",
            ".config/chromium",
            ".config/google-chrome",
        ] {
            let login = home.join(name);
            fs::create_dir_all(&login).unwrap();
            let err = check_login_dir(&login, &home, &paths).unwrap_err();
            assert!(
                err.to_string()
                    .contains(&format!("sensitive folder ~/{name}")),
                "{err}"
            );
        }
    }

    #[test]
    fn mount_checks_refuse_resolved_sensitive_locations() {
        let temp = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        let home = temp.path().join("home");
        let paths = Paths::at(temp.path().join("state"));
        let ssh = home.join("dotfiles/ssh");
        let child = ssh.join("keys");
        let unrelated = home.join("project");
        fs::create_dir_all(&child).unwrap();
        fs::create_dir_all(&unrelated).unwrap();
        symlink("dotfiles/ssh", home.join(".ssh")).unwrap();

        let choices = |dir| {
            check_choices_login_dir(
                crate::HarnessKind::Claude,
                &home,
                ChoicesLoginRoot::RecordedDefault(dir),
                &paths,
            )
        };
        for dir in [ssh.parent().unwrap(), &ssh, &child] {
            for err in [
                check_login_dir(dir, &home, &paths).unwrap_err(),
                choices(dir).unwrap_err(),
                check_package_dir(dir, &home, &paths, None, &[]).unwrap_err(),
                // Both ro and rw grants use the same path check.
                check_grant_dir(dir, &home, &paths).unwrap_err(),
            ] {
                assert!(err.to_string().contains("sensitive folder ~/.ssh"), "{err}");
            }
        }
        assert!(check_login_dir(&unrelated, &home, &paths).is_ok());
        assert!(choices(&unrelated).is_ok());
        assert!(check_package_dir(&unrelated, &home, &paths, None, &[]).is_ok());
        assert!(check_grant_dir(&unrelated, &home, &paths).is_ok());
    }

    #[test]
    fn grant_refuses_the_folder_holding_a_key_linked_from_ssh() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("home");
        let paths = Paths::at(temp.path().join("state"));
        let ssh = home.join(".ssh");
        let keys = home.join("secrets/keys");
        let sibling = home.join("secrets/keys-backup");
        let unrelated = home.join("project");
        for dir in [&ssh, &keys, &sibling, &unrelated] {
            fs::create_dir_all(dir).unwrap();
        }
        fs::write(keys.join("fixture-key"), b"not a real key").unwrap();
        symlink("../secrets/keys/fixture-key", ssh.join("id_ed25519")).unwrap();

        for dir in [&keys, keys.parent().unwrap()] {
            let err = check_grant_dir(dir, &home, &paths).unwrap_err();
            assert!(
                matches!(err, SandboxError::ForbiddenPath { ref why, .. }
                if why == "sensitive folder ~/.ssh"),
                "{err}"
            );
        }
        assert!(check_grant_dir(&sibling, &home, &paths).is_ok());
        assert!(check_grant_dir(&unrelated, &home, &paths).is_ok());
    }

    #[test]
    fn mount_checks_refuse_directory_link_two_levels_inside_relocated_aws() {
        let temp = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        let home = temp.path().join("home");
        let paths = Paths::at(temp.path().join("state"));
        let profiles = home.join("dotfiles/aws/profiles");
        let vault = home.join("data/vault");
        let child = vault.join("child");
        fs::create_dir_all(&profiles).unwrap();
        fs::create_dir_all(&child).unwrap();
        symlink("dotfiles/aws", home.join(".aws")).unwrap();
        symlink("../../../data/vault", profiles.join("team")).unwrap();

        for dir in [vault.parent().unwrap(), &vault, &child] {
            for err in [
                check_grant_dir(dir, &home, &paths).unwrap_err(),
                check_login_dir(dir, &home, &paths).unwrap_err(),
                check_package_dir(dir, &home, &paths, None, &[]).unwrap_err(),
            ] {
                assert!(err.to_string().contains("sensitive folder ~/.aws"), "{err}");
            }
        }
    }

    #[test]
    fn nested_sensitive_scan_skips_deep_links_linked_subtrees_and_large_roots() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("home");
        let paths = Paths::at(temp.path().join("state"));
        let ssh = home.join(".ssh");
        let deep = ssh.join("profiles/team");
        let linked = home.join("linked-dir");
        let cargo = home.join(".cargo");
        let unrelated = home.join("project");
        for dir in [&deep, &linked, &cargo, &unrelated] {
            fs::create_dir_all(dir).unwrap();
        }
        symlink(&unrelated, deep.join("deep-link")).unwrap();
        symlink(&linked, ssh.join("linked-subtree")).unwrap();
        symlink(&unrelated, linked.join("link-inside-target")).unwrap();
        symlink(&unrelated, cargo.join("link-in-excluded-root")).unwrap();
        symlink(unrelated.join("missing"), ssh.join("broken-link")).unwrap();

        assert!(check_grant_dir(&unrelated, &home, &paths).is_ok());
    }

    #[test]
    fn nested_sensitive_scan_uses_its_entry_budget_on_direct_entries_first() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("home");
        let paths = Paths::at(temp.path().join("state"));
        let ssh = home.join(".ssh");
        let subdir = ssh.join("profiles");
        let unrelated = home.join("project");
        fs::create_dir_all(&subdir).unwrap();
        fs::create_dir_all(&unrelated).unwrap();
        symlink(&unrelated, subdir.join("nested-link")).unwrap();
        for i in 0..MAX_SENSITIVE_ENTRIES - 1 {
            fs::write(ssh.join(format!("entry-{i}")), []).unwrap();
        }

        assert!(check_grant_dir(&unrelated, &home, &paths).is_ok());
    }

    #[test]
    fn only_packages_inside_relocated_tool_trees_are_allowed() {
        let temp = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        let home = temp.path().join("home");
        let paths = Paths::at(temp.path().join("state"));
        for name in TOOL_TREES {
            let tools = home.join("tools");
            let target = tools.join(name.trim_start_matches('.'));
            let package = target.join("package");
            fs::create_dir_all(&package).unwrap();
            symlink(&target, home.join(name)).unwrap();
            assert!(check_package_dir(&package, &home, &paths, None, &[]).is_ok());
            assert!(check_package_dir(&tools, &home, &paths, None, &[]).is_err());
            assert!(check_login_dir(&package, &home, &paths).is_err());
            assert!(check_grant_dir(&package, &home, &paths).is_err());
        }
    }

    #[test]
    fn mount_checks_refuse_resolved_config_locations() {
        let temp = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        let home = temp.path().join("home");
        let xdg = temp.path().join("xdg");
        fs::create_dir(&xdg).unwrap();
        let alias = temp.path().join("alias");
        symlink(&xdg, &alias).unwrap();
        let paths = Paths::resolve(None, Some(home.clone().into()), Some(alias.into()));
        // The configured directory below XDG does not have to exist to protect its parent.
        for err in [
            check_login_dir(&xdg, &home, &paths).unwrap_err(),
            check_grant_dir(&xdg, &home, &paths).unwrap_err(),
        ] {
            assert!(err.to_string().contains("atm config folder"), "{err}");
        }

        let moved = temp.path().join("settings/atm");
        fs::create_dir_all(moved.join("child")).unwrap();
        let target = moved.join("config.toml");
        fs::write(&target, "").unwrap();
        let config = paths.preferred_config();
        fs::create_dir_all(config.parent().unwrap()).unwrap();
        symlink(target, config).unwrap();
        for dir in [moved.parent().unwrap(), &moved, &moved.join("child")] {
            for err in [
                check_login_dir(dir, &home, &paths).unwrap_err(),
                check_package_dir(dir, &home, &paths, None, &[]).unwrap_err(),
                check_grant_dir(dir, &home, &paths).unwrap_err(),
            ] {
                assert!(err.to_string().contains("atm config folder"), "{err}");
            }
        }
    }

    #[test]
    fn link_chain_lists_every_hop_and_the_canonical_target() {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        let real_file = root.join("real_file");
        fs::write(&real_file, b"content").unwrap();
        let b = root.join("b");
        let a = root.join("a");
        symlink(&real_file, &b).unwrap();
        symlink(&b, &a).unwrap();

        let chain = |hops: Vec<(PathBuf, PathBuf)>| LinkChain {
            hops,
            folder_hops: Vec::new(),
            target: real_file.clone(),
        };
        assert_eq!(
            link_chain(&a).unwrap(),
            chain(vec![(a.clone(), b.clone()), (b.clone(), real_file.clone())])
        );
        // Not a link: no hops.
        assert_eq!(link_chain(&real_file).unwrap(), chain(Vec::new()));

        // Relative values are kept as written; the next hop is found below the canonical folder.
        let sub1 = root.join("sub1");
        let sub2 = root.join("sub2");
        fs::create_dir_all(&sub1).unwrap();
        fs::create_dir_all(&sub2).unwrap();
        let rel_b = sub2.join("mid");
        let rel_a = sub1.join("entry");
        symlink("../real_file", &rel_b).unwrap();
        symlink("../sub2/mid", &rel_a).unwrap();
        assert_eq!(
            link_chain(&rel_a).unwrap(),
            chain(vec![
                (rel_a, "../sub2/mid".into()),
                (rel_b, "../real_file".into()),
            ])
        );

        // Missing file and dangling symlink return MissingBinary.
        assert!(matches!(
            link_chain(&root.join("missing")),
            Err(SandboxError::MissingBinary { .. })
        ));
        let dangling = root.join("dangling");
        symlink(root.join("nope"), &dangling).unwrap();
        assert!(matches!(
            link_chain(&dangling),
            Err(SandboxError::MissingBinary { .. })
        ));

        // Symlink loop is rejected.
        let loop1 = root.join("loop1");
        let loop2 = root.join("loop2");
        symlink(&loop2, &loop1).unwrap();
        symlink(&loop1, &loop2).unwrap();
        assert!(matches!(
            link_chain(&loop1),
            Err(SandboxError::MissingBinary { .. })
        ));

        // Exactly 16 hops succeeds; 17 hops is rejected.
        let chain_dir = root.join("chain");
        fs::create_dir_all(&chain_dir).unwrap();
        let mut prev = real_file.clone();
        for i in (1..=16).rev() {
            let link = chain_dir.join(format!("l{i}"));
            symlink(&prev, &link).unwrap();
            prev = link;
        }
        let found = link_chain(&prev).unwrap();
        assert_eq!((found.hops.len(), found.target), (16, real_file));
        let hop17 = chain_dir.join("l0");
        symlink(&prev, &hop17).unwrap();
        assert!(matches!(
            link_chain(&hop17),
            Err(SandboxError::MissingBinary { .. })
        ));
    }

    #[test]
    fn package_dir_is_above_the_topmost_node_modules_else_the_parent() {
        for (target, package) in [
            (
                "/h/.local/share/pi-versions/1.6.1/node_modules/@e/pi/dist/bundle/cli.js",
                "/h/.local/share/pi-versions/1.6.1",
            ),
            (
                "/h/.nvm/versions/node/v24/lib/node_modules/a/node_modules/b/cli.js",
                "/h/.nvm/versions/node/v24/lib",
            ),
            (
                "/h/.local/share/claude/versions/2.1.334",
                "/h/.local/share/claude/versions",
            ),
        ] {
            assert_eq!(package_dir(Path::new(target)), Path::new(package));
        }
    }

    #[test]
    fn folder_links_on_the_way_to_a_links_target_are_found_outermost_first() {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        let target = root.join("python/version/bin/python3.12");
        fs::create_dir_all(target.parent().unwrap()).unwrap();
        fs::write(&target, "test interpreter").unwrap();
        fs::create_dir_all(root.join("venv/bin")).unwrap();
        symlink("release", root.join("py")).unwrap();
        symlink("python/version", root.join("release")).unwrap();
        let link = root.join("venv/bin/python");
        let value = PathBuf::from("../../py/bin/python3.12");
        symlink(&value, &link).unwrap();
        let chain = link_chain(&link).unwrap();
        assert_eq!(chain.target, target);
        assert_eq!(chain.hops, [(link, value)]);
        assert_eq!(
            chain.folder_hops,
            [
                (root.join("py"), "release".into()),
                (root.join("release"), "python/version".into()),
            ]
        );
    }

    #[test]
    fn a_venv_script_has_the_venv_as_its_package_and_an_interpreter_folder_above_bin() {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        let venv = root.join("tools/pkg");
        fs::create_dir_all(venv.join("bin")).unwrap();
        fs::create_dir_all(root.join("plain/bin")).unwrap();
        assert_eq!(venv_root(&venv.join("bin/tool")), None, "no pyvenv.cfg");
        fs::write(venv.join("pyvenv.cfg"), "home = /x/bin\n").unwrap();
        assert_eq!(venv_root(&venv.join("bin/tool")), Some(venv.clone()));
        assert_eq!(venv_root(&venv.join("lib/tool")), None, "not in bin/");
        assert_eq!(venv_root(&root.join("plain/bin/tool")), None);
        assert_eq!(venv_root(Path::new("/")), None);
        for (python, dir) in [
            (
                "/h/uv/python/cpython-3.12.16/bin/python3.12",
                "/h/uv/python/cpython-3.12.16",
            ),
            ("/h/odd/python3", "/h/odd"),
        ] {
            assert_eq!(interpreter_dir(Path::new(python)), Path::new(dir));
        }
    }

    #[test]
    fn interpreter_mount_policy_requires_a_python_installation() {
        let tmp = tempfile::tempdir().unwrap();
        let home = fs::canonicalize(tmp.path()).unwrap();
        let root = home.join("runtime");
        let bin = root.join("bin");
        let python = bin.join("python3.12");
        fs::create_dir_all(&bin).unwrap();
        fs::copy("/bin/sh", &python).unwrap();
        assert!(check_interpreter_dir(&python, &root, &home).is_err());

        let stdlib = root.join("lib/python3.12");
        fs::create_dir_all(&stdlib).unwrap();
        assert!(check_interpreter_dir(&python, &root, &home).is_ok());

        let other = root.join("lib/library");
        fs::rename(&stdlib, &other).unwrap();
        symlink(&other, &stdlib).unwrap();
        assert!(check_interpreter_dir(&python, &root, &home).is_err());

        let uv = home.join(".local/share/uv/python/cpython-3.12.16");
        fs::create_dir_all(uv.parent().unwrap()).unwrap();
        fs::rename(&root, &uv).unwrap();
        assert!(check_interpreter_dir(&uv.join("bin/python3.12"), &uv, &home).is_ok());

        let pypy = home.join("pypy");
        fs::create_dir_all(pypy.join("bin")).unwrap();
        fs::create_dir_all(pypy.join("lib/pypy3.11")).unwrap();
        let exe = pypy.join("bin/pypy3.11");
        fs::copy("/bin/sh", &exe).unwrap();
        assert!(check_interpreter_dir(&exe, &pypy, &home).is_ok());
    }

    #[test]
    fn interpreter_mount_requires_a_python_executable_name() {
        let tmp = tempfile::tempdir().unwrap();
        let home = fs::canonicalize(tmp.path()).unwrap();
        let root = home.join("runtime");
        let tool = root.join("bin/tool");
        fs::create_dir_all(tool.parent().unwrap()).unwrap();
        fs::create_dir_all(root.join("lib/python3.12")).unwrap();
        fs::copy("/bin/sh", &tool).unwrap();
        assert!(check_interpreter_dir(&tool, &root, &home).is_err());
    }

    #[test]
    fn interpreter_mount_cannot_use_a_venv_as_its_installation() {
        let tmp = tempfile::tempdir().unwrap();
        let home = fs::canonicalize(tmp.path()).unwrap();
        let root = home.join("runtime");
        let python = root.join("bin/python3.12");
        fs::create_dir_all(python.parent().unwrap()).unwrap();
        fs::create_dir_all(root.join("lib/python3.12")).unwrap();
        fs::copy("/bin/sh", &python).unwrap();
        fs::write(root.join("pyvenv.cfg"), "home = /usr/bin\n").unwrap();
        assert!(check_interpreter_dir(&python, &root, &home).is_err());
    }

    #[test]
    fn check_package_dir_refuses_home_state_tmp_and_sensitive_folders() {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        let home = root.join("home");
        let state = home.join(".local/state/atm-core");
        let paths = Paths::at(&state);
        let ok = [
            home.join(".local/share/pi-versions/1.6.1"),
            home.join("git/new-atm/target/debug"),
            root.join("bin"),
        ];
        for dir in &ok {
            assert!(
                check_package_dir(dir, &home, &paths, None, &[]).is_ok(),
                "{}",
                dir.display()
            );
        }
        let refused = [
            PathBuf::from("/"),
            PathBuf::from("/tmp"),
            PathBuf::from("/var/tmp/x"),
            root.clone(),
            home.clone(),
            state.join("run"),
            home.join(".cargo/bin"),
            home.join(".ssh"),
        ];
        for dir in &refused {
            assert!(
                matches!(
                    check_package_dir(dir, &home, &paths, None, &[]),
                    Err(SandboxError::ForbiddenPath { .. })
                ),
                "{}",
                dir.display()
            );
        }
    }

    #[test]
    fn package_policy_checks_known_logins_without_exempting_other_accounts() {
        let tmp = tempfile::tempdir().unwrap();
        let home = fs::canonicalize(tmp.path()).unwrap().join("home");
        let paths = Paths::at(home.join("state"));
        let own = home.join("accounts/current");
        let other = own.join("other");
        fs::create_dir_all(&other).unwrap();
        symlink(&other, home.join("login-alias")).unwrap();
        let known = [own.clone(), PathBuf::from("~/login-alias")];
        for (package, allowed_login, ok) in [
            (own.clone(), Some(own.as_path()), false),
            (other.join("modules"), Some(own.as_path()), false),
            (other, Some(own.as_path()), false),
            (own.join("tool"), Some(own.as_path()), true),
            (own.join("tool"), None, false),
            (home.join("accounts/unrelated"), None, true),
        ] {
            let result = check_package_dir(&package, &home, &paths, allowed_login, &known);
            assert_eq!(result.is_ok(), ok, "{}: {result:?}", package.display());
        }
    }

    #[test]
    fn check_package_dir_refuses_every_harness_login_folder() {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        let home = root.join("home");
        let paths = Paths::at(home.join(".local/state/atm-core"));
        // One login is a link out of home, as an owner may keep it: its real folder is a login all the same.
        let elsewhere = root.join("accounts/codex");
        fs::create_dir_all(elsewhere.join("sessions")).unwrap();
        fs::create_dir_all(&home).unwrap();
        symlink(&elsewhere, home.join(".codex")).unwrap();
        let refused = [
            home.join(".claude"),
            home.join(".claude/projects/p"),
            home.join(".pi/agent"),
            home.join(".gemini"),
            home.join(".gemini/antigravity-cli"),
            home.join(".freehand"),
            home.join(".freehand/sessions"),
            home.join(".local/share/atm-sandbox/shared/pi-auth"),
            // A folder holding one shows it too.
            home.join(".local/share/atm-sandbox"),
            elsewhere.clone(),
            elsewhere.join("sessions"),
        ];
        for dir in &refused {
            match check_package_dir(dir, &home, &paths, None, &[]) {
                Err(SandboxError::ForbiddenPath { why, .. }) => {
                    assert!(why.contains("harness login folder"), "{why}")
                }
                other => panic!("{}: {other:?}", dir.display()),
            }
        }
        // The box's own login folder is the exception, down to what sits in it and no further up.
        let own = home.join(".claude");
        for (dir, ok) in [
            (home.join(".claude/local"), true),
            (own.clone(), true),
            (home.join(".freehand"), false),
            (elsewhere.clone(), false),
        ] {
            let checked = check_package_dir(&dir, &home, &paths, Some(&own), &[]);
            assert_eq!(checked.is_ok(), ok, "{}: {checked:?}", dir.display());
        }
        let gemini = home.join(".gemini/antigravity-cli");
        let beside = check_package_dir(&home.join(".gemini"), &home, &paths, Some(&gemini), &[]);
        assert!(
            beside.is_err(),
            "the folder holding a login shows what is beside it"
        );
        for dir in [
            home.join(".local/share/claude/versions"),
            home.join(".local/share/uv/tools/freehand-ai"),
            root.join("accounts/other"),
        ] {
            assert!(
                check_package_dir(&dir, &home, &paths, None, &[]).is_ok(),
                "{}",
                dir.display()
            );
        }
    }

    #[test]
    fn choices_login_dir_applies_full_forbidden_root_policy_to_default_login() {
        let base = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        let home = fs::canonicalize(base.path()).unwrap().join("home");
        let state = home.join("state");
        fs::create_dir_all(&state).unwrap();
        let paths = Paths::at(&state);

        // Real default ~/.claude passes (both Default and RecordedDefault).
        let claude = home.join(".claude");
        fs::create_dir_all(&claude).unwrap();
        assert_eq!(
            check_choices_login_dir(
                crate::HarnessKind::Claude,
                &home,
                ChoicesLoginRoot::Default,
                &paths
            ),
            Ok(claude.clone())
        );
        assert_eq!(
            check_choices_login_dir(
                crate::HarnessKind::Claude,
                &home,
                ChoicesLoginRoot::RecordedDefault(&claude),
                &paths
            ),
            Ok(claude.clone())
        );

        // Default ~/.claude symlinked into a forbidden root (sensitive folder, home, /, /tmp, state) is refused.
        let ssh_target = home.join(".ssh/target");
        fs::create_dir_all(&ssh_target).unwrap();
        let tmp_target = tempfile::tempdir_in("/tmp").unwrap();
        for target in [
            ssh_target.as_path(),
            home.as_path(),
            Path::new("/"),
            tmp_target.path(),
            state.as_path(),
        ] {
            let _ = fs::remove_dir_all(&claude);
            let _ = fs::remove_file(&claude);
            symlink(target, &claude).unwrap();
            for root in [
                ChoicesLoginRoot::Default,
                ChoicesLoginRoot::RecordedDefault(target),
            ] {
                let err = check_choices_login_dir(crate::HarnessKind::Claude, &home, root, &paths)
                    .unwrap_err();
                assert!(
                    matches!(err, SandboxError::ForbiddenPath { .. }),
                    "target {} ({root:?}): expected ForbiddenPath, got {err:?}",
                    target.display()
                );
            }
        }

        // RecordedDefault validates the passed path directly, never re-resolving ~/.claude.
        let recorded_v1 = home.join(".claude-v1");
        let new_default_v2 = home.join(".claude-v2");
        fs::create_dir_all(&recorded_v1).unwrap();
        fs::create_dir_all(&new_default_v2).unwrap();
        let _ = fs::remove_file(&claude);
        symlink(&new_default_v2, &claude).unwrap();
        assert_eq!(
            check_choices_login_dir(
                crate::HarnessKind::Claude,
                &home,
                ChoicesLoginRoot::RecordedDefault(&recorded_v1),
                &paths
            ),
            Ok(recorded_v1.clone())
        );

        // Explicit/active configured override pointing at a forbidden root is also refused.
        let err = check_choices_login_dir(
            crate::HarnessKind::Claude,
            &home,
            ChoicesLoginRoot::Configured(&ssh_target),
            &paths,
        )
        .unwrap_err();
        assert!(matches!(err, SandboxError::ForbiddenPath { .. }), "{err:?}");

        // Under a /tmp test home, default ~/.claude inside home is allowed, but a symlink to
        // a sibling /tmp dir outside home or to ~/.ssh is still refused.
        let tmp_home_dir = tempfile::tempdir_in("/tmp").unwrap();
        let tmp_home = fs::canonicalize(tmp_home_dir.path()).unwrap();
        let tmp_state = tmp_home.join("state");
        fs::create_dir_all(&tmp_state).unwrap();
        let tmp_paths = Paths::at(&tmp_state);
        let tmp_claude = tmp_home.join(".claude");
        fs::create_dir_all(&tmp_claude).unwrap();
        assert_eq!(
            check_choices_login_dir(
                crate::HarnessKind::Claude,
                &tmp_home,
                ChoicesLoginRoot::Default,
                &tmp_paths
            ),
            Ok(tmp_claude.clone())
        );
        assert_eq!(
            check_choices_login_dir(
                crate::HarnessKind::Claude,
                &tmp_home,
                ChoicesLoginRoot::RecordedDefault(&tmp_claude),
                &tmp_paths
            ),
            Ok(tmp_claude.clone())
        );
        let tmp_ssh = tmp_home.join(".ssh/target");
        fs::create_dir_all(&tmp_ssh).unwrap();
        for target in [tmp_target.path(), tmp_ssh.as_path()] {
            let _ = fs::remove_dir_all(&tmp_claude);
            let _ = fs::remove_file(&tmp_claude);
            symlink(target, &tmp_claude).unwrap();
            for root in [
                ChoicesLoginRoot::Default,
                ChoicesLoginRoot::RecordedDefault(target),
            ] {
                let err = check_choices_login_dir(
                    crate::HarnessKind::Claude,
                    &tmp_home,
                    root,
                    &tmp_paths,
                )
                .unwrap_err();
                assert!(
                    matches!(err, SandboxError::ForbiddenPath { .. }),
                    "tmp-home target {} ({root:?}): expected ForbiddenPath, got {err:?}",
                    target.display()
                );
            }
        }
    }
}
