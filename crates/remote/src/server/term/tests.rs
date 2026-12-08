use super::*;

#[test]
fn the_serving_binarys_folder_comes_first_on_path() {
    let dir = Path::new("/opt/dat/target/release");
    let path = |p: Option<&str>| path_with(dir, p.map(std::ffi::OsStr::new)).unwrap();
    assert_eq!(path(Some("/usr/bin:/bin")), "/opt/dat/target/release:/usr/bin:/bin");
    // Already on PATH further back (another dat may come first): moved to the front.
    assert_eq!(path(Some("/usr/bin:/opt/dat/target/release")), "/opt/dat/target/release:/usr/bin");
    assert_eq!(path(None), "/opt/dat/target/release");
}

#[test]
fn tmux_versions_parse() {
    assert_eq!(super::tmux_version("tmux 3.4\n"), Some((3, 4)));
    assert_eq!(super::tmux_version("tmux 2.9a"), Some((2, 9)));
    assert_eq!(super::tmux_version("tmux 2.8"), Some((2, 8)));
    assert!(super::tmux_version("tmux next-3.5") >= Some((2, 9)));
    assert_eq!(super::tmux_version("garbage"), None);
}

struct Guard {
    tmux: Tmux,
    _dir: tempfile::TempDir,
}
impl Drop for Guard {
    fn drop(&mut self) {
        stop_test_server(&self.tmux);
    }
}
fn guard() -> Guard {
    let dir = tempfile::tempdir().unwrap();
    let tmux = Tmux::new(&test_socket(), dir.path()).unwrap();
    Guard { tmux, _dir: dir }
}
macro_rules! need_tmux {
    () => {
        if !Tmux::available() {
            eprintln!("skipping: tmux not available");
            return;
        }
    };
}

#[test]
fn roots_check() {
    let root = tempfile::tempdir().unwrap();
    let out = tempfile::tempdir().unwrap();
    std::fs::create_dir(root.path().join("sub")).unwrap();
    std::fs::write(root.path().join("file"), "x").unwrap();
    std::os::unix::fs::symlink(out.path(), root.path().join("link")).unwrap();
    let roots = TermRoots::new([
        root.path().to_path_buf(),
        root.path().to_path_buf(),
        "/nonexistent-dat".into(),
    ]);
    assert_eq!(roots.paths().len(), 1);
    let r = |p: &Path| roots.check(p.to_str().unwrap());
    let err = "cwd is outside the allowed folders";
    assert_eq!(r(out.path()).unwrap_err(), err);
    assert_eq!(r(&root.path().join("sub/../..")).unwrap_err(), err);
    assert_eq!(r(&root.path().join("link")).unwrap_err(), err);
    assert_eq!(r(&root.path().join("file")).unwrap_err(), err);
    assert_eq!(r(&root.path().join("missing")).unwrap_err(), err);
    assert_eq!(
        r(&root.path().join("sub")).unwrap(),
        std::fs::canonicalize(root.path().join("sub")).unwrap()
    );
}

#[test]
fn conf_is_exact() {
    let dir = tempfile::tempdir().unwrap();
    Tmux::new("dat-test-conf", dir.path()).unwrap();
    assert_eq!(
        std::fs::read_to_string(dir.path().join("tmux.conf")).unwrap(),
        "set -g status off\nset -g prefix None\nunbind-key -a\nset -g history-limit 20000\nset -g window-size latest\nset -g mouse on\n"
    );
}

#[test]
fn lifecycle() {
    need_tmux!();
    let g = guard();
    let t = &g.tmux;
    assert_eq!(t.list().unwrap(), vec![]);
    let tmp = tempfile::tempdir().unwrap();
    let cwd = std::fs::canonicalize(tmp.path()).unwrap();
    let id = t.create(&cwd, None, None).unwrap();
    assert_eq!(id, "dat-1");
    let l = t.list().unwrap();
    assert_eq!(l.len(), 1);
    assert_eq!(l[0].title, cwd.file_name().unwrap().to_string_lossy());
    assert_eq!(l[0].cwd, cwd.to_string_lossy());
    assert_eq!(l[0].attached, 0);
    assert!(l[0].created > 1_700_000_000);
    assert_eq!(t.create(&cwd, None, Some("mine")).unwrap(), "dat-2");
    assert_eq!(t.list().unwrap()[1].title, "mine");
    assert_eq!(t.attach_argv("x; rm").unwrap_err(), "unknown terminal");
    assert!(t
        .attach_argv("dat-1")
        .unwrap()
        .contains(&"attach-session".to_string()));
    t.kill("dat-1").unwrap();
    assert_eq!(t.list().unwrap().len(), 1);
    assert_eq!(t.kill("dat-1").unwrap_err(), "unknown terminal");
    assert_eq!(t.kill("x; rm").unwrap_err(), "unknown terminal");
}

#[test]
fn job_sessions_are_listed_attachable_read_only_and_never_killed_here() {
    // A fake tmux: what `list-sessions` prints, every call logged.
    let tmp = tempfile::tempdir().unwrap();
    let bin = tmp.path().join("tmux");
    std::fs::write(&bin, "#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"$0.log\"\ncase \"$*\" in *list-sessions*) printf 'dat-job-j-1\\t\\t/w\\t5\\t0\\ndat-1\\tmine\\t/w\\t6\\t1\\nother\\tx\\t/\\t1\\t0\\n';; esac\n").unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    let t = Tmux::new("s", tmp.path()).unwrap().with_bin(&bin);
    assert_eq!(job_session("a.b"), None, "a job id that can't name a session");
    let name = job_session("j-1").unwrap();
    let l = t.list().unwrap();
    assert_eq!(l.iter().map(|x| (x.id.as_str(), x.title.as_str(), x.job)).collect::<Vec<_>>(),
        [("dat-1", "mine", false), ("dat-job-j-1", "job j-1", true)], "terminals first, then jobs; others never");
    let argv = t.attach_argv(&name).unwrap();
    assert!(argv[0].ends_with("/tmux") && argv.ends_with(&["-r".to_string()]), "{argv:?}");
    assert!(!t.attach_argv("dat-1").unwrap().contains(&"-r".to_string()));
    assert!(t.kill(&name).unwrap_err().contains("cancel the job"));
    t.start_job(&name, tmp.path(), "sleep 30;").unwrap();
    t.kill_job(&name);
    t.kill_job("dat-1");
    let log = std::fs::read_to_string(tmp.path().join("tmux.log")).unwrap();
    assert!(log.contains(&format!("new-session -d -s dat-job-j-1 -c {} -x 80 -y 24 sleep 30\\;", tmp.path().display())), "{log}");
    assert!(log.contains("kill-session -t =dat-job-j-1") && !log.contains("=dat-1"), "{log}");
}

#[test]
fn targets_match_names_exactly() {
    need_tmux!();
    let g = guard();
    let t = &g.tmux;
    let tmp = tempfile::tempdir().unwrap();
    for _ in 0..10 {
        t.create(tmp.path(), None, Some("keep")).unwrap();
    }
    for n in 1..=9 {
        t.kill(&format!("dat-{n}")).unwrap();
    }
    let l = t.list().unwrap();
    assert_eq!(l.len(), 1);
    assert_eq!(l[0].id, "dat-10");
    // dat-1 does not exist: it must not touch dat-10 by prefix.
    assert!(t.set_meta("dat-1", "changed", "/x", "1").is_err());
    assert_eq!(t.kill("dat-1").unwrap_err(), "unknown terminal");
    let l = t.list().unwrap();
    assert_eq!(l.len(), 1);
    assert_eq!(l[0].title, "keep");
}

#[test]
fn titles_are_data() {
    need_tmux!();
    let g = guard();
    let tmp = tempfile::tempdir().unwrap();
    g.tmux
        .create(tmp.path(), None, Some("#{session_name}"))
        .unwrap();
    g.tmux.create(tmp.path(), None, Some("-x flag")).unwrap();
    let l = g.tmux.list().unwrap();
    assert_eq!(l[0].title, "#{session_name}");
    assert_eq!(l[1].title, "-x flag");
}

#[test]
fn tmux_env_is_stripped() {
    let dir = tempfile::tempdir().unwrap();
    let t = Tmux::new("dat-test-env", dir.path()).unwrap();
    let c = t.cmd();
    let envs: Vec<_> = c.get_envs().collect();
    for k in ["TMUX", "TMUX_PANE"] {
        assert!(
            envs.iter().any(|(n, v)| *n == k && v.is_none()),
            "{k} not removed"
        );
    }
}

#[test]
fn user_values_are_tmux_safe() {
    assert_eq!(tmux_arg("a;"), "a\\;");
    assert_eq!(tmux_arg("a;b"), "a;b");
    assert_eq!(tmux_fmt("a#{x};"), "a##{x}\\;");
}

#[test]
fn commands_run_in_a_posix_login_shell() {
    let q = |s: &str| sh_quote(s);
    assert_eq!(
        command_line(Some("/bin/zsh"), "claude"),
        format!("'/bin/zsh' -lc {}", q("claude; exec '/bin/zsh' -l"))
    );
    assert_eq!(
        command_line(Some("/usr/bin/fish"), "it's"),
        format!("/bin/sh -lc {}", q("it's; exec '/usr/bin/fish' -l"))
    );
    for none in [None, Some("")] {
        assert_eq!(
            command_line(none, "codex"),
            format!("/bin/sh -lc {}", q("codex; exec '/bin/sh' -l"))
        );
    }
}

/// The pane's current directory, as tmux sees it.
fn pane_path(t: &Tmux, id: &str) -> String {
    let target = format!("={id}:");
    let end = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let p = t
            .run(&["display-message", "-p", "-t", &target, "#{pane_current_path}"])
            .unwrap();
        if !p.trim().is_empty() || std::time::Instant::now() > end {
            return p.trim().to_string();
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

#[test]
fn odd_folder_names_reach_tmux_verbatim() {
    need_tmux!();
    let g = guard();
    let tmp = tempfile::tempdir().unwrap();
    for name in ["a#{session_name}", "b;"] {
        let dir = std::fs::canonicalize(tmp.path()).unwrap().join(name);
        std::fs::create_dir(&dir).unwrap();
        let id = g.tmux.create(&dir, None, None).unwrap();
        let l = g.tmux.list().unwrap();
        let t = l.iter().find(|t| t.id == id).unwrap();
        assert_eq!(t.cwd, dir.to_str().unwrap(), "{name}");
        assert_eq!(t.title, name);
        assert_eq!(pane_path(&g.tmux, &id), dir.to_str().unwrap(), "{name}");
    }
    g.tmux.create(tmp.path(), None, Some("ends;")).unwrap();
    assert_eq!(g.tmux.list().unwrap()[2].title, "ends;");
}

#[test]
fn agent_commands_are_claude_and_codex() {
    for yes in ["claude", " codex --model x", "claude\t-c"] {
        assert!(is_agent_command(yes), "{yes}");
    }
    for no in ["", "bash", "claudex", "dat status", "echo claude"] {
        assert!(!is_agent_command(no), "{no}");
    }
    let line = agent_line(&["/x/dat".into(), "--root".into(), "/r".into(), "agent-term".into()], "/w/it's", None, "claude -c");
    assert_eq!(line, r"exec '/x/dat' '--root' '/r' 'agent-term' --cwd '/w/it'\''s' -- 'claude -c'");
    let line = agent_line(&["dat".into()], "/w", Some("claude-dev"), "claude");
    assert_eq!(line, "exec 'dat' --cwd '/w' --credential 'claude-dev' -- 'claude'");
    for ok in ["claude-dev", "a_2"] { assert!(valid_credential(ok), "{ok}"); }
    for bad in ["", "a b", "x;y", "../x"] { assert!(!valid_credential(bad), "{bad}"); }
}

/// `claude` goes to the launcher, never a host shell; without one it is refused.
#[test]
fn agent_terminals_use_the_launcher() {
    need_tmux!();
    let dir = tempfile::tempdir().unwrap();
    let cwd = std::fs::canonicalize(dir.path()).unwrap();
    let out = cwd.join("argv");
    // `--check` passes, after recording its arguments; the run records them and stays.
    let checked = cwd.join("checked");
    let script = format!("if [ \"$1\" = --check ]; then printf '%s\\n' \"$@\" > {}; exit 0; fi; printf '%s\\n' \"$@\" > {}; sleep 30",
        sh_quote(checked.to_str().unwrap()), sh_quote(out.to_str().unwrap()));
    let cfg = |agent| TermConfig { socket: test_socket(), roots: TermRoots::new([cwd.clone()]), max: 4, agent };
    let terms = Terms::new(cfg(Some(vec!["sh".into(), "-c".into(), script, "launcher".into()])), &cwd.join("t"));
    let args = serde_json::json!({ "cwd": cwd, "command": " claude --resume ", "credential": "claude-dev" });
    let id = terms.call("term_new", &args).unwrap()["id"].as_str().unwrap().to_string();
    let end = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while !out.exists() && std::time::Instant::now() < end {
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    let argv = std::fs::read_to_string(&out).unwrap();
    assert_eq!(argv, format!("--cwd\n{}\n--credential\nclaude-dev\n--\nclaude --resume\n", cwd.display()));
    assert_eq!(std::fs::read_to_string(&checked).unwrap(), format!("--check\n{argv}"));
    let bad = serde_json::json!({ "cwd": cwd, "command": "claude", "credential": "a;b" });
    assert_eq!(terms.call("term_new", &bad).unwrap_err(), "bad argument credential");
    let list = terms.call("term_list", &Value::Null).unwrap();
    assert_eq!(list[0]["title"], "claude --resume");
    terms.call("term_kill", &serde_json::json!({ "id": id })).unwrap();
    stop_test_server(terms.tmux().unwrap());

    let none = Terms::new(cfg(None), &cwd.join("t2"));
    assert_eq!(none.call("term_new", &args).unwrap_err(), NO_AGENT);
    assert_eq!(none.call("term_creds", &Value::Null).unwrap_err(), NO_AGENT);
    // A shell still opens on the host.
    let shell = none.call("term_new", &serde_json::json!({ "cwd": cwd })).unwrap();
    assert!(shell["id"].is_string());
    stop_test_server(none.tmux().unwrap());
}

/// A folder the launcher refuses is term_new's error, and no terminal opens.
#[test]
fn a_refused_agent_terminal_is_an_error_not_a_terminal() {
    need_tmux!();
    let dir = tempfile::tempdir().unwrap();
    let cwd = std::fs::canonicalize(dir.path()).unwrap();
    let launcher = vec!["sh".into(), "-c".into(), "echo 'Error: /home holds the dat root' >&2; exit 1".into(), "x".into()];
    let cfg = TermConfig { socket: test_socket(), roots: TermRoots::new([cwd.clone()]), max: 4, agent: Some(launcher) };
    let terms = Terms::new(cfg, &cwd.join("t"));
    let err = terms.call("term_new", &serde_json::json!({ "cwd": cwd, "command": "claude" })).unwrap_err();
    assert_eq!(err, "/home holds the dat root");
    assert_eq!(terms.call("term_list", &Value::Null).unwrap(), serde_json::json!([]));
    stop_test_server(terms.tmux().unwrap());
}

#[test]
fn a_check_that_hangs_is_killed_and_an_error() {
    let launcher = vec!["sh".into(), "-c".into(), "exec sleep 30".into(), "x".into()];
    let start = Instant::now();
    let err = agent_check_within(&launcher, "/", None, "claude", Duration::from_millis(300)).unwrap_err();
    assert!(err.starts_with("dat gave no answer in 300ms"), "{err}");
    assert!(start.elapsed() < Duration::from_secs(5));
}

#[test]
fn a_failed_check_whose_stderr_stays_open_still_returns_in_time() {
    let launcher = vec!["sh".into(), "-c".into(), "sleep 30 & echo 'Error: no' >&2; exit 1".into(), "x".into()];
    let start = Instant::now();
    let err = agent_check_within(&launcher, "/", None, "claude", Duration::from_millis(500)).unwrap_err();
    assert!(err.contains("check failed"), "{err}");
    assert!(start.elapsed() < Duration::from_secs(5));
}

#[test]
fn term_creds_is_the_launchers_list() {
    need_tmux!();
    let dir = tempfile::tempdir().unwrap();
    let launcher = vec!["sh".into(), "-c".into(), r#"[ "$1" = --list ] && echo '[{"id":"c1"}]'"#.into(), "x".into()];
    let cfg = TermConfig { socket: test_socket(), roots: TermRoots::new([dir.path().to_path_buf()]), max: 1, agent: Some(launcher) };
    let terms = Terms::new(cfg, &dir.path().join("t"));
    assert_eq!(terms.call("term_creds", &Value::Null).unwrap(), serde_json::json!([{ "id": "c1" }]));
}

#[test]
fn command_preset_survives_exit() {
    need_tmux!();
    let g = guard();
    let tmp = tempfile::tempdir().unwrap();
    let id = g.tmux.create(tmp.path(), Some("echo 'hi'"), None).unwrap();
    assert_eq!(g.tmux.list().unwrap()[0].title, "echo 'hi'");
    std::thread::sleep(std::time::Duration::from_millis(800));
    let l = g.tmux.list().unwrap();
    assert_eq!(l.len(), 1);
    assert_eq!(l[0].id, id);
}
