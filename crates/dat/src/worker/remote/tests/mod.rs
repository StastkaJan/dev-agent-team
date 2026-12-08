use super::*;
use crate::worker::daemon::{self, socket_path};
use crate::worker::testing::{fake_job, files_under, FakeExecutor};
use dat_core::stream::Signal;
use tokio::io::AsyncBufReadExt;
use super::proto::McpCall;
use base64::{engine::general_purpose::STANDARD as B64, Engine};

mod calls;
mod cancel;
mod connection;
mod executor;
mod mcp;
mod paired;
mod refusals;
mod status;
mod transfer;

fn fast() -> Timing {
    Timing { base: Duration::from_millis(50), max: Duration::from_millis(200), give_up: Duration::from_secs(10) }
}

async fn pair() -> (tempfile::TempDir, tempfile::TempDir, daemon::Handle, RemoteExecutor) {
    let (laptop, worker) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let d = daemon::spawn(worker.path(), "w", Arc::new(FakeExecutor), "/nonexistent/dat".into()).await.unwrap();
    let r = RemoteExecutor::new("w", laptop.path(), Transport::Unix(socket_path(worker.path())), 2).unwrap().with_timing(fast());
    (laptop, worker, d, r)
}

fn lines(n: usize) -> Vec<String> {
    (0..n).map(|i| format!("l{i}")).collect()
}

fn job(lines: &[String], gap_ms: u64) -> JobSpec {
    fake_job(&lines.iter().map(String::as_str).collect::<Vec<_>>(), gap_ms)
}

/// The op's status on the worker, once it is `want` (or after 5 s).
async fn status_becomes(d: &daemon::Handle, id: &str, want: &str) -> String {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let s = d.daemon.ops.status(id).unwrap().map(|s| s.as_str().to_string()).unwrap_or_default();
        if s == want || Instant::now() > deadline {
            return s;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

fn set(images: &[&str]) -> std::collections::BTreeSet<String> {
    images.iter().map(|s| s.to_string()).collect()
}

fn unreachable(tmp: &Path, give_up_ms: u64) -> RemoteExecutor {
    RemoteExecutor::new("gone", tmp, Transport::Unix(tmp.join("none.sock")), 1).unwrap()
        .with_timing(Timing { base: Duration::from_millis(20), max: Duration::from_millis(50), give_up: Duration::from_millis(give_up_ms) })
}

/// An agent op running on the worker, started over `r`'s connection.
async fn running(r: &RemoteExecutor, d: &daemon::Handle, id: &str) {
    let c = r.conn().await.unwrap();
    let args = serde_json::to_value(fake_job(&["a"; 50], 100)).unwrap();
    assert!(matches!(c.start_op(id, "agent_job", &args).await, Some(Msg::Started { .. })));
    assert_eq!(status_becomes(d, id, "running").await, "running");
}

async fn gone(p: &Path) -> bool {
    for _ in 0..250 {
        if !p.exists() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    false
}

/// Running, not a zombie waiting to be reaped.
fn alive(pid: &str) -> bool {
    let stat = std::fs::read_to_string(Path::new("/proc").join(pid.trim()).join("stat")).unwrap_or_default();
    stat.rsplit_once(") ").is_some_and(|(_, rest)| !rest.starts_with('Z') && !rest.starts_with('X'))
}
