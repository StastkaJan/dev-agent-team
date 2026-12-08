use super::*;

/// What `shell` reports; the output went to the caller as it arrived.
#[derive(Debug)]
pub struct ShellResult {
    pub exit: Option<i32>,
    pub timed_out: bool,
    pub secs: f64,
}

/// Holds the key lock for `shell`; when the call is dropped before it finished, kills the
/// in-box command and sweeps before the lock goes. Inside a runtime that work runs as a task,
/// off the dropping thread; without one, the kill blocks (no sweep).
pub(super) struct ShellGuard {
    pub(super) lock: Option<std::fs::File>,
    /// Set while the command may still run.
    pub(super) armed: Option<(PathBuf, String, Checkout, String, Sink)>,
}

impl Drop for ShellGuard {
    fn drop(&mut self) {
        let Some((root, key, c, gate, sink)) = self.armed.take() else { return };
        let lock = self.lock.take();
        match tokio::runtime::Handle::try_current() {
            Ok(rt) => {
                rt.spawn(async move {
                    let note = kill_gate(&root, &key, &c, &gate).await;
                    if note.contains("failed") { eprintln!("dropped shell call in {}: {note}", box_name(&key)); }
                    if let Err(e) = settle_sweep(&root, &key, sweep(&root, &key).await, &sink) {
                        eprintln!("dropped shell call in {}: {e:#}", box_name(&key));
                    }
                    drop(lock);
                });
            }
            Err(_) => {
                let args = kill_args(&key, &c, &gate);
                let args: Vec<&str> = args.iter().map(String::as_str).collect();
                crate::runner::docker_call_sync("docker", &args, Duration::from_secs(60));
                drop(lock);
            }
        }
    }
}

/// The checkout a shell call runs in: the primary (no name, or its own), or a peer by name.
pub(super) fn shell_checkout(t: &Target, repo: Option<&str>) -> Result<Checkout> {
    let mut cs = checkouts(t)?;
    let Some(name) = repo else { return Ok(cs.swap_remove(0)) };
    match cs.iter().position(|c| c.repo == name) {
        Some(i) => Ok(cs.swap_remove(i)),
        None => bail!("{name} is not a peer of this run{}", match t.peers.is_empty() {
            true => String::new(),
            false => format!(" (peers: {})", t.peers.iter().map(|p| p.repo_name.as_str()).collect::<Vec<_>>().join(", ")),
        }),
    }
}

/// Runs `cmd` as `sh -c` in a compose service of the box in checkout `repo` (`None`: the target's,
/// `Target::target_checkout`; `service` `None`: that stack's own), from box folder `workdir`
/// (`None`: the checkout's mount), passing stdout and stderr merged to `on_out` as they arrive.
/// Returns when `sh` exits, not when background children close the pipes. Dropping the future
/// kills the command and frees the lock.
pub async fn shell(t: &Target, repo: Option<&str>, service: Option<&str>, workdir: Option<&str>, cmd: &str, timeout: Duration,
    on_out: &mut (dyn FnMut(&[u8]) + Send)) -> Result<ShellResult> {
    let stack = t.repo.stack.as_ref().context("repository has no stack")?;
    anyhow::ensure!(stack.compose.is_some(), "the box shell needs a compose stack");
    let lock = lock_key(&t.root, &t.key).await?;
    if let Some(failed) = ensure(t).await? {
        bail!("{}", failed.output);
    }
    let c = match repo { Some(_) => shell_checkout(t, repo)?, None => t.target_checkout()? };
    let mut marked = c.clone(); // kill_args/restart_args act on `stack.service`
    if let Some(s) = service { marked.stack.service = Some(s.into()); }
    let gate = crate::runner::random_key()?[..12].to_string();
    let mut guard = ShellGuard { lock: Some(lock), armed: Some((t.root.clone(), t.key.clone(), marked.clone(), gate.clone(), t.sink.clone())) };
    let started = Instant::now();
    let args = exec_args(&t.key, &c, cmd, &gate, service, workdir);
    let mut child = tokio::process::Command::new("docker").args(&args).kill_on_drop(true)
        .stdin(std::process::Stdio::null()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped()).spawn()?;
    // Bounded: a command printing faster than the caller reads is slowed, not buffered.
    let (tx, mut rx) = tokio::sync::mpsc::channel::<Vec<u8>>(16);
    fn pump<R: tokio::io::AsyncRead + Unpin + Send + 'static>(r: Option<R>, tx: tokio::sync::mpsc::Sender<Vec<u8>>) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            use tokio::io::AsyncReadExt;
            let Some(mut r) = r else { return };
            let mut chunk = vec![0u8; 8192];
            while let Ok(n @ 1..) = r.read(&mut chunk).await {
                if tx.send(chunk[..n].to_vec()).await.is_err() { break; }
            }
        })
    }
    let pumps = [pump(child.stdout.take(), tx.clone()), pump(child.stderr.take(), tx)];
    let deadline = tokio::time::Instant::now() + timeout;
    let status = {
        let mut wait = std::pin::pin!(child.wait());
        loop {
            tokio::select! {
                Some(c) = rx.recv() => on_out(&c),
                s = &mut wait => break Some(s?),
                _ = tokio::time::sleep_until(deadline) => break None,
            }
        }
    };
    // `sh` is done (or killed): hand over what is buffered, but don't wait for background children.
    let _ = tokio::time::timeout(Duration::from_secs(1), async { while let Some(c) = rx.recv().await { on_out(&c); } }).await;
    for p in &pumps { p.abort(); }
    let timed_out = status.is_none();
    if timed_out {
        let _ = child.start_kill();
        kill_gate(&t.root, &t.key, &marked, &gate).await;
    }
    guard.armed = None;
    let secs = started.elapsed().as_secs_f64();
    settle_sweep(&t.root, &t.key, sweep(&t.root, &t.key).await, &t.sink)?;
    Ok(ShellResult { exit: status.and_then(|s| s.code()), timed_out, secs })
}
