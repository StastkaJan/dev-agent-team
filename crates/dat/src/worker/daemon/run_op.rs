use super::*;

/// `status` answers prepared at once on this worker, all laptops together.
pub(super) const STATUS_AT_ONCE: usize = 2;

#[derive(Deserialize)]
struct GateArgs {
    spec: GateSpec,
    kind: GateKind,
}

#[derive(Deserialize)]
struct RefreshPeerArgs {
    spec: GateSpec,
    repo: String,
    sha: String,
}

#[derive(Deserialize)]
struct GitArgs {
    wt: PathBuf,
    op: GitOp,
}

#[derive(Deserialize)]
struct RestartArgs {
    wt: PathBuf,
    branch: String,
    base: String,
}

#[derive(Deserialize)]
struct KeyArgs {
    key: String,
}

#[derive(Deserialize)]
struct ReapArgs {
    keep: Vec<String>,
}

fn args<T: serde::de::DeserializeOwned>(op: &str, v: Value) -> Result<T> {
    serde_json::from_value(v).with_context(|| format!("{op}: bad arguments"))
}

/// Image names reach `docker run` as arguments: no options, no splitting.
fn check_image(what: &str, image: &str) -> Result<()> {
    ensure!(!image.starts_with('-') && !image.chars().any(char::is_whitespace), "{what} image {image:?} is not an image name");
    Ok(())
}

/// `text` with every secret blanked (`runner::redact`'s `<redacted>`; an empty secret is skipped).
fn redact_all(text: &str, secrets: &[String]) -> String {
    secrets.iter().fold(text.to_string(), |t, s| crate::runner::redact(&t, s))
}

/// Every string in `v` (keys too) with every secret blanked.
fn redact_value(v: Value, secrets: &[String]) -> Value {
    match v {
        Value::String(t) => Value::String(redact_all(&t, secrets)),
        Value::Array(a) => Value::Array(a.into_iter().map(|x| redact_value(x, secrets)).collect()),
        Value::Object(o) => Value::Object(o.into_iter().map(|(k, x)| (redact_all(&k, secrets), redact_value(x, secrets))).collect()),
        other => other,
    }
}

pub(super) fn commit_id(rev: &str) -> Result<()> {
    ensure!(crate::git::valid_sha(rev), "{rev:?} is not a commit id");
    Ok(())
}

/// A `/refs` sync names at most `MAX_REF_BRANCHES` valid branches and as many `extra` commits
/// (peers'), and wants exactly the tips and the extras.
pub(super) fn check_ref_branches(branches: &BTreeMap<String, String>, wants: &[String], extra: &[String]) -> Result<()> {
    ensure!(extra.len() <= crate::executor::MAX_REF_BRANCHES, "refs: {} extra commits; at most {}", extra.len(), crate::executor::MAX_REF_BRANCHES);
    for sha in extra {
        commit_id(sha)?;
    }
    ensure!(branches.len() <= crate::executor::MAX_REF_BRANCHES, "refs: {} branches; at most {}", branches.len(), crate::executor::MAX_REF_BRANCHES);
    for (b, sha) in branches {
        crate::git::check_branch(b)?;
        commit_id(sha)?;
    }
    let mut want: Vec<&String> = wants.iter().collect();
    want.sort();
    want.dedup();
    let mut named: Vec<&String> = branches.values().chain(extra).collect();
    named.sort();
    named.dedup();
    ensure!(want == named, "refs: the wanted commits are not the branches' tips and the extra commits");
    Ok(())
}

impl Daemon {
    /// Answers `status` off the reader (proto `Msg::Status`): every reply is a `capacity`
    /// tagged with the ask's id. Refused at once while this connection has an answer in flight,
    /// or while `STATUS_AT_ONCE` answers are being prepared worker-wide.
    pub(super) async fn status(self: &Arc<Self>, me: &Session, args: Value) {
        use crate::worker::status::Capacity;
        let id = args.get("id").and_then(Value::as_u64).unwrap_or(0);
        let reply = |c: Capacity| Msg::Capacity(serde_json::to_value(c).unwrap_or(Value::Null));
        let refuse = |why: &str| reply(Capacity::refused(id, format!("status: {why}")));
        let Ok(mine) = me.status.clone().try_acquire_owned() else {
            return me.send(refuse("status already in progress on this connection")).await;
        };
        let Ok(slot) = self.status_slots.clone().try_acquire_owned() else {
            return me.send(refuse("two answers are being prepared already; ask again")).await;
        };
        self.status_pending.fetch_add(1, Ordering::SeqCst);
        let (this, tx, client) = (self.clone(), me.tx.clone(), me.client.clone());
        tokio::spawn(async move {
            let c = this.answer_status(&client, args).await.unwrap_or_else(|e| Capacity::refused(id, format!("status: {e:#}")));
            drop(slot);
            let _ = tx.send(reply(c)).await;
            this.status_pending.fetch_sub(1, Ordering::SeqCst);
            drop(mine);
        });
    }

    /// `status` for `client` (spec §7.3). An error may quote the asker's own values; never the
    /// worker's files or Docker output.
    async fn answer_status(&self, client: &str, args: Value) -> Result<crate::worker::status::Capacity> {
        let args: crate::worker::status::StatusArgs = serde_json::from_value(args).map_err(|_| anyhow!("bad arguments"))?;
        crate::worker::status::check_args(&args)?;
        // Named, not quoted: a YAML error holds the file's text and the worker's own path.
        let (limits, max) = worker_boxes(&self.root).and_then(|b| crate::stack::limits(&b))
            .and_then(|l| Ok((l, worker_jobs_max(&self.root)?)))
            .map_err(|_| anyhow!("the worker's config/local/worker/profile.yaml has an invalid `boxes:` or `jobs_max`; fix it on the worker"))?;
        let facts = crate::worker::status::gather(self.host_docker.as_deref(), &self.root).await;
        let (running, mine, sessions) = self.job_counts(client);
        let jobs = crate::worker::status::Jobs { running, mine, max, sessions };
        let ops = self.live.lock().unwrap().len();
        Ok(crate::worker::status::capacity(&facts, &args, &limits, jobs, ops, &self.owners(), client, &self.root.join("data/worktrees")))
    }

    pub(super) async fn run_op(self: Arc<Self>, id: String, op: String, a: Value, owner: Session) -> Result<Value> {
        let exec = self.exec.clone();
        Ok(match op.as_str() {
            "agent_job" => {
                // A serde error could quote a value, the token among them.
                let mut spec: JobSpec = serde_json::from_value(a).map_err(|_| anyhow!("bad agent_job args"))?;
                if let Some(r) = spec.input_blob.take() {
                    ensure!(spec.input.is_null(), "agent_job: input and input_blob both given");
                    let (root, client) = (self.root.clone(), owner.client.clone());
                    let bytes = tokio::task::spawn_blocking(move || crate::worker::blobs::take(&root, &r, &client)).await??;
                    spec.input = serde_json::from_slice(&bytes).map_err(|_| anyhow!("agent_job: input blob is not JSON"))?;
                }
                let mut secrets = vec![spec.token.1.clone()];
                secrets.extend(spec.worker_mcp.as_ref().map(|m| m.key.clone()));
                let out = self.agent_job(&id, spec, &owner).await.map_err(|e| anyhow!(redact_all(&format!("{e:#}"), &secrets)))?;
                redact_value(out, &secrets)
            }
            "mcp_probe" => {
                #[derive(Deserialize)]
                struct ProbeArgs {
                    mcp: crate::executor::WorkerMcp,
                    server: String,
                }
                // A serde error could quote the key.
                let p: ProbeArgs = serde_json::from_value(a).map_err(|_| anyhow!("bad mcp_probe args"))?;
                crate::worker::mcp_fwd::check_worker_mcp(&p.mcp)?;
                ensure!(p.mcp.servers.contains(&p.server), "mcp_probe: {} isn't one of its servers", p.server);
                let (endpoint, one) = self.ensure_forwarder().await?;
                let secrets = [p.mcp.key.clone()];
                let _route = self.mcp.add(&p.mcp.key, &id, "probe", &p.mcp.servers, &owner)?;
                drop(one);
                let n = match self.host_docker.clone() {
                    Some(docker) => crate::worker::mcp_fwd::probe_container(&docker, &endpoint, &p.server, &p.mcp.key).await,
                    None => crate::worker::mcp_fwd::probe_in_process(&self.root, &p.mcp.key, &p.server).await,
                }.map_err(|e| anyhow!(redact_all(&format!("{e:#}"), &secrets)))?;
                json!({"tools": n})
            }
            "gate" => {
                let mut g: GateArgs = args(&op, a)?;
                self.check_gate(&mut g.spec, &owner.client).await?;
                let _turn = self.turn(&g.spec.key).await;
                serde_json::to_value(exec.gate(&g.spec, g.kind, self.box_sink(&id)).await?)?
            }
            "git" => {
                let g: GitArgs = args(&op, a)?;
                let key = self.own_worktree(&g.wt, None, &owner.client).await?;
                match &g.op {
                    GitOp::Diff { base, .. } | GitOp::Squash { base, .. } | GitOp::ChangedFiles { base } => commit_id(base)?,
                    GitOp::ResetTo { sha } | GitOp::PutBack { base: sha, .. } => commit_id(sha)?,
                    GitOp::Rebase { from, onto } => {
                        commit_id(from)?;
                        commit_id(onto)?;
                    }
                    GitOp::Head | GitOp::CommitAll { .. } | GitOp::SnapshotTree | GitOp::IsClean => {}
                }
                let _turn = self.turn(&key).await;
                serde_json::to_value(exec.git(&g.wt, g.op).await?)?
            }
            "refresh_peer" => {
                let mut r: RefreshPeerArgs = args(&op, a)?;
                ensure!(crate::peers::name_ok(&r.repo), "peer {:?}: invalid repository name", r.repo);
                commit_id(&r.sha)?;
                self.check_gate(&mut r.spec, &owner.client).await?;
                ensure!(r.spec.peers.iter().any(|p| p.repo_name == r.repo), "peer {}: not part of this run", r.repo);
                let _turn = self.turn(&r.spec.key).await;
                exec.refresh_peer(&r.spec, &r.repo, &r.sha, self.box_sink(&id)).await?;
                Value::Null
            }
            "prepare_peer_worktrees" => {
                let spec: crate::executor::PeerWorktreeSpec = args(&op, a)?;
                crate::stack::check_key(&spec.key)?;
                for p in &spec.peers {
                    ensure!(crate::peers::name_ok(&p.repo), "peer {:?}: invalid repository name", p.repo);
                    commit_id(&p.sha)?;
                    if let Some(b) = &p.branch {
                        crate::git::check_branch(b)?;
                    }
                }
                for repo in &spec.keep {
                    ensure!(crate::peers::name_ok(repo), "peer {repo:?}: invalid repository name");
                }
                self.claim(&spec.key, &owner.client).await?;
                let _turn = self.turn(&spec.key).await;
                serde_json::to_value(exec.prepare_peer_worktrees(&spec).await?)?
            }
            "prepare_worktree" => {
                let mut spec: WorktreeSpec = args(&op, a)?;
                crate::stack::check_key(&spec.key)?;
                if spec.detached {
                    ensure!(spec.branch.is_empty(), "a detached checkout names no branch");
                } else {
                    crate::git::check_branch(&spec.branch)?;
                }
                commit_id(&spec.start)?;
                self.claim(&spec.key, &owner.client).await?;
                spec.source = None; // a worker only has the bare repo the tunnel filled
                serde_json::to_value(exec.prepare_worktree(&spec).await?)?
            }
            "restart" => {
                let r: RestartArgs = args(&op, a)?;
                let key = self.own_worktree(&r.wt, None, &owner.client).await?;
                crate::git::check_branch(&r.branch)?;
                commit_id(&r.base)?;
                let _turn = self.turn(&key).await;
                exec.restart(&r.wt, &r.branch, &r.base).await?;
                Value::Null
            }
            "forget" | "sweep" | "teardown" => {
                let k: KeyArgs = args(&op, a)?;
                crate::stack::check_key(&k.key)?;
                self.claim(&k.key, &owner.client).await?;
                match op.as_str() {
                    "forget" => exec.forget(&k.key).await?,
                    "sweep" => exec.sweep(&k.key, self.box_sink(&id)).await?,
                    _ => exec.teardown(&k.key).await?,
                }
                // Forget removes the worktree: the key is free. A torn-down box's run goes on.
                // The box's `files:` go with it (spec §6.1); the next box gets a new shipment.
                match op.as_str() {
                    "forget" => {
                        self.drop_staged(&k.key).await;
                        self.release(&k.key, &owner.client, true).await
                    }
                    "teardown" => {
                        self.drop_staged(&k.key).await;
                        self.release(&k.key, &owner.client, false).await
                    }
                    _ => {}
                }
                Value::Null
            }
            "reap" => {
                let r: ReapArgs = args(&op, a)?;
                thaw(&self.host_docker, &self.root).await;
                let one = self.owners_lock.lock().await;
                // Only this laptop's boxes go: every box another client started stays.
                let mut keep = r.keep;
                keep.extend(self.owners().into_iter().filter(|(_, c)| c != &owner.client).map(|(k, _)| k));
                keep.sort();
                keep.dedup();
                let reaped = exec.reap(keep.clone()).await?;
                let removed: Vec<&String> = reaped.removed.iter().filter(|k| crate::stack::valid_key(k)).collect();
                // Staged files go before the key is released, as in teardown: once released,
                // another laptop may claim it and stage its own. No cycle: `stage` never waits
                // for the owners lock while it holds the staging lock.
                for k in &removed {
                    self.drop_staged(k).await;
                    self.release_locked(k, &owner.client, false);
                }
                drop(one);
                self.drop_stale_staged(&keep).await;
                serde_json::to_value(reaped)?
            }
            "sync_code" => self.sync(&id, args(&op, a)?, owner.id).await?,
            "upload_pack" => self.upload_pack(&id, args(&op, a)?, owner).await?,
            "box_files" => self.box_files(&id, args(&op, a)?, owner).await?,
            "blob_put" => {
                let r: proto::BlobRef = args(&op, a)?;
                r.check()?;
                ensure!(crate::worker::ops::valid_id(&id), "invalid tunnel id {id:?}");
                let deadline = deadline_for(&owner, BLOB_DEADLINE, r.size);
                let _slot = self.blob_slots.acquire(owner.paired, slot_lifetime(deadline, false)).await
                    .map_err(|_| anyhow!("blob: {BLOBS_AT_ONCE} uploads at once already on this worker; try again later"))?;
                let mut inc = crate::worker::blobs::Incoming::create(&self.root, &r, &owner.client)?;
                self.receive_chunks(&id, &owner, r.size, json!({"blob": "send"}), "blob", deadline, &mut |b| inc.write(b)).await?;
                tokio::task::spawn_blocking(move || inc.finish()).await??;
                json!({"blob": r.id})
            }
            // Only the op's owner, by spec §5.3's table (`op_access`).
            "blob_get" => {
                #[derive(Deserialize)]
                struct GetArgs {
                    #[serde(default)]
                    op: Option<String>,
                    #[serde(default)]
                    blob: Option<proto::BlobRef>,
                }
                let g: GetArgs = args(&op, a)?;
                let (reader, size): (Box<dyn tokio::io::AsyncRead + Send + Unpin>, u64) = match (g.op, g.blob) {
                    (Some(o), None) => {
                        ensure!(self.may_touch(&o, &owner)? != Some(false), "{} op {o} belongs to another laptop", proto::FORBIDDEN);
                        let path = self.ops.blob_path(&o)?;
                        let file = tokio::fs::File::open(&path).await.map_err(|_| anyhow!("op {o} has no stored result blob"))?;
                        let size = file.metadata().await?.len();
                        (Box::new(file), size)
                    }
                    // A blob this worker stored for this laptop (an MCP request body): taken once.
                    (None, Some(r)) => {
                        let (root, client) = (self.root.clone(), owner.client.clone());
                        let bytes = tokio::task::spawn_blocking(move || crate::worker::blobs::take(&root, &r, &client)).await??;
                        let size = bytes.len() as u64;
                        (Box::new(std::io::Cursor::new(bytes)), size)
                    }
                    _ => bail!("blob_get: name an op or a blob"),
                };
                tunnel::pump_out(id.clone(), reader, owner.tx.clone()).await;
                json!({"size": size})
            }
            // The self-update harness's running op (R2d decision 12): no Docker, only time. A build without
            // DAT_E2E_HOOKS=1 refuses it as any unknown op.
            "e2e_sleep" if crate::worker::e2e::hooks() => {
                let s: crate::worker::e2e::SleepArgs = args(&op, a)?;
                self.emit(&id, json!({"e2e_sleep": s.duration().as_secs()}))?;
                tokio::time::sleep(s.duration()).await;
                json!({"slept": s.duration().as_secs()})
            }
            other => bail!("unknown op {other}"),
        })
    }

    /// A laptop's gate inputs (a gate's, or a box shell's), made fit to run here: its own
    /// worktree, no laptop checkout or `setup_host`, and only what this worker builds.
    async fn check_gate(&self, spec: &mut GateSpec, client: &str) -> Result<()> {
        crate::stack::check_key(&spec.key)?;
        crate::worker::files::check_manifest(&spec.files)?;
        self.own_worktree(&spec.wt, Some(&spec.key), client).await?;
        if let Some(t) = &spec.target {
            ensure!(*t == spec.repo_name || spec.peers.iter().any(|p| p.repo_name == *t), "gate target {t:?} is neither the run's repository nor one of its peers");
        }
        for p in &mut spec.peers {
            ensure!(crate::peers::name_ok(&p.repo_name), "peer {:?}: invalid repository name", p.repo_name);
            self.own_worktree(&p.wt, Some(&spec.key), client).await?;
            ensure!(p.wt.parent().and_then(Path::file_name).is_some_and(|n| *n == *p.repo_name), "peer {}: worktree {} is another repository's", p.repo_name, p.wt.display());
            p.repo.source = None;
            ensure!(p.repo.commands.setup_host.is_none(), "peer {}: `setup_host` runs with the laptop's credentials; not on a worker", p.repo_name);
            crate::worker::files::check_manifest(&p.files).with_context(|| format!("peer {}", p.repo_name))?;
            // A peer's `files:` patterns are present exactly when the files it names were shipped.
            let patterns = p.repo.stack.as_ref().is_some_and(|s| !s.files.is_empty());
            ensure!(patterns != p.files.is_empty(),
                "peer {}: stack `files:` must come with the files the laptop shipped ({} patterns, {} files)", p.repo_name,
                p.repo.stack.as_ref().map_or(0, |s| s.files.len()), p.files.len());
            if let Some(sha) = &p.sha {
                commit_id(sha)?;
            }
            if let Some(st) = &p.repo.stack {
                for entry in &st.preload_images {
                    check_image("preload", entry.image())?;
                    crate::worker::images::check_entry(entry)?;
                    ensure!(spec.base_sha.is_some() || matches!(entry, PreloadImage::Plain(_)),
                        "peer {}: preload image {} is built at the run's base commit, and this gate names no base commit", p.repo_name, entry.image());
                }
            }
            p.repo.check_stack()?;
            check_image("peer", &p.repo.image)?;
        }
        let repo = &mut spec.repo;
        repo.source = None; // the laptop's checkout; nothing of it is here
        ensure!(repo.commands.setup_host.is_none(), "`setup_host` runs with the laptop's credentials; not on a worker");
        // `files:` come as the manifest of what the laptop shipped (checked above); host
        // images are built here only for local image names, plain contexts and ARG names
        // (spec §6).
        match &repo.stack {
            Some(st) => {
                ensure!(st.files.is_empty() == spec.files.is_empty(),
                    "stack `files:` must come with the files the laptop shipped ({} patterns, {} files)", st.files.len(), spec.files.len());
                for entry in &st.preload_images {
                    check_image("preload", entry.image())?;
                    crate::worker::images::check_entry(entry)?;
                    // A worker builds from its own repo at the run's base, never the branch.
                    ensure!(spec.base_sha.is_some() || matches!(entry, PreloadImage::Plain(_)),
                        "preload image {} is built at the run's base commit, and this gate names no base commit", entry.image());
                }
            }
            None => ensure!(spec.files.is_empty(), "`files:` were shipped for a repository without a stack"),
        }
        repo.check_stack()?;
        check_image("repo", &repo.image)?;
        if let Some(base) = &spec.base_sha {
            commit_id(base)?;
        }
        Ok(())
    }

    /// A job's box shell (spec §4.2) runs the job's own stack: a gate's inputs on the job's
    /// worktree, guarding the job's own workspace paths, for a role the laptop gives one to.
    async fn check_shell(&self, job: &mut JobSpec, client: &str) -> Result<()> {
        let Some(shell) = job.shell.as_mut() else { return Ok(()) };
        ensure!(job.worktree.as_ref() == Some(&shell.gate.job_wt()?), "a box shell runs on the job's worktree");
        self.check_gate(&mut shell.gate, client).await?;
        let a = &job.agent;
        // The target's repo decides, as on the laptop: a peer chunk's shell is the peer's.
        ensure!(crate::boxshell::enabled(shell.gate.target_repo()?), "a box shell needs `agent_shell` or configured plain-repository checks");
        ensure!(a.tools.iter().any(|t| t == "Bash"), "a box shell is for roles with Bash");
        ensure!(!a.egress.is_empty(), "a box shell is for roles with egress");
        let ws = &a.workspace;
        ws.check_globs()?;
        ensure!(ws.mode != "none" && shell.readonly == ws.readonly && shell.writable == ws.writable && shell.whole_ro == (ws.mode == "ro"),
            "a box shell guards the job's own workspace paths");
        Ok(())
    }

    async fn agent_job(self: &Arc<Self>, id: &str, spec: JobSpec, owner: &Session) -> Result<Value> {
        // Both name files on this host (data/jobs/<id>, the proxy allowlist) and a container.
        crate::stack::check_key(&spec.id)?;
        // The op store records it to clean up after a restart: no dots there.
        ensure!(crate::worker::ops::valid_id(&spec.id), "invalid job id {:?}: use ASCII letters, digits, `-` and `_`", spec.id);
        crate::stack::check_key(&spec.proxy_key)?;
        crate::runner::check_token_var(&spec.token.0)?;
        check_image("agent", &spec.agent.image)?;
        if let Some(m) = &spec.worker_mcp {
            crate::worker::mcp_fwd::check_worker_mcp(m)?;
        }
        ensure!(spec.refs.is_empty(), "/refs mounts can't come from the laptop: its paths mean nothing here");
        let mut spec = spec;
        spec.refs = self.ref_mounts(&spec.ref_names)?;
        spec.tmux = self.tmux.clone();
        let lost: Vec<String> = spec.ref_names.iter().filter(|n| !spec.refs.iter().any(|(m, _)| m == *n)).cloned().collect();
        let mut _turn = None;
        if let Some(wt) = &spec.worktree {
            let key = self.own_worktree(wt, None, &owner.client).await?;
            _turn = Some(self.turn(&key).await);
            crate::runner::check_workspace(&spec.agent, wt)?;
        }
        self.check_shell(&mut spec, &owner.client).await?;
        self.claim_job(&spec.id, &owner.client)?;
        let mut secrets = vec![spec.token.1.clone()];
        // The laptop's endpoint is never used: this daemon names its own forwarder. The route
        // is keyed by this op's id, the one the laptop follows (and rebinds by).
        let _route = match spec.worker_mcp.take() {
            Some(m) => {
                let (endpoint, one) = self.ensure_forwarder().await?;
                let guard = self.mcp.add(&m.key, id, &spec.id, &m.servers, owner)?;
                drop(one);
                secrets.push(m.key.clone());
                spec.mcp = Some(crate::runner::McpJob { key: m.key, servers: m.servers, endpoint: Some(endpoint), grant: None });
                Some(guard)
            }
            None => None,
        };
        let emit = self.emitter(id);
        if !lost.is_empty() {
            // The laptop skips unchanged `/refs`: these it must send again.
            emit(json!({"refs_missing": lost}));
        }
        let mut sink = |line: &str, _: &Signal| emit(json!({"line": redact_all(line, &secrets)}));
        if _route.is_some() {
            // The job's start, not its queueing: the laptop's grant goes live from here.
            emit(json!({"mcp": "started"}));
        }
        // A shell's calls run in the job's turn, which it holds already; their box events go
        // to the laptop as the op's events, blanked like the lines (an agent's command may
        // name the key or the token).
        let boxes = {
            let (inner, secrets) = (self.box_sink(id), secrets.clone());
            let s: crate::stack::Sink = Arc::new(move |kind: &str, data: Value| inner(kind, redact_value(data, &secrets)));
            s
        };
        Ok(serde_json::to_value(self.exec.agent_job(spec, id, &mut sink, boxes).await?)?)
    }

    /// The forwarder's endpoint, its container ensured first (spec §6.2): re-checked at each MCP
    /// job's start, since placement is only advisory. Without a host docker (in-process tests)
    /// nothing runs, and the agent is the test's own client of the socket. The caller holds the
    /// returned lock until its route is added: another job's start must count that route as
    /// live, or it could replace the forwarder under it.
    async fn ensure_forwarder(&self) -> Result<(String, tokio::sync::MutexGuard<'_, ()>)> {
        let one = self.mcp.forwarder.lock().await;
        let Some(docker) = self.host_docker.clone() else {
            return Ok((format!("http://{}:8080", crate::worker::mcp_fwd::forwarder_name(&self.root)?), one));
        };
        let (root, live) = (self.root.clone(), self.mcp.live());
        let endpoint = tokio::task::spawn_blocking(move || crate::worker::mcp_fwd::ensure_forwarder(&docker, &root, live)).await?
            .map_err(|e| anyhow!("the MCP forwarder: {e:#}"))?;
        Ok((endpoint, one))
    }

    /// The laptop names the `/refs` it synced; this worker mounts its own copies of those that
    /// exist (spec §11a): real directories, never symlinks out of `data/repos/refs`.
    fn ref_mounts(&self, names: &[String]) -> Result<Vec<(String, PathBuf)>> {
        ensure!(names.len() <= 256, "{} /refs repositories; at most 256", names.len());
        let local = LocalExecutor::new(&self.root, Default::default());
        let mut out: Vec<(String, PathBuf)> = vec![];
        for n in names {
            let dir = local.refs_repo(n)?;
            let real_dir = std::fs::symlink_metadata(&dir).is_ok_and(|m| m.is_dir());
            if real_dir && dir.join("HEAD").is_file() && !out.iter().any(|(m, _)| m == n) {
                out.push((n.clone(), dir));
            }
        }
        Ok(out)
    }
}
