//! Thin stdio ↔ unix-socket pipes (spec §4.1). `dat worker rpc` is what the laptop runs over
//! SSH: when SSH drops, only this pipe dies, the daemon and its ops carry on. `dat worker git-pipe`
//! is the command of git's `ext::` URLs: it announces its tunnel, then pipes git's protocol.
//! Plain threads: the bytes are copied as they come, nothing is parsed.

use super::proto::{self, Msg};
use anyhow::{Context, Result};
use std::io::{Read, Write};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// `dat worker rpc`: connects to the daemon of `root`, starting it if it isn't running.
pub fn rpc(root: &Path) -> Result<()> {
    let sock = super::daemon::socket_path(root);
    let stream = match UnixStream::connect(&sock) {
        Ok(s) => s,
        Err(_) => {
            start_daemon(root)?;
            wait_for(&sock, DAEMON_START, root)?
        }
    };
    pipe_stdio(stream)
}

/// `dat worker git-pipe`: one git tunnel end. `GIT_PROTOCOL` is forwarded if git sets it (for
/// `ext::` it doesn't, so tunnels speak protocol v0).
pub fn git_pipe(socket: &Path, id: &str) -> Result<()> {
    let mut s = UnixStream::connect(socket).with_context(|| format!("git-pipe: connect {}", socket.display()))?;
    let header = proto::encode(&Msg::Pipe { id: id.into(), git_protocol: std::env::var("GIT_PROTOCOL").unwrap_or_default() });
    s.write_all(format!("{header}\n").as_bytes())?;
    pipe_stdio(s)
}

/// Detached from this pipe's session (`setsid`), so it outlives SSH; output to daemon.log.
/// Two pipes may both start one: the second daemon finds the lock taken and exits.
/// `setsid` doesn't leave the login's cgroup: under logind `KillUserProcesses=yes` the daemon
/// dies with the SSH session unless the worker user has `loginctl enable-linger`.
fn start_daemon(root: &Path) -> Result<()> {
    let dir = root.join("data/worker");
    std::fs::create_dir_all(&dir)?;
    let log = std::fs::OpenOptions::new().create(true).append(true).open(dir.join("daemon.log"))?;
    Command::new("setsid").arg(std::env::current_exe()?).arg("--root").arg(root).args(["worker", "daemon"])
        .stdin(Stdio::null()).stdout(log.try_clone()?).stderr(log)
        .spawn().context("start dat worker daemon (needs setsid, from util-linux)")?;
    Ok(())
}

/// How long a new daemon may take to bind: it first cleans up after the last one, a bounded
/// docker call per box of its root (`daemon::remove_stale_with`). Polled, so the pipe connects
/// as soon as it binds.
const DAEMON_START: Duration = Duration::from_secs(90);

fn wait_for(sock: &Path, limit: Duration, root: &Path) -> Result<UnixStream> {
    let since = Instant::now();
    loop {
        match UnixStream::connect(sock) {
            Ok(s) => return Ok(s),
            Err(e) if since.elapsed() >= limit => {
                anyhow::bail!("dat worker daemon did not listen within {} s ({e}); see {}", limit.as_secs(), root.join("data/worker/daemon.log").display())
            }
            Err(_) => std::thread::sleep(Duration::from_millis(100)),
        }
    }
}

/// stdin → socket on a thread, socket → stdout here; stdout is flushed on every read, since
/// git and the RPC both wait for partial lines.
fn pipe_stdio(stream: UnixStream) -> Result<()> {
    let mut up = stream.try_clone()?;
    std::thread::spawn(move || {
        let _ = std::io::copy(&mut std::io::stdin().lock(), &mut up);
        let _ = up.shutdown(Shutdown::Write);
    });
    let mut down = stream;
    let mut out = std::io::stdout().lock();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = match down.read(&mut buf) {
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Ok(0) => return Ok(()),
            Err(e) => {
                eprintln!("dat worker: socket read: {e}");
                return Err(anyhow::Error::new(e).context("socket read"));
            }
            Ok(n) => n,
        };
        out.write_all(&buf[..n])?;
        out.flush()?;
    }
}
