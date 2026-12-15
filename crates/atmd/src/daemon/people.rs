//! The daemon's list of people and their settings. The owner manages the list;
//! a named assistant can list the people they serve and change their time zones.

use super::{internal, invalid_params, not_found, refused, Caller, Daemon};
use atm_core::id::{AgentId, ValidId};
use atm_core::registry::Record;
use atm_protocol::{
    PersonAssistantParams, PersonEntry, PersonListEntry, PersonRemoveParams, PersonTzParams,
    WireError,
};
use jiff::tz::TimeZone;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::{PoisonError, RwLock};
use std::{fs, io};

type Entries = BTreeMap<String, Entry>;

#[derive(Clone, Default, Serialize)]
struct Entry {
    #[serde(skip_serializing_if = "BTreeSet::is_empty")]
    reach: BTreeSet<AgentId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tz: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    assistant: Option<ValidId>,
}

impl Entry {
    fn is_assisted_by(&self, agent: &Record) -> bool {
        let id = agent
            .seat
            .as_ref()
            .map_or(agent.id.as_str(), |seat| seat.as_str());
        self.names_assistant(id)
    }

    fn names_assistant(&self, id: &str) -> bool {
        self.assistant.as_deref() == Some(id)
    }

    fn can_reach(&self, agent: &str) -> bool {
        self.reach.iter().any(|id| id.as_str() == agent)
    }

    fn view(&self, name: ValidId) -> PersonEntry {
        PersonEntry {
            name,
            reach: self.reach.iter().cloned().collect(),
            tz: self.tz.clone(),
            assistant: self.assistant.clone(),
        }
    }
}

#[derive(Deserialize)]
#[serde(untagged)]
enum StoredEntry {
    Current {
        #[serde(default)]
        reach: BTreeSet<AgentId>,
        // A hand-edited zone of the wrong type should not invalidate the entry.
        tz: Option<Value>,
        assistant: Option<ValidId>,
    },
    Legacy(BTreeSet<AgentId>),
}

pub(super) struct People {
    path: PathBuf,
    owner: Option<String>,
    entries: RwLock<Entries>,
}

impl People {
    pub(super) fn open(path: PathBuf, owner: Option<String>) -> io::Result<Self> {
        let stored: BTreeMap<String, StoredEntry> = match fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes)?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => BTreeMap::new(),
            Err(error) => return Err(error),
        };
        let mut entries = Entries::new();
        for (name, stored) in stored {
            if !atm_core::registry::valid_id(&name) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("invalid listed person '{name}'"),
                ));
            }
            let (reach, tz, assistant) = match stored {
                StoredEntry::Current {
                    reach,
                    tz,
                    assistant,
                } => (reach, tz, assistant),
                StoredEntry::Legacy(reach) => (reach, None, None),
            };
            if owner.as_ref() == Some(&name) {
                if !reach.is_empty() {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "the owner's entry cannot restrict reach",
                    ));
                }
            } else {
                validate_reach(&reach)
                    .map_err(|why| io::Error::new(io::ErrorKind::InvalidData, why))?;
            }
            let tz = stored_zone(&name, tz);
            entries.insert(
                name,
                Entry {
                    reach,
                    tz,
                    assistant,
                },
            );
        }
        Ok(Self {
            path,
            owner,
            entries: RwLock::new(entries),
        })
    }

    pub(super) fn is_owner(&self, name: &str) -> bool {
        self.owner.as_deref() == Some(name)
    }

    /// Whether this name is listed for relaying; the owner's settings do not make them a listed person.
    pub(super) fn is_listed(&self, name: &str) -> bool {
        !self.is_owner(name)
            && self
                .entries
                .read()
                .unwrap_or_else(PoisonError::into_inner)
                .contains_key(name)
    }

    pub(super) fn can_reach(&self, name: &str, agent: &str) -> bool {
        self.entries
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .get(name)
            .is_some_and(|entry| entry.can_reach(agent))
    }

    /// Checks schedule eligibility and reads the listed person's zone from the same entry.
    /// The owner has no reach restriction and keeps the machine default.
    pub(super) fn schedule_zone(
        &self,
        name: &str,
        seat: &str,
    ) -> Result<Option<String>, WireError> {
        if self.is_owner(name) {
            return Ok(None);
        }
        let entries = self.entries.read().unwrap_or_else(PoisonError::into_inner);
        let entry = entries
            .get(name)
            .ok_or_else(|| not_found(format!("no person '@{name}'")))?;
        if !entry.names_assistant(seat) {
            return Err(refused(format!("{seat} is not @{name}'s assistant")));
        }
        if !entry.can_reach(seat) {
            return Err(refused(format!("{seat} may not reach @{name}")));
        }
        Ok(entry.tz.clone())
    }

    pub(super) fn owner_time_zone(&self) -> Option<TimeZone> {
        self.time_zone(self.owner.as_deref()?)
    }

    pub(super) fn time_zone(&self, name: &str) -> Option<TimeZone> {
        let tz = self
            .entries
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .get(name)?
            .tz
            .clone()?;
        TimeZone::get(&tz).ok()
    }

    fn update<T>(
        &self,
        change: impl FnOnce(&mut Entries) -> Result<T, WireError>,
    ) -> Result<T, WireError> {
        let mut entries = self.entries.write().unwrap_or_else(PoisonError::into_inner);
        let mut next = entries.clone();
        let result = change(&mut next)?;
        crate::fs_atomic::write_private(
            &self.path,
            &serde_json::to_vec_pretty(&next).map_err(internal)?,
        )
        .map_err(internal)?;
        *entries = next;
        Ok(result)
    }
}

fn validate_reach(reach: &BTreeSet<AgentId>) -> Result<(), &'static str> {
    if reach.is_empty() {
        return Err("give at least one agent with --reach");
    }
    Ok(())
}

fn zone_name(tz: Option<&str>) -> Result<Option<String>, String> {
    tz.map(|name| {
        TimeZone::get(name)
            .ok()
            .and_then(|tz| tz.iana_name().map(str::to_owned))
            .ok_or_else(|| format!("unknown time zone '{}'", name.escape_debug()))
    })
    .transpose()
}

fn stored_zone(person: &str, value: Option<Value>) -> Option<String> {
    let zone = match value? {
        Value::String(name) => zone_name(Some(&name)),
        _ => Err("expected an IANA time zone name".to_owned()),
    };
    zone.unwrap_or_else(|why| {
        eprintln!("atmd: ignoring time zone for @{person}: {why}");
        None
    })
}

fn owner(caller: &Caller) -> Result<&ValidId, WireError> {
    match caller {
        Caller::Person(name) => Ok(name),
        Caller::Agent(..) => Err(refused("only the owner can manage people")),
    }
}

pub(super) fn add(d: &Daemon, caller: &Caller, p: PersonEntry) -> Result<PersonEntry, WireError> {
    if &p.name == owner(caller)? || d.people().is_owner(p.name.as_str()) {
        return Err(refused("the owner's login cannot be a listed person"));
    }
    let reach: BTreeSet<_> = p.reach.into_iter().collect();
    validate_reach(&reach).map_err(invalid_params)?;
    let tz = zone_name(p.tz.as_deref()).map_err(invalid_params)?;
    d.router().synchronized(|| {
        d.people().update(|entries| {
            let entry = entries.entry(p.name.to_string()).or_default();
            entry.reach = reach;
            if tz.is_some() {
                entry.tz = tz;
            }
            if p.assistant.is_some() {
                entry.assistant = p.assistant;
            }
            Ok(entry.view(p.name))
        })
    })
}

pub(super) fn tz(d: &Daemon, caller: &Caller, p: PersonTzParams) -> Result<PersonEntry, WireError> {
    set(d, caller, p.name, Setting::TimeZone(p.tz))
}

pub(super) fn assistant(
    d: &Daemon,
    caller: &Caller,
    p: PersonAssistantParams,
) -> Result<PersonEntry, WireError> {
    set(d, caller, p.name, Setting::Assistant(p.assistant))
}

enum Setting {
    TimeZone(Option<String>),
    Assistant(Option<ValidId>),
}

fn set(
    d: &Daemon,
    caller: &Caller,
    name: ValidId,
    setting: Setting,
) -> Result<PersonEntry, WireError> {
    if matches!(setting, Setting::TimeZone(_)) {
        // Changing the time zone also changes when clock-time schedules fire.
        caller.authorize_schedule_change()?;
    }
    let people = d.people();
    let is_owner = people.is_owner(&name);
    d.router().synchronized(|| {
        people.update(|entries| {
            let key = name.as_str();
            // Authorize against the same entry we update, so a revocation cannot race this check.
            match (&setting, caller) {
                (Setting::Assistant(_), _) => {
                    owner(caller)?;
                }
                (Setting::TimeZone(_), Caller::Person(_)) => {}
                (Setting::TimeZone(_), Caller::Agent(agent, _)) => {
                    if !entries
                        .get(key)
                        .is_some_and(|entry| entry.is_assisted_by(agent))
                    {
                        return Err(refused(format!(
                            "only the owner or {name}'s assistant can set {name}'s time zone"
                        )));
                    }
                }
            }
            let entry = if is_owner {
                entries.entry(key.to_owned()).or_default()
            } else {
                entries
                    .get_mut(key)
                    .ok_or_else(|| no_listed_person(&name))?
            };
            match setting {
                Setting::TimeZone(zone) => {
                    entry.tz = zone_name(zone.as_deref()).map_err(invalid_params)?
                }
                Setting::Assistant(assistant) => entry.assistant = assistant,
            }
            let view = entry.view(name);
            if is_owner && view.tz.is_none() && view.assistant.is_none() {
                entries.remove(view.name.as_str());
            }
            Ok(view)
        })
    })
}

fn no_listed_person(name: &ValidId) -> WireError {
    not_found(format!("no listed person '@{name}'"))
}

pub(super) fn remove(d: &Daemon, caller: &Caller, p: PersonRemoveParams) -> Result<(), WireError> {
    if &p.name == owner(caller)? || d.people().is_owner(&p.name) {
        return Err(no_listed_person(&p.name));
    }
    d.router().synchronized(|| {
        d.people().update(|entries| {
            entries
                .remove(p.name.as_str())
                .ok_or_else(|| no_listed_person(&p.name))?;
            Ok(())
        })
    })
}

pub(super) fn list(d: &Daemon, caller: &Caller) -> Result<Vec<PersonListEntry>, WireError> {
    let show_reach = matches!(caller, Caller::Person(_));
    let entries = d
        .people()
        .entries
        .read()
        .unwrap_or_else(PoisonError::into_inner);
    entries
        .iter()
        .filter(|(_, entry)| match caller {
            Caller::Person(_) => true,
            Caller::Agent(agent, _) => entry.is_assisted_by(agent),
        })
        .map(|(name, entry)| {
            Ok(PersonListEntry {
                name: name.parse().map_err(internal)?,
                reach: show_reach.then(|| entry.reach.iter().cloned().collect()),
                tz: entry.tz.clone(),
                assistant: entry.assistant.clone(),
            })
        })
        .collect()
}
