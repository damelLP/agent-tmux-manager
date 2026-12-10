//! Usage snapshots from the app-server's `account/rateLimits/read` response.

use serde::Deserialize;
use serde_json::Value;

#[derive(Debug)]
pub struct Window {
    pub name: String,
    pub used_percent: f64,
    pub resets_at: Option<i64>,
    pub binding: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct LimitsWire {
    rate_limits: SnapshotWire,
    #[serde(default)]
    rate_limits_by_limit_id: Value,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SnapshotWire {
    limit_id: Option<String>,
    limit_name: Option<String>,
    normal_model_slug: Option<String>,
    primary: Option<WindowWire>,
    secondary: Option<WindowWire>,
    rate_limit_reached_type: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct WindowWire {
    used_percent: f64,
    window_duration_mins: Option<u64>,
    // Interpreted as Unix seconds (not verified against a live response).
    resets_at: Option<i64>,
}

pub fn decode(result: Value) -> Result<Vec<Window>, String> {
    let rates: LimitsWire =
        serde_json::from_value(result).map_err(|_| "unexpected Codex usage response")?;
    let main = &rates.rate_limits;
    let mut windows: Vec<_> = main.windows(None).collect();
    // The optional map is best effort: do not lose valid windows because a bucket is malformed.
    let extra = rates.rate_limits_by_limit_id.as_object();
    for (id, value) in extra.into_iter().flatten() {
        let Ok(bucket) = SnapshotWire::deserialize(value) else {
            continue;
        };
        // rateLimits is the legacy view of one of the buckets in the map.
        if main
            .limit_id
            .as_deref()
            .is_some_and(|main| main == id || bucket.limit_id.as_deref() == Some(main))
        {
            continue;
        }
        let name = [
            bucket.limit_name.as_deref(),
            bucket.normal_model_slug.as_deref(),
        ]
        .into_iter()
        .flatten()
        .map(str::trim)
        .find(|name| !name.is_empty())
        .unwrap_or(id);
        windows.extend(bucket.windows(Some(name)));
    }
    if windows.is_empty() {
        return Err("Codex reported no usage windows".into());
    }
    Ok(windows)
}

impl SnapshotWire {
    fn windows<'a>(&'a self, bucket_name: Option<&'a str>) -> impl Iterator<Item = Window> + 'a {
        let windows = [
            ("primary", self.primary.as_ref()),
            ("secondary", self.secondary.as_ref()),
        ];
        // The server reports why the bucket is blocked, not which window did it. Only mark a window if
        // Codex says the rate limit was reached and exactly one window is full. Never infer recovery.
        let binding = self.rate_limit_reached_type.as_deref() == Some("rate_limit_reached")
            && windows
                .iter()
                .filter(|(_, w)| w.is_some_and(|w| w.used_percent >= 100.0))
                .count()
                == 1;
        windows.into_iter().filter_map(move |(name, w)| {
            let w = w?;
            let name = w.window_duration_mins.map_or_else(|| name.into(), duration);
            Some(Window {
                name: match bucket_name {
                    Some(bucket) => format!("{name} {bucket}").chars().take(64).collect(),
                    None => name,
                },
                used_percent: w.used_percent,
                resets_at: w.resets_at,
                binding: binding && w.used_percent >= 100.0,
            })
        })
    }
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
    use serde_json::json;

    // Built from codex-cli 0.174.0 generated v2 types, not a live usage response.
    fn fixture() -> Value {
        serde_json::from_str::<Value>(include_str!("../tests/fixtures/codex-usage.json")).unwrap()
            ["result"]
            .take()
    }

    #[test]
    fn decodes_named_model_bucket_without_repeating_the_main_bucket() {
        let windows = decode(fixture()).unwrap();
        let rows: Vec<_> = windows
            .iter()
            .map(|w| (w.name.as_str(), w.used_percent, w.resets_at, w.binding))
            .collect();
        assert_eq!(
            rows,
            [
                ("5h", 100.0, Some(1796572800), true),
                ("7d", 43.0, Some(1797004740), false),
                ("7d Sample Model", 100.0, Some(1797004800), false),
            ]
        );
    }

    #[test]
    fn uses_the_model_slug_then_the_map_key_as_label_fallbacks() {
        let mut reply = fixture();
        let bucket = &mut reply["rateLimitsByLimitId"]["model-bucket"];
        bucket["limitName"] = json!(" ");
        bucket["rateLimitReachedType"] = json!("rate_limit_reached");
        let windows = decode(reply.clone()).unwrap();
        assert_eq!(windows[2].name, "7d sample-model");
        assert!(windows[0].binding && windows[2].binding);

        let bucket = &mut reply["rateLimitsByLimitId"]["model-bucket"];
        bucket["normalModelSlug"] = Value::Null;
        bucket["limitId"] = Value::Null;
        assert_eq!(decode(reply).unwrap()[2].name, "7d model-bucket");
    }

    #[test]
    fn optional_map_and_empty_buckets_do_not_invent_windows() {
        let mut reply = fixture();
        reply["rateLimits"]["primary"] = Value::Null;
        reply["rateLimits"]["secondary"] = Value::Null;
        reply["rateLimitsByLimitId"]["empty-bucket"] = json!({});
        let windows = decode(reply.clone()).unwrap();
        assert_eq!(windows.len(), 1);
        assert_eq!(windows[0].name, "7d Sample Model");

        reply["rateLimitsByLimitId"] = Value::Null;
        assert_eq!(
            decode(reply).unwrap_err(),
            "Codex reported no usage windows"
        );
        let mut reply = fixture();
        reply["rateLimitsByLimitId"] = Value::Null;
        assert_eq!(decode(reply).unwrap().len(), 2);
    }

    #[test]
    fn malformed_optional_map_keeps_the_main_windows() {
        let mut reply = fixture();
        reply["rateLimitsByLimitId"] = json!(["not a map"]);
        let windows = decode(reply).unwrap();
        let names: Vec<_> = windows.iter().map(|w| w.name.as_str()).collect();
        assert_eq!(names, ["5h", "7d"]);
    }

    #[test]
    fn malformed_extra_bucket_does_not_hide_other_buckets() {
        let mut reply = fixture();
        reply["rateLimitsByLimitId"]["broken"] = json!({"secondary": {"usedPercent": "bad"}});
        let windows = decode(reply).unwrap();
        let names: Vec<_> = windows.iter().map(|w| w.name.as_str()).collect();
        assert_eq!(names, ["5h", "7d", "7d Sample Model"]);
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
}
