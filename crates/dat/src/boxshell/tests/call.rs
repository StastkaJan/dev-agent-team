use super::*;

/// Codex review: a newline-free line past `MAX_STREAM` whose secrets shrink to `[redacted]`,
/// then a secret split across the forced flush, fed in 8 KiB reads like `stack::shell`'s.
#[test]
fn a_forced_flush_never_splits_a_secret() {
    let secret = "glpat-abcdefghijklmnopqrstuvwxyz1234567890";
    let (tx, mut rx) = unbounded_channel();
    let mut out = Out { red: LineRedactor::new(vec![secret.into()]), tx, bytes: 0, held: 0, sent: 0, cut: false };
    let split = MAX_STREAM + 8192;
    let mut data = secret.repeat((split - 8) / secret.len()).into_bytes();
    data.resize(split - 8, b'x');
    data.extend(secret.as_bytes());
    data.extend(b" tail\n");
    for c in data.chunks(8192) { out.push(c); }
    out.finish();
    let mut got = String::new();
    while let Ok(l) = rx.try_recv() { got.push_str(serde_json::from_str::<Value>(&l).unwrap()["out"].as_str().unwrap()); }
    assert!(!got.contains(secret) && !got.contains("glpat-"), "secret leaked");
    assert!(got.ends_with("x[redacted] tail\n"), "{}", &got[got.len().saturating_sub(40)..]);
}

#[test]
fn progress_events_reach_the_sink_scrubbed() {
    let (t, events) = target(Path::new("/nowhere"), "");
    let (tx, _rx) = unbounded_channel();
    let sink = progress_sink(t.sink.clone(), tx, vec!["glpat-abcdefgh12345".into()]);
    sink("box_failed", json!({"error": "prepare failed:\nTOKEN=glpat-abcdefgh12345", "phases": [["prepare", 1.0]]}));
    assert_eq!(events.lock().unwrap()[0].1["error"], "prepare failed:\nTOKEN=[redacted]");
}

/// The agent's real client, gateway, and configured runtime, without calling an LLM.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires Docker, node:20, and the DAT agent network"]
async fn plain_checks_use_the_real_runtime_and_restore_protected_files() {
    let wt = repo();
    let (mut t, _) = target(wt.path(), "");
    t.repo.stack = None;
    t.repo.image = "node:20".into();
    t.repo.commands.lint = Some("node -p process.version".into());
    t.repo.commands.typecheck = Some("node -e 'console.error(\"TS2322: actual compiler output\"); process.exit(1)'".into());
    t.repo.commands.test = Some("printf changed > tests/a.php".into());
    t.repo.commands.build = Some("node -e 'setTimeout(() => {}, 60000)'".into());
    std::fs::create_dir_all(t.root.join("data/proxy/allow")).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let sock = dir.path().join("box.sock");
    let s = spec(&t, &["tests"]);
    let gw = Gateway::start(&sock, "plain-check".into(), t, s).await.unwrap();
    let client = concat!(env!("CARGO_MANIFEST_DIR"), "/../../images/agent-base/dat-box");
    let command = async |name: &str| node_dat_box(client).args(["--", name])
        .env("DAT_BOX_SOCK", &sock).output().await.unwrap();
    let out = command("lint").await;
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(String::from_utf8_lossy(&out.stdout).contains("v20."), "the repo image, not the agent's Node version");
    let out = command("typecheck").await;
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stdout).contains("TS2322: actual compiler output"));
    assert!(command("test").await.status.success());
    assert_eq!(std::fs::read_to_string(wt.path().join("tests/a.php")).unwrap(), "A");
    for rejected in ["setup", "setup_host", "echo arbitrary", "typecheck; echo injected"] {
        let out = command(rejected).await;
        assert!(!out.status.success());
        assert!(String::from_utf8_lossy(&out.stderr).contains("unknown or unconfigured check"));
    }
    let out = node_dat_box(client).args(["--timeout", "1", "--", "build"])
        .env("DAT_BOX_SOCK", &sock).output().await.unwrap();
    assert_eq!(out.status.code(), Some(124), "timed-out check is killed and reported");
    gw.shutdown().await.unwrap();
    assert!(!shell_marker(wt.path()).exists());
}

/// The image's `dat-box` as a job runs it: from `/work/src` (this host has no /work).
fn node_dat_box(client: &str) -> tokio::process::Command {
    let mut c = tokio::process::Command::new("node");
    c.args(["-e", &format!("process.cwd = () => '/work/src'; process.argv.splice(1, 0, 'dat-box'); require({client:?})"), "--"]);
    c
}

/// The image's `dat-box` client against a real gateway (fake runner); skipped without node.
#[tokio::test(flavor = "multi_thread")]
async fn node_client_through_a_real_gateway() {
    if std::process::Command::new("node").arg("--version").output().is_err() {
        eprintln!("skipped: node is not on PATH");
        return;
    }
    let client = concat!(env!("CARGO_MANIFEST_DIR"), "/../../images/agent-base/dat-box");
    let wt = repo();
    let seen = Arc::new(Mutex::new(vec![]));
    let s = seen.clone();
    let run = runner(move |mut c| {
        s.lock().unwrap().push((c.command.clone(), c.service.clone(), c.timeout));
        Box::pin(async move {
            (c.on_out)(b"hello ");
            (c.on_out)(b"world\n");
            if c.command.contains("tests") { std::fs::write(c.target.wt.join("tests/a.php"), "hacked").unwrap(); }
            ok(3)
        })
    });
    let (gw, sock, events, _d) = start(wt.path(), "", &["tests"], run).await;
    let dat_box = |args: &[&str]| node_dat_box(client).args(args).env("DAT_BOX_SOCK", &sock).output();
    let out = dat_box(&["--service", "db", "--timeout", "5", "--", "echo", "hi"]).await.unwrap();
    assert_eq!(String::from_utf8_lossy(&out.stdout), "hello world\n");
    assert_eq!(out.status.code(), Some(3), "{}", String::from_utf8_lossy(&out.stderr));
    let out = dat_box(&["--", "echo x > tests/a.php"]).await.unwrap();
    assert_eq!(out.status.code(), Some(3));
    assert!(String::from_utf8_lossy(&out.stderr).contains("reverted read-only files: tests/a.php"), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(std::fs::read_to_string(wt.path().join("tests/a.php")).unwrap(), "A");
    assert_eq!(*seen.lock().unwrap(), [("echo hi".to_string(), Some("db".to_string()), Duration::from_secs(5)),
        ("echo x > tests/a.php".to_string(), None, Duration::from_secs(480))]);
    assert_eq!(box_exec(&events).len(), 2);
    // Run outside /work, the call still runs (from the checkout's mount).
    let out = tokio::process::Command::new("node").arg(client).args(["--", "true"]).current_dir("/").env("DAT_BOX_SOCK", &sock).output().await.unwrap();
    assert_eq!(out.status.code(), Some(3), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(box_exec(&events).len(), 3);
    gw.shutdown().await.unwrap();
    let out = dat_box(&["--", "true"]).await.unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("dat-box isn't available in this job"));
}

#[tokio::test]
async fn call_round_trip() {
    let wt = repo();
    let run = runner(|mut c| Box::pin(async move { (c.on_out)(b"x\n"); ok(0) }));
    let (_gw, sock, events, _d) = start(wt.path(), "", &[], run).await;
    let lines = call(&sock, json!({"command": "echo x", "service": null, "timeout": null})).await;
    assert_eq!(lines[0], json!({"out": "x\n"}));
    let last = lines.last().unwrap();
    assert_eq!((last["exit"].clone(), last["timed_out"].clone(), last["error"].clone()), (json!(0), json!(false), Value::Null));
    assert_eq!(last["reverted"], json!([]));
    let ev = box_exec(&events);
    assert_eq!(ev.len(), 1, "{ev:?}");
    assert_eq!((ev[0]["exit"].clone(), ev[0]["job_id"].clone(), ev[0]["command"].clone()), (json!(0), json!("job-1"), json!("echo x")));
    assert_eq!(ev[0]["output_bytes"], json!(2));
    assert!(ev[0].get("out").is_none() && !ev[0].to_string().contains("x\\n"), "{}", ev[0]);
}

#[tokio::test]
async fn timeout_is_clamped() {
    let wt = repo();
    let seen = Arc::new(Mutex::new(vec![]));
    let s = seen.clone();
    let run = runner(move |c| { s.lock().unwrap().push(c.timeout); Box::pin(async { ok(0) }) });
    let (_gw, sock, _ev, _d) = start(wt.path(), "", &[], run).await;
    call(&sock, json!({"command": "true", "timeout": 99999})).await;
    call(&sock, json!({"command": "true", "timeout": null})).await;
    call(&sock, json!({"command": "true", "timeout": 5})).await;
    assert_eq!(*seen.lock().unwrap(), [MAX_TIMEOUT, DEFAULT_TIMEOUT, Duration::from_secs(5)]);
    assert_eq!((DEFAULT_TIMEOUT.as_secs(), MAX_TIMEOUT.as_secs()), (600, 1800));
}

#[tokio::test]
async fn output_capped_at_one_mib() {
    let wt = repo();
    let run = runner(|mut c| Box::pin(async move {
        let line = [b"a".repeat(1023), b"\n".to_vec()].concat();
        for _ in 0..5 * 1024 { (c.on_out)(&line); }
        ok(0)
    }));
    let (_gw, sock, events, _d) = start(wt.path(), "", &[], run).await;
    let lines = call(&sock, json!({"command": "cat dump"})).await;
    let notes = lines.iter().filter(|l| l["out"].as_str().is_some_and(|s| s.contains("output truncated"))).count();
    assert_eq!(notes, 1);
    let data: usize = lines.iter().filter_map(|l| l["out"].as_str()).filter(|s| !s.contains("output truncated")).map(str::len).sum();
    assert!(data <= MAX_STREAM, "{data}");
    assert_eq!(lines.last().unwrap()["exit"], json!(0));
    assert_eq!(box_exec(&events)[0]["output_bytes"], json!(5 * 1024 * 1024));
}

#[tokio::test]
async fn output_without_newlines_is_capped_too() {
    let wt = repo();
    let run = runner(|mut c| Box::pin(async move {
        for _ in 0..3 * 1024 { (c.on_out)(&[b'z'; 1024]); }
        ok(0)
    }));
    let (_gw, sock, _ev, _d) = start(wt.path(), "", &[], run).await;
    let lines = call(&sock, json!({"command": "cat bin"})).await;
    let data: usize = lines.iter().filter_map(|l| l["out"].as_str()).filter(|s| !s.contains("output truncated")).map(str::len).sum();
    assert!(data <= MAX_STREAM && data > 0, "{data}");
    assert!(outs(&lines).contains("output truncated"));
}

#[tokio::test]
async fn secret_never_reaches_client_or_event() {
    use std::os::unix::fs::PermissionsExt;
    let wt = repo();
    let secret = "s3cr3tTokenValue42xyz";
    let fdir = tempfile::tempdir().unwrap();
    let from = fdir.path().join("box.env");
    std::fs::write(&from, format!("API_TOKEN={secret}\n")).unwrap();
    std::fs::set_permissions(&from, std::fs::Permissions::from_mode(0o600)).unwrap();
    let s = secret.to_string();
    let run = runner(move |mut c| { let s = s.clone(); Box::pin(async move {
        // Split across chunks, then again in a box error.
        (c.on_out)(format!("token={}", &s[..5]).as_bytes());
        (c.on_out)(format!("{}\n", &s[5..]).as_bytes());
        anyhow::bail!("failed with {s}")
    }) });
    let extra = format!(", files: [{{path: .env.local, from: {}}}]", from.display());
    let (_gw, sock, events, _d) = start(wt.path(), &extra, &[], run).await;
    let lines = call(&sock, json!({"command": format!("curl -H 'x: {secret}' host")})).await;
    let all = serde_json::to_string(&lines).unwrap();
    assert!(!all.contains(secret) && !all.contains("s3cr3"), "{all}");
    assert!(outs(&lines).contains("[redacted]"), "{all}");
    let ev = serde_json::to_string(&events.lock().unwrap().iter().map(|(_, v)| v.clone()).collect::<Vec<_>>()).unwrap();
    assert!(!ev.contains(secret), "{ev}");
    assert!(box_exec(&events)[0]["command"].as_str().unwrap().contains("[redacted]"));
}

#[tokio::test]
async fn long_command_is_cut_in_the_event() {
    let wt = repo();
    let run = runner(|_| Box::pin(async { ok(0) }));
    let (_gw, sock, events, _d) = start(wt.path(), "", &[], run).await;
    call(&sock, json!({"command": "é".repeat(800)})).await;
    assert_eq!(box_exec(&events)[0]["command"].as_str().unwrap().chars().count(), 500);
}

#[tokio::test(flavor = "multi_thread")]
async fn concurrent_calls_queue() {
    let wt = repo();
    let held = Arc::new(tokio::sync::Mutex::new(()));
    let run = runner(move |mut c| { let held = held.clone(); Box::pin(async move {
        let _g = held.lock().await;
        tokio::time::sleep(Duration::from_secs(1)).await;
        (c.on_out)(b"done\n");
        ok(0)
    }) });
    let (_gw, sock, _ev, _d) = start(wt.path(), "", &[], run).await;
    let t0 = Instant::now();
    let (a, b) = tokio::join!(call(&sock, json!({"command": "a"})), call(&sock, json!({"command": "b"})));
    assert!(t0.elapsed() >= Duration::from_secs(2), "{:?}", t0.elapsed());
    for l in [a, b] {
        assert_eq!(outs(&l), "done\n");
        assert_eq!((l.last().unwrap()["exit"].clone(), l.last().unwrap()["error"].clone()), (json!(0), Value::Null));
    }
}

struct Flag(Arc<std::sync::atomic::AtomicBool>);
impl Drop for Flag {
    fn drop(&mut self) { self.0.store(true, std::sync::atomic::Ordering::SeqCst); }
}

#[tokio::test]
async fn disconnect_cancels() {
    let wt = repo();
    let dropped = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let d = dropped.clone();
    let run = runner(move |mut c| { let d = d.clone(); Box::pin(async move {
        let _f = Flag(d);
        (c.on_out)(b"first\n");
        tokio::time::sleep(Duration::from_secs(30)).await;
        ok(0)
    }) });
    let (_gw, sock, events, _d) = start(wt.path(), "", &[], run).await;
    let (r, mut w) = UnixStream::connect(&sock).await.unwrap().into_split();
    w.write_all(b"{\"command\":\"sleep 30\"}\n").await.unwrap();
    let mut lines = BufReader::new(r).lines();
    assert!(lines.next_line().await.unwrap().unwrap().contains("first"));
    drop((lines, w));
    let t0 = Instant::now();
    while !dropped.load(std::sync::atomic::Ordering::SeqCst) {
        assert!(t0.elapsed() < Duration::from_secs(1), "run future not dropped");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(box_exec(&events)[0]["exit"], Value::Null);
}

#[tokio::test]
async fn box_progress_reaches_client() {
    let wt = repo();
    let run = runner(|mut c| Box::pin(async move {
        (c.target.sink)("box_waiting", json!({"reason": "memory"}));
        (c.target.sink)("box_up", json!({"waited_secs": 1}));
        (c.on_out)(b"cmd\n");
        ok(0)
    }));
    let (_gw, sock, events, _d) = start(wt.path(), "", &[], run).await;
    let lines = call(&sock, json!({"command": "x"})).await;
    assert_eq!(&lines[..3], &[json!({"out": "[dat] waiting for box capacity…\n"}), json!({"out": "[dat] box up\n"}), json!({"out": "cmd\n"})]);
    let kinds: Vec<String> = events.lock().unwrap().iter().map(|(k, _)| k.clone()).collect();
    assert_eq!(kinds, ["box_waiting", "box_up", "box_exec"]);
}

#[tokio::test]
async fn box_failure_is_a_failed_call() {
    let wt = repo();
    let run = runner(|_| Box::pin(async { anyhow::bail!("inner docker daemon did not start") }));
    let (_gw, sock, events, _d) = start(wt.path(), "", &[], run).await;
    let last = call(&sock, json!({"command": "x"})).await.pop().unwrap();
    assert_eq!(last["exit"], Value::Null);
    assert!(last["error"].as_str().unwrap().contains("inner docker daemon did not start"), "{last}");
    assert_eq!(box_exec(&events)[0]["exit"], Value::Null);
}

#[tokio::test]
async fn bad_requests_get_an_error_line() {
    let wt = repo();
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let n = calls.clone();
    let run = runner(move |_| { n.fetch_add(1, std::sync::atomic::Ordering::SeqCst); Box::pin(async { ok(0) }) });
    let (_gw, sock, events, _d) = start(wt.path(), "", &[], run).await;
    let big = format!("{{\"command\":\"{}\"}}\n", "a".repeat(70 * 1024));
    for req in [b"not json\n".to_vec(), b"{\"command\":\"\"}\n".to_vec(), big.into_bytes()] {
        let lines = call_raw(&sock, &req).await;
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(lines[0]["error"].is_string() && lines[0]["exit"].is_null(), "{lines:?}");
    }
    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 0);
    assert!(box_exec(&events).is_empty());
}

#[tokio::test]
async fn socket_is_private_and_removed_on_drop() {
    use std::os::unix::fs::PermissionsExt;
    let wt = repo();
    let dir = tempfile::tempdir().unwrap();
    let sock = dir.path().join("box.sock");
    std::fs::write(&sock, "").unwrap();
    let (t, _ev) = target(wt.path(), "");
    let s = spec(&t, &[]);
    assert!(Gateway::start_with(&sock, "j".into(), t.clone(), s.clone(), runner(|_| Box::pin(async { ok(0) })), no_stop()).await.is_err(),
        "a non-socket file is not ours to remove");
    std::fs::remove_file(&sock).unwrap();
    // A stale socket from a previous run is replaced.
    drop(std::os::unix::net::UnixListener::bind(&sock).unwrap());
    let gw = Gateway::start_with(&sock, "j".into(), t, s, runner(|_| Box::pin(async { ok(0) })), no_stop()).await.unwrap();
    assert_eq!(std::fs::metadata(&sock).unwrap().permissions().mode() & 0o777, 0o600);
    drop(gw);
    assert!(!sock.exists());
}

#[tokio::test]
async fn client_that_stops_reading_is_cancelled() {
    let wt = repo();
    let dropped = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let d = dropped.clone();
    let run = runner(move |mut c| { let d = d.clone(); Box::pin(async move {
        let _f = Flag(d);
        for _ in 0..2048 { (c.on_out)(&[b'y'; 1024]); }
        tokio::time::sleep(Duration::from_secs(30)).await;
        ok(0)
    }) });
    let (_gw, sock, events, _d) = start(wt.path(), "", &[], run).await;
    let conn = UnixStream::connect(&sock).await.unwrap();
    let (_r, mut w) = conn.into_split();
    w.write_all(b"{\"command\":\"yes\",\"timeout\":1}\n").await.unwrap();
    let t0 = Instant::now();
    while !dropped.load(std::sync::atomic::Ordering::SeqCst) {
        assert!(t0.elapsed() < Duration::from_secs(5), "a client that doesn't read holds the call");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(box_exec(&events).len(), 1);
}

#[tokio::test]
async fn failed_restore_still_reports_what_it_reverted() {
    let wt = repo();
    add_backend(wt.path());
    let host = Arc::new(Mutex::new(None));
    let h = host.clone();
    let run = runner(move |c| { let h = h.clone(); Box::pin(async move {
        *h.lock().unwrap() = Some(point_backend_away(&c.target.wt));
        std::fs::write(c.target.wt.join("tests/a.php"), "X").unwrap();
        ok(0)
    }) });
    let (_gw, sock, _ev, _d) = start(wt.path(), "", &["tests", "backend/tests"], run).await;
    let last = call(&sock, json!({"command": "x"})).await.pop().unwrap();
    assert_eq!(last["reverted"], json!(["tests/a.php"]));
    assert!(last["error"].as_str().unwrap().contains("backend/tests/t.php"), "{last}");
}

#[tokio::test]
async fn slow_box_start_is_not_a_disconnect() {
    let wt = repo();
    // Longer than the command's timeout plus CALL_GRACE, before any output (lock wait, box start).
    let run = runner(|mut c| Box::pin(async move {
        tokio::time::sleep(Duration::from_secs(3)).await;
        (c.on_out)(b"ok\n");
        ok(0)
    }));
    let (_gw, sock, _ev, _d) = start(wt.path(), "", &[], run).await;
    let lines = call(&sock, json!({"command": "x", "timeout": 1})).await;
    assert_eq!(outs(&lines), "ok\n");
    let last = lines.last().unwrap();
    assert_eq!((last["exit"].clone(), last["error"].clone()), (json!(0), Value::Null), "{last}");
}

#[tokio::test(flavor = "multi_thread")]
async fn stalled_client_does_not_block_the_next_call() {
    let wt = repo();
    let run = runner(|mut c| Box::pin(async move {
        if c.command == "big" {
            let line = [b"b".repeat(1023), b"\n".to_vec()].concat();
            for _ in 0..2048 { (c.on_out)(&line); }
        }
        ok(0)
    }));
    let (_gw, sock, _ev, _d) = start(wt.path(), "", &[], run).await;
    // Sends its request, then reads nothing at all.
    let (_r, mut w) = UnixStream::connect(&sock).await.unwrap().into_split();
    w.write_all(b"{\"command\":\"big\"}\n").await.unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    let t0 = Instant::now();
    let lines = tokio::time::timeout(Duration::from_secs(10), call(&sock, json!({"command": "small"}))).await.expect("second call blocked");
    assert!(t0.elapsed() < Duration::from_secs(5), "{:?}", t0.elapsed());
    assert_eq!(lines.last().unwrap()["exit"], json!(0));
    drop(w);
}

/// Grill C-I3/X-8: an idle connection is closed after the request deadline.
#[tokio::test]
async fn grill_an_idle_connection_is_dropped() {
    let wt = repo();
    let (_gw, sock, _ev, _d) = start(wt.path(), "", &[], runner(|_| Box::pin(async { ok(0) }))).await;
    let (r, _w) = UnixStream::connect(&sock).await.unwrap().into_split();
    let mut lines = BufReader::new(r).lines();
    let got = tokio::time::timeout(Duration::from_secs(5), lines.next_line()).await.expect("idle connection kept open");
    assert!(got.unwrap().unwrap().contains("error"));
}

/// Grill C-I3/X-8: past `MAX_CONNECTIONS` a connection is refused with an error line;
/// once idle ones time out, calls work again.
#[tokio::test(flavor = "multi_thread")]
async fn grill_connections_are_capped() {
    let wt = repo();
    let (_gw, sock, _ev, _d) = start(wt.path(), "", &[], runner(|_| Box::pin(async { ok(0) }))).await;
    let mut idle = vec![];
    for _ in 0..MAX_CONNECTIONS { idle.push(UnixStream::connect(&sock).await.unwrap()); }
    tokio::time::sleep(Duration::from_millis(100)).await;
    let (r, _w) = UnixStream::connect(&sock).await.unwrap().into_split();
    let refused = tokio::time::timeout(Duration::from_millis(500), BufReader::new(r).lines().next_line()).await.expect("refusal hung");
    let refused = refused.unwrap().unwrap();
    assert!(refused.contains("too many"), "{refused}");
    tokio::time::sleep(REQUEST_TIMEOUT + Duration::from_millis(500)).await;
    assert_eq!(call(&sock, json!({"command": "x"})).await.last().unwrap()["exit"], json!(0));
    drop(idle);
}
