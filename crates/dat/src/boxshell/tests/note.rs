use super::*;

#[test]
fn shell_allowed_table() {
    use dat_core::model::IssueState::*;
    let implementer = agent(&["Read", "Edit", "Bash"], "rw", &["api.anthropic.com"]);
    assert!(shell_allowed(&atlas(true), &implementer, Chunks));
    assert!(!shell_allowed(&atlas(true), &implementer, ReviewLoop));
    assert!(!shell_allowed(&atlas(true), &agent(&["Read", "Grep"], "ro", &["api.anthropic.com"]), Chunks), "code_reviewer: no Bash");
    assert!(!shell_allowed(&atlas(true), &agent(&["Read", "Bash"], "ro", &[]), Verify), "pentester: no egress");
    assert!(!shell_allowed(&atlas(true), &agent(&["Bash"], "none", &["api.anthropic.com"]), Chunks), "no workspace");
    assert!(!shell_allowed(&atlas(false), &implementer, Chunks));
    let plain: crate::profile::Repo = serde_yaml::from_str("vcs: local").unwrap();
    assert!(!shell_allowed(&plain, &implementer, Chunks));
    let checks: crate::profile::Repo = serde_yaml::from_str("vcs: local\ncommands: {typecheck: yarn ts-check}").unwrap();
    assert!(shell_allowed(&checks, &implementer, Planning));
    assert!(!shell_allowed(&checks, &agent(&["Read"], "ro", &["api.anthropic.com"]), Planning));
}

#[test]
fn note_with_and_without_shell() {
    let services = ["app".to_string(), "db".into()];
    let on = stack_note(&atlas(true), Some(&services), true, false, &[]);
    for want in ["dat-box", "codecept", "`app`", "/var/www/backend", "db", "--service", "--timeout",
        "ONE quoted argument", "`dat-box -- 'composer install && vendor/bin/phpunit'`", "`dat-box -- 'vendor/bin/codecept run unit'`",
        "cold box can take minutes to start", "(N+120)*1000", "1800000", "480 s", "1680 s"] {
        assert!(on.contains(want), "{want}: {on}");
    }
    assert!(!on.contains("600 s") && !on.contains("at most 1800 s"), "{on}");
    let off = stack_note(&atlas(false), None, false, false, &[]);
    assert!(off.contains("gate_failure") && !off.contains("dat-box"), "{off}");
    assert!(off.contains("blocked"), "{off}");
    let plain: crate::profile::Repo = serde_yaml::from_str("vcs: local").unwrap();
    assert_eq!(stack_note(&plain, None, false, false, &[]), "");
    assert_eq!(stack_note(&plain, None, true, false, &[]), "");
    let checks: crate::profile::Repo = serde_yaml::from_str("vcs: local\nimage: node:20\ncommands: {typecheck: yarn ts-check}").unwrap();
    let note = stack_note(&checks, None, true, false, &[]);
    assert!(note.contains("node:20") && note.contains("dat-box -- 'typecheck'") && note.contains("yarn ts-check"), "{note}");
    assert!(note.contains("local overrides") && note.contains("not shell commands"), "{note}");
    // Grill C-M7: a Codex job's calls end at 480 s, and it has no Bash timeout to set.
    let codex = stack_note(&atlas(true), Some(&services), true, true, &[]);
    assert!(codex.contains("480 s") && !codex.contains("1680") && !codex.contains("1800000") && !codex.contains("Bash"), "{codex}");
}

#[test]
fn the_note_names_the_peers() {
    let peers = ["pr".to_string(), "lib".into()];
    let on = stack_note(&atlas(true), None, true, false, &peers);
    assert!(on.contains("dat-box --repo <peer>") && on.contains("pr, lib"), "{on}");
    assert!(on.contains("on the first call: for `--timeout N`, set your Bash tool timeout to at least (N+120)*1000 ms (at most 1800000). \
        `dat-box --repo <peer> …` runs in a peer's stack (its default service unless `--service`): pr, lib. \
        Only this job's repository may change: whatever a call changes in another repository's checkout is put back after it. \
        Files you may not edit are put back after each call. Run the checks"), "{on}");
    let one = stack_note(&atlas(true), None, true, false, &[]);
    // Byte for byte the single-repo note before peers (5d5ecfb).
    assert_eq!(one, "This repository's stack runs in a box next to this container, which has no project runtime \
        (don't install one). Run commands in the stack with `dat-box`:\n\
        `dat-box [--service <svc>] [--timeout <secs>] -- '<shell command>'`\n\
        Pass the shell command as ONE quoted argument, e.g. `dat-box -- 'composer install && vendor/bin/phpunit'` \
        (unquoted, `&&` and the rest would run here). It runs `sh -c <shell command>` in service `app` (workdir `/var/www/backend`), \
        or in the one `--service` names. Output streams back and it exits with the command's exit code (124: timed out; 125: dat's error). \
        `--timeout` defaults to 480 s, at most 1680 s. Calls run one at a time, and a cold box can take minutes to start \
        on the first call: for `--timeout N`, set your Bash tool timeout to at least (N+120)*1000 ms (at most 1800000). \
        Files you may not edit are put back after each call. \
        Run the checks dat runs after your job the same way: `dat-box -- 'vendor/bin/codecept run unit'`, `dat-box -- 'composer lint'`.");
}

/// Grill X-5: a compose file that is a fifo (or a symlink, or huge) gives no service list,
/// and reading it doesn't block.
#[test]
fn compose_services_never_blocks_on_a_fifo() {
    let wt = repo();
    let repo: crate::profile::Repo = serde_yaml::from_str("vcs: local\nstack: {compose: c.yml, service: app}").unwrap();
    std::fs::write(wt.path().join("c.yml"), "services:\n  app: {}\n  db: {}\n").unwrap();
    assert_eq!(compose_services(&crate::stack::Checkout::primary("r", wt.path(), repo.stack.as_ref().unwrap())), Some(vec!["app".to_string(), "db".into()]));
    std::fs::remove_file(wt.path().join("c.yml")).unwrap();
    assert!(std::process::Command::new("mkfifo").arg(wt.path().join("c.yml")).status().unwrap().success());
    let (tx, rx) = std::sync::mpsc::channel();
    let c = crate::stack::Checkout::primary("r", wt.path(), repo.stack.as_ref().unwrap());
    std::thread::spawn(move || { let _ = tx.send(compose_services(&c)); });
    assert_eq!(rx.recv_timeout(Duration::from_secs(5)).expect("blocked on the fifo"), None);
}
