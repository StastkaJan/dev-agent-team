//! Parsing of `claude -p --output-format stream-json` and `codex exec --json` lines into the
//! signals the scheduler cares about: quota state per credential and the job result.

use serde::Deserialize;

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LimitStatus {
    Allowed,
    AllowedWarning,
    Rejected,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct Window {
    pub utilization: f64,
    #[serde(rename = "resetsAt")]
    pub resets_at: i64,
}

#[derive(Debug, Clone, PartialEq, Default, Deserialize)]
pub struct Windows {
    pub five_hour: Option<Window>,
    pub seven_day: Option<Window>,
}

/// `rate_limit_info` of a `rate_limit_event`. Only present for subscription auth.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RateLimitInfo {
    pub status: LimitStatus,
    pub resets_at: Option<i64>,
    /// five_hour | seven_day | seven_day_opus | seven_day_sonnet | overage | …
    pub rate_limit_type: Option<String>,
    pub utilization: Option<f64>,
    #[serde(default)]
    pub unified_windows: Windows,
}

/// Token counts of a whole run, summed over all models it used.
#[derive(Debug, Clone, Copy, PartialEq, Default, serde::Serialize, serde::Deserialize)]
pub struct Tokens {
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_write: u64,
}

impl Tokens {
    pub fn total(&self) -> u64 {
        self.input + self.output + self.cache_read + self.cache_write
    }
}

fn tokens(model_usage: &serde_json::Value) -> Tokens {
    let n = |m: &serde_json::Value, k: &str| m[k].as_u64().unwrap_or(0);
    model_usage.as_object().into_iter().flat_map(|o| o.values()).fold(Tokens::default(), |t, m| Tokens {
        input: t.input + n(m, "inputTokens"),
        output: t.output + n(m, "outputTokens"),
        cache_read: t.cache_read + n(m, "cacheReadInputTokens"),
        cache_write: t.cache_write + n(m, "cacheCreationInputTokens"),
    })
}

/// Per model: `{"<model>": {input, output, cache_read, cache_write, cost_usd}}`.
pub fn per_model(model_usage: &serde_json::Value) -> serde_json::Value {
    let n = |m: &serde_json::Value, k: &str| m[k].as_u64().unwrap_or(0);
    model_usage
        .as_object()
        .into_iter()
        .flatten()
        .map(|(model, m)| {
            (model.clone(), serde_json::json!({
                "input": n(m, "inputTokens"), "output": n(m, "outputTokens"),
                "cache_read": n(m, "cacheReadInputTokens"), "cache_write": n(m, "cacheCreationInputTokens"),
                "cost_usd": m["costUSD"].as_f64().unwrap_or(0.0)}))
        })
        .collect::<serde_json::Map<_, _>>()
        .into()
}

#[derive(Debug, Clone, PartialEq)]
pub enum Signal {
    RateLimit(RateLimitInfo),
    /// Assistant message wrapping an API error. `error` is the CLI's kind,
    /// e.g. `rate_limit`, `authentication_failed`.
    ApiError { error: Option<String>, status: Option<u16>, text: String },
    Result {
        is_error: bool,
        subtype: String,
        cost_usd: f64,
        /// Present when the run used `--json-schema`.
        structured_output: Option<serde_json::Value>,
        text: Option<String>,
        tokens: Tokens,
        models: serde_json::Value,
        /// Turns the run took (Claude's `num_turns`; 0 when not reported).
        turns: u32,
    },
    /// Codex: token counts of the run, after its last `Result`.
    Usage(Tokens),
    Other,
}

#[derive(Deserialize)]
struct Raw {
    #[serde(rename = "type")]
    kind: String,
    rate_limit_info: Option<RateLimitInfo>,
    #[serde(default)]
    is_api_error_message: bool,
    api_error_status: Option<u16>,
    error: Option<String>,
    message: Option<serde_json::Value>,
    subtype: Option<String>,
    is_error: Option<bool>,
    total_cost_usd: Option<f64>,
    num_turns: Option<u32>,
    structured_output: Option<serde_json::Value>,
    result: Option<String>,
    #[serde(default, rename = "modelUsage")]
    model_usage: serde_json::Value,
}

pub fn parse_line(line: &str) -> Signal {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else {
        return Signal::Other;
    };
    if let Some(s) = parse_codex(&v) {
        return s;
    }
    let Ok(raw) = serde_json::from_value::<Raw>(v) else {
        return Signal::Other;
    };
    match raw.kind.as_str() {
        "rate_limit_event" => raw.rate_limit_info.map_or(Signal::Other, Signal::RateLimit),
        "assistant" if raw.is_api_error_message => Signal::ApiError {
            error: raw.error,
            status: raw.api_error_status,
            text: raw.message.as_ref().map(message_text).unwrap_or_default(),
        },
        "result" => Signal::Result {
            is_error: raw.is_error.unwrap_or(false),
            subtype: raw.subtype.unwrap_or_default(),
            cost_usd: raw.total_cost_usd.unwrap_or(0.0),
            structured_output: raw.structured_output,
            text: raw.result,
            tokens: tokens(&raw.model_usage),
            models: per_model(&raw.model_usage),
            turns: raw.num_turns.unwrap_or(0),
        },
        _ => Signal::Other,
    }
}

/// `codex exec --json` events (types Claude never uses). Each agent message is a `Result`, the
/// last one wins; with `--output-schema` the final one is the JSON output. Plain `error` events
/// are retries and warnings: only `turn.failed` ends the run.
fn parse_codex(v: &serde_json::Value) -> Option<Signal> {
    let n = |k: &str| v["usage"][k].as_u64().unwrap_or(0);
    Some(match v["type"].as_str()? {
        "item.completed" if v["item"]["type"] == "agent_message" => {
            let text = v["item"]["text"].as_str().unwrap_or_default();
            Signal::Result {
                is_error: false,
                subtype: "success".into(),
                cost_usd: 0.0,
                structured_output: serde_json::from_str(text).ok().filter(serde_json::Value::is_object),
                text: Some(text.into()),
                tokens: Tokens::default(),
                models: serde_json::Value::Null,
                turns: 0,
            }
        }
        "turn.completed" => Signal::Usage(Tokens {
            input: n("input_tokens").saturating_sub(n("cached_input_tokens")),
            output: n("output_tokens"),
            cache_read: n("cached_input_tokens"),
            cache_write: n("cache_write_input_tokens"),
        }),
        "turn.failed" => {
            let text = v["error"]["message"].as_str().unwrap_or_default().to_string();
            // The message is the API's JSON error body, or prose like "unexpected status 401 …".
            let status = serde_json::from_str::<serde_json::Value>(&text).ok()
                .and_then(|m| m["status"].as_u64())
                .or_else(|| text.split("status ").nth(1)?.get(..3)?.parse().ok())
                .and_then(|s| u16::try_from(s).ok());
            Signal::ApiError { error: None, status, text }
        }
        "thread.started" | "turn.started" | "item.started" | "item.updated" | "item.completed" | "error" => Signal::Other,
        _ => return None,
    })
}

fn message_text(message: &serde_json::Value) -> String {
    message["content"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|block| block["text"].as_str())
        .collect::<Vec<_>>()
        .join("\n")
}

#[derive(Debug, Clone, PartialEq)]
pub enum Quota {
    Ok,
    /// Stop starting new jobs on this credential; running ones may finish.
    Saturating { until: i64 },
    Exhausted { until: i64, window: String },
}

/// Scheduler view of a credential after a rate-limit event. `saturate_at` is the
/// utilization (0..1) of any window at which new jobs stop being assigned.
pub fn quota(info: &RateLimitInfo, saturate_at: f64) -> Quota {
    let windows = [&info.unified_windows.five_hour, &info.unified_windows.seven_day];
    let latest_reset = windows.iter().filter_map(|w| w.as_ref()).map(|w| w.resets_at).max();
    let until = info.resets_at.or(latest_reset).unwrap_or(0);

    if info.status == LimitStatus::Rejected {
        let window = info.rate_limit_type.clone().unwrap_or_else(|| "unknown".into());
        return Quota::Exhausted { until, window };
    }
    let saturated = windows
        .iter()
        .filter_map(|w| w.as_ref())
        .filter(|w| w.utilization >= saturate_at)
        .map(|w| w.resets_at)
        .max();
    match saturated {
        Some(until) => Quota::Saturating { until },
        None => Quota::Ok,
    }
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum ErrorKind {
    Quota,
    /// Credential must be re-created (`invalid` in the pool).
    Auth,
    /// Server-side or network hiccup (5xx, overloaded, dropped connection): retry as-is.
    Transient,
    Other,
}

pub fn classify(error: Option<&str>, status: Option<u16>, text: &str) -> ErrorKind {
    let t = text.to_lowercase();
    match error {
        Some("rate_limit") => ErrorKind::Quota,
        Some("authentication_failed") => ErrorKind::Auth,
        _ if status == Some(429) || t.contains("usage limit") => ErrorKind::Quota,
        _ if status == Some(401) || t.contains("not logged in") => ErrorKind::Auth,
        Some("server_error" | "overloaded_error" | "api_error") => ErrorKind::Transient,
        _ if status.is_some_and(|s| s >= 500)
            || ["econnreset", "etimedout", "connection dropped", "socket hang up", "overloaded"]
                .iter()
                .any(|p| t.contains(p)) =>
        {
            ErrorKind::Transient
        }
        _ => ErrorKind::Other,
    }
}

/// Failures of one kind in a job before it counts as a loop (ADR 0009, TokenEconomizer's
/// failure-loop idea without its model call).
pub const LOOP_AT: u32 = 3;

/// A failure the agent repeated: `pattern` names it for a person and for the next attempt.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Loop {
    pub pattern: String,
    pub times: u32,
}

/// Counts failed tool calls in a job's stream, fed one line at a time: the same call failing
/// (Claude's `is_error` tool results, Codex's non-zero commands) and the same error text from
/// any calls.
#[derive(Debug, Default)]
pub struct LoopWatch {
    /// Tool-use id to its call, until its result arrives.
    pending: std::collections::HashMap<String, String>,
    /// Call to (failures, last error text), in first-failure order.
    calls: Vec<(String, u32, String)>,
    errors: Vec<(String, u32)>,
}

impl LoopWatch {
    pub fn line(&mut self, line: &str) {
        let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else { return };
        if v["type"] == "item.completed" && v["item"]["type"] == "command_execution" {
            let item = &v["item"];
            if item["exit_code"].as_i64().is_some_and(|c| c != 0) {
                let out = item["aggregated_output"].as_str().unwrap_or_default();
                self.failed(format!("Bash: {}", item["command"].as_str().unwrap_or_default()), out);
            }
            return;
        }
        for c in v["message"]["content"].as_array().into_iter().flatten() {
            match c["type"].as_str() {
                Some("tool_use") => {
                    let call = match (c["name"].as_str().unwrap_or_default(), c["input"]["command"].as_str()) {
                        ("Bash", Some(cmd)) => format!("Bash: {cmd}"),
                        (name, _) => format!("{name} {}", c["input"]),
                    };
                    self.pending.insert(c["id"].as_str().unwrap_or_default().into(), call);
                }
                Some("tool_result") => {
                    let call = self.pending.remove(c["tool_use_id"].as_str().unwrap_or_default());
                    if let (Some(call), true) = (call, c["is_error"] == true) {
                        let text = match &c["content"] {
                            serde_json::Value::String(s) => s.clone(),
                            other => message_text(&serde_json::json!({"content": other})),
                        };
                        self.failed(call, &text);
                    }
                }
                _ => {}
            }
        }
    }

    fn failed(&mut self, call: String, error: &str) {
        let (call, error) = (clip(&call, 200), clip(error.trim(), 300));
        match self.calls.iter_mut().find(|c| c.0 == call) {
            Some(c) => { c.1 += 1; c.2 = error.clone(); }
            None => self.calls.push((call, 1, error.clone())),
        }
        if error.is_empty() { return }
        match self.errors.iter_mut().find(|e| e.0 == error) {
            Some(e) => e.1 += 1,
            None => self.errors.push((error, 1)),
        }
    }

    /// Calls that failed `LOOP_AT` times or more, then error texts that repeated across
    /// different calls (an error a reported call already explains isn't named twice).
    pub fn loops(&self) -> Vec<Loop> {
        let calls: Vec<_> = self.calls.iter().filter(|c| c.1 >= LOOP_AT).collect();
        let mut out: Vec<Loop> = calls.iter().map(|c| Loop { pattern: format!("the failing call `{}`", c.0), times: c.1 }).collect();
        out.extend(self.errors.iter().filter(|e| e.1 >= LOOP_AT && !calls.iter().any(|c| c.2 == e.0))
            .map(|e| Loop { pattern: format!("the error `{}`", e.0.lines().find(|l| !l.starts_with("Exit code")).unwrap_or(&e.0)), times: e.1 }));
        out
    }
}

/// `s` cut to at most `max` bytes on a char boundary.
fn clip(s: &str, max: usize) -> String {
    let mut end = s.len().min(max);
    while !s.is_char_boundary(end) { end -= 1; }
    s[..end].to_string()
}
