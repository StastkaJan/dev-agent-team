//! Host terminals for the desktop: one dat-remote client over the local socket, made on the
//! first call and again after it closes.

use base64::Engine;
use dat_remote::client::Client;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tokio::sync::{broadcast, mpsc, Mutex};

const NOT_RUNNING: &str = "the remote server isn't running: run `dat remote serve --systemd`";
const GONE: &str = "disconnected";
const B64: base64::engine::GeneralPurpose = base64::engine::general_purpose::STANDARD;

/// The current connection's attachments, each with its "we detached it" flag.
type Sessions = Arc<std::sync::Mutex<HashMap<u32, Arc<AtomicBool>>>>;

struct Conn {
    client: Arc<Client>,
    sessions: Sessions,
}

pub struct Terms {
    sock: PathBuf,
    conn: Mutex<Option<Conn>>,
}

impl Terms {
    /// For `<root>/data/remote/local.sock`.
    pub fn new(sock: PathBuf) -> Terms {
        Terms { sock, conn: Mutex::new(None) }
    }

    /// The live client, connecting if there is none or it closed.
    async fn connect(&self) -> Result<(Arc<Client>, Sessions), String> {
        let mut c = self.conn.lock().await;
        if let Some(conn) = c.as_ref().filter(|conn| !conn.client.is_closed()) {
            return Ok((conn.client.clone(), conn.sessions.clone()));
        }
        *c = None;
        let client = Arc::new(Client::connect_local(&self.sock).await.map_err(|_| NOT_RUNNING.to_string())?);
        let sessions = Sessions::default();
        *c = Some(Conn { client: client.clone(), sessions: sessions.clone() });
        Ok((client, sessions))
    }

    /// The live client that holds `session`; never reconnects (a session belongs to its connection).
    async fn live(&self, session: u32) -> Result<(Arc<Client>, Arc<AtomicBool>), String> {
        let c = self.conn.lock().await;
        let conn = c.as_ref().filter(|conn| !conn.client.is_closed()).ok_or(GONE)?;
        let flag = conn.sessions.lock().unwrap().get(&session).cloned().ok_or(GONE)?;
        Ok((conn.client.clone(), flag))
    }

    pub async fn call(&self, call: &str, args: Value) -> Result<Value, String> {
        self.connect().await?.0.call(call, args).await
    }

    /// Attach and forward the output to `send` as `{"data": <base64>}` until the stream ends,
    /// then once `{"closed": <reason>}`. Returns the session. `send` says whether the message
    /// was delivered: once it fails (the webview that asked is gone) the session is detached.
    pub async fn attach(&self, id: &str, cols: u16, rows: u16, send: impl Fn(Value) -> bool + Send + 'static) -> Result<u32, String> {
        let (cl, sessions) = self.connect().await?;
        // Subscribed before the attach, so its `term-detached` can't slip past.
        let events = cl.events();
        let st = cl.term_attach(id, cols, rows).await?;
        let detached = Arc::new(AtomicBool::new(false));
        sessions.lock().unwrap().insert(st.session, detached.clone());
        let session = st.session;
        tokio::spawn(async move {
            if !pump(session, st.output, events, detached.clone(), &sessions, send).await {
                detached.store(true, Ordering::SeqCst);
                let _ = cl.term_detach(session).await;
            }
        });
        Ok(session)
    }

    /// Detach every session attached on the current connection (a reloaded page left them).
    /// Without a live connection there is nothing to detach.
    pub async fn reset(&self) -> Result<(), String> {
        let (cl, all) = {
            let c = self.conn.lock().await;
            let Some(conn) = c.as_ref().filter(|conn| !conn.client.is_closed()) else { return Ok(()) };
            let all: Vec<_> = conn.sessions.lock().unwrap().iter().map(|(s, f)| (*s, f.clone())).collect();
            (conn.client.clone(), all)
        };
        for (session, detached) in all {
            detached.store(true, Ordering::SeqCst);
            // A session that ended meanwhile is "disconnected" here: it is gone either way.
            let _ = cl.term_detach(session).await;
        }
        Ok(())
    }

    pub async fn input(&self, session: u32, data: Vec<u8>) -> Result<(), String> {
        self.live(session).await?.0.term_input(session, data)
    }

    pub async fn resize(&self, session: u32, cols: u16, rows: u16) -> Result<(), String> {
        let (cl, _) = self.live(session).await?;
        cl.term_resize(session, cols, rows).await
    }

    /// The stream ends at once; its pump closes with "detached".
    pub async fn detach(&self, session: u32) -> Result<(), String> {
        let (cl, detached) = self.live(session).await?;
        detached.store(true, Ordering::SeqCst);
        cl.term_detach(session).await
    }
}

/// Forward one attachment's output. The closing reason is its `term-detached` event's, else
/// "detached" if we detached it, else "disconnected". The session leaves `sessions` before
/// `{closed}` goes out, so whoever hears it finds the session gone. False: a send failed and
/// the pump stopped there (the caller detaches the session).
async fn pump(session: u32, mut output: mpsc::UnboundedReceiver<Vec<u8>>, mut events: broadcast::Receiver<(String, Value)>, detached: Arc<AtomicBool>, sessions: &Sessions, send: impl Fn(Value) -> bool) -> bool {
    let forget = || sessions.lock().unwrap().remove(&session);
    let mut reason = None;
    let note = |(name, p): (String, Value), reason: &mut Option<String>| {
        if name == "term-detached" && p["session"].as_u64() == Some(session.into()) {
            *reason = p["reason"].as_str().map(String::from);
        }
    };
    let mut live = true;
    loop {
        tokio::select! {
            biased;
            chunk = output.recv() => match chunk {
                Some(b) => if !send(json!({ "data": B64.encode(b) })) {
                    forget();
                    return false;
                },
                None => break,
            },
            e = events.recv(), if live => match e {
                Ok(e) => note(e, &mut reason),
                Err(broadcast::error::RecvError::Lagged(_)) => {}
                Err(broadcast::error::RecvError::Closed) => live = false,
            },
        }
    }
    // The client passes the event on before it ends the stream.
    loop {
        match events.try_recv() {
            Ok(e) => note(e, &mut reason),
            Err(broadcast::error::TryRecvError::Lagged(_)) => {}
            Err(_) => break,
        }
    }
    let reason = reason.unwrap_or_else(|| if detached.load(Ordering::SeqCst) { "detached" } else { GONE }.into());
    forget();
    // The stream is over: nothing is left to detach even if this last send fails.
    send(json!({ "closed": reason }));
    true
}

/// `dat remote devices --json` plus each device's key fingerprint.
pub fn with_fingerprints(mut devices: Value) -> Value {
    for d in devices.as_array_mut().into_iter().flatten() {
        if let Some(key) = d["pubkey"].as_str().and_then(|k| B64.decode(k).ok()) {
            d["fingerprint"] = dat_remote::noise::fingerprint(&key).into();
        }
    }
    devices
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex as StdMutex;
    use std::time::Duration;

    fn recorder() -> (Arc<StdMutex<Vec<Value>>>, impl Fn(Value) -> bool + Send + 'static) {
        let seen = Arc::new(StdMutex::new(Vec::new()));
        let s = seen.clone();
        (seen, move |v| { s.lock().unwrap().push(v); true })
    }

    #[tokio::test]
    async fn output_is_forwarded_then_closed_with_its_reason() {
        let (tx, rx) = mpsc::unbounded_channel();
        let (ev, events) = broadcast::channel(8);
        let (seen, send) = recorder();
        let sessions = Sessions::default();
        sessions.lock().unwrap().insert(3, Arc::default());
        let pumping = tokio::spawn({
            let sessions = sessions.clone();
            async move { pump(3, rx, events, Arc::new(AtomicBool::new(true)), &sessions, send).await }
        });
        tx.send(b"$ echo hi\r\n".to_vec()).unwrap();
        ev.send(("term-detached".into(), json!({"session": 9, "reason": "lagging"}))).unwrap();
        tx.send(b"hi".to_vec()).unwrap();
        // As the client does it: the event first, then the end of the stream.
        ev.send(("term-detached".into(), json!({"session": 3, "reason": "exited"}))).unwrap();
        drop(tx);
        assert!(pumping.await.unwrap());
        assert_eq!(*seen.lock().unwrap(), [json!({"data": "JCBlY2hvIGhpDQo="}), json!({"data": "aGk="}), json!({"closed": "exited"})]);
        assert!(sessions.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_stream_without_its_event_was_disconnected() {
        let (tx, rx) = mpsc::unbounded_channel::<Vec<u8>>();
        let (ev, events) = broadcast::channel(8);
        let (seen, send) = recorder();
        drop(ev);
        drop(tx);
        assert!(pump(1, rx, events, Arc::default(), &Sessions::default(), send).await);
        assert_eq!(*seen.lock().unwrap(), [json!({"closed": "disconnected"})]);
    }

    #[tokio::test]
    async fn the_session_is_gone_before_closed_is_sent() {
        let (tx, rx) = mpsc::unbounded_channel::<Vec<u8>>();
        let (_ev, events) = broadcast::channel(8);
        let sessions = Sessions::default();
        sessions.lock().unwrap().insert(5, Arc::default());
        let seen_map = sessions.clone();
        let present = Arc::new(StdMutex::new(None));
        let p = present.clone();
        drop(tx);
        pump(5, rx, events, Arc::default(), &sessions, move |v| {
            if v.get("closed").is_some() {
                *p.lock().unwrap() = Some(seen_map.lock().unwrap().contains_key(&5));
            }
            true
        }).await;
        assert_eq!(*present.lock().unwrap(), Some(false));
    }

    #[tokio::test]
    async fn no_server_says_how_to_start_it() {
        let d = tempfile::tempdir().unwrap();
        let t = Terms::new(d.path().join("local.sock"));
        assert_eq!(t.call("term_list", json!({})).await.unwrap_err(), NOT_RUNNING);
        assert_eq!(t.attach("dat-1", 80, 24, |_| true).await.unwrap_err(), NOT_RUNNING);
        // Session calls never connect: there is no session without a connection.
        assert_eq!(t.input(1, b"x".to_vec()).await.unwrap_err(), GONE);
        assert_eq!(t.resize(1, 80, 24).await.unwrap_err(), GONE);
        assert_eq!(t.detach(1).await.unwrap_err(), GONE);
        // Nothing to reset, and no connection is made for it.
        t.reset().await.unwrap();
        assert!(t.conn.lock().await.is_none());
    }

    /// A tmux server on its own socket, stopped (and its socket file removed) on drop.
    struct Tmux(String);
    impl Tmux {
        fn new() -> Tmux {
            static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
            Tmux(format!("dat-test-app-{}-{}", std::process::id(), N.fetch_add(1, Ordering::SeqCst)))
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
            // tmux may leave the file behind when its server exits on its own.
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

    /// A host with terminals on its own tmux socket and the local socket, plus a `Terms` on it.
    struct Live {
        t: Terms,
        cwd: tempfile::TempDir,
        _th: dat_api::testing::TestHost,
        _tmux: Tmux,
    }

    async fn live() -> Option<Live> {
        use dat_remote::server::term::{TermConfig, TermRoots};
        if !dat_remote::server::term::Tmux::available() {
            eprintln!("skipping: tmux not available");
            return None;
        }
        let tmux = Tmux::new();
        let th = dat_api::testing::TestHost::new();
        th.fake_dat(r#"echo '{}'"#);
        let sock = th.host.root.join("data/remote/local.sock");
        let cwd = tempfile::tempdir().unwrap();
        let host = Arc::new(dat_api::Host::with_bin(th.host.root.clone(), th.host.bin.clone()));
        let cfg = TermConfig { socket: tmux.0.clone(), roots: TermRoots::new([cwd.path().to_path_buf()]), max: 2 };
        let s = dat_remote::server::Server::bind(host, &[]).await.unwrap().terminals(cfg).local_socket(&sock).unwrap();
        tokio::spawn(s.run());
        Some(Live { t: Terms::new(sock), cwd, _th: th, _tmux: tmux })
    }

    impl Live {
        async fn new_term(&self) -> String {
            self.t.call("term_new", json!({"cwd": self.cwd.path()})).await.unwrap()["id"].as_str().unwrap().to_string()
        }

        /// term_list until every session's `attached` is `n` (2 s at most).
        async fn attached_until(&self, n: u64) {
            let end = tokio::time::Instant::now() + Duration::from_secs(2);
            loop {
                let l = self.t.call("term_list", json!({})).await.unwrap();
                if l.as_array().unwrap().iter().all(|s| s["attached"] == n) {
                    return;
                }
                assert!(tokio::time::Instant::now() < end, "attached != {n} within 2 s: {l}");
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
    }

    /// A `send` that records and reports when `{closed}` went out.
    fn closing() -> (Arc<StdMutex<Vec<Value>>>, tokio::sync::oneshot::Receiver<()>, impl Fn(Value) -> bool + Send + 'static) {
        let (seen, send) = recorder();
        let (done_tx, done) = tokio::sync::oneshot::channel();
        let done_tx = StdMutex::new(Some(done_tx));
        (seen, done, move |v: Value| {
            let closed = v.get("closed").is_some();
            let r = send(v);
            if closed {
                if let Some(tx) = done_tx.lock().unwrap().take() { let _ = tx.send(()); }
            }
            r
        })
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_detach_ends_the_pump_with_detached() {
        let Some(h) = live().await else { return };
        let id = h.new_term().await;
        let (seen, done, send) = closing();
        let session = h.t.attach(&id, 80, 24, send).await.unwrap();
        h.t.resize(session, 100, 30).await.unwrap();
        h.t.input(session, b"echo hi\n".to_vec()).await.unwrap();
        h.t.detach(session).await.unwrap();
        tokio::time::timeout(Duration::from_secs(2), done).await.expect("the pump ends within 2 s").unwrap();
        assert_eq!(seen.lock().unwrap().last().unwrap(), &json!({"closed": "detached"}));
        assert_eq!(h.t.detach(session).await.unwrap_err(), GONE, "the session is gone from the map");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_dropped_channel_detaches_its_session() {
        let Some(h) = live().await else { return };
        let id = h.new_term().await;
        // The webview that asked is gone: every send fails.
        let session = h.t.attach(&id, 80, 24, |_| false).await.unwrap();
        // tmux redraws on attach, so output (and the failing send) comes at once.
        h.attached_until(0).await;
        assert_eq!(h.t.input(session, b"x".to_vec()).await.unwrap_err(), GONE, "the session left the map");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn term_reset_detaches_every_live_session() {
        let Some(h) = live().await else { return };
        let (a, b) = (h.new_term().await, h.new_term().await);
        let (_, done_a, send_a) = closing();
        let (_, done_b, send_b) = closing();
        let sa = h.t.attach(&a, 80, 24, send_a).await.unwrap();
        let sb = h.t.attach(&b, 80, 24, send_b).await.unwrap();
        h.attached_until(1).await;
        h.t.reset().await.unwrap();
        for done in [done_a, done_b] {
            tokio::time::timeout(Duration::from_secs(2), done).await.expect("each pump ends").unwrap();
        }
        h.attached_until(0).await;
        for s in [sa, sb] {
            assert_eq!(h.t.detach(s).await.unwrap_err(), GONE);
        }
    }

    #[tokio::test]
    async fn calls_reach_the_local_socket_and_a_closed_client_is_replaced() {
        let th = dat_api::testing::TestHost::new();
        th.fake_dat(r#"echo '{}'"#);
        let sock = th.host.root.join("data/remote/local.sock");
        let host = Arc::new(dat_api::Host::with_bin(th.host.root.clone(), th.host.bin.clone()));
        let s = dat_remote::server::Server::bind(host, &[]).await.unwrap().local_socket(&sock).unwrap();
        tokio::spawn(s.run());
        let t = Terms::new(sock);
        assert_eq!(t.call("term_list", json!({})).await.unwrap_err(), "terminals are not enabled on this host");
        let first = t.connect().await.unwrap().0;
        assert!(Arc::ptr_eq(&first, &t.connect().await.unwrap().0));
        first.close();
        first.closed().await;
        let second = t.connect().await.unwrap().0;
        assert!(!Arc::ptr_eq(&first, &second));
        assert_eq!(t.call("term_roots", json!({})).await.unwrap_err(), "terminals are not enabled on this host");
    }

    #[test]
    fn devices_get_their_fingerprints() {
        let key = B64.encode([0xab; 32]);
        let v = with_fingerprints(json!([{"name": "pixel", "pubkey": key}, {"name": "odd", "pubkey": "!"}]));
        assert_eq!(v[0]["fingerprint"], dat_remote::noise::fingerprint(&[0xab; 32]));
        assert!(v[1].get("fingerprint").is_none());
    }
}
