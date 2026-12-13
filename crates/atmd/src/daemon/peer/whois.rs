//! After key authentication, ask the local Tailscale daemon who owns the calling device.

use super::super::schedule_check::{helper_stdout, HelperOutput};
use serde_json::Value;
use std::io;
use std::net::IpAddr;
use std::process::{Command, ExitStatus};
use std::time::Instant;

#[derive(Debug, thiserror::Error)]
pub(super) enum Refused {
    #[error("could not run tailscale whois: {0}")]
    Command(#[from] io::Error),
    #[error("tailscale whois exceeded its lookup deadline")]
    TimedOut,
    #[error("tailscale whois failed ({0})")]
    Failed(ExitStatus),
    #[error("tailscale whois output was too long")]
    Truncated,
    #[error("tailscale whois did not return a readable login record")]
    Invalid,
    #[error("tailscale whois did not return a device object")]
    NoDevice,
    #[error("the calling device is tagged")]
    Tagged,
    #[error("the calling device's login did not match")]
    WrongLogin,
}

impl Refused {
    /// A readable lookup established that the caller cannot be admitted. Tool and output failures
    /// are not evidence about the device and leave a delivery in the sender's queue.
    pub(super) fn definite(&self) -> bool {
        matches!(self, Self::Tagged | Self::WrongLogin)
    }
}

pub(super) fn check(ip: IpAddr, expected: &str, exchange_end: Instant) -> Result<(), Refused> {
    let now = Instant::now();
    let left = exchange_end.saturating_duration_since(now);
    // Leave part of this exchange's own budget for killing/reaping on timeout and writing a refusal.
    let end = now + (left - left / 4);
    let mut command = Command::new("tailscale");
    command
        .args(["whois", "--json"])
        .arg(ip.to_canonical().to_string());
    match helper_stdout(&mut command, end)? {
        HelperOutput::Complete(stdout) => matches_login(&stdout, expected),
        HelperOutput::TimedOut => Err(Refused::TimedOut),
        HelperOutput::Failed(status) => Err(Refused::Failed(status)),
        HelperOutput::Truncated => Err(Refused::Truncated),
    }
}

fn matches_login(stdout: &[u8], expected: &str) -> Result<(), Refused> {
    let who: Value = serde_json::from_slice(stdout).map_err(|_| Refused::Invalid)?;
    let who = who.as_object().ok_or(Refused::Invalid)?;
    let node = who
        .get("Node")
        .and_then(Value::as_object)
        .ok_or(Refused::NoDevice)?;
    match node.get("Tags") {
        None | Some(Value::Null) => {}
        Some(Value::Array(tags)) if tags.is_empty() => {}
        Some(Value::Array(_)) => return Err(Refused::Tagged),
        _ => return Err(Refused::Invalid),
    }
    let login = who
        .get("UserProfile")
        .and_then(|user| user.get("LoginName"))
        .and_then(Value::as_str)
        .filter(|login| !login.is_empty())
        .ok_or(Refused::Invalid)?;
    if !login.eq_ignore_ascii_case(expected) {
        return Err(Refused::WrongLogin);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_only_one_login_record_and_an_untagged_device() {
        let expected = "ADA@example.org";
        for node in [
            r#"{}"#,
            r#"{"Tags":null}"#,
            r#"{"Tags":[],"Name":"computer."}"#,
        ] {
            let stdout = format!(
                r#"{{"Node":{node}, "UserProfile":{{"LoginName":"ada@example.org","ID":42}},"CapMap":null}}"#
            );
            assert!(matches_login(stdout.as_bytes(), expected).is_ok());
            assert!(matches!(
                matches_login(stdout.as_bytes(), "other@example.org"),
                Err(Refused::WrongLogin)
            ));
            assert!(matches!(
                matches_login(format!("{stdout} {{}}").as_bytes(), expected),
                Err(Refused::Invalid)
            ));
        }
        for invalid in [
            r#"[]"#,
            r#"{"Node":{},"UserProfile":{"LoginName":""}}"#,
            r#"{"Node":{},"UserProfile":{"LoginName":42}}"#,
            r#"{"Node":{"Tags":""},"UserProfile":{"LoginName":"ada@example.org"}}"#,
        ] {
            assert!(matches!(
                matches_login(invalid.as_bytes(), expected),
                Err(Refused::Invalid)
            ));
        }
        for no_device in [
            br#"{"UserProfile":{"LoginName":"ada@example.org"}}"#.as_slice(),
            br#"{"Node":null,"UserProfile":{"LoginName":"ada@example.org"}}"#,
            br#"{"Node":[],"UserProfile":{"LoginName":"ada@example.org"}}"#,
        ] {
            let error = matches_login(no_device, expected).unwrap_err();
            assert!(matches!(error, Refused::NoDevice));
            assert!(!error.definite());
        }
        assert!(matches!(
            matches_login(
                br#"{"Node":{"Tags":["tag:ci"]},"UserProfile":{"LoginName":"ada@example.org"}}"#,
                expected
            ),
            Err(Refused::Tagged)
        ));
    }
}
