//! Structured subscription windows from Claude Code's headless `get_usage` reply.

use serde::Deserialize;
use serde_json::Value;

#[derive(Deserialize)]
struct Limit {
    kind: String,
    group: Option<String>,
    percent: f64,
    percent_precise: Option<f64>,
    resets_at: Option<String>,
    is_active: bool,
    scope: Option<Scope>,
}

#[derive(Deserialize)]
struct Scope {
    model: Option<Model>,
}

#[derive(Deserialize)]
struct Model {
    display_name: Option<String>,
}

#[derive(Clone, Debug)]
enum Kind {
    Session,
    WeeklyAll,
    WeeklyModel(Option<String>),
    Other,
}

#[derive(Clone, Debug)]
pub struct Window {
    kind: Kind,
    pub name: String,
    pub used_percent: f64,
    pub resets_at: Option<i64>,
    pub binding: bool,
}

pub fn decode(answer: &Value) -> Result<Vec<Window>, String> {
    if answer["subtype"] != "success" {
        return Err("Claude refused the get_usage request".into());
    }
    let usage = &answer["response"];
    let rates = &usage["rate_limits"];
    if usage["rate_limits_available"] == false || rates["rate_limits_available"] == false {
        return Err(
            "subscription usage unavailable (no plan limits or missing profile access)".into(),
        );
    }
    let limits: Vec<Limit> = serde_json::from_value(rates["limits"].clone())
        .map_err(|_| "unexpected Claude usage response")?;
    if limits.is_empty() {
        return Err("Claude reported no usage windows".into());
    }
    limits.into_iter().map(window).collect()
}

fn window(limit: Limit) -> Result<Window, String> {
    let kind = match limit.kind.as_str() {
        kind if matches!(limit.group.as_deref(), Some("session" | "five_hour"))
            || kind.contains("five_hour") =>
        {
            Kind::Session
        }
        "weekly_all" => Kind::WeeklyAll,
        "weekly_scoped" => Kind::WeeklyModel(
            limit
                .scope
                .and_then(|s| s.model)
                .and_then(|m| m.display_name)
                .filter(|n| !n.is_empty()),
        ),
        _ => Kind::Other,
    };
    let name = match &kind {
        Kind::Session => "5h".into(),
        Kind::WeeklyAll => "7d all".into(),
        Kind::WeeklyModel(Some(name)) => format!("7d {name}"),
        _ => limit.kind,
    };
    let resets_at = limit
        .resets_at
        .as_deref()
        .map(str::parse::<jiff::Timestamp>)
        .transpose()
        .map_err(|_| "invalid Claude reset time")?
        .map(|t| t.as_second());
    Ok(Window {
        kind,
        name: name.chars().take(64).collect(),
        used_percent: limit.percent_precise.unwrap_or(limit.percent),
        resets_at,
        binding: limit.is_active,
    })
}

/// `seven_day_overage_included` is normally login-wide. Narrow it only when this
/// snapshot identifies the refusing model's weekly window as the full one.
pub fn full_model_window<'a>(windows: &'a [Window], model: &str, now: u64) -> Option<&'a Window> {
    let current = |w: &Window| {
        w.resets_at
            .is_none_or(|s| u64::try_from(s).is_ok_and(|s| s > now / 1000))
    };
    let mut all = windows.iter().filter(|w| matches!(w.kind, Kind::WeeklyAll));
    let mut scoped = windows
        .iter()
        .filter(|w| matches!(&w.kind, Kind::WeeklyModel(Some(name)) if matches_model(model, name)));
    let login = all.next()?;
    let model = scoped.next()?;
    (current(login)
        && (0.0..100.0).contains(&login.used_percent)
        && all.next().is_none()
        && current(model)
        && model.used_percent >= 100.0
        && scoped.next().is_none()
        && !windows.iter().any(|w| {
            matches!(
                &w.kind,
                Kind::Session | Kind::WeeklyModel(None) | Kind::Other
            ) && current(w)
                && w.used_percent >= 100.0
        }))
    .then_some(model)
}

fn matches_model(model: &str, display: &str) -> bool {
    if !display.bytes().all(|b| b.is_ascii_alphabetic()) {
        return false;
    }
    if model.eq_ignore_ascii_case(display) {
        return true;
    }
    // Claude's resolved IDs qualify the family with a numeric version, e.g. claude-fable-5-2.
    model
        .strip_prefix("claude-")
        .and_then(|id| id.split_once('-'))
        .is_some_and(|(family, version)| {
            family.eq_ignore_ascii_case(display)
                && version
                    .split('-')
                    .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    // Captured in Claude Code 2.1.337 (2026-12-06), retaining only the fields we read.
    #[test]
    fn decodes_weekly_windows_and_binding_limit() {
        let reply: Value =
            serde_json::from_str(include_str!("../tests/fixtures/claude-usage.json")).unwrap();
        let windows = decode(&reply["response"]).unwrap();
        assert_eq!(windows.len(), 2);
        assert_eq!(
            (
                &*windows[0].name,
                windows[0].used_percent,
                windows[0].binding
            ),
            ("7d all", 36.8, false)
        );
        assert_eq!(
            (
                &*windows[1].name,
                windows[1].used_percent,
                windows[1].binding
            ),
            ("7d Fable", 63.1, true)
        );
        assert_eq!(windows[0].resets_at, Some(1797004799));
        assert!(full_model_window(&windows, "fable", 0).is_none());
    }

    #[test]
    fn session_can_be_recognized_without_knowing_its_exact_kind() {
        for (kind, group, expected) in [
            ("unknown_session_kind", "session", "5h"),
            ("five_hour_scoped", "unknown", "5h"),
            ("weekly_scoped", "weekly", "weekly_scoped"),
        ] {
            let limit: Limit = serde_json::from_value(json!({
                "kind":kind, "group":group, "percent":1, "is_active":false
            }))
            .unwrap();
            assert_eq!(window(limit).unwrap().name, expected);
        }
    }

    #[test]
    fn non_subscription_and_control_error_do_not_yield_rows_or_raw_errors() {
        let reply = json!({"subtype":"success", "response":{"rate_limits_available":false}});
        assert!(decode(&reply)
            .unwrap_err()
            .starts_with("subscription usage unavailable"));
        let reply = json!({"subtype":"error", "error":"private details"});
        assert_eq!(
            decode(&reply).unwrap_err(),
            "Claude refused the get_usage request"
        );
    }

    #[test]
    fn requires_unambiguous_current_weekly_evidence_for_the_refusing_model() {
        let reply: Value =
            serde_json::from_str(include_str!("../tests/fixtures/claude-usage.json")).unwrap();
        let mut windows = decode(&reply["response"]).unwrap();
        windows[1].used_percent = 100.0;
        assert!(full_model_window(&windows, "claude-fable-5-2", 0).is_some());
        assert!(full_model_window(&windows, "fable", 0).is_some());
        for model in [
            "claude-opus-4-8",
            "claude-fablefish-5-2",
            "fable-experiment",
            "",
        ] {
            assert!(full_model_window(&windows, model, 0).is_none(), "{model}");
        }
        assert!(full_model_window(&windows, "fable", 1_797_004_799_000).is_none());
        assert!(full_model_window(&windows[1..], "fable", 0).is_none());
        for kind in [
            Kind::WeeklyAll,
            Kind::WeeklyModel(Some("Fable".into())),
            Kind::WeeklyModel(None),
            Kind::Session,
        ] {
            let mut ambiguous = windows.clone();
            ambiguous.push(Window {
                kind,
                ..windows[1].clone()
            });
            assert!(full_model_window(&ambiguous, "fable", 0).is_none());
        }
        windows[0].used_percent = 100.0;
        assert!(full_model_window(&windows, "fable", 0).is_none());
    }
}
