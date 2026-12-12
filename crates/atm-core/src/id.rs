//! Identifiers validated at the boundary where external text enters atm.
use serde::{Deserialize, Serialize};
use std::{fmt, ops::Deref, path::Path, str::FromStr};

#[derive(Debug, thiserror::Error)]
#[error("invalid {kind} '{text}'")]
pub struct BadId {
    kind: &'static str,
    text: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String")]
pub struct ValidId(String);

impl TryFrom<String> for ValidId {
    type Error = BadId;
    fn try_from(text: String) -> Result<Self, BadId> {
        if crate::registry::valid_id(&text) {
            Ok(Self(text))
        } else {
            Err(BadId { kind: "id", text })
        }
    }
}

impl ValidId {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct AgentId(ValidId);

#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct SeatName(ValidId);

macro_rules! named_id {
    ($name:ident) => {
        impl TryFrom<String> for $name {
            type Error = BadId;
            fn try_from(text: String) -> Result<Self, BadId> {
                ValidId::try_from(text).map(Self)
            }
        }
        impl $name {
            pub fn as_str(&self) -> &str {
                self.0.as_str()
            }
        }
    };
}
named_id!(AgentId);
named_id!(SeatName);

macro_rules! text_id {
    ($name:ident) => {
        impl FromStr for $name {
            type Err = BadId;
            fn from_str(text: &str) -> Result<Self, BadId> {
                Self::try_from(text.to_owned())
            }
        }
        impl PartialEq<&str> for $name {
            fn eq(&self, text: &&str) -> bool {
                self.as_str() == *text
            }
        }
        impl Deref for $name {
            type Target = str;
            fn deref(&self) -> &str {
                self.as_str()
            }
        }
        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(self.as_str())
            }
        }
        impl AsRef<Path> for $name {
            fn as_ref(&self) -> &Path {
                Path::new(self.as_str())
            }
        }
    };
}
text_id!(ValidId);
text_id!(AgentId);
text_id!(SeatName);

/// An id for one incarnation of a message store: 32 lowercase hex characters.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String")]
pub struct StoreId(String);

impl TryFrom<String> for StoreId {
    type Error = BadId;

    fn try_from(text: String) -> Result<Self, BadId> {
        if text.len() == 32 && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
            Ok(Self(text))
        } else {
            Err(BadId {
                kind: "store id",
                text,
            })
        }
    }
}

impl StoreId {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl From<SeatName> for AgentId {
    fn from(name: SeatName) -> Self {
        Self(name.0)
    }
}

impl From<&SeatName> for AgentId {
    fn from(name: &SeatName) -> Self {
        Self(name.0.clone())
    }
}
impl From<&AgentId> for SeatName {
    fn from(id: &AgentId) -> Self {
        Self(id.0.clone())
    }
}

macro_rules! numbered_id {
    ($name:ident, $prefix:literal) => {
        #[derive(
            Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize,
        )]
        #[serde(try_from = "String", into = "String")]
        pub struct $name(std::num::NonZeroU64);
        impl $name {
            pub fn new(number: u64) -> Option<Self> {
                std::num::NonZeroU64::new(number).map(Self)
            }
            pub fn number(self) -> u64 {
                self.0.get()
            }
        }
        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, "{}{}", $prefix, self.0)
            }
        }
        impl From<$name> for String {
            fn from(id: $name) -> Self {
                id.to_string()
            }
        }
        impl FromStr for $name {
            type Err = BadId;
            fn from_str(text: &str) -> Result<Self, BadId> {
                text.strip_prefix($prefix)
                    .filter(|n| n.starts_with(|c: char| matches!(c, '1'..='9')))
                    .and_then(|n| n.parse().ok())
                    .and_then(Self::new)
                    .ok_or_else(|| BadId {
                        kind: stringify!($name),
                        text: text.to_owned(),
                    })
            }
        }
        impl TryFrom<String> for $name {
            type Error = BadId;
            fn try_from(text: String) -> Result<Self, BadId> {
                text.parse()
            }
        }
    };
}
numbered_id!(MessageId, "m");
numbered_id!(ScheduleId, "s");

impl From<std::num::NonZeroU64> for MessageId {
    fn from(number: std::num::NonZeroU64) -> Self {
        Self(number)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rejects_invalid_names_at_json_boundary() {
        for json in [r#""../etc""#, r#""""#, r#""a/b""#] {
            assert!(serde_json::from_str::<ValidId>(json).is_err());
            assert!(serde_json::from_str::<AgentId>(json).is_err());
            assert!(serde_json::from_str::<SeatName>(json).is_err());
        }
    }
    #[test]
    fn numbered_ids_order_numerically_and_keep_wire_representation() {
        let id: MessageId = serde_json::from_str(r#""m17""#).unwrap();
        assert!(id > "m2".parse().unwrap());
        assert_eq!(serde_json::to_string(&id).unwrap(), r#""m17""#);
        for invalid in ["m0", "m+1", "m01", "m", "s1"] {
            assert!(invalid.parse::<MessageId>().is_err());
        }
        assert_eq!("s3".parse::<ScheduleId>().unwrap().number(), 3);
    }
}
