use super::*;

/// `FakeExecutor`'s `Diff` from this base returns 5 MiB, over the RPC line cap.
pub(crate) const BIG_DIFF_BASE: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

pub(crate) fn agent() -> Agent {
    Agent {
        subagents: false, role: "lead".into(), image: "dat/agent-base".into(), model: "haiku".into(),
        prompt: "p.md".into(), tools: vec![], workspace: Workspace { mode: "none".into(), ..Default::default() },
        egress: vec![], timeout_secs: 60, max_turns: 5, output_schema: "s.json".into(),
        mcp: vec![], prefetch: None, mcp_max_calls: 30,
    }
}

/// A job for `FakeExecutor`: prints `lines`, `gap_ms` apart, then returns `{"status":"done"}`.
/// With `input.print_env = true` it first prints its token, as a careless agent would.
pub(crate) fn fake_job(lines: &[&str], gap_ms: u64) -> JobSpec {
    JobSpec {
        id: "job-1".into(), agent: agent(), prompt: "p".into(), schema: "{}".into(),
        input: json!({"lines": lines, "gap_ms": gap_ms, "output": {"status": "done"}}), input_blob: None, worktree: None,
        token: ("CLAUDE_CODE_OAUTH_TOKEN".into(), "sekrit-token".into()), proxy_key: "k".into(), refs: vec![], ref_names: vec![], shell: None, worker_mcp: None,
        mcp: None, peers: None, tmux: None,
    }
}

/// A `fake_job` with a box shell on worktree `wt` (key K-1) of an `agent_shell` repo, whose
/// `files:` the laptop resolved to `files`: a role the shell is for (Bash, egress, a workspace).
pub(crate) fn shell_job(wt: &Path, files: Vec<ShippedFile>) -> JobSpec {
    let mut job = fake_job(&["x"], 0);
    job.agent.tools = vec!["Bash".into()];
    job.agent.egress = vec!["registry.npmjs.org".into()];
    job.agent.workspace = Workspace { mode: "rw".into(), readonly: vec!["tests".into()], writable: vec![] };
    job.worktree = Some(wt.into());
    let stack = if files.is_empty() { "{compose: c.yml, service: app, agent_shell: true}" }
        else { "{compose: c.yml, service: app, agent_shell: true, files: [.env.local]}" };
    let repo: crate::profile::Repo = serde_yaml::from_str(&format!("vcs: local\nstack: {stack}")).unwrap();
    let gate = GateSpec { target: None, key: "K-1".into(), repo_name: "atlas".into(), repo, wt: wt.into(), base_sha: None, managed: true, files, peers: vec![] };
    job.shell = Some(crate::boxshell::ShellSpec { gate, readonly: vec!["tests".into()], whole_ro: false, writable: vec![] });
    job
}

/// Agent jobs from `fake_job` inputs (a job with a shell reports one `box_exec`; with
/// `input.staged_probe` its output's `staged` says whether that path existed when it started), a gate that reports one box event, canned git, and a
/// reap that echoes its `keep`.
pub(crate) struct FakeExecutor;

impl Executor for FakeExecutor {
    fn worker(&self) -> Option<&str> {
        None
    }

    fn sync_code<'a>(&'a self, _spec: &'a SyncSpec) -> BoxFut<'a, ()> {
        Box::pin(async { bail!("fake executor: no code sync") })
    }

    fn fetch_commits<'a>(&'a self, _spec: &'a FetchSpec) -> BoxFut<'a, Option<String>> {
        Box::pin(async { bail!("fake executor: no fetch-back") })
    }

    fn prepare_worktree<'a>(&'a self, spec: &'a WorktreeSpec) -> BoxFut<'a, PathBuf> {
        Box::pin(async move { Ok(PathBuf::from("/fake/worktrees").join(&spec.key)) })
    }

    fn restart<'a>(&'a self, _wt: &'a Path, _branch: &'a str, _base: &'a str) -> BoxFut<'a, ()> {
        Box::pin(async { Ok(()) })
    }

    fn forget<'a>(&'a self, _key: &'a str) -> BoxFut<'a, ()> {
        Box::pin(async { Ok(()) })
    }

    fn agent_job<'a>(&'a self, spec: JobSpec, _op: &'a str, on_line: LineSink<'a>, sink: crate::stack::Sink) -> BoxFut<'a, Outcome> {
        Box::pin(async move {
            let staged = spec.input["staged_probe"].as_str().map(|p| Path::new(p).exists());
            if spec.shell.is_some() {
                sink("box_exec", json!({"job": spec.id, "command": "echo ok", "exit": 0}));
            }
            if spec.input["print_env"] == true {
                let env = format!("{}={}", spec.token.0, spec.token.1);
                on_line(&env, &dat_core::stream::parse_line(&env));
            }
            if spec.input["panic_with_token"] == true {
                panic!("agent panicked holding {}", spec.token.1);
            }
            if spec.input["fail_with_token"] == true {
                bail!("agent died holding {}", spec.token.1);
            }
            if let Some(why) = spec.input["fail_with"].as_str() {
                bail!("{why}");
            }
            // `hold`: runs until that path exists (a test ends the job when it wants).
            if let Some(p) = spec.input["hold"].as_str() {
                while !Path::new(p).exists() {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            }
            let gap = spec.input["gap_ms"].as_u64().unwrap_or(0);
            for line in spec.input["lines"].as_array().cloned().unwrap_or_default() {
                let line = line.as_str().unwrap_or_default().to_string();
                on_line(&line, &dat_core::stream::parse_line(&line));
                tokio::time::sleep(Duration::from_millis(gap)).await;
            }
            let replies = match spec.input["mcp_socket"].as_str() {
                Some(s) => mcp_calls(Path::new(s), &spec).await,
                None => vec![],
            };
            let key = spec.mcp.as_ref().map(|m| m.key.clone()).unwrap_or_default();
            if spec.input["echo_mcp_key"] == true {
                let line = format!("my key is {key}");
                on_line(&line, &dat_core::stream::parse_line(&line));
                sink("box_exec", json!({"job": spec.id, "command": format!("curl -H 'Bearer {key}' -u {}", spec.token.1), "exit": 0}));
            }
            let mut output = spec.input["output"].clone();
            if spec.mcp.is_some() {
                output["mcp_replies"] = json!(replies);
                output["mcp_endpoint"] = json!(spec.mcp.as_ref().and_then(|m| m.endpoint.clone()));
            }
            if spec.input["echo_mcp_key"] == true {
                output["key"] = json!(key);
            }
            if let Some(p) = spec.input["pad"].as_str() {
                output["pad_len"] = json!(p.len());
            }
            if spec.input["echo_token"] == true {
                output["note"] = json!(format!("my token is {}", spec.token.1));
                output["nested"] = json!([{"t": spec.token.1.clone()}]);
            }
            if spec.input["echo_refs"] == true {
                output["refs"] = json!(spec.refs);
            }
            if let Some(s) = staged {
                output["staged"] = json!(s);
            }
            Ok(Outcome { output: Some(output), ..Default::default() })
        })
    }

    fn resume_job<'a>(&'a self, _op: &'a str, _job: &'a str, _on_line: LineSink<'a>, _sink: crate::stack::Sink) -> BoxFut<'a, Outcome> {
        Box::pin(async { bail!("fake executor: nothing to resume") })
    }

    fn cancel<'a>(&'a self, _op: &'a str) -> BoxFut<'a, ()> {
        Box::pin(async { Ok(()) })
    }

    /// Its result's `output` is the repo `source` it was given.
    fn gate<'a>(&'a self, spec: &'a GateSpec, kind: GateKind, sink: crate::stack::Sink) -> BoxFut<'a, Vec<GateResult>> {
        Box::pin(async move {
            sink("box_up", json!({"waited_secs": 0}));
            let output = spec.repo.source.clone().unwrap_or_default();
            Ok(vec![GateResult { name: format!("{kind:?}").to_lowercase(), ok: true, output }])
        })
    }

    fn git<'a>(&'a self, _wt: &'a Path, op: GitOp) -> BoxFut<'a, GitOut> {
        Box::pin(async move {
            Ok(match op {
                GitOp::Head => GitOut::Text("f00d".into()),
                GitOp::Diff { base, .. } if base == BIG_DIFF_BASE => GitOut::Text("x".repeat(5 << 20)),
                GitOp::Diff { .. } => GitOut::Text("diff".into()),
                GitOp::Rebase { .. } | GitOp::PutBack { .. } => GitOut::Text(String::new()),
                GitOp::SnapshotTree => GitOut::Text("7ree".into()),
                GitOp::ChangedFiles { .. } => GitOut::Files(vec!["a.txt".into()]),
                GitOp::IsClean => GitOut::Bool(true),
                GitOp::CommitAll { .. } => GitOut::Commit(Some("c0ffee".into())),
                GitOp::ResetTo { .. } | GitOp::Squash { .. } => GitOut::Done,
            })
        })
    }

    fn sweep<'a>(&'a self, _key: &'a str, _sink: crate::stack::Sink) -> BoxFut<'a, ()> {
        Box::pin(async { Ok(()) })
    }

    fn teardown<'a>(&'a self, _key: &'a str) -> BoxFut<'a, ()> {
        Box::pin(async { Ok(()) })
    }

    fn reap<'a>(&'a self, keep: Vec<String>) -> BoxFut<'a, Reaped> {
        Box::pin(async move { Ok(Reaped { removed: keep, failed: vec![] }) })
    }
}

/// The real `LocalExecutor` for git and gates, but agent jobs that write `agent.txt` (holding
/// the job id) and print `input.script_lines` lines `input.gap_ms` apart instead of starting
/// Claude: the issue track can run on an in-process worker.
pub(crate) struct ScriptedExecutor(pub crate::executor::LocalExecutor);

/// A file in the worker root that makes `ScriptedExecutor`'s next prepare lose the worker.
pub(crate) const LOSE_PREPARE: &str = "lose-prepare";

/// A file in the worker root that makes `ScriptedExecutor`'s reviewers report one `major`
/// finding and its verifier keep it.
pub(crate) const SCRIPTED_FINDINGS: &str = "scripted-findings";

impl ScriptedExecutor {
    fn log_call(&self, line: &str) {
        use std::io::Write;
        let log = std::fs::OpenOptions::new().create(true).append(true).open(self.0.root.join("calls.log"));
        let _ = log.and_then(|mut f| writeln!(f, "{line}"));
    }
}

impl Executor for ScriptedExecutor {
    fn worker(&self) -> Option<&str> {
        None
    }

    fn sync_code<'a>(&'a self, spec: &'a SyncSpec) -> BoxFut<'a, ()> {
        self.0.sync_code(spec)
    }

    fn fetch_commits<'a>(&'a self, spec: &'a FetchSpec) -> BoxFut<'a, Option<String>> {
        self.0.fetch_commits(spec)
    }

    /// With `LOSE_PREPARE` in the worker root, the worker is lost mid-prepare: its socket is
    /// moved to `hidden.sock` and the call never answers.
    fn prepare_worktree<'a>(&'a self, spec: &'a WorktreeSpec) -> BoxFut<'a, PathBuf> {
        Box::pin(async move {
            let gate = self.0.root.join(LOSE_PREPARE);
            if gate.exists() {
                std::fs::remove_file(&gate)?;
                std::fs::rename(super::super::daemon::socket_path(&self.0.root), self.0.root.join("hidden.sock"))?;
                std::future::pending::<()>().await;
            }
            self.0.prepare_worktree(spec).await
        })
    }

    fn restart<'a>(&'a self, wt: &'a Path, branch: &'a str, base: &'a str) -> BoxFut<'a, ()> {
        self.0.restart(wt, branch, base)
    }

    fn forget<'a>(&'a self, key: &'a str) -> BoxFut<'a, ()> {
        self.0.forget(key)
    }

    fn agent_job<'a>(&'a self, spec: JobSpec, _op: &'a str, on_line: LineSink<'a>, _sink: crate::stack::Sink) -> BoxFut<'a, Outcome> {
        Box::pin(async move {
            crate::runner::job_dir(&self.0.root, &spec.id, &spec.input)?;
            // Only a role that writes leaves agent.txt: a reviewer's checkout stays clean.
            if let (Some(wt), true) = (&spec.worktree, spec.agent.workspace.mode == "rw") {
                std::fs::write(wt.join("agent.txt"), &spec.id)?;
            }
            let role = spec.agent.role.as_str();
            if matches!(role, "code_reviewer" | "gap_hunter") {
                // Opens every changed file, as `files_read` counts them, so rounds stop at `min_rounds`.
                for f in spec.input["changed_files"].as_array().into_iter().flatten().filter_map(Value::as_str) {
                    let line = json!({"type": "assistant", "message": {"content": [{"type": "tool_use", "name": "Read",
                        "input": {"file_path": format!("/work/{f}")}}]}}).to_string();
                    on_line(&line, &dat_core::stream::parse_line(&line));
                }
            }
            let finds = self.0.root.join(SCRIPTED_FINDINGS).exists();
            let mut output = match role {
                "code_reviewer" | "gap_hunter" if finds => json!({"status": "done", "summary": "scripted", "payload": {"findings": [
                    {"claim": "f can overflow", "file": "f", "line": 1, "severity": "major", "evidence": "e", "suggestion": "s"}]}}),
                "verifier" if finds => json!({"status": "done", "summary": "scripted", "payload": {
                    "real": true, "relevant": true, "severity": "major", "comment": "f can overflow", "reason": "checked"}}),
                _ => json!({"status": "done", "summary": "scripted"}),
            };
            let gap = spec.input["gap_ms"].as_u64().unwrap_or(0);
            for i in 0..spec.input["script_lines"].as_u64().unwrap_or(1) {
                let line = json!({"type": "assistant", "message": {"content": [{"type": "text", "text": format!("step {i}")}]}}).to_string();
                on_line(&line, &dat_core::stream::parse_line(&line));
                tokio::time::sleep(Duration::from_millis(gap)).await;
            }
            let replies = mcp_calls(&super::super::mcp_fwd::socket_path(&self.0.root), &spec).await;
            if !replies.is_empty() {
                output["mcp_replies"] = json!(replies);
            }
            Ok(Outcome { output: Some(output), ..Default::default() })
        })
    }

    fn resume_job<'a>(&'a self, op: &'a str, job: &'a str, on_line: LineSink<'a>, sink: crate::stack::Sink) -> BoxFut<'a, Outcome> {
        self.0.resume_job(op, job, on_line, sink)
    }

    fn cancel<'a>(&'a self, op: &'a str) -> BoxFut<'a, ()> {
        self.0.cancel(op)
    }

    fn gate<'a>(&'a self, spec: &'a GateSpec, kind: GateKind, sink: crate::stack::Sink) -> BoxFut<'a, Vec<GateResult>> {
        let peers: Vec<_> = spec.peers.iter().map(|p| p.repo_name.as_str()).collect();
        self.log_call(&format!("gate {kind:?} peers={}", peers.join(",")));
        self.0.gate(spec, kind, sink)
    }

    fn git<'a>(&'a self, wt: &'a Path, op: GitOp) -> BoxFut<'a, GitOut> {
        self.0.git(wt, op)
    }

    fn sweep<'a>(&'a self, key: &'a str, sink: crate::stack::Sink) -> BoxFut<'a, ()> {
        self.0.sweep(key, sink)
    }

    fn teardown<'a>(&'a self, key: &'a str) -> BoxFut<'a, ()> {
        self.0.teardown(key)
    }

    fn reap<'a>(&'a self, keep: Vec<String>) -> BoxFut<'a, Reaped> {
        self.0.reap(keep)
    }

    fn prepare_peer_worktrees<'a>(&'a self, spec: &'a crate::executor::PeerWorktreeSpec) -> BoxFut<'a, Vec<(String, PathBuf)>> {
        self.0.prepare_peer_worktrees(spec)
    }

    /// No box runs here: the call is only recorded (`calls`).
    fn refresh_peer<'a>(&'a self, _spec: &'a GateSpec, repo: &'a str, sha: &'a str, _sink: crate::stack::Sink) -> BoxFut<'a, ()> {
        self.log_call(&format!("refresh_peer {repo} {sha}"));
        Box::pin(async { Ok(()) })
    }
}
