use super::*;

/// `r`, its error scrubbed of box `key`'s mounted values (`stack::scrub`): git and gate errors
/// name files, and they leave this machine (a worker stores op results; the laptop, events).
fn scrubbed<T>(root: &Path, key: &str, r: Result<T>) -> Result<T> {
    r.map_err(|e| anyhow::anyhow!(stack::scrub(root, key, &format!("{e:#}"))))
}

/// The box key a job's text is redacted with: its shell's, else its worktree's name.
fn key_of(spec: &JobSpec) -> String {
    spec.shell.as_ref().map(|s| s.gate.key.clone())
        .or_else(|| spec.worktree.as_ref().and_then(|w| w.file_name()).map(|n| n.to_string_lossy().into_owned())).unwrap_or_default()
}

/// One git op on `wt`.
fn git_op(wt: &Path, op: GitOp) -> Result<GitOut> {
    Ok(match op {
        GitOp::Head => GitOut::Text(git::head(wt)?),
        GitOp::Diff { base, stat, prefix } => GitOut::Text(git::diff(wt, &base, stat, prefix.as_deref())?),
        GitOp::CommitAll { message } => GitOut::Commit(git::commit_all(wt, &message)?),
        GitOp::ResetTo { sha } => {
            git::reset_to(wt, &sha)?;
            GitOut::Done
        }
        GitOp::Squash { base, message } => {
            git::squash(wt, &base, &message)?;
            GitOut::Done
        }
        GitOp::Rebase { from, onto } => GitOut::Text(git::rebase(wt, &from, &onto)?.join("\n")),
        GitOp::SnapshotTree => GitOut::Text(git::snapshot_tree(wt)?),
        GitOp::PutBack { base, paths } => GitOut::Text(git::put_back(wt, &base, &paths)?.to_string()),
        GitOp::ChangedFiles { base } => GitOut::Files(git::changed_files(wt, &base)?),
        GitOp::IsClean => GitOut::Bool(git::is_clean(wt)?),
    })
}

/// This machine: today's runner, gates, stack and git code.
#[derive(Debug, Clone)]
pub struct LocalExecutor {
    pub root: PathBuf,
    /// This machine's box limits: the laptop profile's, or a worker's own config/local/worker.
    pub boxes: Boxes,
    /// A worker daemon's executor: it reaps only boxes this root made, and its boxes take
    /// `files:` and host images from what the laptop shipped (spec §6).
    pub owned_only: bool,
}

impl LocalExecutor {
    pub fn new(root: &Path, boxes: Boxes) -> Self {
        Self { root: root.to_path_buf(), boxes, owned_only: false }
    }

    /// The bare repository a worker fills through the git tunnel (spec §5).
    pub fn bare_repo(&self, repo: &str) -> Result<PathBuf> {
        stack::check_key(repo)?;
        Ok(self.root.join("data/repos/remote").join(format!("{repo}.git")))
    }

    /// A profile repository's read-only `/refs` copy on a worker (spec §11a).
    pub fn refs_repo(&self, repo: &str) -> Result<PathBuf> {
        stack::check_key(repo)?;
        Ok(self.root.join("data/repos/refs").join(format!("{repo}.git")))
    }

    /// `boxshell::settle_worktree` for worktree `wt`, whose name is its run's key.
    async fn settle(&self, wt: &Path) -> Result<()> {
        let key = wt.file_name().and_then(|n| n.to_str()).unwrap_or_default();
        scrubbed(&self.root, key, crate::boxshell::settle_worktree(&self.root, key, wt).await)
    }

    pub(super) fn worktree(&self, key: &str) -> PathBuf {
        self.root.join("data/worktrees").join(key)
    }

    fn has_box(&self, key: &str) -> bool {
        self.root.join("data/boxes").join(key).exists()
            || stack::list().map(|boxes| boxes.iter().any(|b| b.key == key)).unwrap_or(false)
    }

    fn target(&self, spec: &GateSpec, sink: stack::Sink) -> Result<stack::Target> {
        let shipped = match self.owned_only {
            true => Some(stack::Shipped {
                staged: crate::worker::files::staged_dir(&self.root, &spec.key)?,
                files: spec.files.clone(),
                bare: self.bare_repo(&spec.repo_name)?,
                peer_bares: spec.peers.iter().map(|p| Ok((p.repo_name.clone(), self.bare_repo(&p.repo_name)?))).collect::<Result<_>>()?,
            }),
            false => None,
        };
        Ok(stack::Target {
            root: self.root.clone(), key: spec.key.clone(), repo_name: spec.repo_name.clone(), repo: spec.repo.clone(),
            wt: spec.wt.clone(), base_sha: spec.base_sha.clone(), boxes: self.boxes.clone(), managed: spec.managed, sink, shipped,
            peers: spec.peers.clone(), target: spec.target.clone(),
        })
    }

    /// Starts job `job_id`'s box shell; box events go to `sink`.
    pub async fn open_shell(&self, job_id: &str, spec: &crate::boxshell::ShellSpec, sink: stack::Sink) -> Result<BoxShell> {
        let dir = box_socket_dir(&self.root, job_id)?;
        let started = crate::boxshell::Gateway::start(&dir.join("box.sock"), job_id.into(), self.target(&spec.gate, sink)?, spec.clone()).await;
        match started {
            Ok(gw) => Ok(BoxShell { gw: Some(gw), dir }),
            Err(e) => {
                let _ = std::fs::remove_dir_all(&dir);
                Err(e.context("starting the box shell"))
            }
        }
    }

    /// `agent_job` with box events to `sink`. With `spec.shell` the gateway runs from before
    /// the container starts until after it exits, and the outcome returns only once it has
    /// put the read-only paths back: if it can't, the job fails.
    pub async fn run_agent(&self, spec: JobSpec, on_line: LineSink<'_>, sink: stack::Sink) -> Result<Outcome> {
        // Also heals proxy DNS after a network change, so transient retries can succeed.
        runner::ensure_network(&self.root)?;
        let job_dir = runner::job_dir(&self.root, &spec.id, &spec.input)?;
        if let Some(wt) = &spec.worktree { self.settle(wt).await?; }
        let sweep_sink = sink.clone();
        let shell = match &spec.shell {
            Some(s) => Some(scrubbed(&self.root, &s.gate.key, self.open_shell(&spec.id, s, sink).await)?),
            None => None,
        };
        // Taken before the container starts; on a cancel it is dropped after it (declared first).
        let glob_guard = match (&spec.shell, &spec.worktree) {
            (None, Some(wt)) => {
                let key = wt.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                // A stack service may have left root-owned files the take can't read or open
                // since the last gate (a `logs/` behind `*.log`, a 0600 ignored file): the box is
                // swept first, as before the restore (Grill round 4, R4-M1). Glob roles only:
                // `GlobGuard::take` does nothing for the others.
                let swept = match spec.agent.workspace.has_glob() {
                    true => self.sweep_box(&spec, sweep_sink.clone(), "recording the read-only files").await,
                    false => Ok(()),
                };
                let wt = wt.clone();
                let (root, id, agent) = (self.root.clone(), spec.id.clone(), spec.agent.clone());
                let taken = tokio::task::spawn_blocking(move || GlobGuard::take(&root, &id, &agent, &wt)).await?;
                if let (Err(s), Ok(_)) = (&swept, &taken) {
                    eprintln!("job {}: {}", spec.id, stack::scrub(&self.root, &key, &format!("{s:#}")));
                }
                scrubbed(&self.root, &key, sweep_then_take(swept, taken).map_err(|e| e.context("recording the role's read-only files")))?
            }
            _ => None,
        };
        let job = runner::Job {
            id: &spec.id,
            agent: &spec.agent,
            worktree: spec.worktree.as_deref(),
            job_dir: &job_dir,
            token: &spec.token,
            model_override: None,
            proxy_key: &spec.proxy_key,
            refs: &spec.refs,
            box_socket: shell.as_ref().map(BoxShell::sock),
            mcp: spec.mcp.as_ref(),
            peers: spec.peers.as_deref(),
        };
        let out = match &spec.tmux {
            Some(tmux) => {
                let host = crate::worker::tmux::Host { tmux: tmux.clone(), adoptable: shell.is_none() && glob_guard.is_none() };
                runner::run_in(&job, &spec.schema, &spec.prompt, &host, |line, signal| on_line(line, signal)).await
            }
            None => runner::run_with(&job, &spec.schema, &spec.prompt, |line, signal| on_line(line, signal)).await,
        };
        let out = match shell {
            Some(shell) => close_shell(shell, out, spec.agent.workspace.has_glob()).await,
            None => out,
        };
        let out = match glob_guard {
            // A stack service may have left root-owned files since the last gate, which the
            // restore can't remove: the box is swept first, as a box shell's close does (Grill
            // round 2, item 7). A no-op without a running box.
            Some(g) => match (sweep_then_restore(self.sweep_box(&spec, sweep_sink, "putting the read-only files back").await, g.restore().await), out) {
                (Ok(names), out) => out.map(|mut o| {
                    o.restored += names.len();
                    // Named as a box shell's are: redacted, or not at all (S2S-102).
                    o.restored_paths.extend(stack::scrub_names(&self.root, &key_of(&spec), &names).unwrap_or_default());
                    o
                }),
                (Err(e), Ok(_)) => Err(e),
                (Err(e), Err(job)) => Err(e.context(format!("the job failed too: {job:#}"))),
            },
            None => out,
        };
        // A failed close or reset quotes git, which names files.
        scrubbed(&self.root, &key_of(&spec), out)
    }
}

impl LocalExecutor {
    /// `stack::sweep_waiting` of the box of `spec`'s worktree (named for its run's key), before
    /// `before`. A no-op without a running box.
    async fn sweep_box(&self, spec: &JobSpec, sink: stack::Sink, before: &str) -> Result<()> {
        let Some(key) = spec.worktree.as_ref().and_then(|w| w.file_name()).and_then(|n| n.to_str()) else { return Ok(()) };
        if !stack::valid_key(key) { return Ok(()); }
        stack::sweep_waiting(&self.root, key, &sink, crate::boxshell::MAX_TIMEOUT).await.with_context(|| format!("sweeping the box before {before}"))
    }
}

impl Executor for LocalExecutor {
    fn worker(&self) -> Option<&str> {
        None
    }

    fn sync_code<'a>(&'a self, _spec: &'a SyncSpec) -> BoxFut<'a, ()> {
        Box::pin(async { Ok(()) })
    }

    fn fetch_commits<'a>(&'a self, _spec: &'a FetchSpec) -> BoxFut<'a, Option<String>> {
        Box::pin(async { Ok(None) })
    }

    fn prepare_worktree<'a>(&'a self, spec: &'a WorktreeSpec) -> BoxFut<'a, PathBuf> {
        Box::pin(async move {
            let source = match &spec.source {
                Some(s) => s.clone(),
                None => {
                    let bare = self.bare_repo(&spec.repo_name)?;
                    ensure!(bare.join("HEAD").is_file(), "repository {} was never synced to this worker", spec.repo_name);
                    bare
                }
            };
            let wt = self.worktree(&spec.key);
            if spec.detached {
                git::prepare_detached(&source, &wt, &spec.start)?;
            } else {
                git::prepare(&source, &wt, &spec.branch, &spec.start)?;
            }
            Ok(wt)
        })
    }

    fn prepare_peer_worktrees<'a>(&'a self, spec: &'a PeerWorktreeSpec) -> BoxFut<'a, Vec<(String, PathBuf)>> {
        Box::pin(async move {
            // Only a worker has no profile to name sources: the laptop's flow makes its own.
            ensure!(self.owned_only, "peer worktrees on this machine are made by the flow");
            stack::check_key(&spec.key)?;
            // Every name is checked before anything moves.
            for b in spec.peers.iter().filter_map(|p| p.branch.as_deref()) {
                git::check_branch(b)?;
            }
            let names: Vec<String> = spec.peers.iter().map(|p| p.repo.clone()).chain(spec.keep.iter().cloned()).collect();
            for wt in crate::peers::stale_worktrees(&self.root, &spec.key, &names) {
                git::remove_worktree(&wt)?;
            }
            let mut out = Vec::new();
            for p in &spec.peers {
                ensure!(crate::peers::name_ok(&p.repo), "peer {:?}: invalid repository name", p.repo);
                let bare = self.bare_repo(&p.repo)?;
                ensure!(bare.join("HEAD").is_file(), "repository {} was never synced to this worker", p.repo);
                let wt = crate::peers::worktree(&self.root, &p.repo, &spec.key);
                let common = git::common_dir(&bare)?;
                // Where the checkout ends: a kept branch's own tip, else `sha`.
                let kept = p.branch.as_ref().filter(|_| !p.reset)
                    .and_then(|b| git::rev_parse(&common, &format!("refs/heads/{b}^{{commit}}")).ok());
                let at = kept.unwrap_or_else(|| p.sha.clone());
                // A checkout already there that only gets its branch moves no file: its box stays.
                if !(p.branch.is_some() && git::head(&wt).is_ok_and(|h| h == at)) {
                    // An old checkout moves under a running box (its services write as root): the box goes first.
                    if std::fs::symlink_metadata(&wt).is_ok() && self.has_box(&spec.key) {
                        stack::teardown(&self.root, &spec.key).await?;
                    }
                    git::prepare_detached(&common, &wt, &at)?;
                }
                if let Some(branch) = &p.branch {
                    git::set_branch(&wt, branch, &at)?;
                }
                out.push((p.repo.clone(), wt));
            }
            Ok(out)
        })
    }

    fn restart<'a>(&'a self, wt: &'a Path, branch: &'a str, base: &'a str) -> BoxFut<'a, ()> {
        Box::pin(async move {
            self.settle(wt).await?;
            let key = wt.file_name().and_then(|n| n.to_str()).unwrap_or_default();
            scrubbed(&self.root, key, git::restart(wt, branch, base))?;
            let _ = std::fs::remove_file(gates::marker(wt));
            Ok(())
        })
    }

    fn forget<'a>(&'a self, key: &'a str) -> BoxFut<'a, ()> {
        Box::pin(async move {
            let wt = self.worktree(key);
            crate::boxshell::wait_closed(&wt).await;
            if self.has_box(key) {
                stack::teardown(&self.root, key).await?;
            }
            git::remove_worktree(&wt)?;
            // Its peers' worktrees too (teardown verified them with the box): each one tried,
            // the first failure reported once the rest is done.
            let mut failed = None;
            for peer in crate::peers::stale_worktrees(&self.root, key, &[]) {
                if let Err(e) = git::remove_worktree(&peer) {
                    failed.get_or_insert(e.context(format!("removing peer worktree {}", peer.display())));
                }
                // A writable peer's box shells leave their markers beside it too.
                let _ = std::fs::remove_file(crate::boxshell::shell_marker(&peer));
                let _ = std::fs::remove_file(crate::boxshell::taint_marker(&peer));
            }
            let _ = std::fs::remove_file(gates::marker(&wt));
            // The worktree is gone: so is whatever its box shells left to do.
            let _ = std::fs::remove_file(crate::boxshell::shell_marker(&wt));
            let _ = std::fs::remove_file(crate::boxshell::taint_marker(&wt));
            failed.map_or(Ok(()), Err)
        })
    }

    fn agent_job<'a>(&'a self, spec: JobSpec, _op: &'a str, on_line: LineSink<'a>, sink: stack::Sink) -> BoxFut<'a, Outcome> {
        Box::pin(self.run_agent(spec, on_line, sink))
    }

    fn resume_job<'a>(&'a self, _op: &'a str, job: &'a str, _on_line: LineSink<'a>, _sink: stack::Sink) -> BoxFut<'a, Outcome> {
        Box::pin(async move { bail!("job {job} ran on this machine; it did not survive the restart") })
    }

    fn cancel<'a>(&'a self, _op: &'a str) -> BoxFut<'a, ()> {
        Box::pin(async { Ok(()) })
    }

    fn gate<'a>(&'a self, spec: &'a GateSpec, kind: GateKind, sink: stack::Sink) -> BoxFut<'a, Vec<GateResult>> {
        Box::pin(async move {
            // Every checkout of the box: a writable peer's box shell may not have closed either.
            for wt in std::iter::once(&spec.wt).chain(spec.peers.iter().map(|p| &p.wt)) {
                scrubbed(&self.root, &spec.key, crate::boxshell::settle_worktree(&self.root, &spec.key, wt).await)?;
            }
            let t = self.target(spec, sink)?;
            let out = async {
                Ok(match kind {
                    GateKind::Setup => gates::setup(&t).await?.into_iter().collect(),
                    GateKind::Tests => gates::tests(&t).await?.into_iter().collect(),
                    GateKind::Green => gates::green(&t).await?,
                })
            }.await;
            scrubbed(&self.root, &spec.key, out)
        })
    }

    fn git<'a>(&'a self, wt: &'a Path, op: GitOp) -> BoxFut<'a, GitOut> {
        Box::pin(async move {
            // A cancelled job's box shell may still be putting its read-only paths back.
            self.settle(wt).await?;
            let key = wt.file_name().and_then(|n| n.to_str()).unwrap_or_default();
            scrubbed(&self.root, key, git_op(wt, op))
        })
    }

    fn sweep<'a>(&'a self, key: &'a str, sink: stack::Sink) -> BoxFut<'a, ()> {
        Box::pin(async move { stack::sweep_now(&self.root, key, &sink).await })
    }

    fn teardown<'a>(&'a self, key: &'a str) -> BoxFut<'a, ()> {
        Box::pin(async move { stack::teardown(&self.root, key).await })
    }

    fn refresh_peer<'a>(&'a self, spec: &'a GateSpec, repo: &'a str, sha: &'a str, sink: stack::Sink) -> BoxFut<'a, ()> {
        Box::pin(async move {
            let t = self.target(spec, sink)?;
            scrubbed(&self.root, &spec.key, stack::refresh_peer(&t, repo, sha).await)
        })
    }

    fn reap<'a>(&'a self, keep: Vec<String>) -> BoxFut<'a, Reaped> {
        Box::pin(async move {
            let (removed, failed) = stack::reap(&self.root, |k| keep.iter().any(|x| x == k), self.owned_only).await?;
            Ok(Reaped { removed, failed })
        })
    }
}
