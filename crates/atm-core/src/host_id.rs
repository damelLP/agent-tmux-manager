use crate::{DomainError, DomainResult};
use serde::{Deserialize, Serialize};
use std::{fmt, str::FromStr};

/// Stable, configured identifier for a federation host.
/// A slug is 1–32 ASCII lowercase letters, digits or hyphens, starting
/// with a letter or digit.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String")]
pub struct HostId(String);

impl FromStr for HostId {
    type Err = DomainError;

    fn from_str(value: &str) -> DomainResult<Self> {
        Self::try_from(value.to_owned())
    }
}

impl TryFrom<String> for HostId {
    type Error = DomainError;

    fn try_from(value: String) -> DomainResult<Self> {
        if !value.is_empty()
            && value.len() <= 32
            && !value.starts_with('-')
            && value
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        {
            Ok(Self(value))
        } else {
            Err(DomainError::InvalidFieldValue {
                field: "host id".into(),
                value,
                expected: "1–32 ASCII lowercase letters, digits or hyphens, starting with a letter or digit".into(),
            })
        }
    }
}

impl fmt::Display for HostId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}
