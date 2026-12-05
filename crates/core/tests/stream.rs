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

fn watch(lines: &[String]) -> Vec<dat_core::stream::Loop> {
    let mut w = dat_core::stream::LoopWatch::default();
    lines.iter().for_each(|l| w.line(l));
    w.loops()
}

fn call(id: &str, cmd: &str) -> String {
    serde_json::json!({"type": "assistant", "message": {"content": [{"type": "tool_use", "id": id, "name": "Bash", "input": {"command": cmd}}]}}).to_string()
}

fn result(id: &str, err: bool, text: &str) -> String {
    serde_json::json!({"type": "user", "message": {"content": [{"type": "tool_result", "tool_use_id": id, "is_error": err, "content": text}]}}).to_string()
}

#[test]
fn the_same_call_failing_three_times_is_a_loop() {
    let mut l = vec![];
    for i in 0..3 {
        l.push(call(&format!("t{i}"), "cargo test"));
        l.push(result(&format!("t{i}"), true, &format!("Exit code 101\nfailed at {i}")));
    }
    l.push(call("ok", "ls"));
    l.push(result("ok", false, "a"));
    let loops = watch(&l);
    assert_eq!(loops.len(), 1, "{loops:?}");
    assert_eq!((loops[0].pattern.as_str(), loops[0].times), ("the failing call `Bash: cargo test`", 3));
    assert!(watch(&l[..4]).is_empty(), "two failures are not a loop");
}

#[test]
fn one_error_from_different_calls_is_a_loop_and_successes_do_not_count() {
    let err = "Exit code 128\nfatal: not a git repository";
    let mut l = vec![];
    for (i, cmd) in ["git status", "git log", "git diff"].iter().enumerate() {
        l.push(call(&format!("t{i}"), cmd));
        l.push(result(&format!("t{i}"), true, err));
    }
    let loops = watch(&l);
    assert_eq!(loops, vec![dat_core::stream::Loop { pattern: "the error `fatal: not a git repository`".into(), times: 3 }]);
    let ok: Vec<String> = (0..3).flat_map(|i| [call(&format!("t{i}"), "cargo test"), result(&format!("t{i}"), false, "ok")]).collect();
    assert!(watch(&ok).is_empty());
}

#[test]
fn codex_commands_failing_three_times_are_a_loop() {
    let line = |code: i64| serde_json::json!({"type": "item.completed", "item": {"type": "command_execution", "command": "npm test", "aggregated_output": "boom", "exit_code": code}}).to_string();
    let l = vec![line(1), line(0), line(1), line(2)];
    assert_eq!(watch(&l).first().map(|x| (x.pattern.clone(), x.times)), Some(("the failing call `Bash: npm test`".into(), 3)));
}
