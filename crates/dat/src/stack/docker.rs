use super::*;

/// How long one check may run, in a box or in its own container.
pub(crate) const EXEC_TIMEOUT: Duration = Duration::from_secs(3600);
/// How long a box waits for capacity, and how often it looks again. Short in unit tests, so
/// a box test never waits hours on someone else's box.
pub(super) const WAIT_LIMIT: Duration = Duration::from_secs(if cfg!(test) { 60 } else { 2 * 3600 });
pub(super) const WAIT_POLL: Duration = Duration::from_secs(if cfg!(test) { 3 } else { 15 });

pub(super) fn docker(args: &[&str]) -> Result<std::process::Output> {
    Ok(std::process::Command::new("docker").args(args).output()?)
}

pub(super) async fn docker_async(args: &[String], timeout: Duration) -> Result<(bool, String)> {
    let (status, text) = docker_timed(args, timeout).await?;
    Ok(match status {
        Some(ok) => (ok, text),
        None => (false, with_timeout_note(&text, &format!("timed out after {} s", timeout.as_secs()))),
    })
}

/// Output so far, then the timeout note on its own line.
pub(crate) fn with_timeout_note(text: &str, note: &str) -> String {
    if text.is_empty() || text.ends_with('\n') { format!("{text}{note}") } else { format!("{text}\n{note}") }
}

/// (exit ok, stdout and stderr as they arrived); the status is `None` on timeout, and the text
/// is then what the command printed so far. Only the `docker` client is killed on timeout;
/// what it started keeps running.
pub(super) async fn docker_timed(args: &[String], timeout: Duration) -> Result<(Option<bool>, String)> {
    let mut docker = tokio::process::Command::new("docker");
    docker.args(args);
    run_timed(docker, timeout).await
}

/// `docker_timed` for a command already built.
pub(crate) async fn run_timed(mut command: tokio::process::Command, timeout: Duration) -> Result<(Option<bool>, String)> {
    use std::sync::{Arc, Mutex};
    fn pump<R: tokio::io::AsyncRead + Unpin + Send + 'static>(r: Option<R>, buf: Arc<Mutex<Vec<u8>>>) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            use tokio::io::AsyncReadExt;
            let Some(mut r) = r else { return };
            let mut chunk = [0u8; 8192];
            while let Ok(n @ 1..) = r.read(&mut chunk).await {
                buf.lock().unwrap().extend_from_slice(&chunk[..n]);
            }
        })
    }
    let mut child = command.kill_on_drop(true)
        .stdin(std::process::Stdio::null()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped()).spawn()?;
    let buf = Arc::new(Mutex::new(Vec::new()));
    let (mut out, mut err) = (pump(child.stdout.take(), buf.clone()), pump(child.stderr.take(), buf.clone()));
    let done = tokio::time::timeout(timeout, async {
        let status = child.wait().await;
        let _ = (&mut out).await;
        let _ = (&mut err).await;
        status
    }).await;
    let status = match done {
        Ok(status) => Some(status?.success()),
        Err(_) => {
            let _ = child.start_kill();
            out.abort();
            err.abort();
            None
        }
    };
    let text = String::from_utf8_lossy(&buf.lock().unwrap()).into_owned();
    Ok((status, text))
}

/// `docker exec <box> sh -c <script>` as box root, in /work.
pub(super) async fn in_box(key: &str, script: &str, timeout: Duration) -> Result<(bool, String)> {
    in_box_at(key, "/work", &[], script, timeout).await
}

/// `docker exec` arguments for `sh -c <script>` in `dir`, with `env` set.
pub(super) fn in_box_args(key: &str, dir: &str, env: &[(String, String)], script: &str) -> Vec<String> {
    let mut a = vec!["exec".to_string()];
    for (k, v) in env { a.extend(["-e".into(), format!("{k}={v}")]); }
    a.extend(["-w".into(), dir.into(), box_name(key), "sh".into(), "-c".into(), script.into()]);
    a
}

/// `in_box` in another directory, with environment.
pub(super) async fn in_box_at(key: &str, dir: &str, env: &[(String, String)], script: &str, timeout: Duration) -> Result<(bool, String)> {
    docker_async(&in_box_args(key, dir, env, script), timeout).await
}

pub fn list() -> Result<Vec<BoxInfo>> {
    let out = docker(&["ps", "-a", "--filter", "label=dat.box", "--format", PS_FORMAT])?;
    anyhow::ensure!(out.status.success(), "docker ps: {}", String::from_utf8_lossy(&out.stderr).trim());
    Ok(parse_ps(&String::from_utf8_lossy(&out.stdout)))
}

pub(super) fn ids() -> Result<(u32, u32)> {
    let id = |f: &str| -> Result<u32> { Ok(String::from_utf8(std::process::Command::new("id").arg(f).output()?.stdout)?.trim().parse()?) };
    Ok((id("-u")?, id("-g")?))
}

pub(super) fn stderr(out: &std::process::Output) -> String {
    String::from_utf8_lossy(&out.stderr).trim().to_string()
}

/// Whether box `key` runs. Only a container docker says doesn't exist counts as not running:
/// a failed `docker inspect` is an error, never "nothing runs".
pub(super) fn box_running(key: &str) -> Result<bool> {
    let out = docker(&["inspect", "-f", "{{.State.Running}}", &box_name(key)])?;
    running_state(out.status.success(), &String::from_utf8_lossy(&out.stdout), &stderr(&out), &box_name(key))
}

/// Docker's answer that `name` doesn't exist (`No such object: <name>`, in either case), not
/// any error that says "no such" (a host, a socket, a context): those are errors.
pub(super) fn not_found(stderr: &str, name: &str) -> bool {
    let (e, name) = (stderr.to_ascii_lowercase(), name.to_ascii_lowercase());
    ["no such object: ", "no such container: ", "no such network: "].iter().any(|m| e.contains(&format!("{m}{name}")))
        || e.contains(&format!("network {name} not found"))
}

pub(super) fn running_state(ok: bool, stdout: &str, stderr: &str, name: &str) -> Result<bool> {
    match (ok, stdout.trim()) {
        (true, "true") => Ok(true),
        (true, "false") => Ok(false),
        (false, _) if not_found(stderr, name) => Ok(false),
        _ => bail!("docker inspect: {}", if stderr.trim().is_empty() { stdout.trim() } else { stderr.trim() }),
    }
}
