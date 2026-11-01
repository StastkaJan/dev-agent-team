//! The phone's terminals: `Terms<RemoteConn>` against an in-process host with terminals on its
//! own tmux socket (desktop only: the host side isn't built for Android).
#![cfg(not(target_os = "android"))]

use base64::Engine;
use dat_api::testing::TestHost;
use dat_app_lib::phone_core::{PhoneCore, RemoteConn};
use dat_app_lib::terms::{TermConn, Terms};
use dat_remote::server::term::{TermConfig, TermRoots};
use dat_remote::server::{remote_dir, store, Server};
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// A tmux server on its own socket, stopped (and its socket file removed) on drop.
struct Tmux(String);

impl Tmux {
    fn new() -> Tmux {
        static N: AtomicU32 = AtomicU32::new(0);
        Tmux(format!("dat-test-phone-{}-{}", std::process::id(), N.fetch_add(1, Ordering::SeqCst)))
    }

    fn run(&self, args: &[&str]) -> Option<String> {
        let out = std::process::Command::new("tmux").arg("-L").arg(&self.0).args(args)
            .env_remove("TMUX").env_remove("TMUX_PANE").stdin(std::process::Stdio::null()).output().ok()?;
        out.status.success().then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
    }
}

impl Drop for Tmux {
    fn drop(&mut self) {
        use std::os::unix::fs::MetadataExt;
        let asked = self.run(&["display-message", "-p", "#{socket_path}"]).map(PathBuf::from);
        self.run(&["kill-server"]);
        let usual = std::fs::metadata("/proc/self").ok().map(|m| {
            PathBuf::from(std::env::var("TMUX_TMPDIR").unwrap_or_else(|_| "/tmp".into()))
                .join(format!("tmux-{}", m.uid())).join(&self.0)
        });
        for p in asked.into_iter().chain(usual) {
            if p.file_name().is_some_and(|n| *n == *self.0) {
                let _ = std::fs::remove_file(p);
            }
        }
    }
}

/// A paired phone on a host with terminals.
struct Live {
    t: Terms<RemoteConn>,
    cwd: tempfile::TempDir,
    _core: Arc<PhoneCore>,
    _dir: tempfile::TempDir,
    _th: TestHost,
    _tmux: Tmux,
}

async fn live() -> Option<Live> {
    if !dat_remote::server::term::Tmux::available() {
        eprintln!("skipping: tmux not available");
        return None;
    }
    let tmux = Tmux::new();
    let th = TestHost::new();
    th.fake_dat(r#"echo '{}'"#);
    let cwd = tempfile::tempdir().unwrap();
    let host = Arc::new(dat_api::Host::with_bin(th.host.root.clone(), th.host.bin.clone()));
    let cfg = TermConfig { socket: tmux.0.clone(), roots: TermRoots::new([cwd.path().to_path_buf()]), max: 2 };
    let s = Server::bind(host, &["127.0.0.1:0".to_string()]).await.unwrap().terminals(cfg);
    let (addr, key) = (s.local_addrs()[0].to_string(), s.public_key());
    tokio::spawn(s.run());

    let dir = tempfile::tempdir().unwrap();
    let core = PhoneCore::open(dir.path()).unwrap();
    let code = store::open_pairing(&remote_dir(&th.host.root), &addr, &key, dat_api::now(), 600).unwrap().encode();
    core.pair(&code, "pixel").await.unwrap();
    let mut st = core.status();
    tokio::time::timeout(Duration::from_secs(10), st.wait_for(|s| s.state == "connected")).await.unwrap().unwrap();
    Some(Live { t: Terms::new(RemoteConn(core.clone())), cwd, _core: core, _dir: dir, _th: th, _tmux: tmux })
}

type Seen = Arc<Mutex<Vec<Value>>>;

/// A `send` that records and reports when `{closed}` went out.
fn closing() -> (Seen,tokio::sync::oneshot::Receiver<()>, impl Fn(Value) -> bool + Send + 'static) {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let (done_tx, done) = tokio::sync::oneshot::channel();
    let done_tx = Mutex::new(Some(done_tx));
    let s = seen.clone();
    (seen, done, move |v: Value| {
        let closed = v.get("closed").is_some();
        s.lock().unwrap().push(v);
        if closed {
            if let Some(tx) = done_tx.lock().unwrap().take() {
                let _ = tx.send(());
            }
        }
        true
    })
}

fn output(seen: &[Value]) -> String {
    let b64 = base64::engine::general_purpose::STANDARD;
    let bytes: Vec<u8> = seen.iter().filter_map(|v| v["data"].as_str()).flat_map(|d| b64.decode(d).unwrap()).collect();
    String::from_utf8_lossy(&bytes).into_owned()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn attach_echo_and_detach_through_the_paired_host() {
    let Some(h) = live().await else { return };
    let roots = h.t.call("term_roots", json!({})).await.unwrap();
    assert!(roots.as_array().is_some_and(|r| !r.is_empty()), "{roots}");
    let id = h.t.call("term_new", json!({"cwd": h.cwd.path()})).await.unwrap()["id"].as_str().unwrap().to_string();
    let (seen, done, send) = closing();
    let session = h.t.attach(&id, 80, 24, send).await.unwrap();
    h.t.resize(session, 100, 30).await.unwrap();
    h.t.input(session, b"echo phone-$((40+2))\n".to_vec()).await.unwrap();
    let end = tokio::time::Instant::now() + Duration::from_secs(5);
    while !output(&seen.lock().unwrap()).contains("phone-42") {
        assert!(tokio::time::Instant::now() < end, "no echo: {:?}", output(&seen.lock().unwrap()));
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    h.t.detach(session).await.unwrap();
    tokio::time::timeout(Duration::from_secs(2), done).await.expect("the pump ends within 2 s").unwrap();
    let seen = seen.lock().unwrap().clone();
    // As on the desktop: only {data} messages, then exactly one {closed: "detached"}.
    let (last, data) = seen.split_last().unwrap();
    assert_eq!(last, &json!({"closed": "detached"}));
    assert!(data.iter().all(|v| v.as_object().is_some_and(|o| o.len() == 1 && o["data"].is_string())), "{data:?}");
    assert_eq!(h.t.detach(session).await.unwrap_err(), "disconnected", "the session is gone from the map");
    let l = h.t.call("term_list", json!({})).await.unwrap();
    assert!(l.as_array().unwrap().iter().all(|s| s["attached"] == 0), "{l}");
}

#[tokio::test]
async fn unpaired_terminals_say_not_paired() {
    let dir = tempfile::tempdir().unwrap();
    let core = PhoneCore::open(dir.path()).unwrap();
    let conn = RemoteConn(core.clone());
    assert_eq!(conn.call("term_list", json!({})).await.unwrap_err(), "not paired");
    assert_eq!(conn.attach("dat-1", 80, 24).await.err().unwrap(), "not paired");
    assert_eq!(conn.input(1, b"x".to_vec()).await.unwrap_err(), "not paired");
    assert_eq!(conn.resize(1, 80, 24).await.unwrap_err(), "not paired");
    assert_eq!(conn.detach(1).await.unwrap_err(), "not paired");
    assert_eq!(conn.events().await.err().unwrap(), "not paired");
    let t = Terms::new(conn);
    assert_eq!(t.call("term_roots", json!({})).await.unwrap_err(), "not paired");
    assert_eq!(t.attach("dat-1", 80, 24, |_| true).await.unwrap_err(), "not paired");
    // A session this app doesn't hold is gone, paired or not.
    assert_eq!(t.input(1, b"x".to_vec()).await.unwrap_err(), "disconnected");
    t.reset().await.unwrap();
}
