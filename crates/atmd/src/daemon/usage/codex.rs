//! Codex app-server's usage limits for the ChatGPT subscription shared with pi.

use super::{
    probe::{Probe, TIMEOUT},
    Snapshot, Window,
};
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
    Ok(atm_codex_adapter::usage::decode(result)?
        .into_iter()
        .map(|w| Window {
            name: w.name,
            used_percent: w.used_percent,
            resets_at: w.resets_at,
            binding: w.binding,
        })
        .collect())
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
