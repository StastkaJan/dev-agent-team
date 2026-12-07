//! The branch diff behind in-app review.

use crate::Host;
use serde::Serialize;
use serde_json::Value;

/// A writable peer's diff, built from its `state` as the primary's is from the top-level fields.
#[derive(Serialize, Debug)]
pub struct RepoReview {
    pub repo: String,
    pub diff: String,
    pub base: String,
    pub branch: Option<String>,
    pub pr_url: Option<String>,
    /// Set after a push: the diff is only what came after it.
    pub since: Option<String>,
    /// Why this repo's diff couldn't be built (`diff` is empty); the rest of the review stands.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Serialize, Debug)]
pub struct Review {
    pub diff: String,
    pub base: String,
    pub branch: Option<String>,
    pub pr_url: Option<String>,
    /// The diff is only what came after the last push to the PR.
    pub incremental: bool,
    pub pr_body: Option<String>,
    /// PR reviews: the PR's title (Guided › Intent, ADR 0039).
    #[serde(default)]
    pub pr_title: Option<String>,
    /// The linked ticket, `{key, title, url}`: a PR review's ticket or an issue run's issue.
    #[serde(default)]
    pub ticket: Option<Value>,
    /// Review track: findings the verifier rejected, shown counted and one click away.
    #[serde(default)]
    pub rejected: Vec<Value>,
    /// Review track: team-drafted comments (verified findings) to prefill.
    pub pr_review: bool,
    pub provider: Option<String>,
    pub drafts: Vec<Value>,
    /// Review track: comments posted on an earlier pass and still open, with the reviewer's
    /// note (ADR 0031): `{id, file, line, text, note}`.
    #[serde(default)]
    pub still_open: Vec<Value>,
    /// Review track: the PR's CI as the pass read it (`green`, `running`, `no status`,
    /// `failed: <url>`), shown as a flag when not green (ADR 0030).
    #[serde(default)]
    pub ci: Option<String>,
    /// Review track: why the browser check didn't run, when it didn't (ADR 0030).
    #[serde(default)]
    pub uat_not_run: Option<String>,
    /// Review track: the browser check ran, `{pages, findings}` (findings before the verifier).
    #[serde(default)]
    pub uat_ran: Option<Value>,
    /// Review track: the repo's checks on this head (ADR 0037), `{name, ok, tail}`; `ok: null`
    /// is "checks not run" with the reason in `tail`.
    #[serde(default)]
    pub checks: Vec<serde_json::Value>,
    /// Issue runs and PR reviews: the branch's hunks with their risk tier (ADR 0018): `{id, file, new_start,
    /// tier, reasons}`; issue runs send every `must-read` id back in the approval's `opened`.
    #[serde(default)]
    pub tiers: Vec<Value>,
    /// What the tiers or structure signals couldn't cover, shown as missing.
    #[serde(default)]
    pub tiers_missing: Vec<String>,
    /// Issue runs: ADR 0018's trace, `{chunks: [{chunk, criteria, tests, hunks}], untraced}`
    /// (hunk ids as in `tiers`), when the run built one.
    #[serde(default)]
    pub trace: Option<Value>,
    /// Issue runs: each repo's latest result per gate, from its `gate` events: `{repo, name, ok, ts}`.
    #[serde(default)]
    pub evidence: Vec<Value>,
    /// Issue runs: evidence ADR 0018 asks for that the pack doesn't have, shown as missing.
    #[serde(default)]
    pub evidence_missing: Vec<String>,
    /// Review track: the PR head this diff is of; sent back with the submission.
    pub head: Option<String>,
    /// What the diff is: `worktree` (a local issue run's worktree), `pr` (the full PR diff at
    /// the current pass's head) or `checkpoint` (a worker issue run's last fetched-back commit).
    pub scope: String,
    /// PR reviews: where the team's current pass started looking, when it is incremental.
    pub since: Option<String>,
    /// Worker issue runs: the commit shown, the last one fetched back from the worker.
    pub checkpoint: Option<String>,
    /// Every writable, not-merged peer's diff. Absent for a single-repo run.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub peers: Vec<RepoReview>,
    /// The primary's name; what its comments' `repo` says in a multi-repo run.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
}

impl Host {
    /// The diff for in-app review, always read on this machine (spec §5.5): a PR review's
    /// pinned pass from its checkout here, a worker issue run's last checkpoint fetched back
    /// into the checkout here, a local issue run's worktree.
    pub async fn review(&self, key: String) -> Result<Review, String> {
        // SQLite (5 s busy timeout) and git block: they run off the async runtime.
        let h = Host::with_bin(self.root.clone(), self.bin.clone());
        let (ctx, diff, scope, peers, gates, uat_event) = tokio::task::spawn_blocking(move || -> Result<(Value, String, &'static str, Vec<RepoReview>, Vec<Value>, Option<Value>), String> {
            let c = h.open()?;
            let ctx: Value = c
                .query_row("SELECT ctx FROM issues WHERE key = ?1", [&key], |r| r.get::<_, String>(0))
                .map_err(|e| format!("{key}: {e}"))
                .and_then(|s| serde_json::from_str(&s).map_err(|e| e.to_string()))?;
            let (diff, scope) = diff_of(&ctx, &ctx)?;
            let peers = writable_peers(&ctx).map(|(repo, state)| {
                let (diff, error) = match diff_of(state, &ctx) {
                    Ok((d, _)) => (d, None),
                    Err(e) => (String::new(), Some(e)),
                };
                RepoReview {
                    repo: repo.to_string(),
                    diff,
                    error,
                    base: since(state).unwrap_or_default().to_string(),
                    branch: state["branch"].as_str().map(String::from),
                    pr_url: state["pr"]["url"].as_str().map(String::from),
                    since: state["pushed_sha"].as_str().map(String::from),
                }
            }).collect();
            let gates = latest_gates(&c, &key, ctx["repo"].as_str().unwrap_or_default())?;
            let uat_event = c.query_row("SELECT json FROM events WHERE team_id = ?1 AND kind = 'uat' ORDER BY seq DESC LIMIT 1", [&key],
                |r| r.get::<_, String>(0)).ok().and_then(|j| serde_json::from_str::<Value>(&j).ok());
            Ok((ctx, diff, scope, peers, gates, uat_event))
        }).await.map_err(|e| e.to_string())??;
        let r = &ctx["review"];
        let base = match scope {
            "pr" if ctx["source"].is_string() => r["merge_base"].as_str(),
            _ => since(&ctx),
        }.unwrap_or_default();
        let config = self.settings().await?;
        let provider = config["repos"].as_array().and_then(|repos| repos.iter().find(|r| r["name"] == ctx["repo"]))
            .and_then(|r| r["vcs"].as_str()).map(String::from);
        let ticket = [&r["ticket"], &ctx["issue"]].into_iter().find(|t| t["key"].is_string())
            .map(|t| serde_json::json!({"key": t["key"], "title": t["summary"], "url": t["url"]}));
        Ok(Review {
            provider,
            diff,
            base: base.to_string(),
            branch: ctx["branch"].as_str().map(String::from),
            pr_url: ctx["pr"]["url"].as_str().map(String::from),
            incremental: ctx["pushed_sha"].is_string(),
            pr_body: ctx["pr_body"].as_str().map(String::from),
            pr_title: r["info"]["title"].as_str().filter(|s| !s.is_empty()).map(String::from),
            ticket,
            rejected: r["rejected"].as_array().cloned().unwrap_or_default(),
            pr_review: r.is_object(),
            head: r["head"].as_str().map(String::from),
            drafts: r["findings"].as_array().or(ctx["self_review"]["findings"].as_array()).cloned().unwrap_or_default(),
            still_open: still_open(r),
            ci: r["ci"].as_str().filter(|s| !s.is_empty()).map(String::from),
            uat_not_run: r["uat"]["not_run"].as_str().map(String::from),
            uat_ran: uat_event.filter(|e| r["uat"]["done"] == true && r["uat"]["not_run"].is_null() && e["not_run"].is_null())
                .map(|e| serde_json::json!({"pages": e["pages"], "findings": e["findings"]})),
            checks: r["checks"].as_array().cloned().unwrap_or_default(),
            tiers: ctx["tiers"].as_array().cloned().unwrap_or_default(),
            trace: ctx.get("trace").cloned(),
            evidence: if r.is_object() { vec![] } else { gates },
            evidence_missing: if r.is_object() { vec![] } else { EVIDENCE_MISSING.iter().map(|s| s.to_string()).collect() },
            tiers_missing: ctx["tiers_missing"].as_array().into_iter().flatten().filter_map(|s| s.as_str().map(String::from)).collect(),
            scope: scope.into(),
            since: r["since"].as_str().map(String::from),
            checkpoint: (scope == "checkpoint").then(|| ctx["synced_sha"].as_str().map(String::from)).flatten(),
            repo: (!peers.is_empty()).then(|| ctx["repo"].as_str().map(String::from)).flatten(),
            peers,
        })
    }
}

/// What ADR 0018's evidence pack lists that runs don't produce yet (mutation testing is not built).
const EVIDENCE_MISSING: &[&str] = &["gate logs: not available (gate events keep pass or fail only)",
    "red → green test output: not available", "mutation testing: not available", "screenshots: not available",
    "sample API requests: not available"];

/// The latest `gate` event per (repo, gate name) of run `key`; events without a repo are `primary`'s.
fn latest_gates(c: &rusqlite::Connection, key: &str, primary: &str) -> Result<Vec<Value>, String> {
    let mut s = c.prepare("SELECT ts, json FROM events WHERE team_id = ?1 AND kind = 'gate' ORDER BY seq").map_err(|e| e.to_string())?;
    let rows = s.query_map([key], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))).map_err(|e| e.to_string())?;
    let mut last: std::collections::BTreeMap<(String, String), Value> = Default::default();
    for row in rows {
        let (ts, json) = row.map_err(|e| e.to_string())?;
        let e: Value = serde_json::from_str(&json).map_err(|e| format!("gate event: {e}"))?;
        let repo = e["repo"].as_str().unwrap_or(primary).to_string();
        let name = e["name"].as_str().unwrap_or_default().to_string();
        last.insert((repo.clone(), name.clone()), serde_json::json!({"repo": repo, "name": name, "ok": e["ok"] == true, "ts": ts}));
    }
    Ok(last.into_values().collect())
}

/// Writable peers that aren't frozen: (repo, state).
fn writable_peers(ctx: &Value) -> impl Iterator<Item = (&str, &Value)> {
    ctx["peers"].as_array().into_iter().flatten()
        .filter(|p| p["state"].is_object() && p["state"]["merged"] != true && p["state"]["closed"] != true)
        .filter_map(|p| Some((p["repo"].as_str()?, &p["state"])))
}

/// A repo's diff and its scope (see `Review::scope`). `state` holds its worktree, source,
/// base and sync fields: the ctx itself for the primary, `peers[i].state` for a peer.
/// `ctx` is the run: its PR review and its worker.
fn diff_of(state: &Value, ctx: &Value) -> Result<(String, &'static str), String> {
    // ADR 0039 §0: the same context and rename detection as the tiers (`git::REVIEW_DIFF_ARGS`).
    let extra = ["--no-color", "-U5", "-M"];
    // A checkout or bare clone on this machine, never a worktree an agent can write to.
    let pinned = |base: &str, head: &str| -> Result<String, String> {
        let src = state["source"].as_str().ok_or("this run's checkout on this machine isn't recorded yet; it is after its next step")?;
        bounded(dat_core::git::range_diff_cmd(std::path::Path::new(src), &extra, base, head).map_err(|e| e.to_string())?)
    };
    let r = &ctx["review"];
    if r.is_object() && state["source"].is_string() {
        // A PR review: the full PR diff at the current pass, from this machine.
        let nonempty = |v: &Value| v.as_str().filter(|s| !s.is_empty()).map(String::from);
        let (Some(head), Some(mb)) = (nonempty(&r["head"]), nonempty(&r["merge_base"])) else {
            return Err("no code yet: the first review pass is being prepared".into());
        };
        return Ok((pinned(&mb, &head)?, "pr"));
    }
    if ctx["worker"].is_string() {
        // A worker run: its last checkpoint, fetched back into `refs/dat/run/<key>` here.
        let (Some(head), Some(base)) = (state["synced_sha"].as_str(), since(state)) else {
            return Err("no code yet: the team hasn't checkpointed this run on its worker".into());
        };
        return Ok((pinned(base, head)?, "checkpoint"));
    }
    let (Some(wt), Some(base)) = (state["worktree"].as_str(), since(state)) else {
        return Err("no code yet: the team hasn't started this issue's worktree".into());
    };
    Ok((branch_diff(std::path::Path::new(wt), base)?, if r.is_object() { "pr" } else { "worktree" }))
}

/// Where the diff starts. After a push, only what came since it: the PR already has the rest.
fn since(ctx: &Value) -> Option<&str> {
    ctx["pushed_sha"].as_str().or(ctx["base_sha"].as_str())
}

/// Largest diff the app shows.
const MAX_DIFF: usize = 16 << 20;

/// `git diff base...HEAD` of worktree `wt`, at most MAX_DIFF bytes.
fn branch_diff(wt: &std::path::Path, base: &str) -> Result<String, String> {
    // The agent can rewrite the worktree's .git: git runs on its pinned git dir, without
    // external diff drivers or textconv.
    let mut cmd = dat_core::git::pinned_cmd(wt).map_err(|e| e.to_string())?;
    cmd.args(["diff", "--no-color", "--no-ext-diff", "--no-textconv", "-U5", "-M", &format!("{base}...HEAD")]);
    bounded(cmd)
}

/// The output of `cmd`, at most MAX_DIFF bytes.
fn bounded(mut cmd: std::process::Command) -> Result<String, String> {
    use std::io::Read;
    use std::process::Stdio;
    let mut child = cmd
        .stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped())
        .spawn()
        .map_err(|e| e.to_string())?;
    let mut stderr = child.stderr.take().unwrap();
    let drain = std::thread::spawn(move || { let mut s = Vec::new(); let _ = stderr.read_to_end(&mut s); s });
    let mut stdout = child.stdout.take().unwrap();
    let mut diff = Vec::new();
    let read = (&mut stdout).take(MAX_DIFF as u64 + 1).read_to_end(&mut diff);
    if read.is_err() || diff.len() > MAX_DIFF {
        // No need for the rest: git stops here.
        let _ = child.kill();
        let _ = child.wait();
        let _ = drain.join();
        read.map_err(|e| e.to_string())?;
        return Err(format!("diff is too large to review in the app (more than {MAX_DIFF} bytes)"));
    }
    let status = child.wait().map_err(|e| e.to_string())?;
    let err = drain.join().unwrap_or_default();
    if !status.success() {
        return Err(String::from_utf8_lossy(&err).into_owned());
    }
    Ok(String::from_utf8_lossy(&diff).into_owned())
}


/// The review's earlier comments not reported addressed or outdated this pass (as dat's
/// `review::open_previous`), with the reviewer's note.
fn still_open(r: &Value) -> Vec<Value> {
    r["previous"].as_array().into_iter().flatten().filter_map(|p| {
        let st = &r["previous_status"][p["id"].as_str().unwrap_or_default()];
        let status = st["status"].as_str().unwrap_or("open");
        (status == "open" && p["thread_id"].is_string()).then(|| serde_json::json!({
            "id": p["id"], "file": p["file"], "line": p["line"], "text": p["text"], "note": st["note"]}))
    }).collect()
}

#[cfg(test)]
mod tests {
    #[test]
    fn still_open_lists_earlier_comments_not_addressed() {
        let r = serde_json::json!({
            "previous": [
                {"id": "p1", "file": "a", "line": 1, "text": "x", "thread_id": "41"},
                {"id": "p2", "file": "b", "line": 2, "text": "y", "thread_id": "42"},
                {"id": "p3", "file": "c", "line": 3, "text": "old, no thread"}],
            "previous_status": {"p1": {"status": "open", "note": "still"}, "p2": {"status": "addressed"}}});
        assert_eq!(super::still_open(&r), [serde_json::json!({"id": "p1", "file": "a", "line": 1, "text": "x", "note": "still"})]);
    }

    use crate::testing::TestHost;
    use serde_json::Value;

    #[tokio::test]
    async fn review_needs_code() {
        let t = TestHost::new();
        t.sql(r#"INSERT INTO issues (key, state, created_at, updated_at, ctx) VALUES ('T-1', 'CHUNKS', 1, 1, '{}');"#);
        assert!(t.host.review("T-1".into()).await.unwrap_err().starts_with("no code yet"));
    }

    #[tokio::test]
    async fn a_locked_db_does_not_stall_the_runtime() {
        let t = TestHost::new();
        t.sql("INSERT INTO issues (key, state, created_at, updated_at, ctx) VALUES ('T-1', 'CHUNKS', 1, 1, '{}')");
        let lock = t.host.open().unwrap();
        lock.execute_batch("BEGIN EXCLUSIVE").unwrap();
        let start = std::time::Instant::now();
        let timer = async {
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            start.elapsed()
        };
        let (review, elapsed) = tokio::join!(t.host.review("T-1".into()), timer);
        assert!(review.unwrap_err().contains("database is locked"));
        assert!(elapsed < std::time::Duration::from_secs(1), "{elapsed:?}");
    }

    fn git(dir: &std::path::Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git").arg("-C").arg(dir)
            .args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false"]).args(args).output().unwrap();
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    }

    /// A repo whose `feature` branch changes a.txt to `change` after `base`; its ctx.
    fn repo_with_branch(t: &TestHost, change: &str) -> String {
        let repo = t.dir.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        std::fs::write(repo.join("a.txt"), "one\n").unwrap();
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-qm", "base"]);
        let base = git(&repo, &["rev-parse", "HEAD"]);
        git(&repo, &["checkout", "-qb", "feature"]);
        std::fs::write(repo.join("a.txt"), change).unwrap();
        git(&repo, &["commit", "-qam", "change"]);
        std::fs::write(dat_core::git::pin_path(&repo), repo.join(".git").as_os_str().as_encoded_bytes()).unwrap();
        serde_json::json!({"worktree": repo, "base_sha": base, "branch": "feature", "repo": "app", "pr_body": "body"}).to_string()
    }

    #[tokio::test]
    async fn review_shows_the_branch_diff() {
        let t = TestHost::new();
        t.fake_dat(r#"echo '{"repos":[{"name":"app","vcs":"github"}]}'"#);
        let ctx = repo_with_branch(&t, "two\n");
        t.host.open().unwrap().execute("INSERT INTO issues (key, state, created_at, updated_at, ctx) VALUES ('T-1', 'CHUNKS', 1, 1, ?1)", [&ctx]).unwrap();
        let r = t.host.review("T-1".into()).await.unwrap();
        assert!(r.diff.contains("-one\n+two\n"), "{}", r.diff);
        assert_eq!((r.branch.as_deref(), r.provider.as_deref(), r.pr_body.as_deref(), r.pr_review), (Some("feature"), Some("github"), Some("body"), false));
        assert_eq!((r.scope.as_str(), r.checkpoint.as_deref()), ("worktree", None));
        assert_eq!(r.head, None);
        let json = serde_json::to_value(&r).unwrap();
        assert!(json.get("repo").is_none() && json.get("peers").is_none(), "a single-repo review's JSON is as before: {json}");
    }

    /// ADR 0018: an issue run's review carries its trace, each gate's latest result per repo, and
    /// the evidence it lacks as missing lines.
    #[tokio::test]
    async fn review_carries_the_trace_and_the_latest_gate_results() {
        let t = TestHost::new();
        t.fake_dat(r#"echo '{}'"#);
        let mut ctx: Value = serde_json::from_str(&repo_with_branch(&t, "two\n")).unwrap();
        ctx["trace"] = serde_json::json!({"chunks": [{"chunk": "1", "criteria": ["c"], "tests": [], "hunks": ["a.txt:1"]}], "untraced": ["a.txt:1"]});
        t.host.open().unwrap().execute("INSERT INTO issues (key, state, created_at, updated_at, ctx) VALUES ('T-1', 'LOCAL_REVIEW', 1, 1, ?1)", [ctx.to_string()]).unwrap();
        t.sql(r#"INSERT INTO events (ts, team_id, kind, json) VALUES (1, 'T-1', 'gate', '{"name":"test","ok":false}'),
            (2, 'T-1', 'gate', '{"name":"test","ok":true}'), (3, 'T-1', 'gate', '{"name":"lint","ok":true,"repo":"web"}'),
            (4, 'T-2', 'gate', '{"name":"test","ok":false}')"#);
        let r = t.host.review("T-1".into()).await.unwrap();
        assert_eq!(r.trace.unwrap()["untraced"][0], "a.txt:1");
        assert_eq!(r.evidence, [serde_json::json!({"repo": "app", "name": "test", "ok": true, "ts": 2}),
            serde_json::json!({"repo": "web", "name": "lint", "ok": true, "ts": 3})]);
        assert!(r.evidence_missing.iter().any(|m| m == "mutation testing: not available"), "{:?}", r.evidence_missing);
    }

    #[tokio::test]
    async fn review_tells_the_head_it_shows() {
        let t = TestHost::new();
        t.fake_dat(r#"echo '{}'"#);
        let mut ctx: Value = serde_json::from_str(&repo_with_branch(&t, "two\n")).unwrap();
        ctx["review"] = serde_json::json!({"head": "h1", "findings": []});
        t.host.open().unwrap().execute("INSERT INTO issues (key, state, created_at, updated_at, ctx) VALUES ('R-1', 'MY_REVIEW', 1, 1, ?1)", [ctx.to_string()]).unwrap();
        assert_eq!(t.host.review("R-1".into()).await.unwrap().head.as_deref(), Some("h1"));
    }

    #[tokio::test]
    async fn after_a_push_review_shows_only_what_came_since() {
        let t = TestHost::new();
        t.fake_dat(r#"echo '{}'"#);
        let mut ctx: Value = serde_json::from_str(&repo_with_branch(&t, "two\n")).unwrap();
        let repo = t.dir.path().join("repo");
        let pushed = git(&repo, &["rev-parse", "HEAD"]);
        std::fs::write(repo.join("a.txt"), "three\n").unwrap();
        git(&repo, &["commit", "-qam", "after push"]);
        ctx["pushed_sha"] = pushed.clone().into();
        ctx["self_review"] = serde_json::json!({"findings": [{"body": "check this"}]});
        t.host.open().unwrap().execute("INSERT INTO issues (key, state, created_at, updated_at, ctx) VALUES ('T-1', 'CHUNKS', 1, 1, ?1)", [ctx.to_string()]).unwrap();
        let r = t.host.review("T-1".into()).await.unwrap();
        assert!(r.diff.contains("-two\n+three\n") && !r.diff.contains("-one"), "{}", r.diff);
        assert_eq!((r.base.as_str(), r.incremental), (pushed.as_str(), true));
        assert_eq!(r.drafts, [serde_json::json!({"body": "check this"})]);
    }

    #[tokio::test]
    async fn a_huge_diff_is_refused() {
        let t = TestHost::new();
        t.fake_dat(r#"echo '{}'"#);
        let ctx = repo_with_branch(&t, &"x".repeat(17 << 20));
        t.host.open().unwrap().execute("INSERT INTO issues (key, state, created_at, updated_at, ctx) VALUES ('T-1', 'CHUNKS', 1, 1, ?1)", [&ctx]).unwrap();
        let e = t.host.review("T-1".into()).await.unwrap_err();
        assert_eq!(e, "diff is too large to review in the app (more than 16777216 bytes)");
    }

    #[tokio::test]
    async fn a_worker_run_shows_its_last_checkpoint_from_this_machine() {
        let t = TestHost::new();
        t.fake_dat(r#"echo '{}'"#);
        let mut ctx: Value = serde_json::from_str(&repo_with_branch(&t, "two\n")).unwrap();
        let repo = t.dir.path().join("repo");
        ctx["source"] = repo.display().to_string().into();
        ctx["worker"] = "tower".into();
        ctx["worktree"] = "/on/the/worker/T-2".into();
        ctx["synced_sha"] = git(&repo, &["rev-parse", "feature"]).into();
        t.host.open().unwrap().execute("INSERT INTO issues (key, state, created_at, updated_at, ctx) VALUES ('T-2', 'CHUNKS', 1, 1, ?1)", [ctx.to_string()]).unwrap();
        let r = t.host.review("T-2".into()).await.unwrap();
        assert!(r.diff.contains("-one\n+two\n"), "{}", r.diff);
        assert_eq!((r.scope.as_str(), r.checkpoint.as_deref()), ("checkpoint", ctx["synced_sha"].as_str()));
        ctx["synced_sha"] = Value::Null;
        t.host.open().unwrap().execute("UPDATE issues SET ctx=?1 WHERE key='T-2'", [ctx.to_string()]).unwrap();
        assert!(t.host.review("T-2".into()).await.unwrap_err().starts_with("no code yet"));
    }

    #[tokio::test]
    async fn review_lists_writable_peer_diffs() {
        let t = TestHost::new();
        t.fake_dat(r#"echo '{}'"#);
        let mut ctx: Value = serde_json::from_str(&repo_with_branch(&t, "two\n")).unwrap();
        // The peer is a second repo whose `feature` branch changes b.txt.
        let peer = t.dir.path().join("peer");
        std::fs::create_dir_all(&peer).unwrap();
        git(&peer, &["init", "-q", "-b", "main"]);
        std::fs::write(peer.join("b.txt"), "x\n").unwrap();
        git(&peer, &["add", "."]);
        git(&peer, &["commit", "-qm", "base"]);
        let base = git(&peer, &["rev-parse", "HEAD"]);
        git(&peer, &["checkout", "-qb", "feature"]);
        std::fs::write(peer.join("b.txt"), "y\n").unwrap();
        git(&peer, &["commit", "-qam", "change"]);
        std::fs::write(dat_core::git::pin_path(&peer), peer.join(".git").as_os_str().as_encoded_bytes()).unwrap();
        let state = |wt: &std::path::Path, merged: bool| serde_json::json!({"worktree": wt, "base_sha": base, "branch": "feature", "pr": {"url": "http://pr/9"}, "merged": merged});
        ctx["peers"] = serde_json::json!([
            {"repo": "lib", "ref": "main", "state": state(&peer, false)},
            {"repo": "frozen", "ref": "main", "state": state(&peer, true)},
            {"repo": "ro", "ref": "main"},
        ]);
        t.host.open().unwrap().execute("INSERT INTO issues (key, state, created_at, updated_at, ctx) VALUES ('T-1', 'CHUNKS', 1, 1, ?1)", [ctx.to_string()]).unwrap();
        let r = t.host.review("T-1".into()).await.unwrap();
        assert!(r.diff.contains("-one\n+two\n"), "{}", r.diff);
        assert_eq!(r.repo.as_deref(), Some("app"));
        assert_eq!(r.peers.len(), 1, "{:?}", r.peers);
        let p = &r.peers[0];
        assert!(p.diff.contains("-x\n+y\n") && !p.diff.contains("one"), "{}", p.diff);
        assert_eq!((p.repo.as_str(), p.base.as_str(), p.branch.as_deref(), p.pr_url.as_deref(), p.since.as_deref()),
            ("lib", base.as_str(), Some("feature"), Some("http://pr/9"), None));
    }

    #[tokio::test]
    async fn a_peer_with_no_diff_does_not_fail_the_review() {
        let t = TestHost::new();
        t.fake_dat(r#"echo '{}'"#);
        let mut ctx: Value = serde_json::from_str(&repo_with_branch(&t, "two\n")).unwrap();
        ctx["peers"] = serde_json::json!([{"repo": "lib", "ref": "main", "state": {"branch": "feature"}}]);
        t.host.open().unwrap().execute("INSERT INTO issues (key, state, created_at, updated_at, ctx) VALUES ('T-1', 'CHUNKS', 1, 1, ?1)", [ctx.to_string()]).unwrap();
        let r = t.host.review("T-1".into()).await.unwrap();
        assert!(r.diff.contains("-one\n+two\n"), "{}", r.diff);
        assert_eq!((r.peers[0].repo.as_str(), r.peers[0].diff.as_str()), ("lib", ""));
        assert!(r.peers[0].error.as_deref().unwrap().starts_with("no code yet"), "{:?}", r.peers[0].error);
    }

    #[tokio::test]
    async fn a_single_repo_review_has_no_peers_key() {
        let t = TestHost::new();
        t.fake_dat(r#"echo '{}'"#);
        let ctx = repo_with_branch(&t, "two\n");
        t.host.open().unwrap().execute("INSERT INTO issues (key, state, created_at, updated_at, ctx) VALUES ('T-1', 'CHUNKS', 1, 1, ?1)", [&ctx]).unwrap();
        let j = serde_json::to_value(t.host.review("T-1".into()).await.unwrap()).unwrap();
        assert!(j.get("peers").is_none(), "{j}");
    }

    #[tokio::test]
    async fn a_pr_review_shows_the_pinned_pass_without_a_checkout_here() {
        let t = TestHost::new();
        t.fake_dat(r#"echo '{}'"#);
        let ctx0: Value = serde_json::from_str(&repo_with_branch(&t, "two\n")).unwrap();
        let repo = t.dir.path().join("repo");
        let head = git(&repo, &["rev-parse", "feature"]);
        let mut ctx = serde_json::json!({"source": repo, "worker": "tower", "worktree": "/on/the/worker/R-1", "repo": "app",
            "review": {"head": head, "merge_base": ctx0["base_sha"], "since": null, "findings": [{"id": "r1-1"}]}});
        t.host.open().unwrap().execute("INSERT INTO issues (key, state, created_at, updated_at, ctx) VALUES ('R-1', 'MY_REVIEW', 1, 1, ?1)", [ctx.to_string()]).unwrap();
        let r = t.host.review("R-1".into()).await.unwrap();
        assert!(r.diff.contains("-one\n+two\n"));
        assert_eq!((r.scope.as_str(), r.base.as_str(), r.since.as_deref(), r.pr_review), ("pr", ctx0["base_sha"].as_str().unwrap(), None, true));
        assert_eq!(r.drafts, [serde_json::json!({"id": "r1-1"})]);
        assert_eq!(r.head.as_deref(), Some(head.as_str()), "the submission names the head shown");
        // An incremental pass still shows the full PR diff, and says where the team's pass began.
        ctx["review"]["since"] = ctx0["base_sha"].clone();
        t.host.open().unwrap().execute("UPDATE issues SET ctx=?1 WHERE key='R-1'", [ctx.to_string()]).unwrap();
        let r = t.host.review("R-1".into()).await.unwrap();
        assert!(r.diff.contains("-one\n+two\n"));
        assert_eq!(r.since.as_deref(), ctx0["base_sha"].as_str());
        // The first pass is still being fetched: no pinned head yet.
        ctx["review"]["head"] = "".into();
        t.host.open().unwrap().execute("UPDATE issues SET ctx=?1 WHERE key='R-1'", [ctx.to_string()]).unwrap();
        assert_eq!(t.host.review("R-1".into()).await.unwrap_err(), "no code yet: the first review pass is being prepared");
    }
}
