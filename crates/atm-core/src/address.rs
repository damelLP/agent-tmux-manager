//! Who a message is from or to. Each kind is written differently so they cannot collide: an agent `reviewer`, a
//! person `@ada`, a group `#ci`. The name after the sigil must pass `registry::valid_id`.

use crate::registry::valid_id;
use serde::{de, Deserialize, Deserializer, Serialize, Serializer};
use std::fmt;
use std::str::FromStr;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Address {
    Agent(String),
    Person(String),
    Group(String),
}

impl Address {
    /// The name without its sigil.
    fn name(&self) -> &str {
        match self {
            Address::Agent(name) | Address::Person(name) | Address::Group(name) => name,
        }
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
        if valid_id(address.name()) {
            Ok(address)
        } else {
            Err(bad())
        }
    }
}

impl fmt::Display for Address {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let sigil = match self {
            Address::Agent(_) => "",
            Address::Person(_) => "@",
            Address::Group(_) => "#",
        };
        write!(f, "{sigil}{}", self.name())
    }
}

impl Serialize for Address {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for Address {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Address, D::Error> {
        String::deserialize(deserializer)?
            .parse()
            .map_err(de::Error::custom)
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
}
