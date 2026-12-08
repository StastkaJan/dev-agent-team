use super::*;

/// One docker call, killed after `limit` or when the caller is cancelled.
pub(super) async fn docker_call(docker: &str, args: &[&str], limit: std::time::Duration) -> Result<std::process::Output> {
    let child = tokio::process::Command::new(docker).args(args)
        .stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null()).kill_on_drop(true).spawn()?;
    match tokio::time::timeout(limit, child.wait_with_output()).await {
        Ok(out) => Ok(out?),
        Err(_) => anyhow::bail!("docker {} timed out after {limit:?}", args.first().copied().unwrap_or_default()),
    }
}

/// `docker_call` for `Drop`: synchronous, and a hung docker is killed after `limit` rather
/// than holding the thread.
pub(crate) fn docker_call_sync(docker: &str, args: &[&str], limit: std::time::Duration) {
    let Ok(mut c) = std::process::Command::new(docker).args(args)
        .stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn() else { return };
    let until = std::time::Instant::now() + limit;
    loop {
        match c.try_wait() {
            Ok(None) if std::time::Instant::now() < until => std::thread::sleep(std::time::Duration::from_millis(10)),
            Ok(None) => {
                let _ = c.kill();
                let _ = c.wait();
                return;
            }
            _ => return,
        }
    }
}

/// `docker_call_sync` with the exit status and stdout; `None` when docker didn't start or was
/// killed at `limit`.
pub(crate) fn docker_output_sync(docker: &str, args: &[&str], limit: std::time::Duration) -> Option<(std::process::ExitStatus, String)> {
    let mut c = std::process::Command::new(docker).args(args)
        .stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().ok()?;
    let mut stdout = c.stdout.take()?;
    let reader = std::thread::spawn(move || {
        let mut s = String::new();
        let _ = std::io::Read::read_to_string(&mut stdout, &mut s);
        s
    });
    let until = std::time::Instant::now() + limit;
    let status = loop {
        match c.try_wait() {
            Ok(Some(st)) => break Some(st),
            Ok(None) if std::time::Instant::now() < until => std::thread::sleep(std::time::Duration::from_millis(10)),
            _ => {
                let _ = c.kill();
                let _ = c.wait();
                break None;
            }
        }
    };
    let out = reader.join().unwrap_or_default();
    Some((status?, out))
}
