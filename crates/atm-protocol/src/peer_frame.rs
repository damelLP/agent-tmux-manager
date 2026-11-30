use atm_core::HostId;
use serde::{de, Deserialize, Deserializer, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SeatListHead {
    pub incarnation: String,
    pub version: u64,
    pub digest: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SeatListEntry {
    pub name: String,
    pub number: u64,
}

/// Federation peer messages, separate from the local client-daemon envelopes.
/// The transport delimits these JSON objects with newlines. The daemon is
/// responsible for validating `project/name` strings as agent IDs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum PeerFrame {
    /// A peer introduces its host and journal and acknowledges a durable head.
    Hello {
        #[serde(with = "hello_version")]
        version: u16,
        host: HostId,
        incarnation: String,
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "head_object"
        )]
        holds: Option<SeatListHead>,
    },
    /// Full ordered snapshot of the origin journal's registered seats.
    Seats {
        incarnation: String,
        version: u64,
        part: u32,
        parts: u32,
        digest: String,
        #[serde(deserialize_with = "entry_objects")]
        entries: Vec<SeatListEntry>,
    },
    /// A text message with a sender-local journal ID and `project/name` endpoints.
    Send {
        id: u64,
        from: String,
        to: String,
        body: String,
    },
    /// An accepted message was durably enqueued in the inbox, not necessarily read.
    Receipt { id: u64, accepted: bool },
}

// Serde's struct derive accepts positional sequences too; here a nested
// frame member accepts only named fields (while ignoring unknown members).
struct Object<T>(T);

impl<'de, T: Deserialize<'de>> de::Visitor<'de> for Object<std::marker::PhantomData<T>> {
    type Value = Object<T>;

    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("a peer frame object")
    }

    fn visit_map<M: de::MapAccess<'de>>(self, map: M) -> Result<Self::Value, M::Error> {
        T::deserialize(de::value::MapAccessDeserializer::new(map)).map(Object)
    }
}

impl<'de, T: Deserialize<'de>> Deserialize<'de> for Object<T> {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        d.deserialize_map(Object(std::marker::PhantomData))
    }
}

fn head_object<'de, D: Deserializer<'de>>(d: D) -> Result<Option<SeatListHead>, D::Error> {
    Option::<Object<SeatListHead>>::deserialize(d).map(|head| head.map(|head| head.0))
}

fn entry_objects<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<SeatListEntry>, D::Error> {
    Vec::<Object<SeatListEntry>>::deserialize(d)
        .map(|entries| entries.into_iter().map(|entry| entry.0).collect())
}

mod hello_version {
    use serde::{Deserialize, Deserializer, Serializer};

    const V2: u16 = 2;

    pub(super) fn serialize<S: Serializer>(
        version: &u16,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        if *version != V2 {
            return Err(serde::ser::Error::custom("unsupported peer hello version"));
        }
        serializer.serialize_u16(*version)
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<u16, D::Error> {
        let version = u16::deserialize(deserializer)?;
        if version != V2 {
            return Err(serde::de::Error::custom("unsupported peer hello version"));
        }
        Ok(version)
    }
}
