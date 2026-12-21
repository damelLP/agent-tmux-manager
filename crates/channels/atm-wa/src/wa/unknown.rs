use std::{
    fs, io,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use jiff::civil::Date;
use ring::{hmac, rand};

use crate::{ingress::Sender, state};

pub(super) struct Notices {
    dir: PathBuf,
    key: hmac::Key,
}

impl Notices {
    // The bridge holds its state_dir lock for the entire run.
    pub(super) fn open(state_dir: &Path) -> Result<Self> {
        let dir = state_dir.join("unknown-notices");
        state::create_state_dir(&dir)?;
        let path = dir.join("key");
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                let bytes = rand::generate::<[u8; 32]>(&rand::SystemRandom::new())
                    .map_err(|_| anyhow::anyhow!("generate unknown WhatsApp notice key"))?
                    .expose();
                state::write_atomic(&path, &bytes)?;
                bytes.to_vec()
            }
            Err(error) => return Err(error).context("read unknown WhatsApp notice key"),
        };
        ensure!(bytes.len() == 32, "invalid unknown WhatsApp notice key");
        let key = hmac::Key::new(hmac::HMAC_SHA256, &bytes);
        Ok(Self { dir, key })
    }

    fn masked(&self, kind: &[u8], user: &str) -> String {
        // Same suffix does not imply the same number. Use a keyed digest so the
        // filenames alone don't reveal phone numbers to a guessing attack.
        let mut mac = hmac::Context::with_key(&self.key);
        mac.update(kind);
        mac.update(user.as_bytes());
        hex::encode(mac.sign())
    }

    pub(super) fn reserve(
        &self,
        sender: Sender<impl AsRef<str>>,
        today: Date,
    ) -> Result<Option<String>> {
        let (path, alias, suffix) = match &sender {
            Sender::Number { number, lid } => {
                let number = number.as_ref();
                let key = self.masked(b"pn:", number);
                let alias = match lid {
                    None => None,
                    Some(lid) => {
                        let bare = self.dir.join(self.masked(b"lid", lid.as_ref()));
                        let path = bare.with_extension("alias");
                        let previous = read_alias(&path)?;
                        if previous.as_ref() == Some(&key) {
                            None
                        } else {
                            // Carry the bare date into its first PN binding. If a
                            // LID rebinds, don't carry an old phone's date to a new one.
                            let last = if previous.is_none() {
                                read_date(&bare)?
                            } else {
                                None
                            };
                            Some((path, key.clone(), last))
                        }
                    }
                };
                let suffix = number
                    .len()
                    .checked_sub(3)
                    .and_then(|start| number.get(start..));
                (self.dir.join(key), alias, suffix)
            }
            Sender::Lid(lid) => {
                let bare = self.dir.join(self.masked(b"lid", lid.as_ref()));
                let path = read_alias(&bare.with_extension("alias"))?
                    .map_or(bare, |key| self.dir.join(key));
                (path, None, None)
            }
        };
        let stored = read_date(&path)?;
        let last = stored.max(alias.as_ref().and_then(|(_, _, last)| *last));
        let date = last.unwrap_or(today).max(today);
        // Persist before attempting the send. A timeout or crash may occur
        // after WhatsApp accepted it, so never retry the same sender that day.
        if stored != Some(date) {
            state::write_atomic(&path, date.to_string().as_bytes())?;
        }
        // Save the date first so a restart cannot resolve an alias to a missing reservation.
        if let Some((path, key, _)) = alias {
            state::write_atomic(&path, key.as_bytes())?;
        }
        Ok((last != Some(date)).then(|| match suffix {
            Some(suffix) => {
                format!("A WhatsApp message from an unknown number ending {suffix} was ignored.")
            }
            None => "A WhatsApp message from an unknown sender was ignored.".into(),
        }))
    }
}

fn read_optional(path: &Path) -> Result<Option<String>> {
    match fs::read_to_string(path) {
        Ok(contents) => Ok(Some(contents)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).context("read unknown WhatsApp notice state"),
    }
}

fn read_date(path: &Path) -> Result<Option<Date>> {
    read_optional(path)?
        .map(|contents| {
            contents
                .parse()
                .map_err(|_| anyhow::anyhow!("invalid unknown WhatsApp notice date"))
        })
        .transpose()
}

fn read_alias(path: &Path) -> Result<Option<String>> {
    let key = read_optional(path)?;
    ensure!(
        key.as_ref()
            .is_none_or(|key| key.len() == 64 && key.bytes().all(|byte| byte.is_ascii_hexdigit())),
        "invalid unknown WhatsApp notice alias"
    );
    Ok(key)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_bare_lid_and_its_observed_number_share_the_notice_date_across_restarts() {
        let dir = tempfile::tempdir().unwrap();
        let first = Date::new(2026, 2, 10).unwrap();
        let next = Date::new(2026, 2, 11).unwrap();
        let lid = "11123456789123";
        let number = "15550123123";
        let bare = Sender::Lid(lid);
        let paired = Sender::Number {
            number,
            lid: Some(lid),
        };
        let pn = Sender::Number { number, lid: None };
        let rebound = Sender::Number {
            number: "15550124123",
            lid: Some(lid),
        };

        let notices = Notices::open(dir.path()).unwrap();
        assert!(notices.reserve(bare, first).unwrap().is_some());
        assert!(notices.reserve(paired, first).unwrap().is_none());
        assert!(notices.reserve(pn, first).unwrap().is_none());

        let notices = Notices::open(dir.path()).unwrap();
        assert_eq!(
            notices.reserve(bare, next).unwrap().as_deref(),
            Some("A WhatsApp message from an unknown sender was ignored."),
        );
        assert!(notices.reserve(pn, next).unwrap().is_none());
        assert!(notices.reserve(rebound, next).unwrap().is_some());
        assert!(notices.reserve(bare, next).unwrap().is_none());
    }
}
