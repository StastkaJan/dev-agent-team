//! `dat worker rpc` and `dat worker daemon` as processes (spec §4.1). Its presence also makes
//! cargo build target/debug/dat, which unit tests use as the git tunnel's git-pipe.

use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

const DAT: &str = env!("CARGO_BIN_EXE_dat");
const HELLO: &str = r#"{"op":"hello","version":6,"client":"test"}"#;

/// A `PATH` whose `docker` (in `dir`) does nothing: the daemons these tests start must never
/// touch the host's Docker.
fn fake_docker_path(dir: &Path) -> String {
    let script = dir.join("docker");
    std::fs::write(&script, "#!/bin/sh\nexit 0\n").unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    format!("{}:{}", dir.display(), std::env::var("PATH").unwrap_or_default())
}

fn dat(root: &Path, path: &str) -> Command {
    let mut c = Command::new(DAT);
    c.arg("--root").arg(root).env("PATH", path);
    c
}

struct Pipe {
    child: Child,
    stdin: ChildStdin,
    out: BufReader<ChildStdout>,
}

impl Pipe {
    fn open(root: &Path, path: &str) -> Pipe {
        let mut child = dat(root, path).args(["worker", "rpc"])
            .stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
        let stdin = child.stdin.take().unwrap();
        let out = BufReader::new(child.stdout.take().unwrap());
        Pipe { child, stdin, out }
    }

    fn ask(&mut self, line: &str) -> serde_json::Value {
        writeln!(self.stdin, "{line}").unwrap();
        self.stdin.flush().unwrap();
        let mut reply = String::new();
        self.out.read_line(&mut reply).unwrap();
        serde_json::from_str(&reply).unwrap_or_else(|e| panic!("{reply:?}: {e}"))
    }

    fn close(mut self) {
        drop(self.stdin);
        assert!(self.child.wait().unwrap().success());
    }
}

/// Stops the daemon a test started, also when the test fails.
struct StopDaemon<'a>(&'a Path);

impl Drop for StopDaemon<'_> {
    fn drop(&mut self) {
        if let Ok(pid) = std::fs::read_to_string(self.0.join("data/worker/daemon.pid")) {
            let _ = Command::new("kill").arg(pid.trim()).status();
        }
    }
}

#[test]
fn rpc_starts_the_daemon_on_demand_and_reuses_it() {
    let tmp = tempfile::tempdir().unwrap();
    let path = fake_docker_path(tmp.path());
    // A space in the root: paths travel as argv, never through a shell.
    let root = tmp.path().join("worker root");
    let _stop = StopDaemon(&root);
    let mut p = Pipe::open(&root, &path);
    let hello = p.ask(HELLO);
    assert_eq!(hello["ok"]["version"], 6, "{hello}");
    assert_eq!(p.ask(r#"{"ping":7}"#), serde_json::json!({"pong": 7}));
    p.close();
    let pid = std::fs::read_to_string(root.join("data/worker/daemon.pid")).unwrap();
    use std::os::unix::fs::PermissionsExt;
    let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&root.join("data/worker/daemon.sock")), 0o600);
    assert_eq!(mode(&root.join("data/worker")), 0o700);
    // The daemon outlived the pipe (an SSH drop kills only the pipe); the next pipe reaches it.
    let mut p = Pipe::open(&root, &path);
    assert_eq!(p.ask(HELLO)["ok"]["version"], 6);
    p.close();
    assert_eq!(std::fs::read_to_string(root.join("data/worker/daemon.pid")).unwrap(), pid);
}

#[test]
fn a_second_daemon_on_the_same_root_exits() {
    let tmp = tempfile::tempdir().unwrap();
    let path = fake_docker_path(tmp.path());
    let root = tmp.path().join("root");
    let _stop = StopDaemon(&root);
    let mut p = Pipe::open(&root, &path);
    p.ask(HELLO);
    let out = dat(&root, &path).args(["worker", "daemon"]).output().unwrap();
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("already runs"), "{}", String::from_utf8_lossy(&out.stderr));
    p.close();
}

#[test]
fn root_is_a_global_flag() {
    let tmp = tempfile::tempdir().unwrap();
    let path = fake_docker_path(tmp.path());
    let root = tmp.path().join("root");
    let _stop = StopDaemon(&root);
    // Spec §4.1 spells it `dat worker rpc --root <dir>`.
    let mut child = Command::new(DAT).args(["worker", "rpc", "--root"]).arg(&root).env("PATH", &path)
        .stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
    let mut stdin = child.stdin.take().unwrap();
    writeln!(stdin, "{HELLO}").unwrap();
    let mut reply = String::new();
    BufReader::new(child.stdout.take().unwrap()).read_line(&mut reply).unwrap();
    assert!(reply.contains(r#""version":6"#), "{reply}");
    drop(stdin);
    assert!(child.wait().unwrap().success());
    assert!(root.join("data/worker/daemon.pid").exists());
}

#[test]
fn worker_processes_need_a_root() {
    for cmd in ["daemon", "rpc", "setup-image dat/box 0123456789abcdef", "setup-labels"] {
        let out = Command::new(DAT).arg("worker").args(cmd.split(' ')).env_remove("DAT_ROOT").stdin(Stdio::null()).output().unwrap();
        assert!(!out.status.success(), "{cmd}");
        assert!(String::from_utf8_lossy(&out.stderr).contains("needs --root"), "{cmd}: {}", String::from_utf8_lossy(&out.stderr));
    }
}

#[test]
fn worker_help_hides_the_git_pipe_and_setup_image() {
    let out = Command::new(DAT).args(["worker", "--help"]).output().unwrap();
    let help = String::from_utf8_lossy(&out.stdout);
    assert!(help.contains("daemon") && help.contains("rpc"), "{help}");
    assert!(!help.lines().any(|l| l.trim_start().starts_with("relay ")) && !help.contains("git-pipe") && !help.contains("setup-image") && !help.contains("setup-labels"), "{help}");
}

#[test]
fn connector_relay_help_lists_token() {
    let out = Command::new(DAT).args(["worker", "connector", "relay", "--help"]).output().unwrap();
    let help = String::from_utf8_lossy(&out.stdout);
    for cmd in ["init", "token", "show"] {
        assert!(help.lines().any(|l| l.trim_start().starts_with(cmd)), "{cmd}: {help}");
    }
    let out = Command::new(DAT).args(["worker", "connector", "relay", "init", "--help"]).output().unwrap();
    let help = String::from_utf8_lossy(&out.stdout);
    assert!(help.contains("--token-file"), "{help}");
}

/// A laptop bundle with profile `t`, whose local layer is `local`.
fn laptop(dir: &Path, local: &str) -> std::path::PathBuf {
    let l = dir.join("laptop");
    std::fs::create_dir_all(l.join("profiles/default")).unwrap();
    std::fs::write(l.join("profiles/default/profile.yaml"),
        "tracker: {kind: local, trigger_keyword: '@claude'}\nvcs_defaults: {branch: 'w-{{issue_key}}'}\nplan_review: {max_chunks: 3}\n").unwrap();
    std::fs::create_dir_all(l.join("config/local/t")).unwrap();
    std::fs::write(l.join("config/active_profile"), "t").unwrap();
    std::fs::write(l.join("config/local/t/profile.yaml"), local).unwrap();
    l
}

/// `laptop` with worker `loop`: `dat worker rpc` on `worker`, no ssh.
fn loopback(dir: &Path, worker: &Path) -> std::path::PathBuf {
    laptop(dir, &format!("workers:\n  loop:\n    root: {w}\n    command: [{DAT}, worker, rpc, --root, {w}]\n", w = worker.display()))
}

#[test]
fn doctor_and_stack_ls_include_the_workers() {
    let tmp = tempfile::tempdir().unwrap();
    let path = fake_docker_path(tmp.path());
    let w = tmp.path().join("worker");
    let _stop = StopDaemon(&w);
    let l = loopback(tmp.path(), &w);
    let doc = dat(&l, &path).env_remove("DAT_PROFILE").arg("doctor").output().unwrap();
    let out = String::from_utf8_lossy(&doc.stdout);
    assert!(out.contains("Worker loop"), "{out}{}", String::from_utf8_lossy(&doc.stderr));
    let ls = dat(&l, &path).env_remove("DAT_PROFILE").args(["stack", "ls"]).output().unwrap();
    assert!(ls.status.success(), "{}", String::from_utf8_lossy(&ls.stderr));
    assert!(String::from_utf8_lossy(&ls.stdout).lines().any(|l| l.starts_with("loop: budget ")), "{}", String::from_utf8_lossy(&ls.stdout));
}

#[test]
fn dat_reports_its_version() {
    let v = version();
    let (crate_version, build) = v.split_once('+').unwrap_or_else(|| panic!("no build digest: {v}"));
    assert_eq!(crate_version, env!("CARGO_PKG_VERSION"));
    assert!(build.len() == 16 && build.bytes().all(|b| b.is_ascii_hexdigit()), "{v}");
}

/// What `dat --version` prints, without the `dat ` prefix.
fn version() -> String {
    let out = Command::new(DAT).arg("--version").output().unwrap();
    String::from_utf8_lossy(&out.stdout).trim().strip_prefix("dat ").unwrap().to_string()
}

#[test]
fn status_and_check_reach_a_loopback_worker() {
    let tmp = tempfile::tempdir().unwrap();
    let path = fake_docker_path(tmp.path());
    let w = tmp.path().join("worker");
    let _stop = StopDaemon(&w);
    let l = loopback(tmp.path(), &w);
    let out = dat(&l, &path).env_remove("DAT_PROFILE").args(["worker", "status", "--json"]).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v[0]["name"], "loop");
    assert_eq!(v[0]["reachable"], true, "{v}");
    assert_eq!(v[0]["capacity"]["version"], version().as_str());
    assert!(v[0]["capacity"]["docker"].is_null(), "the fake docker reports no server: {v}");
    assert!(v[0]["capacity"].get("id").is_none(), "the ask's id stays internal: {v}");
    let out = dat(&l, &path).env_remove("DAT_PROFILE").args(["worker", "check", "--json", "loop"]).output().unwrap();
    assert!(out.status.success(), "--json reports failures in its output: {}", String::from_utf8_lossy(&out.stderr));
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["ok"], false, "no Docker on this worker: {v}");
    assert_eq!(v["checks"][0]["name"], "Connection");
    assert_eq!(v["checks"][0]["ok"], true, "{v}");
    assert!(v["checks"].as_array().unwrap().iter().any(|c| c["name"] == "Docker" && c["ok"] == false), "{v}");
    let human = dat(&l, &path).env_remove("DAT_PROFILE").args(["worker", "check", "loop"]).output().unwrap();
    assert_eq!(human.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&human.stdout).contains("FIX  Docker"), "{}", String::from_utf8_lossy(&human.stdout));
}

#[test]
fn a_repo_the_worker_cannot_take_leaves_status_for_the_others() {
    let tmp = tempfile::tempdir().unwrap();
    let path = fake_docker_path(tmp.path());
    let w = tmp.path().join("worker");
    let _stop = StopDaemon(&w);
    let l = loopback(tmp.path(), &w);
    let many: Vec<String> = (0..33).map(|i| format!("p{i}")).collect();
    std::fs::write(l.join("config/local/t/repos.yaml"), format!(
        "calc: {{vcs: local, source: /x}}\n\
         reg: {{vcs: local, source: /y, stack: {{dockerfile: Dockerfile, preload_images: ['registry.local:5000/team/redis']}}}}\n\
         many: {{vcs: local, source: /z, stack: {{dockerfile: Dockerfile, preload_images: [{}]}}}}\n", many.join(", "))).unwrap();
    let out = dat(&l, &path).env_remove("DAT_PROFILE").args(["worker", "status", "--json"]).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(v[0]["error"].is_null(), "{v}");
    let repos = &v[0]["capacity"]["repos"];
    assert!(repos["calc"].is_object(), "the worker judged calc: {v}");
    assert_eq!((repos["reg"]["ok"].clone(), repos["many"]["ok"].clone()), (serde_json::json!(false), serde_json::json!(false)), "{v}");
    let check = dat(&l, &path).env_remove("DAT_PROFILE").args(["worker", "check", "--json", "loop"]).output().unwrap();
    let c: serde_json::Value = serde_json::from_slice(&check.stdout).unwrap();
    assert!(c["checks"].as_array().unwrap().iter().any(|r| r["name"] == "Repo calc"), "{c}");
}

#[test]
fn worker_add_drain_rm_keep_the_rest_of_the_file() {
    let tmp = tempfile::tempdir().unwrap();
    let path = fake_docker_path(tmp.path());
    let head = "# my settings\nboxes:\n  max: 1 # one box\n";
    let l = laptop(tmp.path(), head);
    let run = |args: &[&str]| {
        let o = dat(&l, &path).env_remove("DAT_PROFILE").args(args).output().unwrap();
        assert!(o.status.success(), "{args:?}: {}", String::from_utf8_lossy(&o.stderr));
        String::from_utf8_lossy(&o.stdout).into_owned()
    };
    let file = || std::fs::read_to_string(l.join("config/local/t/profile.yaml")).unwrap();
    run(&["worker", "add", "desk", "--ssh", "mrc@desk.lan", "--worker-root", "~/dat-worker", "--jobs", "2"]);
    run(&["worker", "drain", "desk"]);
    assert!(file().starts_with(head), "{}", file());
    let list: serde_json::Value = serde_json::from_str(&run(&["worker", "list", "--json"])).unwrap();
    assert_eq!((list["workers"][0]["drain"].clone(), list["workers"][0]["jobs"].clone()), (serde_json::json!(true), serde_json::json!(2)));
    assert!(run(&["worker", "list"]).contains("desk"));
    let bad = dat(&l, &path).env_remove("DAT_PROFILE").args(["worker", "add", "x", "--ssh", "nohost", "--worker-root", "~/w"]).output().unwrap();
    assert!(!bad.status.success() && String::from_utf8_lossy(&bad.stderr).contains("user@host"));
    run(&["worker", "rm", "desk"]);
    assert!(file().starts_with(head) && !file().contains("desk"), "{}", file());
}

/// A ustar of one `Dockerfile` (what `setup::ustar` writes), built here with `tar`.
fn context_tar(dir: &Path) -> Vec<u8> {
    let ctx = dir.join("ctx");
    std::fs::create_dir_all(&ctx).unwrap();
    std::fs::write(ctx.join("Dockerfile"), "FROM alpine:3.20\n").unwrap();
    let out = Command::new("tar").args(["--format=ustar", "-cf", "-", "-C"]).arg(&ctx).arg("Dockerfile").output().unwrap();
    assert!(out.status.success());
    out.stdout
}

/// The worker's digest of `bytes` (FNV-1a 64, hex), as `worker::digest`.
fn digest(bytes: &[u8]) -> String {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in bytes {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x100000001b3);
    }
    format!("{h:016x}")
}

#[test]
fn setup_image_builds_from_stdin_and_streams_the_build() {
    let tmp = tempfile::tempdir().unwrap();
    let bin = tmp.path().join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let docker = bin.join("docker");
    std::fs::write(&docker, "#!/bin/sh\nd=$(dirname \"$0\")\necho \"$*\" >> \"$d/docker.log\"\ncat > /dev/null\necho '#1 step one'\nexit ${FAIL:-0}\n").unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&docker, std::fs::Permissions::from_mode(0o755)).unwrap();
    let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap_or_default());
    let w = tmp.path().join("worker");
    let tar = context_tar(tmp.path());
    let d = digest(&tar);
    let run = |image: &str, digest: &str, fail: &str| {
        let mut child = dat(&w, &path).args(["worker", "setup-image", image, digest]).env("FAIL", fail)
            .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
        let _ = child.stdin.take().unwrap().write_all(&tar);
        child.wait_with_output().unwrap()
    };
    let out = run("dat/proxy", &d, "0");
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(String::from_utf8_lossy(&out.stdout), "#1 step one\n");
    let log = std::fs::read_to_string(bin.join("docker.log")).unwrap();
    assert!(log.contains(&format!("--label dat.setup={d} ")) && log.trim_end().ends_with("-t dat/proxy -"), "{log}");
    let out = run("dat/proxy", &d, "1");
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("docker build of dat/proxy failed"), "{}", String::from_utf8_lossy(&out.stderr));
    let out = run("atlas-app", &d, "0");
    assert!(!out.status.success() && String::from_utf8_lossy(&out.stderr).contains("not one of dat's images"));
    let out = run("dat/proxy", "0123456789abcdef", "0");
    assert!(!out.status.success() && String::from_utf8_lossy(&out.stderr).contains("doesn't match its digest"));
}

#[test]
fn setup_reaches_a_loopback_worker_and_says_what_it_cannot_fix() {
    let tmp = tempfile::tempdir().unwrap();
    let path = fake_docker_path(tmp.path());
    let w = tmp.path().join("worker");
    let _stop = StopDaemon(&w);
    let l = loopback(tmp.path(), &w);
    let out = dat(&l, &path).env_remove("DAT_PROFILE").args(["worker", "setup", "--json", "loop"]).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    let lines: Vec<serde_json::Value> = text.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    let last = |step: &str| lines.iter().rev().find(|v| v["step"] == step).unwrap_or_else(|| panic!("no {step} in {text}")).clone();
    assert_eq!(last("shell")["state"], "ok", "{text}");
    assert_eq!(last("dat")["state"], "ok", "the loopback runs this very dat: {text}");
    assert_eq!(last("daemon")["state"], "ok", "{text}");
    assert_eq!(last("Docker")["state"], "fail", "{text}");
    assert_eq!(last("images")["state"], "fail", "{text}");
    assert_eq!(last("systemd")["state"], "info", "{text}");
    assert_eq!(lines.last().unwrap(), &serde_json::json!({"done": true, "ok": false}));
    assert!(w.join("data/worker/daemon.pid").exists(), "setup started the daemon");
}

/// A `docker` in `bin` that answers as Docker 28 with no images, logs each call, and builds
/// whatever it is given; a build fails while `bin/fail` exists.
fn building_docker(bin: &Path) -> String {
    std::fs::create_dir_all(bin).unwrap();
    let docker = bin.join("docker");
    std::fs::write(&docker, "#!/bin/sh\nd=$(dirname \"$0\")\necho \"$*\" >> \"$d/docker.log\"\n\
        case \"$1\" in version) echo 28.0.0;; info) echo '{}';; build) cat > /dev/null; [ -e \"$d/fail\" ] && exit 1;; esac\nexit 0\n").unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&docker, std::fs::Permissions::from_mode(0o755)).unwrap();
    format!("{}:{}", bin.display(), std::env::var("PATH").unwrap_or_default())
}

/// This checkout's image contexts in laptop root `l`, and stand-in dat-proxy and dat-mcp binaries.
fn laptop_images(l: &Path) {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../images");
    for f in ["box/Dockerfile", "egress/Dockerfile", "agent-base/Dockerfile", "agent-base/dat-box", "agent-playwright/Dockerfile", "agent-playwright/browser.mjs", "agent-playwright/browser.test.mjs", "proxy/prebuilt.Dockerfile", "mcp/prebuilt.Dockerfile"] {
        let to = l.join("images").join(f);
        std::fs::create_dir_all(to.parent().unwrap()).unwrap();
        std::fs::copy(src.join(f), &to).unwrap();
    }
    std::fs::write(l.join("images/proxy/dat-proxy"), b"proxy").unwrap();
    std::fs::write(l.join("images/mcp/dat-mcp"), b"mcp").unwrap();
}

#[test]
fn setup_builds_images_before_it_restarts_the_daemon() {
    let tmp = tempfile::tempdir().unwrap();
    let bin = tmp.path().join("bin");
    let path = building_docker(&bin);
    let w = tmp.path().join("worker");
    let _stop = StopDaemon(&w);
    let l = loopback(tmp.path(), &w);
    laptop_images(&l);
    let setup = |extra: &[&str]| -> Vec<serde_json::Value> {
        let out = dat(&l, &path).env_remove("DAT_PROFILE").args(["worker", "setup", "--json"]).args(extra).arg("loop").output().unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).lines().map(|l| serde_json::from_str(l).unwrap()).collect()
    };
    let pid = || std::fs::read_to_string(w.join("data/worker/daemon.pid")).unwrap().trim().to_string();
    let at = |lines: &[serde_json::Value], f: &dyn Fn(&serde_json::Value) -> bool| lines.iter().position(f);
    let stopped = |v: &serde_json::Value| v["step"] == "daemon" && v["detail"] == "stopped the old daemon";
    let first = setup(&[]);
    assert!(at(&first, &stopped).is_none(), "no daemon ran: {first:?}");
    let a = pid();
    // dat is current on the worker (the loopback runs this very dat) and so is its daemon.
    let again = setup(&[]);
    assert!(at(&again, &stopped).is_none(), "a current idle daemon stays: {again:?}");
    assert_eq!(pid(), a);
    // A build that fails: setup fails and leaves the old daemon running.
    std::fs::write(bin.join("fail"), b"").unwrap();
    let failed = setup(&["--restart"]);
    assert!(at(&failed, &stopped).is_none(), "{failed:?}");
    assert!(failed.iter().any(|v| v["step"] == "image dat/agent-base" && v["state"] == "fail"), "{failed:?}");
    assert!(failed.iter().any(|v| v["step"] == "daemon" && v["state"] == "warn"
        && v["detail"].as_str().unwrap().contains("kept the old daemon")), "{failed:?}");
    assert_eq!(failed.last().unwrap(), &serde_json::json!({"done": true, "ok": false}));
    assert_eq!(pid(), a, "the old daemon still runs");
    // Builds that work: every image is built before the daemon restarts.
    std::fs::remove_file(bin.join("fail")).unwrap();
    let restarted = setup(&["--restart"]);
    let stop = at(&restarted, &stopped).unwrap_or_else(|| panic!("{restarted:?}"));
    for image in ["dat/box", "dat/egress", "dat/proxy", "dat/mcp", "dat/agent-base", "dat/agent-playwright"] {
        let step = format!("image {image}");
        let built = at(&restarted, &|v| v["step"] == step.as_str() && v["detail"] == "built").unwrap_or_else(|| panic!("{restarted:?}"));
        assert!(built < stop, "images first: {restarted:?}");
    }
    let b = pid();
    assert_ne!(a, b, "--restart restarts it although no dat was copied");
    let alive = |p: &str| Command::new("kill").args(["-0", p]).stderr(Stdio::null()).status().unwrap().success();
    assert!(!alive(&a) && alive(&b));
    // An image this laptop has no context for fails its step, but runs aren't judged by it:
    // the restart goes ahead.
    std::fs::remove_dir_all(l.join("images/agent-playwright")).unwrap();
    let partial = setup(&["--restart"]);
    assert!(partial.iter().any(|v| v["step"] == "image dat/agent-playwright" && v["state"] == "fail"), "{partial:?}");
    assert!(at(&partial, &stopped).is_some(), "{partial:?}");
    assert_ne!(pid(), b);
}

#[test]
fn setup_in_check_mode_reports_stale_images_and_builds_none() {
    let tmp = tempfile::tempdir().unwrap();
    let bin = tmp.path().join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    // Docker 28 with no images; every call is logged, and a build would be too.
    let docker = bin.join("docker");
    std::fs::write(&docker, "#!/bin/sh\nd=$(dirname \"$0\")\necho \"$*\" >> \"$d/docker.log\"\n\
        case \"$1\" in version) echo 28.0.0;; info) echo '{}';; build) cat > /dev/null;; esac\nexit 0\n").unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&docker, std::fs::Permissions::from_mode(0o755)).unwrap();
    let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap_or_default());
    let w = tmp.path().join("worker");
    let _stop = StopDaemon(&w);
    let l = loopback(tmp.path(), &w);
    // This checkout's image contexts, and stand-in dat-proxy and dat-mcp binaries.
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../images");
    for f in ["box/Dockerfile", "egress/Dockerfile", "agent-base/Dockerfile", "agent-base/dat-box", "proxy/prebuilt.Dockerfile", "mcp/prebuilt.Dockerfile"] {
        let to = l.join("images").join(f);
        std::fs::create_dir_all(to.parent().unwrap()).unwrap();
        std::fs::copy(src.join(f), &to).unwrap();
    }
    std::fs::write(l.join("images/proxy/dat-proxy"), b"proxy").unwrap();
    std::fs::write(l.join("images/mcp/dat-mcp"), b"mcp").unwrap();
    let out = dat(&l, &path).env_remove("DAT_PROFILE").args(["worker", "setup", "--json", "--images", "check", "loop"]).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    let lines: Vec<serde_json::Value> = text.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    assert_eq!(lines.iter().rev().find(|v| v["step"] == "Docker").unwrap()["state"], "ok", "{text}");
    for image in ["dat/box", "dat/egress", "dat/proxy", "dat/mcp", "dat/agent-base"] {
        let step = format!("image {image}");
        let rows: Vec<_> = lines.iter().filter(|v| v["step"] == step.as_str()).collect();
        assert_eq!(rows.len(), 1, "one row, no build: {text}");
        assert_eq!(rows[0]["state"], "warn", "{text}");
        assert!(rows[0]["detail"].as_str().unwrap().contains("--images build"), "{text}");
    }
    assert!(!lines.iter().any(|v| v.get("log").is_some()), "{text}");
    let log = std::fs::read_to_string(bin.join("docker.log")).unwrap();
    assert!(log.contains("version") && !log.lines().any(|l| l.starts_with("build")), "{log}");
}

#[test]
fn setup_image_stops_the_build_when_nobody_reads_it() {
    let tmp = tempfile::tempdir().unwrap();
    let bin = tmp.path().join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let docker = bin.join("docker");
    // A build that talks forever; it writes its pid first.
    std::fs::write(&docker, "#!/bin/sh\nd=$(dirname \"$0\")\necho $$ > \"$d/docker.pid\"\ncat > /dev/null\n\
        while :; do echo '#1 still building'; sleep 0.05; done\n").unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&docker, std::fs::Permissions::from_mode(0o755)).unwrap();
    let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap_or_default());
    let w = tmp.path().join("worker");
    let tar = context_tar(tmp.path());
    let mut child = dat(&w, &path).args(["worker", "setup-image", "dat/box", &digest(&tar)])
        .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().unwrap();
    child.stdin.take().unwrap().write_all(&tar).unwrap();
    let mut out = BufReader::new(child.stdout.take().unwrap());
    let mut line = String::new();
    out.read_line(&mut line).unwrap();
    assert_eq!(line, "#1 still building\n");
    drop(out);
    let pid = std::fs::read_to_string(bin.join("docker.pid")).unwrap().trim().to_string();
    let kill_docker = || Command::new("kill").args(["-KILL", &pid]).stderr(Stdio::null()).status();
    let start = std::time::Instant::now();
    let status = loop {
        if let Some(s) = child.try_wait().unwrap() {
            break s;
        }
        if start.elapsed() > std::time::Duration::from_secs(10) {
            let _ = child.kill();
            let _ = kill_docker();
            panic!("setup-image kept building with nobody reading");
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    };
    assert!(!status.success());
    std::thread::sleep(std::time::Duration::from_millis(200));
    let alive = Command::new("kill").args(["-0", &pid]).stderr(Stdio::null()).status().unwrap().success();
    if alive {
        let _ = kill_docker();
    }
    assert!(!alive, "docker build was killed");
}

#[test]
fn images_not_built_from_this_laptop_are_stale_and_the_worker_unavailable() {
    let tmp = tempfile::tempdir().unwrap();
    let bin = tmp.path().join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    // Docker 28 with dat/agent-base and dat/box, both labelled from another context.
    let docker = bin.join("docker");
    std::fs::write(&docker, "#!/bin/sh\ncase \"$1\" in version) echo 28.0.0;; info) echo '{}';; \
        images) echo dat/agent-base:latest; echo dat/box:latest;; image) shift 4; for i in \"$@\"; do echo 0123456789abcdef; done;; esac\nexit 0\n").unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&docker, std::fs::Permissions::from_mode(0o755)).unwrap();
    let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap_or_default());
    let w = tmp.path().join("worker");
    let _stop = StopDaemon(&w);
    let l = loopback(tmp.path(), &w);
    let hosts = || {
        let out = dat(&l, &path).env_remove("DAT_PROFILE").args(["hosts", "--json"]).output().unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        serde_json::from_slice::<serde_json::Value>(&out.stdout).unwrap()["hosts"][1].clone()
    };
    // Without images/ this laptop can't tell: nothing is stale.
    let out = dat(&l, &path).env_remove("DAT_PROFILE").args(["worker", "status", "--json"]).output().unwrap();
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(v[0].get("stale_images").is_none(), "{v}");
    assert!(hosts().get("unavailable").is_none());
    laptop_images(&l);
    let out = dat(&l, &path).env_remove("DAT_PROFILE").args(["worker", "status", "--json"]).output().unwrap();
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v[0]["stale_images"], serde_json::json!(["dat/box", "dat/egress", "dat/proxy", "dat/mcp", "dat/agent-base", "dat/agent-playwright"]), "{v}");
    let human = dat(&l, &path).env_remove("DAT_PROFILE").args(["worker", "status", "loop"]).output().unwrap();
    assert!(String::from_utf8_lossy(&human.stdout).contains("stale images: dat/box, dat/egress"), "{}", String::from_utf8_lossy(&human.stdout));
    let check = dat(&l, &path).env_remove("DAT_PROFILE").args(["worker", "check", "--json", "loop"]).output().unwrap();
    let c: serde_json::Value = serde_json::from_slice(&check.stdout).unwrap();
    let row = |name: &str| c["checks"].as_array().unwrap().iter().find(|r| r["name"] == name).unwrap_or_else(|| panic!("{c}")).clone();
    assert_eq!(row("Image dat/agent-base")["ok"], false, "{c}");
    assert!(row("Image dat/agent-base")["detail"].as_str().unwrap().starts_with("stale: "), "{c}");
    assert!(row("Image dat/egress")["detail"].as_str().unwrap().starts_with("missing"), "{c}");
    // A run there (no repository with `stack:`, no agents.yaml) needs dat/agent-base and dat/proxy.
    assert_eq!(hosts()["unavailable"],
        "images out of date on loop (dat/proxy: this laptop's dat-proxy changed, dat/agent-base) — run `dat worker setup loop`");
    let human = dat(&l, &path).env_remove("DAT_PROFILE").arg("hosts").output().unwrap();
    assert!(String::from_utf8_lossy(&human.stdout).contains("loop (unavailable: images out of date on loop"), "{}", String::from_utf8_lossy(&human.stdout));
}

#[test]
fn release_info_says_what_this_build_speaks_and_trusts() {
    let out = Command::new(DAT).args(["worker", "release-info"]).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["proto"], 6, "worker::proto::VERSION");
    assert_eq!(v["arch"], std::env::consts::ARCH);
    assert!(v["release"].is_null() || v["release"].is_string());
    assert!(v["release_raw"].is_null() || v["release_raw"].is_string());
    assert!(v["keys"].is_array() && v["test_key"].is_boolean());
}

#[test]
fn release_verify_refuses_an_unsigned_manifest() {
    let d = tempfile::tempdir().unwrap();
    std::fs::write(d.path().join("m.json"), "{}").unwrap();
    std::fs::write(d.path().join("m.sig"), "not a signature").unwrap();
    let out = Command::new(DAT)
        .args(["worker", "release-verify"])
        .arg(d.path().join("m.json"))
        .arg(d.path().join("m.sig"))
        .arg("0.1.0")
        .output()
        .unwrap();
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("release key") || err.contains("signature"), "refused by the verifier, not by clap: {err}");

    let out = Command::new(DAT)
        .args(["worker", "release-verify"])
        .arg(d.path().join("m.json"))
        .arg(d.path().join("m.sig"))
        .arg("0.1.0")
        .arg("--tarball")
        .arg(d.path().join("t.tar.gz"))
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success() && (err.contains("release key") || err.contains("signature")), "--tarball is accepted: {err}");
}

#[test]
fn release_policy_reads_the_trees_policy_as_the_updater_does() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let run = |root: &std::path::Path, v: &str| Command::new(DAT).args(["worker", "release-policy"]).arg(root).arg(v).output().unwrap();
    let out = run(&root, "0.1.0");
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!((v["auto"].as_bool(), v["rollback_to_previous"].as_bool()), (Some(true), Some(true)));
    let d = tempfile::tempdir().unwrap();
    std::fs::create_dir(d.path().join("release")).unwrap();
    std::fs::write(d.path().join("release/policy.json"), r#"{"min_updater":"0.0.0","not_auto":{"v0.3.0":"typo"}}"#).unwrap();
    let bad = run(d.path(), "0.3.0");
    assert!(!bad.status.success() && String::from_utf8_lossy(&bad.stderr).contains("v0.3.0"));
    std::fs::write(d.path().join("release/policy.json"), r#"{"min_updater":"0.0.0","not_auto":{"0.3.0":"fmt"}}"#).unwrap();
    let v: serde_json::Value = serde_json::from_slice(&run(d.path(), "0.3.0").stdout).unwrap();
    assert_eq!((v["auto"].as_bool(), v["rollback_to_previous"].as_bool()), (Some(false), Some(true)));
    assert!(!run(d.path(), "v0.3.0").status.success(), "a tag is not a version");
}

#[test]
fn setup_needs_a_name_or_local() {
    let out = Command::new(DAT).args(["worker", "setup"]).env_remove("DAT_ROOT").stdin(Stdio::null()).output().unwrap();
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("required"), "{err}");
    let out = Command::new(DAT).args(["worker", "setup", "x", "--local"]).env_remove("DAT_ROOT").stdin(Stdio::null()).output().unwrap();
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("cannot be used with"), "{err}");
    // With a root, so only clap's rules can refuse these.
    let root = tempfile::tempdir().unwrap();
    for extra in ["--allow-downgrade", "--yes"] {
        let out = Command::new(DAT).arg("--root").arg(root.path()).args(["worker", "setup", "x", extra])
            .env_remove("DAT_ROOT").stdin(Stdio::null()).output().unwrap();
        assert!(!out.status.success(), "{extra} needs --local");
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(err.contains(&format!("{extra} requires --local")), "{extra}: {err}");
    }
    let out = Command::new(DAT).args(["worker", "setup", "--local", "--restart"]).env_remove("DAT_ROOT").stdin(Stdio::null()).output().unwrap();
    assert!(String::from_utf8_lossy(&out.stderr).contains("cannot be used with"), "{}", String::from_utf8_lossy(&out.stderr));
}

/// A stub in `bin` named `name`: appends `name argv` to `called` and exits 1.
fn failing_stub(bin: &Path, name: &str, called: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let script = bin.join(name);
    std::fs::write(&script, format!("#!/bin/sh\necho \"{name} $*\" >> '{}'\nexit 1\n", called.display())).unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
}

#[test]
fn setup_local_needs_a_root_and_stops_at_a_failing_docker_without_touching_the_system() {
    let dirs: Vec<_> = (0..5).map(|_| tempfile::tempdir().unwrap()).collect();
    let (root, home, user, log, bin) = (dirs[0].path(), dirs[1].path(), dirs[2].path(), dirs[3].path(), dirs[4].path());
    let called = log.join("called");
    for name in ["docker", "systemctl", "systemd-run", "loginctl", "journalctl"] {
        failing_stub(bin, name, &called);
    }
    let path = bin.display().to_string();
    let local = || {
        let mut c = Command::new(DAT);
        c.env_clear().env("PATH", &path).env("DAT_WORKER_HOME", home).env("HOME", user).env("USER", "owner").stdin(Stdio::null());
        c
    };

    let out = local().args(["worker", "setup", "--local"]).output().unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("needs --root"), "{}", String::from_utf8_lossy(&out.stderr));

    let out = local().arg("--root").arg(root).args(["worker", "setup", "--local", "--systemd"]).output().unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(!out.status.success(), "{text}");
    let docker = text.lines().find(|l| l.contains("Docker")).unwrap_or_else(|| panic!("no Docker step: {text}"));
    assert!(docker.starts_with("FIX"), "{text}");
    assert!(!text.lines().any(|l| l.contains("exclusion")), "stops at step 0: {text}");
    let calls = std::fs::read_to_string(&called).unwrap_or_default();
    assert!(calls.lines().all(|l| l.starts_with("docker ")), "{calls}");
    assert!(!user.join(".config/systemd").exists());
    assert!(!home.join("releases").exists() && !home.join("update").exists());
}

/// `dat --root R worker update …` with temp `DAT_WORKER_HOME` and `HOME`, and a `PATH` of only stubs that record
/// their argv and exit 1. No connector runs; each run asserts no stub ran.
struct UpdateFixture {
    dirs: Vec<tempfile::TempDir>,
}

impl UpdateFixture {
    fn new() -> UpdateFixture {
        let f = UpdateFixture { dirs: (0..5).map(|_| tempfile::tempdir().unwrap()).collect() };
        for name in ["docker", "systemctl", "systemd-run", "loginctl", "journalctl"] {
            failing_stub(f.dirs[4].path(), name, &f.called());
        }
        f
    }

    fn home(&self) -> &Path {
        self.dirs[1].path()
    }

    fn called(&self) -> std::path::PathBuf {
        self.dirs[3].path().join("called")
    }

    fn state(&self, json: &str) {
        std::fs::create_dir_all(self.home().join("update")).unwrap();
        std::fs::write(self.home().join("update/state.json"), json).unwrap();
    }

    fn run(&self, args: &[&str]) -> std::process::Output {
        let out = Command::new(DAT).env_clear().env("PATH", self.dirs[4].path()).env("DAT_WORKER_HOME", self.home())
            .env("HOME", self.dirs[2].path()).env("USER", "owner").stdin(Stdio::null())
            .arg("--root").arg(self.dirs[0].path()).args(["worker", "update"]).args(args).output().unwrap();
        assert_eq!(std::fs::read_to_string(self.called()).unwrap_or_default(), "", "no stub runs");
        assert!(!self.dirs[2].path().join(".config/systemd").exists());
        out
    }
}

fn both(out: &std::process::Output) -> String {
    format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr))
}

#[test]
fn update_status_json_reads_state_json_only() {
    let f = UpdateFixture::new();
    f.state(r#"{"current":"0.1.0","previous":"0.0.9","asked":"0.2.0"}"#);
    let out = f.run(&["status", "--json"]);
    assert!(out.status.success(), "{}", both(&out));
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!((v["current"].as_str(), v["previous"].as_str(), v["asked"].as_str()), (Some("0.1.0"), Some("0.0.9"), Some("0.2.0")));
    assert!(v["attempt"].is_null());
}

#[test]
fn update_in_repair_is_refused_with_the_fix() {
    let f = UpdateFixture::new();
    f.state(r#"{"current":"0.2.0","repair":{"version":"0.2.0","why":"no health marker"}}"#);
    let out = f.run(&["--to", "0.3.0"]);
    assert!(!out.status.success());
    assert!(both(&out).contains("dat worker setup --local"), "{}", both(&out));
}

#[test]
fn update_without_a_connector_says_how_to_start_it() {
    let f = UpdateFixture::new();
    let out = f.run(&["--to", "0.2.0"]);
    assert!(!out.status.success());
    assert!(both(&out).contains("the connector isn't running; `systemctl --user start dat-worker-connector`"), "{}", both(&out));
}

#[test]
fn update_without_to_and_no_ask_names_the_flag() {
    let f = UpdateFixture::new();
    let out = f.run(&[]);
    assert!(!out.status.success());
    assert!(both(&out).contains("no laptop has asked for a release yet: `dat worker update --to <version>`"), "{}", both(&out));
}

#[test]
fn org_help_lists_the_commands() {
    let out = Command::new(DAT).args(["org", "--help"]).output().unwrap();
    let help = String::from_utf8_lossy(&out.stdout);
    for c in ["login", "logout", "whoami", "token", "usage", "audit"] {
        assert!(help.lines().any(|l| l.trim_start().starts_with(&format!("{c} "))), "{c}: {help}");
    }
    let out = Command::new(DAT).args(["org", "login", "--help"]).output().unwrap();
    let help = String::from_utf8_lossy(&out.stdout);
    assert!(help.contains("--token-file") && !help.contains("--token "), "{help}");
}

#[test]
fn org_compromised_revoke_without_a_terminal_needs_yes() {
    let tmp = tempfile::tempdir().unwrap();
    let l = laptop(tmp.path(), "");
    let out = Command::new(DAT).arg("--root").arg(&l)
        .args(["org", "token", "revoke", "taaaaaaaaaaaa", "--compromised"])
        .stdin(Stdio::null()).output().unwrap();
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("--compromised asks y/N: run it in a terminal, or pass --yes"), "{err}");
}
