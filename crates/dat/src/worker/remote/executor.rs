use super::*;

impl Executor for RemoteExecutor {
    fn worker(&self) -> Option<&str> {
        Some(&self.name)
    }

    fn sync_code<'a>(&'a self, spec: &'a SyncSpec) -> BoxFut<'a, ()> {
        Box::pin(async move {
            let _refs_turn = match &spec.branches {
                None => None,
                Some(b) => {
                    let lock = self.refs_turns.lock().unwrap().entry(spec.repo.clone()).or_default().clone();
                    let turn = lock.lock_owned().await;
                    if self.refs_sent.lock().unwrap().get(&spec.repo).is_some_and(|(sb, se)| sb == b && *se == spec.extra) {
                        return Ok(());
                    }
                    // Unknown until this sync ends: one that fails may still have landed.
                    self.refs_sent.lock().unwrap().remove(&spec.repo);
                    Some(turn)
                }
            };
            for w in &spec.wants {
                ensure!(crate::git::valid_sha(w), "{w:?} is not a commit id");
            }
            let git_dir = crate::git::common_dir(&spec.source)?;
            let mut last = None;
            let mut stale: Option<String> = None;
            // A dropped transfer is retried as a new op: git discards partial packs (spec §5)
            // and a tunnel never outlives its connection.
            for _ in 0..3 {
                if let Some(old) = stale.take() {
                    let _ = self.cancel(&old).await;
                }
                let op = runner::random_key()?;
                let mut attempt = spec.clone();
                attempt.export = runner::random_key()?;
                // Made before the refs: they go however this attempt ends.
                let _exports = tunnel::Unexport::new(&git_dir, &attempt.export);
                tunnel::export(&git_dir, &attempt.export, &attempt.wants)?;
                let show = format!("refs/dat-export/{}/", attempt.export);
                let args = serde_json::to_value(&attempt)?;
                let mut served: Option<LocalTunnel> = None;
                let r = self.call_once(&op, "sync_code", &args, |conn, data| {
                    if let Some(t) = data.get("tunnel") {
                        // The daemon's pipe ids are good once: one tunnel per attempt.
                        ensure!(served.is_none(), "worker {}: a second tunnel in one code sync", self.name);
                        served = Some(serve_upload_pack(conn, t["id"].as_str().unwrap_or_default(), &git_dir, &show)?);
                    }
                    if let Some(e) = data.get("tunnel_error") {
                        bail!("worker {}: tunnel failed: {}", self.name, e["error"].as_str().unwrap_or_default());
                    }
                    Ok(())
                }).await;
                drop(served); // upload-pack goes before its exports
                match r {
                    Ok(_) => {
                        if let Some(b) = &spec.branches {
                            self.refs_sent.lock().unwrap().insert(spec.repo.clone(), (b.clone(), spec.extra.clone()));
                        }
                        return Ok(());
                    }
                    Err(e) if !crate::worker::settled_err(&e) => return Err(e),
                    Err(e) => {
                        eprintln!("worker {}: code sync failed, retrying: {e:#}", self.name);
                        stale = Some(op);
                        last = Some(e);
                    }
                }
            }
            Err(last.expect("three attempts").context(format!("worker {}: code sync failed three times", self.name)))
        })
    }

    fn fetch_commits<'a>(&'a self, spec: &'a FetchSpec) -> BoxFut<'a, Option<String>> {
        Box::pin(async move {
            crate::git::check_branch(&spec.branch)?;
            crate::stack::check_key(&spec.key)?;
            let mut last = None;
            for _ in 0..3 {
                match self.fetch_once(spec).await {
                    Ok(sha) => return Ok(Some(sha)),
                    Err(e) if !crate::worker::settled_err(&e) => return Err(e),
                    Err(e) => {
                        eprintln!("worker {}: fetch-back failed, retrying: {e:#}", self.name);
                        last = Some(e);
                    }
                }
            }
            Err(last.expect("three attempts").context(format!("worker {}: fetch-back failed three times", self.name)))
        })
    }

    fn prepare_worktree<'a>(&'a self, spec: &'a WorktreeSpec) -> BoxFut<'a, PathBuf> {
        Box::pin(async move { self.simple("prepare_worktree", serde_json::to_value(spec)?).await })
    }

    fn prepare_peer_worktrees<'a>(&'a self, spec: &'a crate::executor::PeerWorktreeSpec) -> BoxFut<'a, Vec<(String, PathBuf)>> {
        Box::pin(async move {
            self.simple("prepare_peer_worktrees", serde_json::to_value(spec)?).await
        })
    }

    /// The peer's files first (its code is on the worker already: the flow synced it), then the
    /// worker stops its box if it runs, moves the checkout and rebuilds a ready box.
    fn refresh_peer<'a>(&'a self, spec: &'a GateSpec, repo: &'a str, sha: &'a str, sink: crate::stack::Sink) -> BoxFut<'a, ()> {
        Box::pin(async move {
            let mut spec = spec.clone();
            self.ship_gate_files(&mut spec).await?;
            let id = runner::random_key()?;
            self.call(&id, "refresh_peer", &json!({"spec": spec, "repo": repo, "sha": sha}), |_, data| {
                forward_box(&sink, data);
                Ok(())
            }).await.map(drop)
        })
    }

    fn restart<'a>(&'a self, wt: &'a Path, branch: &'a str, base: &'a str) -> BoxFut<'a, ()> {
        Box::pin(async move { self.simple::<Value>("restart", json!({"wt": wt, "branch": branch, "base": base})).await.map(drop) })
    }

    fn forget<'a>(&'a self, key: &'a str) -> BoxFut<'a, ()> {
        Box::pin(async move { self.simple::<Value>("forget", json!({"key": key})).await.map(drop) })
    }

    fn agent_job<'a>(&'a self, spec: JobSpec, op: &'a str, on_line: LineSink<'a>, sink: crate::stack::Sink) -> BoxFut<'a, Outcome> {
        Box::pin(async move {
            runner::job_dir(&self.root, &spec.id, &spec.input)?;
            let mut spec = spec;
            // The box a shell call makes takes the `files:` staged by then: they go first, as
            // for a gate, and the shell's gate names the manifest of the bytes shipped.
            if let Some(shell) = spec.shell.as_mut() {
                // Before `op`'s start: a drain's refusal names `op` (never created either).
                self.ship_gate_files(&mut shell.gate).await.map_err(|e| retag(e, op))?;
            }
            let input = serde_json::to_vec(&spec.input)?;
            let big_input = (input.len() > proto::BLOB_INLINE_MAX).then(|| {
                spec.input = Value::Null;
                input
            });
            let mut unstarted = None;
            if let Some(m) = spec.mcp.as_ref() {
                let grant = m.grant.as_deref().with_context(|| format!("worker {}: an MCP job without a laptop grant record", self.name))?;
                // Bound and answered before Start: the op may call as soon as its container runs.
                self.relay.register(op, grant)?;
                // Until the job is on the worker, nothing else would revoke this: a stop while it waits
                // for a job slot never reaches `cancel_or_defer`. `follow_job` disarms it once
                // `call_inner` (and its `CancelGuard`) owns the op.
                unstarted = Some(UnstartedMcp { relay: &self.relay, op, armed: AtomicBool::new(true) });
                spec.worker_mcp = Some(crate::executor::WorkerMcp { key: m.key.clone(), servers: m.servers.clone(), endpoint: String::new() });
            }
            let args = serde_json::to_value(&spec)?;
            let out = self.follow_job(op, &spec.id, args, big_input, on_line, &sink, unstarted.as_ref()).await;
            self.revoke_if_settled(op, &out);
            out.map_err(|e| glob_refused(e, spec.agent.workspace.has_glob(), &self.name))
        })
    }

    fn resume_job<'a>(&'a self, op: &'a str, job: &'a str, on_line: LineSink<'a>, sink: crate::stack::Sink) -> BoxFut<'a, Outcome> {
        // A known id is never started twice, so no arguments (and no token) are needed.
        Box::pin(async move {
            let out = self.follow_job(op, job, Value::Null, None, on_line, &sink, None).await;
            self.revoke_if_settled(op, &out);
            out
        })
    }

    fn ack(&self, op: &str) -> Result<()> {
        self.relay.revoke(op);
        self.remove_seq(op)
    }

    fn mcp_restore(&self, op: &str, grant: &str) -> Result<()> {
        self.relay.register(op, grant)
    }

    /// Returns at once: without a live connection the cancel goes out on the next one.
    fn cancel<'a>(&'a self, op: &'a str) -> BoxFut<'a, ()> {
        Box::pin(async move { self.cancel_or_defer(op) })
    }

    fn gate<'a>(&'a self, spec: &'a GateSpec, kind: GateKind, sink: crate::stack::Sink) -> BoxFut<'a, Vec<GateResult>> {
        Box::pin(async move {
            // Read once: the manifest the gate names is that of the bytes shipped.
            let mut spec = spec.clone();
            self.ship_gate_files(&mut spec).await?;
            let id = runner::random_key()?;
            let v = self.call(&id, "gate", &json!({"spec": spec, "kind": kind}), |_, data| {
                forward_box(&sink, data);
                Ok(())
            }).await?;
            Ok(serde_json::from_value(v)?)
        })
    }

    fn git<'a>(&'a self, wt: &'a Path, op: GitOp) -> BoxFut<'a, GitOut> {
        Box::pin(async move { self.simple("git", json!({"wt": wt, "op": op})).await })
    }

    fn sweep<'a>(&'a self, key: &'a str, sink: crate::stack::Sink) -> BoxFut<'a, ()> {
        Box::pin(async move {
            let id = runner::random_key()?;
            self.call(&id, "sweep", &json!({"key": key}), |_, data| {
                forward_box(&sink, data);
                Ok(())
            }).await.map(drop)
        })
    }

    fn teardown<'a>(&'a self, key: &'a str) -> BoxFut<'a, ()> {
        Box::pin(async move { self.simple::<Value>("teardown", json!({"key": key})).await.map(drop) })
    }

    fn reap<'a>(&'a self, keep: Vec<String>) -> BoxFut<'a, Reaped> {
        Box::pin(async move { self.simple("reap", json!({"keep": keep})).await })
    }
}
