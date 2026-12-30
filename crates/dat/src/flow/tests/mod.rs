use super::*;
use crate::peers::Peer;

mod ctx;
mod step;
mod peers;
mod peer_chunks;
mod pr;
mod writable_peers;
mod start;
mod my_review;
mod hosts;
mod worker_jobs;
mod worker_ops;
mod worker_wait;
mod cleanup;
mod review_checkout;

/// Records the executor calls `readonly_base` makes; the rest is `FakeExecutor`'s.
struct Recording(Mutex<Vec<String>>);

impl Recording {
    /// A first entry "as worker" makes it answer as a worker (`worker()`), with no real git there.
    fn as_worker(&self) -> bool { self.0.lock().unwrap().first().is_some_and(|f| f == "as worker") }
}

impl Executor for Recording {
    fn worker(&self) -> Option<&str> { self.as_worker().then_some("desk") }
    fn sync_code<'a>(&'a self, s: &'a SyncSpec) -> crate::executor::BoxFut<'a, ()> {
        self.0.lock().unwrap().push(format!("sync_code {} {}", s.repo, s.wants.join(",")));
        Box::pin(async { Ok(()) })
    }
    fn prepare_peer_worktrees<'a>(&'a self, s: &'a crate::executor::PeerWorktreeSpec) -> crate::executor::BoxFut<'a, Vec<(String, PathBuf)>> {
        let want: Vec<String> = s.peers.iter().map(|p| format!("{}@{}{}{}", p.repo, p.sha, p.branch.as_ref().map(|b| format!(":{b}")).unwrap_or_default(), if p.reset { " reset" } else { "" })).collect();
        self.0.lock().unwrap().push(format!("prepare_peer_worktrees {} keep={}", want.join(","), s.keep.join(",")));
        Box::pin(async { Ok(vec![]) })
    }
    fn fetch_commits<'a>(&'a self, s: &'a FetchSpec) -> crate::executor::BoxFut<'a, Option<String>> { crate::worker::testing::FakeExecutor.fetch_commits(s) }
    fn prepare_worktree<'a>(&'a self, s: &'a WorktreeSpec) -> crate::executor::BoxFut<'a, PathBuf> { crate::worker::testing::FakeExecutor.prepare_worktree(s) }
    fn restart<'a>(&'a self, w: &'a Path, b: &'a str, s: &'a str) -> crate::executor::BoxFut<'a, ()> { crate::worker::testing::FakeExecutor.restart(w, b, s) }
    fn forget<'a>(&'a self, k: &'a str) -> crate::executor::BoxFut<'a, ()> { crate::worker::testing::FakeExecutor.forget(k) }
    fn agent_job<'a>(&'a self, s: JobSpec, o: &'a str, l: crate::executor::LineSink<'a>, k: crate::stack::Sink) -> crate::executor::BoxFut<'a, crate::runner::Outcome> {
        // The manager answers with the next "manager_output <json>" entry; its input is logged.
        if s.agent.role == "manager" {
            let mut log = self.0.lock().unwrap();
            log.push(format!("manager_input {}", s.input));
            if let Some(i) = log.iter().position(|e| e.starts_with("manager_output ")) {
                let out: Value = serde_json::from_str(&log.remove(i)["manager_output ".len()..]).unwrap();
                return Box::pin(async { Ok(crate::runner::Outcome { output: Some(out), ..Default::default() }) });
            }
        }
        // Any other role: its worktree is logged, and with no scripted `output` it is done and approves.
        let mut s = s;
        if s.agent.role != "manager" {
            self.0.lock().unwrap().push(format!("job {} in {}", s.agent.role, s.worktree.as_deref().unwrap_or(Path::new("-")).display()));
            if let Some(p) = s.peers.as_ref().filter(|p| !p.is_empty()) {
                self.0.lock().unwrap().push(format!("job_peers {}", p.join(",")));
            }
            // "findings" as the first entry: the reviewers find one major in `pr/f`, the verifier keeps it.
            let finds = self.0.lock().unwrap().first().is_some_and(|f| f == "findings");
            match s.agent.role.as_str() {
                "pr_writer" => {
                    self.0.lock().unwrap().push(format!("pr_writer done_chunks {}", s.input["done_chunks"]));
                    s.input["output"] = json!({"status": "done", "summary": "s", "payload": {
                        "title": format!("T {}", s.input["repo"].as_str().unwrap_or("-")), "summary": "S", "changes": "C", "testing": "T"}})
                }
                "code_reviewer" if finds => s.input["output"] = json!({"status": "done", "summary": "s", "payload": {"findings": [
                    {"claim": "f can overflow", "file": "pr/f", "line": 1, "severity": "major", "evidence": "e", "suggestion": "s"}]}}),
                "verifier" if finds => s.input["output"] = json!({"status": "done", "summary": "s", "payload": {
                    "real": true, "relevant": true, "severity": "major", "comment": "f can overflow", "reason": "checked"}}),
                _ => {}
            }
            if s.input["output"].is_null() {
                s.input["output"] = json!({"status": "done", "summary": "s", "payload": {"verdict": "approve", "findings": []}});
            }
        }
        crate::worker::testing::FakeExecutor.agent_job(s, o, l, k)
    }
    fn resume_job<'a>(&'a self, o: &'a str, j: &'a str, l: crate::executor::LineSink<'a>, k: crate::stack::Sink) -> crate::executor::BoxFut<'a, crate::runner::Outcome> {
        crate::worker::testing::FakeExecutor.resume_job(o, j, l, k)
    }
    fn cancel<'a>(&'a self, o: &'a str) -> crate::executor::BoxFut<'a, ()> { crate::worker::testing::FakeExecutor.cancel(o) }
    fn gate<'a>(&'a self, s: &'a GateSpec, g: GateKind, k: crate::stack::Sink) -> crate::executor::BoxFut<'a, Vec<GateResult>> {
        let fail = self.0.lock().unwrap().first().is_some_and(|f| f == "fail gate" || f == "fail tests" && g == GateKind::Tests);
        self.0.lock().unwrap().push(format!("gate {g:?} target={}", s.target.as_deref().unwrap_or("-")));
        let inner = crate::worker::testing::FakeExecutor.gate(s, g, k);
        Box::pin(async move {
            let mut r = inner.await?;
            if fail { for x in &mut r { x.ok = false; x.output = "boom".into(); } }
            Ok(r)
        })
    }
    fn git<'a>(&'a self, w: &'a Path, op: crate::executor::GitOp) -> crate::executor::BoxFut<'a, crate::executor::GitOut> {
        let fail = matches!(op, crate::executor::GitOp::PutBack { .. }) && self.0.lock().unwrap().first().is_some_and(|f| f == "fail put_back");
        // Where a write lands, for the ops that write.
        let at = match op {
            crate::executor::GitOp::CommitAll { .. } | crate::executor::GitOp::ResetTo { .. } | crate::executor::GitOp::PutBack { .. } => format!(" in {}", w.display()),
            _ => String::new(),
        };
        self.0.lock().unwrap().push(format!("git {op:?}{at}"));
        if fail { return Box::pin(async { anyhow::bail!("git checkout of 1 read-only paths failed") }); }
        // "fail squash in peers" anywhere: the next squash in a peer worktree fails, once.
        if matches!(op, crate::executor::GitOp::Squash { .. }) && w.to_string_lossy().contains("/peers/") {
            let mut log = self.0.lock().unwrap();
            if let Some(i) = log.iter().position(|e| e == "fail squash in peers") {
                log.remove(i);
                return Box::pin(async { anyhow::bail!("push rejected") });
            }
        }
        // "real head" as the first entry: a real worktree's head is its own.
        if matches!(op, crate::executor::GitOp::Head) && w.exists() && self.0.lock().unwrap().first().is_some_and(|f| f == "real head") {
            return Box::pin(async move { Ok(crate::executor::GitOut::Text(git::head(w)?)) });
        }
        // "empty diff" anywhere: no changes since any base.
        if matches!(op, crate::executor::GitOp::Diff { .. }) && self.0.lock().unwrap().iter().any(|f| f == "empty diff") {
            return Box::pin(async { Ok(crate::executor::GitOut::Text(String::new())) });
        }
        if matches!(op, crate::executor::GitOp::Rebase { .. }) && self.0.lock().unwrap().first().is_some_and(|f| f == "conflict rebase") {
            return Box::pin(async { Ok(crate::executor::GitOut::Text("a.txt\nb.txt".into())) });
        }
        // The peer worktrees of these tests are real directories: ask git, as a laptop would.
        if matches!(op, crate::executor::GitOp::IsClean) && !self.as_worker() {
            return Box::pin(async move { Ok(crate::executor::GitOut::Bool(git::is_clean(w)?)) });
        }
        crate::worker::testing::FakeExecutor.git(w, op)
    }
    fn sweep<'a>(&'a self, k: &'a str, s: crate::stack::Sink) -> crate::executor::BoxFut<'a, ()> {
        self.0.lock().unwrap().push(format!("sweep {k}"));
        crate::worker::testing::FakeExecutor.sweep(k, s)
    }
    fn teardown<'a>(&'a self, k: &'a str) -> crate::executor::BoxFut<'a, ()> {
        self.0.lock().unwrap().push(format!("teardown {k}"));
        crate::worker::testing::FakeExecutor.teardown(k)
    }
    fn reap<'a>(&'a self, k: Vec<String>) -> crate::executor::BoxFut<'a, crate::executor::Reaped> { crate::worker::testing::FakeExecutor.reap(k) }
    fn refresh_peer<'a>(&'a self, _s: &'a GateSpec, repo: &'a str, sha: &'a str, _k: crate::stack::Sink) -> crate::executor::BoxFut<'a, ()> {
        let fail = self.0.lock().unwrap().first().is_some_and(|f| f == "fail refresh_peer");
        self.0.lock().unwrap().push(format!("refresh_peer {repo} {sha}"));
        if fail { return Box::pin(async { anyhow::bail!("peer pr: build failed: boom") }); }
        Box::pin(async { Ok(()) })
    }
}

pub(crate) fn test_app(root: &std::path::Path, profile: profile::Profile, conn: Connection) -> App {
    App {
        profile, tracker: Tracker::Local { dir: root.into() }, creds: vec![], agents: Default::default(),
        model_override: None, conn: Mutex::new(conn), running: Default::default(), sem: tokio::sync::Semaphore::new(1),
        active: Default::default(), reaping: Default::default(), remotes: Default::default(), settled: Default::default(),
        cleaning: Default::default(), cleanup_turns: Default::default(), gateway: Arc::new(crate::mcp::Docker), local: None, root: root.into(),
    }
}

/// Steps `key` until `want` (at most 40 steps).
async fn step_until(app: &App, key: &str, want: IssueState) {
    for _ in 0..40 {
        if app.load(key).unwrap().0 == want { return; }
        app.step(key).await.unwrap();
    }
    let (state, _, ctx) = app.load(key).unwrap();
    panic!("{key} never reached {want:?}: {state:?} ({:?})", ctx.note);
}

/// Records the user's answer to the review inbox item, as the Code review pane does.
fn submit(app: &App, key: &str, answer: Value) {
    app.db(|c| { c.execute("INSERT INTO inbox (id, team_id, kind, state, answer_json, created_at) VALUES ('s1', ?1, 'review', 'answered', ?2, 0)",
        params![key, answer.to_string()])?; Ok(()) }).unwrap();
}

/// Makes the review watch check the PR at its next step.
fn check_now(app: &App, key: &str) {
    let (_, _, mut ctx) = app.load(key).unwrap();
    ctx.next_check = 0;
    app.save_ctx(key, &ctx).unwrap();
}

fn sh_git(dir: &Path, args: &[&str]) -> String {
    let out = std::process::Command::new("git").arg("-C").arg(dir)
        .args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false"]).args(args).output().unwrap();
    assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

fn plan_of(chunks: Value) -> Value {
    json!({"status": "done", "summary": "s", "payload": {"approach": "a", "size": "small", "chunks": chunks}})
}

fn chunk(id: &str, repo: Option<&str>) -> Value {
    let mut c = json!({"id": id, "title": "t", "spec": "s", "acceptance": [], "files": [], "tests": true});
    if let Some(r) = repo { c["repo"] = json!(r); }
    c
}

fn manager_inputs(rec: &Recording) -> Vec<Value> {
    rec.0.lock().unwrap().iter().filter_map(|e| e.strip_prefix("manager_input ")).map(|j| serde_json::from_str(j).unwrap()).collect()
}

/// A planning run on `atlas` whose manager answers with `outputs` in turn.
async fn plan_with(peers: Vec<crate::peers::Peer>, outputs: Vec<Value>) -> (Result<IssueState>, Ctx, Arc<Recording>, tempfile::TempDir) {
    plan_with_ctx(peers, outputs, |_| {}).await
}

/// `plan_with`, with `prep` applied to the ctx before planning.
async fn plan_with_ctx(peers: Vec<crate::peers::Peer>, outputs: Vec<Value>, prep: impl FnOnce(&mut Ctx)) -> (Result<IssueState>, Ctx, Arc<Recording>, tempfile::TempDir) {
    let (tmp, mut app, _pr, rec) = peered_app();
    let mut manager = crate::worker::testing::agent();
    manager.role = "manager".into();
    let top = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    (manager.prompt, manager.output_schema) = (top.join("prompts/manager.md"), top.join("schemas/manager.json"));
    app.agents.insert("manager".into(), manager);
    app.creds = vec![Credential { id: "c1".into(), kind: "subscription".into(), max_concurrent: 2, reserve_for_human: false, enabled: true, codex: false }];
    std::fs::write(tmp.path().join(".env"), "CLAUDE_TOKEN_C1=tok-test\n").unwrap();
    for o in outputs { rec.0.lock().unwrap().push(format!("manager_output {o}")); }
    let mut ctx = peered_ctx(tmp.path());
    ctx.peers = peers;
    ctx.brief = Some(json!("b"));
    ctx.main.baseline_ok = Some(true);
    prep(&mut ctx);
    let r = app.planning("P-1", &mut ctx).await;
    (r, ctx, rec, tmp)
}

fn refreshes(rec: &Recording) -> Vec<String> {
    rec.0.lock().unwrap().iter().filter(|c| c.starts_with("refresh_peer")).cloned().collect()
}

/// `peered_ctx` after its checkout, with `pr` made writable on `feat/P-1`.
async fn writable_peered(tmp: &Path, app: &App) -> Ctx {
    let mut ctx = peered_ctx(tmp);
    app.ensure_peer_checkouts("P-1", &mut ctx).await.unwrap();
    ctx.peers[0].state = Some(RepoState { worktree: Some(crate::peers::worktree(tmp, "pr", "P-1")), branch: Some("feat/P-1".into()), baseline_ok: Some(true), ..Default::default() });
    ctx
}

/// `peer_chunk_app` before the switch: `pr` checked out read-only, and a
/// plan with a chunk in `atlas` and one in `pr`.
async fn switch_app() -> (tempfile::TempDir, App, Arc<Recording>, Ctx) {
    let (tmp, app, rec, mut ctx) = peer_chunk_app().await;
    ctx.peers[0].state = None;
    let (mut a, mut b) = (chunk("1", None), chunk("2", Some("pr")));
    (a["tests"], b["tests"]) = (json!(false), json!(false));
    ctx.plan = Some(json!({"chunks": [a, b]}));
    (tmp, app, rec, ctx)
}

fn log_of(rec: &Recording, prefix: &str) -> Vec<String> {
    rec.0.lock().unwrap().iter().filter(|e| e.starts_with(prefix)).cloned().collect()
}

/// `switch_app` after the switch: `pr` writable, both repos with a worktree and a base that is
/// one commit behind their source's `master` (so a rebase has somewhere to go).
async fn rebase_app() -> (tempfile::TempDir, App, Arc<Recording>, Ctx) {
    let (tmp, app, rec, mut ctx) = switch_app().await;
    app.chunks("P-1", &mut ctx).await.unwrap();
    for (name, st) in [("atlas", &mut ctx.main), ("pr", ctx.peers[0].state.as_mut().unwrap())] {
        let src = tmp.path().join(name);
        st.base_sha = Some(sh_git(&src, &["rev-parse", "HEAD~1"]));
        st.worktree.get_or_insert_with(|| tmp.path().join("data/worktrees").join(name));
        st.branch.get_or_insert("feat/P-1".into());
    }
    rec.0.lock().unwrap().clear();
    (tmp, app, rec, ctx)
}

fn answered(app: &App, key: &str, kind: &str, answer: &str) -> String {
    let card = app.inbox_add(key, kind, "q", json!({})).unwrap();
    app.db(|c| { c.execute("UPDATE inbox SET state='answered', answer_json=?2 WHERE id=?1", params![card, answer])?; Ok(()) }).unwrap();
    card
}

/// A root with primary `atlas` and peer `pr` (both local VCS with commits and compose stacks);
/// this machine's executor is the recording fake.
fn peered_app() -> (tempfile::TempDir, App, PathBuf, Arc<Recording>) {
    let tmp = tempfile::tempdir().unwrap();
    let (atlas, pr) = (tmp.path().join("atlas"), tmp.path().join("pr"));
    crate::worker::testing::repo_with_commits(&atlas, 2);
    crate::worker::testing::repo_with_commits(&pr, 2);
    profile::test_bundle(tmp.path(), "{}\n", &format!(
        "atlas: {{vcs: local, source: '{}', base: master, stack: {{compose: c.yml, service: app}}}}\n\
         pr: {{vcs: local, source: '{}', base: master, stack: {{compose: c.yml, service: app}}}}\n", atlas.display(), pr.display()));
    let conn = db::open(&tmp.path().join("data/state.db")).unwrap();
    let mut app = test_app(tmp.path(), profile::load(tmp.path(), "t").unwrap(), conn);
    let rec = Arc::new(Recording(Mutex::new(vec![])));
    app.local = Some(rec.clone());
    (tmp, app, pr, rec)
}

/// A ctx of an `atlas` run with `pr` as its (not yet checked out) peer.
fn peered_ctx(root: &Path) -> Ctx {
    Ctx { repo: Some("atlas".into()), host: Some(Host::Local), peers: vec![crate::peers::Peer { repo: "pr".into(), ..Default::default() }], main: RepoState { worktree: Some(root.join("data/worktrees/P-1")), ..Default::default() }, ..Default::default() }
}

fn ctx_of(c: &Connection, key: &str) -> Ctx {
    serde_json::from_str(&c.query_row("SELECT ctx FROM issues WHERE key = ?1", [key], |r| r.get::<_, String>(0)).unwrap()).unwrap()
}

fn placed(c: &Connection, key: &str) -> Vec<(String, String)> {
    c.prepare("SELECT json_extract(json, '$.machine'), json_extract(json, '$.reason') FROM events WHERE kind = 'placed' AND team_id = ?1 ORDER BY seq")
        .unwrap().query_map([key], |r| Ok((r.get(0)?, r.get(1)?))).unwrap().map(Result::unwrap).collect()
}

/// `dat start`: enqueue through `start_run` with `choice`, as main.rs does.
fn start_ticket(root: &Path, c: &Connection, key: &str, choice: &crate::host::HostChoice) -> Result<String> {
    let issue: Issue = serde_json::from_value(json!({"key": key, "summary": "t"})).unwrap();
    start_run(root, "t", c, choice, |c| { enqueue_with_package(c, &issue, "manual", Some(test_selection()), None, choice, None)?; Ok(key.to_string()) })
}

/// A laptop root whose repo `calc` (local VCS, no origin) has PR 1 from branch `feature`
/// (one commit on master's 3). Returns (root, src, PR head).
fn review_root() -> (tempfile::TempDir, PathBuf, String) {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    crate::worker::testing::repo_with_commits(&src, 3);
    let g = |a: &[&str]| crate::worker::testing::git(&src, a);
    g(&["checkout", "-qb", "feature"]);
    std::fs::write(src.join("f"), "pr change").unwrap();
    g(&["commit", "-qam", "pr"]);
    let head = g(&["rev-parse", "HEAD"]);
    g(&["checkout", "-q", "master"]);
    profile::test_bundle(tmp.path(), "workers:\n  w: {root: /unused, command: ['true']}\n",
        &format!("calc: {{vcs: local, source: '{}', base: master}}\n", src.display()));
    let prs = tmp.path().join("data/local/prs/calc");
    std::fs::create_dir_all(&prs).unwrap();
    std::fs::write(prs.join("1.json"), json!({"pr": {"id": 1, "url": "local://calc/pr/1"}, "title": "t", "body": "b",
        "branch": "feature", "author": "colleague", "reviewers": ["me"], "state": "OPEN"}).to_string()).unwrap();
    (tmp, src, head)
}

/// Starts a review of `calc` PR 1. The settings lock comes before `App::db`, as in
/// `start_default_run`.
async fn enqueue_pr(app: &App, choice: &HostChoice) -> String {
    let repo = app.profile.repos["calc"].clone();
    let info = crate::vcs::Vcs::for_repo(&app.root, &repo).unwrap().pr_info(&repo, "calc", 1).await.unwrap();
    let lock = crate::settings::settings_lock(&app.root).unwrap();
    app.db(|c| start_run_locked(&lock, &app.root, &app.profile.name, c, choice,
        |c| crate::review::enqueue_review_with_package(c, "calc", &info, "test", None, None, choice))).unwrap()
}

fn transcript(laptop: &std::path::Path, job: &str) -> String {
    std::fs::read_to_string(laptop.join("data/jobs").join(job).join("stream.jsonl")).unwrap_or_default()
}

/// Op seq files on the laptop: every agent outcome stored is acked, so none stay behind.
fn unacked_ops(laptop: &std::path::Path) -> Vec<String> {
    std::fs::read_dir(laptop.join("data/workers/ops")).into_iter().flatten().flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned()).collect()
}

/// A laptop root with repo `calc` (local VCS) and worker `w`, served by an in-process
/// daemon whose executor is real except for agent jobs (`ScriptedExecutor`). Nothing here
/// runs Docker: the repo has no stack or commands, and scripted jobs start no container.
struct WorkerRun {
    laptop: tempfile::TempDir,
    worker: tempfile::TempDir,
    src: PathBuf,
    base: String,
    dat: PathBuf,
    daemon: Option<crate::worker::daemon::Handle>,
}

impl WorkerRun {
    async fn spawn_daemon(worker: &std::path::Path, dat: &std::path::Path) -> crate::worker::daemon::Handle {
        let local = LocalExecutor { root: worker.to_path_buf(), boxes: Default::default(), owned_only: true };
        crate::worker::daemon::spawn(worker, "w", Arc::new(crate::worker::testing::ScriptedExecutor(local)), dat.to_path_buf()).await.unwrap()
    }

    async fn new() -> WorkerRun {
        let dat = crate::worker::testing::test_dat_exe();
        let (laptop, worker) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let src = laptop.path().join("src");
        let base = crate::worker::testing::repo_with_commits(&src, 3);
        profile::test_bundle(laptop.path(), "workers:\n  w: {root: /unused, command: ['true']}\n",
            &format!("calc: {{vcs: local, source: '{}', base: master}}\n", src.display()));
        std::fs::write(laptop.path().join(".env"), "CLAUDE_TOKEN_C1=tok-test\n").unwrap();
        std::fs::create_dir_all(laptop.path().join("prompts")).unwrap();
        std::fs::write(laptop.path().join("prompts/lead.md"), "Lead.").unwrap();
        std::fs::write(laptop.path().join("lead.json"), "{}").unwrap();
        let daemon = Some(Self::spawn_daemon(worker.path(), &dat).await);
        WorkerRun { laptop, worker, src, base, dat, daemon }
    }

    fn socket(&self) -> PathBuf {
        crate::worker::daemon::socket_path(self.worker.path())
    }

    /// `profiles/t/mcp.yaml`: server `loki` (tools `q`, `l`) and prefetch set `snap`.
    fn mcp_yaml(&self) {
        std::fs::write(self.laptop.path().join("profiles/t/mcp.yaml"),
            "servers:\n  loki:\n    url: http://x\n    timeout_secs: 20\n    tools: {q: {read_only: true}, l: {read_only: true}}\nprefetch:\n  snap: [{as: a, server: loki, tool: q}]\n").unwrap();
    }

    /// The worker's daemon again, now reporting the images of a `labelled_docker` in `bin`.
    async fn reporting_images(&mut self, bin: &std::path::Path) {
        if let Some(d) = self.daemon.take() {
            d.kill();
        }
        let docker = crate::worker::testing::labelled_docker(bin);
        let local = LocalExecutor { root: self.worker.path().to_path_buf(), boxes: Default::default(), owned_only: true };
        self.daemon = Some(crate::worker::daemon::spawn_reporting(self.worker.path(), "w",
            Arc::new(crate::worker::testing::ScriptedExecutor(local)), self.dat.clone(), &docker).await.unwrap());
    }

    /// `app()` whose worker connection relays MCP calls to `gw` (a `FakeHttp`), with a fake gateway
    /// for job start, and `lead` calling `loki:q` live.
    fn app_mcp(&self, gw: &str) -> App {
        use crate::worker::remote::{RemoteExecutor, Timing, Transport};
        let ms = std::time::Duration::from_millis;
        self.mcp_yaml();
        let mut app = self.app();
        let remote = RemoteExecutor::new("w", self.laptop.path(), Transport::Unix(self.socket()), 1).unwrap()
            .with_pipe_exe(self.dat.clone()).with_timing(Timing { base: ms(50), max: ms(200), give_up: ms(10_000) }).with_mcp_endpoint(gw);
        app.remotes.lock().unwrap().insert("w".into(), Arc::new(remote));
        app.gateway = Arc::new(crate::worker::testing::FakeGateway::new(json!({})));
        app.agents.get_mut("lead").unwrap().mcp = vec![("loki".into(), "q".into())];
        app
    }

    /// A fresh `App` on the laptop root, as a (re)started `dat serve` makes it.
    fn app(&self) -> App {
        self.app_giving_up_after(10_000)
    }

    fn app_giving_up_after(&self, give_up_ms: u64) -> App {
        use crate::worker::remote::{RemoteExecutor, Timing, Transport};
        let ms = std::time::Duration::from_millis;
        let remote = RemoteExecutor::new("w", self.laptop.path(), Transport::Unix(self.socket()), 1).unwrap()
            .with_pipe_exe(self.dat.clone()).with_timing(Timing { base: ms(50), max: ms(200), give_up: ms(give_up_ms) });
        let conn = db::open(&self.laptop.path().join("data/state.db")).unwrap();
        let mut app = test_app(self.laptop.path(), profile::load(self.laptop.path(), "t").unwrap(), conn);
        let mut lead = crate::worker::testing::agent();
        lead.workspace.mode = "rw".into();
        lead.prompt = self.laptop.path().join("prompts/lead.md");
        lead.output_schema = self.laptop.path().join("lead.json");
        app.agents.insert("lead".into(), lead);
        for role in ["code_reviewer", "gap_hunter", "verifier"] {
            std::fs::write(self.laptop.path().join(format!("prompts/{role}.md")), "Review.").unwrap();
            let mut a = crate::worker::testing::agent();
            a.role = role.into();
            a.workspace.mode = "ro".into();
            a.prompt = self.laptop.path().join(format!("prompts/{role}.md"));
            a.output_schema = self.laptop.path().join("lead.json");
            app.agents.insert(role.into(), a);
        }
        app.creds = vec![Credential { id: "c1".into(), kind: "subscription".into(), max_concurrent: 2, reserve_for_human: false, enabled: true, codex: false }];
        app.remotes.lock().unwrap().insert("w".into(), Arc::new(remote));
        app
    }

    /// Commits `calc` PR 1 into `src`, as `review_root` does: branch `feature` (one commit
    /// on master) and its record. Returns the PR head.
    fn with_pr(&self) -> String {
        let g = |a: &[&str]| crate::worker::testing::git(&self.src, a);
        g(&["checkout", "-qb", "feature"]);
        std::fs::write(self.src.join("f"), "pr change").unwrap();
        g(&["commit", "-qam", "pr"]);
        let head = g(&["rev-parse", "HEAD"]);
        g(&["checkout", "-q", "master"]);
        let prs = self.laptop.path().join("data/local/prs/calc");
        std::fs::create_dir_all(&prs).unwrap();
        std::fs::write(prs.join("1.json"), json!({"pr": {"id": 1, "url": "local://calc/pr/1"}, "title": "t", "body": "b",
            "branch": "feature", "author": "colleague", "reviewers": ["me"], "state": "OPEN"}).to_string()).unwrap();
        head
    }

    /// Pushes `n` commits onto PR 1's branch, all to file `f`. Returns the new head.
    fn push_pr(&self, n: usize) -> String {
        let g = |a: &[&str]| crate::worker::testing::git(&self.src, a);
        g(&["checkout", "-q", "feature"]);
        for i in 0..n {
            std::fs::write(self.src.join("f"), format!("push {i}")).unwrap();
            g(&["commit", "-qam", &format!("push {i}")]);
        }
        let head = g(&["rev-parse", "HEAD"]);
        g(&["checkout", "-q", "master"]);
        head
    }

    /// Rewrites PR 1's branch from master, as a force-push does. Returns the new head.
    fn force_push_pr(&self) -> String {
        let g = |a: &[&str]| crate::worker::testing::git(&self.src, a);
        g(&["checkout", "-qB", "feature", "master"]);
        std::fs::write(self.src.join("f"), "rewritten").unwrap();
        g(&["commit", "-qam", "rewritten"]);
        let head = g(&["rev-parse", "HEAD"]);
        g(&["checkout", "-q", "master"]);
        head
    }

    /// Run W-1 on the worker in PLANNING (where `lead` jobs run), with its worktree made.
    async fn started(&self, app: &App) -> Ctx {
        let issue: Issue = serde_json::from_str(r#"{"key":"W-1","summary":"test"}"#).unwrap();
        app.db(|c| enqueue(c, &issue, "test")).unwrap();
        let w = Host::Worker("w".into());
        let mut ctx = Ctx { repo: Some("calc".into()), host_choice: HostChoice::Explicit(w.clone()), ..Default::default() };
        crate::host::set_host(&mut ctx, w);
        app.ensure_worktree("W-1", &mut ctx).await.unwrap();
        app.save_unchecked("W-1", IssueState::Detected, IssueState::Planning, None, &ctx).unwrap();
        ctx
    }

    /// Adds repo `lib` (local VCS, two commits of its own, a compose `stack:` with a `files:`
    /// entry) to the profile, for a peer; before `app()`, which loads the profile. Returns its source.
    fn with_peer(&self) -> PathBuf {
        let lib = self.laptop.path().join("lib");
        crate::worker::testing::repo_with_commits(&lib, 2);
        std::fs::write(lib.join("docker-compose.yml"), "services:\n  app: {image: busybox}\n").unwrap();
        std::fs::write(lib.join(".gitignore"), ".env.local\n").unwrap();
        crate::worker::testing::git(&lib, &["add", "docker-compose.yml", ".gitignore"]);
        crate::worker::testing::git(&lib, &["commit", "-qm", "compose"]);
        std::fs::write(lib.join(".env.local"), "LIB=1\n").unwrap(); // ignored: only shipped
        std::fs::set_permissions(lib.join(".env.local"), std::os::unix::fs::PermissionsExt::from_mode(0o600)).unwrap();
        std::fs::write(self.laptop.path().join("profiles/t/repos.yaml"), format!(
            "calc: {{vcs: local, source: '{}', base: master}}\nlib: {{vcs: local, source: '{}', base: master, stack: {{compose: docker-compose.yml, service: app, files: [.env.local]}}}}\n",
            self.src.display(), lib.display())).unwrap();
        lib
    }

    /// `started` with peer `lib` (`with_peer`) pre-marked `:rw`, checked out on the worker
    /// and made writable there.
    async fn started_with_writable_peer(&self, app: &App) -> Ctx {
        let mut ctx = self.started(app).await;
        ctx.peers = vec![crate::peers::Peer { repo: "lib".into(), rw: true, ..Default::default() }];
        app.ensure_peer_checkouts("W-1", &mut ctx).await.unwrap();
        app.make_writable("W-1", &mut ctx).await.unwrap();
        ctx
    }

    /// Starts a `lead` job and "crashes" `app` once the laptop has two of its lines: no
    /// destructor runs, so the op isn't cancelled. Returns the job id.
    async fn crash_mid_job(&self, app: &App, ctx: &mut Ctx, input: Value) -> String {
        let mut fut = Box::pin(app.agent("W-1", ctx, "lead", input));
        let job = loop {
            tokio::select! {
                _ = &mut fut => panic!("the job ended before the simulated restart"),
                _ = tokio::time::sleep(std::time::Duration::from_millis(50)) => {}
            }
            if let Some(r) = app.load("W-1").unwrap().2.remote_op {
                if transcript(self.laptop.path(), &r.job).lines().count() >= 2 {
                    break r.job;
                }
            }
        };
        std::mem::forget(fut);
        job
    }
}

/// Run W-2 on worker `w`, enqueued and placed, without a worktree.
fn unmade_w2(app: &App) -> Ctx {
    let issue: Issue = serde_json::from_str(r#"{"key":"W-2","summary":"test"}"#).unwrap();
    app.db(|c| enqueue(c, &issue, "test")).unwrap();
    let host = Host::Worker("w".into());
    let mut ctx = Ctx { repo: Some("calc".into()), host_choice: HostChoice::Explicit(host.clone()), ..Default::default() };
    crate::host::set_host(&mut ctx, host);
    app.save_ctx("W-2", &ctx).unwrap();
    ctx
}

/// `peered_app` with the chunk roles (the implementer writes, `tests` read-only) and a
/// credential, `pr` writable on `feat/P-1` with an `agent_shell` stack (its put-back runs).
async fn peer_chunk_app() -> (tempfile::TempDir, App, Arc<Recording>, Ctx) {
    let (tmp, mut app, _pr, rec) = peered_app();
    let top = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    for role in ["test_author", "test_reviewer", "implementer", "chunk_reviewer", "manager_tiebreak"] {
        let mut a = crate::worker::testing::agent();
        a.role = role.into();
        (a.prompt, a.output_schema) = (top.join(format!("prompts/{role}.md")), top.join(format!("schemas/{role}.json")));
        if role == "implementer" {
            a.workspace = crate::config::Workspace { mode: "rw".into(), readonly: vec!["tests".into()], writable: vec![] };
        }
        app.agents.insert(role.into(), a);
    }
    app.creds = vec![Credential { id: "c1".into(), kind: "subscription".into(), max_concurrent: 2, reserve_for_human: false, enabled: true, codex: false }];
    std::fs::write(tmp.path().join(".env"), "CLAUDE_TOKEN_C1=tok-test\n").unwrap();
    app.profile.repos.get_mut("pr").unwrap().stack.as_mut().unwrap().agent_shell = true;
    let mut ctx = writable_peered(tmp.path(), &app).await;
    ctx.main.branch = Some("feat/P-1".into());
    ctx.brief = Some(json!("b"));
    (tmp, app, rec, ctx)
}

fn test_selection() -> crate::packages::Selection {
    crate::packages::Selection { id: "team".into(), version: 1, subagents: false, claude: true, codex: false }
}
