//! `[federation]` in `config.toml` and the peers' key files, read once when the daemon starts.
//!
//! ```toml
//! [federation]
//! name = "north"                  # this install's name
//! listen = "127.0.0.1:7411"       # one address and port; no host names
//!
//! [[federation.peer]]
//! name = "south"
//! address = "127.0.0.1:7412"      # where the peer listens, and the only address it may call from
//! reach = "all"                   # or a list of local agent names; the line must be there
//! ```
//!
//! A section that is refused turns federation off and never stops the daemon. A peer whose key file cannot
//! be used is left out, and the others stay.

use super::handshake::PairKey;
use atm_core::id::ValidId;
use atm_core::paths::Paths;
use base64::{engine::general_purpose::STANDARD, Engine as _};
use serde::Deserialize;
use std::fs::OpenOptions;
use std::io::{self, Read};
use std::net::{IpAddr, SocketAddr};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;

/// More than a key file ever holds: 32 bytes in base64 are 44 characters.
const KEY_FILE_MAX: u64 = 1024;

/// This install's name and door, and its peers.
pub(super) struct Federation {
    pub name: ValidId,
    pub listen: SocketAddr,
    /// The peers whose keys could be used. To the door and to the connector these are all there are.
    pub peers: Vec<Peer>,
    /// The peers whose key files could not be used: never called, and unknown to the door.
    pub off: Vec<OffPeer>,
}

/// A peer of the settings that is off.
pub(super) struct OffPeer {
    pub name: ValidId,
    pub reach: Reach,
    /// Why, for `atm list`: a fixed text about the key file, with nothing of the file in it.
    pub reason: String,
}

/// A paired daemon.
pub(super) struct Peer {
    pub name: ValidId,
    /// Where it listens, and the only address it may call from.
    pub address: SocketAddr,
    pub reach: Reach,
    pub key: PairKey,
    /// If set, only a device owned by this tailnet login may call under this key.
    pub login: Option<String>,
}

/// The local agents a peer may see.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Reach {
    All,
    Agents(Vec<ValidId>),
}

impl Reach {
    pub(super) fn names(&self, agent: &str) -> bool {
        match self {
            Reach::All => true,
            Reach::Agents(agents) => agents.iter().any(|name| name.as_str() == agent),
        }
    }
}

impl<'de> Deserialize<'de> for Reach {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged, expecting = "reach must be \"all\" or a list of agent names")]
        enum Line {
            Word(String),
            Agents(Vec<ValidId>),
        }
        match Line::deserialize(deserializer)? {
            Line::Word(word) if word == "all" => Ok(Reach::All),
            Line::Word(_) => Err(serde::de::Error::custom(
                "reach must be \"all\" or a list of agent names",
            )),
            Line::Agents(agents) => Ok(Reach::Agents(agents)),
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Section {
    name: ValidId,
    listen: SocketAddr,
    #[serde(default)]
    peer: Vec<PeerSection>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PeerSection {
    name: ValidId,
    address: SocketAddr,
    reach: Reach,
    #[serde(default)]
    login: Option<String>,
}

/// Why a section is refused. `shown` is for `atm list`: one of a few fixed texts, with nothing of the file in
/// it. `detail` is for the daemon's own log, and may quote the file.
#[derive(Debug)]
pub(super) struct Refused {
    pub shown: &'static str,
    pub detail: String,
}

fn refused(shown: &'static str, detail: impl Into<String>) -> Refused {
    Refused {
        shown,
        detail: detail.into(),
    }
}

/// What `ip` is when it is not the address of one machine: every address, a group's, a whole network's, or
/// one of the ranges no machine is given (0.0.0.0/8 and 240.0.0.0/4). The door listens on one address and a
/// peer is one machine; none of these can be either.
fn not_one_machine(ip: IpAddr) -> Option<&'static str> {
    let ip = ip.to_canonical();
    if ip.is_unspecified() {
        Some("every address")
    } else if ip.is_multicast() {
        Some("a multicast address")
    } else if matches!(ip, IpAddr::V4(v4) if v4.is_broadcast()) {
        Some("the broadcast address")
    } else if matches!(ip, IpAddr::V4(v4) if matches!(v4.octets(), [0 | 240..=255, ..])) {
        Some("an address no machine has")
    } else {
        None
    }
}

/// The kind of mistake in a section that does not read as one, in a text picked here: the owner reads
/// `atm list`, not the log. The parser's own words, `said`, can quote the file, and stay in the log.
fn mistake(said: &str) -> &'static str {
    let kinds = [
        (
            "unknown field",
            "it has a line that is not a federation setting",
        ),
        ("missing field `name`", "a name line is missing"),
        ("missing field `listen`", "the listen line is missing"),
        (
            "missing field `address`",
            "a peer's address line is missing",
        ),
        ("missing field `reach`", "a peer's reach line is missing"),
        (
            "reach must be",
            "a reach line must be \"all\" or a list of agent names",
        ),
        (
            "invalid socket address",
            "listen and address must each be an IP address and a port",
        ),
    ];
    (kinds.iter())
        .find(|(start, _)| said.starts_with(start))
        .map_or("a line's value is not what it must be", |(_, kind)| kind)
}

/// Reads the section and the key files. `Ok(None)`: there is no section. `Err`: the section is refused, and
/// says why. `note` is told, for the log, of each peer that is off for its key file.
pub(super) fn read(
    paths: &Paths,
    mut note: impl FnMut(String),
) -> Result<Option<Federation>, Refused> {
    let config = paths.config();
    let text = match std::fs::read_to_string(&config) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(refused(
                "the settings file cannot be read",
                format!("cannot read {}: {error}", config.display()),
            ))
        }
    };
    let file: toml::Table = match toml::from_str(&text) {
        Ok(file) => file,
        // A file that is not TOML has no section anyone can see. Without the word in it, it never had one.
        Err(_) if !text.contains("federation") => return Ok(None),
        Err(error) => {
            return Err(refused(
                "the settings file is not valid TOML",
                format!("{}: {error}", config.display()),
            ))
        }
    };
    let Some(section) = file.get("federation") else {
        return Ok(None);
    };
    let section: Section = section
        .clone()
        .try_into()
        .map_err(|error: toml::de::Error| {
            refused(
                mistake(error.message()),
                format!("{}: [federation]: {error}", config.display()),
            )
        })?;
    // An address is one address: the door listens on exactly it, and a peer is called at exactly it.
    if let Some(what) = not_one_machine(section.listen.ip()) {
        return Err(refused(
            "listen must be one address",
            format!("listen is {}, which is {what}; name one", section.listen),
        ));
    }
    let mut names: Vec<&ValidId> = Vec::new();
    for peer in &section.peer {
        if not_one_machine(peer.address.ip()).is_some() {
            return Err(refused(
                "a peer's address must be one address",
                format!(
                    "the address of peer '{}' is {}, which is no address to call",
                    peer.name, peer.address
                ),
            ));
        }
        if peer.name == section.name {
            return Err(refused(
                "a peer has this install's own name",
                format!("peer '{}' has this install's own name", peer.name),
            ));
        }
        if names.contains(&&peer.name) {
            return Err(refused(
                "two peers have one name",
                format!("two peers are named '{}'", peer.name),
            ));
        }
        if peer
            .login
            .as_ref()
            .is_some_and(|login| login.is_empty() || login.chars().any(char::is_whitespace))
        {
            return Err(refused(
                "a peer's login must not be empty or contain whitespace",
                format!(
                    "peer '{}': login must not be empty or contain whitespace",
                    peer.name
                ),
            ));
        }
        names.push(&peer.name);
    }
    let mut peers: Vec<Peer> = Vec::new();
    let mut off: Vec<OffPeer> = Vec::new();
    let mut marks: Vec<[u8; 32]> = Vec::new();
    for peer in section.peer {
        let path = paths.peer_key(&peer.name);
        let key = match load_key(&path) {
            Ok(key) => key,
            Err(why) => {
                note(format!(
                    "peer '{}' is off: its key file {} {why}",
                    peer.name,
                    path.display()
                ));
                off.push(OffPeer {
                    name: peer.name,
                    reach: peer.reach,
                    reason: format!("its key file {why}"),
                });
                continue;
            }
        };
        let mark = key
            .mark()
            .map_err(|error| refused("a key could not be checked", error.to_string()))?;
        if let Some(other) = marks
            .iter()
            .position(|known| *known == mark)
            .and_then(|at| peers.get(at))
        {
            return Err(refused(
                "two peers share one key",
                format!(
                    "peers '{}' and '{}' share one key; every pair has its own",
                    other.name, peer.name
                ),
            ));
        }
        marks.push(mark);
        peers.push(Peer {
            name: peer.name,
            address: peer.address,
            reach: peer.reach,
            key,
            login: peer.login,
        });
    }
    Ok(Some(Federation {
        name: section.name,
        listen: section.listen,
        peers,
        off,
    }))
}

/// The key in `path`: a regular file of the daemon's login that nobody else can read, holding 32 bytes in
/// base64. The error ends the sentence "its key file ...", and never holds a byte of the file or its path.
fn load_key(path: &Path) -> Result<PairKey, String> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .map_err(|error| match error.kind() {
            io::ErrorKind::NotFound => "is missing".to_owned(),
            _ => format!("cannot be opened ({error})"),
        })?;
    let metadata = file
        .metadata()
        .map_err(|error| format!("cannot be checked ({error})"))?;
    if !metadata.is_file() {
        return Err("is not a regular file".to_owned());
    }
    // SAFETY: getuid has no arguments and cannot fail.
    if metadata.uid() != unsafe { libc::getuid() } {
        return Err("is not owned by the daemon's login".to_owned());
    }
    let mode = metadata.mode() & 0o7777;
    if mode & 0o077 != 0 {
        return Err(format!("has mode {mode:04o}; it must be 0600"));
    }
    let mut text = String::new();
    file.take(KEY_FILE_MAX)
        .read_to_string(&mut text)
        .map_err(|_| "cannot be read as text".to_owned())?;
    // One newline at the end is how a file is written by hand. Nothing else is taken off.
    let bytes = STANDARD
        .decode(text.strip_suffix('\n').unwrap_or(&text))
        .map_err(|_| "is not base64".to_owned())?;
    let length = bytes.len();
    let key: [u8; 32] = bytes
        .try_into()
        .map_err(|_| format!("holds {length} bytes; a key is 32"))?;
    Ok(PairKey::new(key))
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    /// A state folder with this `config.toml`.
    pub(in super::super) fn home(config: &str) -> (tempfile::TempDir, Paths) {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::at(dir.path());
        fs::write(paths.config(), config).unwrap();
        (dir, paths)
    }

    /// Writes the key file of `peer`: `fill` 32 times, mode 0600.
    pub(in super::super) fn key(paths: &Paths, peer: &str, fill: u8) {
        key_file(paths, peer, &STANDARD.encode([fill; 32]), 0o600);
    }

    fn key_file(paths: &Paths, peer: &str, text: &str, mode: u32) {
        let path = paths.peer_key(&peer.parse().unwrap());
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, text).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
    }

    fn peer(name: &str, port: u16) -> String {
        format!(
            "[[federation.peer]]\nname = \"{name}\"\naddress = \"127.0.0.1:{port}\"\nreach = \"all\"\n"
        )
    }

    const NORTH: &str = "[federation]\nname = \"north\"\nlisten = \"127.0.0.1:7411\"\n";

    fn refused(config: &str, keys: &[(&str, u8)]) -> String {
        let (_dir, paths) = home(config);
        for (name, fill) in keys {
            key(&paths, name, *fill);
        }
        read(&paths, |note| panic!("{note}")).err().unwrap().detail
    }

    /// What `atm list` is given for a refused section.
    fn shown(config: &str, keys: &[(&str, u8)]) -> &'static str {
        let (_dir, paths) = home(config);
        for (name, fill) in keys {
            key(&paths, name, *fill);
        }
        read(&paths, |note| panic!("{note}")).err().unwrap().shown
    }

    #[test]
    fn a_file_with_no_federation_section_is_no_federation() {
        for config in ["", "[[channel]]\nname = 'relay'\ncommand = '/bin/true'\n"] {
            let (_dir, paths) = home(config);
            assert!(read(&paths, |note| panic!("{note}")).unwrap().is_none());
        }
        // And no file at all.
        let dir = tempfile::tempdir().unwrap();
        assert!(read(&Paths::at(dir.path()), |note| panic!("{note}"))
            .unwrap()
            .is_none());
    }

    #[test]
    fn a_configured_peer_login_must_be_nonempty_and_have_no_whitespace() {
        for login in [
            "''",
            "' ada@example.org'",
            "'ada @example.org'",
            "\"ada\\texample.org\"",
        ] {
            let config = format!("{NORTH}\n{}\nlogin = {login}\n", peer("south", 7412));
            let (_dir, paths) = home(&config);
            let refusal = read(&paths, |_| {}).err().unwrap();
            assert_eq!(
                refusal.shown,
                "a peer's login must not be empty or contain whitespace"
            );
            assert!(!refusal.detail.contains("example.org"), "{refusal:?}");
        }
    }

    #[test]
    fn the_section_names_this_install_its_door_and_its_peers() {
        let config = format!(
            "{NORTH}\n{}\n[[federation.peer]]\nname = \"east\"\naddress = \"127.0.0.1:7413\"\n\
             reach = [\"builder\", \"reviewer\"]\nlogin = \"ada@example.org\"\n",
            peer("south", 7412)
        );
        let (_dir, paths) = home(&config);
        key(&paths, "south", 1);
        key(&paths, "east", 2);
        let mut notes = Vec::new();
        let federation = read(&paths, |note| notes.push(note)).unwrap().unwrap();
        assert!(notes.is_empty());
        assert_eq!(federation.name, "north");
        assert_eq!(federation.listen, "127.0.0.1:7411".parse().unwrap());
        let [south, east] = federation.peers.as_slice() else {
            panic!("not two peers");
        };
        assert_eq!(south.name, "south");
        assert_eq!(south.address, "127.0.0.1:7412".parse().unwrap());
        assert_eq!(south.reach, Reach::All);
        assert!(south.login.is_none());
        assert_eq!(east.login.as_deref(), Some("ada@example.org"));
        assert!(south.reach.names("anyone"));
        assert_eq!(east.name, "east");
        assert!(east.reach.names("builder") && east.reach.names("reviewer"));
        assert!(!east.reach.names("planner") && !east.reach.names("all"));
    }

    #[test]
    fn the_word_all_is_every_agent_and_the_list_with_all_in_it_is_an_agent_named_all() {
        let reach = |line: &str| {
            let config = format!(
                "{NORTH}\n[[federation.peer]]\nname = \"south\"\naddress = \"127.0.0.1:7412\"\n\
                 reach = {line}\n"
            );
            let (_dir, paths) = home(&config);
            key(&paths, "south", 1);
            let mut federation = read(&paths, |note| panic!("{note}")).unwrap().unwrap();
            federation.peers.remove(0).reach
        };
        assert_eq!(reach("\"all\""), Reach::All);
        let named = reach("[\"all\"]");
        assert_eq!(named, Reach::Agents(vec!["all".parse().unwrap()]));
        assert!(named.names("all") && !named.names("builder"));
        let nobody = reach("[]");
        assert!(!nobody.names("all") && !nobody.names("builder"));
    }

    #[test]
    fn a_peer_with_the_installs_own_name_is_refused() {
        let config = format!("{NORTH}\n{}", peer("north", 7412));
        assert_eq!(
            refused(&config, &[("north", 1)]),
            "peer 'north' has this install's own name"
        );
    }

    #[test]
    fn two_peers_with_one_name_are_refused() {
        let config = format!("{NORTH}\n{}\n{}", peer("south", 7412), peer("south", 7413));
        assert_eq!(
            refused(&config, &[("south", 1)]),
            "two peers are named 'south'"
        );
    }

    #[test]
    fn two_peers_with_one_key_are_refused() {
        let config = format!("{NORTH}\n{}\n{}", peer("south", 7412), peer("east", 7413));
        assert_eq!(
            refused(&config, &[("south", 1), ("east", 1)]),
            "peers 'south' and 'east' share one key; every pair has its own"
        );
    }

    #[test]
    fn what_atm_list_is_told_of_a_refused_section_is_a_fixed_text_with_nothing_of_the_file() {
        let south = peer("south", 7412);
        let east = peer("east", 7413);
        for (config, keys, said) in [
            (
                format!("{NORTH}hunter2 = \"hunter2\"\n"),
                vec![],
                "it has a line that is not a federation setting",
            ),
            (
                format!("{NORTH}\n{south}hunter2 = 1\n"),
                vec![("south", 1)],
                "it has a line that is not a federation setting",
            ),
            (
                "[federation]\nname = \"hunter2 x\"\nlisten = \"127.0.0.1:7411\"\n".to_owned(),
                vec![],
                "a line's value is not what it must be",
            ),
            (
                "[federation]\nname = 7\nlisten = \"127.0.0.1:7411\"\n".to_owned(),
                vec![],
                "a line's value is not what it must be",
            ),
            (
                "[federation]\nlisten = \"127.0.0.1:7411\"\n".to_owned(),
                vec![],
                "a name line is missing",
            ),
            (
                "[federation]\nname = \"north\"\n".to_owned(),
                vec![],
                "the listen line is missing",
            ),
            (
                "[federation]\nname = \"north\"\nlisten = \"hunter2.example:7411\"\n".to_owned(),
                vec![],
                "listen and address must each be an IP address and a port",
            ),
            (
                format!("{NORTH}\n[[federation.peer]]\nname = \"south\"\nreach = \"all\"\n"),
                vec![],
                "a peer's address line is missing",
            ),
            (
                format!(
                    "{NORTH}\n[[federation.peer]]\nname = \"south\"\naddress = \"127.0.0.1:7412\"\n"
                ),
                vec![],
                "a peer's reach line is missing",
            ),
            (
                format!("{NORTH}\n{}", south.replace("\"all\"", "\"hunter2\"")),
                vec![],
                "a reach line must be \"all\" or a list of agent names",
            ),
            (
                format!("{NORTH}\n{}", south.replace("\"all\"", "[\"hunter2 x\"]")),
                vec![],
                "a reach line must be \"all\" or a list of agent names",
            ),
            (
                "[federation]\nname = \"hunter2\"\nlisten = \"127.0.0.1:7411\"\n[".to_owned(),
                vec![],
                "the settings file is not valid TOML",
            ),
            (
                format!("{NORTH}\n{}", peer("north", 7412)),
                vec![("north", 1)],
                "a peer has this install's own name",
            ),
            (
                format!("{NORTH}\n{south}\n{south}"),
                vec![("south", 1)],
                "two peers have one name",
            ),
            (
                format!("{NORTH}\n{south}\n{east}"),
                vec![("south", 1), ("east", 1)],
                "two peers share one key",
            ),
            (
                "[federation]\nname = \"north\"\nlisten = \"0.0.0.0:7411\"\n".to_owned(),
                vec![],
                "listen must be one address",
            ),
            (
                format!(
                    "{NORTH}\n[[federation.peer]]\nname = \"south\"\naddress = \"[::]:7412\"\n\
                     reach = \"all\"\n"
                ),
                vec![("south", 1)],
                "a peer's address must be one address",
            ),
        ] {
            let text = shown(&config, &keys);
            assert_eq!(text, said, "{config}");
            assert!(!text.contains("hunter2"));
        }
    }

    #[test]
    fn a_file_that_is_not_toml_and_never_names_the_section_is_no_federation() {
        let (_dir, paths) = home("[[channel]\nname = 'relay'\n");
        assert!(read(&paths, |note| panic!("{note}")).unwrap().is_none());
    }

    #[test]
    fn a_section_that_does_not_parse_is_refused() {
        let south = peer("south", 7412);
        for (config, said) in [
            (format!("{NORTH}extra = 1\n"), "unknown field `extra`"),
            (format!("{NORTH}\n{south}extra = 1\n"), "unknown field `extra`"),
            ("[federation]\nlisten = \"127.0.0.1:7411\"\n".to_owned(), "missing field `name`"),
            ("[federation]\nname = \"north\"\n".to_owned(), "missing field `listen`"),
            (
                "[federation]\nname = \"north\"\nlisten = \"north.example:7411\"\n".to_owned(),
                "invalid socket address",
            ),
            (
                "[federation]\nname = \"north\"\nlisten = \"127.0.0.1\"\n".to_owned(),
                "invalid socket address",
            ),
            (
                "[federation]\nname = \"no rth\"\nlisten = \"127.0.0.1:7411\"\n".to_owned(),
                "invalid id",
            ),
            (
                format!("{NORTH}\n[[federation.peer]]\nname = \"south\"\naddress = \"127.0.0.1:7412\"\n"),
                "missing field `reach`",
            ),
            (
                format!(
                    "{NORTH}\n[[federation.peer]]\nname = \"south\"\naddress = \"127.0.0.1:7412\"\n\
                     reach = \"some\"\n"
                ),
                "reach must be \"all\" or a list of agent names",
            ),
            (
                format!(
                    "{NORTH}\n[[federation.peer]]\nname = \"south\"\naddress = \"127.0.0.1:7412\"\n\
                     reach = 3\n"
                ),
                "reach must be \"all\" or a list of agent names",
            ),
            (
                format!(
                    "{NORTH}\n[[federation.peer]]\nname = \"south\"\naddress = \"127.0.0.1:7412\"\n\
                     reach = [\"builder\", \"not a name\"]\n"
                ),
                "reach must be \"all\" or a list of agent names",
            ),
            (
                "[federation]\nname = \"north\"\nlisten = \"0.0.0.0:7411\"\n".to_owned(),
                "listen is 0.0.0.0:7411, which is every address; name one",
            ),
            (
                "[federation]\nname = \"north\"\nlisten = \"[::]:7411\"\n".to_owned(),
                "listen is [::]:7411, which is every address; name one",
            ),
            (
                "[federation]\nname = \"north\"\nlisten = \"[::ffff:0.0.0.0]:7411\"\n".to_owned(),
                "which is every address; name one",
            ),
            (
                "[federation]\nname = \"north\"\nlisten = \"224.0.0.1:7411\"\n".to_owned(),
                "listen is 224.0.0.1:7411, which is a multicast address; name one",
            ),
            (
                "[federation]\nname = \"north\"\nlisten = \"[ff02::1]:7411\"\n".to_owned(),
                "listen is [ff02::1]:7411, which is a multicast address; name one",
            ),
            (
                "[federation]\nname = \"north\"\nlisten = \"255.255.255.255:7411\"\n".to_owned(),
                "listen is 255.255.255.255:7411, which is the broadcast address; name one",
            ),
            (
                "[federation]\nname = \"north\"\nlisten = \"0.1.2.3:7411\"\n".to_owned(),
                "listen is 0.1.2.3:7411, which is an address no machine has; name one",
            ),
            (
                "[federation]\nname = \"north\"\nlisten = \"240.0.0.1:7411\"\n".to_owned(),
                "listen is 240.0.0.1:7411, which is an address no machine has; name one",
            ),
            (
                "[federation]\nname = \"north\"\nlisten = \"[::ffff:255.0.0.1]:7411\"\n".to_owned(),
                "which is an address no machine has; name one",
            ),
            (
                format!("{NORTH}\n{}", peer("south", 7412).replace("127.0.0.1", "0.0.0.7")),
                "the address of peer 'south' is 0.0.0.7:7412, which is no address to call",
            ),
            (
                format!("{NORTH}\n{}", peer("south", 7412).replace("127.0.0.1", "254.9.9.9")),
                "the address of peer 'south' is 254.9.9.9:7412, which is no address to call",
            ),
            (
                format!("{NORTH}\n{}", peer("south", 7412).replace("127.0.0.1", "239.1.2.3")),
                "the address of peer 'south' is 239.1.2.3:7412, which is no address to call",
            ),
            (
                format!("{NORTH}\n{}", peer("south", 7412).replace("127.0.0.1", "[ff05::2]")),
                "the address of peer 'south' is [ff05::2]:7412, which is no address to call",
            ),
            (
                format!("{NORTH}\n{}", peer("south", 7412).replace("127.0.0.1", "255.255.255.255")),
                "the address of peer 'south' is 255.255.255.255:7412, which is no address to call",
            ),
            (
                format!(
                    "{NORTH}\n[[federation.peer]]\nname = \"south\"\naddress = \"0.0.0.0:7412\"\n\
                     reach = \"all\"\n"
                ),
                "the address of peer 'south' is 0.0.0.0:7412, which is no address to call",
            ),
            (
                format!(
                    "{NORTH}\n[[federation.peer]]\nname = \"south\"\naddress = \"south.example:7412\"\n\
                     reach = \"all\"\n"
                ),
                "invalid socket address",
            ),
        ] {
            let error = refused(&config, &[("south", 1)]);
            assert!(error.contains(said), "{config}\n{error}");
        }
    }

    /// Writes, or does not write, the key file of `south`.
    type Write = Box<dyn FnOnce(&Paths)>;

    /// The peers that are left with this key file for `south`, and what was noted.
    fn with_key_file(write: impl FnOnce(&Paths)) -> (Vec<String>, Vec<String>) {
        let config = format!("{NORTH}\n{}\n{}", peer("south", 7412), peer("east", 7413));
        let (_dir, paths) = home(&config);
        key(&paths, "east", 2);
        write(&paths);
        let mut notes = Vec::new();
        let federation = read(&paths, |note| notes.push(note)).unwrap().unwrap();
        let left = federation
            .peers
            .iter()
            .map(|peer| peer.name.to_string())
            .collect();
        // Every peer that is off has a note, and the reason `atm list` shows is the note without the path.
        assert_eq!(federation.off.len(), notes.len());
        for (off, note) in federation.off.iter().zip(&notes) {
            let why = off.reason.strip_prefix("its key file ").unwrap();
            assert!(note.starts_with(&format!("peer '{}' is off: its key file /", off.name)));
            assert!(note.ends_with(why), "{note} / {why}");
            assert!(!off.reason.contains('/'), "{}", off.reason);
        }
        (left, notes)
    }

    #[test]
    fn a_peer_whose_key_file_cannot_be_used_is_left_out_and_the_others_stay() {
        let (left, notes) = with_key_file(|paths| key(paths, "south", 1));
        assert_eq!(
            (left.as_slice(), notes.len()),
            (&["south".to_owned(), "east".to_owned()][..], 0)
        );

        let text = STANDARD.encode([1; 32]);
        let cases: [(Write, &str); 8] = [
            (Box::new(|_| ()), "is missing"),
            (
                Box::new(|paths| key_file(paths, "south", &STANDARD.encode([1; 32]), 0o644)),
                "has mode 0644; it must be 0600",
            ),
            (
                Box::new(|paths| key_file(paths, "south", &STANDARD.encode([1; 32]), 0o640)),
                "has mode 0640; it must be 0600",
            ),
            (
                Box::new(|paths| key_file(paths, "south", &STANDARD.encode([1; 31]), 0o600)),
                "holds 31 bytes; a key is 32",
            ),
            (
                Box::new(|paths| key_file(paths, "south", &STANDARD.encode([1; 33]), 0o600)),
                "holds 33 bytes; a key is 32",
            ),
            (
                Box::new(|paths| key_file(paths, "south", "", 0o600)),
                "holds 0 bytes; a key is 32",
            ),
            (
                Box::new(|paths| key_file(paths, "south", "not a key", 0o600)),
                "is not base64",
            ),
            (
                Box::new(|paths| {
                    let real = paths.root.join("elsewhere");
                    fs::write(&real, STANDARD.encode([1; 32])).unwrap();
                    fs::set_permissions(&real, fs::Permissions::from_mode(0o600)).unwrap();
                    let link = paths.peer_key(&"south".parse().unwrap());
                    fs::create_dir_all(link.parent().unwrap()).unwrap();
                    std::os::unix::fs::symlink(&real, link).unwrap();
                }),
                "cannot be opened",
            ),
        ];
        for (write, said) in cases {
            let (left, notes) = with_key_file(write);
            assert_eq!(left, ["east"], "{said}");
            let [note] = notes.as_slice() else {
                panic!("{said}: {notes:?}");
            };
            assert!(
                note.starts_with("peer 'south' is off: its key file ") && note.contains(said),
                "{note}"
            );
            // The note never holds the key.
            assert!(!note.contains(&text), "{note}");
        }
    }

    #[test]
    fn a_key_file_may_end_with_one_newline_and_nothing_else() {
        let key = STANDARD.encode([1; 32]);
        let (left, notes) =
            with_key_file(|paths| key_file(paths, "south", &format!("{key}\n"), 0o600));
        assert_eq!((left.len(), notes.len()), (2, 0));
        for text in [format!("{key}\n\n"), format!("{key} \n"), format!(" {key}")] {
            let (left, notes) = with_key_file(|paths| key_file(paths, "south", &text, 0o600));
            assert_eq!(left, ["east"], "{text:?}");
            assert!(notes[0].contains("is not base64"), "{notes:?}");
        }
    }

    #[test]
    fn the_addresses_of_one_machine_are_taken_and_the_ranges_no_machine_has_are_not() {
        let what = |ip: &str| not_one_machine(ip.parse().unwrap());
        for ip in [
            "127.0.0.1",
            "1.0.0.0",
            "10.0.0.1",
            "100.64.0.1",
            "223.255.255.255",
            "239.255.255.254",
            "::1",
            "fd7a:115c:a1e0::1",
            "::ffff:100.64.0.1",
        ] {
            let expected = (ip == "239.255.255.254").then_some("a multicast address");
            assert_eq!(what(ip), expected, "{ip}");
        }
        for ip in [
            "0.0.0.1",
            "0.255.255.255",
            "240.0.0.0",
            "255.255.255.254",
            "::ffff:0.0.0.1",
        ] {
            assert_eq!(what(ip), Some("an address no machine has"), "{ip}");
        }
        assert_eq!(what("0.0.0.0"), Some("every address"));
        assert_eq!(what("255.255.255.255"), Some("the broadcast address"));
    }
}
