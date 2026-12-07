//! Codex app-server's usage limits for the ChatGPT subscription shared with pi.

use super::{
    probe::{Probe, TIMEOUT},
    Snapshot, Window,
};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{path::Path, process::Command};

pub(super) fn read(login: &Path, cwd: &Path) -> Snapshot {
    let mut command = Command::new("codex");
    command.current_dir(cwd).env("CODEX_HOME", login).args([
        "app-server",
        "--disable",
        "apps",
        "--disable",
        "plugins",
        "-c",
        "analytics.enabled=false",
    ]);
    for name in ["OPENAI_API_KEY", "CODEX_API_KEY", "CODEX_ACCESS_TOKEN"] {
        command.env_remove(name);
    }
    let mut probe = Probe::start(command, TIMEOUT).map_err(|e| e.to_string())?;
    request(
        &mut probe,
        1,
        "initialize",
        json!({"clientInfo": {
        "name":"atm", "title":"ATM usage", "version":env!("CARGO_PKG_VERSION")
    }, "capabilities":null}),
    )?;
    probe.send(&json!({"method":"initialized"}))?;
    let account = request(&mut probe, 2, "account/read", json!({"refreshToken":false}))?;
    if account
        .get("account")
        .and_then(|account| account.get("type"))
        .and_then(Value::as_str)
        != Some("chatgpt")
    {
        return Err("subscription usage unavailable (not a ChatGPT login)".into());
    }
    let result = request(
        &mut probe,
        3,
        "account/rateLimits/read",
        json!({"excludeResetCreditDetails":true}),
    )?;
    decode(result)
}

fn request(probe: &mut Probe, id: u64, method: &str, params: Value) -> Result<Value, String> {
    // The app-server JSON-RPC dialect omits the `jsonrpc` field.
    probe.send(&json!({"id":id, "method":method, "params":params}))?;
    let mut reply = probe
        .wait_for(|v| v["id"] == id && (v.get("result").is_some() || v.get("error").is_some()))?;
    reply
        .get_mut("result")
        .map(Value::take)
        .ok_or_else(|| format!("Codex refused {method}"))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SnapshotWire {
    primary: Option<WindowWire>,
    secondary: Option<WindowWire>,
    rate_limit_reached_type: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct WindowWire {
    used_percent: f64,
    window_duration_mins: Option<u64>,
    // Codex 0.174.0 generates `number | null`; read as Unix seconds (not verified against a live reply).
    resets_at: Option<i64>,
}

fn decode(mut result: Value) -> Snapshot {
    let rates = result
        .get_mut("rateLimits")
        .map(Value::take)
        .ok_or("unexpected Codex usage response")?;
    let rates: SnapshotWire =
        serde_json::from_value(rates).map_err(|_| "unexpected Codex usage response")?;
    let windows: Vec<_> = [("primary", rates.primary), ("secondary", rates.secondary)]
        .into_iter()
        .filter_map(|(name, w)| w.map(|w| (name, w)))
        .collect();
    if windows.is_empty() {
        return Err("Codex reported no usage windows".into());
    }
    // The server reports why the bucket is blocked, not which window did it. Only mark a window if
    // Codex says the rate limit was reached and exactly one window is full. Never infer recovery.
    let binding = rates.rate_limit_reached_type.as_deref() == Some("rate_limit_reached")
        && windows
            .iter()
            .filter(|(_, w)| w.used_percent >= 100.0)
            .count()
            == 1;
    Ok(windows
        .into_iter()
        .map(|(name, w)| Window {
            name: w.window_duration_mins.map_or_else(|| name.into(), duration),
            used_percent: w.used_percent,
            resets_at: w.resets_at,
            binding: binding && w.used_percent >= 100.0,
        })
        .collect())
}

fn duration(minutes: u64) -> String {
    if minutes > 0 && minutes.is_multiple_of(1440) {
        format!("{}d", minutes / 1440)
    } else if minutes > 0 && minutes.is_multiple_of(60) {
        format!("{}h", minutes / 60)
    } else {
        format!("{minutes}m")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Built from codex-cli 0.174.0 generated v2 types, not a live usage response.
    fn fixture() -> Value {
        serde_json::from_str(include_str!("../../../tests/fixtures/codex-usage.json")).unwrap()
    }

    #[test]
    fn decodes_codex_snapshot_with_two_windows() {
        let windows = decode(fixture()["result"].take()).unwrap();
        assert_eq!(windows.len(), 2);
        assert_eq!(
            (
                &*windows[0].name,
                windows[0].used_percent,
                windows[0].resets_at,
                windows[0].binding
            ),
            ("5h", 100.0, Some(1796572800), true)
        );
        assert_eq!(
            (
                &*windows[1].name,
                windows[1].used_percent,
                windows[1].resets_at,
                windows[1].binding
            ),
            ("7d", 43.0, Some(1797004740), false)
        );
    }

    #[test]
    fn malformed_usage_replies_return_the_existing_diagnostic() {
        for reply in [
            json!({}),
            json!("unavailable"),
            json!({"rateLimits": false}),
        ] {
            assert_eq!(
                decode(reply).unwrap_err(),
                "unexpected Codex usage response"
            );
        }
    }

    #[test]
    fn a_full_window_alone_is_not_evidence_of_a_binding_limit() {
        let mut response = fixture()["result"].take();
        response["rateLimits"]["rateLimitReachedType"] = Value::Null;
        assert!(decode(response).unwrap().iter().all(|w| !w.binding));
    }
}
