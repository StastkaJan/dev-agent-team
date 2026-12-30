use super::*;

#[test]
fn stack_gate_takes_peer_worktrees() {
    use clap::Parser;
    let cli = Cli::try_parse_from(["dat", "stack", "gate", "calcstack", "test", "--worktree", "w", "--peer", "calcpeer=data/worktrees/peers/calcpeer/w"]).unwrap();
    let Cmd::Stack { action: StackCmd::Gate { peer, .. } } = cli.cmd else { panic!() };
    assert_eq!(peer, ["calcpeer=data/worktrees/peers/calcpeer/w"]);
}

#[test]
fn a_gate_peer_worktree_must_be_a_directory() {
    let tmp = tempfile::tempdir().unwrap();
    profile::test_bundle(tmp.path(), "{}\n", "atlas: {vcs: local, stack: {compose: c.yml, service: app}}\npr: {vcs: local, stack: {compose: c.yml, service: app}}\n");
    let p = profile::load(tmp.path(), "t").unwrap();
    let file = tmp.path().join("not-a-dir");
    std::fs::write(&file, "x").unwrap();
    let e = gate_peers(&p, "atlas", &[format!("pr={}", file.display())]).unwrap_err().to_string();
    assert!(e.contains("peer pr") && e.contains("is not a directory"), "{e}");
    let dir = tmp.path().join("wt");
    std::fs::create_dir(&dir).unwrap();
    let t = gate_peers(&p, "atlas", &[format!("pr={}", dir.display())]).unwrap();
    assert_eq!(t[0].wt, std::fs::canonicalize(&dir).unwrap());
}

#[test]
fn start_peers_are_validated_at_start() {
    let tmp = tempfile::tempdir().unwrap();
    profile::test_bundle(tmp.path(), "{}\n", "atlas: {vcs: local, stack: {compose: c.yml, service: app}}\npr: {vcs: local, stack: {compose: c.yml, service: app}}\n");
    let p = profile::load(tmp.path(), "t").unwrap();
    let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
    let err = |v: &[&str]| start_peers(&p, &s(v), false, false).unwrap_err().to_string();
    assert!(err(&["nope"]).contains("not a configured repository"));
    assert!(err(&["pr", "pr@x"]).contains("listed twice"));
    assert!(err(&["@x"]).contains("invalid peer"));
    assert_eq!(start_peers(&p, &s(&["pr"]), false, false).unwrap().unwrap().len(), 1);
    assert_eq!(start_peers(&p, &[], true, false).unwrap(), Some(vec![]));
    assert_eq!(start_peers(&p, &[], false, false).unwrap(), None);
    // `:rw` needs a team package (P12); a plain peer doesn't.
    assert!(start_peers(&p, &s(&["pr:rw"]), false, false).unwrap().unwrap()[0].rw);
    let e = start_peers(&p, &s(&["pr@x:rw"]), false, true).unwrap_err().to_string();
    assert_eq!(e, "writable peers need a team package: drop `:rw` from --peer pr");
    assert!(start_peers(&p, &s(&["pr"]), false, true).is_ok());
}

#[test]
fn start_takes_peers_or_no_peers() {
    use clap::Parser;
    let cli = Cli::try_parse_from(["dat", "start", "T-1", "--peer", "pr", "--peer", "atlas@feat/x"]).unwrap();
    let Cmd::Start { peer, no_peers, .. } = cli.cmd else { panic!() };
    assert_eq!((peer, no_peers), (vec!["pr".to_string(), "atlas@feat/x".into()], false));
    assert!(Cli::try_parse_from(["dat", "start", "T-1", "--peer", "pr", "--no-peers"]).is_err());
    assert!(Cli::try_parse_from(["dat", "start", "T-1", "--peer", "pr:rw", "--no-peers"]).is_err(), "`:rw` with --no-peers");
}

#[test]
fn connector_commands_run_on_the_worker() {
    use clap::Parser;
    for argv in [&["dat", "--root", "/w", "worker", "connector", "relay", "init", "wss://r"][..], &["dat", "--root", "/w", "worker", "connector", "relay", "show"], &["dat", "--root", "/w", "worker", "pair", "--replace", "--direct", "10.0.0.2:7790"]] {
        let cli = Cli::try_parse_from(argv).unwrap();
        let Cmd::Worker { action } = &cli.cmd else { panic!() };
        assert!(action.on_worker(), "{argv:?}");
    }
}

#[test]
fn e2e_op_is_a_hidden_laptop_command() {
    use clap::{CommandFactory, Parser};
    let cli = Cli::try_parse_from(["dat", "worker", "e2e-op", "w", "e1", "60"]).unwrap();
    let Cmd::Worker { action } = &cli.cmd else { panic!() };
    assert!(matches!(action, WorkerCmd::E2eOp { secs: 60, .. }) && !action.on_worker());
    let cmd = Cli::command();
    let worker = cmd.find_subcommand("worker").unwrap();
    assert!(worker.find_subcommand("e2e-op").unwrap().is_hide_set());
    if !worker::e2e::hooks() {
        assert!(worker::e2e::refuse_without_hooks().unwrap_err().to_string().contains("built without DAT_E2E_HOOKS"));
    }
}

#[test]
fn the_git_pipe_answers_to_its_old_name() {
    use clap::Parser;
    for name in ["git-pipe", "relay"] {
        let cli = Cli::try_parse_from(["dat", "worker", name, "--socket", "/s", "--id", "t"]).unwrap();
        assert!(matches!(cli.cmd, Cmd::Worker { action: WorkerCmd::GitPipe { .. } }), "{name}");
    }
}

#[test]
fn every_start_takes_on() {
    for argv in [
        &["dat", "start", "T-1", "--on", "desk"][..],
        &["dat", "start-chat", "--summary", "s", "--on", "local"],
        &["dat", "review", "calc", "7", "--on", "desk"],
    ] {
        Cli::try_parse_from(argv).unwrap_or_else(|e| panic!("{argv:?}: {e}"));
    }
    let cli = Cli::try_parse_from(["dat", "hosts", "--json", "--repo", "calc", "--review"]).unwrap();
    assert!(matches!(cli.cmd, Cmd::Hosts { json: true, repo: Some(ref r), review: true } if r == "calc"));
}

#[test]
fn worker_add_takes_one_of_ssh_pair_and_update_endpoints() {
    use clap::Parser;
    let add = |argv: &[&str]| Cli::try_parse_from([&["dat", "worker", "add", "desk"][..], argv].concat());
    let cli = add(&["--pair", "X", "--json", "--replace-key"]).unwrap();
    assert!(matches!(cli.cmd, Cmd::Worker { action: WorkerCmd::Add { pair: Some(ref p), json: true, replace_key: true, ssh: None, .. } } if p == "X"));
    let cli = add(&["--pair", "-"]).unwrap();
    assert!(matches!(cli.cmd, Cmd::Worker { action: WorkerCmd::Add { pair: Some(ref p), .. } } if p == "-"));
    let cli = add(&["--update-endpoints", "X"]).unwrap();
    assert!(matches!(cli.cmd, Cmd::Worker { action: WorkerCmd::Add { update_endpoints: Some(ref c), pair: None, .. } } if c == "X"));
    let cli = add(&["--ssh", "u@h", "--worker-root", "~/w", "--jobs", "2"]).unwrap();
    assert!(matches!(cli.cmd, Cmd::Worker { action: WorkerCmd::Add { ssh: Some(_), worker_root: Some(_), jobs: 2, .. } }));
    assert!(add(&["--pair", "X", "--ssh", "u@h"]).is_err(), "--pair with --ssh");
    assert!(add(&["--pair", "X", "--update-endpoints", "Y"]).is_err());
    assert!(add(&["--ssh", "u@h"]).is_err(), "--ssh still needs --worker-root");
    assert!(add(&["--pair", "X", "--worker-root", "/w"]).is_err(), "the root comes from pairing");
    assert!(add(&[]).is_err(), "one of the three");
    assert!(add(&["--ssh", "u@h", "--worker-root", "~/w", "--json"]).is_err(), "--json goes with --pair");
    assert!(add(&["--update-endpoints", "X", "--jobs", "2"]).is_err());
}

#[test]
fn move_takes_a_key_and_a_host() {
    let cli = Cli::try_parse_from(["dat", "move", "T-1", "--on", "local"]).unwrap();
    assert!(matches!(cli.cmd, Cmd::Move { ref key, ref on } if key == "T-1" && on == "local"));
    assert!(Cli::try_parse_from(["dat", "move", "T-1"]).is_err(), "--on is required");
}

#[test]
fn mcp_login_origins_only_flag() {
    let cli = Cli::try_parse_from(["dat", "mcp", "login", "atlas", "--origins-only"]).unwrap();
    assert!(matches!(cli.cmd, Cmd::Mcp { cmd: McpCmd::Login { origins_only: true, yes_origins: None, .. } }));
    let cli = Cli::try_parse_from(["dat", "mcp", "login", "atlas", "--yes-origins", "a,b"]).unwrap();
    assert!(matches!(cli.cmd, Cmd::Mcp { cmd: McpCmd::Login { origins_only: false, yes_origins: Some(v), .. } } if v == ["a", "b"]));
}
