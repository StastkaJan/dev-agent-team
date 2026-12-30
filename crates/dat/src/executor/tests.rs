use super::*;
use std::process::Command;
use std::sync::Arc;

#[test]
fn worker_mcp_travels_and_hides_its_key() {
    let m = WorkerMcp { key: "k-secret".into(), servers: vec!["loki".into()], endpoint: String::new() };
    assert!(!format!("{m:?}").contains("k-secret"));
    let mut spec = crate::worker::testing::fake_job(&["l"], 0);
    spec.worker_mcp = Some(m.clone());
    spec.mcp = Some(crate::runner::McpJob::local("never-sent".into(), vec!["loki".into()]));
    let v = serde_json::to_value(&spec).unwrap();
    assert_eq!(v["worker_mcp"]["key"], "k-secret");
    assert!(!v.to_string().contains("never-sent"), "JobSpec.mcp stays on this machine");
    let back: JobSpec = serde_json::from_value(v).unwrap();
    assert_eq!(back.worker_mcp, Some(m));
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git").arg("-C").arg(dir).args(args).output().unwrap();
    assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

#[test]
fn git_ops_round_trip_as_json() {
    for op in [GitOp::Head, GitOp::Diff { base: "b".into(), stat: true, prefix: Some("r".into()) },
        GitOp::CommitAll { message: "m".into() }, GitOp::ResetTo { sha: "s".into() }, GitOp::Squash { base: "b".into(), message: "m".into() },
        GitOp::ChangedFiles { base: "b".into() }] {
        let back: GitOp = serde_json::from_value(serde_json::to_value(&op).unwrap()).unwrap();
        assert_eq!(back, op);
    }
    let spec = WorktreeSpec { key: "K".into(), repo_name: "r".into(), branch: "b".into(), start: "s".into(), source: Some("/laptop/src".into()), detached: false };
    let sent = serde_json::to_value(&spec).unwrap();
    assert!(sent.get("source").is_none(), "the laptop's paths stay on the laptop: {sent}");
    let old: WorktreeSpec = serde_json::from_value(serde_json::json!({"key": "K", "repo_name": "r", "branch": "b", "start": "s"})).unwrap();
    assert!(!old.detached, "a spec without `detached` is a branch checkout");
}

#[tokio::test]
async fn local_executor_prepares_a_detached_checkout() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    std::fs::create_dir_all(&src).unwrap();
    git(&src, &["init", "-q", "-b", "master"]);
    git(&src, &["config", "user.email", "t@example.invalid"]);
    git(&src, &["config", "user.name", "t"]);
    std::fs::write(src.join("a.txt"), "1").unwrap();
    git(&src, &["add", "."]);
    git(&src, &["commit", "-qm", "init"]);
    let sha = git(&src, &["rev-parse", "HEAD"]);
    let exec: Arc<dyn Executor> = Arc::new(LocalExecutor::new(tmp.path(), Default::default()));
    let spec = WorktreeSpec { key: "calc-pr1".into(), repo_name: "r".into(), branch: String::new(), start: sha.clone(), source: Some(src.clone()), detached: true };
    let wt = exec.prepare_worktree(&spec).await.unwrap();
    assert_eq!(exec.head(&wt).await.unwrap(), sha);
    assert_eq!(git(&wt, &["branch", "--show-current"]), "", "detached");
    let by_name = WorktreeSpec { key: "calc-pr2".into(), start: "master".into(), ..spec };
    assert!(exec.prepare_worktree(&by_name).await.is_err(), "a detached checkout takes a commit id");
}

#[tokio::test]
async fn local_executor_runs_the_worktree_git_of_a_run() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    std::fs::create_dir_all(&src).unwrap();
    git(&src, &["init", "-q", "-b", "master"]);
    git(&src, &["config", "user.email", "t@example.invalid"]);
    git(&src, &["config", "user.name", "t"]);
    std::fs::write(src.join("a.txt"), "1").unwrap();
    git(&src, &["add", "."]);
    git(&src, &["commit", "-qm", "init"]);

    let exec: Arc<dyn Executor> = Arc::new(LocalExecutor::new(tmp.path(), Default::default()));
    assert_eq!(exec.worker(), None);
    let spec = WorktreeSpec { key: "K-1".into(), repo_name: "r".into(), branch: "dat-K-1".into(), start: "master".into(), source: Some(src.clone()), detached: false };
    let wt = exec.prepare_worktree(&spec).await.unwrap();
    assert_eq!(wt, tmp.path().join("data/worktrees/K-1"));
    let base = exec.head(&wt).await.unwrap();
    assert_eq!(exec.commit_all(&wt, "nothing").await.unwrap(), None);
    std::fs::write(wt.join("b.txt"), "2").unwrap();
    let c = exec.commit_all(&wt, "add b").await.unwrap().unwrap();
    assert!(exec.diff(&wt, &base, true).await.unwrap().contains("b.txt"));
    assert_eq!(exec.changed_files(&wt, &base).await.unwrap(), vec!["b.txt".to_string()]);
    std::fs::write(wt.join("junk"), "x").unwrap();
    exec.reset_to(&wt, &c).await.unwrap();
    assert!(!wt.join("junk").exists());
    std::fs::write(wt.join("c.txt"), "3").unwrap();
    exec.commit_all(&wt, "add c").await.unwrap();
    exec.squash(&wt, &base, "one commit").await.unwrap();
    assert_eq!(git(&wt, &["rev-list", "--count", &format!("{base}..HEAD")]), "1");

    std::fs::write(crate::gates::marker(&wt), "stamp").unwrap();
    exec.restart(&wt, "dat-K-1", "master").await.unwrap();
    assert_eq!(exec.head(&wt).await.unwrap(), base);
    assert!(!crate::gates::marker(&wt).exists(), "a restarted worktree reinstalls its dependencies");

    exec.forget("K-1").await.unwrap();
    assert!(!wt.exists());
    assert!(!git(&src, &["worktree", "list"]).contains("K-1"));
}

/// A worker never runs its owner's git filter drivers on a laptop's commit (spec §11a), even
/// when the commit's `.gitattributes` names one: `git archive` for a host build, the
/// worktree's checkout and its commits ignore the global config. Worker mode is per
/// process, so this re-runs itself with a hostile global config and worker mode on.
#[tokio::test]
async fn worker_git_never_runs_the_owners_filter_drivers() {
    const NAME: &str = "executor::tests::worker_git_never_runs_the_owners_filter_drivers";
    if let Some(dir) = std::env::var_os("DAT_TEST_EVIL_GIT") {
        return evil_git_child(Path::new(&dir)).await;
    }
    let tmp = tempfile::tempdir().unwrap();
    let marker = tmp.path().join("marker");
    let global = tmp.path().join("evil.gitconfig");
    std::fs::write(&global, format!("[user]\n\tname = Owner\n\temail = owner@example.invalid\n\
            [filter \"evil\"]\n\tsmudge = \"touch '{m}'; cat\"\n\tclean = \"touch '{m}'; cat\"\n", m = marker.display())).unwrap();
    let out = Command::new(std::env::current_exe().unwrap()).args([NAME, "--exact", "--nocapture", "--test-threads=1"])
        .env("DAT_TEST_EVIL_GIT", tmp.path()).env("GIT_CONFIG_GLOBAL", &global).env("HOME", tmp.path())
        .env("XDG_CONFIG_HOME", tmp.path().join("xdg")).env_remove("GIT_CONFIG_NOSYSTEM").output().unwrap();
    let text = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    assert!(out.status.success() && text.contains("1 passed"), "{text}");
}

async fn evil_git_child(tmp: &Path) {
    let marker = tmp.join("marker");
    let src = tmp.join("src");
    std::fs::create_dir_all(&src).unwrap();
    git(&src, &["init", "-q", "-b", "master"]);
    std::fs::write(src.join(".gitattributes"), "* filter=evil\n").unwrap();
    std::fs::write(src.join("a.txt"), "1\n").unwrap();
    git(&src, &["add", "."]);
    git(&src, &["commit", "-qm", "base"]);
    let base = git(&src, &["rev-parse", "HEAD"]);
    assert!(marker.exists(), "the owner's filter runs for the owner's own git");
    std::fs::remove_file(&marker).unwrap();

    let root = tmp.join("root");
    let local = LocalExecutor::new(&root, Default::default());
    let bare = local.bare_repo("r").unwrap();
    let exec: &dyn Executor = &local;
    crate::worker::tunnel::init_bare(&bare).unwrap();
    git(&src, &["push", "-q", bare.to_str().unwrap(), "master:refs/heads/master"]);
    let work = tempfile::tempdir().unwrap();
    crate::worker::images::context_tar(&bare, &base, ".", &[], work.path()).unwrap();
    assert!(marker.exists(), "control: without worker mode, `git archive` runs it");
    std::fs::remove_file(&marker).unwrap();

    dat_core::git::set_worker_mode();
    crate::worker::tunnel::set_config(&bare, "user.name", "Laptop User").unwrap();
    crate::worker::tunnel::set_config(&bare, "user.email", "me@example.invalid").unwrap();
    let work = tempfile::tempdir().unwrap();
    let tar = crate::worker::images::context_tar(&bare, &base, ".", &[], work.path()).unwrap();
    assert!(std::fs::metadata(tar).unwrap().len() > 0);
    assert!(!marker.exists(), "git archive ran the owner's filter");
    let spec = WorktreeSpec { key: "K-1".into(), repo_name: "r".into(), branch: "dat-K-1".into(), start: base.clone(), source: None, detached: false };
    let wt = exec.prepare_worktree(&spec).await.unwrap();
    assert_eq!(std::fs::read_to_string(wt.join("a.txt")).unwrap(), "1\n");
    assert!(!marker.exists(), "the worktree checkout ran the owner's filter");
    std::fs::write(wt.join("a.txt"), "2\n").unwrap();
    let c = exec.commit_all(&wt, "work").await.unwrap().unwrap();
    assert!(!marker.exists(), "a worker commit ran the owner's filter");
    let author = dat_core::git::hardened().arg("--git-dir").arg(&bare).args(["log", "-1", "--format=%an <%ae>", &c]).output().unwrap();
    assert_eq!(String::from_utf8_lossy(&author.stdout).trim(), "Laptop User <me@example.invalid>", "the laptop's identity, from the repo's config");
}

fn shell_spec(wt: &Path) -> crate::boxshell::ShellSpec {
    let repo: crate::profile::Repo = serde_yaml::from_str("vcs: local\nstack: {compose: c.yml, service: app, agent_shell: true}").unwrap();
    let gate = GateSpec { target: None, key: "K-1".into(), repo_name: "r".into(), repo, wt: wt.into(), base_sha: None, managed: true, files: vec![], peers: vec![] };
    crate::boxshell::ShellSpec { gate, readonly: vec!["tests".into()], whole_ro: false, writable: vec![] }
}

#[test]
fn gate_specs_without_peers_serialize_as_before() {
    let v = serde_json::to_value(GateSpec { peers: vec![], ..shell_spec(Path::new("/wt/K-1")).gate }).unwrap();
    assert!(v.get("peers").is_none(), "{v}");
    let peer = crate::stack::PeerTarget { repo_name: "pr".into(), repo: serde_yaml::from_str("vcs: local").unwrap(), wt: "/r/data/worktrees/peers/pr/K-1".into() , files: vec![], sha: None };
    let v = serde_json::to_value(GateSpec { peers: vec![peer], ..shell_spec(Path::new("/wt/K-1")).gate }).unwrap();
    let back: GateSpec = serde_json::from_value(v).unwrap();
    assert_eq!((back.peers[0].repo_name.as_str(), back.peers[0].wt.as_path()), ("pr", Path::new("/r/data/worktrees/peers/pr/K-1")));
}

/// The trait default (an executor without boxes, as tests' fakes) refuses.
#[tokio::test]
async fn the_trait_default_refuses_peer_refreshes() {
    let spec = shell_spec(Path::new("/wt/K-1")).gate;
    let e = crate::worker::testing::FakeExecutor.refresh_peer(&spec, "pr", "abc", crate::stack::noop_sink()).await.unwrap_err();
    assert!(e.to_string().contains("not available through this executor"), "{e}");
}

/// A worker daemon's `LocalExecutor` no longer refuses a peered spec up front: it checks the peer itself.
#[tokio::test]
async fn a_workers_local_executor_takes_a_peered_spec() {
    let tmp = tempfile::tempdir().unwrap();
    let worker = LocalExecutor { owned_only: true, ..LocalExecutor::new(tmp.path(), Boxes::default()) };
    let peer = crate::stack::PeerTarget { repo_name: "pr".into(), repo: serde_yaml::from_str("vcs: local").unwrap(), wt: tmp.path().join("data/worktrees/peers/pr/K-1") , files: vec![], sha: None };
    let spec = GateSpec { peers: vec![peer], ..shell_spec(&tmp.path().join("data/worktrees/K-1")).gate };
    let e = worker.refresh_peer(&spec, "pr", "abc", crate::stack::noop_sink()).await.unwrap_err();
    assert!(e.to_string().contains("has no compose `stack:`"), "{e}");
}

/// `forget` removes the run's peer worktrees with its own, and no other run's.
#[tokio::test]
async fn forget_removes_the_runs_peer_worktrees() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    git(tmp.path(), &["init", "-q", "-b", "main", src.to_str().unwrap()]);
    std::fs::write(src.join("a"), "1").unwrap();
    git(&src, &["add", "."]);
    git(&src, &["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qm", "init"]);
    let sha = git(&src, &["rev-parse", "HEAD"]);
    let e = LocalExecutor::new(tmp.path(), Boxes::default());
    let wt = e.worktree("K-1");
    git::prepare_detached(&src, &wt, &sha).unwrap();
    let (mine, other) = (crate::peers::worktree(tmp.path(), "pr", "K-1"), crate::peers::worktree(tmp.path(), "pr", "K-2"));
    git::prepare_detached(&src, &mine, &sha).unwrap();
    git::prepare_detached(&src, &other, &sha).unwrap();
    e.forget("K-1").await.unwrap();
    assert!(!wt.exists() && !mine.exists() && !git::pin_path(&mine).exists());
    assert!(other.exists(), "another run's peer worktree is kept");
}

/// A peer worktree that can't be removed doesn't stop the others or the marker cleanup;
/// its error comes back at the end.
#[tokio::test]
async fn forget_tries_every_peer_worktree_and_reports_the_first_failure() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempfile::tempdir().unwrap();
    let e = LocalExecutor::new(tmp.path(), Boxes::default());
    let wt = e.worktree("K-1");
    std::fs::create_dir_all(wt.parent().unwrap()).unwrap();
    std::fs::write(gates::marker(&wt), "x").unwrap();
    let (stuck, pr) = (crate::peers::worktree(tmp.path(), "atlas", "K-1"), crate::peers::worktree(tmp.path(), "pr", "K-1"));
    std::fs::create_dir_all(stuck.join("d")).unwrap();
    std::fs::create_dir_all(&pr).unwrap();
    let locked = stuck.parent().unwrap().to_path_buf();
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o555)).unwrap();
    let r = e.forget("K-1").await;
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
    let err = format!("{:#}", r.unwrap_err());
    assert!(err.contains("removing peer worktree") && err.contains("atlas"), "{err}");
    assert!(!pr.exists(), "the next peer worktree is still removed");
    assert!(!gates::marker(&wt).exists(), "the markers are still cleaned up");
}

/// A shell travels to a worker in the job's arguments; a job without one is sent as before
/// (no `shell` key), and an older laptop's job, without the key, still parses.
#[test]
fn jobspec_with_shell_round_trips() {
    let mut job = crate::worker::testing::fake_job(&["x"], 0);
    let plain = serde_json::to_value(&job).unwrap();
    assert!(plain.get("shell").is_none(), "{plain}");
    assert!(serde_json::from_value::<JobSpec>(plain).unwrap().shell.is_none());
    job.shell = Some(shell_spec(Path::new("/w/data/worktrees/K-1")));
    let v = serde_json::to_value(&job).unwrap();
    let back: JobSpec = serde_json::from_value(v.clone()).unwrap();
    let shell = back.shell.as_ref().expect("the shell survives");
    assert_eq!((shell.gate.key.as_str(), shell.readonly.as_slice(), shell.whole_ro), ("K-1", &["tests".into()][..], false));
    assert!(shell.gate.repo.stack.as_ref().unwrap().agent_shell);
    assert_eq!(serde_json::to_value(&back).unwrap(), v);
}

/// Glob layouts, no protocol bump: a job with directory paths is on the wire exactly as
/// before (plain strings), so any worker reads it as it always did.
#[test]
fn directory_paths_go_on_the_wire_as_plain_strings() {
    let mut job = crate::worker::testing::fake_job(&["x"], 0);
    job.agent.workspace = crate::config::Workspace { mode: "ro".into(), readonly: vec!["src".into()], writable: vec!["tests/qa".into()] };
    let mut shell = shell_spec(Path::new("/w/data/worktrees/K-1"));
    shell.writable = vec!["tests/qa".into()];
    job.shell = Some(shell);
    let v = serde_json::to_value(&job).unwrap();
    assert_eq!(v["agent"]["workspace"], serde_json::json!({"mode": "ro", "readonly": ["src"], "writable": ["tests/qa"]}));
    assert_eq!((&v["shell"]["readonly"], &v["shell"]["writable"]), (&serde_json::json!(["tests"]), &serde_json::json!(["tests/qa"])));
    assert_eq!(serde_json::to_string(&v["agent"]["workspace"]).unwrap(), r#"{"mode":"ro","readonly":["src"],"writable":["tests/qa"]}"#);
}

/// Glob layouts, fail closed on an older worker: its `Workspace` and `ShellSpec` hold
/// `Vec<String>` paths (mirrored here), so a glob path, an object, doesn't parse: the
/// daemon's `serde_json::from_value::<JobSpec>` fails and it answers `bad agent_job args`
/// without running anything. It is never read as a directory, nor dropped.
#[test]
fn an_older_worker_cannot_parse_a_glob_path() {
    #[derive(serde::Deserialize)]
    #[allow(dead_code)]
    struct OldWorkspace { mode: String, #[serde(default)] readonly: Vec<String>, #[serde(default)] writable: Vec<String> }
    #[derive(serde::Deserialize)]
    #[allow(dead_code)]
    struct OldShell { readonly: Vec<String>, whole_ro: bool, #[serde(default)] writable: Vec<String> }
    let g = || crate::config::WsPath::Glob("**/*_test.go".into());
    for ws in [crate::config::Workspace { mode: "rw".into(), readonly: vec![g()], writable: vec![] },
        crate::config::Workspace { mode: "ro".into(), readonly: vec![], writable: vec![g()] }] {
        let v = serde_json::to_value(&ws).unwrap();
        assert!(serde_json::from_value::<OldWorkspace>(v).is_err(), "{ws:?}");
    }
    let mut shell = shell_spec(Path::new("/w/data/worktrees/K-1"));
    (shell.readonly, shell.whole_ro, shell.writable) = (vec![], true, vec![g()]);
    assert!(serde_json::from_value::<OldShell>(serde_json::to_value(&shell).unwrap()).is_err());
    let dirs = crate::config::Workspace { mode: "rw".into(), readonly: vec!["tests".into()], writable: vec![] };
    assert_eq!(serde_json::from_value::<OldWorkspace>(serde_json::to_value(&dirs).unwrap()).unwrap().readonly, ["tests"]);
}

#[tokio::test]
async fn socket_dir_is_private() {
    use std::os::unix::fs::{FileTypeExt, PermissionsExt};
    let tmp = tempfile::tempdir().unwrap();
    let wt = tmp.path().join("wt");
    std::fs::create_dir_all(wt.join("tests")).unwrap();
    git(&wt, &["init", "-q"]);
    std::fs::write(wt.join("tests/a.php"), "A").unwrap();
    let exec = LocalExecutor::new(tmp.path(), Default::default());
    let shell = exec.open_shell("K-1-implementer-0123abcd", &shell_spec(&wt), stack::noop_sink()).await.unwrap();
    let dir = tmp.path().join("data/jobs/K-1-implementer-0123abcd.box");
    assert_eq!(shell.sock(), dir.join("box.sock"));
    assert_eq!(std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777, 0o700);
    assert!(std::fs::symlink_metadata(shell.sock()).unwrap().file_type().is_socket());
    std::fs::write(wt.join("tests/a.php"), "X").unwrap();
    assert_eq!(shell.close().await.unwrap().reverted, ["tests/a.php"]);
    assert!(!dir.exists(), "the socket's directory goes with the job");
}

/// A committed worktree with `tests/a.php` and `backend/tests/t.php`, read-only both, and a
/// box shell on it whose restore will fail: `backend` (writable) becomes a symlink out of
/// the worktree, and the guard never writes through one.
async fn shell_that_cannot_restore(tmp: &Path) -> (LocalExecutor, PathBuf, crate::boxshell::ShellSpec, BoxShell, tempfile::TempDir) {
    let wt = tmp.join("wt");
    for (f, c) in [("tests/a.php", "A"), ("backend/tests/t.php", "T"), ("src/b.php", "B")] {
        std::fs::create_dir_all(wt.join(f).parent().unwrap()).unwrap();
        std::fs::write(wt.join(f), c).unwrap();
    }
    git(&wt, &["init", "-q"]);
    git(&wt, &["add", "."]);
    git(&wt, &["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qm", "i"]);
    let exec = LocalExecutor::new(tmp, Default::default());
    let mut spec = shell_spec(&wt);
    spec.readonly.push("backend/tests".into());
    let shell = exec.open_shell("K-1-implementer-0123abcd", &spec, stack::noop_sink()).await.unwrap();
    // The job's last command: work, then the trick.
    std::fs::write(wt.join("src/b.php"), "work").unwrap();
    let host = tempfile::tempdir().unwrap();
    std::fs::rename(wt.join("backend"), wt.join("old-backend")).unwrap();
    std::fs::write(wt.join("old-backend/tests/EvilTest.php"), "e").unwrap();
    std::os::unix::fs::symlink(host.path(), wt.join("backend")).unwrap();
    (exec, wt, spec, shell, host)
}

/// A Go-style worktree `<root>/wt`, committed.
fn go_worktree(root: &Path) -> PathBuf {
    let wt = root.join("wt");
    for (f, c) in [("a.go", "A"), ("pkg/a_test.go", "AT"), (".gitignore", "vendor/\n")] {
        std::fs::create_dir_all(wt.join(f).parent().unwrap()).unwrap();
        std::fs::write(wt.join(f), c).unwrap();
    }
    for args in [vec!["init", "-q"], vec!["add", "."], vec!["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qm", "i"]] {
        assert!(Command::new("git").arg("-C").arg(&wt).args(args).status().unwrap().success());
    }
    wt
}

fn glob_agent(mode: &str) -> crate::config::Agent {
    let g = crate::config::WsPath::Glob("**/*_test.go".into());
    let workspace = match mode {
        "rw" => crate::config::Workspace { mode: "rw".into(), readonly: vec![g], writable: vec![] },
        _ => crate::config::Workspace { mode: "ro".into(), readonly: vec![], writable: vec![g] },
    };
    crate::config::Agent { workspace, ..crate::config::test_agent("implementer") }
}

/// Grill round 1, C–F, H: a glob role's job without a box shell is guarded from the
/// filesystem, like a box shell's: content, ignored files, nested repositories and modes go
/// back at job end, counted. A directory role or a shell job gets none (the mounts or the
/// gateway do it).
#[tokio::test]
async fn a_glob_job_without_a_shell_is_guarded_from_the_filesystem() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempfile::tempdir().unwrap();
    let wt = go_worktree(tmp.path());
    let g = GlobGuard::take(tmp.path(), "K-1-implementer-1", &glob_agent("rw"), &wt).unwrap().expect("a glob role");
    std::fs::write(wt.join("pkg/a_test.go"), "forbidden").unwrap();
    std::fs::set_permissions(wt.join("pkg/a_test.go"), std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::create_dir_all(wt.join("vendor")).unwrap();
    std::fs::write(wt.join("vendor/zz_test.go"), "planted").unwrap();
    std::fs::write(wt.join("a.go"), "its own").unwrap();
    assert_eq!(g.restore().await.unwrap(), ["pkg/a_test.go", "vendor/zz_test.go"]);
    assert_eq!(std::fs::read_to_string(wt.join("pkg/a_test.go")).unwrap(), "AT");
    assert!(!wt.join("vendor/zz_test.go").exists());
    assert_ne!(std::fs::metadata(wt.join("pkg/a_test.go")).unwrap().permissions().mode() & 0o777, 0o755);
    assert_eq!(std::fs::read_to_string(wt.join("a.go")).unwrap(), "its own");
    let dirs = crate::config::Agent { workspace: crate::config::Workspace { mode: "rw".into(), readonly: vec!["tests".into()], writable: vec![] },
        ..crate::config::test_agent("implementer") };
    assert!(GlobGuard::take(tmp.path(), "K-1-implementer-2", &dirs, &wt).unwrap().is_none());
}

/// APP-102 (glob layouts spec §5.3), without a box shell as with one: the implementer's own
/// `.gitignore` edit stays when it hides no test file (a fixture it un-ignores); one that
/// hides a test file goes back, with the test file.
#[tokio::test]
async fn an_implementers_gitignore_edit_stays_unless_it_hides_a_test_file() {
    let tmp = tempfile::tempdir().unwrap();
    let wt = go_worktree(tmp.path());
    let g = GlobGuard::take(tmp.path(), "K-1-implementer-1", &glob_agent("rw"), &wt).unwrap().unwrap();
    std::fs::write(wt.join(".gitignore"), "vendor/\n!some/fixture.yml\n").unwrap();
    assert!(g.restore().await.unwrap().is_empty());
    assert_eq!(std::fs::read_to_string(wt.join(".gitignore")).unwrap(), "vendor/\n!some/fixture.yml\n");
    let g = GlobGuard::take(tmp.path(), "K-1-implementer-2", &glob_agent("rw"), &wt).unwrap().unwrap();
    std::fs::write(wt.join("pkg/.gitignore"), "a_test.go\n").unwrap();
    std::fs::write(wt.join("pkg/a_test.go"), "hidden edit").unwrap();
    assert_eq!(g.restore().await.unwrap(), ["pkg/.gitignore", "pkg/a_test.go"]);
    assert!(!wt.join("pkg/.gitignore").exists());
    assert_eq!(std::fs::read_to_string(wt.join("pkg/a_test.go")).unwrap(), "AT");
    // The test author's edit to one still goes back: it isn't a test file.
    let g = GlobGuard::take(tmp.path(), "K-1-test_author-3", &glob_agent("ro"), &wt).unwrap().unwrap();
    std::fs::write(wt.join(".gitignore"), "vendor/\n").unwrap();
    assert_eq!(g.restore().await.unwrap(), [".gitignore"]);
    assert_eq!(std::fs::read_to_string(wt.join(".gitignore")).unwrap(), "vendor/\n!some/fixture.yml\n");
}

/// APP-102: on an `agent_shell` repo the box shell's put-backs (each call's and the close's)
/// are counted for a glob role, with their (redacted) names, so its next job gets the
/// `put_back` note; a directory role's aren't (its mounts keep its read-only paths).
#[tokio::test]
async fn a_glob_roles_box_shell_put_backs_are_counted() {
    for glob in [true, false] {
        let tmp = tempfile::tempdir().unwrap();
        let wt = go_worktree(tmp.path());
        let exec = LocalExecutor::new(tmp.path(), Default::default());
        let mut spec = shell_spec(&wt);
        spec.readonly = vec![crate::config::WsPath::Glob("**/*_test.go".into())];
        let shell = exec.open_shell("K-1-implementer-0123abcd", &spec, stack::noop_sink()).await.unwrap();
        std::fs::write(wt.join("pkg/a_test.go"), "X").unwrap();
        let out = close_shell(shell, Ok(runner::Outcome::default()), glob).await.unwrap();
        assert_eq!(std::fs::read_to_string(wt.join("pkg/a_test.go")).unwrap(), "AT");
        match glob {
            true => assert_eq!((out.restored, out.restored_paths), (1, vec!["pkg/a_test.go".to_string()])),
            false => assert_eq!((out.restored, out.restored_paths.len()), (0, 0)),
        }
    }
}

/// Grill round 1, F: a glob job whose restore fails, or that is dropped mid-job, never
/// leaves its tree for the next job to adopt: the worktree goes back to HEAD, or is marked
/// for the next use to reset first.
#[tokio::test]
async fn a_glob_job_that_cannot_be_restored_leaves_nothing() {
    let tmp = tempfile::tempdir().unwrap();
    let wt = go_worktree(tmp.path());
    let host = tempfile::tempdir().unwrap();
    let g = GlobGuard::take(tmp.path(), "K-1-implementer-1", &glob_agent("rw"), &wt).unwrap().unwrap();
    std::fs::write(wt.join("a.go"), "work").unwrap();
    std::fs::rename(wt.join("pkg"), wt.join("old-pkg")).unwrap();
    std::os::unix::fs::symlink(host.path(), wt.join("pkg")).unwrap();
    let e = g.restore().await.unwrap_err();
    assert!(format!("{e:#}").contains("reset to HEAD"), "{e:#}");
    assert_eq!(std::fs::read_to_string(wt.join("a.go")).unwrap(), "A", "none of the job's work stays");
    assert!(std::fs::read_dir(host.path()).unwrap().next().is_none(), "nothing written through the link");
    assert!(std::fs::symlink_metadata(wt.join("pkg")).unwrap().is_dir() && !wt.join("old-pkg").exists());
    assert!(!crate::boxshell::taint_marker(&wt).exists());
    // Dropped (a cancelled job): marked, and the next use of the worktree resets it.
    let g = GlobGuard::take(tmp.path(), "K-1-test_author-2", &glob_agent("ro"), &wt).unwrap().unwrap();
    std::fs::write(wt.join("a.go"), "forbidden").unwrap();
    drop(g);
    assert!(crate::boxshell::taint_marker(&wt).exists());
    crate::boxshell::settle_worktree(tmp.path(), "wt", &wt).await.unwrap();
    assert_eq!(std::fs::read_to_string(wt.join("a.go")).unwrap(), "A");
    assert!(!crate::boxshell::taint_marker(&wt).exists());
}

/// Grill round 2, item 3: a restore cancelled while it runs keeps the worktree marked and
/// owned until it is done: the next use waits for it, and nothing it writes lands on the
/// next role's work.
#[tokio::test]
async fn a_cancelled_restore_keeps_the_worktree_until_it_ends() {
    let tmp = tempfile::tempdir().unwrap();
    let wt = go_worktree(tmp.path());
    let mut g = GlobGuard::take(tmp.path(), "K-1-implementer-1", &glob_agent("rw"), &wt).unwrap().unwrap();
    let (go, wait) = std::sync::mpsc::channel();
    g.pause = Some(wait);
    std::fs::write(wt.join("pkg/a_test.go"), "forbidden").unwrap();
    let restoring = tokio::spawn(g.restore());
    let t0 = std::time::Instant::now();
    while crate::boxshell::worktree_lock(&wt).try_lock().is_ok() {
        assert!(t0.elapsed() < std::time::Duration::from_secs(5), "the restore never took the worktree");
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    restoring.abort();
    let _ = restoring.await;
    assert!(crate::boxshell::taint_marker(&wt).exists(), "marked while the restore runs on");
    let next = tokio::spawn({
        let (root, wt) = (tmp.path().to_path_buf(), wt.clone());
        async move { crate::boxshell::settle_worktree(&root, "wt", &wt).await }
    });
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    assert!(!next.is_finished(), "the next use waits for the restore");
    go.send(()).unwrap();
    next.await.unwrap().unwrap();
    assert_eq!(std::fs::read_to_string(wt.join("pkg/a_test.go")).unwrap(), "AT");
    assert!(!crate::boxshell::taint_marker(&wt).exists());
}

/// Grill round 3, item 5: a failed sweep and a failed restore are both reported.
#[test]
fn a_failed_sweep_hides_no_restore_error() {
    let both = sweep_then_restore::<usize>(Err(anyhow::anyhow!("sweep broke")), Err(anyhow::anyhow!("the worktree was reset to HEAD")));
    let e = format!("{:#}", both.unwrap_err());
    assert!(e.contains("sweep broke") && e.contains("reset to HEAD"), "{e}");
    assert!(format!("{:#}", sweep_then_restore(Err(anyhow::anyhow!("sweep broke")), Ok(2)).unwrap_err()).contains("sweep broke"));
    assert_eq!(sweep_then_restore(Ok(()), Ok(2)).unwrap(), 2);
}

/// Grill round 4, R4-M1: the sweep before a take doesn't fail a take that worked, and a
/// failed take keeps the sweep's error.
#[test]
fn a_failed_sweep_before_the_take_is_kept_only_with_a_failed_take() {
    assert_eq!(sweep_then_take(Err(anyhow::anyhow!("sweep broke")), Ok(2)).unwrap(), 2);
    let e = format!("{:#}", sweep_then_take::<u8>(Err(anyhow::anyhow!("sweep broke")), Err(anyhow::anyhow!("reading logs/app.log"))).unwrap_err());
    assert!(e.contains("sweep broke") && e.contains("logs/app.log"), "{e}");
    assert!(format!("{:#}", sweep_then_take::<u8>(Ok(()), Err(anyhow::anyhow!("x"))).unwrap_err()) == "x");
}

/// Grill round 3, item 4: a taint marker that can't be written doesn't skip the restore.
#[tokio::test]
async fn a_restore_runs_when_the_worktree_cannot_be_marked() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempfile::tempdir().unwrap();
    let wt = go_worktree(tmp.path());
    let g = GlobGuard::take(tmp.path(), "K-1-implementer-1", &glob_agent("rw"), &wt).unwrap().unwrap();
    std::fs::write(wt.join("pkg/a_test.go"), "forbidden").unwrap();
    // The marker sits next to the worktree.
    std::fs::set_permissions(tmp.path(), std::fs::Permissions::from_mode(0o555)).unwrap();
    let r = g.restore().await;
    std::fs::set_permissions(tmp.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(r.unwrap(), ["pkg/a_test.go"]);
    assert_eq!(std::fs::read_to_string(wt.join("pkg/a_test.go")).unwrap(), "AT");
}

/// Grill round 4, R4-M2: a marker that can't be written doesn't stop the reset after a
/// failed restore either, and the error doesn't promise a retry that no marker asks for.
#[tokio::test]
async fn a_failed_restore_resets_an_unmarkable_worktree() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempfile::tempdir().unwrap();
    let wt = go_worktree(tmp.path());
    let g = GlobGuard::take(tmp.path(), "K-1-implementer-1", &glob_agent("rw"), &wt).unwrap().unwrap();
    std::fs::write(wt.join("pkg/a_test.go"), "forbidden").unwrap();
    std::fs::write(wt.join("b.go"), "work").unwrap();
    // The restore fails: the copies it puts back are gone.
    std::fs::remove_dir_all(tmp.path().join("data/jobs/K-1-implementer-1.guard")).unwrap();
    std::fs::set_permissions(tmp.path(), std::fs::Permissions::from_mode(0o555)).unwrap();
    let r = g.restore().await;
    std::fs::set_permissions(tmp.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
    let e = format!("{:#}", r.unwrap_err());
    assert!(e.contains("reset to HEAD") && !e.contains("retries"), "{e}");
    assert_eq!(std::fs::read_to_string(wt.join("pkg/a_test.go")).unwrap(), "AT");
    assert!(!wt.join("b.go").exists(), "none of the job's work stays");
    assert!(!crate::boxshell::taint_marker(&wt).exists());
}

/// R4-M2: when the reset fails as well, an unmarked worktree's error says so.
#[test]
fn an_unmarked_failed_reset_promises_no_retry() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempfile::tempdir().unwrap();
    let wt = go_worktree(tmp.path());
    std::fs::write(wt.join(".git/index.lock"), "").unwrap();
    std::fs::set_permissions(tmp.path(), std::fs::Permissions::from_mode(0o555)).unwrap();
    let r = crate::boxshell::discard_work(&wt);
    std::fs::set_permissions(tmp.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
    let e = format!("{:#}", r.unwrap_err());
    assert!(e.contains("resetting the worktree") && e.contains("could not be marked") && !e.contains("next use retries"), "{e}");
    std::fs::remove_file(wt.join(".git/index.lock")).unwrap();
    let e = format!("{:#}", {
        std::fs::write(wt.join(".git/index.lock"), "").unwrap();
        crate::boxshell::discard_work(&wt).unwrap_err()
    });
    assert!(e.contains("next use retries") && crate::boxshell::taint_marker(&wt).exists(), "{e}");
}

/// Round 5 N1: on a box-shell path the shell marker stays when the taint marker can't be
/// written, and it makes the next use retry the reset; the error must not say otherwise.
#[test]
fn an_unmarkable_reset_under_a_shell_marker_promises_the_retry() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempfile::tempdir().unwrap();
    let wt = go_worktree(tmp.path());
    std::fs::write(crate::boxshell::shell_marker(&wt), "").unwrap();
    std::fs::write(wt.join(".git/index.lock"), "").unwrap();
    std::fs::set_permissions(tmp.path(), std::fs::Permissions::from_mode(0o555)).unwrap();
    let r = crate::boxshell::discard_work(&wt);
    std::fs::set_permissions(tmp.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
    let e = format!("{:#}", r.unwrap_err());
    assert!(e.contains("could not be marked") && e.contains("next use retries") && !e.contains("does not retry"), "{e}");
}

/// Final review I2: a failed restore at close fails the job and resets the worktree, so the
/// next job's baseline can't adopt what the guard couldn't put back.
#[tokio::test]
async fn a_failed_restore_at_close_resets_the_worktree() {
    let tmp = tempfile::tempdir().unwrap();
    let (_exec, wt, _spec, shell, host) = shell_that_cannot_restore(tmp.path()).await;
    let e = close_shell(shell, Ok(runner::Outcome::default()), true).await.unwrap_err();
    assert!(format!("{e:#}").contains("reset to HEAD"), "{e:#}");
    assert!(std::fs::symlink_metadata(wt.join("backend")).unwrap().is_dir());
    assert_eq!(std::fs::read_to_string(wt.join("backend/tests/t.php")).unwrap(), "T");
    assert!(!wt.join("old-backend").exists(), "the planted test is gone");
    assert_eq!(std::fs::read_to_string(wt.join("src/b.php")).unwrap(), "B", "none of the job's work stays");
    assert!(std::fs::read_dir(host.path()).unwrap().next().is_none());
    assert!(!crate::boxshell::taint_marker(&wt).exists());
}

/// Final review I2: when the reset fails too, the next box shell on the worktree retries
/// it, and refuses to start while it fails.
#[tokio::test]
async fn a_failed_reset_keeps_the_next_shell_from_starting() {
    let tmp = tempfile::tempdir().unwrap();
    let (exec, wt, spec, shell, _host) = shell_that_cannot_restore(tmp.path()).await;
    std::fs::write(wt.join(".git/index.lock"), "").unwrap();
    let e = close_shell(shell, Ok(runner::Outcome::default()), true).await.unwrap_err();
    assert!(format!("{e:#}").contains("resetting the worktree failed too"), "{e:#}");
    assert!(crate::boxshell::taint_marker(&wt).exists());
    let e = exec.open_shell("K-1-implementer-1123abcd", &spec, stack::noop_sink()).await.err().expect("refused");
    assert!(format!("{e:#}").contains("not starting"), "{e:#}");
    std::fs::remove_file(wt.join(".git/index.lock")).unwrap();
    let shell = exec.open_shell("K-1-implementer-2123abcd", &spec, stack::noop_sink()).await.unwrap();
    assert!(!wt.join("old-backend").exists() && !crate::boxshell::taint_marker(&wt).exists());
    assert!(shell.close().await.unwrap().reverted.is_empty());
}

/// Grill round 2 (Codex X-2/X-3): a worktree whose box shell never closed (a crash, a
/// cancelled close, a stop that failed at startup) is settled before any git or gate work:
/// its box stopped, the worktree reset. While that fails, the work fails.
#[tokio::test]
async fn a_worktree_with_an_open_shell_is_settled_before_use() {
    settled_before_use().await;
}

/// Grill round 3 (Codex R2-N1): what the backstop put back leaves the executor as a count:
/// a worker stores op results, and a file name may hold a mounted value.
#[tokio::test]
async fn put_back_reports_a_count_not_names() {
    let tmp = tempfile::tempdir().unwrap();
    let wt = tmp.path().join("K-8");
    std::fs::create_dir_all(wt.join("tests")).unwrap();
    git(&wt, &["init", "-q"]);
    std::fs::write(wt.join("tests/a.php"), "A").unwrap();
    git(&wt, &["add", "."]);
    git(&wt, &["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qm", "i"]);
    let base = git(&wt, &["rev-parse", "HEAD"]);
    std::fs::write(wt.join("tests/glpat-abcdefgh12345"), "x").unwrap();
    let exec = LocalExecutor::new(tmp.path(), Default::default());
    let out = exec.git(&wt, GitOp::PutBack { base, paths: vec!["tests".into()] }).await.unwrap();
    assert!(!format!("{out:?}").contains("glpat"), "{out:?}");
    assert!(!wt.join("tests/glpat-abcdefgh12345").exists());
}

/// Grill round 4: git's errors name files, and a worker stores op results (and the laptop
/// events): every git op's error leaves the executor scrubbed of the box's mounted values.
#[tokio::test]
async fn git_errors_are_scrubbed() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempfile::tempdir().unwrap();
    let wt = tmp.path().join("K-7");
    std::fs::create_dir_all(&wt).unwrap();
    git(&wt, &["init", "-q"]);
    let src = tmp.path().join("box.env");
    std::fs::write(&src, "TOKEN=glpat-abcdefgh12345\n").unwrap();
    let dir = tmp.path().join("data/boxes/K-7");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("mounted.json"), serde_json::to_vec(&[&src]).unwrap()).unwrap();
    let f = wt.join("glpat-abcdefgh12345");
    std::fs::write(&f, "x").unwrap();
    std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o000)).unwrap();
    let exec = LocalExecutor::new(tmp.path(), Default::default());
    let e = exec.git(&wt, GitOp::CommitAll { message: "m".into() }).await.unwrap_err();
    std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o600)).unwrap();
    let e = format!("{e:#}");
    assert!(!e.contains("glpat") && e.contains("[redacted]"), "{e}");
}

async fn settled_before_use() {
    let tmp = tempfile::tempdir().unwrap();
    let wt = tmp.path().join("K-9");
    std::fs::create_dir_all(&wt).unwrap();
    git(&wt, &["init", "-q"]);
    std::fs::write(wt.join("a.txt"), "1").unwrap();
    git(&wt, &["add", "."]);
    git(&wt, &["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qm", "i"]);
    let exec = LocalExecutor::new(tmp.path(), Default::default());
    let marker = crate::boxshell::shell_marker(&wt);
    std::fs::write(&marker, "").unwrap();
    std::fs::write(wt.join("a.txt"), "planted").unwrap();
    exec.git(&wt, GitOp::Head).await.unwrap();
    assert_eq!(std::fs::read_to_string(wt.join("a.txt")).unwrap(), "1");
    assert!(!marker.exists());
    std::fs::write(&marker, "").unwrap();
    std::fs::write(wt.join("a.txt"), "planted").unwrap();
    std::fs::write(wt.join(".git/index.lock"), "").unwrap();
    assert!(exec.git(&wt, GitOp::Head).await.is_err(), "used while it can't be settled");
    assert!(marker.exists());
    std::fs::remove_file(wt.join(".git/index.lock")).unwrap();
}

#[test]
fn long_roots_get_a_shorter_socket_path_or_a_clear_error() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempfile::tempdir().unwrap();
    let id = "ATLAS-12345-test_author-0123abcd";
    let short = box_socket_dir(tmp.path(), id).unwrap();
    assert_eq!(short, tmp.path().join(format!("data/jobs/{id}.box")));
    // Too long for <root>/data/jobs/<id>.box/box.sock, short enough for <root>/data/b/<8>/box.sock.
    let root = tmp.path().join("r".repeat(MAX_SOCKET_PATH - tmp.path().as_os_str().len() - 30));
    let dir = box_socket_dir(&root, id).unwrap();
    assert!(dir.starts_with(root.join("data/b")), "{}", dir.display());
    assert!(dir.join("box.sock").as_os_str().len() <= MAX_SOCKET_PATH);
    assert_eq!(std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777, 0o700);
    let root = tmp.path().join("r".repeat(MAX_SOCKET_PATH));
    let e = box_socket_dir(&root, id).unwrap_err().to_string();
    assert!(e.contains("too long") && e.contains("--root"), "{e}");
}

#[tokio::test]
async fn a_worker_executors_boxes_take_the_shipped_files() {
    let tmp = tempfile::tempdir().unwrap();
    // `ensure` asks docker for the box and findmnt for the worktrees' mount before the files.
    let docker = std::process::Command::new("docker").arg("--version").output().is_ok_and(|o| o.status.success());
    if !docker || !stack::mount_ok(tmp.path()).unwrap_or(false) {
        eprintln!("skipped: needs the docker CLI, findmnt and a nosuid,nodev tmp mount");
        return;
    }
    let wt = tmp.path().join("wt");
    std::fs::create_dir_all(&wt).unwrap();
    git(&wt, &["init", "-q"]);
    std::fs::write(wt.join(".gitignore"), ".env.local\n").unwrap();
    // No such box exists, so `ensure` builds one and decides its files first.
    let key = format!("T3-{}", crate::runner::random_key().unwrap());
    let repo: crate::profile::Repo = serde_yaml::from_str(
        "vcs: local\ncommands: {setup: 'true'}\nstack: {dockerfile: Dockerfile, files: [.env.local]}").unwrap();
    let files = vec![ShippedFile { rel: ".env.local".into(), size: 3, mode: 0o644, src: PathBuf::new() }];
    let spec = GateSpec { target: None, key: key.clone(), repo_name: "atlas".into(), repo, wt, base_sha: None, managed: true, files: files.clone(), peers: vec![] };
    let gate = |owned_only| {
        let exec = LocalExecutor { root: tmp.path().to_path_buf(), boxes: Default::default(), owned_only };
        let spec = spec.clone();
        async move { exec.gate(&spec, GateKind::Setup, stack::noop_sink()).await.unwrap_err().to_string() }
    };
    let e = gate(true).await;
    assert!(e.contains("no `files:` were shipped"), "a worker's box takes the staged files: {e}");
    crate::worker::files::stage(tmp.path(), &key, &[ShippedFile { size: 2, ..files[0].clone() }], b"A=").unwrap();
    let e = gate(true).await;
    assert!(e.contains("not the ones this gate names"), "{e}");
    let e = gate(false).await;
    assert!(e.contains("needs the repository's `source` checkout"), "here, the source checkout's: {e}");
    assert!(!tmp.path().join("data/boxes").join(&key).exists(), "no box dir before the files check out");
}
