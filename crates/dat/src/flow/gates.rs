use super::*;

pub(crate) fn needs_box(state: IssueState) -> bool {
    use IssueState::*;
    matches!(state, Planning | Chunks | CodeReview | Verify)
}

impl App {
    /// The job's box shell (spec §4.2) and its stack note (§7, empty for a repo without `stack:`
    /// or a role without a workspace). A job with a shell gets at least 45 min: box creation
    /// runs inside its first call. A worker job's shell runs on the worker (`remote`), whose
    /// compose services are read from the laptop's checkout.
    pub(crate) fn box_shell(&self, key: &str, ctx: &Ctx, agent: &mut Agent, remote: bool) -> Result<(Option<ShellSpec>, String)> {
        let (Some(repo), _) = self.work_opt(ctx)? else { return Ok((None, String::new())) };
        let (repo, name) = (&repo, work_repo(ctx));
        // A role without Bash gets `NO_SHELL` instead (ADR 0037 decision 5), never a stack note.
        if repo.stack.is_none() && !crate::boxshell::enabled(repo) || agent.workspace.mode == "none" || !has_bash(agent) {
            return Ok((None, String::new()));
        }
        let state = self.db(|c| Ok(c.query_row("SELECT state FROM issues WHERE key = ?1", [key], |r| r.get::<_, String>(0)).optional()?))?;
        let allowed = state.is_some_and(|s| parse_state(&s).is_ok_and(|s| crate::boxshell::shell_allowed(repo, agent, s)));
        let shell = match allowed {
            true => Some(ShellSpec {
                gate: self.gate_spec_for(key, ctx, &name)?,
                readonly: agent.workspace.readonly.clone(),
                whole_ro: agent.workspace.mode == "ro",
                writable: agent.workspace.writable.clone(),
            }),
            false => None,
        };
        if shell.is_some() { agent.timeout_secs = agent.timeout_secs.max(2700); }
        let services_in = match remote { true => repo.source_path(), false => shell.as_ref().and_then(|s| s.gate.job_wt().ok()) };
        let services = services_in.filter(|_| shell.is_some()).and_then(|wt| {
            let stack = repo.stack.as_ref()?;
            crate::boxshell::compose_services(&crate::stack::Checkout::primary(&name, &wt, stack))
        });
        // `dat-box --repo` reaches every other checkout: the primary too, from a peer chunk.
        let peers: Vec<String> = shell.as_ref().map(|s| std::iter::once(&s.gate.repo_name).chain(s.gate.peers.iter().map(|p| &p.repo_name))
            .filter(|n| **n != name).cloned().collect()).unwrap_or_default();
        let note = crate::boxshell::stack_note(repo, services.as_deref(), shell.is_some(), crate::config::is_codex(&agent.model), &peers);
        Ok((shell, note))
    }

    /// A repository's `files:` as resolved from its own `source` checkout, to ship to a worker
    /// (spec §6.1).
    fn shipped_files(repo: &profile::Repo) -> Result<Vec<ShippedFile>> {
        let Some(st) = repo.stack.as_ref().filter(|st| !st.files.is_empty()) else { return Ok(vec![]) };
        let source = repo.source_path().context("`files:` need the repository's `source` checkout")?;
        crate::stack::resolve_source_files(&source, st)?.into_iter()
            // The mode shipped is `read_for_shipping`'s, which reads each file once.
            .map(|(src, rel)| Ok(ShippedFile { size: std::fs::metadata(&src)?.len(), mode: 0, rel, src }))
            .collect()
    }

    /// Gate inputs for this run; the executor adds its root, box limits and sink. A worker has
    /// no checkout: there `files:` are resolved here and shipped (spec §6.1), and the laptop's
    /// `source` path stays here.
    pub(crate) fn gate_spec(&self, key: &str, ctx: &Ctx) -> Result<GateSpec> {
        let mut repo = self.repo(ctx)?.clone();
        let on_worker = ctx.worker.is_some();
        let files = if on_worker { Self::shipped_files(&repo)? } else { vec![] };
        if ctx.worker.is_some() {
            repo.source = None; // the worker drops it too; it means nothing there
        }
        // Checked-out peers only (spec §6.1): one without a commit has no worktree yet.
        let wt = Self::wt(ctx)?;
        let peers = ctx.peers.iter().filter(|p| p.sha.is_some()).map(|p| {
            let mut repo = self.profile.repos.get(&p.repo).with_context(|| format!("peer {}: no such repository", p.repo))?.clone();
            let files = if on_worker { Self::shipped_files(&repo).with_context(|| format!("peer {}", p.repo))? } else { vec![] };
            if on_worker {
                repo.source = None;
            }
            Ok(crate::stack::PeerTarget { repo_name: p.repo.clone(), repo, wt: peers::worktree_beside(&wt, &p.repo, key), files, sha: p.sha.clone() })
        }).collect::<Result<Vec<_>>>()?;
        Ok(GateSpec {
            key: key.into(), repo_name: ctx.repo.clone().context("repository name")?, repo,
            wt, base_sha: ctx.main.base_sha.clone(), managed: true, files, peers, target: None,
        })
    }

    /// `gate_spec`, aimed at `repo`'s checkout (`None` target when it is the primary).
    pub(crate) fn gate_spec_for(&self, key: &str, ctx: &Ctx, repo: &str) -> Result<GateSpec> {
        let mut spec = self.gate_spec(key, ctx)?;
        if repo != spec.repo_name {
            anyhow::ensure!(spec.peers.iter().any(|p| p.repo_name == repo), "{repo} is not a checked-out peer of this run");
            spec.target = Some(repo.into());
        }
        Ok(spec)
    }

    /// Runs a gate on the run's machine; box events go to the run's event log.
    pub(crate) async fn run_gate(&self, key: &str, ctx: &mut Ctx, kind: GateKind) -> Result<Vec<GateResult>> {
        let primary = ctx.repo.clone().context("repository name")?;
        self.run_gate_in(key, ctx, &primary, kind).await
    }

    /// `run_gate` in `repo`'s checkout (a peer's, or the primary's).
    pub(crate) async fn run_gate_in(&self, key: &str, ctx: &mut Ctx, repo: &str, kind: GateKind) -> Result<Vec<GateResult>> {
        let spec = self.gate_spec_for(key, ctx, repo)?;
        let mut results = self.executor(ctx)?.gate(&spec, kind, self.box_sink(key)).await?;
        if ctx.peers.is_empty() { return Ok(results); }
        // peers_green is the shas the primary's last green gate ran at: a peer's gate says nothing of it.
        if kind == GateKind::Green && repo == spec.repo_name && !results.is_empty() && results.iter().all(|r| r.ok) {
            ctx.peers_green = peers::shas(&ctx.peers);
        }
        if let Some(n) = peers::moved_note(&ctx.peers, &ctx.peers_green) {
            for r in results.iter_mut().filter(|r| !r.ok) { r.output = format!("{n}\n{}", r.output); }
        }
        Ok(results)
    }

    /// A `gate` event; with peers, the commits they ran at.
    pub(super) fn gate_event(&self, key: &str, ctx: &Ctx, r: &GateResult) -> Result<()> {
        self.event_gate(key, ctx, &r.name, r.ok)
    }

    /// A `gate` event for `repo`'s gate.
    pub(super) fn gate_event_in(&self, key: &str, ctx: &Ctx, repo: &str, r: &GateResult) -> Result<()> {
        self.event_gate_in(key, ctx, repo, &r.name, r.ok)
    }

    pub(super) fn event_gate(&self, key: &str, ctx: &Ctx, name: &str, ok: bool) -> Result<()> {
        self.event_gate_in(key, ctx, ctx.repo.as_deref().unwrap_or_default(), name, ok)
    }

    /// The event names its repo only in a run with writable peers.
    pub(super) fn event_gate_in(&self, key: &str, ctx: &Ctx, repo: &str, name: &str, ok: bool) -> Result<()> {
        let mut e = json!({"name": name, "ok": ok});
        if ctx.has_writable_peers() { e["repo"] = json!(repo); }
        if !ctx.peers.is_empty() { e["peers"] = json!(peers::shas(&ctx.peers)); }
        self.event(key, "gate", e)
    }

    pub(super) fn box_sink(&self, key: &str) -> crate::stack::Sink {
        crate::executor::event_sink(&self.root, key)
    }
}
