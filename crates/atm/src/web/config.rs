//! The two origins the browser may use, and the optional login named by Tailscale Serve.

use atm_core::paths::Paths;
use serde::Deserialize;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Config {
    pub port: u16,
    public_url: Option<String>,
    login: Option<String>,
    #[serde(default = "default_push_contact")]
    pub push_contact: String,
}

fn default_push_contact() -> String {
    "mailto:atm@example.com".into()
}

impl Config {
    pub fn load(paths: &Paths) -> Result<Self, String> {
        let path = paths.config();
        let input =
            crate::config::read(&path).map_err(|e| format!("[web] in {}: {e}", path.display()))?;
        let mut config: toml::Table =
            toml::from_str(&input).map_err(|e| format!("[web]: {}", e.message()))?;
        config
            .remove("web")
            .ok_or("set port under [web] in config.toml")?
            .try_into()
            .map_err(|e: toml::de::Error| format!("[web]: {}", e.message()))
    }

    pub fn policy(&self, port: u16) -> Result<Policy, String> {
        if !self.push_contact.starts_with("mailto:") && !self.push_contact.starts_with("https:") {
            return Err("[web].push_contact must start with mailto: or https:".into());
        }
        let login = self
            .login
            .as_deref()
            .map(|s| {
                if s.is_empty() || !s.bytes().all(|c| c.is_ascii_graphic()) {
                    return Err("[web].login must be a nonempty login without spaces");
                }
                Ok(s.to_owned())
            })
            .transpose()?;
        let public = self.public_url.as_deref().map(Origin::public).transpose()?;
        if public.is_some() && login.is_none() {
            return Err("[web].public_url needs a login; no login is for local testing".into());
        }
        Ok(Policy {
            local: Origin::new("http", "127.0.0.1", port),
            public,
            owner_login: login,
        })
    }
}

struct Origin {
    host: String,
    url: String,
}

impl Origin {
    fn new(scheme: &str, name: &str, port: u16) -> Self {
        let host = if (scheme, port) == ("http", 80) || (scheme, port) == ("https", 443) {
            name.to_owned()
        } else {
            format!("{name}:{port}")
        };
        Self {
            url: format!("{scheme}://{host}"),
            host,
        }
    }

    fn public(input: &str) -> Result<Self, &'static str> {
        const BAD: &str =
            "[web].public_url must be an HTTPS origin (no path, credentials, query or fragment)";
        let host = input.strip_prefix("https://").ok_or(BAD)?;
        let host = host.strip_suffix('/').unwrap_or(host);
        let (name, port) = match host.split_once(':') {
            Some((name, port)) if port.bytes().all(|b| b.is_ascii_digit()) => (
                name,
                port.parse::<u16>().ok().filter(|p| *p != 0).ok_or(BAD)?,
            ),
            None => (host, 443),
            _ => return Err(BAD),
        };
        if name.split('.').any(|label| {
            label.is_empty()
                || label.starts_with('-')
                || label.ends_with('-')
                || !label
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        }) {
            return Err(BAD);
        }
        if name.eq_ignore_ascii_case("localhost") {
            return Err("[web].public_url must use a dedicated name, not localhost");
        }
        if name
            .parse::<std::net::Ipv4Addr>()
            .is_ok_and(|ip| ip.is_loopback())
        {
            return Err("[web].public_url must not use the loopback IP address");
        }
        Ok(Self::new("https", name, port))
    }
}

pub(super) struct Policy {
    local: Origin,
    public: Option<Origin>,
    owner_login: Option<String>,
}

impl Policy {
    pub fn checks_login(&self) -> bool {
        self.owner_login.is_some()
    }

    /// A trace is for the owner's login, not merely any login allowed onto the site.
    pub fn is_owner(&self, login: Option<&str>) -> bool {
        self.owner_login
            .as_deref()
            .is_some_and(|owner| login == Some(owner))
    }

    pub fn is_public(&self, host: Option<&str>) -> bool {
        self.public
            .as_ref()
            .is_some_and(|public| host.is_some_and(|host| host.eq_ignore_ascii_case(&public.host)))
    }

    pub fn allows(
        &self,
        host: Option<&str>,
        origin: Option<&str>,
        post: bool,
        login: Option<&str>,
    ) -> bool {
        (self.owner_login.is_none() || self.is_owner(login))
            && host.is_some_and(|host| {
                std::iter::once(&self.local)
                    .chain(self.public.iter())
                    .any(|own| {
                        host.eq_ignore_ascii_case(&own.host)
                            && origin.map_or(!post, |src| src.eq_ignore_ascii_case(&own.url))
                    })
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, io};

    #[test]
    fn rejects_a_config_fifo_without_waiting() {
        let (path, error) = crate::config::with_config_fifo(|paths| {
            (
                paths.config(),
                Config::load(paths).err().expect("FIFO accepted"),
            )
        });
        assert_eq!(
            error,
            format!("[web] in {}: it must be a regular file", path.display())
        );
    }

    #[test]
    fn push_contact_defaults_and_rejects_other_schemes() {
        let config: Config = toml::from_str("port = 0").unwrap();
        assert_eq!(config.push_contact, "mailto:atm@example.com");
        for (value, valid) in [
            ("mailto:push@example.test", true),
            ("https://example.test/push", true),
            ("http://example.test/push", false),
            ("push@example.test", false),
            ("", false),
        ] {
            let config: Config =
                toml::from_str(&format!("port = 0\npush_contact = '{value}'")).unwrap();
            assert_eq!(config.policy(0).is_ok(), valid, "{value}");
        }
    }

    #[test]
    fn loads_web_settings_and_reports_a_missing_file() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::at(dir.path());
        let path = paths.config();
        let missing = io::Error::from_raw_os_error(libc::ENOENT);
        assert_eq!(
            Config::load(&paths).err().expect("missing config accepted"),
            format!("[web] in {}: {missing}", path.display())
        );
        fs::write(
            path,
            "[transcribe]\nurl = 'http://localhost'\n[web]\nport = 8080\n",
        )
        .unwrap();
        assert_eq!(Config::load(&paths).unwrap().port, 8080);
    }
}
