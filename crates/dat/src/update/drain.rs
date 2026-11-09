//! Which daemon runs for a root, and the `if_idle` drain client (relay spec §9.3 steps 2 and 4).

use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::{bail, Context};
use serde_json::json;
use tokio::io::BufReader;
use tokio::net::unix::OwnedWriteHalf;
use tokio::net::UnixStream;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::worker::connector::{probe_daemon, DaemonSeen};
use crate::worker::daemon::{connector_socket_path, lock_root};
use crate::worker::proto::{self, Line, Msg, LINE_MAX};

/// One admin session's drain (R1a's wire). Dropping it ends the session, which lifts the drain.
pub struct Drain {
    rx: mpsc::Receiver<DrainEvent>,
    reader: JoinHandle<()>,
    _w: OwnedWriteHalf,
}

#[derive(Debug, Clone, PartialEq)]
pub enum DrainEvent {
    Running(u64),
    Drained,
    /// An `{"error":…}` push: the daemon ended or refused the drain.
    Error(String),
}

impl Drop for Drain {
    fn drop(&mut self) {
        // The read half goes with the task, the write half with `self`: the socket closes.
        self.reader.abort();
    }
}

impl Drain {
    /// Opens connector.sock, sends `{"admin":{"drain":{"to","if_idle"}}}`, reads the `{"ok":…}`
    /// reply (an `{"error":…}` is an error). `None` when no daemon serves connector.sock.
    pub async fn open(root: &Path, to: &str, if_idle: bool) -> anyhow::Result<Option<Drain>> {
        let sock = match UnixStream::connect(connector_socket_path(root)).await {
            Ok(s) => s,
            Err(e) if matches!(e.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused) => return Ok(None),
            Err(e) => return Err(e).context("connect to data/worker/connector.sock"),
        };
        let (r, mut w) = sock.into_split();
        let mut r = BufReader::new(r);
        proto::write_msg(&mut w, &Msg::Admin(json!({"drain": {"to": to, "if_idle": if_idle}}))).await.context("send the drain request")?;
        let line = tokio::time::timeout(Duration::from_secs(10), proto::read_line_capped(&mut r, LINE_MAX))
            .await
            .map_err(|_| anyhow::anyhow!("the daemon didn't answer the drain request within 10 s"))?
            .context("read the drain reply")?;
        let Line::Text(line) = line else { bail!("the daemon closed the drain session without a reply") };
        match proto::decode(&line)? {
            Msg::Ok(v) if matches!(v["drain"].as_str(), Some("held" | "waiting")) => {}
            Msg::Error(e) => bail!("the daemon refused the drain: {e}"),
            other => bail!("unexpected drain reply: {other:?}"),
        }
        let (tx, rx) = mpsc::channel(16);
        let reader = tokio::spawn(async move {
            while let Ok(Line::Text(line)) = proto::read_line_capped(&mut r, LINE_MAX).await {
                let ev = match proto::decode(&line) {
                    Ok(Msg::Running(n)) => DrainEvent::Running(n),
                    Ok(Msg::Drained(true)) => DrainEvent::Drained,
                    Ok(Msg::Error(e)) => DrainEvent::Error(e),
                    _ => continue,
                };
                if tx.send(ev).await.is_err() {
                    return;
                }
            }
        });
        Ok(Some(Drain { rx, reader, _w: w }))
    }

    /// The next push; `None` when the daemon closed the session (it stopped or restarted).
    pub async fn next(&mut self) -> Option<DrainEvent> {
        self.rx.recv().await
    }

    /// `open`, retrying for up to 5 s while the daemon still answers "a drain is already held by
    /// another admin session" (it ends a closed session's drain only once it read its EOF): a
    /// quick reopen must not fail.
    pub async fn open_retrying(root: &Path, to: &str, if_idle: bool) -> anyhow::Result<Option<Drain>> {
        let until = Instant::now() + Duration::from_secs(5);
        loop {
            match Self::open(root, to, if_idle).await {
                Err(e) if format!("{e:#}").contains("already held by another admin session") && Instant::now() < until => {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
                other => return other,
            }
        }
    }
}

/// The daemon's running count, asked on a fresh admin session (`{"admin":{"running":{}}}`, R2c decision 20).
/// `Ok(None)` when no daemon serves connector.sock.
pub async fn running(root: &Path) -> anyhow::Result<Option<u64>> {
    let sock = match UnixStream::connect(connector_socket_path(root)).await {
        Ok(s) => s,
        Err(e) if matches!(e.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused) => return Ok(None),
        Err(e) => return Err(e).context("connect to data/worker/connector.sock"),
    };
    let (r, mut w) = sock.into_split();
    let mut r = BufReader::new(r);
    proto::write_msg(&mut w, &Msg::Admin(json!({"running": {}}))).await.context("send the running request")?;
    let line = tokio::time::timeout(Duration::from_secs(10), proto::read_line_capped(&mut r, LINE_MAX))
        .await
        .map_err(|_| anyhow::anyhow!("the daemon didn't answer the running request within 10 s"))?
        .context("read the running reply")?;
    let Line::Text(line) = line else { bail!("the daemon closed the admin session without a reply") };
    match proto::decode(&line)? {
        Msg::Ok(v) => v["running"].as_u64().map(Some).ok_or_else(|| anyhow::anyhow!("unexpected running reply: {v}")),
        Msg::Error(e) => bail!("the daemon refused the running request: {e}"),
        other => bail!("unexpected running reply: {other:?}"),
    }
}

/// What runs for this root (decision 12).
pub enum Seen {
    /// No daemon: its daemon.lock, held.
    None(std::fs::File),
    /// A daemon with `admin` (protocol 4 or newer; 3 is MCP, without `admin`).
    Drainable,
    /// A daemon without self-update: the conversion text.
    Old(String),
    /// The lock is held, but nothing answered `hello` ("the daemon didn't answer; run this again").
    Silent,
}

/// The conversion procedure for a daemon without self-update (spec §9.3 step 2, decision 17).
fn conversion_text(worker: &str) -> String {
    format!(
        "a dat worker daemon without self-update runs here. On each laptop that uses {worker} run `dat worker drain {worker}`; when no run there uses {worker} and `dat worker status {worker}` shows no running job, stop it here (`systemctl --user stop dat-worker`, or end the `dat worker daemon` process) and run this again."
    )
}

pub async fn which_daemon(root: &Path, worker: &str) -> anyhow::Result<Seen> {
    if let Some(lock) = lock_root(root)? {
        return Ok(Seen::None(lock));
    }
    // Held: a slow or starting daemon gets two more chances before it is called silent.
    for i in 0..3 {
        if i > 0 {
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        match probe_daemon(root).await {
            DaemonSeen::Speaks(n, _) if n >= 4 => return Ok(Seen::Drainable),
            DaemonSeen::Speaks(..) => return Ok(Seen::Old(conversion_text(worker))),
            DaemonSeen::Unclear | DaemonSeen::Absent => {}
        }
    }
    Ok(Seen::Silent)
}

/// Step 4 with a v4 daemon: an `if_idle` drain, granted or not at its first push (decision 13).
pub enum Quiet {
    Granted(Drain),
    Busy(u64),
}

pub async fn drain_if_idle(root: &Path, to: &str) -> anyhow::Result<Quiet> {
    // Retrying: a re-run right after a refusal may find the last session's drain not yet lifted.
    let Some(mut drain) = Drain::open_retrying(root, to, true).await? else { bail!("the daemon stopped meanwhile; run this again") };
    let gone = || anyhow::anyhow!("the daemon closed the drain session; run this again");
    let first = tokio::time::timeout(Duration::from_secs(10), drain.next()).await.map_err(|_| anyhow::anyhow!("the daemon sent no running count within 10 s"))?;
    match first.ok_or_else(gone)? {
        DrainEvent::Error(e) => bail!("the daemon ended the drain: {e}"),
        DrainEvent::Running(n) if n > 0 => Ok(Quiet::Busy(n)), // `drain` drops: the request lifts
        DrainEvent::Running(_) => match tokio::time::timeout(Duration::from_secs(5), drain.next()).await {
            Ok(Some(DrainEvent::Drained)) => Ok(Quiet::Granted(drain)),
            Ok(Some(DrainEvent::Error(e))) => bail!("the daemon ended the drain: {e}"),
            Ok(Some(other)) => bail!("the daemon didn't grant an idle drain: {other:?}"),
            Ok(None) => Err(gone()),
            Err(_) => bail!("the daemon didn't grant an idle drain within 5 s"),
        },
        DrainEvent::Drained => bail!("the daemon granted the drain before sending a running count"),
    }
}

/// Waits up to `wait` for daemon.lock (after the units stopped).
pub fn take_daemon_lock(root: &Path, wait: Duration) -> anyhow::Result<std::fs::File> {
    let until = Instant::now() + wait;
    loop {
        if let Some(lock) = lock_root(root)? {
            return Ok(lock);
        }
        if Instant::now() >= until {
            bail!("the daemon didn't stop within {} s", wait.as_secs());
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::worker::daemon::{socket_path, spawn, Handle};
    use crate::worker::proto::Msg;
    use crate::worker::testing::{fake_job, Client, FakeExecutor};
    use serde_json::{json, Value};
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::time::Duration;

    /// An in-process daemon, with the daemon.lock that `run` would hold for it.
    async fn up(root: &Path) -> (Handle, std::fs::File) {
        let lock = crate::worker::daemon::lock_root(root).unwrap().expect("the lock is free");
        let d = spawn(root, "test-worker", Arc::new(FakeExecutor), PathBuf::from("/nonexistent/dat")).await.unwrap();
        (d, lock)
    }

    fn start(id: &str, op: &str, args: Value) -> Msg {
        Msg::Start { id: id.into(), op: op.into(), args }
    }

    /// Retries a `start` every 20 ms, up to 100 times, until it isn't refused `updating:`.
    async fn eventually_admits(c: &mut Client) {
        let mut n = 0;
        loop {
            n += 1;
            c.send(&start(&format!("after{n}"), "git", json!({"wt": "/x", "op": "head"}))).await;
            match c.recv().await {
                Some(Msg::Started { status, .. }) if status.contains("updating:") && n < 100 => tokio::time::sleep(Duration::from_millis(20)).await,
                Some(Msg::Started { status, .. }) => { assert!(!status.contains("updating:"), "{status}"); break }
                other => panic!("{other:?}"),
            }
        }
    }

    #[tokio::test]
    async fn an_idle_v3_daemon_grants_and_the_drain_ends_with_the_session() {
        let tmp = tempfile::tempdir().unwrap();
        let _d = up(tmp.path()).await;
        assert!(matches!(which_daemon(tmp.path(), "desk-pc").await.unwrap(), Seen::Drainable));
        let Quiet::Granted(drain) = drain_if_idle(tmp.path(), "0.2.0").await.unwrap() else { panic!("idle: granted") };
        let mut ssh = Client::hello(&socket_path(tmp.path())).await;
        ssh.send(&start("n1", "git", json!({"wt": "/x", "op": "head"}))).await;
        assert!(matches!(ssh.recv().await, Some(Msg::Started { status, .. }) if status.contains("updating: 0.2.0")));
        drop(drain);
        eventually_admits(&mut ssh).await; // the drain lifted with its session
    }

    #[tokio::test]
    async fn a_busy_daemon_is_left_alone() {
        let tmp = tempfile::tempdir().unwrap();
        let d = up(tmp.path()).await;
        let mut a = Client::hello(&socket_path(tmp.path())).await;
        a.send(&start("run1", "agent_job", serde_json::to_value(fake_job(&["x"; 10], 50)).unwrap())).await;
        a.recv().await;
        assert!(matches!(drain_if_idle(tmp.path(), "0.2.0").await.unwrap(), Quiet::Busy(1)));
        a.send(&start("run2", "git", json!({"wt": "/x", "op": "head"}))).await;
        assert!(matches!(a.recv().await, Some(Msg::Started { status, .. }) if !status.contains("updating:")), "no drain left behind");
        // Once run1 ends the worker is idle: an `if_idle` request left behind would be granted now.
        let until = std::time::Instant::now() + Duration::from_secs(10);
        while d.0.daemon.ops.status("run1").unwrap().is_some_and(|s| s.as_str() == "running") {
            assert!(std::time::Instant::now() < until, "run1 never ended");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        a.send(&start("run3", "git", json!({"wt": "/x", "op": "head"}))).await;
        assert!(matches!(a.recv().await, Some(Msg::Started { status, .. }) if !status.contains("updating:")), "still admitted when idle");
    }

    /// An `{"error":…}` the daemon pushes on the drain session is surfaced, not dropped (it would read as silence).
    #[tokio::test]
    async fn an_error_push_is_surfaced() {
        let tmp = tempfile::tempdir().unwrap();
        let sock = connector_socket_path(tmp.path());
        std::fs::create_dir_all(sock.parent().unwrap()).unwrap();
        let listener = tokio::net::UnixListener::bind(&sock).unwrap();
        let server = tokio::spawn(async move {
            let (s, _) = listener.accept().await.unwrap();
            let (r, mut w) = s.into_split();
            let mut r = BufReader::new(r);
            let _ = proto::read_line_capped(&mut r, LINE_MAX).await;
            proto::write_msg(&mut w, &Msg::Ok(json!({"drain": "waiting"}))).await.unwrap();
            proto::write_msg(&mut w, &Msg::Error("the drain was cancelled".into())).await.unwrap();
            let _ = proto::read_line_capped(&mut r, LINE_MAX).await;
        });
        let e = tokio::time::timeout(Duration::from_secs(5), drain_if_idle(tmp.path(), "0.2.0")).await
            .expect("an answer, not a timeout").err().unwrap();
        assert!(format!("{e:#}").contains("the drain was cancelled"), "{e:#}");
        server.abort();
    }

    #[tokio::test]
    async fn an_old_daemon_gets_the_conversion_procedure_and_no_daemon_gives_the_lock() {
        let tmp = tempfile::tempdir().unwrap();
        let Seen::None(lock) = which_daemon(tmp.path(), "desk-pc").await.unwrap() else { panic!("no daemon") };
        drop(lock);
        let _held = crate::worker::daemon::lock_root(tmp.path()).unwrap().unwrap(); // what a running v2 daemon holds
        let _old = crate::worker::testing::old_daemon(tmp.path(), 2);
        let Seen::Old(text) = which_daemon(tmp.path(), "desk-pc").await.unwrap() else { panic!("old") };
        assert!(text.contains("`dat worker drain desk-pc`") && text.contains("systemctl --user stop dat-worker"), "{text}");
    }

    #[tokio::test]
    async fn a_newer_daemon_is_drainable_and_a_silent_one_is_not_called_old() {
        let tmp = tempfile::tempdir().unwrap();
        let _held = crate::worker::daemon::lock_root(tmp.path()).unwrap().unwrap();
        let _v4 = crate::worker::testing::old_daemon(tmp.path(), 4); // answers hello with version 4
        assert!(matches!(which_daemon(tmp.path(), "desk-pc").await.unwrap(), Seen::Drainable));
    }

    #[tokio::test]
    async fn a_quick_reopen_waits_for_the_old_sessions_end() {
        let tmp = tempfile::tempdir().unwrap();
        let _d = up(tmp.path()).await;
        let first = Drain::open(tmp.path(), "0.2.0", false).await.unwrap().unwrap();
        drop(first);
        assert!(Drain::open_retrying(tmp.path(), "0.2.0", false).await.unwrap().is_some());
    }

    /// The daemon's EOF usually wins the race above; here the old session ends only while the
    /// reopen is already being refused, so the retry itself is what passes.
    #[tokio::test]
    async fn a_reopen_retries_while_the_old_session_still_holds_the_drain() {
        let tmp = tempfile::tempdir().unwrap();
        let _d = up(tmp.path()).await;
        let first = Drain::open(tmp.path(), "0.2.0", false).await.unwrap().unwrap();
        let e = Drain::open(tmp.path(), "0.2.0", false).await.err().expect("held by the first session");
        assert!(format!("{e:#}").contains("already held by another admin session"), "{e:#}");
        let ender = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(300)).await;
            drop(first);
        });
        assert!(Drain::open_retrying(tmp.path(), "0.2.0", false).await.unwrap().is_some());
        ender.await.unwrap();
    }
}
