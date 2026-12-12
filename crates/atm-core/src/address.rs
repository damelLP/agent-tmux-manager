//! Who a message is from or to. Each kind is written differently so they cannot collide: an agent `reviewer`, a
//! person `@ada`, a group `#ci`. A peer's agent or person adds `@PEER` to its local form. Each name and peer
//! must pass `registry::valid_id`.

use crate::{id::ValidId, registry::valid_id};
use serde::{de, Deserialize, Deserializer, Serialize, Serializer};
use std::fmt;
use std::str::FromStr;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Address {
    Agent(String),
    Person(String),
    Group(String),
    Remote(RemoteAddress),
}

/// The kind of address, independent of where it lives.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AddressKind {
    Agent,
    Person,
    Group,
}

/// An agent or person in another install, checked by [`Address::parse_wire`].
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct RemoteAddress {
    name_there: Box<str>,
    peer: Box<str>,
    person: bool,
}

impl RemoteAddress {
    pub fn name_there(&self) -> &str {
        &self.name_there
    }

    pub fn peer(&self) -> &str {
        &self.peer
    }
}

impl Address {
    /// The local name without its sigil, never any part of a remote name.
    fn name(&self) -> Option<&str> {
        match self {
            Address::Agent(name) | Address::Person(name) | Address::Group(name) => Some(name),
            Address::Remote(_) => None,
        }
    }

    pub fn kind(&self) -> AddressKind {
        match self {
            Address::Agent(_) => AddressKind::Agent,
            Address::Person(_) => AddressKind::Person,
            Address::Group(_) => AddressKind::Group,
            Address::Remote(remote) if remote.person => AddressKind::Person,
            Address::Remote(_) => AddressKind::Agent,
        }
    }

    pub fn is_local(&self) -> bool {
        !matches!(self, Address::Remote(_))
    }

    /// Qualifies a checked local name with its install. Groups cannot cross installs.
    pub fn remote(name: &ValidId, peer: &ValidId, kind: AddressKind) -> Option<Self> {
        let person = match kind {
            AddressKind::Agent => false,
            AddressKind::Person => true,
            AddressKind::Group => return None,
        };
        Some(Self::remote_parts(name.as_str(), peer.as_str(), person))
    }

    /// Read a stored or wire address, local or remote. Use `FromStr` for local input.
    pub fn parse_wire(text: &str) -> Result<Self, BadAddress> {
        let person = text.starts_with('@');
        let bare = text.strip_prefix('@').unwrap_or(text);
        let Some((name_there, peer)) = bare.split_once('@') else {
            return text.parse();
        };
        if !valid_id(name_there) || !valid_id(peer) {
            return Err(BadAddress(text.to_owned()));
        }
        Ok(Self::remote_parts(name_there, peer, person))
    }

    fn remote_parts(name_there: &str, peer: &str, person: bool) -> Self {
        Self::Remote(RemoteAddress {
            name_there: name_there.into(),
            peer: peer.into(),
            person,
        })
    }
}

/// Text that is not an address.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
#[error("bad address '{0}'")]
pub struct BadAddress(pub String);

impl FromStr for Address {
    type Err = BadAddress;

    fn from_str(text: &str) -> Result<Address, BadAddress> {
        let bad = || BadAddress(text.to_owned());
        let address = match text.as_bytes().first() {
            Some(b'@') => Address::Person(text.get(1..).ok_or_else(bad)?.to_owned()),
            Some(b'#') => Address::Group(text.get(1..).ok_or_else(bad)?.to_owned()),
            _ => Address::Agent(text.to_owned()),
        };
        if address.name().is_some_and(valid_id) {
            Ok(address)
        } else {
            Err(bad())
        }
    }
}

impl fmt::Display for Address {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Address::Agent(name) => f.write_str(name),
            Address::Person(name) => write!(f, "@{name}"),
            Address::Group(name) => write!(f, "#{name}"),
            Address::Remote(remote) => {
                let sigil = if remote.person { "@" } else { "" };
                write!(f, "{sigil}{}@{}", remote.name_there(), remote.peer())
            }
        }
    }
}

impl Serialize for Address {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for Address {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Address, D::Error> {
        Address::parse_wire(&String::deserialize(deserializer)?).map_err(de::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn address_round_trip() {
        let cases = [
            ("reviewer", Address::Agent("reviewer".into())),
            ("@ada", Address::Person("ada".into())),
            ("#ci", Address::Group("ci".into())),
        ];
        for (text, address) in cases {
            assert_eq!(text.parse::<Address>(), Ok(address.clone()));
            assert_eq!(address.to_string(), text);
            let json = serde_json::to_string(&address).unwrap();
            assert_eq!(json, format!("\"{text}\""));
            assert_eq!(serde_json::from_str::<Address>(&json).unwrap(), address);
        }

        let long = "a".repeat(65);
        for text in ["", "@", "#", "re viewer", "@@x", "a/b", &long] {
            let error = text.parse::<Address>().unwrap_err();
            assert_eq!(error.to_string(), format!("bad address '{text}'"));
        }
        let error = serde_json::from_str::<Address>("\"@@x\"").unwrap_err();
        assert!(error.to_string().contains("bad address '@@x'"), "{error}");
    }

    #[test]
    fn remote_addresses_round_trip_only_through_the_wire_reader() {
        for (text, local, name, kind) in [
            ("reviewer@south", "reviewer", "reviewer", AddressKind::Agent),
            ("@ada@south", "@ada", "ada", AddressKind::Person),
        ] {
            let address = Address::parse_wire(text).unwrap();
            assert_eq!(address.to_string(), text);
            let json = serde_json::to_string(&address).unwrap();
            assert_eq!(json, format!("\"{text}\""));
            assert_eq!(serde_json::from_str::<Address>(&json).unwrap(), address);
            assert_eq!(
                text.parse::<Address>().unwrap_err().to_string(),
                format!("bad address '{text}'"),
            );
            let local: Address = local.parse().unwrap();
            assert_ne!(address, local);
            assert!(local.is_local());
            assert!(!address.is_local());
            assert_eq!(local.kind(), kind);
            assert_eq!(address.kind(), kind);
            assert_eq!(address.name(), None);
            let Address::Remote(remote) = address else {
                panic!("not remote: {text}");
            };
            assert_eq!(remote.name_there(), name);
            assert_eq!(remote.peer(), "south");
        }
        let person = Address::parse_wire("@south").unwrap();
        assert_eq!(person, Address::Person("south".into()));
        let group = Address::parse_wire("#ci").unwrap();
        assert!(group.is_local());
        assert_eq!(group.kind(), AddressKind::Group);
    }

    #[test]
    fn the_wire_reader_rejects_malformed_remote_addresses() {
        let long = "a".repeat(65);
        for text in [
            "a@b@c",
            "a@",
            "@a@",
            "@@b",
            "@",
            "#ci@south",
            "a/b@south",
            "a@so/uth",
            &format!("{long}@south"),
            &format!("@a@{long}"),
        ] {
            assert_eq!(
                Address::parse_wire(text).unwrap_err().to_string(),
                format!("bad address '{text}'"),
            );
        }
    }
}
