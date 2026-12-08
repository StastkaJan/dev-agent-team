use super::*;

use dat_remote::client::TermStream;
use dat_remote::server::term::{TermConfig, TermRoots, Tmux};
use std::sync::atomic::{AtomicU32, Ordering};

/// A tmux server on its own socket, stopped (and its socket file removed) on drop.
struct TmuxGuard {
    socket: String,
}

impl TmuxGuard {
    fn new() -> TmuxGuard {
        static N: AtomicU32 = AtomicU32::new(0);
        TmuxGuard {
            socket: format!(
                "dat-test-e2e-{}-{}",
                std::process::id(),
                N.fetch_add(1, Ordering::SeqCst)
            ),
        }
    }

    fn tmux(&self, args: &[&str]) -> Option<String> {
        let out = std::process::Command::new("tmux")
            .arg("-L")
            .arg(&self.socket)
            .args(args)
            .env_remove("TMUX")
            .env_remove("TMUX_PANE")
            .stdin(std::process::Stdio::null())
            .output()
            .ok()?;
        out.status
            .success()
            .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
    }

    fn cfg(&self, root: &std::path::Path, max: usize) -> TermConfig {
        TermConfig {
            socket: self.socket.clone(),
            roots: TermRoots::new([root.to_path_buf()]),
            max,
            agent: None,
        }
    }
}

impl Drop for TmuxGuard {
    fn drop(&mut self) {
        use std::os::unix::fs::MetadataExt;
        let asked = self
            .tmux(&["display-message", "-p", "#{socket_path}"])
            .map(std::path::PathBuf::from);
        self.tmux(&["kill-server"]);
        // tmux may leave the file behind when its server exits on its own.
        let usual = std::fs::metadata("/proc/self").ok().map(|m| {
            std::path::PathBuf::from(std::env::var("TMUX_TMPDIR").unwrap_or_else(|_| "/tmp".into()))
                .join(format!("tmux-{}", m.uid()))
                .join(&self.socket)
        });
        for p in asked.into_iter().chain(usual) {
            if p.file_name().is_some_and(|n| *n == *self.socket) {
                let _ = std::fs::remove_file(p);
            }
        }
    }
}

macro_rules! need_tmux {
    () => {
        if !Tmux::available() {
            eprintln!("skipping: tmux not available");
            return;
        }
    };
}

/// Output until it contains `want` (10 s at most); the text so far.
async fn read_until(s: &mut TermStream, want: &str) -> String {
    let mut acc = String::new();
    let end = tokio::time::Instant::now() + Duration::from_secs(10);
    while !acc.contains(want) {
        match tokio::time::timeout_at(end, s.output.recv()).await {
            Ok(Some(d)) => acc.push_str(&String::from_utf8_lossy(&d)),
            Ok(None) => panic!("stream ended before {want:?}: {acc:?}"),
            Err(_) => panic!("no {want:?} within 10 s: {acc:?}"),
        }
    }
    acc
}

/// Waits (5 s at most) for the stream to end.
async fn ends(s: &mut TermStream) -> bool {
    tokio::time::timeout(Duration::from_secs(5), async {
        while s.output.recv().await.is_some() {}
    })
    .await
    .is_ok()
}

/// term_list, polled until `pred` holds (5 s at most).
async fn list_until(cl: &Client, pred: impl Fn(&serde_json::Value) -> bool) -> serde_json::Value {
    let end = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let l = cl.call("term_list", json!(null)).await.unwrap();
        if pred(&l) {
            return l;
        }
        assert!(tokio::time::Instant::now() < end, "{l}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn new_term(cl: &Client, cwd: &std::path::Path) -> String {
    let r = cl
        .call("term_new", json!({"cwd": cwd.to_str().unwrap()}))
        .await
        .unwrap();
    r["id"].as_str().unwrap().to_string()
}

#[tokio::test]
async fn a_phone_attaches_types_and_reattaches_after_a_reconnect() {
    need_tmux!();
    let t = TestHost::new();
    let g = TmuxGuard::new();
    let root = tempfile::tempdir().unwrap();
    let cfg = g.cfg(root.path(), 8);
    let (addr, key) = start_with(&t, |s| s.terminals(cfg)).await;
    let phone = Keypair::generate();
    pair(&code(&t, &addr, &key), &phone, "pixel").await.unwrap();
    let cl = Client::connect(&addr, &phone, &key).await.unwrap();
    let canon = std::fs::canonicalize(root.path()).unwrap();
    assert_eq!(
        cl.call("term_roots", json!(null)).await.unwrap(),
        json!([canon.to_str().unwrap()])
    );
    let id = new_term(&cl, root.path()).await;
    assert_eq!(id, "dat-1");
    let mut st = cl.term_attach(&id, 80, 24).await.unwrap();
    cl.term_input(st.session, b"echo ok-$((2+3))\n".to_vec())
        .unwrap();
    read_until(&mut st, "ok-5").await;
    let l = list_until(&cl, |l| l[0]["attached"] == 1).await;
    assert_eq!(l[0]["cwd"], canon.to_str().unwrap());
    assert_eq!(
        cl.call(
            "term_resize",
            json!({"session": st.session, "cols": 5000, "rows": 0})
        )
        .await
        .unwrap(),
        json!(null)
    );
    cl.close();
    cl.closed().await;
    assert!(ends(&mut st).await, "the stream ends with the connection");
    let cl = Client::connect(&addr, &phone, &key).await.unwrap();
    list_until(&cl, |l| {
        l.as_array().unwrap().len() == 1 && l[0]["attached"] == 0
    })
    .await;
    let mut st = cl.term_attach(&id, 80, 24).await.unwrap();
    read_until(&mut st, "ok-5").await;
    cl.term_detach(st.session).await.unwrap();
    assert!(ends(&mut st).await, "a detach ends the stream");
    list_until(&cl, |l| l[0]["attached"] == 0).await;
    assert_eq!(
        cl.term_attach("dat-9", 80, 24).await.err().unwrap(),
        "unknown terminal"
    );
}

#[tokio::test]
async fn two_phones_on_one_terminal_see_the_same_output() {
    need_tmux!();
    let t = TestHost::new();
    let g = TmuxGuard::new();
    let root = tempfile::tempdir().unwrap();
    let cfg = g.cfg(root.path(), 8);
    let (addr, key) = start_with(&t, |s| s.terminals(cfg)).await;
    let (a, b) = (Keypair::generate(), Keypair::generate());
    pair(&code(&t, &addr, &key), &a, "a").await.unwrap();
    pair(&code(&t, &addr, &key), &b, "b").await.unwrap();
    let ca = Client::connect(&addr, &a, &key).await.unwrap();
    let cb = Client::connect(&addr, &b, &key).await.unwrap();
    let id = new_term(&ca, root.path()).await;
    let mut sa = ca.term_attach(&id, 80, 24).await.unwrap();
    let mut sb = cb.term_attach(&id, 80, 24).await.unwrap();
    // Session numbers are unique per server run, not per connection.
    assert_ne!(sa.session, sb.session);
    list_until(&ca, |l| l[0]["attached"] == 2).await;
    ca.term_input(sa.session, b"echo both-$((3*3))\n".to_vec())
        .unwrap();
    read_until(&mut sa, "both-9").await;
    read_until(&mut sb, "both-9").await;
}

#[tokio::test]
async fn killing_an_attached_terminal_ends_its_stream() {
    need_tmux!();
    let t = TestHost::new();
    let g = TmuxGuard::new();
    let root = tempfile::tempdir().unwrap();
    let cfg = g.cfg(root.path(), 8);
    let (addr, key) = start_with(&t, |s| s.terminals(cfg)).await;
    let phone = Keypair::generate();
    pair(&code(&t, &addr, &key), &phone, "pixel").await.unwrap();
    let cl = Client::connect(&addr, &phone, &key).await.unwrap();
    let mut events = cl.events();
    let id = new_term(&cl, root.path()).await;
    let mut st = cl.term_attach(&id, 80, 24).await.unwrap();
    list_until(&cl, |l| l[0]["attached"] == 1).await;
    assert_eq!(
        cl.call("term_kill", json!({"id": id})).await.unwrap(),
        json!(null)
    );
    let ev = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let (name, payload) = events.recv().await.unwrap();
            if name == "term-detached" {
                return payload;
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(ev, json!({"session": st.session, "reason": "exited"}));
    assert!(ends(&mut st).await, "the stream ends");
    assert_eq!(cl.call("term_list", json!(null)).await.unwrap(), json!([]));
    assert_eq!(
        cl.call("term_kill", json!({"id": id})).await.unwrap_err(),
        "unknown terminal"
    );
}

#[tokio::test]
async fn terminal_limits_and_folders_are_enforced() {
    need_tmux!();
    let t = TestHost::new();
    let g = TmuxGuard::new();
    let root = tempfile::tempdir().unwrap();
    let cfg = g.cfg(root.path(), 1);
    let (addr, key) = start_with(&t, |s| s.terminals(cfg)).await;
    let phone = Keypair::generate();
    pair(&code(&t, &addr, &key), &phone, "pixel").await.unwrap();
    let cl = Client::connect(&addr, &phone, &key).await.unwrap();
    assert_eq!(
        cl.call("term_new", json!({"cwd": "/"})).await.unwrap_err(),
        "cwd is outside the allowed folders"
    );
    new_term(&cl, root.path()).await;
    assert_eq!(
        cl.call("term_new", json!({"cwd": root.path().to_str().unwrap()}))
            .await
            .unwrap_err(),
        "too many terminals (max 1)"
    );
}

#[tokio::test]
async fn a_host_without_terminals_says_so() {
    let t = TestHost::new();
    let (addr, key) = start(&t).await;
    let phone = Keypair::generate();
    pair(&code(&t, &addr, &key), &phone, "pixel").await.unwrap();
    let cl = Client::connect(&addr, &phone, &key).await.unwrap();
    for c in dat_remote::TERM_COMMANDS {
        assert_eq!(
            cl.call(c, json!({})).await.unwrap_err(),
            "terminals are not enabled on this host",
            "{c}"
        );
    }
    assert_eq!(
        cl.term_attach("dat-1", 80, 24).await.err().unwrap(),
        "terminals are not enabled on this host"
    );
    assert!(dat_remote::allowed("term_new") && dat_remote::allowed("inbox"));
    assert!(!dat_remote::allowed("settings"));
}

#[tokio::test]
async fn the_desktop_attaches_over_the_local_socket() {
    need_tmux!();
    let t = TestHost::new();
    let g = TmuxGuard::new();
    let root = tempfile::tempdir().unwrap();
    let sock = remote_dir(&t.host.root).join("local.sock");
    let s = Server::bind(local_host(&t), &[])
        .await
        .unwrap()
        .terminals(g.cfg(root.path(), 8))
        .local_socket(&sock)
        .unwrap();
    tokio::spawn(s.run());
    let cl = Client::connect_local(&sock).await.unwrap();
    let id = new_term(&cl, root.path()).await;
    let mut st = cl.term_attach(&id, 100, 30).await.unwrap();
    cl.term_input(st.session, b"echo ok-$((2+3))\n".to_vec())
        .unwrap();
    read_until(&mut st, "ok-5").await;
    list_until(&cl, |l| l[0]["attached"] == 1).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_flooding_terminal_does_not_starve_calls_or_events() {
    need_tmux!();
    let t = TestHost::new();
    let g = TmuxGuard::new();
    let root = tempfile::tempdir().unwrap();
    let cfg = g.cfg(root.path(), 8);
    let (addr, key) = start_with(&t, |s| s.terminals(cfg)).await;
    let phone = Keypair::generate();
    pair(&code(&t, &addr, &key), &phone, "pixel").await.unwrap();
    let cl = Client::connect(&addr, &phone, &key).await.unwrap();
    let mut events = cl.events();
    let id = new_term(&cl, root.path()).await;
    let mut st = cl.term_attach(&id, 200, 60).await.unwrap();
    cl.term_input(
        st.session,
        // Unthrottled: faster than the link; backpressure slows it instead of detaching.
        b"while :; do printf '%0800d\\n' 0; done\n".to_vec(),
    )
    .unwrap();
    read_until(&mut st, "00000000000000000000").await;
    let flood_start = tokio::time::Instant::now();
    let got = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let drain = tokio::spawn({
        let got = got.clone();
        async move {
            while let Some(d) = st.output.recv().await {
                got.fetch_add(d.len(), Ordering::SeqCst);
            }
        }
    });
    tokio::time::sleep(Duration::from_millis(300)).await;
    let within = |d| tokio::time::timeout(Duration::from_secs(2), d);
    let l = within(cl.call("term_list", json!(null)))
        .await
        .expect("term_list answers during the flood")
        .unwrap();
    assert_eq!(
        l[0]["attached"],
        1,
        "detached after {} bytes",
        got.load(Ordering::SeqCst)
    );
    assert_eq!(
        within(cl.call("inbox", json!({})))
            .await
            .expect("inbox answers during the flood")
            .unwrap(),
        json!([])
    );
    t.sql(r#"INSERT INTO issues (key, state, created_at, updated_at, ctx) VALUES ('T-1', 'NEEDS_INFO', 1, 1, '{}');
             INSERT INTO inbox (id, team_id, kind, title, body_json, state, created_at) VALUES ('q1', 'T-1', 'needs_info', 'Q', '{}', 'open', 1)"#);
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let (name, payload) = events.recv().await.unwrap();
            assert_ne!(name, "term-detached", "{payload}");
            if name == "inbox-changed" && payload == json!(1) {
                return;
            }
        }
    })
    .await
    .expect("the event arrives during the flood");
    tokio::time::sleep_until(flood_start + Duration::from_secs(3)).await;
    let l = within(cl.call("term_list", json!(null)))
        .await
        .expect("term_list answers after 3 s of flood")
        .unwrap();
    assert_eq!(l[0]["attached"], 1, "still attached after 3 s");
    while let Ok((name, payload)) = events.try_recv() {
        assert_ne!(name, "term-detached", "{payload}");
    }
    // Still flowing. tmux may pause a backed-up client for a moment, so allow up to 3 s.
    let before = got.load(Ordering::SeqCst);
    let flowing = tokio::time::timeout(Duration::from_secs(3), async {
        while got.load(Ordering::SeqCst) == before {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    assert!(flowing.is_ok(), "the flood stalled for good");
    drain.abort();
}

#[tokio::test]
async fn an_attach_whose_caller_left_is_detached() {
    use futures_util::FutureExt;
    need_tmux!();
    let t = TestHost::new();
    let g = TmuxGuard::new();
    let root = tempfile::tempdir().unwrap();
    let cfg = g.cfg(root.path(), 8);
    let (addr, key) = start_with(&t, |s| s.terminals(cfg)).await;
    let phone = Keypair::generate();
    pair(&code(&t, &addr, &key), &phone, "pixel").await.unwrap();
    let cl = Client::connect(&addr, &phone, &key).await.unwrap();
    let id = new_term(&cl, root.path()).await;
    // Polled once: the call is sent, then the caller gives up before the answer.
    assert!(cl.term_attach(&id, 80, 24).now_or_never().is_none());
    // The attach lands (attached = 1) unless it was undone before a list saw it.
    let end = tokio::time::Instant::now() + Duration::from_secs(2);
    while tokio::time::Instant::now() < end {
        let l = cl.call("term_list", json!(null)).await.unwrap();
        if l[0]["attached"] == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let end = tokio::time::Instant::now() + Duration::from_secs(2);
    loop {
        let l = cl.call("term_list", json!(null)).await.unwrap();
        if l[0]["attached"] == 0 {
            break;
        }
        assert!(tokio::time::Instant::now() < end, "still attached: {l}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    // A live attach on the same connection still works.
    let mut st = cl.term_attach(&id, 80, 24).await.unwrap();
    cl.term_input(st.session, b"echo ok-$((2+3))\n".to_vec())
        .unwrap();
    read_until(&mut st, "ok-5").await;
}

#[tokio::test]
async fn after_a_reconnect_an_old_session_number_reaches_nothing() {
    use dat_remote::remote::{Backoff, Remote};
    need_tmux!();
    let t = TestHost::new();
    let g = TmuxGuard::new();
    let root = tempfile::tempdir().unwrap();
    let cfg = g.cfg(root.path(), 8);
    let (addr, key) = start_with(&t, |s| s.terminals(cfg)).await;
    let phone = Keypair::generate();
    pair(&code(&t, &addr, &key), &phone, "pixel").await.unwrap();
    let backoff = Backoff {
        first: Duration::from_millis(50),
        max: Duration::from_millis(200),
    };
    let r = Remote::start_with(
        addr.clone(),
        phone.clone(),
        key.clone(),
        backoff,
        dat_remote::client::ClientOptions::default(),
    );
    let mut status = r.status();
    tokio::time::timeout(
        Duration::from_secs(5),
        status.wait_for(|s| *s == dat_remote::remote::Status::Connected(dat_remote::endpoint::Via::Direct)),
    )
    .await
    .unwrap()
    .unwrap();
    let id = r
        .call("term_new", json!({"cwd": root.path().to_str().unwrap()}))
        .await
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();
    let mut old = r.term_attach(&id, 80, 24).await.unwrap();
    r.term_input(old.session, b"echo first-$((1+1))\n".to_vec())
        .unwrap();
    read_until(&mut old, "first-2").await;
    // The same phone connecting again replaces the Remote's connection; the Remote then
    // reconnects (and replaces this one in turn).
    let other = Client::connect(&addr, &phone, &key).await.unwrap();
    assert!(ends(&mut old).await, "the old stream ends with its connection");
    let gone = |e: Result<(), String>| assert_eq!(e.unwrap_err(), "disconnected");
    gone(r.term_input(old.session, b"echo stale-1\n".to_vec()));
    // Wait until the Remote has a new connection that answers.
    let end = tokio::time::Instant::now() + Duration::from_secs(10);
    let mut new = loop {
        if let Ok(s) = r.term_attach(&id, 80, 24).await {
            break s;
        }
        assert!(tokio::time::Instant::now() < end, "no reconnect");
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    other.closed().await;
    assert_ne!(new.session, old.session);
    gone(r.term_input(old.session, b"echo stale-$((2+2))\n".to_vec()));
    gone(r.term_resize(old.session, 100, 30).await);
    gone(r.term_detach(old.session).await);
    r.term_input(new.session, b"echo fresh-$((3+3))\n".to_vec())
        .unwrap();
    let seen = read_until(&mut new, "fresh-6").await;
    assert!(!seen.contains("stale-4"), "{seen}");
    r.stop();
}

#[tokio::test]
async fn a_connection_holds_at_most_twice_max_attachments() {
    need_tmux!();
    let t = TestHost::new();
    let g = TmuxGuard::new();
    let root = tempfile::tempdir().unwrap();
    let cfg = g.cfg(root.path(), 1);
    let (addr, key) = start_with(&t, |s| s.terminals(cfg)).await;
    let phone = Keypair::generate();
    pair(&code(&t, &addr, &key), &phone, "pixel").await.unwrap();
    let cl = Client::connect(&addr, &phone, &key).await.unwrap();
    let id = new_term(&cl, root.path()).await;
    let a = cl.term_attach(&id, 80, 24).await.unwrap();
    let _b = cl.term_attach(&id, 80, 24).await.unwrap();
    assert_eq!(
        cl.term_attach(&id, 80, 24).await.err().unwrap(),
        "too many attached terminals"
    );
    cl.term_detach(a.session).await.unwrap();
    cl.term_attach(&id, 80, 24).await.unwrap();
}

#[tokio::test]
async fn a_dropped_stream_is_detached_by_the_client() {
    need_tmux!();
    let t = TestHost::new();
    let g = TmuxGuard::new();
    let root = tempfile::tempdir().unwrap();
    let sock = remote_dir(&t.host.root).join("local.sock");
    let s = Server::bind(local_host(&t), &[])
        .await
        .unwrap()
        .terminals(g.cfg(root.path(), 8))
        .local_socket(&sock)
        .unwrap();
    tokio::spawn(s.run());
    let cl = Client::connect_local(&sock).await.unwrap();
    let id = new_term(&cl, root.path()).await;
    let st = cl.term_attach(&id, 80, 24).await.unwrap();
    list_until(&cl, |l| l[0]["attached"] == 1).await;
    let session = st.session;
    // Nobody reads the output any more, and nobody calls term_detach.
    drop(st);
    cl.term_input(session, b"echo more\n".to_vec()).unwrap();
    let end = tokio::time::Instant::now() + Duration::from_secs(2);
    loop {
        let l = cl.call("term_list", json!(null)).await.unwrap();
        if l[0]["attached"] == 0 {
            break;
        }
        assert!(
            tokio::time::Instant::now() < end,
            "still attached after 2 s: {l}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(cl.term_input(session, b"x".to_vec()).unwrap_err(), "disconnected");
}
