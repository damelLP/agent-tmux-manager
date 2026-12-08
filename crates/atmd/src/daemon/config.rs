//! Agent sandbox selection belongs to the daemon, not to a launch request.

use atm_core::paths::Paths;
use serde::Deserialize;
use std::{fs, io};

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub(super) enum SandboxProvider {
    #[default]
    Bwrap,
    None,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Sandbox {
    provider: SandboxProvider,
}

pub(super) fn sandbox_provider(paths: &Paths) -> io::Result<SandboxProvider> {
    let path = paths.config();
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(SandboxProvider::default()),
        Err(e) => return Err(e),
    };
    let mut config: toml::Table = toml::from_str(&text).map_err(|e: toml::de::Error| {
        // TOML errors can quote other settings on the line, such as credentials.
        let at = e
            .span()
            .map(|span| format!(" at byte {}", span.start + 1))
            .unwrap_or_default();
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{} is not valid TOML{at}", path.display()),
        )
    })?;
    let Some(sandbox) = config.remove("sandbox") else {
        return Ok(SandboxProvider::default());
    };
    let sandbox: Sandbox = sandbox.try_into().map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "invalid [sandbox] in {}: expected sandbox.provider to be \"bwrap\" or \"none\" if set",
                path.display()
            ),
        )
    })?;
    Ok(sandbox.provider)
}
