//! Read-only discovery of Claude's fixed models/efforts and host-installed skills and MCP servers.
//! Never reads credentials, settings, MCP `env`, `headers`, or `args`, and never echoes file contents in errors.

use atm_core::harness::{HarnessChoice, HarnessChoiceKind};
use atm_core::paths::expand_tilde;
use atm_core::seat::{command_name, skill_description, url_origin, MAX_SKILL_HEADER_BYTES};
use serde::de::{self, Deserializer, IgnoredAny, MapAccess, Visitor};
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{CStr, CString, OsStr};
use std::fmt;
use std::fs::{self, File};
use std::io::{self, Read};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, IntoRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};
use std::ptr::NonNull;

/// Cap on `plugins/installed_plugins.json` reads.
const MAX_PLUGINS_JSON_BYTES: u64 = 4 * 1024 * 1024;
/// Cap on `.claude.json` reads (it can hold project history beside `mcpServers`).
const MAX_CLAUDE_JSON_BYTES: u64 = 16 * 1024 * 1024;

// Captured: claude 2.1.340 (`claude --help`), 2026-12-12.
// `--model <model>`: "Model for the current session. Use an alias for the latest model (e.g. 'fable', 'opus', or 'sonnet') or a model's full name."
const MODELS: [(&str, &str); 4] = [
    ("fable", "Latest Fable"),
    ("opus", "Latest Opus"),
    ("sonnet", "Latest Sonnet"),
    ("haiku", "Latest Haiku"),
];

// Captured: claude 2.1.340 (`claude --help`), 2026-12-12.
// `--effort <level>`: "Effort level for the current session (low, medium, high, xhigh, max)".
const EFFORTS: [(&str, &str); 5] = [
    ("low", "Low effort"),
    ("medium", "Medium effort"),
    ("high", "High effort"),
    ("xhigh", "Extra-high effort"),
    ("max", "Maximum effort"),
];

/// Lists Claude's fixed model and effort choices without reading any host files.
pub fn fixed_choices() -> Vec<HarnessChoice> {
    let mut out = Vec::with_capacity(MODELS.len() + EFFORTS.len());
    push_fixed(&mut out);
    out
}

fn push_fixed(out: &mut Vec<HarnessChoice>) {
    for (name, description) in MODELS {
        out.push(HarnessChoice {
            kind: HarnessChoiceKind::Model,
            name: name.to_owned(),
            description: description.to_owned(),
        });
    }
    for (name, description) in EFFORTS {
        out.push(HarnessChoice {
            kind: HarnessChoiceKind::Effort,
            name: name.to_owned(),
            description: description.to_owned(),
        });
    }
}

/// Lists Claude's harness choices for a seat using canonical `login_dir` (if configured) or
/// `~/.claude`. Opens the config directory once from `/` without following any symlink component
/// (`openat2` with `RESOLVE_NO_SYMLINKS | RESOLVE_NO_MAGICLINKS` and `O_DIRECTORY`, falling back
/// on `ENOSYS`/`EPERM` to step-by-step `openat(O_NOFOLLOW | O_DIRECTORY)`), checks `fstat(root_fd)`
/// against a post-open `lstat` to guard the open against swaps, then opens every listing directory
/// and every leaf file from that root fd using the full relative path. Reads
/// `<config_dir>/.claude.json` (as boxed Claude does under `CLAUDE_CONFIG_DIR`), never
/// `~/.claude.json`. Missing or unreadable files yield no rows rather than errors.
pub fn choices(host_home: &Path, login_dir: Option<&Path>) -> Vec<HarnessChoice> {
    let config_dir = match login_dir {
        Some(dir) => expand_tilde(dir, host_home),
        None => host_home.join(".claude"),
    };
    choices_from_root(&config_dir, None)
}

/// Lists Claude's harness choices for a policy-approved canonical `config_dir`. The caller's path
/// policy plus the no-symlink open from `/` is what keeps the root on an approved path; the
/// `(dev, ino)` check starts at `expected_dev_ino` (from an `lstat` taken after the policy check)
/// and compares it with `fstat(root_fd)` and a post-open `lstat` of `config_dir` to guard the open
/// against later swaps. On mismatch, yields fixed models/efforts only.
pub fn choices_checked(config_dir: &Path, expected_dev_ino: (u64, u64)) -> Vec<HarnessChoice> {
    choices_from_root(config_dir, Some(expected_dev_ino))
}

fn choices_from_root(
    config_dir: &Path,
    expected_dev_ino: Option<(u64, u64)>,
) -> Vec<HarnessChoice> {
    let mut skills = BTreeMap::new();
    let mut mcps = BTreeMap::new();
    if let Ok(root_fd) = open_root_verified(config_dir, expected_dev_ino) {
        let root_canon = fs::read_link(format!("/proc/self/fd/{}", root_fd.as_raw_fd())).ok();
        collect_skill_dir(root_fd.as_fd(), Path::new("skills"), None, &mut skills);
        collect_plugin_skills(
            root_fd.as_fd(),
            config_dir,
            root_canon.as_deref(),
            &mut skills,
        );
        mcps = read_user_mcps(root_fd.as_fd());
    }

    let mut out = Vec::with_capacity(skills.len() + mcps.len() + MODELS.len() + EFFORTS.len());
    for (name, description) in skills {
        out.push(HarnessChoice {
            kind: HarnessChoiceKind::Skill,
            name,
            description,
        });
    }
    for (name, description) in mcps {
        out.push(HarnessChoice {
            kind: HarnessChoiceKind::Mcp,
            name,
            description,
        });
    }
    push_fixed(&mut out);
    out
}

fn collect_skill_dir(
    root: BorrowedFd<'_>,
    rel_dir: &Path,
    prefix: Option<&str>,
    out: &mut BTreeMap<String, String>,
) {
    // Keep the child directory fd only for listing and drop it before leaf opens. Every leaf
    // `SKILL.md` is opened from `root` with its full relative path so `openat2` verifies the whole
    // lookup is beneath `root` at lookup time rather than relative to a pinned child fd.
    let names = {
        let Ok(skills_fd) = open_dir_beneath(root, rel_dir) else {
            return;
        };
        list_dir_names(skills_fd.as_fd())
    };
    for name in names {
        let leaf_rel = rel_dir.join(&name).join("SKILL.md");
        let Some(text) =
            read_regular_beneath(root, &leaf_rel, MAX_SKILL_HEADER_BYTES as u64, false)
        else {
            continue;
        };
        let full_name = match prefix {
            Some(plugin) => format!("{plugin}:{name}"),
            None => name,
        };
        out.entry(full_name)
            .or_insert_with(|| skill_description(&text));
    }
}

fn is_clean_absolute_path(path: &Path) -> bool {
    path.is_absolute()
        && !path
            .components()
            .any(|component| matches!(component, Component::ParentDir))
}

/// Lexically strips the approved config directory prefix from an absolute `installPath`, yielding
/// a non-empty relative path made solely of normal components to open beneath the root fd.
fn relative_under_root<'a>(
    install_path: &'a Path,
    config_dir: &Path,
    root_canon: Option<&Path>,
) -> Option<&'a Path> {
    if !is_clean_absolute_path(install_path) {
        return None;
    }
    let rel = root_canon
        .and_then(|canon| install_path.strip_prefix(canon).ok())
        .or_else(|| install_path.strip_prefix(config_dir).ok())?;
    normal_components(rel).map(|_| rel)
}

fn valid_segment(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('.')
        && !name.contains(['/', '\\', '\0'])
        && !name.chars().any(char::is_control)
}

#[derive(Deserialize)]
struct InstalledPlugins {
    #[serde(default)]
    plugins: BTreeMap<String, PluginEntries>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum PluginEntries {
    List(Vec<PluginEntry>),
    One(PluginEntry),
}

impl PluginEntries {
    fn as_slice(&self) -> &[PluginEntry] {
        match self {
            Self::List(list) => list.as_slice(),
            Self::One(one) => std::slice::from_ref(one),
        }
    }
}

#[derive(Deserialize)]
struct PluginEntry {
    #[serde(default, rename = "installPath")]
    install_path: Option<PathBuf>,
    #[serde(default)]
    scope: Option<String>,
}

fn collect_plugin_skills(
    root: BorrowedFd<'_>,
    config_dir: &Path,
    root_canon: Option<&Path>,
    out: &mut BTreeMap<String, String>,
) {
    let Some(text) = read_regular_beneath(
        root,
        Path::new("plugins/installed_plugins.json"),
        MAX_PLUGINS_JSON_BYTES,
        true,
    ) else {
        return;
    };
    let Ok(installed) = serde_json::from_str::<InstalledPlugins>(&text) else {
        return;
    };
    let mut seen = BTreeSet::new();
    for (key, entries) in installed.plugins {
        let plugin = key.split_once('@').map_or(key.as_str(), |(name, _)| name);
        if !valid_segment(plugin) {
            continue;
        }
        for entry in entries.as_slice() {
            if entry.scope.as_deref().is_some_and(|scope| scope != "user") {
                continue;
            }
            let Some(install_path) = entry.install_path.as_deref() else {
                continue;
            };
            let Some(rel_install) = relative_under_root(install_path, config_dir, root_canon)
            else {
                continue;
            };
            if !seen.insert((plugin.to_owned(), rel_install.to_path_buf())) {
                continue;
            }
            collect_skill_dir(root, &rel_install.join("skills"), Some(plugin), out);
        }
    }
}

/// Streaming top-level parser for `.claude.json` that reads only `mcpServers.<name>.{command,url}`
/// and skips every other field (`env`, `headers`, `args`, `projects`, `oauthAccount`, ...).
struct ClaudeMcpFile {
    servers: BTreeMap<String, String>,
}

impl<'de> Deserialize<'de> for ClaudeMcpFile {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct FileVisitor;
        impl<'de> Visitor<'de> for FileVisitor {
            type Value = ClaudeMcpFile;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a JSON object")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut servers = BTreeMap::new();
                while let Some(key) = map.next_key::<String>()? {
                    if key == "mcpServers" {
                        let parsed: McpServersMap = map.next_value()?;
                        servers = parsed.servers;
                    } else {
                        let _: IgnoredAny = map.next_value()?;
                    }
                }
                Ok(ClaudeMcpFile { servers })
            }
        }
        deserializer.deserialize_map(FileVisitor)
    }
}

struct McpServersMap {
    servers: BTreeMap<String, String>,
}

impl<'de> Deserialize<'de> for McpServersMap {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct MapVisitor;
        impl<'de> Visitor<'de> for MapVisitor {
            type Value = McpServersMap;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a map of MCP servers")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut servers = BTreeMap::new();
                while let Some(name) = map.next_key::<String>()? {
                    let entry: McpServerSummary = map.next_value()?;
                    if valid_segment(&name) {
                        if let Some(description) = entry.description {
                            servers.insert(name, description);
                        }
                    }
                }
                Ok(McpServersMap { servers })
            }

            fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(McpServersMap {
                    servers: BTreeMap::new(),
                })
            }
        }
        deserializer.deserialize_any(MapVisitor)
    }
}

struct McpServerSummary {
    description: Option<String>,
}

impl<'de> Deserialize<'de> for McpServerSummary {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct EntryVisitor;
        impl<'de> Visitor<'de> for EntryVisitor {
            type Value = McpServerSummary;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("an MCP server entry")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut command: Option<String> = None;
                let mut url: Option<String> = None;
                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "command" => {
                            if let Ok(value) = map.next_value::<OptionalString>() {
                                command = value.0;
                            }
                        }
                        "url" => {
                            if let Ok(value) = map.next_value::<OptionalString>() {
                                url = value.0;
                            }
                        }
                        _ => {
                            let _: IgnoredAny = map.next_value()?;
                        }
                    }
                }
                let description = match (
                    command.filter(|s| !s.is_empty()),
                    url.filter(|s| !s.is_empty()),
                ) {
                    (Some(cmd), _) => Some(command_name(&cmd)),
                    (None, Some(u)) => Some(url_origin(&u)),
                    (None, None) => Some(String::new()),
                };
                Ok(McpServerSummary { description })
            }

            fn visit_bool<E: de::Error>(self, _: bool) -> Result<Self::Value, E> {
                Ok(McpServerSummary { description: None })
            }
            fn visit_i64<E: de::Error>(self, _: i64) -> Result<Self::Value, E> {
                Ok(McpServerSummary { description: None })
            }
            fn visit_u64<E: de::Error>(self, _: u64) -> Result<Self::Value, E> {
                Ok(McpServerSummary { description: None })
            }
            fn visit_f64<E: de::Error>(self, _: f64) -> Result<Self::Value, E> {
                Ok(McpServerSummary { description: None })
            }
            fn visit_str<E: de::Error>(self, _: &str) -> Result<Self::Value, E> {
                Ok(McpServerSummary { description: None })
            }
            fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(McpServerSummary { description: None })
            }
            fn visit_seq<A: de::SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(McpServerSummary { description: None })
            }
        }
        deserializer.deserialize_any(EntryVisitor)
    }
}

struct OptionalString(Option<String>);

impl<'de> Deserialize<'de> for OptionalString {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct OptStrVisitor;
        impl<'de> Visitor<'de> for OptStrVisitor {
            type Value = OptionalString;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a string or ignored value")
            }

            fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
                Ok(OptionalString(Some(v.to_owned())))
            }

            fn visit_string<E: de::Error>(self, v: String) -> Result<Self::Value, E> {
                Ok(OptionalString(Some(v)))
            }

            fn visit_bool<E: de::Error>(self, _: bool) -> Result<Self::Value, E> {
                Ok(OptionalString(None))
            }
            fn visit_i64<E: de::Error>(self, _: i64) -> Result<Self::Value, E> {
                Ok(OptionalString(None))
            }
            fn visit_u64<E: de::Error>(self, _: u64) -> Result<Self::Value, E> {
                Ok(OptionalString(None))
            }
            fn visit_f64<E: de::Error>(self, _: f64) -> Result<Self::Value, E> {
                Ok(OptionalString(None))
            }
            fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(OptionalString(None))
            }
            fn visit_seq<A: de::SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(OptionalString(None))
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                Ok(OptionalString(None))
            }
        }
        deserializer.deserialize_any(OptStrVisitor)
    }
}

fn read_user_mcps(root: BorrowedFd<'_>) -> BTreeMap<String, String> {
    let Some(text) =
        read_regular_beneath(root, Path::new(".claude.json"), MAX_CLAUDE_JSON_BYTES, true)
    else {
        return BTreeMap::new();
    };
    serde_json::from_str::<ClaudeMcpFile>(&text)
        .map(|file| file.servers)
        .unwrap_or_default()
}

/// Opens `/` as a directory fd so canonical absolute roots can be opened without following any
/// symlink component.
fn open_slash() -> io::Result<OwnedFd> {
    // SAFETY: "/" is a static NUL-terminated path; O_RDONLY | O_DIRECTORY | O_CLOEXEC opens only a directory.
    let fd = unsafe {
        libc::open(
            c"/".as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: a successful open() returns a fresh descriptor owned solely by us.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// Opens the already-canonicalized config directory once from `/` without following any symlink
/// component (using `openat2` with `RESOLVE_BENEATH | RESOLVE_NO_MAGICLINKS | RESOLVE_NO_SYMLINKS`
/// and `O_DIRECTORY`, falling back on `ENOSYS`/`EPERM` to step-by-step `openat(O_NOFOLLOW | O_DIRECTORY)`).
fn open_root_dir(path: &Path) -> io::Result<OwnedFd> {
    let rel = path
        .strip_prefix("/")
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "root path must be absolute"))?;
    let slash = open_slash()?;
    open_dir_beneath(slash.as_fd(), rel)
}

/// Opens `path` from `/` without following symlinks (together with the caller's path policy, this
/// keeps the root on an approved path). The `(dev, ino)` check starts at `expected_before` (when
/// supplied from the `lstat` taken after the policy check) and compares `fstat(root_fd)` with both
/// `expected_before` and a post-open `lstat` of `path` to guard the open against later swaps.
fn open_root_verified(path: &Path, expected_before: Option<(u64, u64)>) -> io::Result<OwnedFd> {
    open_root_verified_with(path, expected_before, || {})
}

fn open_root_verified_with(
    path: &Path,
    expected_before: Option<(u64, u64)>,
    after_open: impl FnOnce(),
) -> io::Result<OwnedFd> {
    let root_fd = open_root_dir(path)?;
    after_open();
    let opened = fd_dev_ino(root_fd.as_fd())?;
    if let Some(expected) = expected_before {
        if opened != expected {
            return Err(io::Error::other("root directory changed before open"));
        }
    }
    let current = path_dev_ino(path)?;
    if opened != current {
        return Err(io::Error::other("root directory changed after open"));
    }
    Ok(root_fd)
}

fn path_dev_ino(path: &Path) -> io::Result<(u64, u64)> {
    let meta = fs::symlink_metadata(path)?;
    if !meta.file_type().is_dir() {
        return Err(io::Error::other("root path is not a directory"));
    }
    Ok((meta.dev(), meta.ino()))
}

fn fd_dev_ino(fd: BorrowedFd<'_>) -> io::Result<(u64, u64)> {
    // SAFETY: libc::stat is a C POD struct filled by fstat on a valid open fd.
    let mut stat: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: fd is a valid open descriptor and stat points to valid writable storage.
    let rc = unsafe { libc::fstat(fd.as_raw_fd(), &mut stat) };
    if rc < 0 {
        return Err(io::Error::last_os_error());
    }
    if (stat.st_mode & libc::S_IFMT) != libc::S_IFDIR {
        return Err(io::Error::other("root fd is not a directory"));
    }
    #[allow(clippy::unnecessary_cast)]
    Ok((stat.st_dev as u64, stat.st_ino as u64))
}

fn normal_components(rel: &Path) -> Option<Vec<&OsStr>> {
    let mut parts = Vec::new();
    for component in rel.components() {
        match component {
            Component::Normal(part) => parts.push(part),
            _ => return None,
        }
    }
    (!parts.is_empty()).then_some(parts)
}

fn open_dir_beneath(root: BorrowedFd<'_>, rel: &Path) -> io::Result<OwnedFd> {
    open_beneath(root, rel, libc::O_DIRECTORY)
}

fn open_file_beneath(root: BorrowedFd<'_>, rel: &Path) -> io::Result<OwnedFd> {
    open_beneath(root, rel, libc::O_NONBLOCK)
}

/// Opens `rel` beneath `root` without following any symlink (intermediate or leaf).
/// Uses Linux `openat2` with `RESOLVE_BENEATH | RESOLVE_NO_MAGICLINKS | RESOLVE_NO_SYMLINKS`,
/// keeping the entire lookup beneath `root` at lookup time. Falls back on `ENOSYS` (kernels
/// before 5.6) or `EPERM` (container seccomp profiles) to walking each component with
/// `openat(O_NOFOLLOW | O_DIRECTORY)`: the fallback walk forbids links, but cannot prove ancestry
/// across a concurrent directory rename.
fn open_beneath(root: BorrowedFd<'_>, rel: &Path, leaf_flags: i32) -> io::Result<OwnedFd> {
    open_beneath_with(root, rel, leaf_flags, openat2_beneath)
}

fn open_beneath_with(
    root: BorrowedFd<'_>,
    rel: &Path,
    leaf_flags: i32,
    try_openat2: impl FnOnce(BorrowedFd<'_>, &Path, i32) -> io::Result<OwnedFd>,
) -> io::Result<OwnedFd> {
    let parts = normal_components(rel)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "invalid relative path"))?;
    match try_openat2(root, rel, leaf_flags) {
        Ok(fd) => Ok(fd),
        Err(err) if matches!(err.raw_os_error(), Some(libc::ENOSYS | libc::EPERM)) => {
            openat_walk_beneath(root, &parts, leaf_flags)
        }
        Err(err) => Err(err),
    }
}

fn openat2_beneath(root: BorrowedFd<'_>, rel: &Path, leaf_flags: i32) -> io::Result<OwnedFd> {
    let c_path = CString::new(rel.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains NUL"))?;
    // SAFETY: open_how is the kernel's zero-initialized struct of u64 fields.
    let mut how: libc::open_how = unsafe { std::mem::zeroed() };
    how.flags = (libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC | leaf_flags) as u64;
    how.resolve = libc::RESOLVE_BENEATH | libc::RESOLVE_NO_MAGICLINKS | libc::RESOLVE_NO_SYMLINKS;
    // SAFETY: c_path is NUL-terminated and how matches the Linux open_how ABI struct.
    let fd = unsafe {
        libc::syscall(
            libc::SYS_openat2,
            root.as_raw_fd(),
            c_path.as_ptr(),
            &how,
            std::mem::size_of_val(&how),
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: a successful openat2 returns a fresh descriptor owned solely by us.
    Ok(unsafe { OwnedFd::from_raw_fd(fd as RawFd) })
}

fn openat_walk_beneath(
    root: BorrowedFd<'_>,
    parts: &[&OsStr],
    leaf_flags: i32,
) -> io::Result<OwnedFd> {
    let Some((leaf, parents)) = parts.split_last() else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "empty relative path",
        ));
    };
    let mut current: Option<OwnedFd> = None;
    for segment in parents {
        let dir_fd = current.as_ref().map_or(root, OwnedFd::as_fd);
        let next = openat_single(
            dir_fd,
            segment,
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )?;
        current = Some(next);
    }
    let parent_fd = current.as_ref().map_or(root, OwnedFd::as_fd);
    openat_single(
        parent_fd,
        leaf,
        libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC | leaf_flags,
    )
}

fn openat_single(dir: BorrowedFd<'_>, name: &OsStr, flags: i32) -> io::Result<OwnedFd> {
    let c_name = CString::new(name.as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "segment contains NUL"))?;
    // SAFETY: c_name is a NUL-terminated single path component (validated as Component::Normal).
    let fd = unsafe { libc::openat(dir.as_raw_fd(), c_name.as_ptr(), flags) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: a successful openat returns a fresh descriptor owned solely by us.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

struct DirStream(NonNull<libc::DIR>);

impl Drop for DirStream {
    fn drop(&mut self) {
        // SAFETY: self.0 was returned by fdopendir and has not yet been closed.
        unsafe {
            libc::closedir(self.0.as_ptr());
        }
    }
}

/// Lists valid entry names directly from an already-open directory fd using `fdopendir`.
fn list_dir_names(dir: BorrowedFd<'_>) -> Vec<String> {
    // SAFETY: F_DUPFD_CLOEXEC duplicates a valid open directory fd without closing the original.
    let dup = unsafe { libc::fcntl(dir.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 0) };
    if dup < 0 {
        return Vec::new();
    }
    // SAFETY: dup is a fresh owned fd; on fdopendir failure we reclaim and close it.
    let dup_fd = unsafe { OwnedFd::from_raw_fd(dup) };
    let raw = dup_fd.into_raw_fd();
    // SAFETY: raw is an open directory fd whose ownership passes to fdopendir on success.
    let ptr = unsafe { libc::fdopendir(raw) };
    let Some(dirp) = NonNull::new(ptr) else {
        // SAFETY: fdopendir failed, so ownership of raw was not transferred.
        drop(unsafe { OwnedFd::from_raw_fd(raw) });
        return Vec::new();
    };
    let stream = DirStream(dirp);
    let mut names = Vec::new();
    loop {
        // SAFETY: stream.0 is a valid, exclusively owned DIR stream; readdir returns null at EOF/error.
        let entry = unsafe { libc::readdir(stream.0.as_ptr()) };
        if entry.is_null() {
            break;
        }
        // SAFETY: d_name in a non-null dirent from readdir is NUL-terminated.
        let c_name = unsafe { CStr::from_ptr((*entry).d_name.as_ptr()) };
        if let Ok(name) = c_name.to_str() {
            if valid_segment(name) {
                names.push(name.to_owned());
            }
        }
    }
    names
}

/// Opens a regular file strictly beneath `base` with `O_NONBLOCK | O_NOFOLLOW` (no symlinks anywhere
/// along `rel`, no blocking on FIFOs), verifies via `fstat` that the open descriptor is a regular
/// file, and reads at most `limit` bytes.
fn read_regular_beneath(
    base: BorrowedFd<'_>,
    rel: &Path,
    limit: u64,
    reject_oversized: bool,
) -> Option<String> {
    let fd = open_file_beneath(base, rel).ok()?;
    let file = File::from(fd);
    if !file.metadata().ok()?.file_type().is_file() {
        return None;
    }
    let mut buf = Vec::new();
    file.take(limit.saturating_add(1))
        .read_to_end(&mut buf)
        .ok()?;
    let truncated = buf.len() as u64 > limit;
    if truncated {
        if reject_oversized {
            return None;
        }
        buf.truncate(usize::try_from(limit).ok()?);
    }
    let bytes = match String::from_utf8(buf) {
        Ok(s) => return Some(s),
        Err(e) if truncated => e.into_bytes(),
        Err(_) => return None,
    };
    // Drop any incomplete trailing UTF-8 sequence created by the byte cap.
    let mut end = bytes.len();
    for i in end.saturating_sub(3)..end {
        if let Some(tail) = bytes.get(i..end) {
            if let Err(e) = std::str::from_utf8(tail) {
                if e.valid_up_to() == 0 && e.error_len().is_none() {
                    end = i;
                    break;
                }
            }
        }
    }
    std::str::from_utf8(bytes.get(..end)?)
        .ok()
        .map(str::to_owned)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static COUNTER: AtomicU64 = AtomicU64::new(1);

    struct TestDir(PathBuf);

    impl TestDir {
        fn new() -> Self {
            let n = COUNTER.fetch_add(1, Ordering::Relaxed);
            let dir =
                std::env::temp_dir().join(format!("atm-claude-choices-{}-{n}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Self(fs::canonicalize(&dir).unwrap())
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn write_skill(root: &Path, name: &str, body: &str) {
        let dir = root.join(name);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("SKILL.md"), body).unwrap();
    }

    #[test]
    fn discovers_default_skills_plugin_skills_mcps_models_and_efforts_without_secrets() {
        let home = TestDir::new();
        let claude_dir = home.path().join(".claude");
        write_skill(
            &claude_dir.join("skills"),
            "commit-notes",
            "---\nname: commit-notes\ndescription: Draft concise commits\n---\n# Body\n",
        );
        // Folder without SKILL.md and hidden folder are skipped.
        fs::create_dir_all(claude_dir.join("skills/empty")).unwrap();
        write_skill(
            &claude_dir.join("skills"),
            ".hidden",
            "---\ndescription: ignored\n---\n",
        );

        let user_plugin = claude_dir.join("plugins/cache/demo-market/helper/1.0.0");
        write_skill(
            &user_plugin.join("skills"),
            "triage",
            "---\ndescription: >-\n  Triage incoming\n  bug reports\n---\n",
        );
        let project_plugin = claude_dir.join("plugins/cache/demo-market/proj-only/1.0.0");
        write_skill(
            &project_plugin.join("skills"),
            "local-only",
            "---\ndescription: Should not leak across projects\n---\n",
        );
        fs::create_dir_all(claude_dir.join("plugins")).unwrap();
        fs::write(
            claude_dir.join("plugins/installed_plugins.json"),
            serde_json::json!({
                "version": 2,
                "plugins": {
                    "helper@demo-market": [
                        {
                            "scope": "user",
                            "installPath": user_plugin,
                            "version": "1.0.0"
                        }
                    ],
                    "proj-only@demo-market": [
                        {
                            "scope": "project",
                            "projectPath": "/some/other/repo",
                            "installPath": project_plugin,
                            "version": "1.0.0"
                        }
                    ]
                }
            })
            .to_string(),
        )
        .unwrap();

        // Host ~/.claude.json must NOT be read (boxed Claude uses <config_dir>/.claude.json).
        fs::write(
            home.path().join(".claude.json"),
            r#"{"mcpServers":{"host-personal":{"command":"SECRET_HOST_JSON"}}}"#,
        )
        .unwrap();

        fs::write(
            claude_dir.join(".claude.json"),
            serde_json::json!({
                "oauthAccount": {"email": "SECRET_EMAIL"},
                "mcpServers": {
                    "docs": {
                        "type": "http",
                        "url": "https://docs.example.invalid/mcp?token=SECRET_QUERY",
                        "headers": {"Authorization": "Bearer SECRET_HEADER"}
                    },
                    "indexer": {
                        "command": "/home/fixture/.local/bin/demo-indexer --token=SECRET_INLINE",
                        "args": ["--api-key=SECRET_ARG"],
                        "env": {"API_KEY": "SECRET_ENV"}
                    },
                    "with-creds": {
                        "url": "https://user:SECRET_PASS@api.example.invalid/v1"
                    }
                },
                "projects": {
                    "/work/proj": {
                        "mcpServers": {
                            "project-secret-server": {
                                "command": "should-not-appear"
                            }
                        }
                    }
                }
            })
            .to_string(),
        )
        .unwrap();
        // Credentials file must never be read or reflected.
        fs::write(
            claude_dir.join(".credentials.json"),
            r#"{"accessToken":"SECRET_TOKEN"}"#,
        )
        .unwrap();

        let rows = choices(home.path(), None);
        let skills: Vec<_> = rows
            .iter()
            .filter(|r| r.kind == HarnessChoiceKind::Skill)
            .map(|r| (r.name.as_str(), r.description.as_str()))
            .collect();
        assert_eq!(
            skills,
            [
                ("commit-notes", "Draft concise commits"),
                ("helper:triage", "Triage incoming bug reports"),
            ]
        );

        let mcps: Vec<_> = rows
            .iter()
            .filter(|r| r.kind == HarnessChoiceKind::Mcp)
            .map(|r| (r.name.as_str(), r.description.as_str()))
            .collect();
        assert_eq!(
            mcps,
            [
                ("docs", "https://docs.example.invalid/<hidden>"),
                ("indexer", "demo-indexer"),
                ("with-creds", "<hidden>"),
            ]
        );

        let models: Vec<_> = rows
            .iter()
            .filter(|r| r.kind == HarnessChoiceKind::Model)
            .map(|r| r.name.as_str())
            .collect();
        assert_eq!(models, ["fable", "opus", "sonnet", "haiku"]);

        let efforts: Vec<_> = rows
            .iter()
            .filter(|r| r.kind == HarnessChoiceKind::Effort)
            .map(|r| r.name.as_str())
            .collect();
        assert_eq!(efforts, ["low", "medium", "high", "xhigh", "max"]);

        let all_text = format!("{rows:?}");
        for secret in [
            "SECRET_HOST_JSON",
            "SECRET_INLINE",
            "home/fixture",
            "host-personal",
            "SECRET_EMAIL",
            "SECRET_QUERY",
            "SECRET_HEADER",
            "SECRET_ARG",
            "SECRET_ENV",
            "SECRET_PASS",
            "SECRET_TOKEN",
            "project-secret-server",
            "local-only",
        ] {
            assert!(!all_text.contains(secret), "{secret} leaked in {all_text}");
        }

        // fixed_choices returns only models and efforts without touching host files.
        let fixed = fixed_choices();
        assert!(fixed
            .iter()
            .all(|r| matches!(r.kind, HarnessChoiceKind::Model | HarnessChoiceKind::Effort)));
        assert_eq!(fixed.len(), MODELS.len() + EFFORTS.len());
    }

    #[test]
    fn custom_login_dir_reads_its_own_claude_json_and_skills() {
        let home = TestDir::new();
        // Default ~/.claude.json must NOT be read when a custom login dir is configured.
        fs::write(
            home.path().join(".claude.json"),
            r#"{"mcpServers":{"default-only":{"command":"wrong"}}}"#,
        )
        .unwrap();

        let alt = home.path().join(".claude-work");
        write_skill(
            &alt.join("skills"),
            "work-skill",
            "---\ndescription: Work skill\n---\n",
        );
        fs::write(
            alt.join(".claude.json"),
            r#"{"mcpServers":{"work-mcp":{"command":"work-bin"}}}"#,
        )
        .unwrap();

        let rows = choices(home.path(), Some(Path::new("~/.claude-work")));
        let skills: Vec<_> = rows
            .iter()
            .filter(|r| r.kind == HarnessChoiceKind::Skill)
            .map(|r| r.name.as_str())
            .collect();
        assert_eq!(skills, ["work-skill"]);
        let mcps: Vec<_> = rows
            .iter()
            .filter(|r| r.kind == HarnessChoiceKind::Mcp)
            .map(|r| (r.name.as_str(), r.description.as_str()))
            .collect();
        assert_eq!(mcps, [("work-mcp", "work-bin")]);
    }

    #[test]
    fn missing_or_corrupt_files_yield_only_fixed_models_and_efforts() {
        let home = TestDir::new();
        let claude_dir = home.path().join(".claude");
        fs::create_dir_all(claude_dir.join("plugins")).unwrap();
        fs::write(claude_dir.join("plugins/installed_plugins.json"), "{broken").unwrap();
        fs::write(claude_dir.join(".claude.json"), "not json").unwrap();

        let rows = choices(home.path(), None);
        assert!(rows
            .iter()
            .all(|r| matches!(r.kind, HarnessChoiceKind::Model | HarnessChoiceKind::Effort)));
        assert_eq!(rows.len(), MODELS.len() + EFFORTS.len());

        // v1 single-object plugin entries (confined under config_dir) and null mcpServers also load cleanly.
        let v1_plugin = claude_dir.join("plugins/v1-plugin");
        write_skill(
            &v1_plugin.join("skills"),
            "lint",
            "---\ndescription: Run project lints\n---\n",
        );
        fs::write(
            claude_dir.join("plugins/installed_plugins.json"),
            serde_json::json!({
                "version": 1,
                "plugins": {
                    "checker@local": { "installPath": v1_plugin }
                }
            })
            .to_string(),
        )
        .unwrap();
        fs::write(claude_dir.join(".claude.json"), r#"{"mcpServers": null}"#).unwrap();

        let rows = choices(home.path(), None);
        assert!(rows.iter().any(|r| {
            r.kind == HarnessChoiceKind::Skill
                && r.name == "checker:lint"
                && r.description == "Run project lints"
        }));
        assert!(!rows.iter().any(|r| r.kind == HarnessChoiceKind::Mcp));
    }

    #[test]
    fn skips_symlinks_escaping_config_dir_and_symlinked_leaf_files() {
        use std::os::unix::fs::symlink;

        let home = TestDir::new();
        let outside = TestDir::new();
        let claude_dir = home.path().join(".claude");
        fs::create_dir_all(claude_dir.join("skills")).unwrap();
        fs::create_dir_all(claude_dir.join("plugins")).unwrap();

        // Regular skill under config_dir stays discoverable.
        write_skill(
            &claude_dir.join("skills"),
            "regular-skill",
            "---\ndescription: Regular skill\n---\n",
        );

        // Outside skill dir and secret files.
        write_skill(
            outside.path(),
            "secret-skill",
            "---\ndescription: SECRET_OUTSIDE_SKILL\n---\n",
        );
        fs::write(
            outside.path().join("outside-claude.json"),
            r#"{"mcpServers":{"outside-mcp":{"command":"SECRET_OUTSIDE_MCP"}}}"#,
        )
        .unwrap();

        // Symlinked skill dir pointing outside config_dir -> rejected by RESOLVE_NO_SYMLINKS / O_NOFOLLOW.
        symlink(
            outside.path().join("secret-skill"),
            claude_dir.join("skills/escaped-dir"),
        )
        .unwrap();

        // Symlinked skill dir even pointing inside config_dir -> rejected by RESOLVE_NO_SYMLINKS / O_NOFOLLOW.
        write_skill(
            &claude_dir.join("internal-targets"),
            "ok-target",
            "---\ndescription: SECRET_INTERNAL_LINK\n---\n",
        );
        symlink(
            claude_dir.join("internal-targets/ok-target"),
            claude_dir.join("skills/internal-link"),
        )
        .unwrap();

        // Regular dir whose leaf SKILL.md is a symlink -> rejected by O_NOFOLLOW.
        let leaf_dir = claude_dir.join("skills/leaf-link");
        fs::create_dir_all(&leaf_dir).unwrap();
        symlink(
            claude_dir.join("internal-targets/ok-target/SKILL.md"),
            leaf_dir.join("SKILL.md"),
        )
        .unwrap();

        // Symlinked installed_plugins.json and <config_dir>/.claude.json -> rejected by O_NOFOLLOW.
        let legit_plugin = claude_dir.join("plugins/legit");
        write_skill(
            &legit_plugin.join("skills"),
            "ignored-via-link",
            "---\ndescription: SECRET_PLUGIN_LINK\n---\n",
        );
        fs::write(
            outside.path().join("plugins.json"),
            serde_json::json!({
                "version": 1,
                "plugins": { "linked@local": { "installPath": legit_plugin } }
            })
            .to_string(),
        )
        .unwrap();
        symlink(
            outside.path().join("plugins.json"),
            claude_dir.join("plugins/installed_plugins.json"),
        )
        .unwrap();
        symlink(
            outside.path().join("outside-claude.json"),
            claude_dir.join(".claude.json"),
        )
        .unwrap();

        let rows = choices(home.path(), None);
        let skills: Vec<_> = rows
            .iter()
            .filter(|r| r.kind == HarnessChoiceKind::Skill)
            .map(|r| (r.name.as_str(), r.description.as_str()))
            .collect();
        assert_eq!(skills, [("regular-skill", "Regular skill")]);
        assert!(!rows.iter().any(|r| r.kind == HarnessChoiceKind::Mcp));

        let rendered = format!("{rows:?}");
        for secret in [
            "SECRET_OUTSIDE_SKILL",
            "SECRET_OUTSIDE_MCP",
            "SECRET_PLUGIN_LINK",
            "SECRET_INTERNAL_LINK",
            "escaped-dir",
            "internal-link",
            "leaf-link",
        ] {
            assert!(!rendered.contains(secret), "{secret} leaked in {rendered}");
        }

        // Intermediate folders (`skills/` and `plugins/`) themselves symlinked to outside -> zero rows.
        let home_intermediate = TestDir::new();
        let claude_inter = home_intermediate.path().join(".claude");
        fs::create_dir_all(&claude_inter).unwrap();
        let outside_skills = outside.path().join("outside-skills-dir");
        write_skill(
            &outside_skills,
            "sneaky",
            "---\ndescription: SECRET_INTERMEDIATE_SKILLS\n---\n",
        );
        symlink(&outside_skills, claude_inter.join("skills")).unwrap();

        let outside_plugins = outside.path().join("outside-plugins-dir");
        let outside_plug_install = outside_plugins.join("plug");
        write_skill(
            &outside_plug_install.join("skills"),
            "sneaky-plug",
            "---\ndescription: SECRET_INTERMEDIATE_PLUGINS\n---\n",
        );
        fs::write(
            outside_plugins.join("installed_plugins.json"),
            serde_json::json!({
                "version": 1,
                "plugins": {
                    "sneaky@m": { "installPath": claude_inter.join("plugins/plug") }
                }
            })
            .to_string(),
        )
        .unwrap();
        symlink(&outside_plugins, claude_inter.join("plugins")).unwrap();

        let inter_rows = choices(home_intermediate.path(), None);
        assert!(
            !inter_rows
                .iter()
                .any(|r| matches!(r.kind, HarnessChoiceKind::Skill | HarnessChoiceKind::Mcp)),
            "intermediate symlinked folders must yield no rows: {inter_rows:?}"
        );
    }

    #[test]
    fn skips_plugin_install_paths_outside_config_dir_or_with_parent_segments() {
        use std::os::unix::fs::symlink;

        let home = TestDir::new();
        let outside = TestDir::new();
        let claude_dir = home.path().join(".claude");
        let cache = claude_dir.join("plugins/cache");
        fs::create_dir_all(&cache).unwrap();

        // Valid plugin inside config_dir, plus a symlinked skill escaping config_dir.
        let valid_plugin = cache.join("valid-plugin");
        write_skill(
            &valid_plugin.join("skills"),
            "kept",
            "---\ndescription: Safe plugin skill\n---\n",
        );
        write_skill(
            outside.path(),
            "outside-skill",
            "---\ndescription: SECRET_PLUGIN_ESCAPE\n---\n",
        );
        symlink(
            outside.path().join("outside-skill"),
            valid_plugin.join("skills/escape"),
        )
        .unwrap();

        // Outside plugin target.
        let outside_plugin = outside.path().join("outside-plugin");
        write_skill(
            &outside_plugin.join("skills"),
            "bad",
            "---\ndescription: SECRET_OUTSIDE_PLUGIN\n---\n",
        );

        // Symlinked leaf installPath inside plugins/ pointing outside config_dir.
        let symlink_plugin = cache.join("symlink-escape");
        symlink(&outside_plugin, &symlink_plugin).unwrap();

        // Intermediate folder under plugins/cache symlinked to outside: the leaf (`1.0.0`) is a
        // real directory inside the outside tree, only `linked-market` is a symlink.
        let outside_market = outside.path().join("outside-market");
        let outside_nested = outside_market.join("sneaky/1.0.0");
        write_skill(
            &outside_nested.join("skills"),
            "through-link",
            "---\ndescription: SECRET_INTERMEDIATE_INSTALL_PATH\n---\n",
        );
        symlink(&outside_market, cache.join("linked-market")).unwrap();
        let through_symlink_install = cache.join("linked-market/sneaky/1.0.0");

        // Plugin whose own `skills/` subfolder is a symlink pointing outside.
        let linked_skills_plugin = cache.join("linked-skills-plugin");
        fs::create_dir_all(&linked_skills_plugin).unwrap();
        symlink(
            outside_nested.join("skills"),
            linked_skills_plugin.join("skills"),
        )
        .unwrap();

        // Path with `..` staying inside config_dir -> still rejected because `..` is forbidden.
        let dotdot_inside = cache.join("sub/../valid-plugin");
        fs::create_dir_all(cache.join("sub")).unwrap();
        // Path with `..` escaping config_dir.
        let dotdot_outside = cache
            .join("../../..")
            .join(outside_plugin.strip_prefix("/").unwrap_or(&outside_plugin));

        fs::write(
            claude_dir.join("plugins/installed_plugins.json"),
            serde_json::json!({
                "version": 2,
                "plugins": {
                    "valid@m": [{"scope": "user", "installPath": valid_plugin}],
                    "outside@m": [{"scope": "user", "installPath": outside_plugin}],
                    "relative@m": [{"scope": "user", "installPath": "plugins/cache/valid-plugin"}],
                    "dotdot-in@m": [{"scope": "user", "installPath": dotdot_inside}],
                    "dotdot-out@m": [{"scope": "user", "installPath": dotdot_outside}],
                    "symlink@m": [{"scope": "user", "installPath": symlink_plugin}],
                    "inter@m": [{"scope": "user", "installPath": through_symlink_install}],
                    "linked-skills@m": [{"scope": "user", "installPath": linked_skills_plugin}]
                }
            })
            .to_string(),
        )
        .unwrap();

        let rows = choices(home.path(), None);
        let skills: Vec<_> = rows
            .iter()
            .filter(|r| r.kind == HarnessChoiceKind::Skill)
            .map(|r| (r.name.as_str(), r.description.as_str()))
            .collect();
        assert_eq!(skills, [("valid:kept", "Safe plugin skill")]);
    }

    #[test]
    fn fifo_named_skill_md_or_claude_json_does_not_hang() {
        fn make_fifo(path: &Path) {
            let c_path = CString::new(path.as_os_str().as_bytes()).unwrap();
            assert_eq!(
                unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) },
                0,
                "mkfifo {}: {}",
                path.display(),
                std::io::Error::last_os_error()
            );
        }

        let home = TestDir::new();
        let claude_dir = home.path().join(".claude");
        write_skill(
            &claude_dir.join("skills"),
            "good-skill",
            "---\ndescription: Regular skill\n---\n",
        );

        let fifo_skill_dir = claude_dir.join("skills/fifo-skill");
        fs::create_dir_all(&fifo_skill_dir).unwrap();
        make_fifo(&fifo_skill_dir.join("SKILL.md"));

        fs::create_dir_all(claude_dir.join("plugins")).unwrap();
        make_fifo(&claude_dir.join("plugins/installed_plugins.json"));
        make_fifo(&claude_dir.join(".claude.json"));

        // Must complete without blocking on any FIFO and still return the regular skill + fixed lists.
        let rows = choices(home.path(), None);
        let skills: Vec<_> = rows
            .iter()
            .filter(|r| r.kind == HarnessChoiceKind::Skill)
            .map(|r| (r.name.as_str(), r.description.as_str()))
            .collect();
        assert_eq!(skills, [("good-skill", "Regular skill")]);
        assert!(!rows.iter().any(|r| r.kind == HarnessChoiceKind::Mcp));
    }

    #[test]
    fn openat_walk_fallback_rejects_intermediate_and_leaf_symlinks_and_handles_fifos() {
        use std::os::unix::fs::symlink;

        let home = TestDir::new();
        let outside = TestDir::new();
        let claude_dir = home.path().join(".claude");
        write_skill(
            &claude_dir.join("plugins/cache/ok/skills"),
            "safe",
            "---\ndescription: Safe\n---\n",
        );
        write_skill(outside.path(), "outside", "---\ndescription: SECRET\n---\n");
        symlink(outside.path(), claude_dir.join("plugins/linked-dir")).unwrap();
        let leaf_dir = claude_dir.join("skills/leaf-link");
        fs::create_dir_all(&leaf_dir).unwrap();
        symlink(
            outside.path().join("outside/SKILL.md"),
            leaf_dir.join("SKILL.md"),
        )
        .unwrap();
        let fifo_dir = claude_dir.join("skills/fifo");
        fs::create_dir_all(&fifo_dir).unwrap();
        let fifo_path = fifo_dir.join("SKILL.md");
        let c_fifo = CString::new(fifo_path.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) }, 0);

        let root_fd = open_root_dir(&claude_dir).unwrap();

        // Valid nested file succeeds through the openat component walker.
        let ok_parts =
            normal_components(Path::new("plugins/cache/ok/skills/safe/SKILL.md")).unwrap();
        let ok_fd = openat_walk_beneath(root_fd.as_fd(), &ok_parts, libc::O_NONBLOCK).unwrap();
        assert!(File::from(ok_fd).metadata().unwrap().file_type().is_file());

        // Intermediate symlink is refused without following it (Linux returns ENOTDIR or ELOOP for O_DIRECTORY | O_NOFOLLOW).
        let inter_parts =
            normal_components(Path::new("plugins/linked-dir/outside/SKILL.md")).unwrap();
        let err = openat_walk_beneath(root_fd.as_fd(), &inter_parts, libc::O_NONBLOCK).unwrap_err();
        assert!(
            matches!(err.raw_os_error(), Some(libc::ELOOP | libc::ENOTDIR)),
            "expected ELOOP or ENOTDIR, got {err:?}"
        );

        // Leaf symlink is refused with ELOOP.
        let leaf_parts = normal_components(Path::new("skills/leaf-link/SKILL.md")).unwrap();
        let err = openat_walk_beneath(root_fd.as_fd(), &leaf_parts, libc::O_NONBLOCK).unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::ELOOP));

        // FIFO opens nonblocking without hanging and fails the fstat regular-file check.
        let fifo_parts = normal_components(Path::new("skills/fifo/SKILL.md")).unwrap();
        let fifo_fd = openat_walk_beneath(root_fd.as_fd(), &fifo_parts, libc::O_NONBLOCK).unwrap();
        assert!(!File::from(fifo_fd)
            .metadata()
            .unwrap()
            .file_type()
            .is_file());
    }

    #[test]
    fn root_with_symlinked_middle_or_leaf_component_yields_no_installed_rows() {
        use std::os::unix::fs::symlink;

        let home = TestDir::new();
        let real_base = TestDir::new();
        let real_login = real_base.path().join("sub/.claude");
        write_skill(
            &real_login.join("skills"),
            "real-skill",
            "---\ndescription: SECRET_ROOT_SYMLINK\n---\n",
        );
        fs::write(
            real_login.join(".claude.json"),
            r#"{"mcpServers":{"real-mcp":{"command":"/bin/real-bin"}}}"#,
        )
        .unwrap();

        // Symlinked middle component (`mid-link -> real_base/sub`) and symlinked leaf (`leaf-link -> real_login`).
        let mid_link = home.path().join("mid-link");
        symlink(real_base.path().join("sub"), &mid_link).unwrap();
        let leaf_link = home.path().join("leaf-link");
        symlink(&real_login, &leaf_link).unwrap();

        for (host_home, login_dir) in [
            (home.path(), Some(mid_link.join(".claude"))),
            (mid_link.as_path(), None),
            (home.path(), Some(leaf_link)),
        ] {
            let rows = choices(host_home, login_dir.as_deref());
            assert!(
                !rows
                    .iter()
                    .any(|r| matches!(r.kind, HarnessChoiceKind::Skill | HarnessChoiceKind::Mcp)),
                "symlinked root ({host_home:?}, {login_dir:?}) must yield no installed rows: {rows:?}"
            );
            assert_eq!(rows.len(), MODELS.len() + EFFORTS.len());
        }
    }

    #[test]
    fn open_beneath_falls_back_to_openat_walk_on_enosys_and_eperm() {
        use std::os::unix::fs::symlink;

        let home = TestDir::new();
        let outside = TestDir::new();
        let claude_dir = home.path().join(".claude");
        write_skill(
            &claude_dir.join("skills"),
            "ok-skill",
            "---\ndescription: OK\n---\n",
        );
        write_skill(outside.path(), "out", "---\ndescription: SECRET\n---\n");
        symlink(outside.path(), claude_dir.join("skills/escaped")).unwrap();

        let root_fd = open_root_dir(&claude_dir).unwrap();
        for errno in [libc::ENOSYS, libc::EPERM] {
            let ok_fd = open_beneath_with(
                root_fd.as_fd(),
                Path::new("skills/ok-skill/SKILL.md"),
                libc::O_NONBLOCK,
                |_, _, _| Err(io::Error::from_raw_os_error(errno)),
            )
            .unwrap();
            assert!(File::from(ok_fd).metadata().unwrap().file_type().is_file());

            let err = open_beneath_with(
                root_fd.as_fd(),
                Path::new("skills/escaped/out/SKILL.md"),
                libc::O_NONBLOCK,
                |_, _, _| Err(io::Error::from_raw_os_error(errno)),
            )
            .unwrap_err();
            assert!(
                matches!(err.raw_os_error(), Some(libc::ELOOP | libc::ENOTDIR)),
                "errno {errno}: expected ELOOP or ENOTDIR, got {err:?}"
            );
        }

        // Non-ENOSYS/EPERM errors from openat2 are propagated without falling back.
        let err = open_beneath_with(
            root_fd.as_fd(),
            Path::new("skills/ok-skill/SKILL.md"),
            libc::O_NONBLOCK,
            |_, _, _| Err(io::Error::from_raw_os_error(libc::ELOOP)),
        )
        .unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::ELOOP));
    }

    #[test]
    fn root_dev_ino_mismatch_before_or_after_open_yields_no_installed_rows() {
        let base = TestDir::new();
        let dir_a = base.path().join("login-a");
        let dir_b = base.path().join("login-b");
        write_skill(
            &dir_a.join("skills"),
            "skill-a",
            "---\ndescription: A\n---\n",
        );
        write_skill(
            &dir_b.join("skills"),
            "skill-b",
            "---\ndescription: B\n---\n",
        );

        let id_a = path_dev_ino(&dir_a).unwrap();
        let id_b = path_dev_ino(&dir_b).unwrap();
        assert_ne!(id_a, id_b);

        // Matching (dev, ino) discovers installed rows normally.
        let ok = choices_checked(&dir_a, id_a);
        assert!(ok
            .iter()
            .any(|r| r.kind == HarnessChoiceKind::Skill && r.name == "skill-a"));

        // Mismatch captured before open (another real dir was renamed into the checked path):
        // yields zero installed rows, fixed models/efforts only.
        let mismatched = choices_checked(&dir_a, id_b);
        assert!(
            !mismatched
                .iter()
                .any(|r| matches!(r.kind, HarnessChoiceKind::Skill | HarnessChoiceKind::Mcp)),
            "dev+ino mismatch before open must yield no installed rows: {mismatched:?}"
        );
        assert_eq!(mismatched.len(), MODELS.len() + EFFORTS.len());

        // Mismatch from a rename right after open (fstat vs post-open lstat): rejected cleanly.
        let slot = base.path().join("slot");
        let parked = base.path().join("parked");
        let replacement = base.path().join("replacement");
        fs::create_dir_all(&slot).unwrap();
        fs::create_dir_all(&replacement).unwrap();
        let slot_id = path_dev_ino(&slot).unwrap();
        let err = open_root_verified_with(&slot, Some(slot_id), || {
            fs::rename(&slot, &parked).unwrap();
            fs::rename(&replacement, &slot).unwrap();
        })
        .unwrap_err();
        assert!(err.to_string().contains("changed after open"), "{err}");
    }
}
