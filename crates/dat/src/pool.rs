//! Credential selection and quota bookkeeping (ARCHITECTURE.md §8).

use crate::config::Credential;
use crate::db::CredState;
use dat_core::stream::{classify, quota, ErrorKind, Quota, Signal};
use std::collections::HashMap;

pub const SATURATE_AT: f64 = 0.9;
const FALLBACK_WAIT_SECS: i64 = 5 * 3600;
/// A rate limit that isn't a used-up plan or budget: an API key's, counted per minute.
const KEY_WAIT_SECS: i64 = 5 * 60;

pub fn usable(s: &CredState, now: i64) -> bool {
    match s.state.as_str() {
        "invalid" => false,
        "exhausted" | "saturating" => s.until.is_some_and(|t| t <= now),
        _ => true,
    }
}

/// Pick a credential for a new job, or None → job waits for quota. `codex`: only OpenAI keys
/// (true) or only Claude logins (false); `None` takes either.
pub fn select(
    creds: &[Credential],
    codex: Option<bool>,
    states: &HashMap<String, CredState>,
    running: &HashMap<String, u32>,
    sticky: Option<&str>,
    now: i64,
) -> Option<String> {
    let busy = |id: &str| running.get(id).copied().unwrap_or(0);
    let free = |c: &Credential| {
        let cap = if c.reserve_for_human { 1 } else { c.max_concurrent };
        codex.is_none_or(|x| x == c.codex) && states.get(&c.id).is_none_or(|s| usable(s, now)) && busy(&c.id) < cap
    };
    let (normal, reserve): (Vec<&Credential>, Vec<&Credential>) =
        creds.iter().filter(|c| free(c)).partition(|c| !c.reserve_for_human);

    if let Some(c) = sticky.and_then(|id| normal.iter().find(|c| c.id == id)) {
        return Some(c.id.clone());
    }
    let last_used = |c: &Credential| states.get(&c.id).and_then(|s| s.last_used_at).unwrap_or(0);
    normal
        .iter()
        .max_by_key(|c| (c.max_concurrent - busy(&c.id), -last_used(c)))
        .or(reserve.first())
        .map(|c| c.id.clone())
}

/// Why waiting brings no login for this provider: none is connected, or every saved one was
/// refused. `None`: one exists and only its quota or a free slot is missing.
pub fn login_problem(creds: &[Credential], codex: bool, states: &HashMap<String, CredState>) -> Option<String> {
    let provider = provider(codex);
    let mine: Vec<&str> = creds.iter().filter(|c| c.codex == codex).map(|c| c.id.as_str()).collect();
    if mine.is_empty() {
        return Some(format!("no {provider} login is connected"));
    }
    mine.iter().all(|id| states.get(*id).is_some_and(|s| s.state == "invalid"))
        .then(|| format!("the saved {provider} login was refused ({})", mine.join(", ")))
}

pub fn provider(codex: bool) -> &'static str {
    if codex { "Codex" } else { "Claude" }
}

/// Utilization as of `now`: a window whose reset has passed is empty again.
pub fn window_now(util: Option<f64>, reset: Option<i64>, now: i64) -> Option<f64> {
    match reset {
        Some(r) if r <= now => Some(0.0),
        _ => util,
    }
}

/// "3h05m" style distance; negative → "now".
pub fn span(secs: i64) -> String {
    if secs <= 0 {
        return "now".into();
    }
    let (d, h, m) = (secs / 86400, secs % 86400 / 3600, secs % 3600 / 60);
    if d > 0 { format!("{d}d{h:02}h") } else if h > 0 { format!("{h}h{m:02}m") } else { format!("{m}m") }
}

/// Fold one stream signal into the credential's state.
pub fn apply(s: &mut CredState, signal: &Signal, now: i64) {
    match signal {
        Signal::RateLimit(info) => {
            let w = &info.unified_windows;
            if let Some(w) = &w.five_hour {
                (s.five_hour, s.five_hour_reset) = (Some(w.utilization), Some(w.resets_at));
            }
            if let Some(w) = &w.seven_day {
                (s.seven_day, s.seven_day_reset) = (Some(w.utilization), Some(w.resets_at));
            }
            s.observed_at = Some(now);
            match quota(info, SATURATE_AT) {
                Quota::Exhausted { until, window } => {
                    s.state = "exhausted".into();
                    s.until = Some(until);
                    s.window = Some(window);
                }
                Quota::Saturating { until } => {
                    s.state = "saturating".into();
                    s.until = Some(until);
                }
                Quota::Ok => {
                    s.state = "available".into();
                    s.until = None;
                    s.window = None;
                }
            }
        }
        Signal::ApiError { error, status, text } => match classify(error.as_deref(), *status, text) {
            ErrorKind::Auth => s.state = "invalid".into(),
            // Usually preceded by a rejected rate_limit_event that set `until`.
            ErrorKind::Quota if s.state != "exhausted" => {
                s.state = "exhausted".into();
                // Only a plan login reports windows (`rate_limit_event`).
                let used_up = s.five_hour.is_some() || s.seven_day.is_some() || text.to_lowercase().contains("usage limit");
                s.until = Some(now + if used_up { FALLBACK_WAIT_SECS } else { KEY_WAIT_SECS });
            }
            _ => {}
        },
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dat_core::stream::parse_line;

    fn cred(id: &str, max: u32, reserve: bool) -> Credential {
        Credential {
            id: id.into(),
            kind: "subscription".into(),
            max_concurrent: max,
            reserve_for_human: reserve,
            enabled: true,
            codex: false,
        }
    }

    fn st(id: &str, state: &str, until: Option<i64>) -> (String, CredState) {
        let s = CredState { id: id.into(), state: state.into(), until, ..Default::default() };
        (id.into(), s)
    }

    #[test]
    fn a_rate_limited_api_key_is_tried_again_in_minutes_a_used_up_plan_in_hours() {
        let limited = |text: &str| parse_line(&serde_json::json!({"type": "assistant", "is_api_error_message": true, "api_error_status": 429,
            "error": "rate_limit", "message": {"role": "assistant", "content": [{"type": "text", "text": text}]}}).to_string());
        for (five_hour, text, wait) in [(None, "rate limit of 400,000 input tokens per minute", 5 * 60),
            (Some(0.4), "rate limited", 5 * 3600), (None, "Claude usage limit reached", 5 * 3600)] {
            let mut s = CredState { state: "available".into(), five_hour, ..Default::default() };
            apply(&mut s, &limited(text), 1000);
            assert_eq!((s.state.as_str(), s.until), ("exhausted", Some(1000 + wait)), "{text}");
        }
    }

    #[test]
    fn selection_rules() {
        let creds = [cred("a", 2, false), cred("b", 3, false), cred("me", 3, true)];
        let none: HashMap<String, CredState> = HashMap::new();
        let idle: HashMap<String, u32> = HashMap::new();
        // most free slots wins
        assert_eq!(select(&creds, None, &none, &idle, None, 0).as_deref(), Some("b"));
        // sticky wins while it has room
        assert_eq!(select(&creds, None, &none, &idle, Some("a"), 0).as_deref(), Some("a"));
        // full credential is skipped even if sticky
        let running = HashMap::from([("a".to_string(), 2)]);
        assert_eq!(select(&creds, None, &none, &running, Some("a"), 0).as_deref(), Some("b"));
        // exhausted until later → skipped; reserve used only as last resort, max 1 job
        let states = HashMap::from([st("a", "exhausted", Some(100)), st("b", "saturating", Some(100))]);
        assert_eq!(select(&creds, None, &states, &idle, None, 50).as_deref(), Some("me"));
        let running = HashMap::from([("me".to_string(), 1)]);
        assert_eq!(select(&creds, None, &states, &running, None, 50), None);
        // reset time passed → usable again
        assert_eq!(select(&creds, None, &states, &idle, None, 100).as_deref(), Some("b"));
        // invalid never comes back on its own
        let states = HashMap::from([st("a", "invalid", None), st("b", "invalid", None)]);
        assert_eq!(select(&creds, None, &states, &idle, None, 1 << 40).as_deref(), Some("me"));
        // Codex models take only OpenAI keys, Claude models only Claude logins
        let creds = [cred("a", 2, false), Credential { codex: true, ..cred("oai", 1, false) }];
        assert_eq!(select(&creds, Some(true), &none, &idle, Some("a"), 0).as_deref(), Some("oai"));
        assert_eq!(select(&creds, Some(false), &none, &HashMap::from([("a".to_string(), 2)]), None, 0), None);
    }

    #[test]
    fn a_login_problem_is_one_that_waiting_does_not_solve() {
        let creds = [cred("a", 2, false), cred("b", 2, false)];
        let none: HashMap<String, CredState> = HashMap::new();
        assert_eq!(login_problem(&[], false, &none).as_deref(), Some("no Claude login is connected"));
        assert_eq!(login_problem(&creds, true, &none).as_deref(), Some("no Codex login is connected"));
        assert_eq!(login_problem(&creds, false, &none), None, "never used yet");
        let states = HashMap::from([st("a", "invalid", None), st("b", "exhausted", Some(100))]);
        assert_eq!(login_problem(&creds, false, &states), None, "b's quota comes back");
        let states = HashMap::from([st("a", "invalid", None), st("b", "invalid", None)]);
        assert_eq!(login_problem(&creds, false, &states).as_deref(), Some("the saved Claude login was refused (a, b)"));
    }

    #[test]
    fn window_helpers() {
        assert_eq!(window_now(Some(0.8), Some(100), 99), Some(0.8));
        assert_eq!(window_now(Some(0.8), Some(100), 100), Some(0.0));
        assert_eq!(window_now(None, None, 5), None);
        assert_eq!((span(-1).as_str(), span(59 * 60).as_str(), span(3 * 3600 + 300).as_str()), ("now", "59m", "3h05m"));
        assert_eq!(span(2 * 86400 + 7200), "2d02h");
    }

    #[test]
    fn apply_signals() {
        let (_, mut s) = st("a", "available", None);
        let warn = parse_line(r#"{"type":"rate_limit_event","rate_limit_info":{"status":"allowed_warning","unifiedWindows":{"five_hour":{"utilization":0.95,"resetsAt":500},"seven_day":{"utilization":0.4,"resetsAt":900}}}}"#);
        apply(&mut s, &warn, 7);
        assert_eq!((s.state.as_str(), s.until, s.five_hour), ("saturating", Some(500), Some(0.95)));
        assert_eq!((s.five_hour_reset, s.seven_day_reset, s.observed_at), (Some(500), Some(900), Some(7)));

        let rejected = parse_line(r#"{"type":"rate_limit_event","rate_limit_info":{"status":"rejected","resetsAt":900,"rateLimitType":"seven_day"}}"#);
        apply(&mut s, &rejected, 0);
        assert_eq!((s.state.as_str(), s.until, s.window.as_deref()), ("exhausted", Some(900), Some("seven_day")));
        // the following 429 keeps the precise reset time
        let err = parse_line(r#"{"type":"assistant","is_api_error_message":true,"error":"rate_limit","message":{"content":[]}}"#);
        apply(&mut s, &err, 0);
        assert_eq!(s.until, Some(900));

        let auth = parse_line(r#"{"type":"assistant","is_api_error_message":true,"error":"authentication_failed","message":{"content":[]}}"#);
        apply(&mut s, &auth, 0);
        assert_eq!(s.state, "invalid");
    }

    #[test]
    fn transient_errors_classified() {
        assert_eq!(classify(Some("server_error"), None, "API Error: Connection dropped (ECONNRESET)"), ErrorKind::Transient);
        assert_eq!(classify(None, Some(529), ""), ErrorKind::Transient);
        assert_eq!(classify(None, None, "socket hang up"), ErrorKind::Transient);
        assert_eq!(classify(None, None, "schema mismatch"), ErrorKind::Other);
    }
}
