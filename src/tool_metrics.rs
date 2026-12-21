//! Process-local counts for chat tool execution. Only catalog names and numbers reach the log.

use crate::tool_function_name;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;

#[derive(Clone, Copy, Default)]
struct Totals {
    successes: u64,
    partial: u64,
    failures: u64,
    time: Duration,
}

#[derive(Default)]
pub struct ToolMetrics {
    totals: Mutex<HashMap<String, Totals>>,
}

#[derive(Clone, Copy, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Success,
    Partial,
    Error,
}

impl Outcome {
    pub fn validation<T>(result: &Result<T, String>) -> Self {
        if result.is_ok() {
            Self::Success
        } else {
            Self::Error
        }
    }

    pub fn tool(result: &Result<Value, String>) -> Self {
        match result {
            Err(_) => Self::Error,
            Ok(value) if value.get("error").is_some() => Self::Error,
            Ok(value)
                if value["errors"]
                    .as_array()
                    .is_some_and(|errors| !errors.is_empty()) =>
            {
                Self::Partial
            }
            Ok(_) => Self::Success,
        }
    }
}

impl ToolMetrics {
    pub fn record(&self, catalog: &[Value], requested: &str, outcome: Outcome, elapsed: Duration) {
        // Names originate in model output. Limit both the log and the counter keys.
        let name = catalog
            .iter()
            .map(tool_function_name)
            .find(|name| *name == requested)
            .unwrap_or("unknown");
        let totals = {
            let Ok(mut map) = self.totals.lock() else {
                return;
            };
            let totals = map.entry(name.to_owned()).or_default();
            match outcome {
                Outcome::Success => totals.successes += 1,
                Outcome::Partial => totals.partial += 1,
                Outcome::Error => totals.failures += 1,
            }
            totals.time += elapsed;
            *totals
        };
        let calls = totals.successes + totals.partial + totals.failures;
        let mut event = json!({
            "event":"chat_tool", "tool":name, "outcome":outcome,
            "elapsed_us":elapsed.as_micros(), "mean_us":totals.time.as_micros()/u128::from(calls),
            "calls":calls, "successes":totals.successes,"partial":totals.partial,"failures":totals.failures,
            "success_rate":totals.successes as f64 / calls as f64,
        });
        if matches!(outcome, Outcome::Success) && crate::image_generation::is_image_tool(name) {
            event["stage"] = json!("confirmation_required");
        }
        eprintln!("{event}");
    }

    #[cfg(test)]
    pub fn counts(&self, name: &str) -> (u64, u64, u64) {
        let totals = self.totals.lock().unwrap();
        let current = totals.get(name).copied().unwrap_or_default();
        (current.successes, current.partial, current.failures)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timings_accumulate_per_catalog_name_only() {
        let metrics = ToolMetrics::default();
        let catalog = [json!({"function":{"name":"research"}})];
        for (name, outcome, micros) in [
            ("research", Outcome::Success, 13),
            ("research", Outcome::Partial, 21),
            ("unrecognized", Outcome::Error, 55),
        ] {
            metrics.record(&catalog, name, outcome, Duration::from_micros(micros));
        }
        let totals = metrics.totals.lock().unwrap();
        assert_eq!(totals.len(), 2);
        assert_eq!(totals["research"].time, Duration::from_micros(34));
        assert_eq!(totals["unknown"].time, Duration::from_micros(55));
    }
}
