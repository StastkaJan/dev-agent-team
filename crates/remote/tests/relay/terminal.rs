use super::*;

/// A tmux server on its own socket, stopped (and its socket file removed) on drop.
struct TmuxGuard {
    socket: String,
}

impl TmuxGuard {
    fn new() -> TmuxGuard {
        static N: AtomicU32 = AtomicU32::new(0);
        TmuxGuard {
            socket: format!(
                "dat-test-relay-{}-{}",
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
}

impl Drop for TmuxGuard {
    fn drop(&mut self) {
        use std::os::unix::fs::MetadataExt;
        let asked = self
            .tmux(&["display-message", "-p", "#{socket_path}"])
            .map(std::path::PathBuf::from);
        self.tmux(&["kill-server"]);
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

#[tokio::test]
async fn a_relayed_phone_attaches_to_a_terminal() {
    if !Tmux::available() {
        eprintln!("skipping: tmux not available");
        return;
    }
    let t = TestHost::new();
    let g = TmuxGuard::new();
    assert_ne!(g.socket, "dat");
    let root = tempfile::tempdir().unwrap();
    let cfg = TermConfig {
        socket: g.socket.clone(),
        roots: TermRoots::new([root.path().to_path_buf()]),
        max: 4,
        agent: None,
    };
    let (r, _relay) = relay(Limits::default());
    let h = serve(&t, r, |s| s.terminals(cfg)).await;
    let phone = Keypair::generate();
    pair_via(&t, r, &h, &phone).await;
    let cl = connect(r, &h, &phone).await;
    let id = cl
        .call("term_new", json!({"cwd": root.path().to_str().unwrap()}))
        .await
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();
    let mut st = cl.term_attach(&id, 80, 24).await.unwrap();
    cl.term_input(st.session, b"echo relay-$((4+3))\n".to_vec())
        .unwrap();
    let mut acc = String::new();
    let end = tokio::time::Instant::now() + Duration::from_secs(10);
    while !acc.contains("relay-7") {
        match tokio::time::timeout_at(end, st.output.recv()).await {
            Ok(Some(d)) => acc.push_str(&String::from_utf8_lossy(&d)),
            other => panic!("no output through the relay ({other:?}): {acc:?}"),
        }
    }
    cl.term_detach(st.session).await.unwrap();
}
