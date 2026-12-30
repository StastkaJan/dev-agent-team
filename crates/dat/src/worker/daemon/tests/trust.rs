use super::*;

#[tokio::test]
async fn own_worktree_accepts_a_peer_worktree_of_its_key() {
    let tmp = tempfile::tempdir().unwrap();
    let d = up(tmp.path()).await;
    let d = &d.daemon;
    let peer = |repo: &str, key: &str| tmp.path().join("data/worktrees/peers").join(repo).join(key);
    std::fs::create_dir_all(peer("pr", "K-1")).unwrap();
    assert_eq!(d.own_worktree(&peer("pr", "K-1"), Some("K-1"), "c").await.unwrap(), "K-1");
    let refused = |r: Result<String>| r.unwrap_err().to_string();
    // Another run's key, a name that isn't a repo, a path that climbs, a peer collection that isn't `peers`.
    assert!(refused(d.own_worktree(&peer("pr", "K-1"), Some("K-2"), "c").await).contains("is not the worktree of K-2"));
    std::fs::create_dir_all(peer("Bad Name", "K-1")).unwrap();
    assert!(refused(d.own_worktree(&peer("Bad Name", "K-1"), None, "c").await).contains("not a worktree"));
    std::fs::create_dir_all(tmp.path().join("data/worktrees/x")).unwrap();
    let up = tmp.path().join("data/worktrees/peers/../x");
    assert!(refused(d.own_worktree(&up, None, "c").await).contains("not a worktree"));
    std::fs::create_dir_all(tmp.path().join("data/other/pr/K-1")).unwrap();
    assert!(refused(d.own_worktree(&tmp.path().join("data/other/pr/K-1"), None, "c").await).contains("not a worktree"));
    // A symlink in the leaf or in the repo directory is no worktree.
    std::os::unix::fs::symlink("/etc", peer("pr", "K-3")).unwrap();
    assert!(refused(d.own_worktree(&peer("pr", "K-3"), None, "c").await).contains("not a worktree"));
    let outside = tmp.path().join("outside/K-4");
    std::fs::create_dir_all(&outside).unwrap();
    std::os::unix::fs::symlink(tmp.path().join("outside"), tmp.path().join("data/worktrees/peers/linked")).unwrap();
    assert!(refused(d.own_worktree(&peer("linked", "K-4"), None, "c").await).contains("not a worktree"));
    // Another laptop's run stays theirs.
    assert!(d.own_worktree(&peer("pr", "K-1"), Some("K-1"), "other").await.is_err());
}

/// A gate that names peers runs on a worker when their worktrees are the run's own.
#[tokio::test]
async fn a_peered_gate_runs_on_a_worker() {
    let tmp = tempfile::tempdir().unwrap();
    let _d = up(tmp.path()).await;
    let mut c = Client::hello(&socket_path(tmp.path())).await;
    let mut gate = gate_args(tmp.path(), "K-1", "K-1", "vcs: local");
    let wt = tmp.path().join("data/worktrees/peers/pr/K-1");
    std::fs::create_dir_all(&wt).unwrap();
    let peer = |wt: &Path, repo: Value| json!({"repo_name": "pr", "repo": repo, "wt": wt});
    gate["spec"]["peers"] = json!([peer(&wt, json!({"vcs": "local"}))]);
    assert!(c.run("g1", "gate", gate.clone()).await.is_ok());
    gate["spec"]["peers"] = json!([peer(Path::new("/etc"), json!({"vcs": "local"}))]);
    assert!(c.run("g2", "gate", gate.clone()).await.unwrap_err().contains("is not a worktree of this worker"));
    // The primary worktree isn't the run's peer worktree.
    gate["spec"]["peers"] = json!([peer(&tmp.path().join("data/worktrees/K-1"), json!({"vcs": "local"}))]);
    assert!(c.run("g3", "gate", gate.clone()).await.unwrap_err().contains("another repository's"));
    gate["spec"]["peers"] = json!([peer(&wt, json!({"vcs": "local", "commands": {"setup_host": "npm ci"}}))]);
    assert!(c.run("g4", "gate", gate.clone()).await.unwrap_err().contains("setup_host"));
    let files = json!({"vcs": "local", "stack": {"compose": "c.yml", "files": ["secrets/*"]}});
    // Patterns without a shipped manifest (and a manifest without patterns) are refused;
    // the stack's `files:` and the shipped files come together.
    gate["spec"]["peers"] = json!([peer(&wt, files.clone())]);
    let e = c.run("g5", "gate", gate.clone()).await.unwrap_err();
    assert!(e.contains("peer pr: stack `files:` must come with the files the laptop shipped"), "{e}");
    let mut shipped = peer(&wt, files);
    shipped["files"] = json!([{"rel": "secrets/a", "size": 1, "mode": 420}]);
    gate["spec"]["peers"] = json!([shipped.clone()]);
    let e = c.run("g6", "gate", gate.clone()).await.unwrap_err();
    assert!(!e.contains("must come with"), "a shipped manifest passes the check: {e}");
    shipped["repo"] = json!({"vcs": "local"});
    gate["spec"]["peers"] = json!([shipped]);
    assert!(c.run("g7", "gate", gate.clone()).await.unwrap_err().contains("must come with"));
    let mut bad = peer(&wt, json!({"vcs": "local"}));
    bad["sha"] = json!("not-a-sha");
    gate["spec"]["peers"] = json!([bad]);
    assert!(c.run("g8", "gate", gate).await.is_err());
}

#[tokio::test]
async fn tokens_never_reach_the_op_dir_or_the_laptop() {
    let tmp = tempfile::tempdir().unwrap();
    let _d = up(tmp.path()).await;
    let mut c = Client::hello(&socket_path(tmp.path())).await;
    let mut job = fake_job(&["x"], 0);
    job.input["print_env"] = json!(true);
    c.send(&start("a4", "agent_job", serde_json::to_value(job).unwrap())).await;
    c.send(&Msg::Follow { id: "a4".into(), from_seq: 0 }).await;
    let (events, _) = c.follow_to_end("a4").await;
    assert_eq!(events[0].1, json!({"line": "CLAUDE_CODE_OAUTH_TOKEN=<redacted>"}));
    let dir = tmp.path().join("data/worker/ops/a4");
    for f in std::fs::read_dir(&dir).unwrap().flatten() {
        let text = std::fs::read_to_string(f.path()).unwrap();
        assert!(!text.contains("sekrit-token"), "{} holds the token", f.path().display());
    }
}

#[tokio::test]
async fn the_worker_guards_its_own_trust_boundary() {
    let tmp = tempfile::tempdir().unwrap();
    let d = up(tmp.path()).await;
    let wt = tmp.path().join("data/worktrees/K-1");
    std::fs::create_dir_all(&wt).unwrap();
    let mut c = Client::hello(&socket_path(tmp.path())).await;
    let err = |r: Result<Value, String>| r.unwrap_err();
    assert_eq!(err(c.run("b1", "bogus", json!({})).await), "unknown op bogus");
    if !crate::worker::e2e::hooks() {
        assert_eq!(err(c.run("b1e", "e2e_sleep", json!({"secs": 1})).await), "unknown op e2e_sleep", "only a harness build has it");
    }
    assert!(err(c.run("b2", "git", json!({"wt": "/etc", "op": "head"})).await).contains("is not a worktree of this worker"));
    assert!(err(c.run("b3", "git", json!({"wt": wt, "op": {"diff": {"base": "--output=/tmp/x", "stat": false}}})).await).contains("not a commit id"));
    assert!(err(c.run("b3c", "git", json!({"wt": wt, "op": {"changed_files": {"base": "--output=/tmp/x"}}})).await).contains("not a commit id"));
    assert!(err(c.run("b4", "prepare_worktree", json!({"key": "K-1", "repo_name": "calc", "branch": "-x", "start": "a".repeat(40)})).await).contains("branch"));
    assert!(err(c.run("b5", "restart", json!({"wt": wt, "branch": "dat-K-1", "base": "main"})).await).contains("not a commit id"));
    let repo: crate::profile::Repo = serde_yaml::from_str("vcs: local\ncommands: {setup_host: npm ci}").unwrap();
    let gate = json!({"spec": {"key": "K-1", "repo_name": "web", "repo": repo, "wt": wt, "base_sha": null, "managed": true}, "kind": "setup"});
    assert!(err(c.run("b6", "gate", gate).await).contains("setup_host"));
    let peer = json!({"repo_name": "pr", "repo": {"vcs": "local"}, "wt": "/etc"});
    let gate = json!({"spec": {"key": "K-1", "repo_name": "web", "repo": {"vcs": "local"}, "wt": wt, "base_sha": null, "managed": true, "peers": [peer]}, "kind": "setup"});
    assert!(err(c.run("b6p", "gate", gate).await).contains("is not a worktree of this worker"));
    let mut job = fake_job(&["x"], 0);
    job.refs = vec![("ui".into(), "/src/ui.git".into())];
    assert!(err(c.run("b7", "agent_job", serde_json::to_value(&job).unwrap()).await).contains("/refs"));
    let mut job = fake_job(&["x"], 0);
    job.worktree = Some(wt.clone());
    job.agent.workspace.readonly = vec!["../../etc".into()];
    assert!(err(c.run("b8", "agent_job", serde_json::to_value(&job).unwrap()).await).contains("without `..`"));
    let mut job = fake_job(&["x"], 0);
    job.id = "../../escape".into();
    assert!(err(c.run("b9", "agent_job", serde_json::to_value(&job).unwrap()).await).contains("invalid box key"));
    let mut job = fake_job(&["x"], 0);
    job.proxy_key = "../allow".into();
    c.run("b10", "agent_job", serde_json::to_value(&job).unwrap()).await.unwrap();
    let pk = d.daemon.ops.meta("b10").unwrap().proxy_key.unwrap();
    assert!(crate::stack::valid_key(&pk) && pk != "../allow", "the laptop's proxy key is ignored: {pk}");
    assert!(!tmp.path().join("escape").exists(), "a job id must not create directories outside data/jobs");
}

/// A job's box shell runs gate commands in the run's box: its gate inputs are checked as a
/// gate's are, it must be the job's own worktree and workspace, and only a role the
/// laptop would give one (Bash, egress, a workspace, an `agent_shell` repo) gets it.
#[tokio::test]
async fn shell_jobs_are_checked_like_gates() {
    use crate::worker::testing::shell_job;
    let tmp = tempfile::tempdir().unwrap();
    let _d = up(tmp.path()).await;
    let wt = tmp.path().join("data/worktrees/K-1");
    std::fs::create_dir_all(&wt).unwrap();
    std::fs::create_dir_all(tmp.path().join("data/worktrees/K-2")).unwrap();
    let mut c = Client::hello(&socket_path(tmp.path())).await;
    let mut n = 0;
    let mut run = async |job: &JobSpec| {
        n += 1;
        c.run(&format!("s{n}"), "agent_job", serde_json::to_value(job).unwrap()).await
    };
    fn shell(job: &mut JobSpec) -> &mut crate::boxshell::ShellSpec {
        job.shell.as_mut().unwrap()
    }
    let ok = run(&shell_job(&wt, vec![])).await.unwrap();
    assert_eq!(ok["output"]["status"], "done");
    let mut job = shell_job(&wt, vec![]);
    shell(&mut job).gate.repo.stack = None;
    shell(&mut job).gate.repo.commands.typecheck = Some("yarn ts-check".into());
    assert_eq!(run(&job).await.unwrap()["output"]["status"], "done");

    let mut job = shell_job(&wt, vec![]);
    shell(&mut job).gate.wt = tmp.path().join("data/worktrees/K-2");
    let e = run(&job).await.unwrap_err();
    assert!(e.contains("the job's worktree"), "{e}");
    // A gate target names the primary or a peer; the job's worktree is the target's.
    let peer_wt = tmp.path().join("data/worktrees/peers/pr/K-1");
    std::fs::create_dir_all(&peer_wt).unwrap();
    let mut job = shell_job(&wt, vec![]);
    let peer = crate::stack::PeerTarget { repo_name: "pr".into(), repo: shell(&mut job).gate.repo.clone(), wt: peer_wt.clone(), files: vec![], sha: None };
    shell(&mut job).gate.peers = vec![peer];
    shell(&mut job).gate.target = Some("pr".into());
    let e = run(&job).await.unwrap_err();
    assert!(e.contains("the job's worktree"), "the job still sits in the primary's: {e}");
    job.worktree = Some(peer_wt);
    assert_eq!(run(&job).await.unwrap()["output"]["status"], "done");
    // The target's `agent_shell` decides, not the primary's: a peer chunk of a primary
    // without one still gets its shell, and a peer without one doesn't.
    shell(&mut job).gate.repo.stack.as_mut().unwrap().agent_shell = false;
    assert_eq!(run(&job).await.unwrap()["output"]["status"], "done");
    shell(&mut job).gate.repo.stack.as_mut().unwrap().agent_shell = true;
    shell(&mut job).gate.peers[0].repo.stack.as_mut().unwrap().agent_shell = false;
    assert!(run(&job).await.unwrap_err().contains("agent_shell"));
    shell(&mut job).gate.peers[0].repo.stack.as_mut().unwrap().agent_shell = true;
    shell(&mut job).gate.target = Some("nope".into());
    job.worktree = Some(wt.clone());
    let e = run(&job).await.unwrap_err();
    assert!(e.contains("not a peer of this run"), "{e}");
    let mut job = shell_job(&wt, vec![]);
    shell(&mut job).gate.key = "K-2".into();
    let e = run(&job).await.unwrap_err();
    assert!(e.contains("is not the worktree of K-2"), "{e}");
    let mut job = shell_job(&wt, vec![]);
    job.worktree = None;
    assert!(run(&job).await.unwrap_err().contains("the job's worktree"));
    let mut job = shell_job(&wt, vec![]);
    shell(&mut job).readonly = vec![];
    assert!(run(&job).await.unwrap_err().contains("workspace"));
    let mut job = shell_job(&wt, vec![]);
    shell(&mut job).whole_ro = true;
    assert!(run(&job).await.unwrap_err().contains("workspace"));
    let mut job = shell_job(&wt, vec![]);
    job.agent.egress.clear();
    assert!(run(&job).await.unwrap_err().contains("egress"));
    let mut job = shell_job(&wt, vec![]);
    job.agent.tools = vec!["Read".into()];
    assert!(run(&job).await.unwrap_err().contains("Bash"));
    let mut job = shell_job(&wt, vec![]);
    shell(&mut job).gate.repo.stack.as_mut().unwrap().agent_shell = false;
    assert!(run(&job).await.unwrap_err().contains("agent_shell"));
    let mut job = shell_job(&wt, vec![]);
    shell(&mut job).gate.repo.commands.setup_host = Some("npm ci".into());
    assert!(run(&job).await.unwrap_err().contains("setup_host"));
    // `files:` come with what the laptop shipped, as for a gate.
    let mut job = shell_job(&wt, vec![]);
    shell(&mut job).gate.repo.stack.as_mut().unwrap().files = vec![serde_yaml::from_str(".env.local").unwrap()];
    assert!(run(&job).await.unwrap_err().contains("shipped"));
}

/// Glob layouts spec §5.4: the shell spec's typed paths must be the job's own: a glob is
/// not the directory of the same name, and only sits where a glob may.
#[tokio::test]
async fn glob_shell_specs_must_match_the_job() {
    use crate::config::{Workspace, WsPath};
    use crate::worker::testing::shell_job;
    let tmp = tempfile::tempdir().unwrap();
    let _d = up(tmp.path()).await;
    let wt = tmp.path().join("data/worktrees/K-1");
    std::fs::create_dir_all(&wt).unwrap();
    let mut c = Client::hello(&socket_path(tmp.path())).await;
    let mut n = 0;
    let mut run = async |job: &JobSpec| {
        n += 1;
        c.run(&format!("g{n}"), "agent_job", serde_json::to_value(job).unwrap()).await
    };
    let g = || WsPath::Glob("**/*_test.go".into());
    let job = |ws: Workspace, readonly: Vec<WsPath>, whole_ro: bool, writable: Vec<WsPath>| {
        let mut j = shell_job(&wt, vec![]);
        j.agent.workspace = ws;
        let s = j.shell.as_mut().unwrap();
        (s.readonly, s.whole_ro, s.writable) = (readonly, whole_ro, writable);
        j
    };
    let implementer = || Workspace { mode: "rw".into(), readonly: vec![g()], writable: vec![] };
    let author = || Workspace { mode: "ro".into(), readonly: vec![], writable: vec![g()] };
    assert_eq!(run(&job(implementer(), vec![g()], false, vec![])).await.unwrap()["output"]["status"], "done");
    assert_eq!(run(&job(author(), vec![], true, vec![g()])).await.unwrap()["output"]["status"], "done");
    let e = run(&job(implementer(), vec!["**/*_test.go".into()], false, vec![])).await.unwrap_err();
    assert!(e.contains("workspace"), "a glob is not a directory of that name: {e}");
    let e = run(&job(author(), vec![], true, vec!["**/*_test.go".into()])).await.unwrap_err();
    assert!(e.contains("workspace"), "{e}");
    let e = run(&job(implementer(), vec![], false, vec![])).await.unwrap_err();
    assert!(e.contains("workspace"), "{e}");
    // Matching, but a glob where none may be: refused before any guard runs.
    let odd = Workspace { mode: "rw".into(), readonly: vec![WsPath::AllBut("**/*_test.go".into())], writable: vec![] };
    let e = run(&job(odd.clone(), odd.readonly.clone(), false, vec![])).await.unwrap_err();
    assert!(e.contains("glob may only"), "{e}");
}

#[tokio::test]
async fn reaping_spares_the_boxes_of_other_laptops() {
    let tmp = tempfile::tempdir().unwrap();
    let _d = up(tmp.path()).await;
    let sock = socket_path(tmp.path());
    let gate = |key: &str| gate_args(tmp.path(), key, key, "vcs: local");
    let (mut a, mut b) = (Client::hello_as(&sock, "laptop-a").await, Client::hello_as(&sock, "laptop-b").await);
    a.run("g1", "gate", gate("K-A")).await.unwrap();
    b.run("g2", "gate", gate("K-B")).await.unwrap();
    let reaped = a.run("r1", "reap", json!({"keep": ["K-X"]})).await.unwrap();
    assert_eq!(reaped["removed"], json!(["K-B", "K-X"]), "laptop-a's reap keeps laptop-b's box");
}

#[tokio::test]
async fn only_a_real_worktree_dir_is_a_worktree() {
    let tmp = tempfile::tempdir().unwrap();
    let _d = up(tmp.path()).await;
    let wts = tmp.path().join("data/worktrees");
    let wt = wts.join("K-1");
    std::fs::create_dir_all(wt.join("sub")).unwrap();
    std::os::unix::fs::symlink("/", wt.join("evil")).unwrap();
    let elsewhere = tmp.path().join("elsewhere");
    std::fs::create_dir_all(&elsewhere).unwrap();
    std::os::unix::fs::symlink(&elsewhere, wts.join("L-1")).unwrap();
    let mut c = Client::hello(&socket_path(tmp.path())).await;
    let head = |p: &Path| json!({"wt": p, "op": "head"});
    assert_eq!(c.run("w0", "git", head(&wt)).await.unwrap(), json!({"text": "f00d"}), "the worktree itself is fine");
    for (i, p) in [wt.join("evil"), wt.join("sub"), wts.clone(), wts.join("L-1"), wts.join("K-9"), wts.join("K-1/../K-1")].iter().enumerate() {
        let e = c.run(&format!("w{}", i + 1), "git", head(p)).await.unwrap_err();
        assert!(e.contains("is not a worktree of this worker"), "{}: {e}", p.display());
    }
    // A symlink inside a worktree must not reach a box either.
    let mut g = gate_args(tmp.path(), "K-1", "K-1", "vcs: local");
    g["spec"]["wt"] = json!(wt.join("evil"));
    assert!(c.run("w10", "gate", g).await.unwrap_err().contains("is not a worktree of this worker"));
    let e = c.run("w11", "gate", gate_args(tmp.path(), "K-2", "K-1", "vcs: local")).await.unwrap_err();
    assert!(e.contains("is not the worktree of K-2"), "{e}");
}

#[tokio::test]
async fn gate_repos_are_checked() {
    let tmp = tempfile::tempdir().unwrap();
    let _d = up(tmp.path()).await;
    let mut c = Client::hello(&socket_path(tmp.path())).await;
    let mut run = async |id: &str, yaml: &str| c.run(id, "gate", gate_args(tmp.path(), "K-1", "K-1", yaml)).await;
    let ok = run("r0", "vcs: local\nsource: /home/me/calc").await.unwrap();
    assert_eq!(ok[0]["output"], "", "the laptop's checkout path means nothing here");
    for (id, yaml, want) in [
        ("r1", "vcs: local\nstack: {dockerfile: Dockerfile, files: [.env]}", "must come with the files the laptop shipped"),
        ("r2", "vcs: local\nstack: {dockerfile: Dockerfile, preload_images: [--privileged]}", "preload image \"--privileged\" is not an image name"),
        ("r2b", "vcs: local\nstack: {dockerfile: Dockerfile, preload_images: ['redis:7']}", "is not a local image name"),
        ("r2c", "vcs: local\nstack: {dockerfile: Dockerfile, preload_images: [{image: app, context: ../up}]}", "is not a plain relative path in the repository"),
        ("r2d", "vcs: local\nstack: {dockerfile: Dockerfile, preload_images: [{image: app, context: ctx, build_args: {'A B': x}}]}", "is not a valid ARG name"),
        ("r3", "vcs: local\nstack: {dockerfile: Dockerfile, compose: c.yml, service: app}", "exactly one"),
        ("r4", "vcs: local\nimage: --privileged", "repo image \"--privileged\" is not an image name"),
        ("r5", "vcs: local\nimage: 'node -v /:/h'", "repo image \"node -v /:/h\" is not an image name"),
    ] {
        let e = run(id, yaml).await.unwrap_err();
        assert!(e.contains(want), "{id}: {e}");
    }
    drop(run);
    let mut job = fake_job(&["x"], 0);
    job.agent.image = "--privileged".into();
    assert!(c.run("r6", "agent_job", serde_json::to_value(&job).unwrap()).await.unwrap_err().contains("image"));
    let mut g = gate_args(tmp.path(), "K-1", "K-1", "vcs: local");
    g["spec"]["files"] = json!([{"rel": ".env", "size": 3, "mode": 420}]);
    assert!(c.run("r7", "gate", g).await.unwrap_err().contains("without a stack"));
}

/// Every kind of bad `files:` manifest or preload entry is refused by the daemon itself:
/// the executor never sees the spec (the fake one would send `box_up`).
#[tokio::test]
async fn gate_files_and_images_are_checked_before_the_executor() {
    use crate::worker::files::{MAX_FILES, MAX_FILE_BYTES};
    let tmp = tempfile::tempdir().unwrap();
    let _d = up(tmp.path()).await;
    let mut c = Client::hello(&socket_path(tmp.path())).await;
    let files_repo = "vcs: local\nstack: {dockerfile: Dockerfile, files: [.env]}";
    let file = |rel: &str, size: u64, mode: u32| json!({"rel": rel, "size": size, "mode": mode});
    let with = |yaml: &str, files: Value| {
        let mut g = gate_args(tmp.path(), "K-1", "K-1", yaml);
        g["spec"]["files"] = files;
        g
    };
    let many: Vec<Value> = (0..=MAX_FILES).map(|i| file(&format!("f{i}"), 1, 0o644)).collect();
    let heavy: Vec<Value> = (0..9).map(|i| file(&format!("f{i}"), MAX_FILE_BYTES, 0o644)).collect();
    let image = |entry: &str| format!("vcs: local\nstack: {{dockerfile: Dockerfile, preload_images: [{entry}]}}");
    let based = |yaml: &str| {
        let mut g = with(yaml, json!([]));
        g["spec"]["base_sha"] = json!("a".repeat(40));
        g
    };
    let path = "is not a plain relative path inside the repository";
    let context = "is not a plain relative path in the repository";
    let mode = "it must be owner-readable, within 755";
    let local = "is not a local image name";
    let cases = [
        // `files:` names
        ("n1", with(files_repo, json!([file("../x", 1, 0o644)])), path),
        ("n2", with(files_repo, json!([file("/etc/passwd", 1, 0o644)])), path),
        ("n3", with(files_repo, json!([file(".git/config", 1, 0o644)])), path),
        ("n4", with(files_repo, json!([file("a:b", 1, 0o644)])), path),
        ("n5", with(files_repo, json!([file("a", 1, 0o644), file("a/b", 1, 0o644)])), "files: \"a\" and \"a/b\" overlap"),
        // sizes and counts
        ("s1", with(files_repo, json!([file(".env", MAX_FILE_BYTES + 1, 0o644)])), "bytes; at most 1048576 per file"),
        ("s2", with(files_repo, json!(heavy)), "bytes in all; at most 8388608 per box"),
        ("s3", with(files_repo, json!(many)), "files: 201 files; at most 200 per box"),
        // modes
        ("m1", with(files_repo, json!([file(".env", 1, 0o4755)])), mode),
        ("m2", with(files_repo, json!([file(".env", 1, 0o666)])), mode),
        ("m3", with(files_repo, json!([file(".env", 1, 0)])), mode),
        // image refs
        ("i1", with(&image("--privileged"), json!([])), "preload image \"--privileged\" is not an image name"),
        ("i2", with(&image("'redis:7'"), json!([])), local),
        ("i3", with(&image("Upper"), json!([])), local),
        ("i4", with(&image("'app@sha256:ab'"), json!([])), local),
        ("i5", with(&image("{image: '-x', context: ctx}"), json!([])), "preload image \"-x\" is not an image name"),
        ("i6", with(&image("'registry.example/../x'"), json!([])), local),
        ("i7", with(&image("'a/./b'"), json!([])), local),
        // context paths
        ("c1", with(&image("{image: app, context: ../up}"), json!([])), context),
        ("c2", with(&image("{image: app, context: /etc}"), json!([])), context),
        ("c3", with(&image("{image: app, context: a/../b}"), json!([])), context),
        ("c4", with(&image("{image: app, context: 'a:b'}"), json!([])), context),
        // a built entry needs the run's base commit; a plain one doesn't
        ("b1", with(&image("{image: app, context: ctx}"), json!([])), "preload image app is built at the run's base commit, and this gate names no base commit"),
        ("b2", based(&image("{image: app, context: '../x'}")), context),
        // `setup_host`, even with a valid shipment
        ("h1", with("vcs: local\ncommands: {setup_host: npm ci}\nstack: {dockerfile: Dockerfile, files: [.env]}",
            json!([file(".env", 1, 0o644)])), "`setup_host` runs with the laptop's credentials; not on a worker"),
        // files without their shipment, and a shipment without its stack
        ("x1", with(files_repo, json!([])), "must come with the files the laptop shipped"),
        ("x2", with("vcs: local", json!([file(".env", 1, 0o644)])), "`files:` were shipped for a repository without a stack"),
    ];
    for (id, args, want) in cases {
        c.send(&start(id, "gate", args)).await;
        c.send(&Msg::Follow { id: id.into(), from_seq: 0 }).await;
        let (events, r) = c.follow_to_end(id).await;
        let e = r.expect_err(id);
        assert!(e.contains(want), "{id}: {e}");
        assert!(events.is_empty(), "{id}: the executor saw the spec: {events:?}");
    }
    // The same gate with a good manifest and good entries reaches the executor.
    let good = "vcs: local\nstack: {dockerfile: Dockerfile, files: [.env], \
        preload_images: [atlas-app, {image: atlas-assets, context: _docker/assets, build_args: {DOCKER_UID: '1000'}}]}";
    let mut g = with(good, json!([file(".env", 1, 0o640)]));
    g["spec"]["base_sha"] = json!("a".repeat(40));
    c.send(&start("ok", "gate", g)).await;
    c.send(&Msg::Follow { id: "ok".into(), from_seq: 0 }).await;
    let (events, r) = c.follow_to_end("ok").await;
    assert!(r.unwrap()[0]["ok"].as_bool().unwrap());
    assert!(!events.is_empty(), "the executor ran it");
    // Plain entries only: no base commit needed.
    c.send(&start("ok2", "gate", with(&image("atlas-app"), json!([])))).await;
    c.send(&Msg::Follow { id: "ok2".into(), from_seq: 0 }).await;
    let (events, r) = c.follow_to_end("ok2").await;
    assert!(r.unwrap()[0]["ok"].as_bool().unwrap());
    assert!(!events.is_empty(), "the executor ran it");
}

#[tokio::test]
async fn one_laptop_cannot_touch_another_laptops_boxes() {
    let tmp = tempfile::tempdir().unwrap();
    let _d = up(tmp.path()).await;
    let sock = socket_path(tmp.path());
    let (mut a, mut b) = (Client::hello_as(&sock, "laptop-a").await, Client::hello_as(&sock, "laptop-b").await);
    let owner = tmp.path().join("data/worker/owners/K-A");
    a.run("o1", "gate", gate_args(tmp.path(), "K-A", "K-A", "vcs: local")).await.unwrap();
    let theirs = |r: Result<Value, String>| assert!(r.unwrap_err().contains("K-A belongs to another laptop"));
    theirs(b.run("o2", "gate", gate_args(tmp.path(), "K-A", "K-A", "vcs: local")).await);
    for (i, op) in ["teardown", "forget", "sweep"].iter().enumerate() {
        theirs(b.run(&format!("o3{i}"), op, json!({"key": "K-A"})).await);
    }
    theirs(b.run("o4", "prepare_worktree", json!({"key": "K-A", "repo_name": "calc", "branch": "dat-K-A", "start": "a".repeat(40)})).await);
    let wt = tmp.path().join("data/worktrees/K-A");
    theirs(b.run("o5", "git", json!({"wt": wt, "op": "head"})).await);
    theirs(b.run("o6", "restart", json!({"wt": wt, "branch": "dat-K-A", "base": "a".repeat(40)})).await);
    let mut job = fake_job(&["x"], 0);
    job.worktree = Some(wt.clone());
    theirs(b.run("o7", "agent_job", serde_json::to_value(&job).unwrap()).await);
    assert_eq!(std::fs::read_to_string(&owner).unwrap(), "laptop-a");
    a.run("o8", "git", json!({"wt": wt, "op": "head"})).await.unwrap();
    a.run("o9", "teardown", json!({"key": "K-A"})).await.unwrap();
    assert_eq!(std::fs::read_to_string(&owner).unwrap(), "laptop-a", "teardown keeps the claim: the worktree is still there");
    theirs(b.run("o9b", "gate", gate_args(tmp.path(), "K-A", "K-A", "vcs: local")).await);
    a.run("o9c", "forget", json!({"key": "K-A"})).await.unwrap();
    assert!(!owner.exists(), "the owner's forget frees the key");
    b.run("o10", "prepare_worktree", json!({"key": "K-A", "repo_name": "calc", "branch": "dat-K-A", "start": "a".repeat(40)})).await.unwrap();
    assert_eq!(std::fs::read_to_string(&owner).unwrap(), "laptop-b", "a new run claims it");
}

#[tokio::test]
async fn results_and_errors_never_hold_the_token() {
    let tmp = tempfile::tempdir().unwrap();
    let _d = up(tmp.path()).await;
    let mut c = Client::hello(&socket_path(tmp.path())).await;
    let mut job = fake_job(&[], 0);
    job.input["echo_token"] = json!(true);
    let ok = c.run("t1", "agent_job", serde_json::to_value(&job).unwrap()).await.unwrap();
    assert_eq!(ok["output"]["note"], "my token is <redacted>");
    assert_eq!(ok["output"]["nested"], json!([{"t": "<redacted>"}]));
    let mut job = fake_job(&[], 0);
    job.input["fail_with_token"] = json!(true);
    assert_eq!(c.run("t2", "agent_job", serde_json::to_value(&job).unwrap()).await.unwrap_err(), "agent died holding <redacted>");
    let bad = json!({"id": "job-1", "token": ["CLAUDE_CODE_OAUTH_TOKEN", "sekrit-token"], "agent": "sekrit-token"});
    assert_eq!(c.run("t3", "agent_job", bad).await.unwrap_err(), "bad agent_job args");
    for id in ["t1", "t2", "t3"] {
        for f in std::fs::read_dir(tmp.path().join("data/worker/ops").join(id)).unwrap().flatten() {
            assert!(!std::fs::read_to_string(f.path()).unwrap().contains("sekrit-token"), "{} holds the token", f.path().display());
        }
    }
}

#[tokio::test]
async fn only_the_token_variables_reach_docker() {
    let tmp = tempfile::tempdir().unwrap();
    let _d = up(tmp.path()).await;
    let mut c = Client::hello(&socket_path(tmp.path())).await;
    for (i, var) in ["LD_PRELOAD", "PATH", "", "DOCKER_HOST"].iter().enumerate() {
        let mut job = fake_job(&["x"], 0);
        job.token.0 = var.to_string();
        let e = c.run(&format!("v{i}"), "agent_job", serde_json::to_value(&job).unwrap()).await.unwrap_err();
        assert!(e.contains("token variable"), "{var}: {e}");
    }
    let mut job = fake_job(&["x"], 0);
    job.token.0 = "ANTHROPIC_API_KEY".into();
    c.run("v9", "agent_job", serde_json::to_value(&job).unwrap()).await.unwrap();
}

#[tokio::test]
async fn agents_mount_only_this_workers_own_refs_copies() {
    let tmp = tempfile::tempdir().unwrap();
    let _d = up(tmp.path()).await;
    let copy = tmp.path().join("data/repos/refs/ui.git");
    std::fs::create_dir_all(&copy).unwrap();
    std::fs::write(copy.join("HEAD"), "ref: refs/heads/master\n").unwrap();
    let mut c = Client::hello(&socket_path(tmp.path())).await;
    let mut job = fake_job(&["x"], 0);
    job.input["echo_refs"] = json!(true);
    job.ref_names = vec!["ui".into(), "never-synced".into()];
    let out = c.run("j1", "agent_job", serde_json::to_value(&job).unwrap()).await.unwrap();
    assert_eq!(out["output"]["refs"], json!([["ui", copy]]));
    job.ref_names = vec!["../../etc".into()];
    assert!(c.run("j2", "agent_job", serde_json::to_value(&job).unwrap()).await.unwrap_err().contains("invalid box key"));
}
