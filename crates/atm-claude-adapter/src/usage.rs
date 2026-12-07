//! Claude stream-json turn counters.

use atm_core::harness::{Event, TurnUsage};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeSet;

#[derive(Default, Serialize, Deserialize)]
struct Turn {
    calls: BTreeSet<String>,
    model: Option<String>,
    context: Option<u64>,
}

#[derive(Serialize, Deserialize)]
pub(super) struct Usage {
    turn: Turn,
    /// Total cost at the previous top-level result. `None` means the next result only establishes a baseline.
    total: Option<f64>,
    /// Cumulative across all models, including subagents, at that same top-level result.
    model_tokens: Option<u64>,
    session: Option<String>,
}

impl Default for Usage {
    fn default() -> Self {
        Self {
            turn: Turn::default(),
            total: Some(0.0),
            model_tokens: Some(0),
            session: None,
        }
    }
}

impl Usage {
    pub(super) fn unknown_baseline() -> Self {
        Self {
            total: None,
            model_tokens: None,
            ..Self::default()
        }
    }

    pub(super) fn assistant(&mut self, v: &Value) {
        let message = &v["message"];
        if v["is_api_error_message"] == true || message["model"] == "<synthetic>" {
            return;
        }
        let id = message["id"].as_str().filter(|id| !id.is_empty());
        if !v["parent_tool_use_id"].is_null() {
            return;
        }
        self.turn.calls.extend(id.map(str::to_owned));
        self.turn.model = message["model"].as_str().map(str::to_owned);
        let tokens = &message["usage"];
        let mut input = [
            "input_tokens",
            "cache_read_input_tokens",
            "cache_creation_input_tokens",
        ]
        .into_iter()
        .filter_map(|key| tokens[key].as_u64());
        self.turn.context = input
            .next()
            .map(|first| input.fold(first, u64::saturating_add));
    }

    pub(super) fn result(&mut self, v: &Value, init_model: Option<&str>) -> Option<Event> {
        let turn = std::mem::take(&mut self.turn);
        // Claude 2.1.337: `usage` is per result (main agent), `total_cost_usd` is cumulative. Missing cost
        // breaks the baseline: the next result cannot tell which part of the increase was this turn's.
        let session = v["session_id"].as_str();
        if self
            .session
            .as_deref()
            .zip(session)
            .is_some_and(|(old, new)| old != new)
        {
            self.total = Some(0.0);
            self.model_tokens = Some(0);
        }
        self.session = session.map(str::to_owned);
        let total = v["total_cost_usd"].as_f64().filter(|n| *n >= 0.0);
        let before = std::mem::replace(&mut self.total, total);
        let cost = before
            .zip(total)
            .filter(|(before, total)| total >= before)
            .map(|(before, total)| total - before);
        let tokens = &v["usage"];
        let main = sum_tokens(
            tokens,
            [
                "input_tokens",
                "cache_read_input_tokens",
                "cache_creation_input_tokens",
                "output_tokens",
            ],
        );
        // `modelUsage` includes both hidden foreground subagents and streamed background subagents. Subtract
        // the main agent's turn from the all-model rise: this uses the same reporting interval as cost.
        let total = v["modelUsage"].as_object().and_then(|models| {
            models.values().try_fold(0u64, |sum, model| {
                sum.checked_add(sum_tokens(
                    model,
                    [
                        "inputTokens",
                        "cacheReadInputTokens",
                        "cacheCreationInputTokens",
                        "outputTokens",
                    ],
                )?)
            })
        });
        let before = std::mem::replace(&mut self.model_tokens, total);
        let sub_tokens = before
            .zip(total)
            .zip(main)
            .and_then(|((before, total), main)| total.checked_sub(before)?.checked_sub(main))
            .filter(|&n| n != 0);
        let mut usage = TurnUsage {
            calls: (!turn.calls.is_empty()).then_some(turn.calls.len() as u64),
            input: tokens["input_tokens"].as_u64(),
            cache_read: tokens["cache_read_input_tokens"].as_u64(),
            cache_write: tokens["cache_creation_input_tokens"].as_u64(),
            output: tokens["output_tokens"].as_u64(),
            sub_tokens,
            context: turn.context,
            cost,
            ..TurnUsage::default()
        };
        // A no-model result such as `/clear` reports four zero token counters. It still establishes the
        // baseline above, but has nothing to display unless some work (e.g. a subagent's) was accounted for.
        if usage == TurnUsage::default()
            || (v["num_turns"] == 0
                && turn.calls.is_empty()
                && main == Some(0)
                && usage.sub_tokens.is_none()
                && cost.is_none_or(|cost| cost == 0.0))
        {
            return None;
        }
        usage.model = turn.model.or_else(|| init_model.map(str::to_owned));
        Some(Event::TurnUsage(usage))
    }
}

fn sum_tokens(value: &Value, keys: [&str; 4]) -> Option<u64> {
    keys.into_iter()
        .try_fold(0u64, |sum, key| sum.checked_add(value[key].as_u64()?))
}
