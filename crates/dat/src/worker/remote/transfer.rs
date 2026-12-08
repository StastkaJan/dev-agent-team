use super::*;

impl RemoteExecutor {
    /// Runs `git fetch` in the laptop's source through a tunnel to the worker's upload-pack of
    /// the run branch. One connection: a tunnel never resumes.
    pub(crate) async fn fetch_via(&self, spec: &FetchSpec, refspecs: &[String]) -> Result<()> {
        crate::git::check_branch(&spec.branch)?;
        let tmp = tempfile::Builder::new().prefix("dat-tunnel-").tempdir()?;
        let sock = tmp.path().join("t.sock");
        let listener = tokio::net::UnixListener::bind(&sock)?;
        let id = runner::random_key()?;
        let url = tunnel::ext_url(&tunnel::pipe_argv(&self.pipe_exe, &sock, &id));
        let fetch = tunnel::fetch(&spec.source, &url, refspecs, None);
        let serve = self.serve_fetch_back(listener, &id, spec);
        tokio::pin!(fetch, serve);
        // A git that fails first drops `serve`: its tunnel closes and its op is cancelled.
        // A `serve` that fails first closes the git-pipe's socket, and git fails soon after.
        let mut fetched = None;
        let served = tokio::select! {
            s = &mut serve => s,
            f = &mut fetch => {
                f?;
                fetched = Some(Ok(()));
                (&mut serve).await
            }
        };
        let fetched = match fetched {
            Some(f) => f,
            None => fetch.await,
        };
        served?;
        fetched
    }

    /// The laptop's end of one fetch-back tunnel: the git-pipe git started on `listener`, and
    /// the worker's `upload_pack` op (tunnel id = op id) to its result.
    async fn serve_fetch_back(&self, listener: tokio::net::UnixListener, id: &str, spec: &FetchSpec) -> Result<()> {
        let (stream, _) = tokio::time::timeout(Duration::from_secs(60), listener.accept()).await
            .map_err(|_| anyhow::anyhow!("git did not start the git-pipe"))??;
        drop(listener);
        let (r, w) = stream.into_split();
        let mut r = BufReader::new(r);
        let header = match tokio::time::timeout(Duration::from_secs(30), proto::read_line_capped(&mut r, LINE_MAX)).await
            .map_err(|_| anyhow::anyhow!("git-pipe: no header"))?? {
            Line::Text(l) => l,
            other => bail!("git-pipe: no header ({other:?})"),
        };
        let Msg::Pipe { id: got, git_protocol } = proto::decode(&header)? else { bail!("git-pipe: unexpected header {header:?}") };
        ensure!(got == id, "git-pipe for tunnel {got:?}, expected {id}");
        let conn = self.conn().await?;
        let Ok(_follow) = conn.follows.acquire().await else { bail!("lost the worker connection during fetch-back") };
        let (tx, rx) = mpsc::channel(TUNNEL_CAP);
        conn.tunnels.lock().unwrap().insert(id.to_string(), tx);
        // Not one of `local`'s tasks: it delivers what the worker sent after the op's result.
        tokio::spawn(tunnel::pump_in(rx, w));
        let mut local = LocalTunnel { conn: conn.clone(), id: id.to_string(), tasks: vec![] };
        let mut sub = conn.subscribe(id);
        // Armed before the start goes out: the op may run even if no `started` comes back.
        let mut cancel = CancelGuard { exec: self, id, armed: true };
        let args = json!({"repo": spec.repo, "branch": spec.branch, "git_protocol": git_protocol});
        let started = conn.start_op(id, "upload_pack", &args).await.context("lost the worker connection")?;
        if let Msg::Started { status, .. } = &started {
            if let Some(refused) = start_refused(&self.name, id, status) {
                cancel.armed = false;
                return Err(refused);
            }
            if let Some(e) = status.strip_prefix("error: ") {
                cancel.armed = false;
                bail!("worker {}: upload_pack: {e}", self.name);
            }
        }
        local.tasks.push(tokio::spawn(tunnel::pump_out(id.to_string(), r, conn.sender())).abort_handle());
        ensure!(conn.send(Msg::Follow { id: id.to_string(), from_seq: 0 }).await, "lost the worker connection during fetch-back");
        loop {
            match sub.recv().await {
                Some(Msg::Result { err: Some(e), .. }) if e.starts_with("follow refused") => bail!("worker {}: {e}", self.name),
                Some(Msg::Result { err: Some(e), .. }) => {
                    cancel.armed = false;
                    return Err(result_forbidden(&self.name, &e).unwrap_or_else(|| remote_error(&self.name, &e)));
                }
                Some(Msg::Result { .. }) => {
                    cancel.armed = false;
                    return Ok(());
                }
                Some(Msg::Event { data, .. }) if data.get("tunnel_error").is_some() => {
                    bail!("worker {}: tunnel failed: {}", self.name, data["tunnel_error"]["error"].as_str().unwrap_or_default())
                }
                Some(_) => {}
                None => bail!("worker {}: lost the connection during fetch-back", self.name),
            }
        }
    }

    /// `files:` contents to the worker as chunks of one `box_files` op (spec §6.1); the op's
    /// arguments carry only names and sizes. Chunks never resume: a dropped connection is a
    /// new attempt, as with code sync.
    pub(crate) async fn ship_files(&self, key: &str, manifest: &[ShippedFile], data: Arc<Vec<u8>>) -> Result<()> {
        self.ship_files_of(key, None, manifest, data).await
    }

    /// `ship_files` of a peer's files: staged in the peer's own dir.
    pub(crate) async fn ship_peer_files(&self, key: &str, repo: &str, manifest: &[ShippedFile], data: Arc<Vec<u8>>) -> Result<()> {
        self.ship_files_of(key, Some(repo), manifest, data).await
    }

    /// Ships the `files:` a gate names, the primary's and each peer's, and makes `gate` name
    /// the manifests of the bytes shipped (each file is read once).
    pub(super) async fn ship_gate_files(&self, gate: &mut GateSpec) -> Result<()> {
        if !gate.files.is_empty() {
            let (manifest, data) = crate::worker::files::read_for_shipping(&gate.files)?;
            self.ship_files(&gate.key, &manifest, Arc::new(data)).await?;
            gate.files = manifest;
        }
        for p in gate.peers.iter_mut().filter(|p| !p.files.is_empty()) {
            let (manifest, data) = crate::worker::files::read_for_shipping(&p.files)?;
            self.ship_peer_files(&gate.key, &p.repo_name, &manifest, Arc::new(data)).await?;
            p.files = manifest;
        }
        Ok(())
    }

    async fn ship_files_of(&self, key: &str, repo: Option<&str>, manifest: &[ShippedFile], data: Arc<Vec<u8>>) -> Result<()> {
        let mut args = json!({"key": key, "files": manifest});
        if let Some(repo) = repo {
            args["repo"] = json!(repo);
        }
        let mut last = None;
        for _ in 0..3 {
            let op = runner::random_key()?;
            // The attempt's chunk sender: it stops with its attempt, however that ends.
            let mut sender = AbortOnDrop(None);
            let r = self.call_once(&op, "box_files", &args, |conn, ev| {
                if let Some(e) = ev.get("tunnel_error") {
                    let why = e["error"].as_str().unwrap_or_default();
                    return Err(Transient(format!("worker {}: the files tunnel failed: {why}", self.name)).into());
                }
                if ev["files"] == "send" {
                    ensure!(sender.0.is_none(), "worker {}: asked for the files twice", self.name);
                    let (tx, id, data) = (conn.sender(), op.clone(), data.clone());
                    sender.0 = Some(tokio::spawn(async move {
                        let mut seq = 0;
                        for piece in data.chunks(FILES_CHUNK) {
                            if tx.send(Msg::chunk(&id, seq, piece)).await.is_err() {
                                return;
                            }
                            seq += 1;
                        }
                        let _ = tx.send(Msg::chunk_eof(&id, seq)).await;
                    }).abort_handle());
                }
                Ok(())
            }).await;
            drop(sender);
            match r {
                Ok(_) => return Ok(()),
                // A refusal (caps, names, the key) or a lost worker: another attempt can't help.
                Err(e) if e.downcast_ref::<Transient>().is_none() => return Err(e),
                Err(e) => {
                    eprintln!("worker {}: shipping files failed, retrying: {e:#}", self.name);
                    last = Some(e);
                }
            }
        }
        Err(last.expect("three attempts").context(format!("worker {}: shipping `files:` failed three times", self.name)))
    }

    /// The run branch into `refs/dat-incoming/<key>`; after the connectivity check it becomes
    /// `refs/dat/run/<key>` (spec §11a). The refspec is ours, so the worker can't move any other
    /// ref here, and the incoming ref goes on every path out.
    pub(super) async fn fetch_once(&self, spec: &FetchSpec) -> Result<String> {
        let incoming = format!("refs/dat-incoming/{}", spec.key);
        let _incoming = DeleteRef(&spec.source, incoming.clone());
        let _ = crate::git::delete_ref(&spec.source, &incoming); // a crashed attempt's
        let refspecs = [format!("+refs/heads/{}:{incoming}", spec.branch)];
        self.fetch_via(spec, &refspecs).await?;
        let sha = crate::git::rev_parse(&spec.source, &format!("{incoming}^{{commit}}"))?;
        ensure!(crate::git::valid_sha(&sha), "fetch-back: {sha:?} is not a commit id");
        crate::git::fsck_connectivity(&spec.source, &sha)?;
        crate::git::update_ref(&spec.source, &format!("refs/dat/run/{}", spec.key), &sha)?;
        Ok(sha)
    }
}

/// One tunnel's local end on this machine. Dropped, it closes the tunnel and stops its
/// tasks (and so the process they hold: upload-pack, or the git-pipe's socket).
pub(super) struct LocalTunnel {
    conn: Arc<Conn>,
    id: String,
    tasks: Vec<tokio::task::AbortHandle>,
}

impl Drop for LocalTunnel {
    fn drop(&mut self) {
        self.tasks.iter().for_each(tokio::task::AbortHandle::abort);
        self.conn.close_tunnel(&self.id);
        self.conn.unsubscribe(&self.id);
    }
}

/// Serves one tunnel of a worker's fetch from this machine: upload-pack on `git_dir`, showing
/// only the refs under `show`, in protocol v0 whatever the worker asks for.
pub(super) fn serve_upload_pack(conn: &Arc<Conn>, id: &str, git_dir: &Path, show: &str) -> Result<LocalTunnel> {
    ensure!(crate::worker::ops::valid_id(id), "invalid tunnel id {id:?}");
    let mut child = tunnel::upload_pack_cmd(git_dir, show).spawn().context("git upload-pack")?;
    let (tx, rx) = mpsc::channel(TUNNEL_CAP);
    {
        let mut tunnels = conn.tunnels.lock().unwrap();
        ensure!(!tunnels.contains_key(id), "tunnel {id} is open already");
        tunnels.insert(id.to_string(), tx);
    }
    let mut local = LocalTunnel { conn: conn.clone(), id: id.to_string(), tasks: vec![] };
    let stdin = child.stdin.take().context("upload-pack stdin")?;
    let stdout = child.stdout.take().context("upload-pack stdout")?;
    local.tasks.push(tokio::spawn(tunnel::pump_in(rx, stdin)).abort_handle());
    let (c, tid) = (conn.clone(), id.to_string());
    // Owns the child: aborting it kills upload-pack (`kill_on_drop`).
    local.tasks.push(tokio::spawn(async move {
        tunnel::pump_out(tid, stdout, c.sender()).await;
        let _ = child.wait().await;
    }).abort_handle());
    Ok(local)
}

/// Deletes a ref of the laptop's checkout when dropped.
struct DeleteRef<'a>(&'a Path, String);

impl Drop for DeleteRef<'_> {
    fn drop(&mut self) {
        let _ = crate::git::delete_ref(self.0, &self.1);
    }
}
