//! `.git` dir and worktree discovery plus the read-only lock list of everything in a git dir that can make host git
//! run code: `config`, `hooks`, `commondir`, `config.worktree`, every linked worktree's entries, and submodule git dirs
//! (Task s2; completed in s5 after security review).

use crate::paths::check_grant_dir;
use crate::SandboxError;
use atm_core::paths::Paths;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read};
use std::path::{Path, PathBuf};

const MAX_GITFILE_BYTES: u64 = 4096;
/// Deepest `modules/` folder searched for submodule git dirs (names may hold `/`, and submodules nest).
const MAX_MODULE_DEPTH: usize = 32;

pub(crate) struct GitProtection {
    pub extra_rw: Vec<PathBuf>,
    pub ro_locks: Vec<PathBuf>,
}

/// Finds the git dir behind `writable_dir` and lists what to mount writable and what to lock read-only.
///
/// A worktree's `.git` file sits in the writable folder, so a box can rewrite it to name any folder. The file itself
/// is therefore locked, and its target is accepted only when it is a real linked worktree of `writable_dir` whose
/// common git dir passes the same forbidden-root check as a grant (chief, security review of s2, 3 Dec).
///
/// Captured: git 2.56.1, 2026-12-02 — worktree `.git` files hold `gitdir: <target>`; the target is
/// `<common>/worktrees/<name>`, holding a `gitdir` file that points back at the worktree's `.git` file, a `commondir`
/// file pointing at `<common>` and optionally `config.worktree`.
pub(crate) fn protect_git(
    writable_dir: &Path,
    host_home: &Path,
    paths: &Paths,
    hidden: &[PathBuf],
) -> Result<GitProtection, SandboxError> {
    let Some(found) = find_git(writable_dir, host_home, paths, hidden)? else {
        return Ok(GitProtection {
            extra_rw: Vec::new(),
            ro_locks: Vec::new(),
        });
    };
    let mut ro_locks: Vec<PathBuf> = found.gitfile.into_iter().collect();
    lock_git_dir(&found.git_dir, &mut ro_locks, 0)?;
    Ok(GitProtection {
        extra_rw: found.extra_rw,
        ro_locks,
    })
}

/// The backing git dirs [`protect_git`] would mount writable, found without writing anything (Task s10: grants are
/// checked before any placeholder is made).
pub(crate) fn backing_git_dirs(
    writable_dir: &Path,
    host_home: &Path,
    paths: &Paths,
    hidden: &[PathBuf],
) -> Result<Vec<PathBuf>, SandboxError> {
    Ok(find_git(writable_dir, host_home, paths, hidden)?
        .map(|found| found.extra_rw)
        .unwrap_or_default())
}

struct FoundGit {
    /// A worktree's `.git` file, canonical.
    gitfile: Option<PathBuf>,
    /// The git dir whose entries are locked: the repo's own, or a worktree's common one.
    git_dir: PathBuf,
    extra_rw: Vec<PathBuf>,
}

/// What `writable_dir/.git` is, checked but untouched; `None` when there is none.
fn find_git(
    writable_dir: &Path,
    host_home: &Path,
    paths: &Paths,
    hidden: &[PathBuf],
) -> Result<Option<FoundGit>, SandboxError> {
    let dot_git = writable_dir.join(".git");
    if hidden.iter().any(|path| dot_git.starts_with(path)) {
        // The check's login mask hides all of this Git directory.
        return Ok(None);
    }
    refuse_hidden_git(&dot_git, hidden)?;
    let meta = match fs::symlink_metadata(&dot_git) {
        Ok(meta) => meta,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(io_err(&dot_git, err)),
    };

    if meta.file_type().is_symlink() {
        return Err(forbidden(&dot_git, ".git must not be a symlink"));
    }

    if meta.is_dir() {
        let git_dir = fs::canonicalize(&dot_git).map_err(|err| io_err(&dot_git, err))?;
        refuse_hidden_git(&git_dir, hidden)?;
        return Ok(Some(FoundGit {
            gitfile: None,
            git_dir,
            extra_rw: Vec::new(),
        }));
    }

    if !meta.is_file() {
        return Err(forbidden(
            &dot_git,
            ".git must be a directory or regular gitfile",
        ));
    }

    let canonical_writable =
        fs::canonicalize(writable_dir).map_err(|err| io_err(writable_dir, err))?;
    let gitfile = canonical_writable.join(".git");
    let gitdir_target = parse_gitfile(&dot_git)?;
    let worktree_gitdir = resolve_git_dir(&dot_git, &canonical_writable.join(gitdir_target))?;
    let common_gitdir = linked_worktree_common(&dot_git, &gitfile, &worktree_gitdir, hidden)?;
    check_grant_dir(&common_gitdir, host_home, paths)?;

    let extra_rw = if common_gitdir.starts_with(&canonical_writable) {
        Vec::new()
    } else {
        vec![common_gitdir.clone()]
    };

    Ok(Some(FoundGit {
        gitfile: Some(gitfile),
        git_dir: common_gitdir,
        extra_rw,
    }))
}

/// The common git dir of `worktree_gitdir` (canonical), refused unless it is `<common>/worktrees/<name>`, its `gitdir`
/// file points back at `gitfile` (the canonical worktree `.git` file), its `commondir` leads to `<common>`, and
/// `<common>` holds `HEAD`, `objects/` and `refs/`.
fn linked_worktree_common(
    dot_git: &Path,
    gitfile: &Path,
    worktree_gitdir: &Path,
    hidden: &[PathBuf],
) -> Result<PathBuf, SandboxError> {
    let refuse = |why: &str| {
        forbidden(
            dot_git,
            format!(
                "{} is not a linked worktree of this folder: {why}",
                worktree_gitdir.display()
            ),
        )
    };
    let common = worktree_gitdir
        .parent()
        .filter(|parent| parent.file_name() == Some("worktrees".as_ref()))
        .and_then(Path::parent)
        .ok_or_else(|| {
            refuse("not inside <common>/worktrees/ (submodule and --separate-git-dir checkouts are not supported)")
        })?;

    refuse_hidden_git(common, hidden)?;
    let back_file = worktree_gitdir.join("gitdir");
    if !fs::symlink_metadata(&back_file).is_ok_and(|meta| meta.is_file()) {
        return Err(refuse("no regular gitdir file"));
    }
    let back = read_single_line(&back_file, "worktree gitdir")?;
    if fs::canonicalize(worktree_gitdir.join(back.trim()))
        .ok()
        .as_deref()
        != Some(gitfile)
    {
        return Err(refuse("its gitdir file does not point back at this .git"));
    }

    if resolve_common_dir(worktree_gitdir)? != common {
        return Err(refuse("its commondir does not lead to <common>"));
    }
    let has = |name: &str, dir: bool| {
        fs::symlink_metadata(common.join(name)).is_ok_and(|meta| {
            if dir {
                meta.is_dir()
            } else {
                meta.is_file()
            }
        })
    };
    if !(has("HEAD", false) && has("objects", true) && has("refs", true)) {
        return Err(refuse("<common> lacks HEAD, objects/ or refs/"));
    }
    Ok(common.to_path_buf())
}

/// A check cannot inspect a login as Git metadata or mount any lock that reveals it.
fn refuse_hidden_git(git: &Path, hidden: &[PathBuf]) -> Result<(), SandboxError> {
    if hidden
        .iter()
        .any(|path| path.starts_with(git) || git.starts_with(path))
    {
        return Err(forbidden(git, "Git metadata overlaps a hidden login"));
    }
    Ok(())
}

fn io_err(path: &Path, err: io::Error) -> SandboxError {
    SandboxError::io(path, err)
}

fn forbidden(path: &Path, why: impl Into<String>) -> SandboxError {
    SandboxError::ForbiddenPath {
        path: path.to_path_buf(),
        why: why.into(),
    }
}

fn read_single_line(path: &Path, label: &str) -> Result<String, SandboxError> {
    let file = File::open(path).map_err(|err| io_err(path, err))?;
    let mut buf = Vec::new();
    file.take(MAX_GITFILE_BYTES + 1)
        .read_to_end(&mut buf)
        .map_err(|err| io_err(path, err))?;
    if buf.len() as u64 > MAX_GITFILE_BYTES {
        return Err(forbidden(
            path,
            format!("{label} exceeds {MAX_GITFILE_BYTES} bytes"),
        ));
    }
    let text = String::from_utf8(buf)
        .map_err(|_| forbidden(path, format!("{label} is not valid UTF-8")))?;
    let line = text.trim_end_matches(['\r', '\n']);
    if line.is_empty() || line.contains(['\r', '\n', '\0']) {
        return Err(forbidden(path, format!("malformed {label}")));
    }
    Ok(line.to_string())
}

fn parse_gitfile(dot_git: &Path) -> Result<PathBuf, SandboxError> {
    let line = read_single_line(dot_git, ".git file")?;
    let target = line
        .strip_prefix("gitdir:")
        .ok_or_else(|| forbidden(dot_git, ".git file must start with 'gitdir:'"))?
        .trim();
    if target.is_empty() {
        return Err(forbidden(dot_git, ".git file has empty gitdir target"));
    }
    Ok(PathBuf::from(target))
}

fn resolve_git_dir(source: &Path, candidate: &Path) -> Result<PathBuf, SandboxError> {
    let canonical = fs::canonicalize(candidate).map_err(|err| {
        forbidden(
            source,
            format!("invalid git dir {}: {err}", candidate.display()),
        )
    })?;
    let meta = fs::metadata(&canonical).map_err(|err| {
        forbidden(
            source,
            format!("cannot stat git dir {}: {err}", canonical.display()),
        )
    })?;
    if !meta.is_dir() {
        return Err(forbidden(
            source,
            format!("git dir {} is not a directory", canonical.display()),
        ));
    }
    if canonical == Path::new("/") {
        return Err(forbidden(source, "git dir cannot be '/'"));
    }
    Ok(canonical)
}

fn resolve_common_dir(worktree_gitdir: &Path) -> Result<PathBuf, SandboxError> {
    let commondir_file = worktree_gitdir.join("commondir");
    let meta = match fs::symlink_metadata(&commondir_file) {
        Ok(meta) => meta,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            return Ok(worktree_gitdir.to_path_buf());
        }
        Err(err) => return Err(io_err(&commondir_file, err)),
    };
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(forbidden(
            &commondir_file,
            "commondir must be a regular file",
        ));
    }
    let rel = read_single_line(&commondir_file, "commondir")?;
    let target = rel.trim();
    if target.is_empty() {
        return Err(forbidden(&commondir_file, "commondir is empty"));
    }
    resolve_git_dir(&commondir_file, &worktree_gitdir.join(target))
}

/// Locks what can make host git run code from `git_dir` (a repo's own git dir, a worktree's common dir or a submodule's
/// git dir): `config`, `hooks`, `commondir` and `config.worktree`, created first when missing so the box cannot create
/// them; then the same entries of every linked worktree under `worktrees/`, then every submodule git dir under
/// `modules/` (and each worktree's `modules/`), recursively.
///
/// Captured: git 2.56.1, 2026-12-02 — git follows `<gitdir>/commondir` to take config and hooks from another folder;
/// an empty or folder `commondir` breaks git ("failed to read commondir"), while one holding `.` behaves exactly like
/// none (status, commit, worktree add/list checked). Only git 2.56.1 was checked; other readers (libgit2, IDEs) are
/// UNVERIFIED with that placeholder. An empty `config.worktree` is a valid, empty config.
fn lock_git_dir(
    git_dir: &Path,
    locks: &mut Vec<PathBuf>,
    depth: usize,
) -> Result<(), SandboxError> {
    locks.push(ensure_placeholder(
        &git_dir.join("config"),
        ".git/config",
        false,
    )?);
    locks.push(ensure_placeholder(
        &git_dir.join("hooks"),
        ".git/hooks",
        true,
    )?);
    let commondir = git_dir.join("commondir");
    ensure_file(&commondir, ".\n")?;
    if resolve_common_dir(git_dir)? != git_dir {
        return Err(forbidden(
            &commondir,
            "a git dir whose commondir leads elsewhere is not supported",
        ));
    }
    locks.push(ensure_placeholder(&commondir, "commondir", false)?);
    locks.push(ensure_placeholder(
        &git_dir.join("config.worktree"),
        "config.worktree",
        false,
    )?);

    for worktree in subdirs(&git_dir.join("worktrees"))? {
        let refuse = |why: &str| forbidden(&worktree, format!("linked worktree entry {why}"));
        if !fs::symlink_metadata(worktree.join("commondir")).is_ok_and(|meta| meta.is_file()) {
            return Err(refuse(
                "has no commondir (inspect it outside the box; use `git worktree prune` for stale entries)",
            ));
        }
        if resolve_common_dir(&worktree)? != git_dir {
            return Err(refuse("has a commondir that does not lead back here"));
        }
        locks.push(ensure_placeholder(
            &worktree.join("commondir"),
            "commondir",
            false,
        )?);
        locks.extend(existing_regular_file(
            &worktree.join("gitdir"),
            "worktree gitdir",
        )?);
        locks.push(ensure_placeholder(
            &worktree.join("config.worktree"),
            "config.worktree",
            false,
        )?);
        lock_modules(&worktree.join("modules"), locks, depth)?;
    }
    lock_modules(&git_dir.join("modules"), locks, depth)
}

/// Submodule git dirs under `modules`: a folder holding `HEAD`, `objects/` and `refs/` (git's own test) is locked like
/// any git dir; any other folder is a level of a submodule name holding `/` and is searched in turn.
fn lock_modules(
    modules: &Path,
    locks: &mut Vec<PathBuf>,
    depth: usize,
) -> Result<(), SandboxError> {
    if depth >= MAX_MODULE_DEPTH {
        return Err(forbidden(
            modules,
            format!("submodule folders nest deeper than {MAX_MODULE_DEPTH}"),
        ));
    }
    for sub in subdirs(modules)? {
        let has = |name: &str, dir: bool| {
            fs::symlink_metadata(sub.join(name)).is_ok_and(|meta| {
                if dir {
                    meta.is_dir()
                } else {
                    meta.is_file()
                }
            })
        };
        if has("HEAD", false) && has("objects", true) && has("refs", true) {
            lock_git_dir(&sub, locks, depth + 1)?;
        } else {
            lock_modules(&sub, locks, depth + 1)?;
        }
    }
    Ok(())
}

/// The canonical folders directly inside `dir` (none when `dir` is missing), sorted. A link there is refused: the box
/// could aim it anywhere after the start.
fn subdirs(dir: &Path) -> Result<Vec<PathBuf>, SandboxError> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(io_err(dir, err)),
    };
    let mut out = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|err| io_err(dir, err))?;
        let path = entry.path();
        let meta = fs::symlink_metadata(&path).map_err(|err| io_err(&path, err))?;
        if meta.file_type().is_symlink() {
            return Err(forbidden(
                &path,
                "a link inside a git dir's worktrees/ or modules/",
            ));
        }
        if meta.is_dir() {
            out.push(path);
        }
    }
    out.sort();
    Ok(out)
}

/// Creates `path` holding `text` unless something is already there.
fn ensure_file(path: &Path, text: &str) -> Result<(), SandboxError> {
    match OpenOptions::new().write(true).create_new(true).open(path) {
        Ok(mut file) => {
            io::Write::write_all(&mut file, text.as_bytes()).map_err(|err| io_err(path, err))
        }
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        Err(err) => Err(io_err(path, err)),
    }
}

fn ensure_placeholder(path: &Path, label: &str, is_dir: bool) -> Result<PathBuf, SandboxError> {
    match fs::symlink_metadata(path) {
        Ok(meta) => verify_kind(path, &meta, label, is_dir)?,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            let create_res = if is_dir {
                fs::create_dir(path)
            } else {
                OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(path)
                    .map(|_| ())
            };
            match create_res {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                    let meta = fs::symlink_metadata(path).map_err(|e2| io_err(path, e2))?;
                    verify_kind(path, &meta, label, is_dir)?;
                }
                Err(e) => return Err(io_err(path, e)),
            }
        }
        Err(err) => return Err(io_err(path, err)),
    }
    fs::canonicalize(path).map_err(|err| io_err(path, err))
}

fn existing_regular_file(path: &Path, label: &str) -> Result<Option<PathBuf>, SandboxError> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            verify_kind(path, &meta, label, false)?;
            Ok(Some(
                fs::canonicalize(path).map_err(|err| io_err(path, err))?,
            ))
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(io_err(path, err)),
    }
}

fn verify_kind(
    path: &Path,
    meta: &fs::Metadata,
    label: &str,
    expect_dir: bool,
) -> Result<(), SandboxError> {
    let ok = if expect_dir {
        meta.is_dir()
    } else {
        meta.is_file()
    };
    if meta.file_type().is_symlink() || !ok {
        let expected = if expect_dir {
            "a directory"
        } else {
            "a regular file"
        };
        return Err(forbidden(
            path,
            format!("{label} must be {expected}, not a symlink or other file type"),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn protect_git(dir: &Path, home: &Path, state: &Path) -> Result<GitProtection, SandboxError> {
        super::protect_git(dir, home, &Paths::at(state), &[])
    }
    use std::fs;
    use std::os::unix::fs::symlink;
    use std::process::Command;

    fn run_git(dir: &Path, args: &[&str]) {
        let out = Command::new("git")
            .current_dir(dir)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .args(args)
            .output()
            .expect("git command should spawn");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    }

    /// `(home, state)` inside `tmp`: `check_grant_dir` allows other `/tmp` paths only when home lives in `/tmp`.
    fn roots(tmp: &Path) -> (PathBuf, PathBuf) {
        let (home, state) = (tmp.join("home"), tmp.join("state"));
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&state).unwrap();
        (home, state)
    }

    /// `git init` + one commit in `repo`, then `git worktree add <wt>`.
    fn repo_with_worktree(repo: &Path, wt: &Path) {
        fs::create_dir_all(repo).unwrap();
        run_git(repo, &["init"]);
        run_git(
            repo,
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.com",
                "commit",
                "--allow-empty",
                "-m",
                "init",
            ],
        );
        let branch = wt.file_name().unwrap().to_str().unwrap();
        run_git(
            repo,
            &["worktree", "add", wt.to_str().unwrap(), "-b", branch],
        );
    }

    fn assert_refused(dir: &Path, home: &Path, state: &Path, case: &str) {
        let got = protect_git(dir, home, state);
        assert!(
            matches!(got, Err(SandboxError::ForbiddenPath { .. })),
            "expected ForbiddenPath for {case}, got {:?}",
            got.map(|p| (p.extra_rw, p.ro_locks))
        );
    }

    #[test]
    fn no_git_returns_empty_protection() {
        let tmp = tempfile::tempdir().unwrap();
        let (home, state) = roots(tmp.path());
        let prot = protect_git(tmp.path(), &home, &state).unwrap();
        assert!(prot.extra_rw.is_empty());
        assert!(prot.ro_locks.is_empty());
    }

    #[test]
    fn git_repo_creates_missing_placeholders_and_locks_them() {
        let tmp = tempfile::tempdir().unwrap();
        let (home, state) = roots(tmp.path());
        let dot_git = tmp.path().join(".git");
        fs::create_dir(&dot_git).unwrap();

        let prot = protect_git(tmp.path(), &home, &state).unwrap();
        let git = fs::canonicalize(&dot_git).unwrap();
        let want = ["config", "hooks", "commondir", "config.worktree"].map(|n| git.join(n));
        assert!(git.join("hooks").is_dir());
        assert!(git.join("config").is_file());
        assert_eq!(fs::read_to_string(git.join("commondir")).unwrap(), ".\n");
        assert_eq!(fs::read_to_string(git.join("config.worktree")).unwrap(), "");
        assert!(prot.extra_rw.is_empty());
        assert_eq!(prot.ro_locks, want);

        // Re-running preserves existing contents.
        fs::write(
            git.join("config"),
            b"[core]\n\trepositoryformatversion = 0\n",
        )
        .unwrap();
        let prot2 = protect_git(tmp.path(), &home, &state).unwrap();
        assert_eq!(prot2.ro_locks, want);
        assert_eq!(
            fs::read_to_string(git.join("config")).unwrap(),
            "[core]\n\trepositoryformatversion = 0\n"
        );
    }

    #[test]
    fn placeholders_leave_a_real_repo_and_its_worktree_working() {
        let tmp = tempfile::tempdir().unwrap();
        let (home, state) = roots(tmp.path());
        let repo = tmp.path().join("repo");
        let wt = tmp.path().join("wt");
        repo_with_worktree(&repo, &wt);
        protect_git(&repo, &home, &state).unwrap();
        protect_git(&wt, &home, &state).unwrap();
        for dir in [&repo, &wt] {
            run_git(dir, &["status"]);
            run_git(
                dir,
                &[
                    "-c",
                    "user.name=T",
                    "-c",
                    "user.email=t@x",
                    "commit",
                    "-q",
                    "--allow-empty",
                    "-m",
                    "after",
                ],
            );
        }
        run_git(&repo, &["worktree", "list"]);
    }

    #[test]
    fn git_worktree_mounts_common_git_rw_and_locks_every_worktree_entry() {
        let tmp = tempfile::tempdir().unwrap();
        let (home, state) = roots(tmp.path());
        let repo = tmp.path().join("repo");
        let wt = tmp.path().join("wt");
        repo_with_worktree(&repo, &wt);
        run_git(
            &repo,
            &[
                "worktree",
                "add",
                tmp.path().join("other").to_str().unwrap(),
                "-b",
                "other",
            ],
        );

        let gitfile = fs::canonicalize(wt.join(".git")).unwrap();
        let common = fs::canonicalize(repo.join(".git")).unwrap();
        let prot = protect_git(&wt, &home, &state).unwrap();
        assert_eq!(prot.extra_rw, vec![common.clone()]);
        let mut want = vec![gitfile];
        want.extend(["config", "hooks", "commondir", "config.worktree"].map(|n| common.join(n)));
        for name in ["other", "wt"] {
            let entry = common.join("worktrees").join(name);
            want.extend(["commondir", "gitdir", "config.worktree"].map(|n| entry.join(n)));
        }
        assert_eq!(prot.ro_locks, want);
        assert_eq!(
            fs::read_to_string(common.join("worktrees/wt/config.worktree")).unwrap(),
            ""
        );

        // Removing hooks/config on the common dir causes placeholders to be recreated.
        fs::remove_dir_all(common.join("hooks")).unwrap();
        fs::remove_file(common.join("config")).unwrap();
        assert_eq!(protect_git(&wt, &home, &state).unwrap().ro_locks, want);
        assert!(common.join("hooks").is_dir() && common.join("config").is_file());

        // A symlinked config.worktree is refused.
        let wt_config = common.join("worktrees/wt/config.worktree");
        fs::remove_file(&wt_config).unwrap();
        let evil = tmp.path().join("evil_cfg");
        fs::write(&evil, b"").unwrap();
        symlink(&evil, &wt_config).unwrap();
        assert_refused(&wt, &home, &state, "symlinked config.worktree");
    }

    #[test]
    fn git_dirs_and_worktree_entries_that_redirect_elsewhere_are_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let (home, state) = roots(tmp.path());
        let elsewhere = tmp.path().join("elsewhere");
        fs::create_dir(&elsewhere).unwrap();

        // A plain .git whose commondir leads elsewhere.
        let plain = tmp.path().join("plain");
        fs::create_dir_all(plain.join(".git")).unwrap();
        fs::write(
            plain.join(".git/commondir"),
            format!("{}\n", elsewhere.display()),
        )
        .unwrap();
        assert_refused(&plain, &home, &state, "plain .git with foreign commondir");

        // Another worktree's entry rewritten, removed or linked.
        let repo = tmp.path().join("repo");
        let wt = tmp.path().join("wt");
        repo_with_worktree(&repo, &wt);
        run_git(
            &repo,
            &[
                "worktree",
                "add",
                tmp.path().join("other").to_str().unwrap(),
                "-b",
                "other",
            ],
        );
        let other = repo.join(".git/worktrees/other");
        let saved = fs::read_to_string(other.join("commondir")).unwrap();
        fs::write(
            other.join("commondir"),
            format!("{}\n", elsewhere.display()),
        )
        .unwrap();
        assert_refused(&wt, &home, &state, "other worktree's commondir rewritten");
        fs::remove_file(other.join("commondir")).unwrap();
        let err = protect_git(&wt, &home, &state).err().unwrap();
        assert!(
            matches!(&err, SandboxError::ForbiddenPath { why, .. } if why.contains("outside the box")),
            "expected host-side cleanup guidance: {err}"
        );
        fs::write(other.join("commondir"), saved).unwrap();
        protect_git(&wt, &home, &state).unwrap();
        symlink(&elsewhere, repo.join(".git/worktrees/planted")).unwrap();
        assert_refused(&wt, &home, &state, "link in worktrees/");
    }

    #[test]
    fn submodule_git_dirs_are_locked_recursively() {
        let tmp = tempfile::tempdir().unwrap();
        let (home, state) = roots(tmp.path());
        let repo = tmp.path().join("repo");
        let wt = tmp.path().join("wt");
        repo_with_worktree(&repo, &wt);
        let common = fs::canonicalize(repo.join(".git")).unwrap();
        // `libs/sub` (a name holding `/`) with a nested submodule `inner`, plus one under the worktree's own entry.
        let sub = common.join("modules/libs/sub");
        let inner = sub.join("modules/inner");
        let wt_sub = common.join("worktrees/wt/modules/x");
        for git_dir in [&sub, &inner, &wt_sub] {
            run_git(
                tmp.path(),
                &["init", "-q", "--bare", git_dir.to_str().unwrap()],
            );
        }

        for (dir, extra) in [(&repo, None), (&wt, Some(&common))] {
            let prot = protect_git(dir, &home, &state).unwrap();
            assert_eq!(prot.extra_rw.first(), extra);
            for git_dir in [&sub, &inner, &wt_sub] {
                for name in ["config", "hooks", "commondir", "config.worktree"] {
                    assert!(
                        prot.ro_locks.contains(&git_dir.join(name)),
                        "{}/{name}",
                        git_dir.display()
                    );
                }
            }
            assert!(!prot
                .ro_locks
                .iter()
                .any(|p| p.starts_with(common.join("modules/libs/hooks"))));
        }
        run_git(&inner, &["rev-parse", "--git-dir"]);
    }

    #[test]
    fn rewritten_gitfile_must_name_a_real_linked_worktree_of_this_folder() {
        let tmp = tempfile::tempdir().unwrap();
        let (home, state) = roots(tmp.path());
        let repo = tmp.path().join("repo");
        let wt = tmp.path().join("wt");
        repo_with_worktree(&repo, &wt);
        let gitfile = wt.join(".git");
        let original = fs::read_to_string(&gitfile).unwrap();
        let point_at = |target: &Path| {
            fs::write(&gitfile, format!("gitdir: {}\n", target.display())).unwrap();
        };

        // A plain folder.
        let plain = tmp.path().join("plain");
        fs::create_dir(&plain).unwrap();
        point_at(&plain);
        assert_refused(&wt, &home, &state, "plain folder");

        // Another real repo: its own git dir, and one of its worktrees, which points back elsewhere.
        let other = tmp.path().join("other");
        repo_with_worktree(&other, &tmp.path().join("other-wt"));
        point_at(&other.join(".git"));
        assert_refused(&wt, &home, &state, "another repo's git dir");
        point_at(&other.join(".git/worktrees/other-wt"));
        assert_refused(&wt, &home, &state, "another repo's worktree");

        // Submodule-style and self-contained gitdirs are not linked worktrees either.
        let module = tmp.path().join("modules/sub");
        fs::create_dir_all(&module).unwrap();
        fs::write(&gitfile, "gitdir: ../modules/sub\n").unwrap();
        assert_refused(&wt, &home, &state, "submodule-style gitdir");
        fs::create_dir(wt.join("real-git")).unwrap();
        fs::write(&gitfile, "gitdir: ./real-git\n").unwrap();
        assert_refused(&wt, &home, &state, "self-contained gitdir");

        // A fake <common>/worktrees/<name> pointing back at wt, but <common> is no repo.
        let fake = tmp.path().join("fake");
        fs::create_dir_all(fake.join("worktrees/wt")).unwrap();
        fs::write(
            fake.join("worktrees/wt/gitdir"),
            format!("{}\n", gitfile.display()),
        )
        .unwrap();
        fs::write(fake.join("worktrees/wt/commondir"), "../..\n").unwrap();
        point_at(&fake.join("worktrees/wt"));
        assert_refused(&wt, &home, &state, "common dir without HEAD/objects/refs");

        // The real worktree with its commondir rewritten to another repo.
        fs::write(&gitfile, &original).unwrap();
        protect_git(&wt, &home, &state).unwrap();
        let commondir = repo.join(".git/worktrees/wt/commondir");
        let saved = fs::read_to_string(&commondir).unwrap();
        fs::write(&commondir, format!("{}\n", other.join(".git").display())).unwrap();
        assert_refused(&wt, &home, &state, "commondir rewritten to another repo");
        fs::write(&commondir, saved).unwrap();
        protect_git(&wt, &home, &state).unwrap();
    }

    #[test]
    fn linked_worktree_whose_common_dir_is_a_forbidden_root_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let (home, state) = roots(tmp.path());

        // A real linked worktree, but its common git dir lives in a ~/.* folder.
        let dot_repo = home.join(".dotfiles");
        let wt = tmp.path().join("wt-dot");
        repo_with_worktree(&dot_repo, &wt);
        assert_refused(&wt, &home, &state, "common dir under ~/.dotfiles");

        // ... or inside <state>.
        let state_repo = state.join("agents/a/repo");
        let wt2 = tmp.path().join("wt-state");
        repo_with_worktree(&state_repo, &wt2);
        assert_refused(&wt2, &home, &state, "common dir under <state>");

        // ... or, with a real home outside /tmp, anywhere under /tmp.
        let repo = tmp.path().join("repo");
        let wt3 = tmp.path().join("wt-tmp");
        repo_with_worktree(&repo, &wt3);
        protect_git(&wt3, &home, &state).unwrap();
        assert_refused(
            &wt3,
            Path::new("/home/atm-nonexistent-test-user"),
            &state,
            "common dir under /tmp",
        );
    }

    #[test]
    fn git_symlink_or_malformed_gitfile_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let (home, state) = roots(tmp.path());

        // 1. .git is a symlink.
        let target_dir = tmp.path().join("target_git");
        fs::create_dir(&target_dir).unwrap();
        let sym_repo = tmp.path().join("sym_repo");
        fs::create_dir(&sym_repo).unwrap();
        symlink(&target_dir, sym_repo.join(".git")).unwrap();
        assert!(matches!(
            protect_git(&sym_repo, &home, &state),
            Err(SandboxError::ForbiddenPath { .. })
        ));

        // 2. Malformed .git files.
        let dummy_file = tmp.path().join("not_a_dir");
        fs::write(&dummy_file, b"x").unwrap();
        let oversized = format!("gitdir: {}", "a".repeat(4100));
        let bad_contents = [
            "",
            "not-a-gitdir: /tmp",
            "gitdir:   \n",
            "gitdir: /nonexistent-path-atm-s2\n",
            &format!("gitdir: {}\n", dummy_file.display()),
            "gitdir: /\n",
            &format!("gitdir: {}\nextra-line\n", target_dir.display()),
            &oversized,
        ];
        for (idx, content) in bad_contents.iter().enumerate() {
            let dir = tmp.path().join(format!("bad_{idx}"));
            fs::create_dir(&dir).unwrap();
            fs::write(dir.join(".git"), content).unwrap();
            assert!(
                matches!(
                    protect_git(&dir, &home, &state),
                    Err(SandboxError::ForbiddenPath { .. })
                ),
                "expected ForbiddenPath for case {idx}"
            );
        }

        // 3. Symlinked .git/hooks or .git/config is refused.
        let evil_dir = tmp.path().join("evil_hooks");
        let evil_file = tmp.path().join("evil_cfg");
        fs::create_dir(&evil_dir).unwrap();
        fs::write(&evil_file, b"").unwrap();

        let sym_hooks_repo = tmp.path().join("sym_hooks_repo");
        fs::create_dir_all(sym_hooks_repo.join(".git")).unwrap();
        symlink(&evil_dir, sym_hooks_repo.join(".git/hooks")).unwrap();
        assert!(matches!(
            protect_git(&sym_hooks_repo, &home, &state),
            Err(SandboxError::ForbiddenPath { .. })
        ));

        let sym_cfg_repo = tmp.path().join("sym_cfg_repo");
        fs::create_dir_all(sym_cfg_repo.join(".git")).unwrap();
        symlink(&evil_file, sym_cfg_repo.join(".git/config")).unwrap();
        assert!(matches!(
            protect_git(&sym_cfg_repo, &home, &state),
            Err(SandboxError::ForbiddenPath { .. })
        ));

        // Wrong file types at .git/hooks (file) or .git/config (dir) are also refused.
        let file_hooks_repo = tmp.path().join("file_hooks_repo");
        fs::create_dir_all(file_hooks_repo.join(".git")).unwrap();
        fs::write(file_hooks_repo.join(".git/hooks"), b"").unwrap();
        assert!(matches!(
            protect_git(&file_hooks_repo, &home, &state),
            Err(SandboxError::ForbiddenPath { .. })
        ));

        let dir_cfg_repo = tmp.path().join("dir_cfg_repo");
        fs::create_dir_all(dir_cfg_repo.join(".git/config")).unwrap();
        assert!(matches!(
            protect_git(&dir_cfg_repo, &home, &state),
            Err(SandboxError::ForbiddenPath { .. })
        ));

        // 4. Malformed / symlinked commondir is refused.
        let bad_common_wt = tmp.path().join("bad_common_wt");
        let bad_common_gd = tmp.path().join("bad_common_gd");
        fs::create_dir_all(&bad_common_wt).unwrap();
        fs::create_dir_all(&bad_common_gd).unwrap();
        fs::write(
            bad_common_wt.join(".git"),
            format!("gitdir: {}\n", bad_common_gd.display()),
        )
        .unwrap();
        symlink(&evil_file, bad_common_gd.join("commondir")).unwrap();
        assert!(matches!(
            protect_git(&bad_common_wt, &home, &state),
            Err(SandboxError::ForbiddenPath { .. })
        ));
    }
}
