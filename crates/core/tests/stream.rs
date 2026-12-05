use dat_core::stream::{classify, parse_line, quota, ErrorKind, LimitStatus, Quota, Signal};

fn signals(fixture: &str) -> Vec<Signal> {
    let path = format!("{}/tests/fixtures/{fixture}", env!("CARGO_MANIFEST_DIR"));
    std::fs::read_to_string(path).unwrap().lines().map(parse_line).collect()
}

#[test]
fn captured_allowed_run() {
    let s = signals("allowed.jsonl");
    let Signal::RateLimit(info) = &s[0] else { panic!("{:?}", s[0]) };
    assert_eq!(info.status, LimitStatus::Allowed);
    assert_eq!(info.unified_windows.five_hour.as_ref().unwrap().resets_at, 1792048200);
    assert!(info.unified_windows.seven_day.is_some());
    assert_eq!(quota(info, 0.9), Quota::Ok);
    assert!(matches!(s.last(), Some(Signal::Result { is_error: false, .. })));
}

#[test]
fn warning_saturates_then_weekly_rejection_exhausts() {
    let s = signals("rejected.jsonl");
    let Signal::RateLimit(warn) = &s[0] else { panic!() };
    assert_eq!(quota(warn, 0.9), Quota::Saturating { until: 1792048200 });
    assert_eq!(quota(warn, 0.95), Quota::Ok);

    let Signal::ApiError { error, status, text } = &s[1] else { panic!("{:?}", s[1]) };
    assert_eq!(classify(error.as_deref(), *status, text), ErrorKind::Quota);
    assert_eq!(classify(None, *status, ""), ErrorKind::Quota);

    let Signal::RateLimit(rej) = &s[2] else { panic!() };
    assert_eq!(
        quota(rej, 0.9),
        Quota::Exhausted { until: 1792580400, window: "seven_day".into() }
    );
    assert!(matches!(s[3], Signal::Result { is_error: true, .. }));
}

#[test]
fn garbage_is_other() {
    assert_eq!(parse_line("not json"), Signal::Other);
    assert_eq!(parse_line(r#"{"type":"system","subtype":"init"}"#), Signal::Other);
}

#[test]
fn captured_not_logged_in_is_auth() {
    let s = signals("not_logged_in.jsonl");
    let Signal::ApiError { error, status, text } = &s[0] else { panic!("{:?}", s[0]) };
    assert_eq!(classify(error.as_deref(), *status, text), ErrorKind::Auth);
    // result claims "success" yet is_error: only is_error is trustworthy
    assert!(matches!(&s[1], Signal::Result { is_error: true, subtype, .. } if subtype == "success"));
}

#[test]
fn result_tokens_sum_all_models() {
    let line = r#"{"type":"result","subtype":"success","is_error":false,"total_cost_usd":0.01,
        "modelUsage":{"claude-haiku-5-5":{"inputTokens":2,"outputTokens":121,"cacheReadInputTokens":10,"cacheCreationInputTokens":2934,"costUSD":0.004},
                      "claude-sonnet-5-5":{"inputTokens":5,"outputTokens":7,"cacheReadInputTokens":0,"cacheCreationInputTokens":0}}}"#;
    let Signal::Result { tokens, models, .. } = parse_line(&line.replace('\n', "")) else { panic!() };
    assert_eq!((tokens.input, tokens.output, tokens.cache_read, tokens.cache_write), (7, 128, 10, 2934));
    assert_eq!(tokens.total(), 3079);
    assert_eq!(models["claude-haiku-5-5"]["output"], 121);
    assert_eq!(models["claude-haiku-5-5"]["cost_usd"], 0.004);
    assert_eq!(models["claude-sonnet-5-5"]["cost_usd"], 0.0);
}

#[test]
fn codex_run() {
    let s = signals("codex.jsonl");
    assert_eq!(s[0], Signal::Other);
    let Signal::Result { is_error: false, structured_output: Some(out), .. } = &s[3] else { panic!("{:?}", s[3]) };
    assert_eq!(out["status"], "done");
    let Signal::Usage(t) = &s[4] else { panic!("{:?}", s[4]) };
    assert_eq!((t.input, t.cache_read, t.output), (100, 18000, 55));

    let Signal::ApiError { status, text, .. } = parse_line(r#"{"type":"turn.failed","error":{"message":"{\"error\":{\"type\":\"invalid_request_error\"},\"status\":429}"}}"#)
    else { panic!() };
    assert_eq!(classify(None, status, &text), ErrorKind::Quota);
    let Signal::ApiError { status, .. } = parse_line(r#"{"type":"turn.failed","error":{"message":"unexpected status 401 Unauthorized: bad key"}}"#)
    else { panic!() };
    assert_eq!(status, Some(401));
    let Signal::ApiError { status, text, .. } = parse_line(r#"{"type":"turn.failed","error":{"message":"You’ve hit your usage limit. Upgrade to Pro, or try again at 1:01 PM."}}"#)
    else { panic!() };
    assert_eq!(classify(None, status, &text), ErrorKind::Quota);
    // Prose (an interim message) is a result without output; retries are not errors.
    assert!(matches!(parse_line(r#"{"type":"item.completed","item":{"type":"agent_message","text":"Looking."}}"#),
        Signal::Result { structured_output: None, .. }));
    assert_eq!(parse_line(r#"{"type":"error","message":"Reconnecting... 1/5"}"#), Signal::Other);
}

#[test]
fn a_result_carries_its_turns() {
    let line = r#"{"type":"result","subtype":"error_max_turns","is_error":true,"num_turns":41,"total_cost_usd":0.5}"#;
    let Signal::Result { turns, subtype, .. } = parse_line(line) else { panic!() };
    assert_eq!((turns, subtype.as_str()), (41, "error_max_turns"));
    let Signal::Result { turns, .. } = parse_line(r#"{"type":"result","subtype":"success","is_error":false}"#) else { panic!() };
    assert_eq!(turns, 0, "not reported: 0");
}
