use super::*;

/// A fake `docker` in `dir`, configured by files next to it: `box_state` (inspect of the
/// box; `HANG` hangs), `agent_state` (`running`, or `created`: `run` then waits for `rm -f`),
/// `image_present`, `ps_out` (what `ps` prints), `on_pause` / `on_unpause` / `on_run` (sourced). It logs every call to `docker.log`,
/// except the agent container's status polls. The script is the same for every test; its
/// first run is retried while another test's fork still holds it open (ETXTBSY).
fn fake_docker(dir: &Path, box_state: &str, agent_state: &str) -> (String, PathBuf) {
    const SCRIPT: &str = r#"#!/bin/sh
d=$(dirname "$0"); log="$d/docker.log"
[ "$1" = noop ] && exit 0
case "$1 $4" in
  'inspect dat-box-'*)
printf '%s\n' "$*" >> "$log"
[ "$(cat "$d/box_state")" = HANG ] && exec sleep 60
cat "$d/box_state"; exit 0;;
  inspect*) grep -q '^run ' "$log" 2>/dev/null || exit 1; cat "$d/agent_state"; exit 0;;
esac
printf '%s\n' "$*" >> "$log"
case "$1" in
  image) [ -e "$d/image_present" ] || exit 1;;
  pull) touch "$d/image_present";;
  ps) [ -e "$d/ps_out" ] && cat "$d/ps_out";;
  pause) [ -e "$d/on_pause" ] && . "$d/on_pause";;
  unpause) [ -e "$d/on_unpause" ] && . "$d/on_unpause";;
  rm) grep -q '^run ' "$log" && touch "$d/removed";;
  run)
[ -e "$d/on_run" ] && . "$d/on_run"
if [ "$(cat "$d/agent_state")" = running ]; then sleep 0.3
else while [ ! -e "$d/removed" ]; do sleep 0.05; done; fi;;
esac
exit 0
"#;
    let script = dir.join("docker");
    std::fs::write(&script, SCRIPT).unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::write(dir.join("box_state"), box_state).unwrap();
    std::fs::write(dir.join("agent_state"), agent_state).unwrap();
    std::fs::write(dir.join("image_present"), "").unwrap();
    for _ in 0..200 {
        match std::process::Command::new(&script).arg("noop").status() {
            Err(e) if e.raw_os_error() == Some(26) => std::thread::sleep(std::time::Duration::from_millis(10)),
            r => {
                r.unwrap();
                break;
            }
        }
    }
    (script.display().to_string(), dir.join("docker.log"))
}

/// The fake docker's calls, `run …` shortened to `run`.
fn calls(log: &Path) -> Vec<String> {
    std::fs::read_to_string(log).unwrap_or_default().lines()
        .map(|l| if l.starts_with("run ") { "run".to_string() } else { l.to_string() }).collect()
}

/// A run root with worktree K-1 (workspace path `ro`), a job dir and the proxy allowlist dir.
fn fake_root(dir: &Path) -> (PathBuf, PathBuf) {
    let wt = dir.join("data/worktrees/K-1");
    std::fs::create_dir_all(wt.join("ro")).unwrap();
    let job_dir = dir.join("data/jobs/t5-freeze-j1");
    std::fs::create_dir_all(&job_dir).unwrap();
    std::fs::create_dir_all(dir.join("data/proxy/allow")).unwrap();
    (wt, job_dir)
}

/// The box is running, unpaused and this root's.
fn ours(dir: &Path) -> String {
    format!("true false {}", dir.display())
}

const FAST: FreezeLimits = FreezeLimits {
    call: std::time::Duration::from_secs(3), start: std::time::Duration::from_secs(5),
    unpause: std::time::Duration::from_secs(3), pull: std::time::Duration::from_secs(3),
};

fn box_inspect() -> String {
    format!("inspect -f {BOX_STATE} dat-box-K-1")
}

async fn run_fake(docker: &str, limits: FreezeLimits, wt: &Path, job_dir: &Path) -> Result<Outcome> {
    run_fake_token(docker, limits, wt, job_dir, ("CLAUDE_CODE_OAUTH_TOKEN".to_string(), "v".to_string())).await
}

async fn run_fake_token(docker: &str, limits: FreezeLimits, wt: &Path, job_dir: &Path, token: (String, String)) -> Result<Outcome> {
    let a = agent("rw", &["ro"], &[]);
    let job = Job { id: "t5-freeze-j1", agent: &a, worktree: Some(wt), job_dir,
        token: &token, model_override: None, proxy_key: "k1", refs: &[], box_socket: None, mcp: None, peers: None };
    run_with_docker(docker, limits, &job, "{}", "p", None, |_, _| {}).await
}

#[tokio::test]
async fn an_agent_that_ends_without_a_result_says_why() {
    let tmp = tempfile::tempdir().unwrap();
    let (wt, job_dir) = fake_root(tmp.path());
    let (docker, _) = fake_docker(tmp.path(), "", "running");
    // An image without the agent's CLI: the container's shell fails at once, on stderr only.
    std::fs::write(tmp.path().join("on_run"), "echo 'sh: 1: exec: codex: not found' >&2; exit 127").unwrap();
    let out = run_fake(&docker, FAST, &wt, &job_dir).await.unwrap();
    assert!(out.is_error && out.error == Some(ErrorKind::Other) && !out.timed_out && out.output.is_none(), "{out:?}");
    let text = out.text.unwrap();
    assert!(text.contains("exit code 127") && text.contains("sh: 1: exec: codex: not found"), "{text}");

    // Nothing on stderr either: the exit code alone.
    std::fs::write(tmp.path().join("on_run"), "exit 3").unwrap();
    let text = run_fake(&docker, FAST, &wt, &job_dir).await.unwrap().text.unwrap();
    assert!(text.contains("exit code 3") && text.contains("no stderr"), "{text}");

    // A clean exit without a result is a failure too.
    std::fs::write(tmp.path().join("on_run"), "exit 0").unwrap();
    let out = run_fake(&docker, FAST, &wt, &job_dir).await.unwrap();
    assert!(out.is_error && out.text.as_deref().is_some_and(|t| t.contains("exit code 0")), "{out:?}");
}

#[tokio::test]
async fn a_worker_job_runs_in_its_tmux_session_with_the_login_off_argv() {
    let tmp = tempfile::tempdir().unwrap();
    let (wt, job_dir) = fake_root(tmp.path());
    let (docker, log) = fake_docker(tmp.path(), "", "running");
    std::fs::write(tmp.path().join("on_run"), "printf '%s\\n' \"{\\\"type\\\":\\\"result\\\",\\\"subtype\\\":\\\"success\\\",\\\"is_error\\\":false,\\\"result\\\":\\\"saw $CLAUDE_CODE_OAUTH_TOKEN\\\"}\"").unwrap();
    let bin = tmp.path().join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let tmux_bin = crate::worker::tmux::fake_tmux(&bin);
    let host = crate::worker::tmux::Host { tmux: crate::worker::tmux::probe(tmp.path(), &tmux_bin).unwrap(), adoptable: true };
    let a = agent("rw", &["ro"], &[]);
    let token = ("CLAUDE_CODE_OAUTH_TOKEN".to_string(), "tok-0123456789".to_string());
    let job = Job { id: "t5-freeze-j1", agent: &a, worktree: Some(&wt), job_dir: &job_dir,
        token: &token, model_override: None, proxy_key: "k1", refs: &[], box_socket: None, mcp: None, peers: None };
    let out = run_with_docker(&docker, FAST, &job, "{}", "p", Some(&host), |_, _| {}).await.unwrap();
    assert!(!out.is_error && out.text.as_deref() == Some("saw <redacted>"), "the container got the login, the outcome not: {out:?}");
    let tmux_log = std::fs::read_to_string(bin.join("tmux.log")).unwrap();
    assert!(tmux_log.contains("new-session -d -s dat-job-t5-freeze-j1") && !tmux_log.contains("tok-0123456789"), "{tmux_log}");
    assert!(!std::fs::read_to_string(&log).unwrap().contains("tok-0123456789"));
    assert!(std::fs::read_to_string(job_dir.join("stream.jsonl")).unwrap().contains("saw <redacted>"));
    assert!(!job_dir.join("session").exists(), "the spool (raw output, the env file) goes with the job");
}

#[tokio::test]
async fn the_stderr_of_a_failed_agent_never_holds_its_login() {
    let tmp = tempfile::tempdir().unwrap();
    let (wt, job_dir) = fake_root(tmp.path());
    let (docker, _) = fake_docker(tmp.path(), "", "running");
    // A ChatGPT login is JSON: its tokens are secrets on their own too.
    let auth = r#"{"tokens":{"access_token":"at-0123456789abcdef","account_id":"acc"}}"#;
    std::fs::write(tmp.path().join("on_run"), format!("echo 'login {auth}' >&2; echo 'bearer at-0123456789abcdef' >&2; exit 1")).unwrap();
    let text = run_fake_token(&docker, FAST, &wt, &job_dir, ("CODEX_AUTH_JSON".into(), auth.into())).await.unwrap().text.unwrap();
    assert!(!text.contains("at-0123456789abcdef") && text.contains("login <redacted>") && text.contains("bearer <redacted>"), "{text}");
}

#[tokio::test]
async fn a_worker_jobs_mcp_key_never_reaches_its_transcript_or_result() {
    let tmp = tempfile::tempdir().unwrap();
    let (wt, job_dir) = fake_root(tmp.path());
    let (docker, _) = fake_docker(tmp.path(), "", "running");
    let key = "mcpkey0123456789abcdef";
    std::fs::write(tmp.path().join("on_run"), format!("echo '{{\"env\":\"DAT_MCP_KEY={key}\"}}'; echo 'key {key}' >&2; exit 1")).unwrap();
    let a = agent("rw", &["ro"], &[]);
    let token = ("CLAUDE_CODE_OAUTH_TOKEN".to_string(), "tok-0123456789".to_string());
    let mcp = McpJob { key: key.into(), servers: vec!["loki".into()], endpoint: Some("http://dat-mcp-fwd-ab12:8080".into()), grant: None };
    let job = Job { id: "t5-freeze-j1", agent: &a, worktree: Some(&wt), job_dir: &job_dir,
        token: &token, model_override: None, proxy_key: "k1", refs: &[], box_socket: None, mcp: Some(&mcp), peers: None };
    let mut seen = String::new();
    let out = run_with_docker(&docker, FAST, &job, "{}", "p", None, |l, _| seen.push_str(l)).await.unwrap();
    let transcript = std::fs::read_to_string(job_dir.join("stream.jsonl")).unwrap();
    assert!(transcript.contains("DAT_MCP_KEY=<redacted>") && !transcript.contains(key), "{transcript}");
    assert!(!seen.contains(key), "{seen}");
    let text = out.text.unwrap_or_default();
    assert!(!text.contains(key), "{text}");
}

#[tokio::test]
async fn only_the_end_of_a_long_stderr_is_kept() {
    let tmp = tempfile::tempdir().unwrap();
    let (wt, job_dir) = fake_root(tmp.path());
    let (docker, _) = fake_docker(tmp.path(), "", "running");
    std::fs::write(tmp.path().join("on_run"), "i=0; while [ $i -lt 2000 ]; do echo \"noise line $i\" >&2; i=$((i+1)); done; echo 'the last word' >&2; exit 1").unwrap();
    let text = run_fake(&docker, FAST, &wt, &job_dir).await.unwrap().text.unwrap();
    assert!(text.ends_with("the last word") && !text.contains("noise line 0\n") && text.len() < 2 * STDERR_TAIL, "{text}");
}

#[tokio::test]
async fn the_runs_box_is_frozen_from_the_workspace_check_until_the_agent_runs() {
    let tmp = tempfile::tempdir().unwrap();
    let (wt, job_dir) = fake_root(tmp.path());
    let (docker, log) = fake_docker(tmp.path(), &ours(tmp.path()), "running");
    run_fake(&docker, FAST, &wt, &job_dir).await.unwrap();
    assert_eq!(calls(&log), ["image inspect dat/agent-base".to_string(), box_inspect(), "pause dat-box-K-1".into(),
        "rm -f dat-t5-freeze-j1".into(), "run".into(), "unpause dat-box-K-1".into()]);

    // The box swaps a workspace path for a symlink just before it is frozen: the check,
    // which runs after the pause, sees it; the box is unpaused on the error path too.
    std::fs::remove_file(&log).unwrap();
    std::fs::write(tmp.path().join("on_pause"), format!("rmdir '{0}' && ln -s / '{0}'", wt.join("ro").display())).unwrap();
    let e = run_fake(&docker, FAST, &wt, &job_dir).await.unwrap_err();
    assert!(e.to_string().contains("is a symlink"), "{e}");
    assert_eq!(calls(&log), ["image inspect dat/agent-base".to_string(), box_inspect(), "pause dat-box-K-1".into(), "unpause dat-box-K-1".into()]);
}

#[tokio::test]
async fn only_this_roots_running_box_is_paused() {
    let tmp = tempfile::tempdir().unwrap();
    let (wt, job_dir) = fake_root(tmp.path());
    let root = tmp.path().display();
    for state in [format!("false false {root}"), format!("true true {root}"), "true false /another/root".into()] {
        let (docker, log) = fake_docker(tmp.path(), &state, "running");
        run_fake(&docker, FAST, &wt, &job_dir).await.unwrap();
        assert_eq!(calls(&log), ["image inspect dat/agent-base".to_string(), box_inspect(), "rm -f dat-t5-freeze-j1".into(), "run".into()],
            "box {state}");
        std::fs::remove_file(&log).unwrap();
    }
}

#[tokio::test]
async fn a_box_from_before_the_root_label_is_frozen_but_another_roots_is_not() {
    let tmp = tempfile::tempdir().unwrap();
    let (wt, job_dir) = fake_root(tmp.path());
    // `index` of a missing label prints `<no value>`.
    let id = root_id(tmp.path()).unwrap();
    let (mine, theirs) = (format!("true false {id}\t/moved"), format!("true false another-id\t{}", tmp.path().display()));
    for (state, paused) in [("true false <no value>", true), ("true false ", true), ("true false /another/root", false),
        ("true false <no value>\t<no value>", true), (mine.as_str(), true), (theirs.as_str(), false)] {
        let (docker, log) = fake_docker(tmp.path(), state, "running");
        run_fake(&docker, FAST, &wt, &job_dir).await.unwrap();
        let c = calls(&log);
        assert_eq!(c.contains(&"pause dat-box-K-1".to_string()), paused, "box {state:?}: {c:?}");
        assert_eq!(c.contains(&"unpause dat-box-K-1".to_string()), paused, "box {state:?}: {c:?}");
        std::fs::remove_file(&log).unwrap();
    }
}

#[tokio::test]
async fn a_missing_image_is_pulled_before_the_box_is_frozen() {
    let tmp = tempfile::tempdir().unwrap();
    let (wt, job_dir) = fake_root(tmp.path());
    let (docker, log) = fake_docker(tmp.path(), &ours(tmp.path()), "running");
    std::fs::remove_file(tmp.path().join("image_present")).unwrap();
    run_fake(&docker, FAST, &wt, &job_dir).await.unwrap();
    assert_eq!(calls(&log)[..4], ["image inspect dat/agent-base".to_string(), "pull dat/agent-base".into(), box_inspect(), "pause dat-box-K-1".into()]);
}

#[tokio::test]
async fn an_agent_that_never_starts_is_removed_before_the_box_thaws() {
    let tmp = tempfile::tempdir().unwrap();
    let (wt, job_dir) = fake_root(tmp.path());
    let (docker, log) = fake_docker(tmp.path(), &ours(tmp.path()), "created");
    let limits = FreezeLimits { start: std::time::Duration::from_millis(500), ..FAST };
    let e = run_fake(&docker, limits, &wt, &job_dir).await.unwrap_err();
    assert!(e.to_string().contains("did not start within") && e.to_string().contains("kept frozen until it was removed"), "{e}");
    assert_eq!(calls(&log)[2..], ["pause dat-box-K-1", "rm -f dat-t5-freeze-j1", "run", "rm -f dat-t5-freeze-j1",
        "rm -f dat-t5-freeze-j1", "unpause dat-box-K-1"], "the container goes (twice) before the box thaws");
}

#[tokio::test]
async fn a_cancel_while_the_agent_starts_removes_it_before_the_box_thaws() {
    let tmp = tempfile::tempdir().unwrap();
    let (wt, job_dir) = fake_root(tmp.path());
    let (docker, log) = fake_docker(tmp.path(), &ours(tmp.path()), "created");
    let r = tokio::time::timeout(std::time::Duration::from_millis(800), run_fake(&docker, FAST, &wt, &job_dir)).await;
    assert!(r.is_err(), "cancelled while waiting for the start");
    assert_eq!(calls(&log)[2..], ["pause dat-box-K-1", "rm -f dat-t5-freeze-j1", "run", "rm -f dat-t5-freeze-j1",
        "rm -f dat-t5-freeze-j1", "unpause dat-box-K-1"]);
}

#[tokio::test]
async fn a_cancel_in_the_middle_of_the_pause_still_unpauses() {
    let tmp = tempfile::tempdir().unwrap();
    let (wt, job_dir) = fake_root(tmp.path());
    let (docker, log) = fake_docker(tmp.path(), &ours(tmp.path()), "running");
    std::fs::write(tmp.path().join("on_pause"), "exec sleep 60").unwrap();
    let r = tokio::time::timeout(std::time::Duration::from_millis(500), run_fake(&docker, FAST, &wt, &job_dir)).await;
    assert!(r.is_err());
    assert_eq!(calls(&log)[2..], ["pause dat-box-K-1", "unpause dat-box-K-1"]);
}

#[tokio::test]
async fn hung_docker_calls_fail_the_job_and_the_box_still_thaws() {
    let tmp = tempfile::tempdir().unwrap();
    let (wt, job_dir) = fake_root(tmp.path());
    let short = FreezeLimits { call: std::time::Duration::from_millis(300), ..FAST };
    // A hung pause: the job fails, and the guard (armed before the pause) unpauses.
    let (docker, log) = fake_docker(tmp.path(), &ours(tmp.path()), "running");
    std::fs::write(tmp.path().join("on_pause"), "exec sleep 60").unwrap();
    let t = std::time::Instant::now();
    let e = run_fake(&docker, short, &wt, &job_dir).await.unwrap_err();
    assert!(e.to_string().contains("timed out"), "{e}");
    assert!(t.elapsed() < std::time::Duration::from_secs(5));
    assert_eq!(calls(&log)[2..], ["pause dat-box-K-1", "unpause dat-box-K-1"]);
    // A hung inspect: nothing was paused.
    std::fs::remove_file(&log).unwrap();
    std::fs::write(tmp.path().join("box_state"), "HANG").unwrap();
    let e = run_fake(&docker, short, &wt, &job_dir).await.unwrap_err();
    assert!(e.to_string().contains("timed out"), "{e}");
    assert_eq!(calls(&log), ["image inspect dat/agent-base".to_string(), box_inspect()]);
}

#[tokio::test]
async fn a_pause_that_failed_but_froze_the_box_is_undone() {
    let tmp = tempfile::tempdir().unwrap();
    let (wt, job_dir) = fake_root(tmp.path());
    let (docker, log) = fake_docker(tmp.path(), &ours(tmp.path()), "running");
    std::fs::write(tmp.path().join("on_pause"), format!("echo 'true true {}' > \"$d/box_state\"; exit 1", tmp.path().display())).unwrap();
    run_fake(&docker, FAST, &wt, &job_dir).await.unwrap();
    assert_eq!(calls(&log).last().unwrap(), "unpause dat-box-K-1");
    // A running box that won't pause stops the job (and gets a harmless unpause).
    std::fs::remove_file(&log).unwrap();
    std::fs::write(tmp.path().join("box_state"), ours(tmp.path())).unwrap();
    std::fs::write(tmp.path().join("on_pause"), "exit 1").unwrap();
    let e = run_fake(&docker, FAST, &wt, &job_dir).await.unwrap_err();
    assert!(e.to_string().contains("docker pause dat-box-K-1 failed"), "{e}");
    assert!(!calls(&log).contains(&"run".to_string()));
}

#[test]
fn a_dropped_freeze_unpauses_and_a_hung_unpause_is_killed() {
    let tmp = tempfile::tempdir().unwrap();
    let (docker, log) = fake_docker(tmp.path(), "", "running");
    drop(BoxFreeze { docker: docker.clone(), paused: Some("dat-box-K-1".into()), unpause_limit: FAST.unpause });
    assert_eq!(calls(&log), ["unpause dat-box-K-1"]);
    std::fs::write(tmp.path().join("on_unpause"), "exec sleep 60").unwrap();
    let t = std::time::Instant::now();
    drop(BoxFreeze { docker, paused: Some("dat-box-K-1".into()), unpause_limit: std::time::Duration::from_millis(300) });
    assert!(t.elapsed() < std::time::Duration::from_secs(5), "a hung unpause doesn't hold the thread");
}

#[test]
fn stranded_boxes_of_this_root_are_thawed_unless_a_freeze_holds_them() {
    let tmp = tempfile::tempdir().unwrap();
    let (docker, log) = fake_docker(tmp.path(), "", "running");
    let root = tmp.path().display().to_string();
    let id = root_id(tmp.path()).unwrap();
    std::fs::write(tmp.path().join("ps_out"), format!(
        "dat-box-T5-THAW-A\t\t{root}\ndat-box-T5-THAW-B\t\t{root}\ndat-box-T5-THAW-C\t\t/another/root\ndat-box-T5-THAW-D\t\t\n\
         dat-box-T5-THAW-E\t<no value>\t<no value>\ndat-box-T5-THAW-F\tanother-id\t{root}\ndat-box-T5-THAW-G\t{id}\t/moved\n")).unwrap();
    ACTIVE_FREEZES.lock().unwrap().insert("dat-box-T5-THAW-B".into());
    let thawed = thaw_stranded_with(&docker, tmp.path(), true, FAST.call);
    ACTIVE_FREEZES.lock().unwrap().remove("dat-box-T5-THAW-B");
    assert_eq!(thawed, ["dat-box-T5-THAW-A", "dat-box-T5-THAW-D", "dat-box-T5-THAW-E", "dat-box-T5-THAW-G"]);
    let unpauses: Vec<_> = calls(&log).into_iter().filter(|c| c.starts_with("unpause")).collect();
    assert_eq!(unpauses, ["unpause dat-box-T5-THAW-A", "unpause dat-box-T5-THAW-D", "unpause dat-box-T5-THAW-E", "unpause dat-box-T5-THAW-G"]);
    assert!(calls(&log)[0].starts_with("ps --filter label=dat.box --filter status=paused"), "{:?}", calls(&log));
    // A worker daemon leaves unlabelled boxes alone.
    std::fs::remove_file(&log).unwrap();
    assert_eq!(thaw_stranded_with(&docker, tmp.path(), false, FAST.call), ["dat-box-T5-THAW-A", "dat-box-T5-THAW-B", "dat-box-T5-THAW-G"]);
}

#[test]
fn a_root_id_is_made_once_and_decides_alone() {
    let tmp = tempfile::tempdir().unwrap();
    let id = root_id(tmp.path()).unwrap();
    assert_eq!(id.len(), 32);
    assert_eq!(root_id(tmp.path()).unwrap(), id, "made once");
    let path = tmp.path().display().to_string();
    assert_eq!(root_match(tmp.path(), &id, "/elsewhere"), RootMatch::Ours);
    assert_eq!(root_match(tmp.path(), "another-roots-id", &path), RootMatch::Theirs, "same path, other root");
    assert_eq!(root_match(tmp.path(), "", &format!("{path}/")), RootMatch::Ours);
    assert_eq!(root_match(tmp.path(), "<no value>", "<no value>"), RootMatch::Unlabelled);
    let rel = tmp.path().file_name().unwrap().to_str().unwrap().to_string();
    assert_eq!(root_match(tmp.path(), "", &rel), RootMatch::Theirs, "a relative path never matches");
    let a = root_labels(tmp.path()).join(" ");
    assert!(a.contains(&format!("--label dat.root-id={id}")) && a.contains(&format!("--label dat.root={path}")), "{a}");
}

#[tokio::test]
async fn a_freeze_whose_unpause_finds_the_box_not_paused_is_no_longer_active() {
    let tmp = tempfile::tempdir().unwrap();
    let (docker, log) = fake_docker(tmp.path(), &ours(tmp.path()), "running");
    std::fs::write(tmp.path().join("on_unpause"), "echo 'Error: container is not paused' >&2; exit 1").unwrap();
    let f = BoxFreeze::pause(&docker, "dat-box-T5-NP", &tmp.path().display().to_string(), FAST).await.unwrap();
    assert!(ACTIVE_FREEZES.lock().unwrap().contains("dat-box-T5-NP"));
    drop(f);
    assert!(calls(&log).contains(&"unpause dat-box-T5-NP".to_string()));
    assert!(!ACTIVE_FREEZES.lock().unwrap().contains("dat-box-T5-NP"), "a late pause is left to the next reap");
}

#[tokio::test]
async fn only_token_variables_go_into_the_docker_env() {
    let a = agent("none", &[], &[]);
    for var in ["LD_PRELOAD", "PATH", ""] {
        let token = (var.to_string(), "v".to_string());
        let job = Job { id: "j1", agent: &a, worktree: None, job_dir: Path::new("/nonexistent/data/jobs/j1"),
            token: &token, model_override: None, proxy_key: "k1", refs: &[], box_socket: None, mcp: None, peers: None };
        let e = run_with(&job, "{}", "p", |_, _| {}).await.unwrap_err();
        assert!(e.to_string().contains("token variable"), "{var}: {e}");
    }
}
