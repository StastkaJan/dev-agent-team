use super::*;

#[test]
fn add_writes_overlay_and_token_and_refuses_duplicates() {
    let t = tempfile::tempdir().unwrap();
    let r = t.path();
    add(r, "p", "my-srv", "https://x.test/mcp", "bearer", Some("tok")).unwrap();
    let cfg = load(r, "p").unwrap();
    assert_eq!(cfg.servers["my-srv"].auth, Auth::Bearer("MCP_MY_SRV_TOKEN".into()));
    assert!(std::fs::read_to_string(r.join(".env")).unwrap().contains("MCP_MY_SRV_TOKEN=tok"));
    assert!(add(r, "p", "my-srv", "https://x.test/mcp", "none", None).is_err());
    add(r, "p", "o", "http://y.test/mcp", "oauth", None).unwrap();
    assert!(matches!(load(r, "p").unwrap().servers["o"].auth, Auth::Oauth(_)));
    assert!(add(r, "p", "b", "ftp://x", "none", None).is_err());
}

#[test]
fn allow_replaces_tool_list_of_app_servers_only() {
    let t = tempfile::tempdir().unwrap();
    let r = t.path();
    add(r, "p", "s", "https://x.test/mcp", "none", None).unwrap();
    allow_tools(r, "p", "s", &[("a".into(), false), ("b".into(), true)]).unwrap();
    let tools = load(r, "p").unwrap().servers["s"].tools.clone();
    assert!(!tools["a"].read_only && tools["b"].read_only);
    let g = chat_grant(r, &load(r, "p").unwrap(), &["s".into()]).unwrap();
    assert!(grant_path(r, &g.key).exists());
    allow_tools(r, "p", "s", &[]).unwrap();
    assert!(load(r, "p").unwrap().servers["s"].tools.is_empty());
    assert!(chat_grant(r, &load(r, "p").unwrap(), &["s".into()]).is_err());
    assert!(allow_tools(r, "p", "other", &[]).is_err());
    assert!(chat_grant(r, &load(r, "p").unwrap(), &["nope".into()]).is_err());
}

#[test]
fn callback_decoding_is_byte_safe() {
    assert_eq!(parse_callback("GET /cb?code=%a\u{e9}&state=x HTTP/1.1"), Some(("%a\u{e9}".into(), "x".into())));
    assert_eq!(parse_callback("GET /cb?code=%zz&state=x HTTP/1.1"), Some(("%zz".into(), "x".into())));
    assert_eq!(parse_callback("GET /cb?code=%+1&state=x HTTP/1.1"), Some(("% 1".into(), "x".into())));
}

#[test]
fn callback_error_is_classified() {
    assert_eq!(parse_cb("GET /cb?error=access_denied&error_description=No+thanks&state=s HTTP/1.1"),
        Some(Callback::Error { error: "access_denied".into(), description: Some("No thanks".into()) }));
    assert_eq!(parse_cb("GET /cb?code=c&state=s HTTP/1.1"), Some(Callback::Code { code: "c".into(), state: "s".into(), iss: None }));
    assert_eq!(parse_cb("GET /cb?code=c&state=s&iss=https%3A%2F%2Fa.test HTTP/1.1"),
        Some(Callback::Code { code: "c".into(), state: "s".into(), iss: Some("https://a.test".into()) }));
}

#[test]
fn parses_callback() {
    assert_eq!(parse_callback("GET /cb?code=abc&state=x%2Fy HTTP/1.1\r\n"), Some(("abc".into(), "x/y".into())));
    assert_eq!(parse_callback("GET /other HTTP/1.1\r\n"), None);
    assert_eq!(parse_callback("GET /cb?code=a%2&state=s HTTP/1.1\r\n"), Some(("a%2".into(), "s".into())));
}

fn cfg() -> GatewayConfig {
    serde_yaml::from_str("servers:\n  loki:\n    url: http://x\n    auth: {bearer: MCP_LOKI_TOKEN}\n    tools: {q: {}, l: {}}\nprefetch:\n  snap: [{as: a, server: loki, tool: q}]").unwrap()
}

#[test]
fn resolves_and_validates() {
    let mut a = crate::config::test_agent("log_checker");
    a.mcp = vec![("loki".into(), "*".into())];
    a.prefetch = Some("snap".into());
    assert_eq!(resolve_tools(&cfg(), &a).unwrap()["loki"], ["l", "q"]);
    a.mcp = vec![("loki".into(), "nope".into())];
    assert!(resolve_tools(&cfg(), &a).unwrap_err().to_string().contains("log_checker: unknown MCP server/tool loki:nope"));
    a.mcp = vec![];
    a.prefetch = Some("missing".into());
    assert!(resolve_tools(&cfg(), &a).is_err());
    let problems = validate(&cfg(), &Default::default());
    assert!(problems.iter().any(|p| p.contains("MCP_LOKI_TOKEN")));
}

#[test]
fn layered_mcp_yaml() {
    let d = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(d.path().join("profiles/p")).unwrap();
    std::fs::create_dir_all(d.path().join("config/local/p")).unwrap();
    std::fs::write(d.path().join("profiles/p/mcp.yaml"), "servers:\n  loki: {url: http://team, tools: {q: {}}}").unwrap();
    std::fs::write(d.path().join("config/local/p/mcp.yaml"), "servers:\n  loki: {url: http://mine}").unwrap();
    assert_eq!(load(d.path(), "p").unwrap().servers["loki"].url, "http://mine");
    assert!(load(d.path(), "none").unwrap().servers.is_empty());
}

#[test]
fn gateway_args_are_hardened() {
    let a = gateway_args(Path::new("/r"), "1000:1000", "sha256:abc").join(" ");
    for want in ["--user 1000:1000", "--read-only", "--cap-drop ALL", "--security-opt no-new-privileges",
        "--memory 512m", "--cpus 1", "--network dat-mcp-out", "-p 127.0.0.1:8781:8781", "-v /r/data/mcp/etc:/etc/dat-mcp:ro",
        "-v /r/data/mcp/grants:/grants:ro", "-v /r/data/mcp/oauth:/oauth:rw", "-v /r/data/mcp/audit:/audit:rw",
        "--label dat.mcp.image=sha256:abc", "--restart unless-stopped", "-p 127.0.0.1:8782:8080",
        "--label dat.mcp.layout=2"] {
        assert!(a.contains(want), "{want}");
    }
    assert!(!a.contains(" -e "), "no env: secrets live in etc/");
    assert!(!a.contains("0.0.0.0:"), "loopback only");
}

#[test]
fn an_older_gateway_layout_is_outdated() {
    assert_eq!(parse_inspect("sha256:a|2|true\n"), ("sha256:a".into(), "2".into(), true));
    assert_eq!(parse_inspect("sha256:a||false"), ("sha256:a".into(), String::new(), false));
    assert_eq!(parse_inspect(""), (String::new(), String::new(), false));
    assert!(!outdated("", "", "sha256:a"), "no gateway yet: nothing to replace");
    assert!(!outdated("sha256:a", "2", "sha256:a"));
    assert!(outdated("sha256:a", "", "sha256:a"), "a gateway without the 8782 port");
    assert!(outdated("sha256:old", "2", "sha256:a"));
}

#[test]
fn grants_and_sweep() {
    let d = tempfile::tempdir().unwrap();
    let g = |exp| dat_core::mcp::Grant { job: "j".into(), role: "r".into(), tools: Default::default(), max_calls: 1, expires: exp };
    write_grant(d.path(), "live", &g(200)).unwrap();
    write_grant(d.path(), "dead", &g(50)).unwrap();
    assert!(write_grant(d.path(), "../x", &g(200)).is_err());
    assert_eq!(sweep_expired_grants(d.path(), 100).unwrap(), 1);
    assert!(d.path().join("data/mcp/grants/live.json").exists());
    assert!(!d.path().join("data/mcp/grants/dead.json").exists());
}

#[test]
fn relative_prefetch_times() {
    let l: dat_core::mcp::Limits = serde_json::from_value(serde_json::json!({"time_range":
        {"start": "start", "end": "end", "unit": "ns", "max": "6h", "default": "1h"}})).unwrap();
    let args = serde_json::json!({"start": "-7d", "end": "now", "query": "q"}).as_object().unwrap().clone();
    let r = resolve_relative(&args, &l, 1_000_000);
    assert_eq!(r["end"], "1000000000000000");
    assert_eq!(r["start"], ((1_000_000 - 7 * 86400) as i128 * 1_000_000_000).to_string());
    assert_eq!(r["query"], "q");
}

#[test]
fn rfc3339_formatting() {
    assert_eq!(time_rfc3339(0), "1970-01-01T00:00:00Z");
    assert_eq!(time_rfc3339(1_800_000_000), "2027-01-15T08:00:00Z");
}

#[test]
fn host_token_is_created_once_with_0600() {
    use std::os::unix::fs::PermissionsExt;
    let d = tempfile::tempdir().unwrap();
    let t = host_token(d.path()).unwrap();
    assert_eq!(t.len(), 32);
    assert_eq!(host_token(d.path()).unwrap(), t);
    let m = std::fs::metadata(d.path().join("data/mcp/etc/host.token")).unwrap().permissions().mode();
    assert_eq!(m & 0o777, 0o600);
}

#[test]
fn connect_errors_benign_only_when_already_attached() {
    assert!(connect_benign("Error response from daemon: endpoint with name dat-mcp already exists in network dat-agents"));
    assert!(!connect_benign("Error response from daemon: No such container: dat-mcp"));
}

#[test]
fn resolved_config_covers_every_set() {
    let c: GatewayConfig = serde_yaml::from_str("servers:\n  l:\n    url: http://x\n    tools:\n      q: {limits: {time_range: {start: s, end: e, unit: s, max: 6h, default: 1h}}}\nprefetch:\n  a: [{as: x, server: l, tool: q, args: {s: -1h, e: now}}]\n  b: [{as: y, server: l, tool: q, args: {s: -2h}}]").unwrap();
    let r = resolved_config(&c, 10_000);
    assert_eq!(r.prefetch["a"][0].args["s"], "6400");
    assert_eq!(r.prefetch["a"][0].args["e"], "10000");
    assert_eq!(r.prefetch["b"][0].args["s"], "2800");
}

#[test]
fn validate_reports_timeout_and_ca_file() {
    let d = tempfile::tempdir().unwrap();
    let mut c = cfg();
    let secrets: HashMap<String, String> = [("MCP_LOKI_TOKEN".to_string(), "t".to_string())].into();
    assert!(validate(&c, &secrets).is_empty());
    let loki = c.servers.get_mut("loki").unwrap();
    loki.timeout_secs = 60;
    loki.ca_file = Some(d.path().join("missing.pem").display().to_string());
    let p = validate(&c, &secrets).join("; ");
    assert!(p.contains("loki: timeout_secs 60 must be below the Claude CLI's ~60 s tool timeout"), "{p}");
    assert!(p.contains("loki: ca_file") && p.contains("missing.pem"), "{p}");
    std::fs::write(d.path().join("missing.pem"), "not pem").unwrap();
    assert!(validate(&c, &secrets).join("; ").contains("no PEM certificate"));
}

#[test]
fn ca_file_is_profile_relative_and_copied_by_name() {
    let d = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(d.path().join("profiles/p")).unwrap();
    std::fs::create_dir_all(d.path().join("config/local/p")).unwrap();
    std::fs::write(d.path().join("profiles/p/mcp.yaml"),
        "servers:\n  a: {url: http://a, ca_file: team.pem, tools: {q: {}}}\n  b: {url: http://b, ca_file: mine.pem, tools: {q: {}}}\n  c: {url: http://c, ca_file: /etc/ssl/x.pem, tools: {q: {}}}").unwrap();
    std::fs::write(d.path().join("config/local/p/mine.pem"), "x").unwrap();
    let c = load(d.path(), "p").unwrap();
    assert_eq!(c.servers["a"].ca_file.as_deref(), Some(d.path().join("profiles/p/team.pem").to_str().unwrap()));
    assert_eq!(c.servers["b"].ca_file.as_deref(), Some(d.path().join("config/local/p/mine.pem").to_str().unwrap()));
    assert_eq!(c.servers["c"].ca_file.as_deref(), Some("/etc/ssl/x.pem"));
    let r = resolved_config(&c, 0);
    assert_eq!(r.servers["a"].ca_file.as_deref(), Some("a.ca.pem"));
    assert_eq!(r.servers["c"].ca_file.as_deref(), Some("c.ca.pem"));
}

#[tokio::test]
async fn settle_waits_only_for_not_connected_yet() {
    let (loki, other) = ("loki".to_string(), "other".to_string());
    let ms = std::time::Duration::from_millis;
    let calls = std::sync::atomic::AtomicUsize::new(0);
    let labels = |n: usize| -> BTreeMap<String, String> {
        let l = if n < 2 { NOT_CONNECTED } else { "ok" };
        [("loki".to_string(), l.to_string()), ("other".to_string(), NOT_CONNECTED.to_string())].into()
    };
    let fetch = || { let n = calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst); async move { Ok(labels(n)) } };
    let h = settle(&[&loki], fetch, ms(1), ms(1000)).await.unwrap();
    assert_eq!(h["loki"], "ok");
    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 3);
    // an unneeded server never delays; a real down reason is final at once
    calls.store(5, std::sync::atomic::Ordering::SeqCst);
    let fetch = || { let n = calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst); async move { Ok(labels(n)) } };
    settle(&[&loki], fetch, ms(1), ms(1000)).await.unwrap();
    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 6);
    // gives up after max with the last answer
    let fetch = || async { Ok(labels(0)) };
    let h = settle(&[&other], fetch, ms(5), ms(20)).await.unwrap();
    assert_eq!(h["other"], NOT_CONNECTED);
    assert_eq!(unhealthy(&[&loki, &other], &labels(0)), [format!("loki ({NOT_CONNECTED})"), format!("other ({NOT_CONNECTED})")]);
}

#[tokio::test]
async fn status_without_servers_or_gateway_touches_nothing() {
    let d = tempfile::tempdir().unwrap();
    assert!(status(d.path(), &GatewayConfig::default()).await.is_empty());
    // servers but no host token: the gateway was never set up
    let s = status(d.path(), &cfg()).await;
    assert_eq!(s["loki"], GATEWAY_DOWN);
    assert!(!d.path().join("data").exists(), "status must not create files");
    let live: BTreeMap<String, String> = [("loki".to_string(), "ok".to_string()), ("gone".to_string(), "ok".to_string())].into();
    let l = status_labels(&cfg(), Some(&live));
    assert_eq!(l.len(), 1);
    assert_eq!(l["loki"], "ok");
}

#[test]
fn sweep_skips_tmp_and_pending_marker_reads() {
    let d = tempfile::tempdir().unwrap();
    let gd = d.path().join("data/mcp/grants");
    std::fs::create_dir_all(&gd).unwrap();
    std::fs::write(gd.join("x.tmp"), "partial").unwrap();
    assert_eq!(sweep_expired_grants(d.path(), 100).unwrap(), 0);
    assert!(gd.join("x.tmp").exists());
    assert_eq!(restart_pending(d.path()), None);
    std::fs::write(d.path().join("data/mcp/restart_pending"), "sha256:n\n").unwrap();
    assert_eq!(restart_pending(d.path()).as_deref(), Some("sha256:n"));
}

fn grant_agent() -> crate::config::Agent {
    let mut a = crate::config::test_agent("lead");
    a.timeout_secs = 600;
    a.mcp_max_calls = 7;
    a
}

#[test]
fn a_worker_grant_is_recorded_first_and_lives_only_from_the_jobs_start() {
    use std::os::unix::fs::PermissionsExt;
    let d = tempfile::tempdir().unwrap();
    let tools: BTreeMap<String, Vec<String>> = [("loki".to_string(), vec!["q".to_string()])].into();
    let m = worker_grant(d.path(), &cfg(), "K-1-lead-ab", &grant_agent(), &tools).unwrap();
    let id = m.grant.clone().unwrap();
    assert!(valid_grant_id(&id) && m.endpoint.is_none() && m.servers == ["loki"]);
    let rec = d.path().join(format!("data/mcp/worker/{id}.json"));
    assert_eq!(std::fs::metadata(&rec).unwrap().permissions().mode() & 0o777, 0o600);
    assert!(!grant_path(d.path(), &m.key).exists(), "no live grant while the job is queued");
    let timeout = cfg().servers["loki"].timeout_secs;
    let g = load_worker_grant(d.path(), &id).unwrap();
    assert!(!format!("{g:?}").contains(&m.key), "Debug leaves out the key");
    assert_eq!((g.expires, g.max_calls, g.deadlines["loki"]), (None, 7, timeout + 30));
    bind_worker_grant(d.path(), &id, "op1").unwrap();
    bind_worker_grant(d.path(), &id, "op1").unwrap();
    assert!(bind_worker_grant(d.path(), &id, "op2").is_err(), "a grant serves one op");
    let started = 1_000_000;
    let g = activate_worker_grant(d.path(), &id, started).unwrap();
    assert_eq!(g.expires, Some(started + 600 + 300), "expiry runs from the start, not the creation");
    let file: dat_core::mcp::Grant = serde_json::from_slice(&std::fs::read(grant_path(d.path(), &m.key)).unwrap()).unwrap();
    assert_eq!((file.job.as_str(), file.max_calls, file.expires), ("K-1-lead-ab", 7, started + 900));
    // Again (a restart, a second call): the same expiry, and a lost grant file comes back.
    std::fs::remove_file(grant_path(d.path(), &m.key)).unwrap();
    assert_eq!(activate_worker_grant(d.path(), &id, started + 50).unwrap().expires, Some(started + 900));
    assert!(grant_path(d.path(), &m.key).exists());
    assert_eq!(revoke_worker_op(d.path(), "op1"), 1);
    assert!(!grant_path(d.path(), &m.key).exists() && !rec.exists());
    assert_eq!(revoke_worker_op(d.path(), "op1"), 0);
}

#[test]
fn a_revoke_that_cannot_delete_the_grant_file_keeps_the_record() {
    use std::os::unix::fs::PermissionsExt;
    if rustix::process::geteuid().is_root() {
        eprintln!("skipped: root deletes from a 0500 directory");
        return;
    }
    let d = tempfile::tempdir().unwrap();
    let tools: BTreeMap<String, Vec<String>> = [("loki".to_string(), vec!["q".to_string()])].into();
    let m = worker_grant(d.path(), &cfg(), "j1", &grant_agent(), &tools).unwrap();
    let id = m.grant.clone().unwrap();
    bind_worker_grant(d.path(), &id, "op1").unwrap();
    activate_worker_grant(d.path(), &id, crate::db::now() as u64).unwrap();
    // An in-flight write of the same op is not a record.
    let rec = d.path().join(format!("data/mcp/worker/{id}.json"));
    std::fs::copy(&rec, rec.with_extension("tmp")).unwrap();
    let grants = d.path().join("data/mcp/grants");
    std::fs::set_permissions(&grants, std::fs::Permissions::from_mode(0o500)).unwrap();
    assert_eq!(revoke_worker_op(d.path(), "op1"), 0);
    assert!(rec.exists() && rec.with_extension("tmp").exists(), "the record stays so a later revoke retries");
    std::fs::set_permissions(&grants, std::fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(revoke_worker_op(d.path(), "op1"), 1);
    assert!(!grant_path(d.path(), &m.key).exists() && !rec.exists());
}

#[test]
fn a_worker_grant_for_an_unknown_server_is_refused() {
    let d = tempfile::tempdir().unwrap();
    let tools: BTreeMap<String, Vec<String>> = [("nope".to_string(), vec!["q".to_string()])].into();
    assert!(worker_grant(d.path(), &cfg(), "j1", &grant_agent(), &tools).is_err());
}

#[test]
fn worker_grant_records_are_swept() {
    let d = tempfile::tempdir().unwrap();
    let tools: BTreeMap<String, Vec<String>> = [("loki".to_string(), vec!["q".to_string()])].into();
    let live = worker_grant(d.path(), &cfg(), "j1", &grant_agent(), &tools).unwrap().grant.unwrap();
    let ended = worker_grant(d.path(), &cfg(), "j2", &grant_agent(), &tools).unwrap().grant.unwrap();
    let queued = worker_grant(d.path(), &cfg(), "j3", &grant_agent(), &tools).unwrap().grant.unwrap();
    let now = crate::db::now() as u64;
    activate_worker_grant(d.path(), &live, now).unwrap();
    activate_worker_grant(d.path(), &ended, now - 2000).unwrap();
    sweep_expired_grants(d.path(), now).unwrap();
    assert!(load_worker_grant(d.path(), &live).is_ok() && load_worker_grant(d.path(), &queued).is_ok());
    assert!(load_worker_grant(d.path(), &ended).is_err());
    // Created over 7 days ago but started and unexpired: kept.
    let old = worker_grant(d.path(), &cfg(), "j4", &grant_agent(), &tools).unwrap().grant.unwrap();
    let mut g = load_worker_grant(d.path(), &old).unwrap();
    g.created = now - 8 * 86400;
    save_worker_grant(d.path(), &old, &g).unwrap();
    activate_worker_grant(d.path(), &old, now).unwrap();
    sweep_expired_grants(d.path(), now).unwrap();
    assert!(load_worker_grant(d.path(), &old).is_ok(), "an old record that is live stays");
    sweep_expired_grants(d.path(), now + 8 * 86400).unwrap();
    assert!(load_worker_grant(d.path(), &queued).is_err(), "a job that never started for 7 days");
    assert!(load_worker_grant(d.path(), "../x").is_err() && !valid_grant_id("g12"));
}
